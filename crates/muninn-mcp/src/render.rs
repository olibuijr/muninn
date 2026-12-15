//! Compact text renderings of tool results: what an agent reads first (repo:path:start-end symbol
//! plus a numbered snippet, freshness flags, and "next:" lines with the exact follow-up call).
//! Every tool result is this text (`content`); `structuredContent` is only sent when
//! MUNINN_MCP_STRUCTURED=1 (see `handle_with`).
use crate::context::RepoState;
use serde_json::{Value, json};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

/// Snippet lines shown per hit unless the caller asked for context.
pub const SNIPPET_LINES: usize = 8;

/// "next: tool {args} (why)" lines.
pub fn next_lines(next: &Value) -> String {
    next.as_array()
        .into_iter()
        .flatten()
        .map(|h| format!("next: {} {} ({})\n", s(&h["tool"]), h["args"], s(&h["why"])))
        .collect()
}

fn numbered(text: &str, first: i64, max: Option<usize>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let keep = max.unwrap_or(lines.len()).min(lines.len());
    let mut out = String::new();
    for (i, l) in lines[..keep].iter().enumerate() {
        out += &format!("{:>5} | {l}\n", first + i as i64);
    }
    if keep < lines.len() {
        out += &format!("      [{} more line(s)]\n", lines.len() - keep);
    }
    out
}

/// Status lines for the distinct repos named, in order.
fn status_lines<'a>(st: &RepoState, repos: impl IntoIterator<Item = &'a str>) -> String {
    let mut seen = Vec::new();
    let mut out = String::new();
    for r in repos {
        if seen.contains(&r) {
            continue;
        }
        seen.push(r);
        if let Some(l) = st.status_line(r) {
            out += &format!("status: {l}\n");
        }
    }
    out
}

