//! Admin commands for the index host: "muninn enroll" (mirror + hooks + register with indexd),
//! "muninn unenroll" and "muninn status" (readiness, ingest progress with ETA, stale repos,
//! metrics).
use crate::agent::{self, index_get, index_get_text, index_send, server_env};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Working-checkout hook: pushes moved branches to the "index" remote (installed as the
/// checkout's reference-transaction hook).
pub const INDEX_PUSH: &str = include_str!("../../../deploy/hooks/index-push");
/// Mirror hook: tells indexd which branch moved (installed in the bare mirror).
pub const MIRROR_HOOK: &str = include_str!("../../../deploy/hooks/reference-transaction");
/// A line every version of our working-checkout hook carries.
const INDEX_PUSH_MARK: &str = "Muninn: after a local branch update";

pub const USAGE: &str = "usage:
  muninn enroll <path> [--name N] [--no-watch] [--scip|--no-scip] [--force]
  muninn unenroll <name> [--purge] [--unhook]
  muninn status";

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

/// Mirror names go into paths and URLs: letters, digits, '.', '_' and '-', not starting with
/// '.' or '-'.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 100
        && !n.starts_with(['.', '-'])
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn repos_dir() -> PathBuf {
    server_env("MUNINN_REPOS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{}/.local/share/muninn/repos", home())))
}

pub fn hooks_dir() -> PathBuf {
    server_env("MUNINN_HOOKS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{}/.local/share/muninn/hooks", home())))
}

/// dir/name with content, written (mode 755) only when missing; an installed copy wins.
fn ensure_hook_file(dir: &Path, name: &str, content: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    if !p.exists() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        std::fs::write(&p, content).map_err(|e| format!("{}: {e}", p.display()))?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(p)
}

/// What is at a hook path now.
#[derive(Debug, PartialEq)]
pub enum HookState {
    Missing,
    /// A symlink to the shared hook, or a copy of it.
    Ours,
    /// Somebody else's hook.
    Foreign,
}

pub fn hook_state(link: &Path, target: &Path) -> HookState {
    if link.symlink_metadata().is_err() {
        return HookState::Missing;
    }
    if std::fs::read_link(link).is_ok_and(|t| t == target) {
        return HookState::Ours;
    }
    match std::fs::read_to_string(link) {
        Ok(s) if s.contains(INDEX_PUSH_MARK) => HookState::Ours,
        _ => HookState::Foreign,
    }
}

/// Points link at target. Somebody else's hook is kept as NAME.pre-muninn with force, else
/// refused.
fn link_hook(link: &Path, target: &Path, force: bool) -> Result<(), String> {
    let exact = std::fs::read_link(link).is_ok_and(|t| t == target);
    match hook_state(link, target) {
        HookState::Ours if exact => return Ok(()),
        HookState::Ours => {
            std::fs::remove_file(link).map_err(|e| format!("{}: {e}", link.display()))?;
        }
        HookState::Foreign if !force => {
            return Err(format!(
                "{} exists and is not Muninn's hook; chain it by hand (call {} from it) or pass --force to move it aside",
                link.display(),
                target.display()
            ));
        }
        HookState::Foreign => {
            let keep = link.with_extension("pre-muninn");
            std::fs::rename(link, &keep).map_err(|e| format!("{}: {e}", link.display()))?;
        }
        HookState::Missing => {}
    }
    if let Some(d) = link.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::os::unix::fs::symlink(target, link).map_err(|e| format!("{}: {e}", link.display()))
}

/// The hooks directory of a checkout (core.hooksPath when set).
fn checkout_hooks(top: &Path) -> Result<PathBuf, String> {
    if let Ok(p) = git(top, &["config", "--get", "core.hooksPath"])
        && !p.is_empty()
    {
        let p = match p.strip_prefix("~/") {
            Some(rest) => PathBuf::from(home()).join(rest),
            None => PathBuf::from(p),
        };
        return Ok(if p.is_absolute() { p } else { top.join(p) });
    }
    git(
        top,
        &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
    )
    .map(PathBuf::from)
}

/// The local half of an enrollment.
#[derive(Debug)]
pub struct Local {
    pub name: String,
    pub top: PathBuf,
    pub mirror: PathBuf,
    pub created: bool,
    pub hook: PathBuf,
    pub notes: Vec<String>,
}

