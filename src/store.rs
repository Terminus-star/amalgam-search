use crate::{
    index::Snapshot,
    table::{Dirs, NO_DIR, RAW_ROW_BYTES, Sections, StoredParts, Table},
};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub mod delta_log;
mod legacy;
mod map;
mod sections;
use sections::{put_rows, put_u32s, take_bytes, take_rows, take_u32s};

/// The folder name under the XDG cache, config and runtime folders.
pub const APP_DIR: &str = "amalgam-search";
/// Those folders' name before the app was renamed; see `migrate_old_name`.
const OLD_APP_DIR: &str = "file-minnow";

/// `$XDG_CACHE_HOME`, else `~/.cache`.
pub fn cache_home() -> PathBuf {
    match std::env::var_os("XDG_CACHE_HOME").filter(|p| Path::new(p).is_absolute()) {
        Some(p) => PathBuf::from(p),
        None => {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".cache")
        }
    }
}
pub fn default_dir() -> PathBuf {
    cache_home().join(APP_DIR)
}
/// Copies the index and settings kept under the app's previous name the
/// first time the new folders don't exist, so nothing has to be rescanned.
/// It copies rather than moves, so an installed copy under the old name keeps
/// working. Each folder is filled under a temporary name and then renamed,
/// so an interrupted copy is simply redone on the next start.
pub fn migrate_old_name(cache_home: &Path, config_home: &Path) -> Result<()> {
    for (home, files) in [
        (cache_home, &["index.bin", "journal.log"][..]),
        (
            config_home,
            &["settings.json", "history.json", "window.json"][..],
        ),
    ] {
        let (old, new) = (home.join(OLD_APP_DIR), home.join(APP_DIR));
        if new.exists() || !old.is_dir() {
            continue;
        }
        let partial = home.join(format!("{APP_DIR}.migrating"));
        let _ = fs::remove_dir_all(&partial);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&partial)?;
        for file in files {
            if old.join(file).is_file() {
                fs::copy(old.join(file), partial.join(file))?;
            }
        }
        fs::rename(&partial, &new)?;
    }
    Ok(())
}
pub fn prepare(dir: &Path) -> Result<PathBuf> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::canonicalize(dir).context("Cannot resolve data directory")
}
/// Where a socket for `dir` lives. Unix socket paths are limited to about
/// 107 bytes, so long data directories put their sockets in the user's
/// private runtime directory instead, under a name derived from the path.
pub fn socket_path(dir: &Path, name: &str) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let direct = dir.join(name);
    if direct.as_os_str().len() < 100 {
        return direct;
    }
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return direct;
    };
    let hash = dir
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    let folder = runtime.join(APP_DIR);
    let _ = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder);
    folder.join(format!("{hash:016x}-{name}"))
}
pub fn writer_lock(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("writer.lock"))?;
    file.try_lock_exclusive().context("Another index writer is running for this data directory. Use a different --data-dir or stop it first")?;
    Ok(file)
}
const INDEX: &str = "index.bin";
/// Header, then a zstd-compressed body of raw table sections (see
/// `sections`) and the checksum of everything before it.
const MAGIC: &[u8; 8] = b"FMNIDX05";
/// The uncompressed layouts before it (`legacy`): still read, then replaced
/// by the next save. FMNIDX03 has no item counts; they are computed on load.
const MAGIC_04: &[u8; 8] = b"FMNIDX04";
const MAGIC_03: &[u8; 8] = b"FMNIDX03";
/// Earlier layouts of the same file; only a cache, so they are rebuilt.
const OLD_MAGICS: [&[u8; 8]; 1] = [b"FMNIDX02"];
/// zstd level: 1 compresses this data about as well as higher levels in a
/// fraction of the time.
const ZSTD_LEVEL: i32 = 1;
/// Files from older versions. They are only a cache, so they are deleted.
const LEGACY: [&str; 4] = [
    "index.sqlite",
    "index.sqlite-journal",
    "index.sqlite-wal",
    "index.sqlite-shm",
];

