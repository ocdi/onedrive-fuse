//! The tray and CLI send decisions to the process that owns the mount.
//! Tickets refer to the exact conflicts reviewed on this connection's mount.
use anyhow::{Context, Result, ensure};
use rustix::{net::sockopt::socket_peercred, process::getuid};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum Choice {
    KeepBoth,
    // Keep the original wire name for older clients.
    Overwrite,
    OverwriteLocal,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Review,
    ReviewSelection(Vec<String>),
    Apply {
        tickets: Vec<String>,
        choice: Choice,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Conflict {
    pub ticket: String,
    pub path: String,
    pub source: Option<String>,
    pub size: u64,
    pub alternative: String,
    pub overwrite_size: Option<u64>,
    // Unix seconds; older mounts omit both fields.
    pub local_modified: Option<i64>,
    pub online_modified: Option<i64>,
    // Older mounts can only queue uploads.
    #[serde(default)]
    pub can_overwrite_local: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Review { files: Vec<Conflict>, manual: usize },
    Applied { queued: usize, skipped: usize },
    Restored { restored: usize, skipped: usize },
    Failed,
}

pub fn socket(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}/conflicts.sock", dir.as_raw_fd()).into()
}

pub fn send(state: &Path, request: &Request) -> Result<Reply> {
    let dir = File::open(state)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == getuid().as_raw() && meta.mode() & 0o077 == 0,
        "Unsafe state directory"
    );
    let stream = UnixStream::connect(socket(&dir))
        .context("Start an online write-back mount with the updated client to review conflicts")?;
    exchange(stream, request)
}

pub fn exchange(mut stream: UnixStream, request: &Request) -> Result<Reply> {
    ensure!(
        socket_peercred(&stream)?.uid == getuid(),
        "Unexpected mount owner"
    );
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    // A local overwrite downloads the reviewed copies before replying.
    // Let the mount's transfer timeouts govern this operation so the UI
    // doesn't report failure while a replacement can still commit.
    if !matches!(
        request,
        Request::Apply {
            choice: Choice::OverwriteLocal,
            ..
        }
    ) {
        stream.set_read_timeout(Some(Duration::from_secs(90)))?;
    }
    stream.write_all(&serde_json::to_vec(request)?)?;
    stream.shutdown(Shutdown::Write)?;
    let mut bytes = Vec::new();
    stream.take(16 * 1024 * 1024).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
