//! The node role: join the radio tree, relay for others, and deliver this
//! device's readings to the gateway. See DESIGN.md, "Topology" and "Delivery".

use core::cell::Cell;

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Ticker, Timer};
use esp_hal::rng::Rng;
use esp_println::println;
use homesh_common::entry::Payload;
use homesh_common::frame::plain::Plain;
use homesh_common::frame::{Ack, Addr, BROADCAST, Beacon, Data, GATEWAY, Info, JoinOk, JoinReq, Kind, MAX_PAYLOAD};
use homesh_common::pairing;
use homesh_common::time::{Anchor, Anchors};
use homesh_common::tree::{Outcome, Parent, Routes, Tree};
use homesh_common::uplink;
use log::{error, info, warn};

use crate::{fw_version, keystore};
use crate::radio::{Incoming, Radio};
use crate::sensing::{self, SharedLog, uptime};
use crate::util::Mac;


/// Radio housekeeping period: retries, sending queued readings.
const RADIO_TICK: Duration = Duration::from_secs(5);
/// INFO until the first ACK, then periodically.
const INFO_RETRY: Duration = Duration::from_secs(30);
const INFO_PERIOD: Duration = Duration::from_secs(600);
/// Resend unacknowledged readings after this long.
const ACK_TIMEOUT: Duration = Duration::from_secs(20);
/// Frames per burst (18 readings each).
const BURST: usize = 4;
/// Write a fresh time anchor this often while synced (limits drift).
const ANCHOR_PERIOD: Duration = Duration::from_secs(3600);
/// Re-broadcast a new round after a random delay up to this, so neighbours
/// don't all transmit at once.
const BEACON_JITTER_MS: u32 = 800;
/// Downward routes kept (one per descendant).
const ROUTES: usize = 128;
/// What the console shows about the network.
#[derive(Clone, Copy, Default)]
struct NetStatus {
    parent: Option<Parent>,
    /// `None`: not heard from the server yet; `Some(None)`: server has nothing.
    acked: Option<Option<u32>>,
    synced: bool,
    routes: usize,
    relayed: u32,
}

static NET: BlockingMutex<CriticalSectionRawMutex, Cell<NetStatus>> =
    BlockingMutex::new(Cell::new(NetStatus { parent: None, acked: None, synced: false, routes: 0, relayed: 0 }));

// ---- radio -----------------------------------------------------------------------

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

async fn at(t: Option<Instant>) {
    match t {
        Some(t) => Timer::at(t).await,
        None => core::future::pending().await,
    }
}

async fn send_info(radio: &mut Radio, parent: &Parent) {
    let (caps, probes) = sensing::caps_and_probes();
    let i = Info {
        fw: fw_version(),
        caps,
        hops: parent.hops.saturating_add(1),
        parent: parent.mac,
        rssi: parent.rssi,
        uptime: uptime(),
        probes,
    };
    let mut p = [0u8; MAX_PAYLOAD];
    let n = i.encode(&mut p);
    if let Err(e) = radio.send(&parent.mac, Kind::Info, GATEWAY, &p[..n]).await {
        warn!("info send: {e:?}");
    }
}

