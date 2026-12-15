//! Caller context and repo state for the MCP tools: which repo a call defaults to (the caller's
//! checkout, named by the X-Muninn-Repo / X-Muninn-Cwd headers that "muninn mcp-header" sends,
//! or a cwd argument), and per-repo freshness flags (stale branch, ingest running or queued,
//! embeddings pending) read from indexd's /repos and /readyz.
use serde_json::{Value, json};
use std::collections::HashMap;

/// What the client told us about where the agent runs.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Caller {
    /// Repo name from X-Muninn-Repo (the checkout's index remote or directory name).
    pub repo: Option<String>,
    /// Working directory from X-Muninn-Cwd (percent-encoded on the wire) or a cwd argument.
    pub cwd: Option<String>,
    /// The MCP client (X-Muninn-Client, else its User-Agent), passed on to indexd's search log.
    pub agent: Option<String>,
}

impl Caller {
    /// From the raw header values; the cwd header is percent-decoded.
    pub fn from_headers(repo: Option<&str>, cwd: Option<&str>) -> Self {
        let clean = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        Self {
            repo: repo.and_then(clean),
            cwd: cwd
                .map(|c| {
                    urlencoding::decode(c)
                        .map(|d| d.into_owned())
                        .unwrap_or_else(|_| c.to_string())
                })
                .and_then(|c| clean(&c)),
            agent: None,
        }
    }

