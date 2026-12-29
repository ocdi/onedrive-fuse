//! Edit storage policy without connecting to OneDrive or changing a live mount.
use crate::preferences::{CacheControls, Defaults};
use crate::profiles::{config_home, private_file, valid_name};
use crate::setup_protocol::DEFAULT_THUMBNAIL_LIMIT;
use crate::window::{dialog_actions, label, padded};
use anyhow::{Context, Result, ensure};
use gtk::prelude::*;
use gtk::{Orientation, ResponseType, gio, glib};
use std::io::Write;
use std::path::PathBuf;
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Value};

#[derive(serde::Deserialize, Clone, PartialEq)]
struct Policy {
    #[serde(default = "default_mib")]
    cache_mib: u32,
    cache_free_percent: Option<u8>,
    #[serde(default)]
    cloud_thumbnails: bool,
    #[serde(default = "default_limit")]
    thumbnail_limit: std::num::NonZeroU16,
}

fn default_mib() -> u32 {
    Defaults::default().cache_mib
}

fn default_limit() -> std::num::NonZeroU16 {
    DEFAULT_THUMBNAIL_LIMIT
}

struct ProfileFile {
    path: PathBuf,
    original: String,
    saved: Policy,
}

impl ProfileFile {
    fn load(path: PathBuf) -> Result<Self> {
        let original = private_file(&path)?;
        let saved: Policy = toml::from_str(&original)
            .map_err(|_| anyhow::anyhow!("Cannot read storage settings for this profile."))?;
        ensure!(
            saved
                .cache_free_percent
                .is_none_or(|v| (1..=99).contains(&v)),
            "Invalid free space percentage"
        );
        Ok(Self {
            path,
            original,
            saved,
        })
    }

