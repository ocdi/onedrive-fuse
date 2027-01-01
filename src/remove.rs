//! Verify the stopped profile without running cache recovery or creating a journal.
use crate::{Settings, auth_status, service::Service, settings, state_path};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub fn run(
    profile: &str,
    path: &Path,
    override_state: Option<PathBuf>,
    expected: Option<&str>,
) -> Result<()> {
    let service = Service::new(profile)?;
    let settings = Settings::for_removal(path)?;
    ensure!(
        override_state.is_none() || override_state == settings.state,
        "Remove the state override before removing a profile. Use the state saved in its settings."
    );
    let root = state_path(settings.state.clone(), profile)?;
    remove(
        path,
        &settings,
        &root,
        || {
            if let Some(expected) = expected {
                let identity = crate::setup_protocol::removal_identity(
                    &path.symlink_metadata()?,
                    &root.join("index.sqlite").symlink_metadata()?,
                );
                ensure!(
                    identity == expected,
                    "Profile changed. Refresh and review it again."
                );
            }
            check_exclusive_state(profile, &root)?;
            service.managed()
        },
        |state| {
            if settings.local.is_none() {
                pilvora::credentials::forget(state)?;
            }
            Ok(())
        },
    )?;
    println!("Removed the local profile. Cloud files and the mount folder are unchanged.");
    Ok(())
}

fn check_exclusive_state(profile: &str, root: &Path) -> Result<()> {
    // The old root configuration can point directly at a named state directory.
    let legacy = settings::config_home()?.join("pilvora/config.toml");
    ensure!(
        matches!(legacy.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        "Migrate the unnamed profile before removing or archiving profiles."
    );
    check_named_siblings(profile, root)
}

// Caller holds the profiles directory lock. Migration also holds the legacy lock.
pub(crate) fn check_named_siblings(profile: &str, root: &Path) -> Result<()> {
    let target = root.metadata().context("Cannot verify profile state.")?;
    let check = |name: &str| -> Result<()> {
        let path = settings::path(name)?;
        if name == profile || !path.try_exists()? {
            return Ok(());
        }
        let sibling = Settings::for_removal(&path).map_err(|_| {
            let label = format!("profile “{name}”");
            anyhow::anyhow!(
                "Cannot verify shared state. Check the settings for {label} before retrying."
            )
        })?;
        let other = state_path(sibling.state, name)?;
        let meta = match other.metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        ensure!(
            (meta.dev(), meta.ino()) != (target.dev(), target.ino()),
            "Another saved profile uses this state directory. Separate the profiles before continuing."
        );
        // Siblings may link individual cache components across state roots.
        for (entry, label) in [
            ("files", "cache directory"),
            ("index.sqlite", "sync journal"),
        ] {
            let sibling = match other.join(entry).metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            let own = match root.join(entry).symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            ensure!(
                (sibling.dev(), sibling.ino()) != (own.dev(), own.ino()),
                "Another saved profile uses this {label}. Separate the profiles before continuing."
            );
            if entry == "files" {
                // Even separate stores can contain links to individual
                // revisions. Only resolve links, not ordinary cached files.
                for item in fs::read_dir(other.join(entry))? {
                    let item = item?;
                    if item.file_type()?.is_symlink() {
                        let resolved = item
                            .path()
                            .canonicalize()
                            .context("Cannot verify a symbolic link in another profile’s cache.")?;
                        let parent = resolved
                            .parent()
                            .context("Invalid cache link")?
                            .metadata()?;
                        ensure!(
                            (parent.dev(), parent.ino()) != (own.dev(), own.ino()),
                            "Another saved profile links to files in this cache. Separate the profiles before continuing."
                        );
                    }
                }
            }
        }
        Ok(())
    };
    let profiles = settings::config_home()?.join("pilvora/profiles");
    for entry in fs::read_dir(profiles)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str().and_then(|s| s.strip_suffix(".toml"))
            && crate::profile_name(name).is_ok()
        {
            check(name)?;
        }
    }
    Ok(())
}

