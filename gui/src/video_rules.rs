//! Identify camera sidecars by name before GIO tries to read their contents.
use anyhow::{Context, Result, ensure};
use gtk::{gio, glib, prelude::*};
use std::{fs, io::Write, path::Path, process::Command};

const PACKAGE: &str = "packages/onedrive-fuse-video-sidecars.xml";
const RULES: &[u8] = include_bytes!("../../nautilus/onedrive-fuse-video-sidecars.xml");

pub fn append_setting(body: &gtk::Box) {
    append(body, gtk::glib::user_data_dir().join("mime"));
}

fn append(body: &gtk::Box, dir: std::path::PathBuf) {
    let check = gtk::CheckButton::with_label("Install video optimisation rules");
    check.set_sensitive(false);
    body.append(&check);
    let note = crate::window::label(
        "Helps Files recognise camera sidecar files without downloading them. Applies to matching names across your desktop, including outside OneDrive, and may change which app opens them.",
        "dim-label",
    );
    note.set_wrap(true);
    note.set_max_width_chars(48);
    body.append(&note);
    let error = crate::window::label("", "error");
    error.set_wrap(true);
    error.set_visible(false);
    body.append(&error);
    glib::spawn_future_local(async move {
        let path = dir.clone();
        let load = gio::spawn_blocking(move || installed(&path)).await;
        match load.unwrap_or_else(|_| anyhow::bail!("Video rules unavailable")) {
            Ok(enabled) => check.set_active(enabled),
            Err(e) => {
                error.set_text(&format!("Cannot read video rules: {e:#}"));
                error.set_visible(true);
                return;
            }
        }
        check.set_sensitive(true);
        check.connect_toggled(move |check| {
            if !check.is_sensitive() {
                return;
            }
            check.set_sensitive(false);
            error.set_visible(false);
            // Keep Settings open until both the package and cache are updated.
            let window = check.root().and_downcast::<gtk::Window>();
            if let Some(w) = &window {
                w.set_deletable(false);
                w.set_sensitive(false);
            }
            let check = check.clone();
            let error = error.clone();
            let path = dir.clone();
            let enabled = check.is_active();
            glib::spawn_future_local(async move {
                let saved = gio::spawn_blocking(move || apply(&path, enabled, refresh)).await;
                if let Err(e) = saved.unwrap_or_else(|_| anyhow::bail!("Video rules unavailable")) {
                    check.set_active(!enabled);
                    error.set_text(&format!("Cannot update video rules: {e:#}"));
                    error.set_visible(true);
                }
                check.set_sensitive(true);
                if let Some(w) = window {
                    w.set_sensitive(true);
                    w.set_deletable(true);
                }
            });
        });
    });
}

