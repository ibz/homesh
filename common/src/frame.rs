//! Radio frames. See DESIGN.md, "Frame format".
//!
//! ```text
//! 0      version (1)
//! 1      type
//! 2      ttl      decremented per hop; NOT authenticated (forwarders change it)
//! 3      flags
//! 4..10  src      end-to-end source (node MAC)
//! 10..16 dst      end-to-end destination (GATEWAY = 00.., BROADCAST = ff..)
//! 16..18 boot     sender's boot number
//! 18..22 ctr      sender's frame counter within the boot
//! 22..   payload  AES-128-CCM encrypted
//! last 8 tag
//! ```
//!
//! Nonce = src ‖ boot ‖ ctr ‖ 0x00 (13 bytes). `(src, boot, ctr)` never repeats
//! because boot numbers are unique per power-up (see `entry::Payload::Boot`) and
//! `ctr` only increases within a boot.

use aes::Aes128;
use ccm::Ccm;
use ccm::aead::{AeadInOut, KeyInit};
use ccm::consts::{U8, U13};

use crate::pairing::{SEALED_LEN, Sealed};

pub type Addr = [u8; 6];
pub const GATEWAY: Addr = [0; 6];
pub const BROADCAST: Addr = [0xFF; 6];

pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 22;
pub const TAG_LEN: usize = 8;
/// ESP-NOW v1 payload limit.
pub const MAX_FRAME: usize = 250;
pub const MAX_PAYLOAD: usize = MAX_FRAME - HEADER_LEN - TAG_LEN;
pub const DEFAULT_TTL: u8 = 16;

type Cipher = Ccm<Aes128, U8, U13>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Beacon = 1,
    Data = 2,
    Ack = 3,
    Info = 4,
    /// A paired node passes on a new device's JOIN (to the gateway).
    JoinReq = 6,
    /// The gateway's answer, sealed network key, to the node that passed the
    /// JOIN on; it hands it over as a plaintext WELCOME.
    JoinOk = 7,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Kind::Beacon,
            2 => Kind::Data,
            3 => Kind::Ack,
            4 => Kind::Info,
            6 => Kind::JoinReq,
            7 => Kind::JoinOk,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub ttl: u8,
    pub flags: u8,
    pub src: Addr,
    pub dst: Addr,
    pub boot: u16,
    pub ctr: u32,
}

impl Header {
    fn encode(&self, b: &mut [u8]) {
        b[0] = VERSION;
        b[1] = self.kind as u8;
        b[2] = self.ttl;
        b[3] = self.flags;
        b[4..10].copy_from_slice(&self.src);
        b[10..16].copy_from_slice(&self.dst);
        b[16..18].copy_from_slice(&self.boot.to_le_bytes());
        b[18..22].copy_from_slice(&self.ctr.to_le_bytes());
    }

    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < HEADER_LEN || b[0] != VERSION {
            return None;
        }
        Some(Header {
            kind: Kind::from_u8(b[1])?,
            ttl: b[2],
            flags: b[3],
            src: b[4..10].try_into().ok()?,
            dst: b[10..16].try_into().ok()?,
            boot: u16::from_le_bytes([b[16], b[17]]),
            ctr: u32::from_le_bytes([b[18], b[19], b[20], b[21]]),
        })
    }

    fn nonce(&self) -> [u8; 13] {
        let mut n = [0u8; 13];
        n[0..6].copy_from_slice(&self.src);
        n[6..8].copy_from_slice(&self.boot.to_le_bytes());
        n[8..12].copy_from_slice(&self.ctr.to_le_bytes());
        n
    }
}

/// Header bytes as authenticated data: everything except the ttl.
fn aad(header_bytes: &[u8]) -> [u8; HEADER_LEN] {
    let mut a = [0u8; HEADER_LEN];
    a.copy_from_slice(&header_bytes[..HEADER_LEN]);
    a[2] = 0;
    a
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    TooLong,
    Malformed,
    BadTag,
}

/// Seals and opens frames with the network key.
pub struct Sealer {
    cipher: Cipher,
}