/// Removes caches written by earlier versions (the first preview used a
/// SQLite file that grew to hundreds of megabytes). Caller holds the writer lock.
pub fn remove_legacy(dir: &Path) -> Result<bool> {
    let mut removed = false;
    for name in LEGACY {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(removed)
}

/// Preserve an unreadable cache for inspection before rebuilding, keeping
/// only the most recent copy so repeated failures cannot fill the disk.
/// Caller must hold the writer lock.
pub fn quarantine(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name.to_string_lossy().starts_with("index.bin.corrupt-") {
            fs::remove_file(dir.join(&name))?;
        }
    }
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let path = dir.join(INDEX);
    if path.exists() {
        fs::rename(path, dir.join(format!("{INDEX}.corrupt-{suffix}")))?;
    }
    Ok(())
}

/// A fast, order-sensitive checksum of a byte stream, the same however the
/// stream is split into writes or reads. It detects truncation and
/// corruption, not deliberate tampering (the file is private to the user).
struct StreamSum {
    state: u64,
    tail: [u8; 8],
    tail_len: usize,
    total: u64,
}
impl StreamSum {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    fn new() -> Self {
        Self {
            state: 0,
            tail: [0; 8],
            tail_len: 0,
            total: 0,
        }
    }
    fn word(&mut self, word: [u8; 8]) {
        self.state = (self.state ^ u64::from_le_bytes(word))
            .wrapping_mul(Self::K)
            .rotate_left(27);
    }
    fn update(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len() as u64;
        if self.tail_len > 0 {
            let n = bytes.len().min(8 - self.tail_len);
            self.tail[self.tail_len..self.tail_len + n].copy_from_slice(&bytes[..n]);
            self.tail_len += n;
            bytes = &bytes[n..];
            if self.tail_len < 8 {
                return;
            }
            self.word(self.tail);
            self.tail_len = 0;
        }
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.word(*word);
        }
        self.tail[..rest.len()].copy_from_slice(rest);
        self.tail_len = rest.len();
    }
    fn finish(mut self) -> u64 {
        if self.tail_len > 0 {
            self.tail[self.tail_len..].fill(0);
            self.word(self.tail);
        }
        (self.state ^ self.total).wrapping_mul(Self::K)
    }
}

/// Passes writes through and sums them.
struct SumWrite<W: Write> {
    inner: W,
    sum: StreamSum,
}
impl<W: Write> Write for SumWrite<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.sum.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Passes reads through and sums them.
struct SumRead<R: Read> {
    inner: R,
    sum: StreamSum,
}
impl<R: Read> Read for SumRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.sum.update(&buf[..n]);
        Ok(n)
    }
}

/// Identifies one saved `index.bin`: the generation in its header, its
/// checksum (the last 8 bytes) and its length. `index.map` carries the stamp
/// of the file it was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    generation: u64,
    checksum: u64,
    bin_len: u64,
}

/// What the compressed body starts with: how many elements each section has.
#[derive(Clone, Copy, Debug)]
struct Counts {
    names: u64,
    dirs: u64,
    dir_bytes: u64,
    rows: u64,
    folders: u64,
    order: u64,
}
const COUNTS_BYTES: u64 = 6 * 8;
impl Counts {
    fn of(sections: &Sections) -> Self {
        Self {
            names: sections.names.len() as u64,
            dirs: sections.dirs.len() as u64,
            dir_bytes: sections.dirs.sections().2.len() as u64,
            rows: sections.rows.len() as u64,
            folders: sections.folder_rows.len() as u64,
            order: sections.order.len() as u64,
        }
    }
    /// The length of the whole uncompressed body, or None if it overflows.
    fn body_len(&self) -> Option<u64> {
        let parts = [
            (self.names, 1),
            (self.dirs, 8),
            (self.dir_bytes, 1),
            (self.rows, RAW_ROW_BYTES as u64),
            (self.folders, 8),
            (self.order, 4),
        ];
        parts.iter().try_fold(COUNTS_BYTES, |sum, (count, size)| {
            sum.checked_add(count.checked_mul(*size)?)
        })
    }
}