#[embassy_executor::task]
pub async fn radio_task(mut radio: Radio, log: &'static SharedLog, mut anchors: Anchors<32>, boot: u16) {
    let me = radio.me();
    let rng = Rng::new();
    let mut tree = Tree::new(me);
    let mut routes = Routes::<ROUTES>::default();
    let mut st = NetStatus::default();
    let mut inflight_until: Option<Instant> = None;
    let mut last_info: Option<Instant> = None;
    // The gateway and its boot our `st.acked` came through.
    let mut acked_root: Option<(Addr, u16)> = None;
    let mut anchored_at: Option<Instant> = None;
    // Time from the parent's last beacon: (when received, epoch then).
    let mut clock: Option<(Instant, u32)> = None;
    let mut beacon_at: Option<Instant> = None;
    let mut tick = Ticker::every(RADIO_TICK);

    loop {
        match select3(radio.recv(), tick.next(), at(beacon_at)).await {
            Either3::First(Incoming::Local(rx)) => match rx.header.kind {
                Kind::Beacon => {
                    let Some(b) = Beacon::decode(&rx.payload) else { continue };
                    let before = tree.parent().map(|p| p.mac);
                    let outcome = tree.on_beacon(rx.link, rx.rssi, &b, now_ms());
                    if let Some(p) = tree.parent()
                        && before != Some(p.mac)
                    {
                        info!("parent {} ({} hops, {} dBm, path cost {})", Mac(&p.mac), p.hops, p.rssi, p.cost);
                    }
                    // Another gateway, or the same one rebooted: what we know
                    // about the server may not hold (a test gateway ACKs
                    // without one), so ask again before sending.
                    if let (Some(p), Some(r)) = (tree.parent(), acked_root)
                        && (p.round.root, p.round.boot) != r
                    {
                        info!("gateway changed: asking what the server has");
                        st.acked = None;
                        acked_root = None;
                        inflight_until = None;
                        last_info = None;
                    }
                    if outcome != Outcome::NewRound {
                        continue;
                    }
                    // Pass the round on, after a little random delay.
                    beacon_at = Some(Instant::now() + Duration::from_millis((rng.random() % BEACON_JITTER_MS) as u64 + 20));
                    if b.epoch == 0 {
                        continue;
                    }
                    clock = Some((Instant::now(), b.epoch));
                    if anchored_at.is_none_or(|t| Instant::now() - t >= ANCHOR_PERIOD) {
                        let up = uptime();
                        match log.lock().await.append(up, Payload::Anchor { epoch: b.epoch }) {
                            Ok(_) => {
                                anchors.insert(Anchor { boot, uptime: up, epoch: b.epoch });
                                anchored_at = Some(Instant::now());
                                st.synced = true;
                                info!("time anchor: uptime {up} == {}", b.epoch);
                            }
                            Err(e) => error!("anchor append failed: {e:?}"),
                        }
                    }
                }
                Kind::Ack if rx.header.dst == me => {
                    let Some(a) = Ack::decode(&rx.payload) else { continue };
                    let mut l = log.lock().await;
                    if let Some(s) = a.acked
                        && s >= l.stats().next_seq
                    {
                        // The server has seqs we haven't written yet: our flash
                        // was erased. Continue numbering above the server's.
                        warn!("server is ahead (seq {s}); renumbering from {}", s + 1);
                        l.ensure_next_seq(s.saturating_add(1));
                        let _ = l.append(uptime(), Payload::Boot);
                    }
                    drop(l);
                    if st.acked != Some(a.acked) {
                        match a.acked {
                            Some(s) => info!("server has up to seq {s}"),
                            None => info!("server has nothing from this node yet"),
                        }
                    }
                    st.acked = Some(a.acked);
                    acked_root = tree.parent().map(|p| (p.round.root, p.round.boot));
                    inflight_until = None;
                }
                Kind::JoinOk if rx.header.dst == me => {
                    // The gateway's answer to a JOIN we passed on: hand it over.
                    let Some(ok) = JoinOk::decode(&rx.payload) else { continue };
                    info!("welcoming {} to the network", Mac(&ok.node));
                    if let Err(e) = radio.send_plain(&ok.node, &Plain::Welcome { to: ok.node, sealed: ok.sealed }).await {
                        warn!("welcome to {}: {e:?}", Mac(&ok.node));
                    }
                }
                _ => {}
            },
            Either3::First(Incoming::Plain { link, frame: Plain::Join { key }, .. }) => {
                // A new device asks to join: pass it on to the gateway.
                let Some(parent) = tree.parent().copied() else { continue };
                let mut p = [0u8; MAX_PAYLOAD];
                let n = JoinReq { node: link, key }.encode(&mut p);
                if let Err(e) = radio.send(&parent.mac, Kind::JoinReq, GATEWAY, &p[..n]).await {
                    warn!("join from {}: {e:?}", Mac(&link));
                }
            }
            Either3::First(Incoming::Plain { .. }) => {}
            Either3::First(Incoming::Relay(r)) => {
                let Some(parent) = tree.parent().copied() else { continue };
                let next = if r.header.dst == GATEWAY {
                    // Upward: remember which child leads to the sender.
                    routes.learn(r.header.src, r.link, now_ms());
                    Some(parent.mac)
                } else if r.link == parent.mac {
                    // Downward: to the child we learned it from.
                    routes.lookup(&r.header.dst, now_ms())
                } else {
                    None
                };
                match next {
                    Some(next) => {
                        if let Err(e) = radio.send_raw(&next, &r.frame).await {
                            warn!("relay to {}: {e:?}", Mac(&next));
                        }
                        st.relayed = st.relayed.wrapping_add(1);
                    }
                    None => warn!("no route for {:?} to {}", r.header.kind, Mac(&r.header.dst)),
                }
            }
            Either3::Third(()) => {
                beacon_at = None;
                let epoch = clock.map_or(0, |(at, e)| e.saturating_add((Instant::now() - at).as_secs() as u32));
                if let Some(b) = tree.beacon(epoch, now_ms()) {
                    let mut p = [0u8; Beacon::LEN];
                    let n = b.encode(&mut p);
                    if let Err(e) = radio.send(&BROADCAST, Kind::Beacon, BROADCAST, &p[..n]).await {
                        warn!("beacon: {e:?}");
                    }
                }
            }
            Either3::Second(()) => {
                let now = Instant::now();
                if tree.tick(now_ms()) {
                    warn!("lost parent");
                }
                st.routes = routes.len(now_ms());
                let Some(parent) = tree.parent().copied() else {
                    st.parent = None;
                    NET.lock(|n| n.set(st));
                    continue;
                };

                let info_due = last_info.is_none_or(|t| {
                    now - t >= if st.acked.is_none() { INFO_RETRY } else { INFO_PERIOD }
                });
                if info_due {
                    last_info = Some(now);
                    send_info(&mut radio, &parent).await;
                }

                if let Some(acked) = st.acked
                    && inflight_until.is_none_or(|t| now >= t)
                {
                    let mut frames = heapless::Vec::<Data, BURST>::new();
                    if let Err(e) = uplink::collect(&mut *log.lock().await, acked, &anchors, boot, &mut frames) {
                        error!("log read failed: {e:?}");
                    }
                    for d in &frames {
                        let mut p = [0u8; MAX_PAYLOAD];
                        let n = d.encode(&mut p);
                        if let Err(e) = radio.send(&parent.mac, Kind::Data, GATEWAY, &p[..n]).await {
                            warn!("data send: {e:?}");
                            break;
                        }
                    }
                    if let (Some(first), Some(last)) =
                        (frames.first().and_then(|d| d.records.first()), frames.last().and_then(|d| d.records.last()))
                    {
                        info!("sent seq {}..={}", first.seq, last.seq);
                        inflight_until = Some(now + ACK_TIMEOUT);
                    }
                }
            }
        }
        st.parent = tree.parent().copied();
        NET.lock(|n| n.set(st));
    }
}

