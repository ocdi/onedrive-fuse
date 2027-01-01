//! Graphical profile setup. All Microsoft, keyring and FUSE operations run
//! in the client child. Replacing a session invalidates its outstanding replies.
mod edit;
mod form;

use crate::{
    Action, Event, Sender,
    commands::Session,
    online::{PERSONAL_LOGIN, device_login_url},
    preferences::Defaults,
    profiles::Snapshot,
    setup_protocol::{Account, Options, Reply, Request},
    storage::Change,
    window::{label, padded},
};
use anyhow::{Context, Result, ensure};
use form::{Form, note, page};
use gtk::prelude::*;
use gtk::{Align, Box, Button, Label, Orientation, glib};

enum Input {
    Applied(Result<edit::Outcome>),
    Next,
    Back,
    Cancel,
    OpenBrowser,
    Browse(String),
    Message(u32, Reply),
}

type Tx = async_channel::Sender<Input>;

#[derive(PartialEq, Clone, Copy)]
enum Step {
    Loading,
    Settings,
    Account,
    SigningIn,
    Library,
    Folders,
    Options,
    Review,
    Saving,
    Downloading,
    Done,
    Failed,
}

struct Wizard {
    window: gtk::Window,
    title: Label,
    step: Step,
    stack: gtk::Stack,
    settings: Option<gtk::Stack>,
    edit: edit::Editor,
    original_profile: Option<Reply>,
    connected_account: Option<Account>,
    pending_edit: Option<Request>,
    progress: gtk::ProgressBar,
    status: Label,
    spinner: gtk::Spinner,
    code: Label,
    login: gtk::LinkButton,
    personal: gtk::LinkButton,
    challenge: Box,
    browser: Box,
    browser_url: Option<String>,
    library: gtk::DropDown,
    error: Label,
    form: Form,
    next: Button,
    back: Button,
    cancel: Button,
    session: Option<Session>,
    tx: Tx,
    name: Option<String>,
    existing: Vec<String>,
    create: bool,
    install: bool,
    quick_mount: bool,
    supports_indexing: bool,
    supports_video_downloads: bool,
    supports_directory_rules: bool,
    short_review: bool,
    open_folder: Option<Action>,
    managed: bool,
    local: bool,
}

fn control(text: &str, tx: &Tx, input: fn() -> Input) -> Button {
    let button = Button::with_label(text);
    let events = tx.clone();
    button.connect_clicked(move |_| {
        let _ = events.try_send(input());
    });
    button
}

