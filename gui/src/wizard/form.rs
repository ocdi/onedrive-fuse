use super::{Input, Tx};
use crate::{
    preferences::{CacheControls, Defaults, valid_id},
    profiles::valid_name,
    setup_protocol::{
        Account, DEFAULT_CLIENT_ID, DEFAULT_THUMBNAIL_LIMIT, DirectoryRules, Indexing, Mode,
        Options, VideoDownloads,
    },
    window::label,
};
use anyhow::{Result, ensure};
use gtk::prelude::*;
use gtk::{Align, Box, Button, CheckButton, DropDown, Entry, Label, Orientation};
use std::path::{Path, PathBuf};

pub fn note(text: &str) -> Label {
    let widget = label(text, "dim-label");
    widget.set_wrap(true);
    widget.set_max_width_chars(50);
    widget
}

pub fn page(stack: &gtk::Stack, id: &str) -> Box {
    let body = Box::new(Orientation::Vertical, 14);
    stack.add_named(&body, Some(id));
    body
}

fn field(title: &str, widget: &impl IsA<gtk::Widget>) -> Box {
    let group = Box::new(Orientation::Vertical, 5);
    let caption = label(title, "heading");
    caption.set_mnemonic_widget(Some(widget));
    group.append(&caption);
    group.append(widget);
    group
}

fn entry(hint: &str) -> Entry {
    Entry::builder()
        .placeholder_text(hint)
        .hexpand(true)
        .build()
}

fn connect_chooser(
    window: &gtk::Window,
    choose: &Button,
    target: &Entry,
    title: &'static str,
    action: gtk::FileChooserAction,
) {
    let parent = window.downgrade();
    let target = target.clone();
    choose.connect_clicked(move |_| {
        let dialog = gtk::FileChooserNative::new(
            Some(title),
            parent.upgrade().as_ref(),
            action,
            Some("Select"),
            Some("Cancel"),
        );
        let target = target.clone();
        gtk::glib::spawn_future_local(async move {
            if dialog.run_future().await == gtk::ResponseType::Accept
                && let Some(path) = dialog.file().and_then(|f| f.path())
                && let Some(text) = path.to_str()
            {
                target.set_text(text);
            }
            dialog.destroy();
        });
    });
}

#[derive(Clone)]
struct Directories {
    names: Box,
    developer: CheckButton,
    file: Entry,
}

impl Directories {
    fn add(names: &Box, name: &str) -> Entry {
        let input = entry("Directory name");
        input.set_text(name);
        input.set_icon_from_icon_name(
            gtk::EntryIconPosition::Secondary,
            Some("edit-delete-symbolic"),
        );
        input.set_icon_tooltip_text(gtk::EntryIconPosition::Secondary, Some("Remove name"));
        let list = names.downgrade();
        input.connect_icon_press(move |input, _| {
            if let Some(list) = list.upgrade() {
                list.remove(input);
            }
        });
        names.append(&input);
        input
    }

    fn new(window: &gtk::Window, preferences: &Box) -> Self {
        preferences.append(&label("Local-only directories", "heading"));
        preferences.append(&note("Only new matching directories and their contents stay on this computer, with no cloud backup. Existing synced folders keep syncing. Existing local-only folders stay local even if you remove a rule."));
        let developer = CheckButton::with_label("Developer compatibility");
        preferences.append(&developer);
        preferences.append(&note(&format!(
            "Also keep these directory names local at any depth: {}",
            crate::directory_rules::DEVELOPER_NAMES.join(", ")
        )));
        let names = Box::new(Orientation::Vertical, 5);
        let add = Button::with_label("Add directory name");
        add.set_halign(Align::Start);
        let list = names.clone();
        add.connect_clicked(move |_| {
            Self::add(&list, "").grab_focus();
        });
        preferences.append(&field("Custom names at any depth", &names));
        preferences.append(&add);
        let row = Box::new(Orientation::Horizontal, 6);
        let file = entry("No ignore file");
        file.set_editable(false);
        let choose = Button::with_label("Choose…");
        let clear = Button::with_label("Clear");
        let target = file.clone();
        clear.connect_clicked(move |_| target.set_text(""));
        connect_chooser(
            window,
            &choose,
            &file,
            "Choose a trusted local ignore file",
            gtk::FileChooserAction::Open,
        );
        row.append(&file);
        row.append(&choose);
        row.append(&clear);
        preferences.append(&field("Ignore file (optional)", &row));
        preferences.append(&note("Choose a trusted file outside the mount. Git ignore patterns apply to directories relative to the mount root at startup."));
        Self {
            names,
            developer,
            file,
        }
    }

    fn load(&self, rules: DirectoryRules) {
        while let Some(input) = self.names.first_child() {
            self.names.remove(&input);
        }
        for name in rules.local_only {
            Self::add(&self.names, &name);
        }
        self.developer.set_active(rules.developer_compatibility);
        self.file.set_text(
            rules
                .ignore_file
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or_default(),
        );
    }

    fn values(&self) -> DirectoryRules {
        let mut local_only = Vec::new();
        let mut child = self.names.first_child();
        while let Some(input) = child {
            child = input.next_sibling();
            local_only.push(input.downcast::<Entry>().unwrap().text().to_string());
        }
        let file = self.file.text();
        DirectoryRules {
            local_only,
            developer_compatibility: self.developer.is_active(),
            ignore_file: (!file.is_empty()).then(|| PathBuf::from(file.as_str())),
        }
    }
}

