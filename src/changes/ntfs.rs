//! Every name on an NTFS volume from its master file table (`$MFT`), read in
//! one sequential pass instead of one `stat` per folder, as Everything does on
//! Windows. The MFT is the volume's own record of every file, including what
//! Linux wrote, and its dates cannot be set back by programs.
//!
//! The `ntfs` crate finds where the `$MFT` stream lives on the device; its
//! records are then read in 4 MiB chunks by several threads, each parsing them
//! with a small parser of its own (the `mft` crate, used before, took 2 s of
//! the 4.5 s on 2 million names). The names come out already in path order,
//! built from the parent links, so nobody has to sort millions of paths.
//! Needs read access to the block device, so only the helper reads.
use super::FileRecord;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};

/// The volume's top folder.
const ROOT: u32 = 5;
/// `$Extend`, whose contents (the change journal, quotas, ...) Linux hides.
const EXTEND: u32 = 11;
/// Records 0 to 15 are NTFS's own metafiles (`$MFT`, `$LogFile`, ...).
const LAST_METAFILE: u32 = 15;
/// Records one thread takes at a time.
const CHUNK: usize = 4096;
/// A size that no `$DATA` attribute reported.
const NO_SIZE: u64 = u64::MAX;

fn rd16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// One name of one record (hard links give a record several). The name is
/// `arena[off..off + len]`.
#[derive(Clone, Copy, Debug)]
struct Name {
    record: u32,
    parent: u32,
    /// The sequence number the parent had when the name was made.
    parent_sequence: u16,
    off: u32,
    len: u16,
}

/// What one in-use record said. Extension records say it about their base.
struct Item {
    own: u32,
    base: u32,
    sequence: u16,
    dir: bool,
    size: u64,
    modified: i64,
    created: i64,
    has_dates: bool,
}

/// What one thread found.
#[derive(Default)]
struct Part {
    items: Vec<Item>,
    names: Vec<Name>,
    arena: Vec<u8>,
}

/// Every in-use record of the volume, by record number.
struct Volume {
    sequence: Vec<u16>,
    /// bit 0: the base record is in use, bit 1: it is a folder
    flags: Vec<u8>,
    size: Vec<u64>,
    modified: Vec<i64>,
    created: Vec<i64>,
    names: Vec<Name>,
    arena: Vec<u8>,
}

impl Volume {
    fn name(&self, i: u32) -> &[u8] {
        let n = &self.names[i as usize];
        &self.arena[n.off as usize..n.off as usize + n.len as usize]
    }
    fn is_dir(&self, record: u32) -> bool {
        self.flags[record as usize] & 2 != 0
    }
}

/// Windows file time (100 ns since 1601) as Unix seconds.
fn unix_seconds(file_time: u64) -> i64 {
    (file_time / 10_000_000) as i64 - 11_644_473_600
}

/// Appends UTF-16LE `units` to `arena` as UTF-8 (unpaired halves become U+FFFD).
fn push_utf16(arena: &mut Vec<u8>, units: &[u8]) -> usize {
    let start = arena.len();
    let units = units
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c));
    for c in char::decode_utf16(units) {
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        arena.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    arena.len() - start
}

/// Undoes the multi-sector protection (the last two bytes of each 512-byte
/// sector were replaced by the update sequence number). Like the `mft` crate,
/// a sector that does not carry the number (a torn write) is not an error.
fn undo_fixups(b: &mut [u8]) -> bool {
    let usa = rd16(b, 4) as usize;
    let count = rd16(b, 6) as usize;
    if count < 2 || usa + count * 2 > b.len() || (count - 1) * 512 > b.len() {
        return false;
    }
    for i in 1..count {
        b[i * 512 - 2] = b[usa + 2 * i];
        b[i * 512 - 1] = b[usa + 2 * i + 1];
    }
    true
}

