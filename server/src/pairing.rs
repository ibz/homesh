//! Who may join: approved gateways, devices waiting for approval, and the
//! network key backup. See DESIGN.md, "Pairing".
//!
//! Files in the secrets directory (never under the data directory, which a
//! read-only mirror may copy):
//!
//! ```text
//! server.key        the server's signing key (made on first start)
//! authorized_keys   approved gateway public keys, one per line (hex, then an optional label)
//! approved_nodes    devices approved to join that haven't joined yet, one id per line
//! net.key           the network key backup (hex), sent by the gateway
//! ```
//!
//! Waiting gateways and devices are kept in memory only: they ask again
//! every few seconds.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use homesh_common::pairing::NetKey;
use serde::Serialize;

/// Hide a waiting gateway or device not heard from for this long.
const PENDING_TTL: i64 = 120;
/// Say again in the log that something is still waiting, this often.
const REMIND_EVERY: i64 = 3600;

#[derive(Clone, Copy, Serialize)]
pub struct Seen {
    pub first: i64,
    pub last: i64,
    /// When the log last said it's waiting.
    #[serde(skip)]
    told: i64,
}

#[derive(Serialize)]
pub struct Waiting {
    pub id: String,
    #[serde(flatten)]
    pub seen: Seen,
}

#[derive(Serialize)]
pub struct PendingList {
    pub gateways: Vec<Waiting>,
    pub nodes: Vec<Waiting>,
}

