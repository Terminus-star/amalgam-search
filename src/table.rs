//! Compact in-memory index.
//!
//! Each parent directory path is stored once and file names share one byte
//! buffer, instead of keeping a separate full path for every entry. Rows are
//! kept in component-wise path order: a depth-first walk with siblings sorted
//! by name. That makes sorting by path free, keeps every subtree in one
//! contiguous range, and lets the builder deduplicate parent directories with
//! a stack of the current ancestors instead of a hash map.
use crate::index::{Entry, Kind};
use std::{cmp::Ordering, path::PathBuf, sync::OnceLock};

mod column;
pub(crate) use column::{Column, Plain};

/// Names buffer, parent folder paths and rows, for scanning.
pub(crate) type Parts<'a> = (&'a [u8], &'a Dirs, &'a [RawRow]);

/// Everything a table stores, borrowed, for writing to a file.
pub(crate) struct Sections<'a> {
    pub names: &'a [u8],
    pub dirs: &'a Dirs,
    pub rows: &'a [RawRow],
    pub folder_rows: &'a [u32],
    pub folder_items: &'a [u32],
    pub order: &'a [u32],
}

/// Everything a table stores, owned or mapped, as read from a file.
pub(crate) struct StoredParts {
    pub names: Column<u8>,
    pub dirs: Dirs,
    pub rows: Column<RawRow>,
    pub folder_rows: Column<u32>,
    pub folder_items: Column<u32>,
    pub order: Option<Column<u32>>,
}

/// Parent index of entries whose path has no parent, such as `/`.
pub const NO_DIR: u32 = u32::MAX;

/// Unknown creation time (the filesystem does not record one).
pub const NO_DATE: i64 = i64::MIN;

/// Stored dates are 32-bit seconds since 1970, good until 2106. Earlier
/// dates are stored as 1970 and later ones as the last representable second;
/// the all-ones value is kept for `NO_DATE`.
const NO_DATE_RAW: u32 = u32::MAX;
pub fn pack_date(seconds: i64) -> u32 {
    seconds.clamp(0, i64::from(NO_DATE_RAW) - 1) as u32
}
fn pack_created(seconds: i64) -> u32 {
    if seconds == NO_DATE {
        NO_DATE_RAW
    } else {
        pack_date(seconds)
    }
}
fn unpack_created(raw: u32) -> i64 {
    if raw == NO_DATE_RAW {
        NO_DATE
    } else {
        i64::from(raw)
    }
}

pub(crate) fn kind_byte(kind: Kind) -> u8 {
    match kind {
        Kind::File => 0,
        Kind::Folder => 1,
        Kind::Link => 2,
        Kind::Other => 3,
    }
}
pub(crate) fn kind_from_byte(byte: u8) -> Option<Kind> {
    Some(match byte {
        0 => Kind::File,
        1 => Kind::Folder,
        2 => Kind::Link,
        3 => Kind::Other,
        _ => return None,
    })
}

/// A row as stored: 28 bytes with 4-byte alignment (a `u64` would pad it to
/// 32) and no padding bytes, so the same bytes serve as the file record.
/// Use `Table::row` for the decoded values.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawRow {
    size_low: u32,
    size_high: u32,
    modified: u32,
    created: u32,
    name_offset: u32,
    pub(crate) dir: u32,
    name_len: u16,
    kind: u8,
    _pad: u8,
}
const _: () = assert!(std::mem::size_of::<RawRow>() == 28 && std::mem::align_of::<RawRow>() == 4);
// SAFETY: `repr(C)` with only integer fields, no padding (`_pad` is explicit,
// see the assertion above) and no invalid bit patterns: `kind` is a raw byte
// decoded with a fallback (`RawRow::kind`).
unsafe impl Plain for RawRow {}
pub(crate) const RAW_ROW_BYTES: usize = 28;
impl RawRow {
    /// Packs wide values; dates are clamped (see `pack_date`).
    #[allow(clippy::too_many_arguments)] // one per stored field
    pub(crate) fn new(
        size: u64,
        modified: i64,
        created: i64,
        name_offset: u32,
        dir: u32,
        name_len: u16,
        kind: Kind,
    ) -> Self {
        Self {
            size_low: size as u32,
            size_high: (size >> 32) as u32,
            modified: pack_date(modified),
            created: pack_created(created),
            name_offset,
            dir,
            name_len,
            kind: kind_byte(kind),
            _pad: 0,
        }
    }
    fn size(&self) -> u64 {
        u64::from(self.size_high) << 32 | u64::from(self.size_low)
    }
    fn set_size(&mut self, size: u64) {
        self.size_low = size as u32;
        self.size_high = (size >> 32) as u32;
    }
    fn kind(&self) -> Kind {
        kind_from_byte(self.kind).unwrap_or(Kind::Other)
    }
    pub(crate) fn name_range(&self) -> (u32, u16) {
        (self.name_offset, self.name_len)
    }
    /// The file record: the fields in order, little-endian.
    pub(crate) fn to_bytes(self) -> [u8; RAW_ROW_BYTES] {
        let mut out = [0_u8; RAW_ROW_BYTES];
        let words = [
            self.size_low,
            self.size_high,
            self.modified,
            self.created,
            self.name_offset,
            self.dir,
        ];
        for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        out[24..26].copy_from_slice(&self.name_len.to_le_bytes());
        out[26] = self.kind;
        out
    }
    /// None for an unknown kind.
    pub(crate) fn from_bytes(record: &[u8; RAW_ROW_BYTES]) -> Option<Self> {
        let word = |i: usize| u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        kind_from_byte(record[26])?;
        Some(Self {
            size_low: word(0),
            size_high: word(1),
            modified: word(2),
            created: word(3),
            name_offset: word(4),
            dir: word(5),
            name_len: u16::from_le_bytes([record[24], record[25]]),
            kind: record[26],
            _pad: 0,
        })
    }
}

/// One row, decoded. Dates are seconds since 1970 (see `pack_date`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// File size, or for a folder the total size of the indexed files
    /// inside it (computed by the builder).
    pub size: u64,
    pub modified: i64,
    /// Creation time, or `NO_DATE`.
    pub created: i64,
    pub dir: u32,
    pub kind: Kind,
}

