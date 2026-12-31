//! One reachability decision per mounted drive, shared by Graph, SharePoint
//! and signed transfers. NetworkManager is a hint, never proof of recovery.
use crate::drive::{Drive, RetryAfter};
use dbus::{
    Message,
    arg::Variant,
    blocking::{BlockingSender, Connection},
    message::MatchRule,
};
use parking_lot::{Condvar, Mutex};
use std::{
    io,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MIN: Duration = Duration::from_secs(2);
const MAX: Duration = Duration::from_secs(60);

#[derive(Default)]
struct State {
    manager: Option<bool>,
    generation: u64,
    next: Option<Instant>,
    throttle: Duration,
    identity_throttle: Duration,
    backoff: Duration,
    listeners: Vec<Box<dyn Fn(bool) + Send>>,
}

#[derive(Default)]
pub struct Connectivity {
    enabled: AtomicBool,
    down: AtomicBool,
    probe: Mutex<()>,
    state: Mutex<State>,
    changed: Condvar,
}

impl Connectivity {
    #[cfg(test)]
    pub(crate) fn enable_for_test(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    pub(crate) fn disconnected(&self) -> bool {
        self.down.load(Ordering::Acquire)
    }

    // Listeners only wake local workers. They must not call back into the
    // monitor or hold a strong reference to the drive.
    pub(crate) fn subscribe(&self, listener: impl Fn(bool) + Send + 'static) {
        let mut state = self.state.lock();
        if self.disconnected() {
            listener(true);
        }
        state.listeners.push(Box::new(listener));
    }

    fn publish(&self, state: &State, down: bool) {
        if self.down.swap(down, Ordering::AcqRel) != down {
            crate::activity::network(!down);
            for notify in &state.listeners {
                notify(down);
            }
        }
        self.changed.notify_one();
    }

    pub(crate) fn failed(&self, error: &reqwest::Error) {
        if !self.enabled.load(Ordering::Acquire) || !transport_failure(error) {
            return;
        }
        let mut state = self.state.lock();
        // A burst of failed requests must not keep pushing out the probe.
        if !self.disconnected() {
            state.generation += 1;
            state.backoff = MIN;
            state.next = Some(Instant::now() + MIN);
            self.publish(&state, true);
        }
    }

    // Both resource tokens are renewed under the same Auth lock. Keep the
    // identity service's deadline even if the next caller is a reconnect probe.
    pub(crate) fn renew<T>(
        &self,
        exchange: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let remaining = self
            .state
            .lock()
            .identity_throttle
            .saturating_sub(crate::boottime());
        if !remaining.is_zero() {
            return Err(anyhow::anyhow!(RetryAfter(remaining))
                .context(crate::auth_status::Issue::Temporary));
        }
        let result = exchange();
        if let Err(err) = &result
            && let Some(after) = err.downcast_ref::<RetryAfter>()
        {
            let mut state = self.state.lock();
            state.identity_throttle = crate::boottime().saturating_add(after.0);
            state.throttle = state.throttle.max(state.identity_throttle);
        }
        result
    }

    pub(crate) fn manager(&self, online: Option<bool>) {
        let mut state = self.state.lock();
        if state.manager == online {
            return;
        }
        state.manager = online;
        state.generation += 1;
        if online == Some(false) {
            // An unmanaged interface may still work. Periodically verify
            // even if the manager stays disconnected or loses a signal.
            // Use awake time: a long suspend must not immediately trigger
            // a token exchange before the interface has reconnected.
            state.next = Some(Instant::now() + MAX);
            self.publish(&state, true);
        } else if self.disconnected() {
            state.next = None;
            state.backoff = Duration::ZERO;
            self.changed.notify_one();
        }
    }

    // Both the write queue and the link monitor check the same Graph root.
    // Serialize them and share the server deadline across link transitions.
    pub(crate) fn probe(
        &self,
        generation: Option<u64>,
        check: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let _probe = self.probe.lock();
        {
            let state = self.state.lock();
            let remaining = state.throttle.saturating_sub(crate::boottime());
            if !remaining.is_zero() {
                return Err(anyhow::anyhow!(RetryAfter(remaining)));
            }
            if generation.is_some_and(|g| g != state.generation)
                || generation.is_none() && self.disconnected()
            {
                return Err(crate::drive::error(libc::ENETDOWN));
            }
        }
        let result = check();
        if let Err(err) = &result
            && let Some(delay) = err.downcast_ref::<RetryAfter>()
        {
            let mut state = self.state.lock();
            state.throttle = state
                .throttle
                .max(crate::boottime().saturating_add(delay.0));
        }
        result
    }

    fn complete(&self, generation: u64, result: anyhow::Result<()>) {
        let mut state = self.state.lock();
        if generation != state.generation {
            return;
        }
        if result.is_ok() {
            self.publish(&state, false);
        } else {
            state.backoff = (state.backoff * 2).clamp(MIN, MAX);
            state.next = Some(
                Instant::now()
                    + if state.manager == Some(false) {
                        MAX
                    } else {
                        state.backoff
                    },
            );
        }
    }

    fn run(&self, drive: Weak<dyn Drive>) {
        let mut state = self.state.lock();
        while drive.strong_count() != 0 {
            let delay = state
                .next
                .map_or(Duration::ZERO, |due| {
                    due.saturating_duration_since(Instant::now())
                })
                .max(state.throttle.saturating_sub(crate::boottime()));
            if !self.disconnected() || !delay.is_zero() {
                let wait = if self.disconnected() { delay } else { MAX };
                self.changed
                    .wait_for(&mut state, wait.min(Duration::from_secs(5)));
                continue;
            }
            let generation = state.generation;
            drop(state);
            let Some(target) = drive.upgrade() else {
                return;
            };
            let result = self.probe(Some(generation), || target.probe_connection());
            drop(target);
            self.complete(generation, result);
            state = self.state.lock();
        }
    }

    pub(crate) fn start_probes(self: &Arc<Self>, drive: Weak<dyn Drive>) -> std::io::Result<()> {
        if self.enabled.swap(true, Ordering::AcqRel) {
            return Err(std::io::Error::other(
                "Connectivity monitor already started",
            ));
        }
        let link = self.clone();
        #[cfg(test)]
        let loopback = crate::graph::LOOPBACK.get();
        thread::Builder::new()
            .name("onedrive-link".into())
            .spawn(move || {
                #[cfg(test)]
                crate::graph::LOOPBACK.set(loopback);
                link.run(drive)
            })?;
        Ok(())
    }

    pub(crate) fn watch_manager(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        // A missing system bus or NetworkManager is normal on servers.
        let _ = thread::Builder::new()
            .name("onedrive-nm".into())
            .spawn(move || {
                if Connection::new_system()
                    .and_then(|bus| watch(&weak, bus))
                    .is_err()
                    && let Some(link) = weak.upgrade()
                {
                    link.manager(None);
                }
            });
    }
}

pub(crate) fn transport_failure(error: &reqwest::Error) -> bool {
    if error.is_connect() || error.is_timeout() || error.is_request() || error.is_body() {
        return true;
    }
    // JSON decoding wraps interrupted body reads. Invalid JSON by itself
    // provides no evidence that connectivity has been lost.
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
            )
        }) || cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_body() || e.is_request())
        {
            return true;
        }
        source = cause.source();
    }
    false
}

