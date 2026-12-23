use anyhow::Result;
use onedrive_fuse::drive::{Drive, Local, Replacement};
use std::fs;

#[test]
fn stale_versions_and_unexpected_destinations_preserve_both_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().to_owned());
    let source = drive.0.join("source");
    let target = drive.0.join("target");
    fs::write(&source, "new")?;
    fs::write(&target, "original")?;
    let items = drive.list("/")?;
    let from = items["source"].version.as_ref().unwrap();
    let to = items["target"].version.as_ref().unwrap();
    assert!(drive.rename("/source", "/target", from, None).is_err());
    fs::write(&target, "changed remotely")?;
    let replace = Replacement {
        target: to,
        contents: &source,
    };
    assert!(
        drive
            .rename("/source", "/target", from, Some(replace))
            .is_err()
    );
    fs::write(&source, "also changed")?;
    assert!(drive.rename("/source", "/other", from, None).is_err());
    assert!(drive.remove_file("/source", from).is_err());
    assert_eq!(fs::read(&source)?, b"also changed");
    assert_eq!(fs::read(&target)?, b"changed remotely");
    assert!(!drive.0.join("other").exists());
    Ok(())
}
