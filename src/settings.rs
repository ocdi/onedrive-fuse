//! Profile defaults for the CLI and the user service. Never store OAuth tokens here.
use anyhow::{Context, Result, bail, ensure};
use pilvora::cache::Cache;
use pilvora::fs::DEFAULT_CACHE_REFRESH_MIB;
use pilvora::graph::{Graph, Library, Target, validate_settings};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub use crate::setup_protocol::{Indexing, Mode, VideoDownloads};

fn balanced(mode: &VideoDownloads) -> bool {
    *mode == VideoDownloads::Balanced
}

fn allow_indexing(value: &Indexing) -> bool {
    *value == Indexing::Allow
}

fn indexing<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Indexing, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Choice {
        Mode(Indexing),
        Legacy(bool),
    }
    Ok(match Choice::deserialize(d)? {
        Choice::Mode(mode) => mode,
        Choice::Legacy(true) => Indexing::ExcludeAll,
        Choice::Legacy(false) => Indexing::Allow,
    })
}

fn default_thumbnail_limit(limit: &std::num::NonZeroU16) -> bool {
    *limit == crate::setup_protocol::DEFAULT_THUMBNAIL_LIMIT
}

fn default_cache_refresh(mib: &u32) -> bool {
    *mib == DEFAULT_CACHE_REFRESH_MIB
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub mountpoint: Option<PathBuf>,
    pub client_id: Option<String>,
    pub tenant: String,
    pub drive_id: Option<String>,
    pub link_target: Option<pilvora::graph::LinkTarget>,
    pub folder: String,
    pub remember: bool,
    pub mode: Mode,
    pub cache_mib: u32,
    #[serde(skip_serializing_if = "default_cache_refresh")]
    pub cache_refresh_mib: u32,
    // Profiles written before percentage mode retain their fixed limit.
    #[serde(default)]
    pub cache_free_percent: Option<u8>,
    pub ttl: u64,
    pub delta_interval: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub polling_only: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_trash: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub recycle_empty_folders_without_ctag: bool,
    #[serde(
        alias = "prevent_indexing",
        deserialize_with = "indexing",
        skip_serializing_if = "allow_indexing"
    )]
    pub indexing: Indexing,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared_folders: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cloud_thumbnails: bool,
    #[serde(skip_serializing_if = "balanced")]
    pub video_downloads: VideoDownloads,
    #[serde(skip_serializing_if = "default_thumbnail_limit")]
    pub thumbnail_limit: std::num::NonZeroU16,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub developer_compatibility: bool,
    pub local_only: Vec<String>,
    pub ignore_file: Option<PathBuf>,
    pub verbose: bool,
    pub log_file: Option<PathBuf>,
    pub state: Option<PathBuf>,
    pub local: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mountpoint: None,
            client_id: None,
            tenant: "common".into(),
            drive_id: None,
            link_target: None,
            folder: "/".into(),
            remember: false,
            mode: Mode::ReadOnly,
            cache_mib: 1024,
            cache_refresh_mib: DEFAULT_CACHE_REFRESH_MIB,
            cache_free_percent: Some(10),
            ttl: 15,
            delta_interval: 30,
            polling_only: false,
            no_trash: false,
            recycle_empty_folders_without_ctag: true,
            indexing: Indexing::Allow,
            shared_folders: false,
            cloud_thumbnails: false,
            video_downloads: VideoDownloads::default(),
            thumbnail_limit: crate::setup_protocol::DEFAULT_THUMBNAIL_LIMIT,
            developer_compatibility: false,
            local_only: Vec::new(),
            ignore_file: None,
            verbose: false,
            log_file: None,
            state: None,
            local: None,
        }
    }
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().context("Cannot locate home directory")
}

pub fn config_home() -> Result<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => Ok(p),
        _ => Ok(home()?.join(".config")),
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

pub fn path(profile: &str) -> Result<PathBuf> {
    let root = config_home()?.join("pilvora");
    Ok(root.join("profiles").join(format!("{profile}.toml")))
}