/// Parent folders as a tree: each folder stores its parent's id and only its
/// own name, so a path component is kept once however many folders lie below
/// it. A folder without a parent in the table (a scan root, or a folder whose
/// parent holds no entries) stores its whole path. Parents come before their
/// children, in path order.
#[derive(Clone, Debug, Default)]
pub struct Dirs {
    parents: Column<u32>,
    bytes: Column<u8>,
    ends: Column<u32>,
}
impl Dirs {
    pub fn len(&self) -> usize {
        self.ends.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
    /// The parent's id, or `NO_DIR`.
    pub fn parent(&self, i: usize) -> u32 {
        self.parents[i]
    }
    /// The folder's own name (several components for a root).
    pub fn name(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.bytes[start..self.ends[i] as usize]
    }
    /// Appends a folder below `parent`. Returns false if the names would
    /// exceed 4 GiB.
    pub fn push(&mut self, parent: u32, name: &[u8]) -> bool {
        if self.bytes.len() + name.len() > u32::MAX as usize {
            return false;
        }
        self.parents.edit(|parents| parents.push(parent));
        let end = self.bytes.edit(|bytes| {
            bytes.extend_from_slice(name);
            bytes.len() as u32
        });
        self.ends.edit(|ends| ends.push(end));
        true
    }
    /// Whether the path of folder `i` ends in a slash (only a root can).
    fn ends_with_slash(&self, i: usize) -> bool {
        self.name(i).last() == Some(&b'/')
    }
    /// Writes the full path of folder `i` into `out`, replacing its contents.
    pub fn write(&self, i: usize, out: &mut Vec<u8>) {
        let separator = |parent: usize| usize::from(!self.ends_with_slash(parent));
        let mut total = 0;
        let mut at = i;
        loop {
            total += self.name(at).len();
            match self.parents[at] {
                NO_DIR => break,
                parent => total += separator(parent as usize),
            }
            at = self.parents[at] as usize;
        }
        out.clear();
        out.resize(total, b'/');
        let (mut end, mut at) = (total, i);
        loop {
            let name = self.name(at);
            out[end - name.len()..end].copy_from_slice(name);
            end -= name.len();
            match self.parents[at] {
                NO_DIR => break,
                parent => end -= separator(parent as usize),
            }
            at = self.parents[at] as usize;
        }
    }
    /// Calls `f` with every folder's id and full path, in id order. Ids are
    /// in path order, so each path is the previous one cut back to the
    /// parent's length plus a name: one copy per folder.
    pub fn for_each_path(&self, mut f: impl FnMut(usize, &[u8])) {
        let mut path = Vec::new();
        // The chain from the root to the previous folder: ids and path lengths.
        let mut chain: Vec<(u32, usize)> = Vec::new();
        for i in 0..self.len() {
            let parent = self.parents[i];
            while chain.last().is_some_and(|&(id, _)| id != parent) {
                chain.pop();
            }
            match chain.last() {
                Some(&(_, len)) => {
                    path.truncate(len);
                    if !self.ends_with_slash(parent as usize) {
                        path.push(b'/');
                    }
                    path.extend_from_slice(self.name(i));
                }
                None if parent == NO_DIR => {
                    path.clear();
                    path.extend_from_slice(self.name(i));
                }
                // Not in path order (a damaged file): build it from scratch.
                None => self.write(i, &mut path),
            }
            chain.push((i as u32, path.len()));
            f(i, &path);
        }
    }
    /// Calls `f` with the id of each folder whose full path is `path`.
    pub fn find(&self, path: &[u8], mut f: impl FnMut(usize)) {
        let trimmed = &path[..path.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1)];
        let tail = &trimmed[trimmed
            .iter()
            .rposition(|b| *b == b'/')
            .map_or(0, |i| i + 1)..];
        if tail.is_empty() {
            return self.for_each_path(|i, p| {
                if p == path {
                    f(i);
                }
            });
        }
        // Only folders whose own name ends like the path can match.
        let mut full = Vec::new();
        let mut start = 0;
        for (i, &end) in self.ends.iter().enumerate() {
            let name = &self.bytes[start..end as usize];
            start = end as usize;
            if name.last() == tail.last() && name.ends_with(tail) {
                self.write(i, &mut full);
                if full == path {
                    f(i);
                }
            }
        }
    }
    fn shrink_to_fit(&mut self) {
        self.parents.shrink_to_fit();
        self.bytes.shrink_to_fit();
        self.ends.shrink_to_fit();
    }
    fn heap_bytes(&self) -> usize {
        self.bytes.heap_bytes() + self.ends.heap_bytes() + self.parents.heap_bytes()
    }
    /// Builds the tree from stored sections, or None if they do not describe
    /// one: ends must ascend to the byte count and a parent must come before
    /// its child.
    pub(crate) fn from_columns(
        parents: Column<u32>,
        ends: Column<u32>,
        bytes: Column<u8>,
    ) -> Option<Self> {
        let sound = parents.len() == ends.len()
            && ends.windows(2).all(|w| w[0] <= w[1])
            && ends.last().is_none_or(|&last| last as usize == bytes.len())
            && parents
                .iter()
                .enumerate()
                .all(|(i, &p)| p == NO_DIR || (p as usize) < i);
        sound.then_some(Self {
            parents,
            bytes,
            ends,
        })
    }
    /// The sections as stored: parent ids, name ends and name bytes.
    pub(crate) fn sections(&self) -> (&[u32], &[u32], &[u8]) {
        (&self.parents, &self.ends, &self.bytes)
    }
}

/// Remembers the path of the last parent folder asked for, with those of its
/// ancestors. Rows in path order come in runs with the same parent, and the
/// next parent is usually near the last one, so a scan builds each folder
/// path from a few new components instead of from the root.
#[derive(Debug, Default)]
pub struct DirCursor {
    /// Ids and path lengths from the outermost folder to the current one.
    chain: Vec<(u32, usize)>,
    path: Vec<u8>,
    todo: Vec<u32>,
}
impl DirCursor {
    /// Leaves the path of folder `dir` in `self.path`.
    fn seek(&mut self, dirs: &Dirs, dir: u32) {
        if self.chain.last().is_some_and(|c| c.0 == dir) {
            return;
        }
        // The usual cases: a child of the current folder or a sibling of it.
        let parent = dirs.parent(dir as usize);
        let n = self.chain.len();
        let keep = match parent {
            NO_DIR => Some(0),
            _ if n >= 1 && self.chain[n - 1].0 == parent => Some(n),
            _ if n >= 2 && self.chain[n - 2].0 == parent => Some(n - 1),
            _ => None,
        };
        if let Some(keep) = keep {
            self.chain.truncate(keep);
            self.path.truncate(self.chain.last().map_or(0, |c| c.1));
            self.todo.clear();
            self.todo.push(dir);
        } else {
            self.todo.clear();
            self.walk_up(dirs, dir);
        }
        self.extend(dirs);
    }
    /// Walks up to the nearest folder whose path is already built, listing
    /// the folders in between.
    fn walk_up(&mut self, dirs: &Dirs, dir: u32) {
        let mut at = dir;
        loop {
            // Usually near the end: the current folder, its parent or a sibling.
            if let Some(k) = self.chain.iter().rposition(|c| c.0 == at) {
                self.chain.truncate(k + 1);
                self.path.truncate(self.chain[k].1);
                break;
            }
            self.todo.push(at);
            at = dirs.parent(at as usize);
            if at == NO_DIR {
                self.chain.clear();
                self.path.clear();
                break;
            }
        }
    }
    /// Appends the listed folders, outermost last in `todo`.
    fn extend(&mut self, dirs: &Dirs) {
        while let Some(id) = self.todo.pop() {
            let parent = dirs.parent(id as usize);
            if parent != NO_DIR && !dirs.ends_with_slash(parent as usize) {
                self.path.push(b'/');
            }
            self.path.extend_from_slice(dirs.name(id as usize));
            self.chain.push((id, self.path.len()));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Table {
    names: Column<u8>,
    dirs: Dirs,
    rows: Column<RawRow>,
    /// Item counts of the folders that have any, as ascending row numbers
    /// and the counts at the same positions (see `items`).
    folder_rows: Column<u32>,
    folder_items: Column<u32>,
    name_order: OnceLock<Column<u32>>,
    folded: OnceLock<Folded>,
    /// Recent `fuzzy:` hits on this table, so the next keystroke rescans less.
    fuzzy: crate::query::FuzzyMemo,
}

/// Folded forms (see `fold`) of the names that contain non-ASCII bytes,
/// stored back to back like the names buffer, with the row of each.
#[derive(Clone, Debug, Default)]
pub struct Folded {
    pub bytes: Vec<u8>,
    pub ends: Vec<u32>,
    pub rows: Vec<u32>,
}
impl Folded {
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn range(&self, k: usize) -> (usize, usize) {
        let start = if k == 0 { 0 } else { self.ends[k - 1] as usize };
        (start, self.ends[k] as usize)
    }
    pub fn get(&self, k: usize) -> &[u8] {
        let (start, end) = self.range(k);
        &self.bytes[start..end]
    }
}

/// Component-wise byte order: `/` sorts before every other byte, so a folder's
/// descendants come right after it and before its next sibling.
pub fn path_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let key = |c: u8| if c == b'/' { 0_u16 } else { u16::from(c) + 1 };
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return key(*x).cmp(&key(*y));
        }
    }
    a.len().cmp(&b.len())
}

