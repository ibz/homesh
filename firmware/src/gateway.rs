//! The gateway role, taken by a device with a W5500 Ethernet module: root of
//! the radio tree, bridge to the server. See DESIGN.md, "Gateway" and
//! "Server ↔ gateway protocol".
//!
//! W5500 wiring (ESP32-C3 SuperMini): GPIO4 SCK, GPIO5 MISO, GPIO0 MOSI,
//! GPIO1 CS, GPIO2 INT, GPIO3 RST, 3V3, GND. This leaves the sensor pins free
//! (I2C on 6/7, probes on 10), as well as 8 (LED), 9 (BOOT button) and 20/21
//! (UART0). GPIO2 is a strapping pin; INT idles high, which suits it.
//!
//! - Broadcasts a BEACON every 10 s, starting a new round (with the server's
//!   time once known). Nodes pass rounds on, building the tree.
//! - Collects DATA/INFO frames and POSTs them to the server every 2 s, signed
//!   with the gateway key.
//! - After the server confirms, sends each node an ACK with the server's
//!   `last_seq` for it. If the POST fails, the batch is dropped: nodes resend.
//! - Every server response must carry the server's signature and echo this
//!   request's random nonce, else it is ignored.
//! - Its own sensors, if any, make it a node too: its readings go in its own
//!   POSTs (from what the server says it has, without radio or ACK frames).
//! - Keys (DESIGN.md, "Pairing"): it makes its own signing key on first boot;
//!   the server shows it on the dashboard for approval. The network key comes
//!   from the server's backup, or it makes a new one and backs it up. The
//!   server's key is pinned on the first signed response. New devices JOIN;
//!   once approved on the dashboard, the gateway sends them the network key.
//! - USB gateway (`usb`): no W5500, plugged into the server's computer; the
//!   same requests and responses go over the USB serial port instead.
//! - Test gateway (console `gateway test`, until the next reset): no
//!   Ethernet; it beacons and stands in for the server, ACKing readings and
//!   printing them (nothing is stored). Its rounds carry `Round::TEST`, so
//!   nodes resend everything to the next real gateway.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, Ordering};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either4, select, select4};
use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::{IpAddress, Ipv4Address, Stack, StackResources};
use embassy_net_wiznet::chip::W5500;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Delay, Duration, Instant, Ticker, Timer, with_timeout};
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_hal::Async;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::{GPIO0, GPIO1, GPIO2, GPIO3, GPIO4, GPIO5, SPI2};
use esp_hal::rng::Rng;
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use esp_println::println;
use homesh_common::entry::Payload;
use homesh_common::frame::plain::Plain;
use homesh_common::frame::{Ack, Addr, BROADCAST, Beacon, Data, DataRecord, Info, JoinOk, JoinReq, Kind, MAX_PAYLOAD, Round, Values};
use homesh_common::ingest::{Extra, Hex, IngestWriter, parse_approved, parse_has_key, parse_net_key, parse_nonce, parse_response};
use homesh_common::keys::Keys;
use homesh_common::pairing::{self, NetKey, Sealed};
use homesh_common::time::{Anchor, Anchors};
use homesh_common::tree::Routes;
use homesh_common::uplink;
use log::{error, info, warn};
use static_cell::StaticCell;

use crate::radio::{Incoming, Radio};
use crate::sensing::{self, SharedLog, uptime};
use crate::util::{Centi, Mac};
use crate::{fw_version, keystore, usb};

const BEACON_INTERVAL: Duration = Duration::from_secs(10);
const UPLOAD_INTERVAL: Duration = Duration::from_secs(2);
/// POST at least this often, even with nothing to send: it keeps the time
/// fresh and shows the server is still reachable.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// Beacon only while the server answered within this long, so that nodes
/// move to another gateway, if any, while this one can't deliver
/// (DESIGN.md, "Several gateways").
const OFFLINE_AFTER: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds on what waits for the next POST; beyond it frames are dropped (and resent by nodes).
const MAX_PENDING_FRAMES: usize = 24;
const MAX_PENDING_NODES: usize = 64;
/// Downward routes: one per node in the network.
const ROUTES: usize = 160;
/// Own readings: frames per POST (18 readings each), INFO period, and how
/// often to write a time anchor.
const OWN_BURST: usize = 4;
const INFO_PERIOD: Duration = Duration::from_secs(600);
const ANCHOR_PERIOD: Duration = Duration::from_secs(3600);

/// Forget a JOIN not heard again for this long; WELCOME an approved device
/// at most this often.
const JOIN_TTL: Duration = Duration::from_secs(60);
const WELCOME_EVERY: Duration = Duration::from_secs(10);
const MAX_JOINS: usize = 16;

/// How the gateway reaches the server.
pub enum Uplink {
    /// HTTP over the W5500.
    Ethernet(Ethernet),
    /// Plugged into the server's computer (`usb`).
    Usb,
    /// Test gateway: none, it stands in for the server.
    None,
}

