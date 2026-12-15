# Changelog

## Unreleased

- `muninn-mcp`: tool results are the compact text only. Tools no longer declare an
  `outputSchema` and results carry no `structuredContent` unless `MUNINN_MCP_STRUCTURED=1` (then the
  structured result also holds the text in `text`). Clients that show the model only
  `structuredContent` when it is present (Claude Code) got `read_file` metadata without the file
  lines and lost every rendering and `next:` hint. `search_all`, `recall`, `remember` and `forget`
  get text renderings too.
- `muninn mcp-header` finds the session's directory: a user-scope `headersHelper` runs in Claude
  Code's config directory (`~/.claude`), so it walks up to the nearest ancestor process whose cwd is
  not the home or an agent config directory. Neither is ever sent as the caller's checkout (a home
  directory may be a dotfiles repo). `muninn-mcp` notes when `X-Muninn-Repo` names a repo that is
  not indexed instead of silently searching elsewhere, and the prompt hook no longer claims the
  tools default to the checkout.
- Hits report the lines of their own file version. Chunks are content-addressed and kept the lines
  of the first file version that produced them, so a function that moved (code inserted above, or
  another branch) showed old line ranges. File rows now store per-chunk spans (`ix_files.spans`);
  search, `/symbols/chunk`, explain without SCIP and the graph read them. On start indexd queues a
  full walk (no re-embedding) of every committed branch whose rows predate spans.
- `/file` serves the live overlay (`branch=live`, from the texts muninn-watch sends, kept in
  `ix_live_files`), defaults to the repo's HEAD branch instead of main, names the branch in
  `x-muninn-branch`, and answers errors with a JSON body (`error`, and `branches` for an unknown
  branch). `read_file` defaults to that branch instead of main, then master.
- The mirror's HEAD branch is each repo's default branch: unfiltered search shows a chunk that is
  on several branches under it (then main, master), and SCIP indexing also runs for it.
- Concurrency: the global dense step no longer holds a lock across its Postgres query (concurrent
  searches with different vectors ran one at a time; the same vector shares one query), `GET
  /repos` is cached for `MUNINN_REPOS_TTL_SECS` (10) and rebuilt by one caller while others get the
  previous list, repo stats and symbol lookups use the read pool instead of the ingest connection,
  and muninn-mcp refreshes its repo state once while concurrent calls use the previous one (cheap
  calls such as outline waited behind `/repos` builds). `MUNINN_EMBED_SLOTS`,
  `MUNINN_RERANK_SLOTS` and `MUNINN_QUERY_WAIT_MS` size the model gates.
- Symbol typo suggestions work for misspellings inside a word (`servce_url`, `is_safe_tenat`): the
  candidate prefilter matched the whole misspelled word. `explain_symbol` suggests names too, its
  not-found hint points to `symbol_lookup source=chunks prefix=true`, and a lookup without results
  is no longer labelled `[source: scip]`.
- `/graph` honours `repo` (alias of `scope`) and `name` (path or symbol substring), defaults to
  8000 nodes and at most 4000 similarity sources (20000 took ~50 s), reuses its version for 60 s
  and builds each key once at a time.
- The `Bearer` auth scheme matches case-insensitively (indexd, muninn-mcp, memoryd tokens).
- `index.env` is parsed, not sourced, by `scip-reindex.sh` and the eval scripts, and the `sed`
  readers strip quotes, so a quoted value with spaces (`MUNINN_SCIP_REPOS="a b"`) works everywhere;
  `scip-reindex.sh` also accepts commas.