/// Reads what the index needs from one record: whether it is in use, its
/// sequence number, kind, dates, unnamed data size, and non-DOS names.
fn parse_record(b: &mut [u8], number: u32, part: &mut Part) {
    const IN_USE: u16 = 1;
    const FOLDER: u16 = 2;
    if b[0..4] != *b"FILE" || rd16(b, 0x16) & IN_USE == 0 || !undo_fixups(b) {
        return;
    }
    let flags = rd16(b, 0x16);
    let base = (rd64(b, 0x20) & 0xffff_ffff_ffff) as u32;
    let base = if base == 0 { number } else { base };
    let used = (rd32(b, 0x18) as usize).min(b.len());
    let mut item = Item {
        own: number,
        base,
        sequence: rd16(b, 0x10),
        dir: flags & FOLDER != 0,
        size: NO_SIZE,
        modified: 0,
        created: 0,
        has_dates: false,
    };
    let mut at = rd16(b, 0x14) as usize;
    while at + 16 <= used {
        let kind = rd32(b, at);
        let len = rd32(b, at + 4) as usize;
        if kind == 0xffff_ffff || len < 16 || at + len > used {
            break;
        }
        let attribute = &b[at..at + len];
        let resident = attribute[8] == 0;
        match kind {
            // $STANDARD_INFORMATION: created, modified, ...
            0x10 if resident => {
                let v = rd16(attribute, 0x14) as usize;
                if v + 16 <= len {
                    item.created = unix_seconds(rd64(attribute, v));
                    item.modified = unix_seconds(rd64(attribute, v + 8));
                    item.has_dates = true;
                }
            }
            // $FILE_NAME: parent reference, ..., name length, namespace, name
            0x30 if resident => {
                let v = rd16(attribute, 0x14) as usize;
                if v + 0x42 <= len {
                    let chars = attribute[v + 0x40] as usize;
                    let namespace = attribute[v + 0x41];
                    // namespace 2 is the DOS 8.3 twin of another name
                    if namespace != 2 && v + 0x42 + chars * 2 <= len {
                        let parent = rd64(attribute, v);
                        let off = part.arena.len();
                        let n =
                            push_utf16(&mut part.arena, &attribute[v + 0x42..v + 0x42 + chars * 2]);
                        part.names.push(Name {
                            record: base,
                            parent: (parent & 0xffff_ffff_ffff) as u32,
                            parent_sequence: (parent >> 48) as u16,
                            off: off as u32,
                            len: n as u16,
                        });
                    }
                }
            }
            // The unnamed stream is the file's content; only its first part
            // carries the size.
            0x80 if attribute[9] == 0 => {
                if resident {
                    item.size = u64::from(rd32(attribute, 0x10));
                } else if len >= 0x38 && rd64(attribute, 0x10) == 0 {
                    item.size = rd64(attribute, 0x30);
                }
            }
            _ => {}
        }
        at += len;
    }
    part.items.push(item);
}

fn parse_chunk(buf: &mut [u8], first: usize, record_size: usize, part: &mut Part) {
    for (i, b) in buf.chunks_exact_mut(record_size).enumerate() {
        parse_record(b, (first + i) as u32, part);
    }
}

/// Joins what the threads found.
fn assemble(parts: Vec<Result<Part>>, count: usize) -> Result<Volume> {
    let mut vol = Volume {
        sequence: vec![0; count],
        flags: vec![0; count],
        size: vec![0; count],
        modified: vec![0; count],
        created: vec![0; count],
        names: Vec::new(),
        arena: Vec::new(),
    };
    for part in parts {
        let part = part?;
        let shift = u32::try_from(vol.arena.len()).context("too many name bytes")?;
        vol.names.extend(
            part.names
                .into_iter()
                .filter(|n| (n.record as usize) < count)
                .map(|mut n| {
                    n.off += shift;
                    n
                }),
        );
        vol.arena.extend_from_slice(&part.arena);
        for it in part.items {
            let base = it.base as usize;
            if base >= count {
                continue;
            }
            if it.base == it.own {
                vol.sequence[base] = it.sequence;
                vol.flags[base] |= 1 | (u8::from(it.dir) << 1);
            }
            if it.size != NO_SIZE {
                vol.size[base] = it.size;
            }
            if it.has_dates {
                vol.modified[base] = it.modified;
                vol.created[base] = it.created;
            }
        }
    }
    Ok(vol)
}

/// How many threads parse: the helper runs briefly, so it may use many.
fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 16)
}

