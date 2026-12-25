//! Shared by the mount, CLI and tray. A live writer holds an exclusive
//! lock from before publication until its working directory is removed.
use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

pub fn retained(root: &Path) -> io::Result<Vec<PathBuf>> {
    let dir = root.join("shared-edits");
    let mut copies = Vec::new();
    match dir.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(copies),
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("Invalid shared edit directory")),
        Err(e) => return Err(e),
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"edit-")
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let data = entry.path().join("data");
        if !data.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let file = match File::open(&data) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        match file.try_lock_shared() {
            Ok(()) => {
                if data.try_exists()? {
                    copies.push(data);
                }
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(copies)
}
