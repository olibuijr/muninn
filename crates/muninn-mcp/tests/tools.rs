//! The MCP tools against a fake indexd: the default repo comes from the caller's headers or cwd,
//! an empty default-repo search widens to every repo, unknown repos get suggestions, and grep /
//! outline / symbol fallbacks reach the right routes.
use axum::{Json, Router, extract::Query, routing::get};
use muninn_core::memory::Ctx;
use muninn_mcp::{Cfg, context::Caller, handle_with};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

type Log = Arc<Mutex<Vec<String>>>;

async fn fake_indexd(log: Log) -> String {
    let l1 = log.clone();
    let l2 = log.clone();
    let l3 = log.clone();
    let app = Router::new()
        .route(
            "/repos",
            get(|| async {
                Json(json!({"repos": [
                    {"name": "api", "worktree": "/srv/src/api", "enabled": true,
                     "branches": [{"name": "main", "stale": true, "indexed_sha": "aaaaaaa", "head_sha": "bbbbbbb"}]},
                    {"name": "web", "worktree": null, "enabled": true, "branches": [{"name": "main", "stale": false}]}]}))
            }),
        )
        .route(
            "/readyz",
            get(|| async { Json(json!({"ingest": {"active": null, "queue": [{"repo": "web", "branch": "main"}]}})) }),
        )
        .route(
            "/search",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                let repo = q.get("repo").cloned().unwrap_or_default();
                l1.lock().unwrap().push(format!("search repo={repo}"));
                let hits = match repo.as_str() {
                    "api" if q["q"] == "nothing-here" => json!([]),
                    "api" | "" => json!([{"repo": if repo.is_empty() { "web" } else { "api" }, "branch": "main",
                        "path": "src/a.rs", "start_line": 3, "end_line": 9, "kind": "function_item",
                        "symbol": "handler", "score": 0.9, "snippet": "fn handler() {}"}]),
                    _ => json!([]),
                };
                Json(json!({"hits": hits}))
            }),
        )
        .route(
            "/grep",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                l2.lock().unwrap().push(format!("grep repo={} pattern={}", q["repo"], q["pattern"]));
                Json(json!({"repo": q["repo"], "branch": "main", "commit": "c0ffee", "pattern": q["pattern"],
                    "files": 1, "truncated": false, "timed_out": false,
                    "matches": [{"path": "src/a.rs", "line": 4, "text": "fn handler() {}"}]}))
            }),
        )
        .route(
            "/symbol",
            get(|| async { Json(json!({"kind": "def", "definitions": [], "source": "scip"})) }),
        )
        .route(
            "/file",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                use axum::response::IntoResponse;
                match q.get("branch").map(String::as_str) {
                    None => ([("x-muninn-branch", "tenants")], "fn a() {}\nfn b() {}\n").into_response(),
                    Some("live") => ([("x-muninn-branch", "live")], "fn edited() {}\n").into_response(),
                    Some(b) => (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(json!({"error": format!("no branch {b:?} in api"), "branches": ["tenants"]})),
                    )
                        .into_response(),
                }
            }),
        )
        .route(
            "/symbols/chunk",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                l3.lock().unwrap().push(format!("chunk name={}", q["name"]));
                if q["name"] == "handler" {
                    Json(json!({"definitions": [{"repo": "api", "path": "src/a.rs", "start_line": 3, "end_line": 9,
                        "name": "handler", "kind": "function_item", "source": "tree-sitter"}]}))
                } else {
                    Json(json!({"definitions": [], "suggestions": ["handler"]}))
                }
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(axum::serve(l, app).into_future());
    format!("http://{addr}")
}

fn cfg(indexd: String) -> Cfg {
    Cfg {
        indexd,
        memoryd: "http://127.0.0.1:9".into(),
        token: None,
        tokens: Default::default(),
        anonymous: true,
    }
}

fn reader() -> Ctx {
    Ctx {
        actor: "t".into(),
        scopes: vec!["index:read".into()],
        projects: vec![],
        run_id: None,
    }
}

async fn call(cfg: Arc<Cfg>, caller: Caller, tool: &str, args: Value) -> Value {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    tokio::task::spawn_blocking(move || {
        handle_with(&cfg, &reader(), "", &req, &caller).unwrap()["result"].clone()
    })
    .await
    .unwrap()
}

fn text(r: &Value) -> &str {
    r["content"][0]["text"].as_str().unwrap()
}