pub struct Form {
    pub name: Entry,
    pub kind: DropDown,
    pub site: Entry,
    pub link: Entry,
    pub link_name: Label,
    client: Entry,
    advanced: gtk::Expander,
    pub(super) tenant: Entry,
    pub(super) mode: DropDown,
    shared_folders: CheckButton,
    remember: CheckButton,
    fresh: CheckButton,
    pub(super) browser: CheckButton,
    pub remote: Entry,
    pub folders: gtk::ScrolledWindow,
    pub mountpoint: Entry,
    destination: Box,
    account_slot: Box,
    folder_slot: Box,
    pub customize: CheckButton,
    directories: Directories,
    cache: CacheControls,
    video_downloads: DropDown,
    pin: CheckButton,
    no_trash: CheckButton,
    pub(super) cloud_thumbnails: CheckButton,
    thumbnail_limit: gtk::SpinButton,
    pub(super) indexing: DropDown,
    pub login: CheckButton,
    mount: CheckButton,
    pub review: Label,
    pub warning: Label,
}

const INDEXING: [&str; 3] = [
    "Exclude entire drive",
    "Exclude selected folders",
    "Allow indexing everywhere",
];

const ACCESS: [&str; 3] = [
    "Read only",
    "Read and write",
    "Read and write · background uploads",
];

