//! Shared by the CLI and tray. A default is a selection, never a storage path.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

pub const SELECTOR: &str = "default-profile";

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn marker(root: &Path) -> Result<Option<String>> {
    use rustix::{fs::OFlags, process::getuid};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let file = match fs::File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(root.join(SELECTOR))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == getuid().as_raw() && meta.mode() & 0o022 == 0,
        "Unsafe default profile selection"
    );
    let mut text = String::new();
    file.take(66).read_to_string(&mut text)?;
    let name = text.strip_suffix('\n').unwrap_or(&text);
    ensure!(valid_name(name), "Invalid default profile selection");
    Ok(Some(name.to_owned()))
}

pub fn selected(root: &Path) -> Result<Option<String>> {
    if let Some(name) = marker(root)? {
        ensure!(
            root.join(format!("profiles/{name}.toml")).try_exists()?,
            "Default profile unavailable. Choose a saved profile with pilvora --profile NAME set-default."
        );
        return Ok(Some(name));
    }
    // A single imported profile needs no marker. Never guess between accounts.
    let entries = match fs::read_dir(root.join("profiles")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut only = None;
    for entry in entries {
        let file = entry?.file_name();
        if let Some(name) = file
            .to_str()
            .and_then(|s| s.strip_suffix(".toml"))
            .filter(|s| valid_name(s))
        {
            ensure!(
                only.is_none(),
                "Choose a default with pilvora --profile NAME set-default, or specify --profile NAME."
            );
            only = Some(name.to_owned());
        }
    }
    Ok(only)
}

pub const MIGRATION: &str = ".profile-migration";

pub fn legacy_service(config: &Path) -> Result<bool> {
    use std::io::Read;
    let unit = config
        .with_file_name("systemd")
        .join("user/pilvora.service");
    match unit.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            let mut prefix = Vec::new();
            fs::File::open(unit)?.take(64).read_to_end(&mut prefix)?;
            Ok(prefix.starts_with(b"# Managed by pilvora service install\n"))
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn check_archive(base: &Path, name: &str) -> Result<()> {
    let archive = base.join("profiles").join(format!(".archived-{name}"));
    ensure!(
        matches!(archive.symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        "This profile name is reserved by archived data. Restore the archive or choose another name."
    );
    Ok(())
}

pub fn check_legacy(config: &Path, state: &Path) -> Result<()> {
    ensure!(
        !legacy_service(config)?,
        "Uninstall the old login service before migration. See the release notes."
    );
    for path in [
        config.join(MIGRATION),
        config.join("config.toml"),
        state.join("index.sqlite"),
        state.join("removing.sqlite"),
        state.join(".migrating"),
    ] {
        match path.symlink_metadata() {
            Ok(_) => anyhow::bail!(
                "Found an older unnamed profile or login service. Follow the named profile migration in the release notes before continuing."
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("Cannot check for an unnamed profile"),
        }
    }
    Ok(())
}

pub fn archive_identity(directory: &fs::Metadata, journal: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}-{}-{}-{}",
        directory.dev(),
        directory.ino(),
        journal.dev(),
        journal.ino()
    )
}