fn remove(
    path: &Path,
    settings: &Settings,
    root: &Path,
    managed: impl FnOnce() -> Result<bool>,
    forget: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let directory = File::open(path.parent().context("Missing configuration directory")?)?;
    directory
        .try_lock()
        .context("Configuration busy. Retry removal later.")?;
    ensure!(path.try_exists()?, "No saved profile to remove.");
    ensure!(
        Settings::for_removal(path)? == *settings,
        "Profile changed during removal."
    );
    if let Some(mount) = &settings.mountpoint {
        ensure!(
            !crate::mountpoint::is_ours(mount)?,
            "Unmount this profile before removal."
        );
    }
    let meta = root
        .symlink_metadata()
        .context("Cannot verify profile state. Check Sync status.")?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0,
        "Expected a private state directory."
    );
    // Match Cache::open's lock order, including startup and shutdown.
    let lifecycle = File::open(root)?;
    lifecycle
        .try_lock()
        .context("Profile busy. Try again later.")?;
    let lock = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("lock"))
        .context("Cannot verify profile lock.")?;
    lock.try_lock()
        .context("Profile in use. Unmount it before removal.")?;
    let index = crate::Cache::recover_removal(root)?;
    ensure!(
        !managed()?,
        "Stop the service and disable login startup before removing this profile."
    );
    ensure!(
        auth_status::startup(root).is_none(),
        "Resolve the sign-in issue before removal."
    );
    for (dir, message) in [
        (
            "shared-edits",
            "Verify each recovered shared edit, then move its entire edit folder, including info.json, out of shared-edits.",
        ),
        (
            "local-only",
            "Move local-only files elsewhere and remove the empty folders through the mount. If no folders appear, check the local-only state directory while unmounted and move any leftover entries to a safe location.",
        ),
    ] {
        let folder = root.join(dir);
        match folder.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => ensure!(
                result?.is_dir() && fs::read_dir(folder)?.next().is_none(),
                "{message}"
            ),
        }
    }
    // SQLite may write its sidecars even before the first query completes.
    for suffix in ["", "-shm", "-wal", "-journal"] {
        let journal = match root
            .join(format!("index.sqlite{suffix}"))
            .symlink_metadata()
        {
            Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
            result => result?,
        };
        ensure!(
            journal.is_file() && journal.nlink() == 1,
            "Removal requires regular sync journal files with no other hard links."
        );
    }
    let db = Connection::open_with_flags(
        &index,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .context("Cannot verify the sync journal.")?;
    let mut blobs = {
        let tx = db.unchecked_transaction()?;
        verify(&tx).context("Profile removal blocked")?
    };
    let files = root.join("files");
    ensure!(
        files.symlink_metadata()?.is_dir(),
        "Invalid cache directory."
    );
    for entry in fs::read_dir(&files)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Unrecognized cache file"))?;
        ensure!(
            entry.file_type()?.is_file(),
            "Unexpected cache entry. Review the cache before removal."
        );
        if !blobs.contains(&name) {
            ensure!(
                pilvora::cache::temporary_revision(&name),
                "Untracked files in the cache. Review and move them elsewhere before removing this profile."
            );
            blobs.insert(name);
        }
    }
    // Checkpoint the WAL before retiring the index. A concurrent reader
    // that prevents the switch must block removal before sign-out.
    let mode: String = db.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    ensure!(mode == "delete", "Sync journal busy. Retry later.");
    forget(&root.canonicalize()?)?;
    // Retire pins and record every unlink atomically. If interrupted, normal
    // cache recovery can finish eviction without advertising missing copies.
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(
        "INSERT OR IGNORE INTO evicted_blobs SELECT blob FROM files;
        INSERT OR IGNORE INTO evicted_blobs SELECT blob FROM ranges;
        DELETE FROM pins; DELETE FROM files; DELETE FROM ranges;",
    )?;
    tx.commit()?;
    db.close().map_err(|(_, e)| e)?;
    for blob in blobs {
        match fs::remove_file(files.join(blob)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            result => result.context("Could not clear cached copies. Retry profile removal.")?,
        }
    }
    File::open(&files)?.sync_all()?;
    settings.mark_removing(path, &directory)?;
    // Never leave account identity, history or listings in the retry file,
    // even if settings deletion succeeds and final cleanup is interrupted.
    replace_with_empty_index(root, &index)?;
    let saved = root.join("removing.sqlite");
    fs::rename(&index, &saved)?;
    lifecycle.sync_all()?;
    if let Err(error) = fs::remove_file(path) {
        fs::rename(&saved, &index).context("Could not restore the sync journal")?;
        return Err(error).context("Cannot remove settings. Check permissions and retry.");
    }
    directory.sync_all()?;
    fs::remove_file(saved)?;
    lifecycle.sync_all()?;
    settings::clear_selection(path)?;
    Ok(())
}

