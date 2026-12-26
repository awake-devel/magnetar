//! The lookups' ration when peers come from the source nodes (`MAGNETAR_DHT_COLLECT=source`): an
//! iterative lookup walks about 21 nodes, nearly all new to the router, for one hash, so those a
//! source could not serve get a small share of the query rate and no more. Whole lookups are let
//! through, never single queries: one that starts also finishes.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Queries set aside for a lookup that starts (settled when it ends).
pub const LOOKUP_COST: f64 = 24.0;
/// Unused share kept, at most.
const KEEP: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct LookupBudget {
    /// Of the query rate. None: not rationed.
    share: Option<f64>,
    /// Queries left, and when that was.
    left: Mutex<(f64, Instant)>,
}

impl LookupBudget {
    pub fn new(share: Option<f64>, now: Instant) -> Self {
        Self {
            share,
            // Full, once the rate is known.
            left: Mutex::new((f64::INFINITY, now)),
        }
    }

    /// Whether one more lookup may start at this query rate; its cost is set aside.
    pub fn start(&self, qps: f64, now: Instant) -> bool {
        let Some(share) = self.share else { return true };
        let mut l = self.left.lock().unwrap();
        let rate = qps * share;
        let earned = now.saturating_duration_since(l.1).as_secs_f64() * rate;
        let most = (rate * KEEP.as_secs_f64()).max(LOOKUP_COST);
        *l = ((l.0 + earned).min(most), now);
        let ok = l.0 >= LOOKUP_COST;
        if ok {
            l.0 -= LOOKUP_COST;
        }
        ok
    }

    /// A lookup ended after `queries`; `started`: with [`start`](Self::start), and not at once for
    /// an announced hash (then all of it is owed).
    pub fn settle(&self, queries: u32, started: bool) {
        if self.share.is_some() {
            let aside = if started { LOOKUP_COST } else { 0.0 };
            self.left.lock().unwrap().0 += aside - f64::from(queries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookups_keep_to_their_share() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let b = LookupBudget::new(Some(0.1), t0);
        // 20 of 200 q/s, 10 s of it at most: 8 lookups at once.
        let burst = (0..100).filter(|_| b.start(200.0, t0)).count();
        assert_eq!(burst, 8);
        for _ in 0..burst {
            b.settle(24, true);
        }
        // Then 20 q/s, whatever a lookup really costs.
        let mut spent = 0;
        for i in 1..=6000 {
            if b.start(200.0, at(f64::from(i) / 10.0)) {
                b.settle(40, true);
                spent += 40;
            }
        }
        assert!((11_800..=12_200).contains(&spent), "{spent} in 600 s");
        // Announced hashes do not wait, but the others wait for them.
        b.settle(1000, false);
        assert!(!b.start(200.0, at(640.0)));
        assert!(b.start(200.0, at(660.0)));
        assert!(LookupBudget::new(None, t0).start(0.0, t0));
    }
}
