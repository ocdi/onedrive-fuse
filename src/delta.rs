//! Apply a complete delta round to previously browsed directories. Incomplete
//! or ambiguous changes expire a snapshot for reconciliation via /children.
use crate::{
    boottime as now,
    cache::Cache,
    drive::{Change, DeltaPage, Drive, Listing, RetryAfter, valid_name},
};
use anyhow::{Result, ensure};
use parking_lot::{Condvar, Mutex};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

mod notifications;

#[derive(Default, Clone, Copy, PartialEq)]
enum Connection {
    #[default]
    PollingOnly,
    Connecting,
    Connected,
    Fallback,
    Unsupported,
}

pub(crate) struct Batch {
    changes: HashMap<String, Change>,
    cursor: String,
    reset: bool,
}

impl Batch {
    pub(crate) fn may_invalidate(&self) -> bool {
        self.reset || !self.changes.is_empty()
    }
}

fn collect(
    mut fetch: impl FnMut(Option<&str>) -> Result<DeltaPage>,
    mut cursor: Option<String>,
    wake: &Wake,
) -> Result<Batch> {
    let mut reset = cursor.is_none();
    let mut changes = HashMap::new();
    let mut seen = HashSet::new();
    loop {
        {
            let state = wake.state.lock();
            ensure!(!state.stopping, "Stopping");
            // Discovery can be throttled while a page is in flight. Discard
            // the incomplete batch and retry from the last committed cursor.
            let left = state.throttled_until.saturating_sub(now());
            if !left.is_zero() {
                anyhow::bail!(RetryAfter(left));
            }
        }
        let page = match fetch(cursor.as_deref()) {
            Err(e)
                if !reset
                    && e.downcast_ref::<std::io::Error>()
                        .and_then(|e| e.raw_os_error())
                        == Some(libc::ESTALE) =>
            {
                // The old token expired. Establish a new baseline and discard
                // every cached listing atomically with saving that baseline.
                reset = true;
                cursor = None;
                changes.clear();
                seen.clear();
                continue;
            }
            other => other?,
        };
        for change in page.changes {
            changes.insert(change.id.clone(), change);
        }
        if !page.more {
            return Ok(Batch {
                changes,
                cursor: page.link,
                reset,
            });
        }
        ensure!(seen.insert(page.link.clone()), "Repeated Graph delta page");
        cursor = Some(page.link);
    }
}

