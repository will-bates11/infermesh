//! A small ring buffer of recent mesh routing decisions, surfaced by the
//! status endpoint and dashboard so an operator can see where requests went
//! and why (which peer, its score, and whether it succeeded).

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;

/// How many recent routing decisions to retain. Small: this is a live view,
/// not an audit log.
const MAX_ROUTES: usize = 50;

/// One routing decision: a mesh request for `model` was sent to `peer`
/// (selected at routing `score`) and either succeeded or failed.
#[derive(Clone, Debug, Serialize)]
pub struct RouteRecord {
    pub model: String,
    pub peer: String,
    pub score: u64,
    pub ok: bool,
    /// Wall-clock seconds when the decision was recorded.
    pub unix_secs: u64,
}

/// Bounded, interior-mutable log of recent routing decisions.
#[derive(Default)]
pub struct RoutingLog {
    inner: Mutex<VecDeque<RouteRecord>>,
}

impl RoutingLog {
    /// Record a routing decision, evicting the oldest once the cap is reached.
    pub fn record(&self, model: &str, peer: &str, score: u64, ok: bool, unix_secs: u64) {
        let mut q = self.inner.lock();
        if q.len() >= MAX_ROUTES {
            q.pop_front();
        }
        q.push_back(RouteRecord {
            model: model.to_string(),
            peer: peer.to_string(),
            score,
            ok,
            unix_secs,
        });
    }

    /// The retained decisions, newest first.
    pub fn recent(&self) -> Vec<RouteRecord> {
        self.inner.lock().iter().rev().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_newest_first() {
        let log = RoutingLog::default();
        log.record("m1", "peer-a", 10, true, 100);
        log.record("m2", "peer-b", 20, false, 200);
        let recent = log.recent();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].model, "m2");
        assert_eq!(recent[0].peer, "peer-b");
        assert!(!recent[0].ok);
        assert_eq!(recent[1].model, "m1");
        assert!(recent[1].ok);
    }

    #[test]
    fn evicts_oldest_beyond_cap() {
        let log = RoutingLog::default();
        for i in 0..(MAX_ROUTES + 10) {
            log.record("m", "p", i as u64, true, i as u64);
        }
        let recent = log.recent();
        assert_eq!(recent.len(), MAX_ROUTES);
        // Newest first: the last recorded score is at the front.
        assert_eq!(recent[0].score, (MAX_ROUTES + 9) as u64);
        // The oldest 10 were evicted, so the smallest retained score is 10.
        assert_eq!(recent[MAX_ROUTES - 1].score, 10);
    }
}
