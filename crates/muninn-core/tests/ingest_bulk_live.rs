// Live test (scratch database only, MUNINN_TEST_PG_URL): bulk mode stores a large push without
// vectors, then fills them in batches before `ingest` returns. Its own test binary, because it
// sets MUNINN_BULK_FILES for the process.
use muninn_core::ingest::ingest;
use muninn_core::pg::DIM;
use muninn_core::{Change, Embedder, Index, Mode, PgStore};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Count(AtomicUsize);
impl Embedder for Count {
    fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
        self.0.fetch_add(texts.len(), Ordering::SeqCst);
        texts.iter().map(|_| vec![0.5f32; DIM]).collect()
    }
}

#[test]
fn bulk_push_fills_vectors_after_storing_chunks() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    // SAFETY: this test binary has one test and no other threads reading the environment yet.
    unsafe { std::env::set_var("MUNINN_BULK_FILES", "50") };
    let store = Arc::new(PgStore::connect(&url).unwrap());
    let repo = format!("bulk-live-{}", std::process::id());
    let ix = Mutex::new(Index::with_store(&repo, store.clone()));
    let files: Vec<Change> = (0..80)
        .map(|i| Change::Upsert {
            path: format!("f{i}.rs"),
            text: format!("fn bulk_{i}() {{ quokka }}\n"),
        })
        .collect();
    let emb = Count::default();
    let st = ingest(&ix, "main", Some(&emb), files, &|_: u64| {});
    assert_eq!(st.indexed, 80);
    assert_eq!(
        emb.0.load(Ordering::SeqCst),
        80,
        "each chunk embedded once, in the fill"
    );
    assert!(
        store.missing_emb_repo(&repo, "", 10).is_empty(),
        "all filled"
    );
    let mut ix = ix.into_inner().unwrap();
    ix.finish();
    assert_eq!(
        ix.search("quokka", None, Mode::Lexical, 100, None, None)
            .len(),
        50
    );
    let dels = (0..80)
        .map(|i| Change::Delete {
            path: format!("f{i}.rs"),
        })
        .collect();
    ix.apply_push("main", dels, None);
}
