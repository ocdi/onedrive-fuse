//! A systemd user unit and a stable client path per profile.
use crate::{
    Source, mountpoint, separate,
    settings::{self, Mode, Settings},
    state_path,
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use onedrive_fuse::cache::Cache;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const MARKER: &str = "# Managed by onedrive-fuse service install\n";

#[derive(Subcommand)]
pub enum Action {
    /// Check sign-in, install this binary, enable login startup and start now.
    Install,
    /// Refresh the installed client and restart it only if already running.
    // The tray uses this spelling so a downgraded CLI rejects the request.
    #[command(alias = "update-linked")]
    Update,
    /// Stop and disable login startup, keeping the profile, keyring and cache.
    Uninstall,
    /// Start the installed mount.
    Start,
    /// Unmount until the next login or manual start.
    Stop,
    /// Remount with updated profile settings.
    Restart,
    /// Show systemd unit status and recent messages.
    Status,
}

pub(crate) struct Service {
    unit: String,
    file: PathBuf,
    binary: PathBuf,
}

fn systemctl(args: &[&str]) -> Result<()> {
    let mut command = Command::new("systemctl");
    if args.first() != Some(&"status") {
        // The desktop setup protocol owns stdout while enabling a service.
        command.stdout(std::process::Stdio::null());
    }
    let status = command
        .args(["--user", "--no-pager"])
        .args(args)
        .status()
        .context("Cannot run systemctl; a systemd user session is required")?;
    ensure!(
        status.success(),
        "systemctl --user {} failed ({status})",
        args.join(" ")
    );
    Ok(())
}

fn install_dir(path: &Path) -> Result<&Path> {
    let parent = path.parent().context("Missing installation directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    Ok(parent)
}

fn install_file(path: &Path, mode: u32, source: &mut impl io::Read) -> Result<()> {
    let parent = install_dir(path)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    io::copy(source, &mut tmp)?;
    tmp.flush()?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn install_client(path: &Path, exe: &Path, packaged: &Path) -> Result<()> {
    // Build trees and unpacked archives can disappear between logins.
    if exe != packaged {
        return install_file(path, 0o700, &mut File::open(exe)?);
    }
    let parent = install_dir(path)?;
    let staging = tempfile::tempdir_in(parent)?;
    let link = staging.path().join("client");
    std::os::unix::fs::symlink(exe, &link)?;
    fs::rename(link, path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn entry_exists(path: &Path) -> io::Result<bool> {
    // A package removal can leave a dangling service link.
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl Service {
    pub(crate) fn new(profile: Option<&str>) -> Result<Self> {
        let name = match profile {
            Some(name) => format!("onedrive-fuse@{name}"),
            None => "onedrive-fuse".to_owned(),
        };
        let unit = format!("{name}.service");
        Ok(Self {
            file: settings::config_home()?.join("systemd/user").join(&unit),
            binary: settings::home()?
                .join(".local/lib/onedrive-fuse")
                .join(name),
            unit,
        })
    }

    fn definition(&self, profile: Option<&str>) -> String {
        // Only a validated profile identifier reaches the unit. All filesystem
        // paths, options and the public client ID stay in the TOML file.
        let arg = profile
            .map(|p| format!(" --profile={p}"))
            .unwrap_or_default();
        let binary = self.unit.trim_end_matches(".service");
        format!(
            "{MARKER}[Unit]
Description=OneDrive FUSE mount ({binary})
After=dbus.socket

[Service]
Type=exec
ExecStart=\"%h/.local/lib/onedrive-fuse/{binary}\"{arg} mount --non-interactive
UnsetEnvironment=ONEDRIVE_CLIENT_ID ONEDRIVE_TENANT ONEDRIVE_FUSE_STATE
Restart=on-failure
RestartSec=30s
KillMode=mixed
TimeoutStopSec=10min
UMask=0077

[Install]
WantedBy=default.target
"
        )
    }

    pub(crate) fn managed(&self) -> Result<bool> {
        match self.file.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
            Ok(meta) => {
                ensure!(
                    meta.is_file() && fs::read_to_string(&self.file)?.starts_with(MARKER),
                    "Refusing to modify an unmanaged unit: {}",
                    self.file.display()
                );
                Ok(true)
            }
        }
    }

    // A named profile is always a separate installation. Point out the
    // default unit when relevant, but never redirect a service action to it.
    fn hint(profile: Option<&str>, fallback: &str) -> String {
        if let Some(name) = profile
            && Self::new(None).and_then(|s| s.managed()).unwrap_or(false)
        {
            return format!(
                "To manage the installed default service (onedrive-fuse.service), omit `--profile {name}`."
            );
        }
        fallback.to_owned()
    }

    pub(crate) fn check_install(&self) -> Result<()> {
        let managed = self.managed()?;
        ensure!(
            managed || !entry_exists(&self.binary)?,
            "Refusing to replace an unmanaged executable: {}",
            self.binary.display()
        );
        Ok(())
    }

    fn install(&self, profile: Option<&str>) -> Result<()> {
        self.check_install()?;
        let profile_path = settings::path(profile)?;
        let settings = Settings::load(&profile_path)?;
        let path = settings.mountpoint.as_deref().with_context(|| {
            format!(
                "{} has no saved mountpoint. {}",
                self.unit,
                Self::hint(profile, "Run setup first.")
            )
        })?;
        ensure!(
            settings.local.is_some() || settings.remember,
            "The OneDrive service requires remember = true. Run setup to enable keyring sign-in."
        );
        let mount = mountpoint::prepare(path)
            .context("Stop any existing mount before installing or updating the service")?;
        onedrive_fuse::logging::init(false, settings.log_file.as_deref())?;
        let state = state_path(settings.state.clone(), profile)?;
        // Complete any device-code flow here in the terminal and verify that
        // the drive matches the cache before systemd runs unattended.
        {
            let cache = Cache::open_checked(
                &state,
                u64::from(settings.cache_mib) * 1024 * 1024,
                true,
                || settings.check_snapshot(&profile_path),
            )?
            .with_free_percent(settings.cache_free_percent)?
            .with_profile_path(&profile_path);
            settings.check_snapshot(&profile_path)?;
            let state = state.canonicalize()?;
            separate(&mount, &state)?;
            let drive = Source::default().connect(
                &settings,
                &state,
                Some(&mount),
                settings.mode != Mode::ReadOnly,
            )?;
            cache.bind(&*drive)?;
        }
        self.enable_verified(profile, true, &settings)?;
        println!(
            "Enabled {} for this user. Check startup with systemctl --user status {}",
            self.unit, self.unit
        );
        Ok(())
    }

    fn install_files(&self, profile: Option<&str>) -> Result<()> {
        self.check_install()?;
        install_file(&self.file, 0o600, &mut self.definition(profile).as_bytes())?;
        install_client(
            &self.binary,
            &std::env::current_exe()?,
            Path::new("/usr/bin/onedrive-fuse"),
        )?;
        systemctl(&["daemon-reload"])
    }

    fn active(&self) -> Result<bool> {
        let output = Command::new("systemctl")
            .args([
                "--user",
                "show",
                "--property=ActiveState",
                "--value",
                &self.unit,
            ])
            .output()
            .context("Cannot query the systemd user session")?;
        ensure!(
            output.status.success(),
            "Cannot check the state of {}",
            self.unit
        );
        match std::str::from_utf8(&output.stdout)?.trim() {
            "active" => Ok(true),
            "inactive" | "failed" => Ok(false),
            state => anyhow::bail!(
                "{} is {state}. Retry when the service is stable.",
                self.unit
            ),
        }
    }

    fn main_pid(&self) -> Result<i32> {
        let result = Command::new("systemctl")
            .args([
                "--user",
                "show",
                "--property=MainPID",
                "--value",
                &self.unit,
            ])
            .output()?;
        let pid = std::str::from_utf8(&result.stdout)?.trim().parse::<i32>()?;
        ensure!(
            result.status.success() && pid > 0,
            "Cannot identify the service process"
        );
        Ok(pid)
    }

    fn update(&self, profile: Option<&str>) -> Result<()> {
        let settings = Settings::load(&settings::path(profile)?)?;
        let path = settings
            .mountpoint
            .context("No saved mountpoint. Run setup first.")?;
        ensure!(
            settings.local.is_some() || settings.remember,
            "The service requires a remembered sign-in"
        );
        if !self.active()? {
            self.install_files(profile)?;
            println!("Updated {}. Service left stopped.", self.unit);
            return Ok(());
        }

        let mount = path
            .canonicalize()
            .context("Cannot locate the running mount")?;
        ensure!(
            mountpoint::is_ours(&mount)?,
            "No OneDrive mount at the configured path. Check service status before updating."
        );
        let pid = self.main_pid()?;
        onedrive_fuse::shutdown::check_service_idle(&mount, pid)
            .context("Cannot safely update this mount. Check open files and the configured mountpoint, or stop the service before updating.")?;
        // Linux keeps the old executable open. Finish installing the new
        // files before asking systemd to stop the current process.
        self.install_files(profile)?;
        ensure!(
            self.main_pid()? == pid,
            "Service changed during update. Check service status."
        );
        println!("Restarting {}...", self.unit);
        systemctl(&["try-restart", &self.unit])?;
        // Type=exec reports success before sign-in and FUSE initialization.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && self.active()? {
            if mountpoint::is_ours(&mount)? {
                println!("Updated {}. Mount ready.", self.unit);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        anyhow::bail!(
            "Updated {}, but the mount is not ready. Check systemctl --user status {}",
            self.unit,
            self.unit
        )
    }

    /// Both setup paths have already bound the account to the cache and
    /// saved its credentials. Never start an interactive login in systemd.
    pub(crate) fn enable_verified(
        &self,
        profile: Option<&str>,
        now: bool,
        snapshot: &Settings,
    ) -> Result<()> {
        // The cache lock must be released before systemd starts the mount.
        // Serialize publication with profile removal across that handoff.
        let path = settings::path(profile)?;
        let directory = File::open(path.parent().context("Missing configuration directory")?)?;
        directory
            .try_lock()
            .context("Configuration busy. Retry service setup later.")?;
        ensure!(path.try_exists()?, "Profile removed during service setup.");
        snapshot.check_snapshot(&path)?;
        self.install_files(profile)?;
        if now {
            systemctl(&["enable", "--now", &self.unit])
        } else {
            systemctl(&["enable", &self.unit])
        }
    }
}

impl Action {
    pub fn run(self, profile: Option<&str>) -> Result<()> {
        let service = Service::new(profile)?;
        if matches!(self, Self::Install) {
            return service.install(profile);
        }
        ensure!(
            service.managed()?,
            "{} is not installed. {}",
            service.unit,
            Service::hint(profile, "Run service install first.")
        );
        let action = match self {
            Self::Install => unreachable!(),
            Self::Update => return service.update(profile),
            Self::Uninstall => {
                systemctl(&["disable", "--now", &service.unit])?;
                fs::remove_file(&service.file)?;
                if entry_exists(&service.binary)? {
                    fs::remove_file(&service.binary)?;
                }
                systemctl(&["daemon-reload"])?;
                println!(
                    "Removed {}. Configuration, credentials and cache are unchanged.",
                    service.unit
                );
                return Ok(());
            }
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Status => "status",
        };
        systemctl(&[action, &service.unit])
    }
}

#[test]
fn packaged_services_follow_replacements_and_source_builds_stay_independent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let package = tmp.path().join("package");
    let build = tmp.path().join("build");
    let client = tmp.path().join("service/client");
    fs::write(&build, "old")?;
    fs::write(&package, "release")?;
    install_client(&client, &build, &package)?;
    install_client(&client, &package, &package)?;
    assert_eq!(fs::read_link(&client)?, package);
    fs::write(&build, "upgrade")?;
    fs::rename(&build, &package)?;
    assert_eq!(fs::read(&client)?, b"upgrade");
    fs::remove_file(&package)?;
    assert!(entry_exists(&client)?);
    fs::write(&build, "source")?;
    install_client(&client, &build, &package)?;
    fs::remove_file(build)?;
    assert_eq!(fs::read(client)?, b"source");
    assert!(!package.exists());
    Ok(())
}