impl Sealer {
    pub fn new(key: &[u8; 16]) -> Self {
        Self { cipher: Cipher::new(key.into()) }
    }

    /// Build a frame into `out`; returns its length.
    pub fn seal(&self, h: &Header, payload: &[u8], out: &mut [u8; MAX_FRAME]) -> Result<usize, FrameError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(FrameError::TooLong);
        }
        h.encode(&mut out[..HEADER_LEN]);
        let end = HEADER_LEN + payload.len();
        out[HEADER_LEN..end].copy_from_slice(payload);
        let a = aad(out);
        let tag = self
            .cipher
            .encrypt_inout_detached(&h.nonce().into(), &a, (&mut out[HEADER_LEN..end]).into())
            .map_err(|_| FrameError::TooLong)?;
        out[end..end + TAG_LEN].copy_from_slice(&tag);
        Ok(end + TAG_LEN)
    }

    /// Verify and decrypt a frame in place. Returns the header and the payload.
    pub fn open<'a>(&self, frame: &'a mut [u8]) -> Result<(Header, &'a [u8]), FrameError> {
        if frame.len() < HEADER_LEN + TAG_LEN || frame.len() > MAX_FRAME {
            return Err(FrameError::Malformed);
        }
        let h = Header::decode(frame).ok_or(FrameError::Malformed)?;
        let a = aad(frame);
        let (body, tag) = frame.split_at_mut(frame.len() - TAG_LEN);
        let tag: [u8; TAG_LEN] = (&*tag).try_into().map_err(|_| FrameError::Malformed)?;
        let payload = &mut body[HEADER_LEN..];
        self.cipher
            .decrypt_inout_detached(&h.nonce().into(), &a, payload.into(), &tag.into())
            .map_err(|_| FrameError::BadTag)?;
        Ok((h, payload))
    }
}

/// Change the ttl of a sealed frame (forwarding); the tag stays valid.
pub fn set_ttl(frame: &mut [u8], ttl: u8) {
    if frame.len() > 2 {
        frame[2] = ttl;
    }
}

// ---- payloads ------------------------------------------------------------------

/// Little helper for bounds-checked payload reading.
struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (a, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
}

/// A beacon round: a gateway starts a new one every beacon interval, and
/// nodes pass it on. Rounds of one gateway (`root`) are ordered by its boot,
/// then by `n` (with wrap-around). Rounds of different gateways aren't
/// ordered: there can be several gateways (DESIGN.md, "Several gateways").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Round {
    /// The gateway's address.
    pub root: Addr,
    pub boot: u16,
    pub n: u16,
}

impl Round {
    /// Set in `boot` by a radio-only test gateway (no server; it ACKs
    /// readings itself). Keeps its rounds apart from the same board's rounds
    /// as a real gateway, so a node sees the change (and asks again what the
    /// server has). Not part of the order: the next boot is newer.
    pub const TEST: u16 = 0x8000;

    pub fn is_test(&self) -> bool {
        self.boot & Self::TEST != 0
    }

    /// True if `self` is strictly newer than `other`, of the same gateway.
    pub fn newer_than(&self, other: &Round) -> bool {
        if self.root != other.root {
            return false;
        }
        let (a, b) = (self.boot & !Self::TEST, other.boot & !Self::TEST);
        if a != b {
            return a > b;
        }
        if self.boot != other.boot {
            // Same boot number, test and not: can't be (a boot is one or the other).
            return false;
        }
        (self.n.wrapping_sub(other.n) as i16) > 0
    }

    /// How many rounds `self` is behind `newer` (0 if not behind, or another
    /// boot or gateway).
    pub fn behind(&self, newer: &Round) -> u16 {
        if self.root != newer.root || self.boot != newer.boot || !newer.newer_than(self) {
            return 0;
        }
        newer.n.wrapping_sub(self.n)
    }
}