/// Where the `$MFT` stream is on the device: runs of (offset in the stream,
/// offset on the device, length).
struct Extents {
    file: File,
    runs: Vec<(u64, u64, u64)>,
    len: u64,
}

impl Extents {
    fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let i = self.runs.partition_point(|r| r.0 + r.2 <= offset);
            let &(stream, device, len) = self
                .runs
                .get(i)
                .ok_or_else(|| io::Error::other("read past the end of $MFT"))?;
            let inside = offset - stream;
            let n = ((len - inside) as usize).min(buf.len());
            let (now, rest) = buf.split_at_mut(n);
            self.file.read_exact_at(now, device + inside)?;
            buf = rest;
            offset += n as u64;
        }
        Ok(())
    }
}

/// The `$MFT` stream's size and, when its run list is in one piece, where it is.
fn locate(device: &Path) -> Result<(u64, Option<Extents>)> {
    use ntfs::attribute_value::NtfsAttributeValue;
    let mut fs = io::BufReader::new(File::open(device)?);
    let volume = ntfs::Ntfs::new(&mut fs).context("not an NTFS volume")?;
    let mft = volume.file(&mut fs, 0)?;
    let item = mft.data(&mut fs, "").context("$MFT has no data")??;
    let attribute = item.to_attribute()?;
    let value = attribute.value(&mut fs)?;
    let len = value.len();
    // A $MFT so fragmented that its run list spilled into extension records
    // reports no size here: refuse rather than read nothing.
    if len < 1024 {
        bail!("$MFT reports {len} bytes (run list in an $ATTRIBUTE_LIST?)");
    }
    let NtfsAttributeValue::NonResident(value) = value else {
        return Ok((len, None));
    };
    let mut runs = Vec::new();
    let mut stream = 0;
    for run in value.data_runs() {
        let run = run?;
        let Some(device_offset) = run.data_position().value() else {
            bail!("sparse run in $MFT");
        };
        runs.push((stream, device_offset.get(), run.allocated_size()));
        stream += run.allocated_size();
    }
    if stream < len {
        bail!("$MFT run list covers {stream} of {len} bytes");
    }
    Ok((
        len,
        Some(Extents {
            file: File::open(device)?,
            runs,
            len,
        }),
    ))
}

fn record_size_of(head: &[u8]) -> Result<usize> {
    let size = rd32(head, 0x1c) as usize;
    if !size.is_power_of_two() || !(512..=65536).contains(&size) {
        bail!("odd $MFT record size {size}");
    }
    Ok(size)
}

/// Every thread reads and parses its own chunks.
fn read_extents(extents: &Extents, threads: usize) -> Result<Volume> {
    let mut head = [0u8; 64];
    extents.read_at(0, &mut head)?;
    let record_size = record_size_of(&head)?;
    let count = (extents.len / record_size as u64) as usize;
    let next = AtomicUsize::new(0);
    let parts = std::thread::scope(|s| {
        let work = || -> Result<Part> {
            let mut buf = vec![0u8; CHUNK * record_size];
            let mut part = Part::default();
            loop {
                let first = next.fetch_add(CHUNK, Relaxed);
                if first >= count {
                    return Ok(part);
                }
                let n = CHUNK.min(count - first);
                extents.read_at((first * record_size) as u64, &mut buf[..n * record_size])?;
                parse_chunk(&mut buf[..n * record_size], first, record_size, &mut part);
            }
        };
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("parser thread"))
            .collect()
    });
    assemble(parts, count)
}

