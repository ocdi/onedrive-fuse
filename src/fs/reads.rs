//! Ordinary files share one live window per inode. Keep complete files and
//! window hits local even when every range worker is waiting for Graph.
use super::{Cache, Contents, Drive, Index, Mount, WRITER, WriteBack, errno, error};
use crate::cache::{DownloadEvent, DownloadSender};
use crate::logging::foreground::{self, measure};
use crate::setup_protocol::VideoDownloads;
use anyhow::Result;
use fuser::{Errno, FileHandle, INodeNo, ReplyData, RequestId};
use parking_lot::{Condvar, Mutex, RwLock};
use std::{
    collections::HashMap,
    io,
    os::unix::fs::FileExt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

struct Request {
    id: RequestId,
    fh: FileHandle,
    reply: Option<ReplyData>,
}

struct Job {
    pid: u32,
    ino: INodeNo,
    offset: u64,
    size: usize,
    request: Request,
}

// FUSE supplies the issuing thread's host PID even inside bubblewrap.
// Worker thread names can differ from the executable. This is a cache
// hint only; never use it for access control or log the executable path.
pub(super) fn range_video(mode: VideoDownloads, pid: u32) -> bool {
    match mode {
        VideoDownloads::Conservative => return true,
        VideoDownloads::Aggressive => return false,
        VideoDownloads::Balanced => {}
    }
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
        matches!(
            exe.file_name().and_then(|name| name.to_str()),
            Some("gst-video-thumbnailer" | "totem-video-thumbnailer" | "ffmpegthumbnailer")
        )
    })
}

#[derive(Default)]
struct State {
    pending: Vec<Job>,
    running: HashMap<INodeNo, Request>,
    cancelled: u64,
    stopping: bool,
}

#[derive(Default)]
struct Queue {
    recent: super::cancelled::Recent,
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
pub(crate) struct Pool {
    history: Option<DownloadSender>,
    next: AtomicU64,
    queue: Arc<Queue>,
    workers: Vec<JoinHandle<()>>,
}

struct Reader {
    history: DownloadSender,
    namespace: Arc<RwLock<()>>,
    index: Arc<Mutex<Index>>,
    cache: Arc<Cache>,
    drive: Arc<dyn Drive>,
    uploads: Option<Arc<WriteBack>>,
}

#[test]
fn first_read_of_changed_pin_fetches_one_complete_copy() -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, time::Duration};
    for (pin, low_space, already_fetching, cancelled) in [
        ("/notes", false, false, false),
        ("/", false, false, false),
        ("/notes", true, false, false),
        ("/notes", false, true, false),
        ("/notes", true, true, false),
        ("/notes", false, true, true),
    ] {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("notes"), b"old")?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, pin)?;
        fs::write(drive.0.join("notes"), b"new contents")?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(
            Box::new(Local(drive.0.clone())),
            cache,
            false,
            Duration::from_secs(60),
        )?;
        let node = mount.child(INodeNo(1), OsStr::new("notes"))?;
        let item = &listing["notes"];
        // Simulate an open between background staging and publication.
        let fetch = if already_fetching {
            let tmp = if low_space {
                None
            } else {
                Some(mount.cache.stage(&drive, "/notes", Some(item), false)?)
            };
            let fetch = Arc::new(super::PinFetch {
                path: "/notes".into(),
                item: item.clone(),
                staged: Mutex::new(tmp),
                optional_refresh: None,
                budget: Mutex::default(),
                failure: Mutex::new(low_space.then_some(super::FetchFailure::Space)),
            });
            *node.refresh.lock() = Arc::downgrade(&fetch);
            Some(fetch)
        } else {
            None
        };
        let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        assert!(matches!(
            node.live.lock().as_ref().unwrap().contents,
            Contents::Ranged(..)
        ));
        if cancelled {
            // An idle descriptor held the refresh across cancellation.
            // The next reader must be able to fetch the current file.
            let fetch = fetch.as_ref().unwrap();
            fetch.staged.lock().take();
            *fetch.failure.lock() = Some(super::FetchFailure::Cancelled);
        }
        drop(fetch);
        if already_fetching && !low_space && !cancelled {
            fs::remove_file(drive.0.join("notes"))?;
        }
        if low_space && !already_fetching {
            mount.cache.fail_next_download(libc::ENOSPC);
        }
        let (history, completed) = std::sync::mpsc::sync_channel(1);
        let reader = Reader {
            history,
            namespace: mount.namespace.clone(),
            index: mount.index.clone(),
            cache: mount.cache.clone(),
            drive: mount.drive.clone(),
            uploads: None,
        };
        let mut buf = [0; 3];
        if !low_space {
            // Interrupt at the first transfer checkpoint. An unrelated
            // namespace mutation must be able to run while the GET waits.
            let interrupt = || {
                if let Some(_guard) = node.live.try_lock() {
                    assert!(mount.namespace.try_write().is_some());
                    return Err(error(libc::EINTR));
                }
                Ok(())
            };
            assert!(
                reader
                    .read_at(node.ino, 4, &mut buf, &interrupt, || true)
                    .is_err()
            );
            assert!(node.live.lock().as_ref().unwrap().check_pin);
        }
        assert_eq!(
            reader.read_at(node.ino, 4, &mut buf, &|| Ok(()), || true)?,
            3
        );
        assert_eq!(&buf, b"con");
        assert_eq!(completed.try_recv().is_ok(), low_space);
        assert_eq!(
            matches!(
                node.live.lock().as_ref().unwrap().contents,
                Contents::Complete(_)
            ),
            !low_space
        );
        mount.finish(&node, fh, true)?;
        assert!(mount.cache.covered_by_pin("/notes")?);
        let full = mount.cache.cached("/notes", Some(item), false)?;
        assert_eq!(full.is_some(), !low_space);
        if let Some(file) = full {
            let mut all = [0; 12];
            file.read_exact_at(&mut all, 0)?;
            assert_eq!(&all, b"new contents");
            mount.cache.release("/notes")?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn read_prefix(mount: &Mount, ino: INodeNo, buf: &mut [u8]) -> Result<usize> {
    let (history, _) = std::sync::mpsc::sync_channel(1);
    Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: mount.uploads.clone(),
    }
    .read_at(ino, 0, buf, &|| Ok(()), || true)
}

