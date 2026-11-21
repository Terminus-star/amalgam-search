//! Which folders changed since a btrfs generation, without a `stat` each.
//!
//! Every btrfs tree node records the transaction that last wrote it, and a
//! tree search with a minimum transaction id skips all nodes older than that,
//! so the cost follows the changes. Each inode item also keeps its own last
//! transaction, which is what decides. Needs `CAP_SYS_ADMIN` (tree search and
//! inode-to-path lookup), so only the helper calls this.
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const fn iowr(nr: u64, size: u64) -> u64 {
    (3 << 30) | (size << 16) | (0x94 << 8) | nr
}
/// `BTRFS_IOC_TREE_SEARCH` and `BTRFS_IOC_INO_LOOKUP` (both 4096-byte args).
const TREE_SEARCH: u64 = iowr(17, 4096);
const INO_LOOKUP: u64 = iowr(18, 4096);
const SUPER_MAGIC: i64 = 0x9123_683E;
const INODE_ITEM: u32 = 1;
const INODE_REF: u32 = 12;
const ROOT_ITEM: u32 = 132;
/// The inode number of a subvolume's top folder.
const FIRST_FREE_OBJECTID: u64 = 256;
const ROOT_TREE: u64 = 1;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SearchKey {
    tree_id: u64,
    min_objectid: u64,
    max_objectid: u64,
    min_offset: u64,
    max_offset: u64,
    min_transid: u64,
    max_transid: u64,
    min_type: u32,
    max_type: u32,
    nr_items: u32,
    unused: u32,
    unused1: u64,
    unused2: u64,
    unused3: u64,
    unused4: u64,
}
const KEY_SIZE: usize = std::mem::size_of::<SearchKey>();
const _: () = assert!(KEY_SIZE == 104);
#[repr(C)]
struct SearchArgs {
    key: SearchKey,
    buf: [u8; 4096 - KEY_SIZE],
}
#[repr(C)]
struct InoLookup {
    treeid: u64,
    objectid: u64,
    name: [u8; 4080],
}
const _: () = assert!(std::mem::size_of::<SearchArgs>() == 4096);
const _: () = assert!(std::mem::size_of::<InoLookup>() == 4096);

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The `n` items of a search result buffer: a 32-byte header (transid,
/// objectid, offset, type, len) and then `len` bytes of item data, each.
/// Returns the key of the last item, where the next search continues.
fn items(buf: &[u8], n: u32, each: &mut dyn FnMut(Item)) -> Option<(u64, u32, u64)> {
    let (mut at, mut last) = (0, None);
    for _ in 0..n {
        let header = buf.get(at..at + 32)?;
        let (objectid, offset) = (u64_at(header, 8)?, u64_at(header, 16)?);
        let (ty, len) = (u32_at(header, 24)?, u32_at(header, 28)? as usize);
        each(Item {
            objectid,
            ty,
            offset,
            data: buf.get(at + 32..at + 32 + len)?,
        });
        last = Some((objectid, ty, offset));
        at += 32 + len;
    }
    last
}
/// One item of a search result: its key and its data.
struct Item<'a> {
    objectid: u64,
    ty: u32,
    offset: u64,
    data: &'a [u8],
}

/// What changed after a generation, gathered item by item: folders whose
/// entries changed, and the folders holding files changed in place (a
/// file's `INODE_REF` item, keyed by its inode with the folder's inode as
/// offset, sits right after its inode item).
#[derive(Default)]
struct Changes {
    since: u64,
    folders: Vec<u64>,
    /// Changed files, and whether their folder was seen.
    files: Vec<(u64, bool)>,
}
impl Changes {
    fn item(&mut self, item: Item) {
        match item.ty {
            // `btrfs_inode_item`: transid at byte 8, mode at byte 52.
            INODE_ITEM => {
                let written = u64_at(item.data, 8).is_some_and(|t| t > self.since);
                match u32_at(item.data, 52) {
                    Some(mode) if written && mode & libc::S_IFMT == libc::S_IFDIR => {
                        self.folders.push(item.objectid);
                    }
                    Some(_) if written => self.files.push((item.objectid, false)),
                    _ => {}
                }
            }
            INODE_REF => {
                if let Some((file, seen)) = self.files.last_mut()
                    && *file == item.objectid
                {
                    *seen = true;
                    self.folders.push(item.offset);
                }
            }
            _ => {}
        }
    }
}