/// Appends a name's natural sort key, whose byte order is the natural name
/// order: ASCII letters lowercased, and each run of digits replaced by its
/// length without leading zeros, then those digits, so `2` sorts before
/// `10`. Lengths of 1 to 8 are the bytes `1` to `8`; longer runs are `9`
/// and a length byte. Digits keep their place among other characters this
/// way, and key bytes are never zero, so a zero-padded prefix stands for
/// the key. `name` must be ASCII or already folded (`natural_source`).
fn push_natural_key(name: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at < name.len() {
        let c = name[at];
        if !c.is_ascii_digit() {
            out.push(c.to_ascii_lowercase());
            at += 1;
            continue;
        }
        let (start, end) = digit_run(name, at);
        let first = run_first_byte(name, at);
        out.push(first);
        if first == b'9' {
            out.push(run_length(start, end) as u8);
        }
        out.extend_from_slice(&name[start..end]);
        at = end;
    }
}
/// The run of digits starting at `at`: the digits without leading zeros
/// (keeping at least one) and the end of the run.
fn digit_run(name: &[u8], at: usize) -> (usize, usize) {
    let end = at + name[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    let mut start = at;
    while start + 1 < end && name[start] == b'0' {
        start += 1;
    }
    (start, end)
}
fn run_length(start: usize, end: usize) -> usize {
    (end - start).min(255)
}
/// The first key byte of the run of digits at `at`.
fn run_first_byte(name: &[u8], at: usize) -> u8 {
    let (start, end) = digit_run(name, at);
    match run_length(start, end) {
        length @ 1..=8 => b'0' + length as u8,
        _ => b'9',
    }
}
/// A name in the form its natural key is built from: non-ASCII names are
/// folded, so accents and case do not change where they sort.
fn natural_source(name: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if name.is_ascii() {
        std::borrow::Cow::Borrowed(name)
    } else {
        std::borrow::Cow::Owned(crate::fold::fold(name))
    }
}
fn natural_key(name: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + 8);
    push_natural_key(&natural_source(name), &mut key);
    key
}
/// Compares the natural keys of two names without building them. ASCII
/// text is compared in place; at the first non-ASCII byte the keys of both
/// (folded) names are built and compared.
fn natural_key_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    loop {
        let (Some(&x), Some(&y)) = (a.get(i), b.get(j)) else {
            return (a.len() - i).min(1).cmp(&(b.len() - j).min(1));
        };
        if !x.is_ascii() || !y.is_ascii() {
            return natural_key(a).cmp(&natural_key(b));
        }
        match (x.is_ascii_digit(), y.is_ascii_digit()) {
            (true, true) => {
                let (sa, ea) = digit_run(a, i);
                let (sb, eb) = digit_run(b, j);
                let order = run_length(sa, ea)
                    .cmp(&run_length(sb, eb))
                    .then_with(|| a[sa..ea].cmp(&b[sb..eb]));
                if order.is_ne() {
                    return order;
                }
                (i, j) = (ea, eb);
            }
            // A run's first key byte is a digit, compared with the other
            // name's (non-digit) character.
            (true, false) => return run_first_byte(a, i).cmp(&y.to_ascii_lowercase()),
            (false, true) => return x.to_ascii_lowercase().cmp(&run_first_byte(b, j)),
            (false, false) => {
                let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if order.is_ne() {
                    return order;
                }
                (i, j) = (i + 1, j + 1);
            }
        }
    }
}
/// Natural name order, as file managers sort: case- and accent-insensitive,
/// with numbers compared by value (`IMG_2` before `IMG_10`). Names that only
/// differ in case, accents or leading zeros fall back to their bytes, so the
/// order is total and identical names stay next to each other.
pub fn name_cmp(a: &[u8], b: &[u8]) -> Ordering {
    // Skip the identical start, backing up to an ASCII character that is
    // not a digit: a run of digits is compared as a whole number, and a
    // multi-byte character is folded as a whole.
    let mut same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    if same == a.len() && same == b.len() {
        return Ordering::Equal;
    }
    while same > 0 && (a[same - 1].is_ascii_digit() || !a[same - 1].is_ascii()) {
        same -= 1;
    }
    natural_key_cmp(&a[same..], &b[same..]).then_with(|| a.cmp(b))
}
/// The first eight bytes of a natural key, zero-padded.
fn key_prefix(key: &[u8]) -> u64 {
    let mut prefix = [0_u8; 8];
    let n = key.len().min(8);
    prefix[..n].copy_from_slice(&key[..n]);
    u64::from_be_bytes(prefix)
}

/// `path` equals `root` or lies below it.
pub fn within(path: &[u8], root: &[u8]) -> bool {
    path.starts_with(root)
        && (path.len() == root.len() || root.ends_with(b"/") || path[root.len()] == b'/')
}

fn split(path: &[u8]) -> (Option<&[u8]>, &[u8]) {
    match path.iter().rposition(|b| *b == b'/') {
        Some(_) if path == b"/" => (None, path),
        Some(0) => (Some(&path[..1]), &path[1..]),
        Some(i) => (Some(&path[..i]), &path[i + 1..]),
        None => (None, path),
    }
}

