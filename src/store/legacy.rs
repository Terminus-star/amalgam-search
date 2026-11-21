//! Readers for the uncompressed layouts FMNIDX04 and FMNIDX03, so an index
//! saved by an earlier version loads without a rescan. The next save writes
//! the current layout.
use super::{MAGIC_03, MAGIC_04};
use crate::{
    index::Snapshot,
    table::{DirInterner, NO_DIR, RawRow, Table, kind_from_byte},
};
use anyhow::{Context, Result, bail};
use std::io::Read;

/// A fast, order-sensitive checksum over the records as they were written;
/// it detects truncation and corruption, not deliberate tampering.
pub(super) struct Checksum(pub u64);
impl Checksum {
    pub(super) fn update(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            let word = u64::from_le_bytes(*word);
            self.0 = (self.0 ^ word)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(27);
        }
        for &byte in rest {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
        self.0 ^= bytes.len() as u64;
    }
}

struct Reader<R: Read> {
    input: R,
    sum: Checksum,
    remaining: u64,
}
impl<R: Read> Reader<R> {
    fn bytes(&mut self, len: u64) -> Result<Vec<u8>> {
        if len > self.remaining {
            bail!("Index file is truncated");
        }
        let mut buffer = vec![0; len as usize];
        self.input.read_exact(&mut buffer)?;
        self.remaining -= len;
        self.sum.update(&buffer);
        Ok(buffer)
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn block(&mut self) -> Result<Vec<u8>> {
        let len = self.u64()?;
        self.bytes(len)
    }
}

pub(super) const ROW_BYTES_04: usize = 39;
pub(super) const ROW_BYTES_03: usize = 35;

/// Loads the rest of a FMNIDX04 or FMNIDX03 file whose magic was just read
/// from `input`; `size` is the file's length.
pub(super) fn load(input: impl Read, magic: [u8; 8], size: u64) -> Result<Snapshot> {
    debug_assert!(&magic == MAGIC_04 || &magic == MAGIC_03);
    let row_bytes = if &magic == MAGIC_04 {
        ROW_BYTES_04
    } else {
        ROW_BYTES_03
    };
    let mut r = Reader {
        input,
        sum: Checksum(0),
        remaining: size.saturating_sub(16),
    };
    let mut snapshot: Snapshot = serde_json::from_slice(&r.block()?)?;
    let dir_count = r.u64()?;
    if dir_count.saturating_mul(8) > r.remaining || dir_count >= u64::from(NO_DIR) {
        bail!("Index file is inconsistent");
    }
    // These files store every folder's whole path; keep them as a tree.
    let mut tree = DirInterner::default();
    for _ in 0..dir_count {
        tree.add(&r.block()?);
    }
    let dirs = tree.dirs;
    if dirs.len() as u64 != dir_count {
        bail!("Index file is inconsistent");
    }
    let names = r.block()?;
    let row_count = r.u64()?;
    if row_count.saturating_mul(row_bytes as u64) != r.remaining {
        bail!("Index file is inconsistent");
    }
    let mut rows = Vec::with_capacity(row_count as usize);
    let (mut folder_rows, mut folder_items) = (Vec::new(), Vec::new());
    let mut next_name = 0_u32;
    // Read rows in large blocks; the checksum still covers each record.
    let mut block = vec![0_u8; row_bytes * 65_536];
    let mut left = row_count as usize;
    while left > 0 {
        let count = left.min(65_536);
        let block = &mut block[..count * row_bytes];
        r.input
            .read_exact(block)
            .context("Index file is truncated")?;
        r.remaining -= block.len() as u64;
        left -= count;
        for record in block.chunks_exact(row_bytes) {
            r.sum.update(record);
            let field = |range: std::ops::Range<usize>| &record[range];
            let size = u64::from_le_bytes(field(0..8).try_into().unwrap());
            let modified = i64::from_le_bytes(field(8..16).try_into().unwrap());
            let offset = u32::from_le_bytes(field(16..20).try_into().unwrap());
            let dir = u32::from_le_bytes(field(20..24).try_into().unwrap());
            let len = u16::from_le_bytes(field(24..26).try_into().unwrap());
            let created = i64::from_le_bytes(field(27..35).try_into().unwrap());
            let items = if row_bytes == ROW_BYTES_04 {
                u32::from_le_bytes(field(35..39).try_into().unwrap())
            } else {
                0
            };
            let Some(kind) = kind_from_byte(record[26]) else {
                bail!("Index file is inconsistent");
            };
            // Names are stored back to back in row order; searches rely on it.
            if offset != next_name
                || offset as usize + len as usize > names.len()
                || (dir != NO_DIR && dir as usize >= dirs.len())
            {
                bail!("Index file is inconsistent");
            }
            next_name = offset + u32::from(len);
            if items > 0 {
                folder_rows.push(rows.len() as u32);
                folder_items.push(items);
            }
            rows.push(RawRow::new(size, modified, created, offset, dir, len, kind));
        }
    }
    if next_name as usize != names.len() {
        bail!("Index file is inconsistent");
    }
    let expected = r.sum.0;
    let mut stored = [0_u8; 8];
    r.input
        .read_exact(&mut stored)
        .context("Index file is truncated")?;
    if u64::from_le_bytes(stored) != expected {
        bail!("Index checksum mismatch; it will be rebuilt");
    }
    let mut table = Table::from_parts(
        names.into(),
        dirs,
        rows.into(),
        folder_rows.into(),
        folder_items.into(),
    );
    if row_bytes == ROW_BYTES_03 {
        table.sum_folder_sizes();
    }
    snapshot.entries = table.into();
    Ok(snapshot)
}

/// Writers for the old layouts, to test that they still load.
#[cfg(test)]
pub(super) mod write {
    use super::*;
    use crate::table::kind_byte;
    use std::{io::Write, path::Path};

