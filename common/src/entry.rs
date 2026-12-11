//! On-flash entry format (16 bytes, little-endian).
//!
//! ```text
//! 0      kind     0xA1 = reading, 0xA2 = time anchor, 0xA3 = boot marker,
//!                 0xA5 = probes, 0xA7 = probe slot (high nibble doubles
//!                 as a magic; 0xA4, once relay state, is no longer used)
//! 1      crc8     over bytes 0 and 2..16, then the entry's seq (u32 LE)
//! 2..4   boot     u16, boot counter
//! 4..8   uptime   u32, seconds since boot
//! 8..16  payload  reading: temp i16 (centi-°C), hum u16 (centi-%RH),
//!                          pressure u32 (Pa)
//!                 anchor:  epoch u32 (Unix seconds at `uptime`)
//!                 boot:    zero
//!                 probes:  four temps i16 (centi-°C), slots 1-4
//!                 slot:    probe ROM code bytes 0..7 (family + serial; its
//!                          CRC byte is recomputed), then slot 0..3
//! ```
//!
//! The seq is not stored: it follows from the entry's position in the log
//! (see [`crate::log`]). It is still covered by the crc, so an entry read at
//! the wrong position fails it.
//!
//! A boot marker is written at every power-up before the radio is used. It makes
//! sure each `boot` number appears in the log, so it is never reused: radio
//! nonces are built from `(node, boot, counter)` and must never repeat.
//!
//! A missing value (sensor error, no such sensor, empty slot) is `i16::MIN` /
//! `u16::MAX` / `u32::MAX`. An erased slot is all 0xFF.

use crate::crc::crc8;

pub const ENTRY_SIZE: usize = 16;

