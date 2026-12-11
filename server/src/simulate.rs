//! A fake gateway for testing the server and dashboard without hardware.
//!
//! Sequence numbers are derived from the minute (`t / 60`), so re-running the
//! simulator is idempotent: history already on the server is deduplicated.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ed25519_dalek::Signer;

use crate::store::{IngestRequest, NodeBatch, Record};
use crate::web::{IngestResponse, KEY_HEADER, SIG_HEADER, now};

#[derive(clap::Args)]
pub struct Args {
    /// Server base URL.
    #[arg(long, default_value = "http://127.0.0.1:8081")]
    url: String,
    /// Gateway secret key file (from `homesh keygen`).
    #[arg(long)]
    key: PathBuf,
    /// Number of fake nodes.
    #[arg(long, default_value_t = 5)]
    nodes: u32,
    /// Days of history to backfill.
    #[arg(long, default_value_t = 7.0)]
    days: f64,
    /// Records per node per request.
    #[arg(long, default_value_t = 500)]
    batch: usize,
    /// Keep running, sending one reading per node per minute.
    #[arg(long)]
    follow: bool,
}

struct FakeNode {
    id: String,
    base_temp: f64,
    base_hum: f64,
    swing: f64,
    outdoor: bool,
}

impl FakeNode {
    fn new(i: u32) -> Self {
        let r = |k: u32| hash(i as u64 * 7919 + k as u64) as f64 / u64::MAX as f64;
        let outdoor = i % 5 == 4; // shed / garage: bigger swings, colder
        Self {
            id: format!("02cafe{:06x}", i),
            base_temp: if outdoor {
                6.0 + 4.0 * r(1)
            } else {
                19.0 + 3.0 * r(1)
            },
            base_hum: 40.0 + 20.0 * r(2),
            swing: if outdoor { 5.0 } else { 0.8 + r(3) },
            outdoor,
        }
    }

    fn reading(&self, t: i64) -> Record {
        let day = (t % 86_400) as f64 / 86_400.0 * std::f64::consts::TAU;
        let week = (t % 604_800) as f64 / 604_800.0 * std::f64::consts::TAU;
        let noise = |k: u64| {
            hash(t as u64 ^ (k << 40) ^ u64::from_str_radix(&self.id, 16).unwrap()) as f64
                / u64::MAX as f64
                - 0.5
        };
        // Warmest mid-afternoon, coldest early morning.
        let diurnal = (day - 2.4).sin();
        let temp = self.base_temp + self.swing * diurnal + 0.6 * week.sin() + 0.15 * noise(1);
        let hum =
            self.base_hum - 4.0 * diurnal * if self.outdoor { 2.0 } else { 1.0 } + 0.5 * noise(2);
        Record {
            seq: (t / 60) as u64,
            t: Some(t),
            boot: None,
            up: None,
            temp: Some((temp * 100.0).round() / 100.0),
            hum: Some((hum.clamp(0.0, 100.0) * 100.0).round() / 100.0),
            probes: None,
            press: self.pressure(t),
        }
    }

    /// Node 0 has two probes: a freezer (with a defrost bump every 8 h) and a
    /// hot-water pipe. Their record takes the next seq after the reading.
    fn probe_reading(&self, t: i64) -> Option<Record> {
        if !self.id.ends_with('0') {
            return None;
        }
        let noise = hash(t as u64 ^ 0xF00D) as f64 / u64::MAX as f64 - 0.5;
        let defrost = if t % 28_800 < 1_200 {
            6.0 * (1.0 - (t % 28_800) as f64 / 1_200.0)
        } else {
            0.0
        };
        let freezer = -18.5
            + 0.8 * ((t % 2_400) as f64 / 2_400.0 * std::f64::consts::TAU).sin()
            + defrost
            + 0.1 * noise;
        let day = (t % 86_400) as f64 / 3600.0;
        let pipe = if (6.5..7.5).contains(&day) || (19.0..20.5).contains(&day) {
            48.0
        } else {
            24.0
        } + 0.3 * noise;
        let r = |v: f64| Some((v * 100.0).round() / 100.0);
        Some(Record {
            seq: (t / 60) as u64 * 2 + 1,
            t: Some(t),
            boot: None,
            up: None,
            temp: None,
            hum: None,
            probes: Some([(1, r(freezer)), (2, r(pipe))].into()),
            press: None,
        })
    }

    /// Node 1 has a BME280: pressure drifting with the weather (a ~4-day cycle).
    fn pressure(&self, t: i64) -> Option<f64> {
        if !self.id.ends_with('1') {
            return None;
        }
        let noise = hash(t as u64 ^ 0xBA20) as f64 / u64::MAX as f64 - 0.5;
        let weather = t as f64 / 345_600.0 * std::f64::consts::TAU;
        let hpa = 1013.0 + 9.0 * weather.sin() + 3.0 * (2.7 * weather).sin() + 0.05 * noise;
        Some((hpa * 100.0).round() / 100.0)
    }

