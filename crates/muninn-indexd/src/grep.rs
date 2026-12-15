//! Index tools that need neither embeddings nor SCIP, for agents that would otherwise leave the
//! index for grep:
//!
//! - GET /grep?repo&pattern[&branch][&path][&max][&ignore_case][&fixed]: a regex over one branch's
//!   files, run as git grep on the bare mirror (PCRE when git has it, else POSIX ERE), filtered
//!   like ingest (excluded names, .muninn-ignore) and by the same path glob as /search.
//! - GET /outline?repo&path[&branch]: the symbols of one file, from the same tree-sitter chunker
//!   that produced the index's chunk symbols.
//! - GET /symbols/chunk?name[&repo][&prefix][&limit]: definitions by name from ix_chunks.symbol
//!   (no SCIP needed), with nearest-name suggestions when nothing matches.
//! - GET /paths?repo&near[&branch][&max]: the files of a branch closest to a path that was not
//!   found, so "not found" errors can say what was meant.
use crate::{App, excluded, glob_match, ignore_match, read_ignore, safe_ref};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

/// Default and largest number of matching lines /grep returns.
const GREP_MAX: usize = 100;
const GREP_MAX_CAP: usize = 1000;
/// A grep that runs longer is stopped and returns what it found (timed_out).
const GREP_TIMEOUT: Duration = Duration::from_secs(10);
/// Matching lines are clipped to this many characters.
const LINE_CHARS: usize = 400;
/// Largest file /outline parses.
const OUTLINE_MAX_BYTES: usize = 1024 * 1024;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/grep", get(grep))
        .route("/outline", get(outline))
        .route("/symbols/chunk", get(chunk_defs))
        .route("/paths", get(paths))
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg.into()}))).into_response()
}

/// A failed request: status and message (kept small; turned into a response by reply).
type Fail = (StatusCode, String);

fn reply(f: Fail) -> Response {
    (f.0, Json(json!({"error": f.1}))).into_response()
}

/// The bare mirror of a repo; fails when the name is unsafe or has no mirror.
fn mirror(app: &App, repo: &str) -> Result<PathBuf, Fail> {
    if !safe_ref(repo) || repo.contains('/') {
        return Err((StatusCode::BAD_REQUEST, "bad repo name".into()));
    }
    let dir = app.repos_dir.join(format!("{repo}.git"));
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err((
            StatusCode::NOT_FOUND,
            format!("no mirror for repo {repo} (list_repos shows the indexed repos)"),
        ))
    }
}

fn git_out(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    o.status.success().then_some(o.stdout)
}

/// The branch to read: the one asked for, else the mirror's HEAD branch, else main.
fn branch_of(dir: &Path, asked: Option<&str>) -> Result<String, Fail> {
    if let Some(b) = asked.filter(|b| !b.is_empty()) {
        return if safe_ref(b) {
            Ok(b.to_string())
        } else {
            Err((StatusCode::BAD_REQUEST, "bad branch name".into()))
        };
    }
    Ok(git_out(dir, &["symbolic-ref", "-q", "--short", "HEAD"])
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|b| !b.is_empty() && safe_ref(b))
        .unwrap_or_else(|| "main".into()))
}