fn connected(state: u32) -> Option<bool> {
    match state {
        10 | 20 | 30 | 40 | 50 => Some(false), // asleep through connected-local
        60 | 70 => Some(true), // site or global; connectivity checks may be disabled
        _ => None,
    }
}

const NM: &str = "org.freedesktop.NetworkManager";
const PATH: &str = "/org/freedesktop/NetworkManager";

fn manager_state(bus: &Connection) -> Option<bool> {
    // Do not activate NetworkManager on hosts using a different manager.
    let mut get = Message::new_method_call(NM, PATH, "org.freedesktop.DBus.Properties", "Get")
        .ok()?
        .append2(NM, "State");
    get.set_auto_start(false);
    let reply = bus
        .send_with_reply_and_block(get, Duration::from_secs(2))
        .ok()?;
    connected(reply.read1::<Variant<u32>>().ok()?.0)
}

fn watch(weak: &Weak<Connectivity>, bus: Connection) -> Result<(), dbus::Error> {
    let target = weak.clone();
    bus.add_match(
        MatchRule::new_signal(NM, "StateChanged")
            .with_sender(NM)
            .with_path(PATH),
        move |(state,): (u32,), _, _| {
            if let Some(link) = target.upgrade() {
                link.manager(connected(state));
            }
            true
        },
    )?;
    while weak.strong_count() != 0 {
        let status = manager_state(&bus);
        if let Some(link) = weak.upgrade() {
            link.manager(status);
        }
        // Resample after a service restart or missed signal.
        let until = crate::boottime() + MAX;
        while weak.strong_count() != 0 && crate::boottime() < until {
            bus.process(Duration::from_secs(2))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires dbus-daemon"]
    fn reads_manager_state_and_follows_signals_on_a_private_bus() -> anyhow::Result<()> {
        use dbus::channel::{MatchingReceiver, Sender};
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
            sync::mpsc,
        };

        struct Bus(Child);
        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut daemon = Bus(Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()?);
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut address)?;
        let service = Connection::new_address(address.trim())?;
        let client = Connection::new_address(address.trim())?;
        assert_eq!(manager_state(&client), None);
        service.request_name(NM, false, false, true)?;
        service.start_receive(
            MatchRule::new_method_call(),
            Box::new(|msg, bus| {
                assert_eq!(msg.read2::<&str, &str>().unwrap(), (NM, "State"));
                bus.send(msg.method_return().append1(Variant(20u32)))
                    .unwrap();
                true
            }),
        );
        let link = Arc::new(Connectivity::default());
        let weak = Arc::downgrade(&link);
        let (tx, rx) = mpsc::channel();
        link.subscribe(move |down| tx.send(down).unwrap());
        let worker = thread::spawn(move || watch(&weak, client));
        let limit = Instant::now() + MIN;
        while !link.disconnected() && Instant::now() < limit {
            service.process(Duration::from_millis(50))?;
        }
        assert!(rx.recv_timeout(MIN)?);
        let mut state = link.state.lock();
        assert_eq!(state.manager, Some(false));
        service
            .send(
                Message::new_signal(PATH, NM, "StateChanged")
                    .unwrap()
                    .append1(70u32),
            )
            .unwrap();
        service.channel().flush();
        while state.manager != Some(true) {
            assert!(!link.changed.wait_until(&mut state, limit).timed_out());
        }
        assert!(link.disconnected());
        drop(state);
        drop(link);
        worker.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn manager_hints_require_a_fresh_probe_and_respect_server_delays() {
        let link = Connectivity::default();
        link.manager(connected(0));
        assert!(!link.disconnected());
        link.manager(connected(20));
        assert!(link.disconnected());
        link.manager(connected(60));
        let first = link.state.lock().generation;
        assert!(link.disconnected());
        link.manager(connected(10));
        link.complete(first, Ok(()));
        assert!(link.disconnected());
        link.manager(connected(70));
        let second = link.state.lock().generation;
        link.complete(second, Ok(()));
        let before = crate::boottime();
        assert!(
            link.probe(None, || Err(anyhow::anyhow!(RetryAfter(
                Duration::from_secs(90)
            ))))
            .is_err()
        );
        link.manager(connected(40));
        link.manager(None);
        assert!(link.disconnected());
        assert!(link.state.lock().throttle >= before + Duration::from_secs(90));
        assert!(link.state.lock().next.is_none());
        let generation = link.state.lock().generation;
        assert!(
            link.probe(Some(generation), || panic!("throttle bypassed"))
                .unwrap_err()
                .is::<RetryAfter>()
        );
    }

    #[test]
    fn successful_graph_checks_do_not_reset_transfer_backoff() {
        let link = Connectivity::default();
        let queue = crate::writeback::WriteBack::default();
        queue.monitor(&link);
        for seconds in [2, 4, 8] {
            link.manager(Some(false));
            queue.reconnect("/file", Duration::ZERO);
            // Simulate the transfer deadline elapsing before recovery.
            queue.expire_pause();
            link.manager(Some(true));
            let generation = link.state.lock().generation;
            link.complete(generation, Ok(()));
            assert!(!queue.reconnecting());
            assert_eq!(queue.last_backoff(), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn failed_probes_back_off_until_verified_recovery() {
        let link = Connectivity::default();
        link.manager(Some(false));
        link.manager(Some(true));
        let generation = link.state.lock().generation;
        for delay in [2, 4, 8, 16, 32, 60, 60] {
            link.complete(generation, Err(anyhow::anyhow!("offline")));
            assert!(link.disconnected());
            assert_eq!(link.state.lock().backoff, Duration::from_secs(delay));
        }
        link.complete(generation, Ok(()));
        assert!(!link.disconnected());
    }
}
