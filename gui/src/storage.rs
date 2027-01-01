//! Profile preferences that can be saved without signing in or opening the cache.
use crate::profiles::{config_home, private_file, valid_name};
use crate::setup_protocol::{Account, Indexing, Options};
use anyhow::{Context, Result, ensure};
use std::io::Write;
use std::path::{Path, PathBuf};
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

impl Options {
    // Only call from a worker. Reading a selected file may block.
    pub fn check_ignore_file(&self) -> Result<()> {
        if let Some(file) = self
            .directory_rules
            .as_ref()
            .and_then(|r| r.ignore_file.as_deref())
        {
            crate::directory_rules::patterns(Some(file)).map_err(|_| {
                anyhow::anyhow!("Choose a readable local file with valid Git ignore patterns.")
            })?;
        }
        Ok(())
    }

    pub fn validate_directories(&self) -> Result<()> {
        if let Some(rules) = &self.directory_rules {
            crate::directory_rules::validate_names(&rules.local_only)?;
            if let Some(path) = &rules.ignore_file {
                ensure!(path.is_absolute(), "Choose a local ignore file.");
            }
        }
        Ok(())
    }
}

pub struct ProfileFile {
    path: PathBuf,
    original: String,
}

fn service_client<'a>(binary: &'a Path, package: &'a Path) -> Result<&'a Path> {
    use std::os::unix::fs::MetadataExt;
    let meta = binary.symlink_metadata()?;
    let user = rustix::process::getuid().as_raw();
    ensure!(meta.uid() == user, "Unexpected login service owner");
    let (client, meta, owner) = if meta.is_symlink() {
        ensure!(
            binary.read_link()?.as_os_str() == package.as_os_str(),
            "Unexpected login service link"
        );
        // Query the package directly so changing the service link cannot
        // redirect the capability check after validation.
        (package, package.symlink_metadata()?, 0)
    } else {
        (binary, meta, user)
    };
    ensure!(
        meta.is_file() && meta.uid() == owner && meta.mode() & 0o022 == 0,
        "Unsafe login service executable"
    );
    Ok(client)
}