- Schema setup takes an advisory lock, so services connecting at once no longer deadlock on it.
- `muninn-indexweb` (web viewer) fixes from the Playwright end-to-end run:
  - A slower earlier search can no longer replace the results of a newer one: each tab and the
    file view cancel their in-flight request (`AbortController`) and drop superseded answers.
  - Searches, tab switches and file views are browser history entries (`pushState`/`popstate`),
    so Back and Forward stay in the app; switching tabs keeps each tab's results.
  - The repo list loads once a token is entered later (after a cancelled prompt), and reloads
    when `/readyz` reports a new `epoch` ("indexd restarted").
  - The status line shows resident/known repos from `index_cache` (it said "47 repos loaded"
    from `readyz.repos`), the running ingest with files/min and ETA, queued jobs, pending
    embeddings, stale branches and the last index lag; clicking it opens a panel with the index
    cache (resident, budget), queues, embed failures and a `/metrics` summary (`/api/metrics` is
    now proxied).
  - `/favicon.ico` (and `/favicon.svg`) is served and unknown paths answer 404 instead of 401;
    only `/api/*` asks for the token. Errors from the proxy are JSON (`{"error", "status"}`),
    also when indexd answers with an empty body or is unreachable (502), and the page shows the
    message instead of "file: 404".
  - Invalid `mode`, `tab`, `kind` or `ctx` in the URL fall back with a note instead of a raw
    deserialize error; an unknown `repo` or branch is warned about.
  - Binary files show a notice (with "Show anyway"), the line highlight spans the whole width when
    scrolled sideways, file-view errors are padded, a highlighted line past the end of the file is
    explained, the mobile repo drawer opens below the header and closes on an outside tap.
  - Symbol references, callers and callees show readable names (`App::auth()`) instead of raw SCIP
    symbols; search hits show their rank and score relative to the top hit (raw score on hover).
  - New: branch picker for a single repo, path glob, chunk kind, context lines and exclude globs
    (Filters), multi-repo selection (checkboxes, sent as a comma list), a filter box for the repo
    list, and per-repo flags (not loaded, disabled, unregistered, no SCIP, stale) with each
    branch's indexed and head SHA.
  - `crates/muninn-indexweb/e2e/ui.mjs`: Playwright DOM tests against a mocked API.

- `muninn-indexd`: `/webhook/push` queues the push and answers `202 {"queued": true, "position": N}`
  at once instead of holding the request until the ingest ran. Before, a push that waited longer
  than the hook's 5 s curl timeout for the ingest slot was dropped. One worker runs every reindex
  (pushes, startup heal, `MUNINN_INITIAL`, reconcile, enrollment), and pushes to a waiting branch
  fold into one job.
- `muninn-indexd` records the commit each (repo, branch) was indexed at (`ix_heads`) and diffs
  from it instead of the webhook's `before`, so a lost push is included in the next one. On start
  and every `MUNINN_RECONCILE_SECS` (300) it queues branches whose mirror ref moved past that
  commit. A full walk (empty `before`) now also drops files the tree no longer has.
- `/readyz` reports `ingest.active` (repo, branch, done, total) per job, the `queue`,
  `files_per_min` and `eta_s`, and is cached for 5 s, so probes no longer query Postgres on the
  ingest connection each time. `files_done` can no longer exceed `files_total` (heal and webhook
  ingests overlapped and shared one counter), and the search cache no longer stores results while
  another ingest is still running.
- `muninn-indexd` keeps its repo list in Postgres (`ix_repos`): `GET /repos` adds mirror,
  worktree, enabled, scip and per branch `indexed_sha`, `head_sha` and `stale`; `POST /repos`
  registers a repo and queues its full index; `DELETE /repos/{name}` disables it (`?purge=1` also
  deletes its data). `MUNINN_INDEX_ONLY` seeds the table on start.
- `GET /metrics` (Prometheus text) and a request id plus stage timings in every search log line
  (`X-Request-Id` is honoured and the id is returned as `request_id`).
- Embedding and rerank requests have timeouts (`MUNINN_EMBED_TIMEOUT_MS` 60 s, at most 10 s for a
  query; `MUNINN_RERANK_TIMEOUT_MS` 10 s); a hung model server blocked ingest forever. Failed
  embeddings are logged (`embed_failed`) and counted, and still left to `embed_missing`.
- `/live` embeds in the ingest lane instead of behind the embedding backfill.
- Ingest reads blobs 200 files at a time instead of a whole tree at once, a failed `git cat-file`
  stops the job instead of being taken for deleted files, which lowers peak memory on large
  repos.
- `backfill.sh` queues its pushes and polls `/readyz` for progress instead of a 600 s curl per repo;
  the hook retries a refused connection.
- `muninn-indexd` loads repo indexes on demand: at start it registers every indexed repo and
  loads them while they fit `MUNINN_INDEX_BUDGET_MB` (default 1200, 0 = unlimited), the rest on
  first use, and evicts the least recently used idle repo once the resident indexes pass the
  budget (`muninn_core::IndexCache`; `index_loaded` / `index_evicted` log lines). The unit's
  `MemoryMax` is now 2G with `MemoryHigh` 1700M.
- The in-memory index is about 2-4x smaller per repo: chunks are dense u32 ids with 32-byte raw
  hashes, interned paths, branches and kinds, and BM25 postings are varint delta-encoded with
  skip blocks (2-3 bytes per posting instead of 8 plus a Vec per term). Dead chunks are
  renumbered away by compaction. Search results and BM25 scores are unchanged.
