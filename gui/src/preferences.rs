//! Desktop defaults are copied into new profiles. The mount and login service
//! always use the individual profile, even after the defaults change.
use crate::profiles::{config_home, private_file, profile_client_id, valid_name};
use crate::setup_protocol::DEFAULT_CLIENT_ID;
use crate::window::{dialog_actions, label, padded};
use anyhow::{Context, Result, ensure};
use gtk::prelude::*;
use gtk::{Orientation, ResponseType, gio, glib};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    pub download_popup: bool,
    pub client_id: Option<String>,
    pub cache_mib: u32,
    #[serde(default)]
    pub cache_free_percent: Option<u8>,
    pub remember: bool,
    pub no_trash: bool,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            download_popup: true,
            client_id: None,
            cache_mib: 1024,
            cache_free_percent: Some(10),
            remember: true,
            no_trash: false,
        }
    }
}

#[derive(Clone)]
pub struct CacheControls {
    pub row: gtk::Box,
    mode: gtk::DropDown,
    fixed: gtk::SpinButton,
    percent: gtk::SpinButton,
}

impl CacheControls {
    pub fn new(defaults: &Defaults) -> Self {
        let row = gtk::Box::new(Orientation::Horizontal, 8);
        let mode = gtk::DropDown::from_strings(&["Keep disk free (%)", "Fixed limit (MiB)"]);
        mode.set_hexpand(true);
        let fixed = gtk::SpinButton::with_range(0., u32::MAX as f64, 128.);
        let percent = gtk::SpinButton::with_range(1., 99., 1.);
        row.append(&mode);
        for spin in [&fixed, &percent] {
            spin.set_numeric(true);
            row.append(spin);
        }
        let controls = Self {
            row,
            mode,
            fixed,
            percent,
        };
        let fixed = controls.fixed.clone();
        let percent = controls.percent.clone();
        controls.mode.connect_selected_notify(move |mode| {
            fixed.set_visible(mode.selected() == 1);
            percent.set_visible(mode.selected() == 0);
        });
        controls.load(defaults.cache_mib, defaults.cache_free_percent);
        controls
    }

    pub fn load(&self, mib: u32, percent: Option<u8>) {
        self.fixed.set_value(mib.into());
        self.percent.set_value(percent.unwrap_or(10).into());
        self.fixed.set_visible(percent.is_none());
        self.percent.set_visible(percent.is_some());
        self.mode.set_selected(u32::from(percent.is_none()));
    }

    pub fn values(&self) -> (u32, Option<u8>) {
        self.fixed.update();
        self.percent.update();
        (
            self.fixed.value() as u32,
            (self.mode.selected() == 0).then(|| self.percent.value() as u8),
        )
    }
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn usable_id(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| valid_id(s))
}

fn detect(dir: &Path, env_id: Option<String>) -> Option<(String, &'static str)> {
    if let Some(id) = usable_id(env_id) {
        return Some((id, "PILVORA_CLIENT_ID"));
    }
    if let Ok(Some(name)) = crate::profile_layout::selected(dir)
        && let Some(id) = usable_id(profile_client_id(
            &dir.join(format!("profiles/{name}.toml")),
        ))
    {
        return Some((id, "your default profile"));
    }
    // Without a default profile, only infer a registration if all the
    // configured named profiles with usable IDs agree.
    let mut found: Option<String> = None;
    for entry in fs::read_dir(dir.join("profiles")).ok()?.flatten() {
        let path = entry.path();
        if !path
            .file_name()?
            .to_str()
            .and_then(|s| s.strip_suffix(".toml"))
            .is_some_and(valid_name)
        {
            continue;
        }
        if let Some(id) = usable_id(profile_client_id(&path)) {
            if found
                .as_ref()
                .is_some_and(|old| !old.eq_ignore_ascii_case(&id))
            {
                return None;
            }
            found = Some(id);
        }
    }
    found.map(|id| (id, "your saved profiles"))
}

pub struct Preferences {
    path: PathBuf,
    original: Option<String>,
    saved: Defaults,
    detected: Option<(String, &'static str)>,
}

fn read(path: &Path) -> Result<Option<String>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(Some(private_file(path)?)),
    }
}

impl Preferences {
    pub async fn set_download_popup(enabled: bool) -> Result<()> {
        let mut prefs = Self::current().await?;
        prefs.saved.download_popup = enabled;
        gio::spawn_blocking(move || prefs.save(&prefs.saved))
            .await
            .map_err(|_| anyhow::anyhow!("Could not save download settings"))?
    }

