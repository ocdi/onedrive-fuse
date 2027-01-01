//! Confirm disruption separately from reviewing a profile. Authenticate before
//! stopping a mount, and leave preference-only saves independent of Microsoft.
use super::{Input, Step, Wizard};
use crate::{
    Action, commands,
    profiles::{self, Profile},
    setup_protocol::{Account, Options, Request},
    stopping,
    storage::{self, Change, ProfileFile},
    window::dialog_actions,
};
use anyhow::{Context, Result, ensure};
use gtk::{ResponseType, gio, glib, prelude::*};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) enum Update {
    Preferences {
        saved: Options,
        options: Options,
        restart: bool,
        service: Option<String>,
    },
    Stop(Options),
}

pub(super) enum Outcome {
    Saved,
    Restarted,
    Busy(String),
    Stopped(Result<Options>),
}

#[derive(Default)]
pub(super) struct Editor {
    pub registry: stopping::Registry,
    pub(super) reserved: bool,
    pub before: Option<(Account, Options)>,
    pub stopped: bool,
    pub original_options: Option<Options>,
    active: Option<Profile>,
    mount_id: Option<u64>,
    file: Option<Arc<ProfileFile>>,
}

impl Editor {
    pub fn release(&mut self, name: &Option<String>) {
        if !std::mem::take(&mut self.reserved) {
            return;
        }
        let mut registry = self.registry.borrow_mut();
        if matches!(registry.get(name), Some(None)) {
            registry.remove(name);
        }
    }
    pub async fn wait_ready(
        &self,
        path: std::path::PathBuf,
        state: std::path::PathBuf,
    ) -> Result<()> {
        let old = self.mount_id.zip(
            self.active
                .as_ref()
                .and_then(|p| p.live.as_ref())
                .and_then(|a| a.peer_pid),
        );
        gio::spawn_blocking(move || wait_ready(&path, &state, old))
            .await
            .map_err(|_| anyhow::anyhow!("Mount verification interrupted."))?
    }
    pub fn new(profile: Option<&Profile>) -> Self {
        Self {
            active: profile.filter(|p| p.live.is_some()).cloned(),
            ..Self::default()
        }
    }

    pub fn mounted(&self) -> bool {
        self.active.is_some() && !self.stopped
    }

    pub async fn check_original(&self) -> Result<()> {
        let file = self.file.clone().context("Reopen Settings.")?;
        gio::spawn_blocking(move || file.check())
            .await
            .map_err(|_| anyhow::anyhow!("Could not verify the profile."))?
    }

    fn restart_blocker(&self, managed: bool) -> Option<&'static str> {
        let profile = self.active.as_ref()?;
        if profile.managed != managed {
            Some("Startup settings changed. Reopen Settings.")
        } else if profile.live.as_ref().is_some_and(|a| a.offline) {
            Some("This profile is mounted offline. Unmount it before applying changes.")
        } else if profile.mount.is_none() || profile.state.is_none() || self.mount_id.is_none() {
            Some(
                "The current mount folder could not be identified. Unmount it before applying changes.",
            )
        } else {
            None
        }
    }

    pub async fn load(&mut self, name: Option<String>) -> Result<()> {
        let mount = self.active.as_ref().and_then(|p| p.mount.clone());
        let (file, id) = gio::spawn_blocking(move || {
            let file = ProfileFile::open(name.as_deref())?;
            let id = mount.and_then(|path| {
                profiles::mounts()
                    .into_iter()
                    .find_map(|(id, folder)| (path == folder).then_some(id))
            });
            Ok::<_, anyhow::Error>((file, id))
        })
        .await
        .map_err(|_| anyhow::anyhow!("Cannot load settings."))??;
        self.file = Some(Arc::new(file));
        self.mount_id = id;
        Ok(())
    }

    pub fn change(&self, account: &Account, options: &Options) -> Result<Change> {
        let before = self.before.as_ref().context("Reopen Settings.")?;
        let original = self.original_options.as_ref().context("Reopen Settings.")?;
        ensure!(
            (original.directory_rules.is_some()
                || options.directory_rules == before.1.directory_rules)
                && (original.indexing.is_some() || options.indexing == before.1.indexing)
                && (original.fixed_cache
                    || original.cache_free_percent.is_some()
                    || options.cache_free_percent.is_none())
                && (original.no_trash.is_some() || options.no_trash == before.1.no_trash)
                && (original.video_downloads.is_some()
                    || options.video_downloads == before.1.video_downloads)
                && (original.cloud_thumbnails.is_some()
                    || options.cloud_thumbnails == before.1.cloud_thumbnails)
                && (original.thumbnail_limit.is_some()
                    || options.thumbnail_limit == before.1.thumbnail_limit),
            "Update pilvora to match the tray before saving these preferences."
        );
        // A failed Finish can leave a previously mounted profile stopped.
        // Even reverting all fields still needs Finish to restore that mount.
        if self.stopped {
            return Ok(Change::Setup);
        }
        Ok(storage::changes(before, account, options))
    }
}