/// code_search: header, one block per hit, repo status, notes and next calls.
pub fn search(v: &Value, st: &RepoState, full_snippets: bool) -> String {
    let hits = v["hits"].as_array().cloned().unwrap_or_default();
    let scope = match v["scope"]["repo"].as_str() {
        Some(r) => format!(" in {r}"),
        None => " in every repo".into(),
    };
    let mut out = format!(
        "code_search {:?}{scope} ({}): {} hit(s)\n",
        s(&v["query"]),
        v["mode"].as_str().unwrap_or("hybrid"),
        hits.len()
    );
    if let Some(note) = v["note"].as_str() {
        out += &format!("note: {note}\n");
    }
    for (i, h) in hits.iter().enumerate() {
        let mut flags = String::new();
        if h["branch"] == "live" {
            flags += " [live: uncommitted edit]";
        } else if h["branch"]
            .as_str()
            .is_some_and(|b| b != "main" && b != "master")
        {
            flags += &format!(" [branch {}]", s(&h["branch"]));
        }
        if h["stale"] == true {
            flags += " [stale]";
        }
        if h["indexing"] == true {
            flags += " [indexing]";
        }
        out += &format!(
            "\n{}. {}:{}:{}-{}  {} {}  score {:.3}{flags}\n",
            i + 1,
            s(&h["repo"]),
            s(&h["path"]),
            n(&h["start_line"]),
            n(&h["end_line"]),
            s(&h["kind"]),
            h["symbol"].as_str().unwrap_or("-"),
            h["score"].as_f64().unwrap_or(0.0)
        );
        let first = h["snippet_start"]
            .as_i64()
            .unwrap_or_else(|| n(&h["start_line"]));
        out += &numbered(
            s(&h["snippet"]),
            first,
            (!full_snippets).then_some(SNIPPET_LINES),
        );
    }
    let busy: Vec<&str> = v["busy_repos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b.as_str())
        .collect();
    if !hits.is_empty() || !busy.is_empty() {
        out += "\n";
    }
    out += &status_lines(st, hits.iter().map(|h| s(&h["repo"])));
    if !busy.is_empty() {
        out += &format!(
            "busy: {} (still loading, or locked by an ingest when the search ran: their hits may be missing; retry shortly)\n",
            busy.join(", ")
        );
    }
    out + &next_lines(&v["next"])
}

/// The follow-up calls for a search result.
pub fn search_next(v: &Value) -> Value {
    let hits = v["hits"].as_array().cloned().unwrap_or_default();
    let mut next = Vec::new();
    if let Some(h) = hits.first() {
        let (a, b) = (n(&h["start_line"]), n(&h["end_line"]));
        let mut args = json!({"repo": h["repo"], "path": h["path"],
            "start_line": (a - 10).max(1), "end_line": b + 30});
        if h["branch"].as_str().is_some_and(|br| br != "live") {
            args["branch"] = h["branch"].clone();
        }
        next.push(json!({"tool": "read_file", "args": args, "why": "more of hit 1"}));
        if let Some(sym) = h["symbol"].as_str().filter(|_| h["kind"] != "window") {
            next.push(
                json!({"tool": "explain_symbol", "args": {"name": sym, "repo": h["repo"]},
                "why": "definition, callers and callees of hit 1"}),
            );
        }
        if h["path"].is_string() {
            next.push(
                json!({"tool": "outline", "args": {"repo": h["repo"], "path": h["path"]},
                "why": "every symbol of hit 1's file"}),
            );
        }
    } else {
        let q = s(&v["query"]);
        if let Some(r) = v["scope"]["repo"].as_str() {
            next.push(
                json!({"tool": "code_search", "args": {"query": q, "repo": "*"},
                "why": "search every repo"}),
            );
            if !r.contains(',') {
                next.push(
                    json!({"tool": "grep", "args": {"pattern": q, "repo": r, "fixed": true},
                    "why": "exact text over the indexed files"}),
                );
            }
        }
        if v["mode"] != "lexical" {
            next.push(
                json!({"tool": "code_search", "args": {"query": q, "mode": "lexical"},
                "why": "exact identifiers and strings"}),
            );
        }
    }
    Value::Array(next)
}

/// grep: matches grouped by file.
pub fn grep(v: &Value, st: &RepoState) -> String {
    let ms = v["matches"].as_array().cloned().unwrap_or_default();
    let commit: String = s(&v["commit"]).chars().take(10).collect();
    let mut out = format!(
        "grep /{}/ in {}@{} ({commit}){}: {} match(es) in {} file(s)\n",
        s(&v["pattern"]),
        s(&v["repo"]),
        s(&v["branch"]),
        v["path"]
            .as_str()
            .map(|p| format!(" path {p}"))
            .unwrap_or_default(),
        ms.len(),
        n(&v["files"])
    );
    if v["truncated"] == true {
        out +=
            "note: stopped at max matches; narrow with path or a tighter pattern, or raise max\n";
    }
    if v["timed_out"] == true {
        out += "note: stopped after 10 s; narrow with path\n";
    }
    let mut last = "";
    for m in &ms {
        if s(&m["path"]) != last {
            last = s(&m["path"]);
            out += &format!("{last}\n");
        }
        out += &format!("{:>7}: {}\n", n(&m["line"]), s(&m["text"]));
    }
    if let Some(l) = st.status_line(s(&v["repo"])) {
        out += &format!("status: {l}\n");
    }
    out + &next_lines(&v["next"])
}

pub fn grep_next(v: &Value) -> Value {
    let Some(m) = v["matches"].as_array().and_then(|a| a.first()) else {
        return json!([]);
    };
    let l = n(&m["line"]);
    json!([{"tool": "read_file", "args": {"repo": v["repo"], "path": m["path"], "branch": v["branch"],
        "start_line": (l - 15).max(1), "end_line": l + 25}, "why": "around the first match"}])
}

/// outline: one line per named item.
pub fn outline(v: &Value) -> String {
    let syms = v["symbols"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "outline {}:{}@{}: {} lines, {} symbol(s)\n",
        s(&v["repo"]),
        s(&v["path"]),
        s(&v["branch"]),
        n(&v["total_lines"]),
        syms.len()
    );
    if syms.is_empty() {
        out += "no named items (plain text, or a language the chunker has no grammar for); read_file shows the file\n";
    }
    for x in &syms {
        out += &format!(
            "{:>6}-{:<6} {} {}\n",
            n(&x["start_line"]),
            n(&x["end_line"]),
            s(&x["kind"]),
            s(&x["symbol"])
        );
    }
    out + &next_lines(&v["next"])
}

/// list_repos: one line per repo with branches (* = stale), sizes and status.
pub fn repos(v: &Value, st: &RepoState) -> String {
    let list = v["repos"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "{} repo(s); * marks a branch whose indexed commit is behind its head\n",
        list.len()
    );
    for r in &list {
        let name = r["name"].as_str().or(r["repo"].as_str()).unwrap_or("");
        let branches: Vec<String> = r["branches"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|b| {
                format!(
                    "{}{}",
                    s(&b["name"]),
                    if b["stale"] == true { "*" } else { "" }
                )
            })
            .collect();
        let mut line = format!("{name}  [{}]", branches.join(", "));
        if let Some(c) = r["chunks"].as_u64() {
            line += &format!("  {c} chunks");
            if let Some(e) = r["embedded"].as_u64() {
                line += &format!(" ({e} embedded)");
            }
        }
        if r["enabled"] == false {
            line += "  disabled";
        }
        if r["loaded"] == false {
            line += "  not loaded";
        }
        if st.indexing(name) {
            line += "  indexing";
        }
        if let Some(w) = r["worktree"].as_str() {
            line += &format!("  worktree {w}");
        }
        out += &line;
        out += "\n";
    }
    out
}

fn one_line(t: &str, max: usize) -> String {
    let flat = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max).collect::<String>() + "…"
    }
}

