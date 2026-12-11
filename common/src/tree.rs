//! The collection tree: choosing a parent and remembering downward routes.
//! See DESIGN.md, "Topology: collection tree".
//!
//! Loop freedom comes from beacon rounds. A gateway starts a new round every
//! beacon interval; a node re-broadcasts a round only when it gets it from its
//! own parent, at once. So rounds only flow outward from their gateway, and:
//!
//! - A node never takes a parent whose round is older than the newest it has
//!   seen of that gateway. Its own descendants can only have its round or
//!   older, so it can never pick one of them.
//! - A part of the tree cut off from its gateway gets no new rounds, stops
//!   beaconing, and its nodes time out their parents instead of circling.
//!
//! There can be several gateways (DESIGN.md, "Several gateways"). Each is the
//! root of its own tree, and a node keeps the newest round of each it hears.
//! A node passes on only rounds of the gateway its parent leads to, so a node
//! sending another gateway's round is not in its subtree: switching to it
//! can't make a loop.
//!
//! A node picks the parent with the lowest path cost to any gateway: each link
//! costs 1 if its signal is good, 2 or 3 if it's weak ([`link_cost`], from
//! each neighbour's average signal). So a strong two-hop path beats a direct
//! link at the edge of range. Costs can change within a round (a link
//! weakens), so the round alone no longer keeps descendants out: a node also
//! takes a same-round parent only if its cost is below the cost the node
//! announced in that round ([`Tree::beacon`]). A descendant got the round
//! through the node, so its cost is at least that plus one.
//!
//! Times are milliseconds since boot, so this is testable without hardware.

use crate::frame::{Addr, Beacon, Round};

/// Forget the parent after this long without a beacon from it (3 rounds + slack).
pub const PARENT_TIMEOUT_MS: u64 = 35_000;
/// Leave a parent that is this many rounds behind another neighbour.
pub const LAG_ROUNDS: u16 = 2;
/// Without a new round from a gateway for this long, forget it (e.g. it was
/// replaced and counts from a lower boot number).
pub const FORGET_MS: u64 = 60_000;
/// Gateways a node keeps track of at once.
pub const MAX_ROOTS: usize = 4;
pub const MAX_HOPS: u8 = 15;
/// Ignore neighbours weaker than this.
pub const MIN_RSSI: i8 = -90;
/// Switch to a parent of the same cost only if it is this much louder (dB).
pub const RSSI_HYSTERESIS: i8 = 8;
/// The current parent's link is judged this much louder than it is, so a
/// signal hovering at a threshold doesn't make the node switch back and forth.
pub const STICKY_DB: i8 = 3;
/// Neighbours whose average signal is kept.
const MAX_LINKS: usize = 8;

/// What a link adds to the path cost, by its (average) signal: good links
/// cost 1, so with good links cost = hops.
pub fn link_cost(rssi: i8) -> u8 {
    match rssi {
        -80.. => 1,
        -85..=-81 => 2,
        _ => 3,
    }
}
/// Downward routes expire after this long without upward traffic.
pub const ROUTE_TTL_MS: u64 = 15 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parent {
    pub mac: Addr,
    /// The parent's hops from the gateway.
    pub hops: u8,
    /// This node's path cost through it: the parent's cost plus the link's.
    pub cost: u8,
    /// The link's average signal (dBm).
    pub rssi: i8,
    pub round: Round,
    pub heard: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not usable (stale, too weak, our own child, too deep).
    Ignored,
    /// Usable but not better than the current parent.
    Noted,
    /// From the (possibly new) parent, nothing new to pass on.
    Parent,
    /// From the parent and a new round: re-broadcast our beacon, take the time.
    NewRound,
}

pub struct Tree {
    me: Addr,
    parent: Option<Parent>,
    /// The newest round taken from each gateway, and when.
    seen: [Option<(Round, u64)>; MAX_ROOTS],
    /// Neighbours' average signal: (mac, dBm × 16, last heard).
    links: [Option<(Addr, i32, u64)>; MAX_LINKS],
    /// The round this node last announced, and the lowest cost it gave.
    announced: Option<(Round, u8)>,
}