#[derive(Default)]
pub struct Pairing {
    /// `None` in read-only mode: nothing is stored.
    dir: Option<PathBuf>,
    keys: Mutex<HashSet<[u8; 32]>>,
    gateways: Mutex<BTreeMap<String, Seen>>,
    nodes: Mutex<BTreeMap<String, Seen>>,
    approved: Mutex<BTreeSet<String>>,
    net_key: Mutex<Option<NetKey>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Something is waiting for approval. Returns `Some(for how long)` when the
/// log should say so: it just started waiting (or came back after it had
/// stopped asking), or an hour has passed since the log last said it.
fn note(map: &Mutex<BTreeMap<String, Seen>>, id: &str, now: i64) -> Option<i64> {
    let mut m = lock(map);
    let s = m.entry(id.to_owned()).or_insert(Seen {
        first: now,
        last: now,
        told: i64::MIN,
    });
    if now - s.last >= PENDING_TTL {
        *s = Seen {
            first: now,
            last: now,
            told: i64::MIN,
        };
    }
    s.last = now;
    (now.saturating_sub(s.told) >= REMIND_EVERY).then(|| {
        s.told = now;
        now - s.first
    })
}

/// `206ef16c3488` as `20:6e:f1:6c:34:88`, as the device's own log writes it.
fn mac(id: &str) -> String {
    id.as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

fn waiting_for(secs: i64) -> String {
    match secs / 60 {
        0 => String::new(),
        m if m < 120 => format!(" (for {m} min)"),
        m => format!(" (for {} h)", m / 60),
    }
}

/// Write a file only the owner can read.
fn write_private(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
}

impl Pairing {
    /// Load the state from `dir`, creating it if needed.
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let keys_path = dir.join("authorized_keys");
        let keys = if keys_path.exists() {
            load_keys(&keys_path)?
        } else {
            HashSet::new()
        };
        let approved = match std::fs::read_to_string(dir.join("approved_nodes")) {
            Ok(t) => t
                .lines()
                .map(str::trim)
                .filter(|l| crate::store::valid_node_id(l))
                .map(String::from)
                .collect(),
            Err(_) => BTreeSet::new(),
        };
        let net_key = match std::fs::read_to_string(dir.join("net.key")) {
            Ok(t) => Some(
                hex::decode(t.trim())
                    .ok()
                    .and_then(|b| b.try_into().ok())
                    .with_context(|| {
                        format!("{}: not a 16-byte hex key", dir.join("net.key").display())
                    })?,
            ),
            Err(_) => None,
        };
        Ok(Self {
            dir: Some(dir.to_owned()),
            keys: Mutex::new(keys),
            approved: Mutex::new(approved),
            net_key: Mutex::new(net_key),
            ..Default::default()
        })
    }

    fn dir(&self) -> Result<&Path> {
        self.dir.as_deref().context("read-only")
    }

    pub fn is_authorized(&self, key: &[u8; 32]) -> bool {
        lock(&self.keys).contains(key)
    }

    pub fn authorized_count(&self) -> usize {
        lock(&self.keys).len()
    }

    /// A correctly signed request from a gateway not approved yet.
    pub fn gateway_waiting(&self, key: &[u8; 32], now: i64) {
        let id = hex::encode(key);
        if let Some(since) = note(&self.gateways, &id, now) {
            tracing::warn!(
                "a gateway is waiting for approval on the dashboard{}: key {id}",
                waiting_for(since)
            );
        }
    }

    pub fn approve_gateway(&self, id: &str) -> Result<()> {
        let key: [u8; 32] = hex::decode(id)
            .ok()
            .and_then(|b| b.try_into().ok())
            .context("not a gateway key")?;
        VerifyingKey::from_bytes(&key).context("not a gateway key")?;
        let path = self.dir()?.join("authorized_keys");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        writeln!(
            f,
            "{id} approved {}",
            crate::store::day_name(crate::web::now())
        )?;
        lock(&self.keys).insert(key);
        lock(&self.gateways).remove(id);
        tracing::info!(key = id, "gateway approved");
        Ok(())
    }

    /// Devices asking to join, as a gateway reports them. Returns those
    /// approved; the others wait for approval.
    pub fn joins(&self, ids: &[String], now: i64) -> Vec<String> {
        let approved = lock(&self.approved);
        ids.iter()
            .filter(|id| crate::store::valid_node_id(id))
            .filter(|id| {
                let ok = approved.contains(*id);
                if !ok && let Some(since) = note(&self.nodes, id, now) {
                    tracing::warn!(
                        "device {} asks to join: approve it on the dashboard{}",
                        mac(id),
                        waiting_for(since)
                    );
                }
                ok
            })
            .cloned()
            .collect()
    }

    pub fn approve_node(&self, id: &str) -> Result<()> {
        anyhow::ensure!(crate::store::valid_node_id(id), "not a device id");
        let mut a = lock(&self.approved);
        a.insert(id.to_owned());
        self.save_approved(&a)?;
        lock(&self.nodes).remove(id);
        tracing::info!(node = id, "device approved to join");
        Ok(())
    }

    /// A device sent readings or INFO: it has joined, its approval is used up
    /// (if it ever asks again, it needs a new one).
    pub fn joined(&self, id: &str) {
        let mut a = lock(&self.approved);
        if a.remove(id) {
            tracing::info!(node = id, "device joined");
            if let Err(e) = self.save_approved(&a) {
                tracing::error!("{e:#}");
            }
        }
        lock(&self.nodes).remove(id);
    }

    fn save_approved(&self, a: &BTreeSet<String>) -> Result<()> {
        let text: String = a.iter().map(|id| format!("{id}\n")).collect();
        write_private(&self.dir()?.join("approved_nodes"), &text)
    }

    pub fn dismiss(&self, kind: &str, id: &str) {
        match kind {
            "gateway" => lock(&self.gateways).remove(id),
            _ => lock(&self.nodes).remove(id),
        };
    }

    pub fn pending(&self, now: i64) -> PendingList {
        let list = |m: &Mutex<BTreeMap<String, Seen>>| {
            let mut m = lock(m);
            m.retain(|_, s| now - s.last < PENDING_TTL);
            m.iter()
                .map(|(id, s)| Waiting {
                    id: id.clone(),
                    seen: *s,
                })
                .collect()
        };
        PendingList {
            gateways: list(&self.gateways),
            nodes: list(&self.nodes),
        }
    }

    pub fn net_key(&self) -> Option<NetKey> {
        *lock(&self.net_key)
    }

    /// The gateway's backup of the network key.
    pub fn set_net_key(&self, k: NetKey) -> Result<()> {
        let mut cur = lock(&self.net_key);
        if *cur == Some(k) {
            return Ok(());
        }
        if cur.is_some() {
            tracing::warn!(
                "the gateway's network key differs from the backup: replacing the backup"
            );
        }
        write_private(
            &self.dir()?.join("net.key"),
            &format!("{}\n", hex::encode(k)),
        )?;
        *cur = Some(k);
        tracing::info!("network key backed up");
        Ok(())
    }
}

/// Authorized keys file: one hex public key per line, optionally followed by a
/// label. `#` starts a comment.
pub fn load_keys(path: &Path) -> Result<HashSet<[u8; 32]>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut keys = HashSet::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some(hex_key) = line.split_whitespace().next() else {
            continue;
        };
        let bytes: [u8; 32] = hex::decode(hex_key)
            .ok()
            .and_then(|b| b.try_into().ok())
            .with_context(|| format!("{}:{}: not a 32-byte hex key", path.display(), i + 1))?;
        VerifyingKey::from_bytes(&bytes)
            .with_context(|| format!("{}:{}: invalid key", path.display(), i + 1))?;
        keys.insert(bytes);
    }
    Ok(keys)
}