/// Creates the bare mirror (git clone --bare) when missing, gives it the indexd hook, adds the
/// "index" remote to the checkout and installs the push hook there. Idempotent.
pub fn setup_local(
    path: &Path,
    name: Option<&str>,
    repos: &Path,
    hooks: &Path,
    force: bool,
) -> Result<Local, String> {
    let top = PathBuf::from(
        git(path, &["rev-parse", "--show-toplevel"])
            .map_err(|_| format!("{} is not inside a git working tree", path.display()))?,
    );
    let common = git(
        &top,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let name = match name {
        Some(n) => n.to_string(),
        None => agent::repo_name_from(None, &common, &top.display().to_string()),
    };
    if !valid_name(&name) {
        return Err(format!(
            "repo name {name:?} is not usable (letters, digits, . _ -); pass --name"
        ));
    }
    let mut notes = Vec::new();
    std::fs::create_dir_all(repos).map_err(|e| format!("{}: {e}", repos.display()))?;
    let mirror = repos.join(format!("{name}.git"));
    let created = !mirror.exists();
    let mstr = mirror.display().to_string();
    if created {
        git(
            repos,
            &["clone", "--bare", "-q", &top.display().to_string(), &mstr],
        )?;
        notes.push(format!("created mirror {mstr}"));
    }
    // The mirror's hook posts every ref update to indexd.
    let mhook = mirror.join("hooks/reference-transaction");
    if mhook.symlink_metadata().is_err() {
        let shared = ensure_hook_file(hooks, "reference-transaction", MIRROR_HOOK)?;
        link_hook(&mhook, &shared, false)?;
        notes.push(format!("mirror hook -> {}", shared.display()));
    }
    // The checkout pushes to the mirror on every branch update.
    match git(&top, &["remote", "get-url", "index"]) {
        Ok(u) if u == mstr => {}
        Ok(_) => {
            git(&top, &["remote", "set-url", "index", &mstr])?;
            notes.push("remote index re-pointed at the mirror".into());
        }
        Err(_) => {
            git(&top, &["remote", "add", "index", &mstr])?;
            notes.push("remote index added".into());
        }
    }
    let shared = ensure_hook_file(hooks, "index-push", INDEX_PUSH)?;
    let hook = checkout_hooks(&top)?.join("reference-transaction");
    link_hook(&hook, &shared, force)?;
    if !created && let Ok(b) = git(&top, &["symbolic-ref", "-q", "--short", "HEAD"]) {
        let spec = format!("refs/heads/{b}:refs/heads/{b}");
        match git(&top, &["push", "-q", "-f", "index", &spec]) {
            Ok(_) => notes.push(format!("pushed {b} to the mirror")),
            Err(e) => notes.push(format!("could not push {b} to the mirror: {e}")),
        }
    }
    Ok(Local {
        name,
        top,
        mirror,
        created,
        hook,
        notes,
    })
}

/// The body of POST /repos.
pub fn register_body(l: &Local, watch: bool, scip: Option<bool>) -> Value {
    let mut b = json!({"name": l.name, "mirror": l.mirror.display().to_string(),
        "worktree": if watch { json!(l.top.display().to_string()) } else { Value::Null }});
    if let Some(s) = scip {
        b["scip"] = json!(s);
    }
    b
}

fn is_local_url(u: &str) -> bool {
    ["//127.", "//localhost", "//[::1]"]
        .iter()
        .any(|h| u.contains(h))
}

fn enroll(a: &[String], json_out: bool) -> Result<Value, String> {
    let mut path = None;
    let mut name = None;
    let (mut watch, mut force, mut scip) = (true, false, None);
    let mut it = a.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--name" => name = Some(it.next().ok_or("--name needs a value")?.clone()),
            "--no-watch" => watch = false,
            "--force" => force = true,
            "--scip" => scip = Some(true),
            "--no-scip" => scip = Some(false),
            f if f.starts_with('-') => return Err(format!("unknown flag {f}\n{USAGE}")),
            p if path.is_none() => path = Some(p.to_string()),
            _ => return Err(USAGE.into()),
        }
    }
    let path = PathBuf::from(path.ok_or(USAGE)?);
    let path = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let url = crate::base_url();
    if !is_local_url(&url) {
        eprintln!(
            "muninn: note: indexd is {url}; enroll creates the mirror on this machine, so run it on the index host"
        );
    }
    let l = setup_local(&path, name.as_deref(), &repos_dir(), &hooks_dir(), force)?;
    let body = register_body(&l, watch, scip);
    let reg = index_send("POST", "/repos", Some(&body)).map_err(|e| {
        let hint = if e.contains("404") || e.contains("405") {
            format!(
                "; this indexd has no POST /repos yet: add {} to MUNINN_INDEX_ONLY and run backfill.sh {}",
                l.name, l.name
            )
        } else {
            String::new()
        };
        format!("mirror and hooks are set up, but registering failed: {e}{hint}")
    })?;
    if !json_out {
        println!("enrolled {} ({})", l.name, l.top.display());
        println!("  mirror  {}", l.mirror.display());
        println!("  hook    {}", l.hook.display());
        for n in &l.notes {
            println!("  {n}");
        }
        println!(
            "  watch   {}",
            if watch {
                "yes (uncommitted edits are indexed)"
            } else {
                "no"
            }
        );
        println!("  indexd  {reg}");
        println!("progress: muninn status");
    }
    Ok(
        json!({"name": l.name, "worktree": l.top.display().to_string(),
        "mirror": l.mirror.display().to_string(), "hook": l.hook.display().to_string(),
        "created_mirror": l.created, "notes": l.notes, "indexd": reg}),
    )
}

