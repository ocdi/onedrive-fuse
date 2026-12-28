//! Best-effort KDE search exclusion for the lifetime of a mount.
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Exclusion {
    tool: &'static str,
    mount: PathBuf,
}

impl Exclusion {
    fn change(&self, action: &str) -> io::Result<bool> {
        // Keep setup's private protocol separate from balooctl's output.
        let mut child = Command::new(self.tool)
            .args(["config", action, "excludeFolders"])
            .arg(&self.mount)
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

pub fn exclude(mount: &Path) -> Option<impl Drop + use<>> {
    // Baloo expands literal $HOME on removal. Never risk removing another path.
    if mount.to_str()?.contains("$HOME") {
        return None;
    }
    for tool in ["balooctl6", "balooctl"] {
        let entry = Exclusion {
            tool,
            mount: mount.to_owned(),
        };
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

struct RemoveOnDrop(Exclusion);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if !matches!(self.0.change("remove"), Ok(true)) {
            eprintln!("Could not remove the KDE search exclusion. Check File Search settings.");
        }
    }
}

// balooctl stats the folder. Start after mounting, off the FUSE and action
// threads, and keep each guard until the rule is removed or the session ends.
pub fn folders(mount: &Path, updates: std::sync::mpsc::Receiver<(String, bool)>) {
    let mut guards = std::collections::BTreeMap::new();
    for (relative, add) in updates {
        let path = mount.join(relative.trim_start_matches('/'));
        if add {
            guards.entry(path.clone()).or_insert_with(|| exclude(&path));
        } else {
            guards.remove(&path);
        }
    }
}
