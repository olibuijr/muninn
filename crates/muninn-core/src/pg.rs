use crate::chunk::Chunk;
use crate::flight::Flight;
use postgres::{Client, NoTls};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// Embedding width: EmbeddingGemma 2 (768-d; was 1024 for Qwen3-Embedding-0.6B).
pub const DIM: usize = 768;

/// Recent per-repo dense results: (repo, hash of the query vector bits, n) -> chunk hashes.
type DenseKey = (String, u64, usize);
const DENSE_CACHE: usize = 32;
/// Rows of the one global HNSW query shared by every repo of a search. 92% of the chunks are
/// one repo's, so its `2n` nearest are almost always among the global `GLOBAL_LIMIT`; a repo
/// with fewer rows in that list gets its own repo-filtered query instead.
const GLOBAL_LIMIT: i64 = 300;
/// (repo, hash, cosine distance) rows of one global query, nearest first.
type GlobalRows = Arc<Vec<(String, String, f32)>>;
/// Global nearest lists kept for recent query vectors.
const GLOBAL_CACHE: usize = 16;

/// Session settings of every search read connection, sent once right after it connects:
/// `iterative_scan` lets a repo-filtered HNSW scan keep walking the graph until it found enough
/// rows of that repo instead of returning the few among the global top `ef_search`.
const READ_SESSION: &str = "set hnsw.ef_search = 100; set hnsw.iterative_scan = relaxed_order";
/// Dedicated read connections for searches (dense + texts), so parallel per-repo searches do
/// not queue behind each other or behind an ingest transaction on the write connection.
const READ_POOL: usize = 8;

/// A lazily connected pool of read clients; each slot reconnects (and re-applies
/// `READ_SESSION`) when its client was closed.
struct ReadPool {
    url: String,
    slots: Vec<Mutex<Option<Client>>>,
    next: std::sync::atomic::AtomicUsize,
}

impl ReadPool {
    fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            slots: (0..READ_POOL).map(|_| Mutex::new(None)).collect(),
            next: Default::default(),
        }
    }

    /// A connected read client, or None when Postgres cannot be reached.
    fn get(&self) -> Option<MutexGuard<'_, Option<Client>>> {
        let free = self.slots.iter().find_map(|s| s.try_lock().ok());
        let mut g = match free {
            Some(g) => g,
            None => {
                let i = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.slots[i % self.slots.len()]
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
            }
        };
        if g.as_ref().is_none_or(|c| c.is_closed()) {
            *g = match Client::connect(&self.url, NoTls) {
                Ok(mut c) => {
                    if let Err(e) = c.batch_execute(READ_SESSION) {
                        eprintln!("muninn-core: read session setup failed: {e}");
                    }
                    Some(c)
                }
                Err(e) => {
                    eprintln!("muninn-core: postgres read connect failed: {e}");
                    None
                }
            };
        }
        g.is_some().then_some(g)
    }
}

fn vec_key(v: &[f32]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for x in v {
        x.to_bits().hash(&mut h);
    }
    h.finish()
}

/// A Postgres client that reconnects after the server went away (restart, dump/restore drill).
/// The first call after a restart still fails, because that is how the client learns the socket
/// is closed; every call after that gets a fresh connection instead of "connection closed" forever.
pub struct Conn {
    url: String,
    client: Mutex<Client>,
}

impl Conn {
    pub fn connect(url: &str) -> Result<Self, postgres::Error> {
        Ok(Self::new(url, Client::connect(url, NoTls)?))
    }

    pub(crate) fn new(url: &str, client: Client) -> Self {
        Self {
            url: url.to_string(),
            client: Mutex::new(client),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Client> {
        let mut c = self.client.lock().unwrap_or_else(|p| p.into_inner());
        if c.is_closed() {
            match Client::connect(&self.url, NoTls) {
                Ok(fresh) => *c = fresh,
                Err(e) => eprintln!("muninn-core: postgres reconnect failed: {e}"),
            }
        }
        c
    }
}

pub struct PgStore {
    pub(crate) db: Conn,
    url: String,
    read: ReadPool,
    dense_cache: Mutex<std::collections::VecDeque<(DenseKey, Vec<String>)>>,
    /// Global nearest lists by query vector: the per-repo searches of one request share one
    /// HNSW traversal, while requests with different vectors run theirs in parallel.
    global: Flight<u64, GlobalRows>,
    /// Branch names preferred when a chunk's lines differ between branches (the repos' default
    /// branches, then main and master); see `set_preferred_branches`.
    prefer: Mutex<Vec<String>>,
}

/// A connection for read-only queries: a read pool slot, or the write connection when no read
/// connection can be opened.
pub(crate) enum ReadGuard<'a> {
    Pool(MutexGuard<'a, Option<Client>>),
    Write(MutexGuard<'a, Client>),
}

impl std::ops::Deref for ReadGuard<'_> {
    type Target = Client;
    fn deref(&self) -> &Client {
        match self {
            ReadGuard::Pool(g) => g.as_ref().expect("read pool slot is connected"),
            ReadGuard::Write(g) => g,
        }
    }
}

impl std::ops::DerefMut for ReadGuard<'_> {
    fn deref_mut(&mut self) -> &mut Client {
        match self {
            ReadGuard::Pool(g) => g.as_mut().expect("read pool slot is connected"),
            ReadGuard::Write(g) => g,
        }
    }
}

pub struct GChunk {
    pub repo: String,
    pub hash: String,
    pub path: String,
    pub symbol: Option<String>,
    pub kind: String,
    pub start: i32,
    pub end: i32,
}

pub struct GSim {
    pub a: (String, String, String),
    pub b: (String, String, String),
    pub sim: f32,
}

pub type LoadedFiles = HashMap<(String, String), (String, Vec<String>)>;

/// Rows per cursor page when loading a repo.
const LOAD_PAGE: i32 = 2000;

/// One row of a repo load (`PgStore::load_stream`): every chunk comes before every file.
pub enum LoadRow {
    Chunk(Chunk),
    File {
        branch: String,
        path: String,
        sha: String,
        hashes: Vec<String>,
        /// (start, end) line per hash; None for a row written before spans were stored.
        spans: Option<Vec<(u32, u32)>>,
    },
}

/// One `ix_files` row for `PgStore::put_batch`.
pub struct FileRow<'a> {
    pub branch: &'a str,
    pub path: &'a str,
    pub sha: &'a str,
    pub hashes: &'a [String],
    /// (start, end) line of each hash in this file. Chunks are content-addressed by path, symbol
    /// and text, not position, so one chunk row serves every version and branch of a file that
    /// has it; its own start_line is that of the first version, and only the file row knows
    /// where it sits now.
    pub spans: Option<&'a [(u32, u32)]>,
}

