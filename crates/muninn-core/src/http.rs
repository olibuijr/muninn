use crate::gate::{EMBED_GATE, Gate, Lane, RERANK_GATE, current_lane, timeout_for};
use crate::index::{Embedder, Reranker};
use serde_json::{Value, json};
use std::time::Duration;

/// Texts per embedding request: the model server batches them on the GPU (64 texts ~215 ms,
/// ~300 texts/s; 16 per request left it waiting on round trips).
pub const EMBED_BATCH: usize = 64;
/// Requests one `embed` call keeps in flight (`EMBED_GATE` admits two at a time).
const EMBED_CONCURRENCY: usize = 2;
const MAX_CHARS: usize = 6000;
const RERANK_CHARS: usize = 1500;

pub struct HttpEmbedder {
    pub url: String,
}
pub struct HttpReranker {
    pub url: String,
}

fn with_path(url: &str, path: &str) -> String {
    let u = url.trim_end_matches('/');
    if u.matches('/').count() <= 2 {
        format!("{u}{path}")
    } else {
        u.to_string()
    }
}

const API_KEY_ENV: &str = "MUNINN_LLAMA_API_KEY";

fn api_key() -> Option<String> {
    std::env::var(API_KEY_ENV).ok().filter(|k| !k.is_empty())
}

/// Wall-clock limit of one embedding request: `MUNINN_EMBED_TIMEOUT_MS` (default 60 s; a 16-text
/// batch takes ~215 ms), at most 10 s for a query's embedding. Without a limit a hung model server
/// held the single ingest thread and an embed gate permit forever.
fn embed_timeout(lane: Lane) -> Duration {
    let t = env_ms("MUNINN_EMBED_TIMEOUT_MS", 60_000);
    if lane == Lane::Query {
        t.min(Duration::from_secs(10))
    } else {
        t
    }
}

/// Wall-clock limit of one rerank request: `MUNINN_RERANK_TIMEOUT_MS` (default 10 s; a search
/// gives up after 15 s anyway).
fn rerank_timeout() -> Duration {
    env_ms("MUNINN_RERANK_TIMEOUT_MS", 10_000)
}

fn env_ms(name: &str, default: u64) -> Duration {
    Duration::from_millis(
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&ms| ms > 0)
            .unwrap_or(default),
    )
}

fn post(url: &str, body: Value, timeout: Duration) -> Option<Value> {
    post_with_key(url, body, api_key().as_deref(), timeout)
}

fn post_with_key(url: &str, body: Value, key: Option<&str>, timeout: Duration) -> Option<Value> {
    let mut req = ureq::post(url);
    if let Some(k) = key {
        req = req.header("Authorization", &format!("Bearer {k}"));
    }
    req.config()
        .timeout_global(Some(timeout))
        .build()
        .send_json(body)
        .ok()?
        .body_mut()
        .read_json()
        .ok()
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_CHARS).collect()
}

impl HttpEmbedder {
    /// One request of at most `EMBED_BATCH` texts; an empty vector per text that failed.
    fn embed_batch(&self, batch: &[String], lane: Lane) -> Vec<Vec<f32>> {
        let Some(_p) = EMBED_GATE.acquire(lane, timeout_for(lane)) else {
            return batch.iter().map(|_| Vec::new()).collect();
        };
        let inputs: Vec<String> = batch.iter().map(|t| clip(t)).collect();
        let v = post(
            &with_path(&self.url, "/v1/embeddings"),
            json!({"input": inputs}),
            embed_timeout(lane),
        );
        let data = v.as_ref().and_then(|v| v["data"].as_array());
        (0..batch.len())
            .map(|i| {
                data.and_then(|d| d.get(i))
                    .and_then(|e| e["embedding"].as_array())
                    .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect())
                    .unwrap_or_default()
            })
            .collect()
    }
}