- Repo loads stream rows through a cursor on a read connection instead of reading the whole repo
  (text included) at once on the write connection.
- Ingest throughput: embedding requests carry 64 texts (was 16) with two in flight per call;
  files are chunked on a small thread pool (`MUNINN_CHUNK_THREADS`); each 256-text batch is
  written to Postgres in one transaction of multi-row `unnest` inserts outside the index lock;
  chunking, embedding and writing run pipelined (`muninn_core::ingest::ingest`). Optional bulk
  mode (`MUNINN_BULK_FILES`) stores a large push's chunks first and fills their vectors after.
- The per-repo partial HNSW check is one catalog lookup when the index exists (it counted the
  repo's rows on every push).
- `muninn enroll <path>` enrolls a working checkout without a restart: it creates the bare
  mirror in `MUNINN_REPOS_DIR` when missing, gives it the indexd hook, adds the `index` remote,
  installs the checkout's push hook (`deploy/hooks/index-push`, kept in
  `~/.local/share/muninn/hooks`) and registers the repo with `POST /repos`. `muninn unenroll`
  disables it (`--purge` drops its data, `--unhook` removes the hook and remote), and
  `muninn status` prints readiness, the ingest job with files/min and ETA, the queue, stale
  repos and a `/metrics` summary. The CLI also reads `MUNINN_INDEXD_TOKEN` and
  `MUNINN_REPOS_DIR` from the server's `index.env`.
- `muninn-watch` reads its checkouts from the `worktree` of each enabled repo in `GET /repos`
  (every minute; `MUNINN_WATCH` is still honoured and wins on a name clash), wakes on inotify
  events, and otherwise ticks a repo each second only while it changed in the last five minutes
  (15 s when idle), running `git status` only when a cheap mtime check, an event or the full
  interval says so. The 60 s full resync is gone: snapshots are re-posted when `/readyz` shows a
  new indexd `epoch` (or, without one, when indexd comes back after being unreachable).
- MCP: the index tools default to the caller's repo, from the `X-Muninn-Repo` / `X-Muninn-Cwd`
  headers `muninn mcp-header` now sends or a `cwd` argument (`repo="*"` for every repo; an empty
  default-repo search widens to all). Results are compact text with `next:` hints; hits carry
  `stale`, `indexing` and `embed_pending` flags and a `repo_status` map from `/repos` and
  `/readyz`. Unknown repos, paths, symbols and tools get nearest-name suggestions; indexd calls
  have connect and overall timeouts and say what to check when indexd is down.
- New MCP tools `grep` (regex over a branch's indexed files, path glob, fixed strings, case
  folding) and `outline` (the symbols of one file); `symbol_lookup` falls back to tree-sitter chunk
  symbols for repos without SCIP (`source=chunks` asks for them directly).
- `muninn-indexd`: `GET /grep`, `GET /outline`, `GET /paths` (nearest paths) and
  `GET /symbols/chunk` (definitions from chunk symbols, with suggestions) in a new `grep` module.
- The prompt hook tells the agent once per session which repo an enrolled checkout is indexed as,
  and the pre hook's deny message points at `grep` and `outline`.
- Unscoped search (no `repo`, `repo=*` in MCP, `search_all`) and multi-repo
  search rank all repos together: one dense ranking from the global HNSW list (cosine distance
  compares across repos) and one BM25 ranking scored with corpus-wide IDF (summed document
  frequencies of every searched repo), fused once by RRF, chunk texts fetched in one round trip
  for the final candidates. Before, each repo fused its own lists and the per-repo scores were
  merged with ties broken by repo name, so the reranker saw about one hit from each of the first
  20 repos. Unscoped searches rerank a wider window (`MUNINN_RERANK_N_UNSCOPED`, default 40;
  `MUNINN_RERANK_N`, 20, still applies to one repo). When the index cache has a budget and not
  every repo is resident, the search covers the resident repos plus at most
  `MUNINN_UNSCOPED_LOADS` (6) others, picked from the dense list and a symbol-name prefilter in
  Postgres, instead of loading every repo; the response and the search log line carry
  `routing`. Scoped (one repo) search is unchanged.
- BM25 indexes the joined form of `snake_case` identifiers like it did for camelCase
  (`parse_config` also gives `parseconfig`), so an exact identifier query ranks the identifier
  above chunks that only share its words, and `parseConfig` finds `parse_config`. Takes effect as
  each repo is (re)loaded; no schema change.
