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
        "Helps Files recognise camera sidecar files without downloading them. Applies across your desktop and may change which app opens them. If an update was interrupted, toggle this setting on and off again to fully remove the rules.",
        "dim-label",
    );
    note.set_wrap(true);
    note.set_max_width_chars(48);
    body.append(&note);
    let busy = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let spinner = gtk::Spinner::new();
    busy.append(&spinner);
    busy.append(&gtk::Label::new(Some("Updating desktop file types…")));
    busy.set_visible(false);
    body.append(&busy);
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
            busy.set_visible(true);
            spinner.start();
            // Keep Settings open until both the package and cache are updated.
            let window = check.root().and_downcast::<gtk::Window>();
            if let Some(w) = &window {
                w.set_deletable(false);
                w.set_sensitive(false);
            }
            let check = check.clone();
            let error = error.clone();
            let busy = busy.clone();
            let spinner = spinner.clone();
            let path = dir.clone();
            let enabled = check.is_active();
            glib::spawn_future_local(async move {
                let (saved, actual) =
                    gio::spawn_blocking(move || (update(&path, enabled), installed(&path)))
                        .await
                        .unwrap_or_else(|_| {
                            (
                                Err(anyhow::anyhow!("Video rules unavailable")),
                                Err(anyhow::anyhow!("Unknown state")),
                            )
                        });
                spinner.stop();
                busy.set_visible(false);
                if let Ok(active) = &actual {
                    check.set_active(*active);
                    check.set_sensitive(true);
                } else {
                    check.set_inconsistent(true);
                }
                if let Err(e) = saved.and(actual) {
                    error.set_text(&format!("Cannot update video rules: {e:#}"));
                    error.set_visible(true);
                }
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

fn update(dir: &Path, enabled: bool) -> Result<()> {
    glib::find_program_in_path("update-mime-database")
        .context("Install shared-mime-info to update video rules")?;
    glib::find_program_in_path("timeout").context("Install coreutils to update video rules")?;
    apply(dir, enabled, refresh)
}

// The updater removes obsolete XML and writes temporary files throughout
// the database. Check generated paths as well as the source package.
fn check_tree(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "Expected a regular MIME directory"
    );
    let mut pending = vec![dir.to_owned()];
    while let Some(parent) = pending.pop() {
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                ensure!(
                    meta.is_file() && meta.nlink() == 1,
                    "Cannot safely update a MIME database containing links or special files"
                );
            }
        }
    }
    Ok(())
}

