//! Replay protection: accept a frame only if its `(boot, ctr)` is greater than
//! the last one accepted from the same source.

use crate::frame::Addr;

#[derive(Clone, Copy)]
struct Seen {
    src: Addr,
    boot: u16,
    ctr: u32,
    used: u32,
}

/// Tracks up to `N` sources; when full, the least recently used is forgotten
/// (a replay from a forgotten source would be accepted once, so size `N` above
/// the number of nodes).
pub struct ReplayGuard<const N: usize> {
    seen: [Option<Seen>; N],
    clock: u32,
}

impl<const N: usize> Default for ReplayGuard<N> {
    fn default() -> Self {
        Self { seen: [None; N], clock: 0 }
    }
}

impl<const N: usize> ReplayGuard<N> {
    /// Returns true (and records it) if the frame is new.
    pub fn accept(&mut self, src: &Addr, boot: u16, ctr: u32) -> bool {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        if let Some(s) = self.seen.iter_mut().flatten().find(|s| s.src == *src) {
            if (boot, ctr) <= (s.boot, s.ctr) {
                return false;
            }
            *s = Seen { src: *src, boot, ctr, used: now };
            return true;
        }
        let slot = match self.seen.iter().position(Option::is_none) {
            Some(i) => i,
            // Full: replace the entry unused for longest.
            None => (0..N).max_by_key(|&i| self.seen[i].map_or(0, |s| now.wrapping_sub(s.used))).unwrap_or(0),
        };
        self.seen[slot] = Some(Seen { src: *src, boot, ctr, used: now });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_old_and_equal() {
        let mut g = ReplayGuard::<4>::default();
        let a = [1; 6];
        assert!(g.accept(&a, 1, 10));
        assert!(!g.accept(&a, 1, 10));
        assert!(!g.accept(&a, 1, 9));
        assert!(g.accept(&a, 1, 11));
        assert!(g.accept(&a, 2, 0), "new boot resets the counter");
        assert!(!g.accept(&a, 1, 99), "old boot rejected");
    }

    #[test]
    fn evicts_least_recently_used() {
        let mut g = ReplayGuard::<2>::default();
        assert!(g.accept(&[1; 6], 1, 1));
        assert!(g.accept(&[2; 6], 1, 1));
        assert!(g.accept(&[1; 6], 1, 2)); // 1 is now most recent
        assert!(g.accept(&[3; 6], 1, 1)); // evicts 2
        assert!(!g.accept(&[1; 6], 1, 2), "1 still remembered");
        assert!(g.accept(&[2; 6], 1, 1), "2 was forgotten");
    }
}
