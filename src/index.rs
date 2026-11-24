pub use crate::table::{Builder, Table, path_cmp};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Folder,
    Link,
    Other,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
            Self::Link => "link",
            Self::Other => "other",
        }
    }
}
impl From<&str> for Kind {
    fn from(s: &str) -> Self {
        match s {
            "file" => Self::File,
            "folder" => Self::Folder,
            "link" => Self::Link,
            _ => Self::Other,
        }
    }
}
impl PartialEq<&str> for Kind {
    fn eq(&self, s: &&str) -> bool {
        self.as_str() == *s
    }
}

/// One materialized result. The index itself stores entries compactly in
/// [`Table`]; full paths are only built for results that are returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: Box<[u8]>,
    name_start: u32,
    pub kind: Kind,
    /// File size; for a folder, the total size of the indexed files inside.
    pub size: u64,
    pub modified: i64,
    /// Creation time (seconds), or `table::NO_DATE` when unknown.
    #[serde(default = "no_date")]
    pub created: i64,
    /// For a folder, the number of indexed entries inside it.
    #[serde(default)]
    pub items: u32,
}
fn no_date() -> i64 {
    crate::table::NO_DATE
}
impl Entry {
    pub fn new(path: Vec<u8>, kind: Kind, size: u64, modified: i64) -> Self {
        let name_start = if path == b"/" {
            0
        } else {
            path.iter()
                .rposition(|b| *b == b'/')
                .map(|i| i + 1)
                .unwrap_or(0)
        } as u32;
        Self {
            path: path.into_boxed_slice(),
            name_start,
            kind,
            size,
            modified,
            created: crate::table::NO_DATE,
            items: 0,
        }
    }
    pub fn created(mut self, created: i64) -> Self {
        self.created = created;
        self
    }
    pub fn name(&self) -> &[u8] {
        &self.path[self.name_start as usize..]
    }
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let m = fs::symlink_metadata(path)?;
        Ok(Self::new(
            path.as_os_str().as_bytes().to_vec(),
            kind_of(&m),
            m.len(),
            m.mtime(),
        )
        .created(created_of(&m)))
    }
    pub fn path_buf(&self) -> PathBuf {
        PathBuf::from(std::ffi::OsString::from_vec(self.path.to_vec()))
    }
    pub fn display_path(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }
    pub fn display_name(&self) -> String {
        String::from_utf8_lossy(self.name()).into_owned()
    }
}
/// Creation time from statx, where the filesystem records one.
fn created_of(m: &fs::Metadata) -> i64 {
    m.created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(crate::table::NO_DATE, |d| d.as_secs() as i64)
}
fn kind_of(m: &fs::Metadata) -> Kind {
    if m.is_dir() {
        Kind::Folder
    } else if m.file_type().is_symlink() {
        Kind::Link
    } else if m.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub roots: Vec<Vec<u8>>,
    /// The saved table, shared: an update with a delta keeps the same one
    /// (and its caches) instead of copying it.
    #[serde(skip)]
    pub entries: std::sync::Arc<Table>,
    pub generation: u64,
    pub scanned_at: u64,
    pub errors: Vec<String>,
    pub error_count: usize,
    /// When the index was last saved (set in the saved copy only).
    #[serde(default)]
    pub saved_at: u64,
    /// `IndexConfig::fingerprint` of the settings these entries follow.
    #[serde(default)]
    pub config: u64,
    /// When each root was last walked completely, for scheduled rescans
    /// that were missed while Amalgam Search was not running.
    #[serde(default)]
    pub walked: Vec<(Vec<u8>, u64)>,
    /// Changes since `entries` was saved, kept beside it rather than copied
    /// into it (see `delta`). None: `entries` is current.
    #[serde(skip)]
    pub delta: Option<std::sync::Arc<crate::delta::Delta>>,
}
impl Snapshot {
    /// How many entries the index has, with its delta applied.
    pub fn len(&self) -> usize {
        match &self.delta {
            Some(delta) => delta.len(&self.entries),
            None => self.entries.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// This snapshot with its delta merged into one table (built on the
    /// heap; for saving, and for scans that need the whole table). Without
    /// a delta, the same table, shared.
    pub fn compacted(&self) -> Self {
        let entries = match self.delta.as_deref().filter(|d| !d.is_empty()) {
            Some(delta) => std::sync::Arc::new(delta.merge(&self.entries)),
            None => self.entries.clone(),
        };
        Self {
            entries,
            delta: None,
            ..self.header()
        }
    }
    /// The same metadata with no entries, for persistence headers.
    pub fn header(&self) -> Self {
        Self {
            roots: self.roots.clone(),
            entries: Table::default().into(),
            generation: self.generation,
            scanned_at: self.scanned_at,
            errors: self.errors.clone(),
            error_count: self.error_count,
            saved_at: self.saved_at,
            config: self.config,
            walked: self.walked.clone(),
            delta: None,
        }
    }
    /// When `root` was last walked completely (0: never).
    pub fn walked_at(&self, root: &[u8]) -> u64 {
        self.walked
            .iter()
            .find(|(r, _)| r == root)
            .map_or(0, |(_, t)| *t)
    }
    /// Records that these roots were just walked completely.
    pub fn mark_walked(&mut self, roots: impl IntoIterator<Item = Vec<u8>>) {
        let time = now();
        for root in roots {
            match self.walked.iter_mut().find(|(r, _)| *r == root) {
                Some(entry) => entry.1 = time,
                None => self.walked.push((root, time)),
            }
        }
        let current = self.roots.clone();
        self.walked.retain(|(r, _)| current.contains(r));
    }
}
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn root_paths(roots: &[Vec<u8>]) -> Vec<PathBuf> {
    roots
        .iter()
        .map(|r| PathBuf::from(std::ffi::OsString::from_vec(r.clone())))
        .collect()
}
pub fn normalize_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for root in roots {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            bail!("Index root is not a directory: {}", root.display());
        }
        if ["/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|p| root.starts_with(p))
        {
            bail!("Pseudo/runtime filesystem is excluded: {}", root.display());
        }
        paths.push(root);
    }
    paths.sort();
    paths.dedup();
    let mut result: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !result.iter().any(|r| p.starts_with(r)) {
            result.push(p);
        }
    }
    if result.is_empty() {
        bail!("Select at least one folder to index");
    }
    Ok(result)
}
pub fn excluded(path: &Path, data_dir: &Path) -> bool {
    path.starts_with(data_dir)
        || ["/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|p| path.starts_with(p))
}
pub fn record_error(errors: &mut Vec<String>, count: &mut usize, message: String) {
    *count += 1;
    if errors.len() < 50 {
        errors.push(message);
    }
}
pub fn scan(roots: &[PathBuf], data_dir: &Path, generation: u64) -> Snapshot {
    scan_config(
        &crate::config::IndexConfig::from_roots(roots),
        data_dir,
        generation,
        None,
        &|| false,
        &|_| {},
    )
    .expect("default scan configuration is valid")
    .expect("uncancellable scan")
}

/// Returns None when interrupted. Callers must never publish a partial traversal
/// as a complete generation. Target paths reconcile subtrees using root policy.
pub fn scan_config(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    generation: u64,
    targets: Option<&[PathBuf]>,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
) -> Result<Option<Snapshot>> {
    scan_config_watched(
        config, data_dir, generation, targets, None, cancel, progress, None,
    )
}

/// Called for each monitored folder as the scan reaches it, before the
/// folder is read, so changes during the scan are not missed.
pub type WatchHook<'a> = Option<&'a dyn Fn(&Path)>;

/// Whether a root folder is unavailable: missing, or an empty directory
/// (an unmounted mount point). Only meaningful for roots that keep their
/// entries while offline.
pub fn is_offline(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    }
}
/// Enabled roots that keep their entries and are unavailable right now.
pub fn offline_roots(config: &crate::config::IndexConfig) -> Vec<String> {
    config
        .roots
        .iter()
        .filter(|r| r.enabled && r.keep_offline && is_offline(&r.path.path()))
        .map(|r| r.path.display())
        .collect()
}

