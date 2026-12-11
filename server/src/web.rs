//! HTTP API. See DESIGN.md, "Server ↔ gateway protocol" and "Server HTTP API".
//!
//! Gateway requests are signed with a gateway key (checked against the
//! authorized keys); responses to the gateway are signed with the server key
//! and echo the gateway's nonce, so nobody on the network can pose as the
//! server (e.g. to fake acknowledgements).
//!
//! A correctly signed request from an unknown gateway gets 403 and waits on
//! the dashboard for approval (`/api/pending`, `/api/approve`), as do devices
//! asking to join. See DESIGN.md, "Pairing".

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::pairing::Pairing;
use crate::store::{IngestRequest, Store};

const INDEX_HTML: &str = include_str!("../static/index.html");

pub const KEY_HEADER: &str = "x-homesh-key";
pub const SIG_HEADER: &str = "x-homesh-signature";
/// The server's public key, on every signed response: the gateway pins it the
/// first time.
pub const SERVER_KEY_HEADER: &str = "x-homesh-server-key";

pub struct AppState {
    pub store: Store,
    /// Approved gateways, devices waiting to join, the network key backup.
    /// Empty in read-only mode.
    pub pairing: Pairing,
    /// Signs responses to the gateway. `None` in read-only mode.
    pub server_key: Option<SigningKey>,
    /// Serializes writes: one writer at a time keeps last_seq consistent.
    pub write_lock: Mutex<()>,
    pub read_only: bool,
    /// USB-serial ports waiting for "Try it" (see `usb.rs`).
    pub usb: Arc<crate::usb::Panel>,
    /// Nodes going quiet and coming back, for the log.
    pub watch: crate::watch::Watch,
}

