use axum::{
    Router,
    extract::{Path, RawQuery, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use std::sync::Arc;

pub struct Cfg {
    pub indexd: String,
    pub indexd_token: Option<String>,
    pub token: String,
}

const PAGE: &str = include_str!("index.html");
const FAVICON: &str = include_str!("favicon.svg");
const ROUTES: [&str; 7] = [
    "repos", "search", "symbol", "graph", "file", "readyz", "metrics",
];

pub fn valid_token(t: &str) -> bool {
    t.len() >= 16
}

pub fn token_matches(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// A JSON string literal for `s` (quotes included).
fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// `{"error": msg, "status": code}`, so the page always has a message to show.
fn json_error(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        format!(
            "{{\"error\":{},\"status\":{}}}",
            json_str(msg),
            status.as_u16()
        ),
    )
        .into_response()
}

async fn auth(State(cfg): State<Arc<Cfg>>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|g| token_matches(g, &cfg.token));
    if ok {
        next.run(req).await
    } else {
        json_error(StatusCode::UNAUTHORIZED, "viewer token required")
    }
}

async fn proxy(
    State(cfg): State<Arc<Cfg>>,
    Path(name): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    if !ROUTES.contains(&name.as_str()) {
        return json_error(StatusCode::NOT_FOUND, &format!("unknown API route {name}"));
    }
    let mut url = format!("{}/{name}", cfg.indexd);
    if let Some(q) = q {
        url = format!("{url}?{q}");
    }
    let tok = cfg.indexd_token.clone();
    let r = tokio::task::spawn_blocking(move || {
        let mut req = ureq::get(&url).config().http_status_as_error(false).build();
        if let Some(t) = tok {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let body = resp
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((status, ct, body))
    })
    .await;
    match r {
        Ok(Ok((status, ct, body))) => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            // indexd answers some errors (a missing file, an unknown branch) with an empty body.
            if !code.is_success() && body.iter().all(u8::is_ascii_whitespace) {
                let reason = code.canonical_reason().unwrap_or("error").to_lowercase();
                return json_error(code, &format!("{name}: {reason}"));
            }
            (
                code,
                [
                    (header::CONTENT_TYPE, ct),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
                body,
            )
                .into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_GATEWAY, &format!("indexd unreachable: {e}")),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "proxy task failed"),
    }
}

async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "max-age=86400"),
        ],
        FAVICON,
    )
        .into_response()
}

async fn not_found() -> Response {
    json_error(StatusCode::NOT_FOUND, "not found")
}

