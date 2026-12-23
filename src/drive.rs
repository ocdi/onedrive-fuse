use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;

pub fn error(code: i32) -> anyhow::Error {
    io::Error::from_raw_os_error(code).into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub id: String,
    pub etag: String,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub version: Option<Version>,
    pub folder: bool,
    pub size: u64,
    pub modified: SystemTime,
}

impl Item {
    pub fn local(file: &File) -> Result<Self> {
        let m = file.metadata()?;
        Ok(Self {
            version: None,
            folder: false,
            size: m.len(),
            modified: m.modified()?,
        })
    }
}

pub type Listing = BTreeMap<String, Item>;

pub trait Drive: Send + Sync {
    fn identity(&self) -> String;
    /// Persist a requested login only once the cache has verified the drive.
    fn save_login(&self) -> Result<()> {
        Ok(())
    }
    fn list(&self, path: &str) -> Result<Listing>;
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()>;
    /// Fill exactly `dest.len()` bytes from the specified version, or fail.
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()>;
    /// None means create exclusively. Some means replace only this version.
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item>;
    fn mkdir(&self, path: &str) -> Result<()>;
}

pub fn check(current: Option<&Item>, expected: Option<&Version>) -> Result<()> {
    if current.is_some_and(|i| i.folder) || current.and_then(|i| i.version.as_ref()) != expected {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

pub fn split(path: &str) -> (&str, &str) {
    let (parent, name) = path.rsplit_once('/').expect("absolute mount path");
    (if parent.is_empty() { "/" } else { parent }, name)
}

pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// For experiments on a private, trusted directory. No credentials required.
pub struct Local(pub PathBuf);

impl Local {
    fn path(&self, path: &str) -> Result<PathBuf> {
        let mut p = self.0.clone();
        for name in path.split('/').filter(|s| !s.is_empty()) {
            ensure!(valid_name(name), "Invalid component");
            p.push(name);
            if p.is_symlink() {
                bail!(error(libc::ELOOP));
            }
        }
        Ok(p)
    }

    fn item(p: &Path) -> Result<Item> {
        let m = p.symlink_metadata()?;
        ensure!(m.is_file() || m.is_dir(), "Unsupported file type");
        Ok(Item {
            version: Some(Version {
                id: format!("{}:{}", m.dev(), m.ino()),
                etag: format!("{}:{}:{}", m.ctime(), m.ctime_nsec(), m.len()),
            }),
            folder: m.is_dir(),
            size: m.len(),
            modified: m.modified()?,
        })
    }
}

impl Drive for Local {
    fn identity(&self) -> String {
        format!("local:{}", self.0.display())
    }

    fn list(&self, path: &str) -> Result<Listing> {
        let mut entries = Listing::new();
        for entry in fs::read_dir(self.path(path)?)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if (kind.is_file() || kind.is_dir())
                && let Ok(name) = entry.file_name().into_string()
            {
                entries.insert(name, Self::item(&entry.path())?);
            }
        }
        Ok(entries)
    }

    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        let p = self.path(path)?;
        io::copy(&mut File::open(&p)?, dest)?;
        check(Some(&Self::item(&p)?), Some(version))
    }

    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        let p = self.path(path)?;
        check(Some(&Self::item(&p)?), item.version.as_ref())?;
        File::open(&p)?.read_exact_at(dest, offset)?;
        check(Some(&Self::item(&p)?), item.version.as_ref())
    }

    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        let p = self.path(path)?;
        let mut tmp = NamedTempFile::new_in(p.parent().unwrap())?;
        io::copy(&mut File::open(source)?, &mut tmp)?;
        tmp.as_file().sync_all()?;
        let current = p.try_exists()?.then(|| Self::item(&p)).transpose()?;
        check(current.as_ref(), version)?;
        if version.is_some() {
            tmp.persist(&p)?;
        } else {
            tmp.persist_noclobber(&p)?;
        }
        Self::item(&p)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        Ok(fs::create_dir(self.path(path)?)?)
    }
}