/// Removes our push hook and the "index" remote from a checkout (the mirror stays).
fn unhook(top: &Path, mirror: Option<&str>) -> Vec<String> {
    let mut done = Vec::new();
    let shared = hooks_dir().join("index-push");
    if let Ok(h) = checkout_hooks(top).map(|d| d.join("reference-transaction"))
        && hook_state(&h, &shared) == HookState::Ours
        && std::fs::remove_file(&h).is_ok()
    {
        done.push(format!("removed {}", h.display()));
    }
    if let Ok(u) = git(top, &["remote", "get-url", "index"])
        && mirror.is_none_or(|m| m == u)
        && git(top, &["remote", "remove", "index"]).is_ok()
    {
        done.push("removed remote index".into());
    }
    done
}

fn unenroll(a: &[String], json_out: bool) -> Result<Value, String> {
    let purge = a.iter().any(|x| x == "--purge");
    let unhook_too = a.iter().any(|x| x == "--unhook");
    if let Some(f) = a
        .iter()
        .find(|x| x.starts_with("--") && !matches!(x.as_str(), "--purge" | "--unhook"))
    {
        return Err(format!("unknown flag {f}\n{USAGE}"));
    }
    let name = a
        .iter()
        .find(|x| !x.starts_with("--"))
        .ok_or(USAGE)?
        .clone();
    if !valid_name(&name) {
        return Err(format!("bad repo name {name:?}"));
    }
    // The worktree is only known to indexd; read it before the repo is disabled.
    let known = index_get("/repos").ok().and_then(|v| {
        v["repos"]
            .as_array()?
            .iter()
            .find(|r| r["name"] == name.as_str())
            .cloned()
    });
    let path = format!("/repos/{name}{}", if purge { "?purge=1" } else { "" });
    let res = index_send("DELETE", &path, None)?;
    let mut notes = Vec::new();
    if unhook_too {
        match known.as_ref().and_then(|r| r["worktree"].as_str()) {
            Some(w) if Path::new(w).is_dir() => {
                notes = unhook(
                    Path::new(w),
                    known.as_ref().and_then(|r| r["mirror"].as_str()),
                );
            }
            Some(w) => notes.push(format!(
                "worktree {w} is not on this machine; hook left in place"
            )),
            None => notes.push("indexd knows no worktree for it; no hook removed".into()),
        }
    }
    if !json_out {
        println!(
            "unenrolled {name}{}: {res}",
            if purge {
                " (index data purged)"
            } else {
                " (index data kept; enroll again to resume)"
            }
        );
        for n in &notes {
            println!("  {n}");
        }
    }
    Ok(json!({"name": name, "purged": purge, "indexd": res, "notes": notes}))
}

/// "45s", "3m05s", "2h04m".
pub fn eta(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// Prometheus text to (family, sum over series, series count), histogram buckets left out.
pub fn metric_sums(text: &str) -> Vec<(String, f64, usize)> {
    let mut m: std::collections::BTreeMap<String, (f64, usize)> = Default::default();
    for l in text.lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((series, val)) = l.rsplit_once(' ') else {
            continue;
        };
        // A sample may carry a timestamp after the value.
        let (series, val) = match series.rsplit_once(' ') {
            Some((s, v)) if !series.ends_with('}') && val.chars().all(|c| c.is_ascii_digit()) => {
                (s, v)
            }
            _ => (series, val),
        };
        let fam = series.split('{').next().unwrap_or(series).trim();
        if fam.ends_with("_bucket") {
            continue;
        }
        let Ok(v) = val.parse::<f64>() else { continue };
        let e = m.entry(fam.to_string()).or_default();
        e.0 += v;
        e.1 += 1;
    }
    m.into_iter().map(|(k, (s, n))| (k, s, n)).collect()
}

