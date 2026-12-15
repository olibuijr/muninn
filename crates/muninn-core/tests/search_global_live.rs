// Live test (scratch database only, MUNINN_TEST_PG_URL): the unscoped search path against
// Postgres. The global HNSW list carries distances and names the right repo first, texts of
// several repos come back in one query, the symbol prefilter finds the repo that defines a
// name, and `search_global` ranks a store-backed pair of repos as one list.
use muninn_core::index::search_global;
use muninn_core::ingest::ingest;
use muninn_core::pg::DIM;
use muninn_core::{Change, Embedder, Index, Mode, PgStore, query_text};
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

fn up(path: &str, text: &str) -> Change {
    Change::Upsert {
        path: path.into(),
        text: text.into(),
    }
}

#[test]
fn global_search_ranks_store_backed_repos_together() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    let store = Arc::new(PgStore::connect(&url).unwrap());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let (a, b) = (format!("global-a-{nanos}"), format!("global-b-{nanos}"));
    let mut repos = Vec::new();
    for (name, files) in [
        (
            &a,
            (0..30)
                .map(|i| {
                    up(
                        &format!("src/w{i}.rs"),
                        &format!("fn wombat_{i}() {{ burrow {i} }}\n"),
                    )
                })
                .collect::<Vec<_>>(),
        ),
        (
            &b,
            vec![
                up(
                    "src/pouch.rs",
                    "fn kangaroo_pouch() { /* kangaroo pouch joey */ }\n",
                ),
                up("src/other.rs", "fn unrelated() { /* nothing here */ }\n"),
            ],
        ),
    ] {
        let ix = Mutex::new(Index::with_store(name, store.clone()));
        ingest(&ix, "main", Some(&Bag), files, &|_: u64| {});
        let mut ix = ix.into_inner().unwrap();
        ix.finish();
        repos.push((name.clone(), Arc::new(Mutex::new(ix))));
    }
    let qv = Bag
        .embed(&[query_text("kangaroo pouch joey")])
        .pop()
        .unwrap();
    let rows = store.nearest(&qv);
    let first = rows
        .iter()
        .find(|(r, _, _)| *r == a || *r == b)
        .expect("our rows are in the global list");
    assert_eq!(first.0, b, "nearest chunk is b's");
    assert!(
        rows.windows(2).all(|w| w[0].2 <= w[1].2 + 1e-6),
        "nearest first, with distances"
    );
    let texts = store.texts_multi(&[(first.0.clone(), first.1.clone())]);
    assert!(texts[&(first.0.clone(), first.1.clone())].contains("kangaroo"));
    let by_sym = store.symbol_repos(&[a.clone(), b.clone()], &["kangaroo_pouch".to_string()], 5);
    assert_eq!(by_sym, std::slice::from_ref(&b));
    assert!(
        store
            .symbol_repos(std::slice::from_ref(&a), &["nope".into()], 5)
            .is_empty()
    );
    for mode in [Mode::Hybrid, Mode::Semantic, Mode::Lexical] {
        let g = search_global(&repos, "kangaroo pouch", None, mode, 5, Some(&qv), &rows);
        assert!(g.busy.is_empty());
        assert_eq!(g.hits[0].repo, b, "{mode:?}: {:?}", g.hits);
        assert!(g.hits[0].snippet.contains("kangaroo"), "text fetched once");
    }
    let g = search_global(&repos, "burrow wombat_7", None, Mode::Lexical, 3, None, &[]);
    assert_eq!(
        (g.hits[0].repo.as_str(), g.hits[0].path.as_str()),
        (a.as_str(), "src/w7.rs")
    );
    for name in [&a, &b] {
        store.purge_repo(name).unwrap();
    }
}