fn installed(dir: &Path) -> Result<bool> {
    ensure!(dir.is_absolute(), "Expected an absolute desktop data path");
    for parent in [dir, &dir.join("packages")] {
        match parent.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "Expected a regular MIME directory"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    let path = dir.join(PACKAGE);
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    ensure!(
        meta.is_file() && meta.len() == RULES.len() as u64 && fs::read(path)? == RULES,
        "An existing video rules file is managed outside OneDrive"
    );
    Ok(true)
}

fn set_package(dir: &Path, enabled: bool) -> Result<()> {
    let path = dir.join(PACKAGE);
    if enabled {
        let packages = dir.join("packages");
        fs::create_dir_all(&packages)?;
        let mut file = tempfile::NamedTempFile::new_in(packages)?;
        file.write_all(RULES)?;
        file.persist_noclobber(path)?;
    } else if installed(dir)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn refresh(dir: &Path) -> Result<()> {
    let updater = glib::find_program_in_path("update-mime-database")
        .context("Install shared-mime-info to update video rules")?;
    let output = Command::new("timeout")
        .args(["-k", "2s", "15s"])
        .arg(updater)
        .arg(dir)
        .output()
        .context("Cannot run timeout from coreutils")?;
    ensure!(
        output.status.success(),
        "update-mime-database failed ({})",
        output.status
    );
    Ok(())
}

fn apply(dir: &Path, enabled: bool, rebuild: impl Fn(&Path) -> Result<()>) -> Result<()> {
    if installed(dir)? == enabled {
        return Ok(());
    }
    set_package(dir, enabled)?;
    if let Err(e) = rebuild(dir) {
        set_package(dir, !enabled)
            .with_context(|| format!("{e:#}. Could not restore video rules"))?;
        // A failed updater may have replaced some of the generated files.
        rebuild(dir)
            .with_context(|| format!("{e:#}. Rules restored but MIME cache may be stale"))?;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "requires GTK display and shared-mime-info"]
    fn checkbox_installs_and_removes_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mime");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        append(&body, dir.clone());
        let check = body
            .first_child()
            .unwrap()
            .downcast::<gtk::CheckButton>()
            .unwrap();
        let wait = || {
            while !check.is_sensitive() {
                gtk::glib::MainContext::default().iteration(true);
            }
        };
        wait();
        assert!(!check.is_active());
        assert!(!dir.exists());
        for enabled in [true, false] {
            check.set_active(enabled);
            wait();
            assert_eq!(check.is_active(), enabled);
            assert_eq!(installed(&dir).unwrap(), enabled);
        }
    }

    #[test]
    fn opt_in_and_rollback_preserve_other_packages() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("mime");
        assert!(!installed(&dir)?);
        assert!(!dir.exists());
        let fail = |_: &Path| anyhow::bail!("update failed");
        assert!(apply(&dir, true, fail).is_err());
        assert!(!installed(&dir)?);
        let other = dir.join("packages/other.xml");
        fs::write(&other, b"other")?;
        apply(&dir, true, |_| Ok(()))?;
        assert!(apply(&dir, false, fail).is_err());
        assert!(installed(&dir)?);
        apply(&dir, false, |_| Ok(()))?;
        assert!(!installed(&dir)?);
        assert_eq!(fs::read(other)?, b"other");
        Ok(())
    }

    #[test]
    fn refuses_custom_files_and_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join(PACKAGE);
        fs::create_dir(dir.join("packages"))?;
        fs::write(&path, b"custom")?;
        for enabled in [true, false] {
            assert!(apply(dir, enabled, |_| Ok(())).is_err());
        }
        assert_eq!(fs::read(&path)?, b"custom");
        fs::remove_file(&path)?;
        fs::write(dir.join("target"), RULES)?;
        std::os::unix::fs::symlink(dir.join("target"), &path)?;
        assert!(apply(dir, false, |_| Ok(())).is_err());
        assert!(path.is_symlink());
        Ok(())
    }

    #[test]
    #[ignore = "requires shared-mime-info and gio"]
    fn gio_recognises_only_camera_patterns() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("mime");
        let recognised = |name: &str| -> Result<bool> {
            let path = tmp.path().join(name);
            fs::write(&path, b"sample text")?;
            let output = Command::new("gio")
                .env("XDG_DATA_HOME", tmp.path())
                .env("GIO_USE_VFS", "local")
                .args(["info", "-a", "standard::content-type"])
                .arg(path)
                .output()?;
            ensure!(output.status.success());
            Ok(String::from_utf8(output.stdout)?
                .contains("application/x-onedrive-fuse-video-sidecar"))
        };
        apply(&dir, true, refresh)?;
        for name in [
            "00001.MTS.idx",
            "20000101_120000.cont",
            "20000101_120000.iis",
            "20000101_120000.tmb",
        ] {
            assert!(recognised(name)?, "{name}");
        }
        for name in [
            "00001.MTS",
            "other.idx",
            "notes.tmb",
            "abcdefgh_120000.cont",
            "clip.mp4",
        ] {
            assert!(!recognised(name)?, "{name}");
        }
        apply(&dir, false, refresh)?;
        assert!(!recognised("00001.MTS.idx")?);
        Ok(())
    }
}