    /// This caller with a tool call's cwd argument, which wins over the headers.
    pub fn with_args(&self, a: &Value) -> Self {
        let mut c = self.clone();
        if let Some(d) = a["cwd"].as_str().filter(|d| !d.trim().is_empty()) {
            c.cwd = Some(d.trim().to_string());
            c.repo = None;
        }
        c
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct BranchInfo {
    pub name: String,
    pub stale: bool,
    pub indexed_sha: Option<String>,
    pub head_sha: Option<String>,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RepoInfo {
    pub name: String,
    pub worktree: Option<String>,
    pub enabled: bool,
    pub branches: Vec<BranchInfo>,
    pub chunks: Option<u64>,
    pub embedded: Option<u64>,
}

/// indexd's view of the repos, as far as the tools need it.
#[derive(Default, Clone, Debug)]
pub struct RepoState {
    /// /repos answered (otherwise names cannot be checked).
    pub ok: bool,
    pub repos: Vec<RepoInfo>,
    /// (repo, branch, files done, files total) of the running ingest.
    pub active: Option<(String, Option<String>, u64, u64)>,
    pub queued: Vec<(String, Option<String>)>,
    pub embed_pending_total: Option<u64>,
    pub embed_pending_by_repo: HashMap<String, u64>,
    pub eta_s: Option<u64>,
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(String::from).filter(|x| !x.is_empty())
}

/// Builds the state from /repos and /readyz bodies (either may be missing). Accepts the
/// current shapes and the older ones ("repo" for "name"; ingest.active_repo and files_done).
pub fn parse_state(repos: Option<&Value>, readyz: Option<&Value>) -> RepoState {
    let mut st = RepoState::default();
    if let Some(list) = repos.and_then(|r| r["repos"].as_array()) {
        st.ok = true;
        for r in list {
            let Some(name) = s(&r["name"]).or_else(|| s(&r["repo"])) else {
                continue;
            };
            st.repos.push(RepoInfo {
                name,
                worktree: s(&r["worktree"]),
                enabled: r["enabled"].as_bool().unwrap_or(true),
                branches: r["branches"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| {
                        Some(BranchInfo {
                            name: s(&b["name"])?,
                            stale: b["stale"].as_bool().unwrap_or(false),
                            indexed_sha: s(&b["indexed_sha"]),
                            head_sha: s(&b["head_sha"]),
                        })
                    })
                    .collect(),
                chunks: r["chunks"].as_u64(),
                embedded: r["embedded"].as_u64(),
            });
        }
    }
    if let Some(z) = readyz {
        let ing = &z["ingest"];
        let a = &ing["active"];
        if let Some(repo) = s(&a["repo"]) {
            st.active = Some((
                repo,
                s(&a["branch"]),
                a["done"].as_u64().unwrap_or(0),
                a["total"].as_u64().unwrap_or(0),
            ));
        } else if let Some(repo) = s(&ing["active_repo"]) {
            st.active = Some((
                repo,
                None,
                ing["files_done"].as_u64().unwrap_or(0),
                ing["files_total"].as_u64().unwrap_or(0),
            ));
        }
        st.queued = ing["queue"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| Some((s(&q["repo"])?, s(&q["branch"]))))
            .collect();
        st.eta_s = ing["eta_s"].as_u64();
        match &z["embed_pending"] {
            Value::Object(m) => {
                for (k, v) in m {
                    if let Some(n) = v.as_u64() {
                        st.embed_pending_by_repo.insert(k.clone(), n);
                    }
                }
                st.embed_pending_total = Some(st.embed_pending_by_repo.values().sum());
            }
            v => st.embed_pending_total = v.as_u64(),
        }
    }
    st
}

impl RepoState {
    pub fn get(&self, name: &str) -> Option<&RepoInfo> {
        self.repos.iter().find(|r| r.name == name)
    }

    /// Chunks of a repo still waiting for an embedding (semantic search cannot see them yet);
    /// None when indexd does not say.
    pub fn embed_pending(&self, repo: &str) -> Option<u64> {
        if let Some(n) = self.embed_pending_by_repo.get(repo) {
            return Some(*n);
        }
        let r = self.get(repo)?;
        Some(r.chunks?.saturating_sub(r.embedded?))
    }

    pub fn indexing(&self, repo: &str) -> bool {
        self.active.as_ref().is_some_and(|a| a.0 == repo) || self.queued.iter().any(|q| q.0 == repo)
    }

    /// The stale flag of one branch (or of any branch when none is named).
    pub fn stale(&self, repo: &str, branch: Option<&str>) -> bool {
        self.get(repo).is_some_and(|r| {
            r.branches
                .iter()
                .any(|b| b.stale && branch.is_none_or(|w| w == b.name))
        })
    }

    /// The per-repo status object the tools attach: only what is worth telling.
    pub fn status(&self, repo: &str) -> Value {
        let mut o = serde_json::Map::new();
        if let Some(r) = self.get(repo) {
            if !r.enabled {
                o.insert("enabled".into(), json!(false));
            }
            let stale: Vec<Value> = r
                .branches
                .iter()
                .filter(|b| b.stale)
                .map(|b| json!({"branch": b.name, "indexed_sha": b.indexed_sha, "head_sha": b.head_sha}))
                .collect();
            if !stale.is_empty() {
                o.insert("stale".into(), json!(stale));
            }
        }
        if let Some((r, b, done, total)) = &self.active
            && r == repo
        {
            o.insert(
                "indexing".into(),
                json!({"branch": b, "done": done, "total": total, "eta_s": self.eta_s}),
            );
        } else if self.queued.iter().any(|q| q.0 == repo) {
            o.insert("queued".into(), json!(true));
        }
        if let Some(n) = self.embed_pending(repo).filter(|n| *n > 0) {
            o.insert("embed_pending".into(), json!(n));
        }
        Value::Object(o)
    }

    /// One line for text output: "api: stale main (indexed abc1234, head def5678); ...".
    pub fn status_line(&self, repo: &str) -> Option<String> {
        let st = self.status(repo);
        let mut parts = Vec::new();
        if st["enabled"] == json!(false) {
            parts.push("disabled (not reindexed on push)".to_string());
        }
        for b in st["stale"].as_array().into_iter().flatten() {
            let short = |k: &str| {
                b[k].as_str()
                    .map(|x| x.chars().take(7).collect::<String>())
                    .unwrap_or_else(|| "?".into())
            };
            parts.push(format!(
                "stale {} (indexed {}, head {})",
                b["branch"].as_str().unwrap_or("?"),
                short("indexed_sha"),
                short("head_sha")
            ));
        }
        if st["indexing"].is_object() {
            let i = &st["indexing"];
            let mut p = format!("indexing {}/{} files", i["done"], i["total"]);
            if let Some(e) = i["eta_s"].as_u64() {
                p += &format!(", ETA {}", eta(e));
            }
            parts.push(p);
        }
        if st["queued"] == json!(true) {
            parts.push("queued for indexing".into());
        }
        if let Some(n) = st["embed_pending"].as_u64() {
            parts.push(format!(
                "{n} chunks not embedded yet (semantic search misses them)"
            ));
        }
        (!parts.is_empty()).then(|| format!("{repo}: {}", parts.join("; ")))
    }
}

/// "45s", "3m05s", "2h04m".
pub fn eta(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// How a call is scoped.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    /// One repo; why is "argument" when the caller passed it, else where the default came from.
    Repo { name: String, why: &'static str },
    /// repo="a,b": exactly these repos (one search over all of them).
    Repos(Vec<String>),
    /// repo="*": every repo, on purpose.
    All,
    /// No repo given and none could be inferred.
    Unscoped,
}

impl Scope {
    pub fn repo(&self) -> Option<&str> {
        match self {
            Scope::Repo { name, .. } => Some(name),
            _ => None,
        }
    }
    /// The /search `repo` parameter: one name, a comma list, or None for every repo.
    pub fn search_param(&self) -> Option<String> {
        match self {
            Scope::Repo { name, .. } => Some(name.clone()),
            Scope::Repos(v) => Some(v.join(",")),
            _ => None,
        }
    }
    pub fn defaulted(&self) -> bool {
        matches!(self, Scope::Repo { why, .. } if *why != "argument")
    }
}

/// The repo a path lies in: the longest registered worktree containing it, else the deepest
/// path component that is a repo name (so ~/Projects-titan/api/src on another machine still
/// maps to api).
pub fn repo_for_path(path: &str, st: &RepoState) -> Option<String> {
    let p = path.trim_end_matches('/');
    let by_wt = st
        .repos
        .iter()
        .filter_map(|r| {
            let wt = r.worktree.as_deref()?.trim_end_matches('/');
            (!wt.is_empty() && (p == wt || p.starts_with(&format!("{wt}/"))))
                .then_some((wt.len(), &r.name))
        })
        .max();
    if let Some((_, n)) = by_wt {
        return Some(n.clone());
    }
    p.split('/').rev().find_map(|c| {
        let c = c.strip_suffix(".git").unwrap_or(c);
        st.get(c).map(|r| r.name.clone())
    })
}

/// Levenshtein distance over chars.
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

/// Up to n names closest to want (case-insensitive; containing it counts as close).
pub fn nearest<'a>(names: impl IntoIterator<Item = &'a str>, want: &str, n: usize) -> Vec<String> {
    let w = want.to_lowercase();
    let limit = (w.chars().count() / 3).max(2);
    let mut v: Vec<(usize, &str)> = names
        .into_iter()
        .filter_map(|c| {
            let lc = c.to_lowercase();
            let d = edit_distance(&lc, &w);
            let sub = !w.is_empty() && (lc.contains(&w) || w.contains(&lc));
            (d <= limit || sub).then_some((d, c))
        })
        .collect();
    v.sort();
    v.into_iter().take(n).map(|(_, c)| c.to_string()).collect()
}

/// The actionable error for a repo name indexd does not know.
pub fn unknown_repo(name: &str, st: &RepoState) -> String {
    let near = nearest(st.repos.iter().map(|r| r.name.as_str()), name, 3);
    let mut m = format!("unknown repo {name:?}");
    if !near.is_empty() {
        m += &format!("; did you mean {}?", near.join(", "));
    }
    m + " (list_repos lists every indexed repo; repo=\"*\" searches all of them)"
}

/// A note for a call whose client sent an X-Muninn-Repo header naming a repo indexd does not
/// have (for example the git repo of a home directory, from a headers helper that ran there)
/// and that passed no repo or cwd argument: the header is ignored rather than trusted, and
/// the note says so instead of the call silently searching elsewhere.
pub fn ignored_header_note(caller: &Caller, a: &Value, st: &RepoState) -> Option<String> {
    let given = |k: &str| a[k].as_str().is_some_and(|x| !x.trim().is_empty());
    if !st.ok || given("repo") || given("cwd") {
        return None;
    }
    let r = caller.repo.as_deref()?;
    if st.get(r).is_some() {
        return None;
    }
    let then = match caller.cwd.as_deref().and_then(|c| repo_for_path(c, st)) {
        Some(n) => format!("the repo of your working directory, {n}, is used instead"),
        None => "no default repo applies".into(),
    };
    Some(format!(
        "your client's X-Muninn-Repo header names {r:?}, which is not an indexed repo, so it was ignored ({then}); pass repo=<name> (list_repos) or repo=\"*\""
    ))
}

/// Decides the repo of a call: an explicit repo argument (checked against /repos), "*" for
/// every repo, else the caller's repo header, else the repo of the caller's working directory.
pub fn resolve(explicit: Option<&str>, caller: &Caller, st: &RepoState) -> Result<Scope, String> {
    match explicit.map(str::trim).filter(|r| !r.is_empty()) {
        Some("*" | "all") => return Ok(Scope::All),
        Some(r) if r.contains(',') => {
            let mut names: Vec<String> = Vec::new();
            for n in r.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                if st.ok && st.get(n).is_none() {
                    return Err(unknown_repo(n, st));
                }
                if !names.iter().any(|x| x == n) {
                    names.push(n.to_string());
                }
            }
            return Ok(match names.len() {
                0 => Scope::All,
                1 => Scope::Repo {
                    name: names.remove(0),
                    why: "argument",
                },
                _ => Scope::Repos(names),
            });
        }
        Some(r) => {
            if st.ok && st.get(r).is_none() {
                return Err(unknown_repo(r, st));
            }
            return Ok(Scope::Repo {
                name: r.to_string(),
                why: "argument",
            });
        }
        None => {}
    }
    if let Some(r) = &caller.repo
        && st.get(r).is_some()
    {
        return Ok(Scope::Repo {
            name: r.clone(),
            why: "checkout (X-Muninn-Repo)",
        });
    }
    if let Some(name) = caller.cwd.as_deref().and_then(|c| repo_for_path(c, st)) {
        return Ok(Scope::Repo {
            name,
            why: "working directory",
        });
    }
    Ok(Scope::Unscoped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> RepoState {
        let repos = json!({"repos": [
            {"name": "api", "mirror": "/m/api.git", "worktree": "/home/u/src/api", "enabled": true, "scip": false,
             "branches": [{"name": "main", "indexed_sha": "aaaaaaa1", "head_sha": "bbbbbbb2", "stale": true},
                          {"name": "dev", "stale": false}], "chunks": 100, "embedded": 90},
            {"name": "web", "worktree": null, "enabled": false, "branches": []},
            {"repo": "akurai-index", "chunks": 5, "embedded": 5}]});
        let readyz = json!({"embed_pending": 12, "ingest": {"active": {"repo": "web", "branch": "main", "done": 3, "total": 9},
            "queue": [{"repo": "api", "branch": "dev"}], "files_per_min": 120.0, "eta_s": 75}});
        parse_state(Some(&repos), Some(&readyz))
    }

    #[test]
    fn parses_repos_and_readyz() {
        let st = state();
        assert!(st.ok);
        assert_eq!(st.repos.len(), 3);
        assert_eq!(st.repos[2].name, "akurai-index");
        assert!(st.stale("api", Some("main")));
        assert!(!st.stale("api", Some("dev")));
        assert!(st.stale("api", None));
        assert!(st.indexing("web") && st.indexing("api") && !st.indexing("akurai-index"));
        assert_eq!(st.embed_pending("api"), Some(10));
        assert_eq!(st.embed_pending("akurai-index"), Some(0));
        assert_eq!(st.embed_pending("web"), None);
        assert_eq!(st.embed_pending_total, Some(12));
        let line = st.status_line("api").unwrap();
        assert!(
            line.contains("stale main (indexed aaaaaaa, head bbbbbbb)"),
            "{line}"
        );
        assert!(
            line.contains("queued for indexing") && line.contains("10 chunks not embedded"),
            "{line}"
        );
        let w = st.status_line("web").unwrap();
        assert!(
            w.contains("disabled") && w.contains("indexing 3/9 files, ETA 1m15s"),
            "{w}"
        );
        assert_eq!(st.status_line("akurai-index"), None);
        // The older readyz shape still gives the active repo.
        let old = parse_state(
            None,
            Some(&json!({"ingest": {"active_repo": "x", "files_done": 1, "files_total": 4}})),
        );
        assert_eq!(old.active, Some(("x".into(), None, 1, 4)));
        assert!(!old.ok);
    }

    #[test]
    fn notes_an_unindexed_header_repo() {
        let st = state();
        let home = Caller::from_headers(Some("olibuijr"), Some("/home/olibuijr/.claude"));
        let n = ignored_header_note(&home, &json!({}), &st).unwrap();
        assert!(
            n.contains("\"olibuijr\"") && n.contains("no default repo"),
            "{n}"
        );
        assert_eq!(resolve(None, &home, &st), Ok(Scope::Unscoped));
        // With a checkout in the cwd the note says which repo is used.
        let c = Caller::from_headers(Some("nope"), Some("/home/u/src/api/src"));
        assert!(
            ignored_header_note(&c, &json!({}), &st)
                .unwrap()
                .contains("api")
        );
        // An indexed header repo, an explicit repo, or an unknown state: no note.
        let ok = Caller::from_headers(Some("api"), None);
        assert_eq!(ignored_header_note(&ok, &json!({}), &st), None);
        assert_eq!(
            ignored_header_note(&home, &json!({"repo": "api"}), &st),
            None
        );
        assert_eq!(
            ignored_header_note(&home, &json!({}), &RepoState::default()),
            None
        );
    }

    #[test]
    fn resolves_the_default_repo() {
        let st = state();
        let none = Caller::default();
        assert_eq!(resolve(Some("*"), &none, &st), Ok(Scope::All));
        assert_eq!(
            resolve(Some("api, web,api"), &none, &st),
            Ok(Scope::Repos(vec!["api".into(), "web".into()]))
        );
        assert_eq!(
            resolve(Some("api,web"), &none, &st).unwrap().search_param(),
            Some("api,web".into())
        );
        assert!(resolve(Some("api,nope"), &none, &st).is_err());
        assert_eq!(
            resolve(Some("api,"), &none, &st).unwrap().repo(),
            Some("api")
        );
        assert_eq!(resolve(None, &none, &st), Ok(Scope::Unscoped));
        assert_eq!(
            resolve(Some("api"), &none, &st).unwrap(),
            Scope::Repo {
                name: "api".into(),
                why: "argument"
            }
        );
        let e = resolve(Some("apii"), &none, &st).unwrap_err();
        assert!(e.contains("did you mean api?"), "{e}");
        let hdr = Caller::from_headers(Some("web"), None);
        assert_eq!(resolve(None, &hdr, &st).unwrap().repo(), Some("web"));
        assert!(resolve(None, &hdr, &st).unwrap().defaulted());
        // An unknown header repo falls through to the cwd.
        let c = Caller::from_headers(
            Some("review-clients"),
            Some("%2Fhome%2Fu%2Fsrc%2Fapi%2Fcrates"),
        );
        assert_eq!(c.cwd.as_deref(), Some("/home/u/src/api/crates"));
        assert_eq!(resolve(None, &c, &st).unwrap().repo(), Some("api"));
        // Another machine's path: matched by a component.
        let m = Caller {
            repo: None,
            cwd: Some("/Users/u/Projects-titan/akurai-index/.worktrees/x".into()),
            agent: None,
        };
        assert_eq!(resolve(None, &m, &st).unwrap().repo(), Some("akurai-index"));
        // A cwd argument wins over the headers.
        let a = hdr.with_args(&json!({"cwd": "/home/u/src/api"}));
        assert_eq!(resolve(None, &a, &st).unwrap().repo(), Some("api"));
        // Without /repos the explicit name is passed through unchecked.
        assert!(resolve(Some("zzz"), &none, &RepoState::default()).is_ok());
    }

    #[test]
    fn suggests_near_names() {
        assert_eq!(
            nearest(["api", "web", "akurai-index"], "akurai-idx", 3),
            ["akurai-index"]
        );
        assert_eq!(nearest(["api", "web"], "zzzzzzzz", 3), Vec::<String>::new());
        assert!(unknown_repo("apo", &state()).contains("repo=\"*\" searches all"));
        assert_eq!(eta(45), "45s");
        assert_eq!(eta(185), "3m05s");
        assert_eq!(eta(7440), "2h04m");
    }
}