// ---- pairing ---------------------------------------------------------------------

/// How often a device without the network key asks to join.
const JOIN_PERIOD: Duration = Duration::from_secs(10);

static UNPAIRED: BlockingMutex<CriticalSectionRawMutex, Cell<bool>> = BlockingMutex::new(Cell::new(false));

/// A device without the network key: broadcast JOIN (with a fresh X25519 key
/// for this boot) until a WELCOME for us arrives, store the key, restart as a
/// node. Readings keep being logged meanwhile; they go out once paired.
#[embassy_executor::task]
pub async fn pair_task(mut radio: Radio, log: &'static SharedLog) {
    UNPAIRED.lock(|u| u.set(true));
    let me = radio.me();
    let rng = Rng::new();
    let mut secret = [0u8; 32];
    for c in secret.chunks_mut(4) {
        c.copy_from_slice(&rng.random().to_le_bytes());
    }
    let key = pairing::public(&secret);
    warn!("not paired: asking to join. Approve {} on the dashboard.", Mac(&me));
    let mut ticker = Ticker::every(JOIN_PERIOD);
    loop {
        match select(radio.recv(), ticker.next()).await {
            Either::First(Incoming::Plain { frame: Plain::Welcome { to, sealed }, link, .. }) if to == me => {
                let Some(net) = pairing::open(&secret, &sealed) else {
                    warn!("welcome from {} doesn't open (not for this boot's key)", Mac(&link));
                    continue;
                };
                if keystore::update(log, |k| k.net = Some(net)).await {
                    info!("paired (welcomed by {}); restarting", Mac(&link));
                    Timer::after_millis(200).await;
                    esp_hal::system::software_reset();
                }
            }
            Either::First(_) => {}
            Either::Second(()) => {
                if let Err(e) = radio.send_plain(&BROADCAST, &Plain::Join { key }).await {
                    warn!("join: {e:?}");
                }
            }
        }
    }
}

/// Console `net`.
pub fn print_net() {
    if UNPAIRED.lock(|u| u.get()) {
        println!("network   not paired: asking to join every 10 s; approve this device on the dashboard");
        crate::radio::print_neighbours(None);
        return;
    }
    let n = NET.lock(|n| n.get());
    match n.parent {
        Some(p) => println!(
            "parent    {} ({} hops from gateway, {} dBm, path cost {}, heard {} s ago)",
            Mac(&p.mac),
            p.hops,
            p.rssi,
            p.cost,
            Instant::now().as_millis().saturating_sub(p.heard) / 1000
        ),
        None => println!("parent    none (no beacon heard)"),
    }
    if let Some(p) = n.parent {
        println!("gateway   {}", Mac(&p.round.root));
    }
    if n.parent.is_some_and(|p| p.round.is_test()) {
        println!("gateway   test gateway (radio only): readings are acked but not stored");
    }
    match n.acked {
        None => println!("server    unknown (no ack yet)"),
        Some(None) => println!("server    has nothing from this node"),
        Some(Some(s)) => println!("server    has up to seq {s}"),
    }
    println!("time      {}", if n.synced { "synced" } else { "not synced" });
    println!("relaying  {} nodes below, {} frames relayed", n.routes, n.relayed);
    crate::radio::print_neighbours(n.parent.map(|p| p.mac));
}
