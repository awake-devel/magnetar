//! What one run of a worker leaves for the next about its line (D223): when it last sent something
//! and how far the router health probe had braked it, in one small file of the state dir.
//!
//! The limit on addresses holds for any 300 s, and the router does not care that the process that
//! contacted them is gone. A worker that starts within that window starts no new work until it has
//! passed: the line budget refuses every unit of work ([`Ledger::hold_for`]) and
//! [`super::governor::Governor::paused`] says `restart`, which holds the seed-check leases and with
//! them the trackers. Server calls and the health probes go on; they are not what is waited for, or
//! a worker that only says hello would push the end back for ever.
//!
//! The file is written within a second of the first packet, every [`SAVE_EVERY`] while something is
//! sent or braked, and at stop. So a kill loses a few seconds, which [`SLACK`] covers. No file: a
//! first start, nothing to wait for. One that cannot be read, or a time in the future (the clock was
//! set), says only that a run was here: one whole window, and never more.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use magnetar_core::dht::limiter::MAX_BRAKE_LEVEL;
use magnetar_core::linebudget::WINDOW;
use magnetar_core::netledger::Ledger;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::state::write_atomic;
use crate::dht::health::{BRAKE_FOR, HealthHub, RELAX_STEP};

pub const LINE_FILE: &str = "line.json";
const LOOK_EVERY: Duration = Duration::from_secs(1);
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// What a killed worker may have sent after the last time in its file.
const SLACK: Duration = Duration::from_secs(10);

/// Unix times.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    last_sent: Option<i64>,
    brake_level: u8,
    saved_at: i64,
}

/// What the run before asks of this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Left {
    /// How long new work waits.
    pub wait: Duration,
    /// The brake level to start with.
    pub level: u8,
}

fn secs(n: i64) -> Duration {
    Duration::from_secs(n.max(0) as u64)
}

/// The level now: it falls as it does in a running worker, `idle` after it was noted.
fn eased(level: u8, idle: Duration) -> u8 {
    let level = level.min(MAX_BRAKE_LEVEL);
    match idle.checked_sub(BRAKE_FOR) {
        None => level,
        Some(more) => {
            let steps = 1 + more.as_secs() / RELAX_STEP.as_secs();
            level.saturating_sub(steps.min(u64::from(MAX_BRAKE_LEVEL)) as u8)
        }
    }
}

/// `raw`: the file, None when there is none. Also returns what to go on from.
fn judge(raw: Option<&[u8]>, now: i64) -> (Left, Kept) {
    let Some(raw) = raw else {
        return Default::default();
    };
    let whole = Kept {
        last_sent: Some(now),
        ..Kept::default()
    };
    let mut kept = serde_json::from_slice(raw).unwrap_or(whole);
    if kept.last_sent.is_some_and(|t| t > now) {
        kept.last_sent = Some(now);
    }
    let since = |t: i64| secs(now.saturating_sub(t));
    let wait = kept.last_sent.map_or(Duration::ZERO, |t| {
        (WINDOW + SLACK).saturating_sub(since(t)).min(WINDOW)
    });
    kept.brake_level = eased(kept.brake_level, since(kept.saved_at));
    let left = Left {
        wait,
        level: kept.brake_level,
    };
    (left, kept)
}

struct Notes {
    kept: Kept,
    written: Option<Instant>,
    failed: bool,
}

/// Keeps the file.
pub struct Keeper {
    path: PathBuf,
    ledger: Arc<Ledger>,
    started: Instant,
    notes: Mutex<Notes>,
}

impl Keeper {
    /// Read what the run before left in `dir`, which exists.
    pub fn open(dir: &Path, ledger: &Arc<Ledger>) -> (Arc<Self>, Left) {
        let path = dir.join(LINE_FILE);
        let raw = match std::fs::read(&path) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            // Judged as a file that makes no sense.
            Err(_) => Some(Vec::new()),
        };
        let (left, kept) = judge(raw.as_deref(), magnetar_core::now());
        let keeper = Self {
            path,
            ledger: ledger.clone(),
            started: Instant::now(),
            notes: Mutex::new(Notes {
                kept,
                written: None,
                failed: false,
            }),
        };
        if raw.is_some() {
            // The next start counts from the same time, also when this one had to guess it.
            keeper.write(&mut keeper.notes.lock().unwrap());
        }
        (Arc::new(keeper), left)
    }

    fn write(&self, n: &mut Notes) {
        n.kept.saved_at = magnetar_core::now();
        n.written = Some(Instant::now());
        let r = serde_json::to_vec(&n.kept)
            .map_err(std::io::Error::from)
            .and_then(|raw| write_atomic(&self.path, &raw));
        if let Err(e) = &r
            && !n.failed
        {
            tracing::warn!(
                "worker: {} cannot be written ({e}): a restart will not know what this run \
                 contacted, and may pass the line's limit",
                self.path.display()
            );
        }
        n.failed = r.is_err();
    }

    /// Note what was sent until now, and the brake level. `end`: this is the last time.
    pub fn save(&self, level: u8, end: bool) {
        let mut n = self.notes.lock().unwrap();
        let mut now = n.kept;
        // (Something older was sent before this run: only in tests.)
        let sent = self.ledger.since_work();
        if let Some(ago) = sent.filter(|ago| *ago <= self.started.elapsed()) {
            now.last_sent = Some(magnetar_core::now() - ago.as_secs() as i64);
        }
        now.brake_level = level;
        let due = n.written.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
        let first = now.last_sent.is_some() && n.kept.last_sent.is_none();
        let changed = now.last_sent != n.kept.last_sent || level > 0;
        if first || level != n.kept.brake_level || changed && (due || end) {
            n.kept = now;
            self.write(&mut n);
        }
    }

    /// Save until aborted.
    pub async fn run(self: Arc<Self>, hub: Option<Arc<HealthHub>>) {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            self.save(level_of(&hub), false);
        }
    }
}