impl Form {
    pub fn new(
        window: &gtk::Window,
        stack: &gtk::Stack,
        tx: &Tx,
        create: bool,
        defaults: Option<Defaults>,
    ) -> Self {
        let configured = defaults.is_none();
        let defaults = defaults.unwrap_or_default();
        let account = page(stack, "account");
        if create {
            account.set_spacing(9);
        }
        let name = entry("e.g. personal or work");
        name.set_sensitive(create);
        name.set_max_length(64);
        let profile = field("Profile name", &name);
        if !create {
            account.append(&profile);
        }
        let kind = DropDown::from_strings(&[
            "OneDrive Personal",
            "OneDrive for Business",
            "SharePoint Online",
            "Shared folder link",
        ]);
        kind.set_sensitive(!configured);
        account.append(&field("Account type", &kind));
        let site = entry("https://contoso.sharepoint.com/sites/Team");
        let site_field = field("SharePoint site URL", &site);
        site_field.set_visible(false);
        account.append(&site_field);
        let link = entry("Paste a OneDrive or SharePoint folder link");
        link.set_visibility(false);
        link.set_max_length(8192);
        let link_field = field("Sharing link", &link);
        link_field.append(&note("Pilvora saves the folder and account IDs and discards the link. Read-only setup requires Files.ReadWrite for link lookup."));
        link_field.set_visible(false);
        account.append(&link_field);
        let client = entry("xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx");
        client.set_text(defaults.client_id.as_deref().unwrap_or_default());
        let app = field("Application (client) ID", &client);
        let registration_link = gtk::LinkButton::with_label(
            "https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade",
            "Find your public client ID in Microsoft Entra",
        );
        registration_link.set_halign(Align::Start);
        registration_link.set_tooltip_text(Some(
            "Use an app with public client flows enabled. Never enter a client secret.",
        ));
        app.append(&registration_link);
        let tenant = entry("common, consumers, organizations or a directory ID");
        tenant.set_text(&std::env::var("PILVORA_TENANT").unwrap_or_else(|_| "common".into()));
        let mode = DropDown::from_strings(&ACCESS);
        account.append(&field("File access", &mode));
        let shared_folders =
            CheckButton::with_label("Enable shared folder shortcuts (experimental)");
        let shared_note =
            note("Shared folders require an internet connection and Files.Read.All permission.");
        let access =
            note("Read-only lets you browse and download files without changing OneDrive.");
        account.append(&access);
        let shared_help = shared_note.clone();
        let account_kind = kind.downgrade();
        mode.connect_selected_notify(move |m| {
            access.set_text(match m.selected() {
                0 => "Read-only lets you browse and download files without changing OneDrive.",
                1 if account_kind.upgrade().is_some_and(|k|k.selected()==3) => "Requires Files.ReadWrite.All. Saves and deletions affect the owner’s files immediately. Microsoft checks your permission for each change.",
                1 => "Edits and deletions change files on OneDrive. Saves wait for upload.",
                _ => "Edits and deletions affect OneDrive. Saves can finish locally before upload.",
            });
            shared_help.set_text(if m.selected() == 0 {
                "Shared folders require an internet connection and Files.Read.All permission."
            } else {
                "Shared folders request Files.ReadWrite.All. Where you have edit access, saves and deletions affect the owner’s files immediately."
            });
        });
        if create {
            mode.set_selected(Mode::WriteBack as u32);
        }
        let remember = CheckButton::with_label("Remember sign-in in the desktop keyring");
        remember.set_active(defaults.remember);
        if !create {
            account.append(&shared_folders);
            account.append(&shared_note);
            account.append(&remember);
            account.append(&note("Browsing or saving reuses a matching remembered sign-in. Read-only and writable access use separate sign-ins. Changing the application ID or tenant requires a new sign-in. Microsoft may ask you to approve new permissions."));
        }
        let fresh = CheckButton::with_label("Sign in again instead of using the saved account");
        fresh.set_visible(!create);
        let browser = CheckButton::with_label("Sign in with browser instead of a device code");
        let previous = fresh.clone();
        browser.connect_toggled(move |b| previous.set_sensitive(!b.is_active()));
        if create {
            browser.set_active(client.text().eq_ignore_ascii_case(DEFAULT_CLIENT_ID));
            let method = browser.clone();
            client.connect_changed(move |id| {
                method.set_active(id.text().trim().eq_ignore_ascii_case(DEFAULT_CLIENT_ID));
            });
        }
        let advanced = gtk::Expander::new(Some(if create {
            "Advanced settings"
        } else {
            "Sign-in options"
        }));
        advanced.set_expanded(!configured && !valid_id(&client.text()));
        let extra = Box::new(Orientation::Vertical, 8);
        extra.set_margin_top(8);
        let customize =
            CheckButton::with_label("Choose folders, offline downloads and cache settings");
        if create {
            extra.append(&customize);
            extra.append(&profile);
            extra.append(&shared_folders);
            extra.append(&shared_note);
        }
        extra.append(&browser);
        extra.append(&note("Clear this option to use a device code. Browser sign-in starts a new session on this computer. Custom registrations need the http://localhost redirect."));
        extra.append(&app);
        extra.append(&field("Microsoft tenant", &tenant));
        extra.append(&fresh);
        advanced.set_child(Some(&extra));
        let directory = tenant.clone();
        kind.connect_selected_notify(move |k| {
            link_field.set_visible(k.selected() == 3 && !configured);
            site_field.set_visible(k.selected() == 2 && !configured);
            if matches!(
                directory.text().trim().to_ascii_lowercase().as_str(),
                "common" | "consumers" | "organizations"
            ) {
                directory.set_text(if matches!(k.selected(), 0 | 3) {
                    "common"
                } else {
                    "organizations"
                });
            }
        });

        let folders = page(stack, "folders");
        let remote = entry("/ or /Documents/Projects");
        remote.set_text("/");
        let row = Box::new(Orientation::Horizontal, 6);
        row.append(&remote);
        let up = Button::from_icon_name("go-up-symbolic");
        up.set_tooltip_text(Some("Go to parent folder"));
        row.append(&up);
        let browse = Button::with_label("Browse");
        row.append(&browse);
        let remote_field = field("Remote folder", &row);
        folders.append(&remote_field);
        let link_name = note("This profile mounts the linked folder.");
        link_name.set_visible(false);
        folders.append(&link_name);
        let path = remote.clone();
        let sink = tx.clone();
        up.connect_clicked(move |_| {
            let path = PathBuf::from(path.text().as_str());
            let parent = path.parent().and_then(Path::to_str).unwrap_or("/");
            let _ = sink.try_send(Input::Browse(parent.into()));
        });
        let path = remote.clone();
        let sink = tx.clone();
        browse.connect_clicked(move |_| {
            let _ = sink.try_send(Input::Browse(path.text().into()));
        });
        let items = gtk::ScrolledWindow::builder()
            .has_frame(true)
            .min_content_height(160)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let hint = note("Browse to choose a folder or keep / for the entire drive or library.");
        items.set_child(Some(&hint));
        let old = items.clone();
        remote.connect_changed(move |_| old.set_child(Some(&hint)));
        let sink = tx.clone();
        remote.connect_activate(move |path| {
            let _ = sink.try_send(Input::Browse(path.text().into()));
        });
        folders.append(&items);
        let mountpoint = entry("~/OneDrive");
        let row = Box::new(Orientation::Horizontal, 6);
        row.append(&mountpoint);
        let choose = Button::from_icon_name("folder-open-symbolic");
        choose.set_tooltip_text(Some("Choose local mount folder"));
        row.append(&choose);
        connect_chooser(
            window,
            &choose,
            &mountpoint,
            "Choose an empty folder",
            gtk::FileChooserAction::SelectFolder,
        );
        let destination = field("Local mount folder", &row);
        destination.append(&note(
            "Choose an empty folder outside other sync folders. Missing folders will be created.",
        ));
        let account_slot = Box::new(Orientation::Vertical, 0);
        let folder_slot = Box::new(Orientation::Vertical, 0);
        folders.append(&folder_slot);
        if create {
            account.append(&account_slot);
            account_slot.append(&destination);
            account.append(&remember);
            let choice = customize.clone();
            kind.connect_selected_notify(move |k| choice.set_visible(k.selected() != 2));
        } else {
            folder_slot.append(&destination);
        }

        let preferences = page(stack, "options");
        let cache = CacheControls::new(&defaults);
        preferences.append(&field("Local cache", &cache.row));
        preferences.append(&note(
            "When space runs low, clean copies can be removed. Offline downloads pause before saves do.",
        ));
        let pin = CheckButton::with_label("Download the selected folder for offline use");
        preferences.append(&pin);
        preferences.append(&note("Pinned files can exceed a fixed limit. Existing pins and unsynced edits are protected."));
        let directories = Directories::new(window, &preferences);
        let video_downloads = DropDown::from_strings(&[
            "Conservative — download ranges as needed",
            "Balanced — download full videos for playback",
            "Aggressive — download full videos even for previews",
        ]);
        video_downloads.set_selected(VideoDownloads::default() as u32);
        preferences.append(&field("Video downloads", &video_downloads));
        preferences.append(&note("Balanced uses ranges for recognized thumbnailers. These settings apply to unpinned videos that fit in the cache."));
        let cloud_thumbnails =
            CheckButton::with_label("OneDrive thumbnails in Files and Dolphin (experimental)");
        preferences.append(&cloud_thumbnails);
        let thumbnail_limit = gtk::SpinButton::with_range(1., f64::from(u16::MAX), 1.);
        thumbnail_limit.set_value(f64::from(DEFAULT_THUMBNAIL_LIMIT.get()));
        thumbnail_limit.set_numeric(true);
        thumbnail_limit.set_increments(100., 1000.);
        let limit_row = field("Maximum pending thumbnails", &thumbnail_limit);
        cloud_thumbnails
            .bind_property("active", &limit_row, "visible")
            .sync_create()
            .build();
        preferences.append(&limit_row);
        preferences.append(&note(
            "Browsing can fetch previews for photos, documents, videos and other supported files. The desktop keeps them after unmounting. Files and Dolphin may still download originals.",
        ));
        let indexing = DropDown::from_strings(&INDEXING);
        indexing.set_selected(if create {
            Indexing::ExcludeAll
        } else {
            Indexing::Allow
        } as u32);
        preferences.append(&field("Background search indexing", &indexing));
        preferences.append(&note(
            "Exclusions ask GNOME LocalSearch and KDE Baloo to skip files. Baloo requires the optional Dolphin integration. To select folders, right-click a folder in Files or Dolphin and open OneDrive.",
        ));
        let no_trash = CheckButton::with_label("Skip Trash in GNOME Files");
        no_trash.set_active(defaults.no_trash);
        preferences.append(&no_trash);
        preferences.append(&note(
            "Delete Permanently sends synced files to the OneDrive Recycle Bin. Local-only files and new files awaiting upload have no cloud copy to restore. Existing Trash folders take precedence.",
        ));
        preferences.append(&gtk::Separator::new(Orientation::Horizontal));
        let mount = CheckButton::with_label("Mount now");
        mount.set_active(true);
        let login = CheckButton::with_label("Mount automatically when I log in");
        preferences.append(&mount);
        let startup = if create { &account } else { &preferences };
        startup.append(&login);
        startup.append(&note(
            "Login startup uses a systemd user service and requires a remembered sign-in.",
        ));
        if create {
            let reset_directories = directories.clone();
            let reset_cache = cache.clone();
            let reset_videos = video_downloads.clone();
            let reset_pin = pin.clone();
            let reset_mount = mount.clone();
            let reset_trash = no_trash.clone();
            let reset_thumbnails = cloud_thumbnails.clone();
            let reset_limit = thumbnail_limit.clone();
            let reset_indexing = indexing.clone();
            let reset_remote = remote.clone();
            customize.connect_toggled(move |choice| {
                if !choice.is_active() {
                    reset_directories.load(DirectoryRules::default());
                    reset_remote.set_text("/");
                    reset_pin.set_active(false);
                    reset_mount.set_active(true);
                    reset_trash.set_active(defaults.no_trash);
                    reset_thumbnails.set_active(false);
                    reset_limit.set_value(f64::from(DEFAULT_THUMBNAIL_LIMIT.get()));
                    reset_indexing.set_selected(Indexing::ExcludeAll as u32);
                    reset_cache.load(defaults.cache_mib, defaults.cache_free_percent);
                    reset_videos.set_selected(VideoDownloads::default() as u32);
                }
            });
            login.set_sensitive(remember.is_active());
            let startup = login.clone();
            remember.connect_toggled(move |remember| {
                if !remember.is_active() {
                    startup.set_active(false);
                }
                startup.set_sensitive(remember.is_active());
            });
            advanced.set_tooltip_text(Some(
                "Profile name, folders, cache, shared shortcuts and sign-in options",
            ));
        }
        let access_mode = mode.clone();
        let shortcuts = shared_folders.clone();
        let downloads = pin.clone();
        let previews = cloud_thumbnails.clone();
        let selected = remote.clone();
        let listing = items.clone();
        let linked = link_name.clone();
        let secret = link.clone();
        let previous = std::cell::Cell::new(None);
        kind.connect_selected_notify(move |k| {
            let is_link = k.selected() == 3;
            if is_link {
                previous.set(Some(access_mode.selected()));
                access_mode.set_model(Some(&gtk::StringList::new(&[
                    "Read only",
                    "Read and write · immediate uploads",
                ])));
                access_mode.set_selected(0);
                selected.set_text("/");
                shortcuts.set_active(false);
                downloads.set_active(false);
                previews.set_active(false);
            } else if let Some(old) = previous.take() {
                access_mode.set_model(Some(&gtk::StringList::new(&ACCESS)));
                access_mode.set_selected(old);
                secret.set_text("");
            }

            shortcuts.set_sensitive(!is_link);
            downloads.set_sensitive(!is_link);
            previews.set_sensitive(!is_link);
            remote_field.set_visible(!is_link);
            listing.set_visible(!is_link);
            linked.set_visible(is_link);
        });
        account.append(&advanced);
        let privacy = gtk::LinkButton::with_label(
            "https://pilvora.ocdi.au/privacy",
            "How Pilvora handles your data",
        );
        privacy.set_halign(Align::Start);
        account.append(&privacy);
        let review_page = page(stack, "review");
        let review = label("", "body");
        review.set_wrap(true);
        review.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        review.set_max_width_chars(48);
        review_page.append(&review);
        let warning = note("");
        review_page.append(&warning);
        Self {
            name,
            kind,
            site,
            link,
            link_name,
            client,
            advanced,
            tenant,
            mode,
            shared_folders,
            remember,
            fresh,
            browser,
            remote,
            folders: items,
            mountpoint,
            destination,
            account_slot,
            folder_slot,
            customize,
            cache,
            directories,
            video_downloads,
            pin,
            no_trash,
            cloud_thumbnails,
            thumbnail_limit,
            indexing,
            login,
            mount,
            review,
            warning,
        }
    }