impl Table {
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn row(&self, i: usize) -> Row {
        let row = &self.rows[i];
        Row {
            size: row.size(),
            modified: i64::from(row.modified),
            created: unpack_created(row.created),
            dir: row.dir,
            kind: row.kind(),
        }
    }
    /// For a folder, how many indexed files and folders are inside it, at any
    /// depth (computed by the builder); 0 otherwise.
    pub fn items(&self, i: usize) -> u32 {
        match self.folder_rows.binary_search(&(i as u32)) {
            Ok(k) => self.folder_items[k],
            Err(_) => 0,
        }
    }
    pub fn name(&self, i: usize) -> &[u8] {
        let row = &self.rows[i];
        &self.names[row.name_offset as usize..row.name_offset as usize + row.name_len as usize]
    }
    /// The path of row `i`'s parent folder.
    pub fn dir_path(&self, i: usize) -> Option<Vec<u8>> {
        let dir = self.rows[i].dir;
        (dir != NO_DIR).then(|| {
            let mut path = Vec::new();
            self.dirs.write(dir as usize, &mut path);
            path
        })
    }
    /// Like `dir_path`, but borrowed from `cursor`, which keeps the path of
    /// the last folder so that rows of one folder share it.
    pub fn dir_path_with<'a>(&self, cursor: &'a mut DirCursor, i: usize) -> Option<&'a [u8]> {
        let dir = self.rows[i].dir;
        if dir == NO_DIR {
            return None;
        }
        cursor.seek(&self.dirs, dir);
        Some(&cursor.path)
    }
    pub fn dirs(&self) -> &Dirs {
        &self.dirs
    }
    /// Writes the full path of row `i` into `out`, replacing its contents.
    pub fn write_path(&self, i: usize, out: &mut Vec<u8>) {
        let dir = self.rows[i].dir;
        if dir == NO_DIR {
            out.clear();
        } else {
            self.dirs.write(dir as usize, out);
            if out.last() != Some(&b'/') {
                out.push(b'/');
            }
        }
        out.extend_from_slice(self.name(i));
    }
    /// `write_path` for scanning rows in order; see `DirCursor`.
    pub fn write_path_with(&self, cursor: &mut DirCursor, i: usize, out: &mut Vec<u8>) {
        out.clear();
        if let Some(dir) = self.dir_path_with(cursor, i) {
            out.extend_from_slice(dir);
            if !dir.ends_with(b"/") {
                out.push(b'/');
            }
        }
        out.extend_from_slice(self.name(i));
    }
    pub fn path(&self, i: usize) -> Vec<u8> {
        let mut path = Vec::new();
        self.write_path(i, &mut path);
        path
    }
    pub fn entry(&self, i: usize) -> Entry {
        let row = self.row(i);
        let mut entry =
            Entry::new(self.path(i), row.kind, row.size, row.modified).created(row.created);
        entry.items = self.items(i);
        entry
    }
    /// The item count of every row, for sorting by it.
    pub fn item_counts(&self) -> Vec<u32> {
        let mut counts = vec![0; self.rows.len()];
        for (row, items) in self.folder_rows.iter().zip(self.folder_items.iter()) {
            counts[*row as usize] = *items;
        }
        counts
    }
    /// Whether parent folder `dir` is row `i` itself.
    fn dir_is_row(&self, dir: u32, i: usize) -> bool {
        let row = &self.rows[i];
        if dir == NO_DIR || dir == row.dir {
            return false;
        }
        // The builder links a folder's node below the row's own parent, under
        // the row's name; only a node that stores a whole path needs the
        // paths built and compared.
        match self.dirs.parent(dir as usize) {
            parent if parent == row.dir => self.dirs.name(dir as usize) == self.name(i),
            NO_DIR => {
                let (mut a, mut b) = (Vec::new(), Vec::new());
                self.write_path(i, &mut a);
                self.dirs.write(dir as usize, &mut b);
                a == b
            }
            _ => false,
        }
    }
    /// Whether folder row `i` has no indexed entries inside it.
    pub fn is_empty_folder(&self, i: usize) -> bool {
        self.rows[i].kind() == Kind::Folder
            && self
                .rows
                .get(i + 1)
                .is_none_or(|next| !self.dir_is_row(next.dir, i))
    }
    /// For each parent folder path (by `dir` id), the row of that folder, or
    /// `u32::MAX` when the folder itself is not indexed (a root's parent).
    pub fn dir_rows(&self) -> Vec<u32> {
        let mut dir_rows = vec![u32::MAX; self.dirs.len()];
        for j in 1..self.rows.len() {
            let dir = self.rows[j].dir;
            // The first child follows its folder directly in path order, so
            // only that child needs the comparison.
            if dir != NO_DIR
                && dir_rows[dir as usize] == u32::MAX
                && self.rows[j - 1].kind() == Kind::Folder
                && self.dir_is_row(dir, j - 1)
            {
                dir_rows[dir as usize] = (j - 1) as u32;
            }
        }
        dir_rows
    }
    /// Materializes every entry. Intended for tests and small tools only.
    pub fn entries(&self) -> Vec<Entry> {
        (0..self.len()).map(|i| self.entry(i)).collect()
    }
    pub fn iter(&self) -> impl Iterator<Item = EntryRef<'_>> + '_ {
        (0..self.len()).map(move |index| {
            let row = self.row(index);
            EntryRef {
                table: self,
                index,
                kind: row.kind,
                size: row.size,
                modified: row.modified,
                created: row.created,
            }
        })
    }
    pub fn from_entries(mut entries: Vec<Entry>) -> Self {
        entries.sort_by(|a, b| path_cmp(&a.path, &b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        let mut builder = Builder::with_capacity(entries.len());
        for e in &entries {
            builder.push_with(&e.path, e.kind, e.size, e.modified, e.created);
        }
        builder.finish()
    }
    /// Approximate heap bytes held by the table, for status reporting.
    pub fn heap_bytes(&self) -> usize {
        self.names.heap_bytes()
            + self.rows.heap_bytes()
            + self.folder_rows.heap_bytes()
            + self.folder_items.heap_bytes()
            + self.dirs.heap_bytes()
            + self.name_order.get().map_or(0, Column::heap_bytes)
            + self.folded.get().map_or(0, |f| {
                f.bytes.capacity() + f.ends.capacity() * 4 + f.rows.capacity() * 4
            })
    }
    /// First row whose path is not before `path` in component order.
    pub fn lower_bound(&self, path: &[u8]) -> usize {
        let mut scratch = Vec::new();
        let (mut low, mut high) = (0, self.rows.len());
        while low < high {
            let mid = (low + high) / 2;
            self.write_path(mid, &mut scratch);
            if path_cmp(&scratch, path) == Ordering::Less {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }
    /// End of the contiguous range of rows at or below `root`, starting at
    /// `start` (normally `lower_bound(root)`).
    pub fn subtree_end(&self, start: usize, root: &[u8]) -> usize {
        let mut scratch = Vec::new();
        let (mut low, mut high) = (start, self.rows.len());
        while low < high {
            let mid = (low + high) / 2;
            self.write_path(mid, &mut scratch);
            if within(&scratch, root) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }
    /// Row indices in natural name order (`name_cmp`), ties in path order.
    /// Built once per table.
    pub fn name_order(&self) -> &[u32] {
        self.name_order.get_or_init(|| self.sort_names().into())
    }
    fn sort_names(&self) -> Vec<u32> {
        // Every name's natural key, built once and compared as bytes.
        // Lower-case ASCII names without digits are their own key.
        let mut keys = Vec::new();
        let mut spans: Vec<(u32, u32)> = Vec::with_capacity(self.len());
        for i in 0..self.len() {
            let name = self.name(i);
            if name
                .iter()
                .all(|b| b.is_ascii() && !b.is_ascii_digit() && !b.is_ascii_uppercase())
            {
                spans.push((u32::MAX, 0));
                continue;
            }
            let start = keys.len();
            push_natural_key(&natural_source(name), &mut keys);
            // Keys are about as long as the names, which fit in 4 GiB.
            spans.push((start as u32, (keys.len() - start) as u32));
        }
        let own_key = |i: u32| spans[i as usize].0 == u32::MAX;
        let key = |i: u32| match spans[i as usize] {
            (u32::MAX, _) => self.name(i as usize),
            (start, len) => &keys[start as usize..start as usize + len as usize],
        };
        // Sorting fixed-size prefixes is much faster than comparing
        // keys through the buffer; equal prefixes are then refined.
        let mut prefixes: Vec<(u64, u32)> = (0..self.len() as u32)
            .map(|i| (key_prefix(key(i)), i))
            .collect();
        prefixes.sort_unstable();
        let mut order: Vec<u32> = prefixes.iter().map(|k| k.1).collect();
        let mut start = 0;
        while start < prefixes.len() {
            let mut end = start + 1;
            while end < prefixes.len() && prefixes[end].0 == prefixes[start].0 {
                end += 1;
            }
            if end - start > 1 {
                // Stable: rows with equal prefixes are in index order
                // already, which keeps ties in path order, and runs of
                // equal names (`index.js` in every package) cost one
                // comparison each.
                order[start..end].sort_by(|&a, &b| {
                    let order = key(a).cmp(key(b));
                    // Names that are their own key are equal when their keys are.
                    if order.is_ne() || (own_key(a) && own_key(b)) {
                        order
                    } else {
                        self.name(a as usize).cmp(self.name(b as usize))
                    }
                });
            }
            start = end;
        }
        order
    }
    /// Folded names of the rows whose names are not plain ASCII. Built once
    /// per table on first use; ASCII names need no folded copy because the
    /// scanner compares them case-insensitively as they are.
    pub fn folded(&self) -> &Folded {
        self.folded.get_or_init(|| {
            let mut folded = Folded::default();
            for i in 0..self.rows.len() {
                let name = self.name(i);
                if !name.is_ascii() {
                    folded.bytes.extend(crate::fold::fold(name));
                    folded.ends.push(folded.bytes.len() as u32);
                    folded.rows.push(i as u32);
                }
            }
            folded
        })
    }
    /// The name order, if a search has already built it.
    pub fn name_order_if_built(&self) -> Option<&[u32]> {
        self.name_order.get().map(|order| &**order)
    }
    /// Derives the name order after a splice instead of re-sorting every row.
    ///
    /// `kept` lists `(old_start, old_end, new_start)` ranges copied unchanged
    /// from `old`; every other row of `self` is new. Unchanged rows keep their
    /// relative order (their indices only shift), so the old order is reused
    /// and only the new rows are sorted and inserted by binary search.
    pub fn splice_name_order(&self, old: &Table, kept: &[(usize, usize, usize)]) {
        let Some(old_order) = old.name_order_if_built() else {
            return;
        };
        let mut remap = vec![u32::MAX; old.len()];
        let mut is_new = vec![true; self.len()];
        for &(start, end, new_start) in kept {
            for (offset, old_index) in (start..end).enumerate() {
                remap[old_index] = (new_start + offset) as u32;
                is_new[new_start + offset] = false;
            }
        }
        let fresh: Vec<u32> = (0..self.len() as u32)
            .filter(|i| is_new[*i as usize])
            .collect();
        // Many new rows: a full sort is as cheap, so let it happen lazily.
        if fresh.len() > 65_536 && fresh.len() > self.len() / 8 {
            return;
        }
        let compare = |a: &u32, b: &u32| {
            name_cmp(self.name(*a as usize), self.name(*b as usize)).then(a.cmp(b))
        };
        let kept_order: Vec<u32> = old_order
            .iter()
            .map(|i| remap[*i as usize])
            .filter(|i| *i != u32::MAX)
            .collect();
        let mut fresh = fresh;
        fresh.sort_unstable_by(compare);
        let mut order = Vec::with_capacity(self.len());
        let mut from = 0;
        for row in fresh {
            let at =
                from + kept_order[from..].partition_point(|k| compare(k, &row) == Ordering::Less);
            order.extend_from_slice(&kept_order[from..at]);
            order.push(row);
            from = at;
        }
        order.extend_from_slice(&kept_order[from..]);
        let _ = self.name_order.set(order.into());
    }
    pub(crate) fn parts(&self) -> Parts<'_> {
        (&self.names, &self.dirs, &self.rows)
    }
    /// The arrays as stored, with the name order (built now if need be).
    pub(crate) fn sections(&self) -> Sections<'_> {
        Sections {
            names: &self.names,
            dirs: &self.dirs,
            rows: &self.rows,
            folder_rows: &self.folder_rows,
            folder_items: &self.folder_items,
            order: self.name_order(),
        }
    }
    /// Whether the rows are read from a mapped file.
    pub fn is_mapped(&self) -> bool {
        self.rows.is_mapped()
    }
    /// Assembles a table from stored arrays, or None if they contradict each
    /// other in a way searches would trip over: names must be back to back
    /// in row order, parents and kinds must be valid, folder counts must
    /// ascend and the name order must be a permutation (or absent).
    pub(crate) fn from_sections(parts: StoredParts) -> Option<Self> {
        let StoredParts {
            names,
            dirs,
            rows,
            folder_rows,
            folder_items,
            order,
        } = parts;
        let mut next_name = 0_usize;
        for row in rows.iter() {
            let (offset, len) = row.name_range();
            if offset as usize != next_name
                || (row.dir != NO_DIR && row.dir as usize >= dirs.len())
                || kind_from_byte(row.kind).is_none()
            {
                return None;
            }
            next_name += len as usize;
        }
        let ascending = folder_rows.windows(2).all(|w| w[0] < w[1])
            && folder_rows
                .last()
                .is_none_or(|&r| (r as usize) < rows.len());
        if next_name != names.len() || !ascending || folder_rows.len() != folder_items.len() {
            return None;
        }
        if let Some(order) = &order {
            let mut seen = vec![false; rows.len()];
            let permutation = order.len() == rows.len()
                && order.iter().all(|&i| match seen.get_mut(i as usize) {
                    Some(seen) if !*seen => {
                        *seen = true;
                        true
                    }
                    _ => false,
                });
            if !permutation {
                return None;
            }
        }
        let table = Self::from_parts(names, dirs, rows, folder_rows, folder_items);
        if let Some(order) = order {
            let _ = table.name_order.set(order);
        }
        Some(table)
    }
    pub(crate) fn from_parts(
        names: Column<u8>,
        dirs: Dirs,
        rows: Column<RawRow>,
        folder_rows: Column<u32>,
        folder_items: Column<u32>,
    ) -> Self {
        Self {
            names,
            dirs,
            rows,
            folder_rows,
            folder_items,
            name_order: OnceLock::new(),
            folded: OnceLock::new(),
            fuzzy: Default::default(),
        }
    }
    pub(crate) fn fuzzy_memo(&self) -> &crate::query::FuzzyMemo {
        &self.fuzzy
    }
}

/// Borrowed view of one row, convenient for tests and diagnostics.
pub struct EntryRef<'a> {
    table: &'a Table,
    index: usize,
    pub kind: Kind,
    pub size: u64,
    pub modified: i64,
    pub created: i64,
}
impl EntryRef<'_> {
    pub fn name(&self) -> &[u8] {
        self.table.name(self.index)
    }
    pub fn path(&self) -> Vec<u8> {
        self.table.path(self.index)
    }
    pub fn path_buf(&self) -> PathBuf {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(self.path()).into()
    }
}

