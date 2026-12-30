//! Linux detaches a FUSE mount before the last open file or working
//! directory is released. Keep serving those references and explain the wait.
use crate::{cache::Cache, fs::Mount};
use anyhow::{Result, anyhow};
use fuser::{Config, Session, SessionUnmounter};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

mod holders;

pub(crate) enum Event {
    Stop,
    Disconnected,
    Finished(bool),
}

pub fn run(fs: Mount, path: &Path, config: &Config) -> Result<()> {
    run_with_ready(fs, path, config, || {})
}

/// Signal that the mounted root can serve requests. This is not a guarantee
/// that every configured worker has started: fuser starts them sequentially
/// and can still report a later failure through `Session::run`.
pub fn run_with_ready(
    mut fs: Mount,
    path: &Path,
    config: &Config,
    ready: impl FnOnce() + Send,
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    fs.shutdown = Some(tx.clone());
    let badges = fs.badges();
    let actions = crate::fs::actions::Actions::new(&fs);
    let sharing = badges
        .sharing
        .then(|| crate::fs::actions::Actions::new(&fs));
    let review = fs.review_listener();
    let cache = fs.cache.clone();
    let notifier = fs.notifier.clone();
    let mut session = Session::new(fs, path, config)?;
    let _ = notifier.set(session.notifier());
    drop(notifier);
    let id = holders::mount_id(path);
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
    let sharing = sharing.zip(device.as_deref()).and_then(|(s, device)| {
        s.listen_sharing(device)
            .inspect_err(|_| event!("desktop sharing unavailable"))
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
    let result = std::thread::scope(|scope| -> Result<()> {
        // Keep session ownership in run(): if worker startup fails it must
        // release the device before we wait for the blocking root getattr.
        let probe = std::thread::Builder::new()
            .name("onedrive-ready".into())
            .spawn_scoped(scope, || {
                let result = check_root(path, id).and_then(|()| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(ready))
                        .map_err(|_| std::io::Error::other("Mount readiness callback failed"))
                });
                if result.is_err() {
                    let _ = tx.send(Event::Stop);
                }
                result
            })?;
        let result = session.run();
        drop(sharing);
        drop(actions);
        let checked = probe
            .join()
            .map_err(|_| anyhow!("Mount readiness check failed"))?;
        result?;
        Ok(checked?)
    });
    let _ = tx.send(Event::Finished(result.is_ok()));
    monitor
        .join()
        .map_err(|_| anyhow!("Shutdown monitor failed"))?;
    result
}

// Complete a local root getattr before the wizard can send a client straight
// into a child lookup. This does not require a remote directory listing.
fn check_root(path: &Path, id: Option<u64>) -> std::io::Result<()> {
    let root = std::fs::symlink_metadata(path)?;
    if !root.is_dir()
        || root.ino() != fuser::INodeNo::ROOT.0
        || id.is_some() && holders::mount_id(path) != id
    {
        return Err(std::io::Error::other("Mount changed during startup"));
    }
    Ok(())
}

fn summary(cache: &Cache) -> String {
    match cache.shutdown_counts() {
        Ok((0, _, _, _, 0)) => "0 unsynced files".into(),
        Ok((total, queued, pending, conflicts, folders)) => format!(
            "{total} unsynced file(s): {queued} queued, {pending} pending, {conflicts} in conflict, {} other; {folders} unsynced folder(s)",
            total - queued - pending - conflicts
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
                    "FUSE disconnected. Stopping background tasks and finishing saves: {}.",
                    summary(cache)
                );
            }
            Ok(Event::Finished(success)) => {
                let outcome = if success { "stopped" } else { "session failed" };
                match cache.shutdown_counts() {
                    Ok((0, _, _, _, 0)) => {
                        progress!("OneDrive {outcome}: 0 unsynced files.")
                    }
                    Ok((count, _, _, conflicts, folders)) => {
                        let folders = if folders == 0 {
                            String::new()
                        } else {
                            format!(" and {folders} folder(s)")
                        };
                        let conflicts = if conflicts == 0 {
                            String::new()
                        } else {
                            format!(" ({conflicts} in conflict)")
                        };
                        progress!(
                            "OneDrive {outcome}: {count} unsynced file(s){folders} remain{conflicts}. Check `status` before continuing."
                        );
                    }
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
                    progress!("Still shutting down after {elapsed}s: {sync}.");
                } else {
                    progress!(
                        "Waiting for FUSE to disconnect after {elapsed}s: {sync}. Close open files and leave mounted directories."
                    );
                    if let Some(id) = id {
                        let _ = report_holders(id);
                    }
                }
                interval = Duration::from_secs(10);
            }
        }
    }
}

