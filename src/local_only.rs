//! Explicit local directory roots are durable even when the rules change.
use crate::{
    cache::Cache,
    drive::{Listing, Local, error, split, valid_name},
};
use anyhow::{Result, bail, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use parking_lot::RwLock;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub struct Rules {
    names: Vec<String>,
    patterns: Gitignore,
}

impl Rules {
    pub fn new(names: Vec<String>, file: Option<&Path>) -> Result<Self> {
        ensure!(
            names.iter().all(|s| valid_name(s)),
            "local_only entries must be directory names"
        );
        let mut builder = GitignoreBuilder::new("/");
        if let Some(file) = file {
            // Explicit user-selected policy; never apply untrusted remote rules.
            for line in fs::read_to_string(file)?.lines() {
                builder.add_line(None, line)?;
            }
        }
        Ok(Self {
            names,
            patterns: builder.build()?,
        })
    }

    /// Preview assumes the directory chain is being created from scratch.
    /// A negation cannot take a child out of a local-only directory.
    pub fn excluded(&self, path: &str) -> Result<bool> {
        let relative = path.strip_prefix('/').unwrap_or(path);
        let clean = relative.strip_suffix('/').unwrap_or(relative);
        ensure!(
            clean.split('/').all(valid_name),
            "Expected a mount path without . or .."
        );
        Ok(relative
            .match_indices('/')
            .any(|(i, _)| self.matches(&relative[..i])))
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        let relative = path.trim_start_matches('/');
        !relative.is_empty()
            && (self
                .names
                .iter()
                .any(|name| name == relative.rsplit('/').next().unwrap())
                || self.patterns.matched(relative, true).is_ignore())
    }
}

pub(crate) struct Overlay {
    roots: RwLock<BTreeMap<String, PathBuf>>,
    pub rules: Rules,
}

impl Overlay {
    pub fn load(cache: &Cache, rules: Rules) -> Result<Self> {
        let db = cache.db.lock();
        let roots = db
            .prepare("SELECT path,dir FROM local_dirs")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        let mut paths = BTreeMap::new();
        for (path, name) in roots {
            ensure!(valid_name(&name), "Invalid local directory");
            let parent = cache.blobs.with_file_name("local-only");
            ensure!(
                parent.symlink_metadata()?.is_dir(),
                "Invalid local-only store"
            );
            let base = parent.join(name);
            ensure!(base.symlink_metadata()?.is_dir(), "Missing local directory");
            paths.insert(path, base);
        }
        Ok(Self {
            roots: RwLock::new(paths),
            rules,
        })
    }

    pub fn path(&self, path: &str) -> Result<Option<PathBuf>> {
        let roots = self.roots.read();
        for (root, base) in roots.iter() {
            if path == root {
                return Ok(Some(base.clone()));
            }
            if let Some(tail) = path.strip_prefix(root).filter(|s| s.starts_with('/')) {
                return Ok(Some(Local(base.clone()).path(tail)?));
            }
        }
        Ok(None)
    }

    pub fn contains_root(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        self.roots
            .read()
            .keys()
            .any(|p| p == path || p.starts_with(&prefix))
    }

    pub fn merge(&self, path: &str, listing: &mut Listing) -> Result<()> {
        for (root, dir) in self.roots.read().iter() {
            let (parent, name) = split(root);
            if parent == path && listing.insert(name.into(), Local::item(dir)?).is_some() {
                event!("local-only directory shadows a remote name");
            }
        }
        Ok(())
    }

    pub fn create(&self, cache: &Cache, path: &str) -> Result<()> {
        if self.contains_root(path) {
            bail!(error(libc::EBUSY));
        }
        cache.require_clean(path)?;
        let parent = cache.blobs.with_file_name("local-only");
        fs::create_dir_all(&parent)?;
        ensure!(
            parent.symlink_metadata()?.is_dir(),
            "Invalid local-only store"
        );
        let dir = tempfile::Builder::new()
            .prefix("tree-")
            .tempdir_in(&parent)?;
        fs::File::open(&parent)?.sync_all()?;
        let mut roots = self.roots.write();
        cache.db.lock().execute(
            "INSERT INTO local_dirs VALUES(?,?)",
            [path, dir.path().file_name().unwrap().to_str().unwrap()],
        )?;
        roots.insert(path.into(), dir.keep());
        Ok(())
    }

    pub fn rmdir(&self, cache: &Cache, path: &str, dir: &Path) -> Result<()> {
        let mut roots = self.roots.write();
        if roots.contains_key(path) {
            if dir.read_dir()?.next().is_some() {
                bail!(error(libc::ENOTEMPTY));
            }
            // Leave at most an empty private directory on a crash.
            cache
                .db
                .lock()
                .execute("DELETE FROM local_dirs WHERE path=?", [path])?;
            roots.remove(path);
        }
        Ok(fs::remove_dir(dir)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_ignore_policy_and_directory_names() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        fs::write(file.path(), "/generated/\n*.scratch/\n!keep.scratch/\n")?;
        let rules = Rules::new(vec!["target".into()], Some(file.path()))?;
        assert!(rules.excluded("/project/target/out")?);
        assert!(rules.excluded("/generated/child")?);
        assert!(rules.excluded("target/")?);
        assert!(!rules.excluded("/target")?);
        assert!(rules.excluded("/project/../target/").is_err());
        assert!(rules.matches("/project/lib.scratch"));
        assert!(!rules.matches("/project/keep.scratch"));
        assert!(!rules.matches("/project/generated"));
        Ok(())
    }
}