impl Wizard {
    pub(super) async fn confirm_edit(&mut self) -> Result<()> {
        let change = self
            .edit
            .change(&self.form.account(true)?, &self.form.values())?;
        ensure!(change != Change::None, "There are no changes to apply.");
        let (operation, apply, detail) = if self.managed {
            (
                "Restart the service",
                "Apply and restart",
                "The service will stop and start again. Close open files and leave mounted folders first.",
            )
        } else {
            (
                "Remount",
                "Apply and remount",
                "The folder will be unmounted and mounted again using the saved profile. One-time command-line options will no longer apply. Close open files first.",
            )
        };
        let outage = if self.form.values().pin {
            "\n\nThe folder will remain unavailable until the offline download finishes, even in the background. This can take hours. If it fails, restart the profile in Manage profiles."
        } else {
            ""
        };
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .destroy_with_parent(true)
            .text(format!("{operation} for {}?", self.form.name.text()))
            .secondary_text(format!(
                "Applying these changes interrupts access to files. {detail}{outage}"
            ))
            .build();
        dialog.add_button("Cancel", ResponseType::Cancel);
        if change == Change::Preferences {
            dialog.add_button("Save for next mount", ResponseType::Apply);
        }
        if let Some(reason) = self.edit.restart_blocker(self.managed) {
            dialog.set_text(Some(if change == Change::Preferences {
                "Save for the next mount?"
            } else {
                "Unmount before applying changes"
            }));
            dialog.set_secondary_text(Some(reason));
        } else {
            dialog.add_button(apply, ResponseType::Accept);
        }
        dialog_actions(&dialog, ResponseType::Cancel);
        let response = dialog.run_future().await;
        dialog.destroy();
        match response {
            ResponseType::Accept => {
                self.edit.check_original().await?;
                self.commit_edit(false)
            }
            ResponseType::Apply => self.commit_edit(true),
            _ => Ok(()),
        }
    }

    pub(super) fn commit_edit(&mut self, defer: bool) -> Result<()> {
        let options = self.form.values();
        let change = self.edit.change(&self.form.account(true)?, &options)?;
        ensure!(change != Change::None, "There are no changes to apply.");
        ensure!(
            !defer || change == Change::Preferences,
            "These changes require setup."
        );
        let restart = self.edit.mounted() && !defer;
        if restart && let Some(reason) = self.edit.restart_blocker(self.managed) {
            anyhow::bail!(reason);
        }
        if change == Change::Preferences && (!restart || self.managed) {
            let saved = self.edit.before.as_ref().unwrap().1.clone();
            self.start_update(Update::Preferences {
                saved,
                options,
                restart,
                service: if self.managed {
                    Some(format!(
                        "pilvora@{}",
                        self.name.as_deref().context("Missing profile name")?
                    ))
                } else {
                    None
                },
            })
        } else {
            // A manual remount needs an authenticated helper to own the new mount.
            self.apply_settings(Request::Finish(self.form.options()?))
        }
    }

