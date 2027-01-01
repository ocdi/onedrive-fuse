mod baloo;
mod desktop_setup;
mod migration;
mod mountpoint;
mod profile_layout;
mod remove;
mod service;
mod settings;
mod share;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use fuser::{Config, MountOption};
use pilvora::{
    auth_status::{self, Issue},
    cache::Cache,
    drive::{Drive, Local},
    fs::Mount,
    graph::{Graph, LinkFolder, LinkSource, SignIn, Target},
    setup_protocol::{self, VideoDownloads},
};
use settings::{Indexing, Mode, Settings};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Separate cache, upload journal and saved login, e.g. personal or work.
    #[arg(long, global = true, value_parser = profile_name)]
    profile: Option<String>,
    /// Write timestamped diagnostic events to stderr.
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Append diagnostic events to a private file (mode 0600).
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
    /// State base directory. Each profile uses profiles/NAME beneath it.
    #[arg(long, global = true, env = "PILVORA_STATE")]
    state: Option<PathBuf>,
    /// Soft limit on clean cached content, in MiB.
    #[arg(long, global = true)]
    cache_mib: Option<u32>,
    /// Refresh changed unpinned copies up to this size in MiB (default 5; 0 disables).
    #[arg(long, global = true)]
    cache_refresh_mib: Option<u32>,
    /// Keep this percentage of the local cache filesystem free instead of a fixed cache size.
    #[arg(long, global = true, conflicts_with = "cache_mib", value_parser = clap::value_parser!(u8).range(1..=99))]
    cache_free_percent: Option<u8>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Mount a shared folder (default read-only). Use --profile NAME to save a new profile.
    MountLink {
        mountpoint: PathBuf,
        /// Save changes immediately to the owner's drive. Requires a profile for recovery.
        #[arg(long, requires = "profile")]
        write: bool,
        /// Save sign-in in the desktop keyring for this new profile.
        #[arg(long, requires = "profile")]
        remember: bool,
        #[arg(long, env = "PILVORA_CLIENT_ID", hide_env_values = true)]
        client_id: Option<String>,
        #[arg(long, env = "PILVORA_TENANT", default_value = "common")]
        tenant: String,
    },
    /// Private pipe protocol for the matching desktop companion.
    #[command(hide = true)]
    DesktopSetup {
        #[arg(long)]
        create: bool,
    },
    /// Move a stopped unnamed profile into an unused named profile after backup.
    MigrateProfile {
        #[arg(long)]
        confirm: bool,
    },
    /// Use this saved profile for commands without --profile.
    SetDefault,
    /// Move an unconfigured, stopped profile out of the profile list without deleting data.
    ArchiveProfile {
        #[arg(long)]
        confirm: bool,
        #[arg(long, hide = true)]
        expected_profile: Option<String>,
    },
    /// Configure this profile interactively.
    Setup {
        /// Also choose registration, remote folder, cache and logging settings.
        #[arg(long)]
        advanced: bool,
        /// Use a public application ID. Defaults to the existing profile, PILVORA_CLIENT_ID or the built-in registration. Run logout before switching a remembered registration.
        #[arg(long)]
        client_id: Option<String>,
        /// Use a specific Microsoft tenant or directory ID.
        #[arg(long)]
        tenant: Option<String>,
        /// Choose a document library from a SharePoint Online site.
        #[arg(long, value_name = "SITE_URL", conflicts_with = "drive_id")]
        sharepoint: Option<String>,
        /// Configure a SharePoint library by its Graph drive ID, skipping discovery.
        #[arg(long)]
        drive_id: Option<String>,
    },
    /// Preview local-only rules for new paths without signing in. End directories with /.
    Preview {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Manage this profile's systemd user service.
    #[command(subcommand)]
    Service(service::Action),
    /// Mount in the foreground. Unmount with fusermount3 -u MOUNTPOINT.
    Mount {
        mountpoint: Option<PathBuf>,
        #[command(flatten)]
        source: Source,
        /// Allow uploads, folder creation, renames, moves and file removal.
        #[arg(long)]
        write: bool,
        /// Force a read-only mount, overriding a writable profile.
        #[arg(long, conflicts_with = "write")]
        read_only: bool,
        /// Save locally on fsync/close and upload in the background after 2 seconds.
        #[arg(long, requires = "write")]
        write_back: bool,
        /// Refresh directory listings on access after this many seconds.
        #[arg(long)]
        ttl: Option<u64>,
        /// Base seconds for Graph checks (default 30; 0 disables checks and notifications).
        #[arg(long)]
        delta_interval: Option<u64>,
        /// Use adaptive polling without WebSocket notifications.
        #[arg(long)]
        polling_only: bool,
        /// Skip GNOME Trash on writable mounts unless a Trash folder already exists.
        #[arg(long)]
        no_trash: bool,
        /// Enable the default Personal folder recycle fallback even if the profile disabled it.
        /// Files added after the final empty check may also go to the Recycle Bin.
        #[arg(long, conflicts_with_all = ["offline", "local"])]
        recycle_empty_folders_without_ctag: bool,
        /// Allow desktop Trash even if the profile sets no_trash.
        #[arg(long, conflicts_with = "no_trash")]
        trash: bool,
        /// Ask GNOME LocalSearch and KDE Baloo to skip this mount.
        #[arg(long)]
        prevent_indexing: bool,
        /// Manage search exclusions per folder in Nautilus or Dolphin.
        #[arg(long, conflicts_with_all = ["prevent_indexing", "allow_indexing"])]
        index_selected: bool,
        /// Skip the profile's search exclusions for this mount.
        #[arg(long, conflicts_with = "prevent_indexing")]
        allow_indexing: bool,
        /// Enable shared shortcuts. Writable mounts request Files.ReadWrite.All and save shared edits synchronously.
        #[arg(long, conflicts_with_all = ["offline", "local"])]
        shared_folders: bool,
        /// Experimental: use OneDrive previews for supported files in GNOME Files and KDE Dolphin.
        #[arg(long, conflicts_with_all = ["offline", "local"])]
        cloud_thumbnails: bool,
        /// Keep new .git, node_modules, .venv, __pycache__ and target directories local.
        #[arg(long)]
        developer_compatibility: bool,
        /// How to download unpinned videos (profile default: balanced).
        #[arg(long, value_enum)]
        video_downloads: Option<VideoDownloads>,
        /// Maximum pending thumbnail links per mount when enabled (default 10000).
        #[arg(long, conflicts_with_all = ["offline", "local"])]
        thumbnail_limit: Option<std::num::NonZeroU16>,
        /// Use only this profile's cached data. Offline edits require --write --write-back.
        #[arg(long,conflicts_with_all=["local","folder","remember","drive_id"])]
        offline: bool,
    },
    /// Show unsynced files and folders without signing in, including while mounted.
    Status {
        /// Include live transfers and cache statistics.
        #[arg(long)]
        details: bool,
        /// Refresh every two seconds until interrupted.
        #[arg(long)]
        watch: bool,
    },
    /// Inspect or clear the profile's cached contents.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// Inspect and manage permissions on a mounted profile.
    #[command(subcommand)]
    Share(share::Command),
    /// Check cached files against online metadata and checksums without syncing.
    Verify {
        /// Mount-relative file or folder. Folders are checked recursively.
        path: String,
        /// Include matching, partial and online-only files in the output.
        #[arg(long)]
        details: bool,
        /// Select a saved login with --remember. Verification always requests read access.
        #[arg(long, value_parser = ["read", "write"])]
        credential_slot: Option<String>,
        #[command(flatten)]
        source: Source,
    },
    /// Reconcile queued folders and moves, and retry saved files (unmount first).
    Sync(Source),
    /// Skip the upload delay for saved files on a running online write-back mount.
    SyncNow,
    /// Drop a pending move and refresh both locations on next mount. Does not undo a server move.
    CancelMove {
        /// Absolute destination path inside the mount (unmount first).
        path: String,
    },
    /// Drop a pending timestamp change without changing remote data (unmount first).
    CancelTime { path: String },
    /// Resolve one file conflict on a running online write-back mount.
    Resolve {
        /// Mount-relative path shown by status (the destination for a move).
        path: String,
        /// Create a numbered sibling, leaving the other version untouched.
        #[arg(long, required_unless_present_any = ["overwrite", "overwrite_local"],
            conflicts_with_all = ["overwrite", "overwrite_local"])]
        keep_both: bool,
        /// Replace the current OneDrive version with your local file.
        #[arg(
            long,
            visible_alias = "overwrite-online",
            conflicts_with = "overwrite_local"
        )]
        overwrite: bool,
        /// Discard the unsynced local edit and download the current OneDrive file.
        #[arg(long)]
        overwrite_local: bool,
    },
    /// Remove this profile's saved read and write credentials (unmount first).
    Logout,
    /// Remove a stopped, fully synced profile and its local cache.
    RemoveProfile {
        /// Confirm deletion of settings, saved sign-in and cached copies.
        #[arg(long, required = true)]
        confirm: bool,
        #[arg(long, hide = true)]
        expected_profile: Option<String>,
    },
    /// Save an unsynced file outside the cache and remove it from the queue.
    Rescue {
        /// Absolute path inside the mount, for example /notes.txt.
        path: String,
        /// New local filename. Must not exist.
        destination: PathBuf,
    },
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Show file and range usage, including while mounted.
    Stats,
    /// List cached files and partial downloads without mounting or going online.
    List {
        /// File or folder relative to the most recently mounted folder.
        #[arg(default_value = "/")]
        path: String,
    },
    /// Remove only clean, unpinned contents (unmount first).
    Clear,
    /// Download a complete file or directory tree for offline use (unmount first).
    Pin {
        path: String,
        #[command(flatten)]
        source: Source,
    },
    /// Allow eviction of a previously pinned file or directory.
    Unpin { path: String },
}

