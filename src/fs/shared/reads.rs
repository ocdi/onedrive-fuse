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
    time::Duration,
};

const WORKERS: usize = 6;
const MAX_PENDING: usize = 128;
const MAX_WINDOWS: usize = 256;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const FIRST: usize = crate::drive::SMALL_SHARED_FILE;
const PROBE: usize = 4096;
const MAX_SPAN: usize = 4 * 1024 * 1024;

struct Read {
    video_probe: bool,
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
    ino: INodeNo,
    id: RequestId,
    // Cancellation takes the reply. Keep the handle busy until the worker
    // returns; the kernel may already be reusing the request ID by then.
    reply: Option<ReplyData>,
}

struct Window {
    ino: INodeNo,
    epoch: u64,
    start: u64,
    bytes: Arc<Vec<u8>>,
}

impl Window {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }
}

struct Response {
    bytes: Arc<Vec<u8>>,
    fetched: Vec<(Window, Option<String>)>,
    promotion: Promotion,
}

struct Download {
    path: String,
    coverage: DownloadCoverage,
}

struct Verification {
    epoch: u64,
    promotion: Promotion,
}

// Access verification survives a probe or failed staging attempt. A space
// failure falls back to streaming for this open, but a reopen can retry.
#[derive(Clone, Copy)]
enum Promotion {
    Pending,
    Streaming,
    Done,
}

impl Promotion {
    fn needed(self, read: &Read) -> bool {
        !read.video_probe && matches!(self, Self::Pending)
    }
}

#[derive(Default)]
struct State {
    history: Option<DownloadSender>,
    downloads: HashMap<FileHandle, Download>,
    pending: Vec<Job>,
    running: HashMap<FileHandle, Running>,
    verified: HashMap<INodeNo, Verification>,
    streaming: HashMap<FileHandle, INodeNo>,
    windows: VecDeque<Window>,
    hits: u64,
    cancelled: u64,
    stopping: bool,
}

impl State {
    fn promotion(&self, read: &Read, epoch: u64) -> (bool, Promotion) {
        let ino = read.entry.ino;
        let verified = self.verified.get(&ino).filter(|v| v.epoch == epoch);
        // An unrelated write invalidates access checks, but does not
        // restore staging space for a handle already streaming.
        let promotion = if self.streaming.get(&read.fh) == Some(&ino) {
            Promotion::Streaming
        } else {
            verified.map_or(Promotion::Pending, |v| v.promotion)
        };
        (verified.is_some(), promotion)
    }

    fn record_promotion(&mut self, read: &Read, current_epoch: Option<u64>, promotion: Promotion) {
        let ino = read.entry.ino;
        // Space fallback belongs to the open even if access was invalidated
        // during the range GET. Only current reads can publish verification.
        if matches!(promotion, Promotion::Streaming) {
            self.streaming.insert(read.fh, ino);
        }
        let Some(epoch) = current_epoch else { return };
        let promotion = match promotion {
            Promotion::Streaming => Promotion::Pending,
            Promotion::Done => {
                self.streaming.retain(|_, node| *node != ino);
                Promotion::Done
            }
            Promotion::Pending => Promotion::Pending,
        };
        self.verified.insert(ino, Verification { epoch, promotion });
    }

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

    // The registry assigns a new inode on version or destination changes.
    // Keep verified ranges across close/reopen, independently of handle history.
    fn cached(&mut self, read: &Read, epoch: u64, count: usize) -> Option<(Arc<Vec<u8>>, usize)> {
        let i = self.windows.iter().rposition(|w| {
            w.ino == read.entry.ino
                && w.epoch == epoch
                && w.start <= read.offset
                && read.offset + count as u64 <= w.end()
        })?;
        let w = self.windows.remove(i).unwrap();
        let hit = (w.bytes.clone(), (read.offset - w.start) as usize);
        self.windows.push_back(w);
        self.hits += 1;
        Some(hit)
    }

    fn hit(&mut self, read: &Read, shared: &Shared) -> Option<(Arc<Vec<u8>>, usize)> {
        let epoch = shared.read_epoch.load(Ordering::Acquire);
        // Probe windows can satisfy other probes. A player must first
        // stage the remaining gaps, even if its header is already here.
        let (verified, promotion) = self.promotion(read, epoch);
        if verified && promotion.needed(read) {
            return None;
        }
        self.cached(read, epoch, read.count)
    }

    fn remember(&mut self, window: Window) {
        if window.bytes.len() > MAX_SPAN {
            return;
        }
        self.windows.retain(|w| w.epoch == window.epoch);
        let mut total =
            self.windows.iter().map(|w| w.bytes.len()).sum::<usize>() + window.bytes.len();
        while self.windows.len() >= MAX_WINDOWS || total > CACHE_BYTES {
            total -= self.windows.pop_front().unwrap().bytes.len();
        }
        self.windows.push_back(window);
    }