/// Writes the whole snapshot to a temporary file and renames it into place,
/// so a crash leaves either the previous index or the new one, never a mix.
/// The mapped cache (`map`) follows; it is only a cache, so failing to write
/// it does not fail the save.
/// Returns the time saved, the new index's `saved_at`.
pub fn save(dir: &Path, snapshot: &Snapshot) -> Result<u64> {
    // Pending changes go into the saved table; the log of them goes after.
    let compacted;
    let snapshot = if snapshot.delta.as_deref().is_some_and(|d| !d.is_empty()) {
        compacted = snapshot.compacted();
        &compacted
    } else {
        snapshot
    };
    let target = dir.join(INDEX);
    let temp = dir.join(format!("{INDEX}.tmp-{}", std::process::id()));
    let saved_at = crate::index::now();
    let result = (|| -> Result<Stamp> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        // Saving needs the name order: build it now rather than on the first
        // search after the next start.
        let sections = snapshot.entries.sections();
        let counts = Counts::of(&sections);
        let body_len = counts.body_len().context("Index is too large to save")?;
        let mut header = snapshot.header();
        header.saved_at = saved_at;
        let json = serde_json::to_vec(&header)?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(MAGIC)?;
        let mut out = SumWrite {
            inner: out,
            sum: StreamSum::new(),
        };
        out.write_all(&snapshot.generation.to_le_bytes())?;
        out.write_all(&body_len.to_le_bytes())?;
        out.write_all(&(json.len() as u64).to_le_bytes())?;
        out.write_all(&json)?;
        let mut body = zstd::Encoder::new(out, ZSTD_LEVEL)?;
        body.include_checksum(true)?;
        body.set_pledged_src_size(Some(body_len))?;
        for count in [
            counts.names,
            counts.dirs,
            counts.dir_bytes,
            counts.rows,
            counts.folders,
            counts.order,
        ] {
            body.write_all(&count.to_le_bytes())?;
        }
        let (parents, ends, dir_bytes) = sections.dirs.sections();
        body.write_all(sections.names)?;
        put_u32s(&mut body, parents)?;
        put_u32s(&mut body, ends)?;
        body.write_all(dir_bytes)?;
        put_rows(&mut body, sections.rows)?;
        put_u32s(&mut body, sections.folder_rows)?;
        put_u32s(&mut body, sections.folder_items)?;
        put_u32s(&mut body, sections.order)?;
        let out = body.finish()?;
        let checksum = out.sum.finish();
        let mut out = out.inner;
        out.write_all(&checksum.to_le_bytes())?;
        let file = out.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        let bin_len = file.metadata()?.len();
        fs::rename(&temp, &target)?;
        File::open(dir)?.sync_all()?;
        Ok(Stamp {
            generation: snapshot.generation,
            checksum,
            bin_len,
        })
    })();
    match result {
        Ok(stamp) => {
            let _ = map::write(dir, &snapshot.entries.sections(), &stamp);
            // The new index includes every logged change.
            delta_log::remove(dir);
            Ok(saved_at)
        }
        Err(e) => {
            let _ = fs::remove_file(&temp);
            Err(e)
        }
    }
}

/// Loads the saved index. A missing file is an empty index; an unreadable or
/// inconsistent one is an error so the caller can quarantine and rebuild it.
/// The table maps `index.map` when that matches `index.bin`.
pub fn load(dir: &Path) -> Result<Snapshot> {
    load_with(dir, true)
}