    pub fn show_destination(&self, account: bool) {
        let (from, to) = if account {
            (&self.folder_slot, &self.account_slot)
        } else {
            (&self.account_slot, &self.folder_slot)
        };
        if to.first_child().is_none() {
            from.remove(&self.destination);
            to.append(&self.destination);
        }
    }

    pub fn new_profile(&self, existing: &[String]) {
        let names =
            ["personal", "work", "sharepoint", "shared"].map(|base| suggested_name(base, existing));
        self.name.set_text(&names[0]);
        let folder = format!("~/OneDrive - {}", names[0]);
        self.mountpoint.set_text(&folder);
        let destination = self.mountpoint.clone();
        let previous = std::cell::RefCell::new(folder);
        let kind = self.kind.downgrade();
        let suggest = std::rc::Rc::new(move |entry: &Entry| {
            let Some(kind) = kind.upgrade() else { return };
            let name = entry.text();
            if valid_name(name.trim()) && destination.text().as_str() == *previous.borrow() {
                let provider = if kind.selected() == 3 {
                    "Shared"
                } else if kind.selected() == 2 {
                    "SharePoint"
                } else {
                    "OneDrive"
                };
                let folder = format!("~/{provider} - {}", name.trim());
                destination.set_text(&folder);
                previous.replace(folder);
            }
        });
        let update = suggest.clone();
        self.name.connect_changed(move |entry| update(entry));
        let name = self.name.clone();
        let previous = std::cell::Cell::new(0);
        self.kind.connect_selected_notify(move |kind| {
            let index = kind.selected() as usize;
            let old = previous.replace(index);
            if name.text().as_str() == names[old] {
                name.set_text(&names[index]);
            } else {
                suggest(&name);
            }
        });
    }