// Only patch a complete snapshot, and only if *every* change affecting it
// is unambiguous. Use the original index for identity checks throughout the
// round. A rename, folder or partial row falls back to a full refresh.
fn patch_files(
    cache: &Cache,
    tx: &rusqlite::Transaction<'_>,
    dir: &str,
    changes: &[&Change],
    reused: &mut crate::cache::ReusedCopies,
) -> Result<bool> {
    if changes.is_empty() || changes.iter().any(|c| !c.deleted && c.file.is_none()) {
        return Ok(false);
    }
    let Some(bytes) = tx
        .query_row(
            "SELECT listing FROM directories WHERE path=? AND checked>=0",
            [dir],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let mut listing: Listing = serde_json::from_slice(&bytes)?;
    let mut edits = Vec::new();
    let mut names = HashSet::new();
    for change in changes {
        let existing = tx
            .prepare_cached("SELECT parent,name,folder FROM members WHERE id=?")?
            .query_map([&change.id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let name = match existing.as_slice() {
            [(parent, name, false)]
                if parent == dir && (change.deleted || change.name.as_ref() == Some(name)) =>
            {
                if !listing.get(name).is_some_and(|i| {
                    !i.folder && i.version.as_ref().is_some_and(|v| v.id == change.id)
                }) {
                    return Ok(false);
                }
                name.clone()
            }
            [] if !change.deleted => {
                let Some(name) = change
                    .name
                    .as_ref()
                    .filter(|n| valid_name(n) && !listing.contains_key(*n))
                else {
                    return Ok(false);
                };
                name.clone()
            }
            _ => return Ok(false),
        };
        if !names.insert(name.clone()) {
            return Ok(false);
        }
        if change.deleted {
            listing.remove(&name);
        } else {
            let item = change.file.as_ref().unwrap();
            if item.folder
                || !item
                    .version
                    .as_ref()
                    .is_some_and(|v| v.id == change.id && !v.etag.is_empty())
            {
                return Ok(false);
            }
            listing.insert(name.clone(), item.clone());
        }
        edits.push((name, change));
    }
    cache.reuse_listing(tx, dir, &listing, reused)?;
    // Don't advance the full listing's age on a single member update.
    tx.execute(
        "UPDATE directories SET listing=? WHERE path=?",
        params![serde_json::to_vec(&listing)?, dir],
    )?;
    for (name, change) in edits {
        if change.deleted {
            tx.execute(
                "DELETE FROM members WHERE parent=? AND name=?",
                params![dir, name],
            )?;
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO members VALUES(?,?,?,0)",
                params![dir, name, change.id],
            )?;
        }
    }
    Ok(true)
}

impl Cache {
    fn cursor(&self) -> Result<Option<String>> {
        Ok(self
            .lookup
            .lock()
            .query_row("SELECT link FROM delta", [], |r| r.get(0))
            .optional()?)
    }

    pub(crate) fn apply_delta(&self, root: &str, batch: Batch) -> Result<HashSet<String>> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let mut dirty = HashSet::new();
        let mut edits = HashMap::<String, Vec<&Change>>::new();
        let mut ambiguous = HashSet::new();
        let mut detached = HashSet::new();
        let root_change = batch.changes.get(root);
        let full_refresh = batch.reset || root_change.is_some_and(|c| c.deleted);
        if full_refresh {
            // A lost baseline or loss of the root affects all cached views.
            dirty = tx
                .prepare("SELECT path FROM directories")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        } else {
            // Graph may include the drive root alongside a changed descendant
            // even with deltaExcludeParent. The root has no parent to look up.
            // Refresh its own listing unless complete file edits patch it;
            // still process moves, deletions and edits in this same round.
            if root_change.is_some() {
                dirty.insert("/".to_owned());
            }
            let mut members = tx.prepare("SELECT parent,name,folder FROM members WHERE id=?")?;
            // A directly mounted folder and its ancestors need not appear
            // in a previously browsed listing. Keep tracking them even when
            // this poll runs from a different mount of the same drive.
            let mut roots = tx.prepare("SELECT path FROM folder_roots WHERE id=?")?;
            let mut descendants =
                tx.prepare("SELECT path FROM directories WHERE instr(path, ? || '/')=1")?;
            for change in batch.changes.values() {
                if change.id == root {
                    continue;
                }
                let mut parents = HashSet::new();
                if let Some(id) = &change.parent {
                    if id == root {
                        parents.insert("/".to_owned());
                    }
                    for row in roots.query_map([id], |r| r.get::<_, String>(0))? {
                        parents.insert(row?);
                    }
                    for row in members.query_map([id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })? {
                        let (parent, name) = row?;
                        parents.insert(format!("{}/{name}", parent.trim_end_matches('/')));
                    }
                }
                let mut affected = parents.clone();
                let direct = roots
                    .query_map([&change.id], |r| r.get::<_, String>(0))?
                    .map(|row| {
                        row.map(|path| {
                            let (parent, name) = crate::drive::split(&path);
                            (parent.to_owned(), name.to_owned(), true)
                        })
                    });
                for row in members
                    .query_map([&change.id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                        ))
                    })?
                    .chain(direct)
                {
                    let (parent, name, folder) = row?;
                    if folder {
                        let path = format!("{}/{name}", parent.trim_end_matches('/'));
                        if !parents.contains(&parent) || change.name.as_ref() != Some(&name) {
                            detached.insert(path.clone());
                            for child in
                                descendants.query_map([&path], |r| r.get::<_, String>(0))?
                            {
                                let child = child?;
                                detached.insert(child.clone());
                                dirty.insert(child);
                            }
                        }
                        affected.insert(path);
                    }
                    affected.insert(parent);
                }
                let simple = change.deleted || (parents.len() == 1 && affected == parents);
                for path in affected {
                    dirty.insert(path.clone());
                    if simple {
                        edits.entry(path).or_default().push(change);
                    } else {
                        // Block the entire parent, including other file edits.
                        ambiguous.insert(path);
                    }
                }
            }
        }
        let mut reused = crate::cache::ReusedCopies::default();
        let mut patched = 0;
        for path in &dirty {
            if detached.contains(path) {
                tx.execute("UPDATE directories SET checked=-2 WHERE path=?", [path])?;
                continue;
            }
            if !ambiguous.contains(path)
                && let Some(changes) = edits.get(path)
                && patch_files(self, &tx, path, changes, &mut reused)?
            {
                patched += 1;
                continue;
            }
            tx.execute(
                "UPDATE directories SET checked=-1 WHERE path=? AND checked>=0",
                [path],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO delta VALUES(1,?,unixepoch())",
            params![batch.cursor],
        )?;
        reused.commit(tx, self)?;
        event!(
            "delta complete changes={} invalidated={} reset={} patched={patched} root_changed={} full_refresh={full_refresh}",
            batch.changes.len(),
            dirty.len(),
            batch.reset,
            root_change.is_some()
        );
        Ok(dirty)
    }
}