pub fn router(cfg: Arc<Cfg>) -> Router {
    // route_layer: only matched /api routes ask for the token, so unknown paths are a plain 404.
    let api = Router::new()
        .route("/api/{name}", get(proxy))
        .route_layer(middleware::from_fn_with_state(cfg.clone(), auth))
        .with_state(cfg);
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/favicon.ico", get(favicon))
        .route("/favicon.svg", get(favicon))
        .route("/healthz", get(|| async { "ok" }))
        .merge(api)
        .fallback(not_found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef";

    /// Serves `r` on a free local port from its own runtime thread; returns the base URL.
    fn spawn(r: Router) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        l.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let l = tokio::net::TcpListener::from_std(l).unwrap();
                    axum::serve(l, r).await.unwrap();
                })
        });
        format!("http://{addr}")
    }

    /// (status, content type, body) of a GET
    fn fetch(url: &str, token: Option<&str>) -> (u16, String, String) {
        let mut req = ureq::get(url).config().http_status_as_error(false).build();
        if let Some(t) = token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().unwrap();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        (resp.status().as_u16(), ct, body)
    }

    fn web(indexd: &str) -> String {
        spawn(router(Arc::new(Cfg {
            indexd: indexd.into(),
            indexd_token: Some("indexd-secret".into()),
            token: TOKEN.into(),
        })))
    }

    /// A stand-in indexd: /file is a bodiless 404, /search echoes its query and auth header.
    fn fake_indexd() -> String {
        spawn(
            Router::new()
                .route("/file", get(|| async { StatusCode::NOT_FOUND }))
                .route(
                    "/search",
                    get(
                        |RawQuery(q): RawQuery, h: axum::http::HeaderMap| async move {
                            let a = h
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            format!("{}|{a}", q.unwrap_or_default())
                        },
                    ),
                )
                .route(
                    "/metrics",
                    get(|| async { "muninn_ingest_files_total 5\n" }),
                )
                .route(
                    "/repos",
                    get(|| async { (StatusCode::BAD_REQUEST, "bad repo filter") }),
                ),
        )
    }

    #[test]
    fn token_compare() {
        assert!(token_matches("abcdefghijklmnop", "abcdefghijklmnop"));
        assert!(!token_matches("abcdefghijklmnoq", "abcdefghijklmnop"));
        assert!(!token_matches("short", "abcdefghijklmnop"));
        assert!(!token_matches("", "abcdefghijklmnop"));
    }

    #[test]
    fn token_length_rule() {
        assert!(!valid_token("short"));
        assert!(valid_token("0123456789abcdef"));
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }

    #[test]
    fn favicon_and_unknown_paths_do_not_ask_for_the_token() {
        let base = web("http://127.0.0.1:9");
        let (s, ct, body) = fetch(&format!("{base}/favicon.ico"), None);
        assert_eq!((s, ct.as_str()), (200, "image/svg+xml"));
        assert!(body.starts_with("<svg"));
        assert_eq!(fetch(&format!("{base}/favicon.svg"), None).0, 200);
        let (s, ct, body) = fetch(&format!("{base}/no/such/page"), None);
        assert_eq!((s, ct.as_str()), (404, "application/json"));
        assert!(body.contains("not found"), "{body}");
        assert_eq!(fetch(&format!("{base}/healthz"), None).0, 200);
        let (s, _, page) = fetch(&format!("{base}/"), None);
        assert_eq!(s, 200);
        assert!(page.contains("<title>Muninn</title>") && page.contains("/favicon.svg"));
    }

    #[test]
    fn api_routes_still_need_the_token() {
        let base = web("http://127.0.0.1:9");
        let (s, ct, body) = fetch(&format!("{base}/api/search?q=x"), None);
        assert_eq!((s, ct.as_str()), (401, "application/json"));
        assert!(body.contains("token"), "{body}");
        assert_eq!(
            fetch(&format!("{base}/api/search?q=x"), Some("wrong-token-wrong")).0,
            401
        );
        // A known token but a route indexweb does not forward.
        let (s, _, body) = fetch(&format!("{base}/api/webhook"), Some(TOKEN));
        assert_eq!(s, 404);
        assert!(body.contains("unknown API route webhook"), "{body}");
    }

    #[test]
    fn proxy_forwards_and_turns_empty_errors_into_json() {
        let base = web(&fake_indexd());
        let (s, _, body) = fetch(&format!("{base}/api/search?q=a%20b&repo=x,y"), Some(TOKEN));
        assert_eq!(s, 200);
        assert_eq!(body, "q=a%20b&repo=x,y|Bearer indexd-secret");
        let (s, ct, body) = fetch(
            &format!("{base}/api/file?repo=r&branch=live&path=a"),
            Some(TOKEN),
        );
        assert_eq!((s, ct.as_str()), (404, "application/json"));
        assert_eq!(body, r#"{"error":"file: not found","status":404}"#);
        // A non-empty error body is passed through as indexd wrote it.
        let (s, _, body) = fetch(&format!("{base}/api/repos"), Some(TOKEN));
        assert_eq!((s, body.as_str()), (400, "bad repo filter"));
        let (s, _, body) = fetch(&format!("{base}/api/metrics"), Some(TOKEN));
        assert_eq!(s, 200);
        assert!(body.contains("muninn_ingest_files_total"));
    }

    #[test]
    fn indexd_down_is_a_json_502() {
        let base = web("http://127.0.0.1:9");
        let (s, ct, body) = fetch(&format!("{base}/api/readyz"), Some(TOKEN));
        assert_eq!((s, ct.as_str()), (502, "application/json"));
        assert!(
            body.starts_with(r#"{"error":"indexd unreachable: "#),
            "{body}"
        );
    }
}
