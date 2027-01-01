//! Editing hints control timers and gate the additional OnlyOffice save check.
//! A lock alone never establishes a save or bypasses version checks.
use super::{DELAY, State, WriteBack};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const QUIET: Duration = Duration::from_secs(15);
const LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfficeLock {
    Created,
    Recreated,
    Removed,
}

#[derive(Default)]
struct Office {
    last_save: Option<Instant>,
    closing: Option<Instant>,
    refresh_limit: Option<Instant>,
}

#[derive(Clone, Copy)]
pub(super) struct Pending {
    limit: Instant,
    adaptive: bool,
    due: Instant,
}

#[derive(Default)]
pub(super) struct Saves {
    office: BTreeMap<String, Office>,
    pub(super) pending: BTreeMap<String, Pending>,
}

impl Saves {
    // A reservation can be superseded while waiting for the namespace.
    // Only publication starts a new replacement window for the same lock.
    pub(super) fn uploaded(&mut self, path: &str) {
        if let Some(doc) = document(path)
            && let Some(office) = self.office.get_mut(&doc)
        {
            office.refresh_limit = None;
        }
    }

    // Keep a due save eligible while its worker waits for the inode. A
    // cancelled or retargeted creation explicitly discards this hint.
    pub(super) fn reserved(&mut self, path: &str, when: Instant) {
        if let Some(save) = self.pending.get_mut(path)
            && !office_temp(path)
        {
            save.limit = when;
            save.due = when;
            save.adaptive = false;
        }
    }
}

fn document(lock: &str) -> Option<String> {
    let (dir, name) = lock.rsplit_once('/')?;
    let name = name.strip_prefix(".~lock.")?.strip_suffix('#')?;
    crate::drive::valid_name(name).then(|| format!("{dir}/{name}"))
}

