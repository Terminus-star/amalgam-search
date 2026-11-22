//! Cost of rebuilding a table from an existing one (what every incremental
//! update does for the rows it keeps): copy all rows, finish (folder totals)
//! and splice the name order. Read-only; prints timings only.
use amalgam_search::{store, table::Builder};
use std::{path::PathBuf, time::Instant};

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).expect("usage: bench_copy DATA_DIR"));
    let snapshot = store::load(&dir).expect("load index");
    let table = &snapshot.entries;
    let _ = table.name_order();
    for round in 0..3 {
        let started = Instant::now();
        let mut builder = Builder::with_capacity(table.len());
        builder.copy_range(table, 0, table.len());
        let copy_ms = started.elapsed().as_secs_f64() * 1000.;
        let copied = builder.finish();
        let finish_ms = started.elapsed().as_secs_f64() * 1000. - copy_ms;
        copied.splice_name_order(table, &[(0, table.len(), 0)]);
        println!(
            "{}",
            serde_json::json!({"round": round, "copy_ms": copy_ms, "finish_ms": finish_ms,
                "total_ms": started.elapsed().as_secs_f64() * 1000.,
                "heap_mib": copied.heap_bytes() as f64 / 1048576.})
        );
    }
}