/// Broadcast by the gateway every round, and re-broadcast by each node when it
/// gets a new round from its parent. See DESIGN.md, "Topology".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Beacon {
    /// Hops from the gateway (gateway = 0).
    pub hops: u8,
    /// Path cost to the gateway (gateway = 0): each link adds 1 to 3 by its
    /// signal (`tree::link_cost`). Appended last, so older firmware, which
    /// ignores trailing bytes, still reads the rest; a beacon from older
    /// firmware has none and counts as `hops` (every link strong).
    pub cost: u8,
    /// Unix seconds, 0 if unknown.
    pub epoch: u32,
    pub round: Round,
    /// The sender's parent (all zero for the gateway).
    pub parent: Addr,
}

impl Beacon {
    pub const LEN: usize = 22;
    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0] = self.hops;
        out[1..5].copy_from_slice(&self.epoch.to_le_bytes());
        out[5..7].copy_from_slice(&self.round.boot.to_le_bytes());
        out[7..9].copy_from_slice(&self.round.n.to_le_bytes());
        out[9..15].copy_from_slice(&self.parent);
        out[15..21].copy_from_slice(&self.round.root);
        out[21] = self.cost;
        Self::LEN
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        let (hops, epoch, boot, n, parent) = (r.u8()?, r.u32()?, r.u16()?, r.u16()?, r.take()?);
        let root = r.take()?;
        let cost = r.u8().unwrap_or(hops);
        Some(Beacon { hops, cost, epoch, round: Round { root, boot, n }, parent })
    }
}

/// End-to-end acknowledgement from the server (via the gateway).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ack {
    /// Highest seq the server has stored, `None` if it has nothing from this node.
    pub acked: Option<u32>,
}

impl Ack {
    pub const LEN: usize = 5;
    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0] = self.acked.is_some() as u8;
        out[1..5].copy_from_slice(&self.acked.unwrap_or(0).to_le_bytes());
        Self::LEN
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        let known = r.u8()?;
        let seq = r.u32()?;
        Some(Ack { acked: (known != 0).then_some(seq) })
    }
}

pub mod caps {
    pub const TEMP: u16 = 1 << 0;
    pub const HUM: u16 = 1 << 1;
    /// DS18B20 probes attached (see `Info::probes`).
    pub const PROBES: u16 = 1 << 2;
    /// Air pressure (BME280/BMP280).
    pub const PRESS: u16 = 1 << 4;
}

/// Node status, sent at boot (asks for an Ack) and periodically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub fw: [u8; 3],
    pub caps: u16,
    pub hops: u8,
    pub parent: Addr,
    pub rssi: i8,
    pub uptime: u32,
    /// Probe ROM code per slot (see `probes`).
    pub probes: [Option<[u8; 8]>; 4],
}

impl Info {
    /// Longest encoding: all four probe slots filled.
    pub const MAX_LEN: usize = 18 + 4 * 8;
    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0..3].copy_from_slice(&self.fw);
        out[3..5].copy_from_slice(&self.caps.to_le_bytes());
        out[5] = self.hops;
        out[6..12].copy_from_slice(&self.parent);
        out[12] = self.rssi as u8;
        out[13..17].copy_from_slice(&self.uptime.to_le_bytes());
        let mut o = 18;
        out[17] = 0;
        for (i, rom) in self.probes.iter().enumerate() {
            if let Some(rom) = rom {
                out[17] |= 1 << i;
                out[o..o + 8].copy_from_slice(rom);
                o += 8;
            }
        }
        o
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        Some(Info {
            fw: r.take()?,
            caps: r.u16()?,
            hops: r.u8()?,
            parent: r.take()?,
            rssi: r.u8()? as i8,
            uptime: r.u32()?,
            probes: {
                let mask = r.u8()?;
                let mut p = [None; 4];
                for (i, slot) in p.iter_mut().enumerate() {
                    if mask & (1 << i) != 0 {
                        *slot = Some(r.take()?);
                    }
                }
                p
            },
        })
    }
}

/// What one log entry measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Values {
    /// The node's own sensors (SHT4x and/or BMx280): centi-°C, centi-%RH, and
    /// air pressure in Pa (nodes with a BMx280).
    Main { temp: Option<i16>, hum: Option<u16>, press: Option<u32> },
    /// DS18B20 probes by slot, centi-°C.
    Probes { temps: [Option<i16>; 4] },
}