impl Embedder for HttpEmbedder {
    /// Splits `texts` into `EMBED_BATCH`-text requests and keeps up to `EMBED_CONCURRENCY` of
    /// them in flight (in the caller's lane), so the GPU is not idle during each round trip.
    /// Output order matches input order.
    fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
        let lane = current_lane();
        let batches: Vec<&[String]> = texts.chunks(EMBED_BATCH).collect();
        if batches.len() <= 1 {
            return batches
                .first()
                .map_or_else(Vec::new, |b| self.embed_batch(b, lane));
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out: Vec<std::sync::Mutex<Vec<Vec<f32>>>> =
            batches.iter().map(|_| Default::default()).collect();
        std::thread::scope(|s| {
            for _ in 0..EMBED_CONCURRENCY.min(batches.len()) {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(b) = batches.get(i) else { break };
                        let v = self.embed_batch(b, lane);
                        *out[i].lock().unwrap_or_else(|p| p.into_inner()) = v;
                    }
                });
            }
        });
        out.into_iter()
            .flat_map(|m| m.into_inner().unwrap_or_else(|p| p.into_inner()))
            .collect()
    }
}

impl Reranker for HttpReranker {
    fn rerank(&self, query: &str, docs: &[String]) -> Vec<f32> {
        let docs: Vec<String> = docs
            .iter()
            .map(|d| d.chars().take(RERANK_CHARS).collect())
            .collect();
        let mut scores = vec![f32::MIN; docs.len()];
        let lane = current_lane();
        let Some(_p) = RERANK_GATE.acquire(lane, timeout_for(lane)) else {
            return scores;
        };
        if let Some(v) = post(
            &with_path(&self.url, "/v1/rerank"),
            json!({"query": query, "documents": docs}),
            rerank_timeout(),
        ) && let Some(r) = v["results"].as_array()
        {
            for e in r {
                if let (Some(i), Some(s)) = (e["index"].as_u64(), e["relevance_score"].as_f64())
                    && let Some(slot) = scores.get_mut(i as usize)
                {
                    *slot = s as f32;
                }
            }
        }
        scores
    }
}

/// Chat completions share the model server with embeddings and rerank: two concurrent requests at most,
/// query-lane callers first (see `gate`).
pub static CHAT_GATE: Gate = Gate::new(2);

/// Non-streaming client for an OpenAI-compatible `/v1/chat/completions` (the model server's resident chat
/// model). Every request has a hard wall-clock timeout, so a slow model cannot stall a search.
pub struct HttpChat {
    pub url: String,
    pub model: String,
    pub timeout: Duration,
    agent: ureq::Agent,
}

impl HttpChat {
    /// `url` is a base (`http://host:8084`) or the full endpoint URL.
    pub fn new(url: &str, model: &str, timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .into();
        HttpChat {
            url: with_path(url, "/v1/chat/completions"),
            model: model.into(),
            timeout,
            agent,
        }
    }

    /// The assistant message for one system + user turn at temperature 0, or None on timeout,
    /// HTTP error, a full gate or an unexpected body.
    pub fn complete(&self, system: &str, user: &str, max_tokens: u32) -> Option<String> {
        let lane = current_lane();
        let _p = CHAT_GATE.acquire(lane, timeout_for(lane).min(self.timeout))?;
        let body = json!({
            "model": self.model, "temperature": 0, "max_tokens": max_tokens, "stream": false,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let mut req = self.agent.post(&self.url);
        if let Some(k) = api_key() {
            req = req.header("Authorization", &format!("Bearer {k}"));
        }
        let v: Value = req.send_json(body).ok()?.body_mut().read_json().ok()?;
        v["choices"][0]["message"]["content"]
            .as_str()
            .map(String::from)
    }
}

#[cfg(test)]
mod tests {
    use super::{EMBED_BATCH, HttpEmbedder, post_with_key};
    use crate::index::Embedder;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn request_seen_by_server(key: Option<&str>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/embeddings", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let body = "{}";
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        post_with_key(&url, json!({"input": ["x"]}), key, Duration::from_secs(5));
        h.join().unwrap()
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/embeddings", l.local_addr().unwrap());
        // Accept and read the request, then hold the socket open without answering.
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            std::thread::sleep(Duration::from_secs(3));
        });
        let t = Instant::now();
        let r = post_with_key(
            &url,
            json!({"input": ["x"]}),
            None,
            Duration::from_millis(300),
        );
        assert!(r.is_none());
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        h.join().unwrap();
    }