    // Read ahead only within the gap, even for a request spanning multiple ranges.
    fn span(&self, read: &Read, epoch: u64) -> usize {
        let mut end = read.entry.item.size;
        let mut span = if read.video_probe || (read.offset == 0 && end <= FIRST as u64) {
            PROBE
        } else {
            FIRST
        };
        for w in &self.windows {
            if w.ino != read.entry.ino || w.epoch != epoch {
                continue;
            }
            if w.start > read.offset {
                end = end.min(w.start);
            } else if !read.video_probe && w.end() == read.offset {
                span = span.max((w.bytes.len() * 4).min(MAX_SPAN));
            }
        }
        (end - read.offset).min(span.max(read.count) as u64) as usize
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

        for _ in 0..WORKERS {
            let queue = pool.queue.clone();
            let shared = pool.shared.clone();
            let drive = drive.clone();
            pool.workers.push(
                thread::Builder::new()
                    .name("onedrive-shared".into())
                    .spawn(move || queue.run(&shared, &*drive, !ttl.is_zero()))?,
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
        req: &fuser::Request,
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
            video_probe: self.shared.cache.upgrade().is_some_and(|cache| {
                cache.video(&entry.path, &entry.item)
                    && crate::fs::reads::range_video(cache.video_downloads, req.pid())
            }),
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
        state.pending.push(Job {
            id: req.request_id(),
            read,
            reply,
        });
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
            state.streaming.remove(&fh);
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
            state.windows.clear();
        }
        self.queue.ready.notify_all();
        self.cancel(|_, _| true, None);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Queue {
    fn run(&self, shared: &Shared, drive: &dyn Drive, buffered: bool) {
        loop {
            let mut state = self.state.lock();
            // One producer per cached inode, including across simultaneous
            // opens. Recheck for a hit after the previous worker publishes.
            let i = loop {
                if state.stopping {
                    return;
                }
                if let Some(i) = state.pending.iter().position(|j| {
                    !state.running.contains_key(&j.read.fh)
                        && (!buffered || !state.running.values().any(|r| r.ino == j.read.entry.ino))
                }) {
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

            let partial = state
                .downloads
                .get(&read.fh)
                .map_or(read.offset != 0, |d| d.coverage.partial(read.offset));
            state.running.insert(
                read.fh,
                Running {
                    ino: read.entry.ino,
                    id,
                    reply: Some(reply),
                },
            );
            drop(state);

            let epoch = shared.read_epoch.load(Ordering::Acquire);
            let result = self.assemble(shared, drive, &read, epoch, buffered, partial);
            let mut state = self.state.lock();
            let running = state.running.remove(&read.fh).unwrap();
            self.ready.notify_one();
            let Some(reply) = running.reply else { continue };
            match result {
                Ok(Response {
                    bytes,
                    fetched,
                    promotion,
                }) => {
                    let current = epoch == shared.read_epoch.load(Ordering::Acquire);
                    // A concurrent invalidation can affect cached fragments.
                    // A fully verified GET may still satisfy its own caller.
                    if !current
                        && !matches!(fetched.as_slice(), [(w, Some(_))] if w.start == read.offset && w.bytes.len() >= read.count)
                    {
                        drop(state);
                        reply.error(Errno::ESTALE);
                        continue;
                    }
                    if buffered {
                        state.record_promotion(&read, current.then_some(epoch), promotion);
                    }
                    for (window, path) in fetched {
                        if let Some(path) = path {
                            let download =
                                state.downloads.entry(read.fh).or_insert_with(|| Download {
                                    path: String::new(),
                                    coverage: DownloadCoverage::default(),
                                });
                            download.path = path;
                            download
                                .coverage
                                .retrieved(window.start, window.bytes.len());
                        }
                        if buffered && current {
                            state.remember(window);
                        }
                    }
                    state.delivered(&read);
                    drop(state);
                    reply.data(&bytes[..read.count]);
                }
                Err(e) => {
                    // A failed alias or file permission check invalidates
                    // ranges at its source. A transient I/O error need not
                    // discard unrelated verified data.
                    drop(state);
                    reply.error(errno(e));
                }
            }
        }
    }

    fn assemble(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        epoch: u64,
        buffered: bool,
        partial: bool,
    ) -> Result<Response> {
        let mut fetched = Vec::new();
        let mut out = Vec::new();
        let cache = shared
            .cache
            .upgrade()
            .filter(|cache| buffered && cache.limit > 0);
        let (mut verified, mut promotion) = self.state.lock().promotion(read, epoch);
        if promotion.needed(read)
            && let Some(cache) = &cache
        {
            if !cache.video(&read.entry.path, &read.entry.item) {
                promotion = Promotion::Done;
            } else if !drive.offline() && !drive.disconnected() {
                match self.video(shared, drive, read, cache, epoch) {
                    Ok(installed) => {
                        verified |= installed;
                        promotion = Promotion::Done;
                    }
                    Err(e)
                        if crate::cache::Cache::allocation_failed(&e)
                            || e.is::<crate::cache::DownloadLimit>() =>
                    {
                        promotion = Promotion::Streaming;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if cache.is_none() {
            promotion = Promotion::Done;
        }
        while out.len() < read.count {
            let part = Read {
                video_probe: read.video_probe,
                fh: read.fh,
                entry: read.entry.clone(),
                offset: read.offset + out.len() as u64,
                count: read.count - out.len(),
            };
            let mut state = self.state.lock();
            let (bytes, index) = if let Some(hit) = state.cached(&part, epoch, 1) {
                drop(state);
                hit
            } else {
                let span = if buffered {
                    state.span(&part, epoch)
                } else {
                    part.count
                };
                drop(state);
                let mut path = None;
                let mut full = None;
                let mut download = |start, bytes: &mut [u8]| {
                    debug_assert_eq!(start, part.offset);
                    (path, full) = self.fetch(shared, drive, &part, bytes, partial)?;
                    verified = true;
                    Ok(())
                };
                let bytes = if let Some(cache) = &cache {
                    cache.shared_extent(
                        &part.entry.key,
                        &part.entry.path,
                        &part.entry.item,
                        part.offset..part.offset + span as u64,
                        download,
                    )?
                } else {
                    let mut bytes = vec![0; span];
                    download(part.offset, &mut bytes)?;
                    bytes
                };
                if !verified {
                    self.check(shared, &part)?;
                    let link = shared.verified(drive, &part.entry)?;
                    self.check(shared, &part)?;
                    drive
                        .verify_shared_file(&link, &part.entry.path, &part.entry.item)
                        .inspect_err(|_| shared.invalidate_access(&part.entry.key))?;
                    self.check(shared, &part)?;
                    verified = true;
                }
                // A CDN can ignore Range for a small file. The verified
                // response then starts at zero even for a tail probe.
                let (start, bytes) = match full {
                    Some(file) => (0, Arc::new(file)),
                    None => (part.offset, Arc::new(bytes)),
                };
                fetched.push((
                    Window {
                        ino: read.entry.ino,
                        epoch,
                        start,
                        bytes: bytes.clone(),
                    },
                    path,
                ));
                (bytes, (part.offset - start) as usize)
            };
            if out.is_empty() && index == 0 && bytes.len() >= read.count {
                return Ok(Response {
                    bytes,
                    fetched,
                    promotion,
                });
            }
            let n = part.count.min(bytes.len() - index);
            out.extend_from_slice(&bytes[index..index + n]);
        }
        Ok(Response {
            bytes: Arc::new(out),
            fetched,
            promotion,
        })
    }

    fn video(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        cache: &crate::cache::Cache,
        epoch: u64,
    ) -> Result<bool> {
        use crate::cache::{Cache, video::Request};
        let entry = &read.entry;
        let key = Cache::shared_key(&entry.key, &entry.path, &entry.item)?;
        let check = || {
            self.check(shared, read)?;
            if shared.read_epoch.load(Ordering::Acquire) != epoch {
                bail!(error(libc::ESTALE));
            }
            Ok(())
        };
        let mut path = None;
        let mut transfer = None;
        let staged = cache.stage_video(&key, &entry.item, &check, |request| {
            let (alias, prepared) = shared.check_aliases(entry, |path, link| {
                drive.prepare_shared_read(path, link, Some(&entry.item), &check)
            })?;
            check()?;
            let relative = format!("{alias}{}", entry.path);
            path = Some(crate::scope::absolute(cache.root(), &relative)?);
            transfer.get_or_insert_with(|| {
                cache
                    .live
                    .start(&relative, false, entry.item.size, 0, false)
            });
            match request {
                Request::Full(file) => {
                    drive.download_shared(prepared, &entry.path, &entry.item, file, &check)
                }
                Request::Gap(pos, bytes) => drive
                    .prepared_shared_range(prepared, &entry.path, &entry.item, pos, bytes, &check)
                    .map(|_| ()),
            }
            .inspect_err(|e| Self::invalidate_denied(shared, entry, e))
        })?;
        let Some((tmp, retrieved)) = staged else {
            return Ok(false);
        };
        check()?;
        cache.install_shared_video(
            &key,
            &path.ok_or_else(|| error(libc::EIO))?,
            &entry.item,
            tmp,
            retrieved,
        )?;
        Ok(true)
    }

    fn invalidate_denied(shared: &Shared, entry: &Entry, e: &anyhow::Error) {
        if e.downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(|code| {
                matches!(
                    code,
                    libc::EACCES | libc::EPERM | libc::ESTALE | libc::ENOENT
                )
            })
        {
            shared.invalidate_access(&entry.key);
        }
    }

    fn check(&self, shared: &Shared, read: &Read) -> Result<()> {
        if self.state.lock().running[&read.fh].reply.is_none() {
            bail!(error(libc::EINTR));
        }
        if !shared.registry.read().current(&read.entry) {
            bail!(error(libc::ESTALE));
        }
        Ok(())
    }

    fn fetch(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        bytes: &mut [u8],
        partial: bool,
    ) -> Result<(Option<String>, Option<Vec<u8>>)> {
        let entry = &read.entry;
        let check = || self.check(shared, read);
        check()?;
        let (alias, prepared) = shared.check_aliases(entry, |path, link| {
            drive.prepare_shared_read(path, link, Some(&entry.item), &check)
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
        let full = drive
            .prepared_shared_range(
                prepared,
                &entry.path,
                &entry.item,
                read.offset,
                bytes,
                &check,
            )
            .inspect_err(|e| Self::invalidate_denied(shared, entry, e))?;
        check()?;
        let absolute = cache
            .as_ref()
            .and_then(|cache| crate::scope::absolute(cache.root(), &path).ok());
        Ok((absolute, full))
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
            video_probe: false,
            fh: FileHandle(1),
            entry,
            offset: 4096,
            count: 4096,
        };
        let mut state = State::default();
        state.windows.push_back(Window {
            ino: read.entry.ino,
            epoch: 0,
            start: 0,
            bytes: Arc::new(vec![0; FIRST]),
        });
        (shared, state, read)
    }

    #[test]
    fn low_space_streams_each_open_until_another_handle_promotes() {
        let (shared, mut state, mut read) = probe();
        for handle in [1, 2] {
            read.fh = FileHandle(handle);
            state.record_promotion(&read, Some(0), Promotion::Streaming);
        }
        for handle in [1, 2, 1, 2] {
            read.fh = FileHandle(handle);
            assert!(state.hit(&read, &shared).is_some());
            assert!(!state.promotion(&read, 0).1.needed(&read));
            let (verified, promotion) = state.promotion(&read, 1);
            assert!(!verified);
            assert!(!promotion.needed(&read));
        }
        read.fh = FileHandle(3);
        assert!(state.hit(&read, &shared).is_none());
        state.record_promotion(&read, Some(0), Promotion::Done);
        assert!(state.streaming.is_empty());
        assert!(state.hit(&read, &shared).is_some());
    }

    #[test]
    fn video_probe_stops_at_the_next_buffered_window() {
        let (_, mut state, mut read) = probe();
        read.video_probe = true;
        state.windows[0].start = read.offset + 2048;
        assert_eq!(state.span(&read, 0), 2048);
        read.offset = state.windows[0].end();
        assert_eq!(state.span(&read, 0), PROBE);
    }

    #[test]
    fn invalidation_during_fallback_get_keeps_only_the_streaming_decision() {
        let (shared, mut state, read) = probe();
        let epoch = shared.read_epoch.fetch_add(1, Ordering::Release);
        let current = epoch == shared.read_epoch.load(Ordering::Acquire);
        state.record_promotion(&read, current.then_some(epoch), Promotion::Streaming);
        let (verified, promotion) = state.promotion(&read, epoch + 1);
        assert!(!verified);
        assert!(!promotion.needed(&read));
        assert!(state.hit(&read, &shared).is_none());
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
    fn buffered_reads_survive_reopen_but_require_fresh_access() {
        let (shared, mut state, mut read) = probe();
        assert_eq!(state.hit(&read, &shared).unwrap().1, 4096);
        read.fh = FileHandle(2);
        read.offset = 0;
        assert_eq!(state.hit(&read, &shared).unwrap().1, 0);
        shared.read_epoch.fetch_add(1, Ordering::Release);
        assert!(state.hit(&read, &shared).is_none());
    }

    #[test]
    fn range_cache_evicts_least_recently_used_bytes() {
        let (shared, mut state, mut read) = probe();
        let bytes = Arc::new(vec![0; MAX_SPAN]);
        for i in 0..CACHE_BYTES / MAX_SPAN {
            state.remember(Window {
                ino: read.entry.ino,
                epoch: 0,
                start: (FIRST + i * MAX_SPAN) as u64,
                bytes: bytes.clone(),
            });
        }
        assert!(state.hit(&read, &shared).is_none());
        read.offset = FIRST as u64;
        assert!(state.hit(&read, &shared).is_some());
        state.remember(Window {
            ino: read.entry.ino,
            epoch: 0,
            start: 0,
            bytes: Arc::new(vec![0; FIRST]),
        });
        assert!(state.hit(&read, &shared).is_some());
        read.offset += MAX_SPAN as u64;
        assert!(state.hit(&read, &shared).is_none());
    }
}