/// One log entry in a DATA frame. `time` is epoch seconds for a timed frame, or
/// uptime seconds (of the frame's `boot`) for an untimed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataRecord {
    pub seq: u32,
    pub time: u32,
    pub values: Values,
}

/// A record: seq u32, time u32, tag u8, then by tag:
/// 0 main: temp i16, hum u16; 4 main with pressure: temp i16, hum u16, Pa u32;
/// 5 probes: four temps i16 (slots 1-4). (Tags 1-3 are unused.)
const RECORD_HEAD_LEN: usize = 9;
const DATA_HEADER_LEN: usize = 4;
/// Record count limit, reached with the shortest records (13 bytes).
pub const MAX_RECORDS: usize = (MAX_PAYLOAD - DATA_HEADER_LEN) / (RECORD_HEAD_LEN + 4);
const DATA_UNTIMED: u8 = 1;
const TAG_MAIN: u8 = 0;
const TAG_MAIN_PRESS: u8 = 4;
const TAG_PROBES: u8 = 5;

impl Values {
    /// Encoded length of a record holding these values.
    pub fn record_len(&self) -> usize {
        RECORD_HEAD_LEN + if matches!(self, Values::Main { press: None, .. }) { 4 } else { 8 }
    }
}

/// Readings, all timed or all untimed (then all from the same `boot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Data {
    pub untimed: bool,
    pub boot: u16,
    pub records: heapless::Vec<DataRecord, MAX_RECORDS>,
}

impl Data {
    pub fn encoded_len(&self) -> usize {
        DATA_HEADER_LEN + self.records.iter().map(|r| r.values.record_len()).sum::<usize>()
    }

    /// Whether `v` fits in this frame as one more record.
    pub fn has_room(&self, v: &Values) -> bool {
        !self.records.is_full() && self.encoded_len() + v.record_len() <= MAX_PAYLOAD
    }

    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0] = if self.untimed { DATA_UNTIMED } else { 0 };
        out[1] = self.records.len() as u8;
        out[2..4].copy_from_slice(&self.boot.to_le_bytes());
        let mut o = DATA_HEADER_LEN;
        let t = |v: Option<i16>| v.unwrap_or(i16::MIN).to_le_bytes();
        for r in &self.records {
            out[o..o + 4].copy_from_slice(&r.seq.to_le_bytes());
            out[o + 4..o + 8].copy_from_slice(&r.time.to_le_bytes());
            let v = &mut out[o + RECORD_HEAD_LEN..];
            out[o + 8] = match r.values {
                Values::Main { temp, hum, press } => {
                    v[0..2].copy_from_slice(&t(temp));
                    v[2..4].copy_from_slice(&hum.unwrap_or(u16::MAX).to_le_bytes());
                    match press {
                        Some(p) => {
                            v[4..8].copy_from_slice(&p.to_le_bytes());
                            TAG_MAIN_PRESS
                        }
                        None => TAG_MAIN,
                    }
                }
                Values::Probes { temps } => {
                    for (i, temp) in temps.iter().enumerate() {
                        v[2 * i..2 * i + 2].copy_from_slice(&t(*temp));
                    }
                    TAG_PROBES
                }
            };
            o += r.values.record_len();
        }
        o
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        let flags = r.u8()?;
        let n = r.u8()? as usize;
        let boot = r.u16()?;
        if n > MAX_RECORDS {
            return None;
        }
        let temp = |v: u16| Some(v as i16).filter(|&t| t != i16::MIN);
        let mut records = heapless::Vec::new();
        for _ in 0..n {
            let seq = r.u32()?;
            let time = r.u32()?;
            let tag = r.u8()?;
            let values = match tag {
                TAG_MAIN | TAG_MAIN_PRESS => {
                    let (a, b) = (r.u16()?, r.u16()?);
                    let press = if tag == TAG_MAIN_PRESS { Some(r.u32()?) } else { None };
                    Values::Main { temp: temp(a), hum: Some(b).filter(|&h| h != u16::MAX), press }
                }
                TAG_PROBES => Values::Probes { temps: [temp(r.u16()?), temp(r.u16()?), temp(r.u16()?), temp(r.u16()?)] },
                _ => return None,
            };
            records.push(DataRecord { seq, time, values }).ok()?;
        }
        Some(Data { untimed: flags & DATA_UNTIMED != 0, boot, records })
    }
}