fn replace_with_empty_index(root: &Path, index: &Path) -> Result<()> {
    // Build a complete, verifiable journal before atomically retiring the old one.
    let blank = tempfile::tempdir_in(root)?;
    let cache = blank.path().join("cache");
    drop(crate::Cache::open(&cache, 0)?);
    let fresh = cache.join("index.sqlite");
    let db = Connection::open(&fresh)?;
    db.pragma_update(None, "application_id", crate::Cache::REMOVAL_ID)?;
    db.close().map_err(|(_, e)| e)?;
    File::open(&fresh)?.sync_all()?;
    fs::rename(fresh, index)?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn verify(tx: &Connection) -> Result<std::collections::BTreeSet<String>> {
    ensure!(
        tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
        "Cannot verify the sync journal."
    );
    if tx.table_exists(None, "pending_times")? {
        ensure!(
            !tx.prepare("SELECT 1 FROM pending_times")?.exists([])?,
            "Sync pending timestamps before removing this profile."
        );
    }
    for (condition, message) in [
        (
            "EXISTS(SELECT 1 FROM setup_pending)",
            "Setup was interrupted. Mount this profile online to finish setup, then unmount and retry.",
        ),
        (
            "EXISTS(SELECT 1 FROM files WHERE state IS NOT 'clean')
         OR EXISTS(SELECT 1 FROM pending_dirs)
         OR EXISTS(SELECT 1 FROM pending_moves)
         OR EXISTS(SELECT 1 FROM pending_deletes)
         OR EXISTS(SELECT 1 FROM upload_parent_conflicts)",
            "Resolve pending changes and conflicts in Sync status. If the list is empty, check the previously selected drive folder.",
        ),
        (
            "EXISTS(SELECT 1 FROM pins WHERE complete IS NOT 1)
         OR EXISTS(SELECT 1 FROM pin_failures)",
            "Offline downloads are incomplete. Finish or unpin them. If Sync status is empty, configure the profile to include the previously selected drive folder.",
        ),
        (
            "EXISTS(SELECT 1 FROM delete_notices WHERE at>=unixepoch()-86400)",
            "A delete was cancelled. Review the changes and retry 24 hours after the cancellation.",
        ),
        (
            "EXISTS(SELECT 1 FROM local_dirs)",
            "Move local-only files elsewhere and remove the empty directories through the mount.",
        ),
    ] {
        let blocked: bool = tx.query_row(&format!("SELECT {condition}"), [], |row| row.get(0))?;
        ensure!(!blocked, "{message}");
    }
    let blobs = tx
        .prepare("SELECT blob FROM files UNION SELECT blob FROM ranges UNION SELECT blob FROM evicted_blobs")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()?;
    ensure!(
        blobs.iter().all(|b| pilvora::drive::valid_name(b)),
        "Invalid cache entry."
    );
    Ok(blobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pilvora::cache::Cache;

    #[test]
    fn unrelated_database_is_never_recovered_as_a_profile() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("state");
        drop(Cache::open(&root, 0)?);
        let index = root.join("index.sqlite");
        let unrelated = root.join("removing.sqlite");
        fs::copy(&index, &unrelated)?;
        let before = fs::read(&unrelated)?;
        drop(Cache::open(&root, 0)?);
        assert!(index.exists());
        assert!(Cache::recover_removal(&root).is_err());
        assert_eq!(fs::read(&unrelated)?, before);
        fs::remove_file(&index)?;
        assert!(Cache::open(&root, 0).is_err());
        assert!(!index.exists());
        assert_eq!(fs::read(unrelated)?, before);
        Ok(())
    }

    #[test]
    fn rejects_unfinished_work_across_the_whole_journal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        drop(Cache::open(&state, 0)?);
        let db = Connection::open(state.join("index.sqlite"))?;
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "INSERT INTO mount_scope VALUES(1,'drive','/selected');
            INSERT INTO pins VALUES('/previous/file',0)",
        )?;
        assert!(
            verify(&tx)
                .unwrap_err()
                .to_string()
                .contains("previously selected drive folder")
        );
        tx.rollback()?;
        for sql in [
            "INSERT INTO files VALUES('/a','/','a',NULL,NULL,1,0,'editing',0)",
            "INSERT INTO files VALUES('/a','/','a',NULL,NULL,1,0,'conflict',0)",
            "INSERT INTO pending_dirs VALUES('/a','/',1,'queued')",
            "INSERT INTO pending_moves VALUES('/a','/b','/','/',X'00',NULL,'pending',NULL)",
            "INSERT INTO pending_deletes VALUES('/a','/',0,'id','tag','queued')",
            "INSERT INTO setup_pending VALUES(1)",
            "INSERT INTO pins VALUES('/a',2)",
            "INSERT INTO pin_failures VALUES('/a','failed')",
            "INSERT INTO delete_notices VALUES('/a','cancelled',unixepoch())",
            "INSERT INTO local_dirs VALUES('/a','tree')",
            "INSERT INTO files VALUES('/a','/','../outside',NULL,NULL,1,0,'clean',0)",
            "DROP TABLE pending_moves",
        ] {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            assert!(verify(&tx).is_err(), "{sql}");
            tx.rollback()?;
            verify(&db)?;
        }
        Ok(())
    }

    #[test]
    fn removal_requires_exclusive_verified_state_and_preserves_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("config.toml");
        let state = tmp.path().join("state");
        Settings::default().save(&path, None)?;
        let settings = Settings::load(&path)?;
        let cache = Cache::open(&state, 0)?;
        let attempt = || {
            remove(
                &path,
                &settings,
                &state,
                || Ok(false),
                |_| panic!("unexpected sign-out"),
            )
        };
        assert!(attempt().is_err());
        drop(cache);
        assert!(remove(&path, &settings, &state, || Ok(true), |_| panic!()).is_err());
        for dir in ["shared-edits", "local-only"] {
            let folder = state.join(dir);
            fs::create_dir(&folder)?;
            fs::write(folder.join("copy"), "local")?;
            assert!(attempt().is_err());
            fs::remove_file(folder.join("copy"))?;
        }
        let edit = state.join("shared-edits/edit-test");
        fs::create_dir(&edit)?;
        fs::write(edit.join("info.json"), "{}")?;
        assert!(
            attempt()
                .unwrap_err()
                .to_string()
                .contains("entire edit folder")
        );
        fs::rename(edit, tmp.path().join("recovered"))?;
        let orphan = state.join("local-only/tree-test");
        fs::create_dir(&orphan)?;
        assert!(
            attempt()
                .unwrap_err()
                .to_string()
                .contains("while unmounted")
        );
        fs::remove_dir(orphan)?;
        let index = state.join("index.sqlite");
        let alias = tmp.path().join("linked.sqlite");
        fs::hard_link(&index, &alias)?;
        assert!(attempt().unwrap_err().to_string().contains("hard links"));
        fs::remove_file(alias)?;
        let blob = state.join("files/blob");
        fs::write(&blob, "data")?;
        Connection::open(&index)?
            .execute_batch("INSERT INTO files VALUES('/a','/','blob',NULL,NULL,4,0,'queued',1)")?;
        for suffix in ["-shm", "-wal", "-journal"] {
            let sidecar = state.join(format!("index.sqlite{suffix}"));
            fs::hard_link(&blob, &sidecar)?;
            assert!(attempt().unwrap_err().to_string().contains("hard links"));
            assert_eq!(fs::read(&blob)?, b"data");
            fs::remove_file(sidecar)?;
        }
        assert!(attempt().is_err());
        Connection::open(&index)?.execute_batch("UPDATE files SET state='clean'")?;
        assert!(
            remove(
                &path,
                &settings,
                &state,
                || Ok(false),
                |_| anyhow::bail!("keyring unavailable")
            )
            .is_err()
        );
        assert!(path.exists() && index.exists() && blob.exists());
        for name in ["unknown", ".working-personal-notes.txt", ".revision-a.b123"] {
            let file = state.join("files").join(name);
            fs::write(&file, "keep")?;
            assert!(attempt().unwrap_err().to_string().contains("Untracked"));
            drop(Cache::open(&state, 0)?);
            assert_eq!(fs::read(&file)?, b"keep");
            fs::remove_file(file)?;
        }
        fs::write(state.join("files/.revision-abcdef"), "partial")?;
        fs::write(state.join("files/deferred"), "old")?;
        Connection::open(&index)?.execute_batch(
            "INSERT INTO pins VALUES('/a',1);
            INSERT INTO evicted_blobs VALUES('deferred')",
        )?;
        // Simulate a configuration directory change after verification.
        let moved = tmp.path().join("moved.toml");
        assert!(
            remove(
                &path,
                &settings,
                &state,
                || Ok(false),
                |_| {
                    fs::rename(&path, &moved)?;
                    Ok(())
                }
            )
            .is_err()
        );
        assert!(index.is_file());
        assert!(!state.join("files/deferred").exists());
        assert!(!state.join("files/.revision-abcdef").exists());
        assert!(!blob.exists());
        assert!(!Connection::open(&index)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM pins) OR EXISTS(SELECT 1 FROM files)",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        fs::rename(moved, &path)?;
        Connection::open(&index)?.execute("INSERT INTO drive VALUES('previous')", [])?;
        settings.mark_removing(&path, &File::open(tmp.path())?)?;
        replace_with_empty_index(&state, &index)?;
        assert!(Settings::load(&path).is_err());
        assert!(Settings::for_removal(&path)? == settings);
        fs::rename(&index, state.join("removing.sqlite"))?;
        drop(Cache::open(&state, 0)?);
        assert!(index.exists() && !state.join("removing.sqlite").exists());
        assert!(!Connection::open(&index)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM drive)",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        let sibling = state.join("profiles/work");
        drop(Cache::open(&sibling, 0)?);
        fs::write(state.join("unrelated"), "keep")?;
        remove(
            &path,
            &settings,
            &state,
            || Ok(false),
            |root| {
                assert_eq!(root, state.canonicalize()?);
                Ok(())
            },
        )?;
        assert!(!path.exists() && !index.exists() && !blob.exists());
        assert!(sibling.join("index.sqlite").exists() && state.join("unrelated").exists());
        Ok(())
    }
}