/// `ix_files.spans` as the text `string_to_array(.., ',')::int4[]` reads: start and end of
/// each chunk in turn. None stores NULL.
pub(crate) fn spans_text(spans: Option<&[(u32, u32)]>) -> Option<String> {
    spans.map(|s| {
        s.iter()
            .map(|(a, b)| format!("{a},{b}"))
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// (start, end) pairs from a stored `ix_files.spans` array; None for NULL or an odd length.
pub(crate) fn spans_of(v: Option<Vec<i32>>) -> Option<Vec<(u32, u32)>> {
    let v = v?;
    (v.len() % 2 == 0).then(|| {
        v.chunks(2)
            .map(|p| (p[0].max(0) as u32, p[1].max(0) as u32))
            .collect()
    })
}

fn vec_lit(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

impl PgStore {
    pub fn connect(url: &str) -> Result<Self, postgres::Error> {
        // The index is derived from git and can be rebuilt, so its commits skip the WAL flush:
        // one fsync per chunk insert made ingest ~0.5 files/s on this disk. Reconnects keep the option.
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = &format!("{url}{sep}options=-c%20synchronous_commit%3Doff");
        let mut c = Client::connect(url, NoTls)?;
        // One statement batch is one transaction; the advisory lock serialises it across
        // processes, since two connects altering the same tables at once can deadlock.
        c.batch_execute(&format!(
            "select pg_advisory_xact_lock(7410001);
             create extension if not exists vector;
             create table if not exists ix_chunks(
               repo text not null, hash text not null, path text not null, symbol text,
               kind text not null, start_line int not null, end_line int not null,
               text text not null, emb vector({DIM}), primary key(repo, hash));
             create table if not exists ix_files(
               repo text not null, branch text not null, path text not null,
               blob_sha text not null, hashes text[] not null, primary key(repo, branch, path));
             create table if not exists ix_tombstones(
               repo text not null, branch text not null, path text not null,
               blob_sha text not null, at timestamptz not null default now(),
               primary key(repo, branch, path));
             create index if not exists ix_chunks_emb on ix_chunks using hnsw (emb vector_cosine_ops);
             alter table ix_chunks add column if not exists emb_v smallint not null default 0;
             create index if not exists ix_chunks_symbol on ix_chunks(repo, lower(symbol)) where symbol is not null;
             create index if not exists ix_chunks_emb_pending on ix_chunks(repo) where emb_v < 1;
             alter table ix_files add column if not exists spans int4[];
             create index if not exists ix_files_path on ix_files(repo, path);
             create table if not exists ix_live_files(
               repo text not null, path text not null, text text,
               at timestamptz not null default now(), primary key(repo, path));"
        ))?;
        c.batch_execute(crate::symbols::SCHEMA)?;
        Ok(Self {
            db: Conn::new(url, c),
            dense_cache: Mutex::new(Default::default()),
            global: Flight::new(GLOBAL_CACHE),
            prefer: Mutex::new(vec!["main".into(), "master".into()]),
            read: ReadPool::new(url),
            url: url.to_string(),
        })
    }

    pub fn put_chunk(&self, repo: &str, c: &Chunk, emb: Option<&[f32]>) {
        self.put_chunks(repo, &[(c, emb)]);
    }

    /// Inserts new chunks (one multi-row statement; see `put_batch`).
    pub fn put_chunks(&self, repo: &str, rows: &[(&Chunk, Option<&[f32]>)]) {
        self.put_batch(repo, rows, &[]);
    }

    /// Writes a batch of new chunks and file rows in one transaction of three statements
    /// (`unnest` arrays instead of one round trip per row), so ingest writes a whole embed batch
    /// at once and without the index lock. Chunks are content-addressed (`on conflict do
    /// nothing`); a file row replaces the previous one and clears the path's tombstone.
    /// Returns false (and logs) when the transaction failed.
    pub fn put_batch(
        &self,
        repo: &str,
        chunks: &[(&Chunk, Option<&[f32]>)],
        files: &[FileRow<'_>],
    ) -> bool {
        if chunks.is_empty() && files.is_empty() {
            return true;
        }
        if !chunks.is_empty() {
            self.bust_dense();
        }
        let mut c_hash = Vec::with_capacity(chunks.len());
        let mut c_path = Vec::with_capacity(chunks.len());
        let mut c_sym: Vec<Option<&str>> = Vec::with_capacity(chunks.len());
        let mut c_kind = Vec::with_capacity(chunks.len());
        let mut c_start = Vec::with_capacity(chunks.len());
        let mut c_end = Vec::with_capacity(chunks.len());
        let mut c_text = Vec::with_capacity(chunks.len());
        let mut c_emb: Vec<Option<String>> = Vec::with_capacity(chunks.len());
        let mut c_v: Vec<i16> = Vec::with_capacity(chunks.len());
        for (c, emb) in chunks {
            let e = emb.filter(|e| e.len() == DIM).map(vec_lit);
            c_v.push(if e.is_some() {
                crate::index::EMB_VERSION
            } else {
                0
            });
            c_emb.push(e);
            c_hash.push(c.content_hash.as_str());
            c_path.push(c.path.as_str());
            c_sym.push(c.symbol.as_deref());
            c_kind.push(c.kind.as_str());
            c_start.push(c.start_line as i32);
            c_end.push(c.end_line as i32);
            c_text.push(c.text.as_str());
        }
        // One row per (branch, path), the last one winning, so the upsert never sees a key twice.
        let mut seen = std::collections::HashSet::new();
        let files: Vec<&FileRow<'_>> = {
            let mut v: Vec<&FileRow<'_>> = files
                .iter()
                .rev()
                .filter(|f| seen.insert((f.branch, f.path)))
                .collect();
            v.reverse();
            v
        };
        let f_branch: Vec<&str> = files.iter().map(|f| f.branch).collect();
        let f_path: Vec<&str> = files.iter().map(|f| f.path).collect();
        let f_sha: Vec<&str> = files.iter().map(|f| f.sha).collect();
        let f_hashes: Vec<String> = files.iter().map(|f| f.hashes.join(",")).collect();
        let f_spans: Vec<Option<String>> = files.iter().map(|f| spans_text(f.spans)).collect();
        let mut db = self.db.lock();
        let res = (|| -> Result<(), postgres::Error> {
            let mut t = db.transaction()?;
            if !c_hash.is_empty() {
                t.execute(
                    "insert into ix_chunks(repo,hash,path,symbol,kind,start_line,end_line,text,emb,emb_v)
                     select $1::text, u.h, u.p, u.s, u.k, u.sl, u.el, u.t, u.e::vector, u.v
                     from unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::int4[],
                                 $7::int4[], $8::text[], $9::text[], $10::int2[])
                          as u(h, p, s, k, sl, el, t, e, v)
                     on conflict do nothing",
                    &[
                        &repo, &c_hash, &c_path, &c_sym, &c_kind, &c_start, &c_end, &c_text,
                        &c_emb, &c_v,
                    ],
                )?;
            }
            if !f_path.is_empty() {
                t.execute(
                    "insert into ix_files(repo,branch,path,blob_sha,hashes,spans)
                     select $1::text, u.b, u.p, u.s, string_to_array(u.h, ','),
                            string_to_array(u.l, ',')::int4[]
                     from unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[])
                          as u(b, p, s, h, l)
                     on conflict(repo,branch,path)
                     do update set blob_sha=excluded.blob_sha, hashes=excluded.hashes,
                                   spans=excluded.spans",
                    &[&repo, &f_branch, &f_path, &f_sha, &f_hashes, &f_spans],
                )?;
                t.execute(
                    "delete from ix_tombstones x using unnest($2::text[], $3::text[]) as u(b, p)
                     where x.repo=$1 and x.branch=u.b and x.path=u.p",
                    &[&repo, &f_branch, &f_path],
                )?;
            }
            t.commit()
        })();
        if let Err(e) = &res {
            eprintln!(
                "{}",
                serde_json::json!({"event": "store_write_failed", "repo": repo,
                    "chunks": c_hash.len(), "files": f_path.len(), "error": e.to_string()})
            );
        }
        res.is_ok()
    }

    /// Up to `limit` (hash, embedding input) of `repo`'s chunks without a current-version
    /// vector whose hash sorts after `after`, ascending (keyset pages, so a pipeline can fetch
    /// the next page before the previous one is written).
    pub fn missing_emb_repo(&self, repo: &str, after: &str, limit: i64) -> Vec<(String, String)> {
        self.db
            .lock()
            .query(
                "select hash,path,symbol,text from ix_chunks
                 where repo=$1 and emb_v < $2 and hash > $3 order by hash limit $4",
                &[&repo, &crate::index::EMB_VERSION, &after, &limit],
            )
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let (path, symbol, text): (String, Option<String>, String) =
                    (r.get(1), r.get(2), r.get(3));
                (
                    r.get(0),
                    crate::index::doc_text(&path, symbol.as_deref(), &text),
                )
            })
            .collect()
    }

    /// Stores many embeddings of `repo` in one statement; vectors of the wrong width are
    /// skipped. Returns the rows written.
    pub fn set_embs(&self, repo: &str, rows: &[(&str, &[f32])]) -> usize {
        let rows: Vec<&(&str, &[f32])> = rows.iter().filter(|r| r.1.len() == DIM).collect();
        if rows.is_empty() {
            return 0;
        }
        self.bust_dense();
        let hashes: Vec<&str> = rows.iter().map(|r| r.0).collect();
        let embs: Vec<String> = rows.iter().map(|r| vec_lit(r.1)).collect();
        match self.db.lock().execute(
            "update ix_chunks c set emb=u.e::vector, emb_v=$4
             from unnest($2::text[], $3::text[]) as u(h, e)
             where c.repo=$1 and c.hash=u.h",
            &[&repo, &hashes, &embs, &crate::index::EMB_VERSION],
        ) {
            Ok(n) => n as usize,
            Err(e) => {
                eprintln!(
                    "{}",
                    serde_json::json!({"event": "store_write_failed", "repo": repo,
                        "embeddings": hashes.len(), "error": e.to_string()})
                );
                0
            }
        }
    }

    /// (repo, hash, embedding input) of chunks that lack a vector or carry one from an older
    /// prompt scheme, across every indexed repo. The text already has the document prompt and
    /// path/symbol header applied (see `index::doc_text`).
    pub fn missing_emb(&self, limit: i64) -> Vec<(String, String, String)> {
        self.db
            .lock()
            .query(
                "select repo,hash,path,symbol,text from ix_chunks
                 where emb_v < $2 limit $1",
                &[&limit, &crate::index::EMB_VERSION],
            )
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let (path, symbol, text): (String, Option<String>, String) =
                    (r.get(2), r.get(3), r.get(4));
                (
                    r.get(0),
                    r.get(1),
                    crate::index::doc_text(&path, symbol.as_deref(), &text),
                )
            })
            .collect()
    }

    /// Number of chunks `missing_emb` still has to fill.
    pub fn missing_emb_count(&self) -> i64 {
        self.db
            .lock()
            .query_one(
                "select count(*) from ix_chunks where emb_v < $1",
                &[&crate::index::EMB_VERSION],
            )
            .map(|r| r.get(0))
            .unwrap_or(0)
    }

    pub fn set_emb(&self, repo: &str, hash: &str, emb: &[f32]) {
        if emb.len() != DIM {
            return;
        }
        self.bust_dense();
        let _ = self.db.lock().execute(
            "update ix_chunks set emb=$3::text::vector, emb_v=$4 where repo=$1 and hash=$2",
            &[&repo, &hash, &vec_lit(emb), &crate::index::EMB_VERSION],
        );
    }

    /// Writes one file row; `spans` are the (start, end) lines of each hash in this file (see
    /// `FileRow::spans`).
    pub fn put_file(
        &self,
        repo: &str,
        branch: &str,
        path: &str,
        sha: &str,
        hashes: &[String],
        spans: &[(u32, u32)],
    ) {
        let spans = spans_text(Some(spans));
        let mut db = self.db.lock();
        let _ = db.execute(
            "insert into ix_files(repo,branch,path,blob_sha,hashes,spans)
             values($1,$2,$3,$4,$5,string_to_array($6::text, ',')::int4[])
             on conflict(repo,branch,path) do update set blob_sha=$4, hashes=$5,
               spans=string_to_array($6::text, ',')::int4[]",
            &[&repo, &branch, &path, &sha, &hashes, &spans],
        );
        let _ = db.execute(
            "delete from ix_tombstones where repo=$1 and branch=$2 and path=$3",
            &[&repo, &branch, &path],
        );
    }

    pub fn del_file(&self, repo: &str, branch: &str, path: &str, sha: &str) {
        let mut db = self.db.lock();
        let _ = db.execute(
            "delete from ix_files where repo=$1 and branch=$2 and path=$3",
            &[&repo, &branch, &path],
        );
        let _ = db.execute(
            "insert into ix_tombstones(repo,branch,path,blob_sha) values($1,$2,$3,$4)
             on conflict(repo,branch,path) do update set blob_sha=$4, at=now()",
            &[&repo, &branch, &path, &sha],
        );
    }

    pub fn del_tombstone(&self, repo: &str, branch: &str, path: &str) {
        let _ = self.db.lock().execute(
            "delete from ix_tombstones where repo=$1 and branch=$2 and path=$3",
            &[&repo, &branch, &path],
        );
    }

    /// Drops cached dense results; called on every chunk or embedding write.
    fn bust_dense(&self) {
        self.dense_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.global.clear();
    }

    /// A read connection for several read-only queries (symbol lookups, explain): they used to
    /// take the write connection and so waited behind ingest transactions and each other.
    pub(crate) fn reader(&self) -> ReadGuard<'_> {
        match self.read.get() {
            Some(g) => ReadGuard::Pool(g),
            None => ReadGuard::Write(self.db.lock()),
        }
    }

    /// Sets the branches whose lines win when a chunk sits at different lines on several
    /// branches (indexd passes each repo's mirror HEAD); main and master are always added.
    pub fn set_preferred_branches(&self, mut v: Vec<String>) {
        for b in ["main", "master"] {
            if !v.iter().any(|x| x == b) {
                v.push(b.into());
            }
        }
        *self.prefer.lock().unwrap_or_else(|p| p.into_inner()) = v;
    }

    pub fn preferred_branches(&self) -> Vec<String> {
        self.prefer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Runs `sql` on a read connection (the write connection with the session settings when
    /// none can be opened). Public for read-only lookups in indexd (`/symbols/chunk`).
    pub fn read_query(
        &self,
        sql: &str,
        params: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> Result<Vec<postgres::Row>, postgres::Error> {
        let rows = match self.read.get() {
            Some(mut c) => c.as_mut().map(|c| c.query(sql, params)),
            None => None,
        };
        match rows {
            Some(r) => r,
            None => {
                let mut db = self.db.lock();
                let _ = db.batch_execute(READ_SESSION);
                db.query(sql, params)
            }
        }
    }

    /// The `GLOBAL_LIMIT` nearest chunks over every repo as (repo, hash, cosine distance),
    /// nearest first: one HNSW traversal whose distances are comparable across repos. The
    /// unscoped search ranks with it directly (`index::search_global`) and routes to the repos
    /// it names. Shares the per-vector cache with `dense`.
    pub fn nearest(&self, q: &[f32]) -> Vec<(String, String, f32)> {
        if q.len() != DIM {
            return vec![];
        }
        self.global_nearest(vec_key(q), &vec_lit(q)).to_vec()
    }

    /// Chunk texts of (repo, hash) pairs from several repos in one round trip.
    pub fn texts_multi(&self, keys: &[(String, String)]) -> HashMap<(String, String), String> {
        if keys.is_empty() {
            return HashMap::new();
        }
        let (repos, hashes): (Vec<&str>, Vec<&str>) =
            keys.iter().map(|(r, h)| (r.as_str(), h.as_str())).unzip();
        self.read_query(
            "select c.repo, c.hash, c.text from ix_chunks c
             join unnest($1::text[], $2::text[]) as k(repo, hash) using (repo, hash)",
            &[&repos, &hashes],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| ((r.get(0), r.get(1)), r.get(2)))
        .collect()
    }

    /// Of `repos`, those with a chunk whose symbol is one of `words` (lower case), most
    /// matches first, at most `limit`: the cheap lexical prefilter an unscoped search uses to
    /// pick repos that are not loaded. One probe of the (repo, lower(symbol)) index per pair.
    pub fn symbol_repos(&self, repos: &[String], words: &[String], limit: i64) -> Vec<String> {
        if repos.is_empty() || words.is_empty() || limit <= 0 {
            return vec![];
        }
        self.read_query(
            "select repo from ix_chunks
             where repo = any($1) and lower(symbol) = any($2) and symbol is not null
             group by repo order by count(*) desc, repo limit $3",
            &[&repos, &words, &limit],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.get(0))
        .collect()
    }

    /// (repo, hash, distance) of the `GLOBAL_LIMIT` nearest chunks over every repo. The per-repo
    /// searches of one request run in parallel and all miss at the same moment; they wait for
    /// one traversal of that vector (5 concurrent copies cost 100-300 ms each instead of ~7 ms).
    /// Only callers with the same vector wait for each other: a lock held across the query used
    /// to serialise every search of every request (8 parallel searches: dense 500 ms each).
    fn global_nearest(&self, key: u64, lit: &str) -> GlobalRows {
        self.global.get_or_run(key, || {
            let rows = self
                .read_query(
                    "select repo, hash, (emb <=> $1::text::vector)::real from ix_chunks
                     where emb is not null order by emb <=> $1::text::vector limit $2",
                    &[&lit, &GLOBAL_LIMIT],
                )
                .unwrap_or_default();
            Arc::new(
                rows.iter()
                    .map(|r| (r.get(0), r.get(1), r.get(2)))
                    .collect(),
            )
        })
    }

    pub fn gc(&self, repo: &str) {
        self.bust_dense();
        let _ = self.db.lock().execute(
            // Hash anti-join: `c.hash = any(f.hashes)` per chunk took 38 s on a 36k-chunk repo, this ~90 ms.
            "with live as (select distinct unnest(hashes) h from ix_files where repo=$1)
             delete from ix_chunks c where c.repo=$1 and not exists (select 1 from live where live.h=c.hash)",
            &[&repo],
        );
        self.ensure_repo_emb_index(repo);
    }

    /// Repos at or below this many chunks get their own partial HNSW index.
    pub const PARTIAL_EMB_MAX_CHUNKS: i64 = 50_000;

    /// A partial HNSW index `ix_chunks_emb_<repo>` for a repo that is a small share of the
    /// table. The global HNSW scan filtered by repo must walk the graph until it has found
    /// enough rows of that repo (61 ms for a 6% repo), and an exact scan over the repo's
    /// rows costs ~25 ms per 1k chunks; a partial index answers in 2-5 ms. The planner uses it
    /// because `dense` is planned with its parameter values. Idempotent and cheap when the
    /// index exists (catalog lookup); a few seconds to build the first time.
    pub fn ensure_repo_emb_index(&self, repo: &str) {
        if repo.is_empty()
            || !repo
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return;
        }
        let name = format!("ix_chunks_emb_{}", repo.replace('-', "_"));
        let mut db = self.db.lock();
        // Most calls (every push's gc, every load) find the index already there: one catalog
        // lookup instead of counting the repo's rows.
        if db
            .query_one("select to_regclass($1) is not null", &[&name])
            .is_ok_and(|r| r.get::<_, bool>(0))
        {
            return;
        }
        let n: i64 = db
            .query_one(
                "select count(*) from ix_chunks where repo=$1 and emb is not null",
                &[&repo],
            )
            .map(|r| r.get(0))
            .unwrap_or(0);
        if n == 0 || n > Self::PARTIAL_EMB_MAX_CHUNKS {
            return;
        }
        let lit = repo.replace('\'', "''");
        if let Err(e) = db.batch_execute(&format!(
            "create index if not exists {name} on ix_chunks using hnsw (emb vector_cosine_ops) where repo = '{lit}'"
        )) {
            eprintln!(
                "{}",
                serde_json::json!({"event": "partial_emb_index_failed", "repo": repo, "error": e.to_string()})
            );
        }
    }

    pub fn has_chunk(&self, repo: &str, hash: &str) -> bool {
        self.db
            .lock()
            .query_opt(
                "select 1 from ix_chunks where repo=$1 and hash=$2",
                &[&repo, &hash],
            )
            .ok()
            .flatten()
            .is_some()
    }

    /// Every chunk (without its vector) and file row of `repo`, collected in memory. Prefer
    /// `load_stream`, which never holds the whole repo at once.
    pub fn load(&self, repo: &str) -> (LoadedFiles, Vec<Chunk>) {
        let (mut files, mut chunks) = (LoadedFiles::new(), Vec::new());
        self.load_stream(repo, &mut |row| match row {
            LoadRow::Chunk(c) => chunks.push(c),
            LoadRow::File {
                branch,
                path,
                sha,
                hashes,
                ..
            } => {
                files.insert((branch, path), (sha, hashes));
            }
        });
        (files, chunks)
    }

    /// Streams `repo`'s chunks, then its file rows, to `f` in pages of `LOAD_PAGE` rows
    /// through a cursor (portal) on a read connection, so loading a large repo neither holds
    /// all its text in memory nor ties up the write connection ingest uses. Returns false
    /// (and logs) when the load failed; rows delivered before the failure stay delivered.
    pub fn load_stream(&self, repo: &str, f: &mut dyn FnMut(LoadRow)) -> bool {
        self.ensure_repo_emb_index(repo);
        let run = |c: &mut Client, f: &mut dyn FnMut(LoadRow)| -> Result<(), postgres::Error> {
            let mut t = c.transaction()?;
            let p = t.bind(
                "select hash,path,symbol,kind,start_line,end_line,text from ix_chunks where repo=$1",
                &[&repo],
            )?;
            loop {
                let rows = t.query_portal(&p, LOAD_PAGE)?;
                if rows.is_empty() {
                    break;
                }
                for r in rows {
                    f(LoadRow::Chunk(Chunk {
                        content_hash: r.get(0),
                        path: r.get(1),
                        symbol: r.get(2),
                        kind: r.get(3),
                        start_line: r.get::<_, i32>(4) as usize,
                        end_line: r.get::<_, i32>(5) as usize,
                        text: r.get(6),
                    }));
                }
            }
            let p = t.bind(
                "select branch,path,blob_sha,hashes,spans from ix_files where repo=$1",
                &[&repo],
            )?;
            loop {
                let rows = t.query_portal(&p, LOAD_PAGE)?;
                if rows.is_empty() {
                    break;
                }
                for r in rows {
                    f(LoadRow::File {
                        branch: r.get(0),
                        path: r.get(1),
                        sha: r.get(2),
                        hashes: r.get(3),
                        spans: spans_of(r.get(4)),
                    });
                }
            }
            t.commit()
        };
        let res = match self.read.get() {
            Some(mut g) if g.is_some() => run(g.as_mut().expect("connected"), f),
            _ => run(&mut self.db.lock(), f),
        };
        if let Err(e) = &res {
            eprintln!(
                "{}",
                serde_json::json!({"event": "load_failed", "repo": repo, "error": e.to_string()})
            );
        }
        res.is_ok()
    }

    /// Chunk texts by content hash, for the few hits a search returns.
    pub fn texts(&self, repo: &str, hashes: &[&str]) -> HashMap<String, String> {
        if hashes.is_empty() {
            return HashMap::new();
        }
        self.read_query(
            "select hash, text from ix_chunks where repo=$1 and hash = any($2)",
            &[&repo, &hashes],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
    }

    pub fn repos(&self) -> Vec<String> {
        self.db
            .lock()
            .query("select distinct repo from ix_files", &[])
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// Per repo: branches with file counts, chunk count, embedded chunk count, symbol def count.
    /// Runs on a read connection: the counts scan every chunk (~0.25 s), and on the write
    /// connection they queued behind ingest transactions and each other.
    pub fn repo_stats(&self) -> Vec<serde_json::Value> {
        let mut out: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
        let files = self
            .read_query("select repo,branch,count(*) from ix_files group by repo,branch order by repo,branch", &[])
            .unwrap_or_default();
        for r in files {
            let (repo, branch, n): (String, String, i64) = (r.get(0), r.get(1), r.get(2));
            let e = out.entry(repo.clone()).or_insert_with(|| serde_json::json!({"name": repo, "branches": [], "chunks": 0, "embedded": 0, "symbols": 0}));
            e["branches"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"name": branch, "files": n}));
        }
        let chunks = self
            .read_query(
                "select repo,count(*),count(emb) from ix_chunks group by repo",
                &[],
            )
            .unwrap_or_default();
        for r in chunks {
            if let Some(e) = out.get_mut(&r.get::<_, String>(0)) {
                e["chunks"] = r.get::<_, i64>(1).into();
                e["embedded"] = r.get::<_, i64>(2).into();
            }
        }
        let syms = self
            .read_query("select repo,count(*) from ix_sym_defs group by repo", &[])
            .unwrap_or_default();
        for r in syms {
            if let Some(e) = out.get_mut(&r.get::<_, String>(0)) {
                e["symbols"] = r.get::<_, i64>(1).into();
            }
        }
        out.into_values().collect()
    }

    /// Up to `2n` nearest chunk hashes (cosine) of `repo`, nearest first.
    ///
    /// `branch` is accepted but ignored: the caller filters the rows by branch and working-tree
    /// state in memory (`CandSet::allowed`), so the query over-fetches 2x instead of joining
    /// `ix_files` (that `exists` join cost ~50 ms per small repo). One repo-filtered HNSW scan
    /// with `iterative_scan` (see `READ_SESSION`) takes ~5-10 ms; Postgres picks the primary key
    /// plus an exact sort for small repos. Results are cached per (repo, query vector, n) until
    /// the next chunk or embedding write.
    pub fn dense(&self, repo: &str, _branch: Option<&str>, q: &[f32], n: usize) -> Vec<String> {
        if q.len() != DIM || n == 0 {
            return vec![];
        }
        let key: DenseKey = (repo.to_string(), vec_key(q), n);
        if let Some((_, v)) = self
            .dense_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(k, _)| *k == key)
        {
            return v.clone();
        }
        let lit = vec_lit(q);
        let limit = (n * 2) as i64;
        // One global traversal serves the big repos; a repo with fewer than n rows in it
        // (small repos, or an off-topic vector) gets its own repo-filtered scan.
        let mine: Vec<String> = self
            .global_nearest(key.1, &lit)
            .iter()
            .filter(|(r, _, _)| r == repo)
            .map(|(_, h, _)| h.clone())
            .take(limit as usize)
            .collect();
        let out: Vec<String> = if mine.len() >= n {
            mine
        } else {
            // relaxed_order may return rows slightly out of distance order; the outer sort fixes that.
            let sql = "with r as materialized (
                         select hash, emb <=> $2::text::vector d from ix_chunks
                         where repo=$1 and emb is not null order by d limit $3)
                       select hash from r order by d";
            match self.read_query(sql, &[&repo, &lit, &limit]) {
                Ok(rows) => rows.iter().map(|r| r.get(0)).collect(),
                Err(e) => {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event": "dense_error", "repo": repo, "error": e.to_string()})
                    );
                    return vec![];
                }
            }
        };
        let mut c = self.dense_cache.lock().unwrap_or_else(|p| p.into_inner());
        if c.len() >= DENSE_CACHE {
            c.pop_front();
        }
        c.push_back((key, out.clone()));
        out
    }

    /// Cheap fingerprint of index content; changes on any push/embedding.
    pub fn graph_version(&self) -> String {
        let Ok(mut db) = Client::connect(&self.url, NoTls) else {
            return String::new();
        };
        let f = db
            .query_one("select count(*)::text||':'||coalesce(sum(hashtext(blob_sha||path)),0)::text from ix_files", &[])
            .map(|r| r.get::<_, String>(0))
            .unwrap_or_default();
        let c = db
            .query_one(
                "select count(*)::text||':'||count(emb)::text from ix_chunks",
                &[],
            )
            .map(|r| r.get::<_, String>(0))
            .unwrap_or_default();
        format!("{f}:{c}")
    }

    /// Distinct (repo, path, chunk_count) files.
    pub fn graph_files(&self, repo: Option<&str>) -> Vec<(String, String, i32)> {
        let mut c = Client::connect(&self.url, NoTls).expect("pg");
        c.query(
            "select repo,path,max(array_length(hashes,1)) from ix_files
             where ($1::text is null or repo=$1) group by repo,path",
            &[&repo],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get::<_, Option<i32>>(2).unwrap_or(1)))
        .collect()
    }

    /// The largest chunks of `repo` (at most `cap`), with the lines of their file version on
    /// the preferred branch. `name_like` (a lower-case LIKE pattern) keeps chunks whose path or
    /// symbol matches.
    pub fn graph_chunks(&self, repo: &str, cap: i64, name_like: Option<&str>) -> Vec<GChunk> {
        let mut c = Client::connect(&self.url, NoTls).expect("pg");
        let prefer = self.preferred_branches();
        c.query(
            &format!(
                "select c.repo, c.hash, c.path, c.symbol, c.kind,
                        coalesce(p.sl, c.start_line), coalesce(p.el, c.end_line)
                 from ix_chunks c left join lateral ({}) p on true
                 where c.repo=$1
                   and ($4::text is null or lower(c.path) like $4 or lower(c.symbol) like $4)
                 order by (c.end_line-c.start_line) desc limit $2",
                crate::symbols::CHUNK_SPAN_SQL.replace("$PREFER", "$3")
            ),
            &[&repo, &cap, &prefer, &name_like],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| GChunk {
            repo: r.get(0),
            hash: r.get(1),
            path: r.get(2),
            symbol: r.get(3),
            kind: r.get(4),
            start: r.get(5),
            end: r.get(6),
        })
        .collect()
    }

    /// Top-k cosine neighbours per embedded chunk via the HNSW index (one row per ordered pair).
    /// `path_like` (a lower-case LIKE pattern) narrows the source chunks.
    pub fn graph_similar(
        &self,
        repo: Option<&str>,
        k: i64,
        min_sim: f64,
        cap: i64,
        path_like: Option<&str>,
    ) -> Vec<GSim> {
        let mut c = Client::connect(&self.url, NoTls).expect("pg");
        let _ = c.batch_execute(
            "set hnsw.ef_search = 40; set hnsw.iterative_scan = relaxed_order; set statement_timeout = '50s'",
        );
        c.query(
            "select a.repo,a.hash,a.path,b.repo,b.hash,b.path,(1-(a.emb<=>b.emb))::float4
             from (select repo,hash,path,emb from ix_chunks where emb is not null
                   and ($1::text is null or repo=$1)
                   and ($5::text is null or lower(path) like $5 or lower(symbol) like $5)
                   limit $4) a
             cross join lateral (select repo,hash,path,emb from ix_chunks x
                   where x.emb is not null and ($1::text is null or x.repo=$1)
                     and not (x.repo=a.repo and x.hash=a.hash)
                   order by x.emb <=> a.emb limit $2) b
             where 1-(a.emb<=>b.emb) >= $3",
            &[&repo, &k, &min_sim, &cap, &path_like],
        )
        .map_err(|e| eprintln!("{{\"event\":\"graph_similar_error\",\"error\":\"{e}\"}}"))
        .unwrap_or_default()
        .into_iter()
        .map(|r| GSim {
            a: (r.get(0), r.get(1), r.get(2)),
            b: (r.get(3), r.get(4), r.get(5)),
            sim: r.get(6),
        })
        .collect()
    }
}

