//! `index.map`: the table's arrays, uncompressed and aligned, written next to
//! `index.bin` on every save and mapped on load so the table uses the file's
//! pages directly (no copy, no heap, shared through the page cache).
//!
//! The file is always written to a temporary name and renamed over the old
//! one, never modified in place, so a mapping keeps seeing the file it was
//! made from. It only holds what `index.bin` holds: its header records which
//! `index.bin` it was made from, and a cache that does not match is ignored
//! and rewritten.
use super::{Stamp, sections::*};
use crate::table::{Column, Dirs, RAW_ROW_BYTES, RawRow, Sections, StoredParts, Table};
use anyhow::Result;
use memmap2::Mmap;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
};

pub(super) const MAP: &str = "index.map";
const MAGIC: &[u8; 8] = b"AMSMAP01";
/// Written as a `u32`: a file made on a machine with another byte order
/// reads back as something else.
const BYTE_ORDER: u32 = 0x0102_0304;
/// Magic, byte order and row size, the stamp, then six counts.
const HEADER_BYTES: usize = 8 + 8 + 3 * 8 + 6 * 8;
const _: () = assert!(HEADER_BYTES.is_multiple_of(8));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts {
    names: u64,
    dirs: u64,
    dir_bytes: u64,
    rows: u64,
    folders: u64,
    order: u64,
}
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
    fn list(&self) -> [u64; 6] {
        [
            self.names,
            self.dirs,
            self.dir_bytes,
            self.rows,
            self.folders,
            self.order,
        ]
    }
    /// Byte offset and element count of each section, in file order, and the
    /// file length. Every section starts on an 8-byte boundary. None on overflow.
    fn layout(&self) -> Option<([(usize, usize); 8], usize)> {
        let sizes = [
            (self.names, 1),
            (self.dirs, 4),
            (self.dirs, 4),
            (self.dir_bytes, 1),
            (self.rows, RAW_ROW_BYTES as u64),
            (self.folders, 4),
            (self.folders, 4),
            (self.order, 4),
        ];
        let mut at = HEADER_BYTES;
        let mut out = [(0, 0); 8];
        for (slot, (count, size)) in out.iter_mut().zip(sizes) {
            let count = usize::try_from(count).ok()?;
            *slot = (at, count);
            at = at.checked_add(count.checked_mul(size as usize)?)?;
            at = at.checked_next_multiple_of(8)?;
        }
        Some((out, at))
    }
}

/// Writes the cache for the `index.bin` described by `stamp`.
pub(super) fn write(dir: &Path, sections: &Sections, stamp: &Stamp) -> Result<()> {
    let target = dir.join(MAP);
    let temp = dir.join(format!("{MAP}.tmp-{}", std::process::id()));
    let result = (|| -> Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        let counts = Counts::of(sections);
        out.write_all(MAGIC)?;
        out.write_all(&BYTE_ORDER.to_le_bytes())?;
        out.write_all(&(RAW_ROW_BYTES as u32).to_le_bytes())?;
        for value in [stamp.generation, stamp.checksum, stamp.bin_len] {
            out.write_all(&value.to_le_bytes())?;
        }
        for value in counts.list() {
            out.write_all(&value.to_le_bytes())?;
        }
        let mut pos = HEADER_BYTES;
        let mut pad = |out: &mut BufWriter<File>, len: usize| -> Result<()> {
            pos += len;
            out.write_all(&[0; 8][..pos.next_multiple_of(8) - pos])?;
            pos = pos.next_multiple_of(8);
            Ok(())
        };
        let (parents, ends, bytes) = sections.dirs.sections();
        out.write_all(sections.names)?;
        pad(&mut out, sections.names.len())?;
        put_u32s(&mut out, parents)?;
        pad(&mut out, parents.len() * 4)?;
        put_u32s(&mut out, ends)?;
        pad(&mut out, ends.len() * 4)?;
        out.write_all(bytes)?;
        pad(&mut out, bytes.len())?;
        put_rows(&mut out, sections.rows)?;
        pad(&mut out, sections.rows.len() * RAW_ROW_BYTES)?;
        put_u32s(&mut out, sections.folder_rows)?;
        pad(&mut out, sections.folder_rows.len() * 4)?;
        put_u32s(&mut out, sections.folder_items)?;
        pad(&mut out, sections.folder_items.len() * 4)?;
        put_u32s(&mut out, sections.order)?;
        pad(&mut out, sections.order.len() * 4)?;
        let file = out.into_inner().map_err(|e| e.into_error())?;
        // A cache that survives a crash half written would be mapped as is.
        file.sync_all()?;
        fs::rename(&temp, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Maps the cache if it was made from the `index.bin` described by `stamp`
/// and is well formed; None otherwise (the caller reads `index.bin`).
pub(super) fn open(dir: &Path, stamp: &Stamp) -> Option<Table> {
    // The sections are little-endian and read in place.
    if cfg!(target_endian = "big") || !cfg!(target_pointer_width = "64") {
        return None;
    }
    let file = File::open(dir.join(MAP)).ok()?;
    // SAFETY: the mapping is read-only and private. The file is replaced by
    // renaming a new one over it, never written in place, so its bytes do not
    // change while mapped. If another process truncated this very file the
    // kernel would deliver SIGBUS on access, which no code here can prevent;
    // the cache directory is private to the user (mode 0700).
    let map = Arc::new(unsafe { Mmap::map(&file) }.ok()?);
    let bytes = |at: usize, len: usize| map.get(at..at.checked_add(len)?);
    let word = |at: usize| Some(u64::from_le_bytes(bytes(at, 8)?.try_into().ok()?));
    let half = |at: usize| Some(u32::from_le_bytes(bytes(at, 4)?.try_into().ok()?));
    if bytes(0, 8)? != MAGIC
        || half(8)? != BYTE_ORDER
        || half(12)? != RAW_ROW_BYTES as u32
        || [word(16)?, word(24)?, word(32)?] != [stamp.generation, stamp.checksum, stamp.bin_len]
    {
        return None;
    }
    let count = |i: usize| word(40 + 8 * i);
    let counts = Counts {
        names: count(0)?,
        dirs: count(1)?,
        dir_bytes: count(2)?,
        rows: count(3)?,
        folders: count(4)?,
        order: count(5)?,
    };
    let (at, length) = counts.layout()?;
    if length != map.len() {
        return None;
    }
    let dirs = Dirs::from_columns(
        Column::mapped(&map, at[1].0, at[1].1)?,
        Column::mapped(&map, at[2].0, at[2].1)?,
        Column::mapped(&map, at[3].0, at[3].1)?,
    )?;
    Table::from_sections(StoredParts {
        names: Column::mapped(&map, at[0].0, at[0].1)?,
        dirs,
        rows: Column::<RawRow>::mapped(&map, at[4].0, at[4].1)?,
        folder_rows: Column::mapped(&map, at[5].0, at[5].1)?,
        folder_items: Column::mapped(&map, at[6].0, at[6].1)?,
        order: Some(Column::mapped(&map, at[7].0, at[7].1)?),
    })
}
