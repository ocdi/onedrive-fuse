//! Linux detaches a FUSE mount before the last open file or working
//! directory is released. Keep serving those references and explain the wait.
use crate::{cache::Cache, fs::Mount};
use anyhow::{Result, anyhow};
use fuser::{Config, Session, SessionUnmounter};
use rustix::fs::{Mode, OFlags};
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub(crate) enum Event {
    Stop,
    Disconnected,
    Finished(bool),
}

pub fn run(fs: Mount, path: &Path, config: &Config) -> Result<()> {
    run_with_ready(fs, path, config, || {})
}

pub fn run_with_ready(
    mut fs: Mount,
    path: &Path,
    config: &Config,
    ready: impl FnOnce(),
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    fs.shutdown = Some(tx.clone());
    let badges = fs.badges();
    let actions = crate::fs::actions::Actions::new(&fs);
    let review = fs.review_listener();
    let cache = fs.cache.clone();
    let notifier = fs.notifier.clone();
    let mut session = Session::new(fs, path, config)?;
    let _ = notifier.set(session.notifier());
    drop(notifier);
    let id = mount_id(path);
    // Desktop integration is optional, including in a private network namespace.
    let device = id.and_then(|id| crate::desktop::device(id).ok());
    if let (Some(review), Some(device)) = (review, device.as_deref()) {
        match crate::desktop::listener("review", device) {
            Ok(listener) => {
                let _ = review.set(listener);
            }
            Err(_) => event!("desktop conflict review unavailable"),
        }
    }
    let _badges = device.as_deref().and_then(|device| {
        badges
            .listen(device)
            .inspect_err(|_| event!("desktop status unavailable"))
            .ok()
    });
    let actions = device.as_deref().and_then(|device| {
        actions
            .listen(device)
            .inspect_err(|_| event!("desktop actions unavailable"))
            .ok()
    });
    let unmount = session.unmount_callable();
    let signal = tx.clone();
    ctrlc::set_handler(move || {
        let _ = signal.send(Event::Stop);
    })?;
    let monitor = std::thread::Builder::new()
        .name("onedrive-stop".into())
        .spawn(move || monitor(rx, unmount, id, &cache))?;
    ready();
    // run() includes dropping the filesystem and joining its upload worker.
    let result = session.run();
    drop(actions);
    let _ = tx.send(Event::Finished(result.is_ok()));
    monitor
        .join()
        .map_err(|_| anyhow!("Shutdown monitor failed"))?;
    Ok(result?)
}

fn summary(cache: &Cache) -> String {
    match cache.shutdown_counts() {
        Ok((0, _, _, 0)) => "0 unsynced files".into(),
        Ok((total, queued, pending, folders)) => format!(
            "{total} unsynced file(s): {queued} queued, {pending} pending, {} other; {folders} unsynced folder(s)",
            total - queued - pending
        ),
        Err(_) => "sync status unavailable".into(),
    }
}

fn monitor(rx: Receiver<Event>, mut unmount: SessionUnmounter, id: Option<u64>, cache: &Cache) {
    let mut started = None;
    let mut disconnected = false;
    let mut interval = Duration::from_secs(2);
    loop {
        let event = if started.is_some() {
            rx.recv_timeout(interval)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match event {
            Ok(Event::Stop) if started.is_none() => {
                progress!("Stopping OneDrive: requesting unmount...");
                started = Some(Instant::now());
                if let Err(e) = unmount.unmount() {
                    // The helper's raw error can contain a private path.
                    eprintln!("Could not unmount OneDrive: {e}");
                    progress!("Unmount failed. Close open files and retry Ctrl+C.");
                    started = None;
                }
            }
            Ok(Event::Disconnected) => {
                disconnected = true;
                started.get_or_insert_with(Instant::now);
                interval = Duration::from_secs(2);
                progress!(
                    "FUSE disconnected. Finishing local saves and uploads: {}.",
                    summary(cache)
                );
            }
            Ok(Event::Finished(success)) => {
                let outcome = if success { "stopped" } else { "session failed" };
                match cache.shutdown_counts() {
                    Ok((0, _, _, 0)) => {
                        progress!("OneDrive {outcome}: 0 unsynced files.")
                    }
                    Ok((count, _, _, 0)) => progress!(
                        "OneDrive {outcome}: {count} unsynced file(s) remain. Check `status` before continuing."
                    ),
                    Ok((count, _, _, folders)) => progress!(
                        "OneDrive {outcome}: {count} unsynced file(s) and {folders} folder(s) remain. Check `status` before continuing."
                    ),
                    Err(_) => progress!(
                        "OneDrive {outcome}: could not verify unsynced files. Check `status`."
                    ),
                }
                return;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) | Ok(Event::Stop) => {
                let elapsed = started.unwrap().elapsed().as_secs();
                let sync = summary(cache);
                if disconnected {
                    progress!("Still finishing saves and uploads after {elapsed}s: {sync}.");
                } else {
                    progress!(
                        "Waiting for FUSE to disconnect after {elapsed}s: {sync}. Close open files and leave mounted directories."
                    );
                    if let Some(id) = id {
                        report_holders(id);
                    }
                }
                interval = Duration::from_secs(10);
            }
        }
    }
}

// /proc paths can change after lazy unmount. Match the mount ID, not a path
// prefix. O_PATH follows a process's cwd without reading from the filesystem.
fn mount_id(path: &Path) -> Option<u64> {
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

fn report_holders(id: u64) {
    let Ok(processes) = fs::read_dir("/proc") else {
        return;
    };
    for entry in processes.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id()
            || !entry
                .metadata()
                .is_ok_and(|m| m.uid() == unsafe { libc::getuid() })
        {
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
            .and_then(|p| {
                p.strip_prefix("/dev/pts")
                    .ok()?
                    .to_str()?
                    .parse::<u32>()
                    .ok()
            })
            .map(|n| format!(" on pts/{n}"))
            .unwrap_or_default();
        let reason = match (cwd, open) {
            (true, true) => "working directory and open handles; run `cd ~` and close files",
            (true, false) => "working directory; run `cd ~` in that shell or leave the folder",
            _ => "open file or directory; close it in that application",
        };
        progress!(
            "Mount held by {:?} (PID {pid}){terminal}: {reason}.",
            name.trim()
        );
    }
}