// LibreOffice can close an empty placeholder, reopen it for writing and
// finally rename it over the document. This is a timer hint, never an exclusion.
fn office_temp(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    name.strip_prefix("lu")
        .and_then(|s| s.strip_suffix(".tmp"))
        .is_some_and(|s| {
            s.len() >= 6
                && s.as_bytes()[0].is_ascii_digit()
                && s.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

impl State {
    fn forget_office(&mut self, path: &str, now: Instant) {
        if self.saves.office.is_empty() {
            return;
        }
        let mut docs: Vec<_> = self
            .saves
            .office
            .range(format!("{path}/")..format!("{path}0"))
            .map(|(doc, _)| doc.clone())
            .collect();
        docs.extend(document(path));
        for doc in docs {
            if self.saves.office.remove(&doc).is_some() {
                self.advance_save(&doc, now + DELAY);
            }
        }
    }

    fn office_changed(&mut self, path: &str, change: OfficeLock, now: Instant) {
        let Some(doc) = document(path) else { return };
        if change != OfficeLock::Removed {
            // Bound stale hints from crashes or locks renamed out of view.
            if self.saves.office.len() >= 4096 {
                self.saves
                    .office
                    .retain(|_, o| o.closing.is_none_or(|t| t > now));
                if self.saves.office.len() >= 4096 {
                    return;
                }
            }
            let office = self.saves.office.entry(doc.clone()).or_default();
            // Only batch replacements of a remote lock during a local save.
            // A new lock must still warn other editors promptly.
            if change == OfficeLock::Recreated && office.closing.is_some_and(|until| until > now) {
                office.refresh_limit.get_or_insert(now + LIMIT);
            } else {
                office.refresh_limit = None;
            }
            if let Some(until) = office.closing.take() {
                if until <= now {
                    office.last_save = None;
                } else if let Some(save) = self.saves.pending.get(&doc).copied()
                    && save.adaptive
                    && !self.locks.contains_key(&doc)
                {
                    // Recreated inside the grace period: this was a save,
                    // not a close. Restore the original bounded deadline.
                    self.schedule(doc.clone(), save.due);
                    self.saves.pending.insert(doc, save);
                }
            }
        } else if let Some(office) = self.saves.office.get_mut(&doc) {
            // Calc briefly removes this lock during every atomic save.
            office.closing = Some(now + DELAY);
            if let Some(save) = self.saves.pending.get(&doc).copied()
                && self.advance_save(&doc, now + DELAY)
            {
                self.saves.pending.insert(doc, save);
            }
        }
    }

    fn save_at(&mut self, path: &str, previous: Option<Instant>, now: Instant) {
        if let Some(doc) = document(path) {
            // Unlink schedules the normal short delete timer. Only a durable
            // replacement can supersede it, without changing a 423 retry.
            let refresh = self.saves.office.get(&doc).and_then(|o| o.refresh_limit);
            let when = match refresh {
                Some(limit) if !self.locks.contains_key(path) => limit.min(now + QUIET),
                _ => now + DELAY,
            };
            self.schedule(path.into(), when);
            return;
        }
        // An existing lock timer already schedules the latest journal
        // revision. Neither extend nor shorten the server's delay.
        if self.locks.contains_key(path) {
            if self.deadlines.contains_key(path) || self.running.contains(path) {
                return;
            }
            self.schedule(path.into(), now);
            return;
        }
        let office = self
            .saves
            .office
            .get_mut(path)
            .filter(|o| o.closing.is_none_or(|until| until > now));
        let closing = office.as_ref().and_then(|o| o.closing);
        let last = office.and_then(|o| o.last_save.replace(now)).max(previous);
        let repeated = last.is_some_and(|last| now.saturating_duration_since(last) < LIMIT);
        let old = self.saves.pending.get(path).copied();
        // A temporary file needs the quiet period even on its first close.
        // Keep it out of writer_closed's early flush until the rename.
        let temporary = office_temp(path);
        let adaptive = !temporary && repeated && old.is_none_or(|s| s.adaptive);
        let batch = temporary || adaptive;
        // Subsequent saves share a fixed upper bound even under continuous fsync.
        let limit = old.map_or_else(
            || last.filter(|_| adaptive).unwrap_or(now) + LIMIT,
            |s| s.limit,
        );
        let mut when = limit.min(now + if batch { QUIET } else { DELAY });
        if old.is_some()
            && let Some(existing) = self.deadlines.get(path)
            && (!batch || *existing <= now)
        {
            when = when.min(*existing);
        }
        self.schedule(path.into(), closing.map_or(when, |until| until.min(when)));
        self.saves.pending.insert(
            path.into(),
            Pending {
                limit,
                adaptive,
                due: when,
            },
        );
    }

    fn advance_save(&mut self, path: &str, when: Instant) -> bool {
        if self.saves.pending.contains_key(path)
            && !self.locks.contains_key(path)
            && self.deadlines.get(path).is_some_and(|d| *d > when)
        {
            self.schedule(path.into(), when);
            self.saves.pending.insert(
                path.into(),
                Pending {
                    limit: when,
                    adaptive: false,
                    due: when,
                },
            );
            return true;
        }
        false
    }
}

impl super::Reservation<'_> {
    // An empty placeholder's timer can fire while the editor is filling it.
    // Preserve the original cap so the next close can still precede a rename.
    pub fn defer_writing_temp(&self) -> bool {
        if !office_temp(&self.path) {
            return false;
        }
        let mut state = self.queue.state.lock();
        let now = Instant::now();
        if state.stopping
            || state.locks.contains_key(&self.path)
            || !state
                .saves
                .pending
                .get(&self.path)
                .is_some_and(|s| s.limit > now)
        {
            return false;
        }
        state.save_at(&self.path, None, now);
        true
    }
}

impl WriteBack {
    pub fn office_open(&self, path: &str) -> bool {
        self.queue
            .state
            .lock()
            .saves
            .office
            .get(path)
            .is_some_and(|o| o.closing.is_none())
    }

    pub fn renamed(&self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let mut state = self.queue.state.lock();
        let now = Instant::now();
        state.forget_office(from, now);
        state.forget_office(to, now);
        self.queue.changed.notify_one();
    }

    pub fn office_changed(&self, path: &str, change: OfficeLock) {
        if !self.workers.is_empty() {
            self.queue
                .state
                .lock()
                .office_changed(path, change, Instant::now());
            self.queue.changed.notify_one();
        }
    }

    pub fn save(&self, path: &str, previous: Option<Instant>, deferred: bool) {
        if self.workers.is_empty() {
            return;
        }
        let mut state = self.queue.state.lock();
        let now = Instant::now();
        state.save_at(path, previous, now);
        if deferred {
            if !state.deadlines.contains_key(path) {
                state.schedule(path.into(), now);
            } else {
                state.advance_save(path, now);
            }
        }
        self.queue.changed.notify_one();
    }

    pub fn writer_closed(&self, path: &str) {
        let mut state = self.queue.state.lock();
        if state.saves.pending.get(path).is_some_and(|s| s.adaptive)
            && state
                .saves
                .office
                .get(path)
                .is_none_or(|o| o.closing.is_some_and(|until| until <= Instant::now()))
            && state.advance_save(path, Instant::now())
        {
            self.queue.changed.notify_one();
        }
    }

    pub fn sync_now(&self) -> impl Fn() -> usize + Send + 'static + use<> {
        let queue = self.queue.clone();
        move || {
            let mut count = 0;
            // Snapshot eligible batches before releasing the queue. A new
            // copy must neither displace a save nor inherit its request.
            let saves: Vec<_> = queue
                .state
                .lock()
                .saves
                .pending
                .iter()
                .map(|(path, save)| (path.clone(), save.limit))
                .collect();
            for batch in saves.chunks(64) {
                let mut state = queue.state.lock();
                let now = Instant::now();
                for (path, limit) in batch {
                    if state
                        .saves
                        .pending
                        .get(path)
                        .is_some_and(|s| s.limit == *limit)
                        && state.advance_save(path, now)
                    {
                        count += 1;
                    }
                }
            }
            queue.changed.notify_all();
            count
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_name_and_completed_save_do_not_leak_due_times() {
        let uploads = WriteBack::default();
        let now = Instant::now();
        let path = "/temp";
        uploads.queue.state.lock().save_at(path, None, now - DELAY);
        uploads.forget_lock(path);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        assert!(job.newer_save_waiting());
        drop(job);
        let path = "/doc";
        uploads.queue.state.lock().save_at(path, None, now - DELAY);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        job.uploaded(false);
        uploads
            .queue
            .state
            .lock()
            .save_at(path, Some(now - DELAY), now);
        drop(job);
        assert_eq!(uploads.deadline(path), now + QUIET);
    }

    #[test]
    fn publication_retires_duplicate_before_next_writer_commits() {
        for waiting in [false, true] {
            let uploads = WriteBack::default();
            let now = Instant::now();
            let path = "/doc";
            uploads.queue.state.lock().save_at(path, None, now - DELAY);
            let job = uploads.queue.next(&|| unreachable!()).unwrap();
            uploads
                .queue
                .state
                .lock()
                .save_at(path, Some(now - DELAY), now);
            if waiting {
                assert!(uploads.queue.state.lock().take_due().is_none());
            }
            job.uploaded(false);
            assert!(!uploads.queue.state.lock().deadlines.contains_key(path));
            uploads.queue.state.lock().save_at(path, Some(now), now);
            drop(job);
            assert_eq!(uploads.deadline(path), now + QUIET);
            assert!(uploads.queue.state.lock().take_due().is_none());
        }
    }

    #[test]
    fn reservation_keeps_due_save_eligible_even_if_writer_commits_first() {
        let mut state = State::default();
        let now = Instant::now();
        state.save_at("/doc", None, now - DELAY);
        assert_eq!(state.take_due().as_deref(), Some("/doc"));
        state.save_at("/doc", Some(now - DELAY), now);
        assert!(state.deadlines["/doc"] <= now);
        state.finish("/doc");
        assert_eq!(state.take_due().as_deref(), Some("/doc"));
        state.finish("/doc");
        assert!(state.saves.pending.is_empty());
    }

    #[test]
    fn commit_during_reserved_retry_keeps_exponential_delay() {
        let uploads = WriteBack::default();
        let path = "/locked";
        {
            let mut state = uploads.queue.state.lock();
            state.schedule(path.into(), Instant::now());
            state.locks.insert(path.into(), Duration::from_secs(80));
        }
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        uploads
            .queue
            .state
            .lock()
            .save_at(path, Some(Instant::now()), Instant::now());
        assert!(!job.newer_save_waiting());
        job.retry_locked(Duration::ZERO);
        drop(job);
        assert_eq!(
            uploads.queue.state.lock().locks[path],
            Duration::from_secs(120)
        );
    }

    #[test]
    fn repeated_save_does_not_extend_short_server_retry() {
        let mut state = State::default();
        let now = Instant::now();
        let retry = Duration::from_secs(10);
        state.locks.insert("/doc".into(), retry);
        state.schedule("/doc".into(), now + retry);
        state.save_at("/doc", Some(now), now + DELAY);
        assert_eq!(state.deadlines["/doc"], now + retry);
    }

    #[test]
    fn stale_timer_does_not_expedite_reused_temp_and_rename_forgets_office() {
        let mut state = State::default();
        let now = Instant::now();
        state.schedule("/tmp".into(), now);
        state.save_at("/tmp", None, now);
        assert_eq!(state.deadlines["/tmp"], now + DELAY);
        for path in ["/dir", "/dir/.~lock.doc#"] {
            state.office_changed("/dir/.~lock.doc#", OfficeLock::Created, now);
            state.forget_office(path, now);
            assert!(state.saves.office.is_empty());
        }
    }

    #[test]
    fn writer_saves_have_a_fixed_limit_and_close_advances_only_repeats() {
        let uploads = WriteBack::default();
        let path = "/file";
        let now = Instant::now();
        let mut state = uploads.queue.state.lock();
        state.save_at(path, None, now);
        assert_eq!(state.deadlines[path], now + DELAY);
        state.save_at(path, Some(now), now + Duration::from_secs(1));
        assert_eq!(state.deadlines[path], now + DELAY);
        // Simulate the worker taking the initial save.
        state.saves.pending.remove(path);
        state.timers.clear();
        state.deadlines.clear();
        for sec in (5..60).step_by(5) {
            let at = now + Duration::from_secs(sec);
            state.save_at(path, Some(at - Duration::from_secs(5)), at);
            assert_eq!(state.deadlines[path], (at + QUIET).min(now + LIMIT));
        }
        drop(state);
        uploads.writer_closed(path);
        assert!(uploads.queue.state.lock().deadlines[path] <= Instant::now());
    }

    #[test]
    fn dirty_temp_expiry_preserves_rename_window_and_original_limit() {
        let uploads = WriteBack::default();
        let path = "/lu12345678abc12.tmp";
        let start = Instant::now() - QUIET;
        uploads.queue.state.lock().save_at(path, None, start);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        assert!(job.defer_writing_temp());
        drop(job);
        let close = Instant::now();
        uploads.queue.state.lock().save_at(path, None, close);
        uploads.writer_closed(path);
        assert_eq!(uploads.deadline(path), close + QUIET);
        assert_eq!(
            uploads.queue.state.lock().saves.pending[path].limit,
            start + LIMIT
        );
        assert_eq!(uploads.sync_now()(), 1);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        assert!(!job.defer_writing_temp());
    }

    #[test]
    fn office_temp_waits_across_close_and_reopen_but_can_be_flushed() {
        let uploads = WriteBack::default();
        let path = "/dir/lu12345678abc12.tmp";
        let now = Instant::now();
        for sec in (0..60).step_by(5) {
            let at = now + Duration::from_secs(sec);
            uploads.queue.state.lock().save_at(path, None, at);
            uploads.writer_closed(path);
            assert_eq!(uploads.deadline(path), (at + QUIET).min(now + LIMIT));
        }
        assert_eq!(uploads.sync_now()(), 1);
        assert!(uploads.deadline(path) <= Instant::now());
        let mut state = uploads.queue.state.lock();
        for ordinary in [
            "/dir/temp.tmp",
            "/lunchbox.tmp",
            "/lu123456.odt",
            "/lu123456.tmp/doc",
        ] {
            state.save_at(ordinary, None, now);
            assert_eq!(state.deadlines[ordinary], now + DELAY);
        }
    }

    #[test]
    fn superseded_lock_reservation_keeps_the_original_refresh_limit() {
        let uploads = WriteBack::default();
        let lock = "/.~lock.report.xlsx#";
        let now = Instant::now();
        let start = now - LIMIT;
        let replace = |at| {
            let mut state = uploads.queue.state.lock();
            state.schedule(lock.into(), at + DELAY);
            state.office_changed(lock, OfficeLock::Removed, at);
            state.office_changed(lock, OfficeLock::Recreated, at);
            state.save_at(lock, None, at);
        };
        uploads
            .queue
            .state
            .lock()
            .office_changed(lock, OfficeLock::Created, start);
        replace(start);
        replace(now - DELAY);
        assert_eq!(uploads.deadline(lock), now);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        replace(now);
        assert!(job.superseded());
        drop(job);
        assert_eq!(uploads.deadline(lock), now);
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        job.uploaded(false);
        drop(job);
        replace(now);
        assert_eq!(uploads.deadline(lock), now + QUIET);
    }

    #[test]
    fn ten_lock_replacements_share_a_bounded_timer_and_close_stays_prompt() {
        let mut state = State::default();
        let lock = "/dir/.~lock.report.xlsx#";
        let start = Instant::now();
        state.office_changed(lock, OfficeLock::Created, start);
        state.save_at(lock, None, start);
        assert_eq!(state.deadlines[lock], start + DELAY);

        let first = start + Duration::from_secs(5);
        for i in 0..10 {
            let at = first + Duration::from_secs(6 * i);
            state.schedule(lock.into(), at + DELAY);
            state.office_changed(lock, OfficeLock::Removed, at);
            state.office_changed(lock, OfficeLock::Recreated, at);
            state.save_at(lock, None, at);
            assert_eq!(state.deadlines[lock], (at + QUIET).min(first + LIMIT));
            assert_eq!(state.timers.len(), 1);
            assert!(!state.saves.pending.contains_key(lock));
        }

        let close = first + Duration::from_secs(55);
        state.schedule(lock.into(), close + DELAY);
        state.office_changed(lock, OfficeLock::Removed, close);
        assert_eq!(state.deadlines[lock], close + DELAY);
        // A fresh creation during the grace period has no online lock.
        state.office_changed(lock, OfficeLock::Created, close);
        state.save_at(lock, None, close);
        assert_eq!(state.deadlines[lock], close + DELAY);

        let retry = close + Duration::from_secs(10);
        state.locks.insert(lock.into(), Duration::from_secs(10));
        state.schedule(lock.into(), retry);
        state.office_changed(lock, OfficeLock::Removed, close);
        state.office_changed(lock, OfficeLock::Recreated, close);
        state.save_at(lock, None, close);
        assert_eq!(state.deadlines[lock], retry);
    }

    #[test]
    fn office_lock_grace_distinguishes_atomic_save_and_close() {
        let mut state = State::default();
        let path = "/dir/report.xlsx";
        let lock = "/dir/.~lock.report.xlsx#";
        let now = Instant::now();
        state.office_changed(lock, OfficeLock::Created, now);
        state.save_at(path, None, now - DELAY);
        assert_eq!(state.take_due().as_deref(), Some(path));
        state.finish(path);
        state.save_at(path, None, now);
        assert_eq!(state.deadlines[path], now + QUIET);
        state.office_changed(lock, OfficeLock::Removed, now);
        assert_eq!(state.deadlines[path], now + DELAY);
        state.save_at(path, None, now + Duration::from_millis(500));
        assert_eq!(state.deadlines[path], now + DELAY);
        state.office_changed(lock, OfficeLock::Recreated, now + Duration::from_secs(1));
        assert_eq!(
            state.deadlines[path],
            now + QUIET + Duration::from_millis(500)
        );
        state.office_changed(lock, OfficeLock::Removed, now);
        state.office_changed(lock, OfficeLock::Created, now + DELAY);
        state.save_at(path, None, now + DELAY);
        assert!(state.deadlines[path] <= now + DELAY);
        state.save_at("/other/report.xlsx", None, now);
        assert_eq!(state.deadlines["/other/report.xlsx"], now + DELAY);
    }

    #[test]
    fn sync_now_keeps_locks_pauses_and_unrelated_jobs() {
        let uploads = WriteBack::default();
        let mut state = uploads.queue.state.lock();
        let now = Instant::now();
        state.pause(LIMIT);
        state.schedule_delete("/deleted", now);
        state.locks.insert("/locked".into(), LIMIT);
        state.schedule("/locked".into(), now + LIMIT);
        state.save_at("/locked", None, now);
        state.save_at("/saved", None, now);
        drop(state);
        assert_eq!(uploads.sync_now()(), 1);
        let state = uploads.queue.state.lock();
        assert!(state.paused.is_some());
        assert_eq!(state.deadlines["/locked"], now + LIMIT);
        assert_eq!(state.deadlines["/deleted"], now + DELAY);
        assert!(state.deadlines["/saved"] <= Instant::now());
    }
}