/// A registered repo (`ix_repos`): what indexd indexes, where its mirror is, and whether it runs
/// SCIP after a push. `mirror` None means `MUNINN_REPOS_DIR/<name>.git`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RepoRow {
    pub name: String,
    pub mirror: Option<String>,
    pub worktree: Option<String>,
    pub enabled: bool,
    pub scip: bool,
}

/// Ingest bookkeeping: the repo registry and the commit each (repo, branch) was last indexed at.
/// Additive and idempotent, so a deployed database migrates on start.
pub const INGEST_SCHEMA: &str = "
create table if not exists ix_repos(
  name text primary key, mirror text, worktree text,
  enabled boolean not null default true, scip boolean not null default true,
  created_at timestamptz not null default now(), updated_at timestamptz not null default now());
create table if not exists ix_heads(
  repo text not null, branch text not null, sha text not null,
  indexed_at timestamptz not null default now(), primary key(repo, branch));";

/// Repo registry and indexed commits (used by muninn-indexd's ingest queue).
impl PgStore {
    /// Creates `ix_repos` and `ix_heads` when missing.
    pub fn ensure_ingest_schema(&self) -> Result<(), postgres::Error> {
        self.db.lock().batch_execute(INGEST_SCHEMA)
    }

    /// Every registered repo, by name.
    pub fn repo_rows(&self) -> Vec<RepoRow> {
        self.db
            .lock()
            .query(
                "select name, mirror, worktree, enabled, scip from ix_repos order by name",
                &[],
            )
            .unwrap_or_default()
            .into_iter()
            .map(|r| RepoRow {
                name: r.get(0),
                mirror: r.get(1),
                worktree: r.get(2),
                enabled: r.get(3),
                scip: r.get(4),
            })
            .collect()
    }