/// The commit a branch points at in the mirror, None when the branch does not exist.
fn commit_of(dir: &Path, branch: &str) -> Option<String> {
    git_out(
        dir,
        &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .map(|b| String::from_utf8_lossy(&b).trim().to_string())
    .filter(|s| !s.is_empty())
}

fn branches(dir: &Path) -> Vec<String> {
    git_out(
        dir,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .map(|b| {
        String::from_utf8_lossy(&b)
            .lines()
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

fn no_branch(repo: &str, branch: &str, dir: &Path) -> Response {
    let have = branches(dir);
    reply((
        StatusCode::NOT_FOUND,
        format!(
            "repo {repo} has no branch {branch}; branches: {}",
            if have.is_empty() {
                "none".to_string()
            } else {
                have.join(", ")
            }
        ),
    ))
}

// ------------------------------------------------------------------------------------ /grep

#[derive(Deserialize)]
pub struct GrepQ {
    repo: String,
    pattern: String,
    branch: Option<String>,
    path: Option<String>,
    max: Option<usize>,
    ignore_case: Option<bool>,
    fixed: Option<bool>,
}

/// The literal directory a path glob starts with ("crates/**/src/*.rs" gives "crates/"), handed
/// to git as a pathspec so it reads only that subtree; the glob itself is applied afterwards.
pub fn glob_prefix(glob: &str) -> Option<String> {
    let mut out = String::new();
    let segs: Vec<&str> = glob.split('/').collect();
    for s in &segs[..segs.len().saturating_sub(1)] {
        if s.is_empty() || s.contains(['*', '?', '[', '{']) || *s == "." || *s == ".." {
            break;
        }
        out += s;
        out.push('/');
    }
    (!out.is_empty()).then_some(out)
}

/// One "git grep -n --null" output line over a tree: rev:path NUL line NUL text.
pub fn parse_grep_line(rev: &str, l: &[u8]) -> Option<(String, u32, String)> {
    let mut it = l.splitn(3, |b| *b == 0);
    let (p, n, t) = (it.next()?, it.next()?, it.next()?);
    let p = String::from_utf8_lossy(p);
    let path = p.strip_prefix(&format!("{rev}:")).unwrap_or(&p).to_string();
    let line = std::str::from_utf8(n).ok()?.parse().ok()?;
    let text = String::from_utf8_lossy(t);
    let text = text.trim_end_matches(['\n', '\r']);
    Some((path, line, text.chars().take(LINE_CHARS).collect()))
}

pub struct GrepResult {
    pub matches: Vec<(String, u32, String)>,
    pub truncated: bool,
    pub timed_out: bool,
    pub engine: &'static str,
}

/// What to grep for and how.
pub struct GrepOpts<'a> {
    pub pattern: &'a str,
    /// A git pathspec narrowing the tree (a literal directory).
    pub pathspec: Option<&'a str>,
    pub ignore_case: bool,
    /// The pattern is a fixed string, not a regex.
    pub fixed: bool,
    pub max: usize,
}

/// Runs git grep over rev in dir, keeping matches whose path passes keep, at most o.max of
/// them, for at most GREP_TIMEOUT. Err carries git's message (a bad pattern, say).
pub fn run_grep(
    dir: &Path,
    rev: &str,
    o: &GrepOpts,
    keep: &dyn Fn(&str) -> bool,
) -> Result<GrepResult, String> {
    let engines: &[(&str, &'static str)] = if o.fixed {
        &[("-F", "fixed")]
    } else {
        &[("-P", "pcre"), ("-E", "ere")]
    };
    let mut last_err = String::new();
    for (flag, engine) in engines {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(dir)
            .args(["grep", "-I", "-n", "--null", "--no-color", flag]);
        if o.ignore_case {
            cmd.arg("-i");
        }
        cmd.arg("-e").arg(o.pattern).arg(rev).arg("--");
        if let Some(p) = o.pathspec {
            cmd.arg(p);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git grep: {e}"))?;
        let stdout = child.stdout.take().ok_or("git grep: no stdout")?;
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));
        // Watchdog: kills git when the deadline passes; told to stand down when reading ends.
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let wd = {
            let child = child.clone();
            std::thread::spawn(move || {
                if done_rx.recv_timeout(GREP_TIMEOUT).is_err() {
                    if let Ok(mut c) = child.lock() {
                        let _ = c.kill();
                    }
                    return true;
                }
                false
            })
        };
        let err_reader = std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut e) = stderr {
                let _ = std::io::Read::read_to_string(&mut e, &mut s);
            }
            s
        });
        let mut matches = Vec::new();
        let mut truncated = false;
        let mut r = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Some(m) = parse_grep_line(rev, &buf) else {
                continue;
            };
            if !keep(&m.0) {
                continue;
            }
            if matches.len() >= o.max {
                truncated = true;
                break;
            }
            matches.push(m);
        }
        let _ = done_tx.send(());
        let timed_out = wd.join().unwrap_or(false);
        let status = {
            let mut c = child.lock().unwrap_or_else(|p| p.into_inner());
            if truncated {
                let _ = c.kill();
            }
            c.wait().ok()
        };
        drop(r);
        let stderr = err_reader.join().unwrap_or_default();
        let code = status.and_then(|s| s.code());
        // 0: matches, 1: none; a killed git (truncated or timed out) has no code.
        if matches!(code, Some(0 | 1)) || truncated || timed_out {
            return Ok(GrepResult {
                matches,
                truncated,
                timed_out,
                engine,
            });
        }
        last_err = stderr.trim().to_string();
        // git built without PCRE: try the POSIX engine.
        let no_pcre = *flag == "-P"
            && (last_err.contains("PCRE")
                || last_err.contains("Perl-compatible")
                || last_err.contains("USE_LIBPCRE"));
        if !no_pcre {
            break;
        }
    }
    Err(if last_err.is_empty() {
        "git grep failed".into()
    } else {
        last_err
    })
}