impl Wizard {
    fn new(
        parent: &impl IsA<gtk::Window>,
        action: Action,
        state: &Snapshot,
        tx: Tx,
        defaults: Option<Defaults>,
    ) -> Self {
        let create = matches!(action, Action::Add);
        let install = matches!(action, Action::Service(_, "install"));
        let quick_mount = matches!(action, Action::Mount(_));
        let editing = matches!(action, Action::Setup(_)) && defaults.is_none();
        let name = match action {
            Action::Setup(name) | Action::Service(name, _) | Action::Mount(name) => name,
            _ => None,
        };
        let edit = edit::Editor::new(state.profiles.iter().find(|p| p.name == name && editing));
        let window = gtk::Window::builder()
            .transient_for(parent)
            .modal(true)
            .destroy_with_parent(true)
            .title(if create {
                "Add profile"
            } else if quick_mount {
                "Mount profile"
            } else {
                "Configure profile"
            })
            .default_width(500)
            .default_height(660)
            .build();
        let body = Box::new(Orientation::Vertical, 0);
        window.set_child(Some(&body));
        let progress = gtk::ProgressBar::new();
        progress.set_visible(!editing);
        body.append(&progress);
        let header = padded(Orientation::Horizontal, 12, 20);
        let icon = gtk::Image::from_icon_name("folder-remote-symbolic");
        // Unpackaged builds also have the logo, even without an icon theme entry.
        let logo = gtk::glib::Bytes::from_static(include_bytes!("../pilvora.svg"));
        let stream = gtk::gio::MemoryInputStream::from_bytes(&logo);
        if let Ok(image) = gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
            &stream,
            78,
            78,
            true,
            gtk::gio::Cancellable::NONE,
        ) {
            icon.set_from_pixbuf(Some(&image));
        }
        icon.set_pixel_size(26);
        header.append(&icon);
        let title = label("Opening profile…", "title-2");
        header.append(&title);
        body.append(&header);
        let stack = gtk::Stack::builder()
            .vhomogeneous(false)
            .hhomogeneous(false)
            .build();
        stack.set_margin_start(22);
        stack.set_margin_end(22);
        stack.set_margin_bottom(12);
        let settings = editing.then(|| {
            let tabs = gtk::Stack::builder().vhomogeneous(false).build();
            let switcher = gtk::StackSwitcher::builder()
                .stack(&tabs)
                .halign(Align::Center)
                .build();
            switcher.set_margin_bottom(16);
            body.append(&switcher);
            stack.add_named(&tabs, Some("settings"));
            stack.connect_visible_child_name_notify(move |stack| {
                switcher.set_visible(stack.visible_child_name().as_deref() == Some("settings"));
            });
            tabs
        });
        body.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&stack)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
        );
        let form = Form::new(&window, &stack, &tx, create, defaults);
        if let Some(tabs) = &settings {
            for (id, title) in [
                ("account", "Account"),
                ("folders", "Folders"),
                ("options", "Storage and startup"),
            ] {
                let child = stack.child_by_name(id).unwrap();
                stack.remove(&child);
                tabs.add_titled(&child, Some(id), title);
            }
        }
        let existing: Vec<_> = state
            .profiles
            .iter()
            .filter_map(|p| p.name.clone())
            .chain(state.archived.iter().cloned())
            .collect();
        if create {
            form.new_profile(&existing);
        } else {
            form.name.set_text(name.as_deref().unwrap_or("Default"));
        }
        let waiting = page(&stack, "waiting");
        let row = Box::new(Orientation::Horizontal, 10);
        let spinner = gtk::Spinner::new();
        row.append(&spinner);
        let status = note("");
        row.append(&status);
        waiting.append(&row);
        let challenge = Box::new(Orientation::Vertical, 16);
        waiting.append(&challenge);
        challenge.append(&label(
            "Enter this code on the Microsoft sign-in page:",
            "heading",
        ));
        let code = label("", "title-1");
        code.set_selectable(true);
        let code_row = padded(Orientation::Horizontal, 18, 12);
        code_row.set_halign(Align::Center);
        code_row.append(&code);
        let copy = Button::from_icon_name("edit-copy-symbolic");
        copy.set_tooltip_text(Some("Copy code"));
        let text = code.clone();
        copy.connect_clicked(move |button| button.clipboard().set_text(&text.text()));
        code_row.append(&copy);
        challenge.append(&code_row);
        let login = gtk::LinkButton::builder().build();
        challenge.append(&login);
        let personal = gtk::LinkButton::with_label(
            PERSONAL_LOGIN,
            "Personal account? Try www.microsoft.com/link",
        );
        challenge.append(&personal);
        challenge.append(&note("Only use this code for the sign-in you just started. Return here when you finish in your browser."));
        let browser = Box::new(Orientation::Vertical, 12);
        let reopen = control("Open browser again", &tx, || Input::OpenBrowser);
        reopen.set_halign(Align::Start);
        browser.append(&reopen);
        browser.append(&note("Finish on this computer within five minutes. Choose Back to retry with your settings intact. For a redirect error, clear browser sign-in to use a device code."));
        waiting.append(&browser);
        let choice = page(&stack, "library");
        choice.append(&note("Select a document library from your SharePoint site. The profile will remember your selection."));
        let library = gtk::DropDown::from_strings(&[]);
        library.set_enable_search(true);
        choice.append(&library);
        let error = note("");
        error.add_css_class("error");
        error.set_margin_start(22);
        error.set_margin_end(22);
        error.set_margin_bottom(12);
        body.append(&error);
        body.append(&gtk::Separator::new(Orientation::Horizontal));
        let buttons = padded(Orientation::Horizontal, 8, 16);
        let cancel = control("Cancel", &tx, || Input::Cancel);
        buttons.append(&cancel);
        let spacer = Box::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        buttons.append(&spacer);
        let back = control("Back", &tx, || Input::Back);
        buttons.append(&back);
        let next = control("Next", &tx, || Input::Next);
        next.add_css_class("suggested-action");
        buttons.append(&next);
        body.append(&buttons);
        window.set_default_widget(Some(&next));
        let close = tx.clone();
        window.connect_close_request(move |_| {
            let _ = close.try_send(Input::Cancel);
            glib::Propagation::Stop
        });
        Self {
            window,
            title,
            step: Step::Loading,
            stack,
            settings,
            edit,
            original_profile: None,
            connected_account: None,
            pending_edit: None,
            progress,
            status,
            spinner,
            code,
            login,
            personal,
            challenge,
            browser,
            browser_url: None,
            library,
            error,
            form,
            next,
            back,
            cancel,
            session: None,
            tx,
            name,
            existing,
            create,
            install,
            quick_mount,
            supports_indexing: false,
            supports_video_downloads: false,
            supports_directory_rules: false,
            short_review: false,
            open_folder: None,
            managed: false,
            local: false,
        }
    }

    fn show(&mut self, step: Step) {
        use Step::*;
        let (id, title, next, index) = match step {
            Loading => ("waiting", "Opening profile", "", 1),
            Settings => ("settings", "Profile settings", "Review changes", 1),
            Account if self.install => ("account", "Set up login startup", "Continue", 1),
            Account if !self.create => ("account", "Check your account", "Continue", 1),
            Account => (
                "account",
                "Connect your account",
                "Sign in with Microsoft",
                1,
            ),
            SigningIn => ("waiting", "Sign in to Microsoft", "", 2),
            Library => ("library", "Choose a library", "Continue", 2),
            Folders => ("folders", "Choose folders", "Next", 3),
            Options => ("options", "Storage and startup", "Review", 4),
            Review if self.settings.is_some() => ("review", "Review changes", "Save", 5),
            Review => ("review", "Review your profile", "Finish", 5),
            Saving if self.quick_mount => ("waiting", "Mounting folder", "", 5),
            Saving if self.settings.is_some() => ("waiting", "Saving settings", "", 5),
            Saving => ("waiting", "Setting up your profile", "", 5),
            Downloading => (
                "waiting",
                "Keeping files offline",
                "Continue in background",
                5,
            ),
            Done if self.open_folder.is_some() => ("waiting", "Profile ready", "Open folder", 5),
            Done => ("waiting", "Profile ready", "Done", 5),
            Failed => ("waiting", "Setup could not finish", "Close", 5),
        };
        self.step = step;
        if step == Settings {
            self.title.set_text(&self.form.name.text());
            self.title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        } else {
            self.title.set_text(title);
        }
        self.progress.set_fraction(index as f64 / 5.);
        self.stack.set_visible_child_name(id);
        if self.create && matches!(step, Account | Folders) {
            self.form.show_destination(step == Account);
        }
        self.stack.set_sensitive(true);
        self.error.set_visible(false);
        self.next.set_visible(!next.is_empty());
        self.next.set_sensitive(true);
        self.next.set_label(next);
        self.back.set_visible(
            matches!(step, SigningIn | Library | Folders | Options | Review) && !self.local,
        );
        self.cancel
            .set_visible(!matches!(step, Saving | Downloading | Done | Failed));
        self.window.set_deletable(step != Saving);
        self.spinner
            .set_spinning(matches!(step, Loading | SigningIn | Saving | Downloading));
        self.spinner.set_visible(self.spinner.is_spinning());
        self.code.set_text("");
        self.challenge.set_visible(false);
        self.browser.set_visible(false);
        self.browser_url = None;
        self.status.set_text(match step {
            SigningIn => "Connecting to Microsoft…",
            Saving if self.quick_mount => "Checking the mount folder…",
            Saving => "Verifying the folder and saving the profile…",
            Done if self.quick_mount => "The folder is mounted and ready to use.",
            Done => "Your profile has been saved. Open Sync status to follow transfers.",
            _ => "",
        });
    }

    fn start(&mut self) -> Result<()> {
        let tx = self.tx.clone();
        self.session = Some(Session::start(
            self.name.as_deref(),
            self.create,
            move |id, event| {
                let _ = tx.try_send(Input::Message(id, event));
            },
        )?);
        Ok(())
    }

    fn send(&mut self, request: Request) -> Result<()> {
        self.session
            .as_mut()
            .context("The setup session has ended")?
            .send(request)
    }

    fn suggest_destination(&self, account: &Account) {
        if self.settings.is_none() && self.form.mountpoint.text().is_empty() {
            let kind = if self.form.kind.selected() == 3 {
                "Shared"
            } else if account.site.is_some() {
                "SharePoint"
            } else {
                "OneDrive"
            };
            self.form.mountpoint.set_text(&format!(
                "~/{kind} - {}",
                self.name.as_deref().unwrap_or("Default")
            ));
        }
    }

    fn connect(&mut self) -> Result<()> {
        if self.create {
            self.name = Some(self.form.profile_name(&self.existing)?);
            self.form.check_mountpoint()?;
        }
        let account = self.form.account(self.local)?;
        self.suggest_destination(&account);
        if self.session.is_none() {
            self.start()?;
        }
        if self.form.kind.is_sensitive() && self.form.kind.selected() == 3 {
            let link = self.form.link.text().trim().to_string();
            ensure!(
                link.starts_with("https://"),
                "Paste an HTTPS sharing link for a folder."
            );
            self.send(Request::ConnectLink {
                account: account.clone(),
                link,
            })?;
            self.form.link.set_text("");
        } else {
            self.send(Request::Connect(account.clone()))?;
        }
        self.connected_account = Some(account);
        self.show(Step::SigningIn);
        Ok(())
    }

    // Settings can be inspected without signing in. Browse and Save need
    // a session authenticated with the current account and access mode.
    fn apply_settings(&mut self, request: Request) -> Result<()> {
        let account = self.form.account(false)?;
        if self.connected_account.as_ref() != Some(&account) {
            if self.connected_account.is_some() {
                self.session = None;
                self.connected_account = None;
                self.form.folder_hint("Browse to choose a folder.");
            }
            self.pending_edit = Some(request);
            return self.connect();
        }
        self.run_edit(request)
    }

    fn run_edit(&mut self, request: Request) -> Result<()> {
        match request {
            Request::Browse { folder } => {
                self.show(Step::Settings);
                self.browse(folder)
            }
            Request::Finish(options) if self.edit.mounted() => {
                ensure!(
                    self.supports_indexing
                        && self.supports_video_downloads
                        && self.can_save_directories(&options),
                    "Update pilvora to match the tray before restarting."
                );
                self.start_update(edit::Update::Stop(options))
            }
            Request::Finish(options) => self.save(options),
            _ => anyhow::bail!("Unexpected profile settings request"),
        }
    }

    fn browse(&mut self, folder: String) -> Result<()> {
        self.form.remote.set_text(&folder);
        self.form.folder_hint("Loading subfolders…");
        self.send(Request::Browse { folder })?;
        self.stack.set_sensitive(false);
        self.next.set_sensitive(false);
        self.error.set_visible(false);
        Ok(())
    }

    fn can_save_directories(&self, options: &Options) -> bool {
        self.supports_directory_rules
            || (options
                .directory_rules
                .as_ref()
                .is_none_or(|rules| *rules == Default::default())
                && self
                    .edit
                    .original_options
                    .as_ref()
                    .is_none_or(|o| o.directory_rules.is_none()))
    }

    fn save(&mut self, options: Options) -> Result<()> {
        ensure!(
            self.supports_indexing,
            "Update pilvora to match the tray before saving search indexing settings."
        );
        ensure!(
            self.supports_video_downloads,
            "Update pilvora to match the tray before saving video download settings."
        );
        ensure!(
            self.can_save_directories(&options),
            "Update pilvora to match the tray before saving local-only directories."
        );
        self.send(Request::Finish(options))?;
        self.show(Step::Saving);
        Ok(())
    }

    fn back(&mut self) {
        if self.settings.is_some() {
            if self.step == Step::SigningIn {
                self.session = None;
                self.connected_account = None;
                self.pending_edit = None;
            }
            self.show(Step::Settings);
            return;
        }
        match self.step {
            Step::Review if !self.short_review => self.show(Step::Options),
            Step::Options => self.show(Step::Folders),
            _ => {
                self.session = None;
                self.quick_mount = false;
                self.library.set_model(None::<&gtk::StringList>);
                self.form.folder_hint("Browse to choose a folder.");
                self.show(Step::Account);
            }
        }
    }

    fn show_code(&self, code: &str, uri: Option<&str>) -> Result<&'static str> {
        let uri = uri.context("Update pilvora to match the tray and sign in again. The older client did not send the sign-in page.")?;
        let url = device_login_url(uri).context("Unsupported Microsoft device sign-in page.")?;
        self.login.set_uri(url);
        self.login
            .set_label(&format!("Open {}", url.trim_start_matches("https://")));
        self.personal
            .set_visible(self.form.mixed_onedrive() && url != PERSONAL_LOGIN);
        self.status
            .set_text("Waiting for you to finish in your browser…");
        self.code.set_text(code);
        self.challenge.set_visible(true);
        Ok(url)
    }

    fn show_browser(&mut self, url: String) -> Result<()> {
        let account = self.form.account(self.local)?;
        let prefix = format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/authorize?",
            account.tenant
        );
        // A profile bound to a personal OneDrive may narrow `common` to
        // Microsoft's personal-only account picker for interactive login.
        let personal = self.form.mixed_onedrive()
            && !self.create
            && url
                .starts_with("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?");
        ensure!(
            self.step == Step::SigningIn
                && account.browser
                && !self.local
                && account
                    .tenant
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
                && (url.starts_with(&prefix) || personal)
                && url.len() <= 8192
                && !url.contains(['\\', '#'])
                && !url.chars().any(|c| c.is_control() || c.is_whitespace()),
            "Unexpected browser sign-in request."
        );
        self.status
            .set_text("Waiting for you to finish in your browser…");
        self.browser_url = Some(url);
        self.browser.set_visible(true);
        Ok(())
    }

    fn message(&mut self, event: Reply) -> Result<()> {
        // A new sign-in helper reads the profile again. Do not let a retry
        // overwrite changes made since this editor first loaded the profile.
        if self.settings.is_some() && matches!(event, Reply::Profile { .. }) {
            if self.step == Step::Loading {
                self.original_profile = Some(event.clone());
            } else if self.original_profile.as_ref() != Some(&event) {
                self.session = None;
                self.show(Step::Failed);
                self.error
                    .set_text("Profile changed. Reopen Settings before saving.");
                self.error.set_visible(true);
                return Ok(());
            }
        }
        if let Reply::Connected {
            link_name,
            supports_indexing,
            supports_video_downloads,
            supports_directory_rules,
        } = &event
        {
            if let Some(name) = link_name {
                self.form
                    .link_name
                    .set_text(&format!("Shared folder {name:?}"));
            }
            self.supports_indexing = *supports_indexing;
            self.supports_directory_rules = *supports_directory_rules;
            self.supports_video_downloads = *supports_video_downloads;
        }
        match event {
            Reply::Profile {
                account,
                options,
                library,
                link_profile,
                local,
                managed,
            } => {
                // On Back we start a new child but keep the edited fields.
                if self.step != Step::Loading {
                    return Ok(());
                }
                self.local = local;
                self.managed = managed;
                self.edit.original_options = Some(options.clone());
                self.form.load(
                    account,
                    options,
                    library,
                    link_profile,
                    managed,
                    self.install,
                );
                if self.settings.is_some() {
                    ensure!(!local, "Local test profiles cannot be configured here.");
                    self.form.edit_settings(managed, self.edit.mounted());
                    self.edit.before = Some((self.form.account(true)?, self.form.values()));
                    self.show(Step::Settings);
                    return Ok(());
                }
                self.show(Step::Account);
                if self.quick_mount || local {
                    self.connect()?;
                }
            }
            Reply::Code {
                code,
                verification_uri,
            } => {
                ensure!(
                    !self.form.browser.is_active(),
                    "Update pilvora to use browser sign-in, or clear the option to use a device code."
                );
                let url = self.show_code(&code, verification_uri.as_deref())?;
                gtk::show_uri(Some(&self.window), url, 0);
            }
            Reply::Browser { url } => {
                self.show_browser(url)?;
                self.open_browser();
            }
            Reply::Libraries { names } => {
                let items: Vec<_> = names.iter().map(String::as_str).collect();
                self.library.set_model(Some(&gtk::StringList::new(&items)));
                self.library.set_selected(0);
                self.show(Step::Library);
            }
            Reply::Connected { .. } if self.quick_mount => {
                self.send(Request::Mount)?;
                self.show(Step::Saving);
            }
            Reply::Connected { .. } if self.settings.is_some() => {
                let request = self
                    .pending_edit
                    .take()
                    .context("No pending settings request")?;
                self.run_edit(request)?;
            }
            Reply::Connected { .. } if self.local => {
                self.form.review(None)?;
                self.show(Step::Review);
            }
            Reply::Connected { .. } => {
                self.short_review = self.create
                    && self.form.kind.selected() != 2
                    && !self.form.customize.is_active()
                    && self.form.remote.text() == "/";
                if self.short_review {
                    self.form.preferences(false);
                    self.form.review(None)?;
                    self.show(Step::Review);
                } else {
                    self.form.customize.set_active(true);
                    self.show(Step::Folders);
                }
            }
            Reply::Folders { names } => {
                self.stack.set_sensitive(true);
                self.next.set_sensitive(true);
                self.form.folder_list(&names, self.tx.clone());
            }
            Reply::Invalid { message } => {
                if self.local {
                    self.failure(&message);
                    return Ok(());
                } else if self.step == Step::Saving && self.settings.is_some() {
                    self.settings
                        .as_ref()
                        .unwrap()
                        .set_visible_child_name("folders");
                    self.show(Step::Settings);
                } else if self.step == Step::Saving {
                    self.quick_mount = false;
                    self.short_review = false;
                    self.form.customize.set_active(true);
                    self.show(Step::Folders);
                } else {
                    self.form
                        .folder_hint("Check the folder path and try browsing again.");
                }
                self.stack.set_sensitive(true);
                self.next.set_sensitive(true);
                if self.edit.stopped {
                    self.error.set_text(&format!("{message}\nThe mount is stopped. Correct the settings and save to mount again."));
                } else {
                    self.error.set_text(&message);
                }
                self.error.set_visible(true);
            }
            Reply::Progress { message } => {
                if self.step == Step::Saving {
                    self.show(Step::Downloading);
                }
                self.status.set_text(&message);
            }
            Reply::Done { mountpoint, state } => {
                self.session = None;
                if self.create {
                    self.open_folder =
                        mountpoint
                            .zip(state)
                            .map(|(path, state)| Action::OpenAfterSetup {
                                path,
                                state,
                                startup: self.form.login.is_active(),
                            });
                }
                self.show(Step::Done);
            }
            Reply::Error { message } => self.failure(&message),
        }
        Ok(())
    }

    fn failure(&mut self, message: &str) {
        self.edit.release(&self.name);
        let signing_in = self.step == Step::SigningIn;
        self.session = None;
        self.connected_account = None;
        self.pending_edit = None;
        if matches!(self.step, Step::Loading | Step::Saving | Step::Downloading) || self.local {
            self.show(Step::Failed);
        } else if let Some(tabs) = &self.settings {
            tabs.set_visible_child_name("account");
            self.show(Step::Settings);
        } else {
            self.quick_mount = false;
            self.show(Step::Account);
        }
        if self.create && signing_in {
            self.error.set_text(&format!("{message}\nRetry sign-in, ask your administrator if consent is blocked, or clear Remember sign-in if the keyring is unavailable."));
        } else if self.edit.stopped {
            self.error.set_text(&format!("{message}\nThe previous mount was stopped. Check Manage profiles before starting it again."));
        } else {
            self.error.set_text(message);
        }
        self.error.set_visible(true);
    }

    fn open_browser(&self) {
        if let Some(url) = &self.browser_url {
            gtk::show_uri(Some(&self.window), url, 0);
        }
    }

    fn handle(&mut self, input: Input) -> Result<bool> {
        match input {
            Input::Applied(result) => self.updated(result?)?,
            Input::Cancel => return Ok(self.step != Step::Saving),
            _ if self.step == Step::Saving && !matches!(input, Input::Message(..)) => (),
            Input::OpenBrowser => self.open_browser(),
            Input::Back => self.back(),
            Input::Next => match self.step {
                Step::Settings => {
                    let tabs = self.settings.as_ref().unwrap();
                    let account = self.form.account(true)?;
                    let options = self.form.values();
                    options
                        .validate_directories()
                        .inspect_err(|_| tabs.set_visible_child_name("options"))?;
                    let change = self.edit.change(&account, &options)?;
                    ensure!(change != Change::None, "There are no changes to apply.");
                    if change == Change::Setup {
                        self.form
                            .account(false)
                            .inspect_err(|_| tabs.set_visible_child_name("account"))?;
                        self.form
                            .options()
                            .inspect_err(|_| tabs.set_visible_child_name("folders"))?;
                    }
                    self.form.review_values(None, &options);
                    let previous = &self.edit.before.as_ref().unwrap().0;
                    let changed_registration =
                        !account.matches_registration(&previous.client_id, &previous.tenant);
                    let yes = |value| if value { "Yes" } else { "No" };
                    self.form.review.set_text(&format!(
                        "{}\nSkip Trash: {}\nShared folder shortcuts: {}\nSign in again: {}",
                        self.form.review.text(),
                        yes(options.no_trash.unwrap_or_default()),
                        yes(account.shared_folders.unwrap_or_default()),
                        yes(account.browser || account.fresh || changed_registration)
                    ));
                    if changed_registration {
                        self.form.review.set_text(&format!(
                            "Application ID: {}\nTenant: {}\n\n{}",
                            account.client_id,
                            account.tenant,
                            self.form.review.text()
                        ));
                    }
                    self.show(Step::Review);
                    if self.edit.mounted() {
                        self.next.set_label("Apply changes…");
                    } else if self.edit.stopped {
                        self.next.set_label("Save and remount");
                    }
                }
                Step::Account => self.connect()?,
                Step::Library => {
                    self.send(Request::Select {
                        index: self.library.selected() as usize,
                    })?;
                    self.show(Step::SigningIn);
                    self.status.set_text("Opening the document library…");
                }
                Step::Folders => {
                    form::check_folder(&self.form.remote.text())?;
                    self.form.check_mountpoint()?;
                    self.form.preferences(self.managed);
                    self.show(Step::Options);
                }
                Step::Options => {
                    let library = self
                        .library
                        .selected_item()
                        .and_then(|item| item.downcast::<gtk::StringObject>().ok())
                        .map(|item| item.string().to_string());
                    self.form.review(library)?;
                    self.show(Step::Review);
                }
                Step::Review if self.settings.is_some() => {
                    ensure!(
                        !self.edit.mounted(),
                        "Confirm the restart before applying changes."
                    );
                    self.commit_edit(false)?;
                }
                Step::Review => self.save(self.form.options()?)?,
                Step::Downloading | Step::Done | Step::Failed => return Ok(true),
                _ => (),
            },
            Input::Browse(folder) => {
                if !matches!(self.step, Step::Settings | Step::Folders)
                    || !self.stack.is_sensitive()
                {
                    return Ok(false);
                }
                form::check_folder(&folder)?;
                if self.step == Step::Settings {
                    self.apply_settings(Request::Browse { folder })?;
                } else {
                    self.browse(folder)?;
                }
            }
            Input::Message(id, reply) => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == id)
                {
                    self.message(reply)?;
                }
            }
        }
        Ok(false)
    }
}

