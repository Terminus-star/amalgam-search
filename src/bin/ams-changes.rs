//! `ams-changes`: the root helper that asks btrfs and NTFS what changed.
//!
//! systemd starts one instance per connection (`Accept=yes` in
//! `packaging/systemd/ams-changes.socket`), with the connection as stdin and
//! stdout. It answers one request and exits, keeping nothing running as root.
//! It reads only folders and devices that the root-owned allowlist
//! (`/etc/amalgam-search/changes.conf`) names, for callers whose uid it names:
//! nothing in a request can point it anywhere else.
use amalgam_search::changes::{self, Allowlist, Answer, Request, btrfs, ntfs};
use anyhow::{Context, Result, bail};
use std::io::{BufRead, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let answer = serve(&mut std::io::stdin().lock());
    let written = changes::write_answer(&mut std::io::stdout().lock(), &answer);
    if let Err(e) = &answer {
        eprintln!("ams-changes: {e:#}");
    }
    if answer.is_ok() && written.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn serve(input: &mut impl BufRead) -> Result<Answer> {
    let allowed = Allowlist::parse(
        &std::fs::read_to_string(changes::ALLOWLIST)
            .with_context(|| format!("reading {}", changes::ALLOWLIST))?,
    )?;
    let uid = peer_uid(std::io::stdin().as_fd())?;
    if !allowed.uids.contains(&uid) {
        bail!("uid {uid} is not in {}", changes::ALLOWLIST);
    }
    let mut line = String::new();
    input.take(4096).read_line(&mut line)?;
    match serde_json::from_str::<Request>(&line).context("bad request")? {
        Request::Btrfs { folder, since } => {
            if !allowed.btrfs.contains(&folder) {
                bail!(
                    "{} is not a btrfs folder in the allowlist",
                    folder.display()
                );
            }
            owned_by(&folder, uid)?;
            let (generation, folders) = btrfs::changed_folders(&folder, since)?;
            Ok(Answer::Folders {
                generation,
                folders,
            })
        }
        Request::Ntfs { mount } => {
            let (_, device) = allowed
                .ntfs
                .iter()
                .find(|(m, _)| *m == mount)
                .with_context(|| {
                    format!("{} is not an NTFS mount in the allowlist", mount.display())
                })?;
            owned_by(&mount, uid)?;
            same_volume(&mount, device)?;
            sync(&mount)?;
            Ok(Answer::Records(ntfs::read_ordered(device)?))
        }
    }
}

/// Who is on the other end of the connection, as the kernel reports it
/// (`SO_PEERCRED`): a caller cannot claim to be someone else.
fn peer_uid(socket: BorrowedFd<'_>) -> Result<u32> {
    // SAFETY: an all-zero ucred is valid, and the kernel fills it in.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are writable and sized for SO_PEERCRED.
    let r = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error())
            .context("stdin is not a socket; ams-changes is started by systemd");
    }
    Ok(cred.uid)
}

/// Every listed user may ask, so each one only gets answers about a folder
/// they own: otherwise a second user could list the changes in your home.
fn owned_by(path: &Path, uid: u32) -> Result<()> {
    let owner = std::fs::metadata(path)
        .with_context(|| format!("{}", path.display()))?
        .uid();
    if owner != uid {
        bail!("{} belongs to uid {owner}, not to uid {uid}", path.display());
    }
    Ok(())
}

/// The allowlisted device really is the filesystem mounted there, so a stale
/// or edited rule cannot make the helper read some other disk.
fn same_volume(mount: &Path, device: &Path) -> Result<()> {
    let dev = std::fs::metadata(device).with_context(|| format!("{}", device.display()))?;
    if !dev.file_type().is_block_device() {
        bail!("{} is not a block device", device.display());
    }
    if std::fs::metadata(mount)?.dev() != dev.rdev() {
        bail!(
            "{} is not mounted from {}",
            mount.display(),
            device.display()
        );
    }
    Ok(())
}

/// Writes Linux has cached for the volume reach the disk first, so the raw
/// read sees them.
fn sync(mount: &Path) -> Result<()> {
    let dir = std::fs::File::open(mount)?;
    // SAFETY: `dir` is an open descriptor.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_gets_answers() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::fs::metadata(dir.path()).unwrap().uid();
        assert!(owned_by(dir.path(), me).is_ok());
        let err = owned_by(dir.path(), me + 1).unwrap_err().to_string();
        assert!(err.contains(&format!("not to uid {}", me + 1)), "{err}");
    }
}