#[test]
fn throttled_shared_fetch_does_not_start_another_download() -> Result<()> {
    failed_shared_fetch(true, true)?;
    failed_shared_fetch(false, true)
}

#[test]
fn only_optional_failed_fetch_streams_on_first_read() -> Result<()> {
    failed_shared_fetch(true, false)?;
    failed_shared_fetch(false, false)
}

#[cfg(test)]
fn failed_shared_fetch(optional: bool, throttled: bool) -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, sync::atomic::Ordering::Relaxed, time::Duration};
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("notes"), b"available")?;
    let item = drive.list("/")?["notes"].clone();
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 1 << 20)?,
        false,
        Duration::from_secs(60),
    )?;
    let node = mount.child(INodeNo(1), OsStr::new("notes"))?;
    let budget = optional.then(|| {
        mount.cache.staged_updates.fetch_add(item.size, Relaxed);
        mount.cache.staged_updates.clone()
    });
    let fetch = Arc::new(super::PinFetch {
        path: "/notes".into(),
        item,
        staged: Mutex::new(None),
        optional_refresh: optional.then(|| mount.pin_queue.clone()),
        budget: Mutex::new(budget),
        failure: Mutex::default(),
    });
    *node.refresh.lock() = Arc::downgrade(&fetch);
    let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
    let mut failure = error(libc::EIO);
    if throttled {
        failure = failure.context(crate::drive::RetryAfter(Duration::from_secs(60)));
    }
    fetch.stage_failed(&failure);
    drop(fetch);
    // The idle handle still owns the failure, but no temporary file remains.
    assert_eq!(mount.cache.staged_updates.load(Relaxed), 0);
    let (history, _) = std::sync::mpsc::sync_channel(1);
    let reader = Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: None,
    };
    if !throttled {
        let mut bytes = [0; 4];
        let result = reader.read_at(node.ino, 0, &mut bytes, &|| Ok(()), || true);
        if optional {
            assert_eq!(result?, 4);
            assert_eq!(&bytes, b"avai");
        } else {
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EIO)
            );
        }
        return mount.finish(&node, fh, true);
    }
    for _ in 0..2 {
        let err = reader
            .read_at(node.ino, 0, &mut [0; 4], &|| Ok(()), || true)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EAGAIN)
        );
    }
    mount.finish(&node, fh, true)
}

