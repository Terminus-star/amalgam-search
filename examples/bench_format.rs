//! Read-only index benchmark for comparing storage layouts: load time, RSS and
//! the median latency of a few query shapes. Prints counts and timings only.
use amalgam_search::{
    query::{SearchRequest, Sort, search},
    store,
};
use std::{path::PathBuf, time::Instant};

fn rss_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.)
        / 1024.
}

fn main() {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: bench_format DATA_DIR"),
    );
    let started = Instant::now();
    let snapshot = store::load(&dir).expect("load index");
    let load_ms = started.elapsed().as_secs_f64() * 1000.;
    println!(
        "{}",
        serde_json::json!({"entries": snapshot.entries.len(), "load_ms": load_ms,
            "rss_after_load_mib": rss_mib()})
    );
    for (query, sort) in [
        ("", Sort::Name),
        ("readme", Sort::Name),
        ("path:src", Sort::Name),
        ("path:src/", Sort::Name),
        ("path:regex:^/home/.*lib", Sort::Name),
        ("parent:~/Projects", Sort::Name),
        ("child:Cargo.toml", Sort::Name),
        ("fuzzy:rdm", Sort::Name),
        ("ext:rs", Sort::Size),
        ("ext:rs", Sort::Modified),
        ("ext:rs", Sort::Created),
        ("ext:rs", Sort::Type),
        ("ext:rs", Sort::Path),
        ("size:>1mb", Sort::Name),
        ("dm:2023-11-14", Sort::Name),
        ("empty:", Sort::Name),
        ("folder:", Sort::Items),
    ] {
        let home = format!("{}/", std::env::var("HOME").unwrap_or_default());
        let request = SearchRequest {
            query: query.replace("~/", &home),
            limit: 100,
            sort,
            ..Default::default()
        };
        let first = search(&snapshot, &request, None).unwrap();
        let mut times: Vec<f64> = (0..7)
            .map(|_| search(&snapshot, &request, None).unwrap().elapsed_ms)
            .collect();
        times.sort_by(f64::total_cmp);
        println!(
            "{}",
            serde_json::json!({"query": format!("{query} [{sort:?}]"), "matches": first.total,
                "first_ms": first.elapsed_ms, "median_ms": times[3], "rss_mib": rss_mib()})
        );
    }
}
