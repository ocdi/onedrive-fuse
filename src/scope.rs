//! SQLite keys and inode paths are absolute within the drive. Only the
//! interface to a folder-scoped backend uses paths relative to its mount.
use crate::{
    cache::Cache,
    drive::{Drive, Folder, Listing, error, split, valid_name},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS setup_pending (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1)
        );
        CREATE TABLE IF NOT EXISTS mount_scope (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            identity TEXT NOT NULL, path TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mount_web (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            identity TEXT NOT NULL, url TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS folder_roots (
            path TEXT PRIMARY KEY, id TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS folder_root_id ON folder_roots(id);
    ",
    )?;
    Ok(())
}

pub(crate) fn last_scope(db: &Connection) -> Result<Option<(String, String)>> {
    // A newer `status` process may be inspecting an older running mount.
    if !db.table_exists(None, "mount_scope")? {
        return Ok(None);
    }
    Ok(db
        .query_row("SELECT identity,path FROM mount_scope", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?)
}

pub(crate) fn stored_drive(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row("SELECT identity FROM drive", [], |r| r.get(0))
        .optional()?)
}

/// Commands without a live drive (offline, unpin, status, rescue) refer to
/// the last successful selection. Older databases still use "/" as prefix.
pub(crate) fn selected(db: &Connection) -> Result<String> {
    Ok(last_scope(db)?.map_or_else(|| "/".into(), |(_, path)| path))
}

fn interrupted(db: &Connection) -> Result<bool> {
    Ok(
        db.query_row("SELECT EXISTS(SELECT 1 FROM setup_pending)", [], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) fn confirmed_selection(db: &Connection) -> Result<String> {
    ensure!(
        !interrupted(db)?,
        "Setup was interrupted. Mount this profile online before using the cached folder."
    );
    selected(db)
}

pub(crate) fn absolute(root: &str, path: &str) -> Result<String> {
    if path == "/" {
        return Ok(root.into());
    }
    ensure!(
        path.strip_prefix('/')
            .is_some_and(|s| s.split('/').all(valid_name)),
        "Use a mount-relative absolute path such as /Documents"
    );
    Ok(format!("{}{path}", root.trim_end_matches('/')))
}

pub(crate) fn relative<'a>(root: &str, path: &'a str) -> Result<&'a str> {
    if path == root {
        return Ok("/");
    }
    path.strip_prefix(root.trim_end_matches('/'))
        .filter(|tail| tail.starts_with('/') && tail[1..].split('/').all(valid_name))
        .ok_or_else(|| error(libc::EXDEV))
}

pub(crate) fn folder_path(chain: &[Folder]) -> Result<String> {
    let mut path = String::new();
    for folder in chain {
        ensure!(
            valid_name(&folder.name) && !folder.id.is_empty(),
            "Invalid cache folder"
        );
        path.push('/');
        path.push_str(&folder.name);
    }
    Ok(if path.is_empty() { "/".into() } else { path })
}

fn record_chain(tx: &Transaction<'_>, chain: &[Folder]) -> Result<()> {
    let mut path = String::new();
    for folder in chain {
        path.push('/');
        path.push_str(&folder.name);
        // A removed folder can be replaced at the same path, even between
        // polls. Never serve the previous folder's children in that case.
        let parent = split(&path).0;
        let replaced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM folder_roots WHERE path=?1 AND id<>?2
              UNION ALL SELECT 1 FROM members WHERE parent=?3 AND name=?4 AND id<>?2)",
            params![path, folder.id, parent, folder.name],
            |r| r.get(0),
        )?;
        if replaced {
            forget_folder(tx, &path)?;
            tx.execute("UPDATE directories SET checked=-2 WHERE path=?", [parent])?;
            // Until the parent is refreshed the new ID in folder_roots
            // supersedes the old membership, including on the next mount.
            tx.execute(
                "DELETE FROM members WHERE parent=? AND name=?",
                params![parent, folder.name],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO folder_roots VALUES(?,?)",
            params![path, folder.id],
        )?;
    }
    Ok(())
}

fn forget_folder(tx: &Transaction<'_>, path: &str) -> Result<()> {
    tx.execute(
        "UPDATE directories SET checked=-2 WHERE path=?1 OR (path>=?1||'/' AND path<?1||'0')",
        [path],
    )?;
    tx.execute(
        "DELETE FROM folder_roots WHERE path=?1 OR (path>=?1||'/' AND path<?1||'0')",
        [path],
    )?;
    Ok(())
}