#[test]
fn player_retries_video_staging_after_a_pending_move() -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, time::Duration};

    let root = tempfile::tempdir()?;
    let drive = Local(root.path().join("remote"));
    fs::create_dir_all(drive.0.join("dest"))?;
    fs::write(drive.0.join("clip.mp4"), vec![42u8; 400_000])?;
    let cache = Cache::open(&root.path().join("state"), 1 << 20)?
        .with_video_downloads(VideoDownloads::Balanced);
    let listing = drive.list("/")?;
    cache.store_directory("/", &listing)?;
    let mount = Mount::new(Box::new(drive), cache, false, Duration::from_secs(60))?;
    let node = mount.child(INodeNo(1), OsStr::new("clip.mp4"))?;
    let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
    let (history, _events) = std::sync::mpsc::sync_channel(4);
    let reader = Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: None,
    };
    let mut buf = [0; 8];
    reader.read_from(|| true, node.ino, 0, &mut buf, &|| Ok(()), || true)?;
    let target = "/dest/clip.mp4";
    mount.cache.queue_move(
        &node.path,
        target,
        &listing["clip.mp4"],
        Some(&listing["dest"].version.as_ref().unwrap().id),
    )?;
    mount.index.lock().relocate(&node.path, Some(target));
    let moved = mount.index.lock().node(node.ino)?;
    let player = || false;
    reader.read_from(player, moved.ino, 0, &mut buf, &|| Ok(()), || true)?;
    assert!(matches!(
        moved.live.lock().as_ref().unwrap().contents,
        Contents::Ranged(..)
    ));

    let (_, _, item, confirmed) = mount.cache.transfer_move(&*mount.drive, target, false)?;
    mount.cache.commit_move(target, &item, confirmed)?;
    if let Contents::Ranged(current, _) = &mut moved.live.lock().as_mut().unwrap().contents {
        *current = item;
    }
    assert!(mount.local_read(moved.ino, 0, 8, player)?.is_none());
    reader.read_from(player, moved.ino, 0, &mut buf, &|| Ok(()), || true)?;
    assert!(matches!(
        moved.live.lock().as_ref().unwrap().contents,
        Contents::Complete(_)
    ));
    mount.finish(&moved, fh, true)?;
    Ok(())
}

#[test]
fn video_probe_hits_stay_local_until_playback() -> Result<()> {
    use crate::drive::Local;
    use VideoDownloads::*;
    use std::{ffi::OsStr, fs, time::Duration};
    for (mode, pinned, low_space) in [
        (Balanced, false, false),
        (Balanced, false, true),
        (Conservative, false, false),
        (Conservative, true, false),
        (Aggressive, false, false),
    ] {
        let root = tempfile::tempdir()?;
        let drive = Local(root.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let path = drive.0.join("clip.mp4");
        let cache = Cache::open(&root.path().join("state"), 1 << 20)?.with_video_downloads(mode);
        if pinned {
            fs::write(&path, b"old")?;
            cache.pin(&drive, "/clip.mp4")?;
        }
        fs::write(path, vec![42u8; 400_000])?;
        cache.store_directory("/", &drive.list("/")?)?;
        let mount = Mount::new(Box::new(drive), cache, false, Duration::from_secs(60))?;
        let node = mount.child(INodeNo(1), OsStr::new("clip.mp4"))?;
        let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        let (history, _events) = std::sync::mpsc::sync_channel(4);
        let reader = Reader {
            history,
            namespace: mount.namespace.clone(),
            index: mount.index.clone(),
            cache: mount.cache.clone(),
            drive: mount.drive.clone(),
            uploads: None,
        };
        let probe = || mode == Balanced || range_video(mode, 0);
        let player = || range_video(mode, 0);
        let complete = || {
            matches!(
                node.live.lock().as_ref().unwrap().contents,
                Contents::Complete(_)
            )
        };
        let mut buf = [0; 8];
        assert_eq!(mount.local_read(node.ino, 0, 0, player)?, Some(vec![]));
        assert_eq!(
            mount.local_read(node.ino, 400_000, 8, player)?,
            Some(vec![])
        );
        if low_space {
            // A player falls back to streaming at the tail. A thumbnailer
            // seeking back to zero must still skip the small-file shortcut.
            mount.cache.simulate_space(2000 << 20, 1 << 20);
            reader.read_from(player, node.ino, 399_992, &mut buf, &|| Ok(()), || true)?;
            assert!(!node.live.lock().as_ref().unwrap().check_pin);
            mount.cache.simulate_space(2000 << 20, 1000 << 20);
            reader.read_from(probe, node.ino, 0, &mut buf, &|| Ok(()), || true)?;
            assert_eq!(mount.local_read(node.ino, 0, 8, probe)?, Some(buf.to_vec()));
            assert!(mount.local_read(node.ino, 16384, 8, probe)?.is_none());
            mount.finish(&node, fh, true)?;
            continue;
        }
        reader.read_from(probe, node.ino, 0, &mut buf, &|| Ok(()), || true)?;
        assert_eq!(buf, [42; 8]);
        assert_eq!(complete(), pinned || mode == Aggressive);
        assert_eq!(mount.local_read(node.ino, 0, 8, probe)?, Some(buf.to_vec()));
        let hit = mount.local_read(node.ino, 0, 8, player)?;
        assert_eq!(hit.is_none(), mode == Balanced);
        if hit.is_none() {
            reader.read_from(player, node.ino, 0, &mut buf, &|| Ok(()), || true)?;
        }
        assert_eq!(complete(), pinned || mode != Conservative);
        mount.finish(&node, fh, true)?;
    }
    Ok(())
}

#[test]
fn failed_pin_download_can_still_read_matching_local_ranges() -> Result<()> {
    for pressure in [false, true] {
        read_matching_ranges(pressure)?;
    }
    Ok(())
}

#[cfg(test)]
fn read_matching_ranges(pressure: bool) -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, time::Duration};
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("clip.mp4"), b"old")?;
    let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
    cache.pin(&drive, "/clip.mp4")?;
    fs::write(drive.0.join("clip.mp4"), b"updated")?;
    let listing = drive.list("/")?;
    cache.store_directory("/", &listing)?;
    cache.read_range(
        &drive,
        "/clip.mp4",
        &listing["clip.mp4"],
        &mut Default::default(),
        0,
        &mut [0; 7],
    )?;
    let mount = Mount::new(
        Box::new(Local(drive.0.clone())),
        cache,
        false,
        Duration::from_secs(60),
    )?;
    let node = mount.child(INodeNo(1), OsStr::new("clip.mp4"))?;
    let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
    fs::remove_file(drive.0.join("clip.mp4"))?;
    if pressure {
        mount.cache.simulate_space(2000 << 20, 1 << 20);
    }
    let (history, _) = std::sync::mpsc::sync_channel(1);
    let reader = Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: None,
    };
    let mut buf = [0; 7];
    assert_eq!(
        reader.read_from(|| true, node.ino, 0, &mut buf, &|| Ok(()), || true)?,
        7
    );
    assert_eq!(&buf, b"updated");
    assert!(!node.live.lock().as_ref().unwrap().check_pin);
    mount.finish(&node, fh, true)
}