/// `load`, optionally ignoring the mapped cache (and not rewriting it).
pub fn load_with(dir: &Path, use_map: bool) -> Result<Snapshot> {
    let path = dir.join(INDEX);
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Snapshot::default()),
        Err(e) => return Err(e.into()),
    };
    let size = file.metadata()?.len();
    let mut magic = [0_u8; 8];
    file.read_exact(&mut magic)
        .context("Index file is truncated")?;
    if OLD_MAGICS.contains(&&magic) {
        // A previous version's cache: start empty, the next save replaces it.
        return Ok(Snapshot::default());
    }
    if &magic == MAGIC_04 || &magic == MAGIC_03 {
        let input = BufReader::with_capacity(1 << 20, file);
        return legacy::load(input, magic, size);
    }
    if &magic != MAGIC {
        bail!("Unknown index format; it will be rebuilt");
    }
    let mut snapshot = load_current(dir, file, size, use_map)?;
    // The changes since this index was saved (`delta.log`), on top of it.
    if let Some((delta, generation)) = delta_log::read(dir, &snapshot.entries, snapshot.saved_at) {
        snapshot.delta = Some(std::sync::Arc::new(delta));
        snapshot.generation = generation;
    }
    Ok(snapshot)
}

/// Reads `N` little-endian words from the sum-checked stream.
fn words<const N: usize>(input: &mut impl Read) -> Result<[u64; N]> {
    let mut bytes = [[0_u8; 8]; N];
    for word in &mut bytes {
        input.read_exact(word).context("Index file is truncated")?;
    }
    Ok(bytes.map(u64::from_le_bytes))
}

/// The FMNIDX05 layout, after its magic: generation, body length and header
/// length, the header (JSON), the zstd frame and the checksum.
fn load_current(dir: &Path, file: File, size: u64, use_map: bool) -> Result<Snapshot> {
    use std::os::unix::fs::FileExt;
    const FIXED: u64 = 8 + 3 * 8;
    if size < FIXED + 8 {
        bail!("Index file is truncated");
    }
    let mut trailer = [0_u8; 8];
    file.read_exact_at(&mut trailer, size - 8)
        .context("Index file is truncated")?;
    let stored = u64::from_le_bytes(trailer);
    let mut input = SumRead {
        inner: BufReader::with_capacity(1 << 16, &file),
        sum: StreamSum::new(),
    };
    let [generation, body_len, json_len] = words(&mut input)?;
    if json_len > size - FIXED - 8 {
        bail!("Index file is inconsistent");
    }
    let mut json = vec![0_u8; json_len as usize];
    input
        .read_exact(&mut json)
        .context("Index file is truncated")?;
    let mut snapshot: Snapshot = serde_json::from_slice(&json)?;
    if snapshot.generation != generation {
        bail!("Index file is inconsistent");
    }
    let stamp = Stamp {
        generation,
        checksum: stored,
        bin_len: size,
    };
    if use_map && let Some(table) = map::open(dir, &stamp) {
        snapshot.entries = table.into();
        return Ok(snapshot);
    }
    let compressed = size - FIXED - json_len - 8;
    let mut frame = zstd::Decoder::with_buffer(BufReader::with_capacity(
        1 << 20,
        (&mut input).take(compressed),
    ))?;
    snapshot.entries = read_body(&mut frame, body_len, compressed)?.into();
    // The frame must end here (reading its end checks zstd's own checksum),
    // and nothing may follow it before ours.
    if frame.read(&mut [0_u8])? != 0 {
        bail!("Index file is inconsistent");
    }
    let mut rest = Vec::new();
    frame.finish().read_to_end(&mut rest)?;
    if !rest.is_empty() || input.sum.finish() != stored {
        bail!("Index checksum mismatch; it will be rebuilt");
    }
    if use_map && stamp_is_current(dir, &stamp) {
        let _ = map::write(dir, &snapshot.entries.sections(), &stamp);
    }
    Ok(snapshot)
}

/// Whether `index.bin` is still the file `stamp` describes. Checked before
/// rewriting the cache, so a reader that was slow does not replace a newer
/// process's cache with an older one.
fn stamp_is_current(dir: &Path, stamp: &Stamp) -> bool {
    use std::os::unix::fs::FileExt;
    let Ok(file) = File::open(dir.join(INDEX)) else {
        return false;
    };
    let mut trailer = [0_u8; 8];
    file.metadata().is_ok_and(|m| m.len() == stamp.bin_len)
        && file
            .read_exact_at(&mut trailer, stamp.bin_len.saturating_sub(8))
            .is_ok()
        && u64::from_le_bytes(trailer) == stamp.checksum
}