/// On switching to a wider view the parent may be browsed for the first
/// time. Check its children against directly mounted IDs before reusing
/// snapshots, even if the next delta poll hasn't happened yet.
pub(crate) fn reconcile_listing(
    tx: &Transaction<'_>,
    parent: &str,
    entries: &Listing,
) -> Result<Vec<String>> {
    let mut detached = Vec::new();
    let prefix = format!("{}/", parent.trim_end_matches('/'));
    // Folder availability follows cached children, including directories
    // that haven't been opened in this session. A different ID at the
    // same name must never inherit the previous folder's cached subtree.
    let mut old = tx.prepare("SELECT name,id FROM members WHERE parent=? AND folder=1")?;
    for row in old.query_map([parent], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (name, id) = row?;
        if !entries
            .get(&name)
            .is_some_and(|child| child.folder && child.version.as_ref().is_some_and(|v| v.id == id))
        {
            let path = format!("{prefix}{name}");
            forget_folder(tx, &path)?;
            detached.push(path);
        }
    }
    let roots = tx
        .prepare("SELECT path,id FROM folder_roots WHERE instr(path,?)=1")?
        .query_map([prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (path, id) in roots {
        let (dir, name) = split(&path);
        if dir == parent
            && !entries.get(name).is_some_and(|child| {
                child.folder && child.version.as_ref().is_some_and(|v| v.id == id)
            })
        {
            forget_folder(tx, &path)?;
            detached.push(path);
        }
    }
    Ok(detached)
}

/// Upgrade old mount-relative keys exactly once. Stage keys outside the
/// absolute path namespace to avoid collisions such as /a and /a/a.
fn upgrade(tx: &Transaction<'_>, prefix: &str) -> Result<()> {
    ensure!(prefix != "/", "Missing legacy folder path");
    for (table, key) in [
        ("files", "path"),
        ("ranges", "path"),
        ("directories", "path"),
        ("members", "parent"),
        ("pending_dirs", "path"),
        ("pins", "path"),
        ("local_dirs", "path"),
    ] {
        tx.execute(&format!("UPDATE {table} SET {key}='!'||{key}"), [])?;
        tx.execute(
            &format!(
                "UPDATE {table} SET {key}=?1||CASE {key} WHEN '!/' THEN '' ELSE substr({key},2) END"
            ),
            [prefix],
        )?;
    }
    for table in ["files", "pending_dirs"] {
        tx.execute(
            &format!("UPDATE {table} SET parent=?1||CASE parent WHEN '/' THEN '' ELSE parent END"),
            [prefix],
        )?;
    }
    Ok(())
}

pub(crate) struct PendingSelection {
    identity: String,
    path: String,
    chain: Vec<Folder>,
    url: Option<String>,
}

impl Cache {
    pub fn with_profile_path(mut self, path: &std::path::Path) -> Self {
        self.profile_path = Some(path.to_owned());
        self
    }

    /// Validate the drive before saving credentials, but leave an existing
    /// offline selection alone until setup has actually saved the profile.
    /// Never hold a SQLite transaction across a keyring or profile write.
    /// Return the locked configuration directory after a successful rename,
    /// or None when mounting an unchanged profile.
    pub fn bind_for_setup<D: Drive>(
        &self,
        drive: &mut D,
        publishing: bool,
        save: impl FnOnce(&mut D) -> Result<Option<std::fs::File>>,
    ) -> Result<()> {
        let pending = self.bind_scope(drive, true)?;
        drive.save_login()?;
        // A crash between the TOML rename and SQLite commit must not expose
        // the old offline tree at the new mountpoint. Preserve any marker
        // from an earlier interrupted attempt until an online bind succeeds.
        let marked = publishing
            && pending.is_some()
            && self
                .db
                .lock()
                .execute("INSERT OR IGNORE INTO setup_pending VALUES(1)", [])?
                != 0;
        let directory = save(drive).or_else(|error| {
            if marked {
                self.db.lock().execute("DELETE FROM setup_pending", [])?;
            }
            Err(error)
        })?;
        if let Some(dir) = &directory {
            dir.sync_all().context("Profile replaced, but directory sync failed. Check the profile and mount online before using it offline.")?;
        }
        let result = self.finish_setup(pending);
        if directory.is_some() {
            result.context("Profile saved, but the offline folder could not be updated. Mount this profile online before using it offline.")
        } else {
            result
        }
    }

    fn finish_setup(&self, pending: Option<PendingSelection>) -> Result<()> {
        if let Some(PendingSelection {
            identity,
            path,
            chain,
            url,
        }) = pending
        {
            let mut db = self.db.lock();
            let tx = db.transaction()?;
            record_chain(&tx, &chain)?;
            Self::store_selection(&tx, &identity, &path, url.as_deref())?;
            tx.execute("DELETE FROM setup_pending", [])?;
            tx.commit()?;
            self.select(path)?;
        }
        Ok(())
    }

    pub(crate) fn bind_scope(
        &self,
        drive: &dyn Drive,
        setup: bool,
    ) -> Result<Option<PendingSelection>> {
        let (stored, last) = {
            let db = self.db.lock();
            (stored_drive(&db)?, last_scope(&db)?)
        };
        let identity = drive.identity();
        let stable = drive.drive_identity();
        if drive.offline() {
            ensure!(stored.as_ref() == Some(&identity), "Offline drive mismatch");
            self.select(confirmed_selection(&self.db.lock())?)?;
            return Ok(None);
        }
        if interrupted(&self.db.lock())? {
            // The previous rename may have succeeded without a durable
            // directory entry. Retry that sync even on an unchanged mount.
            let parent = self
                .profile_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .context("Setup was interrupted. Mount this profile online to recover.")?;
            std::fs::File::open(parent)?
                .sync_all()
                .context("Could not sync the profile directory during recovery")?;
        }
        if last.is_some() {
            ensure!(
                stored.as_ref() == Some(&stable),
                "State belongs to another account or drive. Choose another --profile or --state."
            );
        }
        let legacy = stored.as_deref().filter(|old| *old != stable);
        // Resolve by ID before taking the SQLite writer lock. An old cache can
        // be upgraded even if the first new mount is of the entire drive.
        let chain = if identity == stable {
            Vec::new()
        } else {
            drive.folder_chain(&identity)?
        };
        ensure!(
            identity == stable || !chain.is_empty(),
            "Missing mounted folder path"
        );
        let old_chain = legacy
            .filter(|old| *old != identity)
            .map(|old| drive.folder_chain(old))
            .transpose()?;
        let path = folder_path(&chain)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let previous = last.as_ref().map(|(id, _)| id).or(stored.as_ref());
        let changing = previous.is_some_and(|old| old != &identity)
            || last.as_ref().is_some_and(|(_, old)| old != &path);
        if changing {
            let dirty: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE state!='clean'
                   UNION ALL SELECT 1 FROM pending_times UNION ALL SELECT 1 FROM pending_dirs UNION ALL SELECT 1 FROM pending_moves
                   UNION ALL SELECT 1 FROM pending_deletes)",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                !dirty,
                "Sync or rescue outstanding edits in the previous folder before changing --folder"
            );
        }
        if let Some(legacy) = legacy {
            if let Some(old) = old_chain {
                let old_path = folder_path(&old)?;
                upgrade(&tx, &old_path)?;
                record_chain(&tx, &old)?;
                if setup {
                    Self::store_selection(&tx, legacy, &old_path, None)?;
                }
            } else {
                upgrade(&tx, &path)?;
                if setup {
                    Self::store_selection(&tx, legacy, &path, None)?;
                }
            }
            tx.execute("UPDATE drive SET identity=?", [&stable])?;
        } else if stored.is_none() {
            tx.execute("INSERT INTO drive VALUES(?)", [&stable])?;
        }
        let shadow: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_dirs WHERE path=?1 OR instr(?1,path||'/')=1)",
            [&path],
            |r| r.get(0),
        )?;
        ensure!(!shadow, "A local-only directory covers this mount path");
        // Recording a replacement child can invalidate the previous root's
        // offline listing. Even an unchanged folder can have a new web URL.
        if setup && previous.is_some() {
            ensure!(
                self.scope.get().is_none(),
                "Reopen the cache to change folders"
            );
            tx.commit()?;
            return Ok(Some(PendingSelection {
                identity,
                path,
                chain,
                url: drive.web_url().map(str::to_owned),
            }));
        }
        record_chain(&tx, &chain)?;
        Self::store_selection(&tx, &identity, &path, drive.web_url())?;
        tx.execute("DELETE FROM setup_pending", [])?;
        self.select(path)?;
        tx.commit()?;
        Ok(None)
    }

    fn store_selection(
        tx: &Transaction<'_>,
        identity: &str,
        path: &str,
        url: Option<&str>,
    ) -> Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO mount_scope VALUES(1,?,?)",
            params![identity, path],
        )?;
        // Keep mount_scope compatible with older clients. A reader can match
        // the identity even if an older mount subsequently changes folders.
        if let Some(url) = url {
            tx.execute(
                "INSERT OR REPLACE INTO mount_web VALUES(1,?,?)",
                params![identity, url],
            )?;
        } else {
            tx.execute("DELETE FROM mount_web", [])?;
        }
        Ok(())
    }

    fn select(&self, path: String) -> Result<()> {
        ensure!(
            path == "/"
                || path
                    .strip_prefix('/')
                    .is_some_and(|s| s.split('/').all(valid_name)),
            "Invalid mount scope"
        );
        ensure!(
            self.scope.get_or_init(|| path.clone()) == &path,
            "Reopen the cache to change folders"
        );
        Ok(())
    }

    pub(crate) fn root(&self) -> &str {
        self.scope.get().map_or("/", String::as_str)
    }

    /// Translate a drive-relative journal key to the selected mount's path.
    pub fn relative<'a>(&self, path: &'a str) -> Result<&'a str> {
        relative(self.root(), path)
    }
}
