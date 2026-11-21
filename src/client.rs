//! A window or the terminal UI either runs the index itself or attaches to
//! the one already running (a daemon, another window), without copying it.
//! If the one it attached to goes away (its process quit or was stopped), it
//! takes over: it starts its own index and socket, so it keeps working and
//! other clients can attach to it in turn.
use crate::{
    config::{self, Settings},
    query::{self, SearchRequest, SearchResponse},
    runtime::{Handle, Runtime, Status},
    service::{self, Request, Response, Server},
};
use anyhow::{Result, bail};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

/// The index a window or the terminal UI searches. Cheap to clone; every
/// clone shares the same link, so a takeover switches them all at once.
#[derive(Clone)]
pub struct Backend(Arc<Shared>);
struct Shared {
    dir: PathBuf,
    link: RwLock<Link>,
    /// The index this process runs (from the start, or after a takeover),
    /// kept alive here and stopped when the [`Session`] ends.
    owned: Mutex<Option<Owned>>,
}
struct Owned {
    server: Option<Server>,
    runtime: Runtime,
}
#[derive(Clone)]
enum Link {
    Local(Handle),
    /// Attached to another process's socket; the last status and settings
    /// it sent.
    Remote(Arc<RwLock<(Status, Settings)>>),
}
impl Backend {
    fn new(dir: &Path, link: Link, owned: Option<Owned>) -> Self {
        Self(Arc::new(Shared {
            dir: dir.to_path_buf(),
            link: RwLock::new(link),
            owned: Mutex::new(owned),
        }))
    }
    fn link(&self) -> Link {
        self.0
            .link
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn accept(&self, response: Response) -> Result<Response> {
        if let Link::Remote(view) = self.link() {
            let mut view = view.write().unwrap_or_else(PoisonError::into_inner);
            view.0 = response.status.clone();
            if let Some(settings) = &response.settings {
                view.1 = settings.clone();
            }
        }
        if let Some(error) = &response.error {
            bail!(error.clone());
        }
        Ok(response)
    }
    fn remote(&self, request: Request) -> Result<Response> {
        self.accept(service::request(&self.0.dir, &request)?)
    }
    /// Whether nothing accepts connections on the socket any more.
    fn service_gone(&self) -> bool {
        std::os::unix::net::UnixStream::connect(crate::store::socket_path(
            &self.0.dir,
            "search.sock",
        ))
        .is_err()
    }
    /// Starts this process's own index and socket after the service it was
    /// attached to went away. Returns whether this process now runs the
    /// index. Two windows may try at once: the index's writer lock lets one
    /// win, and the other attaches to the winner's socket when it appears.
    fn take_over(&self) -> bool {
        let mut owned = self.0.owned.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(self.link(), Link::Local(_)) {
            // Another thread of this process took over first.
            return true;
        }
        if !self.service_gone() {
            return false;
        }
        let dir = &self.0.dir;
        let Ok((config, settings)) = config::open_for_roots(&[], dir) else {
            return false;
        };
        // Fails while another process holds the writer lock.
        let Ok(runtime) = Runtime::configured(settings, dir.clone(), config) else {
            return false;
        };
        let server = Server::start(runtime.handle.clone(), dir).ok();
        *self.0.link.write().unwrap_or_else(PoisonError::into_inner) =
            Link::Local(runtime.handle.clone());
        *owned = Some(Owned { server, runtime });
        true
    }
    /// Runs a request on the index this process runs, or asks the service;
    /// if the service is gone, takes over and runs it here instead.
    fn call<T>(
        &self,
        local: impl Fn(&Handle) -> Result<T>,
        remote: impl Fn(&Self) -> Result<T>,
    ) -> Result<T> {
        match self.link() {
            Link::Local(h) => local(&h),
            Link::Remote(_) => match remote(self) {
                Err(e) if self.service_gone() && self.take_over() => match self.link() {
                    Link::Local(h) => local(&h),
                    Link::Remote(_) => Err(e),
                },
                other => other,
            },
        }
    }
    pub fn status(&self) -> Status {
        match self.link() {
            Link::Local(h) => h.status(),
            Link::Remote(view) => view
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .0
                .clone(),
        }
    }
    pub fn settings(&self) -> Settings {
        match self.link() {
            Link::Local(h) => h.settings(),
            Link::Remote(view) => view
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .1
                .clone(),
        }
    }
    pub fn search(
        &self,
        request: &SearchRequest,
        cancel: Option<(&AtomicU64, u64)>,
    ) -> Result<SearchResponse> {
        self.call(
            |h| {
                let snapshot = h.snapshot()?;
                query::search(&snapshot, request, cancel)
            },
            |b| {
                if cancel.is_some_and(|(v, id)| v.load(Ordering::Relaxed) != id) {
                    bail!("Query cancelled");
                }
                b.remote(Request::Search(request.clone()))?
                    .search
                    .ok_or_else(|| anyhow::anyhow!("Service returned no results"))
            },
        )
    }
    pub fn apply_settings(&self, settings: Settings) -> Result<Settings> {
        self.call(
            |h| h.apply_settings(settings.clone()),
            |b| {
                b.remote(Request::SetSettings {
                    settings: Box::new(settings.clone()),
                })?
                .settings
                .ok_or_else(|| anyhow::anyhow!("Service returned no settings"))
            },
        )
    }
    pub fn rescan(&self) -> Result<()> {
        self.call(
            |h| h.rescan(None),
            |b| b.remote(Request::Rescan).map(|_| ()),
        )
    }
    pub fn pause(&self, value: bool) -> Result<()> {
        self.call(
            |h| h.pause(value),
            |b| b.remote(Request::Pause { paused: value }).map(|_| ()),
        )
    }
    pub fn on_change(&self, callback: impl Fn() + Send + Sync + 'static) -> Subscription {
        let stop = Arc::new(AtomicBool::new(false));
        let callback = Arc::new(callback);
        let remote = match self.link() {
            Link::Local(h) => {
                let (ending, callback) = (stop.clone(), callback.clone());
                h.on_change(move || {
                    if !ending.load(Ordering::Relaxed) {
                        callback();
                    }
                });
                None
            }
            Link::Remote(_) => {
                let (ending, backend) = (stop.clone(), self.clone());
                thread::spawn(move || backend.watch_remote(&ending, callback));
                Some(self.0.dir.clone())
            }
        };
        Subscription { stop, remote }
    }
    /// Follows the service's changes; if it goes away, takes over and
    /// follows this process's own index from then on.
    fn watch_remote(&self, ending: &Arc<AtomicBool>, callback: Arc<dyn Fn() + Send + Sync>) {
        while !ending.load(Ordering::Relaxed) {
            let view = match self.link() {
                Link::Local(h) => {
                    // Taken over (here, or by a search on another thread).
                    let (ending, changed) = (ending.clone(), callback.clone());
                    h.on_change(move || {
                        if !ending.load(Ordering::Relaxed) {
                            changed();
                        }
                    });
                    callback();
                    return;
                }
                Link::Remote(view) => view,
            };
            let result = self.remote(Request::Watch {
                after: self.status().revision,
            });
            if ending.load(Ordering::Relaxed) {
                break;
            }
            if result.is_ok() {
                let _ = self.remote(Request::Settings);
            } else if self.service_gone() && self.take_over() {
                continue;
            } else {
                view.write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
                    .message = "Index service disconnected; reconnecting…".into();
            }
            callback();
            if result.is_err() {
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
    /// Whether this process runs the index (from the start or after a
    /// takeover).
    pub fn owns_index(&self) -> bool {
        self.0
            .owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}
pub struct Subscription {
    stop: Arc<AtomicBool>,
    remote: Option<PathBuf>,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(dir) = self.remote.take() {
            thread::spawn(move || {
                let _ = service::request(&dir, &Request::Pulse);
            });
        }
    }
}
pub struct Session {
    pub backend: Backend,
}
impl Session {
    pub fn connect(roots: &[PathBuf], dir: &Path) -> Result<Self> {
        if crate::store::socket_path(dir, "search.sock").exists()
            && let Ok(response) = service::request(dir, &Request::Settings)
        {
            if let Some(error) = response.error {
                bail!(error);
            }
            let settings = response
                .settings
                .ok_or_else(|| anyhow::anyhow!("Service does not support settings"))?;
            let view = Arc::new(RwLock::new((response.status, settings.clone())));
            let backend = Backend::new(dir, Link::Remote(view), None);
            if !roots.is_empty() {
                let mut next = settings;
                let roots = crate::index::normalize_roots(roots)?;
                next.index.roots = roots
                    .iter()
                    .map(|p| {
                        next.index
                            .roots
                            .iter()
                            .find(|r| r.path.path() == *p)
                            .cloned()
                            .unwrap_or_else(|| config::RootConfig::new(p))
                    })
                    .collect();
                backend.apply_settings(next)?;
            }
            return Ok(Self { backend });
        }
        let (config, settings) = config::open_for_roots(roots, dir)?;
        let runtime = Runtime::configured(settings, dir.to_path_buf(), config)?;
        let server = Server::start(runtime.handle.clone(), dir)?;
        let link = Link::Local(runtime.handle.clone());
        Ok(Self {
            backend: Backend::new(
                dir,
                link,
                Some(Owned {
                    server: Some(server),
                    runtime,
                }),
            ),
        })
    }
    pub fn owns_index(&self) -> bool {
        self.backend.owns_index()
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let owned = self
            .backend
            .0
            .owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(Owned { server, runtime }) = owned {
            // Stop indexing, close the socket, then wait for the save.
            runtime.handle.shutdown();
            drop(server);
            drop(runtime);
        }
    }
}

/// Saves the search mode and "Recent first" for a window or the terminal UI,
/// in order. Every choice goes through one thread, and a burst of toggles is
/// written once, as its last value, so an earlier choice can never land after
/// a later one. `done` hears how many choices each write covered, and why it
/// failed if it did, so the caller knows when none are still being saved.
pub struct RankingSaver {
    choices: std::sync::mpsc::Sender<(query::Mode, bool)>,
}
impl RankingSaver {
    pub fn new(backend: Backend, done: impl Fn(usize, Option<String>) + Send + 'static) -> Self {
        let (choices, queue) = std::sync::mpsc::channel::<(query::Mode, bool)>();
        thread::spawn(move || {
            // What the last write saved. Saving is checked against the
            // revision, and the runtime's own copy (`Backend::settings`)
            // takes the new one a moment after a save returns, so the next
            // write must start from whichever is newer.
            let mut written: Option<Settings> = None;
            while let Ok(mut latest) = queue.recv() {
                let mut count = 1;
                while let Ok(newer) = queue.try_recv() {
                    latest = newer;
                    count += 1;
                }
                let mut error = None;
                // A write refused because someone else saved meanwhile (the
                // Options dialog, say) is made again on top of their change.
                for _ in 0..10 {
                    let mut settings = backend.settings();
                    if let Some(mine) = written.as_ref().filter(|w| w.revision > settings.revision)
                    {
                        settings = mine.clone();
                    }
                    (settings.ui.search_mode, settings.ui.recent_first) = latest;
                    match backend.apply_settings(settings) {
                        Ok(saved) => {
                            written = Some(saved);
                            error = None;
                            break;
                        }
                        Err(e) => {
                            error = Some(format!("{e:#}"));
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                done(count, error);
            }
        });
        Self { choices }
    }
    pub fn save(&self, mode: query::Mode, recent: bool) {
        let _ = self.choices.send((mode, recent));
    }
}
