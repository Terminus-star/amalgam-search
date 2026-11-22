//! `delta.log`: the changes since the saved index, as an append-only list of
//! updates (see `crate::delta`). Each update appends the folders it read
//! again and their rows now; loading replays them onto the saved table.
//! Saving a new index removes the log.
//!
//! Layout (little-endian): a header of `MAGIC`, then the saved index's
//! `saved_at` and row count, which say which saved table the log belongs to
//! (a log for another one is ignored, and replaced by the next append).
//! Then one record per update: `u64 length` of the rest of the record, then
//! `u64 generation` (the index's generation after the update), `u32 folders`
//! and per folder `u32 path length, path, u32 rows`, and per row
//! `u8 kind, u64 size, i64 modified, i64 created, u32 path length, path`.
//!
//! A record cut short (a crash while appending) ends the replay there, and
//! the next append cuts it off first, so later records are not hidden behind
//! it. The changes it held are found again by the next check of the folders.
//! There is no checksum: the length catches a cut record, which is what a
//! crash leaves; other damage is the filesystem's to detect.
use crate::{
    delta::Delta,
    index::Kind,
    table::{Builder, Table},
};
use anyhow::Result;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(super) const LOG: &str = "delta.log";
const MAGIC: &[u8; 8] = b"AMSDLT01";
const HEADER: u64 = 24;
/// No record is larger than this; a larger length is a damaged log.
const MAX_RECORD: u64 = 1 << 32;

fn kind_byte(kind: Kind) -> u8 {
    match kind {
        Kind::File => 0,
        Kind::Folder => 1,
        Kind::Link => 2,
        Kind::Other => 3,
    }
}
fn kind_of(byte: u8) -> Option<Kind> {
    Some(match byte {
        0 => Kind::File,
        1 => Kind::Folder,
        2 => Kind::Link,
        3 => Kind::Other,
        _ => return None,
    })
}

fn header(saved_at: u64, rows: usize) -> [u8; 24] {
    let mut header = [0_u8; 24];
    header[..8].copy_from_slice(MAGIC);
    header[8..16].copy_from_slice(&saved_at.to_le_bytes());
    header[16..].copy_from_slice(&(rows as u64).to_le_bytes());
    header
}

/// Appends one update (the folders read again, and the index's generation
/// after it) to the log of the saved table identified by (`saved_at`,
/// `rows`). Starts a new log if there is none for that table.
pub fn append(
    dir: &Path,
    saved_at: u64,
    rows: usize,
    generation: u64,
    replaced: &[(Vec<u8>, Table)],
) -> Result<()> {
    let path = dir.join(LOG);
    let header = header(saved_at, rows);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let mut found = [0_u8; 24];
    let end = if file.read_exact(&mut found).is_ok() && found == header {
        complete_end(&mut file)?
    } else {
        0
    };
    // Drop a log for another table, or a record cut short.
    file.set_len(end)?;
    file.seek(SeekFrom::Start(end))?;
    let mut payload = Vec::new();
    payload.extend_from_slice(&generation.to_le_bytes());
    payload.extend_from_slice(&(replaced.len() as u32).to_le_bytes());
    let mut row_path = Vec::new();
    for (subtree, table) in replaced {
        payload.extend_from_slice(&(subtree.len() as u32).to_le_bytes());
        payload.extend_from_slice(subtree);
        payload.extend_from_slice(&(table.len() as u32).to_le_bytes());
        for i in 0..table.len() {
            let row = table.row(i);
            table.write_path(i, &mut row_path);
            payload.push(kind_byte(row.kind));
            payload.extend_from_slice(&row.size.to_le_bytes());
            payload.extend_from_slice(&row.modified.to_le_bytes());
            payload.extend_from_slice(&row.created.to_le_bytes());
            payload.extend_from_slice(&(row_path.len() as u32).to_le_bytes());
            payload.extend_from_slice(&row_path);
        }
    }
    let mut out = BufWriter::new(file);
    if end == 0 {
        out.write_all(&header)?;
    }
    out.write_all(&(payload.len() as u64).to_le_bytes())?;
    out.write_all(&payload)?;
    out.flush()?;
    Ok(())
}

/// Where the last complete record ends, reading only the record lengths.
fn complete_end(file: &mut File) -> Result<u64> {
    let len = file.metadata()?.len();
    let mut at = HEADER;
    loop {
        file.seek(SeekFrom::Start(at))?;
        let mut size = [0_u8; 8];
        if file.read_exact(&mut size).is_err() {
            return Ok(at);
        }
        let size = u64::from_le_bytes(size);
        let next = at + 8 + size;
        if size > MAX_RECORD || next > len {
            return Ok(at);
        }
        at = next;
    }
}

/// The size of the log in bytes (0 without one), for `compaction_due`.
pub fn size(dir: &Path) -> u64 {
    fs::metadata(dir.join(LOG)).map(|m| m.len()).unwrap_or(0)
}