/// The server's end of the uplink, once up.
enum Link {
    Http { stack: Stack<'static>, host: &'static str, port: u16 },
    Usb,
}

/// Keys and the way to the server, set up once.
struct Server {
    link: Link,
    key: SigningKey,
    pubkey: [u8; 32],
}

impl Server {
    /// For log lines.
    fn name(&self) -> &'static str {
        match self.link {
            Link::Http { host, .. } => host,
            Link::Usb => "USB",
        }
    }
}

/// A device asking to join, heard directly (`via: None`) or through a node.
#[derive(Clone, Copy)]
struct Join {
    node: Addr,
    key: [u8; 32],
    via: Option<Addr>,
    seen: Instant,
    welcomed: Option<Instant>,
}

struct PendingNode {
    id: Addr,
    info: Option<Info>,
    frames: Vec<Data>,
}

type Shared<T> = BlockingMutex<CriticalSectionRawMutex, T>;

static PENDING: Shared<RefCell<Vec<PendingNode>>> = BlockingMutex::new(RefCell::new(Vec::new()));
static ACKS: Channel<CriticalSectionRawMutex, (Addr, Option<u32>), 32> = Channel::new();
/// Server epoch at a local instant, from the last successful POST.
static CLOCK: Shared<Cell<Option<(Instant, i64)>>> = BlockingMutex::new(Cell::new(None));
static JOINS: Shared<RefCell<Vec<Join>>> = BlockingMutex::new(RefCell::new(Vec::new()));
/// Sealed network keys for approved devices: (device, via, sealed).
static WELCOMES: Channel<CriticalSectionRawMutex, (Addr, Option<Addr>, Sealed), 4> = Channel::new();
/// The network key, once known; the radio starts with it.
static NET: Shared<Cell<Option<NetKey>>> = BlockingMutex::new(Cell::new(None));
static NET_READY: Signal<CriticalSectionRawMutex, NetKey> = Signal::new();
/// The server's key, pinned on the first signed response.
static SERVER_KEY: Shared<Cell<Option<[u8; 32]>>> = BlockingMutex::new(Cell::new(None));
/// For the console: our public key, and whether the server approved it.
static GW_KEY: Shared<Cell<[u8; 32]>> = BlockingMutex::new(Cell::new([0; 32]));
static APPROVED: AtomicBool = AtomicBool::new(false);

fn set_net_key(k: NetKey) {
    NET.lock(|n| n.set(Some(k)));
    NET_READY.signal(k);
}

fn random32() -> [u8; 32] {
    let rng = Rng::new();
    let mut b = [0u8; 32];
    for c in b.chunks_mut(4) {
        c.copy_from_slice(&rng.random().to_le_bytes());
    }
    b
}

/// Ask the radio task for a beacon now (console).
static BEACON_NOW: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// When the server last accepted a POST (and answered with a valid signature).
static LAST_OK: Shared<Cell<Option<Instant>>> = BlockingMutex::new(Cell::new(None));

/// Whether to beacon: a test gateway always; a real one while the server
/// accepts its uploads.
fn online() -> bool {
    RADIO_ONLY.load(Ordering::Relaxed) || LAST_OK.lock(|l| l.get()).is_some_and(|t| t.elapsed() < OFFLINE_AFTER)
}
/// What the console shows: how far Ethernet got.
static ETH: Shared<Cell<&'static str>> = BlockingMutex::new(Cell::new("starting"));
/// No Ethernet: a test gateway (see `sink_loop`).
static RADIO_ONLY: AtomicBool = AtomicBool::new(false);
/// Own readings: what the server has (`None`: not known yet), for `stat`.
static OWN_ACKED: Shared<Cell<Option<Option<u32>>>> = BlockingMutex::new(Cell::new(None));
/// Beacons sent and frames heard, for `stat`.
static COUNTS: Shared<Cell<(u32, u32)>> = BlockingMutex::new(Cell::new((0, 0)));

/// The time the beacons carry (0: unknown).
pub fn epoch_now() -> u32 {
    match CLOCK.lock(|c| c.get()) {
        Some((at, epoch)) => (epoch + (Instant::now() - at).as_secs() as i64).clamp(0, u32::MAX as i64) as u32,
        None => 0,
    }
}

type WiznetSpi = ExclusiveDevice<Spi<'static, Async>, Output<'static>, Delay>;
type WiznetRunner = embassy_net_wiznet::Runner<'static, W5500, WiznetSpi, Input<'static>, Output<'static>>;

