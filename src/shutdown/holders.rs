//! Shared by the CLI shutdown monitor and the GTK service controls.
//! Match the mount ID: paths can change after a lazy unmount.
use rustix::fs::{Mode, OFlags};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, PartialEq)]
pub struct Holder {
    pub pid: u32,
    pub name: String,
    pub terminal: Option<u32>,
    pub cwd: bool,
    pub open: bool,
}

// O_PATH follows a process's cwd without reading from the filesystem.
pub fn mount_id(path: &Path) -> Option<u64> {
    let fd = rustix::fs::open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).ok()?;
    fd_mount(Path::new(&format!("/proc/self/fdinfo/{}", fd.as_raw_fd())))
}

fn fd_mount(path: &Path) -> Option<u64> {
    let mut buf = [0; 128];
    let n = File::open(path).ok()?.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .lines()
        .find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok())
}

pub fn scan(id: u64) -> io::Result<Vec<Holder>> {
    let uid = rustix::process::getuid().as_raw();
    let mut holders = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() || !entry.metadata().is_ok_and(|m| m.uid() == uid) {
            continue;
        }
        let dir = entry.path();
        let cwd = mount_id(&dir.join("cwd")) == Some(id);
        let open = dir
            .join("fdinfo")
            .read_dir()
            .is_ok_and(|fds| fds.flatten().any(|fd| fd_mount(&fd.path()) == Some(id)));
        if !cwd && !open {
            continue;
        }
        let name = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let terminal = fs::read_link(dir.join("fd/0"))
            .ok()
            .and_then(|p| p.strip_prefix("/dev/pts").ok()?.to_str()?.parse().ok());
        holders.push(Holder {
            pid,
            name: name.trim().to_owned(),
            terminal,
            cwd,
            open,
        });
    }
    holders.sort_unstable_by_key(|h| h.pid);
    Ok(holders)
}
