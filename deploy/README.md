# Deploy and operate

`install.sh` puts the binaries in `~/.local/bin`, the helper scripts in `~/.local/share/muninn`
and the units below in `~/.config/systemd/user`. Settings live in `~/.config/muninn/index.env`
(0600; start from `index.env.example`), plus `memoryd.env` and `indexweb.env` when used.
The file is a systemd `EnvironmentFile`: one `KEY=VALUE` per line, comments on their own lines,
and a value with spaces in quotes (`MUNINN_SCIP_REPOS="big-workspace other"`); systemd strips the
quotes, and the scripts here parse the file the same way instead of sourcing it.

| Unit | Default bind | Notes |
|---|---|---|
| `muninn-indexd` | 127.0.0.1:7410 | needs `MUNINN_PG_URL`, model URLs; refuses to start without `MUNINN_INDEXD_TOKEN` and `MUNINN_WEBHOOK_SECRET` |
| `muninn-mcp` | 127.0.0.1:7411 | `/mcp` (streamable HTTP); needs `MUNINN_TOKENS_FILE` (or `MUNINN_MCP_TOKEN`) |
| `muninn-memoryd` | 127.0.0.1:7412 | same tokens file |
| `muninn-indexweb` | 0.0.0.0:7415 | `MUNINN_INDEXWEB_TOKEN` (16+ chars) in `indexweb.env`; LAN only |
| `muninn-watch` | - | checkouts from `GET /repos` worktrees, plus `MUNINN_WATCH=repo=/checkout,...` |
| `muninn-enroll.timer` | - | every 15 min: hook and index new mirrors |
| `muninn-lifecycle.timer` | - | weekly memory consolidation, expiry, re-embedding |
| `muninn-scip.timer` | - | daily SCIP symbols for `MUNINN_SCIP_REPOS` |

To serve other machines, set the binds to a LAN address or put a TLS reverse proxy in front of
7411 and 7412 (and 7410 for the CLI). Every route except `/healthz`, `/readyz` and indexd's
`/webhook/push` (signed with `MUNINN_WEBHOOK_SECRET` instead) needs a bearer.

## Tokens and scopes

`MUNINN_TOKENS_FILE` is a JSON list of `{"sha256", "actor", "scopes", "projects"}`, hashes only
(`printf %s "$tok" | sha256sum`). Scopes:

- `index:read`: code tools.
- `memory:read`: recall, search_all over memory. Sees global facts, project facts for the listed
  `projects`, and its own agent-scoped facts (Postgres row-level security enforces this).
- `memory:write`: remember. `memory:forget`: forget your own facts and decide review items.

memoryd and mcp read the file at start: restart them after adding a token. Without the file, mcp falls back to a single
`MUNINN_MCP_TOKEN` with `index:read` only (no memory tools); with neither, mcp refuses to start
unless `MUNINN_MCP_ANONYMOUS=1` is set, which serves the index tools to anyone who can reach it.

## Reindex

- **Pushes:** each bare mirror's `hooks/reference-transaction` (a symlink to
  `~/.local/share/muninn/hooks/reference-transaction`) signs the ref update with
  `MUNINN_WEBHOOK_SECRET` and posts `/webhook/push`, which checks the signature and the repo,
  queues the push and answers `202 {"queued": true, "position": N}` at once. One worker runs the
  queue (pushes, startup heal, `MUNINN_INITIAL`, reconcile, enrollment), one job at a time; pushes
  to a branch that is still waiting fold into one job. Ingest diffs from the commit the branch was
  last indexed at (`ix_heads`), not the webhook's `before`, reads changed files through
  `git cat-file --batch` 200 at a time, drops files over 512 KB and non-UTF-8 files, embeds in
  batches, and records the new commit once every file is in. Search keeps answering during an
  ingest. An empty or all-zero `before` (backfill.sh, a new branch) walks the whole tree instead,
  which also removes files the tree no longer has.
- **Reconcile:** on start and every `MUNINN_RECONCILE_SECS` (300; 0 = only at start) indexd
  compares each indexed branch, and each enabled repo's HEAD branch, with its mirror ref and
  queues the ones that moved. A lost push (indexd down, curl gave up) heals within 5 minutes.
- **Progress:** `/readyz` (cached 5 s) has `ingest: {active: {repo, branch, kind, done, total},
  queue: [{repo, branch}], files_per_min, eta_s}`; `eta_s` is for the running job.
- **Model server timeouts:** an embedding request gives up after `MUNINN_EMBED_TIMEOUT_MS`
  (60000; 10 s at most for a query) and a rerank after `MUNINN_RERANK_TIMEOUT_MS` (10000). Chunks
  whose embedding failed are stored without a vector, logged as `embed_failed` and counted
  (`muninn_embed_failed_total`, readyz `embed_failed`); `embed_missing` retries them every
  10 minutes.
