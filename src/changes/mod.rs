//! Asking the kernel what changed on disk, through the root helper
//! `ams-changes` (not to be confused with `changes_ui`, the change history).
//!
//! The boot check costs one `stat` per folder, and trusts folder dates, which
//! programs can set back. btrfs transaction ids and the NTFS master file table
//! cannot be set back and are much cheaper to read, but both need root. The
//! helper reads them for folders a root-owned allowlist names, answers one
//! request per connection and exits.
pub mod btrfs;
pub mod ntfs;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Where systemd listens for the helper (`packaging/systemd/ams-changes.socket`).
pub const SOCKET: &str = "/run/amalgam-search-changes.sock";
/// The root-owned list of who may ask and what may be read.
pub const ALLOWLIST: &str = "/etc/amalgam-search/changes.conf";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Folders under `folder` (on btrfs) whose inode changed after
    /// generation `since`.
    Btrfs { folder: PathBuf, since: u64 },
    /// Every name in the master file table of the NTFS volume mounted at `mount`.
    Ntfs { mount: PathBuf },
}

/// One name of one NTFS file record (hard links give a record several).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRecord {
    pub record: u64,
    pub parent: u64,
    pub dir: bool,
    pub size: u64,
    pub modified: i64,
    pub created: i64,
    pub name: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// The generation now, and the changed folders as full paths.
    Folders {
        generation: u64,
        folders: Vec<Vec<u8>>,
    },
    /// The names Linux shows, in path order: a folder, then everything below
    /// it, each folder's names sorted by their bytes (`table::path_cmp`).
    Records(Vec<FileRecord>),
}

/// What the allowlist permits: one rule per line, `#` starts a comment.
///
/// ```text
/// uid 1000
/// btrfs /home
/// ntfs /mnt/windows /dev/mapper/windows
/// ```
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Allowlist {
    pub uids: Vec<u32>,
    pub btrfs: Vec<PathBuf>,
    /// (mount point, device it must be read from)
    pub ntfs: Vec<(PathBuf, PathBuf)>,
}
impl Allowlist {
    pub fn parse(text: &str) -> Result<Self> {
        let mut out = Self::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            let words: Vec<&str> = line.split_whitespace().collect();
            let absolute = |w: &str| {
                let p = PathBuf::from(w);
                if p.is_absolute() {
                    Ok(p)
                } else {
                    bail!("line {}: {w} is not an absolute path", n + 1)
                }
            };
            match words.as_slice() {
                [] => {}
                ["uid", uid] => out.uids.push(uid.parse().context("uid must be a number")?),
                ["btrfs", folder] => out.btrfs.push(absolute(folder)?),
                ["ntfs", mount, device] => out.ntfs.push((absolute(mount)?, absolute(device)?)),
                _ => bail!("line {}: unknown rule: {line}", n + 1),
            }
        }
        Ok(out)
    }
}

/// Upper bounds a reader enforces, so a broken peer cannot make it allocate
/// without limit.
const MAX_ITEMS: u64 = 64_000_000;
const MAX_NAME: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    generation: Option<u64>,
    #[serde(default)]
    folders: u64,
    #[serde(default)]
    records: u64,
}

