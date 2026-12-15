//! Ingest of one push into a shared index, pipelined across three threads so chunking (CPU),
//! embedding (GPU) and writing (Postgres) overlap, and the index lock is only held for the
//! in-memory steps:
//!
//! 1. the caller's thread reads the changes, chunks windows of files on a small thread pool
//!    (`MUNINN_CHUNK_THREADS`, default up to 4) and keeps the chunks the index does not have;
//! 2. an embed thread embeds `BATCH_TEXTS` chunk texts per call (the embedder sends them as
//!    `EMBED_BATCH`-text requests, two in flight);
//! 3. a writer thread writes each batch's chunks and file rows to Postgres in one transaction
//!    (`PgStore::put_batch`), then commits each file in memory under the lock.
//!
//! Bulk mode (`MUNINN_BULK_FILES` = N > 0; off by default): a push of at least N files
//! (known up front, as from a `Vec`) stores its chunks without vectors, so the whole push is
//! searchable lexically as soon as it is written, then fills the vectors for the repo in large
//! batched updates before returning; a new repo's partial HNSW index is then built once over
//! the filled rows by the store gc that follows the push.

use crate::chunk::{Chunk, chunk_file, sha_hex};
use crate::gate::{current_lane, with_lane};
use crate::http::EMBED_BATCH;
use crate::index::{Change, Embedder, Index, Prepared, PushStats};
use crate::pg::{FileRow, PgStore};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;

/// Chunk texts per embed call (and per Postgres write).
pub const BATCH_TEXTS: usize = EMBED_BATCH * 4;
/// Files read before their window is chunked (in parallel) and checked against the index.
const WINDOW_FILES: usize = 32;
const WINDOW_BYTES: usize = 4 << 20;

/// Threads that chunk a window of files: `MUNINN_CHUNK_THREADS`, else up to 4.
pub fn chunk_threads() -> usize {
    std::env::var("MUNINN_CHUNK_THREADS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(4))
                .unwrap_or(2)
        })
        .max(1)
}