fn poll_interval(base: Duration, idle: Duration) -> Duration {
    match idle.as_secs() {
        0..30 => (base / 6).max(Duration::from_secs(1)),
        30..120 => (base / 2).max(Duration::from_secs(1)),
        120..300 => base,
        _ => base.saturating_mul(10),
    }
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Checking,
    Waiting(Duration),
    Retry(Duration),
    Unavailable,
}

#[derive(Default)]
struct State {
    disconnected: bool,
    restored: bool,
    connection: Connection,
    pending: bool,
    throttled_until: Duration,
    socket_retry_at: Duration,
    discovering: bool,
    last_request: Option<Duration>,
    stopping: bool,
    last_success: Option<i64>,
    phase: Phase,
}

impl State {
    fn resumed(&mut self, boot_elapsed: Duration, awake_elapsed: Duration) -> bool {
        let resumed = boot_elapsed > awake_elapsed + Duration::from_secs(1);
        self.pending |= resumed;
        resumed
    }

    fn keep_deadline(&self, timed_out: bool, t: Duration) -> bool {
        // A notification may have arrived after timeout but before the lock
        // was reacquired. Never leave it pending behind the idle deadline.
        timed_out && !self.pending && self.throttled_until <= t
    }

    fn schedule(
        &mut self,
        base: Duration,
        finished: Duration,
        retry: Option<Duration>,
        t: Duration,
    ) -> Duration {
        let idle = self.last_request.map_or(Duration::MAX, |last| t - last);
        // Count from the last completed poll, never from the request.
        // Activity can shorten a normal wait but cannot defeat backoff.
        let interval = if let Some(delay) = retry {
            self.phase = Phase::Retry(delay);
            delay
        } else if self.restored {
            // A healthy Graph root can accelerate a normal poll, but it
            // doesn't prove the delta endpoint has recovered.
            Duration::ZERO
        } else {
            let delay = if self.pending {
                Duration::from_secs(1)
            } else if self.connection == Connection::Connected {
                base.saturating_mul(30)
            } else {
                poll_interval(base, idle)
            };
            self.phase = Phase::Waiting(delay);
            delay
        };
        let left = interval.saturating_sub(t - finished);
        let throttle = self.throttled_until.saturating_sub(t);
        if throttle > left {
            self.phase = Phase::Retry(throttle);
        }
        left.max(throttle)
    }
}

#[derive(Default)]
pub(crate) struct Wake {
    state: Mutex<State>,
    changed: Condvar,
}

impl Wake {
    pub(crate) fn report(&self) -> Option<String> {
        let (last, phase, connection) = {
            let state = self.state.lock();
            (state.last_success, state.phase, state.connection)
        };
        let last = last
            .and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
            .and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .unwrap_or_else(|| "never".into());
        let status = match phase {
            Phase::Checking => "checking".into(),
            Phase::Waiting(d) => format!("interval {}s", d.as_secs_f64()),
            Phase::Retry(d) => format!("retry delay {}s", d.as_secs_f64()),
            Phase::Unavailable => return None,
        };
        let mode = match connection {
            Connection::PollingOnly => "polling only",
            Connection::Connecting => "connecting; polling",
            Connection::Connected => "connected",
            Connection::Fallback => "disconnected; polling",
            Connection::Unsupported => "unavailable; polling",
        };
        Some(format!(
            "Delta: last success {last} | {status}\nNotifications: {mode}\n"
        ))
    }

    fn activity(&self) {
        let mut state = self.state.lock();
        let t = now();
        // A burst of reads only needs one wakeup. Keep recording its tail
        // so sustained traffic doesn't age into the idle schedule.
        if state
            .last_request
            .replace(t)
            .is_none_or(|prev| t - prev >= Duration::from_secs(1))
        {
            self.changed.notify_all();
        }
    }

    fn stop(&self) {
        self.state.lock().stopping = true;
        self.changed.notify_all();
    }

