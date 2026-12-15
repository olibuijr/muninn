use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
};
use hmac::{Hmac, KeyInit, Mac};
use muninn_core::{Embedder, Index, Mode, PgStore, RepoRow, Reranker};
use queue::{Job, JobKind, Progress};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub use muninn_core::Change;

const MAX_FILE: usize = 512 * 1024;
/// Files whose blobs one `git cat-file --batch` reads before they are chunked and embedded, so a
/// full index of a large repo never holds more than this many file texts at once.
pub const BLOB_WINDOW: usize = 200;
/// How long /readyz (and the status gauges of /metrics) reuse one computed status.
const STATUS_TTL: Duration = Duration::from_secs(5);
const EXCLUDED: &[&str] = &[
    ".env",
    ".pem",
    ".key",
    "id_rsa",
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    ".lock",
];

pub mod graph;
pub mod grep;
pub mod metrics;
pub mod queue;
pub mod repos;
pub mod symbols;

type GraphEntry = (String, Arc<Vec<u8>>);

pub struct App {
    pub graph_cache: Mutex<HashMap<String, GraphEntry>>,
    pub repos_dir: PathBuf,
    pub secret: Option<String>,
    /// Repo indexes, loaded on first use and evicted under MUNINN_INDEX_BUDGET_MB.
    pub indexes: muninn_core::IndexCache,
    /// Ingest jobs waiting for the worker thread (every reindex goes through it).
    pub queue: queue::Queue,
    worker: std::sync::Once,
    /// Jobs running now: the worker's, plus any direct `index_push` call.
    pub running: Mutex<Vec<Arc<Progress>>>,
    /// Files per minute of the last finished job.
    last_rate: Mutex<f64>,
    pub load_done: AtomicU64,
    pub embed_done: AtomicU64,
    pub load_total: AtomicU64,
    pub lag_ms: AtomicU64,
    pub pushes: AtomicU64,
    pub store: Option<Arc<PgStore>>,
    pub emb: Option<Box<dyn Embedder>>,
    pub rr: Option<Box<dyn Reranker>>,
    /// Normalized /search query -> response; cleared on every index mutation.
    pub qcache: Mutex<QueryCache>,
    /// Registered repos (`ix_repos`) by name; see `App::repo_allowed`.
    pub registry: Mutex<HashMap<String, RepoRow>>,
    /// (repo, branch) -> commit it was last fully indexed at (`ix_heads`, kept in memory).
    pub heads: Mutex<HashMap<(String, String), String>>,
    /// (repo, branch) the last reconcile found behind its mirror ref.
    pub stale: Mutex<Vec<(String, String)>>,
    pub metrics: metrics::Metrics,
    status_cache: Mutex<Option<(Instant, StatusCode, Value)>>,
    /// The GET /repos list, rebuilt at most every `REPOS_TTL` by one caller while the others
    /// get the previous one: each build counts every chunk and runs git per repo (~0.3 s), and
    /// concurrent MCP sessions used to queue up behind each other's builds.
    pub(crate) repos_cache: muninn_core::flight::Refreshing<(), Arc<Vec<Value>>>,
    /// Working-tree texts of the live overlay by (repo, path): Some(text) for an edited file,
    /// None for one deleted in the working tree. Written through to `ix_live_files`.
    pub live_texts: Mutex<HashMap<(String, String), Option<String>>>,
    /// Repos whose stored live texts were read into `live_texts`.
    live_loaded: Mutex<HashSet<String>>,
    /// One lock per graph key being built, so concurrent requests build it once.
    graph_building: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// `graph_version` (it sums over every file row), reused for `GRAPH_VERSION_TTL`.
    graph_ver: Mutex<Option<(Instant, String)>>,
    req_seq: AtomicU64,
    /// Process start (unix ms), reported as `epoch` in /readyz so muninn-watch re-posts its
    /// snapshots after a restart.
    pub epoch: u64,
}

const QC_CAP: usize = 256;
const QC_TTL: Duration = Duration::from_secs(600);

/// Small TTL cache of /search responses. `generation` bumps on every clear, so a search that
/// started before a mutation cannot store its (stale) result after the clear.
#[derive(Default)]
pub struct QueryCache {
    map: HashMap<String, (Instant, Value)>,
    generation: u64,
    pub hits: u64,
}

impl QueryCache {
    pub fn get(&mut self, key: &str, now: Instant) -> Option<Value> {
        match self.map.get(key) {
            Some((t, v)) if now.saturating_duration_since(*t) < QC_TTL => {
                self.hits += 1;
                Some(v.clone())
            }
            Some(_) => {
                self.map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Stores `v` unless the cache was cleared since `generation` was read. When full, expired
    /// entries go first, then the oldest one.
    pub fn put(&mut self, key: String, v: Value, now: Instant, generation: u64) {
        if generation != self.generation {
            return;
        }
        if self.map.len() >= QC_CAP && !self.map.contains_key(&key) {
            self.map
                .retain(|_, (t, _)| now.saturating_duration_since(*t) < QC_TTL);
            if self.map.len() >= QC_CAP
                && let Some(old) = self
                    .map
                    .iter()
                    .min_by_key(|(_, (t, _))| *t)
                    .map(|(k, _)| k.clone())
            {
                self.map.remove(&old);
            }
        }
        self.map.insert(key, (now, v));
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.generation += 1;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Glob over a repo path: `*` and `?` stay within a segment, `**` crosses segments (`a/**/b` also
/// matches `a/b`). A pattern without `/` also matches the file name alone, so `*.rs` finds every
/// Rust file (gitignore-style).
pub fn glob_match(pat: &str, path: &str) -> bool {
    fn m(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') if p.get(1) == Some(&'*') => {
                let rest = &p[2..];
                if rest.first() == Some(&'/') && m(&rest[1..], s) {
                    return true;
                }
                (0..=s.len()).any(|i| m(rest, &s[i..]))
            }
            Some('*') => {
                for i in 0..=s.len() {
                    if m(&p[1..], &s[i..]) {
                        return true;
                    }
                    if i < s.len() && s[i] == '/' {
                        break;
                    }
                }
                false
            }
            Some('?') => s.first().is_some_and(|c| *c != '/') && m(&p[1..], &s[1..]),
            Some(c) => s.first() == Some(c) && m(&p[1..], &s[1..]),
        }
    }
    if pat.len() > 512 {
        return false;
    }
    let p: Vec<char> = pat.chars().collect();
    let full: Vec<char> = path.chars().collect();
    if m(&p, &full) {
        return true;
    }
    !pat.contains('/') && {
        let base: Vec<char> = path.rsplit('/').next().unwrap_or(path).chars().collect();
        m(&p, &base)
    }
}

pub fn excluded(path: &str) -> bool {
    EXCLUDED.iter().any(|e| path.ends_with(e))
        || path
            .split('/')
            .any(|p| p == ".git" || p == "node_modules" || p == "target")
}

fn git(dir: &PathBuf, args: &[&str]) -> Option<Vec<u8>> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    o.status.success().then_some(o.stdout)
}

/// `rev` as a full commit id, or None when it names no commit in `dir`.
pub fn resolve_commit(dir: &PathBuf, rev: &str) -> Option<String> {
    if rev.is_empty() || rev.starts_with('-') || rev.chars().all(|c| c == '0') {
        return None;
    }
    let out = git(
        dir,
        &["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")],
    )?;
    let s = String::from_utf8(out).ok()?.trim().to_string();
    object_id(&s).then_some(s)
}

/// The branch HEAD points at (`main` for `refs/heads/main`).
pub fn head_branch(dir: &PathBuf) -> Option<String> {
    let out = git(dir, &["symbolic-ref", "-q", "HEAD"])?;
    let s = String::from_utf8(out).ok()?;
    s.trim().strip_prefix("refs/heads/").map(String::from)
}

/// Branch -> commit of every `refs/heads/*` in `dir`.
pub fn mirror_heads(dir: &PathBuf) -> HashMap<String, String> {
    let out = git(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            "refs/heads",
        ],
    )
    .unwrap_or_default();
    String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (r, sha) = l.split_once('\0')?;
            Some((r.strip_prefix("refs/heads/")?.to_string(), sha.to_string()))
        })
        .collect()
}

/// Reads `paths` at `rev` through one `git cat-file --batch` process (one process per window of
/// files instead of one `git show` per file). None for a path that is missing, not a blob, larger
/// than MAX_FILE or not UTF-8; see `read_blobs_checked` to tell those from a failed read.
fn read_blobs(dir: &PathBuf, rev: &str, paths: &[String]) -> Vec<Option<String>> {
    read_blobs_checked(dir, rev, paths).unwrap_or_else(|| vec![None; paths.len()])
}

/// `read_blobs`, but None when git could not be started or its stream broke, so a failed read
/// is never taken for a deleted or binary file.
fn read_blobs_checked(dir: &PathBuf, rev: &str, paths: &[String]) -> Option<Vec<Option<String>>> {
    use std::io::{BufReader, BufWriter, Write};
    use std::process::Stdio;
    // A newline would split the request line; such paths cannot be asked for.
    let ask: Vec<usize> = (0..paths.len())
        .filter(|&i| !paths[i].contains('\n'))
        .collect();
    let mut out: Vec<Option<String>> = vec![None; paths.len()];
    if ask.is_empty() {
        return Some(out);
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let mut broken = false;
    std::thread::scope(|s| {
        // Write requests on their own thread: git answers while it reads, so writing everything
        // first would deadlock once both pipe buffers are full.
        s.spawn(|| {
            let mut w = BufWriter::new(stdin);
            for &i in &ask {
                if writeln!(w, "{rev}:{}", paths[i]).is_err() {
                    return;
                }
            }
            let _ = w.flush();
        });
        let mut r = BufReader::new(stdout);
        for &i in &ask {
            match read_batch_entry(&mut r) {
                Some(b) => out[i] = b,
                None => {
                    // Broken stream: stop git so the writer cannot block.
                    let _ = child.kill();
                    broken = true;
                    break;
                }
            }
        }
    });
    let _ = child.wait();
    (!broken).then_some(out)
}

/// One ingest job's changes as a stream for `muninn_core::ingest::ingest`: the deletes, then the
/// upserts, whose blobs one `git cat-file --batch` reads `BLOB_WINDOW` files at a time, so a full
/// index never holds more than one window of file texts. A blob that is binary, oversize or not
/// UTF-8 becomes a delete (it must not stay indexed). A failed read sets `failed` and ends the
/// stream. `size_hint` reports the count known from the path lists (exact unless a read fails),
/// so core's bulk mode can still tell a large push.
struct BlobStream<'a> {
    dir: &'a PathBuf,
    commit: &'a str,
    deletes: std::vec::IntoIter<String>,
    upserts: &'a [String],
    /// Upserts not yet read.
    next: usize,
    window: std::vec::IntoIter<Change>,
    failed: &'a Mutex<bool>,
}

impl Iterator for BlobStream<'_> {
    type Item = Change;

    fn next(&mut self) -> Option<Change> {
        if let Some(path) = self.deletes.next() {
            return Some(Change::Delete { path });
        }
        loop {
            if let Some(c) = self.window.next() {
                return Some(c);
            }
            if self.next >= self.upserts.len() || *self.failed.lock().unwrap() {
                return None;
            }
            let end = (self.next + BLOB_WINDOW).min(self.upserts.len());
            let paths = &self.upserts[self.next..end];
            self.next = end;
            let Some(blobs) = read_blobs_checked(self.dir, self.commit, paths) else {
                *self.failed.lock().unwrap() = true;
                return None;
            };
            self.window = paths
                .iter()
                .zip(blobs)
                .map(|(path, blob)| match blob {
                    Some(text) => Change::Upsert {
                        path: path.clone(),
                        text,
                    },
                    None => Change::Delete { path: path.clone() },
                })
                .collect::<Vec<_>>()
                .into_iter();
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if *self.failed.lock().unwrap() {
            return (0, Some(0));
        }
        let n = self.deletes.len() + self.window.len() + (self.upserts.len() - self.next);
        (n, Some(n))
    }
}

/// The ingest embedder as indexd's metrics see it: times each call and counts (and logs) the
/// texts it returned no vector for, in the pipeline's embed stage and in bulk mode's fill alike.
struct MeteredEmbedder<'a> {
    app: &'a App,
    inner: &'a dyn Embedder,
    repo: &'a str,
}

impl Embedder for MeteredEmbedder<'_> {
    fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
        let t = Instant::now();
        let v = self.inner.embed(texts);
        if !texts.is_empty() {
            self.app.metrics.observe(
                "muninn_embed_seconds",
                &[("lane", "ingest")],
                t.elapsed().as_secs_f64(),
            );
            self.app
                .note_embed_failures(Some(self.repo), "ingest", texts.len(), &v);
        }
        v
    }
}

/// One `git cat-file --batch` response: `<sha> <type> <size>\n<bytes>\n`, or `<name> missing\n`
/// (also `ambiguous`). Outer None when the stream ended or broke.
fn read_batch_entry(r: &mut impl std::io::BufRead) -> Option<Option<String>> {
    use std::io::Read;
    let mut header = String::new();
    if r.read_line(&mut header).ok()? == 0 {
        return None;
    }
    let mut f = header.trim_end_matches('\n').rsplitn(3, ' ');
    let (size, typ) = (f.next(), f.next());
    // `<name> missing`: the last field is a word, never a size.
    let Some(size) = size.and_then(|s| s.parse::<usize>().ok()) else {
        return Some(None);
    };
    if typ != Some("blob") || size > MAX_FILE {
        std::io::copy(&mut r.take(size as u64 + 1), &mut std::io::sink()).ok()?;
        return Some(None);
    }
    let mut buf = vec![0u8; size + 1];
    r.read_exact(&mut buf).ok()?;
    buf.pop(); // trailing newline
    Some(String::from_utf8(buf).ok())
}

