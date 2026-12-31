//! The XDG entry is the preference. Hidden=true preserves an explicit opt-out.
use anyhow::{Context, Result, ensure};
use gtk::{gio, glib, prelude::*};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const GROUP: &str = "Desktop Entry";
const OWNER: &str = "X-OneDriveFuse-Managed";

fn path() -> Result<PathBuf> {
    Ok(crate::profiles::config_home()?.join("autostart/io.github.ocdi.OneDriveFuse.desktop"))
}

fn load(path: &Path) -> Result<Option<glib::KeyFile>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) => ensure!(meta.is_file(), "Expected a regular autostart file"),
    }
    let entry = glib::KeyFile::new();
    entry.load_from_file(
        path,
        glib::KeyFileFlags::KEEP_COMMENTS | glib::KeyFileFlags::KEEP_TRANSLATIONS,
    )?;
    ensure!(
        entry.boolean(GROUP, OWNER).unwrap_or(false),
        "An existing login entry is managed outside Pilvora"
    );
    Ok(Some(entry))
}

fn enabled(entry: &glib::KeyFile) -> bool {
    !entry.boolean(GROUP, "Hidden").unwrap_or(false)
        && entry
            .boolean(GROUP, "X-GNOME-Autostart-enabled")
            .unwrap_or(true)
}

fn read(path: &Path) -> Result<Option<bool>> {
    Ok(load(path)?.as_ref().map(enabled))
}

fn command(exe: &Path) -> Result<String> {
    let exe = exe.to_str().context("Tray path is not UTF-8")?;
    ensure!(!exe.contains(char::is_control), "Invalid tray path");
    // systemd's XDG generator cannot reliably translate these Exec escapes.
    ensure!(
        !exe.contains(['%', '"', '\'', '`', '$', '\\']),
        "Install Pilvora in a path without quotes, backticks, backslashes, % or $ to start at login"
    );
    Ok(format!("\"{exe}\" --autostart"))
}

fn save(path: &Path, entry: &glib::KeyFile, replace: bool) -> Result<()> {
    let dir = path.parent().context("Missing autostart directory")?;
    fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(entry.to_data().as_bytes())?;
    file.as_file().sync_all()?;
    if replace {
        file.persist(path)?;
    } else {
        file.persist_noclobber(path)?;
    }
    Ok(())
}

pub fn initialize() -> Result<()> {
    apply(&path()?, None).map(|_| ())
}

fn apply(path: &Path, change: Option<bool>) -> Result<bool> {
    let exe = std::env::current_exe()?;
    // Linux may report a deleted inode while a package upgrade is running.
    if change != Some(false) {
        ensure!(
            exe.is_file() && rustix::fs::access(&exe, rustix::fs::Access::EXEC_OK).is_ok(),
            "The tray executable changed. Restart Pilvora and try again."
        );
    }
    apply_for(path, &exe, change)
}

fn apply_for(path: &Path, exe: &Path, change: Option<bool>) -> Result<bool> {
    let current = load(path)?;
    let replace = current.is_some();
    let entry = current.unwrap_or_else(|| {
        let entry = glib::KeyFile::new();
        entry.set_string(GROUP, "Type", "Application");
        entry.set_string(GROUP, "Name", "Pilvora");
        entry.set_boolean(GROUP, OWNER, true);
        entry.set_boolean(GROUP, "Hidden", false);
        entry
    });
    if change.is_none() && !enabled(&entry) {
        return Ok(false);
    }
    let exec = if replace && change == Some(false) {
        None
    } else {
        Some(command(exe)?)
    };
    // Refresh the old launcher label without replacing user customisations.
    let rename = entry
        .string(GROUP, "Name")
        .is_ok_and(|name| name == "OneDrive Activity");
    if rename {
        entry.set_string(GROUP, "Name", "Pilvora");
    }
    if let Some(on) = change {
        entry.set_boolean(GROUP, "Hidden", !on);
        if on && entry.has_key(GROUP, "X-GNOME-Autostart-enabled")? {
            entry.set_boolean(GROUP, "X-GNOME-Autostart-enabled", true);
        }
    } else if !rename
        && entry
            .string(GROUP, "Exec")
            .is_ok_and(|old| Some(old.as_str()) == exec.as_deref())
    {
        return Ok(true);
    }
    if let Some(exec) = exec {
        entry.set_string(GROUP, "Exec", &exec);
    }
    save(path, &entry, replace)?;
    Ok(enabled(&entry))
}

pub fn append_setting(body: &gtk::Box, initializing: Option<async_channel::Receiver<()>>) {
    append(body, path(), initializing);
}