fn better(cand: &Parent, cur: &Parent) -> bool {
    cand.cost < cur.cost || (cand.cost == cur.cost && cand.rssi > cur.rssi.saturating_add(RSSI_HYSTERESIS))
}

impl Tree {
    pub fn new(me: Addr) -> Self {
        Self { me, parent: None, seen: [None; MAX_ROOTS], links: [None; MAX_LINKS], announced: None }
    }

    pub fn parent(&self) -> Option<&Parent> {
        self.parent.as_ref()
    }

    /// The newest round taken from gateway `root`, unless forgotten.
    fn newest(&self, root: &Addr, now: u64) -> Option<Round> {
        self.seen
            .iter()
            .flatten()
            .find(|(r, at)| r.root == *root && now.saturating_sub(*at) <= FORGET_MS)
            .map(|(r, _)| *r)
    }

    /// Average in a frame's signal from `from`; returns the average (dBm).
    fn hear(&mut self, from: Addr, rssi: i8, now: u64) -> i8 {
        let sample = i32::from(rssi) * 16;
        let slot = match self.links.iter().position(|l| l.is_some_and(|l| l.0 == from)) {
            Some(i) => i,
            None => {
                // A free slot, else the one heard least recently.
                let i = self.links.iter().position(Option::is_none).unwrap_or_else(|| {
                    (0..MAX_LINKS).min_by_key(|&i| self.links[i].map_or(0, |l| l.2)).unwrap_or(0)
                });
                self.links[i] = Some((from, sample, now));
                return rssi;
            }
        };
        let l = self.links[slot].as_mut().expect("found");
        // A link not heard for a while starts over.
        l.1 = if now.saturating_sub(l.2) > PARENT_TIMEOUT_MS { sample } else { l.1 + (sample - l.1) / 4 };
        l.2 = now;
        ((l.1 + 8).div_euclid(16)).clamp(-128, 127) as i8
    }

    fn note(&mut self, round: Round, now: u64) {
        let slot = self
            .seen
            .iter()
            .position(|e| e.is_some_and(|(r, _)| r.root == round.root))
            .or_else(|| self.seen.iter().position(Option::is_none))
            .unwrap_or_else(|| (0..MAX_ROOTS).min_by_key(|&i| self.seen[i].map_or(0, |e| e.1)).unwrap_or(0));
        self.seen[slot] = Some((round, now));
    }

    pub fn on_beacon(&mut self, from: Addr, rssi: i8, b: &Beacon, now: u64) -> Outcome {
        if from == self.me {
            return Outcome::Ignored;
        }
        let rssi = self.hear(from, rssi, now);
        if b.parent == self.me || b.hops >= MAX_HOPS || rssi < MIN_RSSI {
            return Outcome::Ignored;
        }
        let newest = self.newest(&b.round.root, now);
        if newest.is_some_and(|n| n.newer_than(&b.round)) {
            return Outcome::Ignored; // stale path (possibly through ourselves)
        }
        // Same round as we announced: only from nearer than we said we were
        // (a descendant can't be).
        if self.announced.is_some_and(|(r, c)| r == b.round && b.cost >= c) {
            return Outcome::Ignored;
        }
        let is_parent = self.parent.is_some_and(|p| p.mac == from);
        let link = if is_parent { rssi.saturating_add(STICKY_DB) } else { rssi };
        let cost = b.cost.saturating_add(link_cost(link));
        let cand = Parent { mac: from, hops: b.hops, cost, rssi, round: b.round, heard: now };
        let take = match &self.parent {
            None => true,
            Some(p) if p.mac == from => true,
            Some(p) if p.round.root == b.round.root => p.round.behind(&b.round) >= LAG_ROUNDS || better(&cand, p),
            // Another gateway: only if it's nearer.
            Some(p) => better(&cand, p),
        };
        if !take {
            return Outcome::Noted;
        }
        self.parent = Some(cand);
        if newest.is_none_or(|n| b.round.newer_than(&n)) {
            self.note(b.round, now);
            Outcome::NewRound
        } else {
            Outcome::Parent
        }
    }