    fn wait(&self, base: Duration, finished: Duration, retry: Option<Duration>) -> bool {
        let mut state = self.state.lock();
        if retry.is_none() {
            // After a shared throttle, give delta a complete successful round
            // before discovery may try again.
            state.throttled_until = Duration::ZERO;
            state.last_success = Some(time::OffsetDateTime::now_utc().unix_timestamp());
        }
        let mut left = state.schedule(base, finished, retry, now());
        self.changed.notify_all();
        while !state.stopping {
            if state.disconnected {
                self.changed.wait(&mut state);
                continue;
            }
            if state.restored {
                left = state.schedule(base, finished, retry, now());
                state.restored = false;
            }
            if left.is_zero() {
                state.phase = Phase::Checking;
                if state.discovering {
                    self.changed.wait(&mut state);
                    left = state.throttled_until.saturating_sub(now());
                    continue;
                }
                state.pending = false;
                return true;
            }
            // Condvar timeouts exclude suspend. Recheck the boot clock on resume.
            let before = now();
            let started = std::time::Instant::now();
            let timeout = self
                .changed
                .wait_for(&mut state, left.min(Duration::from_secs(5)));
            let t = now();
            if !state.resumed(t - before, started.elapsed())
                && state.keep_deadline(timeout.timed_out(), t)
            {
                // Heartbeat wakeups must not move an adaptive deadline into
                // the next inactivity tier before the scheduled check runs.
                left = left.saturating_sub(t - before);
                continue;
            }
            left = state.schedule(base, finished, retry, t);
        }
        false
    }
}