#[tokio::test]
async fn code_search_defaults_to_the_callers_repo() {
    let log: Log = Default::default();
    let c = Arc::new(cfg(fake_indexd(log.clone()).await));
    let hdr = Caller::from_headers(Some("api"), None);
    let r = call(
        c.clone(),
        hdr.clone(),
        "code_search",
        json!({"query": "handler"}),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let t = text(&r);
    assert!(
        t.starts_with("code_search \"handler\" in api (hybrid): 1 hit(s)"),
        "{t}"
    );
    assert!(
        t.contains("note: repo defaulted to api from your checkout (X-Muninn-Repo)"),
        "{t}"
    );
    assert!(
        t.contains("1. api:src/a.rs:3-9  function_item handler  score 0.900 [stale]"),
        "{t}"
    );
    assert!(
        t.contains("status: api: stale main (indexed aaaaaaa, head bbbbbbb)"),
        "{t}"
    );
    // Text only: clients that read structuredContent first must not lose the rendering.
    assert!(r.get("structuredContent").is_none(), "{r}");
    // Nothing in the default repo: the search widens to every repo and says so.
    let r = call(
        c.clone(),
        hdr.clone(),
        "code_search",
        json!({"query": "nothing-here"}),
    )
    .await;
    assert!(
        text(&r)
            .contains("no hits in api (your checkout (X-Muninn-Repo)); these are from every repo"),
        "{}",
        text(&r)
    );
    assert!(
        text(&r).contains("web:src/a.rs:3-9") && text(&r).contains("[indexing]"),
        "{}",
        text(&r)
    );
    // repo="*" and a cwd outside every repo search everything; a cwd inside a worktree picks it.
    call(
        c.clone(),
        hdr.clone(),
        "code_search",
        json!({"query": "x", "repo": "*"}),
    )
    .await;
    call(
        c.clone(),
        Caller::default(),
        "code_search",
        json!({"query": "x", "cwd": "/tmp"}),
    )
    .await;
    call(
        c.clone(),
        Caller::default(),
        "code_search",
        json!({"query": "x", "cwd": "/srv/src/api/sub"}),
    )
    .await;
    let l = log.lock().unwrap().clone();
    assert_eq!(
        l,
        [
            "search repo=api",
            "search repo=api",
            "search repo=",
            "search repo=",
            "search repo=",
            "search repo=api"
        ]
    );
    // Unknown repo: an error that names the nearest one.
    let r = call(c, hdr, "code_search", json!({"query": "x", "repo": "apo"})).await;
    assert_eq!(r["isError"], true);
    assert!(
        text(&r).contains("unknown repo \"apo\"; did you mean api?"),
        "{}",
        text(&r)
    );
}

#[tokio::test]
async fn grep_outline_and_chunk_definitions() {
    let log: Log = Default::default();
    let c = Arc::new(cfg(fake_indexd(log.clone()).await));
    let r = call(
        c.clone(),
        Caller::default(),
        "grep",
        json!({"pattern": "fn handler"}),
    )
    .await;
    assert_eq!(r["isError"], true, "no repo to grep: {r}");
    let r = call(
        c.clone(),
        Caller::from_headers(None, Some("/srv/src/api")),
        "grep",
        json!({"pattern": "fn handler"}),
    )
    .await;
    assert!(
        text(&r).contains("src/a.rs\n      4: fn handler() {}"),
        "{}",
        text(&r)
    );
    assert!(text(&r).contains("next: read_file"), "{}", text(&r));
    // SCIP has nothing: definitions come from chunk symbols; a miss suggests names.
    let r = call(
        c.clone(),
        Caller::default(),
        "symbol_lookup",
        json!({"name": "handler", "repo": "api"}),
    )
    .await;
    assert!(
        text(&r).contains("function_item handler  api:src/a.rs:3-9"),
        "{}",
        text(&r)
    );
    assert!(text(&r).contains("[source: tree-sitter]"), "{}", text(&r));
    let r = call(
        c,
        Caller::default(),
        "symbol_lookup",
        json!({"name": "handlr"}),
    )
    .await;
    assert!(text(&r).contains("did you mean: handler"), "{}", text(&r));
    let l = log.lock().unwrap().clone();
    assert!(
        l.contains(&"grep repo=api pattern=fn handler".to_string()),
        "{l:?}"
    );
}

#[tokio::test]
async fn read_file_reads_the_default_branch_and_the_live_overlay() {
    let c = Arc::new(cfg(fake_indexd(Default::default()).await));
    let api = Caller::from_headers(Some("api"), None);
    let r = call(
        c.clone(),
        api.clone(),
        "read_file",
        json!({"path": "src/a.rs"}),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let t = text(&r);
    // The file lines are in the content (the only block), at the branch indexd chose.
    assert!(t.starts_with("api:src/a.rs@tenants lines 1-2 of 2"), "{t}");
    assert!(t.contains("    2 | fn b() {}"), "{t}");
    assert!(r.get("structuredContent").is_none(), "{r}");
    let r = call(
        c.clone(),
        api.clone(),
        "read_file",
        json!({"path": "src/a.rs", "branch": "live"}),
    )
    .await;
    assert!(text(&r).contains("fn edited() {}"), "{}", text(&r));
    let r = call(
        c,
        api,
        "read_file",
        json!({"path": "src/a.rs", "branch": "main"}),
    )
    .await;
    assert_eq!(r["isError"], true);
    assert!(
        text(&r).contains("no branch \"main\" in api; branches: tenants"),
        "{}",
        text(&r)
    );
}

#[tokio::test]
async fn an_unindexed_header_repo_is_noted_and_a_miss_names_no_source() {
    let c = Arc::new(cfg(fake_indexd(Default::default()).await));
    let home = Caller::from_headers(Some("olibuijr"), Some("/home/olibuijr/.claude"));
    let r = call(c.clone(), home, "code_search", json!({"query": "handler"})).await;
    let t = text(&r);
    assert!(
        t.starts_with("note: your client's X-Muninn-Repo header names \"olibuijr\", which is not an indexed repo"),
        "{t}"
    );
    let r = call(
        c,
        Caller::default(),
        "symbol_lookup",
        json!({"name": "handlr", "repo": "api"}),
    )
    .await;
    assert!(!text(&r).contains("[source: scip]"), "{}", text(&r));
}