    /// Writes `snapshot` as `index.bin` in the layout named by `magic`.
    pub(crate) fn save(dir: &Path, snapshot: &Snapshot, magic: &[u8; 8]) {
        let row_bytes = if magic == MAGIC_04 {
            ROW_BYTES_04
        } else {
            ROW_BYTES_03
        };
        let mut out = Vec::new();
        out.write_all(magic).unwrap();
        let mut sum = Checksum(0);
        let mut put = |out: &mut Vec<u8>, bytes: &[u8]| {
            sum.update(bytes);
            out.extend_from_slice(bytes);
        };
        let table = &snapshot.entries;
        let header = serde_json::to_vec(&snapshot.header()).unwrap();
        put(&mut out, &(header.len() as u64).to_le_bytes());
        put(&mut out, &header);
        let dirs = table.dirs();
        put(&mut out, &(dirs.len() as u64).to_le_bytes());
        dirs.for_each_path(|_, path| {
            put(&mut out, &(path.len() as u64).to_le_bytes());
            put(&mut out, path);
        });
        let (names, _, rows) = table.parts();
        put(&mut out, &(names.len() as u64).to_le_bytes());
        put(&mut out, names);
        put(&mut out, &(rows.len() as u64).to_le_bytes());
        for (i, raw) in rows.iter().enumerate() {
            let (offset, len) = raw.name_range();
            let row = table.row(i);
            let mut record = vec![0_u8; row_bytes];
            record[0..8].copy_from_slice(&row.size.to_le_bytes());
            record[8..16].copy_from_slice(&row.modified.to_le_bytes());
            record[16..20].copy_from_slice(&offset.to_le_bytes());
            record[20..24].copy_from_slice(&row.dir.to_le_bytes());
            record[24..26].copy_from_slice(&len.to_le_bytes());
            record[26] = kind_byte(row.kind);
            record[27..35].copy_from_slice(&row.created.to_le_bytes());
            if row_bytes == ROW_BYTES_04 {
                record[35..39].copy_from_slice(&table.items(i).to_le_bytes());
            }
            put(&mut out, &record);
        }
        out.extend_from_slice(&sum.0.to_le_bytes());
        std::fs::write(dir.join(crate::store::INDEX), out).unwrap();
    }
}
