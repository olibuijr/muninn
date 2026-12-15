//! Prometheus text exposition for `GET /metrics`: labelled counters and histograms recorded as
//! things happen, plus gauges the handler reads at scrape time.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;

/// Histogram bucket upper bounds, in seconds.
const BOUNDS: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

#[derive(Default, Clone)]
struct Hist {
    buckets: [u64; BOUNDS.len()],
    count: u64,
    sum: f64,
}

type Series = (&'static str, String);

#[derive(Default)]
pub struct Metrics {
    counters: Mutex<BTreeMap<Series, f64>>,
    hists: Mutex<BTreeMap<Series, Hist>>,
}

/// `{a="x",b="y"}` with Prometheus escaping, or "" without labels.
pub fn labels(l: &[(&str, &str)]) -> String {
    if l.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = l
        .iter()
        .map(|(k, v)| {
            let v = v
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            format!("{k}=\"{v}\"")
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// One-line help text per metric family.
fn help(name: &str) -> &'static str {
    match name {
        "muninn_pushes_total" => "Webhook pushes by outcome (queued, coalesced, rejected).",
        "muninn_ingest_jobs_total" => "Finished ingest jobs by kind and result.",
        "muninn_ingest_files_total" => "Files processed by ingest jobs.",
        "muninn_ingest_job_seconds" => "Wall time of one ingest job.",
        "muninn_embed_failed_total" => {
            "Chunk texts the embedder returned no vector for (left for the embed_missing retry)."
        }
        "muninn_embed_seconds" => "Embedding call latency by lane.",
        "muninn_rerank_seconds" => "Rerank call latency.",
        "muninn_search_total" => "Searches by mode and cache outcome.",
        "muninn_search_seconds" => "Search latency by mode.",
        "muninn_reconcile_stale_total" => "Branches reconcile found behind their mirror ref.",
        _ => "",
    }
}

impl Metrics {
    pub fn inc(&self, name: &'static str, l: &[(&str, &str)], by: f64) {
        *self
            .counters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry((name, labels(l)))
            .or_default() += by;
    }

    pub fn observe(&self, name: &'static str, l: &[(&str, &str)], secs: f64) {
        let mut h = self.hists.lock().unwrap_or_else(|p| p.into_inner());
        let e = h.entry((name, labels(l))).or_default();
        for (b, bound) in e.buckets.iter_mut().zip(BOUNDS) {
            if secs <= bound {
                *b += 1;
            }
        }
        e.count += 1;
        e.sum += secs;
    }

    /// Current value of a counter series (tests and readyz).
    pub fn counter(&self, name: &'static str, l: &[(&str, &str)]) -> f64 {
        self.counters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(name, labels(l)))
            .copied()
            .unwrap_or(0.0)
    }

    /// Sum of a counter over all its label sets.
    pub fn total(&self, name: &str) -> f64 {
        self.counters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|((n, _), _)| *n == name)
            .map(|(_, v)| v)
            .sum()
    }

    /// Appends every counter and histogram in text format.
    pub fn render(&self, out: &mut String) {
        let counters = self
            .counters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut last = "";
        for ((name, l), v) in &counters {
            if *name != last {
                family(out, name, "counter");
                last = *name;
            }
            let _ = writeln!(out, "{name}{l} {v}");
        }
        let hists = self.hists.lock().unwrap_or_else(|p| p.into_inner()).clone();
        last = "";
        for ((name, l), h) in &hists {
            if *name != last {
                family(out, name, "histogram");
                last = *name;
            }
            let inner = l.trim_start_matches('{').trim_end_matches('}');
            let sep = if inner.is_empty() { "" } else { "," };
            for (b, bound) in h.buckets.iter().zip(BOUNDS) {
                let _ = writeln!(out, "{name}_bucket{{{inner}{sep}le=\"{bound}\"}} {b}");
            }
            let _ = writeln!(out, "{name}_bucket{{{inner}{sep}le=\"+Inf\"}} {}", h.count);
            let _ = writeln!(out, "{name}_sum{l} {}", h.sum);
            let _ = writeln!(out, "{name}_count{l} {}", h.count);
        }
    }
}

fn family(out: &mut String, name: &str, typ: &str) {
    let h = help(name);
    if !h.is_empty() {
        let _ = writeln!(out, "# HELP {name} {h}");
    }
    let _ = writeln!(out, "# TYPE {name} {typ}");
}

/// Writes a gauge family: HELP, TYPE and one sample per (labels, value).
pub fn gauge(out: &mut String, name: &str, help: &str, samples: &[(String, f64)]) {
    samples_of(out, name, "gauge", help, samples);
}

/// Like `gauge`, for a monotonic value the process keeps elsewhere (an atomic).
pub fn counter(out: &mut String, name: &str, help: &str, samples: &[(String, f64)]) {
    samples_of(out, name, "counter", help, samples);
}

fn samples_of(out: &mut String, name: &str, typ: &str, help: &str, samples: &[(String, f64)]) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {typ}");
    for (l, v) in samples {
        let _ = writeln!(out, "{name}{l} {v}");
    }
}

