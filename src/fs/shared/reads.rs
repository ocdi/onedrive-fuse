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
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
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

fn interrupted_transfer(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    !e.is::<crate::drive::RetryAfter>()
        && (crate::drive::interrupted(e)
            || e.chain().any(|cause| {
                cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::BrokenPipe
                            | ErrorKind::TimedOut
                            | ErrorKind::UnexpectedEof
                    ) || io
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
                        .is_some_and(|e| e.is_decode() || crate::connectivity::transport_failure(e))
                })
            }))
}

struct Read {
    video_probe: bool,
    stage_video: bool,
    fh: FileHandle,
    entry: Arc<Entry>,
    offset: u64,
    count: usize,
    pid: u32,
    paused: bool,
}

struct Job {
    id: RequestId,
    read: Read,
    reply: ReplyData,
}

struct Running {
    entry: Arc<Entry>,
    id: RequestId,
    // Cancellation takes the reply. Keep the handle busy until the worker
    // returns; the kernel may already be reusing the request ID by then.
    reply: Option<ReplyData>,
}

// A parent revision can give the same persistent range key another inode.
fn same_content(a: &Entry, b: &Entry) -> bool {
    a.ino == b.ino
        || (a.key == b.key
            && a.path == b.path
            && a.item.version == b.item.version
            && a.item.size == b.item.size)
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
    epoch: u64,
    attempted_video: bool,
    bytes: Arc<Vec<u8>>,
    fetched: Vec<(Window, Option<String>)>,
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
    verified: HashMap<INodeNo, u64>,
    // Staging and low-space fallback last for this open only. A new
    // handle must check the disk cache again even on a memory hit.
    attempted: HashSet<FileHandle>,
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
        if read.stage_video && !self.attempted.contains(&read.fh) {
            return None;
        }
        self.cached(read, shared.read_epoch(&read.entry.key), read.count)
    }

    fn remember(&mut self, window: Window) {
        if window.bytes.len() > MAX_SPAN {
            return;
        }
        self.windows
            .retain(|w| w.ino != window.ino || w.epoch == window.epoch);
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
    buffered: bool,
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
            buffered: !ttl.is_zero(),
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
        let video = self
            .shared
            .cache
            .upgrade()
            .filter(|cache| self.buffered && cache.video(&entry.path, &entry.item));
        let video_probe = video
            .as_ref()
            .is_some_and(|cache| crate::fs::reads::range_video(cache.video_downloads, req.pid()));
        let read = Read {
            stage_video: video.is_some() && !video_probe,
            video_probe,
            fh,
            entry,
            offset,
            count,
            pid: req.pid(),
            paused: false,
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
            state.attempted.remove(&fh);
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
            // One producer per cached version, including across simultaneous
            // opens. Recheck for a hit after the previous worker publishes.
            let i = loop {
                if state.stopping {
                    return;
                }
                if let Some(i) = state.pending.iter().position(|j| {
                    !state.running.contains_key(&j.read.fh)
                        && (!buffered
                            || !state
                                .running
                                .values()
                                .any(|r| same_content(&r.entry, &j.read.entry)))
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
                    entry: read.entry.clone(),
                    id,
                    reply: Some(reply),
                },
            );
            drop(state);

            let epoch = shared.read_epoch(&read.entry.key);
            let read = Read {
                paused: shared.recent.blocked(read.entry.ino, read.pid),
                ..read
            };
            let result = self.assemble(shared, drive, &read, epoch, buffered, partial);
            if !read.paused {
                shared.recent.record(read.entry.ino, read.pid, &result);
            }
            let mut state = self.state.lock();
            let running = state.running.remove(&read.fh).unwrap();
            self.ready.notify_one();
            let Some(reply) = running.reply else { continue };
            match result {
                Ok(Response {
                    epoch,
                    bytes,
                    fetched,
                    attempted_video,
                }) => {
                    let current = epoch == shared.read_epoch(&read.entry.key);
                    // A concurrent invalidation can affect cached fragments.
                    // A fully verified GET may still satisfy its own caller.
                    if !current
                        && !matches!(fetched.as_slice(), [(w, Some(_))] if w.start == read.offset && w.bytes.len() >= read.count)
                    {
                        drop(state);
                        reply.error(Errno::ESTALE);
                        continue;
                    }
                    if attempted_video {
                        state.attempted.insert(read.fh);
                    }
                    if current && buffered && !fetched.is_empty() {
                        state.verified.insert(read.entry.ino, epoch);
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
        mut epoch: u64,
        buffered: bool,
        partial: bool,
    ) -> Result<Response> {
        let mut fetched = Vec::new();
        let mut out = Vec::new();
        let cache = shared
            .cache
            .upgrade()
            .filter(|cache| buffered && cache.limit > 0);
        let state = self.state.lock();
        let mut verified = state.verified.get(&read.entry.ino) == Some(&epoch);
        let mut attempted_video = false;
        let stage = !read.paused && read.stage_video && !state.attempted.contains(&read.fh);
        drop(state);
        if stage
            && let Some(cache) = &cache
            && !drive.offline()
            && !drive.disconnected()
        {
            attempted_video = true;
            match self.video(shared, drive, read, cache, &mut epoch) {
                Ok(installed) => verified |= installed,
                Err(e)
                    if crate::cache::Cache::allocation_failed(&e)
                        || e.is::<crate::cache::DownloadLimit>() => {}
                Err(e) => {
                    // Preserve the error for this request. After reconnect,
                    // retry with bounded reads instead of restarting the GET.
                    if interrupted_transfer(&e) {
                        let mut state = self.state.lock();
                        if state.running[&read.fh].reply.is_some() {
                            state.attempted.insert(read.fh);
                        }
                    }
                    return Err(e);
                }
            }
        }
        while out.len() < read.count {
            let part = Read {
                video_probe: read.video_probe,
                stage_video: read.stage_video,
                fh: read.fh,
                entry: read.entry.clone(),
                offset: read.offset + out.len() as u64,
                count: read.count - out.len(),
                pid: read.pid,
                paused: read.paused,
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
                    if read.paused {
                        bail!(error(libc::ECANCELED));
                    }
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
                    if read.paused {
                        bail!(error(libc::ECANCELED));
                    }
                    self.verify_cached(shared, drive, &part, &|| self.check(shared, &part))?;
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
                    epoch,
                    bytes,
                    fetched,
                    attempted_video,
                });
            }
            let n = part.count.min(bytes.len() - index);
            out.extend_from_slice(&bytes[index..index + n]);
        }
        Ok(Response {
            epoch,
            attempted_video,
            bytes: Arc::new(out),
            fetched,
        })
    }

    fn verify_cached(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let entry = &read.entry;
        check()?;
        let (_, prepared) = shared.check_aliases(entry, |alias, link| {
            drive.prepare_shared_read(alias, link, None, check)
        })?;
        check()?;
        drive
            .verify_shared_file(&prepared.link, &entry.path, &entry.item, check)
            .inspect_err(|e| shared.invalidate_denied(&entry.key, e))?;
        check()
    }

    fn video(
        &self,
        shared: &Shared,
        drive: &dyn Drive,
        read: &Read,
        cache: &crate::cache::Cache,
        epoch: &mut u64,
    ) -> Result<bool> {
        use crate::cache::{Cache, video::Request};
        let entry = &read.entry;
        let key = Cache::shared_key(&entry.key, &entry.path, &entry.item)?;
        let transfer = std::cell::OnceCell::new();
        let progress = |relative: &str| {
            transfer.get_or_init(|| cache.live.download(relative, entry.item.size))
        };
        let check = || {
            if let Some(download) = transfer.get() {
                download.check()?;
            }
            self.check(shared, read)
        };
        let mut path = None;
        let mut extra_bytes = 0;
        let staged = cache.stage_video(&key, &entry.item, &check, |request| {
            let (alias, prepared) = shared.check_aliases(entry, |path, link| {
                drive.prepare_shared_read(path, link, Some(&entry.item), &check)
            })?;
            check()?;
            let relative = format!("{alias}{}", entry.path);
            path = Some(crate::scope::absolute(cache.root(), &relative)?);
            let progress = progress(&relative);
            match request {
                Request::Full(file) => {
                    drive.download_shared(prepared, &entry.path, &entry.item, file, &check)
                }
                Request::Gap(pos, bytes) => {
                    progress.resume_at(pos);
                    drive
                        .prepared_shared_range(
                            prepared,
                            &entry.path,
                            &entry.item,
                            pos,
                            bytes,
                            &check,
                        )
                        .map(|full| {
                            // stage_video already counts the requested gap.
                            if let Some(full) = full {
                                extra_bytes += full.len().saturating_sub(bytes.len()) as u64;
                            }
                        })
                }
            }
            .inspect_err(|e| shared.invalidate_denied(&entry.key, e))
        });
        let staged = staged.and_then(|staged| {
            check()?;
            // A sibling edit may have invalidated this destination while the
            // transfer was in flight. Recheck the exact file before publishing.
            let current = shared.read_epoch(&entry.key);
            let changed = current != *epoch;
            if changed {
                self.verify_cached(shared, drive, read, &check)?;
                *epoch = current;
            }
            Ok((staged, changed))
        });
        if let Some(download) = transfer.into_inner() {
            download.finish()?;
        }
        let (staged, changed) = staged?;
        let Some((tmp, retrieved)) = staged else {
            return Ok(changed);
        };
        cache.install_shared_video(
            &key,
            &path.ok_or_else(|| error(libc::EIO))?,
            &entry.item,
            tmp,
            retrieved + extra_bytes,
        )?;
        Ok(true)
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
            .inspect_err(|e| shared.invalidate_denied(&entry.key, e))?;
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

    #[test]
    fn only_transport_interruptions_disable_video_staging() {
        for code in [
            libc::EACCES,
            libc::EPERM,
            libc::ESTALE,
            libc::EINTR,
            libc::EAGAIN,
        ] {
            assert!(!interrupted_transfer(&error(code)));
        }
        let throttled =
            error(libc::ENETDOWN).context(crate::drive::RetryAfter(Duration::from_secs(5)));
        assert!(!interrupted_transfer(&throttled));
        assert!(interrupted_transfer(
            &error(libc::ECONNRESET).context("download")
        ));
    }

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
            stage_video: false,
            fh: FileHandle(1),
            entry,
            offset: 4096,
            count: 4096,
            pid: std::process::id(),
            paused: false,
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
    fn video_probe_stops_at_the_next_buffered_window() {
        let (_, mut state, mut read) = probe();
        read.video_probe = true;
        state.windows[0].start = read.offset + 2048;
        assert_eq!(state.span(&read, 0), 2048);
        read.offset = state.windows[0].end();
        assert_eq!(state.span(&read, 0), PROBE);
    }

    #[test]
    fn parent_revision_does_not_create_a_second_range_producer() {
        let (shared, _, read) = probe();
        let entry = &read.entry;
        let reopened = shared.registry.write().register(
            INodeNo(2),
            &entry.key,
            &entry.path,
            None,
            entry.item.clone(),
        );
        assert_ne!(entry.ino, reopened.ino);
        assert!(same_content(entry, &reopened));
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
        shared.invalidate_reads(&read.entry.key);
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