/// The level of the last sample: the hub's own is 0 once its probe has stopped.
pub fn level_of(hub: &Option<Arc<HealthHub>>) -> u8 {
    hub.as_ref().map_or(0, |h| h.stats.lock().unwrap().level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use magnetar_core::netledger::Class;

    const NOW: i64 = 1_800_000_000;

    fn left(last_sent: i64, brake_level: u8, saved_at: i64) -> Left {
        let kept = Kept {
            last_sent: Some(last_sent),
            brake_level,
            saved_at,
        };
        judge(Some(&serde_json::to_vec(&kept).unwrap()), NOW).0
    }

    #[test]
    fn the_wait_ends_with_the_window_and_is_never_longer() {
        let wait = |ago: i64| left(NOW - ago, 0, NOW - ago).wait.as_secs();
        assert_eq!(judge(None, NOW).0, Left::default(), "a first start");
        assert_eq!((wait(0), wait(10), wait(11)), (300, 300, 299));
        assert_eq!((wait(200), wait(309), wait(310)), (110, 1, 0));
        assert_eq!(wait(NOW), 0);
        assert_eq!(wait(-1_000_000), 300, "in the future");
        assert_eq!(left(i64::MIN, 0, i64::MIN).wait, Duration::ZERO);
        assert_eq!(left(i64::MAX, 0, i64::MAX).wait, WINDOW);
        for raw in ["", "{", "{}", "[1]", r#"{"last_sent":"x"}"#, "\0\0\0"] {
            let (l, kept) = judge(Some(raw.as_bytes()), NOW);
            assert_eq!((l.wait, l.level), (WINDOW, 0), "{raw:?}");
            assert_eq!(kept.last_sent, Some(NOW), "the next start waits the rest");
        }
    }

    #[test]
    fn the_brake_level_falls_as_in_a_running_worker() {
        let level = |l: u8, ago: i64| left(NOW - ago, l, NOW - ago).level;
        assert_eq!((level(3, 0), level(3, 299), level(3, 300)), (3, 3, 2));
        assert_eq!((level(3, 359), level(3, 360), level(3, 420)), (2, 1, 0));
        assert_eq!((level(1, 300), level(200, 0), level(3, NOW)), (0, 3, 0));
    }

    /// The file is there while the worker runs (a kill leaves it), and says when it last sent.
    #[tokio::test(start_paused = true)]
    async fn the_file_follows_what_is_sent() {
        let dir = std::env::temp_dir().join(format!("mg-restart-{:016x}", rand::random::<u64>()));
        crate::worker::state::ensure_dir(&dir).unwrap();
        let ledger = Arc::new(Ledger::new());
        ledger.count_local(true);
        let send = |c| ledger.udp(c, 1, "127.0.0.1:1".parse().unwrap());
        let read = || serde_json::from_slice::<Kept>(&std::fs::read(dir.join(LINE_FILE)).unwrap());
        let (k, l) = Keeper::open(&dir, &ledger);
        assert_eq!(l, Left::default());
        let hub = HealthHub::new(None);
        let task = tokio::spawn(k.clone().run(Some(hub.clone())));
        send(Class::Other);
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(!dir.join(LINE_FILE).exists(), "nothing to remember yet");
        send(Class::Dht);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(read().unwrap().last_sent.is_some(), "within a second");
        hub.stats.lock().unwrap().level = 2;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(read().unwrap().brake_level, 2, "at once");
        task.abort();
        let (_, l) = Keeper::open(&dir, &ledger);
        assert_eq!((l.wait, l.level), (WINDOW, 2));

        // Neither a guess nor a wait that is running is made longer by another start.
        std::fs::write(dir.join(LINE_FILE), "").unwrap();
        assert_eq!(Keeper::open(&dir, &ledger).1.wait, WINDOW);
        let guess = read().unwrap().last_sent.unwrap();
        assert!((magnetar_core::now() - guess).abs() <= 5);
        let kept = Kept {
            last_sent: Some(magnetar_core::now() - 200),
            ..Kept::default()
        };
        std::fs::write(dir.join(LINE_FILE), serde_json::to_vec(&kept).unwrap()).unwrap();
        for _ in 0..3 {
            let (k, l) = Keeper::open(&dir, &ledger);
            assert!((100..=110).contains(&l.wait.as_secs()), "{l:?}");
            k.save(0, true);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