const KIND_READING: u8 = 0xA1;
const KIND_ANCHOR: u8 = 0xA2;
const KIND_BOOT: u8 = 0xA3;
const KIND_PROBES: u8 = 0xA5;
const KIND_PROBE_SLOT: u8 = 0xA7;
const TEMP_NONE: i16 = i16::MIN;
const HUM_NONE: u16 = u16::MAX;
const PRESS_NONE: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload {
    /// The node's own sensors: centi-°C, centi-%RH, Pa. `None` if the sensor
    /// failed or the node has none for that value (pressure: no BMx280).
    Reading { temp: Option<i16>, hum: Option<u16>, press: Option<u32> },
    /// The node learned that `uptime` (of this boot) corresponds to `epoch`.
    Anchor { epoch: u32 },
    /// Written once at power-up.
    Boot,
    /// DS18B20 readings, centi-°C, by slot; `None` for an error or an empty slot.
    Probes { temps: [Option<i16>; 4] },
    /// Probe `rom` has slot `slot` (0..3) from here on. Written when a probe is
    /// first seen, at boot and daily; the last one per slot wins.
    ProbeSlot { slot: u8, rom: [u8; 8] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub seq: u32,
    pub boot: u16,
    pub uptime: u32,
    pub payload: Payload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Blank,
    /// Not blank but not a valid entry: a write torn by power loss.
    Corrupt,
    Valid(Entry),
}

impl Entry {
    pub fn encode(&self) -> [u8; ENTRY_SIZE] {
        let mut b = [0u8; ENTRY_SIZE];
        b[2..4].copy_from_slice(&self.boot.to_le_bytes());
        b[4..8].copy_from_slice(&self.uptime.to_le_bytes());
        let p = &mut b[8..16];
        let temp = |t: Option<i16>| t.unwrap_or(TEMP_NONE).to_le_bytes();
        b[0] = match self.payload {
            Payload::Reading { temp: t, hum, press } => {
                p[0..2].copy_from_slice(&temp(t));
                p[2..4].copy_from_slice(&hum.unwrap_or(HUM_NONE).to_le_bytes());
                p[4..8].copy_from_slice(&press.unwrap_or(PRESS_NONE).to_le_bytes());
                KIND_READING
            }
            Payload::Anchor { epoch } => {
                p[0..4].copy_from_slice(&epoch.to_le_bytes());
                KIND_ANCHOR
            }
            Payload::Boot => KIND_BOOT,
            Payload::Probes { temps } => {
                for (i, t) in temps.iter().enumerate() {
                    p[2 * i..2 * i + 2].copy_from_slice(&temp(*t));
                }
                KIND_PROBES
            }
            Payload::ProbeSlot { slot, rom } => {
                p[0..7].copy_from_slice(&rom[..7]);
                p[7] = slot;
                KIND_PROBE_SLOT
            }
        };
        b[1] = checksum(&b, self.seq);
        b
    }

    /// Decode the entry found at the position of `seq`.
    pub fn decode(b: &[u8; ENTRY_SIZE], seq: u32) -> Slot {
        if b.iter().all(|&x| x == 0xFF) {
            return Slot::Blank;
        }
        if b[1] != checksum(b, seq) {
            return Slot::Corrupt;
        }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let temp = |i: usize| Some(u16_at(i) as i16).filter(|&t| t != TEMP_NONE);
        let payload = match b[0] {
            KIND_READING => Payload::Reading {
                temp: temp(8),
                hum: Some(u16_at(10)).filter(|&h| h != HUM_NONE),
                press: Some(u32_at(12)).filter(|&p| p != PRESS_NONE),
            },
            KIND_ANCHOR => Payload::Anchor { epoch: u32_at(8) },
            KIND_BOOT => Payload::Boot,
            KIND_PROBES => Payload::Probes { temps: [temp(8), temp(10), temp(12), temp(14)] },
            KIND_PROBE_SLOT => {
                let mut rom = [0u8; 8];
                rom[..7].copy_from_slice(&b[8..15]);
                rom[7] = crate::onewire::crc8(&rom[..7]);
                Payload::ProbeSlot { slot: b[15], rom }
            }
            _ => return Slot::Corrupt,
        };
        Slot::Valid(Entry { boot: u16_at(2), seq, uptime: u32_at(4), payload })
    }
}

fn checksum(b: &[u8; ENTRY_SIZE], seq: u32) -> u8 {
    let mut buf = [0u8; ENTRY_SIZE - 1 + 4];
    buf[0] = b[0];
    buf[1..ENTRY_SIZE - 1].copy_from_slice(&b[2..]);
    buf[ENTRY_SIZE - 1..].copy_from_slice(&seq.to_le_bytes());
    crc8(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_rom() -> [u8; 8] {
        let mut rom = [0x28, 0x5f, 0x4e, 0x3d, 0x2c, 0x1b, 0x0a, 0];
        rom[7] = crate::onewire::crc8(&rom[..7]);
        rom
    }

    #[test]
    fn roundtrip() {
        let reading = |temp, hum, press| Payload::Reading { temp, hum, press };
        let entries = [
            Entry { seq: 7, boot: 3, uptime: 120, payload: reading(Some(-1234), Some(4567), None) },
            Entry { seq: 8, boot: 3, uptime: 180, payload: reading(Some(2140), None, Some(101_325)) },
            Entry { seq: u32::MAX - 1, boot: 65000, uptime: 0, payload: reading(None, None, None) },
            Entry { seq: 8, boot: 3, uptime: 130, payload: Payload::Anchor { epoch: 1_796_342_280 } },
            Entry { seq: 9, boot: 4, uptime: 0, payload: Payload::Boot },
            Entry { seq: 11, boot: 4, uptime: 60, payload: Payload::Probes { temps: [Some(-1800), None, None, Some(12500)] } },
            Entry { seq: 13, boot: 4, uptime: 7, payload: Payload::ProbeSlot { slot: 3, rom: probe_rom() } },
        ];
        for e in entries {
            assert_eq!(Entry::decode(&e.encode(), e.seq), Slot::Valid(e));
        }
    }

    #[test]
    fn blank_and_corrupt() {
        assert_eq!(Entry::decode(&[0xFF; 16], 1), Slot::Blank);
        let e = Entry { seq: 1, boot: 1, uptime: 1, payload: Payload::Anchor { epoch: 1 } };
        let mut b = e.encode();
        b[5] ^= 0x10;
        assert_eq!(Entry::decode(&b, 1), Slot::Corrupt);
        // A torn write leaves some bytes still erased.
        let mut torn = e.encode();
        torn[8..].fill(0xFF);
        assert_eq!(Entry::decode(&torn, 1), Slot::Corrupt);
        // Right bytes, wrong position.
        assert_eq!(Entry::decode(&e.encode(), 2), Slot::Corrupt);
    }
}
