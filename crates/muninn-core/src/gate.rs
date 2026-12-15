use std::cell::Cell;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lane {
    Query = 0,
    Ingest = 1,
    Fill = 2,
}

thread_local! { static LANE: Cell<Lane> = const { Cell::new(Lane::Fill) }; }

pub fn with_lane<R>(l: Lane, f: impl FnOnce() -> R) -> R {
    let prev = LANE.with(|c| c.replace(l));
    let r = f();
    LANE.with(|c| c.set(prev));
    r
}

pub fn current_lane() -> Lane {
    LANE.with(|c| c.get())
}

struct State {
    free: usize,
    /// Slots in all, and permits out now (can exceed `total` right after it shrank).
    total: usize,
    in_use: usize,
    waiting: [usize; 3],
    wait_ms: [u64; 3],
    served: [u64; 3],
}

pub struct Gate {
    st: Mutex<State>,
    cv: Condvar,
}

pub struct Permit<'a>(&'a Gate);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut s = self.0.st.lock().unwrap();
        // After set_slots shrank the gate, a returned slot only frees one below the new total.
        s.in_use -= 1;
        s.free = s.total.saturating_sub(s.in_use);
        drop(s);
        self.0.cv.notify_all();
    }
}

impl Gate {
    pub const fn new(n: usize) -> Self {
        Gate {
            st: Mutex::new(State {
                free: n,
                total: n,
                in_use: 0,
                waiting: [0; 3],
                wait_ms: [0; 3],
                served: [0; 3],
            }),
            cv: Condvar::new(),
        }
    }

    /// A lane may take a slot only when no higher-priority lane is waiting.
    pub fn acquire(&self, lane: Lane, timeout: Duration) -> Option<Permit<'_>> {
        let l = lane as usize;
        let start = Instant::now();
        let mut s = self.st.lock().unwrap();
        s.waiting[l] += 1;
        loop {
            if s.free > 0 && s.waiting[..l].iter().all(|w| *w == 0) {
                s.waiting[l] -= 1;
                s.free -= 1;
                s.in_use += 1;
                s.served[l] += 1;
                s.wait_ms[l] += start.elapsed().as_millis() as u64;
                return Some(Permit(self));
            }
            let left = timeout.checked_sub(start.elapsed())?;
            let (g, r) = self.cv.wait_timeout(s, left).unwrap();
            s = g;
            if r.timed_out() && start.elapsed() >= timeout {
                s.waiting[l] -= 1;
                self.cv.notify_all();
                return None;
            }
        }
    }

    /// Changes the number of slots (at least 1). Slots taken now stay taken; when shrinking,
    /// new permits wait until enough of them are back.
    pub fn set_slots(&self, n: usize) {
        let n = n.max(1);
        let mut s = self.st.lock().unwrap();
        s.total = n;
        s.free = n.saturating_sub(s.in_use);
        drop(s);
        self.cv.notify_all();
    }

    pub fn slots(&self) -> usize {
        self.st.lock().unwrap().total
    }

    pub fn stats(&self) -> serde_json::Value {
        let s = self.st.lock().unwrap();
        let n = ["query", "ingest", "fill"];
        let mut o = serde_json::Map::new();
        for (i, name) in n.iter().enumerate() {
            o.insert(
                (*name).into(),
                serde_json::json!({"waiting": s.waiting[i], "served": s.served[i],
                    "avg_wait_ms": s.wait_ms[i].checked_div(s.served[i]).unwrap_or(0)}),
            );
        }
        serde_json::Value::Object(o)
    }
}

pub static EMBED_GATE: Gate = Gate::new(2);
pub static RERANK_GATE: Gate = Gate::new(2);

/// How long a query waits for an embed or rerank slot before it goes without (a search then
/// runs lexical-only or keeps its fused order): `MUNINN_QUERY_WAIT_MS`, default 800.
pub fn query_wait() -> Duration {
    static W: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        Duration::from_millis(
            std::env::var("MUNINN_QUERY_WAIT_MS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(800),
        )
    })
}

/// Sets the embed and rerank slots from `MUNINN_EMBED_SLOTS` / `MUNINN_RERANK_SLOTS` (default
/// 2 each; match the model server's parallel slots, llama-server `-np`).
pub fn configure_from_env() {
    for (k, g) in [
        ("MUNINN_EMBED_SLOTS", &EMBED_GATE),
        ("MUNINN_RERANK_SLOTS", &RERANK_GATE),
    ] {
        if let Some(n) = std::env::var(k).ok().and_then(|v| v.trim().parse().ok()) {
            g.set_slots(n);
        }
    }
}

pub fn timeout_for(l: Lane) -> Duration {
    match l {
        Lane::Query => query_wait(),
        _ => Duration::from_secs(600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_beats_fill_and_times_out() {
        let g = Gate::new(1);
        let p = g.acquire(Lane::Fill, Duration::from_secs(1)).unwrap();
        assert!(g.acquire(Lane::Query, Duration::from_millis(30)).is_none());
        drop(p);
        assert!(g.acquire(Lane::Query, Duration::from_millis(30)).is_some());
    }

    #[test]
    fn slots_can_grow_and_shrink() {
        let g = Gate::new(1);
        let a = g.acquire(Lane::Query, Duration::from_millis(10)).unwrap();
        g.set_slots(3);
        let b = g.acquire(Lane::Query, Duration::from_millis(10)).unwrap();
        let c = g.acquire(Lane::Query, Duration::from_millis(10)).unwrap();
        assert!(g.acquire(Lane::Query, Duration::from_millis(10)).is_none());
        g.set_slots(1);
        drop((a, b));
        assert!(
            g.acquire(Lane::Query, Duration::from_millis(10)).is_none(),
            "one slot, still taken"
        );
        drop(c);
        assert!(g.acquire(Lane::Query, Duration::from_millis(10)).is_some());
        assert_eq!(g.slots(), 1);
    }
}