/// The W5500, if one answers (in ~0.1 s when there is none).
pub type Ethernet = (embassy_net_wiznet::Device<'static>, WiznetRunner);

#[allow(clippy::too_many_arguments)]
pub async fn probe(
    spi2: SPI2<'static>,
    sck: GPIO4<'static>,
    miso: GPIO5<'static>,
    mosi: GPIO0<'static>,
    cs: GPIO1<'static>,
    int: GPIO2<'static>,
    rst: GPIO3<'static>,
    me: Addr,
) -> Option<Ethernet> {
    let spi = Spi::new(spi2, SpiConfig::default().with_frequency(Rate::from_mhz(10)).with_mode(Mode::_0))
        .expect("spi config")
        .with_sck(sck)
        .with_miso(miso)
        .with_mosi(mosi)
        .into_async();
    let cs = Output::new(cs, Level::High, OutputConfig::default());
    let spi = ExclusiveDevice::new(spi, cs, Delay).expect("spi device");
    let int = Input::new(int, InputConfig::default().with_pull(Pull::Up));
    let rst = Output::new(rst, Level::High, OutputConfig::default());
    // Locally administered MAC derived from the chip's.
    let mac = [0x02, me[1], me[2], me[3], me[4], me[5]];
    static WIZNET: StaticCell<embassy_net_wiznet::State<4, 4>> = StaticCell::new();
    let init = embassy_net_wiznet::new::<4, 4, W5500, _, _, _>(mac, WIZNET.init(embassy_net_wiznet::State::new()), spi, int, rst);
    match with_timeout(Duration::from_secs(5), init).await {
        Ok(Ok(eth)) => Some(eth),
        _ => None,
    }
}

/// Run as the gateway: over Ethernet or USB, the real one; without an
/// uplink, a test gateway.
pub async fn run(spawner: Spawner, radio: Radio, boot: u16, uplink: Uplink, own: Own, keys: Keys) -> ! {
    spawner.spawn(radio_task(radio, boot, own.me).expect("spawn radio"));
    SERVER_KEY.lock(|k| k.set(keys.server));
    if let Some(k) = keys.net {
        set_net_key(k);
    }
    let link = match uplink {
        Uplink::None => {
            warn!("test gateway: radio only, readings are printed, not stored");
            ETH.lock(|e| e.set("none: test gateway (radio only)"));
            RADIO_ONLY.store(true, Ordering::Relaxed);
            sink_loop(own).await
        }
        Uplink::Usb => {
            info!("USB gateway: talking to the server over this USB port");
            ETH.lock(|e| e.set("none: the server over USB"));
            Link::Usb
        }
        Uplink::Ethernet((device, wiznet_runner)) => {
            ETH.lock(|e| e.set("waiting for DHCP"));
            spawner.spawn(wiznet_task(wiznet_runner).expect("spawn wiznet"));
            let rng = Rng::new();
            let seed = ((rng.random() as u64) << 32) | rng.random() as u64;
            // DHCP, DNS, and a TCP socket for ingest.
            static RESOURCES: StaticCell<StackResources<4>> = StaticCell::new();
            let (stack, net_runner) = embassy_net::new(
                device,
                embassy_net::Config::dhcpv4(Default::default()),
                RESOURCES.init(StackResources::new()),
                seed,
            );
            spawner.spawn(net_task(net_runner).expect("spawn net"));
            info!("waiting for DHCP...");
            stack.wait_config_up().await;
            if let Some(c) = stack.config_v4() {
                info!("ip {}", c.address);
            }
            ETH.lock(|e| e.set("up"));
            let addr = env!("HOMESH_SERVER");
            let (host, port) = addr.rsplit_once(':').expect("HOMESH_SERVER must be host:port");
            Link::Http { stack, host, port: port.parse().expect("HOMESH_SERVER port") }
        }
    };
    // Our signing key: made on the first boot as the gateway.
    let secret = match keys.gateway {
        Some(k) => k,
        None => {
            let k = random32();
            keystore::update(own.log, |s| s.gateway = Some(k)).await;
            info!("made a new gateway key");
            k
        }
    };
    let key = SigningKey::from_bytes(&secret);
    GW_KEY.lock(|g| g.set(key.verifying_key().to_bytes()));
    info!("gateway key {}", Hex(&key.verifying_key().to_bytes()));
    static SERVER: StaticCell<Server> = StaticCell::new();
    let server: &'static Server = SERVER.init(Server { link, pubkey: key.verifying_key().to_bytes(), key });
    upload_loop(server, own).await
}

fn random_nonce() -> [u8; 16] {
    let rng = Rng::new();
    let mut n = [0u8; 16];
    for c in n.chunks_mut(4) {
        c.copy_from_slice(&rng.random().to_le_bytes());
    }
    n
}

#[embassy_executor::task]
async fn wiznet_task(runner: WiznetRunner) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, embassy_net_wiznet::Device<'static>>) -> ! {
    runner.run().await
}

// ---- radio side ------------------------------------------------------------------

fn queue(id: Addr, f: impl FnOnce(&mut PendingNode) -> bool) -> bool {
    PENDING.lock(|p| {
        let mut p = p.borrow_mut();
        let i = match p.iter().position(|n| n.id == id) {
            Some(i) => i,
            None if p.len() < MAX_PENDING_NODES => {
                p.push(PendingNode { id, info: None, frames: Vec::new() });
                p.len() - 1
            }
            None => return false,
        };
        f(&mut p[i])
    })
}

