//! Independent, same-user status and action sockets for a live FUSE device.
use anyhow::{Context, Result, ensure};
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    io::{Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// Mount IDs differ across namespaces. Avoid stat'ing the mount before FUSE runs.
pub(crate) fn device(id: u64) -> Result<String> {
    let table = std::fs::read("/proc/self/mountinfo")?;
    let id = id.to_string();
    for line in table.split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b' ');
        if fields.next() == Some(id.as_bytes())
            && let Some(device) = fields.nth(1)
        {
            return Ok(std::str::from_utf8(device)?.into());
        }
    }
    anyhow::bail!("Mount no longer present")
}

pub(crate) struct Server {
    stop: Arc<AtomicBool>,
    wake: UnixStream,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.shutdown(std::net::Shutdown::Both);
        let _ = self.worker.take().unwrap().join();
    }
}

pub(crate) fn listener(purpose: &str, device: &str) -> Result<UnixListener> {
    let listener = UnixListener::bind_addr(&address(purpose, device)?)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub(crate) fn address(purpose: &str, device: &str) -> Result<SocketAddr> {
    let uid = rustix::process::getuid().as_raw();
    Ok(SocketAddr::from_abstract_name(format!(
        "onedrive-fuse.{purpose}.v1.{uid}.{device}"
    ))?)
}

pub(crate) fn state_id(dir: &std::fs::File) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = dir.metadata()?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "Unsafe state directory"
    );
    Ok(format!("{}.{}", meta.dev(), meta.ino()))
}

/// Use an independent channel: conflict reviews can be waiting on Graph.
pub fn sync_now(state: &std::path::Path) -> Result<usize> {
    let dir = std::fs::File::open(state)?;
    let mut stream = UnixStream::connect_addr(&address("sync", &state_id(&dir)?)?)
        .context("Start an online write-back mount with the updated client")?;
    ensure!(
        rustix::net::sockopt::socket_peercred(&stream)?.uid == rustix::process::getuid(),
        "Unexpected mount owner"
    );
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"sync-now")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.take(32).read_to_string(&mut response)?;
    Ok(response.parse()?)
}

pub(crate) fn listen(
    purpose: &str,
    device: &str,
    mut handle: impl FnMut(&[u8], &AtomicBool) -> Result<Vec<u8>> + Send + 'static,
) -> Result<Server> {
    let listener = listener(purpose, device)?;
    let (signal, wake) = UnixStream::pair()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let worker = thread::Builder::new()
        .name(format!("onedrive-{purpose}"))
        .spawn(move || {
            let mut fds = [
                PollFd::new(&listener, PollFlags::IN),
                PollFd::new(&wake, PollFlags::IN),
            ];
            loop {
                match poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                    Ok(_) if !fds[1].revents().is_empty() => break,
                    Ok(_) => {}
                }
                if let Ok((client, _)) = listener.accept() {
                    let _ = exchange(client, |data| handle(data, &stopping));
                }
            }
        })?;
    Ok(Server {
        stop,
        wake: signal,
        worker: Some(worker),
    })
}

fn exchange(mut client: UnixStream, handle: impl FnOnce(&[u8]) -> Result<Vec<u8>>) -> Result<()> {
    let peer = rustix::net::sockopt::socket_peercred(&client)?;
    ensure!(
        peer.uid == rustix::process::getuid(),
        "Unexpected desktop client"
    );
    let timeout = Duration::from_millis(250);
    client.set_read_timeout(Some(timeout))?;
    client.set_write_timeout(Some(timeout))?;
    let start = Instant::now();
    let mut data = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = client.read(&mut buf)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        ensure!(
            data.len() <= 32768 && start.elapsed() < timeout,
            "Invalid desktop request"
        );
    }
    let bytes = handle(&data)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "Desktop response too large");
    let start = Instant::now();
    for chunk in bytes.chunks(32768) {
        ensure!(start.elapsed() < timeout, "Slow desktop client");
        client.write_all(chunk)?;
    }
    Ok(())
}