/// Resident set size of this process in bytes (Linux), 0 elsewhere.
pub fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}

impl crate::App {
    /// The /metrics body: recorded counters and histograms, then gauges read now (per-repo index
    /// sizes, the ingest queue, the readyz status, gates, memory).
    pub fn render_metrics(&self) -> String {
        use std::sync::atomic::Ordering;
        let mut out = String::new();
        self.metrics.render(&mut out);
        let ix = self.indexes.resident();
        let (mut chunks, mut postings, mut terms) = (Vec::new(), Vec::new(), Vec::new());
        for (name, i) in &ix {
            // A repo busy with an ingest commit is left out of this scrape rather than waited for.
            if let Ok(g) = i.try_lock() {
                let l = labels(&[("repo", name)]);
                chunks.push((l.clone(), g.chunk_count() as f64));
                postings.push((l.clone(), g.posting_count() as f64));
                terms.push((l, g.term_count() as f64));
            }
        }
        gauge(
            &mut out,
            "muninn_repos_loaded",
            "Repos resident in memory.",
            &[(String::new(), ix.len() as f64)],
        );
        let cache = self.indexes.stats();
        let num = |k: &str| cache[k].as_f64().unwrap_or(0.0);
        gauge(
            &mut out,
            "muninn_repos_known",
            "Repos the index cache can load (resident or not).",
            &[(String::new(), num("known"))],
        );
        gauge(
            &mut out,
            "muninn_index_budget_bytes",
            "Index cache budget (MUNINN_INDEX_BUDGET_MB; 0 = unlimited).",
            &[(String::new(), num("budget_bytes"))],
        );
        gauge(
            &mut out,
            "muninn_index_resident_bytes",
            "Estimated heap bytes of the resident indexes, per repo.",
            &cache["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    (
                        labels(&[("repo", r["name"].as_str().unwrap_or(""))]),
                        r["bytes"].as_f64().unwrap_or(0.0),
                    )
                })
                .collect::<Vec<_>>(),
        );
        counter(
            &mut out,
            "muninn_index_loads_total",
            "Repo indexes loaded from Postgres by the cache.",
            &[(String::new(), num("loads"))],
        );
        counter(
            &mut out,
            "muninn_index_evictions_total",
            "Repo indexes evicted from memory over the budget.",
            &[(String::new(), num("evictions"))],
        );
        gauge(
            &mut out,
            "muninn_repo_chunks",
            "Chunks per resident repo.",
            &chunks,
        );
        gauge(
            &mut out,
            "muninn_repo_postings",
            "BM25 posting entries per resident repo (live and dead).",
            &postings,
        );
        gauge(
            &mut out,
            "muninn_repo_terms",
            "BM25 terms per resident repo.",
            &terms,
        );
        let active = self.running.lock().unwrap().first().cloned();
        let one = |v: f64| [(String::new(), v)];
        gauge(
            &mut out,
            "muninn_ingest_queue_length",
            "Ingest jobs waiting.",
            &one(self.queue.len() as f64),
        );
        gauge(
            &mut out,
            "muninn_ingest_active",
            "1 while an ingest job runs.",
            &one(active.is_some() as u8 as f64),
        );
        gauge(
            &mut out,
            "muninn_ingest_active_files_done",
            "Files done of the running job.",
            &one(active.as_ref().map_or(0, |p| p.done()) as f64),
        );
        gauge(
            &mut out,
            "muninn_ingest_active_files_total",
            "Files of the running job.",
            &one(active.as_ref().map_or(0, |p| p.total()) as f64),
        );
        let (_, status) = self.status();
        let ing = &status["ingest"];
        gauge(
            &mut out,
            "muninn_ingest_files_per_minute",
            "Ingest throughput (running job, else the last one).",
            &one(ing["files_per_min"].as_f64().unwrap_or(0.0)),
        );
        gauge(
            &mut out,
            "muninn_embed_pending",
            "Chunks waiting for a current-version embedding.",
            &one(status["embed_pending"].as_f64().unwrap_or(0.0)),
        );
        gauge(
            &mut out,
            "muninn_repos_missing",
            "Enrolled mirrors with no indexed files.",
            &one(status["missing"].as_array().map_or(0, Vec::len) as f64),
        );
        gauge(
            &mut out,
            "muninn_stale_branches",
            "Branches the last reconcile found behind their mirror ref.",
            &one(self.stale.lock().unwrap().len() as f64),
        );
        gauge(
            &mut out,
            "muninn_index_lag_seconds",
            "Queue-to-done time of the last ingest job.",
            &one(self.lag_ms.load(Ordering::Relaxed) as f64 / 1000.0),
        );
        counter(
            &mut out,
            "muninn_embed_backfilled_total",
            "Chunks embedded by the embed_missing backfill.",
            &one(self.embed_done.load(Ordering::Relaxed) as f64),
        );
        let (hits, entries) = self
            .qcache
            .lock()
            .map(|c| (c.hits, c.len()))
            .unwrap_or_default();
        counter(
            &mut out,
            "muninn_query_cache_hits_total",
            "Searches answered from the query cache.",
            &one(hits as f64),
        );
        gauge(
            &mut out,
            "muninn_query_cache_entries",
            "Cached search responses.",
            &one(entries as f64),
        );
        let (mut waiting, mut served, mut wait) = (Vec::new(), Vec::new(), Vec::new());
        for (gate, st) in [
            ("embed", muninn_core::EMBED_GATE.stats()),
            ("rerank", muninn_core::RERANK_GATE.stats()),
        ] {
            for lane in ["query", "ingest", "fill"] {
                let l = labels(&[("gate", gate), ("lane", lane)]);
                let s = &st[lane];
                waiting.push((l.clone(), s["waiting"].as_f64().unwrap_or(0.0)));
                served.push((l.clone(), s["served"].as_f64().unwrap_or(0.0)));
                wait.push((l, s["avg_wait_ms"].as_f64().unwrap_or(0.0) / 1000.0));
            }
        }
        gauge(
            &mut out,
            "muninn_gate_waiting",
            "Callers waiting for a model-server slot.",
            &waiting,
        );
        counter(
            &mut out,
            "muninn_gate_served_total",
            "Model-server slots granted.",
            &served,
        );
        gauge(
            &mut out,
            "muninn_gate_avg_wait_seconds",
            "Mean wait for a model-server slot.",
            &wait,
        );
        gauge(
            &mut out,
            "muninn_process_resident_bytes",
            "Resident set size of muninn-indexd.",
            &one(rss_bytes() as f64),
        );
        gauge(
            &mut out,
            "muninn_process_start_time_seconds",
            "Start of the muninn-indexd process (the /readyz epoch), unix seconds.",
            &one(self.epoch as f64 / 1000.0),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counters_histograms_and_gauges() {
        let m = Metrics::default();
        m.inc("muninn_pushes_total", &[("result", "queued")], 1.0);
        m.inc("muninn_pushes_total", &[("result", "queued")], 1.0);
        m.inc("muninn_pushes_total", &[("result", "coalesced")], 1.0);
        m.observe("muninn_search_seconds", &[("mode", "hybrid")], 0.03);
        m.observe("muninn_search_seconds", &[("mode", "hybrid")], 2.0);
        assert_eq!(
            m.counter("muninn_pushes_total", &[("result", "queued")]),
            2.0
        );
        let mut out = String::new();
        m.render(&mut out);
        gauge(
            &mut out,
            "muninn_ingest_queue_length",
            "Jobs waiting.",
            &[(String::new(), 3.0)],
        );
        assert_eq!(
            out.matches("# TYPE muninn_pushes_total counter").count(),
            1,
            "{out}"
        );
        assert!(
            out.contains("muninn_pushes_total{result=\"queued\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("muninn_pushes_total{result=\"coalesced\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("# TYPE muninn_search_seconds histogram"),
            "{out}"
        );
        assert!(
            out.contains("muninn_search_seconds_bucket{mode=\"hybrid\",le=\"0.05\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("muninn_search_seconds_bucket{mode=\"hybrid\",le=\"2.5\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("muninn_search_seconds_bucket{mode=\"hybrid\",le=\"+Inf\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("muninn_search_seconds_count{mode=\"hybrid\"} 2\n"),
            "{out}"
        );
        assert!(out.contains("muninn_ingest_queue_length 3\n"), "{out}");
        // Every sample line is `name{labels} number`.
        for l in out.lines().filter(|l| !l.starts_with('#')) {
            let (_, v) = l.rsplit_once(' ').unwrap();
            assert!(v.parse::<f64>().is_ok(), "{l}");
        }
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(labels(&[("q", "a\"b\\c\nd")]), "{q=\"a\\\"b\\\\c\\nd\"}");
        assert_eq!(labels(&[]), "");
    }
}