/// search_all: one line per fused result (source, score, title, citation) plus a snippet line.
pub fn search_all(v: &Value) -> String {
    let rs = v["results"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "search_all: {} result(s)
",
        rs.len()
    );
    for r in &rs {
        out += &format!(
            "[{}] {:.3} {}",
            s(&r["source"]),
            r["score"].as_f64().unwrap_or(0.0),
            s(&r["title"])
        );
        if let Some(c) = r["ref"].as_str().filter(|c| !c.is_empty()) {
            out += &format!("  {c}");
        }
        out += "
";
        if let Some(sn) = r["snippet"].as_str().filter(|x| !x.trim().is_empty()) {
            out += &format!(
                "    {}
",
                one_line(sn, 300)
            );
        }
    }
    if let Some(e) = v["errors"].as_object().filter(|e| !e.is_empty()) {
        for (k, m) in e {
            out += &format!(
                "error {k}: {}
",
                m.as_str().unwrap_or(&m.to_string())
            );
        }
    }
    out
}

/// recall: each memory with its id, type/scope, score, source and full text.
pub fn recall(v: &Value) -> String {
    let hs = v["hits"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "recall: {} memory(ies)
",
        hs.len()
    );
    for h in &hs {
        let mut meta = format!("{} {}", s(&h["type"]), s(&h["scope"]));
        if let Some(p) = h["project_id"].as_str() {
            meta += &format!(" project={p}");
        }
        if let Some(src) = h["source"].as_str() {
            meta += &format!(" source={src}");
        }
        if let Some(d) = h["valid_from"].as_str() {
            meta += &format!(" from {}", d.chars().take(10).collect::<String>());
        }
        out += &format!(
            "- {} ({meta}, score {:.3})
  {}
",
            s(&h["id"]),
            h["score"].as_f64().unwrap_or(0.0),
            s(&h["text"]).trim().replace('\n', "\n  ")
        );
    }
    if let Some(note) = v["note"].as_str() {
        out += &format!(
            "note: {note}
"
        );
    }
    out
}

/// remember / forget: the outcome in one line.
pub fn memory_write(tool: &str, v: &Value) -> String {
    match tool {
        "forget" => format!("forgot {}", s(&v["forgotten"])),
        _ => {
            let mut out = format!("remember: {} id {}", s(&v["status"]), s(&v["id"]));
            for k in ["superseded", "conflicts_with", "duplicate_of", "reason"] {
                if let Some(x) = v[k].as_str() {
                    out += &format!(", {k} {x}");
                }
            }
            out
        }
    }
}

