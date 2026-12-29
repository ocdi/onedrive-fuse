//! Profile preferences that can be saved without signing in or opening the cache.
use crate::profiles::{config_home, private_file, valid_name};
use crate::setup_protocol::{Account, Indexing, Options};
use anyhow::{Context, Result, ensure};
use std::io::Write;
use std::path::PathBuf;
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    None,
    Preferences,
    Setup,
}

pub fn changes(before: &(Account, Options), account: &Account, options: &Options) -> Change {
    let (original, saved) = before;
    if account != original
        || options.folder != saved.folder
        || options.mountpoint != saved.mountpoint
        || options.pin
        || options.login != saved.login
        || options.mount != saved.mount
    {
        Change::Setup
    } else if options != saved {
        Change::Preferences
    } else {
        Change::None
    }
}

pub struct ProfileFile {
    path: PathBuf,
    original: String,
}

// The installed login service has its own copy of the CLI. Check that copy
// before adding settings a previous release might reject on its next start.
pub fn check_service(binary: &std::path::Path, saved: &Options, options: &Options) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let required = [
        (saved.indexing != options.indexing, "--index-selected"),
        (
            saved.cloud_thumbnails != options.cloud_thumbnails,
            "--cloud-thumbnails",
        ),
        (
            saved.thumbnail_limit != options.thumbnail_limit,
            "--thumbnail-limit",
        ),
        (saved.no_trash != options.no_trash, "--no-trash"),
        (
            saved.cache_free_percent != options.cache_free_percent
                && options.cache_free_percent.is_some(),
            "--cache-free-percent",
        ),
    ];
    if !required.iter().any(|(changed, _)| *changed) {
        return Ok(());
    }
    const UPDATE: &str =
        "Update this profile’s installed login service before saving these settings.";
    let meta = binary.symlink_metadata().context(UPDATE)?;
    ensure!(
        meta.is_file()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & 0o022 == 0,
        UPDATE
    );
    let output = std::process::Command::new(binary)
        .args(["mount", "--help"])
        .output()
        .context(UPDATE)?;
    let help = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success()
            && required
                .iter()
                .all(|(changed, flag)| !changed || help.split_whitespace().any(|arg| arg == *flag)),
        UPDATE
    );
    Ok(())
}

