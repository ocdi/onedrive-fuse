//! Linux FUSE mount lifecycle. Never detach a mount based on its path alone.
use anyhow::{Context, Result, ensure};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const NAME: &str = "onedrive-fuse";

#[derive(Debug, PartialEq)]
enum Mounted {
    No,
    Ours,
    Other,
}

fn identify(info: &[u8], path: &Path, uid: u32) -> Mounted {
    // mountinfo octal-escapes whitespace and backslashes, including in paths
    // that are not valid UTF-8.
    let mut escaped = Vec::new();
    for &b in path.as_os_str().as_bytes() {
        match b {
            b' ' | b'\t' | b'\n' | b'\\' => escaped.extend(format!("\\{b:03o}").bytes()),
            _ => escaped.push(b),
        }
    }
    let owner = format!("user_id={uid}");
    let mut found = Mounted::No;
    for line in info.split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b' ');
        let root = fields.nth(3);
        if fields.next() != Some(escaped.as_slice()) {
            continue;
        }
        // Refuse stacked mounts, bind-mounted subtrees and unrelated FUSE clients.
        if found != Mounted::No || root != Some(b"/") {
            return Mounted::Other;
        }
        if !fields.any(|field| field == b"-")
            || fields.next() != Some(b"fuse")
            || fields.next() != Some(NAME.as_bytes())
            || !fields.next().is_some_and(|opts| {
                opts.split(|&b| b == b',')
                    .any(|opt| opt == owner.as_bytes())
            })
        {
            return Mounted::Other;
        }
        found = Mounted::Ours;
    }
    found
}

fn mounted(path: &Path) -> Result<Mounted> {
    let info = fs::read("/proc/self/mountinfo").context("Cannot check Linux mount table")?;
    Ok(identify(&info, path, unsafe { libc::getuid() }))
}

pub fn is_ours(path: &Path) -> Result<bool> {
    Ok(mounted(path)? == Mounted::Ours)
}

pub fn check_empty(path: &Path) -> Result<()> {
    ensure!(
        mounted(path)? == Mounted::No,
        "Already mounted at {}",
        path.display()
    );
    ensure!(
        path.read_dir()?.next().is_none(),
        "Mount directory must be empty"
    );
    Ok(())
}

fn disconnected(path: &Path) -> bool {
    // The kernel can still satisfy stat() from cached attributes immediately
    // after a crash. Reading directory entries requires a live connection.
    path.read_dir()
        .and_then(|mut entries| entries.next().transpose())
        .is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN))
}

pub fn prepare(path: &Path) -> Result<PathBuf> {
    if disconnected(path) {
        // The disconnected root itself cannot be canonicalized.
        let absolute = std::path::absolute(path)?;
        let parent = absolute
            .parent()
            .context("Invalid mount directory")?
            .canonicalize()?;
        let target = parent.join(absolute.file_name().context("Invalid mount directory")?);
        match mounted(&target)? {
            Mounted::Other => anyhow::bail!(
                "Refusing to detach an unrelated mount at {}",
                target.display()
            ),
            Mounted::No => {} // Already detached since the initial check.
            Mounted::Ours => {
                if disconnected(&target) {
                    eprintln!(
                        "Detaching disconnected OneDrive mount at {}",
                        target.display()
                    );
                    let status = Command::new("fusermount3")
                        .args(["-uz", "--"])
                        .arg(&target)
                        .status()
                        .context("Could not run fusermount3 to detach the disconnected mount")?;
                    ensure!(
                        status.success() || mounted(&target)? == Mounted::No,
                        "Failed to detach the disconnected OneDrive mount"
                    );
                }
            }
        }
    }
    let mount = path
        .canonicalize()
        .context("Create the empty mount directory first")?;
    check_empty(&mount)?;
    Ok(mount)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_match_an_exact_owned_mount() {
        let row = b"42 12 0:8 / /home/Name\\040Here ro shared:1 - fuse onedrive-fuse ro,user_id=123,group_id=456\n";
        let path = Path::new("/home/Name Here");
        assert_eq!(identify(row, path, 123), Mounted::Ours);
        assert_eq!(identify(row, path, 12), Mounted::Other);
        assert_eq!(identify(row, Path::new("/home/Name"), 123), Mounted::No);
        assert_eq!(identify(&row.repeat(2), path, 123), Mounted::Other);
        let other = b"42 12 0:8 / /home/Name\\040Here ro - fuse other ro,user_id=123\n";
        assert_eq!(identify(other, path, 123), Mounted::Other);
    }
}
