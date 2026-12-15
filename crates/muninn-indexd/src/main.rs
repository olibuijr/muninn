use muninn_indexd::queue::{Job, JobKind};
use muninn_indexd::{App, require_token, router};
#[tokio::main]
async fn main() {
    let (app, bind) = tokio::task::spawn_blocking(setup).await.unwrap();
    let a = app.clone();
    std::thread::spawn(move || {
        a.load_repos();
        muninn_indexd::release_free_memory();
        // Both go through the ingest queue, one job at a time with webhook pushes.
        a.heal_missing();
        // File rows from before per-file line spans: rewrite them (no re-embedding).
        a.heal_spans();
        a.reconcile();
        if let Some(every) = muninn_indexd::repos::reconcile_interval() {
            let b = a.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(every);
                    b.reconcile();
                }
            });
        }
        // Low-priority fill of chunks without a current embedding; repeated so an embedder that
        // was down at startup, or a new EMB_VERSION, still gets every chunk covered.
        loop {
            a.embed_missing();
            muninn_indexd::release_free_memory();
            std::thread::sleep(std::time::Duration::from_secs(600));
        }
    });
    let l = tokio::net::TcpListener::bind(&bind).await.unwrap();
    eprintln!("{{\"event\":\"listening\",\"addr\":\"{bind}\"}}");
    let token = std::env::var("MUNINN_INDEXD_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .expect("MUNINN_INDEXD_TOKEN (bearer token required on every non-probe route)");
    axum::serve(l, require_token(router(app), token))
        .await
        .unwrap();
}

fn setup() -> (std::sync::Arc<App>, String) {
    let dir = std::env::var("MUNINN_REPOS_DIR")
        .expect("MUNINN_REPOS_DIR (bare/mirror clones, one dir per repo)");
    let secret = std::env::var("MUNINN_WEBHOOK_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .expect("MUNINN_WEBHOOK_SECRET (HMAC key for /webhook/push; generate with openssl rand -hex 32)");
    let bind = std::env::var("MUNINN_INDEXD_BIND").unwrap_or_else(|_| "127.0.0.1:7410".into());
    // MUNINN_EMBED_SLOTS / MUNINN_RERANK_SLOTS: concurrent model calls (default 2 each).
    muninn_core::gate::configure_from_env();
    let store = std::env::var("MUNINN_PG_URL")
        .ok()
        .map(|u| std::sync::Arc::new(muninn_core::PgStore::connect(&u).expect("postgres")));
    let emb = std::env::var("MUNINN_EMBED_URL")
        .ok()
        .map(|url| Box::new(muninn_core::HttpEmbedder { url }) as Box<dyn muninn_core::Embedder>);
    let rr = std::env::var("MUNINN_RERANK_URL")
        .ok()
        .map(|url| Box::new(muninn_core::HttpReranker { url }) as Box<dyn muninn_core::Reranker>);
    let app = App::with_backends(dir.into(), Some(secret), store, emb, rr);
    // ix_repos / ix_heads: created if missing, MUNINN_INDEX_ONLY seeded, both loaded.
    app.init_registry();
    if let Ok(list) = std::env::var("MUNINN_INITIAL") {
        for spec in list.split(',').filter(|s| !s.is_empty()) {
            let (repo, branch) = spec.split_once('@').unwrap_or((spec, "main"));
            let mut job = Job::new(JobKind::Initial, repo, branch, branch);
            job.full = true;
            let (position, _) = app.enqueue(job);
            eprintln!(
                "{{\"event\":\"initial_queued\",\"repo\":\"{repo}\",\"branch\":\"{branch}\",\"position\":{position}}}"
            );
        }
    }
    (app, bind)
}