#[allow(clippy::too_many_arguments)] // scan inputs plus three callbacks
pub fn scan_config_watched(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    generation: u64,
    targets: Option<&[PathBuf]>,
    previous: Option<&Table>,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: WatchHook,
) -> Result<Option<Snapshot>> {
    let mut builder = Builder::default();
    let mut errors = Vec::new();
    let mut error_count = 0;
    let mut visited = 0;
    let completed = scan_into(
        config,
        data_dir,
        targets,
        previous,
        &mut builder,
        &mut ScanLog {
            errors: &mut errors,
            count: &mut error_count,
            visited: &mut visited,
        },
        cancel,
        progress,
        watch,
    )?;
    if !completed {
        return Ok(None);
    }
    let roots: Vec<Vec<u8>> = config
        .roots
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.path.0.clone())
        .collect();
    let mut snapshot = Snapshot {
        roots: roots.clone(),
        entries: builder.finish().into(),
        generation,
        scanned_at: now(),
        errors,
        error_count,
        config: config.fingerprint(),
        ..Snapshot::default()
    };
    snapshot.mark_walked(roots);
    Ok(Some(snapshot))
}

pub struct ScanLog<'a> {
    pub errors: &'a mut Vec<String>,
    pub count: &'a mut usize,
    pub visited: &'a mut usize,
}