/// Paths that change between `base` and `after`: (deleted, upserted). With `base` None or all
/// zero, every path of the tree at `after` is an upsert. Excluded and ignored paths are left out
/// of the upserts. None when git fails (unknown revision, broken mirror), which callers must not
/// take for "nothing changed". Paths are NUL-separated, so unusual names arrive unquoted.
pub fn plan_changes(
    dir: &PathBuf,
    base: Option<&str>,
    after: &str,
) -> Option<(Vec<String>, Vec<String>)> {
    let zero = |s: &str| s.chars().all(|c| c == '0');
    let (mut deletes, mut upserts) = (Vec::new(), Vec::new());
    match base.filter(|b| !zero(b)) {
        None => {
            let ls = git(dir, &["ls-tree", "-r", "-z", "--name-only", after])?;
            upserts.extend(
                ls.split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).into_owned()),
            );
        }
        Some(b) => {
            let d = git(
                dir,
                &["diff", "--name-status", "--no-renames", "-z", b, after],
            )?;
            let mut f = d.split(|b| *b == 0).filter(|p| !p.is_empty());
            while let (Some(st), Some(p)) = (f.next(), f.next()) {
                let p = String::from_utf8_lossy(p).into_owned();
                if st == b"D" {
                    deletes.push(p);
                } else {
                    upserts.push(p);
                }
            }
        }
    }
    let ignore = read_ignore(dir, after);
    upserts.retain(|p| !excluded(p) && !ignore_match(&ignore, p));
    Some((deletes, upserts))
}

/// Changes between two revs with every upserted text read; `before` None or all-zero means the
/// full tree at `after`. Ingest itself reads the texts window by window (`BLOB_WINDOW`).
pub fn git_changes(dir: &PathBuf, before: Option<&str>, after: &str) -> Vec<Change> {
    let Some((deletes, paths)) = plan_changes(dir, before, after) else {
        return Vec::new();
    };
    let mut out: Vec<Change> = deletes
        .into_iter()
        .map(|path| Change::Delete { path })
        .collect();
    let blobs = read_blobs(dir, after, &paths);
    for (p, blob) in paths.into_iter().zip(blobs) {
        match blob {
            Some(text) => out.push(Change::Upsert { path: p, text }),
            None => out.push(Change::Delete { path: p }), // binary/oversize: ensure not indexed
        }
    }
    out
}

/// Per-repo `.muninn-ignore` (gitignore-style) read from the committed tree: one glob per line,
/// `#` comments and blank lines skipped. Lets a repo keep generated/data files out of the index.
/// `MUNINN_IGNORE_FILES` (comma-separated) names other files to read as well, e.g. an ignore file
/// your repos already carry for another tool.
fn read_ignore(dir: &PathBuf, rev: &str) -> Vec<String> {
    let names = std::env::var("MUNINN_IGNORE_FILES").unwrap_or_else(|_| ".muninn-ignore".into());
    names
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .filter_map(|n| git(dir, &["show", &format!("{rev}:{n}")]))
        .flat_map(|b| {
            String::from_utf8_lossy(&b)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Minimal matcher: `dir/` matches that dir and everything under it, `*.ext` matches a suffix,
/// anything else matches the exact path or that path as a directory prefix.
fn ignore_match(pats: &[String], path: &str) -> bool {
    pats.iter().any(|pat| {
        if let Some(d) = pat.strip_suffix('/') {
            path == d || path.starts_with(&format!("{d}/"))
        } else if let Some(ext) = pat.strip_prefix('*') {
            path.ends_with(ext)
        } else {
            path == pat || path.starts_with(&format!("{pat}/"))
        }
    })
}

/// Removes a running job's progress from `App::running` when the job ends, panics included.
struct RunningGuard<'a> {
    list: &'a Mutex<Vec<Arc<Progress>>>,
    p: Arc<Progress>,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.list
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|x| !Arc::ptr_eq(x, &self.p));
    }
}

impl App {
    pub fn new(repos_dir: PathBuf, secret: Option<String>) -> Arc<Self> {
        Self::with_backends(repos_dir, secret, None, None, None)
    }

    /// Attach Postgres storage and the model clients. Call `init_registry` before serving and
    /// `load_repos` to load previously indexed repos.
    pub fn with_backends(
        repos_dir: PathBuf,
        secret: Option<String>,
        store: Option<Arc<PgStore>>,
        emb: Option<Box<dyn Embedder>>,
        rr: Option<Box<dyn Reranker>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            repos_dir,
            secret,
            graph_cache: Default::default(),
            indexes: muninn_core::IndexCache::new(
                store.clone(),
                muninn_core::cache::budget_from_env(),
            ),
            queue: Default::default(),
            worker: std::sync::Once::new(),
            running: Default::default(),
            last_rate: Mutex::new(0.0),
            load_done: AtomicU64::new(0),
            embed_done: AtomicU64::new(0),
            load_total: AtomicU64::new(0),
            lag_ms: AtomicU64::new(0),
            pushes: AtomicU64::new(0),
            store,
            emb,
            rr,
            qcache: Default::default(),
            registry: Default::default(),
            heads: Default::default(),
            stale: Default::default(),
            metrics: Default::default(),
            status_cache: Mutex::new(None),
            repos_cache: Default::default(),
            live_texts: Default::default(),
            live_loaded: Default::default(),
            graph_building: Default::default(),
            graph_ver: Mutex::new(None),
            req_seq: AtomicU64::new(0),
            epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }

    /// Registers every previously indexed repo and loads them from Postgres one at a time, off
    /// the request path, while they fit MUNINN_INDEX_BUDGET_MB; the rest load on first use.
    /// Repos disabled in the registry stay unregistered and unloaded.
    pub fn load_repos(&self) {
        let Some(s) = &self.store else { return };
        // The store only holds enrolled repos (webhook-indexed), so load all of them; a prefix filter
        // here silently dropped enrolled repos from search after every restart.
        let repos: Vec<String> = s
            .repos()
            .into_iter()
            .filter(|r| !self.repo_disabled(r))
            .collect();
        self.load_total.store(repos.len() as u64, Ordering::Relaxed);
        for r in &repos {
            self.indexes.register(r);
            self.note_default_branch(r);
        }
        self.share_default_branches(&repos);
        for r in repos {
            if self.indexes.preload(&r) {
                self.clear_query_cache();
            }
            self.load_done.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Enrolled mirrors (webhook hook installed, or registered with `POST /repos`) that hold no
    /// indexed files: the store was reset or a push was lost. Sorted.
    pub fn missing_repos(&self) -> Vec<String> {
        let loaded: HashSet<String> = match &self.store {
            Some(s) => s.repos().into_iter().collect(),
            None => self.indexes.names().into_iter().collect(),
        };
        let registered: Vec<String> = self
            .registry
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.enabled)
            .map(|r| r.name.clone())
            .collect();
        let mut v: Vec<String> = std::fs::read_dir(&self.repos_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("hooks/reference-transaction").exists())
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_suffix(".git")
                    .map(String::from)
            })
            .chain(registered.into_iter().filter(|r| self.repo_dir(r).exists()))
            .filter(|r| !loaded.contains(r) && self.repo_allowed(r))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Records `repo`'s default branch (its mirror's HEAD) with the index cache, so unfiltered
    /// searches show a chunk that is on several branches under it. Returns it.
    pub fn note_default_branch(&self, repo: &str) -> Option<String> {
        let head = head_branch(&self.repo_dir(repo));
        self.indexes.set_default_branch(repo, head.as_deref());
        head
    }

    /// Tells the store which branches' lines win for chunk definitions (/symbols/chunk,
    /// explain_symbol without SCIP): the default branches of `repos`.
    fn share_default_branches(&self, repos: &[String]) {
        if let Some(s) = &self.store {
            let v: std::collections::BTreeSet<String> = repos
                .iter()
                .filter_map(|r| self.indexes.default_branch(r))
                .collect();
            s.set_preferred_branches(v.into_iter().collect());
        }
    }

    /// The branch a request without one reads: the mirror's HEAD branch, else main.
    pub fn default_branch(&self, repo: &str) -> String {
        self.indexes
            .default_branch(repo)
            .or_else(|| head_branch(&self.repo_dir(repo)))
            .unwrap_or_else(|| "main".into())
    }

    /// Queues a full walk of every committed branch with file rows stored before per-file line
    /// spans were kept (`ix_files.spans` null). Their hits showed the lines of the first file
    /// version that produced each chunk (content hashes do not cover the position), so a
    /// function that moved kept reporting its old lines. The walk re-chunks those files (no
    /// embedding: the chunks exist) and rewrites the rows. Returns the queued (repo, branch).
    pub fn heal_spans(self: &Arc<Self>) -> Vec<(String, String)> {
        let Some(s) = &self.store else {
            return vec![];
        };
        let mut out = Vec::new();
        for (repo, branch) in s.branches_without_spans() {
            if branch == muninn_core::LIVE || !self.repo_allowed(&repo) {
                continue;
            }
            let dir = self.repo_dir(&repo);
            let Some(sha) = resolve_commit(&dir, &format!("refs/heads/{branch}")) else {
                continue;
            };
            let mut job = Job::new(JobKind::Heal, &repo, &branch, &sha);
            job.full = true;
            self.enqueue(job);
            out.push((repo, branch));
        }
        if !out.is_empty() {
            eprintln!(
                "{}",
                json!({"event": "heal_spans_queued", "branches": out.len(),
                    "first": out.iter().take(20).map(|(r, b)| format!("{r}@{b}")).collect::<Vec<_>>()})
            );
        }
        out
    }

    /// Queues a full index of every missing enrolled repo at its HEAD branch (startup self-heal).
    pub fn heal_missing(self: &Arc<Self>) {
        for repo in self.missing_repos() {
            let dir = self.repo_dir(&repo);
            let (Some(head), Some(sha)) = (head_branch(&dir), resolve_commit(&dir, "HEAD")) else {
                continue;
            };
            let mut job = Job::new(JobKind::Heal, &repo, &head, &sha);
            job.full = true;
            let (position, _) = self.enqueue(job);
            eprintln!(
                "{}",
                json!({"event": "heal_queued", "repo": repo, "branch": head, "position": position})
            );
        }
    }

    /// Low-priority fill of chunks that were stored without an embedding.
    pub fn embed_missing(&self) {
        let (Some(s), Some(e)) = (&self.store, &self.emb) else {
            return;
        };
        loop {
            let rows = s.missing_emb(64);
            if rows.is_empty() {
                break;
            }
            let mut ok = 0;
            for b in rows.chunks(muninn_core::EMBED_BATCH) {
                let texts: Vec<String> = b.iter().map(|r| r.2.clone()).collect();
                let mut vs = e.embed(&texts);
                if vs.iter().any(|v| v.len() != muninn_core::pg::DIM) {
                    vs = texts
                        .iter()
                        .map(|t| e.embed(std::slice::from_ref(t)).pop().unwrap_or_default())
                        .collect();
                }
                self.note_embed_failures(None, "backfill", texts.len(), &vs);
                for (r, v) in b.iter().zip(vs) {
                    if v.len() == muninn_core::pg::DIM {
                        s.set_emb(&r.0, &r.1, &v);
                        ok += 1;
                    }
                }
            }
            self.embed_done.fetch_add(ok, Ordering::Relaxed);
            if ok == 0 {
                break;
            }
            self.clear_query_cache();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Counts and logs chunk texts the embedder returned no vector for. They are stored without
    /// one (`emb_v` 0) and `embed_missing` retries them; this makes the failure visible.
    pub fn note_embed_failures(
        &self,
        repo: Option<&str>,
        stage: &str,
        asked: usize,
        got: &[Vec<f32>],
    ) -> usize {
        let ok = got
            .iter()
            .take(asked)
            .filter(|v| v.len() == muninn_core::pg::DIM)
            .count();
        let failed = asked - ok;
        if failed > 0 {
            self.metrics.inc(
                "muninn_embed_failed_total",
                &[("stage", stage)],
                failed as f64,
            );
            eprintln!(
                "{}",
                json!({"event": "embed_failed", "stage": stage, "repo": repo, "texts": failed, "of": asked})
            );
        }
        failed
    }

    /// Chunks still waiting for a current-version embedding (0 once the backfill is done).
    pub fn embed_pending(&self) -> i64 {
        self.store.as_ref().map_or(0, |s| s.missing_emb_count())
    }

    /// Drops every cached /search response; call after anything that changes search results.
    pub fn clear_query_cache(&self) {
        self.qcache.lock().unwrap().clear();
    }

    /// Whether any ingest job is running (search results then change file by file).
    pub fn ingesting(&self) -> bool {
        self.running.lock().map(|r| !r.is_empty()).unwrap_or(true)
    }

    /// Nothing queued, nothing running.
    pub fn ingest_idle(&self) -> bool {
        self.queue.idle() && !self.ingesting()
    }

    pub fn repo_dir(&self, name: &str) -> PathBuf {
        if let Some(m) = self
            .registry
            .lock()
            .unwrap()
            .get(name)
            .and_then(|r| r.mirror.clone())
        {
            return PathBuf::from(m);
        }
        let bare = self.repos_dir.join(format!("{name}.git"));
        if bare.exists() {
            bare
        } else {
            self.repos_dir.join(name)
        }
    }

    /// Whether `repo` may be indexed: its registry row decides; a repo without one is allowed
    /// when `MUNINN_INDEX_ONLY` is unset or lists it (on start every listed name is seeded).
    pub fn repo_allowed(&self, repo: &str) -> bool {
        match self.registry.lock().unwrap().get(repo) {
            Some(r) => r.enabled,
            None => index_allowed(repo),
        }
    }

    /// Disabled on purpose (`DELETE /repos/{name}`).
    pub fn repo_disabled(&self, repo: &str) -> bool {
        self.registry
            .lock()
            .unwrap()
            .get(repo)
            .is_some_and(|r| !r.enabled)
    }

    /// Whether indexd runs SCIP for `repo` after a push to main/master.
    pub fn scip_enabled(&self, repo: &str) -> bool {
        self.registry
            .lock()
            .unwrap()
            .get(repo)
            .is_none_or(|r| r.scip)
    }

    /// Adds `job` to the ingest queue (folded into a waiting job of the same branch) and makes
    /// sure the worker runs. Returns (1-based position, folded).
    pub fn enqueue(self: &Arc<Self>, job: Job) -> (usize, bool) {
        let r = self.queue.push(job);
        self.start_worker();
        r
    }

    /// Starts the single ingest worker once. It holds the app only while it runs a job, and
    /// exits when the app is dropped.
    fn start_worker(self: &Arc<Self>) {
        self.worker.call_once(|| {
            let weak = Arc::downgrade(self);
            let spawned = std::thread::Builder::new()
                .name("muninn-ingest".into())
                .spawn(move || {
                    loop {
                        let Some(app) = weak.upgrade() else { break };
                        if let Some(job) = app.queue.pop_wait(Duration::from_secs(1)) {
                            app.run_job(job);
                            app.queue.finish();
                        }
                    }
                });
            if let Err(e) = spawned {
                eprintln!(
                    "{}",
                    json!({"event": "ingest_worker_failed", "error": e.to_string()})
                );
            }
        });
    }

    /// Runs one queued job on the ingest lane, records its outcome, and starts SCIP after a
    /// push to main/master. A panic is logged and the worker carries on.
    pub fn run_job(self: &Arc<Self>, job: Job) {
        let t = Instant::now();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            muninn_core::with_lane(muninn_core::Lane::Ingest, || self.index_job(&job))
        }));
        let (result, n) = match r {
            Ok(Ok(n)) => ("ok", n),
            Ok(Err(e)) => {
                eprintln!(
                    "{}",
                    json!({"event": "ingest_failed", "repo": job.repo, "branch": job.branch, "kind": job.kind, "error": e})
                );
                // A job that stopped part-way may have committed some files.
                self.clear_query_cache();
                ("error", 0)
            }
            Err(_) => {
                self.clear_query_cache();
                eprintln!(
                    "{}",
                    json!({"event": "ingest_panicked", "repo": job.repo, "branch": job.branch, "kind": job.kind})
                );
                ("panic", 0)
            }
        };
        let kind = job.kind.as_str();
        self.metrics.inc(
            "muninn_ingest_jobs_total",
            &[("kind", kind), ("result", result)],
            1.0,
        );
        self.metrics.observe(
            "muninn_ingest_job_seconds",
            &[("kind", kind)],
            t.elapsed().as_secs_f64(),
        );
        self.lag_ms
            .store(now_ms().saturating_sub(job.queued_ms), Ordering::Relaxed);
        if job.kind == JobKind::Push {
            self.pushes.fetch_add(1, Ordering::Relaxed);
        }
        if result == "ok" && (n > 0 || job.kind != JobKind::Reconcile) {
            eprintln!(
                "{}",
                json!({"event": "indexed", "repo": job.repo, "branch": job.branch, "kind": job.kind,
                    "files": n, "ms": t.elapsed().as_millis() as u64})
            );
        }
        let scip_after = match job.kind {
            JobKind::Push | JobKind::Enroll => true,
            JobKind::Reconcile | JobKind::Heal | JobKind::Initial => false,
        } || (job.kind == JobKind::Reconcile && n > 0);
        let default_branch = || {
            self.indexes
                .default_branch(&job.repo)
                .is_some_and(|b| b == job.branch)
        };
        if result == "ok"
            && scip_after
            && (job.branch == "main" || job.branch == "master" || default_branch())
            && std::env::var("MUNINN_SCIP").as_deref() != Ok("0")
            && self.scip_enabled(&job.repo)
        {
            let (a3, r3, b3) = (self.clone(), job.repo.clone(), job.branch.clone());
            std::thread::spawn(move || match symbols::index_repo(&a3, &r3, &b3) {
                Ok(v) => {
                    if let Some(why) = v["skipped"].as_str() {
                        symbols::log_skip_once(&r3, why);
                    }
                }
                Err(e) => eprintln!(
                    "{{\"event\":\"symbols_reindex_failed\",\"repo\":\"{r3}\",\"error\":{}}}",
                    json!(e)
                ),
            });
        }
    }

    /// Indexes `after` on `branch` right away (not through the queue), diffing from `before`
    /// unless a newer indexed commit is recorded; `before` None walks the full tree. Returns the
    /// number of files processed.
    pub fn index_push(&self, repo: &str, branch: &str, before: Option<&str>, after: &str) -> usize {
        let mut job = Job::new(JobKind::Push, repo, branch, after);
        job.before = before.map(String::from);
        job.full = before.is_none();
        self.index_job(&job).unwrap_or_else(|e| {
            eprintln!(
                "{}",
                json!({"event": "ingest_failed", "repo": repo, "branch": branch, "error": e})
            );
            self.clear_query_cache();
            0
        })
    }

    /// The commit `branch` of `repo` was last fully indexed at.
    pub fn indexed_sha(&self, repo: &str, branch: &str) -> Option<String> {
        self.heads
            .lock()
            .unwrap()
            .get(&(repo.to_string(), branch.to_string()))
            .cloned()
    }

    fn set_indexed_sha(&self, repo: &str, branch: &str, sha: &str) {
        if let Some(s) = &self.store {
            s.set_indexed_sha(repo, branch, sha);
        }
        self.repos_cache.mark_stale();
        self.heads
            .lock()
            .unwrap()
            .insert((repo.into(), branch.into()), sha.into());
    }

    /// One ingest: resolve `after`, diff from the recorded indexed commit (else the job's
    /// `before`, else the full tree), stream blobs `BLOB_WINDOW` files at a time through core's
    /// pipelined ingest (chunk, embed, write), and record `after` as indexed once every file is in. Errors
    /// (unknown commit, git failure) leave the recorded commit alone, so reconcile retries.
    pub fn index_job(&self, job: &Job) -> Result<usize, String> {
        let (repo, branch) = (job.repo.as_str(), job.branch.as_str());
        if !self.repo_allowed(repo) {
            eprintln!(
                "{}",
                json!({"event": "skipped", "repo": repo, "reason": "not enabled (MUNINN_INDEX_ONLY or POST /repos)"})
            );
            return Ok(0);
        }
        let dir = self.repo_dir(repo);
        let after = resolve_commit(&dir, &job.after)
            .ok_or_else(|| format!("{} is not a commit in {repo}", job.after))?;
        if self.indexes.default_branch(repo) != head_branch(&dir) {
            self.note_default_branch(repo);
            let names = self.indexes.names();
            self.share_default_branches(&names);
        }
        let recorded = self.indexed_sha(repo, branch);
        if !job.full && recorded.as_deref() == Some(after.as_str()) {
            return Ok(0);
        }
        let base = if job.full {
            None
        } else {
            recorded
                .filter(|s| resolve_commit(&dir, s).is_some())
                .or_else(|| {
                    job.before
                        .clone()
                        .filter(|s| resolve_commit(&dir, s).is_some())
                })
        };
        let (mut deletes, upserts) = plan_changes(&dir, base.as_deref(), &after)
            .ok_or_else(|| format!("git could not list the changes of {repo} at {after}"))?;
        if base.is_none()
            && let Some(s) = &self.store
        {
            // A full walk also drops what the tree no longer has (a lost delete, a new ignore).
            let keep: HashSet<&str> = upserts.iter().map(String::as_str).collect();
            deletes.extend(
                s.branch_paths(repo, branch)
                    .into_iter()
                    .filter(|p| !keep.contains(p.as_str())),
            );
        }
        let n = deletes.len() + upserts.len();
        let progress = Arc::new(Progress::new(repo, branch, job.kind, n as u64));
        self.running.lock().unwrap().push(progress.clone());
        let guard = RunningGuard {
            list: &self.running,
            p: progress.clone(),
        };
        let ix = self.indexes.get_or_create(repo);
        // Deletes first, then the upserts' blobs read BLOB_WINDOW files at a time; chunking,
        // embedding and Postgres writes run pipelined (muninn_core::ingest), and the index lock is
        // only held for the in-memory steps, so searches and live edits interleave with ingest.
        let read_failed: Mutex<bool> = Mutex::new(false);
        let changes = BlobStream {
            dir: &dir,
            commit: &after,
            deletes: deletes.into_iter(),
            upserts: &upserts,
            next: 0,
            window: Vec::new().into_iter(),
            failed: &read_failed,
        };
        let emb = self.emb.as_deref().map(|inner| MeteredEmbedder {
            app: self,
            inner,
            repo,
        });
        let tick = |k: u64| {
            progress.done.fetch_add(k, Ordering::Relaxed);
        };
        muninn_core::ingest::ingest(
            &ix,
            branch,
            emb.as_ref().map(|e| e as &dyn Embedder),
            changes,
            &tick,
        );
        ix.lock().unwrap().finish_memory();
        if let Some(s) = &self.store {
            s.gc(repo);
        }
        if *read_failed.lock().unwrap() {
            // The files read before the failure stay indexed; the commit is not recorded, so the
            // next push or reconcile diffs from the last complete one again.
            drop(guard);
            self.clear_query_cache();
            return Err(format!("git cat-file failed in {repo} at {after}"));
        }
        self.set_indexed_sha(repo, branch, &after);
        let elapsed = now_ms().saturating_sub(progress.started_ms).max(1);
        if n > 0 {
            *self.last_rate.lock().unwrap() = n as f64 * 60_000.0 / elapsed as f64;
        }
        self.metrics.inc("muninn_ingest_files_total", &[], n as f64);
        drop(guard);
        self.clear_query_cache();
        release_free_memory();
        Ok(n)
    }

    /// Applies a working-tree snapshot to the repo's live overlay. `files` maps path -> text, or null
    /// for a deleted file. A file equal to its committed version leaves the overlay; with `full`,
    /// overlay paths missing from `files` are reverted too. Returns (upserted, deleted, reverted).
    pub fn live_update(
        &self,
        repo: &str,
        files: Vec<(String, Option<String>)>,
        full: bool,
    ) -> (usize, usize, usize) {
        let Some(ix) = self.indexes.get(repo) else {
            return (0, 0, 0);
        };
        let (mut up, mut del, mut rev) = (0, 0, 0);
        let sent: std::collections::HashSet<String> = files.iter().map(|f| f.0.clone()).collect();
        for (path, text) in files {
            match text {
                None => {
                    let mut i = ix.lock().unwrap();
                    if i.base_has(&path, None) {
                        i.live_delete(&path);
                        self.set_live_text(repo, &path, Some(None));
                        del += 1;
                    } else {
                        i.live_revert(&path);
                        self.set_live_text(repo, &path, None);
                    }
                }
                Some(text) => {
                    let sha = muninn_core::chunk::sha_hex(text.as_bytes());
                    let prepared = {
                        let mut i = ix.lock().unwrap();
                        if i.base_has(&path, Some(&sha)) {
                            i.live_revert(&path);
                            self.set_live_text(repo, &path, None);
                            rev += 1;
                            continue;
                        }
                        i.prepare(muninn_core::LIVE, &path, &text)
                    };
                    self.set_live_text(repo, &path, Some(Some(&text)));
                    if let Some(p) = prepared {
                        let texts = p.texts();
                        let vecs = self.emb.as_deref().map(|e| e.embed(&texts));
                        if let Some(v) = &vecs {
                            self.note_embed_failures(Some(repo), "live", texts.len(), v);
                        }
                        ix.lock().unwrap().commit(p, vecs);
                        up += 1;
                    }
                }
            }
        }
        if full {
            let mut i = ix.lock().unwrap();
            for (path, _) in i.live_paths() {
                if !sent.contains(&path) {
                    i.live_revert(&path);
                    self.set_live_text(repo, &path, None);
                    rev += 1;
                }
            }
        }
        self.clear_query_cache();
        (up, del, rev)
    }

    /// Records (Some) or forgets (None) the working-tree text of `repo:path`; Some(None) marks
    /// it deleted in the working tree. Unchanged texts are not rewritten to the store.
    fn set_live_text(&self, repo: &str, path: &str, v: Option<Option<&str>>) {
        self.load_live_texts(repo);
        let key = (repo.to_string(), path.to_string());
        let mut m = self.live_texts.lock().unwrap();
        let changed = match &v {
            None => m.contains_key(&key),
            Some(t) => m.get(&key).map(|o| o.as_deref()) != Some(*t),
        };
        match v {
            None => {
                m.remove(&key);
            }
            Some(t) => {
                m.insert(key, t.map(String::from));
            }
        }
        drop(m);
        if changed && let Some(s) = &self.store {
            match v {
                None => s.del_live_text(repo, path),
                Some(t) => s.put_live_text(repo, path, t),
            }
        }
    }

    /// The working-tree text of `repo:path` from the live overlay: Some(Some) edited,
    /// Some(None) deleted in the working tree, None not in the overlay.
    pub fn live_text(&self, repo: &str, path: &str) -> Option<Option<String>> {
        self.load_live_texts(repo);
        self.live_texts
            .lock()
            .unwrap()
            .get(&(repo.to_string(), path.to_string()))
            .cloned()
    }

    /// Once per repo and process: the stored live texts into memory, which is authoritative
    /// from then on.
    fn load_live_texts(&self, repo: &str) {
        let Some(s) = &self.store else { return };
        if !self.live_loaded.lock().unwrap().insert(repo.to_string()) {
            return;
        }
        let rows = s.live_texts(repo);
        let mut m = self.live_texts.lock().unwrap();
        for (path, text) in rows {
            m.entry((repo.to_string(), path)).or_insert(text);
        }
    }
}