/// Call only after identifying the path as a OneDrive mount.
pub fn check_service_idle(path: &Path, pid: i32) -> Result<()> {
    use crate::desktop;
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    use std::os::linux::net::SocketAddrExt;

    let id = holders::mount_id(path).ok_or_else(|| anyhow!("Cannot identify the mount"))?;
    let device = desktop::device(id)?;
    // Holder scans use mount IDs. Bind aliases have independent IDs and
    // would hide open handles on the other paths to this device.
    let table = std::fs::read("/proc/self/mountinfo")?;
    anyhow::ensure!(
        table
            .split(|&b| b == b'\n')
            .filter(|line| line.split(|&b| b == b' ').nth(2) == Some(device.as_bytes()))
            .count()
            == 1,
        "Cannot verify a unique mount for this device. Check for bind mounts."
    );
    // A busy actions listener may have a full backlog. Fail closed without
    // waiting for the current desktop operation to finish.
    let addr = desktop::address("actions", &device)?;
    let addr = SocketAddrUnix::new_abstract_name(
        addr.as_abstract_name()
            .ok_or_else(|| anyhow!("Invalid actions socket"))?,
    )?;
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    net::connect(&socket, &addr)?;
    anyhow::ensure!(
        service_peer(socket.into(), pid)? && holders::mount_id(path) == Some(id),
        "The configured mount does not belong to this service."
    );
    check_idle_id(id)
}

fn service_peer(stream: std::os::unix::net::UnixStream, pid: i32) -> Result<bool> {
    let peer = rustix::net::sockopt::socket_peercred(&stream)?;
    Ok(peer.uid == rustix::process::getuid() && peer.pid.as_raw_pid() == pid)
}

#[test]
fn service_update_rejects_another_mount_process() -> Result<()> {
    let (a, b) = std::os::unix::net::UnixStream::pair()?;
    let pid = std::process::id() as i32;
    assert!(service_peer(a, pid)?);
    assert!(!service_peer(b, pid + 1)?);
    Ok(())
}

/// Call only after identifying the path as a OneDrive mount.
pub fn check_idle(path: &Path) -> Result<()> {
    check_idle_id(holders::mount_id(path).ok_or_else(|| anyhow!("Cannot identify the mount"))?)
}

fn check_idle_id(id: u64) -> Result<()> {
    if report_holders(id)? {
        return Err(anyhow!(
            "Mount is busy. Close the handles above and retry the update."
        ));
    }
    Ok(())
}

fn report_holders(id: u64) -> std::io::Result<bool> {
    let holders = holders::scan(id)?;
    for h in &holders {
        let terminal = h
            .terminal
            .map(|n| format!(" on pts/{n}"))
            .unwrap_or_default();
        let reason = match (h.cwd, h.open) {
            (true, true) => "working directory and open handles; run `cd ~` and close files",
            (true, false) => "working directory; run `cd ~` in that shell or leave the folder",
            _ => "open file or directory; close it in that application",
        };
        progress!(
            "Mount held by {:?} (PID {}){terminal}: {reason}.",
            h.name,
            h.pid
        );
    }
    Ok(!holders.is_empty())
}