    pub(super) fn start_update(&mut self, update: Update) -> Result<()> {
        let file = self.edit.file.clone().context("Reopen Settings.")?;
        let active = self.edit.active.clone();
        let id = self.edit.mount_id;
        let tx = self.tx.clone();
        let verb = match &update {
            Update::Preferences { restart: false, .. } => None,
            Update::Preferences { .. } => Some("restart"),
            Update::Stop(_) => Some("stop"),
        };
        let registry = self.edit.registry.clone();
        let name = self.name.clone();
        ensure!(
            !registry.borrow().contains_key(&name),
            "A profile operation is already in progress."
        );
        let progress = verb
            .filter(|_| self.managed)
            .map(|verb| stopping::Progress::new(&self.window, &self.form.name.text(), verb));
        let reserve = verb.is_some();
        if reserve {
            let dialog = progress.as_ref().map(|p| p.dialog.clone());
            registry.borrow_mut().insert(name.clone(), dialog);
        }
        self.show(Step::Saving);
        self.status.set_text(if verb.is_some() {
            "Waiting for the current mount to close. Close any open files."
        } else {
            "Saving preferences…"
        });
        glib::spawn_future_local(async move {
            let (done, rx) = async_channel::bounded(1);
            let result = gio::spawn_blocking(move || {
                let result = apply(&file, active.as_ref(), id, update);
                let _ = done.send_blocking(Ok(()));
                result
            });
            if let Some(progress) = &progress {
                let _ = progress.wait(id, rx).await;
            }
            let result = result
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Settings update interrupted.")));
            // Hand the reservation to the wizard only for a pending remount.
            let remount = matches!(result, Ok(Outcome::Stopped(Ok(_))));
            if reserve {
                if remount {
                    registry.borrow_mut().insert(name.clone(), None);
                } else {
                    registry.borrow_mut().remove(&name);
                }
            }
            if let Some(progress) = progress {
                progress.close();
            }
            if tx.try_send(Input::Applied(result)).is_err() && remount {
                registry.borrow_mut().remove(&name);
            }
        });
        Ok(())
    }

    pub(super) fn updated(&mut self, outcome: Outcome) -> Result<()> {
        match outcome {
            Outcome::Busy(message) => {
                self.show(Step::Review);
                self.next.set_label("Apply changes…");
                self.error.set_text(&message);
                self.error.set_visible(true);
            }
            Outcome::Stopped(options) => {
                self.edit.stopped = true;
                self.save(options?)?;
            }
            Outcome::Saved | Outcome::Restarted => {
                self.session = None;
                self.show(Step::Done);
                self.status.set_text(if matches!(outcome, Outcome::Saved) {
                    "Settings saved. Changes take effect on the next mount."
                } else {
                    "Settings saved. The service restarted and the folder is mounted."
                });
            }
        }
        Ok(())
    }
}

fn apply(
    file: &ProfileFile,
    active: Option<&Profile>,
    id: Option<u64>,
    update: Update,
) -> Result<Outcome> {
    if let Update::Preferences {
        service: Some(service),
        saved,
        options,
        ..
    } = &update
    {
        let binary = std::env::home_dir()
            .context("Missing home directory")?
            .join(".local/lib/pilvora")
            .join(service);
        storage::check_service(&binary, saved, options)?;
    }
    if let Update::Preferences {
        saved,
        options,
        restart: false,
        ..
    } = &update
    {
        file.save(saved, options)?;
        return Ok(Outcome::Saved);
    }
    file.check()?;
    let p = active.context("Profile is no longer mounted.")?;
    let path = p.mount.as_ref().context("Missing mount folder.")?;
    let state = p.state.as_ref().context("Missing profile state.")?;
    let id = id.context("Could not identify the mount. Reopen Settings.")?;
    let (current, pid) =
        profiles::verified_mount(path, state)?.context("Cannot verify the current mount.")?;
    ensure!(
        current == id
            && p.live
                .as_ref()
                .is_some_and(|live| live.peer_pid == Some(pid)),
        "Mount changed. Reopen Settings before applying changes."
    );
    let owner = if p.managed {
        // A login unit can exist while a manually launched process owns the folder.
        let unit = format!(
            "pilvora@{}.service",
            p.name.as_deref().context("Missing profile name")?
        );
        let owner = std::process::Command::new("systemctl")
            .args(["--user", "show", "--property=MainPID", "--value", &unit])
            .output()?;
        ensure!(
            owner.status.success(),
            "Cannot check login service ownership."
        );
        Some(
            String::from_utf8_lossy(&owner.stdout)
                .trim()
                .parse::<i32>()?,
        )
    } else {
        None
    };
    let result = apply_verified(file, p, (id, pid), owner, update, commands::run)?;
    if matches!(result, Outcome::Restarted) {
        wait_ready(path, state, Some((id, pid)))?;
    }
    Ok(result)
}

