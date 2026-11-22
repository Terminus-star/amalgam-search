//! Cost of one update after a burst of changes: every path under FOLDER
//! (say 100 new folders of 10 files) changed at once. Times the delta update
//! (`reconcile_delta`), the old full copy (`reconcile_watched`), and two of
//! the delta update's parts on their own: compiling the pattern rules once
//! per folder, and one `Delta::replace` per folder. Read-only: the folders
//! are read again, nothing on disk is written. Prints timings only.
//!
//! `cargo run --release --example bench_burst -- DATA_DIR FOLDER`
use amalgam_search::{
    config::{ConfigStore, PatternRules},
    delta::Delta,
    service, store,
    table::Table,
};
use std::{
    collections::BTreeSet,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Instant,
};

fn every_path(folder: &Path, out: &mut BTreeSet<PathBuf>) {
    out.insert(folder.to_path_buf());
    for entry in std::fs::read_dir(folder)
        .expect("read the burst folder")
        .flatten()
    {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            every_path(&path, out);
        } else {
            out.insert(path);
        }
    }
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: bench_burst DATA_DIR FOLDER"));
    let folder = PathBuf::from(args.next().expect("usage: bench_burst DATA_DIR FOLDER"));
    let config = ConfigStore::for_data_dir(&dir)
        .load()
        .expect("settings")
        .index;
    let snapshot = store::load(&dir).expect("load index");
    let mut changed = BTreeSet::new();
    every_path(&folder, &mut changed);
    println!(
        "{}",
        serde_json::json!({"entries": snapshot.len(), "changed_paths": changed.len(),
            "delta_already": snapshot.delta.is_some()})
    );
    for round in 0..3 {
        let started = Instant::now();
        for _ in &changed {
            let _ = PatternRules::new(&config).expect("rules");
        }
        let rules_ms = ms(started);

        let started = Instant::now();
        let mut delta = Delta::new(snapshot.entries.len());
        let empty = Table::default();
        for path in &changed {
            delta = delta.replace(&snapshot.entries, path.as_os_str().as_bytes(), &empty);
        }
        let replace_ms = ms(started);

        let started = Instant::now();
        let update =
            service::reconcile_delta(&snapshot, &changed, &config, &dir, &|| false, &|_| {}, None)
                .expect("delta update")
                .expect("not cancelled");
        let delta_ms = ms(started);

        let started = Instant::now();
        let _ = service::reconcile_watched(
            &snapshot.compacted(),
            &changed,
            &config,
            &dir,
            &|| false,
            &|_| {},
            None,
        )
        .expect("full update")
        .expect("not cancelled");
        let full_ms = ms(started);
        println!(
            "{}",
            serde_json::json!({"round": round,
                "rules_once_per_path_ms": rules_ms,
                "replace_once_per_path_ms": replace_ms,
                "reconcile_delta_ms": delta_ms,
                "folders_in_update": update.replaced.len(),
                "reconcile_watched_ms": full_ms})
        );
    }
}
