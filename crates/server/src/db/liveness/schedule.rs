//! When to check a torrent again. Pure: the caller passes the time and the jitter.

use magnetar_core::liveness::{
    AGE_NEW, AGE_RECENT, DEAD_STREAK_LONG, TTL_DEAD_LONG, TTL_ERROR, TTL_JITTER, TTL_NEW, TTL_OLD,
    TTL_RECENT,
};

const DAY: i64 = 86_400;
/// From this many checks in a row without an answer on, the delay grows for every torrent.
const MISSES_LONG: u16 = 6;

/// What is known of a torrent before a check, or what a check leaves behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Known {
    /// It was answered at least once, or peers were seen when its dict was fetched.
    pub answered: bool,
    /// Answers in a row that found nobody.
    pub dead: u16,
    /// Checks in a row without an answer.
    pub misses: u16,
}

/// The interval after an answer. A torrent of up to 2 days is checked again after its own age (at
/// least 6 h), so a new one gets 7 checks in its first week; then every 2 days, from 90 days
/// on every 4. Dead three times in a row: every 7. `hot` (opened, or matching a saved search): at
/// most 6 h.
fn interval(age: i64, dead: u16, hot: bool) -> i64 {
    let ttl = if dead >= DEAD_STREAK_LONG {
        TTL_DEAD_LONG
    } else if age <= AGE_NEW {
        age.clamp(TTL_NEW, TTL_RECENT)
    } else if age <= AGE_RECENT {
        TTL_RECENT
    } else {
        TTL_OLD
    };
    if hot { ttl.min(TTL_NEW) } else { ttl }
}

/// The delay after the `misses`th check in a row without an answer: 1, 2, 4, 8, 16 hours, then 2, 4,
/// 7 days.
fn retry(misses: u16) -> i64 {
    match misses {
        0..MISSES_LONG => TTL_ERROR << misses.saturating_sub(1),
        MISSES_LONG => 2 * DAY,
        7 => 4 * DAY,
        _ => 7 * DAY,
    }
}

/// After a check: seconds until the next one, and what is known now. `peers`: the best count of the
/// answer, None when nobody answered. `age`: since the torrent was first seen. `jitter` in -1..=1
/// moves the delay by up to 10 %.
///
/// A miss says nothing about the torrent. One with a known result therefore keeps the interval that
/// result gave it, and only a long row of misses makes it longer.
pub fn next(peers: Option<u32>, before: Known, age: i64, hot: bool, jitter: f64) -> (i64, Known) {
    let after = match peers {
        Some(n) => Known {
            answered: true,
            dead: if n > 0 {
                0
            } else {
                before.dead.saturating_add(1)
            },
            misses: 0,
        },
        None => Known {
            misses: before.misses.saturating_add(1),
            ..before
        },
    };
    let ttl = match (peers, before.answered) {
        (Some(_), _) => interval(age, after.dead, hot),
        (None, false) => retry(after.misses),
        (None, true) if after.misses < MISSES_LONG => interval(age, after.dead, hot),
        (None, true) => interval(age, after.dead, hot).max(retry(after.misses)),
    };
    let spread = 1.0 + TTL_JITTER * jitter.clamp(-1.0, 1.0);
    ((ttl as f64 * spread).round() as i64, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600;

    fn known(answered: bool, dead: u16, misses: u16) -> Known {
        Known {
            answered,
            dead,
            misses,
        }
    }

    #[test]
    fn an_answer_sets_the_interval_by_age() {
        let ttl = |age| next(Some(3), Known::default(), age, false, 0.0).0;
        // The first week of a listed torrent (BG-2): 28 checks with a flat 6 h.
        let (mut age, mut checks) = (0, 0);
        while age <= 7 * DAY {
            age += ttl(age);
            checks += 1;
        }
        assert_eq!(checks, 7, "the first one included");
        for (age, want) in [
            (-HOUR, 6 * HOUR),
            (0, 6 * HOUR),
            (12 * HOUR, 12 * HOUR),
            (3 * DAY, 2 * DAY),
            (30 * DAY, 2 * DAY),
            (91 * DAY, 4 * DAY),
        ] {
            assert_eq!(ttl(age), want, "age {age}");
        }
    }

    #[test]
    fn hot_and_dead() {
        let old = 400 * DAY;
        assert_eq!(next(Some(3), Known::default(), old, true, 0.0).0, 6 * HOUR);
        let mut k = Known::default();
        let mut ttls = Vec::new();
        for _ in 0..4 {
            let (t, after) = next(Some(0), k, old, false, 0.0);
            ttls.push(t / DAY);
            k = after;
        }
        assert_eq!((ttls, k), (vec![4, 4, 7, 7], known(true, 4, 0)));
        assert_eq!(
            next(Some(1), k, old, false, 0.0),
            (4 * DAY, known(true, 0, 0))
        );
    }

    /// Never answered: 1.1 million of these were checked every day for ever.
    #[test]
    fn a_torrent_that_never_answers_is_left_alone() {
        let mut k = Known::default();
        let mut ttls = Vec::new();
        for _ in 0..10 {
            let (t, after) = next(None, k, DAY, true, 0.0);
            ttls.push(t / HOUR);
            k = after;
        }
        assert_eq!(ttls, [1, 2, 4, 8, 16, 48, 96, 168, 168, 168]);
        assert_eq!(k, known(false, 0, 10));
        // Never past the end, and one answer forgets the misses.
        let end = known(false, 0, u16::MAX);
        assert_eq!(next(None, end, DAY, false, 0.0), (7 * DAY, end));
        assert_eq!(next(Some(1), end, 0, false, 0.0).1, known(true, 0, 0));
    }

    #[test]
    fn a_miss_keeps_the_interval_of_a_known_result() {
        let old = 400 * DAY;
        for (dead, days) in [(0, 4), (3, 7)] {
            let mut k = known(true, dead, 0);
            let mut ttls = Vec::new();
            for _ in 0..8 {
                let (t, after) = next(None, k, old, false, 0.0);
                ttls.push(t / DAY);
                k = after;
            }
            let mut want = vec![days; 5];
            want.extend([days.max(2), days.max(4), 7]);
            assert_eq!(ttls, want);
            assert_eq!(k, known(true, dead, 8), "a miss is not a death");
        }
        // Hot: every 6 h, until the misses pile up.
        assert_eq!(next(None, known(true, 0, 0), old, true, 0.0).0, 6 * HOUR);
        assert_eq!(next(None, known(true, 0, 5), old, true, 0.0).0, 2 * DAY);
    }

    #[test]
    fn jitter_moves_every_delay() {
        for (peers, misses, ttl) in [(Some(1), 0, 4), (None, 5, 2), (None, 6, 4), (None, 7, 7)] {
            let at = |j| next(peers, known(false, 0, misses), 400 * DAY, false, j).0;
            assert_eq!(
                (at(-1.0), at(1.0)),
                (ttl * DAY * 9 / 10, ttl * DAY * 11 / 10)
            );
            assert_eq!(at(-9.0), at(-1.0));
        }
    }
}