/// The key just after `key`, or `None` after the very last one.
fn after((objectid, ty, offset): (u64, u32, u64)) -> Option<(u64, u32, u64)> {
    match (
        offset.checked_add(1),
        ty.checked_add(1),
        objectid.checked_add(1),
    ) {
        (Some(offset), _, _) => Some((objectid, ty, offset)),
        (None, Some(ty), _) => Some((objectid, ty, 0)),
        (None, None, Some(objectid)) => Some((objectid, 0, 0)),
        _ => None,
    }
}

/// Every item in `key`'s range found in nodes written after `min_transid`.
/// The range is a key tuple, so other item types between its ends come back
/// too; `each` filters.
fn search(fd: i32, mut key: SearchKey, each: &mut dyn FnMut(Item)) -> Result<()> {
    let mut args = Box::new(SearchArgs {
        key,
        buf: [0; 4096 - KEY_SIZE],
    });
    loop {
        key.nr_items = u32::MAX;
        args.key = key;
        // SAFETY: `args` is a valid, writable btrfs_ioctl_search_args.
        if unsafe { libc::ioctl(fd, TREE_SEARCH as _, &mut *args) } < 0 {
            return Err(std::io::Error::last_os_error()).context("btrfs tree search");
        }
        if args.key.nr_items == 0 {
            return Ok(());
        }
        let last = items(&args.buf, args.key.nr_items, each).context("short tree search result")?;
        let Some(next) = after(last) else {
            return Ok(());
        };
        (key.min_objectid, key.min_type, key.min_offset) = next;
    }
}

/// The subvolume tree of `objectid` (0 = the one `fd` is in) and the path of
/// `objectid` inside that subvolume, ending in `/` (empty for its top).
fn lookup(fd: i32, treeid: u64, objectid: u64) -> Result<(u64, Vec<u8>)> {
    let mut args = Box::new(InoLookup {
        treeid,
        objectid,
        name: [0; 4080],
    });
    // SAFETY: `args` is a valid, writable btrfs_ioctl_ino_lookup_args.
    if unsafe { libc::ioctl(fd, INO_LOOKUP as _, &mut *args) } < 0 {
        return Err(std::io::Error::last_os_error()).context("btrfs inode lookup");
    }
    let end = args
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(args.name.len());
    Ok((args.treeid, args.name[..end].to_vec()))
}

fn is_btrfs(dir: &File) -> Result<bool> {
    // SAFETY: an all-zero statfs is valid, and the kernel fills it in.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is an open descriptor and `stat` is writable.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut stat) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(stat.f_type as i64 == SUPER_MAGIC)
}