async fn grep(State(app): State<Arc<App>>, Query(q): Query<GrepQ>) -> Response {
    if q.pattern.is_empty() {
        return bad("pattern is required");
    }
    if q.pattern.len() > 1000 {
        return bad("pattern over 1000 characters");
    }
    let dir = match mirror(&app, &q.repo) {
        Ok(d) => d,
        Err(f) => return reply(f),
    };
    tokio::task::spawn_blocking(move || {
        let branch = match branch_of(&dir, q.branch.as_deref()) {
            Ok(b) => b,
            Err(f) => return reply(f),
        };
        let Some(commit) = commit_of(&dir, &branch) else {
            return no_branch(&q.repo, &branch, &dir);
        };
        let ignore = read_ignore(&dir, &commit);
        let glob = q.path.clone().filter(|p| !p.is_empty());
        let keep = |p: &str| {
            !excluded(p)
                && !ignore_match(&ignore, p)
                && glob.as_deref().is_none_or(|g| glob_match(g, p))
        };
        let spec = glob.as_deref().and_then(glob_prefix);
        let opts = GrepOpts {
            pattern: &q.pattern,
            pathspec: spec.as_deref(),
            ignore_case: q.ignore_case.unwrap_or(false),
            fixed: q.fixed.unwrap_or(false),
            max: q.max.unwrap_or(GREP_MAX).clamp(1, GREP_MAX_CAP),
        };
        match run_grep(&dir, &commit, &opts, &keep) {
            Ok(r) => {
                let files: BTreeSet<&str> = r.matches.iter().map(|m| m.0.as_str()).collect();
                let matches: Vec<Value> = r
                    .matches
                    .iter()
                    .map(|(p, l, t)| json!({"path": p, "line": l, "text": t}))
                    .collect();
                Json(json!({"repo": q.repo, "branch": branch, "commit": commit,
                    "pattern": q.pattern, "path": glob, "engine": r.engine,
                    "files": files.len(), "matches": matches,
                    "truncated": r.truncated, "timed_out": r.timed_out}))
                .into_response()
            }
            Err(e) => bad(format!("grep: {e}")),
        }
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// --------------------------------------------------------------------------------- /outline

#[derive(Deserialize)]
pub struct OutlineQ {
    repo: String,
    path: String,
    branch: Option<String>,
}

/// The named chunks of a file in line order, one entry per (symbol, kind) run: an item the
/// chunker split into several chunks is reported once with its whole span.
pub fn outline_of(path: &str, text: &str) -> Vec<Value> {
    let mut out: Vec<(String, String, usize, usize)> = Vec::new();
    let mut chunks = muninn_core::chunk_file(path, text);
    chunks.sort_by_key(|c| (c.start_line, c.end_line));
    for c in chunks {
        let Some(sym) = c.symbol.filter(|s| !s.is_empty()) else {
            continue;
        };
        if c.kind == "window" {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.0 == sym
            && last.1 == c.kind
            && c.start_line <= last.3 + 1
        {
            last.3 = last.3.max(c.end_line);
            continue;
        }
        out.push((sym, c.kind, c.start_line, c.end_line));
    }
    out.into_iter()
        .map(|(s, k, a, b)| json!({"symbol": s, "kind": k, "start_line": a, "end_line": b}))
        .collect()
}

async fn outline(State(app): State<Arc<App>>, Query(q): Query<OutlineQ>) -> Response {
    if !safe_ref(&q.path) {
        return bad("bad path");
    }
    let dir = match mirror(&app, &q.repo) {
        Ok(d) => d,
        Err(f) => return reply(f),
    };
    tokio::task::spawn_blocking(move || {
        let branch = match branch_of(&dir, q.branch.as_deref()) {
            Ok(b) => b,
            Err(f) => return reply(f),
        };
        let Some(commit) = commit_of(&dir, &branch) else {
            return no_branch(&q.repo, &branch, &dir);
        };
        let Some(blob) = git_out(&dir, &["cat-file", "blob", &format!("{commit}:{}", q.path)])
        else {
            let near = nearest_paths(&list_paths(&dir, &commit), &q.path, 5);
            return (
                StatusCode::NOT_FOUND,
                Json(
                    json!({"error": format!("no file {} in {}@{branch}", q.path, q.repo),
                    "suggestions": near}),
                ),
            )
                .into_response();
        };
        if blob.len() > OUTLINE_MAX_BYTES {
            return bad("file over 1 MB");
        }
        let text = String::from_utf8_lossy(&blob);
        let symbols = outline_of(&q.path, &text);
        Json(
            json!({"repo": q.repo, "branch": branch, "commit": commit, "path": q.path,
            "total_lines": text.lines().count(), "symbols": symbols}),
        )
        .into_response()
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ---------------------------------------------------------------------------------- /paths

fn list_paths(dir: &Path, rev: &str) -> Vec<String> {
    git_out(dir, &["ls-tree", "-r", "-z", "--name-only", rev])
        .map(|b| {
            b.split(|c| *c == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Levenshtein distance over chars, for "did you mean" suggestions.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The n paths closest to want: paths ending in it first, then the same file name elsewhere,
/// then paths it ends with, then by edit distance of the file name and of the whole path.
pub fn nearest_paths(all: &[String], want: &str, n: usize) -> Vec<String> {
    let want = want.trim_start_matches("./");
    let base = want.rsplit('/').next().unwrap_or(want).to_lowercase();
    let mut scored: Vec<(usize, usize, usize, &String)> = all
        .iter()
        .map(|p| {
            let pb = p.rsplit('/').next().unwrap_or(p).to_lowercase();
            let tier = if p == want || p.ends_with(&format!("/{want}")) {
                0
            } else if pb == base {
                1
            } else if want.ends_with(p.as_str()) {
                2
            } else {
                3
            };
            (tier, edit_distance(&pb, &base), edit_distance(p, want), p)
        })
        .filter(|(tier, bd, _, _)| *tier < 3 || *bd <= (base.chars().count() / 3).max(2))
        .collect();
    scored.sort();
    scored
        .into_iter()
        .take(n)
        .map(|(_, _, _, p)| p.clone())
        .collect()
}

#[derive(Deserialize)]
pub struct PathsQ {
    repo: String,
    near: String,
    branch: Option<String>,
    max: Option<usize>,
}

async fn paths(State(app): State<Arc<App>>, Query(q): Query<PathsQ>) -> Response {
    let dir = match mirror(&app, &q.repo) {
        Ok(d) => d,
        Err(f) => return reply(f),
    };
    tokio::task::spawn_blocking(move || {
        let branch = match branch_of(&dir, q.branch.as_deref()) {
            Ok(b) => b,
            Err(f) => return reply(f),
        };
        let Some(commit) = commit_of(&dir, &branch) else {
            return no_branch(&q.repo, &branch, &dir);
        };
        let all = list_paths(&dir, &commit);
        let n = q.max.unwrap_or(5).clamp(1, 50);
        Json(json!({"repo": q.repo, "branch": branch, "near": q.near,
            "paths": nearest_paths(&all, &q.near, n)}))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// -------------------------------------------------------------------------- /symbols/chunk

#[derive(Deserialize)]
pub struct ChunkDefQ {
    name: String,
    repo: Option<String>,
    prefix: Option<bool>,
    limit: Option<i64>,
}

/// Escapes LIKE wildcards in user text (the escape character is a backslash).
fn like_lit(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The identifier words of a name (split at non-alphanumerics and camelCase), lower-cased.
pub fn ident_words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in name.chars() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        cur.extend(ch.to_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// LIKE patterns that prefilter typo-suggestion candidates for `name`: each word of 3+
/// characters, plus the first and last 3 characters of words of 5+ (a typo inside the word,
/// `servce` for `service`, `tenat` for `tenant`, still shares one end). Filtering on the
/// whole misspelled word matched nothing, so misspelled names got no suggestions.
pub fn suggest_patterns(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in ident_words(name) {
        let c: Vec<char> = w.chars().collect();
        if c.len() < 3 {
            continue;
        }
        let mut parts = vec![w.clone()];
        if c.len() >= 5 {
            parts.push(c[..3].iter().collect());
            parts.push(c[c.len() - 3..].iter().collect());
        }
        for p in parts {
            let pat = format!("%{}%", like_lit(&p));
            if !out.contains(&pat) {
                out.push(pat);
            }
        }
    }
    out.truncate(12);
    out
}

/// The n candidates closest to want by case-insensitive edit distance (at most a third of the
/// name's length and at least 2, or any distance when one contains the other), ties by length
/// then name.
pub fn nearest_names(cands: &[String], want: &str, n: usize) -> Vec<String> {
    let w = want.to_lowercase();
    let limit = (w.chars().count() / 3).max(2);
    let mut s: Vec<(usize, usize, &String)> = cands
        .iter()
        .filter_map(|c| {
            let lc = c.to_lowercase();
            let d = edit_distance(&lc, &w);
            let sub = lc.contains(&w) || w.contains(&lc);
            (d <= limit || sub).then_some((d, c.len(), c))
        })
        .collect();
    s.sort();
    s.dedup_by(|a, b| a.2 == b.2);
    s.into_iter().take(n).map(|(_, _, c)| c.clone()).collect()
}

/// Up to `n` chunk symbol names in `repos` close to the (misspelled) `name`: candidates
/// sharing a `suggest_patterns` fragment (most fragments and closest length first), then
/// `nearest_names`.
pub fn chunk_suggestions(
    store: &muninn_core::PgStore,
    repos: &[String],
    name: &str,
    n: usize,
) -> Vec<String> {
    let pats = suggest_patterns(name);
    if pats.is_empty() {
        return Vec::new();
    }
    let len = name.chars().count() as i32;
    let cands: Vec<String> = store
        .read_query(
            r"select symbol from (
                select distinct symbol from ix_chunks
                where repo = any($1) and symbol is not null and kind <> 'window'
                  and lower(symbol) like any($2)) s
              order by (select count(*) from unnest($2::text[]) p
                        where lower(s.symbol) like p) desc,
                       abs(length(s.symbol) - $3), s.symbol
              limit 2000",
            &[&repos, &pats, &len],
        )
        .map(|rows| rows.iter().map(|r| r.get::<_, String>(0)).collect())
        .unwrap_or_default();
    nearest_names(&cands, name, n)
}

async fn chunk_defs(State(app): State<Arc<App>>, Query(q): Query<ChunkDefQ>) -> Response {
    let name = q.name.trim().to_string();
    if name.is_empty() || name.len() > 200 {
        return bad("name is required (at most 200 characters)");
    }
    if let Some(r) = &q.repo
        && (!safe_ref(r) || r.contains('/'))
    {
        return bad("bad repo name");
    }
    // Repos to look in: the one asked for, else every loaded repo, so the (repo, lower(symbol))
    // index serves each one instead of a scan over every chunk.
    let repos: Vec<String> = match &q.repo {
        Some(r) => vec![r.clone()],
        None => {
            let mut v = app.indexes.names();
            v.sort();
            v
        }
    };
    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let prefix = q.prefix.unwrap_or(false);
    // The store's read pool (the shared search connections), not a connection of our own.
    let Some(store) = app.store.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "no Postgres connection (MUNINN_PG_URL)"})),
        )
            .into_response();
    };
    tokio::task::spawn_blocking(move || {
        let lower = like_lit(&name.to_lowercase());
        let pat = if prefix { format!("{lower}%") } else { lower };
        // Lines as the file sits on the preferred (default) branch: chunk rows keep the lines
        // of the first file version that produced them.
        let prefer = store.preferred_branches();
        let rows = store.read_query(
            &format!(
                r"select distinct on (c.repo, c.path, x.sl) c.repo, c.path, x.sl, x.el, c.symbol, c.kind
                  from ix_chunks c
                  left join lateral ({}) p on true
                  cross join lateral (select coalesce(p.sl, c.start_line) sl,
                                             coalesce(p.el, c.end_line) el) x
                  where c.repo = any($1) and lower(c.symbol) like $2 escape '\'
                    and c.kind <> 'window'
                  order by c.repo, c.path, x.sl limit $3",
                muninn_core::symbols::CHUNK_SPAN_SQL.replace("$PREFER", "$4")
            ),
            &[&repos, &pat, &limit, &prefer],
        );
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response();
            }
        };
        let defs: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({"repo": r.get::<_, String>(0), "path": r.get::<_, String>(1),
                    "start_line": r.get::<_, i32>(2), "end_line": r.get::<_, i32>(3),
                    "name": r.get::<_, String>(4), "kind": r.get::<_, String>(5),
                    "source": "tree-sitter"})
            })
            .collect();
        let mut out = json!({"query": name, "source": "tree-sitter", "definitions": defs});
        if defs.is_empty() {
            out["suggestions"] = json!(chunk_suggestions(&store, &repos, &name, 5));
        }
        Json(out).into_response()
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_prefix_is_the_literal_directory() {
        assert_eq!(
            glob_prefix("crates/**/src/*.rs").as_deref(),
            Some("crates/")
        );
        assert_eq!(
            glob_prefix("crates/core/src/*.rs").as_deref(),
            Some("crates/core/src/")
        );
        assert_eq!(glob_prefix("*.rs"), None);
        assert_eq!(glob_prefix("**/x.rs"), None);
        assert_eq!(glob_prefix("src/lib.rs").as_deref(), Some("src/"));
    }

    #[test]
    fn parses_git_grep_null_lines() {
        let l = b"abc123:src/a b.rs\x0042\x00    let x = 1;\n";
        assert_eq!(
            parse_grep_line("abc123", l),
            Some(("src/a b.rs".into(), 42, "    let x = 1;".into()))
        );
        assert_eq!(parse_grep_line("abc123", b"garbage\n"), None);
    }

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(like_lit(r"a_b%c\d"), r"a\_b\%c\\d");
    }

    #[test]
    fn suggests_nearest_names_and_paths() {
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        let c: Vec<String> = [
            "parse_config",
            "ParseConfig",
            "parse_conf",
            "render",
            "parse",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let n = nearest_names(&c, "parse_confg", 3);
        assert_eq!(n, ["parse_conf", "parse_config", "ParseConfig"], "{n:?}");
        assert_eq!(nearest_names(&c, "rendr", 3), ["render"]);
        assert_eq!(nearest_names(&c, "pars", 1), ["parse"]);
        assert_eq!(ident_words("parseConfigFile"), ["parse", "config", "file"]);
        assert_eq!(ident_words("snake_case_word"), ["snake", "case", "word"]);
        // A typo inside a word still shares its first or last three characters.
        let p = suggest_patterns("servce_url");
        assert_eq!(p, ["%servce%", "%ser%", "%vce%", "%url%"]);
        assert!(p.iter().any(|x| x == "%ser%") && "service_url".contains("ser"));
        assert_eq!(
            suggest_patterns("is_safe_tenat"),
            ["%safe%", "%tenat%", "%ten%", "%nat%"]
        );
        assert!(suggest_patterns("ab").is_empty());
        assert_eq!(
            nearest_names(&["service_url".into()], "servce_url", 1),
            ["service_url"]
        );
        let p: Vec<String> = [
            "src/lib.rs",
            "crates/core/src/lib.rs",
            "src/main.rs",
            "README.md",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let near = nearest_paths(&p, "core/src/lib.rs", 2);
        assert_eq!(near[0], "crates/core/src/lib.rs", "{near:?}");
        assert_eq!(nearest_paths(&p, "src/mian.rs", 1), ["src/main.rs"]);
        assert!(nearest_paths(&p, "zzzzzz.toml", 3).is_empty());
    }

    #[test]
    fn outline_lists_named_chunks_in_order() {
        let src =
            "/// Doc.\nfn alpha() {\n    1;\n}\n\nstruct Beta {\n    x: u8,\n}\n\nfn gamma() {}\n";
        let o = outline_of("a.rs", src);
        let names: Vec<&str> = o.iter().map(|v| v["symbol"].as_str().unwrap()).collect();
        assert_eq!(names, ["alpha", "Beta", "gamma"], "{o:?}");
        assert_eq!(o[0]["start_line"], 1);
        assert!(outline_of("notes.txt", "just text\n").is_empty());
    }
}
