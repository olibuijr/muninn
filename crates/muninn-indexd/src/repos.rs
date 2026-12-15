//! The repo registry (`ix_repos`), `GET/POST /repos`, `DELETE /repos/{name}`, and the
//! reconcile pass that re-queues branches whose mirror ref moved past the indexed commit.

use crate::queue::{Job, JobKind};
use crate::{App, head_branch, mirror_heads, resolve_commit, safe_ref};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use muninn_core::RepoRow;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A repo name as indexd uses it: one path segment, safe for git and SQL identifiers' callers.
pub fn valid_name(name: &str) -> bool {
    safe_ref(name)
        && !name.contains('/')
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// An absolute path without `..` segments.
fn valid_path(p: &str) -> bool {
    p.starts_with('/') && !p.contains('\0') && !p.split('/').any(|s| s == "..")
}

/// Seconds between reconcile passes: `MUNINN_RECONCILE_SECS` (default 300; 0 turns the timer off,
/// the pass at startup still runs).
pub fn reconcile_interval() -> Option<std::time::Duration> {
    let s = std::env::var("MUNINN_RECONCILE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300);
    (s > 0).then(|| std::time::Duration::from_secs(s))
}

impl App {
    /// Creates the registry tables, seeds every `MUNINN_INDEX_ONLY` name (insert-if-absent, so a
    /// repo disabled with `DELETE /repos` stays disabled) and loads the registry and the indexed
    /// commits into memory. Without a store the registry lives in memory only.
    pub fn init_registry(&self) {
        let Some(s) = &self.store else { return };
        if let Err(e) = s.ensure_ingest_schema() {
            eprintln!(
                "{}",
                json!({"event": "schema_error", "tables": "ix_repos,ix_heads", "error": e.to_string()})
            );
            return;
        }
        if let Ok(list) = std::env::var("MUNINN_INDEX_ONLY") {
            for name in list.split(',').map(str::trim).filter(|n| valid_name(n)) {
                let _ = s.seed_repo_row(name);
            }
        }
        *self.registry.lock().unwrap() = s
            .repo_rows()
            .into_iter()
            .map(|r| (r.name.clone(), r))
            .collect();
        *self.heads.lock().unwrap() = s
            .indexed_heads()
            .into_iter()
            .map(|(r, b, sha)| ((r, b), sha))
            .collect();
    }

    fn put_registry(&self, row: RepoRow) -> Result<(), String> {
        if let Some(s) = &self.store {
            s.put_repo_row(&row).map_err(|e| e.to_string())?;
        }
        self.registry.lock().unwrap().insert(row.name.clone(), row);
        self.status_cache.lock().unwrap().take();
        self.repos_cache.invalidate();
        Ok(())
    }

    /// Registers (or re-enables) a repo and queues a full index of its HEAD branch.
    pub fn enroll(
        self: &Arc<Self>,
        name: &str,
        mirror: Option<String>,
        worktree: Option<String>,
        scip: Option<bool>,
    ) -> Result<Value, (StatusCode, String)> {
        let prev = self.registry.lock().unwrap().get(name).cloned();
        let row = RepoRow {
            name: name.into(),
            mirror: mirror.or_else(|| prev.as_ref().and_then(|p| p.mirror.clone())),
            worktree: worktree.or_else(|| prev.as_ref().and_then(|p| p.worktree.clone())),
            enabled: true,
            scip: scip.or(prev.as_ref().map(|p| p.scip)).unwrap_or(true),
        };
        let dir = match &row.mirror {
            Some(m) => std::path::PathBuf::from(m),
            None => {
                let bare = self.repos_dir.join(format!("{name}.git"));
                if bare.exists() {
                    bare
                } else {
                    self.repos_dir.join(name)
                }
            }
        };
        if resolve_commit(&dir, "HEAD").is_none() && !dir.join("HEAD").exists() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("no git repository at {}", dir.display()),
            ));
        }
        self.put_registry(row.clone())
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let head = head_branch(&dir);
        let sha = resolve_commit(&dir, "HEAD");
        let queued = match (&head, &sha) {
            (Some(b), Some(sha)) => {
                let mut job = Job::new(JobKind::Enroll, name, b, sha);
                job.full = true;
                Some(self.enqueue(job).0)
            }
            _ => None,
        };
        eprintln!(
            "{}",
            json!({"event": "enrolled", "repo": name, "branch": head, "position": queued})
        );
        Ok(json!({
            "registered": true,
            "repo": row,
            "branch": head,
            "queued": queued.is_some(),
            "position": queued,
        }))
    }

    /// Disables a repo: no more ingest, dropped from memory and search, waiting jobs removed.
    /// With `purge` its indexed data goes too; the registry row stays (disabled).
    pub fn disable(&self, name: &str, purge: bool) -> Result<Value, (StatusCode, String)> {
        let prev = self.registry.lock().unwrap().get(name).cloned();
        let known = prev.is_some()
            || self.indexes.names().iter().any(|n| n == name)
            || self.repo_dir(name).exists();
        if !known {
            return Err((StatusCode::NOT_FOUND, format!("unknown repo {name}")));
        }
        let row = RepoRow {
            enabled: false,
            ..prev.unwrap_or(RepoRow {
                name: name.into(),
                mirror: None,
                worktree: None,
                enabled: false,
                scip: true,
            })
        };
        self.put_registry(row)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let dropped = self.queue.remove_repo(name);
        self.indexes.remove(name);
        self.clear_query_cache();
        if purge {
            if let Some(s) = &self.store {
                s.purge_repo(name)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            self.heads.lock().unwrap().retain(|(r, _), _| r != name);
        }
        crate::release_free_memory();
        eprintln!(
            "{}",
            json!({"event": "disabled", "repo": name, "purged": purge, "dropped_jobs": dropped})
        );
        Ok(json!({"disabled": true, "purged": purge, "dropped_jobs": dropped}))
    }

    /// Compares every indexed branch (and each enabled repo's HEAD branch) with its mirror ref
    /// and queues the ones that moved: a lost push, or a mirror fetched while indexd was down.
    /// Returns the stale (repo, branch) pairs.
    pub fn reconcile(self: &Arc<Self>) -> Vec<(String, String)> {
        let heads = self.heads.lock().unwrap().clone();
        let mut want: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (r, b) in heads.keys() {
            want.entry(r.clone()).or_default().insert(b.clone());
        }
        if let Some(s) = &self.store {
            // Branches indexed before indexed commits were recorded.
            for (r, b) in s.indexed_branches() {
                want.entry(r).or_default().insert(b);
            }
        }
        let enabled: Vec<String> = self
            .registry
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.enabled)
            .map(|r| r.name.clone())
            .collect();
        for r in enabled {
            want.entry(r).or_default();
        }
        let mut stale = Vec::new();
        for (repo, mut branches) in want {
            if !self.repo_allowed(&repo) {
                continue;
            }
            let dir = self.repo_dir(&repo);
            if !dir.exists() {
                continue;
            }
            let refs = mirror_heads(&dir);
            if let Some(h) = head_branch(&dir) {
                branches.insert(h);
            }
            for b in branches {
                let Some(sha) = refs.get(&b) else { continue };
                if heads.get(&(repo.clone(), b.clone())) != Some(sha) {
                    self.enqueue(Job::new(JobKind::Reconcile, &repo, &b, sha));
                    stale.push((repo.clone(), b));
                }
            }
        }
        self.metrics
            .inc("muninn_reconcile_stale_total", &[], stale.len() as f64);
        if !stale.is_empty() {
            eprintln!(
                "{}",
                json!({"event": "reconcile", "stale": stale.len(),
                    "branches": stale.iter().take(20).map(|(r, b)| format!("{r}@{b}")).collect::<Vec<_>>()})
            );
        }
        *self.stale.lock().unwrap() = stale.clone();
        stale
    }

    /// The `GET /repos` list: registry, store statistics, and per branch the indexed and mirror
    /// commits.
    pub fn repos_json(&self) -> Vec<Value> {
        let stats: BTreeMap<String, Value> = self
            .store
            .as_ref()
            .map(|s| s.repo_stats())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| Some((v["name"].as_str()?.to_string(), v)))
            .collect();
        let registry = self.registry.lock().unwrap().clone();
        let heads = self.heads.lock().unwrap().clone();
        // Known to the index cache (loadable); `loaded` below is whether it is resident now.
        let known: BTreeSet<String> = self.indexes.names().into_iter().collect();
        let names: BTreeSet<String> = stats
            .keys()
            .chain(registry.keys())
            .chain(known.iter())
            .chain(heads.keys().map(|(r, _)| r))
            .cloned()
            .collect();
        names
            .into_iter()
            .map(|name| {
                let reg = registry.get(&name);
                let stat = stats.get(&name);
                let dir = self.repo_dir(&name);
                let refs = if dir.exists() {
                    mirror_heads(&dir)
                } else {
                    Default::default()
                };
                let mut files: BTreeMap<String, Value> = BTreeMap::new();
                for b in stat
                    .and_then(|s| s["branches"].as_array())
                    .into_iter()
                    .flatten()
                {
                    if let Some(n) = b["name"].as_str() {
                        files.insert(n.to_string(), b["files"].clone());
                    }
                }
                let mut branches: BTreeSet<String> = files.keys().cloned().collect();
                branches.extend(
                    heads
                        .keys()
                        .filter(|(r, _)| *r == name)
                        .map(|(_, b)| b.clone()),
                );
                if reg.is_some_and(|r| r.enabled)
                    && let Some(h) = head_branch(&dir)
                {
                    branches.insert(h);
                }
                let branches: Vec<Value> = branches
                    .into_iter()
                    .map(|b| {
                        let indexed = heads.get(&(name.clone(), b.clone()));
                        let head = refs.get(&b);
                        json!({
                            "name": b,
                            "files": files.get(&b).cloned().unwrap_or(json!(0)),
                            "indexed_sha": indexed,
                            "head_sha": head,
                            "stale": head.is_some() && head != indexed,
                        })
                    })
                    .collect();
                json!({
                    "name": name,
                    "mirror": reg.and_then(|r| r.mirror.clone()).unwrap_or_else(|| dir.display().to_string()),
                    "worktree": reg.and_then(|r| r.worktree.clone()),
                    "enabled": self.repo_allowed(&name),
                    "registered": reg.is_some(),
                    "scip": reg.is_none_or(|r| r.scip),
                    "branches": branches,
                    "chunks": stat.map_or(json!(0), |s| s["chunks"].clone()),
                    "embedded": stat.map_or(json!(0), |s| s["embedded"].clone()),
                    "symbols": stat.map_or(json!(0), |s| s["symbols"].clone()),
                    "loaded": self.indexes.is_resident(&name),
                })
            })
            .collect()
    }
}

