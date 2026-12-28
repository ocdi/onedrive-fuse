//! Best-effort KDE search exclusion for the lifetime of a mount.
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Exclusion<'a> {
    tool: &'a str,
    mount: &'a Path,
}

impl Exclusion<'_> {
    fn change(&self, action: &str) -> io::Result<bool> {
        // Keep setup's private protocol separate from balooctl's output.
        let mut child = Command::new(self.tool)
            .args(["config", action, "excludeFolders"])
            .arg(self.mount)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status.success());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

pub fn exclude(mount: &Path) -> Option<impl Drop + '_> {
    // Baloo expands literal $HOME on removal. Never risk removing another path.
    if mount.to_str()?.contains("$HOME") {
        return None;
    }
    for tool in ["balooctl6", "balooctl"] {
        let entry = Exclusion { tool, mount };
        match entry.change("add") {
            // Baloo rejects duplicates and explicit includes. Only a successful
            // addition gives this session permission to remove the entry.
            Ok(true) => return Some(RemoveOnDrop(entry)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(false) => return None,
            Err(_) => {
                eprintln!(
                    "Could not confirm the KDE search exclusion. Check File Search settings."
                );
                return None;
            }
        }
    }
    None
}

struct RemoveOnDrop<'a>(Exclusion<'a>);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if !matches!(self.0.change("remove"), Ok(true)) {
            eprintln!("Could not remove the KDE search exclusion. Check File Search settings.");
        }
    }
}
