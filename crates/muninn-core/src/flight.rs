//! Concurrency helpers for shared lookups that many requests need at once.
//!
//! - [`Flight`]: a small cache of keyed results where concurrent callers of the same key wait
//!   for one computation while callers of other keys run theirs in parallel (single-flight).
//! - [`Refreshing`]: one value recomputed when it is older than its time to live, by one caller
//!   at a time; while that runs, the others keep getting the previous value
//!   (stale-while-revalidate) and only wait when there is none yet.
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct FlightState<K, V> {
    recent: VecDeque<(K, V)>,
    inflight: HashMap<K, Arc<OnceLock<V>>>,
    /// Bumped by `clear`, so a computation that started before it does not store its result.
    generation: u64,
}

/// Results of recent keys plus the computations in flight; see the module docs.
pub struct Flight<K, V> {
    cap: usize,
    st: Mutex<FlightState<K, V>>,
}

impl<K: Eq + Hash + Clone, V: Clone> Flight<K, V> {
    /// Keeps the results of the last `cap` keys.
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            st: Mutex::new(FlightState {
                recent: VecDeque::new(),
                inflight: HashMap::new(),
                generation: 0,
            }),
        }
    }

    /// The cached result for `key`, else the result of the computation already running for it,
    /// else `f()` (run by this caller, without holding any lock).
    pub fn get_or_run(&self, key: K, f: impl FnOnce() -> V) -> V {
        let (cell, generation) = {
            let mut g = lock(&self.st);
            if let Some((_, v)) = g.recent.iter().find(|(k, _)| *k == key) {
                return v.clone();
            }
            let generation = g.generation;
            (
                g.inflight.entry(key.clone()).or_default().clone(),
                generation,
            )
        };
        let mut ran = false;
        let v = cell
            .get_or_init(|| {
                ran = true;
                f()
            })
            .clone();
        if ran {
            let mut g = lock(&self.st);
            if g.generation == generation {
                g.inflight.remove(&key);
                if g.recent.len() >= self.cap {
                    g.recent.pop_front();
                }
                g.recent.push_back((key, v.clone()));
            }
        }
        v
    }

    /// Drops every cached result; computations in flight finish but are not stored.
    pub fn clear(&self) {
        let mut g = lock(&self.st);
        g.recent.clear();
        g.inflight.clear();
        g.generation += 1;
    }

    pub fn len(&self) -> usize {
        lock(&self.st).recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// (key, computed at, time to live, value).
type Slot<K, V> = Option<(K, Instant, Duration, V)>;

/// One value per key (only the last key is kept); see the module docs.
pub struct Refreshing<K, V> {
    cur: Mutex<Slot<K, V>>,
    refresh: Mutex<()>,
}

impl<K: PartialEq + Clone, V: Clone> Default for Refreshing<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: PartialEq + Clone, V: Clone> Refreshing<K, V> {
    pub const fn new() -> Self {
        Self {
            cur: Mutex::new(None),
            refresh: Mutex::new(()),
        }
    }

    fn current(&self, key: &K, fresh_only: bool) -> Option<V> {
        match &*lock(&self.cur) {
            Some((k, t, ttl, v)) if k == key && (!fresh_only || t.elapsed() < *ttl) => {
                Some(v.clone())
            }
            _ => None,
        }
    }

    /// The value for `key`: the stored one while it is fresh; otherwise one caller runs `f`
    /// (which returns the value and how long it stays fresh) while the others get the stale
    /// value, or wait for that caller when there is none for this key.
    pub fn get(&self, key: &K, f: impl FnOnce() -> (V, Duration)) -> V {
        if let Some(v) = self.current(key, true) {
            return v;
        }
        let _guard = match self.refresh.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(v) = self.current(key, false) {
                    return v;
                }
                lock(&self.refresh)
            }
        };
        // Another caller may have refreshed it while this one waited.
        if let Some(v) = self.current(key, true) {
            return v;
        }
        let (v, ttl) = f();
        *lock(&self.cur) = Some((key.clone(), Instant::now(), ttl, v.clone()));
        v
    }

    /// Forgets the stored value (the next `get` recomputes it and every caller waits for it).
    pub fn invalidate(&self) {
        *lock(&self.cur) = None;
    }

    /// Marks the stored value stale: the next `get` refreshes it while concurrent callers still
    /// get the old one.
    pub fn mark_stale(&self) {
        if let Some(s) = &mut *lock(&self.cur) {
            s.2 = Duration::ZERO;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn different_keys_run_in_parallel_and_one_key_runs_once() {
        let f: Flight<u64, u64> = Flight::new(8);
        let runs = AtomicUsize::new(0);
        let t = Instant::now();
        std::thread::scope(|s| {
            for k in 0..8u64 {
                let (f, runs) = (&f, &runs);
                s.spawn(move || {
                    f.get_or_run(k, || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        k * 10
                    })
                });
            }
        });
        // Eight 100 ms computations of different keys: parallel, not 800 ms in a row.
        assert!(
            t.elapsed() < Duration::from_millis(450),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(runs.load(Ordering::SeqCst), 8);
        let t = Instant::now();
        let got: Vec<u64> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let (f, runs) = (&f, &runs);
                    s.spawn(move || {
                        f.get_or_run(99, || {
                            runs.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(100));
                            7
                        })
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(got, vec![7; 8]);
        assert_eq!(runs.load(Ordering::SeqCst), 9, "one run for the shared key");
        assert!(t.elapsed() < Duration::from_millis(450));
        // Cached now; clear forgets it.
        assert_eq!(f.get_or_run(99, || 8), 7);
        f.clear();
        assert_eq!(f.get_or_run(99, || 8), 8);
    }

    #[test]
    fn flight_keeps_the_last_keys() {
        let f: Flight<u32, u32> = Flight::new(2);
        for k in 0..3 {
            f.get_or_run(k, || k);
        }
        assert_eq!(f.len(), 2);
        assert_eq!(f.get_or_run(0, || 100), 100, "the oldest key was dropped");
    }

    #[test]
    fn refreshing_serves_stale_while_one_caller_refreshes() {
        let r: Refreshing<&str, u32> = Refreshing::new();
        assert_eq!(r.get(&"a", || (1, Duration::from_millis(0))), 1);
        let started = AtomicUsize::new(0);
        let t = Instant::now();
        let got: Vec<u32> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..6)
                .map(|_| {
                    let (r, started) = (&r, &started);
                    s.spawn(move || {
                        r.get(&"a", || {
                            started.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(200));
                            (2, Duration::from_secs(60))
                        })
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(started.load(Ordering::SeqCst), 1, "one refresh");
        // The refresher gets the new value; the others got the stale one without waiting.
        assert!(got.contains(&2) && got.contains(&1), "{got:?}");
        assert!(got.iter().all(|v| *v == 1 || *v == 2), "{got:?}");
        assert!(t.elapsed() < Duration::from_millis(400));
        // Fresh now; another key has no stale value, so it is computed.
        assert_eq!(r.get(&"a", || (3, Duration::from_secs(1))), 2);
        assert_eq!(r.get(&"b", || (4, Duration::from_secs(1))), 4);
        r.invalidate();
        assert_eq!(r.get(&"b", || (5, Duration::from_secs(1))), 5);
    }
}