#[derive(Args, Default)]
struct Source {
    /// Services must never send a device login challenge to the journal.
    #[arg(long, hide = true)]
    non_interactive: bool,
    /// Reuse this profile's sign-in via the desktop Secret Service keyring.
    #[arg(long, conflicts_with = "local")]
    remember: bool,
    /// Ignore saved credentials and use memory-only sign-in.
    #[arg(long, conflicts_with = "remember")]
    no_remember: bool,
    /// Override the saved or built-in Microsoft public client application ID.
    #[arg(long, env = "PILVORA_CLIENT_ID", hide_env_values = true)]
    client_id: Option<String>,
    /// Microsoft sign-in tenant: common, consumers, organizations, or your directory ID/domain.
    #[arg(long, env = "PILVORA_TENANT")]
    tenant: Option<String>,
    /// Use a SharePoint document library by its Graph drive ID.
    #[arg(long, conflicts_with = "local")]
    drive_id: Option<String>,
    /// Mount an existing folder in your OneDrive or selected library.
    #[arg(long)]
    folder: Option<String>,
    /// Use a private test directory instead of OneDrive.
    #[arg(long)]
    local: Option<PathBuf>,
}

fn profile_name(name: &str) -> std::result::Result<String, String> {
    if !profile_layout::valid_name(name) {
        return Err("Use 1-64 letters, digits, hyphens or underscores".into());
    }
    Ok(name.to_owned())
}

