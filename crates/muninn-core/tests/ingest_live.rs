// Live test (scratch database only, MUNINN_TEST_PG_URL): the pipelined ingest writes its batches
// through `PgStore::put_batch`, a fresh load (`load_stream`) rebuilds the same index, vectors land
// in Postgres, and the repo cache evicts a store-backed repo and reloads it on next use.
use muninn_core::index::search_shared;
use muninn_core::ingest::ingest;
use muninn_core::pg::DIM;
use muninn_core::{Change, Embedder, Index, IndexCache, Mode, PgStore, query_text};
use std::sync::{Arc, Mutex};

struct Bag;
impl Embedder for Bag {
    fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
        texts
            .iter()
            .map(|t| {
                let mut v = vec![0.0f32; DIM];
                for w in t
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| w.len() > 3)
                {
                    let h = w.bytes().fold(7u64, |h, b| h.wrapping_mul(31) ^ b as u64);
                    v[(h % DIM as u64) as usize] += 1.0;
                }
                v
            })
            .collect()
    }
}

fn files(n: usize) -> Vec<Change> {
    (0..n)
        .map(|i| Change::Upsert {
            path: format!("src/f{i}.rs"),
            text: format!(
                "fn live_{i}() {{ wombat{} burrow }}\n\nfn other_{i}() -> u32 {{ {i} }}\n",
                i % 7
            ),
        })
        .collect()
}

fn hits(ix: &Index, q: &str) -> Vec<(String, usize)> {
    ix.search(q, None, Mode::Lexical, 20, None, None)
        .into_iter()
        .map(|h| (h.path, h.start_line))
        .collect()
}

fn cleanup(store: &Arc<PgStore>, repo: &str, n: usize) {
    let mut ix = Index::with_store(repo, store.clone());
    let dels = (0..n)
        .map(|i| Change::Delete {
            path: format!("src/f{i}.rs"),
        })
        .collect();
    ix.apply_push("main", dels, None);
}

#[test]
fn pipelined_ingest_round_trips_through_the_store() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    let store = Arc::new(PgStore::connect(&url).unwrap());
    let repo = format!("ingest-live-{}", std::process::id());
    let ix = Mutex::new(Index::with_store(&repo, store.clone()));
    let st = ingest(&ix, "main", Some(&Bag), files(300), &|_: u64| {});
    assert_eq!(st.indexed, 300);
    let mut ix = ix.into_inner().unwrap();
    ix.finish();
    assert_eq!(ix.chunk_count(), 600);
    assert_eq!(ix.resident_text_bytes(), 0, "text stays in Postgres");
    assert!(
        store.missing_emb_repo(&repo, "", 10).is_empty(),
        "every chunk got its vector"
    );
    // A restart rebuilds the same index from the store.
    let again = Index::with_store(&repo, store.clone());
    assert_eq!(again.chunk_count(), 600);
    for q in ["wombat3", "burrow live_17", "other_299"] {
        assert_eq!(hits(&again, q), hits(&ix, q), "{q}");
    }
    let h = again.search("other_42", None, Mode::Lexical, 1, None, None);
    assert!(h[0].snippet.contains("fn other_42"), "{h:?}");
    // Dense search reads the vectors the batches wrote.
    let qv = Bag.embed(&[query_text("wombat5 burrow")]).pop().unwrap();
    let shared = Mutex::new(again);
    let r = search_shared(&shared, "x", None, Mode::Semantic, 5, Some(&qv)).unwrap();
    assert!(!r.hits.is_empty());
    // A re-push of the same files changes nothing.
    let st = ingest(&shared, "main", Some(&Bag), files(300), &|_: u64| {});
    assert_eq!((st.indexed, st.skipped), (0, 300));
    cleanup(&store, &repo, 300);
}

#[test]
fn cache_evicts_store_backed_repos_and_reloads_them() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    let store = Arc::new(PgStore::connect(&url).unwrap());
    let pid = std::process::id();
    let (a, b) = (format!("cache-a-{pid}"), format!("cache-b-{pid}"));
    for r in [&a, &b] {
        let mut ix = Index::with_store(r, store.clone());
        ix.apply_push("main", files(20), None);
    }
    // A budget of one byte keeps only the repo in use.
    let c = IndexCache::new(Some(store.clone()), 1);
    c.register(&a);
    c.register(&b);
    let before = hits(&c.get(&a).unwrap().lock().unwrap(), "wombat1");
    assert!(!before.is_empty());
    c.get(&b).unwrap();
    assert!(!c.is_resident(&a) && c.is_resident(&b), "a evicted");
    let after = hits(&c.get(&a).unwrap().lock().unwrap(), "wombat1");
    assert_eq!(before, after, "reloaded from Postgres");
    assert_eq!(c.stats()["evictions"], 2);
    for r in [&a, &b] {
        cleanup(&store, r, 20);
    }
}