fn append(
    body: &gtk::Box,
    path: Result<PathBuf>,
    initializing: Option<async_channel::Receiver<()>>,
) {
    let check = gtk::CheckButton::with_label("Start tray icon at login");
    check.set_sensitive(false);
    body.append(&check);
    let error = crate::window::label("", "error");
    error.set_wrap(true);
    error.set_visible(false);
    body.append(&error);
    glib::spawn_future_local(async move {
        if let Some(ready) = initializing {
            let _ = ready.recv().await;
        }
        let load = gio::spawn_blocking(move || {
            let path = path?;
            let enabled = read(&path)?.unwrap_or(false);
            Ok::<_, anyhow::Error>((path, enabled))
        });
        let (path, enabled) = match load
            .await
            .unwrap_or_else(|_| anyhow::bail!("Login setting unavailable"))
        {
            Ok(state) => state,
            Err(e) => {
                error.set_text(&format!("Cannot read login setting: {e:#}"));
                error.set_visible(true);
                return;
            }
        };
        check.set_active(enabled);
        check.set_sensitive(true);
        check.connect_toggled(move |check| {
            if !check.is_sensitive() {
                return;
            }
            check.set_sensitive(false);
            // Quit already waits for Settings to close. Keep it open and
            // prevent navigation until the write finishes or reports an error.
            let window = check.root().and_downcast::<gtk::Window>();
            if let Some(window) = &window {
                window.set_deletable(false);
                window.set_sensitive(false);
            }
            error.set_visible(false);
            let check = check.clone();
            let error = error.clone();
            let path = path.clone();
            glib::spawn_future_local(async move {
                let enabled = check.is_active();
                let saved = gio::spawn_blocking(move || apply(&path, Some(enabled))).await;
                if let Err(e) = saved.unwrap_or_else(|_| anyhow::bail!("Login setting unavailable"))
                {
                    check.set_active(!enabled);
                    error.set_text(&format!("Cannot save login setting: {e:#}"));
                    error.set_visible(true);
                }
                check.set_sensitive(true);
                if let Some(window) = window {
                    window.set_sensitive(true);
                    window.set_deletable(true);
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn checkbox_saves_immediately_and_opt_out_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart/tray.desktop");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let window = gtk::Window::builder().child(&body).build();
        let (done, ready) = async_channel::bounded(1);
        append(&body, Ok(path.clone()), Some(ready));
        glib::MainContext::default().iteration(false);
        assert!(apply(&path, None).unwrap());
        done.close();
        let check = body
            .first_child()
            .unwrap()
            .downcast::<gtk::CheckButton>()
            .unwrap();
        let wait = || {
            while !check.is_sensitive() {
                glib::MainContext::default().iteration(true);
            }
        };
        wait();
        assert!(check.is_active());
        check.set_active(false);
        assert!(!window.is_deletable());
        assert!(!window.is_sensitive());
        wait();
        assert!(window.is_deletable());
        assert!(!apply(&path, None).unwrap());
        check.set_active(true);
        wait();
        assert!(apply(&path, None).unwrap());
        window.destroy();
    }

    #[test]
    fn entry_round_trips_and_first_run_cannot_overwrite_opt_out() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("autostart/tray.desktop");
        for ch in ['%', '"', '\'', '`', '$', '\\'] {
            assert!(command(Path::new(&format!("/opt/My{ch}Tray/tray"))).is_err());
        }
        let exe = Path::new("/opt/My Tray/bin/onedrive-fuse-tray");
        assert_eq!(read(&path)?, None);
        apply_for(&path, exe, None)?;
        assert_eq!(read(&path)?, Some(true));
        let entry = glib::KeyFile::new();
        entry.load_from_file(&path, glib::KeyFileFlags::NONE)?;
        let exec = entry.string(GROUP, "Exec")?;
        assert_eq!(exec, r#""/opt/My Tray/bin/onedrive-fuse-tray" --autostart"#);
        let moved = Path::new("/opt/new/tray");
        apply_for(&path, moved, None)?;
        assert_eq!(
            load(&path)?.unwrap().string(GROUP, "Exec")?,
            command(moved)?
        );
        apply_for(&path, moved, Some(false))?;
        assert!(save(&path, &entry, false).is_err());
        let before = fs::read(&path)?;
        assert!(!apply_for(&path, exe, None)?);
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(read(&path)?, Some(false));
        apply_for(&path, exe, Some(true))?;
        assert_eq!(read(&path)?, Some(true));
        Ok(())
    }

    #[test]
    fn refreshes_only_the_old_managed_launcher_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tray.desktop");
        let exe = Path::new("/opt/tray");
        apply_for(&path, exe, None)?;
        for (name, expected) in [("OneDrive Activity", "Pilvora"), ("Custom", "Custom")] {
            let entry = load(&path)?.unwrap();
            entry.set_string(GROUP, "Name", name);
            save(&path, &entry, true)?;
            assert!(apply_for(&path, exe, None)?);
            assert_eq!(load(&path)?.unwrap().string(GROUP, "Name")?, expected);
        }
        Ok(())
    }

    #[test]
    fn rejects_unmanaged_entries_and_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tray.desktop");
        fs::write(&path, "[Desktop Entry]\nName=Custom\n")?;
        assert!(read(&path).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(read(&link).is_err());
        Ok(())
    }
}
