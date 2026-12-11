//! ESP-NOW transport for homesh frames: sealing/opening, replay protection and
//! ESP-NOW peer bookkeeping. See DESIGN.md, "Radio network".
//!
//! Without the network key (a device not paired yet) only plaintext pairing
//! frames (`frame::plain`) get through; with it, those too, so a paired node
//! can pass a new device's JOIN on.

use esp_radio::esp_now::{EspNow, EspNowWifiInterface, PeerInfo};
use esp_radio::wifi::{Interface, WifiController};
use homesh_common::frame::plain::{self, Plain};
use homesh_common::frame::{Addr, BROADCAST, DEFAULT_TTL, GATEWAY, Header, Kind, MAX_FRAME, MAX_PAYLOAD, Sealer, set_ttl};
use homesh_common::pairing::NetKey;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;
use esp_println::println;
use homesh_common::neighbours::{self, Neighbours};
use homesh_common::replay::ReplayGuard;
use log::{debug, warn};

use crate::util::Mac;

/// Who this device hears directly, and how well (for `net`).
static HEARD: BlockingMutex<CriticalSectionRawMutex, RefCell<Neighbours>> =
    BlockingMutex::new(RefCell::new(Neighbours::new()));
/// `rssi` on the console: print every frame's signal until this uptime (s).
static WATCH_UNTIL: AtomicU32 = AtomicU32::new(0);
/// How long `rssi` prints before it stops by itself.
pub const WATCH_SECS: u32 = 10 * 60;

fn heard(link: Addr, rssi: i8) {
    let now = Instant::now();
    HEARD.lock(|h| h.borrow_mut().heard(link, rssi, now.as_millis()));
    if (now.as_secs() as u32) < WATCH_UNTIL.load(Ordering::Relaxed) {
        println!("rssi {} {rssi} dBm  {}", Mac(&link), neighbours::quality(rssi));
    }
}

/// `rssi`: start or stop printing each frame's signal. True if now on.
pub fn toggle_watch() -> bool {
    let now = Instant::now().as_secs() as u32;
    let on = WATCH_UNTIL.load(Ordering::Relaxed) <= now;
    WATCH_UNTIL.store(if on { now + WATCH_SECS } else { 0 }, Ordering::Relaxed);
    on
}

/// The `neighbours` part of `net`. `parent`: marked as such.
pub fn print_neighbours(parent: Option<Addr>) {
    let list = HEARD.lock(|h| h.borrow_mut().list(Instant::now().as_millis()));
    if list.is_empty() {
        println!("heard     nobody in the last 10 min");
        return;
    }
    println!("heard     signal (dBm): last, average, range; parents need better than -90");
    let now = Instant::now().as_millis();
    for n in list {
        println!(
            "  {}  {:>4} avg {:>4} ({}..{})  {:>4} frames  {:>3} s ago  {}{}",
            Mac(&n.mac),
            n.last,
            n.avg(),
            n.min,
            n.max,
            n.frames,
            now.saturating_sub(n.heard) / 1000,
            neighbours::quality(n.avg()),
            if Some(n.mac) == parent { "  (parent)" } else { "" }
        );
    }
}

/// All homesh radios use one fixed Wi-Fi channel (nothing joins an access point).
pub const CHANNEL: u8 = 1;
/// ESP-NOW allows 20 peers including the broadcast address.
const MAX_PEERS: usize = 16;

/// A frame from the radio.
pub enum Incoming {
    /// Addressed to this device (or broadcast).
    Local(Received),
    /// Authentic, new, addressed to someone else: pass it on unchanged. Its ttl
    /// has already been decremented.
    Relay(Relay),
    /// A plaintext pairing frame (JOIN or WELCOME); `link` is its sender.
    Plain { link: Addr, rssi: i8, frame: Plain },
}

pub struct Relay {
    pub link: Addr,
    pub header: Header,
    pub frame: heapless::Vec<u8, MAX_FRAME>,
}

pub struct Received {
    /// Link-layer sender (the neighbour that transmitted the frame).
    pub link: Addr,
    pub rssi: i8,
    pub header: Header,
    pub payload: heapless::Vec<u8, MAX_PAYLOAD>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    TooLong,
    Peer,
    /// Unicast was not acknowledged at the link layer.
    NoAck,
    /// No network key yet.
    NoKey,
}

pub struct Radio {
    _wifi: WifiController<'static>,
    esp: EspNow,
    sealer: Option<Sealer>,
    me: Addr,
    is_gateway: bool,
    boot: u16,
    ctr: u32,
    replay: ReplayGuard<160>,
    /// Separate guard for relayed frames: drops duplicates and loops.
    relay_replay: ReplayGuard<160>,
    peers: [Option<(Addr, u32)>; MAX_PEERS],
    clock: u32,
}

impl Radio {
    /// `boot` must be unique for this device (a boot marker written to the log
    /// before this call): together with the frame counter it forms the nonce.
    pub fn new(wifi: esp_hal::peripherals::WIFI<'static>, net_key: Option<NetKey>, boot: u16, is_gateway: bool) -> Self {
        let ctl = WifiController::new(wifi, Default::default()).expect("wifi init");
        let me = Interface::station().mac_address();
        let esp = ctl.esp_now();
        if let Err(e) = esp.set_channel(CHANNEL) {
            warn!("esp-now set_channel: {e:?}");
        }
        Self {
            _wifi: ctl,
            esp,
            sealer: net_key.as_ref().map(Sealer::new),
            me,
            is_gateway,
            boot,
            ctr: 0,
            replay: ReplayGuard::default(),
            relay_replay: ReplayGuard::default(),
            peers: [None; MAX_PEERS],
            clock: 0,
        }
    }