fn pending_frames() -> usize {
    PENDING.lock(|p| p.borrow().iter().map(|n| n.frames.len()).sum())
}

/// Remember a device asking to join, for the next POST.
fn note_join(node: Addr, key: [u8; 32], via: Option<Addr>) {
    JOINS.lock(|j| {
        let mut j = j.borrow_mut();
        let now = Instant::now();
        match j.iter().position(|e| e.node == node) {
            Some(i) => {
                let e = &mut j[i];
                if e.key != key {
                    e.welcomed = None; // it restarted: new key
                }
                (e.key, e.via, e.seen) = (key, via, now);
            }
            None if j.len() < MAX_JOINS => {
                match via {
                    Some(v) => info!("{} asks to join (through {}): approve it on the dashboard", Mac(&node), Mac(&v)),
                    None => info!("{} asks to join: approve it on the dashboard", Mac(&node)),
                }
                j.push(Join { node, key, via, seen: now, welcomed: None });
            }
            None => {}
        }
    });
}

#[embassy_executor::task]
async fn radio_task(mut radio: Radio, boot: u16, me: Addr) {
    // Nothing to do on the radio without the network key.
    let key = NET_READY.wait().await;
    radio.set_key(&key);
    info!("radio up");
    // node -> neighbour (child) it was last heard through
    let mut routes = Routes::<ROUTES>::default();
    let mut beacons = Ticker::every(BEACON_INTERVAL);
    let mut round = Round { root: me, boot, n: 0 };
    let mut was_online = false;
    loop {
        match select4(radio.recv(), select(beacons.next(), BEACON_NOW.wait()), ACKS.receive(), WELCOMES.receive()).await {
            // The gateway never relays (Radio doesn't produce Relay for it).
            Either4::First(Incoming::Relay(_)) => {}
            // A test gateway has no server to approve anyone.
            Either4::First(Incoming::Plain { .. }) if RADIO_ONLY.load(Ordering::Relaxed) => {}
            Either4::First(Incoming::Plain { link, frame: Plain::Join { key }, .. }) => note_join(link, key, None),
            Either4::First(Incoming::Plain { .. }) => {}
            Either4::First(Incoming::Local(rx)) => {
                COUNTS.lock(|c| c.set((c.get().0, c.get().1 + 1)));
                let src = rx.header.src;
                routes.learn(src, rx.link, Instant::now().as_millis());
                match rx.header.kind {
                    Kind::Data => {
                        let Some(d) = Data::decode(&rx.payload) else { continue };
                        let n = d.records.len();
                        if pending_frames() >= MAX_PENDING_FRAMES || !queue(src, |p| {
                            p.frames.push(d);
                            true
                        }) {
                            warn!("queue full, dropped {n} readings from {}", Mac(&src));
                        }
                    }
                    Kind::JoinReq if RADIO_ONLY.load(Ordering::Relaxed) => {}
                    Kind::JoinReq => {
                        if let Some(j) = JoinReq::decode(&rx.payload) {
                            note_join(j.node, j.key, Some(src));
                        }
                    }
                    Kind::Info => {
                        let Some(i) = Info::decode(&rx.payload) else { continue };
                        info!("info from {} ({} hops, via {})", Mac(&src), i.hops, Mac(&rx.link));
                        queue(src, |p| {
                            p.info = Some(i);
                            true
                        });
                    }
                    _ => {}
                }
            }
            Either4::Second(why) => {
                beacons.reset();
                // The console's `beacon` and `time` always send one.
                let forced = matches!(why, Either::Second(()));
                let on = online();
                if on != was_online {
                    was_online = on;
                    match on {
                        true => info!("server reachable: beaconing"),
                        false => warn!("server unreachable: stopped beaconing, so nodes can use another gateway"),
                    }
                }
                if !on && !forced {
                    continue;
                }
                COUNTS.lock(|c| c.set((c.get().0 + 1, c.get().1)));
                let mut p = [0u8; Beacon::LEN];
                round.n = round.n.wrapping_add(1);
                round.boot = if RADIO_ONLY.load(Ordering::Relaxed) { boot | Round::TEST } else { boot };
                let n = Beacon { hops: 0, cost: 0, epoch: epoch_now(), round, parent: [0; 6] }.encode(&mut p);
                if let Err(e) = radio.send(&BROADCAST, Kind::Beacon, BROADCAST, &p[..n]).await {
                    warn!("beacon: {e:?}");
                }
            }
            Either4::Fourth((node, via, sealed)) => {
                let r = match via {
                    // Heard directly: hand it over ourselves.
                    None => radio.send_plain(&node, &Plain::Welcome { to: node, sealed }).await,
                    // Through a node: it hands it over.
                    Some(via) => {
                        let link = routes.lookup(&via, Instant::now().as_millis()).unwrap_or(via);
                        let mut p = [0u8; MAX_PAYLOAD];
                        let n = JoinOk { node, sealed }.encode(&mut p);
                        radio.send(&link, Kind::JoinOk, via, &p[..n]).await
                    }
                };
                match r {
                    Ok(()) => info!("sent the network key to {}", Mac(&node)),
                    Err(e) => warn!("welcome to {}: {e:?}", Mac(&node)),
                }
            }
            Either4::Third((node, acked)) => {
                // Unknown route (expired): try the node directly.
                let link = routes.lookup(&node, Instant::now().as_millis()).unwrap_or(node);
                let mut p = [0u8; MAX_PAYLOAD];
                let n = Ack { acked }.encode(&mut p);
                if let Err(e) = radio.send(&link, Kind::Ack, node, &p[..n]).await {
                    warn!("ack to {}: {e:?}", Mac(&node));
                }
            }
        }
    }
}