    /// Call periodically. Returns true if the parent was just lost.
    pub fn tick(&mut self, now: u64) -> bool {
        for e in &mut self.seen {
            if e.is_some_and(|(_, at)| now.saturating_sub(at) > FORGET_MS) {
                *e = None;
            }
        }
        if let Some(p) = self.parent
            && now.saturating_sub(p.heard) > PARENT_TIMEOUT_MS
        {
            self.parent = None;
            return true;
        }
        false
    }

    /// The beacon to re-broadcast after [`Outcome::NewRound`]. Remembers the
    /// cost announced in this round (see the module docs).
    pub fn beacon(&mut self, epoch: u32, now: u64) -> Option<Beacon> {
        let p = self.parent?;
        let round = self.newest(&p.round.root, now).unwrap_or(p.round);
        let cost = match self.announced {
            Some((r, c)) if r == round => c.min(p.cost),
            _ => p.cost,
        };
        self.announced = Some((round, cost));
        Some(Beacon { hops: p.hops.saturating_add(1), cost, epoch, round, parent: p.mac })
    }
}

/// Downward routes, learned from upward traffic: frames from `dst` arrived via
/// neighbour `via`, so frames for `dst` go to `via`.
pub struct Routes<const N: usize> {
    entries: [Option<(Addr, Addr, u64)>; N],
}

impl<const N: usize> Default for Routes<N> {
    fn default() -> Self {
        Self { entries: [None; N] }
    }
}

impl<const N: usize> Routes<N> {
    pub fn learn(&mut self, dst: Addr, via: Addr, now: u64) {
        let slot = self
            .entries
            .iter()
            .position(|e| e.is_some_and(|e| e.0 == dst))
            .or_else(|| self.entries.iter().position(Option::is_none))
            .unwrap_or_else(|| {
                // Full: replace the least recently refreshed.
                (0..N).min_by_key(|&i| self.entries[i].map_or(0, |e| e.2)).unwrap_or(0)
            });
        self.entries[slot] = Some((dst, via, now));
    }

    pub fn lookup(&self, dst: &Addr, now: u64) -> Option<Addr> {
        self.entries
            .iter()
            .flatten()
            .find(|e| e.0 == *dst && now.saturating_sub(e.2) <= ROUTE_TTL_MS)
            .map(|e| e.1)
    }

    pub fn len(&self, now: u64) -> usize {
        self.entries.iter().flatten().filter(|e| now.saturating_sub(e.2) <= ROUTE_TTL_MS).count()
    }