#[test]
fn retry_pause_allows_queued_reads_after_truncating_reopen() -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, time::Duration};
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir(&remote)?;
    fs::write(remote.join("notes"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote)),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let node = mount.child(INodeNo(1), OsStr::new("notes"))?;
    let pid = std::process::id();
    let recent = mount.reads.recent();
    recent.record(node.ino, pid, &Err::<(), _>(error(libc::ECANCELED)));
    let fh = mount.open_existing(
        node.ino,
        fuser::OpenFlags(libc::O_RDWR | libc::O_TRUNC),
        pid,
    )?;
    let guard = node.live.lock();
    assert!(mount.local_read(node.ino, 0, 8, || false)?.is_none());
    drop(guard);
    let (history, _) = std::sync::mpsc::sync_channel(1);
    let reader = Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: None,
    };
    assert!(recent.blocked(node.ino, pid));
    assert_eq!(
        reader.read_at(node.ino, 0, &mut [0; 8], &|| Err(paused()), || true)?,
        0
    );
    mount.finish(&node, fh, true)
}

#[test]
fn cancelled_final_range_does_not_enter_history() -> Result<()> {
    use crate::drive::Local;
    use std::{ffi::OsStr, fs, time::Duration};
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir(&remote)?;
    fs::write(remote.join("notes"), vec![0; 512 * 1024])?;
    let mount = Mount::new(
        Box::new(Local(remote)),
        Cache::open(&tmp.path().join("state"), 1 << 20)?,
        false,
        Duration::from_secs(60),
    )?;
    let node = mount.child(INodeNo(1), OsStr::new("notes"))?;
    let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
    let (history, completed) = std::sync::mpsc::sync_channel(1);
    let reader = Reader {
        history,
        namespace: mount.namespace.clone(),
        index: mount.index.clone(),
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        uploads: None,
    };
    reader.read_at(node.ino, 256 * 1024, &mut [0; 2], &|| Ok(()), || true)?;
    assert!(!completed.try_recv()?.full);
    let mut head = vec![0; 256 * 1024];
    reader.read_at(node.ino, 0, &mut head, &|| Ok(()), || false)?;
    assert!(completed.try_recv().is_err());
    reader.read_at(node.ino, 0, &mut head, &|| Ok(()), || true)?;
    let event = completed.try_recv()?;
    assert!(event.full);
    assert_eq!(event.path, "/notes");
    mount.finish(&node, fh, true)?;
    // Reopen with an empty window. The persisted range remains readable
    // during a retry pause, without reporting another transfer.
    let fh = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
    head.fill(1);
    assert_eq!(
        reader.read_at(node.ino, 0, &mut head, &|| Err(paused()), || false)?,
        head.len()
    );
    assert!(head.iter().all(|&b| b == 0));
    assert!(completed.try_recv().is_err());
    mount.finish(&node, fh, true)
}