impl ProfileFile {
    pub fn open(name: Option<&str>) -> Result<Self> {
        let root = config_home()?.join("onedrive-fuse");
        let path = match name {
            Some(name) => {
                ensure!(valid_name(name), "Invalid profile name");
                root.join(format!("profiles/{name}.toml"))
            }
            None => root.join("config.toml"),
        };
        Self::load(path)
    }

    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let original = private_file(&path)?;
        Ok(Self { path, original })
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            private_file(&self.path)? == self.original,
            "Profile changed. Reopen Settings before saving."
        );
        Ok(())
    }

    pub fn save(&self, saved: &Options, options: &Options) -> Result<()> {
        let mut doc = self
            .original
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Cannot edit this profile."))?;
        let mut set = |key: &str, mut value: Value| {
            if let Some(old) = doc.get(key).and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            doc[key] = Item::Value(value);
        };
        if saved.cache_mib != options.cache_mib {
            set("cache_mib", i64::from(options.cache_mib).into());
        }
        if saved.cloud_thumbnails != options.cloud_thumbnails {
            set(
                "cloud_thumbnails",
                options
                    .cloud_thumbnails
                    .context("Missing thumbnail setting")?
                    .into(),
            );
        }
        if saved.thumbnail_limit != options.thumbnail_limit {
            set(
                "thumbnail_limit",
                i64::from(
                    options
                        .thumbnail_limit
                        .context("Missing thumbnail limit")?
                        .get(),
                )
                .into(),
            );
        }
        if saved.no_trash != options.no_trash {
            set(
                "no_trash",
                options.no_trash.context("Missing Trash setting")?.into(),
            );
        }
        if saved.indexing != options.indexing {
            let choice = match options.indexing.context("Missing indexing setting")? {
                Indexing::ExcludeAll => "exclude-all",
                Indexing::Selected => "selected",
                Indexing::Allow => "allow",
            };
            set("indexing", choice.into());
        }
        if saved.cache_free_percent != options.cache_free_percent
            && let Some(percent) = options.cache_free_percent
        {
            set("cache_free_percent", i64::from(percent).into());
        }
        if saved.indexing != options.indexing {
            doc.remove("prevent_indexing");
        }
        if saved.cache_free_percent.is_some() && options.cache_free_percent.is_none() {
            doc.remove("cache_free_percent");
        }
        let dir = self.path.parent().context("Missing profile directory")?;
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(doc.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        // Setup locks the same directory across profile replacement.
        let directory = std::fs::File::open(dir)?;
        directory
            .try_lock()
            .context("Configuration busy; retry saving")?;
        self.check()?;
        file.persist(&self.path)?;
        directory.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (Account, Options) {
        serde_json::from_str(r#"[{"client_id":"test","tenant":"common","mode":"write-back","remember":true,"fresh":false},
            {"folder":"/","mountpoint":"~/Drive","cache_mib":512,"cache_free_percent":17,"mount":true,"login":true,"pin":false,
            "indexing":"exclude-all","thumbnail_limit":321,"cloud_thumbnails":false,"no_trash":false}]"#).unwrap()
    }

    #[test]
    fn installed_service_must_support_indexing_before_a_direct_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("service");
        let (_, saved) = fixture();
        let mut options = saved.clone();
        options.indexing = Some(Indexing::Selected);
        fs::write(&binary, "#!/bin/sh\necho --prevent-indexing\n")?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
        assert!(check_service(&binary, &saved, &options).is_err());
        fs::write(&binary, "#!/bin/sh\necho --index-selected\n")?;
        check_service(&binary, &saved, &options)
    }

    #[test]
    fn only_preferences_can_be_deferred() {
        let before = fixture();
        let (mut account, mut options) = before.clone();
        assert_eq!(changes(&before, &account, &options), Change::None);
        options.no_trash = Some(true);
        assert_eq!(changes(&before, &account, &options), Change::Preferences);
        account.fresh = true;
        assert_eq!(changes(&before, &account, &options), Change::Setup);
        account.fresh = false;
        options.folder = "/Other".into();
        assert_eq!(changes(&before, &account, &options), Change::Setup);
    }

    #[test]
    fn storage_preserves_profile_and_detects_external_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.toml");
        let original = "# account\nfolder = '/test'\ncache_mib = 512 # fixed\ncache_free_percent = 17\nprevent_indexing = true\n";
        fs::write(&path, original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let profile = ProfileFile::load(path.clone())?;
        let (_, before) = fixture();
        let mut after = before.clone();
        after.cache_free_percent = None;
        after.cache_mib = 2048;
        after.indexing = Some(Indexing::Selected);
        after.no_trash = Some(true);
        after.cloud_thumbnails = Some(true);
        after.thumbnail_limit = 1234u16.try_into().ok();
        let writer = fs::File::open(dir.path())?;
        writer.try_lock()?;
        assert!(profile.save(&before, &after).is_err());
        assert_eq!(fs::read_to_string(&path)?, original);
        drop(writer);
        profile.save(&before, &after)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.starts_with("# account\nfolder = '/test'\ncache_mib = 2048 # fixed"));
        let doc = text.parse::<DocumentMut>()?;
        assert!(!doc.contains_key("prevent_indexing") && !doc.contains_key("cache_free_percent"));
        assert_eq!(doc["indexing"].as_str(), Some("selected"));
        assert_eq!(doc["no_trash"].as_bool(), Some(true));
        assert_eq!(doc["cloud_thumbnails"].as_bool(), Some(true));
        assert_eq!(doc["thumbnail_limit"].as_integer(), Some(1234));
        let profile = ProfileFile::load(path.clone())?;
        fs::write(&path, original)?;
        assert!(profile.save(&after, &before).is_err());
        assert_eq!(fs::read_to_string(path)?, original);
        Ok(())
    }
}