fn wait_ready(
    path: &std::path::Path,
    state: &std::path::Path,
    old: Option<(u64, i32)>,
) -> Result<()> {
    // Linux may reuse the old mount ID immediately after unmount.
    for _ in 0..40 {
        if let Ok(Some(identity)) = profiles::verified_mount(path, state)
            && Some(identity) != old
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    anyhow::bail!("Settings saved, but the mount could not be verified. Check Manage profiles.")
}

fn apply_verified(
    file: &ProfileFile,
    p: &Profile,
    (id, pid): (u64, i32),
    owner: Option<i32>,
    update: Update,
    run: impl FnOnce(Action) -> Result<()>,
) -> Result<Outcome> {
    if p.managed {
        ensure!(
            owner == Some(pid),
            "The login service does not own this mount. Check Manage profiles before applying changes."
        );
    }
    ensure!(
        !profiles::process_offline(pid)?,
        "Cannot restart an explicit offline mount from Settings."
    );
    match update {
        Update::Preferences { saved, options, .. } => {
            ensure!(p.managed, "Expected a login service.");
            file.save(&saved, &options)?;
            run(Action::Service(p.name.clone(), "restart"))
                .context("Settings saved, but the service could not restart.")?;
            Ok(Outcome::Restarted)
        }
        Update::Stop(options) => {
            options.check_ignore_file()?;
            let path = p.mount.as_ref().context("Missing mount folder.")?;
            let state = p.state.as_ref().context("Missing profile state.")?;
            if p.managed {
                run(Action::Service(p.name.clone(), "stop"))?;
            } else if let Err(error) = run(Action::UnmountForRemount {
                path: path.clone(),
                state: state.clone(),
                expected: (id, pid),
            }) {
                return Ok(Outcome::Busy(format!("{error:#}")));
            }
            Ok(Outcome::Stopped(wait_for_saves(state).map(|_| options)))
        }
    }
}

// fusermount returns before the old process finishes draining saves.
fn wait_for_saves(state: &std::path::Path) -> Result<()> {
    let lock = std::fs::File::open(state.join("lock")).context("Cannot check pending saves.")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Err(err) = lock.try_lock() {
        ensure!(
            matches!(err, std::fs::TryLockError::WouldBlock) && Instant::now() < deadline,
            "The mount has not finished stopping. Check Sync status before trying again."
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{profiles::Snapshot, setup_protocol::Reply};
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn managed_restart_checks_owner_and_persists_before_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("work.toml");
        let p = Profile {
            managed: true,
            name: Some("work".into()),
            ..Default::default()
        };
        let pid = std::process::id() as i32;
        let saved: Options = serde_json::from_value(serde_json::json!({
            "folder":"/","mountpoint":"~/Drive","cache_mib":256,
            "mount":true,"login":true,"pin":false
        }))?;
        for fail in [false, true] {
            fs::write(&path, "cache_mib = 256\n")?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            let file = ProfileFile::load(path.clone())?;
            let update = || Update::Preferences {
                saved: saved.clone(),
                options: Options {
                    cache_mib: 512,
                    ..saved.clone()
                },
                restart: true,
                service: Some("pilvora@work".into()),
            };
            assert!(
                apply_verified(&file, &p, (1, pid), Some(pid + 1), update(), |_| panic!()).is_err()
            );
            file.check()?;
            let result = apply_verified(&file, &p, (1, pid), Some(pid), update(), |action| {
                assert_eq!(action, Action::Service(p.name.clone(), "restart"));
                assert!(fs::read_to_string(&path)?.contains("cache_mib = 512"));
                ensure!(!fail, "simulated failure");
                Ok(())
            });
            if fail {
                assert!(result.err().unwrap().to_string().contains("Settings saved"));
            } else {
                assert!(matches!(result?, Outcome::Restarted));
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "set PILVORA_TEST_CLIENT to test a disposable FUSE mount"]
    fn verified_manual_remount() -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Command, Stdio};
        let Some(client) = std::env::var_os("PILVORA_TEST_CLIENT") else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let config = home.join("pilvora/profiles/default.toml");
        let mount = home.join("mount");
        let state = home.join("state/profiles/default");
        fs::create_dir(home.join("remote"))?;
        fs::write(home.join("remote/example"), "fixture")?;
        fs::create_dir_all(home.join("pilvora/profiles"))?;
        fs::write(&config, "local = '~/remote'\nmountpoint = '~/mount'\n")?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        struct Helper<'a>(Child, &'a std::path::Path);
        impl Drop for Helper<'_> {
            fn drop(&mut self) {
                if profiles::mounted_folders()
                    .iter()
                    .any(|path| path == self.1)
                {
                    let _ = commands::run(Action::Unmount(self.1.to_owned()));
                }
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let start = || -> Result<_> {
            let mut child = Helper(
                Command::new(&client)
                    .env_clear()
                    .env("PATH", std::env::var_os("PATH").unwrap())
                    .env("HOME", home)
                    .env("XDG_CONFIG_HOME", home)
                    .arg("--state")
                    .arg(home.join("state"))
                    .arg("desktop-setup")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?,
                &mount,
            );
            let mut lines = BufReader::new(child.0.stdout.take().unwrap()).lines();
            let Reply::Profile {
                account, options, ..
            } = serde_json::from_str(&lines.next().unwrap()?)?
            else {
                anyhow::bail!("expected fixture profile");
            };
            writeln!(
                child.0.stdin.as_mut().unwrap(),
                "{}",
                serde_json::to_string(&Request::Connect(account))?
            )?;
            assert!(matches!(
                serde_json::from_str(&lines.next().unwrap()?)?,
                Reply::Connected { .. }
            ));
            Ok((child, lines, options))
        };
        let (mut first, mut replies, mut options) = start()?;
        writeln!(
            first.0.stdin.as_mut().unwrap(),
            "{}",
            serde_json::to_string(&Request::Mount)?
        )?;
        assert!(matches!(
            serde_json::from_str(&replies.next().unwrap()?)?,
            Reply::Done { .. }
        ));
        let mut live = profiles::Activity::default();
        live.peer_pid = Some(first.0.id() as i32);
        let profile = Profile {
            mount: Some(mount.clone()),
            state: Some(state.clone()),
            live: Some(live),
            ..Default::default()
        };
        let test = || -> Result<()> {
            let (mut next, mut replies, _) = start()?;
            let file = ProfileFile::load(config.clone())?;
            let id = stopping::mount_id(&mount).context("missing mount")?;
            options.cache_mib = 256;
            assert!(
                apply(
                    &file,
                    Some(&profile),
                    Some(id + 1),
                    Update::Stop(options.clone())
                )
                .is_err()
            );
            assert_eq!(fs::read_to_string(mount.join("example"))?, "fixture");
            let held = fs::File::open(mount.join("example"))?;
            assert!(matches!(
                apply(
                    &file,
                    Some(&profile),
                    Some(id),
                    Update::Stop(options.clone())
                )?,
                Outcome::Busy(_)
            ));
            drop(held);
            let Outcome::Stopped(Ok(options)) =
                apply(&file, Some(&profile), Some(id), Update::Stop(options))?
            else {
                anyhow::bail!("expected stop");
            };
            writeln!(
                next.0.stdin.as_mut().unwrap(),
                "{}",
                serde_json::to_string(&Request::Finish(options))?
            )?;
            assert!(matches!(
                serde_json::from_str(&replies.next().unwrap()?)?,
                Reply::Done { .. }
            ));
            assert_eq!(fs::read_to_string(mount.join("example"))?, "fixture");
            assert!(fs::read_to_string(&config)?.contains("cache_mib = 256"));
            assert!(!fs::read_to_string(&config)?.contains("state ="));
            wait_ready(&mount, &state, Some((id, first.0.id() as i32)))?;
            let stale = Action::UnmountForRemount {
                path: mount.clone(),
                state: state.clone(),
                expected: (id, first.0.id() as i32),
            };
            assert!(commands::run(stale).is_err());
            assert_eq!(fs::read_to_string(mount.join("example"))?, "fixture");
            commands::run(Action::Unmount(mount.clone()))?;
            next.0.wait()?;
            Ok(())
        };
        test()
    }

    fn respond(response: ResponseType, can_defer: bool, can_restart: bool) {
        glib::idle_add_local_once(move || {
            let dialog = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|w| w.downcast::<gtk::MessageDialog>().ok())
                .unwrap();
            assert_eq!(
                dialog.widget_for_response(ResponseType::Apply).is_some(),
                can_defer
            );
            assert_eq!(
                dialog.widget_for_response(ResponseType::Accept).is_some(),
                can_restart
            );
            dialog.response(response);
        });
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn legacy_profile_can_review_storage_without_a_destination_but_not_new_indexing() {
        let parent = gtk::Window::new();
        let (tx, _) = async_channel::unbounded();
        let mut editor = Wizard::new(&parent, Action::Setup(None), &Snapshot::default(), tx, None);
        editor.show(Step::Loading);
        editor
            .message(
                serde_json::from_value(serde_json::json!({
                    "event":"profile", "library":false, "managed":false, "local":false,
                    "account":{"client_id":"","tenant":"common",
                        "mode":"write-back","remember":true,"fresh":false},
                    "options":{"folder":"/","mountpoint":"","cache_mib":256,"cloud_thumbnails":false,
                        "mount":true,"login":false,"pin":false}
                }))
                .unwrap(),
            )
            .unwrap();
        editor.suggest_destination(&editor.form.account(true).unwrap());
        editor.show(Step::SigningIn);
        editor.back();
        assert!(editor.form.mountpoint.text().is_empty());
        editor.form.indexing.set_selected(0);
        assert!(
            editor
                .handle(Input::Next)
                .unwrap_err()
                .to_string()
                .contains("Update pilvora")
        );
        assert!(editor.commit_edit(true).is_err());
        editor.form.indexing.set_selected(2);
        let mut unsupported = editor.form.values();
        unsupported.cache_free_percent = Some(10);
        assert!(
            editor
                .edit
                .change(&editor.form.account(true).unwrap(), &unsupported)
                .is_err()
        );
        unsupported.cache_free_percent = None;
        unsupported.no_trash = Some(true);
        assert!(
            editor
                .edit
                .change(&editor.form.account(true).unwrap(), &unsupported)
                .is_err()
        );
        editor.form.cloud_thumbnails.set_active(true);
        editor.handle(Input::Next).unwrap();
        assert!(editor.step == Step::Review && editor.session.is_none());
        assert!(editor.form.review.text().contains("Not configured"));
        editor.back();
        editor.form.remote.set_text("/Other");
        assert!(editor.handle(Input::Next).is_err());
        editor.show(Step::Saving);
        let err = editor
            .updated(Outcome::Stopped(Err(anyhow::anyhow!(
                "Cannot check pending saves."
            ))))
            .unwrap_err();
        editor.failure(&err.to_string());
        assert!(editor.edit.stopped && editor.error.text().contains("Manage profiles"));
        editor.window.destroy();
        parent.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn mounted_changes_require_confirmation_and_preferences_can_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work.toml");
        let original = "cache_mib = 256\n";
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let parent = gtk::Window::new();
        let (tx, rx) = async_channel::unbounded();
        let mut state = Snapshot::default();
        let name = Some("work".to_string());
        state.profiles.push(Profile {
            name: name.clone(),
            configured: true,
            managed: false,
            mount: Some("/fixture".into()),
            state: Some("/fixture-state".into()),
            live: Some(Default::default()),
            ..Default::default()
        });
        let mut editor = Wizard::new(&parent, Action::Setup(name.clone()), &state, tx, None);
        editor.edit.file = Some(Arc::new(ProfileFile::load(path.clone()).unwrap()));
        editor.edit.mount_id = Some(1);
        editor.show(Step::Loading);
        editor
            .message(
                serde_json::from_value::<Reply>(serde_json::json!({
                    "event":"profile", "library":false, "managed":false, "local":false,
                    "account":{"client_id":"00001111-aaaa-2222-bbbb-3333cccc4444","tenant":"common",
                        "mode":"write-back","remember":true,"fresh":false},
                    "options":{"folder":"/Docs","mountpoint":"~/Drive","cache_mib":256,"cloud_thumbnails":false,
                        "mount":true,"login":false,"pin":false}
                }))
                .unwrap(),
            )
            .unwrap();
        assert!(editor.handle(Input::Next).is_err());
        assert!(editor.step == Step::Settings);
        editor.form.remote.set_text("/Other");
        editor.handle(Input::Next).unwrap();
        assert_eq!(editor.next.label().as_deref(), Some("Apply changes…"));
        respond(ResponseType::Cancel, false, true);
        editor.confirm_edit().await.unwrap();
        editor
            .edit
            .active
            .as_mut()
            .unwrap()
            .live
            .as_mut()
            .unwrap()
            .offline = true;
        respond(ResponseType::Cancel, false, false);
        editor.confirm_edit().await.unwrap();
        assert!(editor.step == Step::Review && editor.session.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        editor.back();
        editor.form.remote.set_text("/Docs");
        editor.edit.stopped = true;
        editor.show(Step::Saving);
        editor
            .message(Reply::Invalid {
                message: "Invalid folder".into(),
            })
            .unwrap();
        for previews in [false, true] {
            editor.form.cloud_thumbnails.set_active(previews);
            editor.handle(Input::Next).unwrap();
            assert_eq!(editor.next.label().as_deref(), Some("Save and remount"));
            assert!(editor.commit_edit(true).is_err());
            assert!(editor.form.values().mount);
            editor.back();
        }
        editor.edit.stopped = false;
        // Manual stops exclude competing edits without a service dialog.
        let options = editor.form.values();
        editor.start_update(Update::Stop(options.clone())).unwrap();
        assert!(matches!(
            editor.edit.registry.borrow().get(&name),
            Some(None)
        ));
        assert!(editor.start_update(Update::Stop(options)).is_err());
        assert!(matches!(rx.recv().await.unwrap(), Input::Applied(Err(_))));
        assert!(editor.edit.registry.borrow().is_empty());
        editor.show(Step::Settings);
        // Accept a managed restart with a missing fixture mount. The registry
        // must expose the progress dialog until verification rejects the mount.
        editor.managed = true;
        let p = editor.edit.active.as_mut().unwrap();
        p.live.as_mut().unwrap().offline = false;
        p.managed = true;
        editor.form.cloud_thumbnails.set_active(false);
        editor.edit.before.as_mut().unwrap().1.cache_mib = 512;
        editor.handle(Input::Next).unwrap();
        respond(ResponseType::Accept, true, true);
        editor.confirm_edit().await.unwrap();
        let dialog = editor.edit.registry.borrow()[&name].clone().unwrap();
        dialog.present();
        dialog.hide();
        editor.edit.registry.borrow()[&name]
            .as_ref()
            .unwrap()
            .present();
        assert!(dialog.is_visible());
        assert!(editor.commit_edit(false).is_err());
        assert!(matches!(rx.recv().await.unwrap(), Input::Applied(Err(_))));
        assert!(editor.edit.registry.borrow().is_empty());
        editor.edit.registry.borrow_mut().insert(name.clone(), None);
        assert!(editor.commit_edit(false).is_err());
        editor.edit.release(&name);
        assert!(editor.edit.registry.borrow().contains_key(&name));
        editor.edit.registry.borrow_mut().clear();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        editor.show(Step::Settings);
        editor.managed = false;
        let p = editor.edit.active.as_mut().unwrap();
        p.live.as_mut().unwrap().offline = true;
        p.managed = false;
        editor.edit.before.as_mut().unwrap().1.cache_mib = 256;
        editor.form.cloud_thumbnails.set_active(true);
        editor.handle(Input::Next).unwrap();
        respond(ResponseType::Apply, true, false);
        editor.confirm_edit().await.unwrap();
        let input = glib::future_with_timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        editor.handle(input).unwrap();
        assert!(editor.step == Step::Done);
        assert!(editor.status.text().contains("next mount"));
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("cloud_thumbnails = true")
        );
        editor.window.destroy();
        parent.destroy();
    }
}