    pub fn profile_name(&self, existing: &[String]) -> Result<String> {
        let result = check_name(&self.name.text(), existing);
        if result.is_err() {
            self.advanced.set_expanded(true);
        }
        result
    }

    pub fn folder_hint(&self, text: &str) {
        self.folders.set_child(Some(&note(text)));
    }

    pub fn folder_list(&self, names: &[String], tx: Tx) {
        if names.is_empty() {
            self.folder_hint("No subfolders. This folder is selected.");
            return;
        }
        // Keep widget count bounded even for libraries with thousands of folders.
        let names = gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let model = gtk::NoSelection::new(Some(names.clone()));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_bind(|_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let name = item.item().and_downcast::<gtk::StringObject>().unwrap();
            let row = super::padded(Orientation::Horizontal, 8, 6);
            row.append(&gtk::Image::from_icon_name("folder-symbolic"));
            let text = label(&name.string(), "body");
            text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            text.set_tooltip_text(Some(&name.string()));
            row.append(&text);
            item.set_child(Some(&row));
        });
        let view = gtk::ListView::new(Some(model), Some(factory));
        view.set_single_click_activate(true);
        let root = self.remote.text();
        view.connect_activate(move |_, index| {
            if let Some(name) = names.string(index) {
                let path = format!("{}/{name}", root.trim_end_matches('/'));
                let _ = tx.try_send(Input::Browse(path));
            }
        });
        self.folders.set_child(Some(&view));
    }

    pub fn load(
        &self,
        a: Account,
        o: Options,
        library: bool,
        link_profile: bool,
        managed: bool,
        install: bool,
    ) {
        self.kind.set_selected(if link_profile {
            3
        } else if library {
            2
        } else if matches!(a.tenant.as_str(), "common" | "consumers") {
            0
        } else {
            1
        });
        // A saved library is addressed by its stable drive ID.
        if !self.kind.is_sensitive() {
            self.client.set_text(&a.client_id);
            self.advanced.set_expanded(!valid_id(&a.client_id));
            self.remember.set_active(a.remember);
            self.cache.load(o.cache_mib, o.cache_free_percent);
        }
        self.tenant.set_text(&a.tenant);
        self.mode.set_selected(a.mode as u32);
        self.shared_folders
            .set_active(a.shared_folders == Some(true));
        self.no_trash.set_active(o.no_trash.unwrap_or(false));
        self.directories.load(o.directory_rules.unwrap_or_default());
        self.video_downloads
            .set_selected(o.video_downloads.unwrap_or_default() as u32);
        self.cloud_thumbnails
            .set_active(o.cloud_thumbnails.unwrap_or(false));
        self.thumbnail_limit.set_value(f64::from(
            o.thumbnail_limit.unwrap_or(DEFAULT_THUMBNAIL_LIMIT).get(),
        ));
        self.indexing
            .set_selected(o.indexing.unwrap_or_default() as u32);
        self.remember.set_sensitive(!managed);
        self.remote.set_text(&o.folder);
        self.mountpoint
            .set_text(o.mountpoint.to_str().unwrap_or_default());
        self.login.set_active(o.login || install);
        self.login.set_sensitive(!managed);
    }

    pub fn mixed_onedrive(&self) -> bool {
        self.kind.selected() < 2 && self.tenant.text().trim().eq_ignore_ascii_case("common")
    }

    pub fn account(&self, local: bool) -> Result<Account> {
        let client_id = self.client.text().trim().to_string();
        let tenant = self.tenant.text().trim().to_string();
        if !local {
            if !valid_id(&client_id) || tenant.is_empty() {
                self.advanced.set_expanded(true);
            }
            ensure!(
                valid_id(&client_id),
                "Enter the Application (client) ID from your Microsoft Entra app registration."
            );
            ensure!(!tenant.is_empty(), "Enter a Microsoft tenant.");
        }
        let site = (self.kind.is_sensitive() && self.kind.selected() == 2)
            .then(|| self.site.text().trim().to_string());
        if let Some(url) = &site {
            ensure!(
                url.starts_with("https://")
                    && url.contains(".sharepoint.com")
                    && !url.contains(['?', '#', '@']),
                "Enter the SharePoint site URL, for example https://contoso.sharepoint.com/sites/Team."
            );
        }
        Ok(Account {
            client_id,
            tenant,
            site,
            mode: [Mode::ReadOnly, Mode::Write, Mode::WriteBack][self.mode.selected() as usize],
            shared_folders: Some(self.shared_folders.is_active()),
            remember: self.remember.is_active(),
            fresh: self.fresh.is_active(),
            browser: self.browser.is_active(),
        })
    }

    pub fn check_mountpoint(&self) -> Result<PathBuf> {
        let mountpoint = PathBuf::from(self.mountpoint.text().as_str());
        ensure!(
            mountpoint.is_absolute() || mountpoint.starts_with("~"),
            "Choose a local folder, or enter an absolute path or ~/…"
        );
        Ok(mountpoint)
    }

    pub fn options(&self) -> Result<Options> {
        check_folder(&self.remote.text())?;
        self.check_mountpoint()?;
        let options = self.values();
        options.validate_directories()?;
        Ok(options)
    }

    pub fn values(&self) -> Options {
        self.thumbnail_limit.update();
        let (cache_mib, cache_free_percent) = self.cache.values();
        Options {
            directory_rules: Some(self.directories.values()),
            folder: self.remote.text().to_string(),
            mountpoint: PathBuf::from(self.mountpoint.text().as_str()),
            cache_mib,
            cache_free_percent,
            fixed_cache: cache_free_percent.is_none(),
            video_downloads: Some(match self.video_downloads.selected() {
                0 => VideoDownloads::Conservative,
                2 => VideoDownloads::Aggressive,
                _ => VideoDownloads::Balanced,
            }),
            no_trash: Some(self.no_trash.is_active()),
            cloud_thumbnails: Some(self.cloud_thumbnails.is_active()),
            thumbnail_limit: std::num::NonZeroU16::new(self.thumbnail_limit.value_as_int() as u16),
            indexing: Some(match self.indexing.selected() {
                0 => Indexing::ExcludeAll,
                1 => Indexing::Selected,
                _ => Indexing::Allow,
            }),
            pin: self.pin.is_active(),
            login: self.login.is_active(),
            mount: self.mount.is_active(),
        }
    }

    pub fn edit_settings(&self, managed: bool, mounted: bool) {
        self.mount.set_active(mounted);
        self.mount.set_visible(!mounted);
        self.preferences(managed);
        let trash = self.no_trash.clone();
        self.mode.connect_selected_notify(move |mode| {
            trash.set_sensitive(mode.selected() != 0);
        });
        let login = self.login.clone();
        self.remember.connect_toggled(move |remember| {
            if !remember.is_active() {
                login.set_active(false);
            }
            login.set_sensitive(!managed && remember.is_active());
        });
    }

    pub fn preferences(&self, managed: bool) {
        self.no_trash.set_sensitive(self.mode.selected() != 0);
        if !self.remember.is_active() {
            self.login.set_active(false);
        }
        self.login
            .set_sensitive(!managed && self.remember.is_active());
    }

    pub fn review(&self, library: Option<String>) -> Result<()> {
        let o = self.options()?;
        self.review_values(library, &o);
        Ok(())
    }

    pub fn review_values(&self, library: Option<String>, o: &Options) {
        let yes = |v| if v { "Yes" } else { "No" };
        let mut text = format!(
            "Profile: {}\n\nRemote: {}\nLocal: {}\n\nAccess: {}\nCache: {}\nVideo downloads: {}\nDownload for offline use: {}\nSearch: {}\n\nRemember sign-in: {}\nMount now: {}\nStart at login: {}",
            self.name.text(),
            o.folder,
            if o.mountpoint.as_os_str().is_empty() {
                "Not configured".into()
            } else {
                o.mountpoint.to_string_lossy()
            },
            ACCESS[self.mode.selected() as usize],
            o.cache_free_percent.map_or_else(
                || format!("{} MiB", o.cache_mib),
                |p| format!("keep {p}% free")
            ),
            o.video_downloads.unwrap_or_default().as_str(),
            yes(o.pin),
            INDEXING[self.indexing.selected() as usize],
            yes(self.remember.is_active()),
            yes(o.mount),
            yes(o.login)
        );
        if let Some(rules) = &o.directory_rules
            && *rules != DirectoryRules::default()
        {
            text.push_str(&format!("\n\nLocal-only directories (new only, no cloud backup)\nDeveloper compatibility: {}\nCustom names: {}\nIgnore file: {}",
                yes(rules.developer_compatibility), rules.local_only.join(", "),
                rules.ignore_file.as_deref().and_then(Path::to_str).unwrap_or("None")));
        }
        if o.login {
            text.push_str("\n\nFinish replaces any existing login service executable. The system client (/usr/bin/pilvora) links the service to future package upgrades. Other clients install a private copy.");
        }
        let heading = match library {
            _ if self.kind.selected() == 3 => format!("{}\n\n", self.link_name.text()),
            Some(library) => format!(
                "SharePoint library: {library}\n{}\n\n",
                self.site.text().trim()
            ),
            None => String::new(),
        };
        let previews = self.cloud_thumbnails.is_active();
        self.review.set_text(&format!(
            "{heading}{text}\nOneDrive thumbnails: {} (maximum pending: {})",
            yes(previews),
            self.thumbnail_limit.value_as_int()
        ));
        let mut warning = String::new();
        if previews {
            warning.push_str(
                "Desktop previews can remain cached after unmount or loss of shared access.\n",
            );
        }
        if o.pin {
            warning.push_str("All files under the selected folder will be downloaded. This may take a long time and use significant disk space.\n");
        }
        if self.kind.selected() == 3 && self.mode.selected() == 1 {
            warning.push_str("Changes and deletions affect everyone using this shared folder. Saves wait for upload.\n");
        }
        if self.shared_folders.is_active() {
            warning.push_str("Shared folders are excluded from offline downloads.\n");
            if self.mode.selected() != 0 {
                warning.push_str("Shared files save online on close, even with background uploads. Deleting a shared file also removes it for other people.\n");
            }
        }
        if self.mode.selected() != 0 {
            warning.push_str("Changes and deletions in this folder also affect the cloud.\n");
            if o.no_trash == Some(true) {
                warning.push_str("GNOME Files will skip Trash unless a Trash folder already exists. Deleting a file that has never synced is permanent.\n");
            }
        }
        if !self.remember.is_active() && !self.name.is_sensitive() {
            warning.push_str("Any previously saved sign-in will remain in the keyring.\n");
        }
        if o.login && self.login.is_sensitive() {
            warning.push_str("A systemd service will be installed for this profile.");
        }
        self.warning.set_text(warning.trim());
    }
}

