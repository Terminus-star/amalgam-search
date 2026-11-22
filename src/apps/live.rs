//! The application list a running server answers `search_apps` from: read on
//! the first request (which waits for it), then kept current by watching only
//! the XDG `applications/` folders and `~/.config/menus` (kmenuedit's menu).
//! A change re-reads the whole list (a few hundred small files).
//!
//! Started lazily because only the launcher asks for apps: the GUI, the TUI
//! and `ams search` never pay for it. If the watches cannot be added (the
//! inotify limit, say), each request checks the files' modification times
//! instead, so the list is never silently out of date.
//!
//! The watcher thread sleeps in `poll` until there are events or the stop
//! pipe is written (no periodic wake-ups), and is stopped and joined when the
//! index is dropped (with the server).
use super::{Apps, desktop::Env};
use anyhow::{Result, bail};
use inotify::{Inotify, WatchMask};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

/// The app list's state, in `status.apps`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppsStatus {
    /// `off` (not asked for yet), `loading` or `ready`.
    pub phase: String,
    /// How many apps the list has.
    pub count: usize,
    /// Whether changes are watched (else checked by date on each request).
    pub watching: bool,
}

/// How long the first request waits for the list.
const FIRST_LOAD: Duration = Duration::from_secs(10);
/// After a change, more events within this long are taken together.
const SETTLE: Duration = Duration::from_millis(300);
/// How long activity scores are reused before KDE's database is read again.
const USAGE_FOR: Duration = Duration::from_secs(5);

const MASK: WatchMask = WatchMask::CREATE
    .union(WatchMask::DELETE)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::CLOSE_WRITE)
    .union(WatchMask::ATTRIB)
    .union(WatchMask::ONLYDIR)
    .union(WatchMask::DONT_FOLLOW);

pub struct AppIndex {
    shared: Arc<Shared>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    /// Written to stop the watcher thread.
    stop: Mutex<Option<OwnedFd>>,
}

struct Shared {
    env: Env,
    state: Mutex<State>,
    loaded: Condvar,
}

/// Activity scores, when they were read, and for which activity.
type CachedUsage = (Instant, Option<String>, Arc<HashMap<String, f64>>);

#[derive(Default)]
struct State {
    started: bool,
    apps: Option<Arc<Apps>>,
    watching: bool,
    /// Modification times of what the list was read from, for the date check
    /// when nothing is watched.
    stamp: Vec<(PathBuf, Option<SystemTime>)>,
    usage: Option<CachedUsage>,
}

impl AppIndex {
    pub fn new(env: Env) -> Self {
        Self {
            shared: Arc::new(Shared {
                env,
                state: Mutex::new(State::default()),
                loaded: Condvar::new(),
            }),
            thread: Mutex::new(None),
            stop: Mutex::new(None),
        }
    }

    /// The current list; the first call starts reading it (and watching) and
    /// waits for it.
    pub fn apps(&self) -> Result<Arc<Apps>> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.started {
            state.started = true;
            drop(state);
            self.start()?;
            state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        }
        let deadline = Instant::now() + FIRST_LOAD;
        while state.apps.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("The application list is still being read");
            }
            state = self
                .shared
                .loaded
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        // Not watched: re-read when a file or folder changed since.
        if !state.watching && stamp(&self.shared.env) != state.stamp {
            drop(state);
            self.shared.reload();
            state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        }
        Ok(state.apps.clone().unwrap_or_default())
    }

    /// KDE's activity scores for `activity`, read at most every `USAGE_FOR`.
    pub fn usage(&self, activity: Option<&str>) -> Arc<HashMap<String, f64>> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, of, usage)) = &state.usage
            && at.elapsed() < USAGE_FOR
            && of.as_deref() == activity
        {
            return usage.clone();
        }
        drop(state);
        let usage = Arc::new(crate::recent::app_usage(activity));
        state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.usage = Some((Instant::now(), activity.map(str::to_string), usage.clone()));
        usage
    }

    pub fn status(&self) -> AppsStatus {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        AppsStatus {
            phase: match (&state.apps, state.started) {
                (Some(_), _) => "ready",
                (None, true) => "loading",
                (None, false) => "off",
            }
            .into(),
            count: state.apps.as_ref().map_or(0, |a| a.len()),
            watching: state.watching,
        }
    }

    fn start(&self) -> Result<()> {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid two-element array for pipe2 to fill.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: pipe2 just returned these two descriptors; each is owned
        // once, here.
        let (stop_read, stop_write) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop_write);
        let shared = self.shared.clone();
        let thread = thread::Builder::new()
            .name("ams-apps".into())
            .spawn(move || shared.run(stop_read))?;
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
        Ok(())
    }
}