/// Files a push needs for bulk mode: `MUNINN_BULK_FILES` (0 or unset = off).
pub fn bulk_min_files() -> usize {
    std::env::var("MUNINN_BULK_FILES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Applies `changes` to `branch` of the index (and its store), calling `progress(n)` as
/// files are done (deleted, found unchanged or committed). Paths are distinct within one call,
/// as in a push. The caller runs `finish_memory` and the store gc afterwards.
pub fn ingest<I>(
    ix: &Mutex<Index>,
    branch: &str,
    emb: Option<&dyn Embedder>,
    changes: I,
    progress: &(dyn Fn(u64) + Sync),
) -> PushStats
where
    I: IntoIterator<Item = Change>,
{
    let changes = changes.into_iter();
    let (store, repo) = {
        let g = ix.lock().unwrap();
        (g.store(), g.repo().to_string())
    };
    let min = bulk_min_files();
    let bulk = min > 0 && changes.size_hint().0 >= min && store.is_some() && emb.is_some();
    let lane = current_lane();
    let inflight: Mutex<HashSet<String>> = Mutex::default();
    let stats: Mutex<PushStats> = Mutex::default();
    let (inflight_r, stats_r, store_r, repo_r) = (&inflight, &stats, store.as_deref(), &repo);
    std::thread::scope(|s| {
        type Batch = Vec<Prepared>;
        let (to_embed, embed_rx) = sync_channel::<Batch>(1);
        let (to_write, write_rx) = sync_channel::<(Batch, Option<Vec<Vec<f32>>>)>(1);
        let stage_emb = if bulk { None } else { emb };
        s.spawn(move || {
            with_lane(lane, || {
                for batch in embed_rx {
                    let vecs = stage_emb.map(|e| {
                        let texts: Vec<String> = batch.iter().flat_map(Prepared::texts).collect();
                        if texts.is_empty() {
                            Vec::new()
                        } else {
                            e.embed(&texts)
                        }
                    });
                    if to_write.send((batch, vecs)).is_err() {
                        break;
                    }
                }
            })
        });
        s.spawn(move || {
            for (batch, vecs) in write_rx {
                write_batch(
                    ix, store_r, repo_r, batch, vecs, inflight_r, progress, stats_r,
                );
            }
        });
        let mut window: Vec<(String, String)> = Vec::new();
        let mut window_bytes = 0;
        let mut pending: Batch = Vec::new();
        let mut pending_texts = 0;
        let mut flush = |window: &mut Vec<(String, String)>, last: bool| {
            for p in prepare_window(
                ix,
                branch,
                std::mem::take(window),
                inflight_r,
                progress,
                stats_r,
            ) {
                pending_texts += p.fresh.len();
                pending.push(p);
            }
            if pending_texts >= BATCH_TEXTS || (last && !pending.is_empty()) {
                pending_texts = 0;
                // The receiver only goes away if a pipeline thread panicked; the scope re-raises that.
                let _ = to_embed.send(std::mem::take(&mut pending));
            }
        };
        for ch in changes {
            match ch {
                Change::Delete { path } => {
                    if ix.lock().unwrap().delete(branch, &path) {
                        stats_r.lock().unwrap().tombstoned += 1;
                    }
                    progress(1);
                }
                Change::Upsert { path, text } => {
                    window_bytes += text.len();
                    window.push((path, text));
                    if window.len() >= WINDOW_FILES || window_bytes >= WINDOW_BYTES {
                        window_bytes = 0;
                        flush(&mut window, false);
                    }
                }
            }
        }
        flush(&mut window, true);
    });
    if bulk && let (Some(s), Some(e)) = (store.as_deref(), emb) {
        fill_embeddings(s, &repo, e);
    }
    stats.into_inner().unwrap()
}

/// Hashes, filters out unchanged files, chunks the rest in parallel and keeps their fresh
/// chunks (not in the index, not already on their way through the pipeline).
fn prepare_window(
    ix: &Mutex<Index>,
    branch: &str,
    window: Vec<(String, String)>,
    inflight: &Mutex<HashSet<String>>,
    progress: &(dyn Fn(u64) + Sync),
    stats: &Mutex<PushStats>,
) -> Vec<Prepared> {
    if window.is_empty() {
        return Vec::new();
    }
    let hashed: Vec<(String, String, String)> = window
        .into_iter()
        .map(|(p, t)| {
            let sha = sha_hex(t.as_bytes());
            (p, t, sha)
        })
        .collect();
    let total = hashed.len();
    let todo: Vec<(String, String, String)> = {
        let g = ix.lock().unwrap();
        hashed
            .into_iter()
            .filter(|(p, _, sha)| !g.unchanged(branch, p, sha))
            .collect()
    };
    let unchanged = total - todo.len();
    if unchanged > 0 {
        stats.lock().unwrap().skipped += unchanged;
        progress(unchanged as u64);
    }
    let chunked = chunk_parallel(todo);
    let g = ix.lock().unwrap();
    let mut fl = inflight.lock().unwrap();
    chunked
        .into_iter()
        .map(|(path, sha, chunks)| {
            let p = g.prepare_chunks(branch, &path, sha, chunks, &fl);
            fl.extend(p.fresh.iter().map(|c| c.content_hash.clone()));
            p
        })
        .collect()
}

/// `chunk_file` over (path, text, sha) on up to `chunk_threads()` threads, in input order;
/// the texts are dropped once chunked.
fn chunk_parallel(files: Vec<(String, String, String)>) -> Vec<(String, String, Vec<Chunk>)> {
    let n = chunk_threads().min(files.len());
    if n <= 1 {
        return files
            .into_iter()
            .map(|(p, t, s)| {
                let c = chunk_file(&p, &t);
                (p, s, c)
            })
            .collect();
    }
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Vec<Chunk>>> = files.iter().map(|_| Mutex::default()).collect();
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((p, t, _)) = files.get(i) else { break };
                    *slots[i].lock().unwrap() = chunk_file(p, t);
                }
            });
        }
    });
    files
        .into_iter()
        .zip(slots)
        .map(|((p, _, s), c)| (p, s, c.into_inner().unwrap()))
        .collect()
}