/// Returns free heap pages to the kernel. glibc keeps memory freed after a repo load or an ingest
/// (Postgres result rows, chunk text, embedding batches) resident until a trim; that was about
/// 80 MB after startup alone with 20 repos.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: malloc_trim only walks glibc's own heaps; it takes no pointers from us.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn index_allowed(repo: &str) -> bool {
    std::env::var("MUNINN_INDEX_ONLY").map_or(true, |v| v.split(',').any(|r| r.trim() == repo))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn verify(secret: &str, body: &[u8], sig: &str) -> bool {
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    m.update(body);
    hex::decode(sig.trim_start_matches("sha256=")).is_ok_and(|s| m.verify_slice(&s).is_ok())
}

#[derive(Deserialize)]
struct LiveReq {
    repo: String,
    files: std::collections::BTreeMap<String, Option<String>>,
    #[serde(default)]
    full: bool,
}

/// POST /live: working-tree snapshot from muninn-watch (see App::live_update). Its embeddings
/// run on the ingest lane: in the default fill lane they waited behind the embedding backfill for
/// up to the gate's 600 s.
async fn live(State(app): State<Arc<App>>, Json(r): Json<LiveReq>) -> Json<Value> {
    let res = tokio::task::spawn_blocking(move || {
        muninn_core::with_lane(muninn_core::Lane::Ingest, || {
            app.live_update(&r.repo, r.files.into_iter().collect(), r.full)
        })
    })
    .await;
    match res {
        Ok((up, del, rev)) => Json(json!({"upserted": up, "deleted": del, "reverted": rev})),
        Err(_) => Json(json!({"error": "live update failed"})),
    }
}

/// POST /webhook/push: checks the signature and the allowlist, queues the push and answers
/// 202 {"queued": true, "position": N} without waiting for the ingest.
async fn webhook(
    State(app): State<Arc<App>>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<Value>) {
    let t0 = now_ms();
    // Fail closed: the route skips the bearer, so the HMAC is its only authentication.
    let Some(sec) = app.secret.as_deref().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "MUNINN_WEBHOOK_SECRET is not set"})),
        );
    };
    let sig = h
        .get("x-gitea-signature")
        .or_else(|| h.get("x-hub-signature-256"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify(sec, &body, sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad signature"})),
        );
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad json"}))),
    };
    let (Some(r), Some(after), Some(repo)) = (
        v["ref"].as_str(),
        v["after"].as_str(),
        v["repository"]["name"].as_str(),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing ref/after/repository.name"})),
        );
    };
    let branch = r.trim_start_matches("refs/heads/").to_string();
    let before = v["before"]
        .as_str()
        .filter(|b| !b.is_empty() && !b.chars().all(|c| c == '0'))
        .map(String::from);
    if !push_args_ok(repo, &branch, before.as_deref(), after) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad repository.name, ref, before or after"})),
        );
    }
    if !app.repo_allowed(repo) {
        app.metrics
            .inc("muninn_pushes_total", &[("result", "rejected")], 1.0);
        eprintln!(
            "{}",
            json!({"event": "skipped", "repo": repo, "reason": "not enabled (MUNINN_INDEX_ONLY or POST /repos)"})
        );
        return (
            StatusCode::OK,
            Json(json!({"queued": false, "reason": "repo is not enabled"})),
        );
    }
    // Answer at once: the hook's curl gives up after 5 s, and a handler that waited for the
    // ingest lost the push when it did. The queue folds pushes to the same branch together.
    let mut job = Job::new(JobKind::Push, repo, &branch, after);
    job.full = before.is_none();
    job.before = before;
    job.queued_ms = t0;
    let (position, coalesced) = app.enqueue(job);
    app.metrics.inc(
        "muninn_pushes_total",
        &[("result", if coalesced { "coalesced" } else { "queued" })],
        1.0,
    );
    (
        StatusCode::ACCEPTED,
        Json(json!({"queued": true, "position": position, "coalesced": coalesced})),
    )
}

#[derive(Deserialize, Default)]
struct Q {
    q: String,
    /// One repo, a comma list, or none (every repo).
    repo: Option<String>,
    branch: Option<String>,
    mode: Option<Mode>,
    k: Option<usize>,
    /// Glob on the hit path (see `glob_match`).
    path: Option<String>,
    /// Exact chunk kind, e.g. `function_item` or `window`.
    kind: Option<String>,
    /// 0..=50 lines around the chunk; replaces `snippet` with the chunk's full lines from git.
    context: Option<usize>,
    /// Query expansion: `none`, `heuristic` (default, or `MUNINN_EXPAND`), `llm`, `both`.
    /// Expansion terms go to BM25 only; an LLM HyDE line is added to the embedded text.
    expand: Option<String>,
    /// Comma-separated path globs; hits whose path matches any are dropped.
    exclude: Option<String>,
    /// Who asked (`X-Muninn-Client`, else the User-Agent), for the search log line.
    #[serde(skip)]
    client: Option<String>,
}

/// A comma-separated list (repo names, globs), trimmed, empty items dropped.
fn repo_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

fn env_usize(k: &str, default: usize) -> usize {
    std::env::var(k)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Paths demoted by default: tests, fixtures, vendored and generated code.
const DEMOTE_DEFAULT: &str = "**/test/**,**/tests/**,**/__tests__/**,**/testdata/**,**/fixtures/**,\
*_test.*,*.test.*,*.spec.*,test_*.py,*Tests.swift,**/vendor/**,**/third_party/**,**/node_modules/**,\
*.min.js,*.generated.*,*.pb.go,*_pb2.py,**/generated/**";

/// Query words that switch the demotion off: the caller is looking for exactly those files.
const DEMOTE_OFF_WORDS: &[&str] = &[
    "test",
    "tests",
    "testing",
    "spec",
    "fixture",
    "fixtures",
    "vendor",
    "vendored",
    "generated",
    "mock",
    "mocks",
];

/// A small score factor for test, vendor and generated paths (`MUNINN_DEMOTE_PATHS`, comma
/// globs; `MUNINN_DEMOTE_FACTOR`, default 0.85, 1 turns it off), so with equal evidence the
/// implementation ranks above its tests. Off for a query that mentions tests, vendor code etc.
struct Demote {
    factor: f64,
    globs: &'static [String],
}

impl Demote {
    fn for_query(q: &str) -> Self {
        static G: std::sync::OnceLock<(f64, Vec<String>)> = std::sync::OnceLock::new();
        let (f, globs) = G.get_or_init(|| {
            let f = std::env::var("MUNINN_DEMOTE_FACTOR")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|f| (0.0..=1.0).contains(f))
                .unwrap_or(0.85);
            let g = std::env::var("MUNINN_DEMOTE_PATHS").unwrap_or_else(|_| DEMOTE_DEFAULT.into());
            (f, repo_list(&g))
        });
        let off = muninn_core::rank::tokenize(q)
            .iter()
            .any(|w| DEMOTE_OFF_WORDS.contains(&w.as_str()));
        Self {
            factor: if off { 1.0 } else { *f },
            globs,
        }
    }

    fn demoted(&self, path: &str) -> bool {
        self.factor < 1.0 && self.globs.iter().any(|g| glob_match(g, path))
    }

    /// The score of a hit at `path`: lowered by the factor (a negative score moves away from
    /// zero by the same share).
    fn score(&self, path: &str, s: f64) -> f64 {
        if !self.demoted(path) {
            s
        } else if s >= 0.0 {
            s * self.factor
        } else {
            s * (2.0 - self.factor)
        }
    }
}

/// The LLM expander, built once from the environment on first use (`MUNINN_CHAT_URL`,
/// `MUNINN_CHAT_MODEL`, `MUNINN_EXPAND_TIMEOUT_MS`).
fn llm_expander() -> &'static muninn_core::expand::HttpChatExpander {
    static E: std::sync::OnceLock<muninn_core::expand::HttpChatExpander> =
        std::sync::OnceLock::new();
    E.get_or_init(muninn_core::expand::HttpChatExpander::from_env)
}

/// Expansion mode for a request: the `expand` parameter, else `MUNINN_EXPAND`, else heuristic
/// for lexical searches and none otherwise. On 126 real task-style queries (2026-10-31) the
/// heuristic identifier joins lifted lexical recall@10 by 0.055 but cost hybrid 0.015, because
/// the joined terms pull BM25 towards near-miss identifiers that then displace dense hits.
fn expand_mode(q: &Q, search_mode: Mode) -> muninn_core::ExpandMode {
    q.expand
        .as_deref()
        .or(std::env::var("MUNINN_EXPAND").ok().as_deref())
        .and_then(|m| m.parse().ok())
        .unwrap_or(if search_mode == Mode::Lexical {
            muninn_core::ExpandMode::Heuristic
        } else {
            muninn_core::ExpandMode::None
        })
}

/// Expands `q` for `mode`. Returns the expansion, the BM25 query and the text to embed. With an
/// LLM expansion the identifiers go to every stage (BM25, embedder, and the caller reranks with
/// the same expanded query): that is what measured +0.06 recall@10 on real queries, while
/// identifiers on the BM25 side alone did nothing. Heuristic terms go to BM25 only.
fn expand_query(
    q: &str,
    mode: muninn_core::ExpandMode,
    search_mode: Mode,
) -> (muninn_core::Expansion, String, String) {
    use muninn_core::{ExpandMode, Expander};
    let e = match mode {
        ExpandMode::None => muninn_core::Expansion::default(),
        ExpandMode::Heuristic => {
            if search_mode == Mode::Semantic {
                muninn_core::Expansion::default()
            } else {
                muninn_core::heuristic_expand(q)
            }
        }
        ExpandMode::Llm => llm_expander().expand(q),
        ExpandMode::Both => llm_expander()
            .expand(q)
            .merge(muninn_core::heuristic_expand(q)),
    };
    let lexical = if e.is_empty() {
        q.to_string()
    } else {
        muninn_core::lexical_query(q, &e)
    };
    let dense = match mode {
        ExpandMode::Llm | ExpandMode::Both => muninn_core::dense_text(&lexical, &e),
        _ => q.to_string(),
    };
    (e, lexical, dense)
}

/// The caller's `X-Request-Id` when it is short and plain, else a fresh id.
fn request_id(app: &App, h: &HeaderMap) -> String {
    h.get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            (1..=64).contains(&v.len())
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        })
        .map(String::from)
        .unwrap_or_else(|| app.next_request_id())
}

impl App {
    /// A process-unique request id: start time and a sequence number, in hex.
    pub fn next_request_id(&self) -> String {
        let n = self.req_seq.fetch_add(1, Ordering::Relaxed);
        format!("{:x}-{n:x}", now_ms())
    }

    /// The repos a search over `names` (None: every known repo) covers. All of them when the
    /// index cache has no budget or all are resident. Otherwise the resident ones plus at most
    /// `MUNINN_UNSCOPED_LOADS` (default 6) that are not: first those named by the global dense
    /// list (nearest first), then those with a chunk symbol equal to a query word (a cheap
    /// Postgres prefilter), so an unscoped query does not load every repo into a cache that
    /// cannot hold them. Returns the indexes and, when repos were skipped, what was routed.
    fn unscoped_indexes(
        &self,
        names: Option<&[String]>,
        rows: &[muninn_core::index::DenseRow],
        lexical_q: &str,
        mode: Mode,
    ) -> (Vec<(String, muninn_core::cache::SharedIndex)>, Value) {
        let known = self.indexes.names();
        let mut cands: Vec<String> = match names {
            Some(n) => n.iter().filter(|r| known.contains(r)).cloned().collect(),
            None => known,
        };
        cands.sort();
        cands.dedup();
        let missing: Vec<String> = cands
            .iter()
            .filter(|r| !self.indexes.is_resident(r))
            .cloned()
            .collect();
        if self.indexes.budget() == 0 || missing.is_empty() {
            return (self.indexes.select_names(cands), Value::Null);
        }
        let cap = env_usize("MUNINN_UNSCOPED_LOADS", 6);
        let mut picks: Vec<String> = Vec::new();
        for (r, _, _) in rows {
            if picks.len() >= cap {
                break;
            }
            if missing.contains(r) && !picks.contains(r) {
                picks.push(r.clone());
            }
        }
        let mut by_symbol = Vec::new();
        if mode != Mode::Semantic
            && picks.len() < cap
            && let Some(s) = &self.store
        {
            let rest: Vec<String> = missing
                .iter()
                .filter(|r| !picks.contains(r))
                .cloned()
                .collect();
            let words = symbol_words(lexical_q);
            by_symbol = s.symbol_repos(&rest, &words, (cap - picks.len()) as i64);
            picks.extend(by_symbol.iter().cloned());
        }
        let skipped = missing.len() - picks.len();
        let chosen: Vec<String> = cands
            .iter()
            .filter(|r| self.indexes.is_resident(r) || picks.contains(r))
            .cloned()
            .collect();
        let info = json!({"candidates": cands.len(), "searched": chosen.len(),
            "skipped": skipped, "loaded": picks, "by_symbol": by_symbol});
        (self.indexes.select_names(chosen), info)
    }
}

/// Lower-case words of a query that could be a symbol name (3+ characters): each word as
/// typed and its BM25 terms (`parse_config`, `parseconfig`, `parse`, `config`), at most 32.
fn symbol_words(q: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in q
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        let lw = w.to_lowercase();
        for t in std::iter::once(lw).chain(muninn_core::rank::tokenize(w)) {
            if t.chars().count() >= 3 && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out.truncate(32);
    out
}

async fn search(State(app): State<Arc<App>>, h: HeaderMap, Query(mut q): Query<Q>) -> Json<Value> {
    let rid = request_id(&app, &h);
    q.client = ["x-muninn-client", "user-agent"].iter().find_map(|k| {
        h.get(*k)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().chars().take(120).collect::<String>())
            .filter(|v| !v.is_empty())
    });
    let r2 = rid.clone();
    let h = tokio::task::spawn_blocking(move || {
        muninn_core::with_lane(muninn_core::Lane::Query, || search_blocking_id(&app, q, r2))
    });
    match tokio::time::timeout(std::time::Duration::from_secs(15), h).await {
        Ok(Ok(j)) => j,
        Ok(Err(_)) => Json(json!({"hits": [], "error": "search failed", "request_id": rid})),
        Err(_) => Json(json!({"hits": [], "error": "timeout", "request_id": rid})),
    }
}

