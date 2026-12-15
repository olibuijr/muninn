//! Repo indexes held in memory on demand. Indexd used to load every repo at startup and keep
//! it forever; this cache loads a repo from Postgres on first use (or at startup while the
//! budget allows) and evicts the least recently used repos once the estimated size of the
//! resident ones (`Index::heap_bytes`) passes a byte budget, `MUNINN_INDEX_BUDGET_MB`
//! (default 1200, 0 = no limit). A repo a search or an ingest is using is never evicted under
//! it; it goes at the next check after it is released. Without a store nothing is evicted,
//! since an in-memory index cannot be reloaded.

use crate::index::Index;
use crate::pg::PgStore;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

pub const BUDGET_ENV: &str = "MUNINN_INDEX_BUDGET_MB";
pub const DEFAULT_BUDGET_MB: usize = 1200;
/// Repos loaded in parallel when a search needs several that are not resident.
const LOAD_THREADS: usize = 4;

/// The budget in bytes from `MUNINN_INDEX_BUDGET_MB` (0 = unlimited).
pub fn budget_from_env() -> usize {
    std::env::var(BUDGET_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_BUDGET_MB)
        .saturating_mul(1024 * 1024)
}

pub type SharedIndex = Arc<Mutex<Index>>;
type Loader = Box<dyn Fn(&str) -> Option<Index> + Send + Sync>;

struct Entry {
    ix: SharedIndex,
    last: u64,
    bytes: usize,
}

#[derive(Default)]
struct Inner {
    /// Every repo that can be loaded (registered, loaded or created).
    known: BTreeSet<String>,
    resident: HashMap<String, Entry>,
    /// One lock per repo being loaded, so concurrent first uses load it once.
    loading: HashMap<String, Arc<Mutex<()>>>,
    /// Default branch per repo (its mirror's HEAD), applied to the index whenever it loads.
    defaults: HashMap<String, String>,
    tick: u64,
    loads: u64,
    evictions: u64,
}

impl Inner {
    fn touch(&mut self, name: &str) -> Option<SharedIndex> {
        self.tick += 1;
        let t = self.tick;
        self.resident.get_mut(name).map(|e| {
            e.last = t;
            e.ix.clone()
        })
    }
}

/// Default: no store (in-memory indexes, tests), so nothing is loaded or evicted.
#[derive(Default)]
pub struct IndexCache {
    store: Option<Arc<PgStore>>,
    /// Reloads an evicted repo; None: nothing is ever evicted.
    loader: Option<Loader>,
    budget: usize,
    inner: Mutex<Inner>,
}

impl IndexCache {
    /// A cache over `store` with a budget in bytes (0 = unlimited).
    pub fn new(store: Option<Arc<PgStore>>, budget: usize) -> Self {
        let loader: Option<Loader> = store
            .clone()
            .map(|s| Box::new(move |name: &str| Index::try_with_store(name, s.clone())) as Loader);
        Self {
            store,
            loader,
            budget,
            inner: Mutex::default(),
        }
    }