// ---- radio only: test gateway ------------------------------------------------------

/// Stand in for the server: every 2 s, print what arrived and ACK it, so the
/// path from the nodes can be tested without Ethernet or a server. Nothing is
/// stored. Nodes start from their first reading (the "server" has nothing),
/// and when they move to a real gateway they ask it again (`Round::TEST`), so
/// the real server still gets everything.
async fn sink_loop(mut own: Own) -> ! {
    // node -> highest seq received
    let mut seen: Vec<(Addr, u32)> = Vec::new();
    loop {
        Timer::after(UPLOAD_INTERVAL).await;
        // Own readings stay in the log for a real server; with the time set
        // on the console they get a time anchor.
        own.anchor(epoch_now()).await;
        let batch: Vec<PendingNode> = PENDING.lock(|p| core::mem::take(&mut *p.borrow_mut()));
        for n in batch {
            let prev = seen.iter().find(|s| s.0 == n.id).map(|s| s.1);
            let mut last = prev;
            let mut count = 0;
            let mut latest: Option<(&Data, &DataRecord)> = None;
            for d in &n.frames {
                for r in &d.records {
                    if last.is_some_and(|l| r.seq <= l) {
                        continue; // resend
                    }
                    last = Some(r.seq);
                    count += 1;
                    latest = Some((d, r));
                }
            }
            if let Some((d, r)) = latest {
                let first = prev.map_or(0, |p| p + 1);
                info!("{}: {count} readings (seq {first}..={}), latest {}", Mac(&n.id), r.seq, Reading(d, r));
            }
            if let Some(l) = last {
                match seen.iter().position(|s| s.0 == n.id) {
                    Some(i) => seen[i].1 = l,
                    None if seen.len() < ROUTES => seen.push((n.id, l)),
                    None => {}
                }
            }
            ACKS.send((n.id, last)).await;
        }
    }
}

/// One record for the log: its time and values.
struct Reading<'a>(&'a Data, &'a DataRecord);

impl core::fmt::Display for Reading<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (d, r) = (self.0, self.1);
        if d.untimed {
            write!(f, "boot {} +{} s:", d.boot, r.time)?;
        } else {
            write!(f, "t {}:", r.time)?;
        }
        match r.values {
            Values::Main { temp, hum, press } => {
                write!(f, " {} °C {} %", Centi(temp.map(i32::from)), Centi(hum.map(i32::from)))?;
                if let Some(pa) = press {
                    write!(f, " {} hPa", Centi(Some(pa as i32)))?;
                }
                Ok(())
            }
            Values::Probes { temps } => {
                f.write_str(" probes")?;
                for t in temps {
                    write!(f, " {}", Centi(t.map(i32::from)))?;
                }
                f.write_str(" °C")
            }
        }
    }
}

// ---- own readings ------------------------------------------------------------------

/// The gateway as a node: its own readings, delivered in its own POSTs.
pub struct Own {
    log: &'static SharedLog,
    anchors: Anchors<32>,
    boot: u16,
    me: Addr,
    /// Has (or had) sensors, or readings waiting from an earlier boot.
    active: bool,
    /// What the server has, from the last response (`None`: not asked yet).
    acked: Option<Option<u32>>,
    last_info: Option<Instant>,
    anchored_at: Option<Instant>,
}

impl Own {
    pub fn new(log: &'static SharedLog, anchors: Anchors<32>, boot: u16, me: Addr, had_readings: bool) -> Self {
        Self { log, anchors, boot, me, active: had_readings, acked: None, last_info: None, anchored_at: None }
    }

    /// What to put in the next POST: INFO (until the server has answered, then
    /// every 10 minutes) and the readings past what the server has.
    async fn collect(&mut self) -> (Option<Info>, heapless::Vec<Data, OWN_BURST>) {
        let (caps, probes) = sensing::caps_and_probes();
        self.active |= caps != 0;
        let mut frames = heapless::Vec::new();
        if !self.active {
            return (None, frames);
        }
        let info = (self.acked.is_none() || self.last_info.is_none_or(|t| t.elapsed() >= INFO_PERIOD)).then(|| Info {
            fw: fw_version(),
            caps,
            hops: 0,
            parent: [0; 6],
            rssi: 0,
            uptime: uptime(),
            probes,
        });
        if let Some(acked) = self.acked
            && let Err(e) = uplink::collect(&mut *self.log.lock().await, acked, &self.anchors, self.boot, &mut frames)
        {
            error!("log read failed: {e:?}");
        }
        (info, frames)
    }