- **Keep mirrors current:** push to them as a second remote, or `git fetch` from a timer. Either
  fires the hook.
- **Uncommitted edits:** `muninn-watch` posts a snapshot of each watched checkout's dirty files to
  `/live`. It watches the `worktree` of every enabled repo in `GET /repos` (re-read every minute)
  plus `MUNINN_WATCH`, wakes on inotify events for the directories holding tracked files (up to
  8000 per repo, else it polls that repo), and otherwise looks each second at repos changed in
  the last five minutes and every 15 s at the rest, running `git status` only when an event, a
  cheap mtime check or the full interval says so. After an indexd restart (a new `epoch` in
  `/readyz`, or indexd reachable again after being down) it re-posts every snapshot. Unfiltered
  searches show the working-tree version (branch `live`); `branch=main` ignores the overlay.
- **Enroll a checkout:** `muninn enroll ~/src/api` on the index host creates the mirror if
  missing, adds the `index` remote and the checkout's push hook (`hooks/index-push`, installed in
  `~/.local/share/muninn/hooks`; `MUNINN_HOOKS_DIR` overrides), and registers the repo with
  `POST /repos`. `muninn status` shows readiness, the ingest job with ETA, stale repos and a
  metrics summary; `muninn unenroll api [--purge] [--unhook]` undoes it.
- **By hand:** `~/.local/share/muninn/backfill.sh REPO...` queues a full reindex of the named
  mirrors and waits for the queue to drain, printing progress from `/readyz`
  (`MUNINN_BACKFILL_WAIT=0` returns at once).

## Repos

indexd keeps its repo list in Postgres (`ix_repos`). On start every name in `MUNINN_INDEX_ONLY` is
registered unless it already has a row, so the variable still works as a seed; without it and
without a row, every mirror with the hook is indexed as before. A repo disabled through the API stays
disabled across restarts even when `MUNINN_INDEX_ONLY` lists it. All routes take the bearer.

```sh
H="Authorization: Bearer $MUNINN_INDEXD_TOKEN"
curl -H "$H" 127.0.0.1:7410/repos     # name, mirror, worktree, enabled, scip, branches[{name, indexed_sha, head_sha, stale}]
curl -H "$H" -H 'Content-Type: application/json' -d '{"name":"api"}' 127.0.0.1:7410/repos
#   registers or re-enables api (mirror defaults to MUNINN_REPOS_DIR/api.git; "mirror", "worktree"
#   and "scip" are optional) and queues a full index of its HEAD: 202 {"queued":true,"position":N}
curl -H "$H" -X DELETE 127.0.0.1:7410/repos/api           # disable: unloaded, pushes ignored, data kept
curl -H "$H" -X DELETE '127.0.0.1:7410/repos/api?purge=1' # and delete its chunks, files and symbols
```

`scip: false` stops indexd from running SCIP for that repo after a push to main/master.

## Metrics

`GET /metrics` (bearer) is Prometheus text: pushes by outcome (`muninn_pushes_total`), ingest jobs
by kind and result, files and job time, queue length and the running job's progress, embedding
failures and latency by lane, rerank latency, searches and latency by mode, per-repo chunks,
postings and terms, embed backlog, stale branches, model-server gate waits, query cache and RSS.
Every `"event":"search"` log line carries the request id (`X-Request-Id` when the caller sends
one; also returned as `request_id`) and the stage `timings`. `/readyz` reports the index
cache (`index_cache`: budget, resident bytes per repo, loads, evictions) and `epoch`, the
process start in unix ms (`muninn_process_start_time_seconds` in `/metrics`), which clients
such as `muninn-watch` use to notice a restart.
- **Ignore files:** a `.muninn-ignore` at the repo root keeps paths out (`dir/`, `*.ext` or a path
  per line). `MUNINN_IGNORE_FILES=.muninn-ignore,.other-ignore` reads more files.

## Search

- **One repo** (`repo=api`): BM25 and the repo's dense list fused by RRF, the top
  `MUNINN_RERANK_N` (20) reranked.
- **Several repos** (no `repo`, or `repo=api,web`): one global ranking per signal, fused once.
  Dense is the global HNSW list (one query; cosine distance compares across repos), lexical is
  BM25 in every searched repo with the corpus-wide IDF, so scores share a scale; the top
  `MUNINN_RERANK_N_UNSCOPED` (40) are reranked and their texts come in one query. With a
  budget and repos that are not resident, the search covers the resident repos plus at most
  `MUNINN_UNSCOPED_LOADS` (6) more: first the repos of the nearest chunks, then repos with a
  chunk symbol equal to a query word. The response's `routing` says how many repos were
  searched and skipped and which were loaded.
- **Filters:** `path` (glob), `kind`, `exclude` (comma-separated globs). Test, fixture,
  vendored and generated paths score `MUNINN_DEMOTE_FACTOR` (0.85) of their score unless the
  query mentions them; `MUNINN_DEMOTE_PATHS` replaces the default globs.