impl Drop for AppIndex {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // SAFETY: writes one byte from a valid buffer to a pipe we own.
            unsafe { libc::write(stop.as_raw_fd(), [1_u8].as_ptr().cast(), 1) };
            if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = thread.join();
            }
        }
    }
}

impl Shared {
    /// Reads the list again and publishes it.
    fn reload(&self) {
        let stamp = stamp(&self.env);
        let apps = Arc::new(Apps::load(&self.env));
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.apps = Some(apps);
        state.stamp = stamp;
        drop(state);
        self.loaded.notify_all();
    }

    /// The watcher thread: read, watch, and re-read on changes until
    /// `stop_read` becomes readable.
    fn run(&self, stop_read: OwnedFd) {
        let watcher = Inotify::init().ok();
        let watching = watcher.as_ref().is_some_and(|w| add_watches(w, &self.env));
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watching = watching;
        // Watched before reading, so a change made meanwhile is not missed.
        self.reload();
        let Some(mut inotify) = watcher.filter(|_| watching) else {
            return;
        };
        let mut buffer = vec![0_u8; 16 * 1024];
        let mut poll = [
            libc::pollfd {
                fd: inotify.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let wait = |poll: &mut [libc::pollfd; 2], timeout: i32| -> Option<bool> {
            loop {
                // SAFETY: `poll` holds two initialized pollfd structures.
                let ready = unsafe { libc::poll(poll.as_mut_ptr(), 2, timeout) };
                if ready < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return None;
                }
                if poll[1].revents != 0 {
                    return None;
                }
                return Some(ready > 0);
            }
        };
        loop {
            // Sleep until something changes or we are asked to stop.
            if wait(&mut poll, -1).is_none() {
                return;
            }
            let mut drain = |inotify: &mut Inotify| {
                while inotify
                    .read_events(&mut buffer)
                    .is_ok_and(|e| e.count() > 0)
                {}
            };
            drain(&mut inotify);
            // Take a burst (a package update) as one change.
            loop {
                match wait(&mut poll, SETTLE.as_millis() as i32) {
                    None => return,
                    Some(true) => drain(&mut inotify),
                    Some(false) => break,
                }
            }
            // New subfolders are watched too (adding an existing watch is a
            // no-op), then the list is read again.
            if !add_watches(&inotify, &self.env) {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .watching = false;
                self.reload();
                return;
            }
            self.reload();
        }
    }
}

/// The folders to watch: each data folder's `applications` and its
/// subfolders (not following links), and kmenuedit's `menus` folder; only
/// those that exist.
fn watched_folders(env: &Env) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        out.push(dir.to_path_buf());
        if depth >= 8 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&entry.path(), depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    for dir in &env.data_dirs {
        let apps = dir.join("applications");
        if apps.is_dir() {
            walk(&apps, 0, &mut out);
        }
    }
    let menus = env.config_dir.join("menus");
    if menus.is_dir() {
        out.push(menus);
    }
    out
}

/// Watches every folder of `watched_folders`; false if any could not be
/// watched (then nothing is relied on and requests check dates instead).
fn add_watches(inotify: &Inotify, env: &Env) -> bool {
    let mut watches = inotify.watches();
    watched_folders(env)
        .iter()
        .all(|dir| watches.add(dir, MASK).is_ok())
}

