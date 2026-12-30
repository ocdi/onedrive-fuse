//! Players can reopen a file on another thread immediately after ECANCELED.
//! Suppress that burst without delaying other readers or extending the pause
//! on each retry.
use fuser::INodeNo;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const PAUSE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Recent(Mutex<VecDeque<(Instant, INodeNo, u32)>>);

// FUSE supplies a thread ID. Only consult procfs for a cancellation or a
// possible retry. If unavailable, restrict the pause to the issuing thread.
fn process(tid: u32) -> u32 {
    std::fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Tgid:")?.trim().parse().ok())
        })
        .unwrap_or(tid)
}

impl Recent {
    pub(super) fn blocked(&self, ino: INodeNo, tid: u32) -> bool {
        let mut entries = self.0.lock();
        while entries
            .front()
            .is_some_and(|(at, _, _)| at.elapsed() >= PAUSE)
        {
            entries.pop_front();
        }
        if !entries.iter().any(|&(_, file, _)| file == ino) {
            return false;
        }
        drop(entries);
        let pid = process(tid);
        self.0
            .lock()
            .iter()
            .any(|&(at, file, owner)| file == ino && owner == pid && at.elapsed() < PAUSE)
    }

    pub(super) fn record<T>(&self, ino: INodeNo, tid: u32, result: &anyhow::Result<T>) {
        if result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<std::io::Error>())
            .and_then(std::io::Error::raw_os_error)
            != Some(libc::ECANCELED)
        {
            return;
        }
        let pid = process(tid);
        let mut entries = self.0.lock();
        if entries.len() >= 128 {
            entries.pop_front();
        }
        entries.push_back((Instant::now(), ino, pid));
    }
}

#[test]
fn only_explicit_cancellation_pauses_the_same_process_and_inode() {
    let recent = Recent::default();
    let pid = std::process::id();
    let ino = INodeNo(42);
    let failure = |code| Err::<(), _>(crate::drive::error(code));
    recent.record(ino, pid, &failure(libc::EINTR));
    assert!(!recent.blocked(ino, pid));
    recent.record(ino, pid, &failure(libc::ECANCELED));
    assert!(recent.blocked(ino, pid));
    assert!(!recent.blocked(INodeNo(43), pid));
    assert!(!recent.blocked(ino, u32::MAX));
    recent.0.lock()[0].0 -= PAUSE;
    assert!(!recent.blocked(ino, pid));
}