/// symbol_lookup rows.
pub fn symbol(v: &Value) -> String {
    let kind = v["kind"].as_str().unwrap_or("def");
    let defs = v["definitions"].as_array().cloned().unwrap_or_default();
    let mut out = format!(
        "symbol_lookup {} {:?}{}: {} definition(s)\n",
        kind,
        s(&v["query"]),
        v["source"]
            .as_str()
            .filter(|x| *x != "none")
            .map(|x| format!(" [source: {x}]"))
            .unwrap_or_default(),
        defs.len()
    );
    if let Some(note) = v["note"].as_str() {
        out += &format!("note: {note}\n");
    }
    for d in &defs {
        out += &format!(
            "  {} {}  {}:{}:{}-{}\n",
            s(&d["kind"]),
            s(&d["name"]),
            s(&d["repo"]),
            s(&d["path"]),
            n(&d["start_line"]),
            n(&d["end_line"])
        );
    }
    for f in v["files"].as_array().into_iter().flatten() {
        out += &format!(
            "  file {} ({} refs) lines {}\n",
            s(&f["path"]),
            n(&f["count"]),
            f["lines"]
        );
    }
    if let Some(t) = v["total_references"].as_i64() {
        out += &format!("  {t} reference(s) in {} file(s)\n", n(&v["total_files"]));
    }
    for r in v["references"].as_array().into_iter().flatten() {
        out += &format!(
            "  ref {}:{}:{}\n",
            s(&r["repo"]),
            s(&r["path"]),
            n(&r["line"])
        );
    }
    for c in v["callers"].as_array().into_iter().flatten() {
        out += &format!(
            "  caller {} at {}:{}\n",
            s(&c["caller_name"]),
            s(&c["path"]),
            n(&c["line"])
        );
    }
    for c in v["callees"].as_array().into_iter().flatten() {
        out += &format!(
            "  callee {} at {}:{}\n",
            s(&c["callee_name"]),
            s(&c["path"]),
            n(&c["line"])
        );
    }
    let sugg: Vec<&str> = v["suggestions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str())
        .collect();
    if !sugg.is_empty() {
        out += &format!("did you mean: {}\n", sugg.join(", "));
    }
    out + &next_lines(&v["next"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::parse_state;

    #[test]
    fn search_renders_hits_flags_and_next() {
        let st = parse_state(
            Some(
                &json!({"repos": [{"name": "api", "branches": [{"name": "main", "stale": true,
                "indexed_sha": "1111111aaa", "head_sha": "2222222bbb"}]}]}),
            ),
            None,
        );
        let snippet: Vec<String> = (1..=12).map(|i| format!("l{i}")).collect();
        let mut v = json!({"query": "retry", "mode": "hybrid", "scope": {"repo": "api"},
            "note": "repo defaulted to api", "busy_repos": ["web"],
            "hits": [{"repo": "api", "branch": "main", "path": "src/a.rs", "start_line": 20, "end_line": 40,
                "kind": "function_item", "symbol": "retry", "score": 0.5, "stale": true,
                "snippet": snippet.join("\n")}]});
        v["next"] = search_next(&v);
        let t = search(&v, &st, false);
        for want in [
            "code_search \"retry\" in api (hybrid): 1 hit(s)",
            "note: repo defaulted to api",
            "1. api:src/a.rs:20-40  function_item retry  score 0.500 [stale]",
            "   20 | l1\n",
            "   27 | l8\n      [4 more line(s)]",
            "status: api: stale main (indexed 1111111, head 2222222)",
            "busy: web",
            "next: read_file {\"branch\":\"main\",\"end_line\":70,\"path\":\"src/a.rs\",\"repo\":\"api\",\"start_line\":10} (more of hit 1)",
            "next: explain_symbol {\"name\":\"retry\",\"repo\":\"api\"}",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        assert!(search(&v, &st, true).contains("   31 | l12"));
        let empty = json!({"query": "zz", "mode": "hybrid", "scope": {"repo": "api"}, "hits": []});
        let nx = search_next(&empty);
        let tools: Vec<&str> = nx
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["tool"].as_str().unwrap())
            .collect();
        assert_eq!(tools, ["code_search", "grep", "code_search"]);
    }

    #[test]
    fn grep_outline_and_repos_render() {
        let st = RepoState::default();
        let mut g = json!({"repo": "api", "branch": "main", "commit": "abcdef0123456", "pattern": "fn x",
            "files": 2, "truncated": true, "matches": [{"path": "a.rs", "line": 3, "text": "fn x()"},
            {"path": "a.rs", "line": 9, "text": "fn x2()"}, {"path": "b.rs", "line": 1, "text": "fn x3()"}]});
        g["next"] = grep_next(&g);
        let t = grep(&g, &st);
        assert!(
            t.starts_with("grep /fn x/ in api@main (abcdef0123): 3 match(es) in 2 file(s)\n"),
            "{t}"
        );
        assert!(
            t.contains("a.rs\n      3: fn x()\n      9: fn x2()\nb.rs\n      1: fn x3()\n"),
            "{t}"
        );
        assert!(
            t.contains("note: stopped at max") && t.contains("next: read_file"),
            "{t}"
        );
        let o = outline(
            &json!({"repo": "api", "path": "a.rs", "branch": "main", "total_lines": 30,
            "symbols": [{"symbol": "alpha", "kind": "function_item", "start_line": 1, "end_line": 4}]}),
        );
        assert!(
            o.contains(
                "outline api:a.rs@main: 30 lines, 1 symbol(s)\n     1-4      function_item alpha"
            ),
            "{o}"
        );
        let r = repos(
            &json!({"repos": [{"name": "api", "branches": [{"name": "main", "stale": true}, {"name": "dev"}],
                "chunks": 10, "embedded": 8, "enabled": false}]}),
            &st,
        );
        assert!(
            r.contains("api  [main*, dev]  10 chunks (8 embedded)  disabled"),
            "{r}"
        );
        let sy = symbol(&json!({"kind": "def", "query": "foo", "definitions": [],
            "suggestions": ["fooBar", "foo_bar"]}));
        assert!(sy.contains("did you mean: fooBar, foo_bar"), "{sy}");
    }
}