/// Walks roots (or targets inside them) and appends rows in component path
/// order, so no sorted copy of all paths is ever built. Returns false when
/// cancelled; the builder then holds a partial walk and must be discarded.
#[allow(clippy::too_many_arguments)] // scan inputs plus three callbacks
pub fn scan_into(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    targets: Option<&[PathBuf]>,
    previous: Option<&Table>,
    builder: &mut Builder,
    log: &mut ScanLog,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: WatchHook,
) -> Result<bool> {
    let rules = crate::config::PatternRules::new(config)?;
    let mut roots: Vec<_> = config.roots.iter().filter(|r| r.enabled).collect();
    roots.sort_by(|a, b| path_cmp(&a.path.0, &b.path.0));
    for root_config in roots {
        let root = root_config.path.path();
        let mut paths: Vec<_> = match targets {
            None => vec![root.clone()],
            Some(paths) => paths
                .iter()
                .filter(|p| p.starts_with(&root))
                .cloned()
                .collect(),
        };
        paths.sort_by(|a, b| path_cmp(a.as_os_str().as_bytes(), b.as_os_str().as_bytes()));
        if let Some(list) = &root_config.list {
            scan_list(
                list, &root, &paths, &rules, data_dir, previous, builder, log,
            );
            continue;
        }
        // An unplugged drive or unmounted share: keep what was indexed.
        if root_config.keep_offline
            && is_offline(&root)
            && let Some(previous) = previous
        {
            for path in paths {
                let bytes = path.as_os_str().as_bytes();
                let start = previous.lower_bound(bytes);
                let end = previous.subtree_end(start, bytes);
                builder.copy_range(previous, start, end);
            }
            continue;
        }
        for path in paths {
            // A changed path inside a folder the rules skip (the scan never
            // entered it) stays out of the index.
            if path
                .ancestors()
                .skip(1)
                .take_while(|a| a.starts_with(&root) && *a != root)
                .any(|a| !rules.traverse(a, &root))
            {
                continue;
            }
            let depth = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .components()
                .count();
            if !root_config.recursive && depth > 1 {
                continue;
            }
            let max_depth = if root_config.recursive {
                usize::MAX
            } else {
                1 - depth
            };
            // walkdir follows a link given as the start of a walk even with
            // `follow_links(false)`. Only a configured root may be one; a
            // changed path that is a link (Wine's `dosdevices/z:` points at
            // `/`) is indexed as the link and never entered.
            for item in WalkDir::new(&path)
                .follow_links(false)
                .follow_root_links(path == root)
                .max_depth(max_depth)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|e| !excluded(e.path(), data_dir) && rules.traverse(e.path(), &root))
            {
                if cancel() {
                    return Ok(false);
                }
                *log.visited += 1;
                if (*log.visited).is_multiple_of(512) {
                    progress(*log.visited);
                }
                let item = match item {
                    Ok(item) => item,
                    Err(err) => {
                        record_error(log.errors, log.count, err.to_string());
                        continue;
                    }
                };
                match item.metadata() {
                    Ok(m) => {
                        let kind = kind_of(&m);
                        // Non-recursive roots watch only the root folder itself.
                        if kind == Kind::Folder
                            && root_config.monitor
                            && (root_config.recursive || depth + item.depth() == 0)
                            && let Some(watch) = watch
                        {
                            watch(item.path());
                        }
                        let indexed = if kind == Kind::Folder {
                            rules.index_folder(item.path(), &root)
                        } else {
                            rules.include_file(item.path(), &root)
                        };
                        if indexed
                            && !builder.push_with(
                                item.path().as_os_str().as_bytes(),
                                kind,
                                m.len(),
                                m.mtime(),
                                created_of(&m),
                            )
                        {
                            record_error(
                                log.errors,
                                log.count,
                                format!("{}: name too long to index", item.path().display()),
                            );
                        }
                    }
                    Err(err) => record_error(
                        log.errors,
                        log.count,
                        format!("{}: {err}", item.path().display()),
                    ),
                }
            }
        }
    }
    progress(*log.visited);
    Ok(true)
}