/// Writes one batch to the store (one transaction, outside the index lock), then commits each
/// file in memory and releases its chunks from the in-flight set.
#[allow(clippy::too_many_arguments)]
fn write_batch(
    ix: &Mutex<Index>,
    store: Option<&PgStore>,
    repo: &str,
    batch: Vec<Prepared>,
    vecs: Option<Vec<Vec<f32>>>,
    inflight: &Mutex<HashSet<String>>,
    progress: &(dyn Fn(u64) + Sync),
    stats: &Mutex<PushStats>,
) {
    let mut it = vecs.map(Vec::into_iter);
    let per_file: Vec<Option<Vec<Vec<f32>>>> = batch
        .iter()
        .map(|p| {
            it.as_mut()
                .map(|it| it.by_ref().take(p.fresh.len()).collect())
        })
        .collect();
    if let Some(s) = store {
        let chunks: Vec<(&Chunk, Option<&[f32]>)> = batch
            .iter()
            .zip(&per_file)
            .flat_map(|(p, v)| {
                p.fresh
                    .iter()
                    .enumerate()
                    .map(move |(i, c)| (c, v.as_ref().and_then(|v| v.get(i)).map(Vec::as_slice)))
            })
            .collect();
        let files: Vec<FileRow<'_>> = batch
            .iter()
            .map(|p| FileRow {
                branch: &p.branch,
                path: &p.path,
                sha: &p.sha,
                hashes: &p.hashes,
                spans: Some(&p.spans),
            })
            .collect();
        s.put_batch(repo, &chunks, &files);
    }
    let mut done = Vec::new();
    for (p, v) in batch.into_iter().zip(per_file) {
        done.extend(p.fresh.iter().map(|c| c.content_hash.clone()));
        ix.lock().unwrap().commit_memory(p, v);
        stats.lock().unwrap().indexed += 1;
        progress(1);
    }
    let mut fl = inflight.lock().unwrap();
    for h in done {
        fl.remove(&h);
    }
}

