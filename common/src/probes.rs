//! Which DS18B20 probe is in which slot (1..4 to people, 0..3 in code).
//!
//! A probe keeps its slot for good, across reboots and unplugging: the
//! server's series for slot N is "that probe". A new probe takes the lowest
//! free slot; once all four have been used, the lowest slot whose probe is
//! currently missing. The table lives in the log as `ProbeSlot` entries.

use crate::onewire::Rom;

pub const MAX_PROBES: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Slots {
    roms: [Option<Rom>; MAX_PROBES],
}

impl Slots {
    /// Replay one `ProbeSlot` entry from the log (in log order).
    pub fn restore(&mut self, slot: u8, rom: Rom) {
        if (slot as usize) < MAX_PROBES {
            // A probe has one slot: drop it from any other.
            for r in self.roms.iter_mut().filter(|r| **r == Some(rom)) {
                *r = None;
            }
            self.roms[slot as usize] = Some(rom);
        }
    }

    pub fn rom(&self, slot: usize) -> Option<&Rom> {
        self.roms.get(slot)?.as_ref()
    }

    pub fn slot_of(&self, rom: &Rom) -> Option<usize> {
        self.roms.iter().position(|r| r.as_ref() == Some(rom))
    }

    /// Give every `found` probe a slot (the first `MAX_PROBES` of them).
    /// Returns the slots that got a new probe: log a `ProbeSlot` for each.
    pub fn assign(&mut self, found: &[Rom]) -> heapless::Vec<u8, MAX_PROBES> {
        let mut changed = heapless::Vec::new();
        for rom in found {
            if self.slot_of(rom).is_some() {
                continue;
            }
            let free = self.roms.iter().position(Option::is_none);
            let absent = || self.roms.iter().position(|r| r.is_some_and(|r| !found.contains(&r)));
            let Some(slot) = free.or_else(absent) else { continue }; // more than 4 attached
            self.roms[slot] = Some(*rom);
            let _ = changed.push(slot as u8);
        }
        changed
    }

    /// Slots with a probe assigned, as a bitmask.
    pub fn used(&self) -> u8 {
        self.roms.iter().enumerate().filter(|(_, r)| r.is_some()).fold(0, |m, (i, _)| m | 1 << i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rom(n: u8) -> Rom {
        [0x28, n, 0, 0, 0, 0, 0, 0]
    }

    #[test]
    fn slots_are_sticky() {
        let mut s = Slots::default();
        assert_eq!(s.assign(&[rom(1), rom(2)]).as_slice(), &[0, 1]);
        assert_eq!(s.assign(&[rom(2), rom(1)]).as_slice(), &[] as &[u8], "same probes, other order");
        // Probe 1 unplugged, a new one plugged in: it takes a free slot, not 1's.
        assert_eq!(s.assign(&[rom(2), rom(3)]).as_slice(), &[2]);
        assert_eq!(s.slot_of(&rom(1)), Some(0));
        assert_eq!(s.assign(&[rom(4)]).as_slice(), &[3]);
        assert_eq!(s.used(), 0b1111);
        // All slots used: a fifth probe takes the lowest slot whose probe is missing.
        assert_eq!(s.assign(&[rom(2), rom(5)]).as_slice(), &[0]);
        assert_eq!(s.slot_of(&rom(5)), Some(0));
        assert_eq!(s.slot_of(&rom(1)), None);
        // More than four attached: the extras get nothing.
        let mut s = Slots::default();
        assert_eq!(s.assign(&[rom(1), rom(2), rom(3), rom(4), rom(5)]).len(), 4);
        assert_eq!(s.slot_of(&rom(5)), None);
    }

    #[test]
    fn restores_from_log_order() {
        let mut s = Slots::default();
        s.restore(0, rom(1));
        s.restore(1, rom(2));
        s.restore(0, rom(3)); // slot 0 reassigned later
        s.restore(2, rom(2)); // a probe can only be in one slot
        s.restore(9, rom(9)); // out of range: ignored
        assert_eq!(s.rom(0), Some(&rom(3)));
        assert_eq!(s.rom(1), None);
        assert_eq!(s.rom(2), Some(&rom(2)));
        assert_eq!(s.assign(&[rom(3), rom(2)]).as_slice(), &[] as &[u8]);
    }
}
