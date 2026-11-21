use amalgam_search::{
    query::SearchRequest,
    service::{self, Request},
    store,
};
use std::{
    fs,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn cli_and_daemon_end_to_end() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("files");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("invoice.pdf"), b"invoice").unwrap();
    fs::write(root.join("notes.txt"), b"notes").unwrap();
    let cache = store::prepare(&t.path().join("cache")).unwrap();
    let bin = env!("CARGO_BIN_EXE_ams");
    let output = Command::new(bin)
        .args(["--data-dir"])
        .arg(&cache)
        .args(["index", "--root"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new(bin)
        .arg("--data-dir")
        .arg(&cache)
        .args(["search", "ext:pdf", "--null"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.ends_with(b"invoice.pdf\0"));
    // Every match as an Everything file list, readable again.
    let output = Command::new(bin)
        .arg("--data-dir")
        .arg(&cache)
        .args(["search", "--efu", "--limit", "1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    // fzf-style exit codes: 1 when nothing matches, 2 on an error; and
    // --fuzzy turns plain words into fuzzy terms.
    let run = |args: &[&str]| {
        Command::new(bin)
            .arg("--data-dir")
            .arg(&cache)
            .arg("search")
            .args(args)
            .output()
            .unwrap()
    };
    assert_eq!(run(&["no-such-name"]).status.code(), Some(1));
    assert_eq!(run(&["\"unclosed"]).status.code(), Some(2));
    assert_eq!(run(&["invc"]).status.code(), Some(1));
    let fuzzy = run(&["--fuzzy", "--threads", "1", "invc"]);
    assert_eq!(fuzzy.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&fuzzy.stdout).contains("invoice.pdf"));
    let records = amalgam_search::efu::read(&output.stdout, &root).unwrap();
    assert_eq!(
        records.len(),
        3,
        "the folder and both files, whatever --limit says"
    );
    assert!(
        records
            .iter()
            .any(|r| r.path.ends_with("/invoice.pdf") && r.size == 7)
    );
    assert!(
        records
            .iter()
            .any(|r| r.folder && r.path == root.display().to_string())
    );
    let _daemon = Daemon(
        Command::new(bin)
            .arg("--data-dir")
            .arg(&cache)
            .args(["daemon", "--root"])
            .arg(&root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    loop {
        if let Ok(r) = service::request(&cache, &Request::Status)
            && r.status.generation > 0
            && !r.status.scanning
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(30));
    }
    let response = service::request(
        &cache,
        &Request::Search(SearchRequest {
            query: "ext:pdf".into(),
            ..Default::default()
        }),
    )
    .unwrap();
    assert!(response.error.is_none());
    assert_eq!(response.search.unwrap().total, 1);
    let response = service::request(
        &cache,
        &Request::Search(SearchRequest {
            query: "bad:value".into(),
            ..Default::default()
        }),
    )
    .unwrap();
    assert!(response.error.is_some());
    let second = Command::new(bin)
        .arg("--data-dir")
        .arg(&cache)
        .args(["index", "--root"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert!(
        service::request(&cache, &Request::Rescan)
            .unwrap()
            .error
            .is_none()
    );
}
