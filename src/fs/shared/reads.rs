//! Keep the FUSE dispatch threads free for metadata and interrupts while
//! thumbnailers wait for Graph. The queue contains requests, never file data.
use super::{Drive, Entry, Shared, error};
use crate::{
    cache::{DownloadCoverage, DownloadSender},
    fs::errno,
};
use anyhow::{Result, bail};
use fuser::{Errno, FileHandle, FileType, INodeNo, ReplyData, RequestId};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WORKERS: usize = 6;
const MAX_PENDING: usize = 128;
const MAX_WINDOWS: usize = 32;
const FIRST: usize = crate::drive::SMALL_SHARED_FILE;
const PROBE: usize = 4096;
const MAX_SPAN: usize = 1024 * 1024;

struct Read {
    fh: FileHandle,
    entry: Arc<Entry>,
    offset: u64,
    count: usize,
}

struct Job {
    id: RequestId,
    read: Read,
    reply: ReplyData,
}

struct Running {
    id: RequestId,
    // Cancellation takes the reply. Keep the handle busy until the worker
    // returns; the kernel may already be reusing the request ID by then.
    reply: Option<ReplyData>,
}

struct Window {
    fh: FileHandle,
    ino: INodeNo,
    epoch: u64,
    start: u64,
    bytes: Arc<Vec<u8>>,
    next: u64,
    expires: Instant,
}

struct Download {
    path: String,
    coverage: DownloadCoverage,
}

#[derive(Default)]
struct State {
    history: Option<DownloadSender>,
    downloads: HashMap<FileHandle, Download>,
    pending: Vec<Job>,
    running: HashMap<FileHandle, Running>,
    windows: VecDeque<Window>,
    hits: u64,
    cancelled: u64,
    stopping: bool,
}

impl State {
    // Coverage lives as long as the handle, even at zero TTL or after
    // eviction of a read-ahead window. Count only bytes sent to the caller.
    fn delivered(&mut self, read: &Read) {
        let Some(download) = self.downloads.get_mut(&read.fh) else {
            return;
        };
        download.coverage.delivered(read.offset, read.count);
        if let Some(history) = &self.history {
            download
                .coverage
                .report(&download.path, &read.entry.item, history);
        }
    }

    // Only serve previously unconsumed bytes to a continuing reader on
    // this exact open handle. A seek, reopen or expiry requires verification.
    fn hit(&mut self, read: &Read, shared: &Shared) -> Option<(Arc<Vec<u8>>, usize)> {
        let w = self.windows.iter_mut().find(|w| w.fh == read.fh)?;
        if w.ino != read.entry.ino
            || w.next != read.offset
            || Instant::now() >= w.expires
            || w.epoch != shared.read_epoch.load(Ordering::Acquire)
        {
            return None;
        }
        let index = (read.offset - w.start) as usize;
        if w.bytes.len() - index < read.count {
            return None;
        }
        w.next += read.count as u64;
        self.hits += 1;
        Some((w.bytes.clone(), index))
    }

    fn span(&mut self, read: &Read, ttl: Duration) -> usize {
        if ttl.is_zero() {
            return read.count;
        }
        // Bound speculative bytes for small sidecars. Keep the existing
        // startup window and ramp for larger files (including playback).
        let mut span = if read.offset == 0 && read.entry.item.size <= FIRST as u64 {
            PROBE
        } else {
            FIRST
        };
        if let Some(i) = self.windows.iter().position(|w| w.fh == read.fh) {
            let old = self.windows.remove(i).unwrap();
            if old.ino == read.entry.ino && old.next == read.offset && Instant::now() < old.expires
            {
                span = (old.bytes.len() * 4).clamp(FIRST, MAX_SPAN);
            }
        }
        (read.entry.item.size - read.offset).min(span.max(read.count) as u64) as usize
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    ready: Condvar,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    queue: Arc<Queue>,
    workers: Vec<JoinHandle<()>>,
}

impl Pool {
    pub(crate) fn set_history(&self, history: DownloadSender) {
        self.queue.state.lock().history = Some(history);
    }

    pub(super) fn start(shared: Arc<Shared>, drive: Arc<dyn Drive>, ttl: Duration) -> Result<Self> {
        let mut pool = Self {
            shared,
            queue: Arc::default(),
            workers: Vec::new(),
        };
        let ttl = ttl.min(Duration::from_secs(5));
        for _ in 0..WORKERS {
            let queue = pool.queue.clone();
            let shared = pool.shared.clone();
            let drive = drive.clone();
            pool.workers.push(
                thread::Builder::new()
                    .name("onedrive-shared".into())
                    .spawn(move || queue.run(&shared, &*drive, ttl))?,
            );
        }
        Ok(pool)
    }

    pub(crate) fn reporter(&self) -> impl Fn() -> String + use<> {
        let queue = self.queue.clone();
        move || {
            let state = queue.state.lock();
            format!(
                "Shared reads: {} active, {} queued, {} buffered hits, {} cancelled\n",
                state.running.len(),
                state.pending.len(),
                state.hits,
                state.cancelled
            )
        }
    }

