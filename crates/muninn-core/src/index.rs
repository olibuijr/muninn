use crate::chunk::{Chunk, chunk_file, sha_hex};
use crate::pg::{LoadRow, PgStore};
use crate::postings::Postings;
use crate::rank::{cosine, rrf, tokenize, top_agree};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub enum Change {
    Upsert { path: String, text: String },
    Delete { path: String },
}

/// Pseudo-branch holding uncommitted working-tree edits (fed by muninn-watch).
pub const LIVE: &str = "live";

/// EmbeddingGemma is trained with asymmetric prompts: queries and documents get different
/// prefixes. Both sides must use these for the cosine space to line up; `EMB_VERSION` marks
/// vectors written with the current prompt + header scheme so old ones can be refilled.
pub const QUERY_PROMPT: &str = "task: code retrieval | query: ";
pub const EMB_VERSION: i16 = 1;

/// Text to embed for a query.
pub fn query_text(q: &str) -> String {
    format!("{QUERY_PROMPT}{}", q.trim())
}

/// Text to embed for a chunk: the EmbeddingGemma document prompt with the file path and
/// enclosing symbol as title, so a chunk carries its context into the vector.
pub fn doc_text(path: &str, symbol: Option<&str>, text: &str) -> String {
    match symbol.filter(|s| !s.is_empty()) {
        Some(s) => format!("title: {path} {s} | text: {text}"),
        None => format!("title: {path} | text: {text}"),
    }
}

pub struct Prepared {
    pub(crate) branch: String,
    pub(crate) path: String,
    pub(crate) sha: String,
    pub(crate) hashes: Vec<String>,
    /// (start, end) line of each chunk in `hashes`, as it sits in this file. A chunk's content
    /// hash does not cover its position, so the same chunk can sit at other lines in another
    /// version or branch of the file; hits take their lines from here.
    pub(crate) spans: Vec<(u32, u32)>,
    pub(crate) fresh: Vec<Chunk>,
}

