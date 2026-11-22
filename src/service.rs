pub use crate::runtime::{Handle, Runtime, Shared, State, Status};
use crate::{
    config::{IndexConfig, Settings},
    index::{self, Snapshot},
    query::{self, SearchRequest, SearchResponse},
    table::{Builder, path_cmp},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

// Reconcile final filesystem state rather than assuming rename event ordering.
// Periodic full scans repair gaps, watcher overflow, missed remote changes and stale errors.
pub fn reconcile(
    snapshot: &Snapshot,
    changed: &BTreeSet<PathBuf>,
    roots: &[PathBuf],
    dir: &Path,
) -> Snapshot {
    reconcile_config(
        snapshot,
        changed,
        &IndexConfig::from_roots(roots),
        dir,
        &|| false,
        &|_| {},
    )
    .expect("default configuration")
    .expect("uncancellable reconciliation")
}
pub fn reconcile_config(
    snapshot: &Snapshot,
    changed: &BTreeSet<PathBuf>,
    config: &IndexConfig,
    dir: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
) -> Result<Option<Snapshot>> {
    reconcile_watched(snapshot, changed, config, dir, cancel, progress, None)
}

/// `reconcile_config` that also watches folders found in rescanned subtrees.
pub fn reconcile_watched(
    snapshot: &Snapshot,
    changed: &BTreeSet<PathBuf>,
    config: &IndexConfig,
    dir: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: index::WatchHook,
) -> Result<Option<Snapshot>> {
    // Changed paths inside enabled roots, in component order, with paths
    // already covered by an earlier (ancestor) target removed.
    let roots = config.paths();
    let mut targets: Vec<PathBuf> = changed
        .iter()
        .filter(|path| !index::excluded(path, dir) && roots.iter().any(|r| path.starts_with(r)))
        .cloned()
        .collect();
    targets.sort_by(|a, b| path_cmp(a.as_os_str().as_bytes(), b.as_os_str().as_bytes()));
    let mut kept: Vec<PathBuf> = Vec::with_capacity(targets.len());
    for target in targets {
        if kept.last().is_none_or(|last| !target.starts_with(last)) {
            kept.push(target);
        }
    }
    let rescanned = kept.clone();
    let mut errors = snapshot.errors.clone();
    let mut error_count = snapshot.error_count;
    let mut visited = 0;
    let old = &snapshot.entries;
    let mut builder = Builder::with_capacity(old.len());
    let mut cursor = 0;
    // Unchanged ranges: (old start, old end, new start), for the name order.
    let mut unchanged = Vec::new();
    let mut copy = |builder: &mut Builder, from: usize, to: usize| -> bool {
        if cancel() {
            return false;
        }
        if from < to {
            unchanged.push((from, to, builder.len()));
            builder.copy_range(old, from, to);
        }
        true
    };
    for target in kept {
        let bytes = target.as_os_str().as_bytes();
        // Unchanged rows before this subtree are copied without rescanning.
        let start = old.lower_bound(bytes).max(cursor);
        let end = old.subtree_end(start, bytes);
        if !copy(&mut builder, cursor, start) {
            return Ok(None);
        }
        cursor = end;
        match fs::symlink_metadata(&target) {
            Ok(_) => {
                let mut log = index::ScanLog {
                    errors: &mut errors,
                    count: &mut error_count,
                    visited: &mut visited,
                };
                let targets = [target];
                if !index::scan_into(
                    config,
                    dir,
                    Some(&targets),
                    Some(old),
                    &mut builder,
                    &mut log,
                    cancel,
                    progress,
                    watch,
                )? {
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => index::record_error(
                &mut errors,
                &mut error_count,
                format!("{}: {e}", target.display()),
            ),
        }
    }
    if !copy(&mut builder, cursor, old.len()) {
        return Ok(None);
    }
    let entries = builder.finish();
    entries.splice_name_order(old, &unchanged);
    let mut next = Snapshot {
        roots: config
            .roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.path.0.clone())
            .collect(),
        entries: entries.into(),
        generation: snapshot.generation + 1,
        scanned_at: index::now(),
        errors,
        error_count,
        saved_at: 0,
        config: config.fingerprint(),
        walked: snapshot.walked.clone(),
        delta: None,
    };
    // A rescan of a whole root (scheduled or asked for) walked it completely.
    next.mark_walked(
        rescanned
            .iter()
            .filter(|t| roots.contains(t))
            .map(|t| t.as_os_str().as_bytes().to_vec()),
    );
    Ok(Some(next))
}

/// What `reconcile_delta` made of a set of changed paths.
pub struct DeltaUpdate {
    /// The same saved table with a new delta.
    pub snapshot: Snapshot,
    /// What changed, for the change history.
    pub changes: Vec<crate::journal::Change>,
    /// Each folder read again and its rows now, for the delta log.
    pub replaced: Vec<(Vec<u8>, crate::table::Table)>,
}

/// Whether `changed` is small enough for `reconcile_delta`: the saved rows
/// it would read again (counted on the saved table, an upper bound) are at
/// most `limit`. A larger update (a whole root, a big folder moved) is cheaper
/// as one copy of the table than as a delta that big.
pub fn suits_delta(snapshot: &Snapshot, changed: &BTreeSet<PathBuf>, limit: usize) -> bool {
    let base = &snapshot.entries;
    let mut rows = 0;
    for path in changed {
        let bytes = path.as_os_str().as_bytes();
        let start = base.lower_bound(bytes);
        rows += base.subtree_end(start, bytes) - start;
        if rows > limit {
            return false;
        }
    }
    true
}

/// `reconcile_watched` without copying the table: each changed folder is
/// read again on its own and goes into the snapshot's delta, so a change to
/// one file costs that folder's listing, not a copy of every row.
pub fn reconcile_delta(
    snapshot: &Snapshot,
    changed: &BTreeSet<PathBuf>,
    config: &IndexConfig,
    dir: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: index::WatchHook,
) -> Result<Option<DeltaUpdate>> {
    // As in `reconcile_watched`: changed paths inside enabled roots, in
    // component order, without those inside another one.
    let roots = config.paths();
    let mut targets: Vec<PathBuf> = changed
        .iter()
        .filter(|path| !index::excluded(path, dir) && roots.iter().any(|r| path.starts_with(r)))
        .cloned()
        .collect();
    targets.sort_by(|a, b| path_cmp(a.as_os_str().as_bytes(), b.as_os_str().as_bytes()));
    let mut kept: Vec<PathBuf> = Vec::with_capacity(targets.len());
    for target in targets {
        if kept.last().is_none_or(|last| !target.starts_with(last)) {
            kept.push(target);
        }
    }
    let base = &snapshot.entries;
    let empty = crate::delta::Delta::new(base.len());
    let mut delta: Option<crate::delta::Delta> = None;
    let mut errors = snapshot.errors.clone();
    let mut error_count = snapshot.error_count;
    let mut visited = 0;
    // Every rescanned folder's rows before and after, compared in one go so
    // a move between two of them is recorded as a move. The folders are in
    // path order and none is inside another, so appending keeps both sorted.
    let mut all_before = Builder::default();
    let mut all_after = Builder::default();
    let mut replaced = Vec::with_capacity(kept.len());
    for target in &kept {
        if cancel() {
            return Ok(None);
        }
        // The folder's rows now, saved table and delta together: what the
        // scan keeps where it cannot read (an unplugged drive, an unchanged
        // file list), and what the change history compares with.
        let bytes = target.as_os_str().as_bytes();
        let current = delta
            .as_ref()
            .or(snapshot.delta.as_deref())
            .unwrap_or(&empty);
        let before = current.subtree(base, bytes);
        let mut builder = Builder::default();
        match fs::symlink_metadata(target) {
            Ok(_) => {
                let mut log = index::ScanLog {
                    errors: &mut errors,
                    count: &mut error_count,
                    visited: &mut visited,
                };
                let targets = [target.clone()];
                if !index::scan_into(
                    config,
                    dir,
                    Some(&targets),
                    Some(&before),
                    &mut builder,
                    &mut log,
                    cancel,
                    progress,
                    watch,
                )? {
                    return Ok(None);
                }
            }
            // Gone: its rows are replaced by none.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => index::record_error(
                &mut errors,
                &mut error_count,
                format!("{}: {e}", target.display()),
            ),
        }
        let fresh = builder.finish();
        all_before.copy_range(&before, 0, before.len());
        all_after.copy_range(&fresh, 0, fresh.len());
        delta = Some(current.replace(base, bytes, &fresh));
        replaced.push((bytes.to_vec(), fresh));
    }
    let mut next = Snapshot {
        roots: config
            .roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.path.0.clone())
            .collect(),
        entries: snapshot.entries.clone(),
        generation: snapshot.generation + 1,
        scanned_at: index::now(),
        errors,
        error_count,
        // Still the time the saved table was saved: the delta is on top of it.
        saved_at: snapshot.saved_at,
        config: config.fingerprint(),
        walked: snapshot.walked.clone(),
        delta: delta
            .map(std::sync::Arc::new)
            .or_else(|| snapshot.delta.clone()),
    };
    next.mark_walked(
        kept.iter()
            .filter(|t| roots.contains(t))
            .map(|t| t.as_os_str().as_bytes().to_vec()),
    );
    let changes = crate::journal::diff(
        &all_before.finish(),
        &all_after.finish(),
        None,
        index::now() as i64,
    );
    Ok(Some(DeltaUpdate {
        snapshot: next,
        changes,
        replaced,
    }))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    Search(SearchRequest),
    /// Application search for the launcher (docs/socket-protocol.md).
    SearchApps(crate::apps::search::AppsRequest),
    Status,
    Rescan,
    RescanRoot {
        path: crate::config::RawPath,
    },
    Pause {
        paused: bool,
    },
    Settings,
    SetSettings {
        settings: Box<Settings>,
    },
    Watch {
        after: u64,
    },
    Shutdown,
    Pulse,
}
#[derive(Serialize, Deserialize)]
pub struct Response {
    pub search: Option<SearchResponse>,
    /// The reply to `search_apps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<crate::apps::search::AppsResponse>,
    pub status: Status,
    pub error: Option<String>,
    #[serde(default)]
    pub settings: Option<Settings>,
}
pub fn request(dir: &Path, request: &Request) -> Result<Response> {
    let mut stream = UnixStream::connect(crate::store::socket_path(dir, "search.sock"))
        .context("No index service is running")?;
    stream.set_read_timeout(Some(Duration::from_secs(65)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    let mut response = String::new();
    BufReader::new(stream)
        .take(64 * 1024 * 1024)
        .read_line(&mut response)?;
    Ok(serde_json::from_str(&response)?)
}
/// Per `SearchRequest::session`, the number of the newest request. A search
/// stops once its number is no longer the newest, the way fzf and tv drop a
/// query as soon as another keystroke arrives; that also frees a worker.
#[derive(Default)]
struct Sessions(Mutex<HashMap<String, Arc<AtomicU64>>>);
impl Sessions {
    /// At most this many names are remembered; more start the table afresh
    /// (searches already running keep their counter).
    const KEEP: usize = 64;
    fn ticket(&self, name: &str) -> (Arc<AtomicU64>, u64) {
        let mut sessions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if sessions.len() >= Self::KEEP && !sessions.contains_key(name) {
            sessions.clear();
        }
        let counter = sessions.entry(name.to_owned()).or_default().clone();
        let number = counter.fetch_add(1, Ordering::Relaxed) + 1;
        (counter, number)
    }
}
fn handle_client(
    mut stream: UnixStream,
    handle: &Handle,
    sessions: &Sessions,
    apps: &crate::apps::live::AppIndex,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    if BufReader::new(&stream)
        .take(4 * 1024 * 1024 + 1)
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let mut search = None;
    let mut apps_reply = None;
    let mut settings = None;
    let mut run = || -> Result<()> {
        if line.len() > 4 * 1024 * 1024 {
            bail!("Request exceeds 4 MiB");
        }
        match serde_json::from_str::<Request>(&line)? {
            Request::Search(r) => {
                let snapshot = handle.snapshot()?;
                let ticket = r.session.as_deref().map(|name| sessions.ticket(name));
                let cancel = ticket.as_ref().map(|(counter, n)| (counter.as_ref(), *n));
                search = Some(query::search(&snapshot, &r, cancel)?);
            }
            Request::SearchApps(r) => {
                // Read (and watched) on the first request, which waits.
                let list = apps.apps()?;
                let usage = apps.usage(r.activity.as_deref());
                let ticket = r.session.as_deref().map(|name| sessions.ticket(name));
                let cancel = ticket.as_ref().map(|(counter, n)| (counter.as_ref(), *n));
                apps_reply = Some(crate::apps::search::search(&list, &usage, &r, cancel)?);
            }
            Request::Status => {}
            Request::Rescan => handle.rescan(None)?,
            Request::RescanRoot { path } => handle.rescan(Some(path.path()))?,
            Request::Pause { paused } => handle.pause(paused)?,
            Request::Settings => settings = Some(handle.settings()),
            Request::SetSettings { settings: next } => {
                settings = Some(handle.apply_settings(*next)?)
            }
            Request::Watch { after } => {
                handle.wait_for_change(after, Duration::from_secs(55));
            }
            Request::Shutdown => handle.shutdown(),
            Request::Pulse => handle.pulse(),
        }
        Ok(())
    };
    let error = run().err().map(|e| e.to_string());
    let mut status = handle.status();
    status.apps = apps.status();
    let response = Response {
        search,
        apps: apps_reply,
        status,
        error,
        settings,
    };
    if serde_json::to_writer(&mut stream, &response).is_ok() {
        let _ = stream.write_all(b"\n");
    }
}
fn listener(dir: &Path) -> Result<UnixListener> {
    let socket = crate::store::socket_path(dir, "search.sock");
    if socket.exists() {
        if UnixStream::connect(&socket).is_ok() {
            bail!("Index service already listening");
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
/// How long after the last request the memory it freed is given back to the
/// system (`malloc_trim`), once per burst of use.
const TRIM_AFTER: Duration = Duration::from_secs(3);
/// Serves the socket until the runtime stops: on `ams stop`, a stop signal
/// (see `signals`) or, with `exit_when_idle`, once nothing has asked anything
/// for that long and no scan is running.
pub fn serve(runtime: &Runtime, dir: &Path, exit_when_idle: Option<Duration>) -> Result<()> {
    let server = Server::start(runtime.handle.clone(), dir)?;
    while !runtime.handle.stopped() {
        let status = runtime.handle.status();
        let idle = server.idle_for();
        if let (Some(limit), Some(idle)) = (exit_when_idle, idle)
            && idle >= limit
            && !status.scanning
        {
            // A normal stop: saves pending updates, removes the socket.
            runtime.handle.shutdown();
            break;
        }
        // Wake up in time to notice the idle limit.
        let wait = match (exit_when_idle, idle) {
            (Some(limit), Some(idle)) => limit.saturating_sub(idle).max(Duration::from_secs(1)),
            (Some(_), None) => Duration::from_secs(1),
            (None, _) => Duration::from_secs(55),
        }
        .min(Duration::from_secs(55));
        runtime.handle.wait_for_change(status.revision, wait);
    }
    drop(server);
    Ok(())
}
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
};
/// Bounded request workers prevent a slow client from blocking the indexer.
pub struct Server {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Handle,
    join: Option<thread::JoinHandle<()>>,
    activity: Arc<Activity>,
    /// Gives back freed memory after each burst of requests.
    trimmer: Option<thread::JoinHandle<()>>,
}
/// When the server was last asked anything, for `ams daemon --exit-when-idle`.
/// A request still being answered counts as use: a window waiting for
/// changes (`watch`, up to 55 s) keeps the server in use while it is open.
struct Activity {
    busy: std::sync::atomic::AtomicUsize,
    last: Mutex<std::time::Instant>,
    /// Signalled when a request has been answered (and on stop), for
    /// `trim_when_quiet`.
    ended: std::sync::Condvar,
}
impl Activity {
    fn touch(&self) {
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::time::Instant::now();
    }
}
impl Server {
    /// How long nothing has been asked and nothing is being answered;
    /// None while a request is in progress.
    pub fn idle_for(&self) -> Option<Duration> {
        if self.activity.busy.load(Ordering::Relaxed) > 0 {
            return None;
        }
        let last = *self
            .activity
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(last.elapsed())
    }
    pub fn start(handle: Handle, dir: &Path) -> Result<Self> {
        let listener = listener(dir)?;
        let socket = crate::store::socket_path(dir, "search.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let ending = stop.clone();
        let server_handle = handle.clone();
        let activity = Arc::new(Activity {
            busy: Default::default(),
            last: Mutex::new(std::time::Instant::now()),
            ended: std::sync::Condvar::new(),
        });
        let trimmer = {
            let (activity, stop) = (activity.clone(), stop.clone());
            thread::Builder::new()
                .name("ams-trim".into())
                .spawn(move || trim_when_quiet(&activity, &stop))?
        };
        let used = activity.clone();
        let join = thread::spawn(move || {
            let (tx, rx) = mpsc::sync_channel::<UnixStream>(16);
            let rx = Arc::new(Mutex::new(rx));
            let sessions = Arc::new(Sessions::default());
            // The launcher's app list: nothing is read until it is asked
            // for; dropped (and its watcher stopped) with the workers.
            let apps = Arc::new(crate::apps::live::AppIndex::new(
                crate::apps::desktop::Env::current(),
            ));
            let mut workers = Vec::new();
            for _ in 0..4 {
                let rx = rx.clone();
                let handle = server_handle.clone();
                let sessions = sessions.clone();
                let apps = apps.clone();
                let used = used.clone();
                workers.push(thread::spawn(move || {
                    loop {
                        let stream = rx.lock().unwrap().recv();
                        match stream {
                            Ok(stream) => {
                                handle_client(stream, &handle, &sessions, &apps);
                                used.touch();
                                used.busy.fetch_sub(1, Ordering::Relaxed);
                                used.ended.notify_all();
                            }
                            Err(_) => break,
                        }
                    }
                }));
            }
            for stream in listener.incoming() {
                if ending.load(Ordering::Relaxed) || server_handle.stopped() {
                    break;
                }
                if let Ok(stream) = stream {
                    // Counted before queueing, so a request waiting for a
                    // free worker is in use too.
                    used.busy.fetch_add(1, Ordering::Relaxed);
                    used.touch();
                    if tx.try_send(stream).is_err() {
                        used.busy.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            drop(tx);
            for worker in workers {
                let _ = worker.join();
            }
        });
        Ok(Self {
            socket,
            stop,
            handle,
            join: Some(join),
            activity,
            trimmer: Some(trimmer),
        })
    }
}
/// The trimmer thread: once per burst of requests, when nothing has been
/// asked for `TRIM_AFTER`, gives the memory the requests freed back to the
/// system. It sleeps on `Activity::ended` while nothing happens (no
/// periodic wake-ups) and returns once `stop` is set.
///
/// Requests still running (a window's 55 s `watch`) do not hold it back:
/// they allocate next to nothing, and a window keeps one running all the
/// time.
fn trim_when_quiet(activity: &Activity, stop: &AtomicBool) {
    let lock = || {
        activity
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let mut last = lock();
    let mut trimmed = *last;
    loop {
        // Until a request after the last trim has been answered.
        while *last == trimmed && !stop.load(Ordering::Relaxed) {
            last = activity
                .ended
                .wait(last)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        // Then until nothing has been asked for TRIM_AFTER.
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let quiet = last.elapsed();
            if quiet >= TRIM_AFTER {
                break;
            }
            last = activity
                .ended
                .wait_timeout(last, TRIM_AFTER - quiet)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        trimmed = *last;
        drop(last);
        crate::runtime::release_memory();
        last = lock();
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            // Under the lock, so the trimmer cannot miss it between its
            // check of `stop` and its wait.
            let _last = self
                .activity
                .last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.activity.ended.notify_all();
        }
        if let Some(trimmer) = self.trimmer.take() {
            let _ = trimmer.join();
        }
        self.handle.pulse();
        let _ = UnixStream::connect(&self.socket);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_request_in_a_session_cancels_the_older() {
        let sessions = Sessions::default();
        let (first, n1) = sessions.ticket("box");
        let (other, n3) = sessions.ticket("another box");
        let stale = |counter: &AtomicU64, n| counter.load(Ordering::Relaxed) != n;
        assert!(!stale(&first, n1));
        let (_, n2) = sessions.ticket("box");
        assert!(stale(&first, n1) && !stale(&first, n2));
        assert!(!stale(&other, n3));
        // The stale search gives up instead of running to the end.
        let snapshot = Snapshot::default();
        let request = query::SearchRequest::default();
        assert!(query::search(&snapshot, &request, Some((&first, n1))).is_err());
        assert!(query::search(&snapshot, &request, Some((&first, n2))).is_ok());
    }
}

#[cfg(test)]
mod protocol {
    use super::*;

    /// The request in docs/socket-protocol.md parses as documented.
    #[test]
    fn documented_search_request() {
        let line = r#"{"command": "search", "query": "fuzzy:lnotes ext:md", "sort": "Relevance",
 "descending": false, "limit": 20, "offset": 0,
 "id": 7, "session": "launcher-1", "details": true, "fuzzy": false}"#;
        let Request::Search(r) = serde_json::from_str(line).unwrap() else {
            panic!("not a search");
        };
        assert_eq!(r.sort, query::Sort::Relevance);
        assert_eq!(
            (r.id, r.session.as_deref(), r.details),
            (Some(7), Some("launcher-1"), true)
        );
        // Older clients that send only the first fields still work.
        let old = r#"{"command": "search", "query": "x", "sort": "Name", "descending": false,
                      "limit": 5, "offset": 0}"#;
        assert!(matches!(
            serde_json::from_str(old).unwrap(),
            Request::Search(_)
        ));
    }
}