- **Log:** each `"event":"search"` line has `client` (`X-Muninn-Client`, else the User-Agent)
  and, for routed searches, `routing`.

## Index memory and ingest

- **Repos load on demand.** At start indexd registers every indexed repo and loads them one by
  one while they fit `MUNINN_INDEX_BUDGET_MB` (default 1200; 0 = no limit); the rest load on the
  first search that needs them. When the resident indexes grow past the budget, the least
  recently used repo that no search or ingest is using is dropped (`index_loaded` /
  `index_evicted` log lines) and reloads from Postgres on its next use. An unscoped search does
  not load every repo when they do not all fit: it covers the resident ones plus at most
  `MUNINN_UNSCOPED_LOADS` (6) others (see Search below). Keep `MemoryMax` above the budget.
- **What a repo costs.** The in-memory index keeps per chunk a 64-byte slot (32-byte hash,
  interned path and kind, lines, symbol) and varint-packed BM25 postings (2-3 bytes each);
  chunk text and vectors stay in Postgres. Loading streams rows through a cursor on a read
  connection, so a load never holds a repo's text at once and does not block ingest writes.
- **Ingest is pipelined.** Files are chunked on `MUNINN_CHUNK_THREADS` threads (default up to
  4), embedded 256 texts per call as 64-text requests with two in flight, and written to
  Postgres one batch per transaction (multi-row `unnest` inserts) outside the index lock.
- **Bulk mode** (off by default): `MUNINN_BULK_FILES=N` makes a push of at least N files store
  its chunks without vectors first (searchable lexically at once), then fill the vectors in
  batches before the push ends, so a new repo's partial HNSW index is built once over all rows.

## Symbols (SCIP)

indexd can run `rust-analyzer scip` and `scip-typescript` itself after a push to main/master
(`MUNINN_SCIP=0` turns that off). It finds rust-analyzer through `MUNINN_RUST_ANALYZER`, else
`rustup which --toolchain $MUNINN_SCIP_TOOLCHAIN rust-analyzer` (rustup from PATH or
`~/.cargo/bin`), else PATH, and scip-typescript
through `MUNINN_SCIP_TYPESCRIPT` or PATH; a repo whose indexer is missing is skipped with one
`symbols_skipped` log line. Each run gets its own `systemd-run --user --scope` (limits
`MUNINN_INDEXD_SCIP_MEM_HIGH`/`_MAX`, default 1536M/2G; `MUNINN_SCIP_SCOPE=0` disables it) so an OOM
kill never takes indexd down. Repos in `MUNINN_SCIP_REPOS` are left to the timer below. Large Rust
workspaces need several GB, so run those with `muninn-scip` instead:

```sh
muninn-scip run --repo api                      # git archive, scip per project, load into Postgres
muninn-scip ingest --repo api --sha S a.scip    # load SCIP files built elsewhere
systemctl --user enable --now muninn-scip.timer # daily, for MUNINN_SCIP_REPOS
```

`scip-reindex.sh` runs each repo in a `systemd-run --scope` with `MemoryHigh`/`MemoryMax`
(`MUNINN_SCIP_MEM_HIGH`/`_MAX`, default 5G/6G), skips a repo when less than
`MUNINN_SCIP_MIN_AVAIL_GB` (7) is free, and holds `MUNINN_SCIP_LOCK` so it never overlaps a
heavy build that takes the same lock. Other knobs: `MUNINN_RUST_ANALYZER`, `MUNINN_SCIP_TOOLCHAIN`,
`MUNINN_SCIP_JOBS`, `MUNINN_SCIP_WORK`, `MUNINN_SCIP_TARGET`.

## Memory

- `POST /remember {text, type, scope, project_id?, source?, confidence?, importance?, supersedes?}`.
  Cosine >= 0.97 with rerank agreement is a duplicate; 0.85-0.97, confidence below 0.6 or a
  conflict with an active fact goes to the review queue.
- `POST /recall {query, k?, scope?, project_id?}`: hybrid recall, reranked over the top
  `clamp(k, 10, 20)` candidates. `project_id` keeps only memories stored with that project
  (row-level security still applies).
- `POST /forget {id}`: tombstone (text and vector removed, audit row kept).
- Review queue: `muninn review list | approve ID [--supersede] | reject ID | approve-all --older-than 7d`.
- `muninn-memoryd lifecycle all` (weekly timer): consolidates clusters of old episodic memories,
  expires TTLs and re-embeds rows from an older `MUNINN_EMBED_VERSION`.

## Backups

Everything lives in Postgres (the mirrors can be re-cloned): `pg_dump -Fc muninn` from a timer is
enough. `audit_log` is append-only by trigger; restore it with the trigger disabled.