/// [`Kind::JoinReq`]: `node` (the new device) asked to join with X25519 key `key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinReq {
    pub node: Addr,
    pub key: [u8; 32],
}

impl JoinReq {
    pub const LEN: usize = 38;
    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[..6].copy_from_slice(&self.node);
        out[6..38].copy_from_slice(&self.key);
        Self::LEN
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        Some(JoinReq { node: r.take()?, key: r.take()? })
    }
}

/// [`Kind::JoinOk`]: the network key sealed for `node`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinOk {
    pub node: Addr,
    pub sealed: Sealed,
}

impl JoinOk {
    pub const LEN: usize = 6 + SEALED_LEN;
    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[..6].copy_from_slice(&self.node);
        out[6..Self::LEN].copy_from_slice(&self.sealed);
        Self::LEN
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Rd(b);
        Some(JoinOk { node: r.take()?, sealed: r.take()? })
    }
}

/// Plaintext frames, between a device without the network key and its
/// neighbour: they can't be sealed. Told apart from sealed frames by the
/// first byte. Nothing in them is secret, and nothing in them is trusted:
/// a JOIN only asks; a WELCOME only helps its own recipient, who verifies it.
pub mod plain {
    use super::{Addr, Rd, SEALED_LEN, Sealed};

    pub const MAGIC: u8 = 0x50;
    const JOIN: u8 = 1;
    const WELCOME: u8 = 2;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Plain {
        /// Broadcast by a device without the network key: its X25519 key.
        Join { key: [u8; 32] },
        /// To `to`: the network key, sealed to its JOIN key.
        Welcome { to: Addr, sealed: Sealed },
    }

    pub const MAX_LEN: usize = 2 + 6 + SEALED_LEN;

    impl Plain {
        pub fn encode(&self, out: &mut [u8; MAX_LEN]) -> usize {
            out[0] = MAGIC;
            match self {
                Plain::Join { key } => {
                    out[1] = JOIN;
                    out[2..34].copy_from_slice(key);
                    34
                }
                Plain::Welcome { to, sealed } => {
                    out[1] = WELCOME;
                    out[2..8].copy_from_slice(to);
                    out[8..MAX_LEN].copy_from_slice(sealed);
                    MAX_LEN
                }
            }
        }

