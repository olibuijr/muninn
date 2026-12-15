//! The ingest queue: every reindex (webhook push, startup heal, `MUNINN_INITIAL`, reconcile,
//! enrollment) is a job here, run one at a time by a single worker thread. Jobs for the same
//! (repo, branch) coalesce while they wait, so a burst of pushes costs one ingest.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// `/webhook/push` (the mirror hook or backfill.sh).
    Push,
    /// An enrolled mirror with no indexed files at startup.
    Heal,
    /// `MUNINN_INITIAL`.
    Initial,
    /// A mirror ref that moved past its indexed commit (a lost push).
    Reconcile,
    /// `POST /repos`.
    Enroll,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Push => "push",
            JobKind::Heal => "heal",
            JobKind::Initial => "initial",
            JobKind::Reconcile => "reconcile",
            JobKind::Enroll => "enroll",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub repo: String,
    pub branch: String,
    /// The webhook's `before`; only used when no indexed commit is recorded for the branch.
    pub before: Option<String>,
    /// Commit (or ref, for `MUNINN_INITIAL`) to index.
    pub after: String,
    /// Walk the whole tree at `after` instead of diffing from the indexed commit: every file is
    /// checked (unchanged ones are skipped by content hash) and files the tree lost are deleted.
    pub full: bool,
    pub kind: JobKind,
    pub queued_ms: u64,
}

impl Job {
    pub fn new(kind: JobKind, repo: &str, branch: &str, after: &str) -> Self {
        Job {
            repo: repo.into(),
            branch: branch.into(),
            before: None,
            after: after.into(),
            full: false,
            kind,
            queued_ms: crate::now_ms(),
        }
    }
}

/// Live progress of one running job.
#[derive(Debug)]
pub struct Progress {
    pub repo: String,
    pub branch: String,
    pub kind: JobKind,
    pub started_ms: u64,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    pub fn new(repo: &str, branch: &str, kind: JobKind, total: u64) -> Self {
        Progress {
            repo: repo.into(),
            branch: branch.into(),
            kind,
            started_ms: crate::now_ms(),
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
        }
    }

    pub fn tick(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    cv: Condvar,
    /// Jobs taken by `pop_wait` and not yet `finish`ed.
    inflight: AtomicU64,
}

impl Queue {
    /// Appends `job`, or folds it into a waiting job for the same (repo, branch): that job keeps
    /// its place and its older `before`, takes the newer `after`, and walks the full tree if
    /// either did. Returns the job's 1-based position and whether it was folded.
    pub fn push(&self, job: Job) -> (usize, bool) {
        let mut q = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((i, j)) = q
            .iter_mut()
            .enumerate()
            .find(|(_, j)| j.repo == job.repo && j.branch == job.branch)
        {
            // The waiting job's `before` is the older base; a newer one would skip its changes.
            j.after = job.after;
            j.full |= job.full;
            return (i + 1, true);
        }
        q.push_back(job);
        let n = q.len();
        drop(q);
        self.cv.notify_one();
        (n, false)
    }

    /// The next job, waiting up to `timeout` for one. Call `finish` when it is done.
    pub fn pop_wait(&self, timeout: Duration) -> Option<Job> {
        let q = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let (mut q, _) = self
            .cv
            .wait_timeout_while(q, timeout, |q| q.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        let job = q.pop_front();
        if job.is_some() {
            self.inflight.fetch_add(1, Ordering::SeqCst);
        }
        job
    }

    /// Marks a job from `pop_wait` as done.
    pub fn finish(&self) {
        let _ = self
            .inflight
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    }

    /// No job waiting and none taken but unfinished.
    pub fn idle(&self) -> bool {
        let q = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        q.is_empty() && self.inflight.load(Ordering::SeqCst) == 0
    }

    /// Drops every waiting job of `repo` (it was disabled); returns how many.
    pub fn remove_repo(&self, repo: &str) -> usize {
        let mut q = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let n = q.len();
        q.retain(|j| j.repo != repo);
        n - q.len()
    }

    /// (repo, branch) of the waiting jobs, next first.
    pub fn snapshot(&self) -> Vec<(String, String)> {
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|j| (j.repo.clone(), j.branch.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Files per minute for readyz: the running job's own rate once it has run 10 s, else the rate
/// of the last finished job (0 before the first).
pub fn files_per_min(done: u64, elapsed_ms: u64, last_rate: f64) -> f64 {
    if elapsed_ms >= 10_000 && done > 0 {
        done as f64 * 60_000.0 / elapsed_ms as f64
    } else {
        last_rate
    }
}

/// Seconds until `remaining` files are done at `per_min`; None without a rate.
pub fn eta_s(remaining: u64, per_min: f64) -> Option<u64> {
    (per_min > 0.0).then(|| (remaining as f64 * 60.0 / per_min).ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(repo: &str, branch: &str, before: Option<&str>, after: &str) -> Job {
        Job {
            before: before.map(String::from),
            ..Job::new(JobKind::Push, repo, branch, after)
        }
    }

    #[test]
    fn pushes_to_the_same_branch_coalesce() {
        let q = Queue::default();
        assert_eq!(q.push(job("a", "main", Some("s0"), "s1")), (1, false));
        assert_eq!(q.push(job("b", "main", None, "t1")), (2, false));
        assert_eq!(q.push(job("a", "dev", Some("d0"), "d1")), (3, false));
        // A second push to a/main folds into the first: newest after, oldest before, same place.
        assert_eq!(q.push(job("a", "main", Some("s1"), "s2")), (1, true));
        assert_eq!(q.len(), 3);
        let first = q.pop_wait(Duration::ZERO).unwrap();
        assert!(!q.idle());
        q.finish();
        assert_eq!(
            (first.before.as_deref(), first.after.as_str()),
            (Some("s0"), "s2")
        );
        assert_eq!(
            q.snapshot(),
            [("b".into(), "main".into()), ("a".into(), "dev".into())]
        );
        // Full wins: a backfill folded into a pending push walks the whole tree.
        let mut full = job("b", "main", None, "t2");
        full.full = true;
        assert_eq!(q.push(full), (1, true));
        let b = q.pop_wait(Duration::ZERO).unwrap();
        assert!(b.full);
        assert_eq!(b.after, "t2");
        q.finish();
        assert_eq!(q.remove_repo("a"), 1);
        assert!(q.is_empty());
        assert!(q.idle());
        assert!(q.pop_wait(Duration::from_millis(10)).is_none());
    }

    #[test]
    fn pop_wakes_on_push() {
        let q = std::sync::Arc::new(Queue::default());
        let q2 = q.clone();
        let h = std::thread::spawn(move || q2.pop_wait(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(50));
        q.push(job("a", "main", None, "x"));
        assert_eq!(h.join().unwrap().unwrap().after, "x");
    }

    #[test]
    fn rate_and_eta() {
        // 200 files in 60 s: 200/min; 400 left is 2 minutes.
        assert_eq!(files_per_min(200, 60_000, 7.0), 200.0);
        // Too early to tell: the last job's rate.
        assert_eq!(files_per_min(3, 2_000, 7.0), 7.0);
        assert_eq!(files_per_min(0, 60_000, 0.0), 0.0);
        assert_eq!(eta_s(400, 200.0), Some(120));
        assert_eq!(eta_s(400, 0.0), None);
        assert_eq!(eta_s(0, 50.0), Some(0));
    }
}
