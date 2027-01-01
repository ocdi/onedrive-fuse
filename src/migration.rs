//! Explicit, offline upgrade of the old unnamed profile. Never open SQLite
//! during the move, import credentials, or combine two profile directories.
use crate::{Settings, service::Service, settings};
use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn move_entry(from: &Path, to: &Path) -> Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

pub fn run(name: &str, state: Option<PathBuf>) -> Result<()> {
    let home = settings::config_home()?;
    let config = home.join("pilvora");
    let old = config.join("config.toml");
    let dest = settings::path(name)?;
    ensure!(
        !present(&home.join("systemd/user/pilvora.service"))? && !Service::new(name)?.managed()?,
        "Uninstall the old login service before migrating and choose an unused profile name."
    );
    let parent = Settings::prepare_directory(&dest)?;
    ensure!(
        parent.symlink_metadata()?.is_dir(),
        "Expected a profiles directory."
    );
    let directory = File::open(parent)?;
    directory.try_lock().context("Configuration busy")?;
    let legacy = File::open(&config)?;
    legacy.try_lock().context("Configuration busy")?;
    let saved = present(&old)?;
    let settings = Settings::load(&old)?;
    if let Some(path) = settings.mountpoint {
        ensure!(
            !crate::mountpoint::is_ours(&path)?,
            "Unmount the old profile first."
        );
    }
    ensure!(
        !saved || state.is_none() || state == settings.state,
        "Remove the state override to migrate the saved profile."
    );
    let root = state
        .or(settings.state)
        .unwrap_or(settings::home()?.join(".local/state/pilvora"));
    let profiles = root.join("profiles");
    let target = profiles.join(name);
    let journal = root.join("index.sqlite");
    let staged = root.join(".migrating");
    ensure!(
        !present(&staged)? && !present(&root.join("removing.sqlite"))?,
        "Incomplete migration or removal. Inspect your backup before continuing."
    );
    ensure!(
        !present(&dest)? && !present(&target)?,
        "Profile already exists. Choose an unused name. No data was merged."
    );
    let has_state = present(&journal)?;
    ensure!(saved || has_state, "No unnamed profile to migrate.");
    if has_state {
        let meta = root.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0,
            "Expected a private state directory."
        );
        let lifecycle = File::open(&root)?;
        lifecycle.try_lock().context("Profile busy")?;
        let lock = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("lock"))?;
        lock.try_lock()
            .context("Unmount the profile before migration")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&profiles)?;
        ensure!(
            profiles.symlink_metadata()?.is_dir(),
            "Expected a state profiles directory."
        );
        // Move only known profile data. Keep other profiles and unrelated files in place.
        let mut entries = Vec::new();
        for item in [
            "files",
            "shared-edits",
            "local-only",
            "auth-startup",
            "index.sqlite-wal",
            "index.sqlite-shm",
            "index.sqlite-journal",
            "lock",
            "index.sqlite",
        ] {
            let path = root.join(item);
            if present(&path)? {
                let meta = path.symlink_metadata()?;
                ensure!(
                    if matches!(item, "files" | "shared-edits" | "local-only") {
                        meta.is_dir()
                    } else {
                        meta.is_file() && meta.nlink() == 1
                    },
                    "Unexpected legacy cache entry. Inspect your backup before continuing."
                );
                entries.push(item);
            }
        }
        fs::DirBuilder::new().mode(0o700).create(&staged)?;
        let mut moved = Vec::new();
        let result = (|| -> Result<()> {
            for item in entries {
                move_entry(&root.join(item), &staged.join(item))?;
                moved.push(item);
            }
            File::open(&staged)?.sync_all()?;
            lifecycle.sync_all()?;
            move_entry(&staged, &target)
        })();
        if let Err(error) = result {
            for item in moved.into_iter().rev() {
                move_entry(&staged.join(item), &root.join(item))
                    .context("Incomplete migration. Keep .migrating and restore from backup.")?;
            }
            fs::remove_dir(&staged)?;
            return Err(error);
        }
        File::open(&profiles)?.sync_all()?;
        lifecycle.sync_all()?;
    }
    if saved {
        move_entry(&old, &dest)
            .context("Could not move settings. Check the named state before retrying.")?;
        directory.sync_all()?;
        legacy.sync_all()?;
        settings::write_selection(&config, name)?;
        println!(
            "Migrated the default profile to {name}. Sign in again before installing its service."
        );
    } else {
        println!(
            "Moved state to profile {name}. Run pilvora --profile={name} setup with the original account and folder."
        );
    }
    Ok(())
}
