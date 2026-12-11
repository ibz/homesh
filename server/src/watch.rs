//! The server's log of what nodes send. Only for the log: the dashboard has
//! its own warning, from the readings on disk.
//!
//! At start, every node on disk is watched from when it was last heard
//! (`last_seen` in its info.json), so one that was already silent is reported
//! within a minute. New nodes from their first batch.
//!
//! - Quiet: nothing at all from it for [`QUIET_AFTER`] (it doesn't reach the
//!   gateway). Back: something arrives after that. Caught up: a reading from
//!   the last [`RECENT`] arrives, i.e. it has sent what it kept while away.
//! - No values: it reaches the gateway, but its readings have had no value
//!   for [`NO_VALUES_AFTER`] (no sensor answers).
//! - No readings: it sends its status (every 10 min), but no readings for
//!   [`NO_READINGS_AFTER`]: it holds them back until it has the time.

use std::collections::HashMap;
use std::sync::Mutex;

/// Nodes send a reading a minute and their status every 10 min (readings
/// wait on the node while it has no parent or no time), so a node that still
/// reaches the gateway sends something at least every 10 min.
pub const QUIET_AFTER: i64 = 15 * 60;
/// A reading this recent means the node has caught up.
const RECENT: i64 = 3 * 60;
/// Readings spanning this long without a value: no sensor answers.
pub const NO_VALUES_AFTER: i64 = 10 * 60;
/// Status reports but no readings for this long (two reports' worth).
pub const NO_READINGS_AFTER: i64 = 20 * 60;

/// What one batch from a node held.
#[derive(Clone, Copy, Debug, Default)]
pub struct Batch {
    pub readings: usize,
    /// When the newest timed reading was taken.
    pub newest: Option<i64>,
    /// When the newest reading with a value was taken.
    pub newest_value: Option<i64>,
    /// A status report (INFO) from a node (not the gateway's own).
    pub info: bool,
}

#[derive(Default)]
pub struct Watch {
    nodes: Mutex<HashMap<String, Seen>>,
}

struct Seen {
    /// When something from it last arrived.
    last: i64,
    quiet: bool,
    /// Back, still sending what it kept: readings so far.
    catching_up: Option<usize>,
    /// Reading time of the newest reading with a value (or of the first
    /// reading seen, if none had one).
    value_base: Option<i64>,
    no_values: bool,
    /// When readings last arrived (or watching started).
    readings_at: i64,
    no_readings: bool,
}

impl Seen {
    fn new(last: i64, now: i64) -> Self {
        Seen {
            last,
            quiet: false,
            catching_up: None,
            value_base: None,
            no_values: false,
            readings_at: now,
            no_readings: false,
        }
    }
}

impl Watch {
    /// At start (`now`): node `id` was last heard at `last`.
    pub fn seed(&self, id: &str, last: i64, now: i64) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|p| p.into_inner());
        nodes.entry(id.into()).or_insert(Seen::new(last, now));
    }

    /// A batch from node `id` arrived at `now`. Returns what to log.
    pub fn heard(&self, id: &str, b: Batch, now: i64) -> Vec<String> {
        let mut out = Vec::new();
        let mut nodes = self.nodes.lock().unwrap_or_else(|p| p.into_inner());
        let s = match nodes.get_mut(id) {
            Some(s) => s,
            None => nodes.entry(id.into()).or_insert(Seen::new(now, now)),
        };
        if s.quiet || now - s.last >= QUIET_AFTER {
            out.push(format!("is back after {}", minutes(now - s.last)));
            s.quiet = false;
            s.catching_up = Some(0);
        }
        s.last = now;
        if let Some(n) = &mut s.catching_up {
            *n += b.readings;
            if b.newest.is_some_and(|t| now - t <= RECENT) {
                let plural = if *n == 1 { "" } else { "s" };
                out.push(format!(
                    "caught up: {n} reading{plural} from while it was away"
                ));
                s.catching_up = None;
            }
        }

        // Readings, but no values?
        if let Some(v) = b.newest_value {
            if s.no_values {
                out.push("has values again: its sensor answers".into());
                s.no_values = false;
            }
            s.value_base = Some(s.value_base.map_or(v, |b| b.max(v)));
        } else if let Some(t) = b.newest {
            let base = *s.value_base.get_or_insert(t);
            if !s.no_values && t - base >= NO_VALUES_AFTER {
                out.push(format!(
                    "reaches the gateway, but its readings have had no values for {}: \
                     no sensor answers (check the wiring; the node's log says more)",
                    minutes(t - base)
                ));
                s.no_values = true;
            }
        }

        // Status reports, but no readings?
        if b.readings > 0 {
            if s.no_readings {
                out.push("sends readings again".into());
                s.no_readings = false;
            }
            s.readings_at = now;
        } else if b.info && !s.no_readings && now - s.readings_at >= NO_READINGS_AFTER {
            out.push(format!(
                "reaches the gateway, but has sent no readings for {}: it holds them until it \
                 has the time from a beacon (weak link to its parent?)",
                minutes(now - s.readings_at)
            ));
            s.no_readings = true;
        }
        out
    }

    /// Nodes that just went quiet: (id, how long).
    pub fn check(&self, now: i64) -> Vec<(String, String)> {
        let mut nodes = self.nodes.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<(String, String)> = nodes
            .iter_mut()
            .filter(|(_, s)| !s.quiet && now - s.last >= QUIET_AFTER)
            .map(|(id, s)| {
                s.quiet = true;
                s.catching_up = None;
                (id.clone(), minutes(now - s.last))
            })
            .collect();
        out.sort();
        out
    }
}

