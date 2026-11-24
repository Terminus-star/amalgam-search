use crate::{
    config::{ConfigStore, IndexConfig, PatternRules, RawPath, RootConfig, Settings},
    index::{self, Snapshot},
    mounts, store,
    watch::{Signal, Watcher},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub phase: String,
    pub scanning: bool,
    pub paused: bool,
    pub visited: usize,
    pub entries: usize,
    pub generation: u64,
    pub revision: u64,
    pub last_scan: u64,
    pub errors: Vec<String>,
    pub error_count: usize,
    pub watch_errors: Vec<String>,
    /// Folders currently monitored for changes.
    #[serde(default)]
    pub watched: usize,
    /// Roots that keep their entries and are unavailable right now
    /// (unplugged drives, unmounted shares).
    #[serde(default)]
    pub offline: Vec<String>,
    pub message: String,
    /// The application list for `search_apps` (filled in by the socket
    /// server, which owns it).
    #[serde(default)]
    pub apps: crate::apps::live::AppsStatus,
}
pub struct State {
    pub snapshot: Arc<Snapshot>,
    pub status: Status,
    /// The index was dropped from memory while idle; `Handle::snapshot`
    /// loads it back.
    pub unloaded: bool,
}

/// Loads the index back from disk after an idle unload: once, however many
/// searches arrive together, and remembers when the last search was.
struct Loader {
    dir: PathBuf,
    loading: Mutex<()>,
    last_search: AtomicU64,
    /// The worker has made its first load: until then the snapshot is the
    /// empty placeholder, and a search (a client attaching the moment the
    /// socket appears, a window that just took over) would find nothing.
    ready: Mutex<bool>,
    became_ready: Condvar,
}
/// Longest a search waits for the first load (the index loads in about
/// 0.2 s; this only matters if the worker failed before loading).
const FIRST_LOAD: Duration = Duration::from_secs(10);
impl Loader {
    fn set_ready(&self) {
        *self.ready.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.became_ready.notify_all();
    }
    fn get(&self, state: &Shared) -> Result<Arc<Snapshot>> {
        {
            let ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self
                .became_ready
                .wait_timeout_while(ready, FIRST_LOAD, |ready| !*ready);
        }
        {
            let s = state.read().unwrap();
            if !s.unloaded {
                return Ok(s.snapshot.clone());
            }
        }
        let _one = self.loading.lock().unwrap_or_else(|e| e.into_inner());
        if !state.read().unwrap().unloaded {
            return Ok(state.read().unwrap().snapshot.clone());
        }
        let snapshot = Arc::new(store::load(&self.dir).context("Reloading the index")?);
        let mut s = state.write().unwrap();
        s.snapshot = snapshot.clone();
        s.unloaded = false;
        Ok(snapshot)
    }
}
pub type Shared = Arc<RwLock<State>>;
type Callback = Box<dyn Fn() + Send + Sync>;
#[derive(Default)]
struct Signals {
    version: Mutex<u64>,
    changed: Condvar,
    callbacks: Mutex<Vec<Callback>>,
    closed: AtomicBool,
}
impl Signals {
    fn notify(&self, state: &Shared) {
        let revision = {
            let mut s = state.write().unwrap();
            s.status.revision += 1;
            s.status.revision
        };
        *self.version.lock().unwrap() = revision;
        self.changed.notify_all();
        for f in self.callbacks.lock().unwrap().iter() {
            f();
        }
    }
    fn wait(&self, after: u64, timeout: Duration) {
        let version = self.version.lock().unwrap();
        let _guard = self
            .changed
            .wait_timeout_while(version, timeout, |v| {
                *v <= after && !self.closed.load(Ordering::Relaxed)
            })
            .unwrap();
    }
}
enum Command {
    Settings(Box<Settings>),
    Rescan(Option<PathBuf>),
    Pause(bool),
    Event(Vec<PathBuf>),
    /// The mount table changed (a drive was plugged in or removed).
    Mounts,
    Stop,
}
#[derive(Clone)]
pub struct Handle {
    pub state: Shared,
    settings: Arc<RwLock<Settings>>,
    config: ConfigStore,
    commands: mpsc::SyncSender<Command>,
    wake: thread::Thread,
    signals: Arc<Signals>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    loader: Arc<Loader>,
}
impl Handle {
    /// The index to search, loaded back first if it was unloaded while idle.
    pub fn snapshot(&self) -> Result<Arc<Snapshot>> {
        self.loader
            .last_search
            .store(index::now(), Ordering::Relaxed);
        self.loader.get(&self.state)
    }
    fn send(&self, command: Command) -> Result<()> {
        self.commands.send(command).context("Indexer has stopped")?;
        self.wake.unpark();
        Ok(())
    }
    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
    pub fn apply_settings(&self, settings: Settings) -> Result<Settings> {
        let saved = self.config.save(settings.revision, settings)?;
        self.interrupt.store(true, Ordering::Relaxed);
        self.send(Command::Settings(Box::new(saved.clone())))?;
        Ok(saved)
    }
    pub fn rescan(&self, root: Option<PathBuf>) -> Result<()> {
        self.send(Command::Rescan(root))
    }
    pub fn pause(&self, paused: bool) -> Result<()> {
        self.paused.store(paused, Ordering::Relaxed);
        self.interrupt.store(true, Ordering::Relaxed);
        self.send(Command::Pause(paused))
    }
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.interrupt.store(true, Ordering::Relaxed);
        let _ = self.commands.try_send(Command::Stop);
        self.wake.unpark();
        self.signals.closed.store(true, Ordering::Relaxed);
        self.signals.changed.notify_all();
    }
    pub fn status(&self) -> Status {
        self.state.read().unwrap().status.clone()
    }
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.signals.callbacks.lock().unwrap().push(Box::new(f));
    }
    pub fn wait_for_change(&self, after: u64, timeout: Duration) -> Status {
        self.signals.wait(after, timeout);
        self.status()
    }
    pub fn pulse(&self) {
        self.signals.notify(&self.state);
    }
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}
pub struct Runtime {
    pub state: Shared,
    pub handle: Handle,
    worker: Option<thread::JoinHandle<()>>,
}
impl Runtime {
    pub fn start(roots: Vec<PathBuf>, dir: PathBuf, interval: Duration) -> Result<Self> {
        let dir = store::prepare(&dir)?;
        let config = ConfigStore::for_data_dir(&dir);
        let mut settings = config.load()?;
        settings.index.roots = roots
            .iter()
            .map(|p| {
                let mut r = crate::config::RootConfig::new(p);
                r.schedule = crate::config::Schedule::Interval {
                    seconds: interval.as_secs().max(1),
                };
                r
            })
            .collect();
        Self::configured(settings, dir, config)
    }
    pub fn configured(mut settings: Settings, dir: PathBuf, config: ConfigStore) -> Result<Self> {
        settings.validate()?;
        let dir = store::prepare(&dir)?;
        let lock = store::writer_lock(&dir)?;
        let disk = config.load()?;
        if !config.path.exists() || disk != settings {
            settings = config.save(settings.revision, settings)?;
        }
        let state = Arc::new(RwLock::new(State {
            snapshot: Arc::new(Snapshot::default()),
            status: Status {
                scanning: true,
                phase: "loading".into(),
                message: "Loading index…".into(),
                ..Status::default()
            },
            unloaded: false,
        }));
        let loader = Arc::new(Loader {
            dir: dir.clone(),
            loading: Mutex::new(()),
            last_search: AtomicU64::new(index::now()),
            ready: Mutex::new(false),
            became_ready: Condvar::new(),
        });
        let settings = Arc::new(RwLock::new(settings));
        let signals = Arc::new(Signals::default());
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel(2048);
        let mut worker = Worker {
            dir,
            state: state.clone(),
            settings: settings.clone(),
            config: config.clone(),
            signals: signals.clone(),
            paused: paused.clone(),
            stop: stop.clone(),
            interrupt: interrupt.clone(),
            rx,
            tx: tx.clone(),
            loader: loader.clone(),
        };
        let thread = thread::spawn(move || {
            let _lock = lock;
            if let Err(error) = worker.run() {
                worker.state.write().unwrap().status.message =
                    format!("Indexer stopped: {error:#}");
                worker.state.write().unwrap().status.phase = "error".into();
                worker.state.write().unwrap().status.scanning = false;
                worker.signals.notify(&worker.state);
            }
        });
        let handle = Handle {
            state: state.clone(),
            settings,
            config,
            commands: tx,
            wake: thread.thread().clone(),
            signals,
            paused,
            stop,
            interrupt,
            loader,
        };
        Ok(Self {
            state,
            handle,
            worker: Some(thread),
        })
    }
    pub fn rescan(&self) {
        let _ = self.handle.rescan(None);
    }
    pub fn set_roots(&self, roots: Vec<PathBuf>) {
        let mut settings = self.handle.settings();
        settings.index.roots = roots
            .iter()
            .map(|p| crate::config::RootConfig::new(p))
            .collect();
        if let Err(e) = self.handle.apply_settings(settings) {
            self.state.write().unwrap().status.message = e.to_string();
            self.handle.pulse();
        }
    }
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.handle.on_change(f);
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
struct EventPolicy {
    config: IndexConfig,
    rules: PatternRules,
}
impl EventPolicy {
    fn new(config: &IndexConfig) -> Result<Self> {
        Ok(Self {
            config: config.clone(),
            rules: PatternRules::new(config)?,
        })
    }
    fn accepts(&self, path: &Path, dir: &Path) -> bool {
        !index::excluded(path, dir)
            && self
                .config
                .roots
                .iter()
                .filter(|r| r.enabled && r.monitor)
                .any(|r| {
                    let root = r.path.path();
                    path.starts_with(&root)
                        && self.rules.traverse(path, &root)
                        && (r.recursive
                            || path
                                .strip_prefix(root)
                                .map(|p| p.components().count() <= 1)
                                .unwrap_or(false))
                })
    }
}
/// The index just saved, mapped from `index.map` instead of the copy a scan
/// or update built on the heap. The same entries, but as page cache: the
/// kernel can drop those pages when memory is short and read them back on
/// the next search, while heap has to stay (or go to swap). None, keeping
/// the heap copy, unless the files on disk are exactly the ones just saved.
/// Per-table caches (folded names, ranking signals) start again lazily.
fn mapped(dir: &Path, saved: &Snapshot) -> Option<Snapshot> {
    let mapped = store::load(dir).ok()?;
    (mapped.entries.is_mapped()
        && mapped.generation == saved.generation
        && mapped.len() == saved.len())
    .then_some(mapped)
}
/// Saves `snapshot` with its delta merged in, and returns what to keep: the
/// mapped table when it maps, else the merged heap table, with the saved
/// time either way, so the next delta log is written for this index.
fn save_compacted(dir: &Path, snapshot: &Snapshot) -> Result<Snapshot> {
    let mut next = snapshot.compacted();
    next.saved_at = store::save(dir, &next)?;
    Ok(mapped(dir, &next).unwrap_or(next))
}
/// Whether the delta is due to be merged into a new saved index: large
/// enough that searching two tables costs more than it saves, or an hour old.
/// The log counts too: a busy folder read again and again keeps the delta
/// small but adds its listing to the log each time.
fn compaction_due(dir: &Path, snapshot: &Snapshot, since: Option<Instant>) -> bool {
    let Some(delta) = snapshot.delta.as_deref() else {
        return false;
    };
    let rows = delta.removed_count() + delta.added().len();
    rows >= COMPACT_ROWS.max(snapshot.entries.len() / 50)
        || since.is_some_and(|t| t.elapsed() >= COMPACT_AFTER)
        || store::delta_log::size(dir) >= COMPACT_LOG_BYTES
        // A `dupe:`, `child:` or `empty:` search built a merged copy.
        || delta.has_merged()
}
/// When a delta loaded from the log began: the time its index was saved, so
/// a daemon that starts and stops (`--exit-when-idle`) still compacts hourly.
fn delta_began(snapshot: &Snapshot) -> Option<Instant> {
    snapshot.delta.as_ref()?;
    let age = Duration::from_secs(index::now().saturating_sub(snapshot.saved_at));
    Some(Instant::now().checked_sub(age).unwrap_or_else(Instant::now))
}
/// Writes a delta update to the log, or marks the index unsaved when it
/// cannot be logged: the saved index is not the one the delta is on (never
/// saved, or merged in memory, which already marked it unsaved), or the
/// header changed (roots, settings, walked roots), which the log does not
/// hold. While unsaved, nothing more is logged; the save covers it all.
fn log_update(
    dir: &Path,
    previous: &Snapshot,
    update: &crate::service::DeltaUpdate,
    unsaved: &mut Option<Instant>,
    marks: &mut Marks,
) {
    let next = &update.snapshot;
    let header_same = next.roots == previous.roots
        && next.config == previous.config
        && next.walked == previous.walked;
    if unsaved.is_some() || next.saved_at == 0 || !header_same {
        unsaved.get_or_insert_with(Instant::now);
        return;
    }
    let logged = store::delta_log::append(
        dir,
        next.saved_at,
        next.entries.len(),
        next.generation,
        &update.replaced,
    );
    match logged {
        // Index plus log is the saved state now, so the kernel marks hold
        // for this generation (as after a save).
        Ok(()) if marks.index_generation == previous.generation => {
            marks.index_generation = next.generation;
            save_marks(dir, marks);
        }
        Ok(()) => {}
        Err(_) => {
            unsaved.get_or_insert_with(Instant::now);
        }
    }
}
/// glibc keeps freed heap memory for reuse; after replacing a large index
/// (and, from the socket server, after a burst of searches), return it to
/// the system so idle memory reflects what is actually in use.
pub(crate) fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases unused heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}
/// Wakes the indexer when the mount table changes. `/proc/self/mountinfo`
/// signals a change through poll, so the thread sleeps until then.
fn watch_mounts(tx: mpsc::SyncSender<Command>, wake: thread::Thread, stop: Arc<AtomicBool>) {
    use std::{io::Read, os::fd::AsRawFd};
    let Ok(mut file) = std::fs::File::open("/proc/self/mountinfo") else {
        return;
    };
    let _ = thread::Builder::new()
        .name("ams-mounts".into())
        .spawn(move || {
            let mut poll = libc::pollfd {
                fd: file.as_raw_fd(),
                events: libc::POLLPRI,
                revents: 0,
            };
            let mut sink = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                // SAFETY: `poll` is one initialized pollfd.
                let ready = unsafe { libc::poll(&mut poll, 1, 2000) };
                if ready > 0 && poll.revents != 0 {
                    // Reading re-arms the notification.
                    use std::io::Seek;
                    let _ = file.seek(std::io::SeekFrom::Start(0));
                    sink.clear();
                    let _ = file.read_to_end(&mut sink);
                    if tx.try_send(Command::Mounts).is_ok() {
                        wake.unpark();
                    }
                }
            }
        });
}
impl Worker {
    /// Adds newly plugged removable drives as roots (when enabled) and
    /// rescans roots that came back. Returns Some when the roots changed.
    fn mounts_changed(
        &self,
        config: &mut IndexConfig,
        changed: &mut BTreeSet<PathBuf>,
    ) -> Option<()> {
        let mounts = mounts::current();
        let was_offline = self.state.read().unwrap().status.offline.clone();
        for root in config.roots.iter().filter(|r| r.enabled && r.keep_offline) {
            let path = root.path.path();
            if was_offline.contains(&root.path.display()) && !index::is_offline(&path) {
                changed.insert(path);
            }
        }
        if !config.removable_drives {
            return None;
        }
        let mut settings = self.settings.read().unwrap().clone();
        let mut added = Vec::new();
        for point in mounts::removable(&mounts) {
            let covered = settings
                .index
                .roots
                .iter()
                .any(|r| point.starts_with(r.path.path()) || r.path.path().starts_with(&point));
            if covered || index::excluded(&point, &self.dir) {
                continue;
            }
            settings.index.roots.push(RootConfig {
                keep_offline: true,
                removable: true,
                ..RootConfig::new(&point)
            });
            added.push(point);
        }
        if added.is_empty() || settings.validate().is_err() {
            return None;
        }
        match self.config.save(settings.revision, settings) {
            Ok(saved) => {
                *self.settings.write().unwrap() = saved;
                *config = self.settings.read().unwrap().index.clone();
                changed.extend(added);
                Some(())
            }
            Err(e) => {
                self.state.write().unwrap().status.message =
                    format!("Cannot add removable drive: {e}");
                None
            }
        }
    }
}
/// When `next` only adds roots, excluded paths or exception folders to
/// `config`, the paths whose index entries change; otherwise none.
fn added_paths(config: &IndexConfig, next: &IndexConfig) -> Vec<PathBuf> {
    let mut trimmed = next.clone();
    trimmed.roots.retain(|r| config.roots.contains(r));
    trimmed
        .excluded_folders
        .retain(|p| config.excluded_folders.contains(p));
    trimmed
        .included_folders
        .retain(|p| config.included_folders.contains(p));
    if trimmed != *config {
        return Vec::new();
    }
    let roots = next
        .roots
        .iter()
        .filter(|r| r.enabled && !config.roots.contains(r))
        .map(|r| r.path.path());
    let excluded = next
        .excluded_folders
        .iter()
        .filter(|p| !config.excluded_folders.contains(p))
        .map(RawPath::path);
    let included = next
        .included_folders
        .iter()
        .filter(|p| !config.included_folders.contains(p))
        .map(RawPath::path);
    roots.chain(excluded).chain(included).collect()
}
fn config_monitors(config: &IndexConfig) -> bool {
    config.roots.iter().any(|r| r.enabled && r.monitor)
}
/// How long the start-up check waits: until the system has been up `delay`
/// seconds, if there is a saved index to serve meanwhile. An unknown uptime
/// counts as a fresh boot, so the wait errs towards leaving the disk alone.
fn startup_hold(delay: u64, uptime: Option<Duration>, have_index: bool) -> Option<Duration> {
    let wait = Duration::from_secs(delay).saturating_sub(uptime.unwrap_or_default());
    (have_index && !wait.is_zero()).then_some(wait)
}
/// Time since the system booted (`/proc/uptime`), not since login.
fn system_uptime() -> Option<Duration> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = text.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}
fn reset_deadlines(config: &IndexConfig, deadlines: &mut BTreeMap<PathBuf, u64>) {
    deadlines.clear();
    for root in config.roots.iter().filter(|r| r.enabled) {
        if let Some(next) = root.schedule.next_after(index::now()) {
            deadlines.insert(root.path.path(), next);
        }
    }
}
/// After a start-up catch-up, how long a scheduled rescan that was missed
/// while Amalgam Search was not running waits, so it does not compete with
/// the rest of the login.
const MISSED_RESCAN_DELAY: u64 = 600;
fn catch_up_missed_rescans(
    config: &IndexConfig,
    snapshot: &Snapshot,
    deadlines: &mut BTreeMap<PathBuf, u64>,
) {
    let time = index::now();
    for root in config.roots.iter().filter(|r| r.enabled) {
        let walked = snapshot.walked_at(&root.path.0);
        if root
            .schedule
            .next_after(walked)
            .is_some_and(|due| due <= time)
        {
            deadlines.insert(root.path.path(), time + MISSED_RESCAN_DELAY);
        }
    }
}
/// How long small updates may stay unsaved. After a crash, start-up finds
/// them again through their folders' changed times (and files changed in
/// place at the next full walk), so they are delayed, never lost.
const SAVE_DELAY: Duration = Duration::from_secs(300);
/// A delta this old is merged into a new saved index (`compaction_due`).
const COMPACT_AFTER: Duration = Duration::from_secs(3600);
/// A delta with this many rows (removed plus added), or 2% of the index if
/// more, is merged sooner.
const COMPACT_ROWS: usize = 50_000;
/// A delta log this large is merged sooner.
const COMPACT_LOG_BYTES: u64 = 32 << 20;
struct Worker {
    dir: PathBuf,
    state: Shared,
    settings: Arc<RwLock<Settings>>,
    config: ConfigStore,
    signals: Arc<Signals>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    rx: mpsc::Receiver<Command>,
    tx: mpsc::SyncSender<Command>,
    loader: Arc<Loader>,
}
impl Worker {
    fn run(&mut self) -> Result<()> {
        let dir = &self.dir;
        let state = &self.state;
        let signals = &self.signals;
        let mut config = self.settings.read().unwrap().index.clone();
        if store::remove_legacy(dir).unwrap_or(false) {
            state.write().unwrap().status.message = "Upgrading the index format…".into();
        }
        let mut current = Arc::new(match store::load(dir) {
            Ok(s) => s,
            Err(e) => {
                store::quarantine(dir).context("Cannot preserve unreadable cache")?;
                state.write().unwrap().status.message = format!("Rebuilding unreadable cache: {e}");
                Snapshot::default()
            }
        });
        if index::root_paths(&current.roots) == config.paths() {
            let mut s = state.write().unwrap();
            s.snapshot = current.clone();
            s.status.entries = current.len();
            s.status.generation = current.generation;
        }
        // Searches waiting for the saved index may go ahead (with an empty
        // one if it was unreadable or made for other folders).
        self.loader.set_ready();
        let overflow = Arc::new(AtomicBool::new(false));
        let over = overflow.clone();
        let wake = thread::current();
        let data = dir.to_path_buf();
        let tx = self.tx.clone();
        let event_policy = Arc::new(RwLock::new(EventPolicy::new(&config)?));
        let policy = event_policy.clone();
        let watcher = Watcher::new(move |signal| {
            match signal {
                Signal::Overflow => over.store(true, Ordering::Relaxed),
                Signal::Changed(paths) => {
                    let policy = policy.read().unwrap();
                    let paths: Vec<_> = paths
                        .into_iter()
                        .filter(|p| policy.accepts(p, &data))
                        .collect();
                    if paths.is_empty() {
                        return;
                    }
                    if tx.try_send(Command::Event(paths)).is_err() {
                        over.store(true, Ordering::Relaxed);
                    }
                }
            }
            wake.unpark();
        })
        .ok();
        if watcher.is_none() && config_monitors(&config) {
            state.write().unwrap().status.watch_errors = vec![
                "Native monitoring unavailable; periodic fallback scans are active".to_owned(),
            ];
        }
        watch_mounts(self.tx.clone(), thread::current(), self.stop.clone());
        let journal = crate::journal::Journal::new(dir);
        let _ = journal.trim(index::now() as i64);
        state.write().unwrap().status.offline = index::offline_roots(&config);
        let mut sweep = 0_u32;
        let mut deadlines = BTreeMap::new();
        reset_deadlines(&config, &mut deadlines);
        // A saved index made with the same settings only needs its changed
        // folders read again (`index::quick_scan`); otherwise walk everything.
        let mut quick = index::root_paths(&current.roots) == config.paths()
            && !current.entries.is_empty()
            && current.saved_at > 0
            && current.config == config.fingerprint();
        let mut full = !quick;
        // A quick check made only to catch what monitoring missed: it leaves
        // the watches alone and the pending event paths for the next update.
        let mut check = false;
        let mut changed = BTreeSet::new();
        let mut dirty: Option<Instant> = None;
        // Changes since the last save. Full scans save at once; smaller
        // updates are batched (like Everything) and saved on exit.
        let mut unsaved: Option<Instant> = None;
        // When the current delta began (the first update since the last
        // save); it is merged into a new saved index by `compaction_due`.
        let mut delta_since: Option<Instant> = delta_began(&current);
        // Cost of the last incremental update. During bursts of changes the
        // next update waits ten times as long, keeping background CPU low.
        let mut update_cost = Duration::ZERO;
        let mut fallback = index::now() + config.fallback_rescan_seconds;
        // Dormant start-up: serve the saved index and leave the disk alone
        // until the system has been up long enough (Rescan or Resume end the
        // wait). Without a saved index there is nothing to serve, so scan now.
        let mut held_until = startup_hold(
            config.startup_scan_delay_seconds,
            system_uptime(),
            !current.entries.is_empty(),
        )
        .map(|wait| Instant::now() + wait);
        if let Some(until) = held_until {
            let minutes = until
                .saturating_duration_since(Instant::now())
                .as_secs()
                .div_ceil(60);
            let mut s = state.write().unwrap();
            // Loaded and answering searches: idle, not loading.
            s.status.phase = "idle".into();
            s.status.message =
                format!("Saved index; checking for changes in {minutes} min (or run: ams rescan)");
            drop(s);
            signals.notify(state);
        }
        // Unloaded while idle (`unload_after_idle_seconds`): `current` is then
        // empty until something needs it, and loaded back from disk.
        let mut unloaded = false;
        // Kernel change data (`changes`): which saved index the btrfs
        // generations belong to, and the generations for the next save.
        let mut marks = load_marks(dir);
        let mut fresh_marks = Marks::default();
        let mut kernel_notes: Vec<String> = Vec::new();
        'run: while !self.stop.load(Ordering::Relaxed) {
            let commands: Vec<Command> = self.rx.try_iter().collect();
            // A settings change looks at the index, so bring it back first.
            if unloaded && !commands.is_empty() {
                current = self.loader.get(state)?;
                unloaded = false;
            }
            for command in commands {
                match command {
                    Command::Stop => break 'run,
                    Command::Settings(next) => {
                        let index_changed = next.index != config;
                        // Timing settings (schedules, delays, idle unload)
                        // change no entries, so they need no walk.
                        let rules_changed = next.index.fingerprint() != config.fingerprint();
                        // Added roots, exclusions and exceptions only change
                        // their own paths, which are scanned on their own;
                        // any other change re-walks everything.
                        let added = added_paths(&config, &next.index);
                        let only_added = !added.is_empty();
                        *self.settings.write().unwrap() = *next;
                        if index_changed {
                            config = self.settings.read().unwrap().index.clone();
                            *event_policy.write().unwrap() = EventPolicy::new(&config)?;
                            reset_deadlines(&config, &mut deadlines);
                            if !rules_changed {
                                // The same entries: nothing to read again.
                            } else if only_added && !current.entries.is_empty() {
                                changed.extend(added);
                                dirty = Some(Instant::now() - Duration::from_secs(60));
                            } else {
                                // The full scan re-watches folders and drops the rest.
                                full = true;
                            }
                            state.write().unwrap().status.offline = index::offline_roots(&config);
                        }
                        signals.notify(state);
                    }
                    Command::Mounts => {
                        let outcome = self.mounts_changed(&mut config, &mut changed);
                        if outcome.is_some() {
                            *event_policy.write().unwrap() = EventPolicy::new(&config)?;
                            reset_deadlines(&config, &mut deadlines);
                        }
                        if !changed.is_empty() {
                            dirty = Some(Instant::now() - Duration::from_secs(60));
                        }
                        state.write().unwrap().status.offline = index::offline_roots(&config);
                        signals.notify(state);
                    }
                    Command::Rescan(root) => {
                        // Asked for by name: no reason to keep waiting.
                        held_until = None;
                        match root {
                            Some(path) => {
                                if config.paths().contains(&path) {
                                    changed.insert(path);
                                    dirty = Some(Instant::now() - Duration::from_secs(60));
                                }
                            }
                            None => full = true,
                        }
                    }
                    Command::Pause(value) => {
                        let mut s = state.write().unwrap();
                        s.status.paused = value;
                        s.status.phase = if value { "paused" } else { "scanning" }.into();
                        s.status.scanning = false;
                        s.status.message = if value {
                            "Indexing paused"
                        } else {
                            "Resuming and reconciling…"
                        }
                        .into();
                        drop(s);
                        if !value {
                            full = true;
                            held_until = None;
                        }
                        signals.notify(state);
                    }
                    Command::Event(paths) => {
                        changed.extend(paths);
                        dirty.get_or_insert_with(Instant::now);
                        if changed.len() > 50_000 {
                            full = true;
                            changed.clear();
                        }
                    }
                }
            }
            self.interrupt.store(false, Ordering::Relaxed);
            if self.paused.load(Ordering::Relaxed) {
                thread::park();
                continue;
            }
            let time = index::now();
            for (root, due) in deadlines.iter_mut() {
                if *due <= time {
                    changed.insert(root.clone());
                    dirty = Some(Instant::now() - Duration::from_secs(60));
                    if let Some(policy) = config.roots.iter().find(|r| r.path.path() == *root) {
                        *due = policy.schedule.next_after(time).unwrap_or(u64::MAX);
                    }
                }
            }
            // Monitoring that can miss changes: no watcher at all, or a folder
            // refused for a reason other than permission (the watch limit).
            // Folders nobody can read are listed in the status bar but are
            // no reason to look again: a scan cannot read them either.
            let degraded = match &watcher {
                Some(watcher) => watcher.needs_fallback(),
                None => !state.read().unwrap().status.watch_errors.is_empty(),
            };
            if overflow.swap(false, Ordering::Relaxed) {
                // Events were dropped: any folder may have changed.
                full = true;
                fallback = time + config.fallback_rescan_seconds;
            } else if degraded && time >= fallback {
                // The same check as after a restart: only folders whose date
                // (or kernel change record) differs are read again.
                quick = true;
                check = !full;
                fallback = time + config.fallback_rescan_seconds;
            }
            let wait = Duration::from_millis(config.event_debounce_ms).max(update_cost * 10);
            let ready = dirty.is_some_and(|t| t.elapsed() >= wait);
            let held = held_until.is_some_and(|until| Instant::now() < until);
            if !held {
                held_until = None;
            }
            if !held && (full || quick || ready) {
                quick &= !full;
                check &= quick;
                if unloaded {
                    current = self.loader.get(state)?;
                    unloaded = false;
                }
                {
                    let mut s = state.write().unwrap();
                    s.status.scanning = true;
                    s.status.phase = "scanning".into();
                    s.status.visited = 0;
                    s.status.message = if full {
                        "Reconciling folders…"
                    } else if quick {
                        "Checking folders for changes…"
                    } else {
                        "Updating changed paths…"
                    }
                    .into();
                }
                signals.notify(state);
                let cancel = || {
                    self.stop.load(Ordering::Relaxed)
                        || self.paused.load(Ordering::Relaxed)
                        || self.interrupt.load(Ordering::Relaxed)
                };
                let last = Mutex::new(Instant::now());
                let progress = |visited| {
                    let mut last = last.lock().unwrap();
                    if last.elapsed() >= Duration::from_millis(150) {
                        *last = Instant::now();
                        state.write().unwrap().status.visited = visited;
                        signals.notify(state);
                    }
                };
                let update_started = Instant::now();
                if (full || quick)
                    && !check
                    && let Some(watcher) = &watcher
                {
                    sweep = watcher.begin_sweep();
                }
                let add_watch = |folder: &Path| {
                    if let Some(watcher) = &watcher {
                        watcher.add(folder, sweep);
                    }
                };
                // A quick scan skips the watch of a subtree it finds unchanged,
                // so one that ended a sweep would drop those watches: the
                // periodic check does not touch them at all.
                let hook: index::WatchHook = watcher
                    .as_ref()
                    .filter(|_| !check)
                    .map(|_| &add_watch as &dyn Fn(&Path));
                // Asked before reading, so nothing that changes meanwhile is
                // missed next time. A root the helper cannot answer for is
                // checked by date, as before.
                kernel_notes.clear();
                // A whole walk or check reads the whole table: pending
                // changes are merged into it first.
                // So does an update too large for a delta, which copies the
                // table. The merged table is not what is on disk, so it is
                // saved the old way and nothing is logged against it.
                let small = !full
                    && !quick
                    && crate::service::suits_delta(&current, &changed, COMPACT_ROWS);
                if !small && current.delta.as_deref().is_some_and(|d| !d.is_empty()) {
                    current = Arc::new(current.compacted());
                    unsaved.get_or_insert_with(Instant::now);
                }
                let mut logged_changes = None;
                let known = if full || quick {
                    kernel_changes(
                        Path::new(crate::changes::SOCKET),
                        &config,
                        &current,
                        &marks,
                        quick,
                        &mut fresh_marks,
                        &mut kernel_notes,
                        &cancel,
                    )
                } else {
                    HashMap::new()
                };
                let next = if full {
                    index::scan_config_watched(
                        &config,
                        dir,
                        current.generation + 1,
                        None,
                        Some(&current.entries),
                        &cancel,
                        &progress,
                        hook,
                    )?
                } else if quick {
                    index::quick_scan_with(
                        &config, dir, &current, &known, &cancel, &progress, hook,
                    )?
                } else if small {
                    // Only the changed folders are read again, into the delta;
                    // the delta log keeps them across a restart.
                    crate::service::reconcile_delta(
                        &current, &changed, &config, dir, &cancel, &progress, hook,
                    )?
                    .map(|update| {
                        log_update(dir, &current, &update, &mut unsaved, &mut marks);
                        delta_since.get_or_insert_with(Instant::now);
                        logged_changes = Some(update.changes);
                        update.snapshot
                    })
                } else {
                    // A whole NTFS root (its scheduled rescan) is read from the
                    // volume's file table by the root helper rather than walked:
                    // walking makes the kernel cache every file (~5 GB of slab
                    // for this drive). The other changes, and a root the helper
                    // cannot answer for, are read as before.
                    let rescanned = rescan_ntfs_roots(
                        &config,
                        dir,
                        &current,
                        &changed,
                        &cancel,
                        &mut kernel_notes,
                    )?;
                    match rescanned {
                        NtfsRescan::Cancelled => None,
                        NtfsRescan::Done { snapshot, rest } if rest.is_empty() => Some(snapshot),
                        NtfsRescan::Done { snapshot, rest } => crate::service::reconcile_watched(
                            &snapshot, &rest, &config, dir, &cancel, &progress, hook,
                        )?,
                        NtfsRescan::None => crate::service::reconcile_watched(
                            &current, &changed, &config, dir, &cancel, &progress, hook,
                        )?,
                    }
                    .inspect(|_| {
                        unsaved.get_or_insert_with(Instant::now);
                    })
                };
                if let Some(watcher) = &watcher {
                    if (full || quick) && !check && next.is_some() {
                        watcher.finish_sweep(sweep);
                    }
                    let (mut errors, failed) = watcher.errors();
                    if failed > errors.len() {
                        errors.push(format!("{failed} folders are not monitored"));
                    }
                    let mut s = state.write().unwrap();
                    s.status.watch_errors = errors;
                    s.status.watched = watcher.count();
                }
                if !full {
                    update_cost = update_started.elapsed().min(Duration::from_secs(3));
                }
                if let Some(mut next) = next {
                    // What changed on disk goes to the history; an update
                    // caused by other settings (roots, exclusions) does not.
                    if next.config == current.config
                        && next.roots == current.roots
                        && !current.entries.is_empty()
                    {
                        // A delta update found its changes as it went.
                        let changes = logged_changes.take().unwrap_or_else(|| {
                            let targets: Option<Vec<PathBuf>> =
                                (!full && !quick).then(|| changed.iter().cloned().collect());
                            crate::journal::diff(
                                &current.entries,
                                &next.entries,
                                targets.as_deref(),
                                index::now() as i64,
                            )
                        });
                        if let Err(e) = journal.append(&changes) {
                            state.write().unwrap().status.message =
                                format!("Cannot record changes: {e}");
                        }
                    }
                    let persisted = if full || quick {
                        {
                            let mut s = state.write().unwrap();
                            s.status.phase = "saving".into();
                            s.status.visited = next.len();
                            s.status.message = "Saving index…".into();
                        }
                        signals.notify(state);
                        let result = store::save(dir, &next);
                        unsaved = if let Ok(saved_at) = result {
                            marks = Marks {
                                index_generation: next.generation,
                                ..std::mem::take(&mut fresh_marks)
                            };
                            save_marks(dir, &marks);
                            // The saved time, for the delta log, even if
                            // the table stays on the heap.
                            next.saved_at = saved_at;
                            if let Some(mapped) = mapped(dir, &next) {
                                next = mapped;
                            }
                            delta_since = None;
                            None
                        } else {
                            Some(Instant::now())
                        };
                        result.map(|_| ())
                    } else {
                        // A delta update: logged (or marked unsaved) above.
                        Ok(())
                    };
                    current = Arc::new(next);
                    let mut s = state.write().unwrap();
                    s.snapshot = current.clone();
                    s.unloaded = false;
                    s.status.scanning = false;
                    s.status.phase = "idle".into();
                    s.status.entries = current.len();
                    s.status.generation = current.generation;
                    s.status.last_scan = current.scanned_at;
                    s.status.errors = current.errors.clone();
                    s.status.error_count = current.error_count;
                    s.status.offline = index::offline_roots(&config);
                    s.status.message = match persisted {
                        Ok(()) if config.paths().is_empty() => {
                            "Add a folder to start indexing".into()
                        }
                        Ok(()) if kernel_notes.is_empty() => "Index is up to date".into(),
                        Ok(()) => format!(
                            "Index is up to date (checked by date: {})",
                            kernel_notes.join("; ")
                        ),
                        Err(e) => format!("Index in memory; save failed: {e}"),
                    };
                    drop(s);
                    signals.notify(state);
                    // The previous index was just released; hand freed pages back.
                    release_memory();
                    if full {
                        reset_deadlines(&config, &mut deadlines);
                    }
                    if quick {
                        catch_up_missed_rescans(&config, &current, &mut deadlines);
                    }
                    full = false;
                    quick = false;
                    // Event paths that came in before the check were not read
                    // by it (it looks at dates): the next update takes them.
                    if !check {
                        changed.clear();
                        dirty = None;
                    }
                    check = false;
                } else {
                    full = true;
                    state.write().unwrap().status.scanning = false;
                    signals.notify(state);
                    continue;
                }
            }
            // Unsaved changes are saved after a while; logged ones (the
            // delta) when the delta is large or an hour old.
            if unsaved.is_some_and(|since| since.elapsed() >= SAVE_DELAY)
                || (!unloaded && compaction_due(dir, &current, delta_since))
            {
                match save_compacted(dir, &current) {
                    Ok(saved) => {
                        unsaved = None;
                        delta_since = None;
                        // Later than the marks, so they still hold for it.
                        marks.index_generation = saved.generation;
                        save_marks(dir, &marks);
                        current = Arc::new(saved);
                        state.write().unwrap().snapshot = current.clone();
                        // The heap copy goes once searches using it end.
                        release_memory();
                    }
                    Err(e) => {
                        unsaved = Some(Instant::now());
                        state.write().unwrap().status.message =
                            format!("Index in memory; save failed: {e}");
                        signals.notify(state);
                    }
                }
            }
            let deadline = deadlines
                .values()
                .copied()
                .min()
                .unwrap_or(u64::MAX)
                .min(if degraded { fallback } else { u64::MAX });
            let mut scheduled = Duration::from_secs(deadline.saturating_sub(index::now()))
                .min(Duration::from_secs(86400));
            if let Some(since) = unsaved {
                scheduled = scheduled.min(SAVE_DELAY.saturating_sub(since.elapsed()));
            }
            if let Some(since) = delta_since.filter(|_| !unloaded) {
                scheduled = scheduled.min(COMPACT_AFTER.saturating_sub(since.elapsed()));
            }
            // Idle with nothing pending: free the index; the next search or
            // change loads it back from disk (about 0.2 s).
            let idle_limit = config.unload_after_idle_seconds;
            let settled = !unloaded
                && idle_limit > 0
                && unsaved.is_none()
                && dirty.is_none()
                && changed.is_empty()
                && !full
                && !quick;
            if settled {
                let last = self.loader.last_search.load(Ordering::Relaxed);
                let left = (last + idle_limit).saturating_sub(index::now());
                if left == 0 {
                    current = Arc::new(Snapshot::default());
                    let mut s = state.write().unwrap();
                    s.snapshot = Arc::new(Snapshot::default());
                    s.unloaded = true;
                    drop(s);
                    unloaded = true;
                    release_memory();
                } else {
                    scheduled = scheduled.min(Duration::from_secs(left));
                }
            }
            let wait = Duration::from_millis(config.event_debounce_ms).max(update_cost * 10);
            let delay = match held_until {
                // Pending changes wait for the hold too, so do not wake for them.
                Some(until) => until
                    .saturating_duration_since(Instant::now())
                    .min(scheduled),
                None => dirty
                    .map(|t| wait.saturating_sub(t.elapsed()))
                    .unwrap_or(scheduled)
                    .min(scheduled),
            };
            thread::park_timeout(delay.max(Duration::from_millis(1)));
        }
        if unloaded && !changed.is_empty() {
            current = self.loader.get(state)?;
        }
        // Changes that arrived just before quitting are applied first, so
        // the saved index does not miss them.
        // They go into the delta log like any update, so quitting does not
        // rewrite the whole index; only changes not in the log are saved.
        // A large burst, or an index that is being saved anyway, takes the
        // old way: one merged copy, saved below.
        let small =
            unsaved.is_none() && crate::service::suits_delta(&current, &changed, COMPACT_ROWS);
        if !changed.is_empty() && changed.len() <= 1000 && small {
            if let Ok(Some(update)) = crate::service::reconcile_delta(
                &current,
                &changed,
                &config,
                dir,
                &|| false,
                &|_| {},
                None,
            ) {
                log_update(dir, &current, &update, &mut unsaved, &mut marks);
                current = Arc::new(update.snapshot);
            }
        } else if !changed.is_empty()
            && changed.len() <= 1000
            && let Ok(Some(next)) = crate::service::reconcile_watched(
                &current.compacted(),
                &changed,
                &config,
                dir,
                &|| false,
                &|_| {},
                None,
            )
        {
            current = Arc::new(next);
            unsaved.get_or_insert_with(Instant::now);
        }
        if unsaved.is_some() {
            store::save(dir, &current)?;
            marks.index_generation = current.generation;
            save_marks(dir, &marks);
        }
        Ok(())
    }
}