fn refresh(dir: &Path) -> Result<()> {
    check_tree(dir)?;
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
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    if installed(dir)? == enabled {
        return Ok(());
    }
    let path = dir.join(PACKAGE);
    let mut backup = path.with_extension("xml.disabled");
    let packages = dir.join("packages");
    fs::create_dir_all(&packages)?;
    check_tree(dir)?;
    if enabled {
        let mut file = tempfile::NamedTempFile::new_in(packages)?;
        file.write_all(RULES)?;
        file.persist_noclobber(&path)?;
    } else {
        // Keep the original inode for rollback, even on a full filesystem.
        // An interrupted removal may have left a backup. Never overwrite it.
        for index in 1_u64.. {
            match renameat_with(CWD, &path, CWD, &backup, RenameFlags::NOREPLACE) {
                Ok(()) => break,
                Err(rustix::io::Errno::EXIST) => {
                    backup = path.with_extension(format!("xml.disabled.{index}"));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if let Err(e) = rebuild(dir) {
        let restore = || -> Result<()> {
            if enabled {
                if installed(dir)? {
                    fs::remove_file(&path)?;
                }
            } else {
                renameat_with(CWD, &backup, CWD, &path, RenameFlags::NOREPLACE)?;
            }
            Ok(())
        };
        restore().with_context(|| format!("{e:#}. Could not restore video rules"))?;
        // A failed updater may have replaced some of the generated files.
        rebuild(dir)
            .with_context(|| format!("{e:#}. Rules restored but MIME cache may be stale"))?;
        return Err(e);
    }
    if !enabled {
        fs::remove_file(backup)?;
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
        let window = gtk::Window::builder().child(&body).build();
        append(&body, dir.clone());
        let check = body
            .first_child()
            .unwrap()
            .downcast::<gtk::CheckButton>()
            .unwrap();
        let wait = || {
            let start = std::time::Instant::now();
            while !check.is_sensitive() {
                assert!(start.elapsed().as_secs() < 40);
                gtk::glib::MainContext::default().iteration(false);
            }
        };
        wait();
        assert!(!check.is_active());
        assert!(!dir.exists());
        for enabled in [true, false] {
            check.set_active(enabled);
            assert!(!window.is_deletable());
            assert!(!window.is_sensitive());
            wait();
            assert!(window.is_deletable());
            assert_eq!(check.is_active(), enabled);
            assert_eq!(installed(&dir).unwrap(), enabled);
        }
        std::os::unix::fs::symlink(tmp.path(), dir.join("linked")).unwrap();
        check.set_active(true);
        wait();
        assert!(!check.is_active());
        assert!(window.is_sensitive() && window.is_deletable());
        let error = body.last_child().unwrap().downcast::<gtk::Label>().unwrap();
        assert!(error.get_visible() && error.text().contains("links"));
        assert!(!error.prev_sibling().unwrap().get_visible());
        window.destroy();
    }

    #[test]
    fn refuses_linked_generated_outputs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("mime");
        fs::create_dir(&dir)?;
        let outside = tmp.path().join("outside.xml");
        fs::write(&outside, b"unrelated")?;
        for (name, target) in [
            ("application", tmp.path()),
            ("mime.cache.new", outside.as_path()),
        ] {
            let link = dir.join(name);
            std::os::unix::fs::symlink(target, &link)?;
            assert!(check_tree(&dir).is_err());
            assert!(apply(&dir, true, refresh).is_err());
            assert!(!installed(&dir)?);
            assert_eq!(fs::read(&outside)?, b"unrelated");
            fs::remove_file(link)?;
        }
        Ok(())
    }

    #[test]
    fn interrupted_removal_does_not_block_reinstallation_or_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join(PACKAGE);
        let stale = path.with_extension("xml.disabled");
        let other = path.with_extension("xml.disabled.1");
        apply(dir, true, |_| Ok(()))?;
        fs::rename(&path, &stale)?;
        fs::write(&other, b"unrelated")?;
        apply(dir, true, |_| Ok(()))?;
        apply(dir, false, |_| Ok(()))?;
        assert!(!installed(dir)?);
        assert_eq!(fs::read(stale)?, RULES);
        assert_eq!(fs::read(other)?, b"unrelated");
        Ok(())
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
        use std::os::unix::fs::MetadataExt;
        let original = dir.join(PACKAGE).metadata()?.ino();
        assert!(apply(&dir, false, fail).is_err());
        assert_eq!(dir.join(PACKAGE).metadata()?.ino(), original);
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
    #[ignore = "requires shared-mime-info, gio and strace"]
    fn gio_skips_content_inspection_until_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("mime");
        let path = tmp.path().join("00001.MtS.IdX");
        fs::write(&path, b"sample text")?;
        let opened = || -> Result<bool> {
            let out = Command::new("strace")
                .env("XDG_DATA_HOME", tmp.path())
                .env("GIO_USE_VFS", "local")
                .args(["-f", "-e", "open,openat,openat2", "-P"])
                .arg(&path)
                .args(["gio", "info", "-a", "standard::content-type"])
                .arg(&path)
                .output()?;
            ensure!(out.status.success());
            Ok(String::from_utf8_lossy(&out.stderr).contains("00001.MtS.IdX"))
        };
        assert!(opened()?);
        apply(&dir, true, refresh)?;
        assert!(!opened()?);
        apply(&dir, false, refresh)?;
        assert!(opened()?);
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
