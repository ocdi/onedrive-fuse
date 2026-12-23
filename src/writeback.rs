//! One background uploader per writable profile. SQLite owns the durable
//! queue; memory only holds debounce deadlines. Stop drains without delaying.
use anyhow::Result;
use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DELAY: Duration = Duration::from_secs(2);

pub(crate) struct WriteBack {
    sender: Option<Sender<String>>,
    worker: Option<JoinHandle<()>>,
}

impl WriteBack {
    pub fn start(upload: impl Fn(&str) -> Result<()> + Send + 'static) -> Result<Self> {
        let (sender, rx) = mpsc::channel::<String>();
        let worker = thread::Builder::new().name("onedrive-upload".into()).spawn(move || {
            let mut deadlines = HashMap::<String, Instant>::new();
            let mut stopping = false;
            loop {
                let next = deadlines.iter().min_by_key(|(_, at)| **at);
                let message = match next {
                    Some((path, at)) if stopping || *at <= Instant::now() => {
                        let path = path.clone();
                        deadlines.remove(&path);
                        if let Err(e) = upload(&path) {
                            event!("write-back failed; check status");
                            eprintln!("Background upload failed for {path:?}: {e:#}. Check status before continuing.");
                        }
                        continue;
                    }
                    Some((_, at)) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                    None if stopping => break,
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                match message {
                    Ok(path) => { deadlines.insert(path, Instant::now() + DELAY); }
                    Err(RecvTimeoutError::Disconnected) => stopping = true,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        })?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
        })
    }

    pub fn schedule(&self, path: &str) -> Result<()> {
        self.sender.as_ref().unwrap().send(path.to_owned())?;
        Ok(())
    }
}

impl Drop for WriteBack {
    fn drop(&mut self) {
        self.sender.take();
        if self.worker.take().unwrap().join().is_err() {
            eprintln!("Background uploader stopped unexpectedly. Check status.");
        }
    }
}