fn separate(a: &Path, b: &Path) -> Result<()> {
    ensure!(
        !a.starts_with(b) && !b.starts_with(a),
        "Mount, state and test directories must be separate: {} and {}",
        a.display(),
        b.display()
    );
    Ok(())
}

impl Source {
    fn connect(
        self,
        settings: &Settings,
        state: &Path,
        mount: Option<&Path>,
        write: bool,
    ) -> Result<Box<dyn Drive>> {
        let prompt = SignIn::from(!self.non_interactive);
        self.connect_with(settings, state, mount, write, prompt, None)
    }

    fn connect_with(
        self,
        settings: &Settings,
        state: &Path,
        mount: Option<&Path>,
        write: bool,
        prompt: SignIn,
        expected_drive: Option<&str>,
    ) -> Result<Box<dyn Drive>> {
        if let Some(target) = &settings.link_target {
            ensure!(
                self.local.is_none() && self.folder.is_none() && self.drive_id.is_none(),
                "Shared folder profiles require the original folder"
            );
            let (drive, _, _) = LinkFolder::login(
                self.client_id.unwrap_or_else(|| settings.setup_client_id()),
                self.tenant.as_deref().unwrap_or(&settings.tenant),
                LinkSource::Saved(target),
                write,
                ((self.remember || settings.remember) && !self.no_remember).then_some(state),
                prompt,
            )?;
            ensure!(
                expected_drive.is_none_or(|id| drive.drive_identity() == id),
                "Shared folder does not match the cache"
            );
            return Ok(Box::new(drive));
        }
        let folder = self.folder.as_deref().unwrap_or(&settings.folder);
        if let Some(local) = self.local.as_ref().or(settings.local.as_ref()) {
            ensure!(
                folder == "/" && self.drive_id.is_none() && !self.remember,
                "Library selection, folder selection and sign-in require Microsoft Graph"
            );
            let root = local.canonicalize()?;
            ensure!(
                root.is_dir() && root.to_str().is_some(),
                "Expected a UTF-8 test directory"
            );
            separate(&root, state)?;
            if let Some(mount) = mount {
                separate(&root, mount)?;
            }
            Ok(Box::new(Local(root)))
        } else {
            let id = self.drive_id.as_deref().or(settings.drive_id.as_deref());
            let mut graph = Graph::login_target(
                self.client_id
                    .or_else(|| settings.client_id.clone())
                    .unwrap_or_else(|| setup_protocol::DEFAULT_CLIENT_ID.into()),
                self.tenant.as_deref().unwrap_or(&settings.tenant),
                id.map_or(
                    if mount.is_some() && settings.shared_folders {
                        Target::SharedOneDrive
                    } else {
                        Target::OneDrive
                    },
                    Target::Library,
                ),
                if expected_drive.is_some() {
                    "/"
                } else {
                    folder
                },
                write,
                ((self.remember || settings.remember) && !self.no_remember).then_some(state),
                prompt,
            )?;
            if let Some(expected) = expected_drive {
                ensure!(
                    graph.drive_identity() == expected,
                    "Use the same account and drive as the last mount"
                );
                graph.select_folder(folder)?;
            }
            if mount.is_some() && write && settings.recycle_empty_folders_without_ctag {
                graph.allow_recycling_empty_folders_without_ctag();
            }
            Ok(Box::new(graph))
        }
    }
}

fn state_path(base: Option<PathBuf>, profile: &str) -> Result<PathBuf> {
    let state = match base {
        Some(path) => path,
        None => settings::home()?.join(".local/state/pilvora"),
    };
    settings::check_archive(&state, profile)?;
    Ok(state.join("profiles").join(profile))
}

// Snapshot the previous unattended failure before a slow connection attempt
// can outlive the marker's 90-second freshness window.
fn startup_reporter(state: &Path, unattended: bool) -> impl Fn(&anyhow::Error) + Copy + '_ {
    let repeated = unattended && auth_status::startup(state).is_some_and(Issue::is_temporary);
    move |err| {
        if unattended {
            let issue = match err.downcast_ref::<Issue>().copied() {
                Some(Issue::Temporary) if !repeated => Some(Issue::Retrying),
                issue => issue,
            };
            startup_issue(state, issue);
        }
    }
}

// Only called after checking profile state. Startup reporting is best effort;
// never mask the actual login error or save the server's error text.
fn startup_issue(state: &Path, issue: Option<Issue>) {
    use std::io::Write;
    let path = state.join(auth_status::STARTUP);
    if let Some(issue) = issue {
        if let Ok(mut file) = tempfile::NamedTempFile::new_in(state)
            && file.write_all(issue.line().as_bytes()).is_ok()
        {
            let _ = file.persist(path);
        }
    } else {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn startup_refresh_alert_requires_a_recent_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = dir.path();
    let failure = anyhow::anyhow!("refresh failed").context(Issue::Temporary);
    startup_reporter(state, true)(&failure);
    assert_eq!(auth_status::startup(state), Some(Issue::Retrying));
    let report = startup_reporter(state, true);
    std::fs::File::open(state.join(auth_status::STARTUP))?
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(91))?;
    assert_eq!(auth_status::startup(state), None);
    report(&failure);
    assert_eq!(auth_status::startup(state), Some(Issue::Temporary));
    std::fs::File::open(state.join(auth_status::STARTUP))?
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(91))?;
    startup_reporter(state, true)(&failure);
    assert_eq!(auth_status::startup(state), Some(Issue::Retrying));
    startup_issue(state, None);
    startup_reporter(state, true)(&failure);
    assert_eq!(auth_status::startup(state), Some(Issue::Retrying));
    Ok(())
}