/// Each btrfs root's generation when the saved index was last brought up to
/// date, and which saved index that was (by its generation number). Kept
/// next to the index as `kernel-marks.json`.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Marks {
    index_generation: u64,
    btrfs: BTreeMap<PathBuf, u64>,
    ntfs: BTreeMap<PathBuf, WriteMark>,
}

/// Whether anything was written to a volume since the mark, without reading
/// it: the kernel counts the sectors written to each block device
/// (`/sys/dev/block/MAJ:MIN/stat`, field 7), whoever writes, and nothing on an
/// NTFS disk records Linux's writes. The counter restarts at boot, hence the
/// boot id and the device's sequence number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WriteMark {
    boot_id: String,
    diskseq: u64,
    sectors_written: u64,
}
/// The write mark of the volume mounted at `mount`, after its cached writes
/// reach the device (`syncfs`), or None where the counters cannot be read.
fn write_mark(mount: &Path) -> Option<WriteMark> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let dir = std::fs::File::open(mount).ok()?;
    // SAFETY: `dir` is an open descriptor.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } < 0 {
        return None;
    }
    let dev = dir.metadata().ok()?.dev();
    // glibc's encoding of dev_t.
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let sys = format!("/sys/dev/block/{major}:{minor}");
    let read = |file: &str| std::fs::read_to_string(format!("{sys}/{file}")).ok();
    Some(WriteMark {
        boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_owned(),
        diskseq: read("diskseq")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0),
        sectors_written: sectors_written(&read("stat")?)?,
    })
}
/// Field 7 of a block device's `stat` file.
fn sectors_written(stat: &str) -> Option<u64> {
    stat.split_whitespace().nth(6)?.parse().ok()
}
const MARKS: &str = "kernel-marks.json";
fn load_marks(dir: &Path) -> Marks {
    std::fs::read(dir.join(MARKS))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
/// Losing the marks only costs one check by date, so a failure is ignored.
fn save_marks(dir: &Path, marks: &Marks) {
    if let Ok(json) = serde_json::to_vec(marks) {
        let _ = crate::config::atomic_write(&dir.join(MARKS), &json);
    }
}

const BTRFS_MAGIC: i64 = 0x9123_683E;
const NTFS_MAGIC: i64 = 0x5346_544E;
fn filesystem_type(path: &Path) -> Option<i64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero statfs is valid, and the kernel fills it in.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid C string and `stat` is writable.
    (unsafe { libc::statfs(path.as_ptr(), &mut stat) } == 0).then_some(stat.f_type as i64)
}

