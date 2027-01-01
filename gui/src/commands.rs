//! Leave authentication and service management to the installed CLI.
use crate::{
    Action, profiles,
    setup_protocol::{Reply, Request},
};
use anyhow::{Context, Result, bail, ensure};
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;

fn unmount(path: PathBuf) -> Result<()> {
    let status = Command::new("fusermount3")
        .args(["-u", "--"])
        .arg(path)
        .status()?;
    ensure!(
        status.success(),
        "Close open files and try unmounting again."
    );
    Ok(())
}

fn client() -> Result<PathBuf> {
    let mut binary = env::current_exe()?;
    binary.set_file_name("pilvora");
    if binary.is_file() {
        return Ok(binary);
    }
    // Support `cargo run --manifest-path gui/Cargo.toml` in a development checkout.
    let gui = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    if binary.starts_with(gui.join("target").join(build)) {
        let client = gui.join("../target").join(build).join("pilvora");
        if client.is_file() {
            return Ok(client);
        }
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("pilvora"))
        .find(|path| path.is_file())
        .context("Install pilvora next to the tray application or in PATH.")
}

fn cli(profile: Option<&str>, binary: PathBuf) -> Result<Command> {
    let mut command = Command::new(binary);
    if let Some(name) = profile {
        ensure!(profiles::valid_name(name), "Invalid profile name");
        command.arg(format!("--profile={name}"));
    }
    Ok(command)
}

pub struct Session {
    child: Option<Child>,
    pub id: u32,
    finishing: bool,
}

impl Session {
    pub fn start(
        name: Option<&str>,
        create: bool,
        notify: impl Fn(u32, Reply) + Send + 'static,
    ) -> Result<Self> {
        let mut cmd = cli(name, client()?)?;
        cmd.arg("desktop-setup");
        if create {
            cmd.arg("--create");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .context("Cannot open profile setup")?;
        let id = child.id();
        let output = child.stdout.take().context("Missing setup output")?;
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Some(event) = line.ok().and_then(|s| serde_json::from_str(&s).ok()) else {
                    break;
                };
                let done = matches!(event, Reply::Done { .. } | Reply::Error { .. });
                notify(id, event);
                if done {
                    return;
                }
            }
            notify(id, Reply::Error {message: "Setup stopped unexpectedly. Check that the client and tray are the same version.".into()});
        });
        Ok(Self {
            child: Some(child),
            id,
            finishing: false,
        })
    }

    pub fn send(&mut self, request: Request) -> Result<()> {
        let input = self
            .child
            .as_mut()
            .and_then(|c| c.stdin.as_mut())
            .context("Setup is closed")?;
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        input.write_all(&line)?;
        self.finishing = matches!(request, Request::Finish(_) | Request::Mount);
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // After Finish or Mount the helper may itself be the FUSE process.
            drop(child.stdin.take());
            if !self.finishing {
                let _ = child.kill();
            }
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn open_folder(path: PathBuf) -> Result<()> {
    let status = Command::new("xdg-open")
        .arg(path)
        .status()
        .context("Cannot launch xdg-open")?;
    ensure!(status.success(), "Could not open the mounted folder.");
    Ok(())
}

pub fn run(action: Action) -> Result<()> {
    match action {
        Action::OpenAfterSetup {
            path,
            state,
            startup,
        } => {
            // Type=exec returns before the service finishes sign-in and mounts.
            // This runs on the command worker, never on the GTK thread.
            let retries = if startup { 40 } else { 0 };
            for attempt in 0..=retries {
                if profiles::setup_mount_ready(&path, &state).unwrap_or(false) {
                    return open_folder(path);
                }
                if attempt < retries {
                    thread::sleep(std::time::Duration::from_millis(250));
                }
            }
            bail!(
                "The profile is saved, but its mount could not be verified. Check Manage profiles."
            )
        }
        Action::Open(path) => {
            ensure!(
                profiles::mounted_folders().contains(&path),
                "This folder is no longer mounted."
            );
            return open_folder(path);
        }
        Action::Unmount(path) => {
            ensure!(
                profiles::mounted_folders().contains(&path),
                "This folder is no longer mounted."
            );
            unmount(path)?;
        }
        Action::UnmountForRemount {
            path,
            state,
            expected,
        } => {
            // fusermount3 takes a path, so replacement between this final
            // identity check and the unmount syscall is still possible.
            ensure!(
                profiles::verified_mount(&path, &state)? == Some(expected),
                "Mount changed. Reopen Settings before applying changes."
            );
            unmount(path)?;
        }
        Action::SetDefault(name) => {
            let result = cli(Some(&name), client()?)?.arg("set-default").output()?;
            ensure!(
                result.status.success(),
                "Could not set default. {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        Action::ArchiveProfile(Some(name), expected) => {
            let result = cli(Some(&name), client()?)?
                .args([
                    "archive-profile",
                    "--confirm",
                    "--expected-profile",
                    &expected,
                ])
                .output()?;
            ensure!(
                result.status.success(),
                "Could not archive profile. {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        Action::RemoveProfile(name, expected) => {
            let result = cli(name.as_deref(), client()?)?
                .args([
                    "remove-profile",
                    "--confirm",
                    "--expected-profile",
                    &expected,
                ])
                .output()?;
            ensure!(
                result.status.success(),
                "Could not remove profile. {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        Action::Service(name, verb @ ("start" | "stop" | "restart" | "uninstall" | "update")) => {
            let binary = if verb == "update" {
                PathBuf::from(profiles::PACKAGE)
            } else {
                client()?
            };
            let command = if verb == "update" {
                "update-linked"
            } else {
                verb
            };
            let result = cli(name.as_deref(), binary)?
                .args(["service", command])
                .output()?;
            if verb == "update" && !result.status.success() {
                let error = String::from_utf8_lossy(&result.stderr);
                if error.contains("Mount is busy.") {
                    bail!("Mount is busy. Close open files and leave mounted folders, then retry.");
                }
                if error.contains("Cannot safely update this mount") {
                    bail!(
                        "Check that the configured folder belongs to this service. Close open files, stop the service, update it, then start it again."
                    );
                }
                let profile = name.map(|n| format!(" --profile={n}")).unwrap_or_default();
                bail!("{}", update_status_message(&error, &profile));
            }
            ensure!(
                result.status.success(),
                "Could not {verb} the service: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        _ => bail!("Unexpected command"),
    }
    Ok(())
}

fn update_status_message(error: &str, profile: &str) -> String {
    let reason = if error.contains("but the mount is not ready") {
        "Service updated, but the mount is not ready. Check your sign-in."
    } else {
        "Could not confirm the service update. Check the profile settings."
    };
    format!("{reason} For details, run /usr/bin/pilvora{profile} service status in a terminal.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_restart_recommends_read_only_status() {
        let message = update_status_message(
            "Updated unit, but the mount is not ready.",
            " --profile=work",
        );
        assert!(message.starts_with("Service updated,"));
        assert!(message.contains("--profile=work service status"));
    }

    #[test]
    fn cli_keeps_arguments_separate() {
        let cmd = cli(Some("-my_team"), "pilvora".into()).unwrap();
        assert!(cmd.get_args().eq(["--profile=-my_team"]));
        assert_eq!(cli(None, "bin".into()).unwrap().get_args().count(), 0);
        assert!(cli(Some("../foo"), "bin".into()).is_err());
    }
}