impl AppState {
    pub fn new(
        store: Store,
        pairing: Pairing,
        server_key: Option<SigningKey>,
        read_only: bool,
        usb: Arc<crate::usb::Panel>,
    ) -> Self {
        Self {
            store,
            pairing,
            server_key,
            write_lock: Mutex::new(()),
            read_only,
            usb,
            watch: Default::default(),
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn router(state: Arc<AppState>) -> Router {
    let mut r = Router::new()
        .route("/", get(index))
        .route("/api/nodes", get(nodes))
        .route("/api/series", get(series));
    if !state.read_only {
        r = r
            .route("/ingest", post(ingest))
            .route("/api/pending", get(pending))
            .route("/api/approve", post(approve))
            .route("/api/dismiss", post(dismiss))
            .route("/api/usb/try", post(usb_try));
    }
    r.with_state(state)
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::error!("{e:#}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
}

fn bad_request(e: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-cache")], Html(INDEX_HTML))
}

/// Check that `message` was signed by an approved gateway. A good signature
/// from an unknown key puts that gateway on the dashboard for approval.
fn verify(state: &AppState, headers: &HeaderMap, message: &[u8]) -> Result<[u8; 32], ApiError> {
    let unauthorized = |m: &str| ApiError(StatusCode::UNAUTHORIZED, m.into());
    let get_hex = |name: &str| -> Option<Vec<u8>> {
        hex::decode(headers.get(name)?.to_str().ok()?.trim()).ok()
    };

    let key: [u8; 32] = get_hex(KEY_HEADER)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| unauthorized("missing or malformed key header"))?;
    let sig = get_hex(SIG_HEADER)
        .and_then(|b| Signature::from_slice(&b).ok())
        .ok_or_else(|| unauthorized("missing or malformed signature header"))?;
    let vk = VerifyingKey::from_bytes(&key).map_err(|_| unauthorized("invalid key"))?;
    vk.verify_strict(message, &sig)
        .map_err(|_| unauthorized("bad signature"))?;
    if !state.pairing.is_authorized(&key) {
        state.pairing.gateway_waiting(&key, now());
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "gateway not approved yet: approve it on the dashboard".into(),
        ));
    }
    Ok(key)
}

/// JSON response with the server's signature over the exact body bytes.
fn signed_json(state: &AppState, value: &impl Serialize) -> Result<Response, ApiError> {
    let body = serde_json::to_vec(value).map_err(internal)?;
    let key = state
        .server_key
        .as_ref()
        .ok_or_else(|| internal("no server key"))?;
    let sig = hex::encode(key.sign(&body).to_bytes());
    let mut res = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response();
    res.headers_mut()
        .insert(SIG_HEADER, HeaderValue::from_str(&sig).map_err(internal)?);
    let pk = hex::encode(key.verifying_key().to_bytes());
    res.headers_mut().insert(
        SERVER_KEY_HEADER,
        HeaderValue::from_str(&pk).map_err(internal)?,
    );
    Ok(res)
}

#[derive(Serialize, Deserialize, Debug)]
pub struct IngestResponse {
    pub time: i64,
    pub acks: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    /// Devices from the request's `joins` that are approved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved: Vec<String>,
    /// Whether the server holds the network key backup.
    #[serde(default)]
    pub has_key: bool,
    /// The backup, sealed to the gateway (when it asked with `need_key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_key: Option<String>,
}

async fn ingest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let gateway = verify(&state, &headers, &body)?;
    let req: IngestRequest =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("bad json: {e}")))?;
    let nonce = req.nonce.clone();
    let server_key = state
        .server_key
        .as_ref()
        .ok_or_else(|| internal("no server key"))?;

    // Pairing: the network key backup, and devices asking to join.
    if let Some(b) = &req.backup {
        let sealed =
            homesh_common::pairing::sealed_from_hex(b).ok_or_else(|| bad_request("bad backup"))?;
        let k = homesh_common::pairing::open(&server_key.to_scalar_bytes(), &sealed)
            .ok_or_else(|| bad_request("backup doesn't open"))?;
        state.pairing.set_net_key(k).map_err(internal)?;
    }
    let net_key = match (req.need_key, state.pairing.net_key()) {
        (true, Some(k)) => {
            let to = VerifyingKey::from_bytes(&gateway)
                .map_err(internal)?
                .to_montgomery()
                .to_bytes();
            let mut eph = [0u8; 32];
            getrandom::fill(&mut eph).map_err(internal)?;
            let sealed =
                homesh_common::pairing::seal(&eph, &to, &k).ok_or_else(|| internal("seal"))?;
            tracing::info!("sending the network key backup to the gateway");
            Some(hex::encode(sealed))
        }
        _ => None,
    };
    let approved = state.pairing.joins(&req.joins, now());
    for n in &req.nodes {
        if n.info.is_some() || !n.records.is_empty() {
            state.pairing.joined(&n.id);
        }
    }

    // For the log of what nodes send (watch.rs).
    let batches: Vec<(String, crate::watch::Batch)> = req
        .nodes
        .iter()
        .filter(|n| n.info.is_some() || !n.records.is_empty())
        .map(|n| {
            let has_value = |r: &&crate::store::Record| {
                r.temp.is_some()
                    || r.hum.is_some()
                    || r.press.is_some()
                    || r.probes
                        .as_ref()
                        .is_some_and(|p| p.values().any(Option::is_some))
            };
            let b = crate::watch::Batch {
                readings: n.records.len(),
                newest: n.records.iter().filter_map(|r| r.t).max(),
                newest_value: n.records.iter().filter(has_value).filter_map(|r| r.t).max(),
                // The gateway's own entry (0 hops) sends info without readings
                // when it has no sensors: that's normal.
                info: n
                    .info
                    .as_ref()
                    .is_some_and(|i| i["hops"].as_u64() != Some(0)),
            };
            (n.id.clone(), b)
        })
        .collect();
    let st = state.clone();
    let acks = tokio::task::spawn_blocking(move || {
        let _guard = st.write_lock.lock().unwrap_or_else(|p| p.into_inner());
        st.store.ingest(&req, now())
    })
    .await
    .map_err(internal)?
    .map_err(|e| {
        let msg = format!("{e:#}");
        if msg.starts_with("invalid node id") {
            bad_request(msg)
        } else {
            internal(msg)
        }
    })?;

    let t = now();
    for (id, b) in batches {
        for msg in state.watch.heard(&id, b, t) {
            tracing::info!("node {}{msg}", state.store.label(&id));
        }
    }

    let has_key = state.pairing.net_key().is_some();
    signed_json(
        &state,
        &IngestResponse {
            time: now(),
            acks,
            nonce,
            approved,
            has_key,
            net_key,
        },
    )
}

#[derive(Serialize)]
struct Pending {
    #[serde(flatten)]
    pairing: crate::pairing::PendingList,
    /// USB-serial ports that might be a gateway board.
    usb: Vec<crate::usb::Offer>,
}

async fn pending(State(state): State<Arc<AppState>>) -> Json<Pending> {
    Json(Pending {
        pairing: state.pairing.pending(now()),
        usb: state.usb.list(),
    })
}

#[derive(Deserialize)]
struct UsbTry {
    port: String,
}

/// "Try it" on a USB-serial port: greet it once. JSON only, as `approve`.
async fn usb_try(
    State(state): State<Arc<AppState>>,
    Json(t): Json<UsbTry>,
) -> Result<Response, ApiError> {
    state.usb.try_port(&t.port).map_err(bad_request)?;
    Ok(Json(serde_json::json!({ "ok": true })).into_response())
}

