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
        self.remove_pin(&absolute)?;
        self.evict()
    }

    /// A live Unpin changes protection only. Normal cache pressure can
    /// evict the file later; explicit Free up space first verifies it online.
    pub(crate) fn remove_pin(&self, absolute: &str) -> Result<()> {
        let count = self
            .db
            .lock()
            .execute("DELETE FROM pins WHERE path=?", [absolute])?;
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
            "DELETE FROM pins WHERE path=? AND EXISTS (
                SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                WHERE m.parent=? AND m.name=? AND m.id=? AND m.folder=?
                AND (d.checked>=0 OR (d.checked=-1 AND ?)))",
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
            |dir| {
                let listing = drive.list(self.relative(dir)?)?;
                self.store_directory(dir, &listing)?;
                Ok(listing)
            },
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
        mut list: impl FnMut(&str) -> Result<Listing>,
        resume: Option<i64>,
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
            pending.push(self.root().to_owned());
        } else {
            let mut dir = self.root().to_owned();
            for name in path[1..].split('/') {
                let listing = list(&dir)?;
                let item = listing.get(name).context("Pin target missing")?;
                dir = format!("{}/{name}", dir.trim_end_matches('/'));
                if dir == absolute {
                    if item.folder {
                        pending.push(dir.clone());
                    } else {
                        files.push((dir.clone(), item.clone()));
                    }
                } else {
                    ensure!(item.folder, "Expected a directory");
                }
            }
        }
        let row = {
            let db = self.db.lock();
            if let Some(row) = resume {
                ensure!(
                    db.prepare("SELECT 1 FROM pins WHERE path=? AND rowid=? AND complete=0")?
                        .exists(rusqlite::params![absolute, row])?,
                    "Pin changed"
                );
                row
            } else {
                db.execute("INSERT OR REPLACE INTO pins VALUES(?,0)", [&absolute])?;
                db.last_insert_rowid()
            }
        };
        if let Some(p) = self.pin_progress.lock().as_mut() {
            p.row = row;
        }
        while let Some(dir) = pending.pop() {
            let listing = list(&dir)?;
            for (name, item) in listing {
                let child = format!("{}/{name}", dir.trim_end_matches('/'));
                if item.folder {
                    pending.push(child);
                } else {
                    files.push((child, item));
                }
            }
        }
        let count = files.len();
        save(&files)?;
        ensure!(
            self.db.lock().execute(
                "UPDATE pins SET complete=1 WHERE path=? AND rowid=?",
                rusqlite::params![absolute, row]
            )? == 1,
            "Pin removed"
        );
        Ok(count)
    }

    pub fn offline(&self) -> Result<Box<dyn Drive>> {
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