/// The generation of the subvolume holding `folder` now, and the folders under
/// `folder` to read again since generation `since`, as full paths: those
/// whose entries changed, and those holding a file changed in place.
pub fn changed_folders(folder: &Path, since: u64) -> Result<(u64, Vec<Vec<u8>>)> {
    let dir = File::open(folder).with_context(|| format!("opening {}", folder.display()))?;
    if !is_btrfs(&dir)? {
        bail!("{} is not on btrfs", folder.display());
    }
    let fd = dir.as_raw_fd();
    let (tree, _) = lookup(fd, 0, FIRST_FREE_OBJECTID)?;
    // Where the subvolume's top is: `folder` minus its path inside it.
    let (_, inside) = lookup(fd, tree, dir.metadata()?.ino())?;
    let folder_bytes = folder.as_os_str().as_bytes();
    let inside = inside.strip_suffix(b"/").unwrap_or(&inside);
    let top = folder_bytes
        .strip_suffix(inside)
        .context("folder is not where btrfs says it is")?;
    let top = top.strip_suffix(b"/").unwrap_or(top);

    let mut generation = 0;
    search(
        fd,
        SearchKey {
            tree_id: ROOT_TREE,
            min_objectid: tree,
            max_objectid: tree,
            min_type: ROOT_ITEM,
            max_type: ROOT_ITEM,
            max_offset: u64::MAX,
            max_transid: u64::MAX,
            ..Default::default()
        },
        // `btrfs_root_item`: a 160-byte inode item, then the generation.
        &mut |item| {
            if item.ty == ROOT_ITEM {
                generation = u64_at(item.data, 160).unwrap_or(generation);
            }
        },
    )?;
    let mut changes = Changes {
        since,
        ..Changes::default()
    };
    search(
        fd,
        SearchKey {
            tree_id: tree,
            min_objectid: FIRST_FREE_OBJECTID,
            max_objectid: u64::MAX,
            min_type: INODE_ITEM,
            max_type: INODE_ITEM,
            max_offset: u64::MAX,
            min_transid: since.saturating_add(1),
            max_transid: u64::MAX,
            ..Default::default()
        },
        &mut |item| changes.item(item),
    )?;
    // A file's folder link in an older, skipped leaf: look it up directly.
    let mut inodes = changes.folders;
    for (file, _) in changes.files.into_iter().filter(|(_, seen)| !seen) {
        search(
            fd,
            SearchKey {
                tree_id: tree,
                min_objectid: file,
                max_objectid: file,
                min_type: INODE_REF,
                max_type: INODE_REF,
                max_offset: u64::MAX,
                max_transid: u64::MAX,
                ..Default::default()
            },
            &mut |item| {
                if item.ty == INODE_REF && item.objectid == file {
                    inodes.push(item.offset);
                }
            },
        )?;
    }
    inodes.sort_unstable();
    inodes.dedup();
    let mut folders = Vec::new();
    for inode in inodes {
        // Gone since the search: nothing to read again.
        let Ok((_, path)) = lookup(fd, tree, inode) else {
            continue;
        };
        let mut full = top.to_vec();
        if !path.is_empty() {
            full.push(b'/');
            full.extend(path.strip_suffix(b"/").unwrap_or(&path));
        }
        if crate::table::within(&full, folder_bytes) {
            folders.push(full);
        }
    }
    Ok((generation, folders))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(objectid: u64, ty: u32, offset: u64, data: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(7u64.to_le_bytes());
        b.extend(objectid.to_le_bytes());
        b.extend(offset.to_le_bytes());
        b.extend(ty.to_le_bytes());
        b.extend((data.len() as u32).to_le_bytes());
        b.extend(data);
        b
    }
    fn inode(transid: u64, mode: u32) -> Vec<u8> {
        let mut d = vec![0; 160];
        d[8..16].copy_from_slice(&transid.to_le_bytes());
        d[52..56].copy_from_slice(&mode.to_le_bytes());
        d
    }

    #[test]
    fn search_results_are_read_and_filtered() {
        let (dir, file) = (libc::S_IFDIR | 0o755, libc::S_IFREG | 0o644);
        let buf = [
            // A folder written after 40, and its link to its own folder 256.
            item(300, INODE_ITEM, 0, &inode(50, dir)),
            item(300, INODE_REF, 256, b"ref"),
            // A file changed in place: its folder (299) is to be read.
            item(301, INODE_ITEM, 0, &inode(50, file)),
            item(301, INODE_REF, 299, b"ref"),
            // An old folder and an old file: nothing.
            item(302, INODE_ITEM, 0, &inode(10, dir)),
            item(303, INODE_ITEM, 0, &inode(10, file)),
            item(303, INODE_REF, 280, b"ref"),
            // A changed file whose link is in another leaf.
            item(304, INODE_ITEM, 0, &inode(41, file)),
            item(305, INODE_ITEM, 0, &inode(41, dir)),
        ]
        .concat();
        let mut changes = Changes {
            since: 40,
            ..Changes::default()
        };
        let last = items(&buf, 9, &mut |i| changes.item(i));
        assert_eq!(changes.folders, [300, 299, 305]);
        assert_eq!(changes.files, [(301, true), (304, false)]);
        assert_eq!(last, Some((305, INODE_ITEM, 0)));
        // A buffer shorter than its item count promises is an error.
        assert_eq!(items(&buf[..buf.len() - 1], 9, &mut |_| {}), None);
        // A truncated inode item counts as unchanged.
        changes.item(Item {
            objectid: 9,
            ty: INODE_ITEM,
            offset: 0,
            data: &[0; 20],
        });
        assert_eq!(changes.folders.len(), 3);
    }

    #[test]
    fn the_next_key_carries_over() {
        assert_eq!(after((5, 1, 9)), Some((5, 1, 10)));
        assert_eq!(after((5, 1, u64::MAX)), Some((5, 2, 0)));
        assert_eq!(after((5, u32::MAX, u64::MAX)), Some((6, 0, 0)));
        assert_eq!(after((u64::MAX, u32::MAX, u64::MAX)), None);
    }
}
