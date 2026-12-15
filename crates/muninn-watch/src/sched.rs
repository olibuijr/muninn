//! When muninn-watch looks at a repo, and whether it runs `git status` when it does.
//!
//! - A repo changed in the last ACTIVE_FOR is ticked every ACTIVE_TICK, others every IDLE_TICK;
//!   an inotify event on one of its directories makes it due DEBOUNCE after the first event.
//! - Each tick computes a cheap stamp (mtime and size of the git index, HEAD, the dirty files
//!   and, without inotify, the directories holding tracked files). `git status` runs when an
//!   event arrived, the stamp moved, a resync was asked for, or the full interval passed (an
//!   in-place write to a clean file moves no directory mtime, so without inotify it is found by
//!   the full status: every FULL_ACTIVE while active, FULL_IDLE otherwise).
use std::time::{Duration, Instant};

pub const ACTIVE_FOR: Duration = Duration::from_secs(300);
pub const ACTIVE_TICK: Duration = Duration::from_secs(1);
pub const IDLE_TICK: Duration = Duration::from_secs(15);
pub const DEBOUNCE: Duration = Duration::from_millis(150);
pub const FULL_WATCHED: Duration = Duration::from_secs(60);
pub const FULL_ACTIVE: Duration = Duration::from_secs(5);
pub const FULL_IDLE: Duration = Duration::from_secs(15);

#[derive(Default, Clone, Debug)]
pub struct Sched {
    pub last_change: Option<Instant>,
    pub last_status: Option<Instant>,
    pub last_tick: Option<Instant>,
    /// First inotify event not yet handled.
    pub event_at: Option<Instant>,
    pub stamp: u64,
    /// Post a full snapshot at the next check even when nothing changed (indexd restarted).
    pub resync: bool,
}

impl Sched {
    pub fn active(&self, now: Instant) -> bool {
        self.last_change
            .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_FOR)
    }

    pub fn tick(&self, now: Instant) -> Duration {
        if self.active(now) {
            ACTIVE_TICK
        } else {
            IDLE_TICK
        }
    }

    /// When the repo next wants a check.
    pub fn due_at(&self, now: Instant) -> Instant {
        if self.resync {
            return now;
        }
        let tick = self.last_tick.map_or(now, |t| t + self.tick(now));
        match self.event_at {
            Some(e) => tick.min(e + DEBOUNCE),
            None => tick,
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        self.due_at(now) <= now
    }

    pub fn event(&mut self, now: Instant) {
        self.event_at.get_or_insert(now);
    }

    pub fn full_every(&self, now: Instant, watched: bool) -> Duration {
        if watched {
            FULL_WATCHED
        } else if self.active(now) {
            FULL_ACTIVE
        } else {
            FULL_IDLE
        }
    }

    /// Whether a due check runs git status, given this tick's stamp.
    pub fn needs_status(&self, now: Instant, stamp: u64, watched: bool) -> bool {
        self.resync
            || self.event_at.is_some()
            || stamp != self.stamp
            || self
                .last_status
                .is_none_or(|t| now.saturating_duration_since(t) >= self.full_every(now, watched))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_repos_are_ticked_slowly_and_active_ones_each_second() {
        let t0 = Instant::now();
        let mut s = Sched::default();
        assert!(s.due(t0), "a new repo is due at once");
        s.last_tick = Some(t0);
        s.last_status = Some(t0);
        assert!(!s.due(t0 + Duration::from_secs(14)));
        assert!(s.due(t0 + IDLE_TICK));
        s.last_change = Some(t0);
        assert!(s.due(t0 + ACTIVE_TICK));
        // Active for five minutes after the last change, then idle again.
        assert_eq!(s.tick(t0 + Duration::from_secs(299)), ACTIVE_TICK);
        assert_eq!(s.tick(t0 + Duration::from_secs(301)), IDLE_TICK);
    }

    #[test]
    fn events_are_debounced_and_force_a_status() {
        let t0 = Instant::now();
        let mut s = Sched {
            last_tick: Some(t0),
            last_status: Some(t0),
            ..Default::default()
        };
        s.event(t0 + Duration::from_secs(3));
        s.event(t0 + Duration::from_secs(4));
        assert_eq!(s.due_at(t0), t0 + Duration::from_secs(3) + DEBOUNCE);
        assert!(s.needs_status(t0 + Duration::from_secs(4), 0, true));
        s.resync = true;
        assert!(s.due(t0));
    }

    #[test]
    fn the_stamp_gates_git_status_between_full_runs() {
        let t0 = Instant::now();
        let s = Sched {
            last_tick: Some(t0),
            last_status: Some(t0),
            last_change: Some(t0),
            stamp: 7,
            ..Default::default()
        };
        let t1 = t0 + Duration::from_secs(1);
        assert!(!s.needs_status(t1, 7, false));
        assert!(s.needs_status(t1, 8, false));
        assert!(s.needs_status(t0 + FULL_ACTIVE, 7, false));
        assert!(
            !s.needs_status(t0 + FULL_ACTIVE, 7, true),
            "with inotify the backstop is longer"
        );
        assert!(s.needs_status(t0 + FULL_WATCHED, 7, true));
    }
}
