//! Converts an index to the current layout and times loading it, read-only on
//! the source. Prints counts, sizes and timings only.
//!   bench_store convert SRC_DIR OUT_DIR   load SRC_DIR (any layout), save to OUT_DIR
//!   bench_store load DIR owned|mapped     load and report memory
use amalgam_search::{
    query::{SearchRequest, Sort, search},
    store,
};
use std::{path::PathBuf, time::Instant};

fn status(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|l| l.starts_with(field))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.)
        / 1024.
}

fn memory() -> serde_json::Value {
    serde_json::json!({"rss_mib": status("VmRSS:"), "anon_mib": status("RssAnon:"),
        "file_mib": status("RssFile:")})
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("convert") => {
            let (src, out) = (PathBuf::from(&args[2]), PathBuf::from(&args[3]));
            std::fs::create_dir_all(&out).unwrap();
            let started = Instant::now();
            let snapshot = store::load(&src).expect("load source");
            let load_ms = started.elapsed().as_secs_f64() * 1000.;
            let started = Instant::now();
            store::save(&out, &snapshot).expect("save");
            let save_ms = started.elapsed().as_secs_f64() * 1000.;
            let size = |name: &str| std::fs::metadata(out.join(name)).map_or(0, |m| m.len());
            println!(
                "{}",
                serde_json::json!({"entries": snapshot.entries.len(), "source_load_ms": load_ms,
                    "save_ms_including_name_order": save_ms,
                    "index_bin_bytes": size("index.bin"), "index_map_bytes": size("index.map")})
            );
        }
        Some("load") => {
            let dir = PathBuf::from(&args[2]);
            let mapped = args[3] == "mapped";
            let started = Instant::now();
            let snapshot = store::load_with(&dir, mapped).expect("load");
            let load_ms = started.elapsed().as_secs_f64() * 1000.;
            println!(
                "{}",
                serde_json::json!({"mode": args[3], "mapped": snapshot.entries.is_mapped(),
                    "load_ms": load_ms, "after_load": memory(),
                    "order_ready": snapshot.entries.name_order_if_built().is_some()})
            );
            let request = |query: &str, sort| SearchRequest {
                query: query.into(),
                limit: 100,
                sort,
                ..Default::default()
            };
            let first = search(&snapshot, &request("", Sort::Name), None).unwrap();
            println!(
                "{}",
                serde_json::json!({"first_name_sorted_ms": first.elapsed_ms, "after": memory()})
            );
            for query in ["readme", "path:src/", "fuzzy:rdm", "child:Cargo.toml"] {
                let r = search(&snapshot, &request(query, Sort::Name), None).unwrap();
                println!(
                    "{}",
                    serde_json::json!({"query": query, "ms": r.elapsed_ms, "after": memory()})
                );
            }
        }
        _ => eprintln!("usage: bench_store convert SRC OUT | load DIR owned|mapped"),
    }
}