impl Prepared {
    /// Embedding inputs (document prompt + path/symbol header) of the chunks that still need a vector.
    pub fn texts(&self) -> Vec<String> {
        self.fresh
            .iter()
            .map(|c| doc_text(&c.path, c.symbol.as_deref(), &c.text))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub repo: String,
    pub branch: String,
    pub path: String,
    pub symbol: Option<String>,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: f64,
    pub snippet: String,
    /// Full chunk text (for reranking); not serialized.
    #[serde(skip)]
    pub text: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PushStats {
    pub indexed: usize,
    pub skipped: usize,
    pub tombstoned: usize,
}

pub trait Embedder: Send + Sync {
    fn embed(&self, texts: &[String]) -> Vec<Vec<f32>>;
}
pub trait Reranker: Send + Sync {
    fn rerank(&self, query: &str, docs: &[String]) -> Vec<f32>;
}

/// A SHA-256 (chunk content hash or file blob hash) as bytes: 32 bytes inline instead of a
/// 64-character hex String on the heap.
type Hash = [u8; 32];

/// The bytes of a hex content hash; None for anything that is not 64 hex digits.
pub(crate) fn hash_of(hex: &str) -> Option<Hash> {
    let mut h = [0u8; 32];
    hex::decode_to_slice(hex, &mut h).ok()?;
    Some(h)
}

/// A file's blob hash for equality checks; a value that is not hex is hashed instead.
fn blob_key(sha: &str) -> Hash {
    hash_of(sha).unwrap_or_else(|| {
        use sha2::{Digest, Sha256};
        Sha256::digest(sha.as_bytes()).into()
    })
}

/// Strings stored once per index (paths, branches, kinds), referred to by a u32.
#[derive(Default)]
struct Interner {
    names: Vec<Arc<str>>,
    ids: HashMap<Arc<str>, u32>,
    bytes: usize,
}

impl Interner {
    fn id(&self, s: &str) -> Option<u32> {
        self.ids.get(s).copied()
    }

    fn intern(&mut self, s: &str) -> u32 {
        if let Some(i) = self.id(s) {
            return i;
        }
        let a: Arc<str> = s.into();
        let i = self.names.len() as u32;
        self.names.push(a.clone());
        self.ids.insert(a, i);
        self.bytes += s.len();
        i
    }

    fn name(&self, i: u32) -> &str {
        &self.names[i as usize]
    }

    fn len(&self) -> u32 {
        self.names.len() as u32
    }

    fn heap_bytes(&self) -> usize {
        // Arc header (16) + text per name, the Vec slot (16) and the map entry (20 + control byte).
        self.bytes + self.names.len() * 16 + self.names.capacity() * 16 + self.ids.capacity() * 21
    }
}

/// What search needs of a chunk besides its postings. Text and vector live in Postgres for a
/// store-backed index.
struct Meta {
    hash: Hash,
    path: u32,
    /// Interned kind; `DEAD` once the chunk was dropped (ids are never reused).
    kind: u32,
    start: u32,
    end: u32,
    symbol: Option<Box<str>>,
}

const DEAD: u32 = u32::MAX;

/// A file of one branch: its blob hash, its chunks' ids in file order and where each sits.
struct FileEntry {
    sha: Hash,
    ids: Box<[u32]>,
    /// (start, end) line of each id in this file; None for a row stored before positions were
    /// kept per file (the chunk's own, possibly outdated, lines are used and the next full
    /// walk rewrites the row).
    spans: Option<Box<[(u32, u32)]>>,
}

const NO_BRANCH: u16 = u16::MAX;

/// The chunks one search may return, resolved once per branch filter and cached until the next
/// mutation: for each chunk id the branch it is shown under (deduplicated across branches).
struct CandSet {
    branch_of: Vec<u16>,
    names: Vec<String>,
    n: usize,
    avg_len: f64,
    /// term id -> document frequency within this set, filled lazily by `bm25_scored`.
    df: Mutex<HashMap<u32, u32>>,
}

impl CandSet {
    fn allowed(&self, id: u32) -> bool {
        self.branch_of
            .get(id as usize)
            .is_some_and(|b| *b != NO_BRANCH)
    }
    fn branch(&self, id: u32) -> &str {
        &self.names[self.branch_of[id as usize] as usize]
    }
}

/// Branch preference when the same chunk exists on several branches: the working tree first,
/// then the repo's default branch (its mirror's HEAD, when known), then main, master and the
/// rest by name.
fn branch_rank<'a>(b: &'a str, default: Option<&str>) -> (u8, &'a str) {
    match b {
        LIVE => (0, b),
        _ if default == Some(b) => (1, b),
        "main" => (2, b),
        "master" => (3, b),
        _ => (4, b),
    }
}

/// One repo's search index. Chunks are numbered by a dense u32 id (never reused until
/// `compact` renumbers them, which bumps `epoch`); everything per chunk is a slot in a Vec
/// indexed by that id, paths/branches/kinds are interned, hashes are 32 raw bytes and the
/// BM25 postings are varint-packed (see `postings`).
#[derive(Default)]
pub struct Index {
    repo: String,
    branches: Interner,
    paths: Interner,
    kinds: Interner,
    /// (branch, path) -> blob hash and chunk ids
    files: HashMap<(u32, u32), FileEntry>,
    /// Chunk ids held by `files` (for the memory estimate).
    file_ids: usize,
    /// content hash -> chunk id; shared across branches and paths with equal content
    by_hash: HashMap<Hash, u32>,
    /// chunk id -> metadata (dropped chunks keep a `DEAD` slot until `compact`)
    metas: Vec<Meta>,
    /// chunk id -> BM25 document length, so scoring a posting list needs no other lookups
    lens: Vec<u32>,
    /// chunk id -> text, only without a store (Postgres holds it otherwise; see `fill_texts`)
    texts: HashMap<u32, Box<str>>,
    text_bytes: usize,
    /// chunk id -> embedding, only without a store
    vecs: HashMap<u32, Box<[f32]>>,
    sym_bytes: usize,
    /// BM25 term dictionary shared by every chunk of this index. Grows only.
    terms: HashMap<Box<str>, u32>,
    term_bytes: usize,
    /// Inverted index: term id -> (chunk id, term frequency), ids ascending. Entries of
    /// dropped chunks stay until `compact`.
    postings: Postings,
    dead: usize,
    /// Bumped whenever chunk ids are renumbered; a search that dropped the lock in between
    /// redoes its lexical stage.
    epoch: u64,
    /// Candidate sets per branch filter; cleared on every mutation.
    cands: Mutex<HashMap<Option<String>, Arc<CandSet>>>,
    /// Reusable BM25 accumulator indexed by chunk id; all zero between searches.
    scratch: Mutex<Vec<f64>>,
    /// tombstones: (branch, path) -> blob sha at deletion
    pub tombstones: HashMap<(String, String), String>,
    store: Option<Arc<PgStore>>,
    /// The repo's default branch (its mirror's HEAD), preferred when a chunk is on several.
    default_branch: Option<Box<str>>,
}

impl Index {
    pub fn new(repo: &str) -> Self {
        Self {
            repo: repo.into(),
            ..Default::default()
        }
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub(crate) fn store(&self) -> Option<Arc<PgStore>> {
        self.store.clone()
    }

    /// Sets the branch unfiltered searches show a chunk under when several branches have it.
    pub fn set_default_branch(&mut self, branch: Option<&str>) {
        let b = branch.filter(|b| !b.is_empty()).map(Box::from);
        if b != self.default_branch {
            self.default_branch = b;
            self.invalidate();
        }
    }

    pub fn default_branch(&self) -> Option<&str> {
        self.default_branch.as_deref()
    }

    /// Index backed by Postgres: state is streamed from it (chunks, then files) and every
    /// change is written through. Chunk text is tokenized and dropped row by row, so a load
    /// never holds the repo's text at once.
    pub fn with_store(repo: &str, store: Arc<PgStore>) -> Self {
        Self::load_from(repo, store).0
    }

    /// §with_store§ that says whether the load succeeded: None when Postgres failed part-way
    /// (the repo cache then does not keep a partial index).
    pub fn try_with_store(repo: &str, store: Arc<PgStore>) -> Option<Self> {
        let (ix, ok) = Self::load_from(repo, store);
        ok.then_some(ix)
    }

    fn load_from(repo: &str, store: Arc<PgStore>) -> (Self, bool) {
        let mut ix = Self::new(repo);
        let ok = store.load_stream(repo, &mut |row| match row {
            LoadRow::Chunk(c) => {
                ix.insert_chunk(c, None, true);
            }
            LoadRow::File {
                branch,
                path,
                sha,
                hashes,
                spans,
            } => ix.put_file_memory(&branch, &path, &sha, &hashes, spans.as_deref()),
        });
        ix.postings.rebuild(ix.terms.len(), Some);
        ix.shrink();
        ix.store = Some(store);
        (ix, ok)
    }

    fn shrink(&mut self) {
        self.metas.shrink_to_fit();
        self.lens.shrink_to_fit();
        self.by_hash.shrink_to_fit();
        self.files.shrink_to_fit();
        self.terms.shrink_to_fit();
    }

    /// Tokenizes, interns and posts a chunk; `drop_text` leaves the text to Postgres. Returns
    /// the chunk's id (the existing one when the content hash is already indexed), or None for
    /// a chunk whose hash is not a hex SHA-256.
    fn insert_chunk(
        &mut self,
        chunk: Chunk,
        vec: Option<Vec<f32>>,
        drop_text: bool,
    ) -> Option<u32> {
        let hash = hash_of(&chunk.content_hash)?;
        if let Some(&id) = self.by_hash.get(&hash) {
            return Some(id);
        }
        let mut t = tokenize(&chunk.text);
        for _ in 0..3 {
            t.extend(tokenize(chunk.symbol.as_deref().unwrap_or("")));
        }
        t.extend(tokenize(&chunk.path));
        let len = t.len() as u32;
        let mut tids: Vec<u32> = t
            .into_iter()
            .map(|w| {
                if let Some(&id) = self.terms.get(w.as_str()) {
                    return id;
                }
                let next = self.terms.len() as u32;
                self.term_bytes += w.len();
                self.terms.insert(w.into_boxed_str(), next);
                next
            })
            .collect();
        tids.sort_unstable();
        let id = self.metas.len() as u32;
        let mut i = 0;
        while i < tids.len() {
            let t = tids[i];
            let mut n = 1;
            while i + n < tids.len() && tids[i + n] == t {
                n += 1;
            }
            self.postings.push(t, id, n as u32);
            i += n;
        }
        self.lens.push(len);
        let symbol: Option<Box<str>> = chunk.symbol.map(String::into_boxed_str);
        self.sym_bytes += symbol.as_deref().map_or(0, str::len);
        self.metas.push(Meta {
            hash,
            path: self.paths.intern(&chunk.path),
            kind: self.kinds.intern(&chunk.kind),
            start: chunk.start_line as u32,
            end: chunk.end_line as u32,
            symbol,
        });
        if !drop_text {
            self.text_bytes += chunk.text.len();
            self.texts.insert(id, chunk.text.into_boxed_str());
        }
        if let Some(v) = vec.filter(|v| !v.is_empty()) {
            self.vecs.insert(id, v.into_boxed_slice());
        }
        self.by_hash.insert(hash, id);
        Some(id)
    }

    /// Records `branch:path` in memory with the ids of the chunks it references (hashes the
    /// index does not hold are left out: nothing could match them) and, when known, the lines
    /// each one occupies in this file (`spans`, one per hash; ignored when the count differs).
    fn put_file_memory(
        &mut self,
        branch: &str,
        path: &str,
        sha: &str,
        hashes: &[String],
        spans: Option<&[(u32, u32)]>,
    ) {
        let spans = spans.filter(|s| s.len() == hashes.len());
        let mut ids = Vec::with_capacity(hashes.len());
        let mut kept = Vec::with_capacity(if spans.is_some() { hashes.len() } else { 0 });
        for (i, h) in hashes.iter().enumerate() {
            if let Some(id) = hash_of(h).and_then(|k| self.by_hash.get(&k).copied()) {
                ids.push(id);
                if let Some(s) = spans {
                    kept.push(s[i]);
                }
            }
        }
        let key = (self.branches.intern(branch), self.paths.intern(path));
        self.file_ids += ids.len();
        let entry = FileEntry {
            sha: blob_key(sha),
            ids: ids.into_boxed_slice(),
            spans: spans.map(|_| kept.into_boxed_slice()),
        };
        if let Some(old) = self.files.insert(key, entry) {
            self.file_ids -= old.ids.len();
        }
    }

    fn file_key(&self, branch: &str, path: &str) -> Option<(u32, u32)> {
        Some((self.branches.id(branch)?, self.paths.id(path)?))
    }

    fn meta(&self, id: u32) -> Option<&Meta> {
        self.metas.get(id as usize).filter(|m| m.kind != DEAD)
    }

    /// The lines chunk `id` occupies in `branch`'s version of its file (the file row's spans),
    /// else the lines stored with the chunk, which are those of the first file version that
    /// produced it.
    fn span(&self, id: u32, branch: &str, m: &Meta) -> (u32, u32) {
        self.branches
            .id(branch)
            .and_then(|b| self.files.get(&(b, m.path)))
            .and_then(|f| {
                let i = f.ids.iter().position(|x| *x == id)?;
                f.spans.as_ref().map(|s| s[i])
            })
            .unwrap_or((m.start, m.end))
    }

    fn invalidate(&self) {
        self.cands.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    pub fn apply_push(
        &mut self,
        branch: &str,
        changes: Vec<Change>,
        emb: Option<&dyn Embedder>,
    ) -> PushStats {
        let mut st = PushStats::default();
        for ch in changes {
            match ch {
                Change::Delete { path } => {
                    if self.delete(branch, &path) {
                        st.tombstoned += 1;
                    }
                }
                Change::Upsert { path, text } => match self.prepare(branch, &path, &text) {
                    None => st.skipped += 1,
                    Some(p) => {
                        let vecs = emb.map(|e| e.embed(&p.texts()));
                        self.commit(p, vecs);
                        st.indexed += 1;
                    }
                },
            }
        }
        self.finish();
        st
    }

    /// Removes `branch:path`, leaving a tombstone. False if it was not indexed.
    pub fn delete(&mut self, branch: &str, path: &str) -> bool {
        let Some(f) = self
            .file_key(branch, path)
            .and_then(|k| self.files.remove(&k))
        else {
            return false;
        };
        self.file_ids -= f.ids.len();
        let sha = hex::encode(f.sha);
        if let Some(s) = &self.store {
            s.del_file(&self.repo, branch, path, &sha);
        }
        self.tombstones.insert((branch.into(), path.into()), sha);
        self.invalidate();
        true
    }

    /// Whether `branch:path` is indexed with blob hash `sha` (an upsert would change nothing).
    /// A row without per-file line spans counts as changed, so a full walk rewrites it.
    pub fn unchanged(&self, branch: &str, path: &str, sha: &str) -> bool {
        self.file_key(branch, path)
            .and_then(|k| self.files.get(&k))
            .is_some_and(|f| f.sha == blob_key(sha) && f.spans.is_some())
    }

    /// Read-only half of an upsert, so callers can embed without holding the index lock.
    /// None when the file is unchanged.
    pub fn prepare(&self, branch: &str, path: &str, text: &str) -> Option<Prepared> {
        let sha = sha_hex(text.as_bytes());
        if self.unchanged(branch, path, &sha) {
            return None;
        }
        Some(self.prepare_chunks(branch, path, sha, chunk_file(path, text), &HashSet::new()))
    }

    /// `prepare` for a file chunked by the caller (outside the index lock). Chunks already in
    /// the index, in `skip` (being written by an earlier batch) or repeated within the file are
    /// not fresh.
    pub(crate) fn prepare_chunks(
        &self,
        branch: &str,
        path: &str,
        sha: String,
        chunks: Vec<Chunk>,
        skip: &HashSet<String>,
    ) -> Prepared {
        let hashes = chunks.iter().map(|c| c.content_hash.clone()).collect();
        let spans = chunks
            .iter()
            .map(|c| (c.start_line as u32, c.end_line as u32))
            .collect();
        let mut seen = HashSet::new();
        let fresh = chunks
            .into_iter()
            .filter(|c| {
                !skip.contains(&c.content_hash)
                    && !self.has_chunk(&c.content_hash)
                    && seen.insert(c.content_hash.clone())
            })
            .collect();
        Prepared {
            branch: branch.into(),
            path: path.into(),
            sha,
            hashes,
            spans,
            fresh,
        }
    }

    fn has_chunk(&self, hex: &str) -> bool {
        hash_of(hex).is_some_and(|h| self.by_hash.contains_key(&h))
    }

    /// Commits a prepared file: writes its new chunks and file row to the store (when there is
    /// one), then indexes it in memory.
    pub fn commit(&mut self, p: Prepared, vecs: Option<Vec<Vec<f32>>>) {
        if let Some(s) = self.store.clone() {
            let rows: Vec<(&Chunk, Option<&[f32]>)> = p
                .fresh
                .iter()
                .enumerate()
                .filter(|(_, c)| !self.has_chunk(&c.content_hash))
                .map(|(i, c)| (c, vecs.as_ref().and_then(|v| v.get(i)).map(Vec::as_slice)))
                .collect();
            s.put_chunks(&self.repo, &rows);
            s.put_file(&self.repo, &p.branch, &p.path, &p.sha, &p.hashes, &p.spans);
        }
        self.commit_memory(p, vecs);
    }

    /// In-memory half of `commit`, for a file whose rows the caller already wrote to the store
    /// (see `ingest`). Chunks committed by a concurrent upsert since `prepare` are reused.
    pub(crate) fn commit_memory(&mut self, p: Prepared, vecs: Option<Vec<Vec<f32>>>) {
        self.tombstones.remove(&(p.branch.clone(), p.path.clone()));
        let store_backed = self.store.is_some();
        let mut vecs = vecs.map(Vec::into_iter);
        for c in p.fresh {
            let v = vecs.as_mut().and_then(Iterator::next);
            self.insert_chunk(c, if store_backed { None } else { v }, store_backed);
        }
        self.put_file_memory(&p.branch, &p.path, &p.sha, &p.hashes, Some(&p.spans));
        if self.postings.tail_len() >= 1 << 20 && self.postings.wants_rebuild() {
            self.postings.rebuild(self.terms.len(), Some);
        }
        self.invalidate();
    }

    /// Drops chunks no file references (memory and store). Run once after a push.
    pub fn finish(&mut self) {
        self.gc();
        if let Some(s) = &self.store {
            s.gc(&self.repo);
        }
    }

    /// In-memory part of `finish`; the caller runs the store gc without holding the index lock.
    pub fn finish_memory(&mut self) {
        self.gc();
    }

    /// Whether a committed branch holds `path` (with content `sha`, when given).
    pub fn base_has(&self, path: &str, sha: Option<&str>) -> bool {
        let Some(p) = self.paths.id(path) else {
            return false;
        };
        let live = self.branches.id(LIVE);
        let want = sha.map(blob_key);
        (0..self.branches.len())
            .filter(|b| Some(*b) != live)
            .filter_map(|b| self.files.get(&(b, p)))
            .any(|f| want.is_none_or(|w| w == f.sha))
    }

    /// Paths in the live overlay: (path, Some(sha)) for edited files, (path, None) for deleted ones.
    pub fn live_paths(&self) -> Vec<(String, Option<String>)> {
        let live = self.branches.id(LIVE);
        let mut v: Vec<_> = self
            .files
            .iter()
            .filter(|((b, _), _)| Some(*b) == live)
            .map(|((_, p), f)| (self.paths.name(*p).to_string(), Some(hex::encode(f.sha))))
            .collect();
        v.extend(
            self.tombstones
                .keys()
                .filter(|(b, _)| b == LIVE)
                .map(|(_, p)| (p.clone(), None)),
        );
        v
    }

    /// Removes `path` from the live overlay (edit reverted or committed); the base branch shows again.
    pub fn live_revert(&mut self, path: &str) {
        self.tombstones
            .remove(&(LIVE.to_string(), path.to_string()));
        if let Some(f) = self
            .file_key(LIVE, path)
            .and_then(|k| self.files.remove(&k))
        {
            self.file_ids -= f.ids.len();
            if let Some(s) = &self.store {
                s.del_file(&self.repo, LIVE, path, &hex::encode(f.sha));
                s.del_tombstone(&self.repo, LIVE, path);
            }
        }
        self.invalidate();
    }

    /// Marks `path` deleted in the working tree: hides it from every branch in unfiltered searches.
    pub fn live_delete(&mut self, path: &str) {
        self.live_revert(path);
        self.tombstones
            .insert((LIVE.into(), path.into()), String::new());
        self.invalidate();
    }

    fn gc(&mut self) {
        let mut live = vec![false; self.metas.len()];
        for f in self.files.values() {
            for &id in f.ids.iter() {
                live[id as usize] = true;
            }
        }
        let mut dropped = 0;
        for (id, m) in self.metas.iter_mut().enumerate() {
            if m.kind == DEAD || live[id] {
                continue;
            }
            self.by_hash.remove(&m.hash);
            self.sym_bytes -= m.symbol.take().map_or(0, |s| s.len());
            m.kind = DEAD;
            if let Some(t) = self.texts.remove(&(id as u32)) {
                self.text_bytes -= t.len();
            }
            self.vecs.remove(&(id as u32));
            dropped += 1;
        }
        if dropped > 0 {
            self.dead += dropped;
            self.invalidate();
        }
        // Postings of dropped chunks are skipped at query time; renumber once they are a quarter
        // of the index, so a long run of pushes does not leave the scans dominated by dead ids.
        if self.dead > 1000 && self.dead * 4 > self.metas.len() {
            self.compact();
        } else if self.postings.wants_rebuild() {
            self.postings.rebuild(self.terms.len(), Some);
        }
    }

    /// Drops the slots and postings of dead chunks and renumbers the live ones (keeping their
    /// order, so posting lists stay sorted).
    fn compact(&mut self) {
        let mut map = vec![u32::MAX; self.metas.len()];
        let mut next = 0u32;
        for (id, m) in self.metas.iter().enumerate() {
            if m.kind != DEAD {
                map[id] = next;
                next += 1;
            }
        }
        let remap = |id: u32| Some(map[id as usize]).filter(|n| *n != u32::MAX);
        self.postings.rebuild(self.terms.len(), remap);
        let lens = std::mem::take(&mut self.lens);
        let metas = std::mem::take(&mut self.metas);
        for (m, l) in metas.into_iter().zip(lens) {
            if m.kind != DEAD {
                self.metas.push(m);
                self.lens.push(l);
            }
        }
        self.metas.shrink_to_fit();
        self.lens.shrink_to_fit();
        for v in self.by_hash.values_mut() {
            *v = map[*v as usize];
        }
        for f in self.files.values_mut() {
            for id in f.ids.iter_mut() {
                *id = map[*id as usize];
            }
        }
        // Paths no file or chunk refers to any more leave the interner.
        let old = std::mem::take(&mut self.paths);
        let mut new = Interner::default();
        let mut pmap: HashMap<u32, u32> = HashMap::new();
        let mut repath =
            |p: u32, new: &mut Interner| *pmap.entry(p).or_insert_with(|| new.intern(old.name(p)));
        for m in self.metas.iter_mut() {
            m.path = repath(m.path, &mut new);
        }
        self.files = std::mem::take(&mut self.files)
            .into_iter()
            .map(|((b, p), f)| ((b, repath(p, &mut new)), f))
            .collect();
        self.paths = new;
        self.by_hash.shrink_to_fit();
        self.texts = std::mem::take(&mut self.texts)
            .into_iter()
            .filter_map(|(id, t)| remap(id).map(|n| (n, t)))
            .collect();
        self.vecs = std::mem::take(&mut self.vecs)
            .into_iter()
            .filter_map(|(id, v)| remap(id).map(|n| (n, v)))
            .collect();
        *self.scratch.lock().unwrap_or_else(|p| p.into_inner()) = Vec::new();
        self.dead = 0;
        self.epoch += 1;
        self.invalidate();
    }

    pub fn chunk_count(&self) -> usize {
        self.by_hash.len()
    }

    /// Bytes of chunk text held in memory: zero for a store-backed index.
    pub fn resident_text_bytes(&self) -> usize {
        self.text_bytes
    }

    /// Total posting entries (one per distinct term per chunk), live and dead.
    pub fn posting_count(&self) -> usize {
        self.postings.len()
    }

    /// Estimated heap bytes of this index (maps at capacity, interned strings, postings,
    /// in-memory texts and vectors). O(1) apart from the posting tail; used by the repo cache
    /// to keep resident indexes under its budget.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let map = |cap: usize, entry: usize| cap * (entry + 1);
        self.metas.capacity() * size_of::<Meta>()
            + self.sym_bytes
            + self.lens.capacity() * 4
            + map(self.by_hash.capacity(), size_of::<(Hash, u32)>())
            + map(self.files.capacity(), size_of::<((u32, u32), FileEntry)>())
            + self.file_ids * 12 // id + (start, end) span
            + map(self.terms.capacity(), size_of::<(Box<str>, u32)>())
            + self.term_bytes
            + self.terms.len() * 8
            + self.postings.heap_bytes()
            + self.branches.heap_bytes()
            + self.paths.heap_bytes()
            + self.kinds.heap_bytes()
            + self.text_bytes
            + map(self.texts.capacity(), 20)
            + self.vecs.values().map(|v| v.len() * 4 + 16).sum::<usize>()
            + self.metas.len() * 8 // BM25 accumulator (f64 per id), allocated on first search
    }

    /// Deterministic order for equal scores: file path, then line.
    fn tie_key(&self, id: u32) -> (&str, usize) {
        self.meta(id)
            .map(|m| (self.paths.name(m.path), m.start as usize))
            .unwrap_or(("", 0))
    }

    pub fn term_count(&self) -> usize {
        self.terms.len()
    }

    /// Candidate set for a branch filter, built once and cached until the next mutation.
    fn cand_set(&self, branch: Option<&str>) -> Arc<CandSet> {
        let key = branch.map(String::from);
        if let Some(c) = self
            .cands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
        {
            return c.clone();
        }
        let cs = Arc::new(self.build_cands(branch));
        self.cands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, cs.clone());
        cs
    }

