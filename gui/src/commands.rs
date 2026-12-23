//! Leave authentication and service management to the installed CLI.
use crate::{Action, profiles};
use anyhow::{Context, Result, bail, ensure};
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::Command;

fn client() -> Result<PathBuf> {
    let mut binary = env::current_exe()?;
    binary.set_file_name("onedrive-fuse");
    if binary.is_file() {
        return Ok(binary);
    }
    // Support `cargo run --manifest-path gui/Cargo.toml` in a development checkout.
    #[cfg(debug_assertions)]
    {
        let gui = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let debug = gui.join("../target/debug/onedrive-fuse");
        if binary.starts_with(gui.join("target/debug")) && debug.is_file() {
            return Ok(debug);
        }
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("onedrive-fuse"))
        .find(|path| path.is_file())
        .context("Install onedrive-fuse next to the tray application or in PATH.")
}

fn cli(action: &Action, binary: PathBuf) -> Result<Command> {
    let (Action::Setup(profile, _) | Action::Service(profile, _)) = action else {
        bail!("Expected a profile command")
    };
    let mut command = Command::new(binary);
    if let Some(name) = profile {
        ensure!(profiles::valid_name(name), "Invalid profile name");
        command.arg(format!("--profile={name}"));
    }
    match action {
        Action::Setup(_, site) => {
            command.arg("setup");
            if let Some(url) = site {
                command.arg("--sharepoint").arg(url);
            }
        }
        Action::Service(_, verb) => {
            command.args(["service", verb]);
        }
        _ => unreachable!(),
    }
    Ok(command)
}

fn terminal(command: Command) -> Result<()> {
    // Pass each argument separately. A site URL can contain shell metacharacters.
    for (program, args) in [
        ("xdg-terminal-exec", &["--hold", "--"][..]),
        ("x-terminal-emulator", &["-e"]),
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xterm", &["-e"]),
    ] {
        match Command::new(program)
            .args(args)
            .arg(command.get_program())
            .args(command.get_args())
            .status()
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => {
                ensure!(
                    result?.success(),
                    "The terminal command failed. Check the terminal for details."
                );
                return Ok(());
            }
        }
    }
    bail!("Install xdg-terminal-exec or a supported terminal to run setup.")
}

pub fn run(action: Action) -> Result<()> {
    match action {
        Action::Open(path) => {
            ensure!(
                profiles::mounted_folders().contains(&path),
                "This folder is no longer mounted."
            );
            let status = Command::new("xdg-open")
                .arg(path)
                .status()
                .context("Cannot launch xdg-open")?;
            ensure!(status.success(), "Could not open the mounted folder.");
        }
        Action::Setup(..) | Action::Service(_, "install") => terminal(cli(&action, client()?)?)?,
        Action::Service(_, verb) => {
            let result = cli(&action, client()?)?.output()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_keeps_arguments_separate() {
        let url = "https://company.sharepoint.com/sites/Research & Development";
        let setup = Action::Setup(Some("-my_team".into()), Some(url.into()));
        let cmd = cli(&setup, "onedrive-fuse".into()).unwrap();
        assert!(
            cmd.get_args()
                .eq(["--profile=-my_team", "setup", "--sharepoint", url])
        );
        let cmd = cli(&Action::Service(None, "start"), "onedrive-fuse".into()).unwrap();
        assert!(cmd.get_args().eq(["service", "start"]));
        assert!(
            cli(
                &Action::Service(Some("../foo".into()), "stop"),
                "bin".into()
            )
            .is_err()
        );
    }
}