#[derive(Deserialize)]
struct Approval {
    /// "gateway" or "node".
    kind: String,
    id: String,
}

/// Approve a waiting gateway or device. JSON only, so a page on another
/// site can't post it (a cross-site form can't send `application/json`).
async fn approve(
    State(state): State<Arc<AppState>>,
    Json(a): Json<Approval>,
) -> Result<Response, ApiError> {
    let r = match a.kind.as_str() {
        "gateway" => state.pairing.approve_gateway(&a.id),
        "node" => state.pairing.approve_node(&a.id),
        _ => return Err(bad_request("kind must be gateway or node")),
    };
    r.map_err(bad_request)?;
    Ok(Json(serde_json::json!({ "ok": true })).into_response())
}

async fn dismiss(
    State(state): State<Arc<AppState>>,
    Json(a): Json<Approval>,
) -> Json<serde_json::Value> {
    match a.kind.as_str() {
        "usb" => state.usb.dismiss(&a.id),
        _ => state.pairing.dismiss(&a.kind, &a.id),
    }
    Json(serde_json::json!({ "ok": true }))
}

async fn nodes(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let read_only = state.read_only;
    let list = tokio::task::spawn_blocking(move || state.store.list_nodes())
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(
        Json(serde_json::json!({ "time": now(), "read_only": read_only, "nodes": list }))
            .into_response(),
    )
}

#[derive(Deserialize)]
struct SeriesQuery {
    node: String,
    /// A probe's slot (1..4); omitted for the node's own sensor.
    probe: Option<u8>,
    from: i64,
    to: Option<i64>,
    points: Option<usize>,
}