    fn build_cands(&self, branch: Option<&str>) -> CandSet {
        let mut names: Vec<String> = Vec::new();
        let mut branch_of = vec![NO_BRANCH; self.metas.len()];
        let live = self.branches.id(LIVE);
        // Paths deleted in the working tree.
        let live_dead: HashSet<u32> = self
            .tombstones
            .keys()
            .filter(|(b, _)| b == LIVE)
            .filter_map(|(_, p)| self.paths.id(p))
            .collect();
        let shadowed = |b: u32, p: u32| {
            Some(b) != live
                && (live.is_some_and(|l| self.files.contains_key(&(l, p)))
                    || live_dead.contains(&p))
        };
        // Some(None): the filter names a branch this index has never seen.
        let want = branch.map(|b| self.branches.id(b));
        let mut sum_len = 0u64;
        let mut n = 0usize;
        for (&(b, p), f) in &self.files {
            // Unfiltered searches see the live overlay in place of the committed file.
            match want {
                Some(w) if w != Some(b) => continue,
                None if shadowed(b, p) => continue,
                _ => {}
            }
            let bname = self.branches.name(b);
            let bi = match names.iter().position(|x| x == bname) {
                Some(i) => i as u16,
                None => {
                    names.push(bname.to_string());
                    (names.len() - 1) as u16
                }
            };
            for &id in f.ids.iter() {
                let Some(slot) = branch_of.get_mut(id as usize) else {
                    continue;
                };
                if *slot == NO_BRANCH {
                    *slot = bi;
                    sum_len += self.lens[id as usize] as u64;
                    n += 1;
                } else if branch_rank(bname, self.default_branch.as_deref())
                    < branch_rank(&names[*slot as usize], self.default_branch.as_deref())
                {
                    // Same chunk on several branches: show it once, under the preferred branch.
                    *slot = bi;
                }
            }
        }
        CandSet {
            branch_of,
            names,
            n,
            avg_len: (sum_len.max(1) as f64) / (n.max(1) as f64),
            df: Mutex::default(),
        }
    }

    fn bm25(&self, q: &str, cs: &CandSet, n: usize) -> Vec<u32> {
        self.bm25_scored(q, cs, n)
            .into_iter()
            .map(|x| x.0)
            .collect()
    }

    /// Document frequency of `t` within the candidate set (cached on the set).
    fn df(&self, cs: &CandSet, t: u32) -> u32 {
        let mut cache = cs.df.lock().unwrap_or_else(|p| p.into_inner());
        *cache.entry(t).or_insert_with(|| {
            self.postings
                .get(t)
                .iter()
                .filter(|(id, _)| cs.allowed(*id))
                .count() as u32
        })
    }

    /// BM25 over the inverted index, restricted to the candidate set, best `n` first (ties by
    /// path, then line). Query terms the index has never seen match nothing.
    ///
    /// Scores are exact; the cost guards only skip work that cannot change the top `n`:
    /// terms are processed rarest first into a dense accumulator, and once the remaining terms
    /// are all "common" (in more than half of the set) and the n-th best partial score already
    /// reaches the most those terms could add (`idf * 2.2` each; the BM25 term weight is
    /// below `k1 + 1`), a chunk none of the rarer terms matched cannot reach the top `n`, so
    /// the common terms only update the chunks already scored (seeking through their
    /// skip blocks when that is cheaper than a scan).
    fn bm25_scored(&self, q: &str, cs: &CandSet, n: usize) -> Vec<(u32, f64)> {
        self.bm25_scored_with(q, cs, n, None)
    }