/// How long a GET /repos list is served before one caller rebuilds it:
/// `MUNINN_REPOS_TTL_SECS` (default 10, 0 rebuilds on every request).
fn repos_ttl() -> std::time::Duration {
    static T: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    std::time::Duration::from_secs(*T.get_or_init(|| {
        std::env::var("MUNINN_REPOS_TTL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10)
    }))
}

impl App {
    /// The GET /repos list through `repos_cache`: fresh for `repos_ttl`, then rebuilt by one
    /// caller while concurrent ones get the previous list. Registry changes rebuild it at once;
    /// finished index jobs mark it stale.
    pub fn repos_cached(&self) -> Arc<Vec<Value>> {
        self.repos_cache
            .get(&(), || (Arc::new(self.repos_json()), repos_ttl()))
    }
}

/// GET /repos.
pub async fn list(State(app): State<Arc<App>>) -> (StatusCode, Json<Value>) {
    match tokio::task::spawn_blocking(move || app.repos_cached()).await {
        Ok(v) => (StatusCode::OK, Json(json!({ "repos": *v }))),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "repos failed"})),
        ),
    }
}

#[derive(Deserialize)]
pub struct RepoReq {
    pub name: String,
    pub mirror: Option<String>,
    pub worktree: Option<String>,
    pub scip: Option<bool>,
}