/// The ingest line of "muninn status" from /readyz (current and older shapes).
pub fn ingest_line(z: &Value) -> String {
    let i = &z["ingest"];
    let (repo, branch, done, total) = if i["active"].is_object() {
        let a = &i["active"];
        (
            a["repo"].as_str(),
            a["branch"].as_str(),
            a["done"].as_u64(),
            a["total"].as_u64(),
        )
    } else {
        (
            i["active_repo"].as_str(),
            None,
            i["files_done"].as_u64(),
            i["files_total"].as_u64(),
        )
    };
    let mut out = match repo {
        Some(r) => format!(
            "indexing {r}{} {}/{} files",
            branch.map(|b| format!("@{b}")).unwrap_or_default(),
            done.unwrap_or(0),
            total.unwrap_or(0)
        ),
        None => "idle".into(),
    };
    if let Some(f) = i["files_per_min"].as_f64().filter(|f| *f > 0.0) {
        out += &format!(", {f:.0} files/min");
    }
    if let Some(e) = i["eta_s"].as_u64() {
        out += &format!(", ETA {}", eta(e));
    }
    let q: Vec<String> = i["queue"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| {
            format!(
                "{}{}",
                x["repo"].as_str().unwrap_or("?"),
                x["branch"]
                    .as_str()
                    .map(|b| format!("@{b}"))
                    .unwrap_or_default()
            )
        })
        .collect();
    if !q.is_empty() {
        let shown: Vec<&str> = q.iter().take(8).map(String::as_str).collect();
        out += &format!(
            "; queue {}: {}{}",
            q.len(),
            shown.join(", "),
            if q.len() > 8 { ", ..." } else { "" }
        );
    }
    out
}

fn status(json_out: bool) -> Result<Value, String> {
    let readyz = index_get_text("/readyz").map(|(st, b)| {
        (
            st,
            serde_json::from_str::<Value>(&b).unwrap_or(json!({"body": b})),
        )
    });
    let repos = index_get("/repos");
    let metrics = index_get_text("/metrics")
        .ok()
        .filter(|(st, _)| *st == 200)
        .map(|(_, b)| metric_sums(&b));
    let mut out = json!({"indexd": crate::base_url()});
    let mut lines = Vec::new();
    match &readyz {
        Ok((st, z)) => {
            lines.push(format!(
                "indexd {}: {} ({}/{} repos loaded)",
                crate::base_url(),
                if *st == 200 { "ready" } else { "not ready" },
                z["loaded"],
                z["to_load"]
            ));
            lines.push(format!("ingest: {}", ingest_line(z)));
            if let Some(n) = z["embed_pending"].as_u64() {
                lines.push(format!("embeddings pending: {n}"));
            }
            if let Some(m) = z["missing"].as_array().filter(|m| !m.is_empty()) {
                lines.push(format!(
                    "missing (allowed but not indexed): {}",
                    Value::Array(m.clone())
                ));
            }
            out["readyz"] = z.clone();
        }
        Err(e) => lines.push(format!("indexd unreachable: {e}")),
    }
    match &repos {
        Ok(v) => {
            let list = v["repos"].as_array().cloned().unwrap_or_default();
            let disabled = list.iter().filter(|r| r["enabled"] == false).count();
            let watched = list.iter().filter(|r| r["worktree"].is_string()).count();
            let mut stale = Vec::new();
            for r in &list {
                for b in r["branches"].as_array().into_iter().flatten() {
                    if b["stale"] == true {
                        stale.push(format!(
                            "{}@{}",
                            r["name"].as_str().unwrap_or("?"),
                            b["name"].as_str().unwrap_or("?")
                        ));
                    }
                }
            }
            lines.push(format!(
                "repos: {} ({disabled} disabled, {watched} watched); stale: {}",
                list.len(),
                if stale.is_empty() {
                    "none".to_string()
                } else {
                    stale.join(", ")
                }
            ));
            out["repos"] = v.clone();
        }
        Err(e) => lines.push(format!("repos: {e}")),
    }
    match &metrics {
        Some(ms) if !ms.is_empty() => {
            lines.push("metrics:".into());
            let mut m = serde_json::Map::new();
            for (i, (k, s, n)) in ms.iter().enumerate() {
                m.insert(k.clone(), json!(s));
                if i < 25 {
                    let val = if s.fract() == 0.0 {
                        format!("{s:.0}")
                    } else {
                        format!("{s:.3}")
                    };
                    let series = if *n > 1 {
                        format!(" ({n} series)")
                    } else {
                        String::new()
                    };
                    lines.push(format!("  {k} = {val}{series}"));
                }
            }
            out["metrics"] = Value::Object(m);
        }
        _ => lines.push("metrics: /metrics not available".into()),
    }
    if !json_out {
        for l in &lines {
            println!("{l}");
        }
    }
    out["ok"] = json!(matches!(&readyz, Ok((200, _))));
    Ok(out)
}