    /// The query terms this index knows, with their document frequency in `cs` (0 omitted).
    fn corpus_part(&self, q: &str, cs: &CandSet) -> Corpus {
        let mut c = Corpus {
            n: cs.n as u64,
            df: HashMap::new(),
        };
        for t in tokenize(q).into_iter().collect::<HashSet<String>>() {
            if let Some(&id) = self.terms.get(t.as_str()) {
                let d = self.df(cs, id);
                if d > 0 {
                    c.df.insert(t, d as u64);
                }
            }
        }
        c
    }

    /// `bm25_scored` with the IDF taken from `corpus` (several repos' statistics) instead of
    /// this candidate set, so scores of different repos are on one scale.
    fn bm25_scored_with(
        &self,
        q: &str,
        cs: &CandSet,
        n: usize,
        corpus: Option<&Corpus>,
    ) -> Vec<(u32, f64)> {
        if n == 0 {
            return vec![];
        }
        let nd = cs.n as f64;
        let local_idf = |d: u32| ((nd - d as f64 + 0.5) / (d as f64 + 0.5) + 1.0).ln();
        // (df in this set, idf weight, postings)
        let mut qt: Vec<(u32, f64, crate::postings::List<'_>)> = tokenize(q)
            .into_iter()
            .collect::<HashSet<String>>()
            .iter()
            .filter_map(|t| self.terms.get(t.as_str()).map(|id| (t, *id)))
            .map(|(t, id)| {
                let d = self.df(cs, id);
                let w = corpus.map_or_else(|| local_idf(d), |c| c.idf(t));
                (d, w, self.postings.get(id))
            })
            .filter(|(d, _, _)| *d > 0)
            .collect();
        if qt.is_empty() {
            return vec![];
        }
        qt.sort_by_key(|(d, _, p)| (*d, p.len()));
        let weight = |id: u32, f: u32| {
            let (f, len) = (f as f64, self.lens[id as usize] as f64);
            f * 2.2 / (f + 1.2 * (0.25 + 0.75 * len / cs.avg_len))
        };
        let mut guard = self.scratch.try_lock().ok();
        let mut local = Vec::new();
        let acc: &mut Vec<f64> = match guard.as_deref_mut() {
            Some(v) => v,
            None => &mut local,
        };
        if acc.len() < self.metas.len() {
            acc.resize(self.metas.len(), 0.0);
        }
        let mut touched: Vec<u32> = Vec::new();
        let common_from = qt
            .iter()
            .position(|(d, _, _)| *d as usize * 2 > cs.n)
            .unwrap_or(qt.len());
        let mut only_touched = false;
        for (i, (_, w, p)) in qt.iter().enumerate() {
            let w = *w;
            if i == common_from && i > 0 && touched.len() >= n {
                let bound: f64 = qt[i..].iter().map(|(_, w, _)| w * 2.2).sum();
                let mut part: Vec<f64> = touched.iter().map(|&id| acc[id as usize]).collect();
                let (_, kth, _) = part.select_nth_unstable_by(n - 1, |a, b| b.total_cmp(a));
                only_touched = *kth >= bound;
            }
            if !only_touched {
                for (id, f) in p.iter() {
                    if !cs.allowed(id) {
                        continue;
                    }
                    let slot = &mut acc[id as usize];
                    if *slot == 0.0 {
                        touched.push(id);
                    }
                    *slot += w * weight(id, f);
                }
            } else if touched.len() * 16 < p.len() {
                touched.sort_unstable();
                p.for_each_in(&touched, |id, f| acc[id as usize] += w * weight(id, f));
            } else {
                for (id, f) in p.iter() {
                    let slot = &mut acc[id as usize];
                    if *slot > 0.0 {
                        *slot += w * weight(id, f);
                    }
                }
            }
        }
        let scored: Vec<(u32, f64)> = touched
            .iter()
            .map(|&id| (id, std::mem::take(&mut acc[id as usize])))
            .filter(|x| x.1 > 0.0)
            .collect();
        self.top_n(scored, n)
    }

    /// The best `n` of `v` by score, ties by (path, line), sorted. Selects before sorting, so
    /// tie keys are only computed for the final `n` and the ties at the cut.
    fn top_n(&self, mut v: Vec<(u32, f64)>, n: usize) -> Vec<(u32, f64)> {
        if v.len() > n {
            v.select_nth_unstable_by(n - 1, |a, b| b.1.total_cmp(&a.1));
            let cut = v[n - 1].1;
            let mut top: Vec<(u32, f64)> = v[..n].iter().copied().filter(|x| x.1 > cut).collect();
            // Equal scores may straddle the partition: pick among all of them by tie key.
            let mut ties: Vec<(u32, f64)> = v.iter().copied().filter(|x| x.1 == cut).collect();
            ties.sort_by_cached_key(|x| self.tie_key(x.0));
            ties.truncate(n - top.len());
            top.extend(ties);
            v = top;
        }
        // Stable sort by score over the tie-key order: (score desc, path, line).
        v.sort_by_cached_key(|x| self.tie_key(x.0));
        v.sort_by(|a, b| b.1.total_cmp(&a.1));
        v
    }

    /// Lexical half of a search plus everything else that needs the index but not Postgres.
    fn stage_lexical(
        &self,
        query: &str,
        branch: Option<&str>,
        mode: Mode,
        qv: Option<&[f32]>,
    ) -> Stage {
        let cs = self.cand_set(branch);
        let lex = if mode != Mode::Semantic {
            self.bm25(query, &cs, 50)
        } else {
            vec![]
        };
        let mem_dense = match (mode, qv, &self.store) {
            (Mode::Lexical, _, _) | (_, None, _) | (_, _, Some(_)) => None,
            (_, Some(qv), None) => {
                let mut s: Vec<(u32, f32)> = self
                    .vecs
                    .iter()
                    .filter(|(id, _)| cs.allowed(**id))
                    .map(|(id, v)| (*id, cosine(qv, v)))
                    .collect();
                s.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                Some(s.into_iter().take(50).map(|x| x.0).collect())
            }
        };
        Stage {
            cs,
            lex,
            mem_dense,
            store: self.store.clone(),
            repo: self.repo.clone(),
            epoch: self.epoch,
        }
    }

    /// Fuses the lexical and dense lists into the best `k` hits (text filled in only without a
    /// store; see `fill_texts`). The flag says whether both lists put the same chunk first,
    /// which is then the first hit. `st` must come from this index at its current epoch.
    fn stage_fuse(&self, st: &Stage, dense_hashes: &[String], k: usize) -> (Vec<Pending>, bool) {
        let cs = &st.cs;
        let dense: Vec<u32> = match &st.mem_dense {
            Some(d) => d.clone(),
            None => dense_hashes
                .iter()
                .filter_map(|h| hash_of(h).and_then(|k| self.by_hash.get(&k).copied()))
                .filter(|id| cs.allowed(*id))
                .take(50)
                .collect(),
        };
        let to_ids = |v: &[u32]| v.iter().map(|i| i.to_string()).collect::<Vec<_>>();
        let (lex_s, dense_s) = (to_ids(&st.lex), to_ids(&dense));
        let agree = top_agree(&dense_s, &lex_s);
        let mut fused: Vec<(u32, f64)> = rrf(&[lex_s, dense_s])
            .into_iter()
            .filter_map(|(id, s)| id.parse().ok().map(|id| (id, s)))
            .collect();
        fused.truncate(k);
        let out = fused
            .iter()
            .filter_map(|(id, score)| self.meta(*id).map(|m| (*id, *score, m)))
            .map(|(id, score, m)| {
                let (start, end) = self.span(id, cs.branch(id), m);
                (id, score, m, start, end)
            })
            .map(|(id, score, m, start, end)| Pending {
                hash: hex::encode(m.hash),
                hit: Hit {
                    repo: self.repo.clone(),
                    branch: cs.branch(id).into(),
                    path: self.paths.name(m.path).to_string(),
                    symbol: m.symbol.as_deref().map(String::from),
                    kind: self.kinds.name(m.kind).to_string(),
                    start_line: start as usize,
                    end_line: end as usize,
                    score,
                    snippet: String::new(),
                    text: self
                        .texts
                        .get(&id)
                        .map(|t| t.to_string())
                        .unwrap_or_default(),
                },
            })
            .collect();
        (out, agree)
    }

    /// Search of one index. Used by tests and single-threaded callers; the daemon uses
    /// `search_shared`, which does not hold the index lock across Postgres round trips.
    pub fn search(
        &self,
        query: &str,
        branch: Option<&str>,
        mode: Mode,
        k: usize,
        emb: Option<&dyn Embedder>,
        rr: Option<&dyn Reranker>,
    ) -> Vec<Hit> {
        let qv = match (mode, emb) {
            (Mode::Lexical, _) | (_, None) => None,
            (_, Some(e)) => Some(e.embed(&[query_text(query)]).pop().unwrap_or_default()),
        };
        let st = self.stage_lexical(query, branch, mode, qv.as_deref());
        let dense = st.dense(branch, mode, qv.as_deref());
        let (pending, _) = self.stage_fuse(&st, &dense, if rr.is_some() { 20 } else { k });
        let mut hits = fill_texts(&st, pending);
        if let Some(r) = rr {
            let docs: Vec<String> = hits.iter().map(|h| h.text.clone()).collect();
            for (h, rs) in hits.iter_mut().zip(r.rerank(query, &docs)) {
                h.score = rs as f64;
            }
            hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        }
        hits.truncate(k);
        hits
    }
}

/// State carried from the locked lexical stage to the unlocked dense query and back.
struct Stage {
    cs: Arc<CandSet>,
    lex: Vec<u32>,
    /// Dense ranking computed in memory (index without a store).
    mem_dense: Option<Vec<u32>>,
    store: Option<Arc<PgStore>>,
    repo: String,
    /// The index epoch the chunk ids above belong to.
    epoch: u64,
}

impl Stage {
    /// Nearest chunk hashes from Postgres; empty without a store or query vector.
    fn dense(&self, branch: Option<&str>, mode: Mode, qv: Option<&[f32]>) -> Vec<String> {
        match (&self.store, qv) {
            (Some(st), Some(q)) if mode != Mode::Lexical => st.dense(&self.repo, branch, q, 50),
            _ => vec![],
        }
    }
}

struct Pending {
    hit: Hit,
    hash: String,
}

/// Fills hit texts from Postgres (one round trip) and derives the 12-line snippets.
fn fill_texts(st: &Stage, pending: Vec<Pending>) -> Vec<Hit> {
    let by_hash = match &st.store {
        Some(s) if !pending.is_empty() => {
            let hashes: Vec<&str> = pending.iter().map(|p| p.hash.as_str()).collect();
            s.texts(&st.repo, &hashes)
        }
        _ => HashMap::new(),
    };
    pending
        .into_iter()
        .map(|p| {
            let mut h = p.hit;
            if st.store.is_some() {
                h.text = by_hash.get(&p.hash).cloned().unwrap_or_default();
            }
            h.snippet = h.text.lines().take(12).collect::<Vec<_>>().join("\n");
            h
        })
        .collect()
}

/// Wall time of one repo's search stages, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Timings {
    /// Candidate set + BM25 (+ in-memory dense), including the wait for the index lock.
    pub lexical: f64,
    /// Postgres HNSW query.
    pub dense: f64,
    /// RRF fusion and hit assembly, including the second wait for the index lock.
    pub fuse: f64,
    /// Chunk text round trip.
    pub texts: f64,
}

/// One repo's search result from `search_shared`.
#[derive(Debug, Default)]
pub struct RepoHits {
    pub hits: Vec<Hit>,
    pub timings: Timings,
    /// Lexical and dense rankings put the same chunk first (it is `hits[0]` unless `k` was 0).
    pub top_agree: bool,
}

/// The index lock is poisoned (an ingest panicked while holding it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Search of a shared index that holds its lock only for the in-memory stages: lock, candidate
/// set + BM25, unlock; Postgres dense query; lock, fuse + assemble hits, unlock; chunk texts.
/// Ingest and other searches of the repo interleave with the Postgres round trips. A chunk
/// dropped in between is simply left out of the hits; if a compaction renumbered the ids in
/// between, the lexical stage runs again under the second lock.
/// `qv` is the query embedding (embedded once by the caller for every repo).
pub fn search_shared(
    ix: &Mutex<Index>,
    query: &str,
    branch: Option<&str>,
    mode: Mode,
    k: usize,
    qv: Option<&[f32]>,
) -> Result<RepoHits, Busy> {
    let t = Instant::now();
    let mut st = ix
        .lock()
        .map_err(|_| Busy)?
        .stage_lexical(query, branch, mode, qv);
    let lexical = ms_since(t);
    let t = Instant::now();
    let dense_hashes = st.dense(branch, mode, qv);
    let dense = ms_since(t);
    let t = Instant::now();
    let (pending, top_agree) = {
        let g = ix.lock().map_err(|_| Busy)?;
        if g.epoch != st.epoch {
            // Chunk ids were renumbered while the lock was free: redo the in-memory stage.
            st = g.stage_lexical(query, branch, mode, qv);
        }
        g.stage_fuse(&st, &dense_hashes, k)
    };
    let fuse = ms_since(t);
    let t = Instant::now();
    let hits = fill_texts(&st, pending);
    Ok(RepoHits {
        hits,
        timings: Timings {
            lexical,
            dense,
            fuse,
            texts: ms_since(t),
        },
        top_agree,
    })
}

/// Corpus-wide BM25 statistics of a query over several repos' candidate sets: the summed
/// candidate count and, per query term, the summed document frequency. An unscoped search
/// scores every repo with this IDF, so a term is worth the same in each repo and BM25 scores
/// are comparable across repos (per-repo IDF made a rare-in-repo term outscore a term that is
/// rare across the whole corpus).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Corpus {
    pub n: u64,
    pub df: HashMap<String, u64>,
}