    #[test]
    fn query_lane_embeds_get_a_short_timeout() {
        use crate::gate::Lane;
        assert!(super::embed_timeout(Lane::Query) <= Duration::from_secs(10));
        assert!(super::embed_timeout(Lane::Ingest) >= super::embed_timeout(Lane::Query));
        assert!(super::rerank_timeout() > Duration::ZERO);
    }

    #[test]
    fn sends_bearer_token_when_configured() {
        assert!(request_seen_by_server(Some("s3cret")).contains("authorization: bearer s3cret"));
    }

    #[test]
    fn sends_no_authorization_without_token() {
        assert!(!request_seen_by_server(None).contains("authorization"));
    }

    /// A fake embedding server: each request answers after 50 ms with one 1-d vector per input,
    /// whose value is the input's number ("t17" -> 17.0), and records the peak of concurrent
    /// requests.
    fn fake_embed_server() -> (String, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let (now, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let p2 = peak.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let (now, peak) = (now.clone(), p2.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    let body = loop {
                        let n = s.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(at) = text.find("\r\n\r\n") {
                            if text[..at]
                                .to_ascii_lowercase()
                                .contains("transfer-encoding: chunked")
                            {
                                if !text.ends_with("0\r\n\r\n") {
                                    continue;
                                }
                                // Chunked body: hex size line, data, CRLF, until the 0 chunk.
                                let (mut rest, mut body) = (&buf[at + 4..], Vec::new());
                                loop {
                                    let eol = rest.windows(2).position(|w| w == b"\r\n").unwrap();
                                    let size = usize::from_str_radix(
                                        std::str::from_utf8(&rest[..eol]).unwrap().trim(),
                                        16,
                                    )
                                    .unwrap();
                                    if size == 0 {
                                        break;
                                    }
                                    body.extend_from_slice(&rest[eol + 2..eol + 2 + size]);
                                    rest = &rest[eol + 4 + size..];
                                }
                                break body;
                            }
                            let len: usize = text[..at]
                                .lines()
                                .find_map(|l| {
                                    let l = l.to_ascii_lowercase();
                                    l.strip_prefix("content-length:")
                                        .map(|v| v.trim().parse().unwrap())
                                })
                                .unwrap_or(0);
                            if buf.len() >= at + 4 + len {
                                break buf[at + 4..at + 4 + len].to_vec();
                            }
                        }
                    };
                    let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    now.fetch_sub(1, Ordering::SeqCst);
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let data: Vec<serde_json::Value> = v["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|t| {
                            let x: f64 = t.as_str().unwrap()[1..].parse().unwrap();
                            json!({"embedding": [x]})
                        })
                        .collect();
                    let out = json!({"data": data}).to_string();
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{out}",
                        out.len()
                    );
                });
            }
        });
        (url, peak)
    }

    #[test]
    fn embeds_large_inputs_in_concurrent_batches_in_order() {
        let (url, peak) = fake_embed_server();
        let e = HttpEmbedder { url };
        let texts: Vec<String> = (0..EMBED_BATCH * 4 + 5).map(|i| format!("t{i}")).collect();
        let out = e.embed(&texts);
        assert_eq!(out.len(), texts.len());
        for (i, v) in out.iter().enumerate() {
            assert_eq!(v, &vec![i as f32], "text {i}");
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2, "two requests in flight");
        assert_eq!(e.embed(&texts[..3]).len(), 3, "one small request");
        assert!(e.embed(&[]).is_empty());
    }
}