/// When the run list is not one piece: this thread reads the stream through
/// the `ntfs` crate and hands chunks to the parsing threads.
fn read_stream(device: &Path, threads: usize) -> Result<Volume> {
    let mut fs = io::BufReader::with_capacity(1 << 20, File::open(device)?);
    let volume = ntfs::Ntfs::new(&mut fs).context("not an NTFS volume")?;
    let mft = volume.file(&mut fs, 0)?;
    let item = mft.data(&mut fs, "").context("$MFT has no data")??;
    let attribute = item.to_attribute()?;
    let value = attribute.value(&mut fs)?;
    let len = value.len();
    let mut stream = value.attach(&mut fs);
    let mut head = [0u8; 64];
    stream.read_exact(&mut head)?;
    let record_size = record_size_of(&head)?;
    let count = (len / record_size as u64) as usize;
    let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(threads * 2);
    let rx = Mutex::new(rx);
    let parts = std::thread::scope(|s| {
        let work = || -> Result<Part> {
            let mut part = Part::default();
            loop {
                let job = rx.lock().expect("channel").recv();
                let Ok((first, mut buf)) = job else {
                    return Ok(part);
                };
                parse_chunk(&mut buf, first, record_size, &mut part);
            }
        };
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        let read = (|| -> Result<()> {
            stream.seek(io::SeekFrom::Start(0))?;
            let mut first = 0;
            while first < count {
                let n = CHUNK.min(count - first);
                let mut buf = vec![0u8; n * record_size];
                stream.read_exact(&mut buf)?;
                if tx.send((first, buf)).is_err() {
                    break;
                }
                first += n;
            }
            Ok(())
        })();
        drop(tx);
        let mut parts: Vec<Result<Part>> = handles
            .into_iter()
            .map(|h| h.join().expect("parser thread"))
            .collect();
        if let Err(e) = read {
            parts.push(Err(e));
        }
        parts
    });
    assemble(parts, count)
}

/// Names Linux shows, in path order: a folder, then everything below it, each
/// folder's names by their bytes. That is the order of `table::path_cmp` on
/// full paths, reached from the parent links without building or sorting any
/// path. Only names under a live folder (one whose sequence number the name
/// remembers: a freed and reused record has a new one) that is reachable from
/// the top folder, and not through `$Extend`, are kept. Returns indices into
/// `vol.names`.
fn tree_order(vol: &Volume, threads: usize) -> Vec<u32> {
    let count = vol.flags.len();
    let live = |n: &Name| {
        let p = n.parent as usize;
        n.record > LAST_METAFILE
            && p < count
            && vol.flags[p] & 3 == 3
            && vol.sequence[p] == n.parent_sequence
    };
    // Counting sort of the live names by parent: the names of folder `p` are
    // `kids[start[p]..start[p + 1]]`.
    let mut start = vec![0u32; count + 2];
    for n in vol.names.iter().filter(|n| live(n)) {
        start[n.parent as usize + 2] += 1;
    }
    for i in 2..start.len() {
        start[i] += start[i - 1];
    }
    let mut kids = vec![0u32; start[count + 1] as usize];
    for (i, n) in vol.names.iter().enumerate() {
        if live(n) {
            let slot = &mut start[n.parent as usize + 1];
            kids[*slot as usize] = i as u32;
            *slot += 1;
        }
    }
    // Each folder's names by name, several folders at a time: `kids` is cut
    // at folder borders into about equal pieces.
    let by_name = |a: &u32, b: &u32| vol.name(*a).cmp(vol.name(*b));
    std::thread::scope(|s| {
        let target = kids.len() / threads.max(1) + 1;
        let mut rest: &mut [u32] = &mut kids;
        let (mut folder, mut base) = (0, 0usize);
        while !rest.is_empty() {
            let mut end = folder;
            while end < count && (start[end] as usize - base) < target {
                end += 1;
            }
            let len = start[end] as usize - base;
            let (mine, tail) = std::mem::take(&mut rest).split_at_mut(len);
            rest = tail;
            let (from, to, offset) = (folder, end, base);
            let start = &start;
            s.spawn(move || {
                for f in from..to {
                    let (a, b) = (start[f] as usize - offset, start[f + 1] as usize - offset);
                    mine[a..b].sort_unstable_by(by_name);
                }
            });
            folder = end;
            base += len;
        }
    });
    // Depth first from the top folder. A folder is entered by its first name
    // only; two names alike in one folder make one path.
    let mut order = Vec::with_capacity(kids.len());
    let mut entered = vec![false; count];
    entered[ROOT as usize] = true;
    let mut stack = vec![(start[ROOT as usize], start[ROOT as usize + 1])];
    while let Some(top) = stack.last_mut() {
        if top.0 >= top.1 {
            stack.pop();
            continue;
        }
        let slot = top.0 as usize;
        top.0 += 1;
        let n = kids[slot];
        let parent = vol.names[n as usize].parent as usize;
        if slot as u32 > start[parent] && vol.name(kids[slot - 1]) == vol.name(n) {
            continue;
        }
        order.push(n);
        let r = vol.names[n as usize].record;
        // Too deep, or a loop in a damaged volume: not entered.
        if vol.is_dir(r) && r != EXTEND && !entered[r as usize] && stack.len() < 4096 {
            entered[r as usize] = true;
            stack.push((start[r as usize], start[r as usize + 1]));
        }
    }
    order
}

