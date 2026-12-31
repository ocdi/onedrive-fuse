//! Verify the stopped profile without running cache recovery or creating a journal.
use crate::{Settings, auth_status, service::Service, state_path};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub fn run(profile: Option<&str>, path: &Path, override_state: Option<PathBuf>) -> Result<()> {
    let service = Service::new(profile)?;
    let settings = Settings::load(path)?;
    ensure!(
        override_state.is_none() || override_state == settings.state,
        "Remove the state override before removing a profile. Use the state saved in its settings."
    );
    let root = state_path(settings.state.clone(), profile)?;
    remove(
        path,
        &settings,
        &root,
        || service.managed(),
        |state| {
            if settings.local.is_none() {
                onedrive_fuse::credentials::forget(state)?;
            }
            Ok(())
        },
    )?;
    println!("Removed the local profile. Cloud files and the mount folder are unchanged.");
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
    settings.check_snapshot(path)?;
    ensure!(
        !managed()?,
        "Stop the service and disable login startup before removing this profile."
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
    ensure!(
        auth_status::startup(root).is_none(),
        "Resolve the sign-in issue before removal."
    );
    for (dir, message) in [
        ("shared-edits", "Recover shared edits before removal."),
        (
            "local-only",
            "Move local-only files out of the mount before removal.",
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
    let index = root.join("index.sqlite");
    let db = Connection::open_with_flags(
        &index,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .context("Cannot verify the sync journal.")?;
    let blobs = {
        let tx = db.unchecked_transaction()?;
        verify(&tx).context("Profile removal blocked")?
    };
    let files = root.join("files");
    ensure!(
        files.symlink_metadata()?.is_dir(),
        "Invalid cache directory."
    );
    // Checkpoint the WAL before retiring the index. A concurrent reader
    // that prevents the switch must block removal before sign-out.
    let mode: String = db.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    ensure!(mode == "delete", "Sync journal busy. Retry later.");
    db.close().map_err(|(_, e)| e)?;
    // Keep a link until the configuration is gone. If unlinking the
    // configuration fails, the journal must remain available for retry.
    let backup = tempfile::tempdir_in(root)?;
    let saved = backup.path().join("index.sqlite");
    fs::hard_link(&index, &saved)?;
    forget(&root.canonicalize()?)?;
    for blob in blobs {
        match fs::remove_file(files.join(blob)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            result => result.context("Could not clear cached copies. Retry profile removal.")?,
        }
    }
    fs::remove_file(&index)?;
    if let Err(error) = fs::remove_file(path) {
        fs::hard_link(&saved, &index).context("Could not restore the sync journal")?;
        return Err(error).context("Cannot remove settings. Check permissions and retry.");
    }
    directory.sync_all()?;
    backup.close()?;
    lifecycle.sync_all()?;
    Ok(())
}

fn verify(tx: &Connection) -> Result<Vec<String>> {
    ensure!(
        tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
        "Cannot verify the sync journal."
    );
    let issue: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM files WHERE state IS NOT 'clean')
         OR EXISTS(SELECT 1 FROM pending_dirs)
         OR EXISTS(SELECT 1 FROM pending_moves)
         OR EXISTS(SELECT 1 FROM pending_deletes)
         OR EXISTS(SELECT 1 FROM upload_parent_conflicts)
         OR EXISTS(SELECT 1 FROM setup_pending)
         OR EXISTS(SELECT 1 FROM pins WHERE complete IS NOT 1)
         OR EXISTS(SELECT 1 FROM pin_failures)
         OR EXISTS(SELECT 1 FROM delete_notices WHERE at>=unixepoch()-86400)
         OR EXISTS(SELECT 1 FROM local_dirs)",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        !issue,
        "Resolve outstanding changes, conflicts, incomplete downloads or recent cancelled deletes. Check Sync status."
    );
    let blobs = tx
        .prepare("SELECT blob FROM files UNION SELECT blob FROM ranges")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        blobs.iter().all(|b| onedrive_fuse::drive::valid_name(b)),
        "Invalid cache entry."
    );
    Ok(blobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use onedrive_fuse::cache::Cache;

    #[test]
    fn rejects_unfinished_work_across_the_whole_journal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        drop(Cache::open(&state, 0)?);
        let db = Connection::open(state.join("index.sqlite"))?;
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
        let index = state.join("index.sqlite");
        let blob = state.join("files/blob");
        fs::write(&blob, "data")?;
        Connection::open(&index)?
            .execute_batch("INSERT INTO files VALUES('/a','/','blob',NULL,NULL,4,0,'queued',1)")?;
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
        fs::rename(moved, &path)?;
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
