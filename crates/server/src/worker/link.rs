//! Is the server taking what this worker sends? Every kind of request notes when it began to
//! wait for an answer and clears that once it got one, so a refused connection, an error
//! answer, a request that hangs and a slow database all look the same: no answer for too long.
//! While the link is down the crawler starts nothing new ([`super::crawl`]): what it found would
//! have nowhere to go, and every query and connect costs the router an entry.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Triage = 0,
    Upload = 1,
    Heartbeat = 2,
}

#[derive(Debug)]
pub struct Link {
    /// Since when each kind of request has been without an answer.
    waiting: Mutex<[Option<Instant>; 3]>,
    /// How long that may last, per kind.
    grace: [Duration; 3],
}

impl Link {
    /// `grace` for triage and heartbeats; uploads (megabytes on a slow uplink) get six times it.
    pub fn new(grace: Duration) -> Self {
        Self {
            waiting: Mutex::new([None; 3]),
            grace: [grace, grace * 6, grace],
        }
    }

    /// A request goes out (or is tried again: the first try counts).
    pub fn asking(&self, ask: Ask, now: Instant) {
        self.waiting.lock().unwrap()[ask as usize].get_or_insert(now);
    }

    /// The server answered. Any answer also proves what a heartbeat would.
    pub fn answered(&self, ask: Ask) {
        let mut w = self.waiting.lock().unwrap();
        w[ask as usize] = None;
        w[Ask::Heartbeat as usize] = None;
    }

    pub fn down(&self, now: Instant) -> bool {
        let w = self.waiting.lock().unwrap();
        w.iter()
            .zip(&self.grace)
            .any(|(since, grace)| since.is_some_and(|s| now.saturating_duration_since(s) >= *grace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_after_the_grace_until_an_answer() {
        let s = Duration::from_secs;
        let l = Link::new(s(10));
        let t = Instant::now();
        assert!(!l.down(t + s(1000)), "nothing asked");
        l.asking(Ask::Triage, t);
        l.asking(Ask::Triage, t + s(8));
        assert!(!l.down(t + s(9)), "a short failure");
        assert!(l.down(t + s(10)), "counted from the first try");
        l.asking(Ask::Heartbeat, t + s(10));
        l.answered(Ask::Heartbeat);
        assert!(
            l.down(t + s(11)),
            "a heartbeat does not hide a stuck triage"
        );
        l.answered(Ask::Triage);
        assert!(!l.down(t + s(100)));
        l.asking(Ask::Heartbeat, t);
        assert!(l.down(t + s(10)));
        l.answered(Ask::Triage);
        assert!(!l.down(t + s(100)), "the server is there");
        l.asking(Ask::Upload, t);
        assert!(!l.down(t + s(59)), "an upload may take a while");
        assert!(l.down(t + s(60)));
    }
}