impl Corpus {
    fn idf(&self, t: &str) -> f64 {
        let nd = self.n as f64;
        let d = self.df.get(t).copied().unwrap_or(0) as f64;
        ((nd - d + 0.5) / (d + 0.5) + 1.0).ln()
    }

    fn add(&mut self, o: Corpus) {
        self.n += o.n;
        for (t, d) in o.df {
            *self.df.entry(t).or_default() += d;
        }
    }
}

/// One row of the global dense ranking: (repo, chunk hash hex, cosine distance), nearest first.
pub type DenseRow = (String, String, f32);

/// Length of each global ranking (lexical, dense) fed into the one fusion, as per repo.
const GLOBAL_LIST: usize = 50;

/// Result of `search_global`.
#[derive(Debug, Default)]
pub struct GlobalHits {
    pub hits: Vec<Hit>,
    /// `lexical`: both lexical passes (wall time, repos in parallel); `dense`: the in-memory
    /// dense ranking when there is no store (the caller times the Postgres query); `fuse`:
    /// merge, fusion and hit assembly; `texts`: the one chunk-text round trip.
    pub timings: Timings,
    /// The global lexical and dense rankings put the same chunk first (it is `hits[0]`).
    pub top_agree: bool,
    /// Repos whose index lock is poisoned (left out).
    pub busy: Vec<String>,
}

/// What one repo contributes to a global search.
#[derive(Default)]
struct Part {
    /// (hash, BM25 score with the corpus IDF, path, start line), best first.
    lex: Vec<(Hash, f64, String, u32)>,
    /// (hash, distance), nearest first; only chunks visible under the branch filter.
    dense: Vec<(Hash, f32)>,
    busy: bool,
}