/// The entries of a file list under `root`, inside `paths` (the root, or
/// paths being updated), following the exclusion rules. A list that has
/// not changed since it was last read (same file, size, time and mapping,
/// recorded in `lists.json` in the data folder) keeps its entries.
#[allow(clippy::too_many_arguments)] // the scan's inputs, for one root
fn scan_list(
    list: &crate::config::FileList,
    root: &Path,
    paths: &[PathBuf],
    rules: &crate::config::PatternRules,
    data_dir: &Path,
    previous: Option<&Table>,
    builder: &mut Builder,
    log: &mut ScanLog,
) {
    let file = list.file.path();
    let keep = |builder: &mut Builder| {
        if let Some(previous) = previous {
            for path in paths {
                let bytes = path.as_os_str().as_bytes();
                let start = previous.lower_bound(bytes);
                builder.copy_range(previous, start, previous.subtree_end(start, bytes));
            }
        }
    };
    let meta = match fs::metadata(&file) {
        Ok(m) => m,
        Err(e) => {
            record_error(log.errors, log.count, format!("{}: {e}", file.display()));
            keep(builder);
            return;
        }
    };
    let root_bytes = root.as_os_str().as_bytes();
    let stamp = format!(
        "{}\n{}\n{}\n{}",
        list.file.display(),
        list.from,
        meta.mtime(),
        meta.len()
    );
    let stamps_file = data_dir.join("lists.json");
    let mut stamps: std::collections::BTreeMap<String, String> = fs::read(&stamps_file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let key = String::from_utf8_lossy(root_bytes).into_owned();
    let indexed = previous.is_some_and(|previous| {
        let at = previous.lower_bound(root_bytes);
        at < previous.len() && previous.path(at) == root_bytes
    });
    if indexed && stamps.get(&key) == Some(&stamp) {
        keep(builder);
        return;
    }
    let records = fs::read(&file)
        .map_err(anyhow::Error::from)
        .and_then(|data| crate::efu::read(&data, file.parent().unwrap_or(Path::new("/"))));
    let records = match records {
        Ok(records) => records,
        Err(e) => {
            record_error(log.errors, log.count, format!("{}: {e}", file.display()));
            keep(builder);
            return;
        }
    };
    let mut rows: Vec<(Vec<u8>, Kind, u64, i64, i64)> = vec![(
        root_bytes.to_vec(),
        Kind::Folder,
        0,
        meta.mtime(),
        crate::table::NO_DATE,
    )];
    for record in records {
        let Some(path) = crate::efu::map(&record.path, &list.from, root) else {
            continue;
        };
        let kind = if record.folder {
            Kind::Folder
        } else {
            Kind::File
        };
        let listed = path != root
            && if record.folder {
                rules.traverse(&path, root) && rules.index_folder(&path, root)
            } else {
                rules.traverse(&path, root) && rules.include_file(&path, root)
            }
            && path
                .ancestors()
                .skip(1)
                .take_while(|a| *a != root)
                .all(|a| rules.traverse(a, root));
        if listed {
            rows.push((
                path.into_os_string().into_vec(),
                kind,
                if record.folder { 0 } else { record.size },
                record.modified.unwrap_or(meta.mtime()),
                record.created.unwrap_or(crate::table::NO_DATE),
            ));
        }
    }
    rows.sort_by(|a, b| path_cmp(&a.0, &b.0));
    rows.dedup_by(|a, b| a.0 == b.0);
    *log.visited += rows.len();
    for (path, kind, size, modified, created) in rows {
        let wanted = paths
            .iter()
            .any(|p| crate::table::within(&path, p.as_os_str().as_bytes()));
        if wanted && !builder.push_with(&path, kind, size, modified, created) {
            record_error(
                log.errors,
                log.count,
                format!("{}: name too long to index", String::from_utf8_lossy(&path)),
            );
        }
    }
    stamps.insert(key, stamp);
    if let Ok(json) = serde_json::to_vec(&stamps) {
        let _ = crate::config::atomic_write(&stamps_file, &json);
    }
}

/// Start-up catch-up from a saved index. Every indexed folder is checked
/// (and watched) again, but only the folders whose modification time
/// changed since the index was saved are read; the others keep their saved
/// entries. That is one `stat` per folder instead of one per entry. A file
/// changed in place while Amalgam Search was not running does not change its
/// folder, so it keeps its old size and date until the next full walk (the
/// scheduled rescan). Returns None when interrupted.
pub fn quick_scan(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    previous: &Snapshot,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: WatchHook,
) -> Result<Option<Snapshot>> {
    let none = HashMap::new();
    quick_scan_with(config, data_dir, previous, &none, cancel, progress, watch)
}

/// What the kernel already reported changed under a root (`crate::changes`),
/// so the start-up check need not look for itself.
pub enum Known {
    /// btrfs: the folders whose entries may have changed, sorted by bytes.
    /// Folders with none of these at or below them are kept as saved
    /// without a `stat`.
    Folders(Vec<Vec<u8>>),
    /// NTFS: every name on the volume, from its master file table.
    Records(Vec<crate::changes::FileRecord>),
}

/// A full rescan of the NTFS root `root` from its master file table (the
/// root helper's `records`, as the start-up check uses), instead of walking
/// its folders. Walking stats every file, and the kernel then caches an
/// inode and per-file data for each (~2.7M files: about 5 GB of slab);
/// reading the table caches nothing. The rows outside `root` are kept as
/// they are. `previous` must have no delta (`Snapshot::compacted`). None
/// when cancelled.
pub fn rescan_root_from_records(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    previous: &Snapshot,
    root: &Path,
    records: &[crate::changes::FileRecord],
    cancel: &dyn Fn() -> bool,
) -> Result<Option<Snapshot>> {
    let rules = crate::config::PatternRules::new(config)?;
    let table = &previous.entries;
    let bytes = root.as_os_str().as_bytes();
    let start = table.lower_bound(bytes);
    let end = table.subtree_end(start, bytes);
    let mut builder = Builder::with_capacity(table.len());
    builder.copy_range(table, 0, start);
    let mut errors = previous.errors.clone();
    let mut error_count = previous.error_count;
    let mut visited = 0;
    let mut log = ScanLog {
        errors: &mut errors,
        count: &mut error_count,
        visited: &mut visited,
    };
    if !from_records(
        data_dir,
        &rules,
        root,
        records,
        table,
        &mut builder,
        &mut log,
        cancel,
    )? {
        return Ok(None);
    }
    let tail = builder.len();
    builder.copy_range(table, end, table.len());
    let entries = builder.finish();
    entries.splice_name_order(table, &[(0, start, 0), (end, table.len(), tail)]);
    let mut next = Snapshot {
        roots: previous.roots.clone(),
        entries: entries.into(),
        generation: previous.generation + 1,
        scanned_at: now(),
        errors,
        error_count,
        saved_at: 0,
        config: config.fingerprint(),
        walked: previous.walked.clone(),
        delta: None,
    };
    // Every name on the volume was read: as complete as a walk.
    next.mark_walked([bytes.to_vec()]);
    Ok(Some(next))
}

/// [`quick_scan`], taking the roots in `known` from what the kernel reported.
pub fn quick_scan_with(
    config: &crate::config::IndexConfig,
    data_dir: &Path,
    previous: &Snapshot,
    known: &HashMap<PathBuf, Known>,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(usize),
    watch: WatchHook,
) -> Result<Option<Snapshot>> {
    let rules = crate::config::PatternRules::new(config)?;
    let table = &previous.entries;
    let mut builder = Builder::with_capacity(table.len());
    let mut errors = Vec::new();
    let mut error_count = 0;
    let mut visited = 0;
    let mut kept = Vec::new();
    let mut roots: Vec<_> = config.roots.iter().filter(|r| r.enabled).collect();
    roots.sort_by(|a, b| path_cmp(&a.path.0, &b.path.0));
    for root_config in roots {
        let root = root_config.path.path();
        let bytes = root.as_os_str().as_bytes();
        let start = table.lower_bound(bytes);
        let indexed = start < table.len()
            && table.path(start) == bytes
            && table.row(start).kind == Kind::Folder;
        let mut log = ScanLog {
            errors: &mut errors,
            count: &mut error_count,
            visited: &mut visited,
        };
        if let Some(Known::Records(records)) = known.get(&root) {
            if !from_records(
                data_dir,
                &rules,
                &root,
                records,
                table,
                &mut builder,
                &mut log,
                cancel,
            )? {
                return Ok(None);
            }
            continue;
        }
        if !root_config.recursive
            || !indexed
            || root_config.list.is_some()
            || (root_config.keep_offline && is_offline(&root))
        {
            // Walked, or kept while offline, as a full scan would.
            let targets = [root.clone()];
            if !scan_into(
                config,
                data_dir,
                Some(&targets),
                Some(table),
                &mut builder,
                &mut log,
                cancel,
                progress,
                watch,
            )? {
                return Ok(None);
            }
            continue;
        }
        let mut walk = Quick {
            config,
            data_dir,
            rules: &rules,
            table,
            // A folder changed within two seconds of the save may have
            // changed after it was read, within the same second.
            changed_after: previous.saved_at as i64 - 2,
            root: &root,
            monitor: root_config.monitor,
            changed: match known.get(&root) {
                Some(Known::Folders(folders)) => Some(folders),
                _ => None,
            },
            builder: &mut builder,
            kept: &mut kept,
            log,
            cancel,
            progress,
            watch,
        };
        let end = table.subtree_end(start, bytes);
        if !walk.folder(&root, start, end)? {
            return Ok(None);
        }
    }
    progress(visited);
    let entries = builder.finish();
    entries.splice_name_order(table, &kept);
    Ok(Some(Snapshot {
        roots: config
            .roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.path.0.clone())
            .collect(),
        entries: entries.into(),
        generation: previous.generation + 1,
        scanned_at: now(),
        errors,
        error_count,
        saved_at: 0,
        config: config.fingerprint(),
        walked: previous.walked.clone(),
        // A complete table: whatever delta the previous one had is in it.
        delta: None,
    }))
}