// Run each attempt in a fresh process, as the service manager does. Only
// the connection failure is simulated; the marker ages on the real clock.
#[test]
#[ignore = "waits for the 90-second startup marker to expire"]
fn slow_unattended_restart() -> Result<()> {
    const ATTEMPT: &str = "ONEDRIVE_TEST_STARTUP_ATTEMPT";
    if let Ok(attempt) = std::env::var(ATTEMPT) {
        let state = Path::new(".");
        let report = startup_reporter(state, true);
        if attempt == "second" {
            assert_eq!(auth_status::startup(state), Some(Issue::Retrying));
            std::thread::sleep(Duration::from_secs(91));
            assert_eq!(auth_status::startup(state), None);
        }
        report(&anyhow::anyhow!("offline").context(Issue::Temporary));
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    for (attempt, expected) in [("first", Issue::Retrying), ("second", Issue::Temporary)] {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "slow_unattended_restart"])
            .current_dir(dir.path())
            .env(ATTEMPT, attempt)
            .status()?;
        assert!(status.success());
        assert_eq!(auth_status::startup(dir.path()), Some(expected));
    }
    Ok(())
}

fn read_link() -> Result<String> {
    use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    use std::io::{IsTerminal, Read};
    let stdin = std::io::stdin();
    let original = stdin.is_terminal().then(|| tcgetattr(&stdin)).transpose()?;
    if let Some(mut hidden) = original.clone() {
        // Handle Ctrl+C as input so cancellation restores terminal echo.
        hidden
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ISIG | LocalModes::ICANON);
        hidden.special_codes[SpecialCodeIndex::VMIN] = 1;
        hidden.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&stdin, OptionalActions::Now, &hidden)?;
    }
    eprint!("Paste the Microsoft folder link and press Enter: ");
    let result = (|| -> Result<String> {
        let mut bytes = Vec::new();
        for byte in stdin.lock().bytes() {
            match byte? {
                b'\n' | b'\r' => break,
                3 | 4 | 26 => anyhow::bail!("Mount cancelled"),
                8 | 127 if original.is_some() => {
                    bytes.pop();
                }
                byte => bytes.push(byte),
            }
            ensure!(bytes.len() <= 8192, "Sharing link is too long");
        }
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("Invalid sharing link"))
    })();
    if let Some(original) = original {
        tcsetattr(&stdin, OptionalActions::Now, &original)?;
    }
    eprintln!();
    result
}

