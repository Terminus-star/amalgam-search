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

/// Plain `ams` is the terminal interface. Without a terminal it starts
/// nothing (no window, no index) and points to `ams gui`.
#[test]
fn plain_ams_is_the_terminal_interface() {
    let t = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ams"))
        .arg("--data-dir")
        .arg(t.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("for the window, run `ams gui`"), "{error}");
    assert!(
        !t.path().join("search.sock").exists(),
        "nothing was started"
    );
    let help = Command::new(env!("CARGO_BIN_EXE_ams"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(
        help.contains("Search in the terminal (default command)"),
        "{help}"
    );
}

/// An index of three files in a new data folder, for the daemon tests.
fn indexed() -> (tempfile::TempDir, std::path::PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("files");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("invoice.pdf"), b"invoice").unwrap();
    fs::write(root.join("notes.txt"), b"notes").unwrap();
    let cache = store::prepare(&t.path().join("cache")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ams"))
        .arg("--data-dir")
        .arg(&cache)
        .args(["index", "--root"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(output.status.success());
    (t, cache)
}
fn daemon(cache: &std::path::Path, extra: &[&str]) -> Child {
    let child = Command::new(env!("CARGO_BIN_EXE_ams"))
        .arg("--data-dir")
        .arg(cache)
        .arg("daemon")
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let socket = store::socket_path(cache, "search.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "daemon socket never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}
/// Waits up to `limit` for the child to exit; its exit code.
fn exit_within(child: &mut Child, limit: Duration) -> Option<i32> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// SIGTERM (systemd's stop, a launcher's death signal) is a clean stop:
/// exit 0 and no socket file left behind.
#[test]
fn sigterm_stops_the_daemon_cleanly() {
    let (_t, cache) = indexed();
    let mut child = daemon(&cache, &[]);
    // SAFETY: sends SIGTERM to the daemon this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(exit_within(&mut child, Duration::from_secs(10)), Some(0));
    assert!(!store::socket_path(&cache, "search.sock").exists());
}

/// `--exit-when-idle` stops the daemon once nothing has asked anything for
/// that long, and not while it is being asked.
#[test]
fn an_idle_daemon_exits_by_itself() {
    let (_t, cache) = indexed();
    let mut child = daemon(&cache, &["--exit-when-idle", "2"]);
    // Kept in use for 3 s by a request every half second.
    for _ in 0..6 {
        let request = Request::Search(SearchRequest {
            query: "invoice".into(),
            ..Default::default()
        });
        assert!(service::request(&cache, &request).is_ok());
        std::thread::sleep(Duration::from_millis(500));
        assert!(child.try_wait().unwrap().is_none(), "exited while in use");
    }
    let stopped = Instant::now();
    assert_eq!(exit_within(&mut child, Duration::from_secs(10)), Some(0));
    assert!(
        stopped.elapsed() >= Duration::from_millis(1400),
        "{:?}",
        stopped.elapsed()
    );
    assert!(!store::socket_path(&cache, "search.sock").exists());
}

/// A window attached to a daemon that then stops takes over: its next
/// search runs on an index it starts itself, and it serves the socket.
#[test]
fn a_client_takes_over_when_its_daemon_goes_away() {
    let (_t, cache) = indexed();
    let mut child = daemon(&cache, &[]);
    let session = amalgam_search::client::Session::connect(&[], &cache).unwrap();
    assert!(!session.owns_index(), "attached to the daemon");
    // SAFETY: sends SIGTERM to the daemon this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(exit_within(&mut child, Duration::from_secs(10)), Some(0));
    let request = SearchRequest {
        query: "invoice".into(),
        ..Default::default()
    };
    let found = session.backend.search(&request, None).unwrap();
    assert_eq!(found.total, 1);
    assert!(session.owns_index(), "took over");
    // Other clients can attach to it now.
    assert!(service::request(&cache, &Request::Status).is_ok());
    drop(session);
    assert!(!store::socket_path(&cache, "search.sock").exists());
}