/// What the kernel reports for each root since the saved index, for
/// `index::quick_scan_with`: an NTFS volume nothing was written to is kept as
/// saved, other changes come from the root helper (`ams-changes`). With
/// `apply` false (a full walk) only the marks for the next start are taken
/// (into `fresh`). A root missing here is checked by date; why goes to
/// `notes`. Without the helper installed it is not asked. `cancel` stops the
/// wait for the helper's answer (a quit, a pause).
#[allow(clippy::too_many_arguments)] // the check's inputs and outputs, plus cancel
fn kernel_changes(
    socket: &Path,
    config: &IndexConfig,
    current: &Snapshot,
    marks: &Marks,
    apply: bool,
    fresh: &mut Marks,
    notes: &mut Vec<String>,
    cancel: &dyn Fn() -> bool,
) -> HashMap<PathBuf, index::Known> {
    use crate::changes::{Answer, Request};
    // Stopping (quit, SIGTERM, a pause) gives up waiting for the helper.
    let ask = |socket: &Path, request: &Request| crate::changes::ask_until(socket, request, cancel);
    let mut known = HashMap::new();
    *fresh = Marks::default();
    let helper = socket.exists();
    let valid = marks.index_generation == current.generation;
    for root in config
        .roots
        .iter()
        .filter(|r| r.enabled && r.recursive && r.list.is_none())
    {
        let path = root.path.path();
        let kind = filesystem_type(&path);
        if kind == Some(NTFS_MAGIC)
            && let Some(mark) = write_mark(&path)
        {
            // Taken before anything is read, like a btrfs generation.
            let untouched = valid && marks.ntfs.get(&path) == Some(&mark);
            fresh.ntfs.insert(path.clone(), mark);
            if apply && untouched {
                // Nothing at or below the root changed: kept as saved.
                known.insert(path, index::Known::Folders(Vec::new()));
                continue;
            }
        }
        if !helper {
            continue;
        }
        let answer = match kind {
            Some(BTRFS_MAGIC) => {
                // Without a mark for this index, ask only for the generation.
                let since = valid.then(|| marks.btrfs.get(&path).copied()).flatten();
                let request = Request::Btrfs {
                    folder: path.clone(),
                    since: since.filter(|_| apply).unwrap_or(u64::MAX),
                };
                ask(socket, &request).map(|answer| match answer {
                    Answer::Folders {
                        generation,
                        mut folders,
                    } => {
                        fresh.btrfs.insert(path.clone(), generation);
                        // A generation that went back: the filesystem was
                        // recreated or restored, so its changes are unknown.
                        if !since.is_some_and(|s| apply && generation >= s) {
                            return None;
                        }
                        folders.sort();
                        Some(index::Known::Folders(folders))
                    }
                    Answer::Records(_) => None,
                })
            }
            Some(NTFS_MAGIC) if apply => ask(
                socket,
                &Request::Ntfs {
                    mount: path.clone(),
                },
            )
            .and_then(|answer| match answer {
                // A volume always has files; none means the read went wrong
                // (a misread $MFT length), and trusting it would empty the root.
                Answer::Records(records) if records.is_empty() => {
                    anyhow::bail!("the helper read no files from the volume")
                }
                Answer::Records(records) => Ok(Some(index::Known::Records(records))),
                Answer::Folders { .. } => Ok(None),
            }),
            _ => continue,
        };
        match answer {
            Ok(Some(k)) => {
                known.insert(path, k);
            }
            Ok(None) => {}
            Err(e) => notes.push(format!("{}: {e:#}", path.display())),
        }
    }
    known
}