/// POST /repos {"name", "mirror"?, "worktree"?, "scip"?}: registers or re-enables a repo and
/// queues a full index of its HEAD (202 when queued).
pub async fn register(
    State(app): State<Arc<App>>,
    Json(r): Json<RepoReq>,
) -> (StatusCode, Json<Value>) {
    if !valid_name(&r.name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "name must be one path segment of [A-Za-z0-9._-]"})),
        );
    }
    if [&r.mirror, &r.worktree]
        .into_iter()
        .flatten()
        .any(|p| !valid_path(p))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "mirror and worktree must be absolute paths"})),
        );
    }
    let res =
        tokio::task::spawn_blocking(move || app.enroll(&r.name, r.mirror, r.worktree, r.scip))
            .await;
    match res {
        Ok(Ok(v)) => (
            if v["queued"] == true {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            Json(v),
        ),
        Ok(Err((code, e))) => (code, Json(json!({"error": e}))),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "enroll failed"})),
        ),
    }
}

#[derive(Deserialize)]
pub struct DisableQ {
    pub purge: Option<String>,
}

/// DELETE /repos/{name}[?purge=1]: disables a repo, keeping its data unless purged.
pub async fn disable(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    Query(q): Query<DisableQ>,
) -> (StatusCode, Json<Value>) {
    if !valid_name(&name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad repo name"})),
        );
    }
    let purge = matches!(q.purge.as_deref(), Some("1" | "true" | "yes"));
    match tokio::task::spawn_blocking(move || app.disable(&name, purge)).await {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err((code, e))) => (code, Json(json!({"error": e}))),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "disable failed"})),
        ),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn repo_names_are_single_safe_segments() {
        for ok in ["api", "akurai-index", "a.b_c", "AkurAI-web"] {
            assert!(super::valid_name(ok), "{ok}");
        }
        for bad in ["", "a/b", "../x", "-x", "a b", "a;b", ".."] {
            assert!(!super::valid_name(bad), "{bad}");
        }
        assert!(super::valid_path("/srv/git/api.git"));
        assert!(!super::valid_path("srv/api"));
        assert!(!super::valid_path("/srv/../etc"));
    }
}