/// One search over several repos with ONE ranking per signal, fused once (items 4+5 of the
/// 2026-12-14 review), instead of a fused list per repo merged by rank-based scores:
///
/// - lexical: each repo runs BM25 with the corpus-wide IDF (`Corpus`, from a first pass over
///   every repo's candidate set), so the per-repo top lists merge by score into one ranking;
/// - dense: `dense_rows` is the global HNSW list (`PgStore::nearest`, cosine distance is
///   comparable across repos), filtered per repo by branch and working-tree state; without a
///   store each repo ranks its in-memory vectors and the lists merge by distance;
/// - RRF over the two global lists, best `k` kept, chunk texts fetched once for those.
///
/// Repos run in parallel (one thread each, a barrier between the two lexical passes); each
/// index lock is held only for in-memory work. With one repo the lexical ranking equals the
/// scoped search's.
pub fn search_global(
    repos: &[(String, Arc<Mutex<Index>>)],
    query: &str,
    branch: Option<&str>,
    mode: Mode,
    k: usize,
    qv: Option<&[f32]>,
    dense_rows: &[DenseRow],
) -> GlobalHits {
    let t_lex = Instant::now();
    let lexical = mode != Mode::Semantic && !tokenize(query).is_empty();
    let corpus = Mutex::new(Corpus::default());
    let barrier = std::sync::Barrier::new(repos.len().max(1));
    let part = |name: &str, ix: &Mutex<Index>| -> Part {
        // First pass: this repo's share of the corpus statistics. Every thread reaches the
        // barrier exactly once, also when its lock is poisoned.
        let mut busy = false;
        if lexical {
            match ix.lock() {
                Ok(g) => {
                    let cs = g.cand_set(branch);
                    let c = g.corpus_part(query, &cs);
                    corpus.lock().unwrap_or_else(|p| p.into_inner()).add(c);
                }
                Err(_) => busy = true,
            }
            barrier.wait();
        }
        if busy {
            return Part {
                busy: true,
                ..Default::default()
            };
        }
        let c = corpus.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Ok(g) = ix.lock() else {
            return Part {
                busy: true,
                ..Default::default()
            };
        };
        let cs = g.cand_set(branch);
        let lex = if lexical {
            g.bm25_scored_with(query, &cs, GLOBAL_LIST, Some(&c))
                .into_iter()
                .filter_map(|(id, s)| {
                    let m = g.meta(id)?;
                    Some((m.hash, s, g.paths.name(m.path).to_string(), m.start))
                })
                .collect()
        } else {
            vec![]
        };
        let dense = match (mode, qv) {
            (Mode::Lexical, _) | (_, None) => vec![],
            _ if g.store.is_some() => dense_rows
                .iter()
                .filter(|(r, _, _)| r == name)
                .filter_map(|(_, h, d)| {
                    let key = hash_of(h)?;
                    let id = *g.by_hash.get(&key)?;
                    cs.allowed(id).then_some((key, *d))
                })
                .take(GLOBAL_LIST)
                .collect(),
            (_, Some(q)) => {
                let mut s: Vec<(u32, f32)> = g
                    .vecs
                    .iter()
                    .filter(|(id, _)| cs.allowed(**id))
                    .map(|(id, v)| (*id, 1.0 - cosine(q, v)))
                    .collect();
                s.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
                s.into_iter()
                    .take(GLOBAL_LIST)
                    .filter_map(|(id, d)| Some((g.meta(id)?.hash, d)))
                    .collect()
            }
        };
        Part {
            lex,
            dense,
            busy: false,
        }
    };
    let parts: Vec<Part> = if repos.len() == 1 {
        vec![part(&repos[0].0, &repos[0].1)]
    } else {
        std::thread::scope(|s| {
            let hs: Vec<_> = repos
                .iter()
                .map(|(n, i)| {
                    let part = &part;
                    s.spawn(move || part(n, i))
                })
                .collect();
            hs.into_iter()
                .map(|h| {
                    h.join().unwrap_or(Part {
                        busy: true,
                        ..Default::default()
                    })
                })
                .collect()
        })
    };
    let lexical_ms = ms_since(t_lex);
    let t_fuse = Instant::now();
    let mut out = GlobalHits::default();
    // Global lexical ranking: score, then repo, path, line.
    let mut lex: Vec<(usize, Hash, f64, &str, u32)> = Vec::new();
    let mut dense: Vec<(usize, Hash, f32)> = Vec::new();
    for (ri, p) in parts.iter().enumerate() {
        if p.busy {
            out.busy.push(repos[ri].0.clone());
            continue;
        }
        lex.extend(
            p.lex
                .iter()
                .map(|(h, s, path, l)| (ri, *h, *s, path.as_str(), *l)),
        );
        dense.extend(p.dense.iter().map(|(h, d)| (ri, *h, *d)));
    }
    lex.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| repos[a.0].0.cmp(&repos[b.0].0))
            .then_with(|| a.3.cmp(b.3))
            .then(a.4.cmp(&b.4))
    });
    lex.truncate(GLOBAL_LIST);
    // dense_rows is nearest first; a stable sort by distance keeps that order for equal ones.
    dense.sort_by(|a, b| a.2.total_cmp(&b.2));
    dense.truncate(GLOBAL_LIST);
    out.top_agree = match (lex.first(), dense.first()) {
        (Some(l), Some(d)) => (l.0, l.1) == (d.0, d.1),
        _ => false,
    };
    let mut score: HashMap<(usize, Hash), f64> = HashMap::new();
    let keys = lex
        .iter()
        .map(|x| (x.0, x.1))
        .enumerate()
        .chain(dense.iter().map(|x| (x.0, x.1)).enumerate());
    for (rank, key) in keys {
        *score.entry(key).or_default() += 1.0 / (crate::rank::RRF_K + rank as f64 + 1.0);
    }
    let mut fused: Vec<((usize, Hash), f64)> = score.into_iter().collect();
    fused.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| repos[a.0.0].0.cmp(&repos[b.0.0].0))
            .then(a.0.1.cmp(&b.0.1))
    });
    fused.truncate(k);
    // Hits, one lock per repo that has any; a chunk dropped meanwhile is left out.
    let mut by_repo: HashMap<usize, Vec<(usize, Hash, f64)>> = HashMap::new();
    for (pos, ((ri, h), s)) in fused.iter().enumerate() {
        by_repo.entry(*ri).or_default().push((pos, *h, *s));
    }
    let mut slots: Vec<Option<Pending>> = (0..fused.len()).map(|_| None).collect();
    for (ri, want) in by_repo {
        let Ok(g) = repos[ri].1.lock() else {
            continue;
        };
        let cs = g.cand_set(branch);
        for (pos, h, s) in want {
            let Some(&id) = g.by_hash.get(&h) else {
                continue;
            };
            let Some(m) = g.meta(id) else { continue };
            if !cs.allowed(id) {
                continue;
            }
            let (start, end) = g.span(id, cs.branch(id), m);
            slots[pos] = Some(Pending {
                hash: hex::encode(h),
                hit: Hit {
                    repo: repos[ri].0.clone(),
                    branch: cs.branch(id).into(),
                    path: g.paths.name(m.path).to_string(),
                    symbol: m.symbol.as_deref().map(String::from),
                    kind: g.kinds.name(m.kind).to_string(),
                    start_line: start as usize,
                    end_line: end as usize,
                    score: s,
                    snippet: String::new(),
                    text: g.texts.get(&id).map(|t| t.to_string()).unwrap_or_default(),
                },
            });
        }
    }
    let pending: Vec<Pending> = slots.into_iter().flatten().collect();
    let fuse_ms = ms_since(t_fuse);
    let t_texts = Instant::now();
    let store = repos
        .iter()
        .find_map(|(_, i)| i.lock().ok().and_then(|g| g.store.clone()));
    let texts = match &store {
        Some(s) if !pending.is_empty() => {
            let keys: Vec<(String, String)> = pending
                .iter()
                .map(|p| (p.hit.repo.clone(), p.hash.clone()))
                .collect();
            s.texts_multi(&keys)
        }
        _ => HashMap::new(),
    };
    out.hits = pending
        .into_iter()
        .map(|p| {
            let mut h = p.hit;
            if store.is_some() {
                h.text = texts
                    .get(&(h.repo.clone(), p.hash))
                    .cloned()
                    .unwrap_or_default();
            }
            h.snippet = h.text.lines().take(12).collect::<Vec<_>>().join("\n");
            h
        })
        .collect();
    out.timings = Timings {
        lexical: lexical_ms,
        dense: 0.0,
        fuse: fuse_ms,
        texts: ms_since(t_texts),
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Index {
        /// (id, path, symbol, text) of every live chunk.
        fn docs(&self) -> Vec<(u32, String, Option<String>, String)> {
            (0..self.metas.len() as u32)
                .filter_map(|id| {
                    let m = self.meta(id)?;
                    Some((
                        id,
                        self.paths.name(m.path).to_string(),
                        m.symbol.as_deref().map(String::from),
                        self.texts
                            .get(&id)
                            .map(|t| t.to_string())
                            .unwrap_or_default(),
                    ))
                })
                .collect()
        }

        fn path_of(&self, id: u32) -> String {
            self.paths.name(self.meta(id).unwrap().path).to_string()
        }
    }

    fn up(p: &str, t: &str) -> Change {
        Change::Upsert {
            path: p.into(),
            text: t.into(),
        }
    }

    #[test]
    fn incremental_skip_and_tombstone() {
        let mut ix = Index::new("r");
        let s = ix.apply_push(
            "main",
            vec![up("a.rs", "fn alpha() {}\n"), up("b.rs", "fn beta() {}\n")],
            None,
        );
        assert_eq!(
            s,
            PushStats {
                indexed: 2,
                skipped: 0,
                tombstoned: 0
            }
        );
        let s = ix.apply_push(
            "main",
            vec![
                up("a.rs", "fn alpha() {}\n"),
                Change::Delete {
                    path: "b.rs".into(),
                },
            ],
            None,
        );
        assert_eq!(
            s,
            PushStats {
                indexed: 0,
                skipped: 1,
                tombstoned: 1
            }
        );
        assert!(
            ix.search("beta", None, Mode::Lexical, 5, None, None)
                .is_empty()
        );
        assert_eq!(
            ix.search("alpha", None, Mode::Lexical, 5, None, None)[0]
                .symbol
                .as_deref(),
            Some("alpha")
        );
        assert_eq!(ix.chunk_count(), 1);
    }

    #[test]
    fn branches_share_chunks_and_unfiltered_search_dedups_them() {
        let mut ix = Index::new("r");
        ix.apply_push("dev", vec![up("a.rs", "fn same() {}\n")], None);
        ix.apply_push("main", vec![up("a.rs", "fn same() {}\n")], None);
        assert_eq!(ix.chunk_count(), 1);
        assert_eq!(
            ix.search("same", Some("dev"), Mode::Lexical, 5, None, None)
                .len(),
            1
        );
        let all = ix.search("same", None, Mode::Lexical, 5, None, None);
        assert_eq!(all.len(), 1, "one hit per chunk, not per branch");
        assert_eq!(all[0].branch, "main", "default branch preferred");
    }

    #[test]
    fn hits_carry_the_lines_of_their_own_file_version() {
        let f = "fn moved_target() {\n    1;\n}\n";
        let mut ix = Index::new("r");
        ix.apply_push("main", vec![up("a.rs", f)], None);
        let hit = |ix: &Index, b: Option<&str>| {
            let h = ix.search("moved_target", b, Mode::Lexical, 1, None, None);
            (h[0].start_line, h[0].end_line, h[0].branch.clone())
        };
        assert_eq!(hit(&ix, None), (1, 3, "main".into()));
        // Lines inserted above: the chunk's content (and hash) is unchanged, its position is not.
        let moved = format!("// one\n// two\n\nconst X: u8 = 1;\n\n{f}");
        ix.apply_push("main", vec![up("a.rs", &moved)], None);
        assert_eq!(hit(&ix, None), (6, 8, "main".into()));
        // Another branch with the old version: each branch reports its own lines.
        ix.apply_push("dev", vec![up("a.rs", f)], None);
        assert_eq!(hit(&ix, Some("dev")), (1, 3, "dev".into()));
        assert_eq!(hit(&ix, Some("main")), (6, 8, "main".into()));
        // The live overlay too.
        let p = ix
            .prepare(LIVE, "a.rs", &format!("\n\n\n\n\n\n\n\n\n{f}"))
            .unwrap();
        ix.commit(p, None);
        assert_eq!(hit(&ix, None), (10, 12, LIVE.into()));
        assert_eq!(hit(&ix, Some("main")), (6, 8, "main".into()));
    }

    #[test]
    fn rows_without_spans_count_as_changed_and_use_chunk_lines() {
        let mut ix = Index::new("r");
        let text = "fn spanless() {}\n";
        ix.apply_push("main", vec![up("a.rs", text)], None);
        let sha = sha_hex(text.as_bytes());
        assert!(ix.unchanged("main", "a.rs", &sha));
        // A file row stored before spans existed (load of an old ix_files row).
        let hashes: Vec<String> = chunk_file("a.rs", text)
            .into_iter()
            .map(|c| c.content_hash)
            .collect();
        ix.put_file_memory("main", "a.rs", &sha, &hashes, None);
        assert!(
            !ix.unchanged("main", "a.rs", &sha),
            "a full walk rewrites it"
        );
        let h = ix.search("spanless", None, Mode::Lexical, 1, None, None);
        assert_eq!((h[0].start_line, h[0].end_line), (1, 1));
        // A span list that does not match the hashes is ignored.
        ix.put_file_memory("main", "a.rs", &sha, &hashes, Some(&[(4, 5), (6, 7)]));
        assert!(!ix.unchanged("main", "a.rs", &sha));
    }

    #[test]
    fn the_default_branch_wins_dedup() {
        let mut ix = Index::new("r");
        for b in ["main", "muninn"] {
            ix.apply_push(b, vec![up("a.rs", "fn same() {}\n")], None);
        }
        let first = |ix: &Index| {
            ix.search("same", None, Mode::Lexical, 5, None, None)[0]
                .branch
                .clone()
        };
        assert_eq!(first(&ix), "main");
        ix.set_default_branch(Some("muninn"));
        assert_eq!(first(&ix), "muninn");
        assert_eq!(ix.default_branch(), Some("muninn"));
    }

    #[test]
    fn live_overlay_shadows_committed_files() {
        let mut ix = Index::new("r");
        ix.apply_push(
            "main",
            vec![
                up("a.rs", "fn alphaword() {}\n"),
                up("b.rs", "fn betaword() {}\n"),
            ],
            None,
        );
        let p = ix.prepare(LIVE, "a.rs", "fn omegaword() {}\n").unwrap();
        ix.commit(p, None);
        ix.live_delete("b.rs");
        let names = |ix: &Index, q| ix.search(q, None, Mode::Lexical, 5, None, None).len();
        assert_eq!(
            names(&ix, "alphaword"),
            0,
            "edited file shows its live text"
        );
        assert_eq!(names(&ix, "omegaword"), 1);
        assert_eq!(names(&ix, "betaword"), 0, "deleted in the working tree");
        assert_eq!(
            ix.search("alphaword", Some("main"), Mode::Lexical, 5, None, None)
                .len(),
            1
        );
        assert_eq!(ix.live_paths().len(), 2);
        ix.live_revert("a.rs");
        ix.live_revert("b.rs");
        assert_eq!(
            (
                names(&ix, "alphaword"),
                names(&ix, "omegaword"),
                names(&ix, "betaword")
            ),
            (1, 0, 1)
        );
        assert!(ix.base_has("a.rs", None) && !ix.base_has("c.rs", None));
    }

    /// The pre-inverted-index BM25: per-chunk HashMap<String, f64> term frequencies.
    fn reference_bm25(q: &str, docs: &[(String, Option<String>, String)]) -> Vec<(String, f64)> {
        let tfs: Vec<(HashMap<String, f64>, f64)> = docs
            .iter()
            .map(|(path, sym, text)| {
                let mut t = tokenize(text);
                for _ in 0..3 {
                    t.extend(tokenize(sym.as_deref().unwrap_or("")));
                }
                t.extend(tokenize(path));
                let mut tf: HashMap<String, f64> = HashMap::new();
                for w in &t {
                    *tf.entry(w.clone()).or_default() += 1.0;
                }
                (tf, t.len() as f64)
            })
            .collect();
        let qt: HashSet<String> = tokenize(q).into_iter().collect();
        let nd = tfs.len() as f64;
        let avg = tfs.iter().map(|x| x.1).sum::<f64>().max(1.0) / nd;
        let mut out = vec![];
        for (i, (tf, len)) in tfs.iter().enumerate() {
            let mut sc = 0.0;
            for t in &qt {
                if let Some(f) = tf.get(t) {
                    let d = tfs.iter().filter(|x| x.0.contains_key(t)).count() as f64;
                    let idf = ((nd - d + 0.5) / (d + 0.5) + 1.0).ln();
                    sc += idf * f * 2.2 / (f + 1.2 * (0.25 + 0.75 * len / avg));
                }
            }
            if sc > 0.0 {
                out.push((docs[i].0.clone(), sc));
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }

    #[test]
    fn inverted_bm25_scores_match_reference() {
        let files = [
            (
                "src/cache.rs",
                "fn evict_cache() { /* cache cache disk */ }\n",
            ),
            ("src/disk.rs", "fn read_disk() { let diskCache = 1; }\n"),
            ("src/auth.rs", "fn check_auth() { /* login token */ }\n"),
            ("docs/cache.md", "# Cache\n\nThe cache keeps hot chunks.\n"),
        ];
        let mut ix = Index::new("r");
        ix.apply_push("main", files.iter().map(|(p, t)| up(p, t)).collect(), None);
        let cs = ix.cand_set(None);
        let docs: Vec<_> = ix.docs().into_iter().map(|d| (d.1, d.2, d.3)).collect();
        for q in [
            "cache disk",
            "diskCache",
            "login",
            "hot chunks cache",
            "nothing",
        ] {
            let want = reference_bm25(q, &docs);
            let got: Vec<(String, f64)> = ix
                .bm25_scored(q, &cs, 50)
                .into_iter()
                .map(|(i, s)| (ix.path_of(i), s))
                .collect();
            assert_eq!(got.len(), want.len(), "{q}");
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g.0, w.0, "{q}");
                assert!((g.1 - w.1).abs() < 1e-12, "{q}: {} vs {}", g.1, w.1);
            }
        }
    }

    /// Top-n selection, tie order and the common-term pruning (both the binary-search and the
    /// scan path) must return exactly the reference's first n, also on a branch-filtered set.
    #[test]
    fn bm25_top_n_with_common_terms_matches_reference() {
        let text = |i: usize| {
            format!(
                "fn f{i}() {{ common {} {} {} {} }}\n",
                if i % 5 < 3 { "mid" } else { "" },
                if i.is_multiple_of(13) { "low" } else { "" },
                if i.is_multiple_of(80) { "rare" } else { "" },
                "pad ".repeat(i % 7),
            )
        };
        let mut ix = Index::new("r");
        let main: Vec<Change> = (0..400)
            .map(|i| up(&format!("f{i:03}.rs"), &text(i)))
            .collect();
        ix.apply_push("main", main, None);
        let dev: Vec<Change> = (0..400)
            .step_by(3)
            .map(|i| up(&format!("d{i:03}.rs"), &format!("{} extra\n", text(i))))
            .collect();
        ix.apply_push("dev", dev, None);
        for branch in [Some("main"), Some("dev"), None] {
            let cs = ix.cand_set(branch);
            let docs: Vec<_> = ix
                .docs()
                .into_iter()
                .filter(|d| cs.allowed(d.0))
                .map(|d| (d.1, d.2, d.3))
                .collect();
            for (q, n) in [
                ("rare common", 2),
                ("rare mid common", 3),
                ("low common", 5),
                ("low mid", 10),
                ("common", 7),
                ("mid", 50),
                ("pad common", 20),
                ("rare low mid common pad", 400),
            ] {
                let want = reference_bm25(q, &docs);
                let got: Vec<(String, f64)> = ix
                    .bm25_scored(q, &cs, n)
                    .into_iter()
                    .map(|(i, s)| (ix.path_of(i), s))
                    .collect();
                assert_eq!(got.len(), want.len().min(n), "{branch:?} {q}");
                for (g, w) in got.iter().zip(&want) {
                    assert_eq!(g.0, w.0, "{branch:?} {q}");
                    assert!((g.1 - w.1).abs() < 1e-9, "{branch:?} {q}");
                }
            }
        }
        assert!(
            ix.scratch.lock().unwrap().iter().all(|x| *x == 0.0),
            "accumulator left zeroed"
        );
    }

    #[test]
    fn terms_are_interned_once_per_index() {
        let mut ix = Index::new("r");
        ix.apply_push(
            "main",
            vec![
                up("a.rs", "fn shared_word() {}\n"),
                up("b.rs", "fn shared_word2() { shared }\n"),
            ],
            None,
        );
        let mut distinct = HashSet::new();
        for (_, path, symbol, text) in ix.docs() {
            let mut t = tokenize(&text);
            t.extend(tokenize(symbol.as_deref().unwrap_or("")));
            t.extend(tokenize(&path));
            distinct.extend(t);
        }
        assert_eq!(ix.term_count(), distinct.len());
    }

    #[test]
    fn dropped_chunks_leave_search_and_postings_compact() {
        let mut ix = Index::new("r");
        let files: Vec<Change> = (0..3000)
            .map(|i| up(&format!("f{i}.rs"), &format!("fn word{i}() {{ common }}\n")))
            .collect();
        ix.apply_push("main", files, None);
        let before = ix.posting_count();
        let dels: Vec<Change> = (0..2000)
            .map(|i| Change::Delete {
                path: format!("f{i}.rs"),
            })
            .collect();
        ix.apply_push("main", dels, None);
        assert!(
            ix.search("word5", None, Mode::Lexical, 5, None, None)
                .is_empty()
        );
        assert_eq!(
            ix.search("word2999", None, Mode::Lexical, 5, None, None)
                .len(),
            1
        );
        assert!(ix.posting_count() < before / 2, "postings compacted");
        assert_eq!(
            ix.search("common", None, Mode::Lexical, 50, None, None)
                .len(),
            50
        );
    }

    struct Bag;
    impl Embedder for Bag {
        fn embed(&self, t: &[String]) -> Vec<Vec<f32>> {
            t.iter()
                .map(|s| {
                    let mut v = vec![0.0; 4];
                    let l = s.to_lowercase();
                    for (i, w) in ["auth", "login", "cache", "disk"].iter().enumerate() {
                        if l.contains(w) {
                            v[i] = 1.0;
                        }
                    }
                    v
                })
                .collect()
        }
    }

    #[test]
    fn hybrid_uses_dense() {
        let mut ix = Index::new("r");
        ix.apply_push(
            "main",
            vec![
                up("a.rs", "fn check_auth() { /* login */ }\n"),
                up("b.rs", "fn evict() { /* disk cache */ }\n"),
            ],
            Some(&Bag),
        );
        let h = ix.search("cache disk", None, Mode::Hybrid, 2, Some(&Bag), None);
        assert_eq!(h[0].path, "b.rs");
        assert!(
            h[0].text.contains("evict"),
            "full text carried for reranking"
        );
    }

    #[test]
    fn search_shared_matches_search_and_reports_agreement() {
        let mut ix = Index::new("r");
        ix.apply_push(
            "main",
            vec![
                up("a.rs", "fn check_auth() { /* login */ }\n"),
                up("b.rs", "fn evict() { /* disk cache */ }\n"),
            ],
            Some(&Bag),
        );
        let qv = Bag.embed(&[query_text("cache disk")]).pop().unwrap();
        let want = ix.search("cache disk", None, Mode::Hybrid, 2, Some(&Bag), None);
        let ix = Mutex::new(ix);
        let r = search_shared(&ix, "cache disk", None, Mode::Hybrid, 2, Some(&qv)).unwrap();
        let paths = |h: &[Hit]| h.iter().map(|h| h.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&r.hits), paths(&want));
        assert_eq!(r.hits[0].path, "b.rs");
        assert!(r.top_agree, "lexical and dense both rank b.rs first");
        assert!(r.hits[0].snippet.contains("evict"));
        let r = search_shared(&ix, "login", None, Mode::Lexical, 2, Some(&qv)).unwrap();
        assert!(!r.top_agree, "no dense list in lexical mode");
        assert_eq!(r.hits[0].path, "a.rs");
    }

    /// With one repo the global search's lexical ranking is the scoped one (corpus IDF = the
    /// repo's own IDF).
    #[test]
    fn global_search_over_one_repo_matches_scoped_lexical() {
        let mut ix = Index::new("r");
        let files: Vec<Change> = (0..40)
            .map(|i| {
                up(
                    &format!("f{i:02}.rs"),
                    &format!(
                        "fn f{i}() {{ cache {} {} }}\n",
                        "disk ".repeat(i % 4),
                        if i % 7 == 0 { "evict" } else { "" }
                    ),
                )
            })
            .collect();
        ix.apply_push("main", files, None);
        let want = ix.search("cache disk evict", None, Mode::Lexical, 10, None, None);
        let repos = vec![("r".to_string(), Arc::new(Mutex::new(ix)))];
        let g = search_global(
            &repos,
            "cache disk evict",
            None,
            Mode::Lexical,
            10,
            None,
            &[],
        );
        let key = |h: &[Hit]| {
            h.iter()
                .map(|h| (h.path.clone(), h.start_line))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&g.hits), key(&want));
        assert!(g.busy.is_empty());
        assert!(g.hits[0].snippet.contains("evict"));
    }

    /// Across repos the lexical scores share one IDF, so the repo where a term is rare in the
    /// corpus but common locally no longer wins by its local IDF, and a strong match in one repo
    /// outranks a weak one in another instead of tying with it at rank 1.
    #[test]
    fn global_search_ranks_across_repos_by_evidence_and_distance() {
        let shared = |name: &str, files: Vec<(&str, &str)>| {
            let mut ix = Index::new(name);
            ix.apply_push(
                "main",
                files.into_iter().map(|(p, t)| up(p, t)).collect(),
                Some(&Bag),
            );
            (name.to_string(), Arc::new(Mutex::new(ix)))
        };
        let repos = vec![
            shared(
                "alpha",
                vec![(
                    "a.rs",
                    "fn misc() { /* cache mentioned once among many other words here */ }\n",
                )],
            ),
            shared(
                "zeta",
                vec![
                    ("z.rs", "fn cache() { /* cache cache */ }\n"),
                    ("y.rs", "fn check_auth() { /* login */ }\n"),
                ],
            ),
        ];
        let g = search_global(&repos, "cache", None, Mode::Lexical, 5, None, &[]);
        let order: Vec<&str> = g.hits.iter().map(|h| h.repo.as_str()).collect();
        assert_eq!(order, ["zeta", "alpha"], "{:?}", g.hits);
        // Semantic: the in-memory vectors merge by distance across repos.
        let qv = Bag.embed(&[query_text("login auth")]).pop().unwrap();
        let g = search_global(
            &repos,
            "login auth",
            None,
            Mode::Semantic,
            1,
            Some(&qv),
            &[],
        );
        assert_eq!(
            (g.hits[0].repo.as_str(), g.hits[0].path.as_str()),
            ("zeta", "y.rs")
        );
        // Hybrid: both global lists put zeta's y.rs first.
        let g = search_global(&repos, "login auth", None, Mode::Hybrid, 3, Some(&qv), &[]);
        assert!(g.top_agree);
        assert_eq!(g.hits[0].path, "y.rs");
    }

    #[test]
    fn corpus_idf_sums_repos() {
        let mut c = Corpus {
            n: 10,
            df: HashMap::from([("a".to_string(), 2)]),
        };
        c.add(Corpus {
            n: 30,
            df: HashMap::from([("a".to_string(), 1), ("b".to_string(), 5)]),
        });
        assert_eq!(c.n, 40);
        assert_eq!(c.df["a"], 3);
        assert!(c.idf("a") > c.idf("b"));
        assert!(c.idf("missing") > c.idf("a"));
    }

    #[test]
    fn embedding_texts_carry_prompts_and_headers() {
        assert_eq!(query_text(" x "), "task: code retrieval | query: x");
        assert_eq!(
            doc_text("src/a.rs", Some("alpha"), "fn alpha() {}"),
            "title: src/a.rs alpha | text: fn alpha() {}"
        );
        assert_eq!(
            doc_text("README.md", None, "hi"),
            "title: README.md | text: hi"
        );
        let ix = Index::new("r");
        let p = ix.prepare("main", "a.rs", "fn alpha() {}\n").unwrap();
        assert!(p.texts()[0].starts_with("title: a.rs alpha | text: "));
    }

    /// Compaction renumbers the surviving chunks: BM25 still matches the reference exactly, the
    /// dead slots are gone and the epoch moved (so a search that dropped the lock redoes its
    /// lexical stage).
    #[test]
    fn compaction_renumbers_and_keeps_scores_exact() {
        let mut ix = Index::new("r");
        let files: Vec<Change> = (0..3000)
            .map(|i| {
                up(
                    &format!("f{i}.rs"),
                    &format!("fn word{i}() {{ common {} }}\n", "pad ".repeat(i % 5)),
                )
            })
            .collect();
        ix.apply_push("main", files, None);
        let (epoch, slots) = (ix.epoch, ix.metas.len());
        let st = ix.stage_lexical("common", None, Mode::Lexical, None);
        let dels: Vec<Change> = (0..2400)
            .map(|i| Change::Delete {
                path: format!("f{i}.rs"),
            })
            .collect();
        ix.apply_push("main", dels, None);
        assert!(
            ix.epoch > epoch && st.epoch != ix.epoch,
            "compaction bumps the epoch"
        );
        assert_eq!(ix.metas.len(), 600, "dead slots dropped (was {slots})");
        assert_eq!(ix.chunk_count(), 600);
        let cs = ix.cand_set(None);
        let docs: Vec<_> = ix.docs().into_iter().map(|d| (d.1, d.2, d.3)).collect();
        for q in ["common", "word2999 pad", "pad common word2500"] {
            let want = reference_bm25(q, &docs);
            let got: Vec<(String, f64)> = ix
                .bm25_scored(q, &cs, 1000)
                .into_iter()
                .map(|(i, s)| (ix.path_of(i), s))
                .collect();
            assert_eq!(got.len(), want.len(), "{q}");
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g.0, w.0, "{q}");
                assert!((g.1 - w.1).abs() < 1e-9, "{q}");
            }
        }
        // A re-push after compaction reuses nothing stale: new ids continue above the old ones.
        ix.apply_push(
            "main",
            vec![up("new.rs", "fn word2999() { fresh }\n")],
            None,
        );
        assert_eq!(
            ix.search("word2999", None, Mode::Lexical, 5, None, None)
                .len(),
            2
        );
    }

    /// The memory estimate tracks what the index holds: it grows with chunks and falls back
    /// once they are deleted and compacted; postings cost a few bytes each, not 8 + a Vec.
    #[test]
    fn heap_estimate_grows_and_shrinks() {
        let mut ix = Index::new("r");
        let empty = ix.heap_bytes();
        let files: Vec<Change> = (0..4000)
            .map(|i| {
                up(
                    &format!("src/m{}/f{i}.rs", i % 40),
                    &format!("fn item_{i}(a: u32) -> u32 {{ let common = a + {i}; common * 2 }}\n"),
                )
            })
            .collect();
        ix.apply_push("main", files, None);
        ix.postings.rebuild(ix.terms.len(), Some);
        let full = ix.heap_bytes();
        assert!(full > empty + ix.resident_text_bytes());
        // The old layout: an 8-byte pair per posting plus a Vec (24) in a map entry (~29) per term.
        let old = ix.posting_count() * 8 + ix.term_count() * 53;
        assert!(
            ix.postings.heap_bytes() * 2 < old,
            "{} bytes for {} postings of {} terms",
            ix.postings.heap_bytes(),
            ix.posting_count(),
            ix.term_count()
        );
        let dels: Vec<Change> = (0..4000)
            .map(|i| Change::Delete {
                path: format!("src/m{}/f{i}.rs", i % 40),
            })
            .collect();
        ix.apply_push("main", dels, None);
        assert_eq!(ix.chunk_count(), 0);
        assert!(ix.heap_bytes() < full / 2, "{} vs {full}", ix.heap_bytes());
    }

    /// Hashes that are not hex SHA-256 are refused instead of colliding; equal content is
    /// stored once even when a file repeats a chunk.
    #[test]
    fn hashes_are_raw_bytes_and_chunks_dedup() {
        assert!(hash_of("zz").is_none());
        let h = sha_hex(b"x");
        assert_eq!(hex::encode(hash_of(&h).unwrap()), h);
        let mut ix = Index::new("r");
        let p = ix.prepare("main", "a.rs", "fn a() {}\n").unwrap();
        let mut dup = p.fresh.clone();
        dup.extend(p.fresh.clone());
        let p2 = ix.prepare_chunks("main", "a.rs", p.sha.clone(), dup, &HashSet::new());
        assert_eq!(
            p2.fresh.len(),
            p.fresh.len(),
            "repeated chunk is fresh once"
        );
        ix.commit(p2, None);
        assert!(ix.unchanged("main", "a.rs", &sha_hex(b"fn a() {}\n")));
        let again = ix.prepare_chunks("main", "b.rs", "x".into(), p.fresh.clone(), &HashSet::new());
        assert!(again.fresh.is_empty(), "already indexed");
        let skip: HashSet<String> = p.fresh.iter().map(|c| c.content_hash.clone()).collect();
        let fresh = ix.prepare("main", "c.rs", "fn c() {}\n").unwrap();
        let skipped = ix.prepare_chunks(
            "main",
            "c.rs",
            fresh.sha.clone(),
            fresh.fresh.clone(),
            &fresh.fresh.iter().map(|c| c.content_hash.clone()).collect(),
        );
        assert!(
            skipped.fresh.is_empty() && !skip.is_empty(),
            "in-flight chunks are not fresh"
        );
    }

    /// Prints the heap estimate of an index over this workspace's sources next to an estimate
    /// of the pre-slim layout (owned Strings per chunk, hex hashes held four times, a
    /// Vec<(u32, u32)> per term): cargo test -p muninn-core memory_report -- --ignored --nocapture
    #[test]
    #[ignore]
    fn memory_report_on_workspace_sources() {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if !p.ends_with("target") && !p.ends_with(".git") {
                        walk(&p, out);
                    }
                } else if let Ok(t) = std::fs::read_to_string(&p) {
                    out.push((p.display().to_string(), t));
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        walk(&root, &mut files);
        let mut ix = Index::new("r");
        let changes = files.iter().map(|(p, t)| up(p, t)).collect();
        ix.apply_push("main", changes, None);
        ix.postings.rebuild(ix.terms.len(), Some);
        // Store-backed indexes hold no text or vectors.
        let new = ix.heap_bytes() - ix.text_bytes - ix.texts.capacity() * 21;
        let s = |n: usize| n.div_ceil(16) * 16 + 16; // a heap block with malloc overhead
        let chunks = ix.chunk_count();
        let mut old = 0usize;
        for m in &ix.metas {
            let path = ix.paths.name(m.path).len();
            let kind = ix.kinds.name(m.kind).len();
            let sym = m.symbol.as_deref().map_or(0, |x| s(x.len()));
            // chunks map: key String + Stored{Chunk{path, symbol, kind, lines, text(empty), hash}, vec, id, len}
            old += 24 + s(64) + (24 * 5 + 16 + 24 + 8) + s(path) + sym + s(kind) + s(64) + 1;
            // ids: Option<Box<str>> + its heap copy; lens
            old += 16 + s(64) + 4;
        }
        for f in ix.files.values() {
            // key (branch, path) Strings, sha String, Vec<String> of hex hashes
            old +=
                48 + s(4) + s(40) + 24 + s(64) + 24 + s(f.ids.len() * 24) + f.ids.len() * s(64) + 1;
        }
        // postings: map entry + Vec header + 8 bytes per posting (+ growth slack ~1.3x)
        old += ix.term_count() * (4 + 24 + 1 + 16) + ix.posting_count() * 8 * 13 / 10;
        old += ix.term_count() * (16 + 4 + 1) + ix.term_bytes + ix.term_count() * 16;
        eprintln!(
            "{} files, {chunks} chunks, {} terms, {} postings: slim {:.1} MB ({} B/chunk), old layout ~{:.1} MB ({} B/chunk), {:.1}x",
            files.len(),
            ix.term_count(),
            ix.posting_count(),
            new as f64 / 1e6,
            new / chunks.max(1),
            old as f64 / 1e6,
            old / chunks.max(1),
            old as f64 / new as f64
        );
    }
}