/// Adds parent folders to a `Dirs` in path order. A folder is stored below
/// the innermost earlier folder that contains it, found with a stack of the
/// open ancestors, which is exact for ordered input.
#[derive(Default)]
pub(crate) struct DirInterner {
    pub(crate) dirs: Dirs,
    /// The open folders from the outermost down, with their path lengths;
    /// `open_path` holds the innermost one's path.
    ancestors: Vec<(u32, usize)>,
    open_path: Vec<u8>,
}
impl DirInterner {
    /// The id of `dir`, adding it unless it is the innermost open folder or
    /// an ancestor of it.
    pub(crate) fn intern(&mut self, dir: &[u8]) -> u32 {
        while let Some(&(top, len)) = self.ancestors.last() {
            if &self.open_path[..len] == dir {
                return top;
            }
            if within(dir, &self.open_path[..len]) {
                break;
            }
            self.pop();
        }
        self.add(dir)
    }
    fn pop(&mut self) {
        self.ancestors.pop();
        self.open_path
            .truncate(self.ancestors.last().map_or(0, |a| a.1));
    }
    /// Adds `dir` as a new folder, even if it is already there.
    pub(crate) fn add(&mut self, dir: &[u8]) -> u32 {
        while let Some(&(_, len)) = self.ancestors.last() {
            if within(dir, &self.open_path[..len]) {
                break;
            }
            self.pop();
        }
        let id = self.dirs.len() as u32;
        // A folder below the innermost open one stores only the rest of its
        // path. An empty rest (a trailing slash) would break the join: store
        // the whole path instead.
        let (parent, name) = match self.ancestors.last() {
            Some(&(top, len)) => {
                let rest = &dir[len..];
                let name = if self.open_path.ends_with(b"/") {
                    rest
                } else {
                    rest.get(1..).unwrap_or_default()
                };
                if name.is_empty() {
                    (NO_DIR, dir)
                } else {
                    (top, name)
                }
            }
            None => (NO_DIR, dir),
        };
        // Over 4 GiB of folder names is not a realistic index; keep going
        // with the last folder rather than failing the whole scan.
        if !self.dirs.push(parent, name) {
            return id.saturating_sub(1);
        }
        if parent == NO_DIR {
            self.ancestors.clear();
        }
        self.open_path.clear();
        self.open_path.extend_from_slice(dir);
        self.ancestors.push((id, dir.len()));
        id
    }
}