/// What `rescan_ntfs_roots` did.
enum NtfsRescan {
    /// No changed path was a whole NTFS root the helper answered for.
    None,
    /// The answered roots, rescanned; `rest` is what is left to read.
    Done {
        snapshot: Snapshot,
        rest: BTreeSet<PathBuf>,
    },
    Cancelled,
}

/// The whole NTFS roots among `changed` (a root's scheduled rescan),
/// rescanned from the root helper's reading of their master file table
/// (`index::rescan_root_from_records`), so no folder is walked. A root the
/// helper cannot answer for stays in `rest` (walked as before), with why in
/// `notes`. `current` must have no delta.
fn rescan_ntfs_roots(
    config: &IndexConfig,
    dir: &Path,
    current: &Snapshot,
    changed: &BTreeSet<PathBuf>,
    cancel: &dyn Fn() -> bool,
    notes: &mut Vec<String>,
) -> Result<NtfsRescan> {
    use crate::changes::{Answer, Request};
    let socket = Path::new(crate::changes::SOCKET);
    if !socket.exists() {
        return Ok(NtfsRescan::None);
    }
    let mut snapshot: Option<Snapshot> = None;
    let mut rest = changed.clone();
    for root in config
        .roots
        .iter()
        .filter(|r| r.enabled && r.recursive && r.list.is_none())
    {
        let path = root.path.path();
        if !changed.contains(&path) || filesystem_type(&path) != Some(NTFS_MAGIC) {
            continue;
        }
        let request = Request::Ntfs {
            mount: path.clone(),
        };
        let records = match crate::changes::ask_until(socket, &request, cancel) {
            // A volume always has files; none means the read went wrong.
            Ok(Answer::Records(records)) if !records.is_empty() => records,
            Ok(_) => {
                notes.push(format!(
                    "{}: the helper read no files from the volume",
                    path.display()
                ));
                continue;
            }
            Err(e) => {
                notes.push(format!("{}: {e:#}", path.display()));
                continue;
            }
        };
        let from = snapshot.as_ref().unwrap_or(current);
        match index::rescan_root_from_records(config, dir, from, &path, &records, cancel)? {
            Some(next) => {
                snapshot = Some(next);
                rest.remove(&path);
            }
            None => return Ok(NtfsRescan::Cancelled),
        }
    }
    Ok(match snapshot {
        Some(snapshot) => NtfsRescan::Done { snapshot, rest },
        None => NtfsRescan::None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kernel_marks_round_trip_and_no_helper_means_no_questions() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_marks(dir.path()), Marks::default());
        let marks = Marks {
            index_generation: 7,
            btrfs: BTreeMap::from([(PathBuf::from("/home/u"), 564_607)]),
            ntfs: BTreeMap::from([(
                PathBuf::from("/mnt/w"),
                WriteMark {
                    boot_id: "b".into(),
                    diskseq: 6,
                    sectors_written: 25_004_911,
                },
            )]),
        };
        save_marks(dir.path(), &marks);
        assert_eq!(load_marks(dir.path()), marks);
        // Without the helper's socket every root is checked by date.
        let config = IndexConfig::from_roots(&[dir.path().to_path_buf()]);
        let (mut fresh, mut notes) = (
            Marks {
                index_generation: 9,
                ..Marks::default()
            },
            Vec::new(),
        );
        let known = kernel_changes(
            &dir.path().join("no-such.sock"),
            &config,
            &Snapshot::default(),
            &marks,
            true,
            &mut fresh,
            &mut notes,
            &|| false,
        );
        assert!(known.is_empty() && fresh == Marks::default() && notes.is_empty());
        // Marks saved before NTFS marks existed still load.
        std::fs::write(
            dir.path().join(MARKS),
            br#"{"index_generation":3,"btrfs":{"/home/u":5}}"#,
        )
        .unwrap();
        assert_eq!(load_marks(dir.path()).index_generation, 3);
    }
    #[test]
    fn sectors_written_is_field_seven_of_a_block_stat() {
        let stat = " 3969228        0 148207232  1197275   124343        0 25004911  8921866 \
                    0   294452 10119141        0        0        0        0        0        0";
        assert_eq!(sectors_written(stat), Some(25_004_911));
        assert_eq!(sectors_written("1 2 3"), None);
    }
    #[test]
    fn start_up_check_waits_until_the_delay_after_boot() {
        let s = Duration::from_secs;
        // 3 minutes after boot with a 10-minute delay: wait 7 more.
        assert_eq!(startup_hold(600, Some(s(180)), true), Some(s(420)));
        // Already past the delay, no delay set, or nothing saved to serve.
        assert_eq!(startup_hold(600, Some(s(900)), true), None);
        assert_eq!(startup_hold(0, Some(s(5)), true), None);
        assert_eq!(startup_hold(600, Some(s(5)), false), None);
        // Unknown uptime: treated as a fresh boot.
        assert_eq!(startup_hold(600, None, true), Some(s(600)));
        assert!(system_uptime().is_some_and(|u| u > Duration::ZERO));
    }
    #[test]
    fn missed_rescans_wait_after_start_up() {
        let mut config = IndexConfig::from_roots(&[PathBuf::from("/a"), PathBuf::from("/b")]);
        config.roots[0].schedule = crate::config::Schedule::Interval { seconds: 3600 };
        config.roots[1].schedule = crate::config::Schedule::Interval { seconds: 3600 };
        let mut snapshot = Snapshot {
            roots: vec![b"/a".to_vec(), b"/b".to_vec()],
            ..Snapshot::default()
        };
        snapshot.walked = vec![
            (b"/a".to_vec(), index::now() - 7200),
            (b"/b".to_vec(), index::now()),
        ];
        let mut deadlines = BTreeMap::new();
        reset_deadlines(&config, &mut deadlines);
        catch_up_missed_rescans(&config, &snapshot, &mut deadlines);
        let now = index::now();
        // /a missed its hourly rescan: it runs ten minutes from now, not at once.
        assert!((now + MISSED_RESCAN_DELAY).abs_diff(deadlines[&PathBuf::from("/a")]) <= 2);
        // /b was walked just now: its next rescan is an hour away.
        assert!(deadlines[&PathBuf::from("/b")] >= now + 3500);
    }
}