/// Preserve even unrecognised journals and local-only files. A dot-prefixed
/// sibling cannot be a profile and rename never crosses a filesystem boundary.
pub fn archive(name: &str, base: Option<PathBuf>, expected: Option<&str>) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let path = settings::path(name)?;
    let directory = File::open(Settings::prepare_directory(&path)?)?;
    directory
        .try_lock()
        .context("Configuration busy. Retry later.")?;
    ensure!(
        matches!(path.symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        "Only profiles missing their settings can be archived."
    );
    let root = state_path(base, name)?;
    let meta = root.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0,
        "Expected a private state directory."
    );
    let lifecycle = File::open(&root)?;
    lifecycle.try_lock().context("Profile busy. Retry later.")?;
    let lock = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("lock"))
        .context("Cannot verify profile lock.")?;
    lock.try_lock()
        .context("Unmount the profile before archiving.")?;
    let journal = root.join("index.sqlite").symlink_metadata()?;
    ensure!(
        journal.is_file()
            && expected
                .is_none_or(|id| id == crate::profile_layout::archive_identity(&meta, &journal)),
        "Profile changed. Refresh and review it again."
    );
    ensure!(
        !Service::new(name)?.managed()?,
        "Disable startup before archiving."
    );
    check_exclusive_state(name, &root)?;
    let dest = root.with_file_name(format!(".archived-{name}"));
    renameat_with(CWD, &root, CWD, &dest, RenameFlags::NOREPLACE)
        .context("Cannot archive profile. Check for a previous archive with this name.")?;
    File::open(root.parent().unwrap())?.sync_all()?;
    settings::clear_selection(&path)?;
    println!("Kept all profile data at {}", dest.display());
    Ok(())
}
