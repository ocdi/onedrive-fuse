//! Independent, same-user status and action sockets for a live FUSE device.
use anyhow::{Result, ensure};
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
    let uid = rustix::process::getuid().as_raw();
    let addr =
        SocketAddr::from_abstract_name(format!("onedrive-fuse.{purpose}.v1.{uid}.{device}"))?;
    let listener = UnixListener::bind_addr(&addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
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