/// The modification time of every watched folder and every desktop file,
/// and of kmenuedit's menu file: what a change to the list changes.
fn stamp(env: &Env) -> Vec<(PathBuf, Option<SystemTime>)> {
    let mut paths = watched_folders(env);
    paths.extend(
        super::desktop::desktop_files(env)
            .into_iter()
            .map(|(_, p)| p),
    );
    paths.push(env.config_dir.join("menus/applications-kmenuedit.menu"));
    paths
        .into_iter()
        .map(|p| {
            let time = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, time)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, Env) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut env = crate::apps::desktop::tests::env(root);
        env.locales.clear();
        let bin = root.join("bin/tool");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(root.join("user/applications")).unwrap();
        std::fs::create_dir_all(root.join("config/menus")).unwrap();
        (dir, env)
    }

    fn app(root: &Path, file: &str, name: &str) {
        std::fs::write(
            root.join("user/applications").join(file),
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec=tool\n"),
        )
        .unwrap();
    }

    fn names(index: &AppIndex) -> Vec<String> {
        index
            .apps()
            .unwrap()
            .iter()
            .map(|a| a.text.name.clone())
            .collect()
    }

    /// Waits until the list has `want` names (watched changes arrive after
    /// the settle time).
    fn wait_for(index: &AppIndex, want: &[&str]) {
        let start = Instant::now();
        while names(index) != want {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "list is {:?}, want {want:?}",
                names(index)
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_list_is_read_on_first_use_and_follows_changes() {
        let (dir, env) = setup();
        let root = dir.path();
        app(root, "a.desktop", "Alpha");
        let index = AppIndex::new(env);
        assert_eq!(index.status().phase, "off", "nothing is read until asked");
        assert_eq!(
            names(&index),
            ["Alpha"],
            "the first request waits for the list"
        );
        let status = index.status();
        assert_eq!(
            (status.phase.as_str(), status.count, status.watching),
            ("ready", 1, true)
        );
        // A new app, a new subfolder with an app in it, an edit, a hide.
        app(root, "b.desktop", "Beta");
        wait_for(&index, &["Alpha", "Beta"]);
        std::fs::create_dir_all(root.join("user/applications/sub")).unwrap();
        wait_for(&index, &["Alpha", "Beta"]);
        app(root, "sub/c.desktop", "Gamma");
        wait_for(&index, &["Alpha", "Beta", "Gamma"]);
        app(root, "a.desktop", "Aleph");
        wait_for(&index, &["Aleph", "Beta", "Gamma"]);
        std::fs::write(
            root.join("config/menus/applications-kmenuedit.menu"),
            "<Menu><Menu><Name>.hidden</Name><Include><Filename>b.desktop</Filename></Include></Menu></Menu>",
        )
        .unwrap();
        wait_for(&index, &["Aleph", "Gamma"]);
        // Dropping the index stops its thread.
        let started = Instant::now();
        drop(index);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn without_watches_each_request_checks_dates() {
        let (dir, env) = setup();
        let root = dir.path();
        app(root, "a.desktop", "Alpha");
        let index = AppIndex::new(env);
        assert_eq!(names(&index), ["Alpha"]);
        // As if the watches had failed (the inotify limit).
        index.shared.state.lock().unwrap().watching = false;
        app(root, "b.desktop", "Beta");
        assert_eq!(
            names(&index),
            ["Alpha", "Beta"],
            "found on the next request, without waiting"
        );
    }

    #[test]
    fn usage_is_reused_for_a_while_per_activity() {
        let (_dir, env) = setup();
        let index = AppIndex::new(env);
        let first = index.usage(Some("x"));
        assert!(Arc::ptr_eq(&first, &index.usage(Some("x"))), "reused");
        assert!(
            !Arc::ptr_eq(&first, &index.usage(Some("y"))),
            "another activity is read again"
        );
    }
}
