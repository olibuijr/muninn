//! The ingest queue end to end, without Postgres: a webhook push answers 202 and is indexed by
//! the worker, a lost push is found by reconcile, and the /repos API registers, lists and
//! disables repos.

use muninn_indexd::{App, require_token, router};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TOKEN: &str = "t0ken";
const SECRET: &str = "s3cret";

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

/// repos_dir/<name> as a fresh repo on main with one committed file; returns (repos_dir, repo, sha).
fn repo(tag: &str, name: &str, file: &str, text: &str) -> (PathBuf, PathBuf, String) {
    let root = std::env::temp_dir().join(format!(
        "muninn-queue-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    let sha = commit(&dir, file, text);
    (root, dir, sha)
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

async fn serve(app: Arc<App>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(axum::serve(l, require_token(router(app), TOKEN.into())).into_future());
    format!("http://{addr}")
}

/// (status, body) of a request; `body` None means GET (or DELETE when `method` says so).
async fn call(
    method: &'static str,
    url: String,
    body: Option<String>,
    headers: Vec<(&'static str, String)>,
) -> (u16, String) {
    tokio::task::spawn_blocking(move || {
        let mut resp = match (method, body) {
            ("POST", Some(b)) => {
                let mut r = ureq::post(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.config()
                    .http_status_as_error(false)
                    .build()
                    .send(b.as_str())
                    .unwrap()
            }
            ("DELETE", _) => {
                let mut r = ureq::delete(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.config()
                    .http_status_as_error(false)
                    .build()
                    .call()
                    .unwrap()
            }
            _ => {
                let mut r = ureq::get(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.config()
                    .http_status_as_error(false)
                    .build()
                    .call()
                    .unwrap()
            }
        };
        let status = resp.status().as_u16();
        (status, resp.body_mut().read_to_string().unwrap_or_default())
    })
    .await
    .unwrap()
}

fn bearer() -> Vec<(&'static str, String)> {
    vec![("Authorization", format!("Bearer {TOKEN}"))]
}

async fn get_json(base: &str, path: &str) -> Value {
    let (s, b) = call("GET", format!("{base}{path}"), None, bearer()).await;
    assert_eq!(s, 200, "{path}: {b}");
    serde_json::from_str(&b).unwrap()
}

async fn push(base: &str, repo: &str, before: &str, after: &str) -> (u16, Value) {
    use hmac::{Hmac, KeyInit, Mac};
    let body = format!(
        r#"{{"ref":"refs/heads/main","before":"{before}","after":"{after}","repository":{{"name":"{repo}"}}}}"#
    );
    let mut m = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    m.update(body.as_bytes());
    let sig = hex::encode(m.finalize().into_bytes());
    let (s, b) = call(
        "POST",
        format!("{base}/webhook/push"),
        Some(body),
        vec![
            ("X-Gitea-Signature", sig),
            ("Content-Type", "application/json".into()),
        ],
    )
    .await;
    (s, serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn wait_idle(app: &Arc<App>) {
    let t = Instant::now();
    while !app.ingest_idle() {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "ingest did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn hits(base: &str, q: &str) -> Vec<Value> {
    get_json(base, &format!("/search?q={q}&mode=lexical")).await["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_queues_and_reconcile_heals_a_lost_push() {
    let (root, dir, c1) = repo("hook", "r", "a.rs", "fn alphaword() {}\n");
    let app = App::new(root.clone(), Some(SECRET.into()));
    let base = serve(app.clone()).await;

    let (s, v) = push(&base, "r", "", &c1).await;
    assert_eq!(s, 202, "{v}");
    assert_eq!(v["queued"], true);
    assert_eq!(v["position"], 1);
    wait_idle(&app).await;
    assert_eq!(hits(&base, "alphaword").await.len(), 1);
    assert_eq!(app.indexed_sha("r", "main").as_deref(), Some(c1.as_str()));

    // A push that never reached indexd: reconcile sees the mirror ref ahead and queues it.
    let c2 = commit(&dir, "b.rs", "fn betaword() {}\n");
    let a = app.clone();
    let stale = tokio::task::spawn_blocking(move || a.reconcile())
        .await
        .unwrap();
    assert_eq!(stale, [("r".to_string(), "main".to_string())]);
    wait_idle(&app).await;
    assert_eq!(hits(&base, "betaword").await.len(), 1);
    let a = app.clone();
    assert!(
        tokio::task::spawn_blocking(move || a.reconcile())
            .await
            .unwrap()
            .is_empty()
    );

    let repos = get_json(&base, "/repos").await;
    let r = &repos["repos"][0];
    assert_eq!(r["name"], "r");
    let main = &r["branches"][0];
    assert_eq!(main["name"], "main");
    assert_eq!(main["indexed_sha"], c2.as_str());
    assert_eq!(main["head_sha"], c2.as_str());
    assert_eq!(main["stale"], false);

    let ready = get_json(&base, "/readyz").await;
    let ing = &ready["ingest"];
    assert!(ing["active"].is_null(), "{ing}");
    assert_eq!(ing["queue"], serde_json::json!([]));
    assert!(ing["files_per_min"].is_number(), "{ing}");
    assert!(ing.get("eta_s").is_some(), "{ing}");

    let (s, m) = call("GET", format!("{base}/metrics"), None, bearer()).await;
    assert_eq!(s, 200);
    assert!(
        m.contains("muninn_pushes_total{result=\"queued\"} 1\n"),
        "{m}"
    );
    assert!(
        m.contains("muninn_ingest_jobs_total{kind=\"push\",result=\"ok\"} 1\n"),
        "{m}"
    );
    assert!(
        m.contains("muninn_ingest_jobs_total{kind=\"reconcile\",result=\"ok\"}"),
        "{m}"
    );
    assert!(m.contains("muninn_repo_chunks{repo=\"r\"}"), "{m}");
    assert!(
        m.contains("muninn_search_seconds_bucket{mode=\"lexical\""),
        "{m}"
    );
    assert_eq!(
        call("GET", format!("{base}/metrics"), None, vec![]).await.0,
        401
    );

    // The search log line and response carry a request id; a caller's own id is kept.
    let mut h = bearer();
    h.push(("X-Request-Id", "abc-123".into()));
    let (_, b) = call(
        "GET",
        format!("{base}/search?q=alphaword&mode=lexical"),
        None,
        h,
    )
    .await;
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["request_id"], "abc-123");
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repos_api_registers_lists_and_disables() {
    let (root, _dir, sha) = repo("repos", "e", "e.rs", "fn enrollword() {}\n");
    let app = App::new(root.clone(), Some(SECRET.into()));
    let base = serve(app.clone()).await;
    let post = |body: &str| {
        call("POST", format!("{base}/repos"), Some(body.to_string()), {
            let mut h = bearer();
            h.push(("Content-Type", "application/json".into()));
            h
        })
    };

    let (s, b) = post(r#"{"name":"e"}"#).await;
    assert_eq!(s, 202, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["queued"], true);
    assert_eq!(v["branch"], "main");
    wait_idle(&app).await;
    assert_eq!(hits(&base, "enrollword").await.len(), 1);

    assert_eq!(post(r#"{"name":"../x"}"#).await.0, 400);
    assert_eq!(post(r#"{"name":"nope"}"#).await.0, 400, "no mirror");
    assert_eq!(
        post(r#"{"name":"e","mirror":"relative/path"}"#).await.0,
        400
    );
    assert_eq!(
        call("POST", format!("{base}/repos"), Some("{}".into()), vec![])
            .await
            .0,
        401
    );

    let repos = get_json(&base, "/repos").await;
    let e = repos["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "e")
        .unwrap()
        .clone();
    assert_eq!(e["enabled"], true);
    assert_eq!(e["registered"], true);
    assert_eq!(e["scip"], true);
    assert!(e["worktree"].is_null());
    assert!(e["mirror"].as_str().unwrap().ends_with("/e"), "{e}");
    assert_eq!(e["loaded"], true);
    assert_eq!(e["branches"][0]["indexed_sha"], sha.as_str());
    assert_eq!(e["branches"][0]["stale"], false);

    let (s, b) = call("DELETE", format!("{base}/repos/e"), None, bearer()).await;
    assert_eq!(s, 200, "{b}");
    assert!(
        hits(&base, "enrollword").await.is_empty(),
        "disabled repos leave search"
    );
    let (s, v) = push(&base, "e", "", &sha).await;
    assert_eq!((s, v["queued"].clone()), (200, Value::Bool(false)));
    let repos = get_json(&base, "/repos").await;
    let e = repos["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "e")
        .unwrap()
        .clone();
    assert_eq!(e["enabled"], false);
    assert_eq!(
        call("DELETE", format!("{base}/repos/unknown"), None, bearer())
            .await
            .0,
        404
    );

    // Enabling again queues it and brings it back.
    assert_eq!(post(r#"{"name":"e"}"#).await.0, 202);
    wait_idle(&app).await;
    assert_eq!(hits(&base, "enrollword").await.len(), 1);
    std::fs::remove_dir_all(&root).ok();
}