    pub(crate) fn submit(
        &self,
        id: RequestId,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        reply: ReplyData,
    ) {
        let entry = match self.shared.entry(ino) {
            Ok(entry) if entry.kind() == FileType::RegularFile => entry,
            Ok(_) => return reply.error(Errno::EINVAL),
            Err(e) => return reply.error(errno(e)),
        };
        let count = entry.item.size.saturating_sub(offset).min(u64::from(size)) as usize;
        if count == 0 {
            return reply.data(&[]);
        }
        let read = Read {
            fh,
            entry,
            offset,
            count,
        };
        let mut state = self.queue.state.lock();
        if let Some((bytes, start)) = state.hit(&read, &self.shared) {
            state.delivered(&read);
            drop(state);
            return reply.data(&bytes[start..start + count]);
        }
        if state.pending.len() >= MAX_PENDING {
            drop(state);
            return reply.error(Errno::EAGAIN);
        }
        state.pending.push(Job { id, read, reply });
        self.queue.ready.notify_one();
    }

    pub(crate) fn interrupt(&self, id: RequestId) {
        self.cancel(|request, _| request == id, None);
    }

    pub(crate) fn release(&self, fh: FileHandle) {
        self.cancel(|_, handle| handle == fh, Some(fh));
    }

    fn cancel(&self, matches: impl Fn(RequestId, FileHandle) -> bool, closed: Option<FileHandle>) {
        let mut state = self.queue.state.lock();
        if let Some(fh) = closed {
            state.windows.retain(|w| w.fh != fh);
            if let Some(mut download) = state.downloads.remove(&fh)
                && let Some(history) = &state.history
            {
                download.coverage.finish(history);
            }
        }
        let mut replies: Vec<_> = state
            .pending
            .extract_if(.., |j| matches(j.id, j.read.fh))
            .map(|j| j.reply)
            .collect();
        for (fh, job) in &mut state.running {
            if matches(job.id, *fh)
                && let Some(reply) = job.reply.take()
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
        {
            let mut state = self.queue.state.lock();
            state.stopping = true;
            // The activity reporter can retain the queue after unmount.
            // Release its sender before the history writer is joined.
            state.history.take();
            state.downloads.clear();
        }
        self.queue.ready.notify_all();
        self.cancel(|_, _| true, None);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Queue {
    fn run(&self, shared: &Shared, drive: &dyn Drive, ttl: Duration) {
        loop {
            let mut state = self.state.lock();
            // Serialize one handle's misses without occupying another worker
            // while it waits. Independent files can make progress in parallel.
            let i = loop {
                if state.stopping {
                    return;
                }
                if let Some(i) = state
                    .pending
                    .iter()
                    .position(|j| !state.running.contains_key(&j.read.fh))
                {
                    break i;
                }
                self.ready.wait(&mut state);
            };
            let Job { id, read, reply } = state.pending.remove(i);
            if let Some((bytes, start)) = state.hit(&read, shared) {
                drop(state);
                if shared.registry.read().current(&read.entry) {
                    self.state.lock().delivered(&read);
                    reply.data(&bytes[start..start + read.count]);
                } else {
                    reply.error(Errno::ESTALE);
                }
                continue;
            }
            let span = state.span(&read, ttl);
            let partial = state
                .downloads
                .get(&read.fh)
                .map_or(read.offset != 0, |d| d.coverage.partial(read.offset));
            state.running.insert(
                read.fh,
                Running {
                    id,
                    reply: Some(reply),
                },
            );
            drop(state);

            let epoch = shared.read_epoch.load(Ordering::Acquire);
            let result = self.fetch(shared, drive, &read, span, partial);
            let mut state = self.state.lock();
            let running = state.running.remove(&read.fh).unwrap();
            self.ready.notify_one();
            let Some(reply) = running.reply else { continue };
            match result {
                Ok((bytes, path)) => {
                    // A server that ignored Range supplied a verified whole
                    // file even if the caller started in the middle.
                    let start = if bytes.len() as u64 == read.entry.item.size {
                        0
                    } else {
                        read.offset
                    };
                    if let Some(path) = path {
                        let download = state.downloads.entry(read.fh).or_insert_with(|| Download {
                            path: String::new(),
                            coverage: DownloadCoverage::default(),
                        });
                        download.path = path;
                        download.coverage.retrieved(start, bytes.len());
                        state.delivered(&read);
                    }
                    if !ttl.is_zero() && bytes.len() <= MAX_SPAN {
                        if state.windows.len() == MAX_WINDOWS {
                            state.windows.pop_front();
                        }
                        state.windows.push_back(Window {
                            fh: read.fh,
                            ino: read.entry.ino,
                            epoch,
                            start,
                            bytes: bytes.clone(),
                            next: read.offset + read.count as u64,
                            expires: Instant::now() + ttl,
                        });
                    }
                    drop(state);
                    let index = (read.offset - start) as usize;
                    reply.data(&bytes[index..index + read.count]);
                }
                Err(e) => {
                    shared.read_epoch.fetch_add(1, Ordering::Release);
                    drop(state);
                    reply.error(errno(e));
                }
            }
        }
    }

    fn fetch(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        span: usize,
        partial: bool,
    ) -> Result<(Arc<Vec<u8>>, Option<String>)> {
        let entry = &read.entry;
        let check = || {
            if self.state.lock().running[&read.fh].reply.is_none() {
                bail!(error(libc::EINTR));
            }
            if !shared.registry.read().current(entry) {
                bail!(error(libc::ESTALE));
            }
            Ok(())
        };
        check()?;
        let probe = (read.offset == 0 && entry.item.size <= FIRST as u64).then_some(&entry.item);
        let (alias, prepared) = shared.check_aliases(entry, |path, link| {
            drive.prepare_shared_read(path, link, probe, &check)
        })?;
        check()?;
        // The owner's path alone is ambiguous. Show the verified shortcut
        // and store the same drive-scoped key as an ordinary download.
        let path = format!("{alias}{}", entry.path);
        let cache = shared.cache.upgrade();
        let _transfer = cache.as_ref().map(|cache| {
            cache
                .live
                .start(&path, false, entry.item.size, read.offset, partial)
        });
        let mut bytes = vec![0; span];
        let full = drive
            .prepared_shared_range(
                prepared,
                &entry.path,
                &entry.item,
                read.offset,
                &mut bytes,
                &check,
            )
            .inspect_err(|e| {
                if e.downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error)
                    .is_some_and(|code| matches!(code, libc::EACCES | libc::EPERM | libc::ESTALE))
                {
                    shared.invalidate_access(&entry.key);
                }
            })?;
        check()?;
        let absolute = cache
            .as_ref()
            .and_then(|cache| crate::scope::absolute(cache.root(), &path).ok());
        Ok((Arc::new(full.unwrap_or(bytes)), absolute))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn probe() -> (Shared, State, Read) {
        let shared = Shared::default();
        let mut item = Shared::placeholder(SystemTime::UNIX_EPOCH, false);
        item.size = 16 * 1024 * 1024;
        let entry = shared
            .registry
            .write()
            .register(INodeNo(1), "key", "/video", None, item);
        let read = Read {
            fh: FileHandle(1),
            entry,
            offset: 4096,
            count: 4096,
        };
        let mut state = State::default();
        state.windows.push_back(Window {
            fh: read.fh,
            ino: read.entry.ino,
            epoch: 0,
            start: 0,
            bytes: Arc::new(vec![0; FIRST]),
            next: read.offset,
            expires: Instant::now() + Duration::from_secs(5),
        });
        (shared, state, read)
    }

    #[test]
    fn shared_completion_is_per_handle_and_survives_window_eviction() {
        let (_, mut state, mut read) = probe();
        let (sender, completed) = std::sync::mpsc::sync_channel(2);
        state.history = Some(sender);
        for handle in [1, 2] {
            let mut coverage = DownloadCoverage::default();
            coverage.retrieved(if handle == 1 { 4096 } else { 0 }, FIRST);
            state.downloads.insert(
                FileHandle(handle),
                Download {
                    path: "/scope/Projects/video".into(),
                    coverage,
                },
            );
        }
        read.count = read.entry.item.size as usize - 4096;
        state.delivered(&read);
        state.windows.clear();
        read.offset = 0;
        read.count = 4096;
        read.fh = FileHandle(2);
        state.delivered(&read);
        assert!(!completed.try_recv().unwrap().full);
        assert!(!completed.try_recv().unwrap().full);
        read.fh = FileHandle(1);
        state.delivered(&read);
        state.delivered(&read);
        let event = completed.try_recv().unwrap();
        assert!(event.full);
        assert_eq!(event.path, "/scope/Projects/video");
        assert!(completed.try_recv().is_err());
    }

    #[test]
    fn buffered_reads_require_continuity_and_fresh_access() {
        let (shared, mut state, mut read) = probe();
        assert_eq!(state.hit(&read, &shared).unwrap().1, 4096);
        assert!(state.hit(&read, &shared).is_none());
        read.offset += 4096;
        read.fh = FileHandle(2);
        assert!(state.hit(&read, &shared).is_none());
        read.fh = FileHandle(1);
        shared.read_epoch.fetch_add(1, Ordering::Release);
        assert!(state.hit(&read, &shared).is_none());
        assert_eq!(state.hits, 1);
    }

    #[test]
    fn expiry_resets_read_ahead_and_zero_ttl_requests_exact_bytes() {
        let (shared, mut state, mut read) = probe();
        state.windows[0].expires = Instant::now();
        assert!(state.hit(&read, &shared).is_none());
        let ttl = Duration::from_secs(1);
        assert_eq!(state.span(&read, ttl), FIRST);
        assert_eq!(state.span(&read, Duration::ZERO), read.count);
        read.offset = read.entry.item.size - 19;
        read.count = 19;
        assert_eq!(state.span(&read, ttl), 19);
    }
}