/// The log's changes on top of `base` (saved at `saved_at`), and the
/// generation after the last of them; None when there is no log for it.
pub fn read(dir: &Path, base: &Table, saved_at: u64) -> Option<(Delta, u64)> {
    let file = File::open(dir.join(LOG)).ok()?;
    let mut input = BufReader::with_capacity(1 << 20, file);
    let mut found = [0_u8; 24];
    input.read_exact(&mut found).ok()?;
    if found != header(saved_at, base.len()) {
        return None;
    }
    let mut delta = Delta::new(base.len());
    let mut generation = None;
    let mut payload = Vec::new();
    while let Some((at, folders)) = record(&mut input, &mut payload) {
        for (subtree, fresh) in folders {
            delta = delta.replace(base, &subtree, &fresh);
        }
        generation = Some(at);
    }
    Some((delta, generation?))
}

/// One update, or None at the end of the log or at a record cut short.
/// One folder read again: its path and its rows now.
type Folder = (Vec<u8>, Table);

fn record(input: &mut impl Read, payload: &mut Vec<u8>) -> Option<(u64, Vec<Folder>)> {
    let mut size = [0_u8; 8];
    input.read_exact(&mut size).ok()?;
    let size = u64::from_le_bytes(size);
    if size > MAX_RECORD {
        return None;
    }
    payload.clear();
    payload.resize(size as usize, 0);
    input.read_exact(payload).ok()?;
    let mut input: &[u8] = payload;
    fn bytes<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
        let (head, rest) = input.split_first_chunk::<N>()?;
        *input = rest;
        Some(*head)
    }
    fn path(input: &mut &[u8]) -> Option<Vec<u8>> {
        let len = u32::from_le_bytes(bytes(input)?) as usize;
        let (path, rest) = input.split_at_checked(len)?;
        *input = rest;
        Some(path.to_vec())
    }
    let generation = u64::from_le_bytes(bytes(&mut input)?);
    let count = u32::from_le_bytes(bytes(&mut input)?);
    let mut folders = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let subtree = path(&mut input)?;
        let rows = u32::from_le_bytes(bytes(&mut input)?);
        let mut builder = Builder::default();
        for _ in 0..rows {
            let kind = kind_of(bytes::<1>(&mut input)?[0])?;
            let size = u64::from_le_bytes(bytes(&mut input)?);
            let modified = i64::from_le_bytes(bytes(&mut input)?);
            let created = i64::from_le_bytes(bytes(&mut input)?);
            let path = path(&mut input)?;
            builder.push_with(&path, kind, size, modified, created);
        }
        folders.push((subtree, builder.finish()));
    }
    Some((generation, folders))
}

/// Removes the log (after saving a new index, which includes it).
pub fn remove(dir: &Path) {
    let _ = fs::remove_file(dir.join(LOG));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;

    fn table(paths: &[&str]) -> Table {
        Table::from_entries(
            paths
                .iter()
                .map(|p| Entry::new(p.as_bytes().to_vec(), Kind::File, 7, 9))
                .collect(),
        )
    }
    fn paths(table: &Table) -> Vec<Vec<u8>> {
        (0..table.len()).map(|i| table.path(i)).collect()
    }

    #[test]
    fn the_log_replays_onto_its_own_saved_table_only() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let base = table(&["/r/a", "/r/b", "/r/c"]);
        let rows = base.len();
        append(dir, 42, rows, 5, &[(b"/r/b".to_vec(), table(&[]))]).unwrap();
        append(dir, 42, rows, 6, &[(b"/r/d".to_vec(), table(&["/r/d"]))]).unwrap();
        let (delta, generation) = read(dir, &base, 42).unwrap();
        assert_eq!(generation, 6);
        let merged = delta.merge(&base);
        assert_eq!(
            paths(&merged),
            [b"/r/a".to_vec(), b"/r/c".to_vec(), b"/r/d".to_vec()]
        );
        assert_eq!(merged.row(2).size, 7);
        // Another saved table (saved at another time): ignored, then replaced.
        assert!(read(dir, &base, 43).is_none());
        append(dir, 43, rows, 9, &[(b"/r/a".to_vec(), table(&[]))]).unwrap();
        assert_eq!(read(dir, &base, 43).unwrap().0.len(&base), 2);
    }

    #[test]
    fn a_record_cut_short_is_dropped_and_later_ones_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let base = table(&["/r/a", "/r/b", "/r/c"]);
        let rows = base.len();
        append(dir, 1, rows, 2, &[(b"/r/a".to_vec(), table(&[]))]).unwrap();
        append(dir, 1, rows, 3, &[(b"/r/b".to_vec(), table(&[]))]).unwrap();
        // A crash in the middle of the second record.
        let log = dir.join(LOG);
        let mut cut = fs::read(&log).unwrap();
        cut.truncate(cut.len() - 3);
        fs::write(&log, &cut).unwrap();
        let (delta, generation) = read(dir, &base, 1).unwrap();
        assert_eq!((paths(&delta.merge(&base)).len(), generation), (2, 2));
        // The next update cuts the torn record off and is read after the first.
        append(dir, 1, rows, 4, &[(b"/r/c".to_vec(), table(&[]))]).unwrap();
        let (delta, generation) = read(dir, &base, 1).unwrap();
        assert_eq!(paths(&delta.merge(&base)), [b"/r/b".to_vec()]);
        assert_eq!(generation, 4);
    }
}