    fn load(dir: &Path, env_id: Option<String>) -> Result<Self> {
        let path = dir.join("gui.toml");
        let original = read(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        let saved = match &original {
            Some(text) => toml::from_str::<Defaults>(text)
                .map_err(|_| anyhow::anyhow!("Invalid desktop settings in {}", path.display()))?,
            None => Defaults::default(),
        };
        Ok(Self {
            path,
            original,
            saved,
            detected: detect(dir, env_id),
        })
    }

    pub async fn current() -> Result<Self> {
        gio::spawn_blocking(|| {
            Self::load(
                &config_home()?.join("pilvora"),
                std::env::var("PILVORA_CLIENT_ID").ok(),
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("Could not load general settings"))?
    }

    pub fn defaults(&self) -> Defaults {
        let mut defaults = self.saved.clone();
        if defaults.client_id.is_none() {
            defaults.client_id = Some(
                self.detected
                    .as_ref()
                    .map_or_else(|| DEFAULT_CLIENT_ID.into(), |(id, _)| id.clone()),
            );
        }
        defaults
    }

    fn save(&self, defaults: &Defaults) -> Result<()> {
        ensure!(
            defaults.client_id.as_deref().is_none_or(valid_id),
            "Enter a public application ID or clear the field to use automatic detection."
        );
        let dir = self
            .path
            .parent()
            .context("Missing configuration directory")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string_pretty(defaults)?.as_bytes())?;
        file.as_file().sync_all()?;
        ensure!(
            read(&self.path)? == self.original,
            "General settings changed while this window was open. Reopen it before saving."
        );
        if self.original.is_some() {
            file.persist(&self.path)?;
        } else {
            file.persist_noclobber(&self.path)?;
        }
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub fn open(self, parent: &gtk::ApplicationWindow) -> gtk::Window {
        let dialog = gtk::Dialog::builder()
            .title("Defaults for new profiles")
            .transient_for(parent)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(470)
            .build();
        dialog.add_button("Cancel", ResponseType::Cancel);
        dialog
            .add_button("Save", ResponseType::Accept)
            .add_css_class("suggested-action");
        dialog_actions(&dialog, ResponseType::Accept);
        let body = padded(Orientation::Vertical, 12, 20);
        dialog.content_area().append(&body);
        body.append(&label("Defaults for new profiles", "title-3"));
        body.append(&label(
            "Existing profiles keep their own settings.",
            "dim-label",
        ));
        body.append(&label("Application (client) ID", "heading"));
        let client = gtk::Entry::new();
        client.set_text(self.saved.client_id.as_deref().unwrap_or_default());
        let hint = if let Some((id, source)) = &self.detected {
            client.set_placeholder_text(Some(id));
            format!("Leave blank to use the ID from {source}.")
        } else {
            client.set_placeholder_text(Some(DEFAULT_CLIENT_ID));
            "Leave blank to use the built-in Pilvora application.".into()
        };
        body.append(&client);
        let help = label(&hint, "dim-label");
        help.set_wrap(true);
        help.set_max_width_chars(48);
        body.append(&help);
        body.append(&label("Local cache for new profiles", "heading"));
        let cache = CacheControls::new(&self.saved);
        body.append(&cache.row);
        let remember = gtk::CheckButton::with_label("Remember sign-in in the desktop keyring");
        remember.set_active(self.saved.remember);
        body.append(&remember);
        let no_trash = gtk::CheckButton::with_label("Skip Trash in GNOME Files");
        no_trash.set_active(self.saved.no_trash);
        body.append(&no_trash);
        let warning = label(
            "Synced files go to the OneDrive Recycle Bin. Deleting local-only files or new files awaiting upload is permanent. Existing Trash folders take precedence.",
            "dim-label",
        );
        warning.set_wrap(true);
        warning.set_max_width_chars(48);
        body.append(&warning);
        let error = label("", "error");
        error.set_visible(false);
        error.set_wrap(true);
        error.set_max_width_chars(48);
        body.append(&error);
        dialog.present();
        let window = dialog.clone().upcast();
        let prefs = std::sync::Arc::new(self);
        glib::spawn_future_local(async move {
            while dialog.run_future().await == ResponseType::Accept {
                let (cache_mib, cache_free_percent) = cache.values();
                let id = client.text().trim().to_owned();
                let defaults = Defaults {
                    download_popup: prefs.saved.download_popup,
                    client_id: (!id.is_empty()).then_some(id),
                    cache_mib,
                    cache_free_percent,
                    remember: remember.is_active(),
                    no_trash: no_trash.is_active(),
                };
                dialog.set_sensitive(false);
                dialog.set_deletable(false);
                let store = prefs.clone();
                let result = gio::spawn_blocking(move || store.save(&defaults))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not save general settings")));
                let Err(e) = result else { break };
                dialog.set_sensitive(true);
                dialog.set_deletable(true);
                error.set_text(&format!("{e:#}"));
                error.set_visible(true);
            }
            dialog.destroy();
        });
        window
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::tempdir;

    const PERSONAL: &str = "00001111-aaaa-2222-bbbb-3333cccc4444";
    const WORK: &str = "11112222-bbbb-3333-cccc-4444dddd5555";

    fn profile(path: &Path, id: &str) {
        fs::write(
            path,
            format!("client_id = '{id}'\nmode = 'write-back'\ncache_mib = 4\nremember = false\n"),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn fresh_setup_uses_the_project_registration() -> Result<()> {
        let dir = tempdir()?;
        let prefs = Preferences::load(dir.path(), None)?;
        assert!(valid_id(DEFAULT_CLIENT_ID));
        assert_eq!(
            prefs.defaults().client_id.as_deref(),
            Some(DEFAULT_CLIENT_ID)
        );
        assert!(!prefs.path.exists());
        Ok(())
    }

    #[test]
    fn only_public_id_is_inferred_and_overrides_do_not_change_profiles() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("profiles"))?;
        let default = root.join("profiles/default.toml");
        profile(&default, PERSONAL);
        let before = fs::read(&default)?;
        let prefs = Preferences::load(root, None)?;
        let automatic = prefs.defaults();
        assert_eq!(automatic.client_id.as_deref(), Some(PERSONAL));
        assert!(automatic.remember);
        assert!(!automatic.no_trash);
        assert_eq!(automatic.cache_mib, 1024);
        assert_eq!(automatic.cache_free_percent, Some(10));
        assert!(!prefs.path.exists());
        assert_eq!(
            Preferences::load(root, Some(WORK.into()))?
                .defaults()
                .client_id
                .as_deref(),
            Some(WORK)
        );
        let custom = Defaults {
            download_popup: false,
            client_id: Some(WORK.into()),
            cache_mib: 512,
            cache_free_percent: None,
            remember: false,
            no_trash: true,
        };
        prefs.save(&custom)?;
        assert_eq!(prefs.path.metadata()?.permissions().mode() & 0o777, 0o600);
        let edited = Preferences::load(root, Some(PERSONAL.into()))?;
        assert!(!edited.defaults().download_popup);
        assert_eq!(edited.defaults().client_id.as_deref(), Some(WORK));
        assert!(!edited.defaults().remember);
        assert!(edited.defaults().no_trash);
        assert_eq!(edited.defaults().cache_mib, 512);
        assert_eq!(edited.defaults().cache_free_percent, None);
        assert!(prefs.save(&custom).is_err());
        edited.save(&Defaults::default())?;
        assert_eq!(
            Preferences::load(root, None)?
                .defaults()
                .client_id
                .as_deref(),
            Some(PERSONAL)
        );
        assert!(!fs::read_to_string(&prefs.path)?.contains("client_id"));
        assert_eq!(fs::read(&default)?, before);
        Ok(())
    }

    #[test]
    fn only_reuse_a_named_registration_when_unambiguous() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let profiles = root.join("profiles");
        fs::create_dir(&profiles)?;
        let inferred = || detect(root, None).map(|v| v.0);
        assert_eq!(inferred(), None);
        profile(&profiles.join("work.toml"), WORK);
        profile(&profiles.join("docs.toml"), &WORK.to_uppercase());
        profile(&profiles.join("broken.toml"), "invalid");
        assert!(inferred().unwrap().eq_ignore_ascii_case(WORK));
        profile(&profiles.join("personal.toml"), PERSONAL);
        assert_eq!(inferred(), None);
        fs::write(root.join("default-profile"), "personal")?;
        fs::set_permissions(
            root.join("default-profile"),
            fs::Permissions::from_mode(0o600),
        )?;
        assert_eq!(inferred().as_deref(), Some(PERSONAL));
        Ok(())
    }

    #[test]
    fn reject_secrets_and_unsafe_files() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let prefs = Preferences::load(root, None)?;
        assert!(
            prefs
                .save(&Defaults {
                    client_id: Some("invalid".into()),
                    ..Defaults::default()
                })
                .is_err()
        );
        assert!(!prefs.path.exists());
        let other = root.join("other.toml");
        profile(&other, PERSONAL);
        fs::create_dir(root.join("profiles"))?;
        symlink(&other, root.join("profiles/default.toml"))?;
        assert!(detect(root, None).is_none());
        symlink(&other, &prefs.path)?;
        assert!(Preferences::load(root, None).is_err());
        assert!(prefs.save(&Defaults::default()).is_err());
        assert!(fs::read_to_string(&other)?.contains(PERSONAL));
        Ok(())
    }
}