/// Appends rows in component path order. Parent directories are deduplicated
/// through the stack of open ancestors, which is exact for ordered input.
pub struct Builder {
    names: Vec<u8>,
    dirs: DirInterner,
    rows: Vec<RawRow>,
}
impl Default for Builder {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}
impl Builder {
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            names: Vec::with_capacity(rows * 16),
            dirs: DirInterner::default(),
            rows: Vec::with_capacity(rows),
        }
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    /// Returns false when the name is too long to store (over 65535 bytes,
    /// far beyond Linux's 255-byte limit) or the buffer would overflow.
    pub fn push(&mut self, path: &[u8], kind: Kind, size: u64, modified: i64) -> bool {
        self.push_with(path, kind, size, modified, NO_DATE)
    }
    pub fn push_with(
        &mut self,
        path: &[u8],
        kind: Kind,
        size: u64,
        modified: i64,
        created: i64,
    ) -> bool {
        let (dir, name) = split(path);
        if name.len() > u16::MAX as usize || self.names.len() + name.len() > u32::MAX as usize {
            return false;
        }
        let dir = match dir {
            Some(dir) => self.dirs.intern(dir),
            None => NO_DIR,
        };
        let name_offset = self.names.len() as u32;
        self.names.extend_from_slice(name);
        self.rows.push(RawRow::new(
            size,
            modified,
            created,
            name_offset,
            dir,
            name.len() as u16,
            kind,
        ));
        true
    }
    /// Copies rows `start..end` of an existing table. Names move as one block
    /// and each parent folder is resolved once per run of siblings.
    pub fn copy_range(&mut self, table: &Table, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let first = table.rows[start].name_offset as usize;
        let last = &table.rows[end - 1];
        let stop = last.name_offset as usize + last.name_len as usize;
        let shift = self.names.len() as i64 - first as i64;
        self.names.extend_from_slice(&table.names[first..stop]);
        let (mut old_dir, mut new_dir) = (NO_DIR, NO_DIR);
        let mut path = Vec::new();
        for row in &table.rows[start..end] {
            if row.dir != old_dir {
                old_dir = row.dir;
                new_dir = if row.dir == NO_DIR {
                    NO_DIR
                } else {
                    table.dirs.write(row.dir as usize, &mut path);
                    self.dirs.intern(&path)
                };
            }
            self.rows.push(RawRow {
                name_offset: (i64::from(row.name_offset) + shift) as u32,
                dir: new_dir,
                ..*row
            });
        }
    }
    /// Copies row `i` of an existing table.
    pub fn push_from(&mut self, table: &Table, i: usize) {
        let row = table.rows[i];
        let dir = match table.dir_path(i) {
            Some(dir) => self.dirs.intern(&dir),
            None => NO_DIR,
        };
        let name_offset = self.names.len() as u32;
        self.names.extend_from_slice(table.name(i));
        self.rows.push(RawRow {
            name_offset,
            dir,
            ..row
        });
    }
    pub fn finish(mut self) -> Table {
        self.names.shrink_to_fit();
        self.rows.shrink_to_fit();
        self.dirs.dirs.shrink_to_fit();
        let mut table = Table::from_parts(
            self.names.into(),
            self.dirs.dirs,
            self.rows.into(),
            Column::default(),
            Column::default(),
        );
        table.sum_folder_sizes();
        table
    }
}