/// Characters of chunk text after the `path symbol` header line in a rerank document.
const RERANK_DOC_CHARS: usize = 1500;

/// Characters of chunk text per rerank document: `MUNINN_RERANK_CHARS`, default
/// `RERANK_DOC_CHARS`. Measured on 126 real queries (2026-10-31): 1500 chars gives hybrid
/// recall@10 0.730, 600 chars 0.698; 20 vs 30 documents makes no difference, so the window
/// (`MUNINN_RERANK_N`) defaults to 20. Rerank is ~60% of a hybrid search's latency.
fn rerank_doc_chars() -> usize {
    std::env::var("MUNINN_RERANK_CHARS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(RERANK_DOC_CHARS)
}

/// Reranker input for a hit: a `path symbol` header line, then the start of the chunk text
/// (the snippet when the text is unavailable). Shorter than the reranker's 1500-char clip, which
/// cost up to 1.5 s for 30 documents; the header carries the context the clip used to.
fn rerank_doc(h: &muninn_core::Hit) -> String {
    let body = if h.text.is_empty() {
        &h.snippet
    } else {
        &h.text
    };
    let head = match h.symbol.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => format!("{} {s}", h.path),
        None => h.path.clone(),
    };
    let body: String = body.chars().take(rerank_doc_chars()).collect();
    format!("{head}\n{body}")
}

/// Whether reranking can change the answer. Not for a single candidate, and not when the top
/// hit is one whose repo's lexical and dense rankings both put it first (`rank::top_agree`) and
/// it strictly leads the fused list: `agreed` holds (repo, path, start_line) of those hits.
fn should_rerank(hits: &[muninn_core::Hit], agreed: &[(String, String, usize)]) -> bool {
    let [top, second, ..] = hits else {
        return false;
    };
    let top_agrees = agreed
        .iter()
        .any(|(r, p, l)| *r == top.repo && *p == top.path && *l == top.start_line);
    !(top_agrees && second.score < top.score)
}

/// Keeps at most `max_per_file` hits per (repo, path) in front; the rest follow in their
/// original order, so `k` is still reached when the diverse set is short. A no-op when there
/// are no more than `k` hits (nothing would be gained) or `max_per_file` is 0.
fn diversify(hits: Vec<muninn_core::Hit>, k: usize, max_per_file: usize) -> Vec<muninn_core::Hit> {
    if hits.len() <= k || max_per_file == 0 {
        return hits;
    }
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    let (mut keep, mut demoted) = (Vec::with_capacity(hits.len()), Vec::new());
    for h in hits {
        let n = seen.entry((h.repo.clone(), h.path.clone())).or_default();
        *n += 1;
        if *n <= max_per_file {
            keep.push(h);
        } else {
            demoted.push(h);
        }
    }
    keep.extend(demoted);
    keep
}

fn ms_since(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 1e5).round() / 100.0
}

/// One JSON line per search on stderr (the daemon's event log): what agents ask, the request
/// id, and how long each stage took. `v` is the /search response. Also feeds /metrics.
fn log_search(app: &App, q: &Q, mode: Mode, k: usize, v: &Value, rid: &str) {
    let mode_s = format!("{mode:?}").to_lowercase();
    let t = &v["timings_ms"];
    let cached = t["cached"].as_bool().unwrap_or(false);
    let secs = |f: &str| t[f].as_f64().unwrap_or(0.0) / 1000.0;
    app.metrics.inc(
        "muninn_search_total",
        &[
            ("mode", &mode_s),
            ("cached", if cached { "true" } else { "false" }),
        ],
        1.0,
    );
    app.metrics
        .observe("muninn_search_seconds", &[("mode", &mode_s)], secs("total"));
    if !cached && secs("embed") > 0.0 {
        app.metrics
            .observe("muninn_embed_seconds", &[("lane", "query")], secs("embed"));
    }
    if !cached && secs("rerank") > 0.0 {
        app.metrics
            .observe("muninn_rerank_seconds", &[], secs("rerank"));
    }
    let hits = v["hits"].as_array().map(Vec::len).unwrap_or(0);
    let top = v["hits"].get(0).map(|h| {
        let base = format!(
            "{}:{}",
            h["repo"].as_str().unwrap_or(""),
            h["path"].as_str().unwrap_or("")
        );
        match h["symbol"].as_str() {
            Some(s) => format!("{base}#{s}"),
            None => base,
        }
    });
    eprintln!(
        "{}",
        json!({
            "event": "search",
            "id": rid,
            "q": q.q.chars().take(200).collect::<String>(),
            "repo": q.repo,
            "client": q.client,
            "mode": mode,
            "k": k,
            "ms": v["timings_ms"]["total"],
            "hits": hits,
            "top": top,
            "cached": v["timings_ms"]["cached"],
            "routing": v.get("routing"),
            "timings": v["timings_ms"],
        })
    );
}

/// /search. Per request: embed the query once (non-lexical modes), search every repo in
/// parallel (`muninn_core::index::search_shared`, which holds a repo's lock only for its
/// in-memory stages), merge by score (ties keep repo-name order), filter by path/kind,
/// rerank the top `MUNINN_RERANK_N` (default 20) unless `should_rerank` says it cannot help,
/// then diversify: at most `MUNINN_MAX_PER_FILE` (default 0 = off; a cap of 3 cost a large repo
/// 0.03 recall@10 on real queries) hits per file ahead of the rest, when there are more than k. The response carries `timings_ms`:
/// `embed`, `rerank`, `total`, and `lexical`/`dense`/`fuse`/`texts` as the slowest repo's
/// stage time (repos run in parallel; merge and diversify count as `fuse`), plus `cached`.
#[cfg(test)]
fn search_blocking(app: &App, q: Q) -> Json<Value> {
    search_blocking_id(app, q, app.next_request_id())
}

/// `search_blocking` under a given request id (logged, and returned as `request_id`).
fn search_blocking_id(app: &App, q: Q, rid: String) -> Json<Value> {
    let t_total = Instant::now();
    let mode = q.mode.unwrap_or(Mode::Hybrid);
    let k = q.k.unwrap_or(10);
    let context = q.context.map(|c| c.min(50));
    let xmode = expand_mode(&q, mode);
    let key = json!([
        q.q,
        q.repo,
        q.branch,
        mode,
        k,
        q.path,
        q.kind,
        context,
        format!("{xmode:?}"),
        q.exclude
    ])
    .to_string();
    let cached = {
        let mut c = app.qcache.lock().unwrap();
        c.get(&key, Instant::now()).ok_or_else(|| c.generation())
    };
    let generation = match cached {
        Ok(mut v) => {
            v["timings_ms"] = json!({"expand": 0.0, "embed": 0.0, "lexical": 0.0, "dense": 0.0,
                "fuse": 0.0, "rerank": 0.0, "texts": 0.0, "total": ms_since(t_total), "cached": true});
            v["request_id"] = json!(rid);
            log_search(app, &q, mode, k, &v, &rid);
            return Json(v);
        }
        Err(g) => g,
    };
    let filtered = q.path.is_some() || q.kind.is_some() || q.exclude.is_some();
    let fetch = if filtered {
        (k.max(20) * 4).min(200)
    } else {
        k.max(20)
    };
    // None: every repo; a comma list with one name is a scoped search.
    let names: Option<Vec<String>> = q.repo.as_deref().map(repo_list).filter(|v| !v.is_empty());
    let scoped: Option<String> = names
        .as_ref()
        .filter(|v| v.len() == 1)
        .map(|v| v[0].clone());
    let t = Instant::now();
    let (expansion, lexical_q, dense_q) = expand_query(&q.q, xmode, mode);
    let rerank_q = match xmode {
        muninn_core::ExpandMode::Llm | muninn_core::ExpandMode::Both => lexical_q.clone(),
        _ => q.q.clone(),
    };
    let expand_ms = ms_since(t);
    let t = Instant::now();
    let qv: Option<Vec<f32>> = match (mode, app.emb.as_deref()) {
        (Mode::Lexical, _) | (_, None) => None,
        (_, Some(e)) => Some(
            e.embed(&[muninn_core::query_text(&dense_q)])
                .pop()
                .unwrap_or_default(),
        ),
    };
    let embed_ms = ms_since(t);
    let mut hits = Vec::new();
    // Poisoned lock (panicked ingest) or a panicked search thread.
    let mut busy = Vec::new();
    let mut agreed: Vec<(String, String, usize)> = Vec::new();
    let mut st = muninn_core::index::Timings::default();
    let mut routing = Value::Null;
    let t_merge;
    if let Some(repo) = &scoped {
        // One repo: its own fused ranking (unchanged by the global path below).
        let ix: Vec<(String, Arc<Mutex<Index>>)> = app.indexes.select(Some(repo));
        let results: Vec<(String, Option<muninn_core::index::RepoHits>)> = ix
            .iter()
            .map(|(n, i)| {
                let r = muninn_core::index::search_shared(
                    i,
                    &lexical_q,
                    q.branch.as_deref(),
                    mode,
                    fetch,
                    qv.as_deref(),
                );
                (n.clone(), r.ok())
            })
            .collect();
        t_merge = Instant::now();
        for (name, r) in results {
            let Some(r) = r else {
                busy.push(name);
                continue;
            };
            st = r.timings;
            if r.top_agree
                && let Some(h) = r.hits.first()
            {
                agreed.push((h.repo.clone(), h.path.clone(), h.start_line));
            }
            hits.extend(r.hits);
        }
    } else {
        // Several repos: one global dense list (cosine distances compare across repos), BM25
        // with the corpus-wide IDF, fused once; see `muninn_core::index::search_global`.
        let t = Instant::now();
        let rows: Vec<muninn_core::index::DenseRow> = match (&qv, app.store.as_deref()) {
            (Some(v), Some(s)) if mode != Mode::Lexical => s.nearest(v),
            _ => vec![],
        };
        let dense_ms = ms_since(t);
        let (ix, r) = app.unscoped_indexes(names.as_deref(), &rows, &lexical_q, mode);
        routing = r;
        let g = muninn_core::index::search_global(
            &ix,
            &lexical_q,
            q.branch.as_deref(),
            mode,
            fetch,
            qv.as_deref(),
            &rows,
        );
        t_merge = Instant::now();
        st = g.timings;
        st.dense += dense_ms;
        busy = g.busy;
        if g.top_agree
            && let Some(h) = g.hits.first()
        {
            agreed.push((h.repo.clone(), h.path.clone(), h.start_line));
        }
        hits = g.hits;
    }
    if filtered {
        let excl: Vec<String> = q.exclude.as_deref().map(repo_list).unwrap_or_default();
        hits.retain(|h| {
            q.path.as_deref().is_none_or(|p| glob_match(p, &h.path))
                && q.kind.as_deref().is_none_or(|kd| h.kind == kd)
                && !excl.iter().any(|x| glob_match(x, &h.path))
        });
    }
    let demote = Demote::for_query(&q.q);
    for h in hits.iter_mut() {
        h.score = demote.score(&h.path, h.score);
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut merge_ms = ms_since(t_merge);
    let mut rerank_ms = 0.0;
    if let (Some(r), true) = (app.rr.as_deref(), mode != Mode::Lexical) {
        // Rerank a window wider than k, so the reranker can promote a hit that fusion ranked
        // low, instead of only reordering the top 10. Several repos get a wider window
        // (MUNINN_RERANK_N_UNSCOPED): their candidates come from more places.
        let rn = if scoped.is_some() {
            env_usize("MUNINN_RERANK_N", 20)
        } else {
            env_usize("MUNINN_RERANK_N_UNSCOPED", 40)
        }
        .max(k);
        hits.truncate(rn);
        if should_rerank(&hits, &agreed) {
            let t = Instant::now();
            let docs: Vec<String> = hits.iter().map(rerank_doc).collect();
            let rs = r.rerank(&rerank_q, &docs);
            if rs.iter().any(|s| *s > f32::MIN) {
                for (h, s) in hits.iter_mut().zip(rs) {
                    h.score = demote.score(&h.path, s as f64);
                }
                hits.sort_by(|a, b| b.score.total_cmp(&a.score));
            }
            rerank_ms = ms_since(t);
        }
    }
    let t = Instant::now();
    let max_per_file = std::env::var("MUNINN_MAX_PER_FILE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut hits = diversify(hits, k, max_per_file);
    hits.truncate(k);
    merge_ms += ms_since(t);
    let starts = match context {
        Some(c) => expand_snippets(app, &mut hits, c),
        None => hits.iter().map(|h| h.start_line).collect(),
    };
    let mut hv = serde_json::to_value(&hits).unwrap_or_else(|_| json!([]));
    if let Some(a) = hv.as_array_mut() {
        for (h, s) in a.iter_mut().zip(starts) {
            h["snippet_start"] = json!(s);
        }
    }
    let round = |x: f64| (x * 100.0).round() / 100.0;
    let mut v = json!({
        "hits": hv,
        "busy_repos": busy,
        "expansion": {
            "mode": format!("{xmode:?}").to_lowercase(),
            "lexical_query": (lexical_q != q.q).then_some(&lexical_q),
            "hyde": expansion.hyde,
        },
        "timings_ms": {
            "expand": expand_ms,
            "embed": embed_ms,
            "lexical": round(st.lexical),
            "dense": round(st.dense),
            "fuse": round(st.fuse + merge_ms),
            "rerank": rerank_ms,
            "texts": round(st.texts),
            "total": 0.0,
            "cached": false,
        },
    });
    if !routing.is_null() {
        v["routing"] = routing;
    }
    v["timings_ms"]["total"] = json!(ms_since(t_total));
    v["request_id"] = json!(rid);
    log_search(app, &q, mode, k, &v, &rid);
    // Results change file by file during an ingest; only cache when no repo is being indexed.
    let ingesting = app.ingesting();
    if busy.is_empty() && !ingesting {
        app.qcache
            .lock()
            .unwrap()
            .put(key, v.clone(), Instant::now(), generation);
    }
    Json(v)
}

/// Replaces each committed hit's snippet with its full chunk lines plus `ctx` lines around them,
/// read from the git blob (cap 1 MB). Live hits and unreadable blobs keep their snippet. Returns
/// each hit's 1-based snippet start line.
fn expand_snippets(app: &App, hits: &mut [muninn_core::Hit], ctx: usize) -> Vec<usize> {
    let mut blobs: HashMap<(String, String, String), Option<Vec<String>>> = HashMap::new();
    hits.iter_mut()
        .map(|h| {
            if h.branch == muninn_core::LIVE || !safe_ref(&h.branch) || !safe_ref(&h.path) {
                return h.start_line;
            }
            let lines = blobs
                .entry((h.repo.clone(), h.branch.clone(), h.path.clone()))
                .or_insert_with(|| {
                    let b = git(
                        &app.repo_dir(&h.repo),
                        &["show", &format!("{}:{}", h.branch, h.path)],
                    )?;
                    (b.len() <= MAX_VIEW).then(|| {
                        String::from_utf8_lossy(&b)
                            .lines()
                            .map(String::from)
                            .collect()
                    })
                });
            let Some(lines) = lines.as_ref().filter(|l| !l.is_empty()) else {
                return h.start_line;
            };
            let s = h
                .start_line
                .max(1)
                .saturating_sub(ctx)
                .max(1)
                .min(lines.len());
            let e = (h.end_line + ctx).min(lines.len()).max(s);
            h.snippet = lines[s - 1..e].join("\n");
            s
        })
        .collect()
}

#[derive(Deserialize)]
struct GQ {
    scope: Option<String>,
    /// Same as `scope` (the name indexweb's UI sends).
    repo: Option<String>,
    /// Keep only nodes whose path (or chunk symbol) contains this, case-insensitive.
    name: Option<String>,
    limit: Option<usize>,
    k: Option<i64>,
}

/// Seconds a computed `graph_version` is reused (it sums over every file row).
const GRAPH_VERSION_TTL: Duration = Duration::from_secs(60);
/// Graph bodies kept (per scope, name, limit, k).
const GRAPH_CACHE: usize = 32;

impl App {
    /// `PgStore::graph_version`, reused for `GRAPH_VERSION_TTL`.
    fn graph_version(&self, store: &PgStore) -> String {
        if let Some((t, v)) = &*self.graph_ver.lock().unwrap()
            && t.elapsed() < GRAPH_VERSION_TTL
        {
            return v.clone();
        }
        let v = store.graph_version();
        *self.graph_ver.lock().unwrap() = Some((Instant::now(), v.clone()));
        v
    }
}

async fn graph(
    State(app): State<Arc<App>>,
    Query(q): Query<GQ>,
    h: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope = q
        .repo
        .or(q.scope)
        .filter(|s| !s.is_empty() && s != "*")
        .unwrap_or_else(|| "all".into());
    if scope != "all" && (!safe_ref(&scope) || scope.contains('/')) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad repo"}))).into_response();
    }
    let Some(store) = app.store.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no store").into_response();
    };
    let name = q
        .name
        .map(|n| n.trim().chars().take(100).collect::<String>())
        .filter(|n| !n.is_empty());
    let limit = q.limit.unwrap_or(8000).clamp(100, 50000);
    let k = q.k.unwrap_or(4).clamp(1, 16);
    let key = format!("{scope}|{}|{limit}|{k}", name.as_deref().unwrap_or(""));
    let a2 = app.clone();
    let r = tokio::task::spawn_blocking(move || {
        let ver = a2.graph_version(&store);
        let etag = format!("\"{:x}\"", {
            use sha2::Digest;
            let d = Sha256::digest(format!("{key}|{ver}").as_bytes());
            u64::from_be_bytes(d[..8].try_into().unwrap())
        });
        if let Some((e, b)) = a2.graph_cache.lock().unwrap().get(&key)
            && *e == etag
        {
            return (etag, b.clone());
        }
        // One build per key at a time: concurrent requests wait for it and reuse its body.
        let building = a2
            .graph_building
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();
        let _one = building.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((e, b)) = a2.graph_cache.lock().unwrap().get(&key)
            && *e == etag
        {
            return (etag, b.clone());
        }
        let v = graph::build(&store, &scope, limit, k, &ver, name.as_deref());
        let b = Arc::new(serde_json::to_vec(&v).unwrap());
        {
            let mut c = a2.graph_cache.lock().unwrap();
            if c.len() >= GRAPH_CACHE && !c.contains_key(&key) {
                c.clear();
            }
            c.insert(key.clone(), (etag.clone(), b.clone()));
        }
        a2.graph_building.lock().unwrap().remove(&key);
        (etag, b)
    });
    let Ok((etag, body)) = r.await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "graph failed").into_response();
    };
    let hd = [
        ("etag", etag.clone()),
        ("content-type", "application/json".to_string()),
        ("cache-control", "no-cache".to_string()),
    ];
    if h.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
    }
    (hd, body.as_ref().clone()).into_response()
}

