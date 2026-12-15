//! /grep, /outline and /paths against a real bare mirror in a temp dir (no Postgres needed).
use muninn_indexd::{App, router};
use serde_json::Value;
use std::process::Command;
use std::sync::Arc;

fn git(dir: &std::path::Path, args: &[&str]) {
    let s = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(s.success(), "git {args:?}");
}

fn setup(tag: &str) -> Arc<App> {
    let root = std::env::temp_dir().join(format!("indexd-grep-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src/deep")).unwrap();
    std::fs::write(
        work.join("src/lib.rs"),
        "/// Adds.\npub fn add_numbers(a: u8, b: u8) -> u8 {\n    a + b\n}\n\npub struct Counter {\n    n: u32,\n}\n",
    )
    .unwrap();
    std::fs::write(
        work.join("src/deep/util.rs"),
        "fn helper() {\n    add_numbers(1, 2);\n}\n",
    )
    .unwrap();
    std::fs::write(work.join("secret.env"), "add_numbers=1\n").unwrap();
    std::fs::write(work.join("vendor.txt"), "add_numbers vendored\n").unwrap();
    std::fs::write(work.join(".muninn-ignore"), "vendor.txt\n").unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["add", "."]);
    git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ],
    );
    git(&root, &["clone", "-q", "--bare", "work", "demo.git"]);
    App::new(root, None)
}

async fn get(app: Arc<App>, q: String) -> (u16, Value) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(axum::serve(l, router(app)).into_future());
    tokio::task::spawn_blocking(move || {
        let mut r = ureq::get(format!("http://{addr}{q}"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        let st = r.status().as_u16();
        let body = r.body_mut().read_to_string().unwrap();
        (st, serde_json::from_str(&body).unwrap())
    })
    .await
    .unwrap()
}

fn paths(v: &Value) -> Vec<String> {
    v["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| format!("{}:{}", m["path"].as_str().unwrap(), m["line"]))
        .collect()
}

#[tokio::test]
async fn grep_searches_the_branch_like_ingest_sees_it() {
    let app = setup("grep");
    let (st, v) = get(
        app.clone(),
        "/grep?repo=demo&pattern=add_n%5Bu%5Dmbers".into(),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    // secret.env is excluded and vendor.txt is in .muninn-ignore, as for ingest.
    assert_eq!(paths(&v), ["src/deep/util.rs:2", "src/lib.rs:2"], "{v}");
    assert_eq!(v["branch"], "main");
    assert_eq!(v["files"], 2);
    let (_, v) = get(
        app.clone(),
        "/grep?repo=demo&pattern=add_numbers&path=src/deep/*.rs".into(),
    )
    .await;
    assert_eq!(paths(&v), ["src/deep/util.rs:2"], "{v}");
    let (_, v) = get(
        app.clone(),
        "/grep?repo=demo&pattern=ADD_NUMBERS&ignore_case=true&max=1".into(),
    )
    .await;
    assert_eq!(v["matches"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["truncated"], true);
    let (_, v) = get(
        app.clone(),
        "/grep?repo=demo&pattern=a%20%2B%20b&fixed=true".into(),
    )
    .await;
    assert_eq!(paths(&v), ["src/lib.rs:3"], "{v}");
    let (st, v) = get(app.clone(), "/grep?repo=demo&pattern=%28".into()).await;
    assert_eq!(st, 400, "{v}");
    let (st, v) = get(app.clone(), "/grep?repo=demo&pattern=x&branch=nope".into()).await;
    assert_eq!(st, 404);
    assert!(
        v["error"].as_str().unwrap().contains("branches: main"),
        "{v}"
    );
    let (st, _) = get(app.clone(), "/grep?repo=nope&pattern=x".into()).await;
    assert_eq!(st, 404);
    let (st, _) = get(app, "/grep?repo=..%2Fx&pattern=x".into()).await;
    assert_eq!(st, 400);
}

#[tokio::test]
async fn outline_and_nearest_paths() {
    let app = setup("outline");
    let (st, v) = get(app.clone(), "/outline?repo=demo&path=src/lib.rs".into()).await;
    assert_eq!(st, 200, "{v}");
    let names: Vec<&str> = v["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["symbol"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["add_numbers", "Counter"], "{v}");
    assert_eq!(v["total_lines"], 8);
    let (st, v) = get(app.clone(), "/outline?repo=demo&path=src/utl.rs".into()).await;
    assert_eq!(st, 404);
    assert_eq!(v["suggestions"][0], "src/deep/util.rs", "{v}");
    let (_, v) = get(app, "/paths?repo=demo&near=lib.rs".into()).await;
    assert_eq!(v["paths"][0], "src/lib.rs", "{v}");
}