/// Reads the sections of the decompressed body, `body_len` bytes long, into
/// a checked table. `compressed` bounds how much memory is reserved before
/// the data proves a count right.
fn read_body(input: &mut impl Read, body_len: u64, compressed: u64) -> Result<Table> {
    let mut input = input.take(body_len);
    let [names, dirs, dir_bytes, rows, folders, order] = words(&mut input)?;
    let counts = Counts {
        names,
        dirs,
        dir_bytes,
        rows,
        folders,
        order,
    };
    if counts.body_len() != Some(body_len) || dirs >= u64::from(NO_DIR) {
        bail!("Index file is inconsistent");
    }
    // Real data compresses about 5 to 1; allow far more before trusting a count.
    let reserve = usize::try_from(compressed.saturating_mul(16)).unwrap_or(usize::MAX);
    let names = take_bytes(&mut input, names, reserve)?;
    let parents = take_u32s(&mut input, dirs, reserve)?;
    let ends = take_u32s(&mut input, dirs, reserve)?;
    let dir_bytes = take_bytes(&mut input, dir_bytes, reserve)?;
    let rows = take_rows(&mut input, rows, reserve)?;
    let folder_rows = take_u32s(&mut input, folders, reserve)?;
    let folder_items = take_u32s(&mut input, folders, reserve)?;
    let order = take_u32s(&mut input, order, reserve)?;
    let inconsistent = || anyhow::anyhow!("Index file is inconsistent");
    let dirs = Dirs::from_columns(parents.into(), ends.into(), dir_bytes.into())
        .ok_or_else(inconsistent)?;
    Table::from_sections(StoredParts {
        names: names.into(),
        dirs,
        rows: rows.into(),
        folder_rows: folder_rows.into(),
        folder_items: folder_items.into(),
        order: Some(order.into()),
    })
    .ok_or_else(inconsistent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        index::{Entry, Kind},
        query::{SearchRequest, Sort, search},
    };

    #[test]
    fn migrates_the_old_folders_once() {
        let temp = tempfile::tempdir().unwrap();
        let (cache, config) = (temp.path().join("cache"), temp.path().join("config"));
        for dir in [cache.join(OLD_APP_DIR), config.join(OLD_APP_DIR)] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(cache.join(OLD_APP_DIR).join("index.bin"), b"index").unwrap();
        fs::write(cache.join(OLD_APP_DIR).join("writer.lock"), b"").unwrap();
        fs::write(config.join(OLD_APP_DIR).join("settings.json"), b"{}").unwrap();
        migrate_old_name(&cache, &config).unwrap();
        let new_index = cache.join(APP_DIR).join("index.bin");
        assert_eq!(fs::read(&new_index).unwrap(), b"index");
        assert_eq!(
            fs::read(config.join(APP_DIR).join("settings.json")).unwrap(),
            b"{}"
        );
        assert!(
            !cache.join(APP_DIR).join("writer.lock").exists(),
            "locks stay behind"
        );
        assert!(
            cache.join(OLD_APP_DIR).join("index.bin").exists(),
            "copied, not moved"
        );
        // Once the new folders exist they are never overwritten.
        fs::write(cache.join(OLD_APP_DIR).join("index.bin"), b"newer").unwrap();
        migrate_old_name(&cache, &config).unwrap();
        assert_eq!(fs::read(&new_index).unwrap(), b"index");
    }

    /// Folders with items, nested and non-ASCII names, a root of several
    /// components, a huge size, dates at the edges of the 32-bit range.
    fn sample(generation: u64) -> Snapshot {
        let entry = |path: &str, kind, size, modified, created| {
            Entry::new(path.as_bytes().to_vec(), kind, size, modified).created(created)
        };
        let none = crate::table::NO_DATE;
        Snapshot {
            roots: vec![b"/d".to_vec(), b"/home/user/docs".to_vec()],
            entries: std::sync::Arc::new(Table::from_entries(vec![
                entry("/d", Kind::Folder, 0, 5, none),
                entry("/d/a.txt", Kind::File, 10, 1_700_000_000, 1_600_000_000),
                entry("/d/sub", Kind::Folder, 0, 5, none),
                entry("/d/sub/b.txt", Kind::File, 20, 5, none),
                entry(
                    "/d/sub/École 10.md",
                    Kind::File,
                    1 << 40,
                    4_000_000_000,
                    none,
                ),
                entry("/d/sub/ecole 9.md", Kind::File, 3, -50, 7),
                entry("/d/sub/deep", Kind::Folder, 0, 5, none),
                entry("/d/empty", Kind::Folder, 0, 5, none),
                entry("/d/link", Kind::Link, 4, 5, none),
                entry("/home/user/docs", Kind::Folder, 0, 9, none),
                entry("/home/user/docs/Readme", Kind::File, 100, 9, none),
                entry("/home/user/docs/readme.md", Kind::File, 100, 9, none),
            ])),
            generation,
            scanned_at: 11,
            error_count: 2,
            errors: vec!["boom".into()],
            ..Snapshot::default()
        }
    }

    /// Everything observable about a table, to compare two loads.
    fn describe(table: &Table) -> Vec<String> {
        let mut out = vec![format!("{}", table.len())];
        for i in 0..table.len() {
            out.push(format!(
                "{} {:?} {:?} {:?} {:?}",
                String::from_utf8_lossy(&table.path(i)),
                table.row(i),
                table.items(i),
                table.dir_path(i),
                table.is_empty_folder(i),
            ));
        }
        out.push(format!("{:?}", table.name_order()));
        table
            .dirs()
            .for_each_path(|i, p| out.push(format!("dir {i} {}", String::from_utf8_lossy(p))));
        out.push(format!("{:?}", table.dir_rows()));
        out
    }

    fn results(snapshot: &Snapshot) -> Vec<Vec<Vec<u8>>> {
        [
            "",
            "md",
            "path:docs",
            "parent:/d/sub",
            "child:b.txt",
            "empty:",
            "folder:",
        ]
        .iter()
        .flat_map(|query| [Sort::Name, Sort::Path, Sort::Items, Sort::Modified].map(|s| (query, s)))
        .map(|(query, sort)| {
            let request = SearchRequest {
                query: (*query).into(),
                sort,
                limit: 100,
                ..Default::default()
            };
            let response = search(snapshot, &request, None).unwrap();
            response.entries.iter().map(|e| e.path.to_vec()).collect()
        })
        .collect()
    }

    fn magic_of(dir: &Path, name: &str) -> [u8; 8] {
        let mut magic = [0; 8];
        File::open(dir.join(name))
            .unwrap()
            .read_exact(&mut magic)
            .unwrap();
        magic
    }

    #[test]
    fn current_layout_round_trips_with_the_name_order() {
        let temp = tempfile::tempdir().unwrap();
        let snapshot = sample(7);
        save(temp.path(), &snapshot).unwrap();
        assert_eq!(&magic_of(temp.path(), INDEX), MAGIC);
        assert_eq!(&magic_of(temp.path(), map::MAP), b"AMSMAP01");
        let loaded = load_with(temp.path(), false).unwrap();
        assert!(!loaded.entries.is_mapped());
        assert!(
            loaded.entries.name_order_if_built().is_some(),
            "the order is read, not rebuilt"
        );
        assert_eq!(describe(&loaded.entries), describe(&snapshot.entries));
        assert_eq!(
            (loaded.generation, loaded.scanned_at, loaded.error_count),
            (7, 11, 2)
        );
        assert_eq!(loaded.roots, snapshot.roots);
        assert_eq!(loaded.errors, snapshot.errors);
        assert!(loaded.saved_at > 0);
        // Sizes keep 64 bits, dates are clamped to 32 (see `pack_date`).
        let big = (0..loaded.entries.len())
            .map(|i| loaded.entries.row(i))
            .find(|r| r.size == 1 << 40)
            .unwrap();
        assert_eq!(big.modified, 4_000_000_000);
        assert!(
            (0..loaded.entries.len()).any(|i| loaded.entries.row(i).modified == 0),
            "a date before 1970 is stored as 1970"
        );
    }

    #[test]
    fn earlier_layouts_still_load_and_are_replaced_on_save() {
        for magic in [MAGIC_04, MAGIC_03] {
            let temp = tempfile::tempdir().unwrap();
            let snapshot = sample(3);
            legacy::write::save(temp.path(), &snapshot, magic);
            assert_eq!(&magic_of(temp.path(), INDEX), magic);
            let old = load(temp.path()).unwrap();
            assert!(!old.entries.is_mapped());
            // Without the stored order it is built on the first search.
            assert_eq!(describe(&old.entries), describe(&snapshot.entries));
            assert_eq!(old.entries.items(0), 8, "item counts, stored or computed");
            assert_eq!(results(&old), results(&snapshot));
            assert!(
                !temp.path().join(map::MAP).exists(),
                "only a save writes it"
            );
            save(temp.path(), &old).unwrap();
            assert_eq!(&magic_of(temp.path(), INDEX), MAGIC);
            let new = load(temp.path()).unwrap();
            assert!(new.entries.is_mapped());
            assert_eq!(describe(&new.entries), describe(&snapshot.entries));
            assert_eq!(new.generation, 3);
        }
    }

    #[test]
    fn a_mapped_load_equals_an_owned_load() {
        let temp = tempfile::tempdir().unwrap();
        let snapshot = sample(4);
        save(temp.path(), &snapshot).unwrap();
        let owned = load_with(temp.path(), false).unwrap();
        let mapped = load_with(temp.path(), true).unwrap();
        assert!(mapped.entries.is_mapped() && !owned.entries.is_mapped());
        assert_eq!(
            mapped.entries.heap_bytes(),
            0,
            "nothing is copied to the heap"
        );
        assert_eq!(describe(&mapped.entries), describe(&owned.entries));
        assert_eq!(describe(&mapped.entries), describe(&snapshot.entries));
        assert_eq!(results(&mapped), results(&owned));
        assert_eq!(results(&mapped), results(&snapshot));
        assert_eq!(mapped.generation, owned.generation);
        assert_eq!(mapped.roots, owned.roots);
        // A mapped table can be saved again and used to build new ones.
        let temp2 = tempfile::tempdir().unwrap();
        save(temp2.path(), &mapped).unwrap();
        let again = load_with(temp2.path(), true).unwrap();
        assert_eq!(describe(&again.entries), describe(&snapshot.entries));
        let mut builder = crate::table::Builder::default();
        builder.copy_range(&mapped.entries, 0, mapped.entries.len());
        let copy = builder.finish();
        assert!(!copy.is_mapped());
        assert_eq!(copy.entries(), snapshot.entries.entries());
    }

    #[test]
    fn a_missing_stale_or_damaged_cache_falls_back_and_is_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let cache = dir.join(map::MAP);
        save(dir, &sample(1)).unwrap();
        let first = fs::read(&cache).unwrap();
        let expect = describe(&sample(1).entries);
        let check = |expect_mapped: bool| {
            let loaded = load(dir).unwrap();
            assert_eq!(loaded.entries.is_mapped(), expect_mapped);
            assert_eq!(describe(&loaded.entries), expect);
        };
        check(true);
        // Missing: read from index.bin, then the cache is back.
        fs::remove_file(&cache).unwrap();
        check(false);
        check(true);
        // Damaged: truncated, wrong magic, wrong byte order, longer than it says.
        let damages: [fn(&mut Vec<u8>); 5] = [
            |b: &mut Vec<u8>| b.truncate(b.len() - 8),
            |b: &mut Vec<u8>| b[0] = b'X',
            |b: &mut Vec<u8>| b[8] ^= 0xff,
            |b: &mut Vec<u8>| b.extend_from_slice(&[0; 8]),
            |b: &mut Vec<u8>| b[40] ^= 1,
        ];
        for damage in damages {
            let mut bytes = first.clone();
            damage(&mut bytes);
            fs::write(&cache, bytes).unwrap();
            check(false);
            check(true);
        }
        // Content that no longer fits together is refused too.
        let mut bytes = first.clone();
        let order_at = bytes.len() - 8 * 3;
        bytes[order_at] = 0xff;
        fs::write(&cache, bytes).unwrap();
        let loaded = load(dir).unwrap();
        assert_eq!(describe(&loaded.entries), expect);
        // Stale: the cache of another save never matches this index.bin.
        save(dir, &sample(2)).unwrap();
        fs::write(&cache, &first).unwrap();
        let loaded = load(dir).unwrap();
        assert!(!loaded.entries.is_mapped());
        assert_eq!(loaded.generation, 2);
        assert!(
            load(dir).unwrap().entries.is_mapped(),
            "rewritten for this save"
        );
        // index.bin gone: an empty index, whatever cache is left over.
        fs::remove_file(dir.join(INDEX)).unwrap();
        assert_eq!(load(dir).unwrap().entries.len(), 0);
    }

    #[test]
    fn damaged_index_files_are_errors() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        save(dir, &sample(1)).unwrap();
        let good = fs::read(dir.join(INDEX)).unwrap();
        let write = |bytes: &[u8]| {
            fs::write(dir.join(INDEX), bytes).unwrap();
            load_with(dir, false)
        };
        assert!(write(&good).is_ok());
        for cut in [3, 12, 40, good.len() / 2, good.len() - 9, good.len() - 1] {
            assert!(write(&good[..cut]).is_err(), "truncated to {cut}");
        }
        // Flipping any byte after the magic is caught by the frame checks,
        // the lengths or the checksum.
        for at in (8..good.len()).step_by(7) {
            let mut bytes = good.clone();
            bytes[at] ^= 0x40;
            assert!(write(&bytes).is_err(), "byte {at}");
        }
        let mut bytes = good.clone();
        bytes[..8].copy_from_slice(b"FMNIDX99");
        assert!(write(&bytes).is_err());
        // A header that promises a huge body fails on the missing data.
        let mut bytes = good.clone();
        bytes[16..24].copy_from_slice(&(1_u64 << 50).to_le_bytes());
        assert!(write(&bytes).is_err());
        // Stuff after the frame is refused.
        let mut bytes = good.clone();
        bytes.splice(good.len() - 8..good.len() - 8, [1, 2, 3]);
        assert!(write(&bytes).is_err());
        // Older layouts keep their own checks.
        legacy::write::save(dir, &sample(1), MAGIC_04);
        let mut bytes = fs::read(dir.join(INDEX)).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 1;
        assert!(write(&bytes).is_err());
        // The old-name caches are rebuilt, not errors.
        assert_eq!(write(b"FMNIDX02").unwrap().entries.len(), 0);
    }

    #[test]
    fn sections_that_contradict_each_other_are_refused() {
        use crate::table::StoredParts;
        let table = sample(1).entries;
        let sections = table.sections();
        let parts = |order: Vec<u32>| StoredParts {
            names: sections.names.to_vec().into(),
            dirs: table.dirs().clone(),
            rows: sections.rows.to_vec().into(),
            folder_rows: sections.folder_rows.to_vec().into(),
            folder_items: sections.folder_items.to_vec().into(),
            order: Some(order.into()),
        };
        assert!(Table::from_sections(parts(sections.order.to_vec())).is_some());
        let mut repeated = sections.order.to_vec();
        repeated[0] = repeated[1];
        assert!(Table::from_sections(parts(repeated)).is_none());
        let mut out_of_range = sections.order.to_vec();
        out_of_range[0] = u32::MAX;
        assert!(Table::from_sections(parts(out_of_range)).is_none());
        assert!(Table::from_sections(parts(vec![0])).is_none());
    }
}