fn minutes(secs: i64) -> String {
    match secs / 60 {
        m if m < 120 => format!("{m} min"),
        m if m < 48 * 60 => format!("{} h {} min", m / 60, m % 60),
        m => format!("{} days", m / (24 * 60)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` readings with values, the newest taken at `newest`.
    fn rd(n: usize, newest: Option<i64>) -> Batch {
        Batch {
            readings: n,
            newest,
            newest_value: newest,
            info: false,
        }
    }

    #[test]
    fn readings_without_values() {
        let w = Watch::default();
        let t = 1_000_000;
        let empty = |n: usize, at: i64| Batch {
            readings: n,
            newest: Some(at),
            newest_value: None,
            info: false,
        };
        assert!(w.heard("n", rd(1, Some(t)), t).is_empty());
        // The sensor drops out: empty readings for 9 min, then 10.
        for m in 1..=9 {
            assert!(
                w.heard("n", empty(1, t + m * 60), t + m * 60).is_empty(),
                "minute {m}"
            );
        }
        let said = w.heard("n", empty(1, t + 600), t + 600);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("no values for 10 min"), "{said:?}");
        assert!(
            w.heard("n", empty(1, t + 660), t + 660).is_empty(),
            "said once"
        );
        assert_eq!(
            w.heard("n", rd(1, Some(t + 720)), t + 720),
            ["has values again: its sensor answers"]
        );

        // A node that never had a value: counted from its first reading.
        let w = Watch::default();
        assert!(w.heard("m", empty(1, t), t).is_empty());
        assert_eq!(w.heard("m", empty(1, t + 600), t + 600).len(), 1);
    }

    #[test]
    fn status_but_no_readings() {
        let w = Watch::default();
        let t = 1_000_000;
        let info = Batch {
            info: true,
            ..Default::default()
        };
        w.seed("n", t, t);
        assert!(w.heard("n", info, t + 600).is_empty());
        assert!(
            w.check(t + 1199).is_empty(),
            "a status every 10 min isn't quiet"
        );
        let said = w.heard("n", info, t + 1200);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("no readings for 20 min"), "{said:?}");
        assert!(w.heard("n", info, t + 1800).is_empty(), "said once");
        assert_eq!(
            w.heard("n", rd(30, Some(t + 1850)), t + 1860),
            ["sends readings again"]
        );
        // The gateway's own entry (no info flag) never counts.
        let gw = Batch::default();
        assert!(
            w.heard("gw", gw, t).is_empty()
                && w.heard("gw", gw, t + 3000)
                    .iter()
                    .all(|m| m.contains("back"))
        );
    }

    #[test]
    fn quiet_back_and_caught_up() {
        let w = Watch::default();
        let t = 1_000_000;
        assert!(
            w.heard("n1", rd(1, Some(t)), t).is_empty(),
            "first seen: nothing to say"
        );
        assert!(w.heard("n1", rd(1, Some(t + 60)), t + 60).is_empty());
        assert!(w.check(t + 60 + QUIET_AFTER - 1).is_empty());
        assert_eq!(
            w.check(t + 60 + QUIET_AFTER),
            [("n1".into(), "15 min".into())]
        );
        assert!(w.check(t + 60 + QUIET_AFTER + 60).is_empty(), "said once");

        // Back after 23 min, with old readings first.
        let back = t + 60 + 23 * 60;
        assert_eq!(
            w.heard("n1", rd(14, Some(t + 900)), back),
            ["is back after 23 min"]
        );
        assert!(w.heard("n1", rd(7, Some(t + 1100)), back + 5).is_empty());
        assert_eq!(
            w.heard("n1", rd(3, Some(back)), back + 10),
            ["caught up: 24 readings from while it was away"]
        );
        assert!(w.heard("n1", rd(1, Some(back + 60)), back + 60).is_empty());
    }

    #[test]
    fn silent_before_the_restart() {
        let w = Watch::default();
        let t = 1_000_000;
        w.seed("dead", t - 3600, t);
        w.seed("alive", t - 30, t);
        assert_eq!(w.check(t), [("dead".into(), "60 min".into())]);
        assert!(
            w.heard("alive", rd(1, Some(t)), t).is_empty(),
            "no gap: nothing to say"
        );
        assert_eq!(
            w.heard("dead", rd(1, Some(t)), t + 60),
            [
                "is back after 61 min",
                "caught up: 1 reading from while it was away"
            ]
        );
    }

    #[test]
    fn back_without_the_check_noticing() {
        // The minute check may not have run yet: the gap alone says it.
        let w = Watch::default();
        w.heard("n1", rd(1, Some(0)), 0);
        assert_eq!(
            w.heard("n1", rd(1, Some(3 * 3600)), 3 * 3600),
            [
                "is back after 3 h 0 min",
                "caught up: 1 reading from while it was away"
            ]
        );
    }
}
