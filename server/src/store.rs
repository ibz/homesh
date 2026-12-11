//! Plain-text file storage. See DESIGN.md, "Server storage".
//!
//! ```text
//! data/<node_id>/name             user-editable display name
//! data/<node_id>/info.json        last INFO from the node + last_seen
//! data/<node_id>/last_seq         highest seq written
//! data/<node_id>/YYYY-MM-DD.tsv   epoch \t temp \t hum [\t press]   (UTC day; press
//!                                 in hPa, only on lines from nodes with a pressure sensor)
//! data/<node_id>/untimed.tsv      seq \t boot \t uptime_s \t temp \t hum [\t press]
//! data/<node_id>/probe<N>/        DS18B20 probe in slot N (1..4): its own `name`,
//!                                 day files and untimed.tsv, same columns, hum empty
//! ```

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Timestamps before this are certainly wrong (2020-01-01).
const MIN_VALID_T: i64 = 1_577_836_800;
/// Accept timestamps up to this far in the server's future (clock skew).
const MAX_FUTURE_SKEW: i64 = 3600;
/// Upper bound on the days one series query may touch (~10 years).
const MAX_QUERY_DAYS: i64 = 3700;
/// Probe slots per node (1-based).
pub const MAX_PROBES: u8 = 4;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct IngestRequest {
    /// Echoed in the (signed) response so it can't be replayed to the gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    pub nodes: Vec<NodeBatch>,
    /// Pairing (see `pairing`): devices asking to join,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joins: Vec<String>,
    /// the gateway has no network key,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub need_key: bool,
    /// the network key sealed to the server (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodeBatch {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<serde_json::Value>,
    #[serde(default)]
    pub records: Vec<Record>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Record {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up: Option<u64>,
    #[serde(default)]
    pub temp: Option<f64>,
    #[serde(default)]
    pub hum: Option<f64>,
    /// A probe record (instead of temp/hum): slot (1-based) -> °C.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes: Option<BTreeMap<u8, Option<f64>>>,
    /// Air pressure, hPa (nodes with a BME280/BMP280).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub press: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InfoFile {
    pub last_seen: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeSummary {
    pub id: String,
    pub name: Option<String>,
    pub last_seq: Option<u64>,
    pub last_seen: Option<i64>,
    pub info: Option<serde_json::Value>,
    /// The newest reading, with or without values.
    pub latest: Option<Reading>,
    /// When the newest reading with a value was taken (last 3 days).
    pub last_value: Option<i64>,
    pub probes: Vec<ProbeSummary>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ProbeSummary {
    /// 1..=4
    pub slot: u8,
    pub name: Option<String>,
    /// ROM code ("28-0a1b2c3d4e5f") from the node's last INFO.
    pub rom: Option<String>,
    pub latest: Option<Reading>,
    pub last_value: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Reading {
    pub t: i64,
    pub temp: Option<f64>,
    pub hum: Option<f64>,
    /// hPa.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub press: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Series {
    /// Bucket width in seconds. Each `t` is the start of its bucket.
    pub step: i64,
    pub t: Vec<i64>,
    pub temp: Vec<Option<f64>>,
    pub hum: Vec<Option<f64>>,
    /// hPa; empty when the node has no pressure data in the range.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub press: Vec<Option<f64>>,
}

pub struct Store {
    root: PathBuf,
}

/// Node ids are the 6-byte MAC in lowercase hex. Validating this also guarantees
/// an id can never escape the data directory.
pub fn valid_node_id(id: &str) -> bool {
    id.len() == 12
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// UTC calendar day for an epoch timestamp, as YYYY-MM-DD.
pub fn day_name(t: i64) -> String {
    let d = time::OffsetDateTime::from_unix_timestamp(t.div_euclid(86_400) * 86_400)
        .map(|dt| dt.date())
        .unwrap_or(time::Date::MIN);
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

fn fmt_val(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{x:.2}"),
        _ => String::new(),
    }
}

fn parse_val(s: &str) -> Option<f64> {
    if s.is_empty() {
        None
    } else {
        s.parse().ok().filter(|x: &f64| x.is_finite())
    }
}

fn append_lines(path: &Path, lines: &str) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // If a previous write was torn (power loss), terminate the partial line so
    // it doesn't merge with the next record.
    let len = f.metadata()?.len();
    if len > 0 {
        use std::io::{Read, Seek, SeekFrom};
        let mut r = File::open(path)?;
        r.seek(SeekFrom::Start(len - 1))?;
        let mut last = [0u8; 1];
        r.read_exact(&mut last)?;
        if last[0] != b'\n' {
            f.write_all(b"\n")?;
        }
    }
    f.write_all(lines.as_bytes())?;
    f.sync_data()?;
    Ok(())
}

/// Write via temp file + rename so readers never see a partial file.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
        Ok(Self { root })
    }

    fn node_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    /// Where a series lives: the node itself, or one of its probes.
    fn series_dir(&self, id: &str, probe: Option<u8>) -> PathBuf {
        match probe {
            Some(n) => self.node_dir(id).join(format!("probe{n}")),
            None => self.node_dir(id),
        }
    }

    pub fn last_seq(&self, id: &str) -> Result<Option<u64>> {
        match fs::read_to_string(self.node_dir(id).join("last_seq")) {
            Ok(s) => Ok(Some(s.trim().parse().context("corrupt last_seq")?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn read_info(&self, id: &str) -> Option<InfoFile> {
        let s = fs::read_to_string(self.node_dir(id).join("info.json")).ok()?;
        serde_json::from_str(&s).ok()
    }

    /// Store one gateway request. Returns the per-node `last_seq` after the write
    /// (what the gateway turns into ACK frames). Callers must serialize calls.
    pub fn ingest(&self, req: &IngestRequest, now: i64) -> Result<BTreeMap<String, u64>> {
        for nb in &req.nodes {
            if !valid_node_id(&nb.id) {
                bail!("invalid node id {:?}", nb.id);
            }
        }
        let mut acks = BTreeMap::new();
        for nb in &req.nodes {
            if let Some(seq) = self.ingest_node(nb, now)? {
                acks.insert(nb.id.clone(), seq);
            }
        }
        Ok(acks)
    }

    fn ingest_node(&self, nb: &NodeBatch, now: i64) -> Result<Option<u64>> {
        let dir = self.node_dir(&nb.id);
        fs::create_dir_all(&dir)?;
        let prev = self.last_seq(&nb.id)?;
        let mut last = prev;

        // Group lines per destination file so each file is opened once. Keys
        // are paths relative to the node directory.
        let mut files: BTreeMap<String, String> = BTreeMap::new();
        for r in &nb.records {
            if last.is_some_and(|l| r.seq <= l) {
                continue; // duplicate (resend) or out of order
            }
            last = Some(r.seq);

            let valid_t =
                r.t.filter(|&t| (MIN_VALID_T..=now + MAX_FUTURE_SKEW).contains(&t));
            if valid_t.is_none()
                && let Some(t) = r.t
            {
                tracing::warn!(
                    node = nb.id,
                    seq = r.seq,
                    t,
                    "implausible timestamp, storing as untimed"
                );
            }
            // `vals`: the columns after the time.
            let mut add = |prefix: &str, vals: String| match valid_t {
                Some(t) => {
                    let line = format!("{t}\t{vals}\n");
                    files
                        .entry(format!("{prefix}{}.tsv", day_name(t)))
                        .or_default()
                        .push_str(&line);
                }
                None => {
                    let opt = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_default();
                    let line = format!(
                        "{}\t{}\t{}\t{vals}\n",
                        r.seq,
                        opt(r.boot.map(u64::from)),
                        opt(r.up)
                    );
                    files
                        .entry(format!("{prefix}untimed.tsv"))
                        .or_default()
                        .push_str(&line);
                }
            };
            let temp_hum = |temp: Option<f64>, hum: Option<f64>| {
                format!("{}\t{}", fmt_val(temp), fmt_val(hum))
            };
            match &r.probes {
                // Only values that exist: an empty slot or a failed read leaves a gap.
                Some(probes) => {
                    for (&slot, &temp) in probes {
                        if (1..=MAX_PROBES).contains(&slot) && temp.is_some() {
                            add(&format!("probe{slot}/"), temp_hum(temp, None));
                        }
                    }
                }
                // The pressure column only for nodes that measure it.
                None => match r.press {
                    Some(p) => add(
                        "",
                        format!("{}\t{}", temp_hum(r.temp, r.hum), fmt_val(Some(p))),
                    ),
                    None => add("", temp_hum(r.temp, r.hum)),
                },
            }
        }

        // Data first, then last_seq: a crash in between can only cause a
        // duplicate on resend, never a loss.
        for (name, lines) in &files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            append_lines(&path, lines)?;
        }
        if last != prev
            && let Some(l) = last
        {
            write_atomic(&dir.join("last_seq"), format!("{l}\n").as_bytes())?;
        }

        let mut info = self.read_info(&nb.id).unwrap_or_default();
        info.last_seen = now;
        if nb.info.is_some() {
            info.info = nb.info.clone();
        }
        write_atomic(
            &dir.join("info.json"),
            serde_json::to_string_pretty(&info)?.as_bytes(),
        )?;

        Ok(last)
    }

    /// For the log: the id and, if the node has one, its name; then a space.
    pub fn label(&self, id: &str) -> String {
        let name = valid_node_id(id)
            .then(|| fs::read_to_string(self.root.join(id).join("name")).ok())
            .flatten()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        match name {
            Some(n) => format!("{id} ({n}) "),
            None => format!("{id} "),
        }
    }

    pub fn list_nodes(&self) -> Result<Vec<NodeSummary>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_node_id(&id) || !entry.file_type()?.is_dir() {
                continue;
            }
            let name = fs::read_to_string(entry.path().join("name"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let info = self.read_info(&id);
            let probes = self.probes(&id, info.as_ref().and_then(|i| i.info.as_ref()))?;
            let (latest, last_value) = self.latest(&self.series_dir(&id, None))?;
            out.push(NodeSummary {
                probes,
                latest,
                last_value,
                last_seq: self.last_seq(&id).unwrap_or(None),
                last_seen: info.as_ref().map(|i| i.last_seen),
                info: info.and_then(|i| i.info),
                name,
                id,
            });
        }
        // Named nodes first (alphabetically), then unnamed ones by id.
        out.sort_by(|a, b| {
            let key = |n: &NodeSummary| {
                (
                    n.name.is_none(),
                    n.name.as_deref().unwrap_or("").to_lowercase(),
                )
            };
            key(a).cmp(&key(b)).then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    /// A node's probes: every slot with stored data, or named in its INFO.
    fn probes(&self, id: &str, info: Option<&serde_json::Value>) -> Result<Vec<ProbeSummary>> {
        let mut out = Vec::new();
        for slot in 1..=MAX_PROBES {
            let dir = self.series_dir(id, Some(slot));
            let rom = info
                .and_then(|i| i["probes"][slot.to_string()].as_str())
                .map(str::to_owned);
            if !dir.is_dir() && rom.is_none() {
                continue;
            }
            let name = fs::read_to_string(dir.join("name"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let (latest, last_value) = if dir.is_dir() {
                self.latest(&dir)?
            } else {
                (None, None)
            };
            out.push(ProbeSummary {
                slot,
                name,
                rom,
                latest,
                last_value,
            });
        }
        Ok(out)
    }

    fn day_files(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                n.len() == 14 && n.ends_with(".tsv") && n.as_bytes()[4] == b'-'
            })
            .collect();
        files.sort();
        Ok(files)
    }

    /// Most recent reading (by timestamp) of a series, and when the most
    /// recent one with a value was taken (looking back at most 3 day files).
    fn latest(&self, dir: &Path) -> Result<(Option<Reading>, Option<i64>)> {
        let mut latest: Option<Reading> = None;
        let mut with_value: Option<i64> = None;
        for path in self.day_files(dir)?.iter().rev().take(3) {
            let rows = read_day_file(path)?;
            if latest.is_none() {
                latest = rows.iter().copied().max_by_key(|r| r.t);
            }
            with_value = rows
                .iter()
                .filter(|r| r.temp.is_some() || r.hum.is_some() || r.press.is_some())
                .map(|r| r.t)
                .max();
            if with_value.is_some() {
                break;
            }
        }
        Ok((latest, with_value))
    }

    /// Readings of a node (`probe` None) or one of its probes in `[from, to)`,
    /// averaged into buckets so that there are at most `max_points` of them.
    /// Buckets are whole minutes and aligned to the epoch.
    pub fn series(
        &self,
        id: &str,
        probe: Option<u8>,
        from: i64,
        to: i64,
        max_points: usize,
    ) -> Result<Series> {
        if !valid_node_id(id) {
            bail!("invalid node id");
        }
        if probe.is_some_and(|p| !(1..=MAX_PROBES).contains(&p)) {
            bail!("probe must be 1..={MAX_PROBES}");
        }
        if to <= from {
            bail!("empty range");
        }
        let first_day = from.div_euclid(86_400);
        let last_day = (to - 1).div_euclid(86_400);
        if last_day - first_day > MAX_QUERY_DAYS {
            bail!("range too large");
        }
        let max_points = max_points.clamp(1, 20_000) as i64;
        let span = to - from;
        let step = ((span + max_points - 1) / max_points).max(60);
        let step = (step + 59) / 60 * 60;

        // bucket start -> [(sum, n) for temp, hum, press]
        let mut buckets: BTreeMap<i64, [(f64, u32); 3]> = BTreeMap::new();
        let mut add = |t: i64, i: usize, v: Option<f64>| {
            if let Some(v) = v
                && (from..to).contains(&t)
            {
                let b = &mut buckets.entry(t.div_euclid(step) * step).or_default()[i];
                b.0 += v;
                b.1 += 1;
            }
        };
        let dir = self.series_dir(id, probe);
        let mut has_press = false;
        for day in first_day..=last_day {
            let path = dir.join(format!("{}.tsv", day_name(day * 86_400)));
            if !path.exists() {
                continue;
            }
            for r in read_day_file(&path)? {
                has_press |= r.press.is_some();
                add(r.t, 0, r.temp);
                add(r.t, 1, r.hum);
                add(r.t, 2, r.press);
            }
        }
        let avg = |(sum, n): (f64, u32)| (n > 0).then(|| (sum / n as f64 * 100.0).round() / 100.0);
        let mut s = Series {
            step,
            t: vec![],
            temp: vec![],
            hum: vec![],
            press: vec![],
        };
        for (t, [temp, hum, press]) in buckets {
            s.t.push(t);
            s.temp.push(avg(temp));
            s.hum.push(avg(hum));
            if has_press {
                s.press.push(avg(press));
            }
        }
        Ok(s)
    }
}

fn read_day_file(path: &Path) -> Result<Vec<Reading>> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut out = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        let mut cols = line.split('\t');
        // Skip malformed lines (e.g. a torn final line after power loss).
        let Some(Ok(t)) = cols.next().map(str::parse::<i64>) else {
            continue;
        };
        let (Some(temp), Some(hum)) = (cols.next(), cols.next()) else {
            continue;
        };
        out.push(Reading {
            t,
            temp: parse_val(temp),
            hum: parse_val(hum),
            press: cols.next().and_then(parse_val),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "a1b2c3d4e5f6";
    // 2026-12-03T23:58:00Z
    const T0: i64 = 1_796_342_280;

    fn rec(seq: u64, t: i64, temp: f64) -> Record {
        Record {
            seq,
            t: Some(t),
            boot: None,
            up: None,
            temp: Some(temp),
            hum: Some(50.0),
            probes: None,
            press: None,
        }
    }

    fn batch(records: Vec<Record>) -> IngestRequest {
        IngestRequest {
            nonce: None,
            nodes: vec![NodeBatch {
                id: ID.into(),
                info: None,
                records,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn day_names() {
        assert_eq!(day_name(T0), "2026-12-03");
        assert_eq!(day_name(T0 + 120), "2026-12-04");
        assert_eq!(day_name(0), "1970-01-01");
    }

    #[test]
    fn splits_days_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let now = T0 + 1000;

        let acks = s
            .ingest(
                &batch(vec![
                    rec(1, T0, 20.0),
                    rec(2, T0 + 60, 20.5),
                    rec(3, T0 + 120, 21.0),
                ]),
                now,
            )
            .unwrap();
        assert_eq!(acks[ID], 3);

        // Resend overlapping batch: only seq 4 is new.
        let acks = s
            .ingest(
                &batch(vec![
                    rec(2, T0 + 60, 99.0),
                    rec(3, T0 + 120, 99.0),
                    rec(4, T0 + 180, 21.5),
                ]),
                now,
            )
            .unwrap();
        assert_eq!(acks[ID], 4);

        let d1 = fs::read_to_string(dir.path().join(ID).join("2026-12-03.tsv")).unwrap();
        let d2 = fs::read_to_string(dir.path().join(ID).join("2026-12-04.tsv")).unwrap();
        assert_eq!(
            d1,
            format!("{T0}\t20.00\t50.00\n{}\t20.50\t50.00\n", T0 + 60)
        );
        assert_eq!(
            d2,
            format!("{}\t21.00\t50.00\n{}\t21.50\t50.00\n", T0 + 120, T0 + 180)
        );
        assert_eq!(s.last_seq(ID).unwrap(), Some(4));
    }

    #[test]
    fn last_value_skips_empty_readings() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let empty = |seq, t| Record {
            temp: None,
            hum: None,
            ..rec(seq, t, 0.0)
        };
        // A value before midnight, then only empty readings (sensor gone),
        // into the next day's file.
        s.ingest(
            &batch(vec![
                rec(1, T0, 20.0),
                empty(2, T0 + 60),
                empty(3, T0 + 180),
            ]),
            T0 + 180,
        )
        .unwrap();
        let n = &s.list_nodes().unwrap()[0];
        assert_eq!(n.latest.unwrap().t, T0 + 180);
        assert_eq!(n.latest.unwrap().temp, None);
        assert_eq!(n.last_value, Some(T0), "found in the day before");
    }

    #[test]
    fn untimed_and_implausible() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let untimed = Record {
            seq: 1,
            t: None,
            boot: Some(7),
            up: Some(120),
            temp: Some(19.0),
            hum: None,
            probes: None,
            press: None,
        };
        let bogus = rec(2, 1000, 18.0);
        s.ingest(&batch(vec![untimed, bogus]), T0).unwrap();
        let u = fs::read_to_string(dir.path().join(ID).join("untimed.tsv")).unwrap();
        assert_eq!(u, "1\t7\t120\t19.00\t\n2\t\t\t18.00\t50.00\n");
    }

    #[test]
    fn rejects_bad_ids() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        for id in ["../etc", "A1B2C3D4E5F6", "a1b2", ""] {
            let req = IngestRequest {
                nonce: None,
                nodes: vec![NodeBatch {
                    id: id.into(),
                    info: None,
                    records: vec![],
                }],
                ..Default::default()
            };
            assert!(s.ingest(&req, T0).is_err(), "{id}");
        }
    }

    #[test]
    fn info_survives_batches_without_info() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let mut req = batch(vec![rec(1, T0, 20.0)]);
        req.nodes[0].info = Some(serde_json::json!({"fw": "0.1.0"}));
        s.ingest(&req, T0).unwrap();
        s.ingest(&batch(vec![rec(2, T0 + 60, 20.0)]), T0 + 60)
            .unwrap();
        fs::write(dir.path().join(ID).join("name"), "Kitchen\n").unwrap();

        let nodes = s.list_nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        let n = &nodes[0];
        assert_eq!(n.name.as_deref(), Some("Kitchen"));
        assert_eq!(n.last_seen, Some(T0 + 60));
        assert_eq!(n.info.as_ref().unwrap()["fw"], "0.1.0");
        assert_eq!(n.latest.unwrap().t, T0 + 60);
    }

    #[test]
    fn series_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let start = T0 - T0 % 3600;
        let recs = (0..120)
            .map(|i| {
                rec(
                    i + 1,
                    start + i as i64 * 60,
                    if i < 60 { 10.0 } else { 20.0 },
                )
            })
            .collect();
        s.ingest(&batch(recs), T0 + 86_400).unwrap();

        let raw = s.series(ID, None, start, start + 7200, 1000).unwrap();
        assert_eq!(raw.step, 60);
        assert_eq!(raw.t.len(), 120);

        let hourly = s.series(ID, None, start, start + 7200, 2).unwrap();
        assert_eq!(hourly.step, 3600);
        assert_eq!(hourly.t, vec![start, start + 3600]);
        assert_eq!(hourly.temp, vec![Some(10.0), Some(20.0)]);

        assert!(s.series("../x", None, 0, 1, 1).is_err());
    }

    #[test]
    fn probes_get_their_own_series() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        let probe = |seq, t: Option<i64>, p1: Option<f64>, p2: Option<f64>| Record {
            seq,
            t,
            boot: t.is_none().then_some(3),
            up: t.is_none().then_some(60),
            temp: None,
            hum: None,
            probes: Some(BTreeMap::from([(1, p1), (2, p2), (9, Some(1.0))])),
            press: None,
        };
        let mut req = batch(vec![
            rec(1, T0 - 60, 21.0),
            probe(2, Some(T0 - 60), Some(-18.06), None),
            rec(3, T0, 21.5),
            probe(4, Some(T0), Some(-18.0), Some(4.5)),
            probe(5, None, Some(-17.5), None),
        ]);
        req.nodes[0].info = Some(
            serde_json::json!({"caps": ["temp", "hum", "probes"], "probes": {"1": "28-0a1b2c3d4e5f", "3": "28-000000000003"}}),
        );
        assert_eq!(s.ingest(&req, T0 + 10).unwrap()[ID], 5);

        let node = dir.path().join(ID);
        assert_eq!(
            fs::read_to_string(node.join("2026-12-03.tsv")).unwrap(),
            format!("{}\t21.00\t50.00\n{T0}\t21.50\t50.00\n", T0 - 60)
        );
        let p1 = fs::read_to_string(node.join("probe1/2026-12-03.tsv")).unwrap();
        assert_eq!(p1, format!("{}\t-18.06\t\n{T0}\t-18.00\t\n", T0 - 60));
        assert_eq!(
            fs::read_to_string(node.join("probe2/2026-12-03.tsv")).unwrap(),
            format!("{T0}\t4.50\t\n")
        );
        assert_eq!(
            fs::read_to_string(node.join("probe1/untimed.tsv")).unwrap(),
            "5\t3\t60\t-17.50\t\n"
        );
        assert!(!node.join("probe9").exists(), "slot out of range ignored");

        fs::write(node.join("probe1/name"), "Freezer\n").unwrap();
        let n = &s.list_nodes().unwrap()[0];
        let slots: Vec<(u8, Option<&str>, Option<&str>)> = n
            .probes
            .iter()
            .map(|p| (p.slot, p.name.as_deref(), p.rom.as_deref()))
            .collect();
        assert_eq!(
            slots,
            vec![
                (1, Some("Freezer"), Some("28-0a1b2c3d4e5f")),
                (2, None, None),
                (3, None, Some("28-000000000003"))
            ]
        );
        assert_eq!(
            n.probes[0].latest,
            Some(Reading {
                t: T0,
                temp: Some(-18.0),
                hum: None,
                press: None
            })
        );
        assert_eq!(
            n.latest.unwrap().temp,
            Some(21.5),
            "node's own series unaffected"
        );

        let series = s.series(ID, Some(1), T0 - 120, T0 + 60, 100).unwrap();
        assert_eq!(series.temp, vec![Some(-18.06), Some(-18.0)]);
        assert!(s.series(ID, Some(5), T0, T0 + 60, 10).is_err());
    }

    #[test]
    fn pressure_is_a_fourth_column() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        // As the gateway writes them; a failed pressure read has no `press`.
        let body = format!(
            r#"{{"nodes":[{{"id":"{ID}","records":[
                {{"seq":2,"t":{t0},"temp":21.0,"hum":null,"press":1013.25}},
                {{"seq":4,"t":{t1},"temp":21.5,"hum":null}},
                {{"seq":6,"t":{t2},"temp":22.0,"hum":null,"press":1012.75}},
                {{"seq":8,"boot":3,"up":60,"temp":19.0,"hum":null,"press":1000.5}}]}}]}}"#,
            t0 = T0 - 120,
            t1 = T0 - 60,
            t2 = T0
        );
        let req: IngestRequest = serde_json::from_str(&body).unwrap();
        assert_eq!(s.ingest(&req, T0 + 10).unwrap()[ID], 8);

        let node = dir.path().join(ID);
        let day = fs::read_to_string(node.join("2026-12-03.tsv")).unwrap();
        assert_eq!(
            day,
            format!(
                "{}\t21.00\t\t1013.25\n{}\t21.50\t\n{T0}\t22.00\t\t1012.75\n",
                T0 - 120,
                T0 - 60
            )
        );
        assert_eq!(
            fs::read_to_string(node.join("untimed.tsv")).unwrap(),
            "8\t3\t60\t19.00\t\t1000.50\n"
        );

        let latest = s.list_nodes().unwrap()[0].latest.unwrap();
        assert_eq!(
            (latest.t, latest.temp, latest.press),
            (T0, Some(22.0), Some(1012.75))
        );

        let series = s.series(ID, None, T0 - 120, T0 + 60, 100).unwrap();
        assert_eq!(series.temp, vec![Some(21.0), Some(21.5), Some(22.0)]);
        assert_eq!(series.press, vec![Some(1013.25), None, Some(1012.75)]);
        // Days without pressure: no `press` in the API at all.
        let json =
            serde_json::to_value(s.series(ID, None, T0 + 60, T0 + 120, 10).unwrap()).unwrap();
        assert!(json.get("press").is_none());
    }

    #[test]
    fn tolerates_torn_lines() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path()).unwrap();
        s.ingest(&batch(vec![rec(1, T0, 20.0)]), T0).unwrap();
        let path = dir.path().join(ID).join("2026-12-03.tsv");
        append_lines(&path, "17963").unwrap();
        s.ingest(&batch(vec![rec(2, T0 + 30, 21.0)]), T0).unwrap();
        let series = s.series(ID, None, T0 - 60, T0 + 60, 100).unwrap();
        assert_eq!(series.t, vec![T0]); // both readings fall in the same minute
        assert_eq!(series.temp, vec![Some(20.5)]);
        assert!(fs::read_to_string(&path).unwrap().contains("17963\n"));
    }
}