// Check the installed service before adding settings an older client might reject.
pub fn check_service(binary: &Path, saved: &Options, options: &Options) -> Result<()> {
    let required = [
        (
            options
                .directory_rules
                .as_ref()
                .is_some_and(|r| r.developer_compatibility)
                && !saved
                    .directory_rules
                    .as_ref()
                    .is_some_and(|r| r.developer_compatibility),
            "--developer-compatibility",
        ),
        (saved.indexing != options.indexing, "--index-selected"),
        (
            saved.video_downloads != options.video_downloads,
            "--video-downloads",
        ),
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
    let binary = service_client(binary, Path::new(crate::profiles::PACKAGE)).context(UPDATE)?;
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
        let root = config_home()?.join("pilvora");
        let name = name.context("Missing profile name")?;
        ensure!(valid_name(name), "Invalid profile name");
        let path = root.join(format!("profiles/{name}.toml"));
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
        if saved.directory_rules != options.directory_rules {
            options.validate_directories()?;
            let before = saved
                .directory_rules
                .as_ref()
                .context("Missing saved directory settings")?;
            let rules = options
                .directory_rules
                .as_ref()
                .context("Missing directory settings")?;
            options.check_ignore_file()?;
            if before.local_only != rules.local_only {
                set(
                    "local_only",
                    rules
                        .local_only
                        .iter()
                        .map(String::as_str)
                        .collect::<toml_edit::Array>()
                        .into(),
                );
            }
            if before.developer_compatibility != rules.developer_compatibility
                && rules.developer_compatibility
            {
                set("developer_compatibility", true.into());
            }
            if before.ignore_file != rules.ignore_file
                && let Some(path) = &rules.ignore_file
            {
                set(
                    "ignore_file",
                    path.to_str().context("Invalid ignore file path")?.into(),
                );
            }
        }
        if saved.cache_mib != options.cache_mib {
            set("cache_mib", i64::from(options.cache_mib).into());
        }
        if saved.video_downloads != options.video_downloads {
            set(
                "video_downloads",
                options
                    .video_downloads
                    .context("Missing video download setting")?
                    .as_str()
                    .into(),
            );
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
        if let (Some(before), Some(rules)) = (&saved.directory_rules, &options.directory_rules) {
            if before.developer_compatibility && !rules.developer_compatibility {
                doc.remove("developer_compatibility");
            }
            if before.ignore_file.is_some() && rules.ignore_file.is_none() {
                doc.remove("ignore_file");
            }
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
    fn service_link_requires_the_exact_safe_root_owned_package() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("service");
        let package = dir.path().join("package");
        symlink(&package, &link)?;
        assert!(service_client(&link, &package).is_err());
        fs::write(&package, "#!/bin/sh\necho --index-selected\n")?;
        fs::set_permissions(&package, fs::Permissions::from_mode(0o755))?;
        if rustix::process::getuid().is_root() {
            assert_eq!(service_client(&link, &package)?, package);
        } else {
            assert!(service_client(&link, &package).is_err());
        }
        let other = dir.path().join("other");
        fs::hard_link(&package, &other)?;
        assert!(service_client(&link, &other).is_err());
        fs::set_permissions(&package, fs::Permissions::from_mode(0o775))?;
        assert!(service_client(&link, &package).is_err());
        assert!(service_client(&package, &other).is_err());
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755))?;
        fs::remove_file(&package)?;
        symlink(&other, &package)?;
        assert!(service_client(&link, &package).is_err());
        Ok(())
    }

    #[test]
    fn directory_edits_preserve_overlapping_names_and_clear_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.toml");
        let ignore = dir.path().join("ignore");
        fs::write(&ignore, "output/")?;
        fs::write(
            &path,
            "local_only = ['target', 'my, build'] # custom\nttl = 45\n",
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let (account, mut saved) = fixture();
        saved.directory_rules = Some(crate::setup_protocol::DirectoryRules {
            local_only: vec!["target".into(), "my, build".into()],
            ..Default::default()
        });
        let mut enabled = saved.clone();
        let rules = enabled.directory_rules.as_mut().unwrap();
        rules.developer_compatibility = true;
        rules.ignore_file = Some(ignore.clone());
        assert_eq!(
            changes(&(account.clone(), saved.clone()), &account, &enabled),
            Change::Preferences
        );
        let binary = dir.path().join("service");
        fs::write(&binary, "#!/bin/sh\necho --video-downloads\n")?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
        assert!(check_service(&binary, &saved, &enabled).is_err());
        fs::write(&binary, "#!/bin/sh\necho --developer-compatibility\n")?;
        check_service(&binary, &saved, &enabled)?;
        let file = ProfileFile::load(path.clone())?;
        fs::remove_file(&ignore)?;
        assert!(file.save(&saved, &enabled).is_err());
        file.check()?;
        fs::write(&ignore, "output/")?;
        file.save(&saved, &enabled)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("developer_compatibility = true"));
        assert!(text.contains("ignore_file = "));
        assert!(text.contains("['target', 'my, build'] # custom"));
        let mut edited = saved.clone();
        edited
            .directory_rules
            .as_mut()
            .unwrap()
            .local_only
            .push("tmp".into());
        ProfileFile::load(path.clone())?.save(&enabled, &edited)?;
        let doc: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
        assert!(doc.get("developer_compatibility").is_none() && doc.get("ignore_file").is_none());
        assert_eq!(doc["local_only"].as_array().unwrap().len(), 3);
        assert_eq!(doc["local_only"][0].as_str(), Some("target"));
        assert_eq!(doc["ttl"].as_integer(), Some(45));
        Ok(())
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
    fn storage_preserves_profile_and_respects_writer_lock() -> Result<()> {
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
        after.video_downloads = Some(crate::setup_protocol::VideoDownloads::Aggressive);
        after.thumbnail_limit = 1234u16.try_into().ok();
        let writer = fs::File::open(dir.path())?;
        writer.try_lock()?;
        let busy = profile.save(&before, &after).unwrap_err();
        assert!(busy.is::<std::fs::TryLockError>());
        assert_eq!(fs::read_to_string(&path)?, original);
        // A parallel test can fork and keep the descriptor open until exec.
        writer.unlock()?;
        profile.save(&before, &after)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.starts_with("# account\nfolder = '/test'\ncache_mib = 2048 # fixed"));
        let doc = text.parse::<DocumentMut>()?;
        assert!(!doc.contains_key("prevent_indexing") && !doc.contains_key("cache_free_percent"));
        assert_eq!(doc["indexing"].as_str(), Some("selected"));
        assert_eq!(doc["no_trash"].as_bool(), Some(true));
        assert_eq!(doc["cloud_thumbnails"].as_bool(), Some(true));
        assert_eq!(doc["video_downloads"].as_str(), Some("aggressive"));
        assert_eq!(doc["thumbnail_limit"].as_integer(), Some(1234));
        Ok(())
    }

    #[test]
    fn storage_rejects_external_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.toml");
        fs::write(&path, "cache_mib = 512\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let profile = ProfileFile::load(path.clone())?;
        let (_, before) = fixture();
        let mut after = before.clone();
        after.cache_mib = 2048;
        let external = "cache_mib = 1024\n";
        fs::write(&path, external)?;
        let error = profile.save(&before, &after).unwrap_err();
        assert!(error.to_string().contains("Profile changed"));
        assert_eq!(fs::read_to_string(path)?, external);
        Ok(())
    }
}