    /// Inserts or replaces a registry row.
    pub fn put_repo_row(&self, r: &RepoRow) -> Result<(), postgres::Error> {
        self.db
            .lock()
            .execute(
                "insert into ix_repos(name, mirror, worktree, enabled, scip) values($1,$2,$3,$4,$5)
                 on conflict(name) do update set mirror=$2, worktree=$3, enabled=$4, scip=$5,
                   updated_at=now()",
                &[&r.name, &r.mirror, &r.worktree, &r.enabled, &r.scip],
            )
            .map(|_| ())
    }

    /// Registers `name` (enabled, default mirror) unless a row exists: a seed never re-enables a
    /// repo that was disabled on purpose.
    pub fn seed_repo_row(&self, name: &str) -> Result<bool, postgres::Error> {
        self.db
            .lock()
            .execute(
                "insert into ix_repos(name) values($1) on conflict(name) do nothing",
                &[&name],
            )
            .map(|n| n > 0)
    }

    /// The commit `branch` of `repo` was last fully indexed at.
    pub fn indexed_sha(&self, repo: &str, branch: &str) -> Option<String> {
        self.db
            .lock()
            .query_opt(
                "select sha from ix_heads where repo=$1 and branch=$2",
                &[&repo, &branch],
            )
            .ok()
            .flatten()
            .map(|r| r.get(0))
    }