/// Runs an admin command; like agent::run, returns the JSON to print with --json.
pub fn run(cmd: &str, a: &[String], json_out: bool) -> Result<Value, String> {
    match cmd {
        "enroll" => enroll(a, json_out),
        "unenroll" => unenroll(a, json_out),
        "status" => status(json_out),
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let s = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            s.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&s.stderr)
        );
    }

    #[test]
    fn names_eta_and_metrics() {
        assert!(valid_name("eigind-notes") && valid_name("AkurAI-CRM") && valid_name("a.b_c"));
        assert!(!valid_name("") && !valid_name("-x") && !valid_name(".x"));
        assert!(!valid_name("a/b") && !valid_name("a b"));
        assert_eq!(eta(59), "59s");
        assert_eq!(eta(61), "1m01s");
        let m = metric_sums(
            "# HELP x\nmuninn_chunks{repo=\"a\"} 10\nmuninn_chunks{repo=\"b\"} 5\nmuninn_search_seconds_bucket{le=\"1\"} 3\nmuninn_up 1 1700000000000\n",
        );
        assert_eq!(
            m,
            [
                ("muninn_chunks".to_string(), 15.0, 2),
                ("muninn_up".to_string(), 1.0, 1)
            ]
        );
    }

    #[test]
    fn ingest_line_reads_both_readyz_shapes() {
        let z = json!({"ingest": {"active": {"repo": "api", "branch": "main", "done": 10, "total": 40},
            "queue": [{"repo": "web", "branch": "main"}], "files_per_min": 220.4, "eta_s": 8}});
        assert_eq!(
            ingest_line(&z),
            "indexing api@main 10/40 files, 220 files/min, ETA 8s; queue 1: web@main"
        );
        let old = json!({"ingest": {"active_repo": "x", "files_done": 1, "files_total": 2}});
        assert_eq!(ingest_line(&old), "indexing x 1/2 files");
        assert_eq!(
            ingest_line(&json!({"ingest": {"active": null, "queue": []}})),
            "idle"
        );
    }

    #[test]
    fn setup_local_creates_mirror_remote_and_hooks() {
        let root = std::env::temp_dir().join(format!("muninn-enroll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("Projects/demo");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("a.txt"), "x\n").unwrap();
        sh(&work, &["init", "-q", "-b", "main"]);
        sh(&work, &["add", "."]);
        sh(
            &work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "x",
            ],
        );
        let (repos, hooks) = (root.join("repos"), root.join("hooks"));
        // A no-op mirror hook, so the test's pushes never reach a real indexd.
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("reference-transaction"), "#!/bin/sh\nexit 0\n").unwrap();
        let l = setup_local(&work.join("."), None, &repos, &hooks, false).unwrap();
        assert_eq!(l.name, "demo");
        assert!(l.created && repos.join("demo.git/HEAD").exists());
        assert_eq!(
            std::fs::read_link(repos.join("demo.git/hooks/reference-transaction")).unwrap(),
            hooks.join("reference-transaction")
        );
        assert_eq!(
            std::fs::read_link(&l.hook).unwrap(),
            hooks.join("index-push")
        );
        assert!(
            std::fs::read_to_string(hooks.join("index-push"))
                .unwrap()
                .contains(INDEX_PUSH_MARK)
        );
        assert_eq!(
            git(&work, &["remote", "get-url", "index"]).unwrap(),
            repos.join("demo.git").display().to_string()
        );
        let b = register_body(&l, false, Some(true));
        assert_eq!(b["worktree"], Value::Null);
        assert_eq!(b["scip"], true);
        // Again: idempotent, and the existing mirror gets the current branch pushed.
        let again = setup_local(&work, None, &repos, &hooks, false).unwrap();
        assert!(
            !again.created && again.notes.iter().any(|n| n == "pushed main to the mirror"),
            "{:?}",
            again.notes
        );
        // A foreign hook is refused unless forced, then kept aside.
        std::fs::remove_file(&l.hook).unwrap();
        std::fs::write(&l.hook, "#!/bin/sh\necho mine\n").unwrap();
        let e = setup_local(&work, Some("demo"), &repos, &hooks, false).unwrap_err();
        assert!(e.contains("not Muninn's hook"), "{e}");
        setup_local(&work, Some("demo"), &repos, &hooks, true).unwrap();
        assert!(l.hook.with_extension("pre-muninn").exists());
        assert!(setup_local(&root, None, &repos, &hooks, false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