impl Table {
    /// Sets every folder row's size to the total size of the files inside
    /// it, and its item count to the number of entries inside it. One pass
    /// in path order with a stack of open folders; a folder's totals are
    /// passed up to its parent when the walk leaves it. Rows with the same
    /// parent are siblings, so the ancestry check runs once per run of
    /// siblings, not once per row.
    pub(crate) fn sum_folder_sizes(&mut self) {
        struct Open {
            row: usize,
            path: Vec<u8>,
            size: u64,
            items: u64,
        }
        let mut open: Vec<Open> = Vec::new();
        let mut current_dir = u32::MAX - 1;
        let mut cursor = DirCursor::default();
        // (row, size, items) of each folder, in the order they were closed.
        let mut closed: Vec<(u32, u64, u32)> = Vec::new();
        let close = |open: &mut Vec<Open>, closed: &mut Vec<(u32, u64, u32)>| {
            if let Some(done) = open.pop() {
                let items = done.items.min(u64::from(u32::MAX)) as u32;
                closed.push((done.row as u32, done.size, items));
                if let Some(parent) = open.last_mut() {
                    parent.size += done.size;
                    parent.items += done.items;
                }
            }
        };
        for i in 0..self.rows.len() {
            let row = self.rows[i];
            if row.dir != current_dir {
                current_dir = row.dir;
                let dir_path = self.dir_path_with(&mut cursor, i);
                while open
                    .last()
                    .is_some_and(|o| dir_path.is_none_or(|dir_path| !within(dir_path, &o.path)))
                {
                    close(&mut open, &mut closed);
                }
            }
            if let Some(parent) = open.last_mut() {
                parent.items += 1;
            }
            match row.kind() {
                Kind::Folder => {
                    let mut path = Vec::new();
                    self.write_path_with(&mut cursor, i, &mut path);
                    open.push(Open {
                        row: i,
                        path,
                        size: 0,
                        items: 0,
                    });
                    // The next row is either this folder's first child or a
                    // later sibling: check again even if its parent id is the same.
                    current_dir = u32::MAX - 1;
                }
                Kind::File => {
                    if let Some(parent) = open.last_mut() {
                        parent.size += row.size();
                    }
                }
                _ => {}
            }
        }
        while !open.is_empty() {
            close(&mut open, &mut closed);
        }
        // Folders are closed innermost first; the table wants row order.
        closed.sort_unstable_by_key(|c| c.0);
        self.rows.edit(|rows| {
            for &(row, size, _) in &closed {
                rows[row as usize].set_size(size);
            }
        });
        let (rows, items): (Vec<u32>, Vec<u32>) = closed
            .into_iter()
            .filter(|c| c.2 > 0)
            .map(|c| (c.0, c.2))
            .unzip();
        (self.folder_rows, self.folder_items) = (rows.into(), items.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn table(paths: &[&str]) -> Table {
        Table::from_entries(
            paths
                .iter()
                .map(|p| Entry::new(p.as_bytes().to_vec(), Kind::File, 1, 2))
                .collect(),
        )
    }
    #[test]
    fn folder_sizes_empty_folders_and_dir_rows() {
        let entry = |path: &str, kind, size| Entry::new(path.as_bytes().to_vec(), kind, size, 0);
        let t = Table::from_entries(vec![
            entry("/d", Kind::Folder, 4096),
            entry("/d/a.txt", Kind::File, 10),
            entry("/d/sub", Kind::Folder, 4096),
            entry("/d/sub/b.txt", Kind::File, 100),
            entry("/d/sub/deep", Kind::Folder, 4096),
            entry("/d/sub/deep/c.txt", Kind::File, 1000),
            entry("/d/sub/link", Kind::Link, 5),
            entry("/d/zed", Kind::Folder, 4096),
            entry("/d/zz.txt", Kind::File, 20),
            entry("/e", Kind::Folder, 4096),
            entry("/e/x.txt", Kind::File, 7),
        ]);
        let size_of = |path: &[u8]| t.row(t.lower_bound(path)).size;
        assert_eq!(size_of(b"/d"), 1130);
        assert_eq!(size_of(b"/d/sub"), 1100);
        assert_eq!(size_of(b"/d/sub/deep"), 1000);
        assert_eq!(size_of(b"/d/zed"), 0);
        assert_eq!(size_of(b"/e"), 7);
        let items_of = |path: &[u8]| t.items(t.lower_bound(path));
        assert_eq!(items_of(b"/d"), 8);
        assert_eq!(items_of(b"/d/sub"), 4);
        assert_eq!(items_of(b"/d/zed"), 0);
        assert_eq!(items_of(b"/d/a.txt"), 0);
        assert_eq!(t.entry(t.lower_bound(b"/d/sub")).items, 4);
        assert!(t.is_empty_folder(t.lower_bound(b"/d/zed")));
        assert!(!t.is_empty_folder(t.lower_bound(b"/d/sub")));
        assert!(!t.is_empty_folder(t.lower_bound(b"/d/a.txt")));
        let dir_rows = t.dir_rows();
        let dir_of = |path: &[u8]| t.row(t.lower_bound(path)).dir as usize;
        assert_eq!(
            dir_rows[dir_of(b"/d/sub/b.txt")] as usize,
            t.lower_bound(b"/d/sub")
        );
        assert_eq!(dir_rows[dir_of(b"/e/x.txt")] as usize, t.lower_bound(b"/e"));
        assert_eq!(dir_rows[dir_of(b"/d")], u32::MAX, "/ is not indexed");
        assert_eq!(t.entry(1).created, NO_DATE);
    }
    #[test]
    fn folder_tree_rebuilds_every_path() {
        // Roots with several components, a root "/", an unrelated relative
        // folder and a trailing slash all round-trip through the tree.
        let dirs = [
            "/",
            "/a",
            "/a/b",
            "/a/b/c",
            "/a/bb",
            "/home/user",
            "/home/user/x",
            "/z/",
            "/z/q",
            "rel",
            "rel/y",
        ];
        let mut interner = DirInterner::default();
        for dir in dirs {
            interner.add(dir.as_bytes());
        }
        let tree = interner.dirs;
        let mut path = Vec::new();
        let mut seen = Vec::new();
        tree.for_each_path(|i, p| seen.push((i, p.to_vec())));
        for (i, dir) in dirs.iter().enumerate() {
            tree.write(i, &mut path);
            assert_eq!(path, dir.as_bytes());
            assert_eq!(seen[i], (i, dir.as_bytes().to_vec()));
        }
        // "/a/b" hangs below "/a"; "/home/user" skips the absent "/home";
        // a folder with no open ancestor stores its whole path.
        assert_eq!((tree.parent(2), tree.name(2)), (1, &b"b"[..]));
        assert_eq!((tree.parent(5), tree.name(5)), (0, &b"home/user"[..]));
        assert_eq!((tree.parent(1), tree.name(1)), (0, &b"a"[..]));
        assert_eq!((tree.parent(9), tree.name(9)), (NO_DIR, &b"rel"[..]));
        assert_eq!((tree.parent(0), tree.name(0)), (NO_DIR, &b"/"[..]));
        let mut found = Vec::new();
        tree.find(b"/a/b", |i| found.push(i));
        tree.find(b"/", |i| found.push(i));
        tree.find(b"rel/y", |i| found.push(i));
        assert_eq!(found, [2, 0, 10]);
        let rebuilt =
            Dirs::from_columns(tree.parents.clone(), tree.ends.clone(), tree.bytes.clone());
        assert_eq!(rebuilt.map(|d| d.len()), Some(dirs.len()));
        assert!(
            Dirs::from_columns(
                vec![1, NO_DIR].into(),
                vec![1, 2].into(),
                b"ab".to_vec().into()
            )
            .is_none()
        );
    }
    #[test]
    fn cursor_paths_match_direct_paths_in_any_order() {
        let t = table(&[
            "/",
            "/x",
            "/x/one",
            "/x/two",
            "/x/s/deep/f",
            "/x/s/g",
            "/y/three",
            "/y/z/q",
            "relative",
        ]);
        let mut cursor = DirCursor::default();
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let order: Vec<usize> = (0..t.len()).chain((0..t.len()).rev()).collect();
        for i in order {
            t.write_path(i, &mut a);
            t.write_path_with(&mut cursor, i, &mut b);
            assert_eq!(a, b);
            assert_eq!(t.dir_path(i).as_deref(), t.dir_path_with(&mut cursor, i));
        }
    }
    #[test]
    fn dates_are_clamped_to_32_bits() {
        let entry = |path: &str, modified, created| {
            Entry::new(
                path.as_bytes().to_vec(),
                Kind::File,
                5_000_000_000,
                modified,
            )
            .created(created)
        };
        let t = Table::from_entries(vec![
            entry("/a", -5, NO_DATE),
            entry("/b", 4_294_967_294, 0),
            entry("/c", 5_000_000_000, 4_294_967_295),
        ]);
        assert_eq!((t.row(0).modified, t.row(0).created), (0, NO_DATE));
        assert_eq!((t.row(1).modified, t.row(1).created), (4_294_967_294, 0));
        assert_eq!(
            (t.row(2).modified, t.row(2).created),
            (4_294_967_294, 4_294_967_294)
        );
        assert_eq!(t.row(0).size, 5_000_000_000, "sizes keep 64 bits");
    }
    #[test]
    fn component_order_keeps_subtrees_contiguous() {
        let t = table(&["/a-c", "/a/b", "/a", "/a/b/c", "/a b", "/b"]);
        let paths: Vec<_> = (0..t.len())
            .map(|i| String::from_utf8(t.path(i)).unwrap())
            .collect();
        assert_eq!(paths, ["/a", "/a/b", "/a/b/c", "/a b", "/a-c", "/b"]);
        let start = t.lower_bound(b"/a");
        assert_eq!((start, t.subtree_end(start, b"/a")), (0, 3));
        assert_eq!(t.lower_bound(b"/a0"), 5);
    }
    #[test]
    fn parents_are_stored_once_and_paths_round_trip() {
        let t = table(&["/", "/x", "/x/one", "/x/two", "/y/three", "relative"]);
        assert_eq!(t.dirs().len(), 3, "/, /x and /y");
        for (i, expected) in ["/", "/x", "/x/one", "/x/two", "/y/three", "relative"]
            .iter()
            .enumerate()
        {
            assert_eq!(t.path(i), expected.as_bytes());
        }
        assert_eq!(t.dir_path(0), None);
        assert_eq!(t.name(2), b"one");
    }
    #[test]
    fn spliced_name_order_equals_a_full_sort() {
        let old = table(&[
            "/a/zeta",
            "/a/beta",
            "/b/alpha",
            "/b/beta",
            "/c/delta",
            "/c/x/beta",
        ]);
        let _ = old.name_order();
        // Replace /b's subtree with different rows, keeping /a and /c.
        let mut builder = Builder::default();
        let b_start = old.lower_bound(b"/b");
        let b_end = old.subtree_end(b_start, b"/b");
        builder.copy_range(&old, 0, b_start);
        for path in ["/b/aardvark", "/b/beta", "/b/gamma"] {
            builder.push(path.as_bytes(), Kind::File, 1, 2);
        }
        let new_start = builder.len();
        builder.copy_range(&old, b_end, old.len());
        let spliced = builder.finish();
        spliced.splice_name_order(&old, &[(0, b_start, 0), (b_end, old.len(), new_start)]);
        let expected = Table::from_entries(spliced.entries());
        let names = |t: &Table, order: &[u32]| -> Vec<Vec<u8>> {
            order.iter().map(|i| t.path(*i as usize)).collect()
        };
        assert!(spliced.name_order_if_built().is_some());
        assert_eq!(
            names(&spliced, spliced.name_order()),
            names(&expected, expected.name_order())
        );
        assert_eq!(spliced.entries(), expected.entries());
    }
    #[test]
    fn natural_name_order() {
        let names = [
            "IMG_10.jpg",
            "img_2.jpg",
            "IMG_1.jpg",
            "Zebra",
            "apple",
            "École",
            "eclair",
            "file02",
            "file2",
            "file1a",
            "file 9",
            "v1.10",
            "v1.9",
            "007",
            "7",
            "a",
            "A",
            "notes-2026-01-15.txt",
            "notes-2026-1-2.txt",
        ];
        let t = table(
            &names
                .map(|n| format!("/d/{n}"))
                .each_ref()
                .map(String::as_str),
        );
        let sorted: Vec<_> = t
            .name_order()
            .iter()
            .map(|i| String::from_utf8(t.name(*i as usize).to_vec()).unwrap())
            .collect();
        assert_eq!(
            sorted,
            [
                "007",
                "7",
                "A",
                "a",
                "apple",
                "eclair",
                "École",
                "file 9",
                "file1a",
                "file02",
                "file2",
                "IMG_1.jpg",
                "img_2.jpg",
                "IMG_10.jpg",
                "notes-2026-1-2.txt",
                "notes-2026-01-15.txt",
                "v1.9",
                "v1.10",
                "Zebra"
            ]
        );
        // The direct comparison agrees with the key, and prefix keys agree
        // with the full comparison.
        let long = "x".to_owned() + &"1".repeat(300);
        let longer = "x".to_owned() + &"1".repeat(301);
        let mut names = names.to_vec();
        names.extend([
            "x123456789",
            "x99999999",
            "x0000000000123",
            long.as_str(),
            longer.as_str(),
            "x1y",
            "x1Y2",
            "Ärger 10",
            "arger 9",
            "a.b",
            "a1",
            "a_1",
        ]);
        for a in &names {
            for b in &names {
                let (ka, kb) = (natural_key(a.as_bytes()), natural_key(b.as_bytes()));
                assert_eq!(
                    natural_key_cmp(a.as_bytes(), b.as_bytes()),
                    ka.cmp(&kb),
                    "{a} {b}"
                );
                assert_eq!(
                    name_cmp(a.as_bytes(), b.as_bytes()),
                    ka.cmp(&kb).then_with(|| a.cmp(b)),
                    "{a} {b}"
                );
                let (pa, pb) = (key_prefix(&ka), key_prefix(&kb));
                if pa != pb {
                    assert_eq!(pa.cmp(&pb), name_cmp(a.as_bytes(), b.as_bytes()), "{a} {b}");
                }
            }
        }
    }
    #[test]
    fn name_order_breaks_ties_by_path() {
        let t = table(&[
            "/b/same-long-name",
            "/a/same-long-name",
            "/c/x",
            "/c/aaaaaaaaaab",
            "/c/aaaaaaaaaaa",
        ]);
        let names: Vec<_> = t.name_order().iter().map(|i| t.path(*i as usize)).collect();
        assert_eq!(
            names,
            [
                &b"/c/aaaaaaaaaaa"[..],
                b"/c/aaaaaaaaaab",
                b"/a/same-long-name",
                b"/b/same-long-name",
                b"/c/x"
            ]
        );
    }
}