- Test, fixture, vendored and generated paths score slightly lower (`MUNINN_DEMOTE_FACTOR`,
  default 0.85, 1 turns it off; `MUNINN_DEMOTE_PATHS` replaces the glob list), unless the query
  mentions tests, fixtures, mocks, vendor or generated code.
- `/search` takes `exclude` (comma-separated path globs to drop) and a comma list in `repo`
  (`repo=api,web`); MCP `code_search` and `muninn search` (`--exclude`, `--path`) pass them on.
  The search log line names the caller (`client`: `X-Muninn-Client`, else the User-Agent;
  muninn-mcp sends `mcp:<token identity> (<MCP client>)`), so real queries can become eval cases.
- `/readyz` reports `epoch` (indexd start, unix ms), which `muninn-watch` uses to re-post its
  snapshots after a restart; `/metrics` has `muninn_process_start_time_seconds`.
- `GET /symbols/chunk` queries through the store's read pool instead of a connection of its
  own, and lists repos from the index cache (resident or not).
- Eval: unscoped cases. `scripts/eval/gen-unscoped.sh N [repo...]` samples N cases per repo with
  `gen-cases.sh` and rewrites them with repo `*` and repo-qualified expectations
  (`repo::path#symbol`), which `muninn eval` now understands.

## [0.1.1] - 2026-11-24

- `muninn hook prompt` drops recalled memories that score below 0.6 of the best hit
  (`MUNINN_HOOK_REL_SCORE`), so one strong match no longer brings four weak ones into the prompt.
- `muninn-indexd`: `/webhook/push` rejects a repository name that is a path and `before`/`after`
  values that are not object ids, so they can no longer reach git as paths or options.
- Memory recall honours `project_id` (`muninn recall --project P`, memoryd `/recall`, the MCP
  `recall` tool): only memories stored with that project are returned.
- `muninn-mcp` refuses to start without a tokens file or `MUNINN_MCP_TOKEN` instead of serving
  the index tools to anyone; `MUNINN_MCP_ANONYMOUS=1` keeps the old open behaviour on purpose.
- `muninn-mcp` compares `MUNINN_MCP_TOKEN` in constant time.
- `muninn-indexd` refuses to start without `MUNINN_WEBHOOK_SECRET`, and `/webhook/push` rejects
  every push when no secret is configured, instead of accepting unsigned pushes.
- Memory recall always reranks its candidate window, so scores are on the reranker's scale even
  when dense and full-text search agree on the top hit and the prompt hook's
  `MUNINN_HOOK_MIN_SCORE` / `MUNINN_HOOK_REL_SCORE` mean the same thing for every prompt.
- `client.sh` no longer prints a stray blank line when the token comes from `MUNINN_TOKEN`.
- `client.sh` installs the `muninn hook prompt|pre|post` hooks for Codex too (`~/.codex/hooks.json`,
  merged with existing entries), as the docs already said; before, only Claude Code got them.
- `muninn-indexd` finds rust-analyzer like `muninn-scip` (`MUNINN_RUST_ANALYZER`, `rustup which`,
  PATH), runs each SCIP indexer in its own memory-capped systemd scope, logs one `symbols_skipped`
  line instead of a failure per push when an indexer is missing, and leaves `MUNINN_SCIP_REPOS` to
  the muninn-scip timer.
- `install.sh` checks `index.env` for the settings the services cannot start without (and that the
  tokens file exists) before starting them, instead of leaving them in a restart loop;
  `index.env.example` keeps comments on their own lines, since systemd keeps trailing comments in
  the value.

## [0.1.0] - 2026-11-24

First public release.

- `muninn-indexd`: syntax-aware chunking, hybrid BM25 + embedding search fused by reciprocal rank
  with cross-encoder reranking, optional LLM query expansion, SCIP symbols with callers and
  callees, push-driven reindex of bare mirrors, a live overlay for uncommitted edits.
- `muninn-memoryd`: scoped agent memory with Postgres row-level security, deduplication, conflict
  detection, a review queue, supersession, secret rejection, an append-only audit log and weekly
  lifecycle jobs (consolidation, expiry, re-embedding).
- `muninn-mcp`: MCP server with code, symbol, file and memory tools, filtered by token scope.
- `muninn-indexweb`: browser viewer.
- `muninn` CLI: search, symbol, repos, recall, remember, forget, review, doctor, eval, expand,
  `--json` output, the bundled agent skill (`muninn skill`) and Claude Code / Codex hooks.
- Static x86_64 Linux binaries, systemd user units, `install.sh` and `client.sh`.
