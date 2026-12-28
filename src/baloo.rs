//! Optional KDE helper. Send one complete set of paths per update, never
//! filenames on the command line. Closing the socket releases all exclusions.
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(2);

pub struct Session {
    child: Child,
    socket: UnixStream,
}

impl Session {
    fn start() -> io::Result<Self> {
        let (socket, peer) = UnixStream::pair()?;
        let child = Command::new("onedrive-fuse-baloo")
            .stdin(OwnedFd::from(peer.try_clone()?))
            .stdout(OwnedFd::from(peer))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, socket })
    }

    fn update(&mut self, paths: &BTreeSet<PathBuf>) -> io::Result<bool> {
        let mut request = serde_json::to_vec(paths)?;
        request.push(b'\n');
        exchange(&mut self.socket, &request, TIMEOUT)
    }
}

fn exchange(socket: &mut UnixStream, mut request: &[u8], timeout: Duration) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, poll};
    socket.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let wait = |stream: &UnixStream, flags| -> io::Result<()> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        let mut fds = [PollFd::new(stream, flags)];
        let timeout = remaining.try_into().map_err(io::Error::other)?;
        if poll(&mut fds, Some(&timeout))? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    };
    while !request.is_empty() {
        wait(socket, PollFlags::OUT)?;
        let n = socket.write(request)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        request = &request[n..];
    }
    wait(socket, PollFlags::IN)?;
    let mut ack = [0];
    socket.read_exact(&mut ack)?;
    if ack[0] == b'?' {
        eprintln!("KDE search settings saved, but Baloo did not confirm the reload.");
    }
    Ok(ack[0] == b'+')
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Write);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) if status.success() => return,
                Ok(Some(status)) if status.code() == Some(3) => {
                    eprintln!(
                        "KDE search settings restored, but Baloo did not confirm the reload."
                    );
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    eprintln!("Could not confirm KDE search cleanup. Check File Search settings.");
                    return;
                }
            }
        }
    }
}

fn apply(session: &mut Option<Session>, paths: &BTreeSet<PathBuf>) -> bool {
    if session.is_none() && !paths.is_empty() {
        match Session::start() {
            Ok(helper) => *session = Some(helper),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(e) => {
                eprintln!("Could not start the KDE search helper: {e}");
                return false;
            }
        }
    }
    let Some(helper) = session else { return true };
    match helper.update(paths) {
        Ok(applied) => applied, // Keep previous leases while the config is busy.
        Err(_) => {
            *session = None;
            false
        }
    }
}

pub fn exclude(mount: &Path) -> Option<Session> {
    let mut session = None;
    if !apply(&mut session, &BTreeSet::from([mount.to_owned()])) {
        eprintln!("Could not apply KDE search exclusion. Check File Search settings.");
    }
    session
}

pub fn folders(mount: &Path, updates: Receiver<(String, bool)>) {
    let mut session = None;
    let mut paths = BTreeSet::new();
    let mut retry = None;
    loop {
        let change = if let Some(delay) = retry {
            match updates.recv_timeout(delay) {
                Ok(change) => Some(change),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            let Ok(change) = updates.recv() else { return };
            Some(change)
        };
        // Coalesce startup replay and discard outstanding work on disconnect.
        let mut change = change;
        while let Some((relative, add)) = change {
            let path = mount.join(relative.trim_start_matches('/'));
            if add {
                paths.insert(path);
            } else {
                paths.remove(&path);
            }
            match updates.try_recv() {
                Ok(next) => change = Some(next),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if apply(&mut session, &paths) {
            retry = None;
        } else {
            if retry.is_none() {
                eprintln!("Could not apply KDE search exclusions. Retrying.");
            }
            retry = Some(retry.map_or(Duration::from_secs(1), |d| {
                (d * 2).min(Duration::from_secs(60))
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_reader_cannot_extend_request_deadline() {
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        let reader = std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            while let Ok(1..) = peer.read(&mut buffer) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let request = vec![0; 1024 * 1024];
        let start = Instant::now();
        let err = exchange(&mut socket, &request, Duration::from_millis(80)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(750));
        drop(socket);
        reader.join().unwrap();
    }
}