    /// The server's answer for our own id.
    async fn acked(&mut self, acked: Option<u32>) {
        let mut l = self.log.lock().await;
        if let Some(s) = acked
            && s >= l.stats().next_seq
        {
            // Our flash was erased: continue numbering above the server's.
            warn!("server is ahead (seq {s}); renumbering from {}", s + 1);
            l.ensure_next_seq(s.saturating_add(1));
            let _ = l.append(uptime(), Payload::Boot);
        }
        if self.acked != Some(acked) {
            info!("own readings: server has {acked:?}");
        }
        self.acked = Some(acked);
        OWN_ACKED.lock(|a| a.set(self.acked));
    }

    /// Write a time anchor now and then while the time is known (0: unknown).
    async fn anchor(&mut self, epoch: u32) {
        if epoch == 0 || self.anchored_at.is_some_and(|t| t.elapsed() < ANCHOR_PERIOD) {
            return;
        }
        let up = uptime();
        match self.log.lock().await.append(up, Payload::Anchor { epoch }) {
            Ok(_) => {
                self.anchors.insert(Anchor { boot: self.boot, uptime: up, epoch });
                self.anchored_at = Some(Instant::now());
                info!("time anchor: uptime {up} == {epoch}");
            }
            Err(e) => error!("anchor append failed: {e:?}"),
        }
    }
}

// ---- server side -------------------------------------------------------------------

/// Devices that asked to join recently (older ones forgotten).
fn current_joins() -> Vec<Addr> {
    JOINS.lock(|j| {
        let mut j = j.borrow_mut();
        j.retain(|e| e.seen.elapsed() < JOIN_TTL);
        j.iter().map(|e| e.node).collect()
    })
}

/// The server approved `node`: send it the network key (sealed to the key in
/// its JOIN), unless that was done a moment ago.
fn welcome(node: Addr, net: &NetKey) {
    let Some(j) = JOINS.lock(|j| j.borrow().iter().find(|e| e.node == node).copied()) else { return };
    if j.welcomed.is_some_and(|t| t.elapsed() < WELCOME_EVERY) {
        return;
    }
    let Some(sealed) = pairing::seal(&random32(), &j.key, net) else {
        warn!("{}: unusable join key", Mac(&node));
        return;
    };
    if WELCOMES.try_send((node, j.via, sealed)).is_ok() {
        JOINS.lock(|js| {
            if let Some(e) = js.borrow_mut().iter_mut().find(|e| e.node == node) {
                e.welcomed = Some(Instant::now());
            }
        });
    }
}