    /// A cache whose repos come from `loader` (None: the load failed); for tests and tools.
    pub fn with_loader(
        budget: usize,
        loader: impl Fn(&str) -> Option<Index> + Send + Sync + 'static,
    ) -> Self {
        Self {
            store: None,
            loader: Some(Box::new(loader)),
            budget,
            inner: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Records `name`'s default branch (the branch unfiltered searches prefer when a chunk is on
    /// several) and applies it to the resident index, now and after every reload.
    pub fn set_default_branch(&self, name: &str, branch: Option<&str>) {
        let ix = {
            let mut g = self.lock();
            match branch.filter(|b| !b.is_empty()) {
                Some(b) => g.defaults.insert(name.to_string(), b.to_string()),
                None => g.defaults.remove(name),
            };
            g.resident.get(name).map(|e| e.ix.clone())
        };
        if let Some(ix) = ix {
            ix.lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_default_branch(branch);
        }
    }

    /// The recorded default branch of `name`.
    pub fn default_branch(&self, name: &str) -> Option<String> {
        self.lock().defaults.get(name).cloned()
    }

    /// Makes `name` loadable without loading it.
    pub fn register(&self, name: &str) {
        self.lock().known.insert(name.to_string());
    }

    /// Every known repo, sorted.
    pub fn names(&self) -> Vec<String> {
        self.lock().known.iter().cloned().collect()
    }

    pub fn known_len(&self) -> usize {
        self.lock().known.len()
    }

    pub fn resident_len(&self) -> usize {
        self.lock().resident.len()
    }

    pub fn is_resident(&self, name: &str) -> bool {
        self.lock().resident.contains_key(name)
    }

    /// Estimated bytes of the resident indexes, as of the last check.
    pub fn resident_bytes(&self) -> usize {
        self.lock().resident.values().map(|e| e.bytes).sum()
    }

    /// The resident indexes by name, without loading anything or changing the LRU order (for
    /// metrics).
    pub fn resident(&self) -> Vec<(String, SharedIndex)> {
        let mut v: Vec<(String, SharedIndex)> = self
            .lock()
            .resident
            .iter()
            .map(|(n, e)| (n.clone(), e.ix.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// The repo's index, loading it if it is known but not resident; None for an unknown repo
    /// or a failed load.
    pub fn get(&self, name: &str) -> Option<SharedIndex> {
        self.fetch(name, false, true)
    }

    /// The repo's index, loaded or created (empty) when it has none yet; for ingest.
    pub fn get_or_create(&self, name: &str) -> SharedIndex {
        self.fetch(name, true, true).expect("create never fails")
    }

    /// Startup warm-up: registers `name` and loads it if it fits the budget next to what is
    /// already resident, without evicting anything. Skipped (no load) once another repo of
    /// average size would not fit; a repo that turns out too big is dropped again. True when
    /// it is resident afterwards.
    pub fn preload(&self, name: &str) -> bool {
        self.register(name);
        if self.is_resident(name) {
            return true;
        }
        let limited = self.budget > 0 && self.loader.is_some();
        if limited {
            let (bytes, n) = {
                let g = self.lock();
                (
                    g.resident.values().map(|e| e.bytes).sum::<usize>(),
                    g.resident.len(),
                )
            };
            if n > 0 && bytes + bytes / n > self.budget {
                return false;
            }
        }
        if self.fetch(name, false, false).is_none() {
            return false;
        }
        if limited && self.resident_bytes() > self.budget {
            self.unload(name);
            return false;
        }
        true
    }

    /// Puts an index built by the caller in the cache (replacing a resident one) and returns it.
    pub fn insert(&self, name: &str, mut ix: Index) -> SharedIndex {
        if let Some(b) = self.default_branch(name) {
            ix.set_default_branch(Some(&b));
        }
        let bytes = ix.heap_bytes();
        let shared = Arc::new(Mutex::new(ix));
        let mut g = self.lock();
        g.tick += 1;
        let last = g.tick;
        g.known.insert(name.to_string());
        g.resident.insert(
            name.to_string(),
            Entry {
                ix: shared.clone(),
                last,
                bytes,
            },
        );
        shared
    }

    /// Drops the resident index (it reloads on next use). True if it was resident.
    pub fn unload(&self, name: &str) -> bool {
        let e = self.lock().resident.remove(name);
        e.is_some()
    }

    /// Forgets `name` entirely (disabled or purged repo). True if it was known.
    pub fn remove(&self, name: &str) -> bool {
        let mut g = self.lock();
        let e = g.resident.remove(name);
        let known = g.known.remove(name);
        drop(g);
        drop(e);
        known
    }

    fn fetch(&self, name: &str, create: bool, enforce: bool) -> Option<SharedIndex> {
        let gate = {
            let mut g = self.lock();
            if let Some(ix) = g.touch(name) {
                return Some(ix);
            }
            if !create && !g.known.contains(name) {
                return None;
            }
            g.loading.entry(name.to_string()).or_default().clone()
        };
        let _loading = gate.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ix) = self.lock().touch(name) {
            return Some(ix);
        }
        let t = Instant::now();
        let loaded = self.loader.as_ref().and_then(|l| l(name));
        let mut ix = match loaded {
            Some(ix) => ix,
            None if create => match &self.store {
                Some(s) => Index::with_store(name, s.clone()),
                None => Index::new(name),
            },
            None => {
                self.lock().loading.remove(name);
                return None;
            }
        };
        if let Some(b) = self.default_branch(name) {
            ix.set_default_branch(Some(&b));
        }
        let bytes = ix.heap_bytes();
        let chunks = ix.chunk_count();
        let shared = Arc::new(Mutex::new(ix));
        {
            let mut g = self.lock();
            g.tick += 1;
            let last = g.tick;
            g.known.insert(name.to_string());
            g.resident.insert(
                name.to_string(),
                Entry {
                    ix: shared.clone(),
                    last,
                    bytes,
                },
            );
            g.loads += 1;
            g.loading.remove(name);
        }
        if self.loader.is_some() {
            eprintln!(
                "{}",
                serde_json::json!({"event": "index_loaded", "repo": name, "chunks": chunks,
                    "bytes": bytes, "ms": t.elapsed().as_millis() as u64})
            );
        }
        if enforce {
            self.enforce_keeping(Some(name));
        }
        Some(shared)
    }

    /// The indexes a search covers, sorted by name: `repo` alone or every known repo. Missing
    /// ones are loaded first (several at once). An unscoped search over more repos than fit the
    /// budget holds them all until it ends, then the next check evicts down to the budget.
    pub fn select(&self, repo: Option<&str>) -> Vec<(String, SharedIndex)> {
        let names: Vec<String> = match repo {
            Some(r) => vec![r.to_string()],
            None => self.names(),
        };
        self.select_names(names)
    }

    /// `select` over the given names (unknown ones are skipped), loading the missing ones in
    /// parallel; sorted by name.
    pub fn select_names(&self, names: Vec<String>) -> Vec<(String, SharedIndex)> {
        self.enforce();
        let mut out = Vec::new();
        let mut missing = Vec::new();
        {
            let mut g = self.lock();
            for n in names {
                match g.touch(&n) {
                    Some(ix) => out.push((n, ix)),
                    None if g.known.contains(&n) => missing.push(n),
                    None => {}
                }
            }
        }
        if missing.len() == 1 {
            let n = missing.pop().expect("one");
            if let Some(ix) = self.get(&n) {
                out.push((n, ix));
            }
        } else if !missing.is_empty() {
            let next = AtomicUsize::new(0);
            let got = Mutex::new(Vec::new());
            std::thread::scope(|s| {
                for _ in 0..LOAD_THREADS.min(missing.len()) {
                    s.spawn(|| {
                        while let Some(n) = missing.get(next.fetch_add(1, Ordering::Relaxed)) {
                            if let Some(ix) = self.get(n) {
                                got.lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push((n.clone(), ix));
                            }
                        }
                    });
                }
            });
            out.extend(got.into_inner().unwrap_or_else(|p| p.into_inner()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Re-measures the resident indexes and evicts least recently used ones not in use until
    /// they fit the budget.
    pub fn enforce(&self) {
        self.enforce_keeping(None);
    }

    fn enforce_keeping(&self, keep: Option<&str>) {
        if self.budget == 0 || self.loader.is_none() {
            return;
        }
        let mut victims = Vec::new();
        {
            let mut g = self.lock();
            for e in g.resident.values_mut() {
                if let Ok(ix) = e.ix.try_lock() {
                    e.bytes = ix.heap_bytes();
                }
            }
            let mut total: usize = g.resident.values().map(|e| e.bytes).sum();
            while total > self.budget {
                // Only the cache holds an index nobody is using (clones are made under this lock).
                let Some(v) = g
                    .resident
                    .iter()
                    .filter(|(n, e)| Some(n.as_str()) != keep && Arc::strong_count(&e.ix) == 1)
                    .min_by_key(|(_, e)| e.last)
                    .map(|(n, _)| n.clone())
                else {
                    break;
                };
                let e = g.resident.remove(&v).expect("present");
                total -= e.bytes;
                g.evictions += 1;
                victims.push((v, e));
            }
        }
        if victims.is_empty() {
            return;
        }
        for (name, e) in victims {
            eprintln!(
                "{}",
                serde_json::json!({"event": "index_evicted", "repo": name, "bytes": e.bytes,
                    "budget": self.budget})
            );
            drop(e);
        }
        trim_heap();
    }

    /// Cache state for readyz/metrics: budget, resident bytes, counts, loads and evictions,
    /// and per resident repo its estimated bytes.
    pub fn stats(&self) -> serde_json::Value {
        let g = self.lock();
        let mut repos: Vec<(&String, usize)> =
            g.resident.iter().map(|(n, e)| (n, e.bytes)).collect();
        repos.sort();
        serde_json::json!({
            "budget_bytes": self.budget,
            "resident_bytes": repos.iter().map(|r| r.1).sum::<usize>(),
            "known": g.known.len(),
            "resident": g.resident.len(),
            "loads": g.loads,
            "evictions": g.evictions,
            "repos": repos.iter().map(|(n, b)| serde_json::json!({"name": n, "bytes": b})).collect::<Vec<_>>(),
        })
    }
}

/// Returns freed heap to the kernel after an eviction (glibc keeps it otherwise).
fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: malloc_trim only walks glibc's own heaps; it takes no pointers from us.
        unsafe {
            malloc_trim(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Change, Mode};

    fn build(name: &str, files: usize) -> Index {
        let mut ix = Index::new(name);
        ix.apply_push(
            "main",
            (0..files)
                .map(|i| Change::Upsert {
                    path: format!("f{i}.rs"),
                    text: format!("fn {name}_item{i}() {{ marker }}\n"),
                })
                .collect(),
            None,
        );
        ix
    }

    fn counting(budget: usize) -> (Arc<AtomicUsize>, IndexCache) {
        let loads = Arc::new(AtomicUsize::new(0));
        let l = loads.clone();
        let c = IndexCache::with_loader(budget, move |n| {
            l.fetch_add(1, Ordering::SeqCst);
            (n != "broken").then(|| build(n, 200))
        });
        (loads, c)
    }

    #[test]
    fn loads_lazily_and_evicts_least_recently_used() {
        let one = build("x", 200).heap_bytes();
        let (loads, c) = counting(one * 5 / 2);
        for n in ["a", "b", "c"] {
            c.register(n);
        }
        assert_eq!(c.resident_len(), 0, "nothing loaded up front");
        assert!(c.get("nope").is_none(), "unknown repos are not loaded");
        let a = c.get("a").unwrap();
        assert_eq!(
            a.lock()
                .unwrap()
                .search("marker", None, Mode::Lexical, 5, None, None)
                .len(),
            5
        );
        drop(a);
        c.get("b").unwrap();
        c.get("a").unwrap(); // a is now more recent than b
        c.get("c").unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 3);
        assert!(c.is_resident("a") && c.is_resident("c"));
        assert!(!c.is_resident("b"), "least recently used went first");
        assert!(c.resident_bytes() <= c.budget());
        c.get("b").unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 4, "reloaded on next use");
        let st = c.stats();
        assert_eq!(st["evictions"], 2);
        assert_eq!(st["known"], 3);
    }

    #[test]
    fn indexes_in_use_are_not_evicted() {
        let one = build("x", 200).heap_bytes();
        let (_, c) = counting(one + one / 2);
        for n in ["a", "b", "c"] {
            c.register(n);
        }
        let held = c.get("a").unwrap();
        c.get("b").unwrap();
        c.get("c").unwrap();
        assert!(c.is_resident("a"), "held by a search");
        drop(held);
        c.enforce();
        assert!(!c.is_resident("a"));
        assert_eq!(c.resident_len(), 1);
    }

    #[test]
    fn select_loads_missing_repos_once_each_in_name_order() {
        let (loads, c) = counting(0);
        for n in ["zeta", "alpha", "mid", "broken"] {
            c.register(n);
        }
        let got: Vec<String> = c.select(None).into_iter().map(|x| x.0).collect();
        assert_eq!(got, ["alpha", "mid", "zeta"], "a failed load is left out");
        assert!(!c.is_resident("broken"));
        assert_eq!(c.select(Some("mid")).len(), 1);
        assert!(c.select(Some("other")).is_empty());
        assert_eq!(loads.load(Ordering::SeqCst), 4);
        // Concurrent first uses of one repo load it once.
        c.register("fresh");
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| assert!(c.get("fresh").is_some()));
            }
        });
        assert_eq!(loads.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn preload_stops_at_the_budget_and_create_makes_empty_indexes() {
        let one = build("x", 200).heap_bytes();
        let (loads, c) = counting(one * 5 / 2);
        assert!(c.preload("a"));
        assert!(c.preload("b"));
        assert!(
            !c.preload("c"),
            "another repo would not fit: left for first use"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 2, "c was not loaded");
        assert_eq!(c.known_len(), 3);
        assert!(c.get("c").is_some(), "loads on first use");
        let plain = IndexCache::default();
        let ix = plain.get_or_create("new");
        assert_eq!(ix.lock().unwrap().chunk_count(), 0);
        assert!(plain.is_resident("new"));
        plain.insert("built", build("built", 3));
        assert_eq!(plain.names(), ["built", "new"]);
        assert!(plain.remove("built") && !plain.is_resident("built"));
    }
}