pub(crate) struct Worker {
    pub(crate) wake: Arc<Wake>,
    worker: Option<JoinHandle<()>>,
    healthy: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(
        drive: Arc<dyn Drive>,
        cache: Arc<Cache>,
        interval: Duration,
        polling_only: bool,
        mut apply: impl FnMut(&str, Batch) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let wake = Arc::new(Wake::default());
        let signal = wake.clone();
        let last = cache
            .lookup
            .lock()
            .query_row("SELECT checked FROM delta", [], |row| row.get(0))
            .optional()?;
        {
            let mut state = wake.state.lock();
            state.last_success = last;
            if !polling_only {
                state.connection = Connection::Connecting;
            }
        }
        let healthy = Arc::new(AtomicBool::new(last.is_some()));
        if let Some(link) = drive.connectivity() {
            let worker = Arc::downgrade(&wake);
            let valid = healthy.clone();
            link.subscribe(move |down| {
                if let Some(wake) = worker.upgrade() {
                    let mut state = wake.state.lock();
                    state.disconnected = down;
                    state.restored = !down;
                    valid.store(false, Ordering::Release);
                    wake.changed.notify_all();
                }
            });
        }
        let active = healthy.clone();
        let worker = thread::Builder::new()
            .name("onedrive-delta".into())
            .spawn(move || {
                let mut root = None;
                let mut backoff = Duration::ZERO;
                let mut listener = None;
                let mut start_listener = !polling_only;
                loop {
                    let before = now();
                    let started = std::time::Instant::now();
                    let result = (|| -> Result<bool> {
                        if root.is_none() {
                            root = drive.delta_root()?;
                        }
                        let Some(root) = &root else {
                            return Ok(false);
                        };
                        let batch =
                            collect(|link| drive.delta_page(link), cache.cursor()?, &signal)?;
                        apply(root, batch)?;
                        Ok(true)
                    })();
                    // A response fetched before suspend may be applied on
                    // resume even if the socket is unavailable.
                    signal
                        .state
                        .lock()
                        .resumed(now() - before, started.elapsed());
                    if matches!(result, Ok(false)) {
                        signal.state.lock().phase = Phase::Unavailable;
                        return;
                    }
                    active.store(result.is_ok(), Ordering::Release);
                    if result.is_ok() && start_listener {
                        start_listener = false;
                        listener = notifications::start(drive.clone(), signal.clone());
                    }
                    let retry = if let Err(err) = result {
                        backoff = backoff
                            .saturating_mul(2)
                            .min(Duration::from_secs(300))
                            .max(interval)
                            .max(Duration::from_secs(30));
                        let mut delay = backoff;
                        if let Some(r) = err.downcast_ref::<RetryAfter>() {
                            signal.throttle(r.0);
                            delay = delay.max(r.0);
                        }
                        event!(
                            "delta poll failed; falling back to metadata TTL retry_s={}",
                            delay.as_secs()
                        );
                        Some(delay)
                    } else {
                        backoff = Duration::ZERO;
                        None
                    };
                    if !signal.wait(interval, now(), retry) {
                        if let Some(listener) = listener {
                            listener.finish();
                        }
                        return;
                    }
                }
            })?;
        Ok(Self {
            wake,
            worker: Some(worker),
            healthy,
        })
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    pub fn activity(&self) {
        self.wake.activity();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.wake.stop();
        if self.worker.take().unwrap().join().is_err() {
            event!("delta worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Local, error};
    use std::fs;

    #[test]
    fn status_reports_the_actual_wait_and_preserves_the_last_success_on_failure() {
        let secs = Duration::from_secs;
        let wake = Wake::default();
        assert_eq!(
            wake.report().unwrap(),
            "Delta: last success never | checking\nNotifications: polling only\n"
        );
        {
            let mut state = wake.state.lock();
            state.last_success = Some(1);
            state.schedule(secs(30), secs(100), None, secs(100));
        }
        assert_eq!(
            wake.report().unwrap(),
            "Delta: last success 1970-01-01T00:00:01Z | interval 300s\nNotifications: polling only\n"
        );
        {
            let mut state = wake.state.lock();
            assert_eq!(state.last_request, None);
            state.last_request = Some(secs(110));
            state.schedule(secs(30), secs(110), None, secs(110));
        }
        assert!(wake.report().unwrap().contains("interval 5s\n"));
        wake.state
            .lock()
            .schedule(secs(30), secs(120), Some(secs(600)), secs(120));
        assert_eq!(
            wake.report().unwrap(),
            "Delta: last success 1970-01-01T00:00:01Z | retry delay 600s\nNotifications: polling only\n"
        );
        wake.state.lock().phase = Phase::Unavailable;
        assert!(wake.report().is_none());
    }

    #[test]
    fn adaptive_intervals_follow_fuse_inactivity() {
        let secs = Duration::from_secs;
        for (idle, wait) in [
            (0, 5),
            (29, 5),
            (30, 15),
            (119, 15),
            (120, 30),
            (299, 30),
            (300, 300),
        ] {
            assert_eq!(poll_interval(secs(30), secs(idle)), secs(wait));
        }
        assert_eq!(poll_interval(secs(60), secs(0)), secs(10));
        assert_eq!(poll_interval(secs(60), secs(300)), secs(600));
        assert_eq!(poll_interval(secs(1), secs(0)), secs(1));
        assert_eq!(poll_interval(Duration::MAX, secs(300)), Duration::MAX);
    }

    #[test]
    fn activity_advances_poll_without_restarting_timer_or_bypassing_backoff() {
        let secs = Duration::from_secs;
        let mut state = State::default();
        let base = secs(30);
        let finished = secs(100);
        assert_eq!(state.schedule(base, finished, None, secs(102)), secs(298));
        for t in 102..105 {
            state.last_request = Some(secs(t));
            assert_eq!(state.schedule(base, finished, None, secs(t)), secs(105 - t));
        }
        assert_eq!(state.schedule(base, finished, None, secs(105)), secs(0));
        // Activity during a long poll must not queue a second immediate poll.
        assert_eq!(state.schedule(base, secs(112), None, secs(112)), secs(5));
        state.last_request = Some(secs(150));
        assert_eq!(
            state.schedule(base, finished, Some(secs(180)), secs(150)),
            secs(130)
        );
        state.restored = true;
        assert_eq!(
            state.schedule(base, finished, Some(secs(180)), secs(150)),
            secs(130)
        );
        assert_eq!(state.schedule(base, secs(150), None, secs(150)), secs(0));
    }

    #[test]
    fn resumed_activity_wakes_stale_poll_and_stop_interrupts_idle_wait() {
        let secs = Duration::from_secs;
        let wake = Wake::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let finished = now().saturating_sub(secs(10));
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                tx.send(wake.wait(secs(30), finished, None)).unwrap();
                wake.wait(secs(30), now(), None)
            });
            assert!(rx.recv_timeout(Duration::from_millis(20)).is_err());
            wake.activity();
            let polled = rx.recv_timeout(secs(2));
            wake.stop();
            assert!(polled.unwrap());
            assert!(!worker.join().unwrap());
        });
    }

    #[test]
    fn pending_at_timeout_replaces_the_idle_deadline() {
        let secs = Duration::from_secs;
        let mut state = State {
            connection: Connection::Connected,
            ..State::default()
        };
        assert!(state.keep_deadline(true, secs(5)));
        state.pending = true;
        assert!(!state.keep_deadline(true, secs(5)));
        assert_eq!(
            state.schedule(secs(30), secs(0), None, secs(5)),
            Duration::ZERO
        );
    }