fn suggested_name(base: &str, existing: &[String]) -> String {
    std::iter::once(base.to_owned())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|name| !existing.contains(name))
        .unwrap()
}

pub fn check_name(input: &str, existing: &[String]) -> Result<String> {
    let name = input.trim();
    ensure!(
        valid_name(name),
        "Use 1–64 letters (A–Z), digits, underscores or hyphens."
    );
    ensure!(
        !existing.iter().any(|s| s == name),
        "That profile already exists. Choose another name."
    );
    Ok(name.into())
}

pub fn check_folder(folder: &str) -> Result<()> {
    ensure!(
        folder == "/"
            || (folder.starts_with('/')
                && folder[1..]
                    .split('/')
                    .all(|s| !matches!(s, "" | "." | ".."))),
        "Enter a remote folder such as / or /Documents/Projects."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_profile_names_and_remote_folders_before_sign_in() {
        assert_eq!(suggested_name("personal", &[]), "personal");
        assert_eq!(
            suggested_name("work", &["work".into(), "work-2".into()]),
            "work-3"
        );
        assert_eq!(check_name(" team_docs ", &[]).unwrap(), "team_docs");
        assert!(check_name("team", &["team".into()]).is_err());
        assert!(check_name("../escape", &[]).is_err());
        for folder in ["/", "/My Docs", "/Research & Development/2026"] {
            assert!(check_folder(folder).is_ok());
        }
        for folder in ["", "relative", "//two", "/../escape", "/end/", "/a/./b"] {
            assert!(check_folder(folder).is_err());
        }
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn recovering_a_cached_profile_allows_remembered_sign_in() {
        let window = gtk::Window::new();
        let stack = gtk::Stack::new();
        let (tx, _) = async_channel::unbounded();
        let form = Form::new(
            &window,
            &stack,
            &tx,
            false,
            Some(Defaults {
                client_id: Some(DEFAULT_CLIENT_ID.into()),
                ..Defaults::default()
            }),
        );
        let account = form.account(false).unwrap();
        assert!(account.remember && !account.browser && !account.fresh);
        assert!(account.mode == Mode::ReadOnly);
        window.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn graphical_choices_preserve_access_and_prevent_unattended_memory_only_sign_in() {
        let window = gtk::Window::new();
        let stack = gtk::Stack::new();
        window.set_child(Some(&stack));
        let (tx, _) = async_channel::unbounded();
        let id = "00001111-aaaa-2222-bbbb-3333cccc4444";
        let form = Form::new(
            &window,
            &stack,
            &tx,
            true,
            Some(Defaults {
                client_id: Some(id.into()),
                cache_mib: 384,
                download_popup: true,
                cache_free_percent: None,
                remember: false,
                no_trash: true,
            }),
        );
        assert!(!form.advanced.is_expanded());
        form.new_profile(&["personal".into()]);
        assert_eq!(form.name.text(), "personal-2");
        assert_eq!(form.mountpoint.text(), "~/OneDrive - personal-2");
        form.tenant.set_text("consumers");
        form.kind.set_selected(1);
        assert_eq!(form.tenant.text(), "organizations");
        assert_eq!(form.name.text(), "work");
        form.tenant.set_text("example.org");
        form.kind.set_selected(0);
        assert_eq!(form.tenant.text(), "example.org");
        form.tenant.set_text("common");
        form.name.set_text("team");
        form.kind.set_selected(2);
        assert_eq!(form.mountpoint.text(), "~/SharePoint - team");
        form.mountpoint.set_text("~/Selected");
        form.kind.set_selected(0);
        assert_eq!(form.mountpoint.text(), "~/Selected");
        form.mountpoint.set_text("~/SharePoint - team");
        form.name.set_text("work");
        assert_eq!(form.mountpoint.text(), "~/OneDrive - work");
        form.client.set_text(DEFAULT_CLIENT_ID);
        assert!(form.account(false).unwrap().browser);
        form.client.set_text(id);
        assert_eq!(form.account(false).unwrap().client_id, id);
        assert!(!form.account(false).unwrap().remember);
        assert!(!form.account(false).unwrap().browser);
        form.browser.set_active(true);
        assert!(form.account(false).unwrap().browser);
        assert!(!form.fresh.is_sensitive());
        form.browser.set_active(false);
        assert!(form.fresh.is_sensitive());
        assert_eq!(form.cache.values(), (384, None));
        form.customize.set_active(true);
        assert!(form.values().directory_rules.unwrap() == DirectoryRules::default());
        let custom = Directories::add(&form.directories.names, "bad/path");
        assert!(form.options().is_err());
        custom.set_text("target");
        form.directories.developer.set_active(true);
        form.directories.file.set_text("/fixture/ignore");
        let rules = form.options().unwrap().directory_rules.unwrap();
        form.directories.load(rules.clone());
        assert!(form.directories.values() == rules);
        form.directories.developer.set_active(false);
        assert_eq!(form.directories.values().local_only, ["target"]);
        form.review(None).unwrap();
        assert!(form.review.text().contains("no cloud backup"));
        form.remote.set_text("/Photos");
        form.cache.load(32, None);
        form.mount.set_active(false);
        form.pin.set_active(true);
        form.no_trash.set_active(false);
        form.cloud_thumbnails.set_active(true);
        form.video_downloads
            .set_selected(VideoDownloads::Conservative as u32);
        assert_eq!(
            form.values().video_downloads,
            Some(VideoDownloads::Conservative)
        );
        form.thumbnail_limit.set_value(2345.);
        assert_eq!(form.options().unwrap().thumbnail_limit.unwrap().get(), 2345);
        assert_eq!(form.options().unwrap().cloud_thumbnails, Some(true));
        form.indexing.set_selected(1);
        assert!(form.options().unwrap().indexing == Some(Indexing::Selected));
        form.customize.set_active(false);
        let reset = form.options().unwrap();
        assert!(reset.directory_rules.unwrap() == DirectoryRules::default());
        assert_eq!(reset.folder, "/");
        assert!(reset.mount && !reset.pin);
        assert_eq!(reset.no_trash, Some(true));
        assert_eq!(reset.cloud_thumbnails, Some(false));
        assert_eq!(reset.video_downloads, Some(VideoDownloads::Balanced));
        assert_eq!(reset.thumbnail_limit.unwrap().get(), 10_000);
        assert!(reset.indexing == Some(Indexing::ExcludeAll));
        assert_eq!(form.cache.values(), (384, None));
        assert!(form.account(false).unwrap().mode == Mode::WriteBack);
        form.mode.set_selected(Mode::ReadOnly as u32);
        assert!(form.account(false).unwrap().mode == Mode::ReadOnly);
        assert_eq!(form.account(false).unwrap().shared_folders, Some(false));
        form.shared_folders.set_active(true);
        assert_eq!(form.account(false).unwrap().shared_folders, Some(true));
        form.kind.set_selected(2);
        assert!(form.account(false).is_err());
        form.site
            .set_text("https://company.sharepoint.com/sites/Research");
        form.mode.set_selected(2);
        let account = form.account(false).unwrap();
        assert_eq!(account.shared_folders, Some(true));
        assert!(form.shared_folders.is_sensitive());
        assert_eq!(account.tenant, "organizations");
        assert!(account.mode == Mode::WriteBack);
        assert!(account.site.is_some());
        form.remote.set_text("/Research");
        form.mountpoint.set_text("~/My Drive");
        form.login.set_active(true);
        form.remember.set_active(false);
        form.preferences(false);
        let options = form.options().unwrap();
        assert!(!options.login && !form.login.is_sensitive());
        assert!(options.mount && !options.pin);
        assert_eq!(options.no_trash, Some(true));
        assert_eq!(options.cache_free_percent, None);
        form.cache.load(384, Some(15));
        assert_eq!(form.options().unwrap().cache_free_percent, Some(15));
        form.no_trash.set_active(false);
        assert_eq!(form.options().unwrap().no_trash, Some(false));
        form.no_trash.set_active(true);
        assert_eq!(form.options().unwrap().no_trash, Some(true));
        form.review(Some("Documents".into())).unwrap();
        assert!(form.warning.text().contains("skip Trash"));
        assert!(form.review.text().contains("Documents"));
        assert!(form.review.text().contains("keep 15% free"));
        assert!(form.review.text().contains("/Research"));
        window.destroy();
    }
}
