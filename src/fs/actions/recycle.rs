//! Explicit Nautilus whole-tree recycling. A normal rmdir, a process name
//! and a Trash probe convey no consent to recycle unseen children.
use super::{Action, Actions, Report};
use crate::{
    deletes::Delete,
    drive::{Version, split},
    scope,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub(super) struct Ticket {
    nonce: String,
    path: String,
    version: Version,
    issued: Instant,
}

impl Actions {
    // Called under the namespace write lock before showing the prompt and
    // again after confirmation. Never replace the selection with a fresh
    // lookup by name if the original folder disappeared.
    fn tree_version(&self, path: &str) -> Result<Version> {
        let relative = self.cache.relative(path)?;
        ensure!(
            self.recycle_tree
                && !self.drive.offline()
                && !self.drive.disconnected()
                && relative != "/",
            "Unavailable"
        );
        // Allow a whole Trash directory, never its files/ or info/ subtree.
        // The lookup-only no_trash marker has no versioned folder entry.
        let (parent, selected) = split(relative);
        ensure!(
            selected != ".shared-dest"
                && !parent
                    .split('/')
                    .any(|s| s == ".Trash" || s.starts_with(".Trash-") || s == ".shared-dest"),
            "Protected path"
        );
        if let Some(shared) = &self.shared {
            shared.guard_mutation(relative, true)?;
        }
        self.cache.require_clean(path)?;
        {
            let db = self.cache.lookup.lock();
            // A stored empty shortcut map is the JSON object {}. Include
            // known shortcuts even if this mount has projection disabled.
            let protected: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_dirs WHERE path=?1 OR instr(?1,path||'/')=1 OR instr(path,?1||'/')=1
                 UNION ALL SELECT 1 FROM pins WHERE path=?1 OR instr(path,?1||'/')=1
                 UNION ALL SELECT 1 FROM directory_links WHERE (path=?1 OR (path>=?1||'/' AND path<?1||'0'))
                    AND CAST(links AS TEXT)!='{}')",
                [path], |r| r.get(0))?;
            ensure!(!protected, "Protected contents");
        }
        let (dir, name) = split(path);
        let parent = {
            let mut index = self.index.lock();
            ensure!(index.open_descendant(path).is_none(), "Open file");
            if let Some(node) = index.paths.get(path) {
                ensure!(node.live.lock().is_none(), "In use");
            }
            index.register(dir.into())
        };
        let listing = parent.listing.lock();
        let item = match listing.as_ref() {
            Some((_, items)) => items.get(name).cloned(),
            None => self
                .cache
                .browse_snapshot(dir)?
                .and_then(|mut s| s.items.remove(name)),
        };
        item.filter(|i| i.folder)
            .and_then(|i| i.version)
            .context("Folder unavailable")
    }

    pub(super) fn recycle(
        &self,
        action: Action,
        args: Vec<String>,
        pending: &mut Option<Ticket>,
        stop: &AtomicBool,
    ) -> Result<Report> {
        let relative = args.first().context("Select a folder")?;
        let path = scope::absolute(self.cache.root(), relative)?;
        let names = self.namespace.write();
        ensure!(!stop.load(Ordering::Acquire), "Stopping");
        if matches!(action, Action::PrepareRecycle) {
            ensure!(args.len() == 1, "Select one folder");
            let version = self.tree_version(&path)?;
            let nonce: String =
                self.cache
                    .lookup
                    .lock()
                    .query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))?;
            *pending = Some(Ticket {
                nonce: nonce.clone(),
                path,
                version,
                issued: Instant::now(),
            });
            return Ok(Report {
                ticket: Some(nonce),
                ..Report::default()
            });
        }
        let ticket = pending.take().context("Confirmation required")?;
        ensure!(
            matches!(action, Action::Recycle)
                && args.len() == 2
                && args[1] == ticket.nonce
                && ticket.issued.elapsed() < Duration::from_secs(120)
                && ticket.path == path
                && self.tree_version(&path)? == ticket.version,
            "Selection changed"
        );

        // The desktop server is already a worker. Publish a durable in-flight
        // reservation, then release the namespace for the entire Graph call.
        self.cache.reserve_tree(&path, &ticket.version)?;
        self.index.lock().relocate(&path, None);
        drop(names);
        let (dir, name) = split(&path);
        let parent = self.index.lock().register(dir.into());
        if let Some(notify) = self.notifier.get() {
            let _ = notify.inval_entry(parent.ino, OsStr::new(name));
        }
        let result = self.drive.recycle_tree(relative, &ticket.version);
        let names = self.namespace.write();
        let job = Delete {
            folder: true,
            version: ticket.version,
        };
        self.cache.finish_delete(&path, &job, &result)?;
        parent.invalidations.fetch_add(1, Ordering::Relaxed);
        let mut listing = parent.listing.lock();
        if result.is_err() {
            *listing = None;
        } else if let Some((_, items)) = listing.as_mut() {
            crate::moves::remove_source(items, name, &job.version);
        }
        drop(listing);
        drop(names);
        if let Some(notify) = self.notifier.get() {
            let _ = notify.inval_entry(parent.ino, OsStr::new(name));
            let _ = notify.inval_inode(parent.ino, -1, 0);
        }
        result?;
        Ok(Report {
            done: 1,
            ..Report::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::Cache,
        drive::{Drive, Item, Listing, Local, Replacement, error},
        fs::Mount,
    };
    use std::{
        fs::{self, File},
        path::Path,
    };

    struct RecycleDrive(Local);

    impl Drive for RecycleDrive {
        fn identity(&self) -> String {
            self.0.identity()
        }
        fn list(&self, path: &str) -> Result<Listing> {
            self.0.list(path)
        }
        fn can_recycle_tree(&self) -> bool {
            true
        }
        fn recycle_tree(&self, path: &str, version: &Version) -> Result<()> {
            assert!(path == "/tree" || path.starts_with("/.Trash-"));
            if self.existing_folder(path)?.version.as_ref() != Some(version) {
                return Err(error(libc::ESTALE));
            }
            fs::rename(self.0.0.join(&path[1..]), self.0.0.join("bin"))?;
            Ok(())
        }
        fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
            unreachable!()
        }
        fn read_range(&self, _: &str, _: &Item, _: u64, _: &mut [u8]) -> Result<()> {
            unreachable!()
        }
        fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
            unreachable!()
        }
        fn mkdir(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn rename(
            &self,
            _: &str,
            _: &str,
            _: &Version,
            _: Option<Replacement<'_>>,
        ) -> Result<Item> {
            unreachable!()
        }
        fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn confirmed_trash_recycle_requires_a_real_folder_and_keeps_restore_records_together()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        fs::create_dir(&remote)?;
        let mount = Mount::new(
            Box::new(RecycleDrive(Local(remote.clone()))),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_no_trash(true);
        let actions = Actions::new(&mount);
        let path = mount.trash_probe.as_deref().unwrap();
        let trash = remote.join(&path[1..]);
        let refresh = |dir| {
            actions
                .cache
                .store_directory(dir, &actions.drive.list(dir)?)
        };
        refresh("/")?;
        assert!(actions.tree_version(path).is_err());
        fs::create_dir_all(trash.join("files"))?;
        fs::create_dir(trash.join("info"))?;
        fs::write(trash.join("files/a"), "saved")?;
        fs::write(trash.join("info/a.trashinfo"), "metadata")?;
        refresh("/")?;
        refresh(path)?;
        for name in ["files", "info"] {
            assert!(actions.tree_version(&format!("{path}/{name}")).is_err());
        }
        let mut pending = None;
        let stop = AtomicBool::new(false);
        let ticket = actions
            .recycle(
                Action::PrepareRecycle,
                vec![path.into()],
                &mut pending,
                &stop,
            )?
            .ticket
            .unwrap();
        actions.recycle(
            Action::Recycle,
            vec![path.into(), ticket],
            &mut pending,
            &stop,
        )?;
        assert!(actions.tree_version(path).is_err());
        assert_eq!(fs::read(remote.join("bin/files/a"))?, b"saved");
        assert_eq!(fs::read(remote.join("bin/info/a.trashinfo"))?, b"metadata");
        Ok(())
    }

    #[test]
    fn whole_tree_requires_a_fresh_single_use_confirmation_and_a_clean_branch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        fs::create_dir_all(remote.join("tree/nested"))?;
        fs::write(remote.join("tree/nested/file"), "saved")?;
        let state = tmp.path().join("state");
        let mount = Mount::new(
            Box::new(RecycleDrive(Local(remote.clone()))),
            Cache::open(&state, 0)?,
            true,
            Duration::from_secs(60),
        )?;
        let actions = Actions::new(&mount);
        let stop = AtomicBool::new(false);
        let refresh = || {
            actions
                .cache
                .store_directory("/", &actions.drive.list("/")?)
        };
        refresh()?;
        let mut pending = None;
        let prepare = |p: &mut Option<Ticket>| {
            actions.recycle(Action::PrepareRecycle, vec!["/tree".into()], p, &stop)
        };
        let confirm = |p: &mut Option<Ticket>, ticket: String| {
            actions.recycle(Action::Recycle, vec!["/tree".into(), ticket], p, &stop)
        };
        assert!(actions.tree_version("/").is_err());
        assert!(confirm(&mut pending, "invalid".into()).is_err());
        let ticket = prepare(&mut pending)?.ticket.unwrap();
        pending.as_mut().unwrap().issued -= Duration::from_secs(121);
        assert!(confirm(&mut pending, ticket).is_err());
        let ticket = prepare(&mut pending)?.ticket.unwrap();
        actions.cache.queue_folder("/tree/new")?;
        assert!(confirm(&mut pending, ticket).is_err());
        assert!(actions.cache.cancel_folder("/tree/new")?);
        let ticket = prepare(&mut pending)?.ticket.unwrap();
        fs::rename(remote.join("tree"), remote.join("other"))?;
        fs::create_dir(remote.join("tree"))?;
        assert!(confirm(&mut pending, ticket).is_err());
        assert!(remote.join("tree").exists() && !remote.join("bin").exists());
        assert!(Cache::live_report(&state)?.deletes.is_empty());
        fs::remove_dir(remote.join("tree"))?;
        fs::rename(remote.join("other"), remote.join("tree"))?;
        refresh()?;
        let ticket = prepare(&mut pending)?.ticket.unwrap();
        assert_eq!(confirm(&mut pending, ticket.clone())?.done, 1);
        assert!(confirm(&mut pending, ticket).is_err());
        assert_eq!(fs::read(remote.join("bin/nested/file"))?, b"saved");
        assert!(
            !actions
                .cache
                .browse_snapshot("/")?
                .unwrap()
                .items
                .contains_key("tree")
        );
        assert!(Cache::live_report(&state)?.delete_notices.is_empty());
        Ok(())
    }
}
