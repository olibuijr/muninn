// Live test (scratch database only, MUNINN_TEST_PG_URL): the ingest bookkeeping tables
// (ix_repos, ix_heads), the streaming chunk loader and purge.
use muninn_core::{Chunk, PgStore, RepoRow};

fn chunk(i: usize) -> Chunk {
    let text = format!("fn stream_probe_{i}() {{}}");
    Chunk {
        path: format!("f{}.rs", i % 7),
        symbol: Some(format!("stream_probe_{i}")),
        kind: "function_item".into(),
        start_line: 1,
        end_line: 1,
        content_hash: muninn_core::chunk::sha_hex(text.as_bytes()),
        text,
    }
}

#[test]
fn registry_heads_streaming_load_and_purge() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    let s = PgStore::connect(&url).unwrap();
    s.ensure_ingest_schema().unwrap();
    s.ensure_ingest_schema().expect("idempotent");
    // Unique per run: the registry row stays behind, and a build sandbox reuses process ids.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let repo = format!("ingest-live-{}-{nanos}", std::process::id());

    // Registry: a seed inserts once and never re-enables a disabled repo.
    assert!(s.seed_repo_row(&repo).unwrap());
    let mut row = s.repo_rows().into_iter().find(|r| r.name == repo).unwrap();
    assert_eq!(
        row,
        RepoRow {
            name: repo.clone(),
            mirror: None,
            worktree: None,
            enabled: true,
            scip: true
        }
    );
    row.enabled = false;
    row.mirror = Some("/srv/x.git".into());
    s.put_repo_row(&row).unwrap();
    assert!(!s.seed_repo_row(&repo).unwrap());
    assert_eq!(
        s.repo_rows().into_iter().find(|r| r.name == repo),
        Some(row)
    );

    // Indexed commits.
    assert_eq!(s.indexed_sha(&repo, "main"), None);
    s.set_indexed_sha(&repo, "main", "aaaa");
    s.set_indexed_sha(&repo, "main", "bbbb");
    assert_eq!(s.indexed_sha(&repo, "main").as_deref(), Some("bbbb"));
    assert!(
        s.indexed_heads()
            .contains(&(repo.clone(), "main".into(), "bbbb".into()))
    );

    // More chunks than one cursor batch stream through, texts included.
    let chunks: Vec<Chunk> = (0..2500).map(chunk).collect();
    let rows: Vec<(&Chunk, Option<&[f32]>)> = chunks.iter().map(|c| (c, None)).collect();
    s.put_chunks(&repo, &rows);
    let hashes: Vec<String> = chunks.iter().map(|c| c.content_hash.clone()).collect();
    s.put_file(&repo, "main", "f0.rs", "sha0", &hashes, &[]);
    s.put_file(&repo, "dev", "f1.rs", "sha1", &[], &[]);
    let mut seen = 0;
    let n = s.for_each_chunk(&repo, |c| {
        assert!(c.text.starts_with("fn stream_probe_"));
        seen += 1;
    });
    assert_eq!((n, seen), (2500, 2500));
    let (files, loaded) = s.load(&repo);
    assert_eq!(files.len(), 2);
    assert_eq!(loaded.len(), 2500);
    assert_eq!(s.branch_paths(&repo, "main"), ["f0.rs"]);
    let branches = s.indexed_branches();
    assert!(branches.contains(&(repo.clone(), "main".into())));
    assert!(branches.contains(&(repo.clone(), "dev".into())));

    s.purge_repo(&repo).unwrap();
    assert_eq!(s.for_each_chunk(&repo, |_| ()), 0);
    assert!(s.branch_paths(&repo, "main").is_empty());
    assert_eq!(s.indexed_sha(&repo, "main"), None);
    assert!(
        s.repo_rows().iter().any(|r| r.name == repo),
        "the registry row stays"
    );
    s.put_repo_row(&RepoRow {
        enabled: true,
        ..s.repo_rows().into_iter().find(|r| r.name == repo).unwrap()
    })
    .unwrap();
}