struct Quick<'a, 'b> {
    config: &'a crate::config::IndexConfig,
    data_dir: &'a Path,
    rules: &'a crate::config::PatternRules,
    table: &'a Table,
    changed_after: i64,
    root: &'a Path,
    monitor: bool,
    /// Set when the kernel reported which folders changed ([`Known::Folders`]).
    changed: Option<&'a [Vec<u8>]>,
    builder: &'a mut Builder,
    /// Rows copied unchanged: (old start, old end, new start).
    kept: &'a mut Vec<(usize, usize, usize)>,
    log: ScanLog<'b>,
    cancel: &'a dyn Fn() -> bool,
    progress: &'a dyn Fn(usize),
    watch: WatchHook<'a>,
}
impl Quick<'_, '_> {
    fn copy(&mut self, start: usize, end: usize) {
        if start < end {
            self.kept.push((start, end, self.builder.len()));
            self.builder.copy_range(self.table, start, end);
        }
    }
    fn tick(&mut self) -> bool {
        *self.log.visited += 1;
        if (*self.log.visited).is_multiple_of(512) {
            (self.progress)(*self.log.visited);
        }
        !(self.cancel)()
    }
    /// The folder at `row` keeps its saved entries; its subfolders are
    /// checked in turn.
    fn keep(&mut self, row: usize, end: usize) -> Result<bool> {
        let (mut i, mut run) = (row + 1, row);
        while i < end {
            if self.table.row(i).kind != Kind::Folder {
                i += 1;
                continue;
            }
            self.copy(run, i);
            let child = self.table.path(i);
            let child_end = self.table.subtree_end(i, &child);
            let child = PathBuf::from(std::ffi::OsString::from_vec(child));
            if !self.folder(&child, i, child_end)? {
                return Ok(false);
            }
            (i, run) = (child_end, child_end);
        }
        self.copy(run, end);
        Ok(true)
    }
    /// A path that is new, or no longer a folder: walked in full.
    fn walk(&mut self, path: &Path) -> Result<bool> {
        let targets = [path.to_path_buf()];
        scan_into(
            self.config,
            self.data_dir,
            Some(&targets),
            None,
            self.builder,
            &mut self.log,
            self.cancel,
            self.progress,
            self.watch,
        )
    }
    /// The indexed folder `path` at `row`, its subtree ending at `end`.
    fn folder(&mut self, path: &Path, row: usize, end: usize) -> Result<bool> {
        if !self.tick() {
            return Ok(false);
        }
        // Watched before it is checked, so no change is missed in between.
        if self.monitor
            && let Some(watch) = self.watch
        {
            watch(path);
        }
        if let Some(changed) = self.changed {
            let bytes = path.as_os_str().as_bytes();
            if !touches(changed, bytes) {
                // Nothing at or below changed: as saved, without a look.
                self.copy(row, end);
                return Ok(true);
            }
            if changed
                .binary_search_by(|c| c.as_slice().cmp(bytes))
                .is_err()
            {
                // Unchanged itself; something below it did.
                return self.keep(row, end);
            }
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => {
                record_error(
                    self.log.errors,
                    self.log.count,
                    format!("{}: {e}", path.display()),
                );
                self.copy(row, end);
                return Ok(true);
            }
        };
        if !meta.is_dir() {
            return self.walk(path);
        }
        // The kernel said this folder changed: read it, whatever its date.
        let unchanged = self.changed.is_none()
            && i64::from(crate::table::pack_date(meta.mtime())) == self.table.row(row).modified
            && meta.mtime() < self.changed_after;
        if unchanged {
            return self.keep(row, end);
        }
        if self.rules.index_folder(path, self.root) {
            self.builder.push_with(
                path.as_os_str().as_bytes(),
                Kind::Folder,
                meta.len(),
                meta.mtime(),
                created_of(&meta),
            );
        }
        let mut names: Vec<std::ffi::OsString> = match fs::read_dir(path) {
            Ok(entries) => entries
                .filter_map(|e| e.ok().map(|e| e.file_name()))
                .collect(),
            Err(e) => {
                record_error(
                    self.log.errors,
                    self.log.count,
                    format!("{}: {e}", path.display()),
                );
                self.copy(row + 1, end);
                return Ok(true);
            }
        };
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        for name in names {
            if !self.tick() {
                return Ok(false);
            }
            let child = path.join(&name);
            if excluded(&child, self.data_dir) || !self.rules.traverse(&child, self.root) {
                continue;
            }
            let m = match fs::symlink_metadata(&child) {
                Ok(m) => m,
                Err(e) => {
                    record_error(
                        self.log.errors,
                        self.log.count,
                        format!("{}: {e}", child.display()),
                    );
                    continue;
                }
            };
            let kind = kind_of(&m);
            if kind == Kind::Folder {
                let bytes = child.as_os_str().as_bytes();
                let at = self.table.lower_bound(bytes);
                let known = at < end
                    && self.table.row(at).kind == Kind::Folder
                    && self.table.path(at) == bytes;
                let completed = if known {
                    let child_end = self.table.subtree_end(at, bytes);
                    self.folder(&child, at, child_end)?
                } else {
                    self.walk(&child)?
                };
                if !completed {
                    return Ok(false);
                }
            } else if self.rules.include_file(&child, self.root)
                && !self.builder.push_with(
                    child.as_os_str().as_bytes(),
                    kind,
                    m.len(),
                    m.mtime(),
                    created_of(&m),
                )
            {
                record_error(
                    self.log.errors,
                    self.log.count,
                    format!("{}: name too long to index", child.display()),
                );
            }
        }
        Ok(true)
    }
}

