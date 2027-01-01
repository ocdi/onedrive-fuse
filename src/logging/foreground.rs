//! Attribute waits to the current FUSE callback, including calls deep in
//! the cache. Keep background workers out and log only after locks unwind.
use parking_lot::{Mutex, MutexGuard};
use std::cell::RefCell;
use std::time::{Duration, Instant};

const SLOW: Duration = Duration::from_millis(20);

thread_local! {
    static CURRENT: RefCell<Option<Sample>> = const { RefCell::new(None) };
}

struct Sample {
    operation: &'static str,
    start: Instant,
    names: Option<(String, Option<String>)>,
    waits: Vec<(&'static str, Duration)>,
}

impl Sample {
    fn add(&mut self, name: &'static str, elapsed: Duration) {
        if let Some((_, total)) = self.waits.iter_mut().find(|(key, _)| *key == name) {
            *total += elapsed;
        } else {
            self.waits.push((name, elapsed));
        }
    }

    fn summary(&self, elapsed: Duration) -> Option<String> {
        use std::fmt::Write;
        if elapsed < SLOW {
            return None;
        }
        let mut line = format!(
            "foreground op={} elapsed_ms={}",
            self.operation,
            elapsed.as_millis()
        );
        for (key, time) in &self.waits {
            if time.as_millis() > 0 {
                let _ = write!(line, " {key}_ms={}", time.as_millis());
            }
        }
        if let Some((name, target)) = &self.names {
            let _ = write!(line, " name={name:?}");
            if let Some(target) = target {
                let _ = write!(line, " to={target:?}");
            }
        }
        Some(line)
    }
}

// Capture only the first resolved name. Nested parent probes should
// never overwrite the file that initiated this request.
pub(crate) fn names(path: &str, target: Option<&str>) {
    if !super::LOG.get().is_some_and(|log| log.filenames) {
        return;
    }
    CURRENT.with_borrow_mut(|current| {
        if let Some(sample) = current {
            sample.names.get_or_insert_with(|| {
                let basename = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
                (basename(path), target.map(basename))
            });
        }
    });
}

#[must_use]
pub(crate) struct Request;

pub(crate) fn request(operation: &'static str) -> Option<Request> {
    super::LOG.get()?;
    CURRENT.with_borrow_mut(|current| {
        if current.is_some() {
            return None;
        }
        *current = Some(Sample {
            operation,
            start: Instant::now(),
            names: None,
            waits: Vec::new(),
        });
        Some(Request)
    })
}

impl Drop for Request {
    fn drop(&mut self) {
        if let Some(sample) = CURRENT.take()
            && let Some(line) = sample.summary(sample.start.elapsed())
        {
            super::record(format_args!("{line}"));
        }
    }
}

pub(crate) fn measure<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    if !CURRENT.with_borrow(Option::is_some) {
        return f();
    }
    let start = Instant::now();
    let result = f();
    let elapsed = start.elapsed();
    // Do not allocate for ordinary uncontended acquisitions.
    if elapsed < Duration::from_micros(10) {
        return result;
    }
    CURRENT.with_borrow_mut(|current| {
        if let Some(sample) = current {
            sample.add(name, elapsed);
        }
    });
    result
}

/// Only time acquisition. The caller owns the original parking_lot guard.
pub(crate) struct TimedMutex<T>(&'static str, Mutex<T>);

impl<T> TimedMutex<T> {
    pub(crate) fn new(name: &'static str, value: T) -> Self {
        Self(name, Mutex::new(value))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.lock_with(|| {})
    }

    fn lock_with(&self, started: impl FnOnce()) -> MutexGuard<'_, T> {
        measure(self.0, || {
            started();
            self.1.lock()
        })
    }
}

impl<T> std::ops::Deref for TimedMutex<T> {
    type Target = Mutex<T>;
    fn deref(&self) -> &Self::Target {
        &self.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_filter_fast_requests_and_accumulate_waits() {
        let mut sample = Sample {
            operation: "rename",
            start: Instant::now(),
            waits: Vec::new(),
            names: None,
        };
        sample.add("inode_writer", Duration::from_millis(3));
        sample.add("inode_writer", Duration::from_millis(7));
        sample.add("listing_fetch", Duration::from_millis(10));
        assert!(sample.summary(SLOW - Duration::from_millis(1)).is_none());
        assert_eq!(
            sample.summary(SLOW).unwrap(),
            "foreground op=rename elapsed_ms=20 inode_writer_ms=10 listing_fetch_ms=10"
        );
        sample.names = Some(("a\nb".into(), Some("c\"d".into())));
        assert!(
            sample
                .summary(SLOW)
                .unwrap()
                .ends_with(r#" name="a\nb" to="c\"d""#)
        );
    }

    #[test]
    fn held_mutex_is_attributed_to_waiting_thread_only() {
        let lock = TimedMutex::new("inode_live", ());
        let guard = lock.lock();
        let (ready, waiting) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                CURRENT.set(Some(Sample {
                    operation: "open",
                    start: Instant::now(),
                    names: None,
                    waits: Vec::new(),
                }));
                drop(lock.lock_with(|| ready.send(()).unwrap()));
                CURRENT.take().unwrap()
            });
            waiting.recv().unwrap();
            // The worker is already inside the measured interval.
            std::thread::sleep(SLOW);
            drop(guard);
            let sample = worker.join().unwrap();
            assert!(
                sample
                    .waits
                    .iter()
                    .any(|(key, time)| *key == "inode_live" && *time >= SLOW)
            );
            assert!(CURRENT.take().is_none());
        });
    }
}
