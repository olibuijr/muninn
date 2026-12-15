//! End-to-end fixes: /file reads the default branch and the live overlay with JSON errors, the
//! bearer scheme is case-insensitive, and hits report the lines of their own file version
//! (in memory, and after a reload from Postgres when MUNINN_TEST_PG_URL is set).
use muninn_indexd::queue::{Job, JobKind};
use muninn_indexd::{App, require_token, router};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

const FUNC: &str = "fn moved_target() {\n    1;\n}\n";

/// A repo on branch `tenants` (no main) with src/a.rs = FUNC and src/b.rs; returns (root, dir,
/// first sha, second sha) where the second commit inserts five lines above the function.
fn repo(tag: &str, name: &str) -> (PathBuf, PathBuf, String, String) {
    let root = std::env::temp_dir().join(format!(
        "muninn-e2e-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    git(&dir, &["init", "-q", "-b", "tenants"]);
    std::fs::write(dir.join("src/a.rs"), FUNC).unwrap();
    std::fs::write(dir.join("src/b.rs"), "fn other_thing() {}\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "one"]);
    let one = git(&dir, &["rev-parse", "HEAD"]);
    std::fs::write(
        dir.join("src/a.rs"),
        format!("// one\n// two\n\nconst X: u8 = 1;\n\n{FUNC}"),
    )
    .unwrap();
    git(&dir, &["commit", "-qam", "two"]);
    let two = git(&dir, &["rev-parse", "HEAD"]);
    (root, dir, one, two)
}

fn index(app: &Arc<App>, name: &str, sha: &str) {
    let mut job = Job::new(JobKind::Initial, name, "tenants", sha);
    job.full = true;
    app.index_job(&job).unwrap();
}

async fn serve(app: Arc<App>, token: Option<&str>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let r = match token {
        Some(t) => require_token(router(app), t.into()),
        None => router(app),
    };
    tokio::spawn(axum::serve(l, r).into_future());
    format!("http://{addr}")
}

/// (status, x-muninn-branch, x-muninn-note, body).
fn get(url: &str, auth: Option<&str>) -> (u16, Option<String>, Option<String>, String) {
    let mut r = ureq::get(url);
    if let Some(a) = auth {
        r = r.header("Authorization", a);
    }
    let mut resp = r
        .config()
        .http_status_as_error(false)
        .build()
        .call()
        .unwrap();
    let h = |k: &str| {
        resp.headers()
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    let (b, n) = (h("x-muninn-branch"), h("x-muninn-note"));
    (
        resp.status().as_u16(),
        b,
        n,
        resp.body_mut().read_to_string().unwrap(),
    )
}

fn post_json(url: &str, body: Value) -> Value {
    let mut r = ureq::post(url)
        .header("content-type", "application/json")
        .send(body.to_string())
        .unwrap();
    serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap()
}

fn first_hit(base: &str, repo: &str, extra: &str) -> (u64, u64, String) {
    let (st, _, _, b) = get(
        &format!("{base}/search?q=moved_target&repo={repo}&mode=lexical&k=1{extra}"),
        None,
    );
    assert_eq!(st, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let h = &v["hits"][0];
    (
        h["start_line"].as_u64().unwrap(),
        h["end_line"].as_u64().unwrap(),
        h["branch"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn file_reads_the_default_branch_and_the_live_overlay() {
    let (root, _dir, _, two) = repo("file", "tn");
    let app = App::new(root.clone(), None);
    let a2 = app.clone();
    tokio::task::spawn_blocking(move || index(&a2, "tn", &two))
        .await
        .unwrap();
    let base = serve(app, None).await;
    let b = base.clone();
    tokio::task::spawn_blocking(move || {
        // No branch: the mirror's HEAD branch (tenants; the repo has no main).
        let (st, br, _, body) = get(&format!("{b}/file?repo=tn&path=src/b.rs"), None);
        assert_eq!((st, br.as_deref()), (200, Some("tenants")), "{body}");
        assert_eq!(body, "fn other_thing() {}\n");
        // A wrong branch or path: 404 with a JSON error (and the branches).
        let (st, _, _, body) = get(&format!("{b}/file?repo=tn&path=src/b.rs&branch=main"), None);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(st, 404);
        assert_eq!(v["branches"], serde_json::json!(["tenants"]), "{v}");
        assert_eq!(v["default_branch"], "tenants");
        let (st, _, _, body) = get(&format!("{b}/file?repo=tn&path=nope.rs"), None);
        assert_eq!(st, 404);
        assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string());
        let (st, _, _, body) = get(&format!("{b}/file?repo=nope&path=a.rs"), None);
        assert!(st == 404 && body.contains("not hosted"), "{body}");
        // The live overlay: an edited file, a deleted one, and one it does not touch.
        let r = post_json(
            &format!("{b}/live"),
            serde_json::json!({"repo": "tn", "files": {"src/a.rs": "fn live_only() {}\n", "src/b.rs": null}}),
        );
        assert_eq!((r["upserted"].as_u64(), r["deleted"].as_u64()), (Some(1), Some(1)), "{r}");
        let (st, br, _, body) = get(&format!("{b}/file?repo=tn&path=src/a.rs&branch=live"), None);
        assert_eq!((st, br.as_deref(), body.as_str()), (200, Some("live"), "fn live_only() {}\n"));
        let (st, _, _, body) = get(&format!("{b}/file?repo=tn&path=src/b.rs&branch=live"), None);
        assert!(st == 404 && body.contains("deleted in the working tree"), "{body}");
        // Reverting the edit drops the live text: the default branch is served, with a note.
        post_json(
            &format!("{b}/live"),
            serde_json::json!({"repo": "tn", "files": {}, "full": true}),
        );
        let (st, br, note, _) = get(&format!("{b}/file?repo=tn&path=src/a.rs&branch=live"), None);
        assert_eq!((st, br.as_deref()), (200, Some("tenants")));
        assert!(note.is_some_and(|n| n.contains("not changed")));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn hits_report_the_lines_of_their_file_version() {
    let (root, _dir, one, two) = repo("lines", "ln");
    let app = App::new(root, None);
    let a2 = app.clone();
    tokio::task::spawn_blocking(move || {
        index(&a2, "ln", &one);
        index(&a2, "ln", &two);
    })
    .await
    .unwrap();
    let base = serve(app, None).await;
    let hit = tokio::task::spawn_blocking(move || first_hit(&base, "ln", ""))
        .await
        .unwrap();
    // The function did not change, so its chunk (and hash) is reused; its lines moved by 5.
    assert_eq!(hit, (6, 8, "tenants".into()));
}

#[tokio::test]
async fn the_bearer_scheme_is_case_insensitive() {
    let root = std::env::temp_dir().join(format!("muninn-e2e-auth-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let base = serve(App::new(root, None), Some("t0ken")).await;
    let codes = tokio::task::spawn_blocking(move || {
        [
            "Bearer t0ken",
            "bearer t0ken",
            "BEARER  t0ken",
            "Basic t0ken",
            "Bearer nope",
        ]
        .map(|a| get(&format!("{base}/repos"), Some(a)).0)
    })
    .await
    .unwrap();
    assert_eq!(codes, [200, 200, 200, 401, 401]);
}

/// Postgres: spans survive a reload, chunk definitions and the graph use them, misspelled
/// names get suggestions, and live texts survive a restart.
#[test]
fn spans_suggestions_and_live_texts_persist() {
    let Ok(url) = std::env::var("MUNINN_TEST_PG_URL") else {
        return;
    };
    let name = format!(
        "e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let (root, _dir, one, two) = repo("pg", &name);
    let store = Arc::new(muninn_core::PgStore::connect(&url).unwrap());
    store.ensure_ingest_schema().unwrap();
    let app = App::with_backends(root.clone(), None, Some(store.clone()), None, None);
    app.init_registry();
    index(&app, &name, &one);
    index(&app, &name, &two);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let base = rt.block_on(serve(app.clone(), None));
    let r = post_json(
        &format!("{base}/live"),
        serde_json::json!({"repo": name, "files": {"src/b.rs": "fn other_thing() {}\nfn added_live() {}\n"}}),
    );
    assert_eq!(r["upserted"], 1, "{r}");
    assert!(
        store
            .branches_without_spans()
            .iter()
            .all(|(r, _)| r != &name)
    );

    // A fresh process: everything comes from Postgres.
    let app2 = App::with_backends(root.clone(), None, Some(store.clone()), None, None);
    app2.init_registry();
    app2.load_repos();
    let base2 = rt.block_on(serve(app2, None));
    assert_eq!(
        first_hit(&base2, &name, "&branch=tenants"),
        (6, 8, "tenants".into())
    );
    let (st, _, _, body) = get(
        &format!("{base2}/symbols/chunk?name=moved_target&repo={name}"),
        None,
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        (
            &v["definitions"][0]["start_line"],
            &v["definitions"][0]["end_line"]
        ),
        (&serde_json::json!(6), &serde_json::json!(8)),
        "{v}"
    );
    let (_, _, _, body) = get(
        &format!("{base2}/symbols/chunk?name=moved_targt&repo={name}"),
        None,
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["suggestions"][0], "moved_target", "{v}");
    let (st, br, _, body) = get(
        &format!("{base2}/file?repo={name}&path=src/b.rs&branch=live"),
        None,
    );
    assert_eq!((st, br.as_deref()), (200, Some("live")));
    assert!(body.contains("added_live"));
    let (st, _, _, body) = get(&format!("{base2}/graph?repo={name}&name=a.rs"), None);
    let g: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(st, 200);
    let paths: Vec<&str> = g["n"]["path"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .collect();
    assert!(
        !paths.is_empty() && paths.iter().all(|p| *p == "src/a.rs"),
        "{paths:?}"
    );

    store.purge_repo(&name).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