    /// Records that `branch` of `repo` is indexed at `sha` (after every file of the push is in).
    pub fn set_indexed_sha(&self, repo: &str, branch: &str, sha: &str) {
        let _ = self.db.lock().execute(
            "insert into ix_heads(repo, branch, sha) values($1,$2,$3)
             on conflict(repo, branch) do update set sha=$3, indexed_at=now()",
            &[&repo, &branch, &sha],
        );
    }

    /// (repo, branch, indexed sha) of every recorded branch.
    pub fn indexed_heads(&self) -> Vec<(String, String, String)> {
        self.db
            .lock()
            .query("select repo, branch, sha from ix_heads", &[])
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect()
    }

    /// (repo, branch) pairs that hold indexed files, the working-tree overlay excluded.
    pub fn indexed_branches(&self) -> Vec<(String, String)> {
        self.db
            .lock()
            .query(
                "select distinct repo, branch from ix_files where branch <> $1",
                &[&crate::index::LIVE],
            )
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    /// Paths indexed on `branch` of `repo` (a full reindex deletes the ones the tree no longer has).
    pub fn branch_paths(&self, repo: &str, branch: &str) -> Vec<String> {
        self.db
            .lock()
            .query(
                "select path from ix_files where repo=$1 and branch=$2",
                &[&repo, &branch],
            )
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// Deletes everything indexed for `repo` (chunks, files, tombstones, indexed commits,
    /// symbols, its partial HNSW index). The registry row stays.
    pub fn purge_repo(&self, repo: &str) -> Result<(), postgres::Error> {
        self.bust_dense();
        let mut db = self.db.lock();
        let mut t = db.transaction()?;
        for table in [
            "ix_chunks",
            "ix_files",
            "ix_tombstones",
            "ix_heads",
            "ix_sym_defs",
            "ix_sym_refs",
            "ix_sym_calls",
            "ix_sym_meta",
            "ix_live_files",
        ] {
            t.execute(&format!("delete from {table} where repo=$1"), &[&repo])?;
        }
        t.commit()?;
        if repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            let name = format!("ix_chunks_emb_{}", repo.replace('-', "_"));
            db.batch_execute(&format!("drop index if exists {name}"))?;
        }
        Ok(())
    }

    /// (repo, branch) pairs with file rows stored before per-file line spans were kept (their
    /// hits fall back to the chunk's first-seen lines until a full walk rewrites them).
    pub fn branches_without_spans(&self) -> Vec<(String, String)> {
        self.read_query(
            "select distinct repo, branch from ix_files where spans is null order by repo, branch",
            &[],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
    }

    /// Records the working-tree text of `repo:path` in the live overlay (None: deleted in the
    /// working tree), so /file can serve live hits after a restart too.
    pub fn put_live_text(&self, repo: &str, path: &str, text: Option<&str>) {
        let _ = self.db.lock().execute(
            "insert into ix_live_files(repo, path, text) values($1, $2, $3)
             on conflict(repo, path) do update set text=excluded.text, at=now()",
            &[&repo, &path, &text],
        );
    }

    /// Drops `repo:path` from the stored live texts (edit reverted or committed).
    pub fn del_live_text(&self, repo: &str, path: &str) {
        let _ = self.db.lock().execute(
            "delete from ix_live_files where repo=$1 and path=$2",
            &[&repo, &path],
        );
    }

    /// Every stored live text of `repo`: (path, Some(text)) edited, (path, None) deleted in the
    /// working tree.
    pub fn live_texts(&self, repo: &str) -> Vec<(String, Option<String>)> {
        self.read_query(
            "select path, text from ix_live_files where repo=$1",
            &[&repo],
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
    }

    /// Streams every chunk of `repo` (text included) to `f` through `load_stream`'s cursor, so a
    /// large repo's texts are never all in memory at once. Returns the chunks delivered.
    pub fn for_each_chunk(&self, repo: &str, mut f: impl FnMut(Chunk)) -> usize {
        let mut n = 0;
        self.load_stream(repo, &mut |row| {
            if let LoadRow::Chunk(c) = row {
                n += 1;
                f(c);
            }
        });
        n
    }
}