    #[test]
    fn resume_catches_up_without_overriding_throttling() {
        let secs = Duration::from_secs;
        let mut state = State {
            connection: Connection::Connected,
            ..State::default()
        };
        assert!(!state.resumed(secs(5), secs(5)));
        assert_eq!(state.schedule(secs(30), secs(0), None, secs(5)), secs(895));
        assert!(state.resumed(secs(120), secs(5)));
        assert_eq!(state.schedule(secs(30), secs(0), None, secs(125)), secs(0));
        state.throttled_until = secs(600);
        assert_eq!(
            state.schedule(secs(30), secs(0), None, secs(125)),
            secs(475)
        );
    }

    #[test]
    fn discovery_throttle_stops_a_partial_delta_round() {
        let wake = Wake::default();
        let result = collect(
            |link| {
                assert_eq!(link, Some("old"));
                wake.throttle(Duration::from_secs(600));
                Ok(page("a", None, true))
            },
            Some("old".into()),
            &wake,
        );
        assert!(result.err().unwrap().is::<RetryAfter>());
    }

    fn page(id: &str, parent: Option<&str>, more: bool) -> DeltaPage {
        DeltaPage {
            changes: vec![Change {
                id: id.into(),
                deleted: parent.is_none(),
                file: None,
                name: None,
                parent: parent.map(String::from),
            }],
            link: if more { "next" } else { "done" }.into(),
            more,
        }
    }

    fn root_update() -> Change {
        Change {
            id: "root".into(),
            parent: None,
            name: Some("root".into()),
            deleted: false,
            file: None,
        }
    }