/// The answer as one JSON header line and then fixed-width little-endian
/// fields: for folders `len:u32 path`, for records `record:u64 parent:u64
/// dir:u8 size:u64 modified:i64 created:i64 len:u16 name`. JSON would be
/// some 200 MB for two million records.
pub fn write_answer(out: &mut impl Write, answer: &Result<Answer>) -> Result<()> {
    let mut header = Header {
        error: None,
        generation: None,
        folders: 0,
        records: 0,
    };
    match answer {
        Err(e) => header.error = Some(format!("{e:#}")),
        Ok(Answer::Folders {
            generation,
            folders,
        }) => {
            header.generation = Some(*generation);
            header.folders = folders.len() as u64;
        }
        Ok(Answer::Records(records)) => header.records = records.len() as u64,
    }
    serde_json::to_writer(&mut *out, &header)?;
    out.write_all(b"\n")?;
    match answer {
        Ok(Answer::Folders { folders, .. }) => {
            for f in folders {
                out.write_all(&u32::try_from(f.len())?.to_le_bytes())?;
                out.write_all(f)?;
            }
        }
        Ok(Answer::Records(records)) => {
            for r in records {
                out.write_all(&r.record.to_le_bytes())?;
                out.write_all(&r.parent.to_le_bytes())?;
                out.write_all(&[u8::from(r.dir)])?;
                out.write_all(&r.size.to_le_bytes())?;
                out.write_all(&r.modified.to_le_bytes())?;
                out.write_all(&r.created.to_le_bytes())?;
                out.write_all(&u16::try_from(r.name.len())?.to_le_bytes())?;
                out.write_all(&r.name)?;
            }
        }
        Err(_) => {}
    }
    out.flush()?;
    Ok(())
}

pub fn read_answer(input: &mut impl BufRead) -> Result<Answer> {
    let mut line = String::new();
    input.take(64 * 1024).read_line(&mut line)?;
    let header: Header = serde_json::from_str(&line).context("bad answer from ams-changes")?;
    if let Some(e) = header.error {
        bail!("ams-changes: {e}");
    }
    if header.folders > MAX_ITEMS || header.records > MAX_ITEMS {
        bail!("ams-changes answer is too large");
    }
    fn take<const N: usize>(input: &mut impl Read) -> Result<[u8; N]> {
        let mut b = [0; N];
        input.read_exact(&mut b)?;
        Ok(b)
    }
    fn bytes(input: &mut impl Read, len: usize) -> Result<Vec<u8>> {
        if len > MAX_NAME {
            bail!("ams-changes sent a {len}-byte name");
        }
        let mut b = vec![0; len];
        input.read_exact(&mut b)?;
        Ok(b)
    }
    if let Some(generation) = header.generation {
        let mut folders = Vec::with_capacity(header.folders.min(1 << 20) as usize);
        for _ in 0..header.folders {
            let len = u32::from_le_bytes(take(input)?) as usize;
            folders.push(bytes(input, len)?);
        }
        return Ok(Answer::Folders {
            generation,
            folders,
        });
    }
    let mut records = Vec::with_capacity(header.records.min(1 << 20) as usize);
    for _ in 0..header.records {
        let record = u64::from_le_bytes(take(input)?);
        let parent = u64::from_le_bytes(take(input)?);
        let dir = take::<1>(input)?[0] != 0;
        let size = u64::from_le_bytes(take(input)?);
        let modified = i64::from_le_bytes(take(input)?);
        let created = i64::from_le_bytes(take(input)?);
        let len = u16::from_le_bytes(take(input)?) as usize;
        let name = bytes(input, len)?;
        records.push(FileRecord {
            record,
            parent,
            dir,
            size,
            modified,
            created,
            name,
        });
    }
    Ok(Answer::Records(records))
}

