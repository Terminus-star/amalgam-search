//! Reading and writing the arrays a table is made of, little-endian, as raw
//! sections. `index.bin` stores them back to back inside a compressed body and
//! `index.map` stores them aligned so they can be mapped as they are.
use crate::table::{RAW_ROW_BYTES, RawRow};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};

const CHUNK: usize = 1 << 16;

pub(super) fn put_u32s(out: &mut impl Write, values: &[u32]) -> Result<()> {
    let mut buffer = Vec::with_capacity(CHUNK);
    for chunk in values.chunks(CHUNK / 4) {
        buffer.clear();
        buffer.extend(chunk.iter().flat_map(|v| v.to_le_bytes()));
        out.write_all(&buffer)?;
    }
    Ok(())
}

pub(super) fn put_rows(out: &mut impl Write, rows: &[RawRow]) -> Result<()> {
    let mut buffer = Vec::with_capacity(CHUNK + RAW_ROW_BYTES);
    for chunk in rows.chunks(CHUNK / RAW_ROW_BYTES) {
        buffer.clear();
        for row in chunk {
            buffer.extend_from_slice(&row.to_bytes());
        }
        out.write_all(&buffer)?;
    }
    Ok(())
}

/// Reads `count` elements of `size` bytes, handing every chunk of whole
/// elements to `push`.
fn take_chunks<R: Read>(
    input: &mut R,
    count: u64,
    size: usize,
    mut push: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut left = count
        .checked_mul(size as u64)
        .context("Index file is inconsistent")?;
    let mut buffer = vec![0_u8; (CHUNK / size) * size];
    while left > 0 {
        let n = (buffer.len() as u64).min(left) as usize;
        input
            .read_exact(&mut buffer[..n])
            .context("Index file is truncated")?;
        push(&buffer[..n])?;
        left -= n as u64;
    }
    Ok(())
}

/// How many elements of a section to reserve before reading it: at most
/// `reserve`, so a damaged count fails on missing data instead of exhausting
/// memory.
fn reserve_for(count: u64, reserve: usize) -> usize {
    usize::try_from(count).map_or(reserve, |c| c.min(reserve))
}

pub(super) fn take_bytes(input: &mut impl Read, count: u64, reserve: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(reserve_for(count, reserve));
    take_chunks(input, count, 1, |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn take_u32s(input: &mut impl Read, count: u64, reserve: usize) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(reserve_for(count, reserve / 4));
    take_chunks(input, count, 4, |bytes| {
        out.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b)),
        );
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn take_rows(input: &mut impl Read, count: u64, reserve: usize) -> Result<Vec<RawRow>> {
    let mut out = Vec::with_capacity(reserve_for(count, reserve / RAW_ROW_BYTES));
    take_chunks(input, count, RAW_ROW_BYTES, |bytes| {
        for record in bytes.as_chunks::<RAW_ROW_BYTES>().0 {
            let Some(row) = RawRow::from_bytes(record) else {
                bail!("Index file is inconsistent");
            };
            out.push(row);
        }
        Ok(())
    })?;
    Ok(out)
}