        pub fn decode(b: &[u8]) -> Option<Self> {
            let mut r = Rd(b);
            if r.u8()? != MAGIC {
                return None;
            }
            match r.u8()? {
                JOIN => Some(Plain::Join { key: r.take()? }),
                WELCOME => Some(Plain::Welcome { to: r.take()?, sealed: r.take()? }),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = *b"0123456789abcdef";

    fn header(kind: Kind) -> Header {
        Header { kind, ttl: DEFAULT_TTL, flags: 0, src: [2, 0, 0, 0, 0, 1], dst: GATEWAY, boot: 7, ctr: 42 }
    }

    #[test]
    fn seal_open_roundtrip() {
        let s = Sealer::new(&KEY);
        let mut buf = [0u8; MAX_FRAME];
        let beacon = Beacon { hops: 0, cost: 0, epoch: 1_796_342_280, round: Round { root: [9; 6], boot: 3, n: 9 }, parent: [0; 6] };
        let mut p = [0u8; Beacon::LEN];
        let n = beacon.encode(&mut p);
        let len = s.seal(&header(Kind::Beacon), &p[..n], &mut buf).unwrap();
        assert_eq!(len, HEADER_LEN + Beacon::LEN + TAG_LEN);
        // Payload is not in clear text.
        assert_ne!(&buf[HEADER_LEN..HEADER_LEN + n], &p[..n]);

        let mut frame = buf[..len].to_vec();
        let (h, payload) = s.open(&mut frame).unwrap();
        assert_eq!(h, header(Kind::Beacon));
        assert_eq!(Beacon::decode(payload), Some(beacon));
    }

    #[test]
    fn beacon_cost_is_backward_compatible() {
        let b = Beacon { hops: 2, cost: 5, epoch: 7, round: Round { root: [9; 6], boot: 3, n: 9 }, parent: [1; 6] };
        let mut p = [0u8; Beacon::LEN];
        b.encode(&mut p);
        assert_eq!(Beacon::decode(&p), Some(b));
        // From older firmware (no cost byte): every link counts as strong.
        assert_eq!(Beacon::decode(&p[..21]), Some(Beacon { cost: 2, ..b }));
        assert_eq!(Beacon::decode(&p[..20]), None);
    }

    #[test]
    fn ttl_can_change_anything_else_cannot() {
        let s = Sealer::new(&KEY);
        let mut buf = [0u8; MAX_FRAME];
        let len = s.seal(&header(Kind::Ack), &[1, 2, 3, 4, 5], &mut buf).unwrap();

        let mut f = buf[..len].to_vec();
        set_ttl(&mut f, 3);
        assert_eq!(s.open(&mut f).unwrap().0.ttl, 3);

        for i in (0..len).filter(|&i| i != 2) {
            let mut f = buf[..len].to_vec();
            f[i] ^= 0x01;
            assert!(s.open(&mut f).is_err(), "tamper at byte {i} accepted");
        }

        let other = Sealer::new(b"fedcba9876543210");
        let mut f = buf[..len].to_vec();
        assert_eq!(other.open(&mut f).unwrap_err(), FrameError::BadTag);
    }

    #[test]
    fn pressure_records_are_longer() {
        let mut d = Data { untimed: false, boot: 0, records: heapless::Vec::new() };
        let press = |i: u32| Values::Main { temp: Some(2000), hum: None, press: Some(101_325 - i) };
        let mut i = 0;
        while d.has_room(&press(i)) {
            d.records.push(DataRecord { seq: i, time: 60 * i, values: press(i) }).unwrap();
            i += 1;
        }
        assert_eq!(d.records.len(), 12);
        // Room is counted in bytes: a shorter record fits where a longer one doesn't.
        d.records.pop();
        let plain = Values::Main { temp: None, hum: Some(1), press: None };
        for seq in [98, 99] {
            assert!(d.has_room(&plain));
            d.records.push(DataRecord { seq, time: 0, values: plain }).unwrap();
        }
        assert!(!d.has_room(&plain) && d.records.len() < MAX_RECORDS);
        let mut p = [0u8; MAX_PAYLOAD];
        let n = d.encode(&mut p);
        assert_eq!(n, d.encoded_len());
        assert!(n <= MAX_PAYLOAD);
        assert_eq!(Data::decode(&p[..n]), Some(d.clone()));
        assert_eq!(Data::decode(&p[..n - 1]), None, "truncated");
    }

    #[test]
    fn data_fills_a_frame() {
        let mut d = Data { untimed: true, boot: 9, records: heapless::Vec::new() };
        for i in 0.. {
            let temp = if i == 3 { None } else { Some(-120 + i as i16) };
            let values = match i % 3 {
                0 => Values::Main { temp, hum: Some(4500), press: None },
                1 => Values::Main { temp, hum: None, press: Some(99_000 + i) },
                _ => Values::Probes { temps: [Some(-5500), None, temp, None] },
            };
            if !d.has_room(&values) {
                break;
            }
            d.records.push(DataRecord { seq: 100 + i, time: 60 * i, values }).unwrap();
        }
        assert!(d.records.len() > 12 && d.records.len() < MAX_RECORDS, "mixed lengths: {}", d.records.len());
        let mut p = [0u8; MAX_PAYLOAD];
        let n = d.encode(&mut p);
        assert_eq!(n, d.encoded_len());
        assert!(n <= MAX_PAYLOAD);
        assert_eq!(MAX_RECORDS, 16);
        assert_eq!(Data::decode(&p[..n]), Some(d.clone()));

        let s = Sealer::new(&KEY);
        let mut buf = [0u8; MAX_FRAME];
        let len = s.seal(&header(Kind::Data), &p[..n], &mut buf).unwrap();
        assert!(len <= MAX_FRAME);
        let (_, payload) = s.open(&mut buf[..len]).unwrap();
        assert_eq!(Data::decode(payload), Some(d));
    }

    #[test]
    fn round_order() {
        let r = |boot, n| Round { root: [1; 6], boot, n };
        assert!(r(1, 5).newer_than(&r(1, 4)));
        assert!(!r(1, 4).newer_than(&r(1, 4)));
        assert!(r(1, 2).newer_than(&r(1, 65_530)), "wraps");
        assert!(r(2, 0).newer_than(&r(1, 900)), "gateway reboot");
        let test = r(5 | Round::TEST, 0);
        assert!(test.is_test() && !r(5, 0).is_test());
        assert!(test.newer_than(&r(4, 50)) && r(6, 0).newer_than(&test), "boots in order, test or not");
        assert_ne!(test.boot, r(5, 0).boot, "a node sees the change");
        assert_eq!(r(1, 4).behind(&r(1, 7)), 3);
        assert_eq!(r(1, 7).behind(&r(1, 4)), 0);
        assert_eq!(r(1, 7).behind(&r(2, 0)), 0);
        let other = Round { root: [2; 6], boot: 9, n: 9 };
        assert!(!other.newer_than(&r(1, 1)) && !r(1, 1).newer_than(&other), "gateways aren't ordered");
        assert_eq!(r(1, 1).behind(&other), 0);
    }

    #[test]
    fn small_payloads_roundtrip() {
        let mut p = [0u8; 32];
        for a in [Ack { acked: None }, Ack { acked: Some(0) }, Ack { acked: Some(u32::MAX) }] {
            let n = a.encode(&mut p);
            assert_eq!(Ack::decode(&p[..n]), Some(a));
        }
        let i = Info {
            fw: [0, 1, 2],
            caps: caps::TEMP | caps::PRESS,
            hops: 2,
            parent: [1; 6],
            rssi: -71,
            uptime: 99,
            probes: [None, Some([0x28, 1, 2, 3, 4, 5, 6, 7]), None, Some([0x28; 8])],
        };
        let mut p = [0u8; Info::MAX_LEN];
        let n = i.encode(&mut p);
        assert_eq!(n, 18 + 16);
        assert_eq!(Info::decode(&p[..n]), Some(i));
        let full = Info { probes: [Some([9; 8]); 4], ..i };
        assert_eq!(full.encode(&mut p), Info::MAX_LEN);
        assert_eq!(Info::decode(&p[..Info::MAX_LEN]), Some(full));
        assert_eq!(Data::decode(&[0, 5, 0, 0]), None, "count larger than payload");
    }

    #[test]
    fn pairing_frames() {
        use plain::Plain;
        let j = JoinReq { node: [1; 6], key: [2; 32] };
        let mut b = [0u8; MAX_PAYLOAD];
        let n = j.encode(&mut b);
        assert_eq!(JoinReq::decode(&b[..n]), Some(j));
        let o = JoinOk { node: [1; 6], sealed: [3; SEALED_LEN] };
        let n = o.encode(&mut b);
        assert_eq!(JoinOk::decode(&b[..n]), Some(o));
        let mut p = [0u8; plain::MAX_LEN];
        for f in [Plain::Join { key: [4; 32] }, Plain::Welcome { to: [5; 6], sealed: [6; SEALED_LEN] }] {
            let n = f.encode(&mut p);
            assert_eq!(Plain::decode(&p[..n]), Some(f));
        }
        assert_ne!(plain::MAGIC, VERSION, "told apart from sealed frames");
    }
}