/// Asks the helper listening at `socket`.
pub fn ask(socket: &Path, request: &Request) -> Result<Answer> {
    ask_until(socket, request, &|| false)
}
/// `ask`, giving up as soon as `cancel` says so. The answer is read in
/// short slices, so quitting never waits for a slow volume's master file
/// table (seconds on a cold disk).
pub fn ask_until(socket: &Path, request: &Request, cancel: &dyn Fn() -> bool) -> Result<Answer> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .with_context(|| format!("ams-changes is not available at {}", socket.display()))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(SLICE))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    let patient = Patient {
        stream,
        cancel,
        // Reading a whole master file table takes seconds.
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(120),
    };
    read_answer(&mut BufReader::new(patient))
}
/// How long one read of the helper's answer waits before checking `cancel`.
const SLICE: std::time::Duration = std::time::Duration::from_millis(200);
/// A socket read that retries timed-out slices until its deadline, unless
/// cancelled. The cancel error is `Other`, not `Interrupted`: `read_exact`
/// and `read_line` would retry an `Interrupted` read.
struct Patient<'a> {
    stream: std::os::unix::net::UnixStream,
    cancel: &'a dyn Fn() -> bool,
    deadline: std::time::Instant,
}
impl Read for Patient<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        loop {
            match self.stream.read(buf) {
                Err(e) if matches!(e.kind(), WouldBlock | TimedOut) => {
                    if (self.cancel)() {
                        return Err(std::io::Error::other("cancelled"));
                    }
                    if std::time::Instant::now() >= self.deadline {
                        return Err(e);
                    }
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A helper that is still reading its volume does not hold up a quit:
    /// the wait ends within a slice of `cancel` turning true.
    #[test]
    fn a_cancelled_request_stops_waiting_for_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("helper.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // Accepts and then says nothing, like a helper reading a cold disk.
        let silent = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(1));
            drop(stream);
        });
        let started = std::time::Instant::now();
        let cancel = || started.elapsed() > std::time::Duration::from_millis(300);
        let request = Request::Ntfs {
            mount: "/mnt/x".into(),
        };
        let error = ask_until(&socket, &request, &cancel).unwrap_err();
        let waited = started.elapsed();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(waited < std::time::Duration::from_millis(800), "{waited:?}");
        silent.join().unwrap();
    }

    #[test]
    fn answers_survive_the_wire() {
        let records = vec![
            FileRecord {
                record: 40,
                parent: 5,
                dir: true,
                size: 0,
                modified: 1_700_000_000,
                created: -5,
                name: "Program Files".into(),
            },
            FileRecord {
                record: 41,
                parent: 40,
                dir: false,
                size: u64::MAX,
                modified: 0,
                created: 1,
                name: "été.txt".into(),
            },
        ];
        for answer in [
            Answer::Records(records),
            Answer::Folders {
                generation: 564_607,
                folders: vec![b"/home/a".to_vec(), Vec::new()],
            },
        ] {
            let mut buf = Vec::new();
            write_answer(&mut buf, &Ok(answer)).unwrap();
            let back = read_answer(&mut buf.as_slice()).unwrap();
            let mut again = Vec::new();
            write_answer(&mut again, &Ok(back)).unwrap();
            assert_eq!(again, buf);
        }
        let mut buf = Vec::new();
        write_answer(&mut buf, &Err(anyhow::anyhow!("not allowed"))).unwrap();
        let error = read_answer(&mut buf.as_slice()).unwrap_err().to_string();
        assert!(error.contains("not allowed"), "{error}");
    }

    #[test]
    fn truncated_or_oversized_answers_are_errors() {
        let mut buf = Vec::new();
        let folders = vec![b"/home/abc".to_vec()];
        write_answer(
            &mut buf,
            &Ok(Answer::Folders {
                generation: 1,
                folders,
            }),
        )
        .unwrap();
        assert!(read_answer(&mut &buf[..buf.len() - 1]).is_err());
        let huge = br#"{"generation":1,"folders":99999999999}"#.to_vec();
        assert!(read_answer(&mut [huge, b"\n".to_vec()].concat().as_slice()).is_err());
    }

    #[test]
    fn allowlist_rules() {
        let list = Allowlist::parse(
            "# who and what\nuid 1000\nbtrfs /home  # home\n\nntfs /mnt/windows /dev/mapper/windows\n",
        )
        .unwrap();
        assert_eq!(list.uids, [1000]);
        assert_eq!(list.btrfs, [PathBuf::from("/home")]);
        assert_eq!(
            list.ntfs,
            [(
                PathBuf::from("/mnt/windows"),
                PathBuf::from("/dev/mapper/windows")
            )]
        );
        assert!(Allowlist::parse("btrfs home").is_err());
        assert!(Allowlist::parse("uid ~").is_err());
        assert!(Allowlist::parse("ntfs /mnt/windows").is_err());
        assert!(Allowlist::parse("rm -rf /").is_err());
    }
}