    /// Start sealing and opening frames with `key` (the gateway, once it has it).
    pub fn set_key(&mut self, key: &NetKey) {
        self.sealer = Some(Sealer::new(key));
    }

    /// Act as the gateway: accept frames for [`GATEWAY`], relay nothing.
    pub fn set_gateway(&mut self, on: bool) {
        self.is_gateway = on;
    }

    /// This device's address (its Wi-Fi station MAC).
    pub fn me(&self) -> Addr {
        self.me
    }

    /// Seal and transmit. `link` is the neighbour to transmit to (or
    /// [`BROADCAST`]); `dst` is the end-to-end destination in the header.
    pub async fn send(&mut self, link: &Addr, kind: Kind, dst: Addr, payload: &[u8]) -> Result<(), SendError> {
        let h = Header { kind, ttl: DEFAULT_TTL, flags: 0, src: self.me, dst, boot: self.boot, ctr: self.ctr };
        self.ctr = self.ctr.wrapping_add(1);
        let mut buf = [0u8; MAX_FRAME];
        let sealer = self.sealer.as_ref().ok_or(SendError::NoKey)?;
        let n = sealer.seal(&h, payload, &mut buf).map_err(|_| SendError::TooLong)?;
        if *link != BROADCAST {
            self.ensure_peer(link)?;
        }
        self.esp.send_async(link, &buf[..n]).await.map_err(|_| SendError::NoAck)
    }

    /// Transmit a plaintext pairing frame.
    pub async fn send_plain(&mut self, link: &Addr, frame: &Plain) -> Result<(), SendError> {
        let mut buf = [0u8; plain::MAX_LEN];
        let n = frame.encode(&mut buf);
        if *link != BROADCAST {
            self.ensure_peer(link)?;
        }
        self.esp.send_async(link, &buf[..n]).await.map_err(|_| SendError::NoAck)
    }

    /// Transmit an already sealed frame (relaying).
    pub async fn send_raw(&mut self, link: &Addr, frame: &[u8]) -> Result<(), SendError> {
        self.ensure_peer(link)?;
        self.esp.send_async(link, frame).await.map_err(|_| SendError::NoAck)
    }

    /// Wait for the next authentic, new frame. Cancel-safe: a frame is only
    /// taken once it is processed.
    pub async fn recv(&mut self) -> Incoming {
        loop {
            let r = self.esp.receive_async().await;
            let data = r.data();
            if data.len() > MAX_FRAME {
                continue;
            }
            let rssi = r.info.rx_control.rssi.clamp(-128, 127) as i8;
            if data.first() == Some(&plain::MAGIC) {
                if let Some(frame) = Plain::decode(data) {
                    heard(r.info.src_address, rssi);
                    return Incoming::Plain { link: r.info.src_address, rssi, frame };
                }
                continue;
            }
            let Some(sealer) = &self.sealer else {
                // Not paired: can't check it, but its signal still tells
                // whether this device hears the network at all.
                heard(r.info.src_address, rssi);
                continue;
            };
            let mut buf = [0u8; MAX_FRAME];
            buf[..data.len()].copy_from_slice(data);
            let (h, payload) = match sealer.open(&mut buf[..data.len()]) {
                Ok(x) => x,
                Err(e) => {
                    debug!("dropped frame from {:02x?}: {e:?}", r.info.src_address);
                    continue;
                }
            };
            if h.src == self.me {
                continue;
            }
            let for_me = h.dst == self.me || h.dst == BROADCAST || (self.is_gateway && h.dst == GATEWAY);
            if !for_me {
                // The gateway is the root: nothing passes through it.
                if self.is_gateway || h.ttl <= 1 || !self.relay_replay.accept(&h.src, h.boot, h.ctr) {
                    continue;
                }
                heard(r.info.src_address, rssi);
                let Ok(mut frame) = heapless::Vec::from_slice(data) else { continue };
                set_ttl(&mut frame, h.ttl - 1);
                return Incoming::Relay(Relay { link: r.info.src_address, header: h, frame });
            }
            if !self.replay.accept(&h.src, h.boot, h.ctr) {
                debug!("replayed/duplicate frame from {:02x?}", h.src);
                continue;
            }
            heard(r.info.src_address, rssi);
            let Ok(payload) = heapless::Vec::from_slice(payload) else { continue };
            return Incoming::Local(Received { link: r.info.src_address, rssi, header: h, payload });
        }
    }

    fn ensure_peer(&mut self, addr: &Addr) -> Result<(), SendError> {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        if let Some(p) = self.peers.iter_mut().flatten().find(|p| p.0 == *addr) {
            p.1 = now;
            return Ok(());
        }
        let slot = match self.peers.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = (0..MAX_PEERS).max_by_key(|&i| self.peers[i].map_or(0, |p| now.wrapping_sub(p.1))).unwrap_or(0);
                if let Some((old, _)) = self.peers[i] {
                    let _ = self.esp.remove_peer(&old);
                }
                i
            }
        };
        let peer = PeerInfo {
            interface: EspNowWifiInterface::Station,
            peer_address: *addr,
            lmk: None,
            channel: None,
            encrypt: false,
        };
        if !self.esp.peer_exists(addr) {
            self.esp.add_peer(peer).map_err(|_| SendError::Peer)?;
        }
        self.peers[slot] = Some((*addr, now));
        Ok(())
    }
}