/// The server's signing key from `dir/server.key`, made on first start.
pub fn server_key(dir: &Path) -> Result<SigningKey> {
    let path = dir.join("server.key");
    if !path.exists() {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
        std::fs::create_dir_all(dir)?;
        write_private(&path, &format!("{}\n", hex::encode(secret)))?;
        tracing::info!(path = %path.display(), "made a new server key");
    }
    crate::load_signing_key(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_when_waiting_and_reminds_hourly() {
        let m = Mutex::new(BTreeMap::new());
        assert_eq!(note(&m, "a", 1000), Some(0), "new: say it");
        assert_eq!(note(&m, "a", 1010), None, "asking again: quiet");
        // Keeps asking every 10 s for an hour: reminded once, an hour after.
        let mut reminders = Vec::new();
        for t in (1020..=1000 + REMIND_EVERY + 5).step_by(10) {
            if let Some(since) = note(&m, "a", t) {
                reminders.push(since);
            }
        }
        assert_eq!(reminders, [REMIND_EVERY]);
        // Stopped asking (unplugged), then asks again: new again.
        assert_eq!(
            note(&m, "a", 1000 + REMIND_EVERY + 5 + PENDING_TTL),
            Some(0)
        );
        assert_eq!(mac("206ef16c3488"), "20:6e:f1:6c:34:88");
        assert_eq!(waiting_for(0), "");
        assert_eq!(waiting_for(3600), " (for 60 min)");
        assert_eq!(waiting_for(3 * 3600), " (for 3 h)");
    }

    #[test]
    fn approvals_persist() {
        let dir = tempfile::tempdir().unwrap();
        let p = Pairing::open(dir.path()).unwrap();
        let gw = hex::encode(
            SigningKey::from_bytes(&[7u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        let gw_key: [u8; 32] = hex::decode(&gw).unwrap().try_into().unwrap();
        p.gateway_waiting(&gw_key, 100);
        assert_eq!(p.pending(110).gateways.len(), 1);
        p.approve_gateway(&gw).unwrap();
        assert!(p.is_authorized(&gw_key));
        assert!(p.pending(110).gateways.is_empty());

        let ids = vec!["a1b2c3d4e5f6".to_string(), "010203040506".to_string()];
        assert!(p.joins(&ids, 100).is_empty());
        assert_eq!(p.pending(110).nodes.len(), 2);
        assert!(
            p.pending(100 + PENDING_TTL).nodes.is_empty(),
            "forgotten when no longer asking"
        );
        p.approve_node("a1b2c3d4e5f6").unwrap();
        p.set_net_key([5; 16]).unwrap();

        let p = Pairing::open(dir.path()).unwrap();
        assert!(p.is_authorized(&gw_key), "authorized_keys");
        assert_eq!(
            p.joins(&ids, 200),
            vec!["a1b2c3d4e5f6".to_string()],
            "approved_nodes"
        );
        assert_eq!(p.net_key(), Some([5; 16]), "net.key");
        p.joined("a1b2c3d4e5f6");
        assert!(
            Pairing::open(dir.path())
                .unwrap()
                .joins(&ids, 300)
                .is_empty(),
            "approval used up"
        );
    }

    #[test]
    fn keys_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("keys");
        let pk = hex::encode(
            SigningKey::from_bytes(&[7u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        std::fs::write(&p, format!("# gateways\n{pk} living-room\n\n")).unwrap();
        assert_eq!(load_keys(&p).unwrap().len(), 1);
        std::fs::write(&p, "nothex\n").unwrap();
        assert!(load_keys(&p).is_err());
    }

    #[test]
    fn server_key_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = server_key(dir.path()).unwrap();
        let b = server_key(dir.path()).unwrap();
        assert_eq!(a.to_bytes(), b.to_bytes());
    }
}
