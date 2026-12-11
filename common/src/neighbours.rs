//! Signal strength of the devices this one hears directly, for the console
//! (`net`). Fed with every authentic frame's RSSI; a device not heard for
//! [`FORGET_MS`] drops out.

use crate::frame::Addr;

/// How many neighbours are kept (the strongest win when it's full).
pub const MAX: usize = 12;
/// A neighbour not heard for this long is forgotten.
pub const FORGET_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neighbour {
    pub mac: Addr,
    /// The last frame's RSSI, dBm.
    pub last: i8,
    pub min: i8,
    pub max: i8,
    pub frames: u32,
    /// When last heard (ms since boot).
    pub heard: u64,
    /// Running average, dBm × 16 (each frame counts 1/8).
    avg16: i32,
}

impl Neighbour {
    /// Running average, dBm.
    pub fn avg(&self) -> i8 {
        (self.avg16 + 8).div_euclid(16).clamp(-128, 127) as i8
    }
}

#[derive(Default)]
pub struct Neighbours {
    list: [Option<Neighbour>; MAX],
}

impl Neighbours {
    pub const fn new() -> Self {
        Self { list: [None; MAX] }
    }

    /// A frame from `mac` arrived with `rssi`.
    pub fn heard(&mut self, mac: Addr, rssi: i8, now: u64) {
        self.forget(now);
        if let Some(n) = self.list.iter_mut().flatten().find(|n| n.mac == mac) {
            n.last = rssi;
            n.min = n.min.min(rssi);
            n.max = n.max.max(rssi);
            n.frames = n.frames.saturating_add(1);
            n.heard = now;
            n.avg16 += (i32::from(rssi) * 16 - n.avg16) / 8;
            return;
        }
        let new = Neighbour { mac, last: rssi, min: rssi, max: rssi, frames: 1, heard: now, avg16: i32::from(rssi) * 16 };
        // A free slot, else the weakest, if this one is stronger.
        let slot = match self.list.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let (i, weakest) = self
                    .list
                    .iter()
                    .enumerate()
                    .filter_map(|(i, n)| n.map(|n| (i, n)))
                    .min_by_key(|(_, n)| n.avg16)
                    .expect("full");
                if weakest.avg16 >= new.avg16 {
                    return;
                }
                i
            }
        };
        self.list[slot] = Some(new);
    }

    fn forget(&mut self, now: u64) {
        for n in &mut self.list {
            if n.is_some_and(|n| now.saturating_sub(n.heard) > FORGET_MS) {
                *n = None;
            }
        }
    }

    /// Those heard within [`FORGET_MS`], strongest (average) first.
    pub fn list(&mut self, now: u64) -> heapless::Vec<Neighbour, MAX> {
        self.forget(now);
        let mut v: heapless::Vec<Neighbour, MAX> = self.list.iter().flatten().copied().collect();
        v.sort_unstable_by_key(|n| core::cmp::Reverse(n.avg16));
        v
    }
}

/// In words, for people walking a board around. A parent must be above
/// [`crate::tree::MIN_RSSI`] (-90 dBm).
pub fn quality(rssi: i8) -> &'static str {
    match rssi {
        -60..=0 => "strong",
        -70..=-61 => "good",
        -80..=-71 => "fair",
        -89..=-81 => "weak: may drop",
        _ => "too weak",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(i: u8) -> Addr {
        [2, 0, 0, 0, 0, i]
    }

    #[test]
    fn tracks_and_averages() {
        let mut n = Neighbours::new();
        n.heard(mac(1), -60, 0);
        for _ in 0..40 {
            n.heard(mac(1), -80, 1000);
        }
        let l = n.list(1000);
        assert_eq!(l.len(), 1);
        let a = l[0];
        assert_eq!((a.last, a.min, a.max, a.frames), (-80, -80, -60, 41));
        assert!((-80..=-79).contains(&a.avg()), "{}", a.avg());
    }

    #[test]
    fn strongest_first_and_forgotten() {
        let mut n = Neighbours::new();
        n.heard(mac(1), -85, 0);
        n.heard(mac(2), -50, 0);
        n.heard(mac(3), -70, FORGET_MS);
        let l = n.list(FORGET_MS);
        assert_eq!(l.iter().map(|n| n.mac[5]).collect::<Vec<_>>(), [2, 3, 1]);
        let l = n.list(FORGET_MS + 1);
        assert_eq!(l.iter().map(|n| n.mac[5]).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn full_keeps_the_strongest() {
        let mut n = Neighbours::new();
        for i in 0..MAX as u8 {
            n.heard(mac(i), -60 - i as i8, 0);
        }
        n.heard(mac(100), -95, 0); // weaker than all: not kept
        assert!(!n.list(0).iter().any(|x| x.mac[5] == 100));
        n.heard(mac(101), -55, 0); // stronger: replaces the weakest
        let l = n.list(0);
        assert_eq!(l.len(), MAX);
        assert_eq!(l[0].mac[5], 101);
        assert!(!l.iter().any(|x| x.mac[5] == MAX as u8 - 1));
    }

    #[test]
    fn words() {
        assert_eq!(quality(-55), "strong");
        assert_eq!(quality(-70), "good");
        assert_eq!(quality(-80), "fair");
        assert_eq!(quality(-85), "weak: may drop");
        assert_eq!(quality(-90), "too weak");
    }
}
