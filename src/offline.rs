//! Explicit pins protect complete files independently of temporary open handles.
use crate::{
    cache::Cache,
    drive::{Drive, Item, Listing, Replacement, Version, error},
    scope,
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs::File, path::Path};

impl Cache {
    pub fn unpin(&self, path: &str) -> Result<()> {
        let absolute = scope::absolute(&scope::selected(&self.db.lock())?, path)?;
        // An explicit unmounted cancellation names the request by path,
        // even when the original item is no longer listed.
        let count = self
            .db
            .lock()
            .execute("DELETE FROM pins WHERE path=?", [&absolute])?;
        ensure!(count == 1, "No pin at that path");
        self.evict()
    }

    /// A live Unpin changes protection only. Normal cache pressure can
    /// evict the file later; explicit Free up space first verifies it online.
    pub(crate) fn remove_pin(&self, absolute: &str) -> Result<()> {
        let (parent, name) = crate::drive::split(absolute);
        let count = self.db.lock().execute(
            "DELETE FROM pins WHERE path=?1 AND (complete<>2 OR EXISTS (
                SELECT 1 FROM pin_targets t JOIN members m ON m.id=t.id AND m.folder=t.folder
                WHERE t.path=?1 AND m.parent=?2 AND m.name=?3))",
            rusqlite::params![absolute, parent, name],
        )?;
        ensure!(count == 1, "No pin at that path");
        Ok(())
    }

    pub(crate) fn remove_selected_pin(
        &self,
        path: &str,
        id: &str,
        folder: bool,
        offline: bool,
    ) -> Result<()> {
        let (parent, name) = crate::drive::split(path);
        // Test identity and delete in one statement, even if the listing
        // changed while waiting for the namespace lock.
        let count = self.db.lock().execute(
            "DELETE FROM pins WHERE path=?1 AND (complete<>2 OR EXISTS (
                SELECT 1 FROM pin_targets WHERE path=?1 AND id=?4 AND folder=?5))
             AND EXISTS (
                SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                WHERE m.parent=?2 AND m.name=?3 AND m.id=?4 AND m.folder=?5
                AND (d.checked>=0 OR (d.checked=-1 AND ?6)))",
            rusqlite::params![path, parent, name, id, folder, offline],
        )?;
        ensure!(count == 1, "Pin or selection changed");
        Ok(())
    }

    pub fn pin(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        let count = self.pin_with_progress(drive, path, |i, count, size| {
            eprintln!("Pinning file {i}/{count} ({size} bytes)");
        })?;
        println!("Pinned {count} file(s).");
        Ok(())
    }

    pub fn pin_with_progress(
        &self,
        drive: &dyn Drive,
        path: &str,
        mut progress: impl FnMut(usize, usize, u64),
    ) -> Result<usize> {
        self.bind(drive)?;
        self.pin_tree(
            path,
            |dir, _| {
                let listing = drive.list(self.relative(dir)?)?;
                self.store_directory(dir, &listing)?;
                Ok(listing)
            },
            None,
            None,
            |files| {
                for (i, (name, item)) in files.iter().enumerate() {
                    progress(i + 1, files.len(), item.size);
                    ensure!(
                        self.unsynced(name)?.is_none(),
                        "Resolve outstanding edits before pinning"
                    );
                    if self.cached(name, Some(item), false)?.is_none() {
                        self.acquire(drive, name, Some(item), false, false)?;
                    }
                    self.release(name)?;
                }
                Ok(())
            },
        )
    }

    /// Both the unmounted CLI and the live mount use the same persistent
    /// snapshot and incomplete-pin semantics. The mount guards publication.
    pub(crate) fn pin_tree(
        &self,
        path: &str,
        mut list: impl FnMut(&str, Option<&str>) -> Result<Listing>,
        resume: Option<i64>,
        expected: Option<&(String, bool)>,
        save: impl FnOnce(&[(String, Item)]) -> Result<()>,
    ) -> Result<usize> {
        let absolute = scope::absolute(self.root(), path)?;
        self.require_no_deletes(&absolute)?;
        ensure!(
            self.pending_moves()?.iter().all(|job| {
                !Path::new(&job.source).starts_with(&absolute)
                    && !Path::new(&job.path).starts_with(&absolute)
            }),
            "Sync pending moves before pinning this path"
        );
        ensure!(
            self.pending_folders()?.iter().all(|(folder, _)| {
                !Path::new(folder).starts_with(&absolute)
                    && !Path::new(&absolute).starts_with(folder)
            }),
            "Sync pending folders before pinning this path"
        );
        let mut pending = Vec::new();
        let mut files = Vec::new();
        if path == "/" {
            ensure!(expected.is_none(), "Cannot select the mount root");
            pending.push((self.root().to_owned(), None));
        } else {
            let mut dir = self.root().to_owned();
            for name in path[1..].split('/') {
                let listing = list(&dir, None)?;
                let item = listing.get(name).context("Pin target missing")?;
                dir = format!("{}/{name}", dir.trim_end_matches('/'));
                if dir == absolute {
                    if let Some((id, folder)) = expected {
                        ensure!(
                            item.folder == *folder
                                && item.version.as_ref().is_some_and(|v| v.id == *id),
                            "Selection changed"
                        );
                    }
                    if item.folder {
                        pending.push((dir.clone(), expected.map(|(id, _)| id.clone())));
                    } else {
                        files.push((dir.clone(), item.clone()));
                    }
                } else {
                    ensure!(item.folder, "Expected a directory");
                }
            }
        }
        let (parent, name) = crate::drive::split(&absolute);
        // Persist before walking children so a failed listing or restart
        // can resume with the same target. Legacy workers only claim 0.
        let pending_state = if expected.is_some() { 2 } else { 0 };
        let row = {
            let mut db = self.db.lock();
            let row = if let Some(row) = resume {
                ensure!(
                    db.prepare("SELECT 1 FROM pins p LEFT JOIN pin_targets t ON t.path=p.path
                        WHERE p.path=? AND p.rowid=? AND p.complete=? AND t.id IS ? AND t.folder IS ?")?
                        .exists(rusqlite::params![absolute, row, pending_state, expected.map(|t| &t.0), expected.map(|t| t.1)])?,
                    "Pin changed"
                );
                row
            } else {
                let tx = db.transaction()?;
                // A path-only retry or a new occupant must never discard
                // the identity that an interrupted request will resume.
                ensure!(!tx.prepare("SELECT 1 FROM pins WHERE path=?1 AND complete=2
                    AND NOT EXISTS (SELECT 1 FROM pin_targets WHERE path=?1 AND id=?2 AND folder=?3)")?
                    .exists(rusqlite::params![absolute, expected.map(|t| &t.0), expected.map(|t| t.1)])?,
                    "A download is pending for the original item. Remount online with delta polling to resume, or explicitly cancel with cache unpin before pinning another item.");
                tx.execute(
                    "INSERT OR REPLACE INTO pins VALUES(?,?)",
                    rusqlite::params![absolute, pending_state],
                )?;
                let row = tx.last_insert_rowid();
                if let Some((id, folder)) = expected {
                    tx.execute(
                        "INSERT INTO pin_targets VALUES(?,?,?)",
                        rusqlite::params![absolute, id, folder],
                    )?;
                }
                tx.commit()?;
                row
            };
            drop(db);
            if let Some(p) = self.pin_progress.lock().as_mut() {
                p.row = row;
            }
            row
        };
        while let Some((dir, id)) = pending.pop() {
            let listing = list(&dir, id.as_deref())?;
            for (name, item) in listing {
                let child = format!("{}/{name}", dir.trim_end_matches('/'));
                if item.folder {
                    let child_id = if expected.is_some() {
                        Some(item.version.context("Missing folder identity")?.id)
                    } else {
                        None
                    };
                    pending.push((child, child_id));
                } else {
                    files.push((child, item));
                }
            }
        }
        let count = files.len();
        save(&files)?;
        ensure!(
            self.db.lock().execute(
                "UPDATE pins SET complete=1 WHERE path=?1 AND rowid=?2 AND complete=?7 AND
                 (?3 IS NULL OR EXISTS(SELECT 1 FROM members m JOIN pin_targets t
                  ON t.path=?1 AND t.id=m.id AND t.folder=m.folder
                  WHERE m.parent=?4 AND m.name=?5 AND m.id=?3 AND m.folder=?6))",
                rusqlite::params![
                    absolute,
                    row,
                    expected.map(|t| &t.0),
                    parent,
                    name,
                    expected.map(|t| t.1),
                    pending_state
                ]
            )? == 1,
            "Pin removed"
        );
        let total = files
            .iter()
            .try_fold(0u64, |n, (_, item)| n.checked_add(item.size));
        Self::completed_size(&self.db.lock(), "pin", &absolute, None, total);
        Ok(count)
    }

    pub fn offline(&self) -> Result<Box<dyn Drive>> {
        anyhow::ensure!(
            !self
                .db
                .lock()
                .query_row("SELECT EXISTS(SELECT 1 FROM setup_pending)", [], |r| r
                    .get::<_, bool>(0))?,
            "Setup was interrupted. Mount this profile online before using it offline."
        );
        let id: String = self
            .db
            .lock()
            .query_row("SELECT identity FROM drive", [], |r| r.get(0))
            .context("Open this profile online first")?;
        let root = scope::selected(&self.db.lock())?;
        self.directory(&root, std::time::Duration::MAX)?
            .context("Browse or pin the root online first")?;
        Ok(Box::new(Offline(id)))
    }
}

struct Offline(String);
impl Drive for Offline {
    fn identity(&self) -> String {
        self.0.clone()
    }
    fn offline(&self) -> bool {
        true
    }
    fn list(&self, _: &str) -> Result<Listing> {
        bail!(error(libc::ENETDOWN))
    }
    fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
        bail!(error(libc::ENETDOWN))
    }
    fn read_range(&self, _: &str, _: &Item, _: u64, _: &mut [u8]) -> Result<()> {
        bail!(error(libc::ENETDOWN))
    }
    fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
        bail!(error(libc::ENETDOWN))
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        bail!(error(libc::ENETDOWN))
    }
    fn rename(&self, _: &str, _: &str, _: &Version, _: Option<Replacement<'_>>) -> Result<Item> {
        bail!(error(libc::ENETDOWN))
    }
    fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
        bail!(error(libc::ENETDOWN))
    }
}