    fn save(&self, policy: Policy) -> Result<()> {
        if self.saved == policy {
            return Ok(());
        }
        let mut doc = self
            .original
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Cannot edit this profile."))?;
        let mut set = |key: &str, mut value: Value| {
            if let Some(old) = doc.get(key).and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            doc[key] = Item::Value(value);
        };
        if self.saved.cache_mib != policy.cache_mib {
            set("cache_mib", i64::from(policy.cache_mib).into());
        }
        if self.saved.cloud_thumbnails != policy.cloud_thumbnails {
            set("cloud_thumbnails", policy.cloud_thumbnails.into());
        }
        if self.saved.thumbnail_limit != policy.thumbnail_limit {
            set(
                "thumbnail_limit",
                i64::from(policy.thumbnail_limit.get()).into(),
            );
        }
        if self.saved.cache_free_percent != policy.cache_free_percent {
            if let Some(percent) = policy.cache_free_percent {
                set("cache_free_percent", i64::from(percent).into());
            } else {
                doc.remove("cache_free_percent");
            }
        }
        let dir = self.path.parent().context("Missing profile directory")?;
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(doc.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        // Setup uses this same directory lock: a rename changes the
        // profile inode, so locking the profile itself would not suffice.
        let directory = std::fs::File::open(dir)?;
        directory
            .try_lock()
            .context("Configuration busy; retry saving")?;
        ensure!(
            private_file(&self.path)? == self.original,
            "Profile changed. Reopen storage settings before saving."
        );
        file.persist(&self.path)?;
        directory.sync_all()?;
        Ok(())
    }
}

pub async fn open(parent: &gtk::ApplicationWindow, name: Option<String>) -> Result<gtk::Window> {
    let title = format!(
        "Storage settings — {}",
        name.as_deref().unwrap_or("Default")
    );
    let profile = gio::spawn_blocking(move || {
        let root = config_home()?.join("onedrive-fuse");
        let path = match name {
            Some(name) => {
                ensure!(valid_name(&name), "Invalid profile name");
                root.join(format!("profiles/{name}.toml"))
            }
            None => root.join("config.toml"),
        };
        ProfileFile::load(path)
    })
    .await
    .map_err(|_| anyhow::anyhow!("Could not load storage settings"))??;
    Ok(show(parent.upcast_ref(), &title, profile))
}

fn show(parent: &gtk::Window, title: &str, profile: ProfileFile) -> gtk::Window {
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(460)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog
        .add_button("Save", ResponseType::Accept)
        .add_css_class("suggested-action");
    dialog_actions(&dialog, ResponseType::Accept);
    let body = padded(Orientation::Vertical, 12, 20);
    dialog.content_area().append(&body);
    body.append(&label("Local cache", "heading"));
    let cache = CacheControls::new(&Defaults::default());
    cache.load(profile.saved.cache_mib, profile.saved.cache_free_percent);
    body.append(&cache.row);
    let note = |text: &str| {
        let hint = label(text, "dim-label");
        hint.set_wrap(true);
        hint.set_max_width_chars(48);
        body.append(&hint);
    };
    note("Pinned files and unsynced edits are protected and can exceed the cache limit.");
    let enabled =
        gtk::CheckButton::with_label("OneDrive thumbnails in Files and Dolphin (experimental)");
    enabled.set_active(profile.saved.cloud_thumbnails);
    body.append(&enabled);
    let row = gtk::Box::new(Orientation::Horizontal, 12);
    row.append(&gtk::Label::new(Some("Maximum pending thumbnails")));
    let limit = gtk::SpinButton::with_range(1., f64::from(u16::MAX), 1.);
    limit.set_numeric(true);
    limit.set_value(profile.saved.thumbnail_limit.get().into());
    row.append(&limit);
    enabled
        .bind_property("active", &row, "sensitive")
        .sync_create()
        .build();
    body.append(&row);
    note(
        "Desktop previews are separate from the local cache and can remain after unmount or loss of shared access.",
    );
    note("Changes take effect the next time you mount this profile or restart its service.");
    let error = label("", "error");
    error.set_wrap(true);
    error.set_max_width_chars(48);
    error.set_visible(false);
    body.append(&error);
    let window = dialog.clone().upcast();
    let profile = std::sync::Arc::new(profile);
    dialog.present();
    glib::spawn_future_local(async move {
        while dialog.run_future().await == ResponseType::Accept {
            limit.update();
            let (cache_mib, cache_free_percent) = cache.values();
            let policy = Policy {
                cache_mib,
                cache_free_percent,
                cloud_thumbnails: enabled.is_active(),
                thumbnail_limit: std::num::NonZeroU16::new(limit.value_as_int() as u16).unwrap(),
            };
            dialog.set_sensitive(false);
            dialog.set_deletable(false);
            let store = profile.clone();
            let result = gio::spawn_blocking(move || store.save(policy))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not save storage settings")));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn dialog_loads_and_saves_without_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.toml");
        fs::write(&path, "cache_free_percent = 17\nthumbnail_limit = 321\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let parent = gtk::Window::new();
        let window = show(
            &parent,
            "Storage settings",
            ProfileFile::load(path.clone()).unwrap(),
        );
        let dialog = window.downcast::<gtk::Dialog>().unwrap();
        let body = dialog.content_area().first_child().unwrap();
        let mut child = body.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Some(check) = widget.downcast_ref::<gtk::CheckButton>() {
                check.set_active(true);
            }
        }
        let context = glib::MainContext::default();
        while context.pending() {
            context.iteration(false);
        }
        dialog.response(ResponseType::Accept);
        let start = std::time::Instant::now();
        while dialog.is_visible() && start.elapsed().as_secs() < 3 {
            context.iteration(false);
            std::thread::yield_now();
        }
        let saved = ProfileFile::load(path).unwrap().saved;
        assert!(saved.cloud_thumbnails);
        assert_eq!(saved.cache_free_percent, Some(17));
        assert_eq!(saved.thumbnail_limit.get(), 321);
        parent.destroy();
    }

    #[test]
    fn storage_preserves_profile_and_detects_external_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.toml");
        let original = "# account\nfolder = '/test'\ncache_mib = 512 # fixed\n";
        fs::write(&path, original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let profile = ProfileFile::load(path.clone())?;
        assert_eq!(profile.saved.cache_free_percent, None);
        assert_eq!(profile.saved.thumbnail_limit, DEFAULT_THUMBNAIL_LIMIT);
        let mut policy = profile.saved.clone();
        policy.cache_free_percent = Some(15);
        policy.cloud_thumbnails = true;
        policy.thumbnail_limit = 1234u16.try_into()?;
        let writer = fs::File::open(dir.path())?;
        writer.try_lock()?;
        assert!(profile.save(policy.clone()).is_err());
        assert_eq!(fs::read_to_string(&path)?, original);
        drop(writer);
        profile.save(policy.clone())?;
        assert!(fs::read_to_string(&path)?.starts_with(original));
        let profile = ProfileFile::load(path.clone())?;
        assert!(profile.saved == policy);
        policy.cache_free_percent = None;
        policy.cache_mib = 2048;
        profile.save(policy.clone())?;
        assert!(fs::read_to_string(&path)?.contains("cache_mib = 2048 # fixed"));
        assert!(ProfileFile::load(path.clone())?.saved == policy);
        fs::write(&path, original)?;
        assert!(profile.save(policy).is_err());
        assert_eq!(fs::read_to_string(path)?, original);
        Ok(())
    }
}