    pub fn is_empty(&self, now: u64) -> bool {
        self.len(now) == 0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use super::*;

    const GW: Addr = [0xAA; 6];
    const ROUND_MS: u64 = 10_000;

    fn addr(i: usize) -> Addr {
        if i == 0 { GW } else { [0, 0, 0, 0, 0, i as u8] }
    }

    /// Node 0 is the gateway; `more` are other gateways (node index, round,
    /// on). Links are symmetric with an RSSI.
    struct Net {
        trees: Vec<Tree>,
        links: BTreeMap<(usize, usize), i8>,
        gateway_on: bool,
        round: Round,
        more: Vec<(usize, Round, bool)>,
        now: u64,
    }

    impl Net {
        fn new(n: usize, links: &[(usize, usize, i8)]) -> Self {
            let mut net = Net {
                trees: (0..=n).map(|i| Tree::new(addr(i))).collect(),
                links: BTreeMap::new(),
                gateway_on: true,
                round: Round { root: GW, boot: 1, n: 0 },
                more: Vec::new(),
                now: 0,
            };
            for &(a, b, rssi) in links {
                net.link(a, b, rssi);
            }
            net
        }

        /// Make node `i` a gateway too, counting from `boot`.
        fn gateway(&mut self, i: usize, boot: u16) {
            self.more.push((i, Round { root: addr(i), boot, n: 0 }, true));
        }

        fn is_gateway(&self, i: usize) -> bool {
            i == 0 || self.more.iter().any(|g| g.0 == i)
        }

        fn set_on(&mut self, i: usize, on: bool) {
            self.more.iter_mut().filter(|g| g.0 == i).for_each(|g| g.2 = on);
        }

        fn link(&mut self, a: usize, b: usize, rssi: i8) {
            self.links.insert((a.min(b), a.max(b)), rssi);
        }

        fn cut(&mut self, a: usize, b: usize) {
            self.links.remove(&(a.min(b), a.max(b)));
        }

        fn neighbours(&self, i: usize) -> Vec<(usize, i8)> {
            self.links
                .iter()
                .filter_map(|(&(a, b), &r)| if a == i { Some((b, r)) } else if b == i { Some((a, r)) } else { None })
                .collect()
        }

        /// One beacon round: the gateway beacons, nodes pass new rounds on
        /// (breadth first, like small random delays would), then everyone ticks.
        fn round(&mut self) {
            self.now += ROUND_MS;
            let mut queue = VecDeque::new();
            if self.gateway_on {
                self.round.n = self.round.n.wrapping_add(1);
                queue.push_back((0, Beacon { hops: 0, cost: 0, epoch: 0, round: self.round, parent: [0; 6] }));
            }
            for (i, round, on) in &mut self.more {
                if *on {
                    round.n = round.n.wrapping_add(1);
                    queue.push_back((*i, Beacon { hops: 0, cost: 0, epoch: 0, round: *round, parent: [0; 6] }));
                }
            }
            while let Some((from, b)) = queue.pop_front() {
                for (j, rssi) in self.neighbours(from) {
                    if self.is_gateway(j) {
                        continue;
                    }
                    if self.trees[j].on_beacon(addr(from), rssi, &b, self.now) == Outcome::NewRound {
                        queue.push_back((j, self.trees[j].beacon(0, self.now).unwrap()));
                    }
                }
            }
            for j in 1..self.trees.len() {
                if !self.is_gateway(j) {
                    self.trees[j].tick(self.now);
                }
            }
            self.assert_no_loops();
        }

        fn rounds(&mut self, n: usize) {
            for _ in 0..n {
                self.round();
            }
        }

        fn parent_of(&self, i: usize) -> Option<usize> {
            let mac = self.trees[i].parent()?.mac;
            (0..self.trees.len()).find(|&j| addr(j) == mac)
        }

        fn hops(&self, i: usize) -> Option<u8> {
            self.trees[i].parent().map(|p| p.hops + 1)
        }

        /// The gateway node `i` sends to, following parents.
        fn root_of(&self, mut i: usize) -> Option<usize> {
            for _ in 0..=self.trees.len() {
                match self.parent_of(i) {
                    Some(p) if self.is_gateway(p) => return Some(p),
                    Some(p) => i = p,
                    None => return None,
                }
            }
            panic!("loop")
        }

        /// Following parents from any node ends at a gateway or an orphan.
        fn assert_no_loops(&self) {
            for start in 1..self.trees.len() {
                if self.is_gateway(start) {
                    continue;
                }
                let mut i = start;
                for _ in 0..=self.trees.len() {
                    match self.parent_of(i) {
                        Some(p) if self.is_gateway(p) => break,
                        None => break,
                        Some(p) => i = p,
                    }
                }
                assert!(
                    self.parent_of(i).is_none_or(|p| self.is_gateway(p)),
                    "loop through node {start} at t={}",
                    self.now
                );
            }
        }
    }

    #[test]
    fn chain_forms_in_one_round() {
        let mut net = Net::new(3, &[(0, 1, -50), (1, 2, -50), (2, 3, -50)]);
        net.round();
        assert_eq!((net.parent_of(1), net.parent_of(2), net.parent_of(3)), (Some(0), Some(1), Some(2)));
        assert_eq!(net.hops(3), Some(3));
    }

    #[test]
    fn prefers_lower_cost_then_signal_without_flapping() {
        // 3 hears 1 (strong) and 2 (weak); both at 1 hop. 4 hears the gateway
        // fairly (-85: cost 2) and 3 well (2 + 1 = 3).
        let mut net = Net::new(4, &[(0, 1, -40), (0, 2, -40), (1, 3, -50), (2, 3, -75), (0, 4, -85), (3, 4, -60)]);
        net.rounds(3);
        assert_eq!(net.parent_of(3), Some(1));
        assert_eq!(net.parent_of(4), Some(0), "cost 2 direct beats cost 3 through 3");

        // 2 gets a bit louder: within hysteresis, stay.
        net.link(2, 3, -46);
        net.rounds(6);
        assert_eq!(net.parent_of(3), Some(1));
        // Much louder: switch (once the average has followed).
        net.link(2, 3, -35);
        net.rounds(6);
        assert_eq!(net.parent_of(3), Some(2));
    }

    #[test]
    fn a_strong_relay_beats_a_direct_link_at_the_edge() {
        // 2 hears the gateway at -88 (cost 3) and relay 1 at -65; 1 hears the
        // gateway at -70 (cost 1), so through 1 it's 1 + 1 = 2.
        let mut net = Net::new(2, &[(0, 2, -88), (0, 1, -70), (1, 2, -65)]);
        net.rounds(3);
        assert_eq!(net.parent_of(2), Some(1));
        assert_eq!(net.trees[2].parent().unwrap().cost, 2);
        // And stays there, whatever order the beacons come in.
        for _ in 0..10 {
            net.round();
            assert_eq!(net.parent_of(2), Some(1));
        }
        // The relay goes away: back to the direct link, which still works.
        net.cut(1, 2);
        net.rounds(5);
        assert_eq!(net.parent_of(2), Some(0));
        // Back: to the relay again.
        net.link(1, 2, -65);
        net.rounds(3);
        assert_eq!(net.parent_of(2), Some(1));
    }

    #[test]
    fn a_link_at_a_threshold_doesnt_flap() {
        // 2: direct at about -80 (cost 1 or 2), or through 1 at cost 2.
        let mut net = Net::new(2, &[(0, 2, -80), (0, 1, -60), (1, 2, -60)]);
        net.rounds(3);
        assert_eq!(net.parent_of(2), Some(0));
        let mut switches = 0;
        let mut last = net.parent_of(2);
        for i in 0..40 {
            net.link(0, 2, if i % 2 == 0 { -82 } else { -79 });
            net.round();
            if net.parent_of(2) != last {
                switches += 1;
                last = net.parent_of(2);
            }
        }
        assert!(switches <= 1, "{switches} switches");
    }

    #[test]
    fn reroutes_around_a_broken_link() {
        // Main path 0-1-2-3; long way round 0-4-5-2.
        let mut net = Net::new(5, &[(0, 1, -50), (1, 2, -50), (2, 3, -50), (0, 4, -50), (4, 5, -50), (5, 2, -60)]);
        net.rounds(3);
        assert_eq!(net.parent_of(2), Some(1));

        net.cut(0, 1);
        net.rounds(6);
        assert_eq!(net.parent_of(2), Some(5), "2 goes the long way");
        assert_eq!(net.parent_of(1), Some(2), "1 now hangs below 2");
        assert_eq!(net.hops(1), Some(4));
        assert_eq!(net.parent_of(3), Some(2));
    }

    #[test]
    fn gateway_off_means_orphans_not_loops() {
        // A well-connected cluster: lots of chances to form loops.
        let mut links = vec![(0, 1, -50), (0, 2, -50)];
        for a in 1..=6 {
            for b in a + 1..=6 {
                links.push((a, b, -40 - (a + b) as i8));
            }
        }
        let mut net = Net::new(6, &links);
        net.rounds(3);
        assert!((1..=6).all(|i| net.parent_of(i).is_some()));

        net.gateway_on = false;
        net.rounds(5); // > PARENT_TIMEOUT; assert_no_loops runs every round
        assert!((1..=6).all(|i| net.parent_of(i).is_none()), "everyone orphaned");

        net.gateway_on = true;
        net.round();
        assert!((1..=6).all(|i| net.parent_of(i).is_some()), "rejoins in one round");
    }

    #[test]
    fn rejoins_a_replaced_gateway_with_lower_boot() {
        let mut net = Net::new(2, &[(0, 1, -50), (1, 2, -50)]);
        net.rounds(2);
        net.gateway_on = false;
        net.rounds(2);
        net.round = Round { root: GW, boot: 0, n: 0 }; // older numbering
        net.gateway_on = true;
        net.rounds(2);
        assert_eq!(net.parent_of(1), None, "not before FORGET_MS");
        net.rounds(6);
        assert_eq!(net.parent_of(2), Some(1));
    }

    #[test]
    fn random_meshes_never_loop() {
        // Deterministic pseudo-random topologies, links failing and healing.
        let mut x: u32 = 7;
        let mut rnd = |m: u32| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) % m
        };
        for _ in 0..20 {
            let n = 12;
            let mut links = vec![];
            for a in 0..=n {
                for b in a + 1..=n {
                    if rnd(4) == 0 {
                        links.push((a, b, -40 - rnd(45) as i8));
                    }
                }
            }
            let mut net = Net::new(n, &links);
            for _ in 0..30 {
                // Flip a random link.
                let (a, b) = (rnd(n as u32 + 1) as usize, rnd(n as u32 + 1) as usize);
                if a != b {
                    if net.links.contains_key(&(a.min(b), a.max(b))) {
                        net.cut(a, b);
                    } else {
                        net.link(a, b, -40 - rnd(45) as i8);
                    }
                }
                net.round();
            }
        }
    }

    #[test]
    fn random_meshes_with_wobbling_signals_never_loop() {
        // Costs change within rounds as signals wobble across the thresholds:
        // the announced-cost rule must keep descendants out.
        let mut x: u32 = 23;
        let mut rnd = |m: u32| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) % m
        };
        let mut parented = 0;
        for _ in 0..40 {
            let n = 12;
            let mut links = vec![];
            for a in 0..=n {
                for b in a + 1..=n {
                    if rnd(3) == 0 {
                        links.push((a, b, -60 - rnd(31) as i8));
                    }
                }
            }
            let mut net = Net::new(n, &links);
            for _ in 0..40 {
                let keys: Vec<_> = net.links.keys().copied().collect();
                for (a, b) in keys {
                    net.link(a, b, -60 - rnd(31) as i8); // -60..-90
                }
                if rnd(3) == 0 {
                    let (a, b) = (rnd(n as u32 + 1) as usize, rnd(n as u32 + 1) as usize);
                    if a != b {
                        net.cut(a, b);
                    }
                }
                net.round(); // asserts no loops
            }
            parented += (1..=n).filter(|&i| net.parent_of(i).is_some()).count();
        }
        assert!(parented > 40 * 12 / 3, "the tree still forms: {parented}");
    }

    #[test]
    fn never_takes_a_descendant_after_losing_its_parent() {
        // 1 takes the gateway's round and announces it at cost 1. Its parent
        // goes silent; later a grandchild's beacon of the same round turns up
        // (cost 3: through 1). Taking it would make a loop.
        let me = addr(1);
        let mut t = Tree::new(me);
        let round = Round { root: GW, boot: 1, n: 5 };
        let gw = Beacon { hops: 0, cost: 0, epoch: 0, round, parent: [0; 6] };
        assert_eq!(t.on_beacon(GW, -50, &gw, 0), Outcome::NewRound);
        let mine = t.beacon(0, 0).unwrap();
        assert_eq!(mine.cost, 1);
        assert!(t.tick(PARENT_TIMEOUT_MS + 1), "parent lost");
        let grandchild = Beacon { hops: 2, cost: 3, epoch: 0, round, parent: addr(2) };
        assert_eq!(t.on_beacon(addr(3), -40, &grandchild, PARENT_TIMEOUT_MS + 2), Outcome::Ignored);
        assert!(t.parent().is_none());
        // A neighbour that's really nearer (same round, lower cost) is fine.
        let other = Beacon { hops: 0, cost: 0, epoch: 0, round, parent: [0; 6] };
        assert_ne!(t.on_beacon(addr(4), -50, &other, PARENT_TIMEOUT_MS + 3), Outcome::Ignored);
    }

    #[test]
    fn two_gateways_nearest_wins() {
        // 0 - 1 - 2 - 3 - 4 - 5, gateways at both ends. The one at 5 has
        // rebooted far more often: that mustn't matter.
        let chain = [(0, 1, -50), (1, 2, -50), (2, 3, -50), (3, 4, -50), (4, 5, -50)];
        let mut net = Net::new(5, &chain);
        net.gateway(5, 900);
        net.rounds(3);
        assert_eq!([1, 2, 3, 4].map(|i| net.root_of(i)), [Some(0), Some(0), Some(5), Some(5)]);
        assert_eq!(net.hops(2), Some(2));
        assert_eq!(net.hops(3), Some(2));
    }

    #[test]
    fn a_quiet_gateway_hands_over_and_takes_back() {
        let chain = [(0, 1, -50), (1, 2, -50), (2, 3, -50), (3, 4, -50), (4, 5, -50)];
        let mut net = Net::new(5, &chain);
        net.gateway(5, 1);
        net.rounds(3);
        assert_eq!(net.root_of(4), Some(5));

        // 5 stops beaconing (it lost the server): its nodes time out and move.
        net.set_on(5, false);
        net.rounds(5);
        assert!([1, 2, 3, 4].iter().all(|&i| net.root_of(i) == Some(0)), "all on 0");
        assert_eq!(net.hops(4), Some(4));

        // Back: nodes nearer to it return at once (fewer hops).
        net.set_on(5, true);
        net.rounds(2);
        assert_eq!([1, 2, 3, 4].map(|i| net.root_of(i)), [Some(0), Some(0), Some(5), Some(5)]);
    }

    #[test]
    fn same_boot_numbers_dont_mix() {
        // Two new gateways, both at boot 1: a node between them stays put.
        let mut net = Net::new(3, &[(0, 1, -50), (1, 2, -50), (2, 3, -50)]);
        net.gateway(3, 1);
        net.rounds(2);
        let first = net.root_of(1);
        assert_eq!(net.root_of(2), Some(3));
        for _ in 0..10 {
            net.round();
            assert_eq!(net.root_of(1), first);
        }
    }

    #[test]
    fn random_meshes_with_gateways_coming_and_going_never_loop() {
        let mut x: u32 = 11;
        let mut rnd = |m: u32| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) % m
        };
        for _ in 0..20 {
            let n = 14;
            let mut links = vec![];
            for a in 0..=n {
                for b in a + 1..=n {
                    if rnd(4) == 0 {
                        links.push((a, b, -40 - rnd(45) as i8));
                    }
                }
            }
            let mut net = Net::new(n, &links);
            net.gateway(n, rnd(5) as u16);
            net.gateway(n - 1, rnd(5) as u16);
            for _ in 0..40 {
                match rnd(6) {
                    0 => net.set_on(n, rnd(2) == 0),
                    1 => net.set_on(n - 1, rnd(2) == 0),
                    2 => net.gateway_on = rnd(3) != 0,
                    _ => {
                        let (a, b) = (rnd(n as u32 + 1) as usize, rnd(n as u32 + 1) as usize);
                        if a != b {
                            if net.links.contains_key(&(a.min(b), a.max(b))) {
                                net.cut(a, b);
                            } else {
                                net.link(a, b, -40 - rnd(45) as i8);
                            }
                        }
                    }
                }
                net.round(); // checks for loops
            }
        }
    }

    #[test]
    fn routes_learn_expire_and_evict() {
        let mut r = Routes::<2>::default();
        r.learn([1; 6], [9; 6], 0);
        r.learn([2; 6], [8; 6], 10);
        assert_eq!(r.lookup(&[1; 6], 100), Some([9; 6]));
        r.learn([1; 6], [7; 6], 20); // moved
        assert_eq!(r.lookup(&[1; 6], 100), Some([7; 6]));
        r.learn([3; 6], [6; 6], 30); // evicts [2] (oldest)
        assert_eq!(r.lookup(&[2; 6], 100), None);
        assert_eq!(r.lookup(&[3; 6], 30 + ROUTE_TTL_MS + 1), None, "expired");
    }
}
