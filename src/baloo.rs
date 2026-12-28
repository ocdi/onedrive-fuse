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
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let child = Command::new("onedrive-fuse-baloo")
            .stdin(OwnedFd::from(peer.try_clone()?))
            .stdout(OwnedFd::from(peer))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, socket })
    }

    fn update(&mut self, paths: &BTreeSet<PathBuf>) -> io::Result<()> {
        let mut request = serde_json::to_vec(paths)?;
        request.push(b'\n');
        self.socket.write_all(&request)?;
        let mut ack = [0];
        self.socket.read_exact(&mut ack)?;
        if ack != [b'+'] {
            return Err(io::Error::other("KDE settings unavailable"));
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Write);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) if status.success() => return,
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

fn apply(session: &mut Option<Session>, paths: &BTreeSet<PathBuf>) {
    if session.is_none() && !paths.is_empty() {
        *session = Session::start().ok();
    }
    if let Some(helper) = session
        && helper.update(paths).is_err()
    {
        eprintln!("Could not apply KDE search exclusions. Check File Search settings.");
        *session = None;
    }
}

pub fn exclude(mount: &Path) -> Option<Session> {
    let mut session = None;
    apply(&mut session, &BTreeSet::from([mount.to_owned()]));
    session
}

pub fn folders(mount: &Path, updates: Receiver<(String, bool)>) {
    let mut session = None;
    let mut paths = BTreeSet::new();
    while let Ok(mut change) = updates.recv() {
        // Coalesce startup replay and discard outstanding work on disconnect.
        loop {
            let (relative, add) = change;
            let path = mount.join(relative.trim_start_matches('/'));
            if add {
                paths.insert(path);
            } else {
                paths.remove(&path);
            }
            match updates.try_recv() {
                Ok(next) => change = next,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        apply(&mut session, &paths);
    }
}
