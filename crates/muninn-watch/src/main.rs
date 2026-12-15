//! muninn-watch: keeps the muninn live overlay in step with working trees, so uncommitted edits
//! are searchable within about a second. For each watched checkout it runs `git status` (honours
//! .gitignore) when something may have changed and posts a full snapshot of the edited files to
//! indexd `/live` whenever the set or a file's mtime/size changes.
//!
//! Which checkouts: every enabled repo with a `worktree` in indexd's `GET /repos` (re-read every
//! minute, so `muninn enroll` needs no restart here), plus `MUNINN_WATCH=repo=/path,...` (wins on
//! a name clash, and works against an indexd without the repo registry).
//!
//! When: inotify on the directories that hold tracked files wakes a repo at once (Linux); every
//! repo is also ticked, each second while it changed in the last five minutes and every 15 s
//! otherwise, with a cheap mtime pre-check deciding whether `git status` is needed (see sched.rs).
//!
//! Resync: the overlay lives in indexd's memory, so after an indexd restart every repo's snapshot
//! is posted again. A restart shows as a new `epoch` (or `started_at`) in `/readyz`, polled every 10 s;
//! without that field, as /readyz coming back after failing or its `pushes` counter going down, plus
//! a full resync every 10 minutes.
//! Env: MUNINN_INDEXD_URL, MUNINN_INDEXD_TOKEN, MUNINN_WATCH (optional).

mod notify;
mod sched;

use notify::Inotify;
use sched::Sched;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime},
};

const MAX_BYTES: u64 = 1 << 20;
const LIST_REFRESH: Duration = Duration::from_secs(60);
const READY_EVERY: Duration = Duration::from_secs(10);
/// Directory sets (for inotify and the pre-check) are recomputed this often.
const DIRS_REFRESH: Duration = Duration::from_secs(300);
/// Without a restart epoch from indexd, everything is re-posted this often.
const FALLBACK_RESYNC: Duration = Duration::from_secs(600);
/// A repo with more directories than this is polled instead of watched.
const MAX_WATCH_DIRS: usize = 8000;
/// Longest single wait, so list refreshes and readyz polls stay on time.
const MAX_WAIT: Duration = Duration::from_secs(1);

type Fingerprint = BTreeMap<String, Option<(SystemTime, u64)>>;

/// Paths git reports changed against HEAD: modified, added, untracked or deleted (renames split).
fn dirty(dir: &str) -> Option<Vec<String>> {
    let out = Command::new("git")
        .args([
            "-C",
            dir,
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])
        .output()
        .ok()?;
    out.status.success().then(|| {
        out.stdout
            .split(|b| *b == 0)
            .filter(|r| r.len() > 3)
            .map(|r| String::from_utf8_lossy(&r[3..]).into_owned())
            .collect()
    })
}

fn fingerprint(dir: &str, paths: &[String]) -> Fingerprint {
    paths
        .iter()
        .map(|p| {
            let m = std::fs::metadata(format!("{dir}/{p}"))
                .ok()
                .filter(|m| m.is_file());
            (
                p.clone(),
                m.map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len())),
            )
        })
        .collect()
}

/// path -> text, or null when deleted. Large and non-UTF-8 files are left out (and so reverted).
fn snapshot(dir: &str, fp: &Fingerprint) -> serde_json::Map<String, Value> {
    let mut files = serde_json::Map::new();
    for (p, meta) in fp {
        match meta {
            None => {
                files.insert(p.clone(), Value::Null);
            }
            Some((_, len)) if *len <= MAX_BYTES => {
                if let Ok(t) = std::fs::read_to_string(format!("{dir}/{p}")) {
                    files.insert(p.clone(), Value::String(t));
                }
            }
            Some(_) => {}
        }
    }
    files
}