const MAX_VIEW: usize = 1024 * 1024;

/// A git object id as push webhooks send it (hex, abbreviated or full SHA-1/SHA-256).
fn object_id(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Webhook fields go to git as a mirror path and as revisions: the repo must name a mirror in
/// MUNINN_REPOS_DIR (no path), and before/after must be object ids, never `--option`s.
fn push_args_ok(repo: &str, branch: &str, before: Option<&str>, after: &str) -> bool {
    safe_ref(repo)
        && !repo.contains('/')
        && safe_ref(branch)
        && object_id(after)
        && before.is_none_or(object_id)
}

/// Reject anything that could escape the repo or be read as a git option.
pub fn safe_ref(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.starts_with('/')
        && !s.contains('\0')
        && !s.contains('\\')
        && !s.split('/').any(|p| p == ".." || p.is_empty())
        && !s.contains("..")
}

#[derive(Deserialize)]
struct FQ {
    repo: String,
    /// A branch, `live` (the working-tree overlay) or omitted: the repo's default branch.
    branch: Option<String>,
    path: String,
}

/// A /file answer: the text and the branch it was read from, or an HTTP status with a JSON
/// error body (`error`, plus `branches` when the branch does not exist).
type FileAnswer = Result<(String, Vec<u8>, Option<&'static str>), (StatusCode, Value)>;

impl App {
    /// The text of `repo:path` on `branch` (None: the repo's default branch, its mirror's
    /// HEAD). `live` reads the working-tree text muninn-watch sent; a file the overlay does not
    /// touch is the same as on the default branch, so that is served (with a note).
    pub fn read_file(&self, repo: &str, branch: Option<&str>, path: &str) -> FileAnswer {
        let nf = |msg: String| (StatusCode::NOT_FOUND, json!({"error": msg}));
        let dir = self.repo_dir(repo);
        if !dir.exists() {
            return Err(nf(format!("repo {repo:?} is not hosted here")));
        }
        let mut note = None;
        let branch = match branch {
            Some(b) if b == muninn_core::LIVE => match self.live_text(repo, path) {
                Some(Some(text)) => {
                    return Ok((b.to_string(), text.into_bytes(), None));
                }
                Some(None) => {
                    return Err(nf(format!(
                        "{path} is deleted in the working tree (live overlay); read it from a branch"
                    )));
                }
                None => {
                    note = Some("not changed in the working tree: served from the default branch");
                    self.default_branch(repo)
                }
            },
            Some(b) => b.to_string(),
            None => self.default_branch(repo),
        };
        match git(&dir, &["cat-file", "blob", &format!("{branch}:{path}")]) {
            Some(b) => Ok((branch, b, note)),
            None if resolve_commit(&dir, &format!("refs/heads/{branch}")).is_none() => {
                let mut branches: Vec<String> = mirror_heads(&dir).into_keys().collect();
                branches.sort();
                Err((
                    StatusCode::NOT_FOUND,
                    json!({"error": format!("no branch {branch:?} in {repo}"),
                           "default_branch": self.default_branch(repo), "branches": branches}),
                ))
            }
            None => Err(nf(format!("{path} not found on {repo}@{branch}"))),
        }
    }
}

/// GET /file?repo=&path=&branch=: the file's text (text/plain, `x-muninn-branch` names the
/// branch read). Errors carry a JSON body.
async fn file(State(app): State<Arc<App>>, Query(q): Query<FQ>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let branch = q.branch.filter(|b| !b.is_empty());
    if ![Some(&q.repo), branch.as_ref(), Some(&q.path)]
        .into_iter()
        .flatten()
        .all(|s| safe_ref(s))
        || q.repo.contains('/')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad repo, branch or path"})),
        )
            .into_response();
    }
    let r = tokio::task::spawn_blocking(move || app.read_file(&q.repo, branch.as_deref(), &q.path))
        .await
        .unwrap_or_else(|_| {
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "read failed"}),
            ))
        });
    match r {
        Err((code, v)) => (code, Json(v)).into_response(),
        Ok((_, b, _)) if b.len() > MAX_VIEW => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "file over 1 MB"})),
        )
            .into_response(),
        Ok((branch, b, note)) => {
            let mut res = (
                [("content-type", "text/plain; charset=utf-8")],
                String::from_utf8_lossy(&b).into_owned(),
            )
                .into_response();
            if let Ok(v) = axum::http::HeaderValue::from_str(&branch) {
                res.headers_mut().insert("x-muninn-branch", v);
            }
            if let Some(n) = note {
                res.headers_mut()
                    .insert("x-muninn-note", axum::http::HeaderValue::from_static(n));
            }
            res
        }
    }
}

async fn healthz() -> &'static str {
    "ok"
}
impl App {
    /// The ingest part of /readyz: the running job, the waiting ones, throughput and ETA (of
    /// the running job), plus the older flat fields indexweb and muninn-stats read.
    pub fn ingest_status(&self) -> Value {
        let active = self.running.lock().unwrap().first().cloned();
        let queue = self.queue.snapshot();
        let last_rate = *self.last_rate.lock().unwrap();
        let now = now_ms();
        let (per_min, eta) = match &active {
            Some(p) => {
                let r = queue::files_per_min(p.done(), now.saturating_sub(p.started_ms), last_rate);
                (r, queue::eta_s(p.total().saturating_sub(p.done()), r))
            }
            None if queue.is_empty() => (0.0, None),
            None => (last_rate, None),
        };
        json!({
            "active": active.as_ref().map(|p| json!({
                "repo": p.repo, "branch": p.branch, "kind": p.kind,
                "done": p.done(), "total": p.total(),
                "elapsed_ms": now.saturating_sub(p.started_ms),
            })),
            "queue": queue.iter().map(|(r, b)| json!({"repo": r, "branch": b})).collect::<Vec<_>>(),
            "files_per_min": (per_min * 10.0).round() / 10.0,
            "eta_s": eta,
            "active_repo": active.as_ref().map(|p| &p.repo),
            "active_ms": active.as_ref().map(|p| now.saturating_sub(p.started_ms)),
            "files_done": active.as_ref().map_or(0, |p| p.done()),
            "files_total": active.as_ref().map_or(0, |p| p.total()),
            "queued": !queue.is_empty(),
            "queued_jobs": queue.len(),
        })
    }

    /// The /readyz status, computed at most every `STATUS_TTL`: its store queries (repos with
    /// files, pending embeddings) share the write connection with ingest.
    pub fn status(&self) -> (StatusCode, Value) {
        if let Some((t, code, v)) = self.status_cache.lock().unwrap().as_ref()
            && t.elapsed() < STATUS_TTL
        {
            return (*code, v.clone());
        }
        let (missing, embed_pending) = (self.missing_repos(), self.embed_pending());
        let n = self.indexes.known_len();
        let qc = self
            .qcache
            .lock()
            .map(|c| (c.hits, c.len()))
            .unwrap_or_default();
        let code = if n > 0 {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        let v = json!({"epoch": self.epoch, "missing": missing, "repos": n, "index_cache": self.indexes.stats(), "ingest": self.ingest_status(), "loaded": self.load_done.load(Ordering::Relaxed), "to_load": self.load_total.load(Ordering::Relaxed), "last_index_lag_ms": self.lag_ms.load(Ordering::Relaxed), "pushes": self.pushes.load(Ordering::Relaxed), "cache_hits": qc.0, "cache_size": qc.1, "embedded_backfill": self.embed_done.load(Ordering::Relaxed), "embed_pending": embed_pending, "embed_failed": self.metrics.total("muninn_embed_failed_total") as u64, "stale": self.stale.lock().unwrap().len(), "queues": {"embed": muninn_core::EMBED_GATE.stats(), "rerank": muninn_core::RERANK_GATE.stats()}});
        *self.status_cache.lock().unwrap() = Some((Instant::now(), code, v.clone()));
        (code, v)
    }
}

async fn readyz(State(app): State<Arc<App>>) -> (StatusCode, Json<Value>) {
    // The store client is blocking (it runs its own runtime), so query it off the async workers.
    tokio::task::spawn_blocking(move || app.status())
        .await
        .map(|(c, v)| (c, Json(v)))
        .unwrap_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "status failed"})),
        ))
}

