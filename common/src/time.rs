//! Turning `(boot, uptime)` into epoch time. See DESIGN.md, "Time".
//!
//! A node records an anchor (`uptime X of boot B == epoch T`) whenever it learns
//! the time. Any reading of boot B can then be placed in time, including the
//! ones recorded before the anchor.

/// Remembers the latest anchor for up to `N` boots (the most recently inserted
/// boots win when full).
pub struct Anchors<const N: usize> {
    items: [Option<Anchor>; N],
    next: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub boot: u16,
    pub uptime: u32,
    pub epoch: u32,
}

impl<const N: usize> Default for Anchors<N> {
    fn default() -> Self {
        Self { items: [None; N], next: 0 }
    }
}

impl<const N: usize> Anchors<N> {
    pub fn insert(&mut self, a: Anchor) {
        if let Some(slot) = self.items.iter_mut().flatten().find(|x| x.boot == a.boot) {
            *slot = a; // newer anchor for the same boot: less drift
            return;
        }
        self.items[self.next] = Some(a);
        self.next = (self.next + 1) % N;
    }

    pub fn get(&self, boot: u16) -> Option<Anchor> {
        self.items.iter().flatten().find(|x| x.boot == boot).copied()
    }

    /// Epoch time of `uptime` in `boot`, if that boot has an anchor.
    pub fn resolve(&self, boot: u16, uptime: u32) -> Option<u32> {
        let a = self.get(boot)?;
        let t = a.epoch as i64 + uptime as i64 - a.uptime as i64;
        u32::try_from(t).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_before_and_after_anchor() {
        let mut a = Anchors::<2>::default();
        a.insert(Anchor { boot: 5, uptime: 600, epoch: 1_000_000 });
        assert_eq!(a.resolve(5, 0), Some(999_400));
        assert_eq!(a.resolve(5, 660), Some(1_000_060));
        assert_eq!(a.resolve(4, 660), None);
    }

    #[test]
    fn replaces_same_boot_and_evicts_oldest() {
        let mut a = Anchors::<2>::default();
        a.insert(Anchor { boot: 1, uptime: 0, epoch: 100 });
        a.insert(Anchor { boot: 2, uptime: 0, epoch: 200 });
        a.insert(Anchor { boot: 2, uptime: 10, epoch: 211 });
        assert_eq!(a.resolve(2, 10), Some(211));
        a.insert(Anchor { boot: 3, uptime: 0, epoch: 300 });
        assert_eq!(a.resolve(1, 0), None);
        assert_eq!(a.resolve(2, 10), Some(211));
        assert_eq!(a.resolve(3, 0), Some(300));
    }
}