async fn series(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SeriesQuery>,
) -> Result<Response, ApiError> {
    if !crate::store::valid_node_id(&q.node) {
        return Err(bad_request("invalid node id"));
    }
    let to = q.to.unwrap_or_else(now);
    if to <= q.from {
        return Err(bad_request("to must be after from"));
    }
    let s = tokio::task::spawn_blocking(move || {
        state
            .store
            .series(&q.node, q.probe, q.from, to, q.points.unwrap_or(1500))
    })
    .await
    .map_err(internal)?
    .map_err(bad_request)?;
    Ok(Json(s).into_response())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    pub(crate) const SERVER_SECRET: [u8; 32] = [3u8; 32];
    const NONCE: &str = "000102030405060708090a0b0c0d0e0f";

    pub(crate) fn setup(read_only: bool) -> (tempfile::TempDir, Router, SigningKey) {
        let dir = tempfile::tempdir().unwrap();
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pairing = if read_only {
            Pairing::default()
        } else {
            let p = Pairing::open(&dir.path().join("secrets")).unwrap();
            p.approve_gateway(&hex::encode(sk.verifying_key().to_bytes()))
                .unwrap();
            p
        };
        let state = Arc::new(AppState::new(
            Store::new(dir.path().join("data")).unwrap(),
            pairing,
            (!read_only).then(|| SigningKey::from_bytes(&SERVER_SECRET)),
            read_only,
            Default::default(),
        ));
        (dir, router(state), sk)
    }

    fn signed(sk: &SigningKey, body: &str) -> Request<Body> {
        Request::post("/ingest")
            .header(KEY_HEADER, hex::encode(sk.verifying_key().to_bytes()))
            .header(SIG_HEADER, hex::encode(sk.sign(body.as_bytes()).to_bytes()))
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    /// Body text of a response, after checking the server's signature on it.
    async fn verified_text(res: Response) -> String {
        assert_eq!(res.status(), StatusCode::OK);
        let sig = hex::decode(res.headers()[SIG_HEADER].to_str().unwrap()).unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let vk = SigningKey::from_bytes(&SERVER_SECRET).verifying_key();
        vk.verify_strict(&bytes, &Signature::from_slice(&sig).unwrap())
            .expect("server signature");
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn body(t: i64) -> String {
        format!(
            r#"{{"nonce":"{NONCE}","nodes":[{{"id":"a1b2c3d4e5f6","records":[{{"seq":5,"t":{t},"temp":21.5,"hum":40}}]}}]}}"#
        )
    }

    #[tokio::test]
    async fn ingest_signed_both_ways() {
        let (_dir, app, sk) = setup(false);
        let res = app.oneshot(signed(&sk, &body(now() - 60))).await.unwrap();
        let r: IngestResponse = serde_json::from_str(&verified_text(res).await).unwrap();
        assert_eq!(r.acks["a1b2c3d4e5f6"], 5);
        assert_eq!(r.nonce.as_deref(), Some(NONCE));
        assert!((r.time - now()).abs() < 5);
    }

    #[tokio::test]
    async fn ingest_rejects_tampered_and_unknown() {
        let (_dir, app, sk) = setup(false);
        let mut req = signed(&sk, &body(now()));
        *req.body_mut() = Body::from(body(now() - 1));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        assert_eq!(
            app.clone()
                .oneshot(signed(&stranger, &body(now())))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        let unsigned = Request::post("/ingest")
            .body(Body::from(body(now())))
            .unwrap();
        assert_eq!(
            app.oneshot(unsigned).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn read_only_has_no_writes() {
        let (_dir, app, sk) = setup(true);
        let res = app
            .clone()
            .oneshot(signed(&sk, &body(now())))
            .await
            .unwrap();
        assert!(res.status().is_client_error());
        let res = app
            .oneshot(Request::get("/api/nodes").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["read_only"], true);
    }

    /// The gateway firmware's JSON writer and response parser (homesh-common)
    /// against the real server.
    #[tokio::test]
    async fn gateway_json_roundtrip() {
        use homesh_common::frame::{Data, DataRecord, Info, Values, caps};
        use homesh_common::ingest::{IngestWriter, parse_nonce, parse_response};

        let (dir, app, sk) = setup(false);
        let t = now() - 120;
        let info = Info {
            fw: [0, 1, 0],
            caps: caps::TEMP | caps::HUM | caps::PRESS | caps::PROBES,
            hops: 1,
            parent: [0xab; 6],
            rssi: -60,
            uptime: 7,
            probes: [
                None,
                Some([0x28, 0x5f, 0x4e, 0x3d, 0x2c, 0x1b, 0x0a, 0]),
                None,
                None,
            ],
        };
        let main = |temp, hum| Values::Main {
            temp,
            hum,
            press: None,
        };
        let mut timed = Data {
            untimed: false,
            boot: 0,
            records: Default::default(),
        };
        timed
            .records
            .push(DataRecord {
                seq: 5,
                time: t as u32,
                values: main(Some(-5), Some(4520)),
            })
            .unwrap();
        let probes = Values::Probes {
            temps: [None, Some(-1806), None, None],
        };
        timed
            .records
            .push(DataRecord {
                seq: 6,
                time: t as u32,
                values: probes,
            })
            .unwrap();
        timed
            .records
            .push(DataRecord {
                seq: 7,
                time: t as u32 + 60,
                values: main(None, None),
            })
            .unwrap();
        let with_press = Values::Main {
            temp: Some(2140),
            hum: None,
            press: Some(101_325),
        };
        timed
            .records
            .push(DataRecord {
                seq: 9,
                time: t as u32 + 120,
                values: with_press,
            })
            .unwrap();
        let mut untimed = Data {
            untimed: true,
            boot: 3,
            records: Default::default(),
        };
        untimed
            .records
            .push(DataRecord {
                seq: 2,
                time: 120,
                values: main(Some(2153), Some(10000)),
            })
            .unwrap();

        let id = [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6];
        let nonce = [0x5a; 16];
        let mut w = IngestWriter::new(String::new(), &nonce).unwrap();
        w.node(&id, Some(&info), [&untimed, &timed]).unwrap();
        w.node(&[2, 0, 0, 0, 0, 9], None, []).unwrap();
        let body = w.finish().unwrap();

        let text = verified_text(app.oneshot(signed(&sk, &body)).await.unwrap()).await;
        assert_eq!(parse_nonce(&text), Some(nonce));
        let mut acks = vec![];
        let time = parse_response(&text, |a, s| acks.push((a, s))).unwrap();
        assert!((time - now()).abs() < 5);
        assert_eq!(acks, vec![(id, 9)], "node without records has no ack");

        let node = dir.path().join("data").join("a1b2c3d4e5f6");
        assert_eq!(
            std::fs::read_to_string(node.join("untimed.tsv")).unwrap(),
            "2\t3\t120\t21.53\t100.00\n"
        );
        let day = std::fs::read_to_string(node.join(format!("{}.tsv", crate::store::day_name(t))))
            .unwrap();
        assert!(day.starts_with(&format!("{t}\t-0.05\t45.20\n")), "{day}");
        let info_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(node.join("info.json")).unwrap())
                .unwrap();
        assert_eq!(info_json["info"]["fw"], "0.1.0");
        assert_eq!(info_json["info"]["probes"]["2"], "28-0a1b2c3d4e5f");
        let probe = std::fs::read_to_string(
            node.join("probe2")
                .join(format!("{}.tsv", crate::store::day_name(t))),
        )
        .unwrap();
        assert_eq!(probe, format!("{t}\t-18.06\t\n"));
        assert!(!node.join("probe1").exists(), "empty slot writes nothing");
        let day =
            std::fs::read_to_string(node.join(format!("{}.tsv", crate::store::day_name(t + 120))))
                .unwrap();
        assert!(
            day.ends_with(&format!("{}\t21.40\t\t1013.25\n", t + 120)),
            "{day}"
        );
        assert_eq!(
            info_json["info"]["caps"],
            serde_json::json!(["temp", "hum", "press", "probes"])
        );
    }

    async fn json(res: Response) -> serde_json::Value {
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    fn approve_req(kind: &str, id: &str) -> Request<Body> {
        Request::post("/api/approve")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({ "kind": kind, "id": id }).to_string(),
            ))
            .unwrap()
    }

    /// A new gateway: waits, approved on the dashboard, then accepted.
    #[tokio::test]
    async fn gateway_approval() {
        let (_dir, app, _) = setup(false);
        let gw = SigningKey::from_bytes(&[9u8; 32]);
        let id = hex::encode(gw.verifying_key().to_bytes());
        assert_eq!(
            app.clone()
                .oneshot(signed(&gw, &body(now())))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let p = json(
            app.clone()
                .oneshot(Request::get("/api/pending").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(p["gateways"][0]["id"], id);

        let form = Request::post("/api/approve")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("kind=gateway&id={id}")))
            .unwrap();
        assert!(
            app.clone()
                .oneshot(form)
                .await
                .unwrap()
                .status()
                .is_client_error(),
            "JSON only"
        );

        assert_eq!(
            app.clone()
                .oneshot(approve_req("gateway", &id))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let res = app.oneshot(signed(&gw, &body(now()))).await.unwrap();
        assert_eq!(
            res.headers()[SERVER_KEY_HEADER],
            hex::encode(
                SigningKey::from_bytes(&SERVER_SECRET)
                    .verifying_key()
                    .to_bytes()
            )
        );
        verified_text(res).await;
    }

    /// The firmware's side (homesh-common) of pairing against the server:
    /// key backup and restore, a device asking to join and approved.
    #[tokio::test]
    async fn pairing_roundtrip() {
        use homesh_common::ingest::{
            Extra, IngestWriter, parse_approved, parse_has_key, parse_net_key,
        };
        use homesh_common::pairing;

        let (_dir, app, sk) = setup(false);
        let post = |extra: Extra| {
            let w = IngestWriter::new(String::new(), &[0x5a; 16]).unwrap();
            signed(&sk, &w.finish_with(&extra).unwrap())
        };
        // A new gateway asks for the key: there is no backup yet.
        let t = verified_text(
            app.clone()
                .oneshot(post(Extra {
                    need_key: true,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        )
        .await;
        assert!(!parse_has_key(&t));
        assert_eq!(parse_net_key(&t), None);
        // It makes one and backs it up, sealed to the server.
        let net = [0x42; 16];
        let server = SigningKey::from_bytes(&SERVER_SECRET)
            .verifying_key()
            .to_montgomery()
            .to_bytes();
        let backup = pairing::seal(&[1; 32], &server, &net).unwrap();
        let t = verified_text(
            app.clone()
                .oneshot(post(Extra {
                    backup: Some(&backup),
                    ..Default::default()
                }))
                .await
                .unwrap(),
        )
        .await;
        assert!(parse_has_key(&t));
        // A replacement gateway (same key here) gets it back, sealed to itself.
        let t = verified_text(
            app.clone()
                .oneshot(post(Extra {
                    need_key: true,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            pairing::open(&sk.to_scalar_bytes(), &parse_net_key(&t).unwrap()),
            Some(net)
        );

        // A device asks to join: waits until approved.
        let dev = [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6];
        let joins = [dev];
        let t = verified_text(
            app.clone()
                .oneshot(post(Extra {
                    joins: &joins,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        )
        .await;
        parse_approved(&t, |_| panic!("not approved yet"));
        let p = json(
            app.clone()
                .oneshot(Request::get("/api/pending").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(p["nodes"][0]["id"], "a1b2c3d4e5f6");
        assert_eq!(
            app.clone()
                .oneshot(approve_req("node", "a1b2c3d4e5f6"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let t = verified_text(
            app.clone()
                .oneshot(post(Extra {
                    joins: &joins,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        )
        .await;
        let mut got = vec![];
        parse_approved(&t, |a| got.push(a));
        assert_eq!(got, vec![dev]);
    }
}