/// GET /metrics: Prometheus text format (bearer like every non-probe route).
async fn metrics_route(State(app): State<Arc<App>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    match tokio::task::spawn_blocking(move || app.render_metrics()).await {
        Ok(body) => (
            [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/webhook/push", post(webhook))
        .route("/search", get(search))
        .route("/graph", get(graph))
        .route("/repos", get(repos::list).post(repos::register))
        .route("/repos/{name}", delete(repos::disable))
        .route("/metrics", get(metrics_route))
        .route("/live", post(live))
        .route("/file", get(file))
        .route("/symbol", get(symbols::lookup))
        .route("/symbol/explain", get(symbols::explain))
        .route("/symbols/for_hits", post(symbols::for_hits))
        .route("/symbols/stats", get(symbols::stats))
        .route("/symbols/reindex", post(symbols::reindex))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .merge(grep::routes())
        .with_state(app)
}

const OPEN_PATHS: [&str; 3] = ["/healthz", "/readyz", "/webhook/push"];

fn token_matches(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Require `Authorization: Bearer <token>` on every route except health probes
/// and the HMAC-verified push webhook.
pub fn require_token(router: Router, token: String) -> Router {
    router.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let token = token.clone();
            async move {
                let authed = OPEN_PATHS.contains(&req.uri().path())
                    || req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(muninn_core::auth::bearer)
                        .is_some_and(|given| token_matches(given, &token));
                if authed {
                    next.run(req).await
                } else {
                    axum::response::IntoResponse::into_response(StatusCode::UNAUTHORIZED)
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::safe_ref;

    #[test]
    fn webhook_rejects_paths_and_options_as_push_fields() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert!(super::push_args_ok("api", "main", None, sha));
        assert!(super::push_args_ok("api", "feature/x", Some(sha), sha));
        assert!(!super::push_args_ok("../../etc", "main", None, sha));
        assert!(!super::push_args_ok("a/b", "main", None, sha));
        assert!(!super::push_args_ok("api", "../x", None, sha));
        assert!(!super::push_args_ok("api", "main", None, "--output=/tmp/x"));
        assert!(!super::push_args_ok(
            "api",
            "main",
            Some("--output=/tmp/x"),
            sha
        ));
        assert!(!super::push_args_ok("api", "main", None, "HEAD"));
    }

    #[test]
    fn unscoped_search_orders_tied_repos_by_name() {
        let app = super::App::new(std::env::temp_dir(), None);
        for name in ["zeta", "alpha", "mid", "beta", "omega", "kappa"] {
            let mut ix = muninn_core::Index::new(name);
            ix.apply_push(
                "main",
                vec![muninn_core::Change::Upsert {
                    path: "a.rs".into(),
                    text: "fn tiedword() {}\n".into(),
                }],
                None,
            );
            app.indexes.insert(name, ix);
        }
        let q = super::Q {
            q: "tiedword".into(),
            repo: None,
            branch: None,
            mode: Some(muninn_core::Mode::Lexical),
            k: Some(3),
            path: None,
            kind: None,
            context: None,
            expand: None,
            ..Default::default()
        };
        let v = super::search_blocking(&app, q).0;
        let repos: Vec<&str> = v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["repo"].as_str().unwrap())
            .collect();
        assert_eq!(repos, ["alpha", "beta", "kappa"]);
    }

    fn app_with(repos: &[(&str, &[(&str, &str)])]) -> std::sync::Arc<super::App> {
        let app = super::App::new(std::env::temp_dir(), None);
        for (name, files) in repos {
            let mut ix = muninn_core::Index::new(name);
            ix.apply_push(
                "main",
                files
                    .iter()
                    .map(|(p, t)| muninn_core::Change::Upsert {
                        path: p.to_string(),
                        text: t.to_string(),
                    })
                    .collect(),
                None,
            );
            app.indexes.insert(name, ix);
        }
        app
    }

    fn hits_of(v: &serde_json::Value) -> Vec<(String, String)> {
        v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                (
                    h["repo"].as_str().unwrap().to_string(),
                    h["path"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// An unscoped search ranks by evidence across repos: a strong match in "zeta" beats a weak
    /// one in "alpha" (per-repo fusion tied them at rank 1 and the name put alpha first).
    #[test]
    fn unscoped_search_ranks_one_list_across_repos() {
        let app = app_with(&[
            (
                "alpha",
                &[(
                    "a.rs",
                    "fn misc() { /* globalword once among many other words here */ }\n",
                )],
            ),
            (
                "zeta",
                &[("z.rs", "fn globalword() { /* globalword globalword */ }\n")],
            ),
        ]);
        let q = super::Q {
            q: "globalword".into(),
            mode: Some(muninn_core::Mode::Lexical),
            ..Default::default()
        };
        let v = super::search_blocking(&app, q).0;
        assert_eq!(
            hits_of(&v),
            [
                ("zeta".into(), "z.rs".into()),
                ("alpha".into(), "a.rs".into())
            ]
        );
    }

    #[test]
    fn repo_lists_exclude_globs_and_demoted_paths() {
        let app = app_with(&[
            ("a", &[("src/x.rs", "fn listword() {}\n")]),
            ("b", &[("src/x.rs", "fn listword() {}\n")]),
            (
                "c",
                &[
                    ("src/a_test.rs", "fn listword() {}\n"),
                    ("src/b.rs", "fn listword() {}\n"),
                    ("docs/listword.md", "listword\n"),
                ],
            ),
        ]);
        let q = |repo: &str, exclude: Option<&str>| super::Q {
            q: "listword".into(),
            repo: Some(repo.into()),
            mode: Some(muninn_core::Mode::Lexical),
            exclude: exclude.map(String::from),
            ..Default::default()
        };
        let v = super::search_blocking(&app, q("a, b", None)).0;
        let repos: Vec<String> = hits_of(&v).into_iter().map(|h| h.0).collect();
        assert_eq!(repos, ["a", "b"], "comma list searches just those repos");
        let v = super::search_blocking(&app, q("c", Some("*.md"))).0;
        assert_eq!(
            hits_of(&v),
            [
                ("c".into(), "src/b.rs".into()),
                ("c".into(), "src/a_test.rs".into())
            ],
            "md excluded; the test file ranks below its twin"
        );
        assert_eq!(super::Demote::for_query("tests for the parser").factor, 1.0);
        assert!(super::Demote::for_query("parser").demoted("crates/x/tests/a.rs"));
        assert!(!super::Demote::for_query("parser").demoted("src/lib.rs"));
        assert_eq!(
            super::symbol_words("parse_config x"),
            ["parse_config", "parseconfig", "parse", "config"]
        );
    }

    fn rss_kb() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap()
    }

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn release_free_memory_returns_freed_heap_to_the_kernel() {
        // 100 MB of small blocks; the last one stays alive so the heap top cannot shrink on its own.
        let mut blocks: Vec<Box<[u8]>> = (0..100_000)
            .map(|i| vec![i as u8; 1024].into_boxed_slice())
            .collect();
        let keep = blocks.pop();
        drop(blocks);
        let before = rss_kb();
        super::release_free_memory();
        let after = rss_kb();
        assert!(before > after + 50_000, "rss {before} kB -> {after} kB");
        drop(keep);
    }
    #[test]
    fn glob_matches_segments_and_globstar() {
        use super::glob_match as g;
        assert!(g("crates/*/src/lib.rs", "crates/muninn-core/src/lib.rs"));
        assert!(!g("crates/*/lib.rs", "crates/muninn-core/src/lib.rs"));
        assert!(g("crates/**/lib.rs", "crates/muninn-core/src/lib.rs"));
        assert!(g("crates/**/lib.rs", "crates/lib.rs"));
        assert!(g("**/*.rs", "a.rs"));
        assert!(g("**", "a/b/c"));
        assert!(g("src/?.rs", "src/a.rs"));
        assert!(!g("src/?.rs", "src/ab.rs"));
        assert!(!g("src?a.rs", "src/a.rs"));
        assert!(
            g("*.rs", "deep/dir/x.rs"),
            "slashless pattern matches the basename"
        );
        assert!(!g("*.rs", "deep/dir/x.ts"));
        assert!(g("src/*", "src/main.rs"));
        assert!(!g("src/*", "src/a/main.rs"));
        assert!(g("crates/muninn-mcp/**", "crates/muninn-mcp/src/lib.rs"));
        assert!(!g("crates/muninn-mcp/**", "crates/muninn-core/src/lib.rs"));
        assert!(g("exact.txt", "exact.txt"));
        assert!(!g("", "a"));
    }

    #[test]
    fn query_cache_ttl_eviction_and_invalidation() {
        use std::time::{Duration, Instant};
        let mut c = super::QueryCache::default();
        let t0 = Instant::now();
        let g = c.generation();
        c.put("a".into(), serde_json::json!(1), t0, g);
        assert_eq!(
            c.get("a", t0 + Duration::from_secs(599)),
            Some(serde_json::json!(1))
        );
        assert_eq!(c.hits, 1);
        assert_eq!(
            c.get("a", t0 + Duration::from_secs(601)),
            None,
            "expired after 10 min"
        );
        assert_eq!(c.len(), 0);
        // Full: the oldest entry is evicted.
        for i in 0..super::QC_CAP {
            c.put(
                format!("k{i}"),
                serde_json::json!(i),
                t0 + Duration::from_millis(i as u64),
                g,
            );
        }
        assert_eq!(c.len(), super::QC_CAP);
        c.put(
            "new".into(),
            serde_json::json!("n"),
            t0 + Duration::from_secs(1),
            g,
        );
        assert_eq!(c.len(), super::QC_CAP);
        assert!(c.get("k0", t0 + Duration::from_secs(1)).is_none());
        assert!(c.get("k1", t0 + Duration::from_secs(1)).is_some());
        // Full with expired entries: all expired ones go.
        c.put(
            "late".into(),
            serde_json::json!(0),
            t0 + Duration::from_secs(700),
            g,
        );
        assert_eq!(c.len(), 1);
        // Clear drops everything and refuses stores from searches that began before it.
        c.clear();
        assert!(c.is_empty());
        c.put("stale".into(), serde_json::json!(0), t0, g);
        assert!(c.is_empty());
        c.put("fresh".into(), serde_json::json!(0), t0, c.generation());
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn search_results_are_cached_until_mutation() {
        let app = super::App::new(std::env::temp_dir(), None);
        let mut ix = muninn_core::Index::new("r");
        ix.apply_push(
            "main",
            vec![muninn_core::Change::Upsert {
                path: "a.rs".into(),
                text: "fn cachedword() {}\n".into(),
            }],
            None,
        );
        app.indexes.insert("r", ix);
        let q = || super::Q {
            q: "cachedword".into(),
            repo: None,
            branch: None,
            mode: Some(muninn_core::Mode::Lexical),
            k: None,
            path: None,
            kind: None,
            context: None,
            expand: None,
            ..Default::default()
        };
        let a = super::search_blocking(&app, q()).0;
        assert_eq!(a["hits"].as_array().unwrap().len(), 1);
        assert_eq!(app.qcache.lock().unwrap().len(), 1);
        let b = super::search_blocking(&app, q()).0;
        assert_eq!(a["hits"], b["hits"]);
        assert_eq!(a["timings_ms"]["cached"], false);
        assert_eq!(b["timings_ms"]["cached"], true, "served from the cache");
        assert_eq!(app.qcache.lock().unwrap().hits, 1);
        app.live_update(
            "r",
            vec![(
                "b.rs".into(),
                Some("fn cachedword_two() { cachedword() }\n".into()),
            )],
            false,
        );
        assert_eq!(
            app.qcache.lock().unwrap().len(),
            0,
            "live update clears the cache"
        );
        let c = super::search_blocking(&app, q()).0;
        assert_eq!(c["hits"].as_array().unwrap().len(), 2);
    }

    fn hit(repo: &str, path: &str, line: usize, score: f64) -> muninn_core::Hit {
        muninn_core::Hit {
            repo: repo.into(),
            branch: "main".into(),
            path: path.into(),
            symbol: None,
            kind: "function_item".into(),
            start_line: line,
            end_line: line + 1,
            score,
            snippet: String::new(),
            text: String::new(),
        }
    }

    #[test]
    fn search_reports_stage_timings() {
        let app = super::App::new(std::env::temp_dir(), None);
        for name in ["r1", "r2"] {
            let mut ix = muninn_core::Index::new(name);
            ix.apply_push(
                "main",
                vec![muninn_core::Change::Upsert {
                    path: "a.rs".into(),
                    text: "fn timedword() {}\n".into(),
                }],
                None,
            );
            app.indexes.insert(name, ix);
        }
        let q = super::Q {
            q: "timedword".into(),
            repo: None,
            branch: None,
            mode: Some(muninn_core::Mode::Hybrid),
            k: None,
            path: None,
            kind: None,
            context: None,
            expand: None,
            ..Default::default()
        };
        let v = super::search_blocking(&app, q).0;
        assert_eq!(v["hits"].as_array().unwrap().len(), 2);
        let t = &v["timings_ms"];
        for f in [
            "embed", "lexical", "dense", "fuse", "rerank", "texts", "total",
        ] {
            assert!(t[f].as_f64().is_some_and(|x| x >= 0.0), "{f}: {t}");
        }
        assert!(t["total"].as_f64() >= t["lexical"].as_f64());
        assert_eq!(t["cached"], false);
    }

    #[test]
    fn diversify_caps_hits_per_file_and_backfills() {
        let hits: Vec<_> = (0..6)
            .map(|i| hit("r", "big.rs", i * 10, 10.0 - i as f64))
            .chain([hit("r", "other.rs", 1, 3.0), hit("s", "big.rs", 1, 2.0)])
            .collect();
        let order = |v: &[muninn_core::Hit]| {
            v.iter()
                .map(|h| format!("{}:{}:{}", h.repo, h.path, h.start_line))
                .collect::<Vec<_>>()
        };
        let d = super::diversify(hits.clone(), 5, 3);
        assert_eq!(
            order(&d[..5]),
            [
                "r:big.rs:0",
                "r:big.rs:10",
                "r:big.rs:20",
                "r:other.rs:1",
                "s:big.rs:1"
            ],
            "third hit per (repo, path) at most; same path in another repo is another file"
        );
        assert_eq!(
            d.len(),
            hits.len(),
            "demoted hits follow, so k is still reachable"
        );
        assert_eq!(
            order(&d[5..]),
            ["r:big.rs:30", "r:big.rs:40", "r:big.rs:50"]
        );
        assert_eq!(
            order(&super::diversify(hits.clone(), 8, 3)),
            order(&hits),
            "no more than k candidates: unchanged"
        );
        assert_eq!(order(&super::diversify(hits.clone(), 5, 0)), order(&hits));
    }

    #[test]
    fn rerank_skipped_for_one_candidate_or_agreed_leader() {
        let agreed = vec![("r".to_string(), "a.rs".to_string(), 1)];
        let a = hit("r", "a.rs", 1, 0.03);
        let b = hit("r", "b.rs", 1, 0.02);
        assert!(!super::should_rerank(&[], &agreed));
        assert!(!super::should_rerank(std::slice::from_ref(&a), &[]));
        assert!(!super::should_rerank(&[a.clone(), b.clone()], &agreed));
        assert!(super::should_rerank(&[a.clone(), b.clone()], &[]));
        assert!(super::should_rerank(&[b.clone(), a.clone()], &agreed));
        let tied = hit("s", "c.rs", 1, 0.03);
        assert!(
            super::should_rerank(&[a, tied], &agreed),
            "another repo's hit ties the leader"
        );
    }

    #[test]
    fn rerank_doc_has_header_and_clipped_text() {
        let mut h = hit("r", "src/a.rs", 1, 1.0);
        h.symbol = Some("alpha".into());
        h.text = "x".repeat(5000);
        let d = super::rerank_doc(&h);
        assert!(d.starts_with("src/a.rs alpha\nxxx"));
        assert_eq!(
            d.chars().count(),
            "src/a.rs alpha\n".len() + super::RERANK_DOC_CHARS
        );
        h.symbol = None;
        h.text.clear();
        h.snippet = "fn a() {}".into();
        assert_eq!(super::rerank_doc(&h), "src/a.rs\nfn a() {}");
    }

    #[test]
    fn safe_ref_rejects_traversal() {
        assert!(safe_ref("crates/a/src/lib.rs"));
        assert!(safe_ref("feat/x"));
        for bad in [
            "",
            "../x",
            "a/../b",
            "/etc/passwd",
            "-p",
            "a//b",
            "a\\b",
            "a/b/",
        ] {
            assert!(!safe_ref(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod ingest_tests {
    use muninn_core::Change;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};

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

    /// A fresh repo under the system temp dir; returns (repos_dir, repo_dir).
    fn temp_repo(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "muninn-ingest-{tag}-{}-{}",
            std::process::id(),
            super::now_ms()
        ));
        let dir = root.join("r");
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        (root, dir)
    }

    fn by_path(ch: &[Change]) -> Vec<(String, &'static str)> {
        let mut v: Vec<(String, &'static str)> = ch
            .iter()
            .map(|c| match c {
                Change::Upsert { path, .. } => (path.clone(), "upsert"),
                Change::Delete { path } => (path.clone(), "delete"),
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn git_changes_reads_blobs_in_one_batch_and_classifies() {
        let (root, dir) = temp_repo("blobs");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(dir.join("with space.txt"), "spaced name\n").unwrap();
        std::fs::write(dir.join("big.txt"), "x".repeat(super::MAX_FILE + 1)).unwrap();
        std::fs::write(dir.join("edge.txt"), "y".repeat(super::MAX_FILE)).unwrap();
        std::fs::write(dir.join("bin.dat"), [0u8, 159, 146, 150, 255, 0, 1]).unwrap();
        std::fs::write(dir.join("empty.txt"), "").unwrap();
        std::fs::create_dir_all(dir.join("gen")).unwrap();
        std::fs::write(dir.join("gen/out.rs"), "fn generated() {}\n").unwrap();
        std::fs::write(dir.join(".muninn-ignore"), "# generated\ngen/\n").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        let c1 = git(&dir, &["rev-parse", "HEAD"]);

        let full = super::git_changes(&dir, None, &c1);
        assert_eq!(
            by_path(&full),
            [
                (".muninn-ignore".to_string(), "upsert"),
                ("a.rs".into(), "upsert"),
                ("big.txt".into(), "delete"),
                ("bin.dat".into(), "delete"),
                ("edge.txt".into(), "upsert"),
                ("empty.txt".into(), "upsert"),
                ("with space.txt".into(), "upsert"),
            ]
        );
        let text = |p: &str| {
            full.iter()
                .find_map(|c| match c {
                    Change::Upsert { path, text } if path == p => Some(text.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(text("a.rs"), "fn alpha() {}\n");
        assert_eq!(text("with space.txt"), "spaced name\n");
        assert_eq!(text("edge.txt").len(), super::MAX_FILE);
        assert_eq!(text("empty.txt"), "");

        // Diff mode: modified, added and deleted files; the all-zero "before" means full tree.
        std::fs::write(dir.join("a.rs"), "fn alpha2() {}\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn beta() {}\n").unwrap();
        std::fs::remove_file(dir.join("empty.txt")).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "two"]);
        let c2 = git(&dir, &["rev-parse", "HEAD"]);
        let diff = super::git_changes(&dir, Some(&c1), &c2);
        assert_eq!(
            by_path(&diff),
            [
                ("a.rs".to_string(), "upsert"),
                ("b.rs".into(), "upsert"),
                ("empty.txt".into(), "delete"),
            ]
        );
        let zero = "0".repeat(40);
        assert_eq!(super::git_changes(&dir, Some(&zero), &c2).len(), 7);

        // Missing paths and a broken repo yield None, never a hang or a panic.
        let got = super::read_blobs(&dir, &c2, &["nope.rs".into(), "b.rs".into(), "x\ny".into()]);
        assert_eq!(got, [None, Some("fn beta() {}\n".into()), None]);
        assert_eq!(
            super::read_blobs(&root.join("absent"), "HEAD", &["a.rs".into()]),
            [None]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Records the size of every embed() call.
    struct CountingEmb(Arc<Mutex<Vec<usize>>>);
    impl muninn_core::Embedder for CountingEmb {
        fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
            self.0.lock().unwrap().push(texts.len());
            texts
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let mut v = vec![0.0; muninn_core::pg::DIM];
                    v[i % muninn_core::pg::DIM] = 1.0;
                    v
                })
                .collect()
        }
    }

    #[test]
    fn index_push_embeds_across_files_in_large_calls() {
        let (root, dir) = temp_repo("embed");
        let files = 60;
        for i in 0..files {
            std::fs::write(
                dir.join(format!("f{i}.rs")),
                format!(
                    "fn one_{i}() -> u32 {{ {i} }}\n\nfn two_{i}() -> u32 {{ {i} + 1 }}\n\nfn three_{i}() -> u32 {{ {i} + 2 }}\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(dir.join("bin.dat"), [0u8, 255, 0]).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        let sha = git(&dir, &["rev-parse", "HEAD"]);

        let calls = Arc::new(Mutex::new(Vec::new()));
        let app = super::App::with_backends(
            root.clone(),
            None,
            None,
            Some(Box::new(CountingEmb(calls.clone()))),
            None,
        );
        let n = app.index_push("r", "main", None, &sha);
        assert_eq!(n, files + 1);
        assert_eq!(
            app.metrics.counter("muninn_ingest_files_total", &[]),
            (files + 1) as f64
        );
        assert!(!app.ingesting(), "the job left the running list");
        let ix = app.indexes.get("r").unwrap();
        let chunks = ix.lock().unwrap().chunk_count();
        let sizes = calls.lock().unwrap().clone();
        assert_eq!(sizes.iter().sum::<usize>(), chunks, "{sizes:?}");
        assert!(chunks >= files * 3, "{chunks}");
        let (last, full) = sizes.split_last().unwrap();
        assert!(
            full.iter().all(|&s| s >= muninn_core::ingest::BATCH_TEXTS),
            "{sizes:?}"
        );
        assert!(*last >= 1 && sizes.len() < files / 4, "{sizes:?}");
        for i in 0..files {
            assert!(ix.lock().unwrap().base_has(&format!("f{i}.rs"), None));
        }
        assert!(!ix.lock().unwrap().base_has("bin.dat", None));

        // A second push of one changed file embeds just that file's new chunk(s).
        std::fs::write(dir.join("f0.rs"), "fn changed() {}\n").unwrap();
        git(&dir, &["commit", "-qam", "two"]);
        let sha2 = git(&dir, &["rev-parse", "HEAD"]);
        calls.lock().unwrap().clear();
        assert_eq!(app.index_push("r", "main", Some(&sha), &sha2), 1);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            app.metrics.counter("muninn_ingest_files_total", &[]),
            (files + 2) as f64
        );
        assert_eq!(app.indexed_sha("r", "main").as_deref(), Some(sha2.as_str()));
        // The same commit again: recorded as indexed, nothing to do.
        assert_eq!(app.index_push("r", "main", Some(&sha), &sha2), 0);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Returns no vector for any text, like a model server that timed out.
    struct DeadEmb;
    impl muninn_core::Embedder for DeadEmb {
        fn embed(&self, texts: &[String]) -> Vec<Vec<f32>> {
            texts.iter().map(|_| Vec::new()).collect()
        }
    }

    #[test]
    fn embed_failures_are_counted_and_files_still_indexed() {
        let (root, dir) = temp_repo("embedfail");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n\nfn beta() {}\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        let sha = git(&dir, &["rev-parse", "HEAD"]);
        let app =
            super::App::with_backends(root.clone(), None, None, Some(Box::new(DeadEmb)), None);
        assert_eq!(app.index_push("r", "main", None, &sha), 1);
        let failed = app
            .metrics
            .counter("muninn_embed_failed_total", &[("stage", "ingest")]);
        assert!(failed >= 2.0, "{failed}");
        let ix = app.indexes.get("r").unwrap();
        assert!(
            ix.lock().unwrap().base_has("a.rs", None),
            "lexical search still has it"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn diff_starts_at_the_indexed_commit_not_the_webhook_before() {
        // A lost push: c2 never reached indexd; the push of c3 says before=c2. Diffing c2..c3
        // would miss c2's file, diffing from the indexed c1 does not.
        let (root, dir) = temp_repo("lost");
        std::fs::write(dir.join("one.rs"), "fn one() {}\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "c1"]);
        let c1 = git(&dir, &["rev-parse", "HEAD"]);
        let app = super::App::new(root.clone(), None);
        assert_eq!(app.index_push("r", "main", None, &c1), 1);
        std::fs::write(dir.join("two.rs"), "fn two() {}\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "c2"]);
        let c2 = git(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("three.rs"), "fn three() {}\n").unwrap();
        std::fs::remove_file(dir.join("one.rs")).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "c3"]);
        let c3 = git(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(app.index_push("r", "main", Some(&c2), &c3), 3);
        let ix = app.indexes.get("r").unwrap();
        let i = ix.lock().unwrap();
        assert!(
            i.base_has("two.rs", None),
            "the lost push's file is indexed"
        );
        assert!(i.base_has("three.rs", None));
        assert!(!i.base_has("one.rs", None));
        drop(i);
        assert_eq!(app.indexed_sha("r", "main").as_deref(), Some(c3.as_str()));
        // An unknown commit is an error and leaves the recorded commit alone.
        let bogus = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(app.index_push("r", "main", None, bogus), 0);
        assert_eq!(app.indexed_sha("r", "main").as_deref(), Some(c3.as_str()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn full_index_reads_blobs_in_windows() {
        let (root, dir) = temp_repo("window");
        let files = super::BLOB_WINDOW * 2 + 7;
        for i in 0..files {
            std::fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
        }
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "many"]);
        let sha = git(&dir, &["rev-parse", "HEAD"]);
        let (dels, ups) = super::plan_changes(&dir, None, &sha).unwrap();
        assert!(dels.is_empty());
        assert_eq!(ups.len(), files);
        let app = super::App::new(root.clone(), None);
        assert_eq!(app.index_push("r", "main", None, &sha), files);
        let ix = app.indexes.get("r").unwrap();
        assert!(
            ix.lock()
                .unwrap()
                .base_has(&format!("f{}.txt", files - 1), None)
        );
        // A broken mirror is an error, not a tree of deleted files.
        assert!(super::plan_changes(&root.join("absent"), None, &sha).is_none());
        assert!(
            super::read_blobs_checked(&root.join("absent"), &sha, &["f0.txt".into()]).is_none()
        );
        std::fs::remove_dir_all(&root).ok();
    }
    #[test]
    fn blob_stream_reads_windows_and_flags_a_failed_read() {
        let (root, dir) = temp_repo("stream");
        std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.join("bin.dat"), [0u8, 255, 0]).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        let sha = git(&dir, &["rev-parse", "HEAD"]);
        let ups: Vec<String> = vec!["a.txt".into(), "bin.dat".into()];
        let stream = |d: &PathBuf, failed: &Mutex<bool>| {
            super::BlobStream {
                dir: d,
                commit: &sha,
                deletes: vec!["gone.rs".to_string()].into_iter(),
                upserts: &ups,
                next: 0,
                window: Vec::new().into_iter(),
                failed,
            }
            .collect::<Vec<Change>>()
        };
        let ok = Mutex::new(false);
        let s = super::BlobStream {
            dir: &dir,
            commit: &sha,
            deletes: Vec::new().into_iter(),
            upserts: &ups,
            next: 0,
            window: Vec::new().into_iter(),
            failed: &ok,
        };
        assert_eq!(s.size_hint(), (2, Some(2)), "the count is known up front");
        let got = stream(&dir, &ok);
        assert_eq!(
            by_path(&got),
            [
                ("a.txt".to_string(), "upsert"),
                ("bin.dat".into(), "delete"),
                ("gone.rs".into(), "delete"),
            ]
        );
        assert!(!*ok.lock().unwrap());
        // A mirror git cannot read ends the stream after the deletes and flags the job.
        let failed = Mutex::new(false);
        let got = stream(&root.join("absent"), &failed);
        assert_eq!(by_path(&got), [("gone.rs".to_string(), "delete")]);
        assert!(*failed.lock().unwrap());
        std::fs::remove_dir_all(&root).ok();
    }
}