impl Mount {
    pub(super) fn start_reads(&mut self) -> io::Result<()> {
        // The last bytes can be a local window hit. Never queue that read
        // behind network requests or wait for SQLite on the dispatch thread.
        let (history, completed) = std::sync::mpsc::sync_channel::<DownloadEvent>(100);
        let cache = self.cache.clone();
        self.reads.workers.push(
            thread::Builder::new()
                .name("onedrive-history".into())
                .spawn(move || {
                    for download in completed {
                        download.record(&cache, &cache.db.lock());
                    }
                })?,
        );
        self.reads.history = Some(history.clone());
        if let Some(shared) = &self.shared_reads {
            shared.set_history(history.clone());
        }
        let reader = Arc::new(Reader {
            history,
            namespace: self.namespace.clone(),
            index: self.index.clone(),
            cache: self.cache.clone(),
            drive: self.drive.clone(),
            uploads: self.uploads.clone(),
        });
        for _ in 0..6 {
            let queue = self.reads.queue.clone();
            let reader = reader.clone();
            self.reads.workers.push(
                thread::Builder::new()
                    .name("onedrive-range".into())
                    .spawn(move || queue.run(&reader))?,
            );
        }
        Ok(())
    }

    fn local_read(
        &self,
        ino: INodeNo,
        offset: u64,
        size: usize,
        range_only: impl FnOnce() -> bool,
    ) -> Result<Option<Vec<u8>>> {
        let _names = measure("namespace_read", || self.namespace.read());
        let n = self.node(ino)?;
        let Some(mut guard) = n.live.try_lock() else {
            return Ok(None);
        };
        let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
        match &mut live.contents {
            Contents::Complete(file) => {
                let mut buf = vec![0; size];
                let len = file.read_at(&mut buf, offset)?;
                if let Some(watch) = &mut live.watch {
                    watch.record(offset, len);
                }
                buf.truncate(len);
                Ok(Some(buf))
            }
            Contents::Ranged(item, window) => {
                // A previous probe may have populated the window while a
                // player still needs to promote even this exact range.
                if size > 0
                    && offset < item.size
                    && live.check_pin
                    && self.cache.video(&n.path, item)
                    && !range_only()
                {
                    return Ok(None);
                }
                let hit = window.read_cached(offset, size, item.size)?;
                if let (Some(bytes), Some(watch)) = (&hit, &mut live.watch) {
                    watch.record(offset, bytes.len());
                }
                if hit.is_some()
                    && !n.unlinked
                    && let Some(history) = &self.reads.history
                {
                    window.download.report(&n.path, item, history);
                }
                Ok(hit)
            }
        }
    }

    pub(super) fn read_file(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        reply: ReplyData,
    ) {
        let size = size as usize;
        match self.local_read(ino, offset, size, || {
            range_video(self.cache.video_downloads, req.pid())
        }) {
            Ok(Some(buf)) => return reply.data(&buf),
            Err(e) => return reply.error(errno(e)),
            Ok(None) => {}
        }
        let mut state = self.reads.queue.state.lock();
        if state.pending.len() >= 128 {
            drop(state);
            return reply.error(Errno::EAGAIN);
        }
        state.pending.push(Job {
            pid: req.pid(),
            ino,
            offset,
            size,
            request: Request {
                id: req.request_id(),
                fh,
                reply: Some(reply),
            },
        });
        self.reads.queue.ready.notify_one();
    }
}

impl Pool {
    pub(super) fn recent(&self) -> &super::cancelled::Recent {
        &self.queue.recent
    }

    pub(super) fn finish_download(&self, window: &mut crate::cache::Window) {
        if let Some(history) = &self.history {
            window.download.finish(history);
        }
    }