    /// This minute's records, in seq order.
    fn records(&self, t: i64) -> Vec<Record> {
        let mut main = self.reading(t);
        main.seq *= 2; // leave room for the probe record's seq
        std::iter::once(main).chain(self.probe_reading(t)).collect()
    }

    fn info(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "fw": "0.0.0-sim", "caps": ["temp", "hum"], "hops": if self.outdoor { 3 } else { 1 }, "rssi": -55 });
        if self.id.ends_with('1') {
            v["caps"].as_array_mut().unwrap().push("press".into());
        }
        if self.id.ends_with('0') {
            v["caps"].as_array_mut().unwrap().push("probes".into());
            v["probes"] = serde_json::json!({ "1": "28-00000000f00d", "2": "28-0000000048a7" });
        }
        v
    }
}

fn hash(mut x: u64) -> u64 {
    // splitmix64
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn nonce() -> String {
    let mut n = [0u8; 16];
    getrandom::fill(&mut n).expect("getrandom");
    hex::encode(n)
}

/// POST, waiting while the server hasn't approved this key yet.
async fn send(
    client: &reqwest::Client,
    args: &Args,
    sk: &ed25519_dalek::SigningKey,
    req: &IngestRequest,
) -> Result<IngestResponse> {
    let mut told = false;
    loop {
        match send_once(client, args, sk, req).await? {
            Some(r) => return Ok(r),
            None if !told => {
                told = true;
                eprintln!(
                    "waiting for approval: approve gateway {} on the dashboard",
                    hex::encode(sk.verifying_key().to_bytes())
                );
            }
            None => {}
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn send_once(
    client: &reqwest::Client,
    args: &Args,
    sk: &ed25519_dalek::SigningKey,
    req: &IngestRequest,
) -> Result<Option<IngestResponse>> {
    let mut req = req.clone();
    req.nonce = Some(nonce());
    let body = serde_json::to_vec(&req)?;
    let res = client
        .post(format!("{}/ingest", args.url.trim_end_matches('/')))
        .header(KEY_HEADER, hex::encode(sk.verifying_key().to_bytes()))
        .header(SIG_HEADER, hex::encode(sk.sign(&body).to_bytes()))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .context("POST /ingest")?;
    let status = res.status();
    if status == reqwest::StatusCode::FORBIDDEN {
        return Ok(None);
    }
    if !status.is_success() {
        bail!(
            "server returned {status}: {}",
            res.text().await.unwrap_or_default()
        );
    }
    Ok(Some(res.json().await?))
}

pub async fn run(args: Args) -> Result<()> {
    let sk = crate::load_signing_key(&args.key)?;
    let client = reqwest::Client::new();
    let nodes: Vec<FakeNode> = (0..args.nodes).map(FakeNode::new).collect();

    // Backfill history in batches, all nodes per request.
    let end = now() / 60 * 60;
    let mut t = end - (args.days * 86_400.0) as i64 / 60 * 60;
    let mut sent = 0usize;
    let mut first = true;
    while t <= end {
        let chunk_end = (t + args.batch as i64 * 60).min(end + 60);
        let req = IngestRequest {
            nonce: None,
            nodes: nodes
                .iter()
                .map(|n| NodeBatch {
                    id: n.id.clone(),
                    info: first.then(|| n.info()),
                    records: (t..chunk_end)
                        .step_by(60)
                        .flat_map(|tt| n.records(tt))
                        .collect(),
                })
                .collect(),
            ..Default::default()
        };
        sent += req.nodes.iter().map(|n| n.records.len()).sum::<usize>();
        send(&client, &args, &sk, &req).await?;
        first = false;
        t = chunk_end;
    }
    eprintln!("backfilled {sent} records for {} nodes", nodes.len());

    if !args.follow {
        return Ok(());
    }
    eprintln!("following: one reading per node per minute (ctrl-c to stop)");
    let mut next = end + 60;
    loop {
        let wait = (next - now()).max(0) as u64;
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let req = IngestRequest {
            nonce: None,
            nodes: nodes
                .iter()
                .map(|n| NodeBatch {
                    id: n.id.clone(),
                    info: Some(n.info()),
                    records: n.records(next),
                })
                .collect(),
            ..Default::default()
        };
        match send(&client, &args, &sk, &req).await {
            Ok(r) => eprintln!(
                "t={next} acked {} nodes, server time {}",
                r.acks.len(),
                r.time
            ),
            // A real gateway would keep the records and retry; the simulator just moves on.
            Err(e) => eprintln!("send failed: {e:#}"),
        }
        next += 60;
    }
}