fn git_text(dir: &str, args: &[&str]) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The work tree root and every directory above a tracked file, at most MAX_WATCH_DIRS + 1
/// (more means "too many": the caller polls that repo).
fn tracked_dirs(dir: &str) -> Vec<PathBuf> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    set.insert(String::new());
    if let Some(out) = git_text(dir, &["ls-files", "-z"]) {
        'files: for p in out.split('\0').filter(|p| !p.is_empty()) {
            let mut d = p;
            while let Some((parent, _)) = d.rsplit_once('/') {
                if !set.insert(parent.to_string()) {
                    continue 'files;
                }
                if set.len() > MAX_WATCH_DIRS {
                    break 'files;
                }
                d = parent;
            }
        }
    }
    set.into_iter()
        .map(|d| {
            if d.is_empty() {
                PathBuf::from(dir)
            } else {
                Path::new(dir).join(d)
            }
        })
        .collect()
}

fn hash_meta(h: &mut impl Hasher, p: &Path) {
    match std::fs::metadata(p) {
        Ok(m) => {
            m.modified().ok().hash(h);
            m.len().hash(h);
        }
        Err(_) => 0u8.hash(h),
    }
}

struct Repo {
    name: String,
    dir: String,
    git_dir: Option<PathBuf>,
    dirs: Vec<PathBuf>,
    dirs_at: Instant,
    /// directory -> inotify watch descriptor; empty when the repo is polled.
    watches: HashMap<PathBuf, i32>,
    sched: Sched,
    fp: Fingerprint,
    /// A snapshot was accepted by indexd since start or the last resync request.
    sent: bool,
}

impl Repo {
    fn new(name: &str, dir: &str) -> Self {
        Self {
            name: name.into(),
            dir: dir.into(),
            git_dir: git_text(dir, &["rev-parse", "--absolute-git-dir"])
                .map(|s| PathBuf::from(s.trim())),
            dirs: tracked_dirs(dir),
            dirs_at: Instant::now(),
            watches: HashMap::new(),
            sched: Sched::default(),
            fp: Fingerprint::new(),
            sent: false,
        }
    }

    fn watched(&self) -> bool {
        !self.watches.is_empty()
    }

    /// The pre-check: mtime and size of the git index and HEAD, the dirty files, and (when not
    /// watched by inotify) the directories holding tracked files.
    fn stamp(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(g) = &self.git_dir {
            hash_meta(&mut h, &g.join("index"));
            hash_meta(&mut h, &g.join("HEAD"));
        }
        for p in self.fp.keys() {
            hash_meta(&mut h, &Path::new(&self.dir).join(p));
        }
        if !self.watched() {
            for d in self.dirs.iter().take(MAX_WATCH_DIRS) {
                hash_meta(&mut h, d);
            }
        }
        h.finish()
    }

    /// (Re)installs inotify watches for the current directory set; on failure (too many
    /// directories, the user's watch limit) the repo is polled instead.
    fn watch(&mut self, ino: Option<&Inotify>, wd_repo: &mut HashMap<i32, String>) {
        let Some(ino) = ino else { return };
        if self.dirs.len() > MAX_WATCH_DIRS {
            self.unwatch(Some(ino), wd_repo);
            eprintln!(
                "{}",
                json!({"event": "polling", "repo": self.name, "reason": format!("more than {MAX_WATCH_DIRS} directories")})
            );
            return;
        }
        let want: BTreeSet<&PathBuf> = self.dirs.iter().collect();
        let gone: Vec<PathBuf> = self
            .watches
            .keys()
            .filter(|d| !want.contains(d))
            .cloned()
            .collect();
        for d in gone {
            if let Some(wd) = self.watches.remove(&d) {
                ino.remove(wd);
                wd_repo.remove(&wd);
            }
        }
        let mut failed = None;
        for d in &self.dirs {
            if self.watches.contains_key(d) {
                continue;
            }
            match ino.add(d) {
                Ok(wd) => {
                    self.watches.insert(d.clone(), wd);
                    wd_repo.insert(wd, self.name.clone());
                }
                // Gone since ls-files: fine, the next refresh drops it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            eprintln!(
                "{}",
                json!({"event": "polling", "repo": self.name, "reason": format!("inotify: {e}")})
            );
            self.unwatch(Some(ino), wd_repo);
        }
    }

    fn unwatch(&mut self, ino: Option<&Inotify>, wd_repo: &mut HashMap<i32, String>) {
        for (_, wd) in self.watches.drain() {
            if let Some(i) = ino {
                i.remove(wd);
            }
            wd_repo.remove(&wd);
        }
    }
}

