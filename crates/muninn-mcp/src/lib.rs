use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub mod context;
pub mod render;

use context::{Caller, RepoState, Scope};

pub struct Cfg {
    pub indexd: String,
    pub memoryd: String,
    pub token: Option<String>,
    pub tokens: Tokens,
    /// MUNINN_MCP_ANONYMOUS=1: serve index:read to callers without a token when neither a tokens
    /// file nor MUNINN_MCP_TOKEN is set. Off by default; without it mcp refuses to start.
    pub anonymous: bool,
}

impl Cfg {
    /// Refuses a configuration that would serve unauthenticated callers by accident.
    pub fn check(&self) -> Result<(), String> {
        if self.tokens.0.is_empty() && self.token.is_none() && !self.anonymous {
            return Err(
                "muninn-mcp: no MUNINN_TOKENS_FILE entries and no MUNINN_MCP_TOKEN; set one, \
                 or MUNINN_MCP_ANONYMOUS=1 to serve the index tools without authentication"
                    .into(),
            );
        }
        Ok(())
    }
}

use muninn_core::{auth::Tokens, memory::Ctx};

const MEM_TOOLS: [(&str, &str, &str); 3] = [
    ("recall", "memory:read", "recall"),
    ("remember", "memory:write", "remember"),
    ("forget", "memory:forget", "forget"),
];

const REPO_DESC: &str = "Repo name (list_repos). Defaults to the caller's checkout: the X-Muninn-Repo / X-Muninn-Cwd headers muninn mcp-header sends, or the cwd argument. \"*\" means every repo; code_search also takes a comma list (\"api,web\").";
const CWD_DESC: &str = "The caller's working directory, used to pick the default repo when the client sends no X-Muninn-Repo header (Codex, scripts).";