async fn upload_loop(server: &'static Server, mut own: Own) -> ! {
    let mut last_sync: Option<Instant> = None;
    // Whether the server holds the network key backup (unknown until it answers).
    let mut server_has_key: Option<bool> = None;
    let mut told_waiting: Option<Instant> = None;

    loop {
        Timer::after(UPLOAD_INTERVAL).await;
        let joins = current_joins();
        let net = NET.lock(|n| n.get());
        let need_key = net.is_none();
        let backup = match (net, server_has_key, SERVER_KEY.lock(|k| k.get())) {
            (Some(k), Some(false), Some(sk)) => VerifyingKey::from_bytes(&sk)
                .ok()
                .and_then(|vk| pairing::seal(&random32(), &vk.to_montgomery().to_bytes(), &k)),
            _ => None,
        };
        let batch: Vec<PendingNode> = PENDING.lock(|p| core::mem::take(&mut *p.borrow_mut()));
        let (own_info, own_frames) = own.collect().await;
        if batch.is_empty()
            && own_info.is_none()
            && own_frames.is_empty()
            && joins.is_empty()
            && !need_key
            && backup.is_none()
            && last_sync.is_some_and(|t| t.elapsed() < HEARTBEAT)
        {
            continue;
        }

        let nonce = random_nonce();
        let mut w = IngestWriter::new(String::new(), &nonce).expect("oom");
        if own_info.is_some() || !own_frames.is_empty() {
            w.node(&own.me, own_info.as_ref(), &own_frames).expect("oom");
        }
        for n in &batch {
            w.node(&n.id, n.info.as_ref(), &n.frames).expect("oom");
        }
        let body = w.finish_with(&Extra { joins: &joins, need_key, backup: backup.as_ref() }).expect("oom");

        let (text, offered_key) = match with_timeout(HTTP_TIMEOUT, post(server, &body)).await {
            Ok(Ok(t)) => t,
            Ok(Err(PostError::NotApproved)) => {
                APPROVED.store(false, Ordering::Relaxed);
                if told_waiting.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                    told_waiting = Some(Instant::now());
                    warn!("waiting for approval on the dashboard: gateway key {}", Hex(&server.pubkey));
                }
                Timer::after_secs(8).await;
                continue;
            }
            Ok(Err(PostError::Other(e))) => {
                error!("POST /ingest to {}: {e}", server.name());
                Timer::after_secs(5).await;
                continue;
            }
            Err(_) => {
                error!("POST /ingest to {}: timeout", server.name());
                continue;
            }
        };
        if parse_nonce(&text) != Some(nonce) {
            error!("POST /ingest: response is not for this request (nonce)");
            continue;
        }
        let mut acks: Vec<(Addr, u32)> = Vec::new();
        let Some(time) = parse_response(&text, |a, s| acks.push((a, s))) else {
            error!("unexpected response: {text}");
            continue;
        };
        // (No atomic swap on this chip; only this task writes it.)
        if !APPROVED.load(Ordering::Relaxed) {
            APPROVED.store(true, Ordering::Relaxed);
            info!("approved by the server");
        }
        if let Some(k) = offered_key {
            // First signed response: from now on only this server is believed.
            SERVER_KEY.lock(|c| c.set(Some(k)));
            keystore::update(own.log, |s| s.server = Some(k)).await;
            info!("pinned the server's key {}", Hex(&k));
        }
        CLOCK.lock(|c| c.set(Some((Instant::now(), time))));
        if last_sync.is_none() {
            info!("server time {time}");
        }
        last_sync = Some(Instant::now());
        LAST_OK.lock(|l| l.set(Some(Instant::now())));

        // The network key: restore the server's backup, or make one.
        server_has_key = Some(parse_has_key(&text));
        if need_key {
            let key = match parse_net_key(&text) {
                Some(sealed) => match pairing::open(&server.key.to_scalar_bytes(), &sealed) {
                    Some(k) => {
                        info!("restored the network key from the server");
                        Some(k)
                    }
                    None => {
                        error!("the server's network key backup doesn't open");
                        None
                    }
                },
                None if server_has_key == Some(false) => {
                    let mut k = [0u8; 16];
                    k.copy_from_slice(&random32()[..16]);
                    info!("made a new network key (backing it up on the server)");
                    Some(k)
                }
                None => None,
            };
            if let Some(k) = key {
                keystore::update(own.log, |s| s.net = Some(k)).await;
                set_net_key(k);
            }
        } else if backup.is_some() && server_has_key == Some(true) {
            info!("network key backed up on the server");
        }
        if let Some(net) = NET.lock(|n| n.get()) {
            parse_approved(&text, |node| welcome(node, &net));
        }

        if own_info.is_some() || !own_frames.is_empty() {
            own.acked(acks.iter().find(|a| a.0 == own.me).map(|a| a.1)).await;
            if own_info.is_some() {
                own.last_info = Some(Instant::now());
            }
        }
        own.anchor(epoch_now()).await;

        let records: usize = batch.iter().flat_map(|n| &n.frames).map(|d| d.records.len()).sum();
        if records > 0 {
            info!("stored {records} readings from {} nodes", batch.len());
        }
        for n in &batch {
            let acked = acks.iter().find(|a| a.0 == n.id).map(|a| a.1);
            ACKS.send((n.id, acked)).await;
        }
    }
}