/// MUNINN_WATCH="repo=/path,...".
fn env_repos(s: &str) -> Vec<(String, String)> {
    s.split(',')
        .filter_map(|s| {
            s.split_once('=')
                .map(|(r, d)| (r.trim().to_string(), d.trim().to_string()))
        })
        .filter(|(r, d)| !r.is_empty() && !d.is_empty())
        .collect()
}

/// (name, worktree) of the enabled repos with a worktree in a /repos reply.
fn indexd_repos(v: &Value) -> Vec<(String, String)> {
    v["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["enabled"].as_bool() != Some(false))
        .filter_map(|r| {
            let name = r["name"].as_str()?;
            let wt = r["worktree"].as_str().filter(|w| !w.is_empty())?;
            Some((name.to_string(), wt.to_string()))
        })
        .collect()
}

/// The watch list: indexd's worktrees (None when /repos failed: keep `current`'s indexd part),
/// overridden by MUNINN_WATCH entries of the same name. Sorted by name.
fn merge_lists(
    api: Option<Vec<(String, String)>>,
    env: &[(String, String)],
    current: &[(String, String)],
) -> Vec<(String, String)> {
    let mut m: BTreeMap<String, String> = api
        .unwrap_or_else(|| current.to_vec())
        .into_iter()
        .collect();
    for (r, d) in env {
        m.insert(r.clone(), d.clone());
    }
    m.into_iter().collect()
}

/// Detects indexd restarts from /readyz replies (None: unreachable).
#[derive(Default)]
struct Epoch {
    id: Option<String>,
    pushes: Option<u64>,
    down: bool,
    seen: bool,
}

impl Epoch {
    /// True when this reply means indexd restarted since the last one.
    fn observe(&mut self, z: Option<&Value>) -> bool {
        let Some(z) = z else {
            self.down = self.seen;
            return false;
        };
        let id = ["epoch", "started_at", "start_ms"]
            .iter()
            .find_map(|k| match &z[*k] {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
        let pushes = z["pushes"].as_u64();
        let restarted = self.seen
            && match (&self.id, &id) {
                (Some(a), Some(b)) => a != b,
                _ => self.down || matches!((self.pushes, pushes), (Some(a), Some(b)) if b < a),
            };
        self.id = id;
        self.pushes = pushes;
        self.down = false;
        self.seen = true;
        restarted
    }

    fn has_id(&self) -> bool {
        self.id.is_some()
    }
}

struct Indexd {
    url: String,
    token: String,
    agent: ureq::Agent,
}

impl Indexd {
    fn get(&self, path: &str, auth: bool) -> Result<Value, String> {
        let mut req = self.agent.get(&format!("{}{path}", self.url));
        if auth {
            req = req.header("Authorization", &format!("Bearer {}", self.token));
        }
        let mut r = req.call().map_err(|e| e.to_string())?;
        let st = r.status().as_u16();
        let body = r.body_mut().read_to_string().map_err(|e| e.to_string())?;
        // /readyz answers 503 while loading; its body still carries the epoch.
        if st >= 400 && !(path == "/readyz" && st == 503) {
            return Err(format!("{path}: HTTP {st}"));
        }
        serde_json::from_str(&body).map_err(|e| format!("{path}: {e}"))
    }

    fn post_live(&self, body: &Value) -> Result<String, String> {
        let mut r = self
            .agent
            .post(&format!("{}/live", self.url))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| e.to_string())?;
        let st = r.status().as_u16();
        let text = r.body_mut().read_to_string().map_err(|e| e.to_string())?;
        if st >= 400 {
            return Err(format!("/live: HTTP {st}: {text}"));
        }
        Ok(text)
    }
}

/// Looks at one due repo: pre-check, maybe git status, maybe post.
fn check(r: &mut Repo, ix: &Indexd, now: Instant) {
    let watched = r.watched();
    let stamp = r.stamp();
    r.sched.last_tick = Some(now);
    if !r.sched.needs_status(now, stamp, watched) {
        return;
    }
    r.sched.event_at = None;
    r.sched.last_status = Some(now);
    let Some(paths) = dirty(&r.dir) else {
        r.sched.stamp = stamp;
        return;
    };
    let fp = fingerprint(&r.dir, &paths);
    let changed = fp != r.fp;
    if changed || r.sched.resync || !r.sent {
        let body = json!({"repo": r.name, "files": snapshot(&r.dir, &fp), "full": true});
        match ix.post_live(&body) {
            Ok(res) => {
                if changed {
                    eprintln!(
                        "{}",
                        json!({"event": "live", "repo": r.name, "dirty": fp.len(), "result": res})
                    );
                    r.sched.last_change = Some(now);
                }
                r.fp = fp;
                r.sent = true;
                r.sched.resync = false;
            }
            Err(e) => {
                eprintln!("{}", json!({"event": "error", "repo": r.name, "error": e}));
                // Retry at the next tick: the stamp is left stale on purpose.
                r.sched.resync = true;
                r.sched.stamp = 0;
                return;
            }
        }
    }
    // After the status (which may refresh the index file) and with the new dirty set.
    r.sched.stamp = r.stamp();
}

fn main() {
    let url = std::env::var("MUNINN_INDEXD_URL").unwrap_or_else(|_| "http://127.0.0.1:7410".into());
    let token = std::env::var("MUNINN_INDEXD_TOKEN").expect("MUNINN_INDEXD_TOKEN");
    let env_list = env_repos(&std::env::var("MUNINN_WATCH").unwrap_or_default());
    let ix = Indexd {
        url,
        token,
        agent: ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(3)))
            .http_status_as_error(false)
            .build()
            .into(),
    };
    let ino = Inotify::new();
    if ino.is_none() {
        eprintln!(
            "{}",
            json!({"event": "polling", "reason": "inotify unavailable"})
        );
    }
    let mut repos: Vec<Repo> = Vec::new();
    let mut wd_repo: HashMap<i32, String> = HashMap::new();
    let mut list: Vec<(String, String)> = Vec::new();
    let mut epoch = Epoch::default();
    let start = Instant::now();
    let (mut next_list, mut next_ready, mut next_fallback) =
        (start, start, start + FALLBACK_RESYNC);
    loop {
        let now = Instant::now();
        if now >= next_list {
            next_list = now + LIST_REFRESH;
            let api = match ix.get("/repos", true) {
                Ok(v) => Some(indexd_repos(&v)),
                Err(e) => {
                    eprintln!("{}", json!({"event": "repos_unavailable", "error": e}));
                    None
                }
            };
            let want = merge_lists(api, &env_list, &list);
            let changed = want != list;
            if changed {
                eprintln!("{}", json!({"event": "watching", "repos": want}));
                repos.retain_mut(|r| {
                    let keep = want.iter().any(|(n, d)| *n == r.name && *d == r.dir);
                    if !keep {
                        r.unwatch(ino.as_ref(), &mut wd_repo);
                    }
                    keep
                });
            }
            for (n, d) in &want {
                if repos.iter().any(|r| r.name == *n) {
                    continue;
                }
                if !Path::new(d).is_dir() {
                    if changed {
                        eprintln!(
                            "{}",
                            json!({"event": "missing_worktree", "repo": n, "dir": d})
                        );
                    }
                    continue;
                }
                let mut r = Repo::new(n, d);
                r.watch(ino.as_ref(), &mut wd_repo);
                repos.push(r);
            }
            list = want;
            for r in repos.iter_mut() {
                if r.dirs_at.elapsed() >= DIRS_REFRESH {
                    r.dirs = tracked_dirs(&r.dir);
                    r.dirs_at = Instant::now();
                    r.watch(ino.as_ref(), &mut wd_repo);
                }
            }
        }
        if now >= next_ready {
            next_ready = now + READY_EVERY;
            let z = ix.get("/readyz", false).ok();
            let fallback = !epoch.has_id() && now >= next_fallback;
            if epoch.observe(z.as_ref()) || fallback {
                if !fallback {
                    eprintln!(
                        "{}",
                        json!({"event": "resync", "reason": "indexd restarted"})
                    );
                }
                next_fallback = now + FALLBACK_RESYNC;
                for r in repos.iter_mut() {
                    r.sched.resync = true;
                }
            }
        }
        let wake = repos
            .iter()
            .map(|r| r.sched.due_at(now))
            .min()
            .unwrap_or(now + MAX_WAIT)
            .min(next_list)
            .min(next_ready);
        let timeout = wake.saturating_duration_since(now).min(MAX_WAIT);
        let (wds, overflow) = match &ino {
            Some(i) => i.wait(timeout),
            None => {
                std::thread::sleep(timeout);
                (Vec::new(), false)
            }
        };
        let now = Instant::now();
        for r in repos.iter_mut() {
            if overflow || wds.iter().any(|w| wd_repo.get(w) == Some(&r.name)) {
                r.sched.event(now);
            }
        }
        for r in repos.iter_mut() {
            if r.sched.due(now) {
                check(r, &ix, now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_list_merges_indexd_and_env() {
        let v = json!({"repos": [
            {"name": "api", "worktree": "/src/api", "enabled": true},
            {"name": "off", "worktree": "/src/off", "enabled": false},
            {"name": "bare", "worktree": null},
            {"name": "web", "worktree": "/src/web"}]});
        let api = indexd_repos(&v);
        assert_eq!(
            api,
            [
                ("api".to_string(), "/src/api".to_string()),
                ("web".to_string(), "/src/web".to_string())
            ]
        );
        let env = env_repos("web=/home/me/web, x = /x ,broken");
        let m = merge_lists(Some(api), &env, &[]);
        assert_eq!(
            m,
            [
                ("api".to_string(), "/src/api".to_string()),
                ("web".into(), "/home/me/web".into()),
                ("x".into(), "/x".into())
            ]
        );
        // indexd unreachable: the current list stays.
        assert_eq!(merge_lists(None, &[], &m), m);
    }

    #[test]
    fn restarts_show_as_a_new_epoch_or_a_comeback() {
        let mut e = Epoch::default();
        assert!(!e.observe(Some(&json!({"epoch": 100}))));
        assert!(!e.observe(Some(&json!({"epoch": 100}))));
        assert!(e.observe(Some(&json!({"epoch": 200}))));
        assert!(e.has_id());
        // No epoch field: unreachable then back, or the push counter going down.
        let mut f = Epoch::default();
        assert!(!f.observe(Some(&json!({"pushes": 5}))));
        assert!(!f.observe(Some(&json!({"pushes": 6}))));
        assert!(f.observe(Some(&json!({"pushes": 0}))));
        assert!(!f.observe(None));
        assert!(f.observe(Some(&json!({"pushes": 0}))));
        assert!(!f.has_id());
        // Unreachable before the first answer is no restart.
        let mut g = Epoch::default();
        assert!(!g.observe(None));
        assert!(!g.observe(Some(&json!({}))));
    }

    #[test]
    fn tracked_dirs_and_stamp_follow_the_tree() {
        let root = std::env::temp_dir().join(format!("muninn-watch-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("src/deep/a.rs"), "x").unwrap();
        std::fs::write(root.join("README"), "x").unwrap();
        std::fs::write(root.join("target/junk"), "x").unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let git = |a: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(&root)
                    .args(a)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ]);
        let dir = root.display().to_string();
        let d: Vec<String> = tracked_dirs(&dir)
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        assert_eq!(d, ["", "src", "src/deep"]);
        let mut r = Repo::new("t", &dir);
        assert!(r.git_dir.is_some());
        let s0 = r.stamp();
        assert_eq!(dirty(&dir).unwrap(), Vec::<String>::new());
        std::fs::write(root.join("src/new.rs"), "y").unwrap();
        let s1 = r.stamp();
        assert_ne!(s0, s1, "a new file moves its directory's mtime");
        let paths = dirty(&dir).unwrap();
        assert_eq!(paths, ["src/new.rs"]);
        r.fp = fingerprint(&dir, &paths);
        let snap = snapshot(&dir, &r.fp);
        assert_eq!(snap["src/new.rs"], "y");
        let _ = std::fs::remove_dir_all(&root);
    }
}
