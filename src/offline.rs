//! Explicit pins protect complete files independently of temporary open handles.
use crate::{
    cache::Cache,
    drive::{Drive, Item, Listing, Replacement, Version, error, space, valid_name},
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs::File, path::Path};

impl Cache {
    pub fn unpin(&self, path: &str) -> Result<()> {
        let count = self
            .db
            .lock()
            .execute("DELETE FROM pins WHERE path=?", [path])?;
        ensure!(count == 1, "No pin at that path");
        self.evict()
    }

    pub fn pin(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        ensure!(
            path == "/"
                || path
                    .strip_prefix('/')
                    .is_some_and(|s| s.split('/').all(valid_name)),
            "Use a mount-relative absolute path such as /Documents"
        );
        self.bind(drive)?;
        self.db
            .lock()
            .execute("INSERT OR REPLACE INTO pins VALUES(?,0)", [path])?;
        let mut pending = Vec::new();
        let mut files = Vec::new();
        if path == "/" {
            pending.push("/".to_owned());
        } else {
            let mut dir = "/".to_owned();
            for name in path[1..].split('/') {
                let listing = drive.list(&dir)?;
                self.store_directory(&dir, &listing)?;
                let item = listing.get(name).context("Pin target missing")?;
                dir = format!("{}/{name}", dir.trim_end_matches('/'));
                if dir == path {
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
        while let Some(dir) = pending.pop() {
            let listing = drive.list(&dir)?;
            self.store_directory(&dir, &listing)?;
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
        for (i, (name, item)) in files.into_iter().enumerate() {
            eprintln!("Pinning file {}/{} ({} bytes)", i + 1, count, item.size);
            ensure!(
                self.unsynced(&name)?.is_none(),
                "Resolve outstanding edits before pinning"
            );
            if self.cached(&name, Some(&item), false)?.is_none() {
                ensure!(
                    space(&self.blobs)?.1 >= item.size.saturating_add(1024 * 1024),
                    "Insufficient local space. Pin is incomplete."
                );
                self.acquire(drive, &name, Some(&item), false, false)?;
            }
            self.release(&name)?;
        }
        self.db
            .lock()
            .execute("UPDATE pins SET complete=1 WHERE path=?", [path])?;
        println!("Pinned {count} file(s).");
        Ok(())
    }

    pub fn offline(&self) -> Result<Box<dyn Drive>> {
        let id: String = self
            .db
            .lock()
            .query_row("SELECT identity FROM drive", [], |r| r.get(0))
            .context("Open this profile online first")?;
        self.directory("/", std::time::Duration::MAX)?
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
