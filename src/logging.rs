//! Only record selected events. HTTP debug tracing could expose credentials.
pub(crate) mod foreground;
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use std::fmt::Arguments;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;

struct Log {
    file: Option<Mutex<File>>,
    verbose: bool,
    filenames: bool,
}

static LOG: OnceLock<Log> = OnceLock::new();

fn private_file(path: &Path) -> Result<File> {
    let file = File::options()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Cannot open log file")?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o077 == 0,
        "Choose a private regular log file owned by you (mode 0600)"
    );
    Ok(file)
}

pub fn init(verbose: bool, path: Option<&Path>) -> Result<()> {
    if verbose || path.is_some() {
        let file = path.map(private_file).transpose()?.map(Mutex::new);
        let filenames = std::env::var_os("PILVORA_LOG_FILENAMES").is_some_and(|value| value == "1");
        let _ = LOG.set(Log {
            file,
            verbose,
            filenames,
        });
        record(format_args!(
            "client version={} pid={}",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        ));
    }
    Ok(())
}

pub(crate) fn record(message: Arguments<'_>) {
    let Some(log) = LOG.get() else { return };
    let time = crate::utc_millis(SystemTime::now());
    let line = format!("{time} {message}");
    if log.verbose {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    if let Some(file) = &log.file {
        let _ = writeln!(file.lock(), "{line}");
    }
}

/// Show lifecycle messages even in quiet mode, without duplicating verbose output.
pub(crate) fn progress(message: Arguments<'_>) {
    if !LOG.get().is_some_and(|log| log.verbose) {
        let _ = writeln!(std::io::stderr().lock(), "{message}");
    }
    record(message);
}

macro_rules! progress {
    ($($arg:tt)*) => { $crate::logging::progress(format_args!($($arg)*)) };
}

macro_rules! event {
    ($($arg:tt)*) => { $crate::logging::record(format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn logs_are_private_and_refuse_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("client.log");
        let file = private_file(&path)?;
        assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        let link = tmp.path().join("link");
        symlink(&path, &link)?;
        assert!(private_file(&link).is_err());
        file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        assert!(private_file(&path).is_err());
        Ok(())
    }
}