fn check_pending_migration(name: &str) -> Result<()> {
    let config = settings::config_home()?.join("pilvora");
    let record = config.join(profile_layout::MIGRATION);
    if record.try_exists()? {
        ensure!(
            record.symlink_metadata()?.is_file()
                && std::fs::read_to_string(record)?.lines().next() != Some(name),
            "Resume the interrupted migration before using this profile."
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Command::MigrateProfile { confirm } = cli.command {
        ensure!(
            confirm,
            "Back up state and settings first, then pass --confirm."
        );
        return migration::run(
            cli.profile.as_deref().context("Specify --profile NAME")?,
            cli.state,
        );
    }
    let config = settings::config_home()?.join("pilvora");
    let base = cli
        .state
        .clone()
        .unwrap_or(settings::home()?.join(".local/state/pilvora"));
    if let Some(name) = &cli.profile {
        if let Command::DesktopSetup { create } = cli.command {
            return desktop_setup::run(name, create, cli.state);
        }
        check_pending_migration(name)?;
    } else {
        profile_layout::check_legacy(&config, &base)?;
    }
    if matches!(
        cli.command,
        Command::SetDefault | Command::ArchiveProfile { .. }
    ) {
        let name = cli.profile.as_deref().context("Specify --profile NAME")?;
        if let Command::ArchiveProfile {
            confirm,
            expected_profile,
        } = cli.command
        {
            ensure!(confirm, "Confirm archiving with --confirm.");
            return remove::archive(name, cli.state, expected_profile.as_deref());
        }
        return settings::set_default(name);
    }
    if let Command::MountLink {
        mountpoint,
        write,
        remember,
        client_id,
        tenant,
    } = cli.command
    {
        pilvora::logging::init(cli.verbose, cli.log_file.as_deref())?;
        let mount = mountpoint::prepare(&mountpoint)?;
        if let Some(profile) = cli.profile.as_deref() {
            let path = settings::path(profile)?;
            let mut settings = Settings {
                tenant,
                client_id,
                remember,
                mountpoint: Some(mount.clone()),
                mode: if write { Mode::Write } else { Mode::ReadOnly },
                state: cli.state.map(std::path::absolute).transpose()?,
                cache_mib: cli.cache_mib.unwrap_or(1024),
                cache_free_percent: cli.cache_free_percent,
                ..Settings::default()
            };
            let state = state_path(settings.state.clone(), profile)?;
            ensure!(
                !path.try_exists()?
                    && !state.join("index.sqlite").try_exists()?
                    && !service::Service::new(profile)?.managed()?,
                "Choose a new profile name for the shared folder"
            );
            separate(&mount, &state)?;
            let access = if write {
                eprintln!(
                    "Link setup requests User.Read and Files.ReadWrite.All. Changes and deletions affect the owner's files immediately."
                );
                "read/write"
            } else {
                eprintln!(
                    "Link setup requests User.Read, Files.Read.All and Files.ReadWrite. The mount is read-only."
                );
                "read-only"
            };
            let (mut drive, target, name) = LinkFolder::login(
                settings.setup_client_id(),
                &settings.tenant,
                LinkSource::New(&read_link()?),
                write,
                None,
                SignIn::Terminal,
            )?;
            ensure!(
                settings::confirm(
                    &format!("Save {name:?} as {profile} and mount {access}?"),
                    false
                )?,
                "Mount cancelled"
            );
            settings.link_target = Some(target);
            let cache = Cache::open_checked(
                &state,
                u64::from(settings.cache_mib) * 1024 * 1024,
                true,
                || {
                    ensure!(!path.try_exists()?, "Profile already exists");
                    Ok(())
                },
            )?
            .with_free_percent(settings.cache_free_percent)?
            .with_profile_path(&path);
            let state = state.canonicalize()?;
            separate(&mount, &state)?;
            cache.bind_for_setup(&mut drive, true, |drive| {
                let publish = || settings.publish(&path, None).map(Some);
                if remember {
                    drive.remember_after_bind(&state, publish)
                } else {
                    publish()
                }
            })?;
            let fs = Mount::new(Box::new(drive), cache, write, Duration::ZERO)?;
            return serve(fs, &mount, &state, write, settings.indexing, || {});
        }
        let session = tempfile::Builder::new().prefix("pilvora-link-").tempdir()?;
        let state = session.path().canonicalize()?.join("cache");
        separate(&state, &mount)?;
        let cache = Cache::open(
            &state,
            u64::from(cli.cache_mib.unwrap_or(1024)) * 1024 * 1024,
        )?
        .with_free_percent(cli.cache_free_percent)?;
        eprintln!(
            "Microsoft requires Files.ReadWrite for link lookup and Files.Read.All for shared reads. Pilvora mounts read-only."
        );
        let link = read_link()?;
        let drive = Graph::open_link(
            client_id.unwrap_or_else(|| setup_protocol::DEFAULT_CLIENT_ID.into()),
            &tenant,
            &link,
            |name| {
                eprint!("Mount {name:?} read-only for this session? [y/N] ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                ensure!(
                    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
                    "Mount cancelled"
                );
                Ok(())
            },
        )?;
        drop(link);
        let fs = Mount::new(drive, cache, false, Duration::ZERO)?;
        return serve(fs, &mount, &state, false, Indexing::Allow, || {});
    }
    let name = match cli.profile {
        Some(name) => name,
        None => profile_layout::selected(&config)?.unwrap_or_else(|| "default".into()),
    };
    let profile = name.as_str();
    if let Command::DesktopSetup { create } = cli.command {
        return desktop_setup::run(profile, create, cli.state);
    }
    if let Command::Service(action) = cli.command {
        return action.run(profile);
    }
    let path = settings::path(profile)?;
    if let Command::RemoveProfile {
        confirm,
        expected_profile,
    } = cli.command
    {
        ensure!(confirm, "Confirm profile removal with --confirm.");
        return remove::run(profile, &path, cli.state, expected_profile.as_deref());
    }
    let configured = path.try_exists()?;
    let existing_setup = matches!(&cli.command, Command::Setup { .. }) && configured;
    // Explicit local test mounts must never inherit a real profile's write access.
    let snapshot = match &cli.command {
        Command::Mount { source, .. }
        | Command::Verify { source, .. }
        | Command::Sync(source)
        | Command::Cache(CacheCommand::Pin { source, .. })
            if source.local.is_some() =>
        {
            None
        }
        _ => Some(Settings::load(&path)?),
    };
    let mut settings = snapshot.clone().unwrap_or_default();
    if let Some(mib) = cli.cache_refresh_mib {
        settings.cache_refresh_mib = mib;
    }
    if let Some(mib) = cli.cache_mib {
        settings.cache_mib = mib;
        settings.cache_free_percent = None;
    } else if let Some(p) = cli.cache_free_percent {
        settings.cache_free_percent = Some(p);
    }
    if let Command::Preview { paths } = cli.command {
        let rules = settings.rules()?;
        for path in paths {
            let outcome = if rules.excluded(&path)? {
                "local-only"
            } else {
                "OneDrive"
            };
            println!("{outcome}\t{path:?}");
        }
        return Ok(());
    }
    if let Command::Setup {
        advanced,
        client_id,
        tenant,
        sharepoint,
        drive_id,
    } = cli.command
    {
        ensure!(
            settings.link_target.is_none(),
            "Edit shared folder profiles in Manage profiles"
        );
        if sharepoint.is_some() || drive_id.is_some() {
            ensure!(
                !path.try_exists()?,
                "Choose a new --profile for this SharePoint library"
            );
            settings.drive_id = drive_id;
            settings.tenant = "organizations".into();
            settings.mountpoint = Some(Path::new("~/SharePoint").join(profile));
        }
        if let Some(id) = client_id {
            settings.client_id = Some(id);
        }
        if let Some(tenant) = tenant {
            settings.tenant = tenant;
        } else if !path.try_exists()?
            && let Ok(tenant) = std::env::var("PILVORA_TENANT")
        {
            settings.tenant = tenant;
        }
        if let Some(state) = cli.state {
            settings.state = Some(std::path::absolute(state)?);
        }
        if settings.setup(
            &path,
            profile,
            sharepoint.as_deref(),
            advanced,
            snapshot.as_ref().filter(|_| existing_setup),
        )? {
            return service::Action::Install.run(profile);
        }
        println!("To mount: pilvora --profile={profile} mount");
        return Ok(());
    }
    let use_log = matches!(cli.command, Command::Mount { .. } | Command::Sync(_));
    ensure!(
        !matches!(cli.command, Command::Verify { .. }) || cli.log_file.is_none(),
        "Verification does not accept --log-file. Use --verbose for diagnostics on stderr."
    );
    pilvora::logging::init(
        cli.verbose || (use_log && settings.verbose),
        cli.log_file
            .as_deref()
            .or(settings.log_file.as_deref().filter(|_| use_log)),
    )?;
    let state = state_path(cli.state.or_else(|| settings.state.clone()), profile)?;
    if let Command::Verify {
        path,
        details,
        credential_slot,
        source,
    } = cli.command
    {
        ensure!(
            credential_slot.is_none()
                || ((source.remember || settings.remember) && !source.no_remember),
            "Using --credential-slot requires --remember or a profile with saved sign-in enabled."
        );
        let state = state
            .canonicalize()
            .context("No state for this profile. Mount it first.")?;
        let prompt = SignIn::Verify {
            writable_profile: credential_slot
                .as_deref()
                .map_or(settings.mode != Mode::ReadOnly, |slot| slot == "write"),
            interactive: !source.non_interactive,
        };
        Cache::verification_signals()?;
        let report = Cache::verify(&state, &path, details, |expected| {
            source.connect_with(&settings, &state, None, false, prompt, Some(expected))
        })?;
        print!("{}", report.text);
        ensure!(!report.attention, "Verification needs attention.");
        return Ok(());
    }
    if let Command::Share(command) = cli.command {
        return command.run(&state, settings.mountpoint.as_deref());
    }
    if let Command::SyncNow = cli.command {
        let saves = pilvora::sync_now(&state)?;
        println!(
            "Skipped the delay for {saves} save(s). Uploads run in the background; check status for completion."
        );
        println!(
            "Unfinished writes can still delay uploads. If an open file stays queued or editing, save and close it, then check status again."
        );
        return Ok(());
    }
    if let Command::Resolve {
        path,
        overwrite,
        overwrite_local,
        ..
    } = cli.command
    {
        use pilvora::conflict_protocol::{Choice, Reply, Request, send};
        let Reply::Review { files, .. } = send(&state, &Request::Review)? else {
            anyhow::bail!("Could not check the current OneDrive versions");
        };
        let file = files
            .into_iter()
            .find(|file| file.path == path)
            .context("No resolvable conflict at this path. Check status and the recovery guide.")?;
        let (choice, dest) = if overwrite_local {
            ensure!(
                file.can_overwrite_local,
                "No verified OneDrive file for this edit, or the mount needs updating"
            );
            (Choice::OverwriteLocal, path)
        } else if overwrite {
            ensure!(file.overwrite_size.is_some(), "No safe overwrite target");
            (Choice::Overwrite, path)
        } else {
            (Choice::KeepBoth, file.alternative)
        };
        let reply = send(
            &state,
            &Request::Apply {
                tickets: vec![file.ticket],
                choice,
            },
        )?;
        if overwrite_local {
            ensure!(
                matches!(
                    reply,
                    Reply::Restored {
                        restored: 1,
                        skipped: 0
                    }
                ),
                "Could not replace the local file. Close it, check connectivity and disk space, then review again."
            );
            println!("Replaced {dest:?} locally. OneDrive was unchanged.");
            return Ok(());
        }
        ensure!(
            matches!(
                reply,
                Reply::Applied {
                    queued: 1,
                    skipped: 0
                }
            ),
            "Conflict changed or file still open; check status"
        );
        println!("Queued {dest:?}. Check status to confirm sync.");
        return Ok(());
    }
    if let Command::Cache(CacheCommand::List { path }) = &cli.command {
        print!("{}", Cache::inventory(&state, path)?);
        return Ok(());
    }
    let limit = u64::from(settings.cache_mib) * 1024 * 1024;
    let check_profile = || -> Result<()> {
        ensure!(
            path.try_exists()? == configured,
            "Profile changed while opening the cache."
        );
        if let Some(original) = &snapshot {
            original.check_snapshot(&path)?;
        } else if configured {
            // Local test commands ignore profile preferences, but cannot
            // rebind a journal while its saved profile is being removed.
            Settings::check_not_removing(&path)?;
        }
        Ok(())
    };
    if matches!(
        cli.command,
        Command::Status { .. } | Command::Cache(CacheCommand::Stats)
    ) {
        // Migrate old databases and recover interrupted edits if unmounted.
        if let Err(e) = Cache::open_checked(&state, limit, false, check_profile)
            && e.downcast_ref::<std::fs::TryLockError>().is_none()
        {
            return Err(e);
        }
    }
    if let Command::Status { details, watch } = cli.command {
        loop {
            let report = Cache::live_report(&state)?;
            if details || watch {
                println!(
                    "{}",
                    pilvora::activity::read(&state).unwrap_or_else(|_| {
                        match auth_status::startup(&state) {
                            Some(issue) => format!("Last mount attempt | {issue}"),
                            None => "No live activity report".into(),
                        }
                    })
                );
                print!("{}", Cache::stats(&state)?);
            }
            let shared = Cache::shared_edits(&state)?;
            let dirs = report.deletes.iter().filter(|d| d.folder).count();
            let files = report.files.len()
                + report.times.len()
                + report.moves.len()
                + shared.len()
                + report.deletes.len()
                - dirs;
            let folders = report.folders.len() + dirs;
            if folders == 0 {
                println!("{files} unsynced file(s)");
            } else {
                println!("{} unsynced file(s), {} unsynced folder(s)", files, folders);
            }
            for (path, state) in report.folders {
                println!("folder-{state}\t{path:?}");
            }
            for (path, state) in report.times {
                println!("timestamp-{state}\t{path:?}");
                if state != "queued" {
                    println!(
                        "Unmount and run pilvora sync to retry, or pilvora cancel-time PATH to discard the timestamp change."
                    );
                }
            }
            for job in report.moves {
                println!("move-{}\t{:?} -> {:?}", job.state, job.source, job.path);
            }
            let may_be_open = report
                .files
                .iter()
                .any(|entry| matches!(entry.state.as_str(), "editing" | "queued"));
            let locked = report.files.iter().any(|entry| entry.state == "locked");
            for entry in report.files {
                println!("{}\t{:?}", entry.state, entry.path);
            }
            if locked {
                println!(
                    "Upload pending: the last save is stored locally. Online write-back retries locked files automatically. Unfinished edits can delay retries. If a locked file stays pending, save and close it, then check status again."
                );
            }
            if may_be_open {
                println!(
                    "Unfinished writes can delay uploads. If an open file still shows “editing” or “queued”, save and close it, then check status again."
                );
            }
            for job in report.deletes {
                let kind = if job.folder { "folder" } else { "file" };
                println!("delete-{kind}-{}\t{:?}", job.state, job.path);
            }
            for (path, reason) in report.delete_notices {
                println!("delete-cancelled\t{path:?}: {reason}");
            }
            for data in shared {
                println!("shared-edit\t{data:?} (manual recovery; see adjacent info.json)");
            }
            if !watch {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    if matches!(cli.command, Command::Cache(CacheCommand::Stats)) {
        print!("{}", Cache::stats(&state)?);
        return Ok(());
    }
    let cache = Cache::open_checked(&state, limit, true, check_profile)?
        .with_free_percent(settings.cache_free_percent)?;
    // Setup may have published a new folder before we acquired the cache.
    let cache = if let Some(snapshot) = snapshot {
        snapshot.check_snapshot(&path)?;
        cache.with_profile_path(&path)
    } else {
        cache
    };
    let state = state.canonicalize()?;
    match cli.command {
        Command::Logout => {
            pilvora::credentials::forget(&state)?;
            startup_issue(&state, None);
            println!(
                "Removed saved sign-in for this profile. Cached files and unsynced edits are unchanged."
            );
        }
        Command::Cache(CacheCommand::Clear) => {
            println!("Removed {} cached blobs", cache.clear_clean()?)
        }
        Command::Cache(CacheCommand::Pin { path, source }) => {
            ensure!(
                settings.link_target.is_none(),
                "Shared folder profiles do not support offline downloads"
            );
            let drive = source.connect(&settings, &state, None, settings.mode != Mode::ReadOnly)?;
            cache.pin(&*drive, &path)?;
        }
        Command::Cache(CacheCommand::Unpin { path }) => cache.unpin(&path)?,
        Command::MountLink { .. }
        | Command::DesktopSetup { .. }
        | Command::Setup { .. }
        | Command::MigrateProfile { .. }
        | Command::SetDefault
        | Command::ArchiveProfile { .. }
        | Command::RemoveProfile { .. }
        | Command::Preview { .. }
        | Command::Status { .. }
        | Command::Service(_)
        | Command::Cache(CacheCommand::Stats | CacheCommand::List { .. }) => unreachable!(),
        Command::SyncNow | Command::Resolve { .. } | Command::Share(_) | Command::Verify { .. } => {
            unreachable!()
        }
        Command::CancelTime { path } => cache.cancel_time(&path)?,
        Command::CancelMove { path } => cache.cancel_move(&path)?,
        Command::Rescue { path, destination } => {
            cache.rescue(&path, &destination)?;
            println!("Saved {path:?} to {destination:?}");
        }
        Command::Sync(source) => {
            // A one-off mount --write can leave pending edits even when
            // the saved mount mode is read-only. Sync requests its own access.
            let drive = source.connect(&settings, &state, None, true)?;
            cache.bind(&*drive)?;
            // Absolute paths sort parents before their descendants.
            for (path, _) in cache.pending_folders()? {
                if let Err(e) = cache.sync_folder(&*drive, &path) {
                    eprintln!("{:?}: {e:#}", cache.relative(&path)?);
                }
            }
            for (path, _) in cache.pending_times()? {
                if let Err(e) = cache.sync_time(&*drive, &path) {
                    eprintln!("{:?}: {e:#}", cache.relative(&path)?);
                }
            }
            for job in cache.pending_moves()? {
                if job.state != "conflict"
                    && let Err(e) = cache.sync_move(&*drive, &job.path)
                {
                    eprintln!("{:?}: {e:#}", cache.relative(&job.path)?);
                }
            }
            for entry in cache.pending()? {
                if (entry.state == "pending" || entry.queued())
                    && let Err(e) = cache.upload(&*drive, &entry.path)
                {
                    eprintln!("{:?}: {e:#}", cache.relative(&entry.path)?);
                }
            }
            cache.sync_deletes(&*drive)?;
            cache.evict()?;
            ensure!(
                cache.pending()?.is_empty()
                    && cache.pending_folders()?.is_empty()
                    && cache.pending_moves()?.is_empty()
                    && cache.pending_times()?.is_empty()
                    && cache.pending_deletes()?.is_empty()
                    && Cache::shared_edits(&state)?.is_empty(),
                "Unsynced edits remain; see status"
            );
        }
        Command::Mount {
            mountpoint,
            source,
            write,
            read_only,
            write_back,
            ttl,
            delta_interval,
            polling_only,
            no_trash,
            recycle_empty_folders_without_ctag,
            prevent_indexing,
            index_selected,
            allow_indexing,
            trash,
            shared_folders,
            cloud_thumbnails,
            developer_compatibility,
            video_downloads,
            thumbnail_limit,
            offline,
        } => {
            ensure!(
                !offline || !write || write_back,
                "Offline writes require --write --write-back"
            );
            if settings.link_target.is_some() {
                ensure!(
                    !offline
                        && !write_back
                        && !shared_folders
                        && !cloud_thumbnails
                        && thumbnail_limit.is_none(),
                    "Shared folder profiles require online access and do not support background uploads, nested shortcuts or cloud thumbnails"
                );
            }
            let write_back = write_back
                || (!offline && !write && !read_only && settings.mode == Mode::WriteBack);
            let write = write || (!offline && !read_only && settings.mode != Mode::ReadOnly);
            settings.shared_folders = (shared_folders || settings.shared_folders) && !offline;
            let thumbnails = (cloud_thumbnails || settings.cloud_thumbnails)
                && !offline
                && source.local.is_none()
                && settings.local.is_none();
            ensure!(
                !settings.shared_folders || settings.local.is_none(),
                "Shared folders require an online Microsoft mount"
            );
            let ttl = if settings.link_target.is_some() {
                0
            } else {
                ttl.unwrap_or(settings.ttl)
            };
            let mountpoint = mountpoint
                .as_deref()
                .or(settings.mountpoint.as_deref())
                .context("Specify MOUNTPOINT or run setup first")?;
            let mount = mountpoint::prepare(mountpoint)?;
            separate(&state, &mount)?;
            settings.developer_compatibility |= developer_compatibility;
            settings.recycle_empty_folders_without_ctag |= recycle_empty_folders_without_ctag;
            let rules = settings.rules()?;
            let unattended = source.non_interactive && !offline;
            let report = startup_reporter(&state, unattended);
            let drive = if offline {
                cache.offline()?
            } else {
                source
                    .connect(&settings, &state, Some(&mount), write)
                    .inspect_err(report)?
            };
            let fs = Mount::new(
                drive,
                cache.with_video_downloads(video_downloads.unwrap_or(settings.video_downloads)),
                write,
                if offline {
                    Duration::MAX
                } else {
                    Duration::from_secs(ttl)
                },
            )
            .inspect_err(report)?;
            if !offline {
                startup_issue(&state, None);
            }
            let fs = fs
                .with_cache_refresh_mib(settings.cache_refresh_mib)
                .with_rules(rules)
                .with_no_trash(no_trash || (settings.no_trash && !trash))
                .with_shared_folders(settings.shared_folders)?
                .with_cloud_thumbnails(
                    &mount,
                    thumbnails,
                    thumbnail_limit.unwrap_or(settings.thumbnail_limit),
                );
            let fs = if offline {
                eprintln!(
                    "Offline: using cached data only. Edits stay queued until an online sync."
                );
                fs
            } else if settings.local.is_some() {
                fs
            } else {
                fs.with_delta_options(
                    Duration::from_secs(delta_interval.unwrap_or(settings.delta_interval)),
                    polling_only || settings.polling_only,
                )?
            };
            let fs = if write_back {
                fs.with_write_back()?
            } else {
                fs
            };
            serve(
                fs,
                &mount,
                &state,
                write,
                if prevent_indexing {
                    Indexing::ExcludeAll
                } else if index_selected {
                    Indexing::Selected
                } else if allow_indexing {
                    Indexing::Allow
                } else {
                    settings.indexing
                },
                || {},
            )?;
        }
    }
    Ok(())
}

fn serve(
    fs: Mount,
    mount: &Path,
    state: &Path,
    write: bool,
    indexing: Indexing,
    ready: impl FnOnce() + Send,
) -> Result<()> {
    let mut fs = fs.with_tracker_ignore(indexing == Indexing::ExcludeAll);
    let mut updates = None;
    if indexing == Indexing::Selected {
        let (tx, rx) = std::sync::mpsc::channel();
        fs = fs.with_folder_indexing(tx)?;
        updates = Some(baloo::folders(mount, rx));
    }
    let mut config = Config::default();
    config.n_threads = Some(8);
    config.mount_options = vec![
        MountOption::FSName(mountpoint::NAME.into()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::DefaultPermissions,
        if write {
            MountOption::RW
        } else {
            MountOption::RO
        },
    ];
    let _exclusion = (indexing == Indexing::ExcludeAll).then(|| baloo::exclude(mount));
    // Authentication can take minutes. Check again before covering the directory.
    mountpoint::check_empty(mount)?;
    eprintln!(
        "Mounting {} ({})",
        mount.display(),
        if write { "read/write" } else { "read-only" }
    );
    let _activity = pilvora::activity::Server::start(state, &fs)?;
    std::thread::scope(|scope| {
        pilvora::shutdown::run_with_ready(fs, mount, &config, || {
            if let Some(worker) = updates {
                scope.spawn(worker);
            }
            ready();
        })
    })
}