async fn resolve(stack: Stack<'static>, host: &str) -> Result<IpAddress, &'static str> {
    if let Ok(ip) = host.parse::<Ipv4Address>() {
        return Ok(IpAddress::Ipv4(ip));
    }
    let ips = stack.dns_query(host, DnsQueryType::A).await.map_err(|_| "dns lookup failed")?;
    ips.first().copied().ok_or("no address for server")
}

/// POST a signed body. Returns the response body if the status is 200 and
/// the server's signature over it is valid.
enum PostError {
    /// The server doesn't know our key yet: approve it on the dashboard.
    NotApproved,
    Other(&'static str),
}

impl From<&'static str> for PostError {
    fn from(e: &'static str) -> Self {
        PostError::Other(e)
    }
}

/// POST a signed body to `/ingest`. Returns the response body if the status
/// is 200 and the server's signature over it is valid, and the server's key
/// if none was pinned yet (the caller pins it once the nonce matches).
async fn post(server: &Server, body: &str) -> Result<(String, Option<[u8; 32]>), PostError> {
    let sig = server.key.sign(body.as_bytes());
    let r = match server.link {
        Link::Http { stack, host, port } => http_post(stack, host, port, &server.pubkey, &sig, body).await?,
        Link::Usb => {
            let (key, sig) = (alloc::format!("{}", Hex(&server.pubkey)), alloc::format!("{}", Hex(&sig.to_bytes())));
            // Within the caller's HTTP_TIMEOUT.
            usb::exchange(&key, &sig, body, HTTP_TIMEOUT - Duration::from_millis(500)).await?
        }
    };
    match r.status.as_str() {
        "200" => {}
        "403" => return Err(PostError::NotApproved),
        "401" => return Err("401 unauthorized: bad request signature".into()),
        status => {
            warn!("server said {status}: {}", r.body);
            return Err("server error".into());
        }
    }
    let sig: [u8; 64] = r.sig.as_deref().and_then(hex_bytes).ok_or("response not signed by the server")?;
    let (key, new) = match (SERVER_KEY.lock(|k| k.get()), r.key.as_deref().and_then(hex_bytes::<32>)) {
        (Some(pinned), _) => (pinned, None),
        (None, Some(offered)) => (offered, Some(offered)),
        (None, None) => return Err("the server sent no key".into()),
    };
    VerifyingKey::from_bytes(&key)
        .map_err(|_| "invalid server key")?
        .verify_strict(r.body.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "bad server signature: not the server this gateway knows (`unpair yes` on its console forgets it)")?;
    Ok((r.body, new))
}

/// The HTTP exchange, over the W5500.
async fn http_post(
    stack: Stack<'static>,
    host: &str,
    port: u16,
    pubkey: &[u8; 32],
    sig: &Signature,
    body: &str,
) -> Result<usb::Response, &'static str> {
    use embedded_io_async::Write;

    let ip = resolve(stack, host).await?;
    let mut rx = [0u8; 1536];
    let mut tx = [0u8; 1536];
    let mut sock = TcpSocket::new(stack, &mut rx, &mut tx);
    sock.set_timeout(Some(HTTP_TIMEOUT));
    sock.connect((ip, port)).await.map_err(|_| "connect failed")?;

    let mut head = String::new();
    let _ = write!(
        head,
        "POST /ingest HTTP/1.1\r\nHost: {host}:{port}\r\nX-Homesh-Key: {}\r\nX-Homesh-Signature: {}\r\nConnection: close\r\n",
        Hex(pubkey),
        Hex(&sig.to_bytes()),
    );
    let _ = write!(head, "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
    sock.write_all(head.as_bytes()).await.map_err(|_| "write failed")?;
    sock.write_all(body.as_bytes()).await.map_err(|_| "write failed")?;
    sock.flush().await.map_err(|_| "write failed")?;

    let mut resp: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        match sock.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) if resp.len() + n <= 16 * 1024 => resp.extend_from_slice(&buf[..n]),
            Ok(_) => return Err("response too large"),
            Err(_) => break, // reset after the response is fine
        }
    }
    sock.close();

    let text = String::from_utf8(resp).map_err(|_| "response not utf-8")?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or("malformed response")?;
    let header = |name: &str| {
        head.split("\r\n")
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| String::from(v.trim()))
    };
    Ok(usb::Response {
        status: head.split_ascii_whitespace().nth(1).ok_or("malformed response")?.into(),
        sig: header("x-homesh-signature"),
        key: header("x-homesh-server-key"),
        body: body.into(),
    })
}

fn hex_bytes<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

// ---- console ---------------------------------------------------------------------

/// Console `net`.
pub fn print_net() {
    let (beacons, heard) = COUNTS.lock(|c| c.get());
    println!("ethernet  {}", ETH.lock(|e| e.get()));
    if !RADIO_ONLY.load(Ordering::Relaxed) {
        println!("key       {}", Hex(&GW_KEY.lock(|g| g.get())));
        println!(
            "approved  {}",
            if APPROVED.load(Ordering::Relaxed) { "yes" } else { "not yet (approve the key above on the dashboard)" }
        );
        match SERVER_KEY.lock(|k| k.get()) {
            Some(k) => println!("server    key {}", Hex(&k)),
            None => println!("server    key not pinned yet"),
        }
    }
    println!("network   {}", if NET.lock(|n| n.get()).is_some() { "key set, radio up" } else { "no key yet (from the server)" });
    let joins = JOINS.lock(|j| j.borrow().len());
    if joins > 0 {
        println!("joining   {joins} devices asking (approve them on the dashboard)");
    }
    match epoch_now() {
        0 => println!("time      unknown (beacons carry none)"),
        t => println!("time      {t}"),
    }
    println!(
        "beacons   {beacons} sent{}",
        if online() { "" } else { "; paused: the server hasn't accepted an upload in the last minute" }
    );
    println!("frames    {heard} heard, {} waiting for upload", pending_frames());
    match OWN_ACKED.lock(|a| a.get()) {
        None => println!("server    unknown for own readings"),
        Some(None) => println!("server    has no own readings"),
        Some(Some(s)) => println!("server    has own readings up to seq {s}"),
    }
    crate::radio::print_neighbours(None);
}

/// Console `time <epoch>`: the time beacons carry, until the server's replaces it.
pub fn set_time(epoch: u32) {
    CLOCK.lock(|c| c.set(Some((Instant::now(), epoch as i64))));
    BEACON_NOW.signal(());
}

/// Console `beacon`: start a round now.
pub fn beacon_now() {
    BEACON_NOW.signal(());
}