    #[test]
    fn root_notification_preserves_unrelated_listings_and_processes_folder_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        for dir in ["changed/sub", "unrelated/sub"] {
            fs::create_dir_all(drive.0.join(dir))?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&drive)?;
        let paths = [
            "/",
            "/changed",
            "/changed/sub",
            "/unrelated",
            "/unrelated/sub",
        ];
        for path in paths {
            cache.store_directory(path, &drive.list(path)?)?;
        }
        let apply = |other: Option<Change>, reset| {
            cache.apply_delta(
                "root",
                Batch {
                    changes: std::iter::once(root_update())
                        .chain(other)
                        .map(|c| (c.id.clone(), c))
                        .collect(),
                    cursor: "next".into(),
                    reset,
                },
            )
        };
        let original = cache.snapshot("/unrelated/sub")?;
        assert_eq!(apply(None, false)?, HashSet::from(["/".into()]));
        assert!(cache.needs_refresh("/")?);
        assert!(!cache.needs_refresh("/changed")?);
        let root = drive.list("/")?;
        let id = &root["changed"].version.as_ref().unwrap().id;
        let mut changed = page(id, Some("root"), false).changes.remove(0);
        changed.name = Some("changed".into());
        cache.store_directory("/", &root)?;
        assert_eq!(
            apply(Some(changed), false)?,
            HashSet::from(["/".into(), "/changed".into()])
        );
        assert!(cache.needs_refresh("/changed")?);
        assert!(!cache.needs_refresh("/changed/sub")?);
        assert!(!cache.needs_refresh("/unrelated")?);
        assert_eq!(cache.snapshot("/unrelated/sub")?, original);
        // A deletion co-reported with the root must detach the old tree,
        // not merely leave an expired view available to offline readers.
        let deleted = page(id, None, false).changes.remove(0);
        assert_eq!(
            apply(Some(deleted), false)?,
            HashSet::from(["/".into(), "/changed".into(), "/changed/sub".into()])
        );
        assert!(cache.browse_snapshot("/changed/sub")?.is_none());
        assert_eq!(cache.snapshot("/unrelated/sub")?, original);
        assert_eq!(apply(None, true)?.len(), paths.len());
        assert!(cache.needs_refresh("/unrelated/sub")?);
        assert!(cache.browse_snapshot("/changed/sub")?.is_none());
        Ok(())
    }

    #[test]
    fn metadata_delta_keeps_an_uploaded_file_but_never_rebases_an_edit() -> Result<()> {
        use crate::drive::FileContent;
        use std::io::Write;
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 10_000)?;
        cache.bind(&drive)?;
        cache.store_directory("/", &drive.list("/")?)?;
        let mut file = cache.acquire(&drive, "/clip", None, true, true)?;
        file.write_all(b"video")?;
        cache.enqueue("/clip", &file, None)?;
        drop(file);
        cache.release("/clip")?;
        fs::write(drive.0.join("clip"), b"video")?;
        let mut item = drive.list("/")?.remove("clip").unwrap();
        item.content = Some(Box::new(FileContent {
            tag: Some("content".into()),
            sha1: None,
            quick_xor: None,
        }));
        cache.commit_upload("/clip", &item)?;
        let apply = |item: &crate::drive::Item| {
            let id = item.version.as_ref().unwrap().id.clone();
            let mut change = page(&id, Some("root"), false).changes.remove(0);
            change.name = Some("clip".into());
            change.file = Some(item.clone());
            cache.apply_delta(
                "root",
                Batch {
                    changes: HashMap::from([(id, change)]),
                    cursor: "next".into(),
                    reset: false,
                },
            )
        };
        item.version.as_mut().unwrap().etag = "metadata".into();
        item.modified = std::time::UNIX_EPOCH + Duration::from_secs(1234567890);
        apply(&item)?;
        assert_eq!(Some(cache.cached_version("/clip")?), item.version);
        let file = cache.cached("/clip", Some(&item), true)?.unwrap();
        let base = item.version.clone();
        let modified = file.metadata()?.modified()?;
        assert_eq!(modified, item.modified);
        item.modified += Duration::from_secs(60);
        item.version.as_mut().unwrap().etag = "while-open".into();
        apply(&item)?;
        assert_eq!(Some(cache.cached_version("/clip")?), base);
        assert_eq!(file.metadata()?.modified()?, modified);
        cache.start_edit("/clip")?;
        cache.enqueue("/clip", &file, None)?;
        cache.release("/clip")?;
        item.version.as_mut().unwrap().etag = "after-edit".into();
        apply(&item)?;
        assert_eq!(cache.queued("/clip")?.unwrap().version, base);
        Ok(())
    }

    #[test]
    fn complete_file_changes_patch_together_and_partial_rounds_expire() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        for name in ["old", "edit"] {
            fs::write(drive.0.join(name), "v1")?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let before = drive.list("/")?;
        cache.store_directory("/", &before)?;
        let stamp = cache.snapshot("/")?.unwrap().0;
        fs::write(drive.0.join("edit"), "new contents")?;
        fs::write(drive.0.join("add"), "created")?;
        fs::remove_file(drive.0.join("old"))?;
        let after = drive.list("/")?;
        let change = |name: &str| {
            let item = after.get(name).or_else(|| before.get(name)).unwrap();
            let mut change = page(&item.version.as_ref().unwrap().id, Some("root"), false)
                .changes
                .remove(0);
            change.name = Some(name.into());
            change.file = after.get(name).cloned();
            change.deleted = change.file.is_none();
            change
        };
        let apply = |rows: Vec<Change>| {
            cache.apply_delta(
                "root",
                Batch {
                    changes: rows.into_iter().map(|c| (c.id.clone(), c)).collect(),
                    cursor: "next".into(),
                    reset: false,
                },
            )
        };
        assert!(apply(vec![change("edit"), change("old"), change("add")])?.contains("/"));
        assert!(apply(vec![root_update(), change("edit")])?.contains("/"));
        assert_eq!(cache.snapshot("/")?.unwrap().0, stamp);
        assert_eq!(cache.directory("/", Duration::MAX)?.unwrap().1, after);
        assert_eq!(
            cache.db.lock().query_row(
                "SELECT count(*) FROM members WHERE name IN ('add','edit')",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            2
        );
        let mut partial = change("add");
        partial.file = None;
        let mut edit = change("edit");
        edit.file.as_mut().unwrap().size += 1;
        apply(vec![partial, edit])?;
        assert_eq!(cache.snapshot("/")?.unwrap().0, -1);
        assert_eq!(cache.directory("/", Duration::MAX)?.unwrap().1, after);
        apply(vec![change("edit")])?;
        assert_eq!(cache.snapshot("/")?.unwrap().0, -1);
        Ok(())
    }

    #[test]
    fn paged_changes_invalidate_both_parents_and_keep_unsynced_data() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        for folder in ["a/sub", "b", "untouched"] {
            fs::create_dir_all(drive.0.join(folder))?;
        }
        fs::write(drive.0.join("a/note"), "text")?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        for path in ["/", "/a", "/a/sub", "/b", "/untouched"] {
            cache.store_directory(path, &drive.list(path)?)?;
        }
        let file = cache.acquire(&drive, "/a/new", None, false, true)?;
        cache.enqueue("/a/new", &file, None)?;
        cache.queue_folder("/a/copy")?;
        let folders = drive.list("/")?;
        let children = drive.list("/a")?;
        let id = &children["note"].version.as_ref().unwrap().id;
        let wake = Wake::default();
        let batch = collect(
            |link| match link {
                Some("start") => Ok(page(id, Some("root"), true)),
                Some("next") => Ok(page(
                    id,
                    Some(&folders["b"].version.as_ref().unwrap().id),
                    false,
                )),
                _ => unreachable!(),
            },
            Some("start".into()),
            &wake,
        )?;
        assert_eq!(
            cache.apply_delta("root", batch)?,
            HashSet::from(["/a".into(), "/b".into()])
        );
        let deleted = collect(
            |_| {
                Ok(page(
                    &folders["a"].version.as_ref().unwrap().id,
                    None,
                    false,
                ))
            },
            cache.cursor()?,
            &wake,
        )?;
        let dirty = cache.apply_delta("root", deleted)?;
        assert!(dirty.contains("/a/sub") && dirty.contains("/"));
        assert!(cache.directory("/a/sub", Duration::MAX)?.is_none());
        assert!(cache.directory("/untouched", Duration::MAX)?.is_some());
        assert!(cache.queued("/a/new")?.is_some());
        assert!(cache.unsynced("/a/copy")?.unwrap().folder);
        drop(cache);
        assert_eq!(Cache::open(&state, 0)?.cursor()?.as_deref(), Some("done"));
        Ok(())
    }

    #[test]
    fn folder_binding_ignores_unrelated_items_and_expires_on_root_deletion() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        for path in ["/", "/sub"] {
            cache.store_directory(path, &Default::default())?;
        }
        let wake = Wake::default();
        let other = collect(
            |_| Ok(page("elsewhere", Some("drive-root"), false)),
            Some("start".into()),
            &wake,
        )?;
        assert!(cache.apply_delta("mounted-folder", other)?.is_empty());
        assert!(cache.directory("/", Duration::from_secs(3600))?.is_some());
        let deleted = collect(
            |_| Ok(page("mounted-folder", None, false)),
            cache.cursor()?,
            &wake,
        )?;
        assert_eq!(cache.apply_delta("mounted-folder", deleted)?.len(), 2);
        assert!(
            cache
                .directory("/sub", Duration::from_secs(3600))?
                .is_none()
        );
        assert!(cache.directory("/sub", Duration::MAX)?.is_some());
        Ok(())
    }

    #[test]
    fn drive_cursor_covers_directly_mounted_folders_and_unmounted_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        for path in ["/", "/A/B", "/A/B/sub", "/Other"] {
            cache.store_directory(path, &Default::default())?;
        }
        cache.db.lock().execute_batch(
            "INSERT INTO folder_roots VALUES('/A','a'),('/A/B','b'),('/Other','other')",
        )?;
        let wake = Wake::default();
        let changed = collect(
            |_| Ok(page("new", Some("b"), false)),
            Some("cursor".into()),
            &wake,
        )?;
        assert_eq!(
            cache.apply_delta("root", changed)?,
            HashSet::from(["/A/B".into()])
        );
        let other = collect(
            |_| Ok(page("new2", Some("other"), false)),
            cache.cursor()?,
            &wake,
        )?;
        assert_eq!(
            cache.apply_delta("root", other)?,
            HashSet::from(["/Other".into()])
        );
        let deleted = collect(|_| Ok(page("a", None, false)), cache.cursor()?, &wake)?;
        let dirty = cache.apply_delta("root", deleted)?;
        assert!(dirty.contains("/A/B/sub") && dirty.contains("/") && !dirty.contains("/Other"));
        Ok(())
    }

    #[test]
    fn interrupted_pages_and_expired_cursors() -> Result<()> {
        let wake = Wake::default();
        assert!(collect(|_| Ok(page("a", None, true)), Some("old".into()), &wake).is_err());
        let reset = collect(
            |link| {
                if link.is_some() {
                    Err(error(libc::ESTALE))
                } else {
                    Ok(page("a", None, false))
                }
            },
            Some("old".into()),
            &wake,
        )?;
        assert!(reset.reset);
        wake.stop();
        assert!(collect(|_| panic!(), None, &wake).is_err());
        Ok(())
    }
}