pub(crate) fn write_selection(root: &Path, name: &str) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(root)?;
    writeln!(tmp, "{name}")?;
    tmp.as_file().sync_all()?;
    tmp.persist(root.join(crate::profile_layout::SELECTOR))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

// Called under the profiles directory lock after removal or archival.
pub fn clear_selection(path: &Path) -> Result<()> {
    let Some(parent) = path.parent().filter(|p| p.ends_with("profiles")) else {
        return Ok(());
    };
    let root = parent.parent().context("Missing configuration directory")?;
    if let Ok(Some(name)) = crate::profile_layout::marker(root)
        && Some(name.as_str()) == path.file_stem().and_then(|s| s.to_str())
    {
        fs::remove_file(root.join(crate::profile_layout::SELECTOR))?;
        File::open(root)?.sync_all()?;
    }
    Ok(())
}

pub fn set_default(name: &str) -> Result<()> {
    let path = path(name)?;
    let dir = File::open(path.parent().unwrap()).context("No saved profiles")?;
    dir.try_lock()
        .context("Configuration busy. Try again later.")?;
    ensure!(path.try_exists()?, "No saved profile with that name.");
    Settings::load(&path)?;
    write_selection(&config_home()?.join("pilvora"), name)?;
    println!("Default profile is now {name}.");
    Ok(())
}

pub(crate) fn expand(p: &Path) -> Result<PathBuf> {
    if let Ok(rest) = p.strip_prefix("~") {
        return Ok(home()?.join(rest));
    }
    ensure!(
        p.is_absolute(),
        "Use an absolute path or ~/ in the config: {}",
        p.display()
    );
    Ok(p.to_owned())
}

#[test]
fn personal_folder_recycle_fallback_defaults_on_and_preserves_opt_out() -> Result<()> {
    let existing: Settings = toml::from_str("mode = 'write-back'")?;
    assert!(existing.recycle_empty_folders_without_ctag);
    assert!(!toml::to_string(&existing)?.contains("recycle_empty_folders_without_ctag"));

    let disabled: Settings = toml::from_str("recycle_empty_folders_without_ctag = false")?;
    let reloaded: Settings = toml::from_str(&toml::to_string(&disabled)?)?;
    assert!(!reloaded.recycle_empty_folders_without_ctag);
    Ok(())
}

#[test]
fn developer_names_are_additive_and_opt_in() -> Result<()> {
    let mut settings = Settings::default();
    let default = settings.rules()?;
    settings.local_only = vec!["target".into(), "build".into()];
    settings.developer_compatibility = true;
    let preset = settings.rules()?;
    settings.developer_compatibility = false;
    let custom = settings.rules()?;
    for name in [
        ".git",
        "node_modules",
        ".venv",
        "__pycache__",
        "target",
        "build",
    ] {
        let path = format!("/project/{name}/file");
        assert!(!default.excluded(&path)?);
        assert!(preset.excluded(&path)?);
        assert_eq!(custom.excluded(&path)?, matches!(name, "build" | "target"));
    }
    assert!(!preset.excluded("/project/target")?);
    assert!(!preset.excluded("/project/src/")?);
    Ok(())
}

#[test]
fn cache_refresh_limit_defaults_and_round_trips() -> Result<()> {
    let settings: Settings = toml::from_str("cache_mib = 64")?;
    assert_eq!(settings.cache_refresh_mib, 5);
    assert!(!toml::to_string(&settings)?.contains("cache_refresh_mib"));
    for limit in [0, 12] {
        let settings: Settings = toml::from_str(&format!("cache_refresh_mib = {limit}"))?;
        assert_eq!(settings.cache_refresh_mib, limit);
        assert_eq!(
            toml::from_str::<Settings>(&toml::to_string(&settings)?)?.cache_refresh_mib,
            limit
        );
    }
    Ok(())
}