/// Whether `folder` or anything below it is in `changed` (sorted by bytes).
fn touches(changed: &[Vec<u8>], folder: &[u8]) -> bool {
    let at = changed.partition_point(|c| c.as_slice() < folder);
    if changed.get(at).is_some_and(|c| c == folder) {
        return true;
    }
    let mut below = folder.to_vec();
    if !below.ends_with(b"/") {
        below.push(b'/');
    }
    let at = changed.partition_point(|c| c.as_slice() < below.as_slice());
    changed.get(at).is_some_and(|c| c.starts_with(&below))
}

/// A folder's name list in short: how many names and a hash of them all,
/// the same whatever their order.
fn names_hash(group: &mut (u32, u64), name: &[u8]) {
    let hash = name.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    });
    group.0 += 1;
    group.1 ^= hash;
}
/// `path` split at its last `/` into folder and name.
fn split_name(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(0) => (b"/", &path[1..]),
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (b"", path),
    }
}

/// The entries of the NTFS root `root` built from its master file table,
/// through the same rules a walk applies. The MFT can hold names that Linux
/// does not list (a folder whose own index is damaged); to match Linux, a
/// folder whose names differ from the saved index is listed once with
/// `readdir`, and names missing there are dropped with everything under
/// them. After the first time, that is only the folders that changed.
/// Returns false, having added nothing usable, when `cancel` stops it.
#[allow(clippy::too_many_arguments)] // the scan's inputs, for one root, plus cancel
fn from_records(
    data_dir: &Path,
    rules: &crate::config::PatternRules,
    root: &Path,
    records: &[crate::changes::FileRecord],
    previous: &Table,
    builder: &mut Builder,
    log: &mut ScanLog,
    cancel: &dyn Fn() -> bool,
) -> Result<bool> {
    // How many records pass between looks at `cancel` (a few milliseconds).
    const EVERY: usize = 1 << 16;
    let root_bytes = root.as_os_str().as_bytes();
    // The helper sends the names in path order (a folder, then what it
    // holds), so there is nothing to sort: sorting two million paths took
    // 6 to 8 seconds.
    let order = crate::changes::ntfs::paths_in_order(records, root_bytes);
    debug_assert!(
        order.windows(2).all(|w| path_cmp(&w[0].0, &w[1].0).is_lt()),
        "ams-changes records are not in path order"
    );
    let meta = fs::symlink_metadata(root)?;
    if rules.index_folder(root, root) {
        builder.push_with(
            root_bytes,
            Kind::Folder,
            meta.len(),
            meta.mtime(),
            created_of(&meta),
        );
    }
    // What the rules keep, in path order. A folder the rules do not enter
    // is skipped with its contents.
    let mut kept: Vec<(Vec<u8>, usize, Kind)> = Vec::new();
    let mut skipped: Option<Vec<u8>> = None;
    for (n, (path, i)) in order.into_iter().enumerate() {
        if n % EVERY == 0 && cancel() {
            return Ok(false);
        }
        if skipped
            .as_ref()
            .is_some_and(|s| crate::table::within(&path, s))
        {
            continue;
        }
        skipped = None;
        *log.visited += 1;
        let record = &records[i];
        let p = Path::new(std::ffi::OsStr::from_bytes(&path));
        if excluded(p, data_dir) || !rules.traverse(p, root) {
            if record.dir {
                skipped = Some(path);
            }
            continue;
        }
        let (kind, keep) = if record.dir {
            (Kind::Folder, rules.index_folder(p, root))
        } else {
            (Kind::File, rules.include_file(p, root))
        };
        if keep {
            kept.push((path, i, kind));
        }
    }

    // Each folder's names now and in the saved index.
    let mut now: HashMap<&[u8], (u32, u64)> = HashMap::new();
    for (path, _, _) in &kept {
        let (folder, name) = split_name(path);
        names_hash(now.entry(folder).or_default(), name);
    }
    let start = previous.lower_bound(root_bytes);
    let mut saved: HashMap<Vec<u8>, (u32, u64)> = HashMap::new();
    let mut cursor = crate::table::DirCursor::default();
    for i in start..previous.subtree_end(start, root_bytes) {
        if let Some(folder) = previous.dir_path_with(&mut cursor, i)
            && crate::table::within(folder, root_bytes)
        {
            if !saved.contains_key(folder) {
                saved.insert(folder.to_vec(), Default::default());
            }
            if let Some(hash) = saved.get_mut(folder) {
                names_hash(hash, previous.name(i));
            }
        }
    }
    // What Linux lists in each folder that differs (unreadable: trust the MFT).
    let mut listed: HashMap<&[u8], HashSet<Vec<u8>>> = HashMap::new();
    for (folder, names) in &now {
        if cancel() {
            return Ok(false);
        }
        if saved.get(*folder) != Some(names)
            && let Ok(entries) = fs::read_dir(std::ffi::OsStr::from_bytes(folder))
        {
            let names = entries
                .filter_map(|e| e.ok().map(|e| e.file_name().into_vec()))
                .collect();
            listed.insert(folder, names);
        }
    }

    let mut hidden: Option<&[u8]> = None;
    for (n, (path, i, kind)) in kept.iter().enumerate() {
        if n % EVERY == 0 && cancel() {
            return Ok(false);
        }
        if hidden.is_some_and(|h| crate::table::within(path, h)) {
            continue;
        }
        hidden = None;
        let (folder, name) = split_name(path);
        if listed
            .get(folder)
            .is_some_and(|names| !names.contains(name))
        {
            if *kind == Kind::Folder {
                hidden = Some(path);
            }
            continue;
        }
        let record = &records[*i];
        if !builder.push_with(path, *kind, record.size, record.modified, record.created) {
            record_error(
                log.errors,
                log.count,
                format!("{}: name too long to index", String::from_utf8_lossy(path)),
            );
        }
    }
    Ok(true)
}