/// Reads every in-use record of the volume on `device`, and returns one
/// record per name Linux shows, in path order (see [`tree_order`]).
pub fn read_ordered(device: &Path) -> Result<Vec<FileRecord>> {
    let threads = threads();
    let (_, extents) = locate(device)?;
    let vol = match extents {
        Some(extents) => read_extents(&extents, threads)?,
        None => read_stream(device, threads)?,
    };
    Ok(tree_order(&vol, threads)
        .into_iter()
        .map(|i| {
            let n = &vol.names[i as usize];
            let dir = vol.is_dir(n.record);
            let r = n.record as usize;
            FileRecord {
                record: u64::from(n.record),
                parent: u64::from(n.parent),
                dir,
                size: if dir { 0 } else { vol.size[r] },
                modified: vol.modified[r],
                created: vol.created[r],
                name: vol.name(i).to_vec(),
            }
        })
        .collect())
}

/// The full path of each record under `mount`, for records in the order
/// [`read_ordered`] gives: every record's parent is on the way down from the
/// top, so one buffer and a stack of open folders build all paths. Returns
/// (path, index in `records`).
pub fn paths_in_order(records: &[FileRecord], mount: &[u8]) -> Vec<(Vec<u8>, usize)> {
    let mut path = mount.to_vec();
    let mut open = vec![(u64::from(ROOT), mount.len())];
    let mut out = Vec::with_capacity(records.len());
    for (i, r) in records.iter().enumerate() {
        while open.last().is_some_and(|f| f.0 != r.parent) {
            open.pop();
        }
        let Some(&(_, len)) = open.last() else {
            // Not under any open folder: out of order, so no path.
            continue;
        };
        path.truncate(len);
        path.push(b'/');
        path.extend(&r.name);
        if r.dir {
            open.push((r.record, path.len()));
        }
        out.push((path.clone(), i));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 KiB file record as the disk holds it (multi-sector protected).
    /// `names` are (parent, parent sequence, namespace, name); `size` is
    /// the resident unnamed data.
    fn record(
        number: u32,
        sequence: u16,
        flags: u16,
        base: u32,
        names: &[(u32, u16, u8, &str)],
        size: Option<u32>,
    ) -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        b[0..4].copy_from_slice(b"FILE");
        b[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        b[6..8].copy_from_slice(&3u16.to_le_bytes());
        b[0x10..0x12].copy_from_slice(&sequence.to_le_bytes());
        b[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        b[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        b[0x1c..0x20].copy_from_slice(&1024u32.to_le_bytes());
        b[0x20..0x28].copy_from_slice(&u64::from(base).to_le_bytes());
        b[0x2c..0x30].copy_from_slice(&number.to_le_bytes());
        let mut at = 0x38;
        fn attribute(b: &mut [u8], at: &mut usize, kind: u32, value: &[u8]) {
            let len = (0x18 + value.len()).next_multiple_of(8);
            b[*at..*at + 4].copy_from_slice(&kind.to_le_bytes());
            b[*at + 4..*at + 8].copy_from_slice(&(len as u32).to_le_bytes());
            b[*at + 0x10..*at + 0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
            b[*at + 0x14..*at + 0x16].copy_from_slice(&0x18u16.to_le_bytes());
            b[*at + 0x18..*at + 0x18 + value.len()].copy_from_slice(value);
            *at += len;
        }
        // $STANDARD_INFORMATION: created 2020-01-01, modified a day later
        let mut info = vec![0u8; 48];
        let created = (1_577_836_800u64 + 11_644_473_600) * 10_000_000;
        info[0..8].copy_from_slice(&created.to_le_bytes());
        info[8..16].copy_from_slice(&(created + 864_000_000_000).to_le_bytes());
        if base == 0 {
            attribute(&mut b, &mut at, 0x10, &info);
        }
        for &(parent, parent_sequence, namespace, name) in names {
            let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut value = vec![0u8; 0x42];
            let reference = u64::from(parent) | (u64::from(parent_sequence) << 48);
            value[0..8].copy_from_slice(&reference.to_le_bytes());
            value[0x40] = (units.len() / 2) as u8;
            value[0x41] = namespace;
            value.extend(units);
            attribute(&mut b, &mut at, 0x30, &value);
        }
        if let Some(size) = size {
            // a resident $DATA whose length is `size` (zeros)
            let value = vec![0u8; size as usize];
            attribute(&mut b, &mut at, 0x80, &value);
        }
        b[at..at + 4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        b[0x18..0x1c].copy_from_slice(&((at + 8) as u32).to_le_bytes());
        // multi-sector protection: stamp 1, the real sector ends saved in the array
        b[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        for s in 1..=2 {
            let (saved, end) = (0x30 + 2 * s, s * 512 - 2);
            let (a, c) = (b[end], b[end + 1]);
            b[saved] = a;
            b[saved + 1] = c;
            b[end..end + 2].copy_from_slice(&1u16.to_le_bytes());
        }
        b
    }

    fn volume_of(records: &[Vec<u8>]) -> Volume {
        let mut buf = records.concat();
        let mut part = Part::default();
        parse_chunk(&mut buf, 0, 1024, &mut part);
        assemble(vec![Ok(part)], records.len()).unwrap()
    }

    fn listed(vol: &Volume) -> Vec<FileRecord> {
        tree_order(vol, 3)
            .into_iter()
            .map(|i| {
                let n = &vol.names[i as usize];
                let r = n.record as usize;
                FileRecord {
                    record: u64::from(n.record),
                    parent: u64::from(n.parent),
                    dir: vol.is_dir(n.record),
                    size: vol.size[r],
                    modified: vol.modified[r],
                    created: vol.created[r],
                    name: vol.name(i).to_vec(),
                }
            })
            .collect()
    }

    const USED: u16 = 1;
    const FOLDER: u16 = 3;

    #[test]
    fn names_link_to_live_folders_and_come_out_in_path_order() {
        let mut records: Vec<Vec<u8>> = (0..64).map(|_| vec![0u8; 1024]).collect();
        let mut put = |n: usize, r: Vec<u8>| records[n] = r;
        put(5, record(5, 5, FOLDER, 0, &[(5, 5, 3, ".")], None));
        put(2, record(2, 2, USED, 0, &[(5, 5, 3, "$LogFile")], None));
        put(11, record(11, 11, FOLDER, 0, &[(5, 5, 3, "$Extend")], None));
        put(30, record(30, 1, USED, 0, &[(11, 11, 3, "$UsnJrnl")], None));
        put(40, record(40, 3, FOLDER, 0, &[(5, 5, 3, "Users")], None));
        put(41, record(41, 1, FOLDER, 0, &[(40, 3, 3, "Public")], None));
        // Two hard links; a DOS twin is dropped.
        put(
            42,
            record(
                42,
                1,
                USED,
                0,
                &[
                    (41, 1, 1, "a.txt"),
                    (41, 1, 2, "A~1.TXT"),
                    (40, 3, 1, "link.txt"),
                ],
                None,
            ),
        );
        // Its size is in an extension record.
        put(43, record(43, 1, USED, 42, &[], Some(99)));
        // Its folder was freed and the record reused (sequence 3 now).
        put(44, record(44, 1, USED, 0, &[(40, 2, 3, "stale.txt")], None));
        // A parent that is a file, not a folder.
        put(
            45,
            record(45, 1, USED, 0, &[(42, 1, 3, "inside-a-file")], None),
        );
        // A loop in a damaged volume.
        put(50, record(50, 1, FOLDER, 0, &[(51, 1, 3, "x")], None));
        put(51, record(51, 1, FOLDER, 0, &[(50, 1, 3, "y")], None));
        put(52, record(52, 1, USED, 0, &[(50, 1, 3, "lost.txt")], None));
        // Names that must sort as path_cmp does: "a" before "a b", "a.b", "ab",
        // and the contents of folder "a" before its siblings.
        put(53, record(53, 1, FOLDER, 0, &[(41, 1, 3, "a")], None));
        put(54, record(54, 1, USED, 0, &[(41, 1, 3, "a b")], None));
        put(55, record(55, 1, USED, 0, &[(41, 1, 3, "ab")], None));
        put(56, record(56, 1, USED, 0, &[(53, 1, 3, "z")], None));
        put(57, record(57, 1, USED, 0, &[(41, 1, 3, "a.b")], None));
        // A freed record is not a name.
        put(58, record(58, 1, 0, 0, &[(41, 1, 3, "freed.txt")], None));
        // Non-ASCII, and a name in a folder that is also hard-linked twice
        // by the same text (one path).
        put(59, record(59, 1, USED, 0, &[(41, 1, 3, "été.txt")], None));
        let vol = volume_of(&records);
        let found = listed(&vol);
        let paths: Vec<String> = paths_in_order(&found, b"/mnt/windows")
            .into_iter()
            .map(|(p, _)| String::from_utf8(p).unwrap())
            .collect();
        assert_eq!(
            paths,
            [
                "/mnt/windows/Users",
                "/mnt/windows/Users/Public",
                "/mnt/windows/Users/Public/a",
                "/mnt/windows/Users/Public/a/z",
                "/mnt/windows/Users/Public/a b",
                "/mnt/windows/Users/Public/a.b",
                "/mnt/windows/Users/Public/a.txt",
                "/mnt/windows/Users/Public/ab",
                "/mnt/windows/Users/Public/été.txt",
                "/mnt/windows/Users/link.txt",
            ]
        );
        // The order is the one path_cmp gives, so the daemon needs no sort.
        let mut sorted: Vec<&String> = paths.iter().collect();
        sorted.sort_by(|a, b| crate::table::path_cmp(a.as_bytes(), b.as_bytes()));
        assert_eq!(sorted, paths.iter().collect::<Vec<_>>());
        // Not linked, or not under a reachable folder: no name.
        for hidden in [
            "stale.txt",
            "inside-a-file",
            "lost.txt",
            "$UsnJrnl",
            "freed.txt",
        ] {
            assert!(
                found.iter().all(|r| r.name != hidden.as_bytes()),
                "{hidden}"
            );
        }
        // Sizes from the extension record, dates from the base record, none for folders.
        let a = found.iter().find(|r| r.name == b"a.txt").unwrap();
        assert_eq!(
            (a.size, a.created, a.modified),
            (99, 1_577_836_800, 1_577_923_200)
        );
        assert!(found.iter().filter(|r| r.dir).all(|r| r.size == 0));
    }

    #[test]
    fn damaged_records_are_skipped_not_fatal() {
        let mut broken = record(40, 1, FOLDER, 0, &[(5, 5, 3, "Users")], None);
        broken[0x18..0x1c].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut torn = record(41, 1, USED, 0, &[(5, 5, 3, "torn.txt")], None);
        torn[510] ^= 0xff;
        let mut records: Vec<Vec<u8>> = (0..64).map(|_| vec![0u8; 1024]).collect();
        records[5] = record(5, 5, FOLDER, 0, &[(5, 5, 3, ".")], None);
        records[40] = broken;
        records[41] = torn;
        records[42] = record(42, 1, USED, 0, &[(5, 5, 3, "ok.txt")], None);
        records[43] = record(43, 1, USED, 0, &[(5, 5, 3, "bad-parent")], None);
        records[43][0x20] = 0xff; // a base record far past the end
        let found = listed(&volume_of(&records));
        let names: Vec<_> = found.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&b"ok.txt".to_vec()));
        assert!(names.contains(&b"torn.txt".to_vec()));
        assert!(!names.contains(&b"bad-parent".to_vec()));
    }
}