#[test]
fn setup_refuses_to_overwrite_new_storage_settings() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("profile.toml");
    let mut setup = Settings {
        cloud_thumbnails: true,
        ..Default::default()
    };
    setup.save(&path, None)?;
    let original = Settings::load(&path)?;
    let mut storage = original.clone();
    storage.cloud_thumbnails = false;
    storage.save(&path, Some(&original))?;
    assert!(original.check_snapshot(&path).is_err());
    storage.check_snapshot(&path)?;
    setup.folder = "/new-folder".into();
    assert!(setup.save(&path, Some(&original)).is_err());
    assert!(Settings::load(&path)? == storage);
    Ok(())
}

const REMOVING: &str = "removal_pending = true\n";

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        Self::read(path, false)
    }

    pub fn check_not_removing(path: &Path) -> Result<()> {
        use std::io::Read;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        ensure!(file.metadata()?.is_file(), "Unexpected profile file");
        let mut prefix = Vec::new();
        file.take(REMOVING.len() as u64).read_to_end(&mut prefix)?;
        ensure!(
            prefix != REMOVING.as_bytes(),
            "Profile removal was interrupted. Retry remove-profile --confirm for this profile."
        );
        Ok(())
    }

    pub fn for_removal(path: &Path) -> Result<Self> {
        Self::read(path, true).map_err(|_| {
            anyhow::anyhow!("Cannot read profile settings. Check the configuration before removal.")
        })
    }

    // The caller holds the settings directory lock. Publish this before
    // retiring the account binding, so only removal may reopen the profile.
    pub fn mark_removing(&self, path: &Path, directory: &File) -> Result<()> {
        ensure!(
            path.try_exists()? && Self::for_removal(path)? == *self,
            "Profile changed during removal."
        );
        let mut tmp =
            NamedTempFile::new_in(path.parent().context("Missing configuration directory")?)?;
        tmp.write_all(REMOVING.as_bytes())?;
        tmp.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        directory.sync_all()?;
        Ok(())
    }

    fn read(path: &Path, removing: bool) -> Result<Self> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("Cannot open {}", path.display())),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o022 == 0,
            "Use a regular config file owned by you, chmod 600 {}",
            path.display()
        );
        let text = io::read_to_string(file)?;
        let text = if let Some(rest) = text.strip_prefix(REMOVING) {
            ensure!(
                removing,
                "Profile removal was interrupted. Retry remove-profile --confirm for this profile."
            );
            rest
        } else {
            &text
        };
        let mut config: Self = toml::from_str(text)
            .with_context(|| format!("Invalid configuration in {}", path.display()))?;
        ensure!(
            config
                .cache_free_percent
                .is_none_or(|p| (1..=99).contains(&p)),
            "cache_free_percent must be 1–99"
        );
        for p in [
            &mut config.mountpoint,
            &mut config.log_file,
            &mut config.state,
            &mut config.local,
            &mut config.ignore_file,
        ]
        .into_iter()
        .flatten()
        {
            *p = expand(p)?;
        }
        ensure!(
            config.local.is_none()
                || (config.client_id.is_none()
                    && config.drive_id.is_none()
                    && !config.remember
                    && config.folder == "/"),
            "A local test profile cannot use Microsoft credentials, a library or a remote folder"
        );
        if config.link_target.is_some() {
            ensure!(
                config.mode != Mode::WriteBack
                    && config.local.is_none()
                    && config.drive_id.is_none()
                    && config.folder == "/"
                    && !config.shared_folders
                    && !config.cloud_thumbnails,
                "Shared folder profiles require the original folder and cannot use background uploads"
            );
        }
        if let Some(id) = &config.drive_id {
            Target::Library(id).validate(&config.tenant)?;
        }
        Ok(config)
    }

    pub fn rules(&self) -> Result<pilvora::local_only::Rules> {
        let mut names = self.local_only.clone();
        if self.developer_compatibility {
            names.extend(pilvora::directory_rules::DEVELOPER_NAMES.map(String::from));
        }
        pilvora::local_only::Rules::new(names, self.ignore_file.as_deref())
    }

    pub(crate) fn save(&self, path: &Path, original: Option<&Self>) -> Result<()> {
        self.publish(path, original)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn prepare_directory(path: &Path) -> Result<&Path> {
        let parent = path.parent().context("Missing configuration directory")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        Ok(parent)
    }

    pub(crate) fn check_snapshot(&self, path: &Path) -> Result<()> {
        ensure!(
            Self::load(path)? == *self,
            "Profile changed while opening the cache. Retry the command."
        );
        Ok(())
    }

    // Return the locked directory so setup can distinguish a refused
    // replacement from a durability error after the rename succeeded.
    pub(crate) fn publish(&self, path: &Path, original: Option<&Self>) -> Result<File> {
        let parent = Self::prepare_directory(path)?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        tmp.as_file().sync_all()?;
        // Lock the stable directory across replacement, like Storage settings.
        let directory = File::open(parent)?;
        directory
            .try_lock()
            .context("Configuration busy; retry saving")?;
        if let Some(original) = original {
            ensure!(
                path.try_exists()? && Self::load(path)? == *original,
                "The profile changed during setup. Reopen it before saving."
            );
            tmp.persist(path)?;
        } else {
            // A lone profile is implicitly selected. Pin it before adding another.
            if let Some(root) = parent.parent()
                && parent.ends_with("profiles")
                && !root.join(crate::profile_layout::SELECTOR).try_exists()?
                && let Ok(Some(first)) = crate::profile_layout::selected(root)
            {
                write_selection(root, &first)?;
            }
            tmp.persist_noclobber(path)?;
        }
        Ok(directory)
    }

    pub fn setup_client_id(&self) -> String {
        self.client_id
            .clone()
            .or_else(|| std::env::var("PILVORA_CLIENT_ID").ok())
            .unwrap_or_else(|| crate::setup_protocol::DEFAULT_CLIENT_ID.into())
    }

    /// Save the chosen profile and return whether to install its login service.
    pub fn setup(
        &mut self,
        path: &Path,
        profile: &str,
        site: Option<&str>,
        advanced: bool,
        original: Option<&Self>,
    ) -> Result<bool> {
        ensure!(
            self.local.is_none(),
            "Edit a local test profile directly: {}",
            path.display()
        );
        let library = site.is_some() || self.drive_id.is_some();
        let provider = if library { "SharePoint" } else { "OneDrive" };
        println!(
            "{provider} setup: {}\nPress Enter to keep each default.",
            path.display()
        );
        let existing = original.is_some();
        if !existing {
            self.indexing = Indexing::ExcludeAll;
        }
        if existing {
            ensure!(
                confirm("Update this profile (rewrites the TOML file)", false)?,
                "Setup cancelled"
            );
        }
        println!("Privacy: https://pilvora.ocdi.au/privacy");
        let id = self.setup_client_id();
        // A missing profile can still have a cache bound to a subfolder.
        let recovering = !existing
            && super::state_path(self.state.clone(), profile)?
                .join("index.sqlite")
                .try_exists()?;
        let advanced = advanced || existing || library || recovering;
        if !existing && !recovering {
            self.mode = Mode::WriteBack;
        }
        if advanced {
            self.client_id = Some(ask("Application (client) ID", &id)?);
            self.tenant = ask(
                if library {
                    "Work or school tenant (organizations or directory ID)"
                } else {
                    "Tenant (common supports both personal and work accounts)"
                },
                &self.tenant,
            )?;
        } else {
            self.client_id = Some(id);
            println!(
                "Mounting your whole OneDrive on demand. Use setup --advanced for a subfolder, custom sign-in or cache settings."
            );
        }
        let target = match site {
            Some(url) => Target::Site {
                url,
                select: choose_library,
            },
            None => self
                .drive_id
                .as_deref()
                .map_or(Target::OneDrive, Target::Library),
        };
        target.validate(&self.tenant)?;
        if advanced {
            self.folder = ask(
                if library {
                    "Folder within the document library"
                } else {
                    "OneDrive folder"
                },
                &self.folder,
            )?;
        }
        validate_settings(
            self.client_id.as_deref().unwrap(),
            &self.tenant,
            &self.folder,
        )?;
        let suggested = PathBuf::from(format!("~/OneDrive - {profile}"));
        let default = self.mountpoint.as_deref().unwrap_or(&suggested);
        let mount = expand(Path::new(&ask(
            "Local mount directory",
            &default.to_string_lossy(),
        )?))?;
        println!(
            "Writable access allows cloud edits and deletions. Write-back saves locally before upload. Choose read-only to browse and download without changing files."
        );
        self.mode = match ask(
            "Access: read-only, write, or write-back (background uploads)",
            match self.mode {
                Mode::ReadOnly => "read-only",
                Mode::Write => "write",
                Mode::WriteBack => "write-back",
            },
        )?
        .as_str()
        {
            "read-only" => Mode::ReadOnly,
            "write" => Mode::Write,
            "write-back" => Mode::WriteBack,
            _ => bail!("Choose read-only, write or write-back"),
        };
        self.remember = confirm(
            "Remember sign-in in the desktop keyring",
            !existing || self.remember,
        )?;
        if advanced {
            let default = self
                .cache_free_percent
                .map_or_else(|| self.cache_mib.to_string(), |p| format!("{p}%"));
            let answer = ask(
                "Local space to keep free (e.g. 10%) or fixed clean cache limit in MiB",
                &default,
            )?;
            self.cache_free_percent = if let Some(percent) = answer.strip_suffix('%') {
                let p: u8 = percent.trim().parse().context("Expected 1–99%")?;
                ensure!((1..=99).contains(&p), "Expected 1–99%");
                Some(p)
            } else {
                self.cache_mib = answer
                    .parse()
                    .context("Expected a percentage or nonnegative cache size")?;
                None
            };
            let log = ask(
                "Log file (or - to disable)",
                &self
                    .log_file
                    .as_deref()
                    .unwrap_or(Path::new("-"))
                    .to_string_lossy(),
            )?;
            self.log_file = if log == "-" {
                None
            } else {
                Some(expand(Path::new(&log))?)
            };
        }
        let install = self.remember
            && confirm(
                "Install a systemd user service to mount now and at login",
                false,
            )?;
        if !mount.try_exists()? {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&mount)?;
        }
        ensure!(mount.is_dir(), "The mountpoint must be a directory");
        if !existing || site.is_some() {
            super::mountpoint::check_empty(&mount.canonicalize()?)?;
        }
        if site.is_some() {
            let state = super::state_path(self.state.clone(), profile)?;
            let cache = Cache::open(&state, u64::from(self.cache_mib) * 1024 * 1024)?;
            let state = state.canonicalize()?;
            super::separate(&mount.canonicalize()?, &state)?;
            let graph = Graph::login_target(
                self.client_id.clone().unwrap(),
                &self.tenant,
                target,
                &self.folder,
                self.mode != Mode::ReadOnly,
                self.remember.then_some(state.as_path()),
                true,
            )?;
            cache.bind(&graph)?;
            self.drive_id = Some(graph.drive_id().to_owned());
        }
        self.mountpoint = Some(mount);
        self.save(path, original)?;
        println!("Saved {}", path.display());
        Ok(install)
    }
}

fn choose_library(libraries: &[Library]) -> Result<usize> {
    println!("Available SharePoint document libraries:");
    for (i, library) in libraries.iter().enumerate() {
        println!("  {}. {:?} ({})", i + 1, library.name, library.id);
    }
    loop {
        let answer = ask(
            "Library number",
            if libraries.len() == 1 { "1" } else { "" },
        )?;
        if let Ok(n) = answer.parse::<usize>()
            && (1..=libraries.len()).contains(&n)
        {
            return Ok(n - 1);
        }
        println!("Enter a number from 1 to {}.", libraries.len());
    }
}

fn ask(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    ensure!(io::stdin().read_line(&mut answer)? > 0, "Setup cancelled");
    Ok(match answer.trim() {
        "" => default,
        value => value,
    }
    .to_owned())
}

pub fn confirm(label: &str, default: bool) -> Result<bool> {
    match ask(label, if default { "Y/n" } else { "y/N" })?
        .to_lowercase()
        .as_str()
    {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        "y/n" => Ok(default),
        _ => bail!("Please answer yes or no"),
    }
}