pub fn open(
    parent: &gtk::ApplicationWindow,
    action: Action,
    state: &Snapshot,
    events: Sender,
    defaults: Option<Defaults>,
    stopping: crate::stopping::Registry,
) -> gtk::Window {
    let (tx, rx) = async_channel::unbounded();
    let mut wizard = Wizard::new(parent, action, state, tx, defaults);
    wizard.edit.registry = stopping;
    let window = wizard.window.clone();
    if wizard.create {
        wizard.show(Step::Account);
        wizard.form.kind.grab_focus();
    } else {
        wizard.show(Step::Loading);
    }
    window.present();
    glib::spawn_future_local(async move {
        if !wizard.create {
            let result = if wizard.settings.is_some() {
                wizard.edit.load(wizard.name.clone()).await
            } else {
                Ok(())
            };
            if let Err(e) = result.and_then(|_| wizard.start()) {
                wizard.failure(&format!("{e:#}"));
            }
        }
        while let Ok(input) = rx.recv().await {
            // Take ownership before checking the file so failure also releases it.
            let remount = matches!(input, Input::Applied(Ok(edit::Outcome::Stopped(Ok(_)))));
            if remount {
                wizard.edit.reserved = true;
            }
            // The helper's profile reply omits the cache location and drive ID.
            // Check the original file even across helper restarts and retries.
            if wizard.settings.is_some()
                && (remount
                    || matches!(input, Input::Browse(_))
                    || (matches!(input, Input::Next) && wizard.step == Step::Review)
                    || matches!(&input, Input::Message(id, Reply::Profile { .. } | Reply::Connected { .. })
                        if wizard.session.as_ref().is_some_and(|s| s.id == *id)))
                && let Err(error) = wizard.edit.check_original().await
            {
                if remount {
                    wizard.edit.stopped = true;
                }
                wizard.failure(&format!("{error:#}"));
                continue;
            }
            if matches!(input, Input::Next)
                && wizard.step == Step::Done
                && let Some(action) = wizard.open_folder.take()
            {
                let _ = events.try_send(Event::Action(action));
            }
            if wizard.settings.is_some()
                && wizard.form.login.is_active()
                && let Input::Message(
                    id,
                    Reply::Done {
                        mountpoint: Some(path),
                        state: Some(state),
                    },
                ) = &input
                && wizard.session.as_ref().is_some_and(|s| s.id == *id)
                && let Err(error) = wizard.edit.wait_ready(path.clone(), state.clone()).await
            {
                wizard.failure(&error.to_string());
                let _ = events.try_send(Event::Action(Action::Refresh));
                continue;
            }
            let result = if matches!(input, Input::Next)
                && wizard.step == Step::Review
                && wizard.edit.mounted()
            {
                wizard.confirm_edit().await.map(|_| false)
            } else {
                wizard.handle(input)
            };
            match result {
                Ok(true) => break,
                Ok(false) => (),
                Err(e) => {
                    if matches!(
                        wizard.step,
                        Step::Settings | Step::Account | Step::Folders | Step::Options
                    ) {
                        wizard.error.set_text(&format!("{e:#}"));
                        wizard.error.set_visible(true);
                    } else {
                        wizard.failure(&format!("{e:#}"));
                    }
                }
            }
            if matches!(wizard.step, Step::Done | Step::Failed) {
                wizard.edit.release(&wizard.name);
                let _ = events.try_send(Event::Action(Action::Refresh));
            }
        }
        wizard.window.destroy();
        let _ = events.try_send(Event::Action(Action::Refresh));
        if wizard.step == Step::Downloading {
            // Release all widgets, but still report failures after the user
            // chooses to let the client finish downloading in the background.
            let id = wizard.session.as_ref().map(|s| s.id);
            let mut edit = std::mem::take(&mut wizard.edit);
            let name = wizard.name.clone();
            drop(wizard);
            while let Ok(input) = rx.recv().await {
                match input {
                    Input::Message(pid, Reply::Done { mountpoint, state }) if Some(pid) == id => {
                        if edit.stopped
                            && let Some((path, state)) = mountpoint.zip(state)
                            && let Err(e) = edit.wait_ready(path, state).await
                        {
                            let _ = events.try_send(Event::Error(e.to_string()));
                        }
                        break;
                    }
                    Input::Message(pid, Reply::Error { message }) if Some(pid) == id => {
                        let message = if edit.stopped {
                            format!(
                                "{message}\nThe previous mount was stopped. Restart it in Manage profiles."
                            )
                        } else {
                            message
                        };
                        let _ = events.try_send(Event::Error(message));
                        break;
                    }
                    _ => (),
                }
            }
            edit.release(&name);
            let _ = events.try_send(Event::Action(Action::Refresh));
        } else {
            wizard.edit.release(&wizard.name);
        }
    });
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn link_profile_defaults_to_read_only_and_offers_only_immediate_writes() {
        let parent = gtk::Window::new();
        let (tx, _) = async_channel::unbounded();
        let mut wizard = Wizard::new(
            &parent,
            Action::Add,
            &Snapshot::default(),
            tx,
            Some(Defaults {
                client_id: Some(crate::setup_protocol::DEFAULT_CLIENT_ID.into()),
                ..Defaults::default()
            }),
        );
        wizard.show(Step::Account);
        wizard.form.kind.set_selected(3);
        assert_eq!(wizard.form.name.text(), "shared");
        assert_eq!(wizard.form.mountpoint.text(), "~/Shared - shared");
        let account = wizard.form.account(false).unwrap();
        assert!(account.mode == crate::setup_protocol::Mode::ReadOnly);
        assert_eq!(account.tenant, "common");
        assert!(account.site.is_none());
        assert!(!wizard.form.folders.is_visible());
        assert_eq!(wizard.form.mode.model().unwrap().n_items(), 2);
        wizard.form.mode.set_selected(1);
        assert!(wizard.form.account(false).unwrap().mode == crate::setup_protocol::Mode::Write);
        wizard
            .message(Reply::Connected {
                link_name: Some("Project".into()),
                supports_indexing: true,
                supports_video_downloads: true,
                supports_directory_rules: true,
            })
            .unwrap();
        assert!(wizard.step == Step::Review);
        assert!(wizard.form.review.text().contains("Project"));
        wizard.back();
        wizard.form.kind.set_selected(0);
        assert!(wizard.form.account(false).unwrap().mode == crate::setup_protocol::Mode::WriteBack);
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn new_account_supports_short_review_retry_and_advanced_settings() {
        let parent = gtk::Window::new();
        let (tx, _) = async_channel::unbounded();
        let mut wizard = Wizard::new(
            &parent,
            Action::Add,
            &Snapshot::default(),
            tx,
            Some(Defaults {
                client_id: Some(crate::setup_protocol::DEFAULT_CLIENT_ID.into()),
                ..Defaults::default()
            }),
        );
        wizard.show(Step::Account);
        let account = wizard.form.account(false).unwrap();
        assert!(account.browser);
        assert!(account.mode == crate::setup_protocol::Mode::WriteBack);
        assert!(!wizard.form.customize.is_active());
        wizard.form.mountpoint.set_text("~/Selected");
        wizard.form.login.set_active(true);
        wizard.show(Step::SigningIn);
        wizard.back();
        assert!(wizard.step == Step::Account);
        assert_eq!(wizard.form.mountpoint.text(), "~/Selected");
        assert!(wizard.form.login.is_active());
        wizard.show(Step::SigningIn);
        wizard.failure("Sign-in cancelled");
        assert!(wizard.error.text().contains("Retry"));
        assert_eq!(wizard.form.mountpoint.text(), "~/Selected");
        wizard.show(Step::SigningIn);
        wizard
            .message(serde_json::from_str(r#"{"event":"connected"}"#).unwrap())
            .unwrap();
        assert!(wizard.step == Step::Review);
        assert!(
            wizard
                .save(wizard.form.options().unwrap())
                .unwrap_err()
                .to_string()
                .contains("Update pilvora")
        );
        wizard.back();
        assert!(wizard.step == Step::Account);
        wizard.form.customize.set_active(true);
        wizard.show(Step::SigningIn);
        wizard
            .message(
                serde_json::from_str(r#"{"event":"connected","supports_indexing":true}"#).unwrap(),
            )
            .unwrap();
        assert!(wizard.supports_indexing);
        let mut options = wizard.form.options().unwrap();
        options.video_downloads = Some(crate::setup_protocol::VideoDownloads::Conservative);
        assert!(
            wizard
                .save(options)
                .unwrap_err()
                .to_string()
                .contains("video download")
        );
        let mut options = wizard.form.options().unwrap();
        options
            .directory_rules
            .as_mut()
            .unwrap()
            .developer_compatibility = true;
        wizard.supports_video_downloads = true;
        assert!(
            wizard
                .save(options)
                .unwrap_err()
                .to_string()
                .contains("local-only")
        );
        assert!(wizard.step == Step::Folders);
        wizard.back();
        assert_eq!(wizard.form.mountpoint.text(), "~/Selected");
        wizard.show(Step::Saving);
        wizard
            .message(Reply::Done {
                mountpoint: Some("/example".into()),
                state: Some("/state".into()),
            })
            .unwrap();
        assert_eq!(wizard.next.label().as_deref(), Some("Open folder"));
        wizard.window.destroy();
        parent.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn settings_review_preserves_edits_and_checks_for_concurrent_changes() {
        let parent = gtk::Window::new();
        let (tx, _) = async_channel::unbounded();
        let mut editor = Wizard::new(
            &parent,
            Action::Setup(Some("work".into())),
            &Snapshot::default(),
            tx,
            None,
        );
        let profile = |cache| {
            serde_json::from_value::<Reply>(serde_json::json!({
                "event":"profile", "library":false, "managed":false, "local":false,
                "account":{"client_id":"00001111-aaaa-2222-bbbb-3333cccc4444","tenant":"common",
                    "mode":"write-back","remember":true,"fresh":false},
                "options":{"folder":"/Docs","mountpoint":"~/Drive","cache_mib":cache,
                    "mount":true,"login":false,"pin":false},
            }))
            .unwrap()
        };
        editor.show(Step::Loading);
        editor.message(profile(256)).unwrap();
        assert!(editor.step == Step::Settings);
        assert!(!editor.progress.is_visible());
        let tabs = editor.settings.clone().unwrap();
        assert_eq!(tabs.visible_child_name().as_deref(), Some("account"));
        tabs.set_visible_child_name("folders");
        assert_eq!(editor.form.remote.text(), "/Docs");
        editor.form.tenant.set_text("organizations");
        editor.handle(Input::Next).unwrap();
        assert!(editor.form.review.text().contains("Tenant: organizations"));
        assert!(editor.form.review.text().contains("Skip Trash: No"));
        assert!(
            editor
                .form
                .review
                .text()
                .contains("Shared folder shortcuts: No")
        );
        assert!(editor.form.review.text().contains("Sign in again: Yes"));
        editor.back();
        editor.form.tenant.set_text("common");
        editor.form.mountpoint.set_text("~/Work");
        tabs.set_visible_child_name("options");
        editor.handle(Input::Next).unwrap();
        assert!(editor.step == Step::Review);
        assert_eq!(editor.next.label().as_deref(), Some("Save"));
        assert!(editor.form.review.text().contains("Sign in again: No"));
        assert!(editor.session.is_none());
        editor.back();
        assert_eq!(tabs.visible_child_name().as_deref(), Some("options"));
        let options = editor.form.options().unwrap();
        assert!(!options.mount);
        assert_eq!(options.cache_mib, 256);
        assert_eq!(options.mountpoint.to_str(), Some("~/Work"));
        editor.show(Step::SigningIn);
        editor.message(profile(512)).unwrap();
        assert!(editor.step == Step::Failed);
        editor.window.destroy();
        parent.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn editing_profile_uses_the_current_code_page_for_both_browser_and_button() {
        let parent = gtk::Window::new();
        let (tx, _) = async_channel::unbounded();
        let mut wizard = Wizard::new(&parent, Action::Setup(None), &Snapshot::default(), tx, None);
        wizard.window.present();
        let profile = |tenant: &str, library: bool| {
            serde_json::from_value::<Reply>(serde_json::json!({
                "event":"profile", "library":library, "managed":true, "local":false,
                "account":{"client_id":"00001111-aaaa-2222-bbbb-3333cccc4444","tenant":tenant,
                    "mode":"write-back","remember":true,"fresh":false},
                "options":{"folder":"/","mountpoint":"~/Drive","cache_mib":256,
                    "mount":true,"login":true,"pin":false},
            }))
            .unwrap()
        };
        let device = "https://microsoft.com/devicelogin";
        for (tenant, library, url, alternate) in [
            ("common", false, PERSONAL_LOGIN, false),
            ("common", false, device, true),
            ("organizations", false, device, false),
            ("common", true, device, false),
            ("consumers", false, PERSONAL_LOGIN, false),
        ] {
            wizard.show(Step::Loading);
            wizard.message(profile(tenant, library)).unwrap();
            assert_eq!(wizard.next.label().as_deref(), Some("Review changes"));
            let account = wizard.form.account(false).unwrap();
            assert_eq!(account.tenant, tenant);
            assert_eq!(account.client_id, "00001111-aaaa-2222-bbbb-3333cccc4444");
            wizard.show(Step::SigningIn);
            let browser = wizard.show_code("TEST-CODE", Some(url)).unwrap();
            assert_eq!(browser, url);
            assert_eq!(wizard.login.uri(), browser);
            assert!(wizard.login.label().unwrap().contains(&url[8..]));
            assert_eq!(wizard.personal.is_visible(), alternate);
            assert_eq!(wizard.personal.uri(), PERSONAL_LOGIN);
            wizard.back();
            assert_eq!(wizard.code.text(), "");
            assert!(!wizard.challenge.is_visible());
        }
        assert!(
            wizard
                .show_code("TEST-CODE", Some("https://example.com/link"))
                .is_err()
        );
        assert!(wizard.show_code("TEST-CODE", None).is_err());
        assert!(!wizard.challenge.is_visible());
        wizard.show(Step::SigningIn);
        let url = "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?client_id=app";
        assert!(wizard.show_browser(url.into()).is_err());
        wizard.form.browser.set_active(true);
        assert!(
            wizard
                .show_browser(url.replace("consumers", "organizations"))
                .is_err()
        );
        assert!(
            wizard
                .show_browser(url.replace(".com/", ".com.example.org/"))
                .is_err()
        );
        wizard.show_browser(url.into()).unwrap();
        assert!(wizard.browser.is_visible());
        assert!(!wizard.challenge.is_visible());
        assert_eq!(wizard.browser_url.as_deref(), Some(url));
        wizard
            .message(Reply::Error {
                message: "Different OneDrive ID".into(),
            })
            .unwrap();
        assert!(wizard.step == Step::Settings);
        assert!(wizard.error.is_visible());
        assert_eq!(wizard.error.text(), "Different OneDrive ID");
        assert!(wizard.form.browser.is_active());
        assert!(wizard.browser_url.is_none());
        assert!(!wizard.browser.is_visible());
        for (tenant, library, allowed) in [
            ("common", false, true),
            ("common", true, false),
            ("organizations", false, false),
        ] {
            wizard.show(Step::Loading);
            wizard.message(profile(tenant, library)).unwrap();
            wizard.show(Step::SigningIn);
            assert_eq!(wizard.show_browser(url.into()).is_ok(), allowed);
            wizard.back();
            assert!(wizard.browser_url.is_none());
        }
        wizard.window.destroy();
        parent.destroy();
    }
}