/// Bulk mode's second phase: embeds `repo`'s chunks that have no current vector, a page of
/// `BATCH_TEXTS` at a time, while a helper thread writes the previous page (one `UPDATE`
/// each). Stops early when the embedder returns nothing usable; `embed_missing` retries those.
fn fill_embeddings(store: &PgStore, repo: &str, emb: &dyn Embedder) {
    std::thread::scope(|s| {
        let (tx, rx) = sync_channel::<Vec<(String, Vec<f32>)>>(1);
        s.spawn(move || {
            for rows in rx {
                let refs: Vec<(&str, &[f32])> = rows
                    .iter()
                    .map(|(h, v)| (h.as_str(), v.as_slice()))
                    .collect();
                store.set_embs(repo, &refs);
            }
        });
        let mut after = String::new();
        loop {
            let rows = store.missing_emb_repo(repo, &after, BATCH_TEXTS as i64);
            let Some(last) = rows.last() else { break };
            after = last.0.clone();
            let texts: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
            let ok: Vec<(String, Vec<f32>)> = rows
                .into_iter()
                .zip(emb.embed(&texts))
                .filter(|(_, v)| v.len() == crate::pg::DIM)
                .map(|((h, _), v)| (h, v))
                .collect();
            if ok.is_empty() || tx.send(ok).is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Lane;
    use crate::index::Mode;

    /// Records each embed() call's size and lane; vectors are one-hot by position.
    #[derive(Default)]
    struct Rec(Mutex<Vec<(usize, Lane)>>);
    impl Embedder for Rec {
        fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
            self.0.lock().unwrap().push((texts.len(), current_lane()));
            (0..texts.len())
                .map(|i| {
                    let mut v = vec![0.0; 8];
                    v[i % 8] = 1.0;
                    v
                })
                .collect()
        }
    }

    fn files(n: usize, tag: &str) -> Vec<Change> {
        (0..n)
            .map(|i| Change::Upsert {
                path: format!("src/f{i}.rs"),
                text: format!(
                    "fn one_{i}() -> u32 {{ {i} }}\n\nfn two_{i}() {{ {tag} }}\n\nfn three_{i}() {{}}\n"
                ),
            })
            .collect()
    }

    #[test]
    fn pipeline_matches_apply_push_and_batches_embeddings() {
        let changes = files(150, "alpha");
        let mut want = Index::new("r");
        want.apply_push("main", changes.clone(), None);
        let ix = Mutex::new(Index::new("r"));
        let rec = Rec::default();
        let done = AtomicUsize::new(0);
        let progress = |n: u64| {
            done.fetch_add(n as usize, Ordering::Relaxed);
        };
        let st = with_lane(Lane::Ingest, || {
            ingest(&ix, "main", Some(&rec), changes.clone(), &progress)
        });
        assert_eq!(st.indexed, 150);
        assert_eq!(done.load(Ordering::Relaxed), 150);
        let calls = rec.0.lock().unwrap().clone();
        let ix = ix.into_inner().unwrap();
        assert_eq!(ix.chunk_count(), want.chunk_count());
        assert_eq!(calls.iter().map(|c| c.0).sum::<usize>(), ix.chunk_count());
        let (last, full) = calls.split_last().unwrap();
        assert!(full.iter().all(|c| c.0 >= BATCH_TEXTS), "{calls:?}");
        assert!(last.0 >= 1);
        assert!(
            calls.iter().all(|c| c.1 == Lane::Ingest),
            "embed thread keeps the lane"
        );
        for q in ["one_7", "alpha", "three_149 two_3"] {
            let a: Vec<_> = ix
                .search(q, None, Mode::Lexical, 10, None, None)
                .into_iter()
                .map(|h| (h.path, h.start_line, h.score))
                .collect();
            let b: Vec<_> = want
                .search(q, None, Mode::Lexical, 10, None, None)
                .into_iter()
                .map(|h| (h.path, h.start_line, h.score))
                .collect();
            assert_eq!(a, b, "{q}");
        }
        // Hybrid works off the vectors stored in memory.
        assert!(
            !ix.search("alpha", None, Mode::Hybrid, 3, Some(&rec), None)
                .is_empty()
        );

        // Unchanged files are skipped without embedding; changes and deletes go through.
        let ix = Mutex::new(ix);
        rec.0.lock().unwrap().clear();
        done.store(0, Ordering::Relaxed);
        let mut next = files(150, "alpha");
        next[0] = Change::Upsert {
            path: "src/f0.rs".into(),
            text: "fn changed() {}\n".into(),
        };
        next[1] = Change::Delete {
            path: "src/f1.rs".into(),
        };
        let st = ingest(&ix, "main", Some(&rec), next, &progress);
        assert_eq!(
            st,
            PushStats {
                indexed: 1,
                skipped: 148,
                tombstoned: 1
            }
        );
        assert_eq!(done.load(Ordering::Relaxed), 150);
        assert_eq!(rec.0.lock().unwrap().iter().map(|c| c.0).sum::<usize>(), 1);
        let mut ix = ix.into_inner().unwrap();
        ix.finish_memory();
        assert!(ix.base_has("src/f0.rs", None) && !ix.base_has("src/f1.rs", None));
        assert_eq!(
            ix.search("changed", None, Mode::Lexical, 5, None, None)
                .len(),
            1
        );
    }

    #[test]
    fn ingest_without_embedder_and_streaming_input() {
        let ix = Mutex::new(Index::new("r"));
        // A lazy iterator (no size known up front) is consumed window by window.
        let st = {
            let mut v = files(70, "beta").into_iter();
            ingest(
                &ix,
                "dev",
                None,
                std::iter::from_fn(move || v.next()),
                &|_: u64| {},
            )
        };
        assert_eq!(st.indexed, 70);
        let ix = ix.into_inner().unwrap();
        assert_eq!(ix.chunk_count(), 70 * 3);
        assert!((0..70).all(|i| ix.base_has(&format!("src/f{i}.rs"), None)));
        assert_eq!(
            ix.search("beta", Some("dev"), Mode::Lexical, 10, None, None)
                .len(),
            10
        );
    }

    #[test]
    fn parallel_chunking_keeps_input_order() {
        let input: Vec<(String, String, String)> = (0..40)
            .map(|i| {
                (
                    format!("f{i}.rs"),
                    format!("fn f{i}() {{}}\n"),
                    format!("sha{i}"),
                )
            })
            .collect();
        let out = chunk_parallel(input);
        for (i, (p, s, c)) in out.iter().enumerate() {
            assert_eq!(p, &format!("f{i}.rs"));
            assert_eq!(s, &format!("sha{i}"));
            assert_eq!(c[0].symbol.as_deref(), Some(format!("f{i}").as_str()));
        }
    }
}
