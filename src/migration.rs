//! Explicit, offline upgrade of the old unnamed profile. Never open SQLite
//! during the move, import credentials, or combine two profile directories.
use crate::{Settings, profile_layout, service::Service, settings};
use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::io::Write;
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
        !profile_layout::legacy_service(&config)? && !Service::new(name)?.managed()?,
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
    let record = config.join(profile_layout::MIGRATION);
    let pending = if present(&record)? {
        ensure!(
            record.symlink_metadata()?.is_file(),
            "Invalid migration record."
        );
        let text = fs::read_to_string(&record)?;
        ensure!(
            text.lines().next() == Some(name),
            "Resume migration with the original profile name."
        );
        Some(text)
    } else {
        None
    };
    let published = pending.is_some() && !present(&old)?;
    let source = if published { &dest } else { &old };
    let saved = present(source)?;
    let custom = state.is_some();
    let settings = Settings::load(source)?;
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
    settings::check_archive(&root, name)?;
    let profiles = root.join("profiles");
    let target = profiles.join(name);
    let journal = root.join("index.sqlite");
    let staged = root.join(".migrating");
    ensure!(
        !present(&staged)? && !present(&root.join("removing.sqlite"))?,
        "Incomplete migration or removal. Inspect your backup before continuing."
    );
    ensure!(
        (published || !present(&dest)?) && (pending.is_some() || !present(&target)?),
        "Profile already exists. Choose an unused name. No data was merged."
    );
    let has_state = present(&journal)?;
    ensure!(saved || has_state, "No unnamed profile to migrate.");
    // Tie retries to both original files, even across a crash between renames.
    let identity = |index: &Path| -> Result<String> {
        let cfg = source.symlink_metadata()?;
        let db = index.symlink_metadata()?;
        Ok(format!(
            "{name}\n{}:{}\n{}:{}\n",
            cfg.dev(),
            cfg.ino(),
            db.dev(),
            db.ino()
        ))
    };
    if let Some(expected) = &pending {
        let moved = target.join("index.sqlite");
        ensure!(
            !has_state || !present(&target)?,
            "Conflicting migration destination."
        );
        ensure!(
            identity(if has_state { &journal } else { &moved })? == *expected,
            "Migration files changed. Check the backup before continuing."
        );
    }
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
        crate::remove::check_named_siblings(name, &root)?;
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
        if saved && pending.is_none() {
            let mut file = tempfile::NamedTempFile::new_in(&config)?;
            file.write_all(identity(&journal)?.as_bytes())?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&record)?;
            legacy.sync_all()?;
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
        if !published {
            move_entry(&old, &dest)
                .context("Could not move settings. Retry migration with the same name.")?;
        }
        directory.sync_all()?;
        legacy.sync_all()?;
        settings::write_selection(&config, name)?;
        if pending.is_some() || has_state {
            fs::remove_file(&record)?;
            legacy.sync_all()?;
        }
        println!(
            "Migrated the default profile to {name}. Sign in again before installing its service."
        );
    } else {
        let base = if custom { " --state BASE" } else { "" };
        if custom {
            println!("Replace BASE with the same state directory you supplied for migration.");
        }
        println!(
            "Moved state to profile {name}. Run pilvora{base} --profile={name} setup with the original account and folder."
        );
    }
    Ok(())
}