    pub(super) fn handle(&self) -> FileHandle {
        FileHandle(WRITER.0 + 1 + self.next.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn reporter(&self) -> impl Fn() -> String + use<> {
        let queue = self.queue.clone();
        move || {
            let state = queue.state.lock();
            format!(
                "Range reads: {} active, {} queued, {} cancelled\n",
                state.running.len(),
                state.pending.len(),
                state.cancelled
            )
        }
    }

    pub(super) fn interrupt(&self, id: RequestId) {
        self.cancel(|_, req| req.id == id);
    }

    pub(super) fn release(&self, ino: INodeNo, fh: FileHandle) {
        self.cancel(|node, req| node == ino && req.fh == fh);
    }

    fn cancel(&self, matches: impl Fn(INodeNo, &Request) -> bool) {
        let mut state = self.queue.state.lock();
        let mut replies: Vec<_> = state
            .pending
            .extract_if(.., |job| matches(job.ino, &job.request))
            .filter_map(|job| job.request.reply)
            .collect();
        for (&ino, req) in &mut state.running {
            if matches(ino, req)
                && let Some(reply) = req.reply.take()
            {
                replies.push(reply);
            }
        }
        state.cancelled += replies.len() as u64;
        drop(state);
        for reply in replies {
            reply.error(Errno::EINTR);
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.history.take();
        self.queue.state.lock().stopping = true;
        self.queue.ready.notify_all();
        self.cancel(|_, _| true);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[derive(Debug)]
struct RetryPaused;

impl std::fmt::Display for RetryPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Download retry paused")
    }
}

fn paused() -> anyhow::Error {
    error(libc::ECANCELED).context(RetryPaused)
}

impl Queue {
    fn run(&self, reader: &Reader) {
        loop {
            let mut state = self.state.lock();
            let i = loop {
                if state.stopping {
                    return;
                }
                if let Some(i) = state
                    .pending
                    .iter()
                    .position(|j| !state.running.contains_key(&j.ino))
                {
                    break i;
                }
                self.ready.wait(&mut state);
            };
            let Job {
                pid,
                ino,
                offset,
                size,
                request,
            } = state.pending.remove(i);
            state.running.insert(ino, request);
            drop(state);
            let _request = foreground::request("read_worker");
            // Sample once under the live lock. A different transfer cancelled
            // later must not interrupt an already admitted download.
            let blocked = std::cell::OnceCell::new();
            let mut buf = vec![0; size];
            let mut claimed = None;
            let result = reader.read_from(
                || range_video(reader.cache.video_downloads, pid),
                ino,
                offset,
                &mut buf,
                &|| {
                    if self.state.lock().running[&ino].reply.is_none() {
                        return Err(error(libc::EINTR));
                    }
                    if *blocked.get_or_init(|| self.recent.blocked(ino, pid)) {
                        return Err(paused());
                    }
                    Ok(())
                },
                || {
                    claimed = self
                        .state
                        .lock()
                        .running
                        .get_mut(&ino)
                        .unwrap()
                        .reply
                        .take();
                    claimed.is_some()
                },
            );
            if !result.as_ref().is_err_and(|e| e.is::<RetryPaused>()) {
                self.recent.record(ino, pid, &result);
            }
            let request = self.state.lock().running.remove(&ino).unwrap();
            self.ready.notify_one();
            if let Some(reply) = claimed.or(request.reply) {
                match result {
                    Ok(count) => reply.data(&buf[..count]),
                    Err(e) => reply.error(errno(e)),
                }
            }
        }
    }
}

impl Reader {
    #[cfg(test)]
    fn read_at(
        &self,
        ino: INodeNo,
        offset: u64,
        buf: &mut [u8],
        wanted: &dyn Fn() -> Result<()>,
        claim: impl FnMut() -> bool,
    ) -> Result<usize> {
        self.read_from(|| false, ino, offset, buf, wanted, claim)
    }

    fn read_from(
        &self,
        range_only: impl Fn() -> bool,
        ino: INodeNo,
        offset: u64,
        buf: &mut [u8],
        wanted: &dyn Fn() -> Result<()>,
        mut claim: impl FnMut() -> bool,
    ) -> Result<usize> {
        let mut retry = self.uploads.as_ref();
        loop {
            let names = measure("namespace_read", || self.namespace.read());
            let n = measure("index", || self.index.lock()).node(ino)?;
            foreground::names(&n.path, None);
            let mut guard = n.live.lock();
            // Relocation takes live too. Never hold the namespace over a GET.
            drop(names);
            // A writable open can be cancelled while this read waits for
            // the live lock. Allow complete files and verified disk ranges.
            let pause = match wanted() {
                Err(e) if e.is::<RetryPaused>() => Some(e),
                other => {
                    other?;
                    None
                }
            };
            let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
            let mut download_error = pause.or_else(|| {
                live.retry_until
                    .filter(|until| *until > std::time::Instant::now())
                    .map(|_| error(libc::EAGAIN))
            });
            // Wait for actual I/O before staging a pin or video. Opening
            // and inspecting file attributes alone cost no content bytes.
            // Staging eligibility belongs to the open inode. Read-ahead
            // depends on the caller even after a player fell back to ranges.
            let video = matches!(&live.contents, Contents::Ranged(item, _) if self.cache.video(&n.path, item));
            let probe = video && range_only();
            if live.check_pin
                && download_error.is_none()
                && let Contents::Ranged(item, _) = &live.contents
                && offset < item.size
                && !buf.is_empty()
            {
                let shared = live.refresh.clone().filter(|f| {
                    // Only propagate cancellation to a reader that joined
                    // before it happened, never to a later first read.
                    f.path == n.path
                        && f.item.version == item.version
                        && f.item.size == item.size
                        && !matches!(*f.failure.lock(), Some(super::FetchFailure::Cancelled))
                });
                let disconnected = self.drive.disconnected();
                let online = !n.unlinked && !self.drive.offline();
                // Probes, disconnections and queued moves can skip staging.
                // Keep the next player read eligible until an attempt starts.
                let mut deferred =
                    online && video && self.cache.video_downloads != VideoDownloads::Conservative;
                if online
                    && !disconnected
                    && (shared.is_some()
                        || (video && !probe)
                        || self.cache.covered_by_pin(&n.path)?)
                    && self.cache.move_source(&n.path)?.is_none()
                {
                    // A pin or shared refresh takes precedence over a probe.
                    // If staging runs out of space, stream for this open.
                    deferred = false;
                    // The read pool serializes requests per inode. Release
                    // live during network I/O so a rename can't block the
                    // entire namespace waiting for this download.
                    let item = item.clone();
                    drop(guard);
                    let _download = self.cache.downloads.start(&n.path);
                    // Leave a shared result in its slot until this request
                    // has survived cancellation and inode revalidation.
                    let mut retrieved = None;
                    let mut staging_video = false;
                    let own = if let Some(fetch) = &shared {
                        loop {
                            wanted()?;
                            if fetch
                                .staged
                                .try_lock_for(std::time::Duration::from_millis(50))
                                .is_some()
                            {
                                break None;
                            }
                        }
                    } else if video && !self.cache.covered_by_pin(&n.path)? {
                        use crate::cache::video::Request;
                        staging_video = true;
                        let path = self.cache.relative(&n.path)?;
                        let transfer = std::cell::OnceCell::new();
                        let progress =
                            || transfer.get_or_init(|| self.cache.live.download(path, item.size));
                        let check = || {
                            if let Some(download) = transfer.get() {
                                download.check()?;
                            }
                            wanted()
                        };
                        let staged = self.cache.stage_video(&n.path, &item, &check, |request| {
                            let progress = progress();
                            match request {
                                Request::Full(file) => self.drive.download_checked(
                                    path,
                                    item.version.as_ref().unwrap(),
                                    file,
                                    &check,
                                ),
                                Request::Gap(pos, bytes) => {
                                    progress.resume_at(pos);
                                    self.drive
                                        .read_range_checked(path, &item, pos, bytes, &check)
                                }
                            }
                        });
                        if let Some(download) = transfer.into_inner() {
                            download.finish()?;
                        }
                        Some(staged.map(|staged| {
                            staged.map(|(tmp, bytes)| {
                                retrieved = Some(bytes);
                                tmp
                            })
                        }))
                    } else {
                        Some(
                            self.cache
                                .stage_checked(
                                    &*self.drive,
                                    &n.path,
                                    Some(&item),
                                    false,
                                    crate::cache::Admission::SpareSpace,
                                    wanted,
                                )
                                .map(Some),
                        )
                    };
                    // A rename can replace the node while staging. Honor
                    // acknowledged cancellation before any relocation retry.
                    if own.as_ref().is_some_and(|result| {
                        result.as_ref().is_err_and(|e| {
                            e.downcast_ref::<io::Error>()
                                .and_then(io::Error::raw_os_error)
                                == Some(libc::ECANCELED)
                        })
                    }) || shared.as_ref().is_some_and(|fetch| {
                        matches!(*fetch.failure.lock(), Some(super::FetchFailure::Cancelled))
                    }) {
                        return Err(error(libc::ECANCELED));
                    }
                    wanted()?;
                    let names = measure("namespace_read", || self.namespace.read());
                    if !Arc::ptr_eq(&n, &measure("index", || self.index.lock()).node(ino)?) {
                        continue;
                    }
                    guard = n.live.lock();
                    drop(names);
                    wanted()?;
                    let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
                    if !matches!(&live.contents, Contents::Ranged(current, _) if current == &item) {
                        continue;
                    }
                    live.refresh = None;
                    let refresh = shared.as_ref().and_then(|f| f.optional_refresh.as_ref());
                    let staged = match (own, shared.as_ref()) {
                        (Some(Ok(None)), _) => {
                            // All bytes were already present in verified ranges.
                            live.check_pin = false;
                            continue;
                        }
                        (Some(Ok(Some(tmp))), _) => Ok(tmp),
                        (Some(Err(e)), _) => Err(e),
                        (_, Some(fetch)) => fetch.staged.lock().take().ok_or_else(|| match *fetch
                            .failure
                            .lock()
                        {
                            Some(super::FetchFailure::Cancelled) => error(libc::ECANCELED),
                            Some(super::FetchFailure::Space) => error(libc::ENOSPC),
                            Some(super::FetchFailure::Throttled(until)) => error(libc::EAGAIN)
                                .context(crate::drive::RetryAfter(
                                    until.saturating_duration_since(std::time::Instant::now()),
                                )),
                            None => error(libc::EIO),
                        }),
                        _ => unreachable!(),
                    };
                    live.retry_until = staged
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<crate::drive::RetryAfter>())
                        .and_then(|delay| std::time::Instant::now().checked_add(delay.0));
                    match staged.and_then(|tmp| {
                        self.cache.install_with_bytes(
                            &n.path,
                            Some(&item),
                            false,
                            tmp,
                            None,
                            retrieved,
                        )
                    }) {
                        Ok(file) => {
                            if let Some(queue) = refresh {
                                queue.refreshed(&n.path, &item);
                                live.installed_update = true;
                            }
                            if live
                                .next_copy
                                .as_ref()
                                .is_some_and(|copy| copy.item == item)
                            {
                                live.next_copy = None;
                            }
                            live.contents = Contents::Complete(file.into());
                        }
                        // Fail this read even if its first bytes were cached.
                        // Leave check_pin set for an immediate reopen before
                        // the kernel releases the previous file handle.
                        Err(e)
                            if e.downcast_ref::<std::io::Error>()
                                .and_then(std::io::Error::raw_os_error)
                                == Some(libc::ECANCELED) =>
                        {
                            return Err(e);
                        }
                        // Preserve streaming when an offline copy won't fit.
                        Err(e)
                            if Cache::allocation_failed(&e)
                                || e.is::<crate::cache::DownloadLimit>() => {}
                        // A failed optional refresh can fall back to the
                        // ordinary range GET. Honor server backoff and keep
                        // failed pin downloads limited to local extents.
                        Err(e) if refresh.is_some() && !e.is::<crate::drive::RetryAfter>() => {}
                        // Still serve matching cached extents. Never issue a
                        // second network request after a failed full GET.
                        Err(e) => {
                            // The GET itself may be what detected the outage.
                            deferred = staging_video && self.drive.disconnected();
                            download_error = Some(e);
                        }
                    }
                }
                let live = guard.as_mut().unwrap();
                live.check_pin = deferred || live.retry_until.is_some();
            }
            let live = guard.as_mut().unwrap();
            let result = match &mut live.contents {
                Contents::Complete(file) => {
                    let count = file.read_at(buf, offset)?;
                    if let Some(watch) = &mut live.watch
                        && claim()
                    {
                        watch.record(offset, count);
                    }
                    return Ok(count);
                }
                Contents::Ranged(item, window) => {
                    let read = self.cache.read_range_with(
                        &n.path,
                        item,
                        window,
                        offset,
                        buf,
                        probe,
                        |path, start, bytes| {
                            if download_error.is_some() {
                                return Err(error(libc::ENETDOWN));
                            }
                            self.drive
                                .read_range_checked(path, item, start, bytes, wanted)?;
                            wanted()
                        },
                    );
                    // Cancellation may have consumed the reply during range
                    // persistence. Only count bytes once we own the reply.
                    if let Ok(count) = read
                        && claim()
                    {
                        window.download.delivered(offset, count);
                        if let Some(watch) = &mut live.watch {
                            watch.record(offset, count);
                        }
                        if !n.unlinked {
                            window.download.report(&n.path, item, &self.history);
                        }
                    }
                    read.map_err(|e| download_error.unwrap_or(e))
                }
            };
            // The PATCH can land between a range GET and its verification.
            // Release live so the worker can publish the new eTag, then
            // retry once using the same open inode and confirmed metadata.
            let Some(uploads) = retry.take() else {
                return result;
            };
            if !matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<io::Error>())
                    .and_then(io::Error::raw_os_error),
                Some(libc::ENOENT | libc::ESTALE)
            ) {
                return result;
            }
            if let Contents::Ranged(item, _) = &live.contents
                && let Some(version) = &item.version
                && self.cache.time_in_flight_for(&n.path, version)
            {
                let version = version.clone();
                drop(guard);
                wanted()?;
                if !uploads.wait_for_timestamp_publication(&n.path, || {
                    self.cache.time_in_flight_for(&n.path, &version)
                }) {
                    return result;
                }
            } else {
                if self.cache.move_source(&n.path)?.is_none() {
                    return result;
                }
                drop(guard);
                wanted()?;
                uploads.wait_for_publication(&n.path);
                if self.cache.move_source(&n.path)?.is_some() {
                    return result;
                }
            }
        }
    }
}
