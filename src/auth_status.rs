//! Fixed, non-sensitive messages shared by the mount and desktop. Never
//! forward an OAuth response, URL or exception to a notification.
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Issue {
    SignIn,
    Keyring,
    Retrying,
    Temporary,
}

impl Issue {
    pub fn is_temporary(self) -> bool {
        matches!(self, Self::Retrying | Self::Temporary)
    }

    pub fn line(self) -> &'static str {
        match self {
            Self::SignIn => "Authentication: sign-in required",
            Self::Keyring => "Authentication: check keyring",
            Self::Retrying => "Authentication: refresh retry pending",
            Self::Temporary => "Authentication: refresh unavailable",
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        [Self::SignIn, Self::Keyring, Self::Retrying, Self::Temporary]
            .into_iter()
            .find(|i| i.line() == line)
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.line())
    }
}

pub const STARTUP: &str = "auth-startup";

// A failed unattended login exits before activity.sock exists. The service
// retries every 30 seconds. Ignore old reports when the service is stopped.
pub fn startup(state: &Path) -> Option<Issue> {
    let file = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(state.join(STARTUP))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.modified().ok()?.elapsed().ok()? > Duration::from_secs(90)
    {
        return None;
    }
    let mut text = String::new();
    file.take(128).read_to_string(&mut text).ok()?;
    Issue::parse(&text)
}