pub fn all_tools() -> Vec<Value> {
    let mut v = vec![json!({
        "name": "code_search",
        "title": "Code search",
        "description": "Search indexed repositories by concept or exact text (BM25 + dense, RRF fused). Returns file, symbol, kind, line range and snippet per hit. Use it when you do not know the symbol name yet (\"where is retry backoff handled\") or need text that is not a definition (strings, config, comments); once you know a function/type name, explain_symbol gives its definition, usages and call graph in one call. Use mode=lexical for exact strings/identifiers; narrow with path (glob) and kind; set context to get the whole chunk plus surrounding lines instead of a 12-line preview. Follow up with read_file to see more of a file. Use list_repos to see which repos and branches exist. The repo defaults to the caller's checkout (see repo); with no hits there the search is repeated over every repo. Hits carry stale/indexing/embed_pending flags when the index lags. The text result lists repo:path:start-end symbol with a numbered snippet and next: lines with the exact follow-up call.",
        "inputSchema": { "type": "object", "required": ["query"], "properties": {
            "query": {"type": "string"}, "repo": {"type": "string", "description": REPO_DESC}, "cwd": {"type": "string", "description": CWD_DESC}, "branch": {"type": "string"},
            "mode": {"type": "string", "enum": ["lexical", "semantic", "hybrid"], "default": "hybrid"},
            "k": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
            "path": {"type": "string", "description": "Glob on the file path: * and ? within a segment, ** across segments (crates/**/src/*.rs). A pattern without / also matches the file name (*.rs)."},
            "kind": {"type": "string", "description": "Exact chunk kind, e.g. function_item, impl_item, struct_item, function_declaration, class_declaration, window (plain text window)."},
            "exclude": {"type": "string", "description": "Comma-separated path globs to leave out (**/tests/**,*.md). Test, vendor and generated paths already rank slightly lower unless the query mentions them."},
            "context": {"type": "integer", "minimum": 0, "maximum": 50, "description": "Lines before and after the chunk; the snippet becomes the chunk's full lines plus context (snippet_start gives its first line). Not applied to live (uncommitted) hits."},
            "expand": {"type": "string", "enum": ["none", "heuristic", "llm", "both"], "description": "Query expansion. heuristic (default): identifier joins of the question words go to the keyword side. llm: a small local model adds likely identifiers and a pseudo-code line (about +0.7 s, better recall for natural-language questions). none: the query as typed."} } },
        "outputSchema": { "type": "object", "required": ["hits"], "properties": { "hits": { "type": "array", "items": { "type": "object",
            "required": ["repo", "branch", "path", "start_line", "end_line", "score", "snippet"],
            "properties": { "repo": {"type": "string"}, "branch": {"type": "string"}, "path": {"type": "string"},
                "symbol": {"type": ["string", "null"]}, "kind": {"type": "string"}, "start_line": {"type": "integer"},
                "end_line": {"type": "integer"}, "score": {"type": "number"}, "snippet": {"type": "string"},
                "snippet_start": {"type": "integer"}, "stale": {"type": "boolean"}, "indexing": {"type": "boolean"},
                "embed_pending": {"type": "boolean"} } } }, "busy_repos": {"type": "array", "items": {"type": "string"}},
                "scope": {"type": "object"}, "note": {"type": "string"}, "repo_status": {"type": "object"},
                "next": {"type": "array", "items": {"type": "object"}} } },
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
    })];
    let ro = json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    v.push(json!({"name": "read_file", "title": "Read file",
        "description": "Read a file (or a line range) from an indexed repo at a committed branch, with line numbers. Use it to expand a code_search or symbol_lookup hit (pass its repo, path and a start_line/end_line around the hit); prefer this over leaving the index. At most 400 lines per call: for longer files page with start_line/end_line (total_lines tells you the length). branch defaults to the repo's default branch; branch=live reads the uncommitted working-tree version of a live hit.",
        "inputSchema": {"type": "object", "required": ["path"], "properties": {"repo": {"type": "string", "description": REPO_DESC},
            "cwd": {"type": "string", "description": CWD_DESC},
            "path": {"type": "string", "description": "Repo-relative path, as returned in hits."},
            "branch": {"type": "string", "description": "Default: the repo's default branch (its mirror's HEAD). \"live\" for a hit from the live overlay (uncommitted edits)."},
            "start_line": {"type": "integer", "minimum": 1, "description": "1-based, inclusive. Default 1."},
            "end_line": {"type": "integer", "minimum": 1, "description": "1-based, inclusive. Default end of file (capped at start_line + 399)."}}},
        "outputSchema": {"type": "object", "required": ["repo", "path", "branch", "start_line", "end_line", "total_lines"], "properties": {
            "repo": {"type": "string"}, "path": {"type": "string"}, "branch": {"type": "string"}, "start_line": {"type": "integer"},
            "end_line": {"type": "integer"}, "total_lines": {"type": "integer"}, "truncated": {"type": "boolean"}}},
        "annotations": ro}));
    v.push(json!({"name": "list_repos", "title": "List repositories",
        "description": "List indexed repositories: branches (stale when the indexed commit is behind the branch head), chunk/embedded/symbol counts, whether each is loaded, enabled and being indexed, and its registered worktree. Use it to find valid repo and branch names for code_search, read_file, grep, outline and symbol_lookup.",
        "inputSchema": {"type": "object", "properties": {}},
        "outputSchema": {"type": "object", "required": ["repos"], "properties": {"repos": {"type": "array", "items": {"type": "object",
            "required": ["name"], "properties": {"name": {"type": "string"}, "branches": {"type": "array", "items": {"type": "object",
            "properties": {"name": {"type": "string"}, "files": {"type": "integer"}}}}, "chunks": {"type": "integer"},
            "embedded": {"type": "integer"}, "symbols": {"type": "integer"}, "loaded": {"type": "boolean"}}}}}},
        "annotations": ro}));
    v.push(json!({"name": "recall", "title": "Recall memory",
        "description": "Hybrid (FTS + dense, RRF) + rerank recall over agent memory; score = rerank x (0.7 + 0.2 importance + 0.1 recency). Returns citations.",
        "inputSchema": {"type": "object", "required": ["query"], "properties": {"query": {"type": "string"},
            "scope": {"type": "string", "enum": ["global", "project", "agent"]},
            "project_id": {"type": "string", "description": "Only memories stored with this project_id."}, "k": {"type": "integer", "minimum": 1, "maximum": 20, "default": 8}}},
        "outputSchema": {"type": "object", "required": ["hits"], "properties": {"hits": {"type": "array", "items": {"type": "object",
            "required": ["id", "text", "type", "scope", "score"], "properties": {"id": {"type": "string"}, "text": {"type": "string"},
            "type": {"type": "string"}, "scope": {"type": "string"}, "project_id": {"type": ["string", "null"]},
            "source": {"type": ["string", "null"]}, "confidence": {"type": "number"}, "valid_from": {"type": "string"}, "score": {"type": "number"}}}}}},
        "annotations": ro}));
    v.push(json!({"name": "remember", "title": "Remember a fact",
        "description": "Store a durable fact. Deduplicates (cosine>=0.97 + rerank; 0.85-0.97 goes to review as a possible duplicate or conflict), low confidence (<0.6) or conflicting facts go to a review queue; optional supersedes=<id> replaces an older fact. Secrets are rejected.",
        "inputSchema": {"type": "object", "required": ["text"], "properties": {"text": {"type": "string", "maxLength": 4000},
            "type": {"type": "string", "enum": ["episodic", "semantic", "procedural"], "default": "semantic"},
            "scope": {"type": "string", "enum": ["global", "project", "agent"], "default": "agent"}, "project_id": {"type": "string"},
            "source": {"type": "string"}, "confidence": {"type": "number", "minimum": 0, "maximum": 1, "default": 0.8},
            "importance": {"type": "number", "minimum": 0, "maximum": 1, "default": 0.5}, "supersedes": {"type": "string"}}},
        "outputSchema": {"type": "object", "required": ["status", "id"], "properties": {"status": {"type": "string", "enum": ["active", "review", "duplicate"]},
            "id": {"type": "string"}, "superseded": {"type": ["string", "null"]}, "conflicts_with": {"type": ["string", "null"]}}},
        "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }}));
    v.push(json!({"name": "symbol_lookup", "title": "Symbol lookup",
        "description": "Raw symbol graph rows (SCIP: rust-analyzer, scip-typescript), for exhaustive lists after explain_symbol: kind=def finds definitions by exact name (or full SCIP symbol), refs lists every reference (set group_by_file=true for \"which files use this\": per-file counts and first lines), callers/callees list every call site. Start with explain_symbol, which summarises all of this in one call; come here when you need the complete list. Indexed per repo at its default branch (may lag behind it). Repos without SCIP still get definitions from their tree-sitter chunk symbols; when nothing matches, the result suggests the nearest names.",
        "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"},
            "kind": {"type": "string", "enum": ["def", "refs", "callers", "callees"], "default": "def"},
            "repo": {"type": "string", "description": "Restrict to one repo. Defaults to the caller's checkout for kind=def (falling back to every repo when it has no definition); \"*\" means every repo."},
            "cwd": {"type": "string", "description": CWD_DESC},
            "source": {"type": "string", "enum": ["auto", "chunks"], "default": "auto", "description": "kind=def only. auto: SCIP definitions, else the tree-sitter chunk symbols (works for every indexed repo, no SCIP needed). chunks: only the chunk symbols."},
            "prefix": {"type": "boolean", "default": false, "description": "source=chunks: match names starting with name."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50},
            "group_by_file": {"type": "boolean", "default": false, "description": "kind=refs only: return files (path, count, first 5 lines; most references first) plus total_references/total_files instead of one row per reference."}}},
        "outputSchema": {"type": "object", "required": ["kind", "definitions"], "properties": {"kind": {"type": "string"},
            "definitions": {"type": "array"}, "references": {"type": "array"}, "files": {"type": "array"},
            "total_references": {"type": "integer"}, "total_files": {"type": "integer"},
            "callers": {"type": "array"}, "callees": {"type": "array"}}},
        "annotations": ro}));
    v.push(explain_tool(&ro));
    v.push(json!({"name": "search_all", "title": "Search everything",
        "description": "One query over code, symbols and memory; per-source results fused by RRF. Memory is included only with memory:read. Every item carries its source and a citation.",
        "inputSchema": {"type": "object", "required": ["query"], "properties": {"query": {"type": "string"},
            "sources": {"type": "array", "items": {"type": "string", "enum": ["code", "symbol", "memory"]}},
            "k": {"type": "integer", "minimum": 1, "maximum": 30, "default": 10}}},
        "outputSchema": {"type": "object", "required": ["results"], "properties": {"results": {"type": "array", "items": {"type": "object",
            "required": ["source", "title", "score"], "properties": {"source": {"type": "string"}, "title": {"type": "string"},
            "snippet": {"type": "string"}, "ref": {"type": "string"}, "score": {"type": "number"}}}}, "errors": {"type": "object"}}},
        "annotations": ro}));
    v.push(json!({"name": "grep", "title": "Grep indexed files",
        "description": "Regex search over every indexed file of one repo at a committed branch (git grep on the index mirror: PCRE syntax like rg, POSIX ERE where git lacks PCRE), skipping the files ingest skips. Use it for exhaustive exact matches (every call site of a string, every TODO, an error message) where code_search ranks and truncates; it is the index's substitute for grep/rg in guarded repos. Returns path:line:text grouped by file. repo defaults to the caller's checkout.",
        "inputSchema": {"type": "object", "required": ["pattern"], "properties": {
            "pattern": {"type": "string", "description": "Regex (PCRE), or a plain string with fixed=true."},
            "repo": {"type": "string", "description": REPO_DESC}, "cwd": {"type": "string", "description": CWD_DESC},
            "branch": {"type": "string", "description": "Default: the mirror's HEAD branch."},
            "path": {"type": "string", "description": "Glob on the file path, as for code_search (crates/**/*.rs, *.ts)."},
            "ignore_case": {"type": "boolean", "default": false}, "fixed": {"type": "boolean", "default": false},
            "max": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 100}}},
        "outputSchema": {"type": "object", "required": ["matches"], "properties": {"repo": {"type": "string"}, "branch": {"type": "string"},
            "commit": {"type": "string"}, "files": {"type": "integer"}, "truncated": {"type": "boolean"}, "timed_out": {"type": "boolean"},
            "matches": {"type": "array", "items": {"type": "object", "properties": {"path": {"type": "string"}, "line": {"type": "integer"}, "text": {"type": "string"}}}},
            "next": {"type": "array"}}},
        "annotations": ro}));
    v.push(json!({"name": "outline", "title": "File outline",
        "description": "The symbols of one file (functions, types, impls, classes, headings) with their line ranges, from the same tree-sitter chunker the index uses. Use it to see a file's shape before reading it, then read_file the range you need. repo defaults to the caller's checkout; a wrong path gets the nearest existing paths.",
        "inputSchema": {"type": "object", "required": ["path"], "properties": {
            "path": {"type": "string", "description": "Repo-relative path."},
            "repo": {"type": "string", "description": REPO_DESC}, "cwd": {"type": "string", "description": CWD_DESC},
            "branch": {"type": "string", "description": "Default: the mirror's HEAD branch."}}},
        "outputSchema": {"type": "object", "required": ["symbols"], "properties": {"repo": {"type": "string"}, "path": {"type": "string"},
            "branch": {"type": "string"}, "total_lines": {"type": "integer"}, "symbols": {"type": "array", "items": {"type": "object",
            "properties": {"symbol": {"type": "string"}, "kind": {"type": "string"}, "start_line": {"type": "integer"}, "end_line": {"type": "integer"}}}},
            "next": {"type": "array"}}},
        "annotations": ro}));
    v.push(json!({"name": "forget", "title": "Forget a memory",
        "description": "Tombstone a memory you own (text and vector deleted, audit row kept). Requires memory:forget.",
        "inputSchema": {"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
        "outputSchema": {"type": "object", "required": ["forgotten"], "properties": {"forgotten": {"type": "string"}}},
        "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false }}));
    v
}

fn required_scope(name: &str) -> Option<&'static str> {
    if matches!(
        name,
        "code_search"
            | "symbol_lookup"
            | "explain_symbol"
            | "search_all"
            | "read_file"
            | "list_repos"
            | "grep"
            | "outline"
    ) {
        return Some("index:read");
    }
    MEM_TOOLS.iter().find(|t| t.0 == name).map(|t| t.1)
}

/// MUNINN_MCP_STRUCTURED=1: tools declare their outputSchema and results carry
/// `structuredContent` (with the text rendering in its `text` field) besides `content`.
/// Off by default: clients that show the model only `structuredContent` when it is present
/// (Claude Code does) lost the text, so read_file returned no file lines and every compact
/// rendering and next: hint was dropped. MCP 2025-06-18 lets a tool return unstructured content
/// alone; an outputSchema obliges structuredContent, so both go together.
pub fn structured_output() -> bool {
    static S: OnceLock<bool> = OnceLock::new();
    *S.get_or_init(|| {
        matches!(
            std::env::var("MUNINN_MCP_STRUCTURED").as_deref(),
            Ok("1" | "true" | "yes")
        )
    })
}

pub fn tools(ctx: &Ctx) -> Value {
    tools_with(ctx, structured_output())
}

/// The tools `ctx` may call; `structured` keeps their outputSchema.
pub fn tools_with(ctx: &Ctx, structured: bool) -> Value {
    Value::Array(
        all_tools()
            .into_iter()
            .filter(|t| {
                required_scope(t["name"].as_str().unwrap_or("")).is_some_and(|s| ctx.has(s))
            })
            .map(|mut t| {
                if let Some(o) = t.as_object_mut() {
                    if structured {
                        if let Some(p) = o
                            .get_mut("outputSchema")
                            .and_then(|s| s["properties"].as_object_mut())
                        {
                            p.insert(
                                "text".into(),
                                json!({"type": "string", "description": "The compact text rendering (the content block)."}),
                            );
                        }
                    } else {
                        o.remove("outputSchema");
                    }
                }
                t
            })
            .collect(),
    )
}

/// The `tools/call` result for a successful call: `text` as the content block; with
/// `structured`, also `s` (plus `text`) as structuredContent.
pub fn tool_result(mut s: Value, text: String, structured: bool) -> Value {
    if !structured {
        return json!({"content": [{"type": "text", "text": text}], "isError": false});
    }
    if let Some(o) = s.as_object_mut() {
        o.insert("text".into(), json!(text));
    } else {
        s = json!({"result": s, "text": text});
    }
    json!({"content": [{"type": "text", "text": text}], "structuredContent": s, "isError": false})
}

/// Tools whose repo defaults to the caller's checkout.
const REPO_TOOLS: [&str; 6] = [
    "code_search",
    "symbol_lookup",
    "explain_symbol",
    "read_file",
    "grep",
    "outline",
];

fn call_memory(cfg: &Cfg, ctx: &Ctx, auth: &str, route: &str, a: &Value) -> Result<Value, String> {
    let mut req = ureq::post(&format!("{}/{route}", cfg.memoryd)).header("Authorization", auth);
    if let Some(r) = &ctx.run_id {
        req = req.header("X-Muninn-Run-Id", r);
    }
    match req
        .config()
        .http_status_as_error(false)
        .build()
        .send_json(a)
    {
        Ok(mut r) => {
            let st = r.status().as_u16();
            let body: Value = r.body_mut().read_json().map_err(|e| e.to_string())?;
            if st >= 400 {
                Err(body["error"]
                    .as_str()
                    .unwrap_or("memoryd error")
                    .to_string())
            } else {
                Ok(body)
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Longest indexd call (search has its own 15 s limit; LLM expansion adds a little).
const HTTP_TIMEOUT: Duration = Duration::from_secs(25);

/// One HTTP agent for indexd calls: connect and overall timeouts, statuses returned as values.
fn http() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .timeout_connect(Some(Duration::from_secs(3)))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

/// The route of a URL, for messages ("/search").
fn route_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |x| x.1);
    let path = rest.find('/').map_or("/", |i| &rest[i..]);
    path.split('?').next().unwrap_or(path)
}

/// The message for an indexd that cannot be reached, with what to check.
pub fn unreachable_msg(url: &str, e: &str) -> String {
    let base = url.find(route_of(url)).map_or(url, |i| &url[..i]);
    format!(
        "indexd unreachable at {base} ({e}). Is muninn-indexd running? Check with `muninn status` or `systemctl --user status muninn-indexd` on the index host; retry in a minute if it is starting."
    )
}

/// The message for an indexd error status, with a hint for the common ones.
pub fn status_msg(url: &str, st: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(String::from))
        .unwrap_or_else(|| clip(body.trim(), 300));
    let hint = match st {
        401 | 403 => " (muninn-mcp's MUNINN_INDEXD_TOKEN does not match indexd's)",
        503 => " (indexd is starting or has no database; retry shortly)",
        _ => "",
    };
    format!("indexd {} answered {st}: {detail}{hint}", route_of(url))
}

/// GET returning (status, body text); non-2xx statuses are returned, not errors.
fn get_text(url: &str) -> Result<(u16, String), String> {
    get_text_as(url, None)
}

/// `get_text` naming the caller in `X-Muninn-Client` (indexd logs it with each search).
fn get_text_as(url: &str, client: Option<&str>) -> Result<(u16, String), String> {
    get_text_headers(url, client, &[]).map(|(st, body, _)| (st, body))
}

/// `get_text_as` that also returns the values of the response headers named in `want`.
fn get_text_headers(
    url: &str,
    client: Option<&str>,
    want: &[&str],
) -> Result<(u16, String, Vec<Option<String>>), String> {
    let mut req = http().get(url).header(
        "User-Agent",
        concat!("muninn-mcp/", env!("CARGO_PKG_VERSION")),
    );
    if let Ok(token) = std::env::var("MUNINN_INDEXD_TOKEN") {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    if let Some(c) = client.filter(|c| !c.is_empty()) {
        req = req.header("X-Muninn-Client", c);
    }
    let mut r = req
        .call()
        .map_err(|e| unreachable_msg(url, &e.to_string()))?;
    let st = r.status().as_u16();
    let hs = want
        .iter()
        .map(|h| {
            r.headers()
                .get(*h)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        })
        .collect();
    let body = r
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("indexd {}: reading the reply: {e}", route_of(url)))?;
    Ok((st, body, hs))
}

/// GET a JSON body; a status of 400 or more is an error with indexd's message.
fn get_json(url: &str) -> Result<Value, String> {
    get_json_as(url, None)
}

fn get_json_as(url: &str, client: Option<&str>) -> Result<Value, String> {
    let (st, body) = get_text_as(url, client)?;
    if st >= 400 {
        return Err(status_msg(url, st, &body));
    }
    serde_json::from_str(&body).map_err(|e| format!("indexd {}: bad JSON ({e})", route_of(url)))
}

/// How long the /repos + /readyz view is reused.
const STATE_TTL: Duration = Duration::from_secs(10);

/// indexd's repos and ingest state, cached for STATE_TTL (failures for 2 s). When it expires
/// one call refreshes it while concurrent calls keep using the previous state: every tool call
/// (outline and read_file included) goes through here, and each used to fetch /repos itself
/// once the cache expired, so a burst of sessions queued behind indexd's /repos builds.
fn repo_state(cfg: &Cfg) -> Arc<RepoState> {
    static C: muninn_core::flight::Refreshing<String, Arc<RepoState>> =
        muninn_core::flight::Refreshing::new();
    C.get(&cfg.indexd, || {
        let repos = get_json(&format!("{}/repos", cfg.indexd)).ok();
        // /readyz answers 503 while nothing is loaded; its body is still the state.
        let ready = get_text(&format!("{}/readyz", cfg.indexd))
            .ok()
            .and_then(|(_, b)| serde_json::from_str::<Value>(&b).ok());
        let st = Arc::new(context::parse_state(repos.as_ref(), ready.as_ref()));
        let ttl = if st.ok {
            STATE_TTL
        } else {
            Duration::from_secs(2)
        };
        (st, ttl)
    })
}

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// The repo of a call and the note to show when it was defaulted.
fn scope_for(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<(Scope, Arc<RepoState>), String> {
    let st = repo_state(cfg);
    let sc = context::resolve(a["repo"].as_str(), &caller.with_args(a), &st)?;
    Ok((sc, st))
}

fn default_note(sc: &Scope) -> Option<String> {
    match sc {
        Scope::Repo { name, why } if *why != "argument" => Some(format!(
            "repo defaulted to {name} from your {why}; pass repo=\"*\" for every repo"
        )),
        _ => None,
    }
}

pub const READ_MAX_LINES: usize = 400;

/// Numbers lines `start..=end` (1-based, clamped to the file, at most READ_MAX_LINES) as
/// `{n:>5} | line`. Returns (text, start, end, total, truncated).
pub fn number_lines(
    text: &str,
    start: Option<usize>,
    end: Option<usize>,
) -> Result<(String, usize, usize, usize, bool), String> {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let s = start.unwrap_or(1).max(1);
    if total == 0 {
        return Ok((String::new(), 1, 0, 0, false));
    }
    if s > total {
        return Err(format!(
            "start_line {s} is past the end of the file ({total} lines)"
        ));
    }
    let want = end.unwrap_or(total).min(total);
    if want < s {
        return Err(format!("end_line {want} is before start_line {s}"));
    }
    let e = want.min(s + READ_MAX_LINES - 1);
    let mut out = String::new();
    for (i, l) in lines[s - 1..e].iter().enumerate() {
        out += &format!("{:>5} | {l}\n", s + i);
    }
    Ok((out, s, e, total, e < want))
}

fn call_read_file(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<(Value, String), String> {
    let (sc, _) = scope_for(cfg, a, caller)?;
    let repo = sc.repo().map(String::from).ok_or(
        "repo is required: no default repo for this caller (pass repo, or cwd inside a checkout); list_repos shows the names",
    )?;
    let repo = repo.as_str();
    let path = a["path"].as_str().ok_or("path is required")?;
    let given = a["branch"].as_str().filter(|b| !b.is_empty());
    let line = |k: &str| a[k].as_u64().map(|n| n as usize);
    // No branch: indexd reads the repo's default branch (its mirror's HEAD) and names it in
    // x-muninn-branch; "live" reads the working-tree text of the live overlay.
    let mut url = format!("{}/file?repo={}&path={}", cfg.indexd, enc(repo), enc(path));
    if let Some(b) = given {
        url += &format!("&branch={}", enc(b));
    }
    let (st, body, hs) = get_text_headers(&url, None, &["x-muninn-branch", "x-muninn-note"])?;
    let branch = hs[0]
        .clone()
        .or_else(|| given.map(String::from))
        .unwrap_or_else(|| "HEAD".into());
    let file_note = hs[1].clone();
    match st {
        200 => {}
        404 if serde_json::from_str::<Value>(&body).is_ok_and(|v| {
            v["branches"].is_array()
                || v["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("working tree"))
        }) =>
        {
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            let mut m = format!("not found: {}", v["error"].as_str().unwrap_or(""));
            if let Some(bs) = v["branches"].as_array() {
                let names: Vec<&str> = bs.iter().filter_map(|b| b.as_str()).collect();
                m += &format!("; branches: {}", names.join(", "));
            }
            return Err(m);
        }
        404 => {
            // Say what was meant: the branch list when the branch is wrong, else the nearest paths.
            let mut url = format!("{}/paths?repo={}&near={}", cfg.indexd, enc(repo), enc(path));
            if let Some(b) = given {
                url += &format!("&branch={}", enc(b));
            }
            let hint = match get_text(&url) {
                Ok((200, b)) => {
                    let v: Value = serde_json::from_str(&b).unwrap_or_default();
                    let near: Vec<&str> = v["paths"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p.as_str())
                        .collect();
                    if near.is_empty() {
                        String::new()
                    } else {
                        format!("; did you mean {}?", near.join(", "))
                    }
                }
                Ok((_, b)) => serde_json::from_str::<Value>(&b)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(|e| format!("; {e}")))
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            return Err(format!("not found: {repo}:{path} at {branch}{hint}"));
        }
        _ => return Err(status_msg("/file", st, &body)),
    }
    let (text, s, e, total, truncated) = number_lines(&body, line("start_line"), line("end_line"))?;
    let mut out = format!("{repo}:{path}@{branch} lines {s}-{e} of {total}\n");
    if let Some(n) = &file_note {
        out += &format!("note: {n}\n");
    }
    out += &text;
    if truncated {
        out += &format!(
            "[truncated at {READ_MAX_LINES} lines; continue with start_line={}]\n",
            e + 1
        );
    }
    let mut sc = json!({"repo": repo, "path": path, "branch": branch, "start_line": s, "end_line": e,
        "total_lines": total, "truncated": truncated});
    if let Some(n) = file_note {
        sc["note"] = json!(n);
    }
    Ok((sc, out))
}

/// Definitions by name from the tree-sitter chunk symbols (indexd /symbols/chunk).
fn chunk_defs(
    cfg: &Cfg,
    name: &str,
    repo: Option<&str>,
    prefix: bool,
    limit: u64,
) -> Result<Value, String> {
    let mut url = format!(
        "{}/symbols/chunk?name={}&limit={}",
        cfg.indexd,
        enc(name),
        limit.clamp(1, 200)
    );
    if let Some(r) = repo {
        url += &format!("&repo={}", enc(r));
    }
    if prefix {
        url += "&prefix=true";
    }
    get_json(&url)
}

fn symbol_url(cfg: &Cfg, a: &Value, name: &str, repo: Option<&str>) -> String {
    let mut url = format!(
        "{}/symbol?name={}&kind={}",
        cfg.indexd,
        enc(name),
        a["kind"].as_str().unwrap_or("def")
    );
    if let Some(r) = repo {
        url += &format!("&repo={}", enc(r));
    }
    if let Some(l) = a["limit"].as_u64() {
        url += &format!("&limit={}", l.clamp(1, 200));
    }
    if a["group_by_file"].as_bool() == Some(true) {
        url += "&group_by_file=true";
    }
    url
}

fn checked(v: Value) -> Result<Value, String> {
    match v["error"].as_str() {
        Some(e) => Err(e.to_string()),
        None => Ok(v),
    }
}

fn call_symbol(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<(Value, String), String> {
    let name = a["name"].as_str().ok_or("name is required")?;
    let kind = a["kind"].as_str().unwrap_or("def");
    if !matches!(kind, "def" | "refs" | "callers" | "callees") {
        return Err(format!(
            "kind must be def, refs, callers or callees, not {kind:?}"
        ));
    }
    let (sc, _) = scope_for(cfg, a, caller)?;
    // Only definitions default to the caller's repo: refs and callers of a definition found
    // elsewhere would otherwise be cut to this repo.
    let repo = match (&sc, kind) {
        (
            Scope::Repo {
                why: "argument",
                name,
            },
            _,
        ) => Some(name.clone()),
        (Scope::Repo { name, .. }, "def") => Some(name.clone()),
        _ => None,
    };
    let limit = a["limit"].as_u64().unwrap_or(50);
    let mut note = None;
    let mut v = if kind == "def" && a["source"].as_str() == Some("chunks") {
        chunk_defs(
            cfg,
            name,
            repo.as_deref(),
            a["prefix"].as_bool() == Some(true),
            limit,
        )?
    } else {
        let mut v = checked(get_json(&symbol_url(cfg, a, name, repo.as_deref()))?)?;
        let empty = |v: &Value| v["definitions"].as_array().is_none_or(|d| d.is_empty());
        if empty(&v) && sc.defaulted() && repo.is_some() {
            v = checked(get_json(&symbol_url(cfg, a, name, None))?)?;
            note = Some(format!(
                "no definition in {} (your checkout); these are from every repo",
                sc.repo().unwrap_or("")
            ));
        }
        if kind == "def" && empty(&v) {
            // SCIP had nothing: the chunk symbols, which also bring nearest-name suggestions.
            if let Ok(c) = chunk_defs(cfg, name, repo.as_deref(), false, limit) {
                v["definitions"] = c["definitions"].clone();
                v["suggestions"] = c["suggestions"].clone();
                if !empty(&v) {
                    v["source"] = json!("tree-sitter");
                }
            }
            if empty(&v) {
                // Neither SCIP nor the chunks know the name: no source to name.
                v["source"] = json!("none");
            }
        }
        v
    };
    v["kind"] = json!(kind);
    v["query"] = json!(name);
    if note.is_none() && repo.is_some() {
        note = default_note(&sc);
    }
    if let Some(n) = note {
        v["note"] = json!(n);
    }
    if kind == "def" && v["definitions"].as_array().is_none_or(|d| d.is_empty()) {
        v["next"] = json!([{"tool": "code_search", "args": {"query": name, "mode": "lexical"},
            "why": "the name as text, in case it is not a definition the index knows"}]);
    } else if kind == "def" {
        let d = &v["definitions"][0];
        v["next"] = json!([{"tool": "explain_symbol", "args": {"name": name, "repo": d["repo"]},
            "why": "code, references and callers in one call"}]);
    }
    let t = render::symbol(&v);
    Ok((v, t))
}

fn explain_tool(ro: &Value) -> Value {
    let side = json!({"type": "object", "properties": {"distinct": {"type": "integer"}, "call_sites": {"type": "integer"},
        "top": {"type": "array", "items": {"type": "object", "properties": {"symbol": {"type": "string"}, "name": {"type": "string"},
            "kind": {"type": ["string", "null"]}, "path": {"type": ["string", "null"]}, "start_line": {"type": ["integer", "null"]},
            "external": {"type": "boolean"}, "calls": {"type": "integer"}, "first_call": {"type": "object"}}}}}});
    let def = json!({"type": "object", "properties": {
                "repo": {"type": "string"}, "symbol": {"type": "string"}, "name": {"type": "string"}, "kind": {"type": "string"},
                "path": {"type": "string"}, "start_line": {"type": "integer"}, "end_line": {"type": "integer"},
                "doc": {"type": ["string", "null"]}, "code": {"type": "string"}, "code_start": {"type": "integer"},
                "code_end": {"type": "integer"}, "code_truncated": {"type": "boolean"}, "commit": {"type": ["string", "null"]},
                "stale": {"type": "boolean"},
                "references": {"type": "object", "properties": {"count": {"type": "integer"}, "file_count": {"type": "integer"},
                    "files": {"type": "array", "items": {"type": "object", "properties": {"path": {"type": "string"},
                        "count": {"type": "integer"}, "first_line": {"type": "integer"}}}}}},
                "callers": side, "callees": side,
                "next": {"type": "array", "items": {"type": "object", "properties": {"tool": {"type": "string"},
                    "why": {"type": "string"}, "args": {"type": "object"}}}}}});
    json!({"name": "explain_symbol", "title": "Explain symbol",
        "description": "Everything about a function, method, type or module in ONE call: its definition(s) with doc and code (up to 80 lines), how many references and which files use it most, and its top callers and callees grouped by symbol with counts. Use it first whenever you know (or have just found) a symbol name and want to understand it, judge the impact of changing it, or find who calls it; it replaces a def + refs + callers + callees + read_file sequence. Each definition has `next`: exact arguments for read_file / symbol_lookup when you need more (rest of a long body, every referencing file, all callers). name is a plain name (case-insensitive) or a full SCIP symbol from a previous result; if several definitions share the name, the first 5 are expanded (functions and types first) and the rest listed in other_definitions, so pass repo or a full symbol to pick one. source=scip has the graph; source=tree-sitter (repo without a SCIP index, e.g. Swift) has definitions and code only, so use code_search mode=lexical for usages. stale=true means the graph was indexed at an older commit: line numbers are that commit's and next.read_file pins it.",
        "inputSchema": {"type": "object", "required": ["name"], "properties": {
            "name": {"type": "string", "description": "Symbol name (e.g. symbol_lookup, PgStore) or full SCIP symbol."},
            "repo": {"type": "string", "description": "Restrict to one repo (see list_repos). Defaults to the caller's checkout, falling back to every repo when it has no definition; \"*\" means every repo."},
            "cwd": {"type": "string", "description": CWD_DESC},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Top callers and callees per definition."}}},
        "outputSchema": {"type": "object", "required": ["query", "source", "definitions"], "properties": {
            "query": {"type": "string"}, "source": {"type": "string", "enum": ["scip", "tree-sitter", "none"]},
            "note": {"type": "string"}, "total_definitions": {"type": "integer"}, "other_definitions": {"type": "array"},
            "definitions": {"type": "array", "items": def}}},
        "annotations": ro})
}

fn call_explain(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<Value, String> {
    let name = a["name"].as_str().ok_or("name is required")?;
    let (sc, _) = scope_for(cfg, a, caller)?;
    let url = |repo: Option<&str>| {
        let mut url = format!("{}/symbol/explain?name={}", cfg.indexd, enc(name));
        if let Some(r) = repo {
            url += &format!("&repo={}", enc(r));
        }
        if let Some(l) = a["limit"].as_u64() {
            url += &format!("&limit={}", l.clamp(1, 50));
        }
        url
    };
    let empty = |v: &Value| v["definitions"].as_array().is_none_or(|d| d.is_empty());
    let mut v = checked(get_json(&url(sc.repo()))?)?;
    let mut note = default_note(&sc);
    if empty(&v) && sc.defaulted() {
        v = checked(get_json(&url(None))?)?;
        note = Some(format!(
            "no definition in {} (your checkout); these are from every repo",
            sc.repo().unwrap_or("")
        ));
    }
    // indexd's explain already suggests names when it can; otherwise ask the chunk symbols.
    if empty(&v) && v["suggestions"].as_array().is_none_or(|s| s.is_empty()) {
        let c = chunk_defs(cfg, name, None, false, 5).unwrap_or_default();
        let sugg: Vec<&str> = c["suggestions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str())
            .collect();
        if !sugg.is_empty() {
            let extra = format!("did you mean {}?", sugg.join(", "));
            note = Some(match note {
                Some(n) => format!("{n}; {extra}"),
                None => extra,
            });
            v["suggestions"] = json!(sugg);
        }
    }
    if let Some(n) = note {
        let prev = v["note"].as_str().map(String::from);
        v["note"] = json!(match prev {
            Some(p) => format!("{p}; {n}"),
            None => n,
        });
    }
    Ok(v)
}

/// Plain-text view of an explain_symbol result: one block per definition with numbered code,
/// reference files, grouped callers/callees and the next calls to make.
pub fn render_explain(v: &Value) -> String {
    let s = |x: &Value| x.as_str().unwrap_or("").to_string();
    let n = |x: &Value| x.as_i64().unwrap_or(0);
    let defs = v["definitions"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "explain_symbol {} [source: {}] {} definition(s), {} expanded\n",
        s(&v["query"]),
        s(&v["source"]),
        n(&v["total_definitions"]),
        defs.len()
    );
    if let Some(note) = v["note"].as_str() {
        out += &format!("note: {note}\n");
    }
    for d in &defs {
        out += &format!(
            "\n## {} {}  {}:{}:{}-{}\nsymbol: {}\n",
            s(&d["kind"]),
            s(&d["name"]),
            s(&d["repo"]),
            s(&d["path"]),
            n(&d["start_line"]),
            n(&d["end_line"]),
            s(&d["symbol"])
        );
        if let Some(c) = d["commit"].as_str() {
            let short: String = c.chars().take(10).collect();
            out += &format!("indexed at {short}");
            if d["stale"].as_bool() == Some(true) {
                out += " (stale: the branch has moved on; lines are the indexed commit's)";
            }
            out += "\n";
        }
        if let Some(doc) = d["doc"].as_str().filter(|x| !x.is_empty()) {
            out += &format!("doc: {}\n", clip(doc, 600));
        }
        if let Some(code) = d["code"].as_str() {
            let first = d["code_start"].as_u64().unwrap_or(1) as usize;
            for (i, l) in code.lines().enumerate() {
                out += &format!("{:>5} | {l}\n", first + i);
            }
            if d["code_truncated"].as_bool() == Some(true) {
                out += &format!("[code truncated at line {}]\n", n(&d["code_end"]));
            }
        }
        let r = &d["references"];
        if r.is_object() {
            let files: Vec<String> = r["files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    format!(
                        "{} ({}, first L{})",
                        s(&f["path"]),
                        n(&f["count"]),
                        n(&f["first_line"])
                    )
                })
                .collect();
            out += &format!(
                "references: {} in {} file(s){}{}\n",
                n(&r["count"]),
                n(&r["file_count"]),
                if files.is_empty() { "" } else { ": " },
                files.join(", ")
            );
        }
        for side in ["callers", "callees"] {
            let g = &d[side];
            if !g.is_object() {
                continue;
            }
            out += &format!(
                "{side}: {} distinct, {} call site(s)\n",
                n(&g["distinct"]),
                n(&g["call_sites"])
            );
            for t in g["top"].as_array().into_iter().flatten() {
                let at = if t["external"].as_bool() == Some(true) {
                    "external".to_string()
                } else {
                    format!(
                        "{} {}:{}",
                        s(&t["kind"]),
                        s(&t["path"]),
                        n(&t["start_line"])
                    )
                };
                out += &format!(
                    "  {} [{at}] x{} (first call {}:{})\n",
                    s(&t["name"]),
                    n(&t["calls"]),
                    s(&t["first_call"]["path"]),
                    n(&t["first_call"]["line"])
                );
            }
        }
        for h in d["next"].as_array().into_iter().flatten() {
            out += &format!("next: {} {} ({})\n", s(&h["tool"]), h["args"], s(&h["why"]));
        }
    }
    let others = v["other_definitions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !others.is_empty() {
        out += "\nother definitions:\n";
        for o in &others {
            out += &format!(
                "  {} {} {}:{}:{}  symbol: {}\n",
                s(&o["kind"]),
                s(&o["name"]),
                s(&o["repo"]),
                s(&o["path"]),
                n(&o["start_line"]),
                s(&o["symbol"])
            );
        }
    }
    out
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Normalised (title, snippet, ref) rows per source, rank order.
type Rows = Vec<(String, String, String)>;

pub fn fuse(per_source: Vec<(&str, Rows)>, k: usize) -> Vec<Value> {
    let mut out: Vec<(f64, Value)> = Vec::new();
    for (src, rows) in per_source {
        for (rank, (title, snippet, r)) in rows.into_iter().enumerate() {
            out.push((
                1.0 / (60.0 + rank as f64 + 1.0),
                json!({"source": src, "title": title, "snippet": snippet, "ref": r}),
            ));
        }
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out.into_iter()
        .take(k)
        .map(|(s, mut v)| {
            v["score"] = json!(s);
            v
        })
        .collect()
}

fn call_search_all(cfg: &Cfg, ctx: &Ctx, auth: &str, a: &Value) -> Result<Value, String> {
    let q = a["query"].as_str().ok_or("query is required")?;
    let k = a["k"].as_u64().unwrap_or(10).clamp(1, 30) as usize;
    let want: Vec<&str> = match a["sources"].as_array() {
        Some(l) if !l.is_empty() => l.iter().filter_map(|x| x.as_str()).collect(),
        _ => vec!["code", "symbol", "memory"],
    };
    let mem = ctx.has("memory:read");
    let mut errors = serde_json::Map::new();
    let results: Vec<(&str, Result<Rows, String>)> = std::thread::scope(|sc| {
        let mut hs = Vec::new();
        for src in ["code", "symbol", "memory"] {
            if !want.contains(&src) || (src == "memory" && !mem) {
                continue;
            }
            hs.push((
                src,
                sc.spawn(move || -> Result<Rows, String> {
                    match src {
                        "code" => {
                            let v = call_search(
                                cfg,
                                &json!({"query": q, "k": k}),
                                &format!("mcp:{}:search_all", ctx.actor),
                            )?;
                            Ok(v["hits"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|h| {
                                    (
                                        format!(
                                            "{} {}",
                                            h["path"].as_str().unwrap_or(""),
                                            h["symbol"].as_str().unwrap_or("")
                                        )
                                        .trim()
                                        .to_string(),
                                        clip(h["snippet"].as_str().unwrap_or(""), 300),
                                        format!(
                                            "{}:{}#L{}-{}",
                                            h["repo"].as_str().unwrap_or(""),
                                            h["path"].as_str().unwrap_or(""),
                                            h["start_line"],
                                            h["end_line"]
                                        ),
                                    )
                                })
                                .collect())
                        }
                        "symbol" => {
                            let v = get_json(&format!(
                                "{}/symbol?q={}&limit={k}",
                                cfg.indexd,
                                urlencoding::encode(q)
                            ))?;
                            Ok(v["hits"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|h| {
                                    (
                                        format!(
                                            "{} {}",
                                            h["kind"].as_str().unwrap_or(""),
                                            h["name"].as_str().unwrap_or("")
                                        ),
                                        String::new(),
                                        format!(
                                            "{}:{}#L{}-{}",
                                            h["repo"].as_str().unwrap_or(""),
                                            h["path"].as_str().unwrap_or(""),
                                            h["start_line"],
                                            h["end_line"]
                                        ),
                                    )
                                })
                                .collect())
                        }
                        "memory" => {
                            let v = call_memory(
                                cfg,
                                ctx,
                                auth,
                                "recall",
                                &json!({"query": q, "k": k}),
                            )?;
                            Ok(v["hits"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|h| {
                                    (
                                        format!(
                                            "{} ({})",
                                            h["type"].as_str().unwrap_or(""),
                                            h["scope"].as_str().unwrap_or("")
                                        ),
                                        clip(h["text"].as_str().unwrap_or(""), 300),
                                        format!("memory:{}", h["id"].as_str().unwrap_or("")),
                                    )
                                })
                                .collect())
                        }
                        _ => Ok(Vec::new()),
                    }
                }),
            ));
        }
        hs.into_iter()
            .map(|(s, h)| (s, h.join().unwrap_or_else(|_| Err("panic".into()))))
            .collect()
    });
    let mut per = Vec::new();
    for (s, r) in results {
        match r {
            Ok(rows) => per.push((s, rows)),
            Err(e) => {
                errors.insert(s.into(), json!(e));
            }
        }
    }
    Ok(json!({"results": fuse(per, k), "errors": errors}))
}

fn call_search(cfg: &Cfg, a: &Value, client: &str) -> Result<Value, String> {
    let q = a["query"].as_str().ok_or("query is required")?;
    let mut url = format!("{}/search?q={}", cfg.indexd, urlencoding::encode(q));
    for (k, p) in [
        ("repo", "repo"),
        ("branch", "branch"),
        ("mode", "mode"),
        ("path", "path"),
        ("kind", "kind"),
        ("expand", "expand"),
        ("exclude", "exclude"),
    ] {
        if let Some(v) = a[k].as_str() {
            url += &format!("&{p}={}", urlencoding::encode(v));
        }
    }
    if let Some(k) = a["k"].as_u64() {
        url += &format!("&k={}", k.clamp(1, 50));
    }
    if let Some(c) = a["context"].as_u64() {
        url += &format!("&context={}", c.min(50));
    }
    get_json_as(&url, Some(client))
}

/// Adds per-hit stale/indexing/embed_pending flags and a repo_status map for the repos with
/// something to report.
pub fn decorate_hits(v: &mut Value, st: &RepoState) {
    let mut status = serde_json::Map::new();
    for h in v["hits"].as_array_mut().into_iter().flatten() {
        let repo = h["repo"].as_str().unwrap_or("").to_string();
        let branch = h["branch"]
            .as_str()
            .filter(|b| *b != "live")
            .map(String::from);
        h["stale"] = json!(branch.is_some() && st.stale(&repo, branch.as_deref()));
        h["indexing"] = json!(st.indexing(&repo));
        h["embed_pending"] = json!(st.embed_pending(&repo).is_some_and(|n| n > 0));
        let s = st.status(&repo);
        if s.as_object().is_some_and(|o| !o.is_empty()) {
            status.insert(repo, s);
        }
    }
    if !status.is_empty() {
        v["repo_status"] = Value::Object(status);
    }
}

fn call_code_search(
    cfg: &Cfg,
    a: &Value,
    caller: &Caller,
    client: &str,
) -> Result<(Value, String), String> {
    let q = a["query"].as_str().ok_or("query is required")?;
    let (sc, st) = scope_for(cfg, a, caller)?;
    let mut args = a.clone();
    match sc.search_param() {
        Some(r) => args["repo"] = json!(r),
        None => {
            if let Some(o) = args.as_object_mut() {
                o.remove("repo");
            }
        }
    }
    let mut v = call_search(cfg, &args, client)?;
    let mut note = default_note(&sc);
    let mut scope_repo = sc.search_param();
    if sc.defaulted() && v["hits"].as_array().is_none_or(|h| h.is_empty()) {
        if let Some(o) = args.as_object_mut() {
            o.remove("repo");
        }
        v = call_search(cfg, &args, client)?;
        note = Some(format!(
            "no hits in {} (your {}); these are from every repo",
            sc.repo().unwrap_or(""),
            match &sc {
                Scope::Repo { why, .. } => *why,
                _ => "",
            }
        ));
        scope_repo = None;
    }
    if let Some(e) = v["error"].as_str() {
        return Err(format!("indexd /search: {e}"));
    }
    v["query"] = json!(q);
    v["mode"] = json!(a["mode"].as_str().unwrap_or("hybrid"));
    v["scope"] = json!({"repo": scope_repo, "defaulted": sc.defaulted()});
    if let Some(n) = note {
        v["note"] = json!(n);
    }
    decorate_hits(&mut v, &st);
    v["next"] = render::search_next(&v);
    let t = render::search(&v, &st, a["context"].as_u64().is_some());
    Ok((v, t))
}

fn call_grep(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<(Value, String), String> {
    let pattern = a["pattern"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("pattern is required")?;
    let (sc, st) = scope_for(cfg, a, caller)?;
    let repo = sc.repo().ok_or(
        "grep needs one repo: pass repo (list_repos shows the names) or cwd inside a checkout; for every repo use code_search mode=lexical",
    )?;
    let mut url = format!(
        "{}/grep?repo={}&pattern={}",
        cfg.indexd,
        enc(repo),
        enc(pattern)
    );
    for k in ["branch", "path"] {
        if let Some(x) = a[k].as_str().filter(|x| !x.is_empty()) {
            url += &format!("&{k}={}", enc(x));
        }
    }
    for k in ["ignore_case", "fixed"] {
        if a[k].as_bool() == Some(true) {
            url += &format!("&{k}=true");
        }
    }
    if let Some(m) = a["max"].as_u64() {
        url += &format!("&max={}", m.clamp(1, 1000));
    }
    let mut v = get_json(&url)?;
    if let Some(n) = default_note(&sc) {
        v["note"] = json!(n);
    }
    let s = st.status(repo);
    if s.as_object().is_some_and(|o| !o.is_empty()) {
        v["repo_status"] = s;
    }
    v["next"] = render::grep_next(&v);
    let mut t = render::grep(&v, &st);
    if let Some(n) = v["note"].as_str() {
        t = format!("note: {n}\n{t}");
    }
    Ok((v, t))
}

fn call_outline(cfg: &Cfg, a: &Value, caller: &Caller) -> Result<(Value, String), String> {
    let path = a["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("path is required")?;
    let (sc, _) = scope_for(cfg, a, caller)?;
    let repo = sc.repo().ok_or(
        "outline needs a repo: pass repo (list_repos shows the names) or cwd inside a checkout",
    )?;
    let mut url = format!(
        "{}/outline?repo={}&path={}",
        cfg.indexd,
        enc(repo),
        enc(path)
    );
    if let Some(b) = a["branch"].as_str().filter(|b| !b.is_empty()) {
        url += &format!("&branch={}", enc(b));
    }
    let (st, body) = get_text(&url)?;
    let mut v: Value = serde_json::from_str(&body).unwrap_or_default();
    if st == 404 {
        let near: Vec<&str> = v["suggestions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str())
            .collect();
        let mut m = v["error"].as_str().unwrap_or("not found").to_string();
        if !near.is_empty() {
            m += &format!("; did you mean {}?", near.join(", "));
        }
        return Err(m);
    }
    if st >= 400 {
        return Err(status_msg(&url, st, &body));
    }
    if let Some(x) = v["symbols"].as_array().and_then(|s| s.first()) {
        v["next"] = json!([{"tool": "read_file", "args": {"repo": repo, "path": path, "branch": v["branch"],
            "start_line": x["start_line"], "end_line": x["end_line"]}, "why": "the first item; pick any range above"}]);
    }
    let t = render::outline(&v);
    Ok((v, t))
}

fn call_list_repos(cfg: &Cfg) -> Result<(Value, String), String> {
    let mut v = get_json(&format!("{}/repos", cfg.indexd))?;
    let st = repo_state(cfg);
    for r in v["repos"].as_array_mut().into_iter().flatten() {
        let name = r["name"]
            .as_str()
            .or(r["repo"].as_str())
            .unwrap_or("")
            .to_string();
        let s = st.status(&name);
        if s.as_object().is_some_and(|o| !o.is_empty()) {
            r["status"] = s;
        }
    }
    let t = render::repos(&v, &st);
    Ok((v, t))
}

/// The tool closest to an unknown name, for the error.
fn unknown_tool(name: &str) -> String {
    let names: Vec<String> = all_tools()
        .iter()
        .filter_map(|t| t["name"].as_str().map(String::from))
        .collect();
    let near = context::nearest(names.iter().map(String::as_str), name, 2);
    if near.is_empty() {
        format!("unknown tool {name:?}; tools: {}", names.join(", "))
    } else {
        format!("unknown tool {name:?}; did you mean {}?", near.join(", "))
    }
}

/// `handle_with` for a caller that sent no repo context.
pub fn handle(cfg: &Cfg, ctx: &Ctx, auth: &str, req: &Value) -> Option<Value> {
    handle_with(cfg, ctx, auth, req, &Caller::default())
}

/// One JSON-RPC request. `caller` is the repo context from the request headers.
pub fn handle_with(
    cfg: &Cfg,
    ctx: &Ctx,
    auth: &str,
    req: &Value,
    caller: &Caller,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let ok = |r: Value| Some(json!({"jsonrpc": "2.0", "id": id, "result": r}));
    let err = |c: i64, m: &str| {
        Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": c, "message": m}}))
    };
    id.as_ref()?; // notifications get no response body
    match req["method"].as_str().unwrap_or("") {
        "initialize" => ok(
            json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "muninn-mcp", "version": env!("CARGO_PKG_VERSION")}}),
        ),
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": tools(ctx)})),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let Some(need) = required_scope(name) else {
                return err(-32602, &unknown_tool(name));
            };
            if !ctx.has(need) {
                return ok(
                    json!({"content": [{"type": "text", "text": format!("forbidden: {need} required")}], "isError": true}),
                );
            }
            let args = &req["params"]["arguments"];
            let res = match name {
                "read_file" => call_read_file(cfg, args, caller).map(|(v, t)| (v, Some(t))),
                "list_repos" => call_list_repos(cfg).map(|(v, t)| (v, Some(t))),
                "code_search" => {
                    let client = match caller.agent.as_deref() {
                        Some(a) => format!("mcp:{} ({a})", ctx.actor),
                        None => format!("mcp:{}", ctx.actor),
                    };
                    call_code_search(cfg, args, caller, &client).map(|(v, t)| (v, Some(t)))
                }
                "grep" => call_grep(cfg, args, caller).map(|(v, t)| (v, Some(t))),
                "outline" => call_outline(cfg, args, caller).map(|(v, t)| (v, Some(t))),
                "symbol_lookup" => call_symbol(cfg, args, caller).map(|(v, t)| (v, Some(t))),
                "explain_symbol" => call_explain(cfg, args, caller).map(|v| {
                    let t = render_explain(&v);
                    (v, Some(t))
                }),
                "search_all" => call_search_all(cfg, ctx, auth, args).map(|v| {
                    let t = render::search_all(&v);
                    (v, Some(t))
                }),
                _ => {
                    let route = MEM_TOOLS.iter().find(|t| t.0 == name).unwrap().2;
                    call_memory(cfg, ctx, auth, route, args).map(|v| {
                        let t = match name {
                            "recall" => render::recall(&v),
                            _ => render::memory_write(name, &v),
                        };
                        (v, Some(t))
                    })
                }
            };
            match res {
                Ok((mut s, text)) => {
                    let mut text = text.unwrap_or_else(|| s.to_string());
                    if REPO_TOOLS.contains(&name)
                        && let Some(n) =
                            context::ignored_header_note(caller, args, &repo_state(cfg))
                    {
                        text = format!("note: {n}\n{text}");
                        if let Some(o) = s.as_object_mut() {
                            o.insert("header_note".into(), json!(n));
                        }
                    }
                    ok(tool_result(s, text, structured_output()))
                }
                Err(e) => ok(json!({"content": [{"type": "text", "text": e}], "isError": true})),
            }
        }
        _ => err(-32601, "method not found"),
    }
}

/// The caller of one request: a tokens-file identity, the legacy MUNINN_MCP_TOKEN (index:read) or,
/// only with MUNINN_MCP_ANONYMOUS=1, an anonymous index:read caller.
pub fn resolve_ctx(cfg: &Cfg, auth: &str, run: Option<String>) -> Option<Ctx> {
    if !cfg.tokens.0.is_empty() {
        cfg.tokens.resolve(Some(auth), run)
    } else if let Some(t) = &cfg.token {
        muninn_core::auth::bearer(auth)
            .is_some_and(|g| muninn_core::auth::token_matches(g, t))
            .then(|| Ctx {
                actor: "legacy".into(),
                scopes: vec!["index:read".into()],
                projects: vec![],
                run_id: run,
            })
    } else if cfg.anonymous {
        Some(Ctx {
            actor: "anonymous".into(),
            scopes: vec!["index:read".into()],
            projects: vec![],
            run_id: run,
        })
    } else {
        None
    }
}

async fn mcp(
    State(cfg): State<Arc<Cfg>>,
    h: HeaderMap,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let auth = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let run = h
        .get("x-muninn-run-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let hv = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let mut caller = Caller::from_headers(hv("x-muninn-repo"), hv("x-muninn-cwd"));
    caller.agent = hv("x-muninn-client")
        .or(hv("user-agent"))
        .map(|a| a.trim().chars().take(80).collect::<String>())
        .filter(|a| !a.is_empty());
    let ctx = resolve_ctx(&cfg, &auth, run);
    let Some(ctx) = ctx else {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Bearer")],
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    };
    let c = cfg.clone();
    let out = tokio::task::spawn_blocking(move || handle_with(&c, &ctx, &auth, &req, &caller))
        .await
        .unwrap();
    match out {
        Some(v) => Json(v).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

pub fn router(cfg: Arc<Cfg>) -> Router {
    Router::new().route("/mcp", post(mcp)).with_state(cfg)
}

#[cfg(test)]
mod tests {
    use super::{READ_MAX_LINES, fuse, number_lines};

    #[test]
    fn number_lines_ranges_and_cap() {
        let (t, s, e, n, tr) = number_lines("a\nb\nc\n", Some(2), None).unwrap();
        assert_eq!(
            (t.as_str(), s, e, n, tr),
            ("    2 | b\n    3 | c\n", 2, 3, 3, false)
        );
        let big: String = (1..=1000).map(|i| format!("l{i}\n")).collect();
        let (t, s, e, n, tr) = number_lines(&big, None, None).unwrap();
        assert_eq!((s, e, n, tr), (1, READ_MAX_LINES, 1000, true));
        assert_eq!(t.lines().count(), READ_MAX_LINES);
        assert!(number_lines("a\n", Some(5), None).is_err());
        assert!(number_lines("a\nb\nc\n", Some(3), Some(2)).is_err());
        assert_eq!(number_lines("", None, None).unwrap().3, 0);
        assert_eq!(number_lines("a\nb\n", Some(1), Some(99)).unwrap().2, 2);
    }

    fn cfg(tokens: bool, token: bool, anonymous: bool) -> super::Cfg {
        let entry = muninn_core::auth::TokenEntry {
            sha256: "00".into(),
            actor: "a".into(),
            scopes: vec![],
            projects: vec![],
        };
        super::Cfg {
            indexd: String::new(),
            memoryd: String::new(),
            token: token.then(|| "t".into()),
            tokens: muninn_core::auth::Tokens(if tokens { vec![entry] } else { vec![] }),
            anonymous,
        }
    }

    #[test]
    fn refuses_to_start_open_without_opt_in() {
        assert!(cfg(false, false, false).check().is_err());
        assert!(cfg(false, false, true).check().is_ok());
        assert!(cfg(true, false, false).check().is_ok());
        assert!(cfg(false, true, false).check().is_ok());
    }

    #[test]
    fn anonymous_callers_need_the_opt_in() {
        assert!(super::resolve_ctx(&cfg(false, false, false), "", None).is_none());
        let c = super::resolve_ctx(&cfg(false, false, true), "", None).unwrap();
        assert_eq!(
            (c.actor.as_str(), c.scopes.as_slice()),
            ("anonymous", &["index:read".to_string()][..])
        );
        assert!(super::resolve_ctx(&cfg(false, true, true), "", None).is_none());
        assert!(super::resolve_ctx(&cfg(false, true, false), "Bearer t", None).is_some());
        assert!(super::resolve_ctx(&cfg(false, true, false), "Bearer u", None).is_none());
        // The scheme is case-insensitive (RFC 9110).
        assert!(super::resolve_ctx(&cfg(false, true, false), "bearer t", None).is_some());
        assert!(super::resolve_ctx(&cfg(false, true, false), "BEARER  t", None).is_some());
        assert!(super::resolve_ctx(&cfg(false, true, false), "Basic t", None).is_none());
        assert!(super::resolve_ctx(&cfg(false, true, false), "t", None).is_none());
    }

    #[test]
    fn recall_tool_takes_project_id() {
        let t = super::all_tools()
            .into_iter()
            .find(|t| t["name"] == "recall")
            .unwrap();
        assert_eq!(
            t["inputSchema"]["properties"]["project_id"]["type"],
            "string"
        );
    }

    #[test]
    fn index_tools_need_index_read() {
        let names: Vec<String> = super::all_tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for t in [
            "code_search",
            "read_file",
            "list_repos",
            "symbol_lookup",
            "explain_symbol",
            "search_all",
            "grep",
            "outline",
        ] {
            assert!(names.iter().any(|n| n == t), "{t}");
            assert_eq!(super::required_scope(t), Some("index:read"));
        }
    }

    #[test]
    fn explain_renders_code_graph_and_next_calls() {
        let v = serde_json::json!({"query": "helper", "source": "scip", "total_definitions": 2,
            "note": "2 definitions match",
            "definitions": [{"repo": "r", "path": "src/a.rs", "symbol": "t m helper().", "name": "helper",
                "kind": "function", "start_line": 12, "end_line": 14, "doc": "Helps.", "commit": "abcdef1234567",
                "stale": true, "code": "fn helper() {\n}", "code_start": 12, "code_end": 13, "code_truncated": true,
                "references": {"count": 4, "file_count": 1, "files": [{"path": "src/a.rs", "count": 4, "first_line": 3}]},
                "callers": {"distinct": 1, "call_sites": 2, "top": [{"name": "main", "kind": "function", "path": "src/a.rs",
                    "start_line": 1, "external": false, "calls": 2, "first_call": {"path": "src/a.rs", "line": 3}}]},
                "callees": {"distinct": 1, "call_sites": 1, "top": [{"name": "add", "external": true, "calls": 1,
                    "first_call": {"path": "src/a.rs", "line": 13}}]},
                "next": [{"tool": "read_file", "why": "rest of the definition", "args": {"repo": "r", "path": "src/a.rs", "start_line": 14, "end_line": 14}}]}],
            "other_definitions": [{"kind": "method", "name": "helper", "repo": "r", "path": "src/b.rs", "start_line": 7, "symbol": "t m B#helper()."}]});
        let t = super::render_explain(&v);
        for want in [
            "explain_symbol helper [source: scip] 2 definition(s), 1 expanded",
            "note: 2 definitions match",
            "## function helper  r:src/a.rs:12-14",
            "indexed at abcdef1234 (stale",
            "doc: Helps.",
            "   12 | fn helper() {\n   13 | }\n[code truncated at line 13]",
            "references: 4 in 1 file(s): src/a.rs (4, first L3)",
            "callers: 1 distinct, 2 call site(s)\n  main [function src/a.rs:1] x2 (first call src/a.rs:3)",
            "  add [external] x1",
            "next: read_file {\"end_line\":14,",
            "  method helper r:src/b.rs:7  symbol: t m B#helper().",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        let tool = super::all_tools()
            .into_iter()
            .find(|t| t["name"] == "explain_symbol")
            .unwrap();
        let item = &tool["outputSchema"]["properties"]["definitions"]["items"]["properties"];
        assert!(item["callers"]["properties"]["top"].is_object() && item["next"].is_object());
        let ts = serde_json::json!({"query": "q", "source": "none", "total_definitions": 0, "definitions": [], "note": "no definition"});
        assert!(super::render_explain(&ts).contains("note: no definition"));
    }

    #[test]
    fn results_are_text_unless_structured_output_is_on() {
        use serde_json::json;
        let ctx = muninn_core::memory::Ctx {
            actor: "t".into(),
            scopes: vec!["index:read".into()],
            projects: vec![],
            run_id: None,
        };
        let plain = super::tools_with(&ctx, false);
        assert!(
            plain
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t.get("outputSchema").is_none())
        );
        let r = super::tool_result(json!({"lines": 2}), "a.rs lines 1-2".into(), false);
        assert_eq!(
            r,
            json!({"content": [{"type": "text", "text": "a.rs lines 1-2"}], "isError": false})
        );
        // Opt-in: every tool keeps its schema (with the text field) and the result carries both.
        let rich = super::tools_with(&ctx, true);
        assert!(
            rich.as_array()
                .unwrap()
                .iter()
                .all(|t| { t["outputSchema"]["properties"]["text"]["type"] == "string" })
        );
        let r = super::tool_result(json!({"lines": 2}), "a.rs".into(), true);
        assert_eq!(r["structuredContent"], json!({"lines": 2, "text": "a.rs"}));
        assert_eq!(r["content"][0]["text"], "a.rs");
    }

    #[test]
    fn memory_and_search_all_render_as_text() {
        use serde_json::json;
        let t = super::render::recall(&json!({"hits": [{"id": "m1", "text": "Use X.\nBecause Y.",
            "type": "semantic", "scope": "global", "source": "session:x", "score": 0.81234}]}));
        assert!(
            t.contains(
                "- m1 (semantic global source=session:x, score 0.812)\n  Use X.\n  Because Y."
            ),
            "{t}"
        );
        let t = super::render::search_all(
            &json!({"results": [{"source": "code", "title": "src/a.rs f",
            "snippet": "fn f() {\n  1\n}", "ref": "api:src/a.rs#L1-3", "score": 0.5}], "errors": {"memory": "down"}}),
        );
        assert!(
            t.contains("[code] 0.500 src/a.rs f  api:src/a.rs#L1-3\n    fn f() { 1 }"),
            "{t}"
        );
        assert!(t.contains("error memory: down"), "{t}");
        assert_eq!(
            super::render::memory_write(
                "remember",
                &json!({"status": "active", "id": "m2", "superseded": null})
            ),
            "remember: active id m2"
        );
        assert_eq!(
            super::render::memory_write("forget", &json!({"forgotten": "m2"})),
            "forgot m2"
        );
    }

    #[test]
    fn errors_say_what_to_check() {
        assert_eq!(super::route_of("http://h:7410/search?q=x"), "/search");
        assert_eq!(super::route_of("/file"), "/file");
        let u = super::unreachable_msg("http://h:7410/search?q=x", "Connection refused");
        assert!(
            u.starts_with("indexd unreachable at http://h:7410 (Connection refused)"),
            "{u}"
        );
        assert!(u.contains("muninn status"));
        let s = super::status_msg("http://h/grep?x", 400, r#"{"error":"grep: bad regex"}"#);
        assert_eq!(s, "indexd /grep answered 400: grep: bad regex");
        assert!(super::status_msg("http://h/repos", 401, "").contains("MUNINN_INDEXD_TOKEN"));
        assert!(super::unknown_tool("code_serch").contains("did you mean code_search?"));
    }

    #[test]
    fn hits_get_freshness_flags() {
        let st = super::context::parse_state(
            Some(
                &serde_json::json!({"repos": [{"name": "api", "chunks": 10, "embedded": 4,
                "branches": [{"name": "main", "stale": true}]}, {"name": "web", "branches": []}]}),
            ),
            Some(
                &serde_json::json!({"ingest": {"active": {"repo": "api", "done": 1, "total": 2}}}),
            ),
        );
        let mut v = serde_json::json!({"hits": [{"repo": "api", "branch": "main"}, {"repo": "api", "branch": "live"},
            {"repo": "web", "branch": "main"}]});
        super::decorate_hits(&mut v, &st);
        let h = &v["hits"];
        assert_eq!(
            (
                h[0]["stale"].clone(),
                h[0]["indexing"].clone(),
                h[0]["embed_pending"].clone()
            ),
            (
                serde_json::json!(true),
                serde_json::json!(true),
                serde_json::json!(true)
            )
        );
        assert_eq!(h[1]["stale"], false);
        assert_eq!(
            (h[2]["stale"].clone(), h[2]["indexing"].clone()),
            (serde_json::json!(false), serde_json::json!(false))
        );
        assert!(
            v["repo_status"]["api"]["indexing"].is_object()
                && v["repo_status"].get("web").is_none()
        );
    }

    #[test]
    fn fuse_interleaves_sources_by_rank() {
        let r = fuse(
            vec![
                (
                    "code",
                    vec![
                        ("c1".into(), "".into(), "r".into()),
                        ("c2".into(), "".into(), "r".into()),
                    ],
                ),
                ("memory", vec![("m1".into(), "".into(), "r".into())]),
            ],
            3,
        );
        let t: Vec<_> = r.iter().map(|x| x["title"].as_str().unwrap()).collect();
        assert_eq!(t, ["c1", "m1", "c2"]);
    }
}
