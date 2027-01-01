use crate::profiles::{Paths, Profile, Snapshot};
use crate::{Action, Event, Sender, commands, preferences::Preferences, tray, wizard};
use gtk::prelude::*;
use gtk::{Align, Box, Button, Label, Orientation, glib};
use ksni::blocking::TrayMethods;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn send(events: &Sender, action: Action) {
    let _ = events.try_send(Event::Action(action));
}

fn on_click(button: &Button, events: &Sender, action: Action) {
    let events = events.clone();
    button.connect_clicked(move |_| send(&events, action.clone()));
}

fn settings(
    parent: &gtk::ApplicationWindow,
    state: &Snapshot,
    events: &Sender,
    initializing: Option<async_channel::Receiver<()>>,
) -> gtk::Window {
    let window = gtk::Window::builder()
        .title("Settings")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(480)
        .build();
    let body = padded(Orientation::Vertical, 12, 20);
    window.set_child(Some(
        &gtk::ScrolledWindow::builder()
            .child(&body)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(540)
            .build(),
    ));
    let shortcut = |text: &str, action: Action| {
        let button = Button::with_label(text);
        let weak = window.downgrade();
        let events = events.clone();
        button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.destroy();
                send(&events, action.clone());
            }
        });
        button
    };
    body.append(&label("General", "title-3"));
    crate::autostart::append_setting(&body, initializing);
    crate::queue::popup::append_setting(&body, events);
    crate::video_rules::append_setting(&body);
    body.append(&gtk::Separator::new(Orientation::Horizontal));
    body.append(&label("Profiles", "title-3"));
    let mut any = false;
    for p in state
        .profiles
        .iter()
        .filter(|p| p.configured && p.kind != "Local")
    {
        any = true;
        let card = gtk::Frame::new(None);
        let row = padded(Orientation::Vertical, 8, 14);
        let name = label(p.label(), "heading");
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_tooltip_text(Some(p.label()));
        row.append(&name);
        let note = label(&p.description(), "dim-label");
        note.set_wrap(true);
        note.set_max_width_chars(48);
        row.append(&note);
        for (title, _, action) in tray::profile_actions(p, state) {
            if matches!(
                action,
                Action::Setup(_) | Action::SetDefault(_) | Action::RemoveProfile(..)
            ) {
                let button = shortcut(title, action);
                button.set_halign(Align::Start);
                row.append(&button);
            }
        }
        card.set_child(Some(&row));
        body.append(&card);
    }
    if !any {
        body.append(&label("No saved cloud profiles yet.", "dim-label"));
    }
    body.append(&gtk::Separator::new(Orientation::Horizontal));
    body.append(&shortcut("Defaults for new profiles…", Action::Defaults));
    body.append(&shortcut("Add profile…", Action::Add));
    window.present();
    window
}

pub(crate) fn padded(direction: Orientation, gap: i32, padding: i32) -> Box {
    let container = Box::new(direction, gap);
    container.set_margin_start(padding);
    container.set_margin_end(padding);
    container.set_margin_top(padding);
    container.set_margin_bottom(padding);
    container
}

pub(crate) fn dialog_actions(dialog: &impl IsA<gtk::Dialog>, default: gtk::ResponseType) {
    let dialog = dialog.as_ref();
    dialog.set_default_response(default);
    if dialog.is::<gtk::MessageDialog>() {
        dialog.content_area().set_margin_top(16);
    }
    // GTK 4 puts the response row outside content_area() and has no
    // action_area() getter. Space the row so hidden buttons leave no gaps.
    if dialog.use_header_bar() != 1
        && let Some(button) = dialog.widget_for_response(default)
        && let Some(row) = button.parent().and_downcast::<Box>()
    {
        row.set_spacing(8);
        row.set_margin_start(20);
        row.set_margin_end(20);
        row.set_margin_bottom(16);
    }
}

pub(crate) fn label(text: &str, class: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class(class);
    label.set_xalign(0.);
    label
}

pub(crate) fn bytes(size: u64) -> String {
    let mut value = size as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024. {
            return if unit == "B" {
                format!("{size} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    format!("{value:.1} TiB")
}

pub(crate) fn transfer_totals(p: &Profile) -> String {
    let Some(a) = &p.live else {
        return format!("{} unsynced", p.unsynced);
    };
    let mut text = format!(
        "↑ {} sent   ↓ {} received   ·   {} unsynced",
        bytes(a.sent),
        bytes(a.received),
        p.unsynced
    );
    if a.thumbnail_bytes > 0 {
        text.push_str(&format!(
            "\nThumbnails: {} received",
            bytes(a.thumbnail_bytes)
        ));
    }
    text
}

fn profile_row(p: &Profile, state: &Snapshot, events: &Sender, delta: &Label) -> gtk::Frame {
    let card = gtk::Frame::new(None);
    let body = padded(Orientation::Vertical, 6, 14);
    card.set_child(Some(&body));
    let heading = Box::new(Orientation::Horizontal, 8);
    let name = label(p.label(), "heading");
    name.set_hexpand(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_tooltip_text(Some(p.label()));
    heading.append(&name);
    if p.starting.is_some() {
        heading.append(&gtk::Spinner::builder().spinning(true).build());
    } else {
        heading.append(&gtk::Image::from_icon_name(p.status().symbol()));
    }
    let status = p.connection();
    let badge = label(&status, "body");
    badge.set_ellipsize(gtk::pango::EllipsizeMode::End);
    badge.set_tooltip_text(Some(&status));
    heading.append(&badge);
    body.append(&heading);

    let mut details = if p.configured {
        p.kind.to_string()
    } else {
        "Missing settings".into()
    };
    if p.is_default {
        details.push_str("  ·  Default");
    }
    if p.managed {
        details.push_str("  ·  Login service");
    }
    if let Some(path) = &p.mount {
        details.push_str(&format!("  ·  {}", path.display()));
    }
    let caption = label(&details, "dim-label");
    caption.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    caption.set_tooltip_text(Some(&details));
    body.append(&caption);
    if let Some(issue) = p.auth_issue() {
        let warning = label(issue.advice(p), "warning");
        warning.set_wrap(true);
        warning.set_max_width_chars(60);
        body.append(&warning);
    }
    if p.live.is_some() {
        delta.set_wrap(true);
        delta.set_tooltip_text(Some("Last successful check for remote changes, in local time. The polling interval adjusts to filesystem activity."));
        body.append(delta);
    }
    if p.conflicts > 0
        || p.cancelled > 0
        || p.live.as_ref().is_some_and(|a| a.space.is_some())
        || p.incomplete_pins > 0 && p.live.as_ref().is_none_or(|a| a.pin.is_none())
    {
        body.append(&label(
            "Check Sync status for items needing attention.",
            "warning",
        ));
    }
    if p.update_service && !p.stopping {
        body.append(&label(
            "This service is using a different copy of Pilvora.",
            "warning",
        ));
    }
    let actions = tray::profile_actions(p, state);
    if !actions.is_empty() {
        let controls = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .min_children_per_line(1)
            .column_spacing(4)
            .row_spacing(4)
            .build();
        controls.set_margin_top(6);
        for (title, _, action) in actions {
            let button = Button::with_label(title);
            on_click(&button, events, action);
            controls.insert(&button, -1);
        }
        body.append(&controls);
    }
    card
}

fn dispatch(action: Action, events: &Sender) {
    let events = events.clone();
    thread::spawn(move || {
        if let Err(e) = commands::run(action) {
            let _ = events.try_send(Event::Error(format!("{e:#}")));
        }
        send(&events, Action::Refresh);
    });
}

fn monitor(events: Sender) -> mpsc::SyncSender<()> {
    let (wake, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut paths = match Paths::new() {
            Ok(paths) => paths,
            Err(e) => {
                let _ = events.try_send(Event::Error(e.to_string()));
                return;
            }
        };
        loop {
            let state = paths.scan();
            let interval = if state.profiles.iter().any(|p| p.live.is_some()) {
                3
            } else {
                10
            };
            if events.try_send(Event::Update(state)).is_err()
                || matches!(
                    rx.recv_timeout(Duration::from_secs(interval)),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                )
            {
                break;
            }
        }
    });
    wake
}

struct View {
    window: gtk::ApplicationWindow,
    rows: Box,
    delta_labels: Vec<Label>,
}

impl View {
    fn new(app: &gtk::Application, events: &Sender) -> Self {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Pilvora · Manage profiles")
            .default_width(500)
            .default_height(540)
            .build();
        let bar = gtk::HeaderBar::new();
        let refresh = Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh profiles"));
        on_click(&refresh, events, Action::Refresh);
        bar.pack_start(&refresh);
        let settings = Button::from_icon_name("preferences-system-symbolic");
        settings.set_tooltip_text(Some("Settings"));
        on_click(&settings, events, Action::Preferences);
        bar.pack_end(&settings);
        window.set_titlebar(Some(&bar));
        let body = Box::new(Orientation::Vertical, 0);
        window.set_child(Some(&body));
        let rows = padded(Orientation::Vertical, 10, 20);
        rows.append(&label("Checking profiles…", "dim-label"));
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&rows)
            .vexpand(true)
            .build();
        body.append(&scroll);
        body.append(&gtk::Separator::new(Orientation::Horizontal));
        let footer = padded(Orientation::Horizontal, 8, 16);
        let add = Button::with_label("Add profile…");
        add.add_css_class("suggested-action");
        on_click(&add, events, Action::Add);
        footer.append(&add);
        let quit = Button::with_label("Quit tray");
        quit.set_tooltip_text(Some("Leave all mounts running"));
        quit.set_halign(Align::End);
        quit.set_hexpand(true);
        on_click(&quit, events, Action::Quit);
        footer.append(&quit);
        body.append(&footer);
        let events = events.clone();
        window.connect_map(move |_| {
            let _ = events.try_send(Event::WindowShown);
        });
        Self {
            window,
            rows,
            delta_labels: Vec::new(),
        }
    }

    fn update_delta(&self, state: &Snapshot) {
        for (label, p) in self.delta_labels.iter().zip(&state.profiles) {
            let Some(a) = &p.live else { continue };
            let caption = a.delta.as_deref().unwrap_or_default();
            label.set_visible(!caption.is_empty());
            label.set_text(caption);
        }
    }

    fn render(&mut self, state: &Snapshot, events: &Sender) {
        // Most of the time only the panel icon is visible. Defer widget creation
        // until the activity window is mapped, including after a second launch.
        if !self.window.is_mapped() {
            return;
        }
        while let Some(row) = self.rows.first_child() {
            self.rows.remove(&row);
        }
        self.delta_labels.clear();
        if let Some(message) = &state.migration {
            let warning = label(message, "warning");
            warning.set_wrap(true);
            self.rows.append(&warning);
        }
        for p in &state.profiles {
            let delta = label("", "caption");
            self.rows.append(&profile_row(p, state, events, &delta));
            self.delta_labels.push(delta);
        }
        self.update_delta(state);
        for folder in &state.folders {
            if !state
                .profiles
                .iter()
                .any(|p| p.folder(state) == Some(folder))
            {
                let button = Button::new();
                let title = label(&format!("Open {}", folder.display()), "body");
                title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                button.set_child(Some(&title));
                button.set_tooltip_text(Some(&folder.to_string_lossy()));
                on_click(&button, events, Action::Open(folder.clone()));
                self.rows.append(&button);
            }
        }
        if self.rows.first_child().is_none() {
            let help = label(
                "Add a OneDrive account or a SharePoint document library to get started.",
                "body",
            );
            help.set_wrap(true);
            self.rows.append(&help);
        }
    }
}

pub fn run(app: &gtk::Application, show: bool, login: bool) {
    let initializing = (!login).then(|| {
        let (done, ready) = async_channel::bounded(1);
        gtk::gio::spawn_blocking(move || {
            if let Err(e) = crate::autostart::initialize() {
                eprintln!("Could not set up tray autostart: {e:#}");
            }
            done.close();
        });
        ready
    });
    let (events, rx) = async_channel::unbounded();
    crate::conflicts::register(app, &events);
    crate::auth::register(app, &events);
    let quit = gtk::gio::SimpleAction::new("quit-for-update", None);
    let tx = events.clone();
    quit.connect_activate(move |_, _| {
        let _ = tx.try_send(Event::QuitForUpdate);
    });
    app.add_action(&quit);
    let mut view = View::new(app, &events);
    let window = view.window.clone();

    let indicator = tray::Indicator {
        snapshot: Snapshot::default(),
        events: events.clone(),
    };
    let handle = indicator
        // Keep listening when the panel starts late. tray_unavailable still
        // opens Activity on desktops without a tray.
        .assume_sni_available(true)
        // The callbacks do not use XDG activation tokens.
        .xdg_token_timeout(Duration::ZERO)
        .spawn()
        .map_err(|err| eprintln!("Tray unavailable: {err}"))
        .ok();
    if login && handle.is_none() {
        app.quit();
        return;
    }
    window.set_hide_on_close(handle.is_some());
    window.connect_close_request(|window| {
        if !window.hides_on_close()
            && let Some(app) = window.application()
        {
            app.quit();
        }
        glib::Propagation::Proceed
    });
    if show || handle.is_none() {
        window.present();
    }
    let wake = monitor(events.clone());
    let app = app.clone();
    glib::spawn_future_local(async move {
        let mut current = Snapshot::default();
        let render = |view: &mut View, state: &Snapshot| {
            if let Some(tray) = &handle {
                tray.update(|i| i.snapshot = state.clone());
            }
            view.render(state, &events);
        };
        let stopping = crate::stopping::Registry::default();
        let mut status = None::<crate::queue::StatusWindow>;
        let popup = crate::queue::popup::Popup::new(&events);
        popup.enable(
            Preferences::current()
                .await
                .is_ok_and(|p| p.defaults().download_popup),
        );
        let mut initialized = false;
        let setup = glib::WeakRef::<gtk::Window>::new();
        loop {
            // Request fresh snapshots during startup without changing the
            // normal idle monitor interval or doing I/O on the GTK thread.
            let next = if current.starting() {
                glib::future_with_timeout(Duration::from_millis(500), rx.recv())
                    .await
                    .unwrap_or(Ok(Event::Action(Action::Refresh)))
            } else {
                rx.recv().await
            };
            let Ok(event) = next else { break };
            match event {
                Event::DownloadPopup(enabled) => popup.enable(enabled),
                Event::Update(mut state) => {
                    for profile in state.track_starts(&current, Instant::now()) {
                        let _ = events.try_send(Event::Error(format!(
                            "{profile} hasn’t mounted after 30 seconds. Check the service status and sign-in. The service may still be starting."
                        )));
                    }
                    for profile in &mut state.profiles {
                        let registry = stopping.borrow();
                        profile.stopping = matches!(registry.get(&profile.name), Some(Some(_)));
                        profile.applying = matches!(registry.get(&profile.name), Some(None));
                    }
                    if initialized && state == current {
                        continue;
                    }
                    // A new poll timestamp shouldn't recreate the buttons
                    // under the pointer or cause a tray menu refresh.
                    if initialized {
                        for (old, new) in current.profiles.iter_mut().zip(&state.profiles) {
                            if let (Some(a), Some(b)) = (&mut old.live, &new.live) {
                                a.delta.clone_from(&b.delta);
                                if a.pin.is_some() && b.pin.is_some() {
                                    a.pin.clone_from(&b.pin);
                                }
                            }
                        }
                        if state == current {
                            if window.is_mapped() {
                                view.update_delta(&state);
                            }
                            continue;
                        }
                    }
                    initialized = true;
                    popup.profiles(&state);
                    crate::conflicts::notify(&app, &current, &state);
                    crate::auth::notify(&app, &current, &state);
                    crate::queue::notify(&app, &current, &state);
                    current = state;
                    if let Some(view) = status.as_ref().filter(|s| s.visible()) {
                        view.update(&current);
                    }
                    render(&mut view, &current);
                }
                Event::WindowShown => {
                    if initialized {
                        view.render(&current, &events);
                        let _ = wake.try_send(());
                    }
                }
                Event::TrayAvailable(available) => {
                    window.set_hide_on_close(available);
                    if !available && !login {
                        window.present();
                    }
                }
                Event::Error(message) => {
                    window.present();
                    let dialog = gtk::MessageDialog::builder()
                        .transient_for(&window)
                        .modal(true)
                        .destroy_with_parent(true)
                        .message_type(gtk::MessageType::Error)
                        .text("Pilvora")
                        .secondary_text(message)
                        .buttons(gtk::ButtonsType::Close)
                        .build();
                    dialog_actions(&dialog, gtk::ResponseType::Close);
                    dialog.connect_response(|dialog, _| dialog.close());
                    dialog.present();
                }
                Event::Action(Action::Refresh) => {
                    let _ = wake.try_send(());
                }
                Event::ServiceFinished(name) => {
                    if let Some(Some(dialog)) = stopping.borrow_mut().remove(&name) {
                        dialog.destroy();
                    }
                    let _ = wake.try_send(());
                }
                Event::StartFailed(name, started, message) => {
                    if let Some(p) = current.profiles.iter_mut().find(|p| p.name == name)
                        && p.starting == Some(started)
                    {
                        p.starting = None;
                        render(&mut view, &current);
                        let _ = events.try_send(Event::Error(message));
                        let _ = wake.try_send(());
                    }
                }
                Event::Action(Action::ShowProcesses(name)) => {
                    if let Some(Some(dialog)) = stopping.borrow().get(&name) {
                        dialog.present();
                    }
                }
                Event::Action(
                    Action::Service(name, _) | Action::Setup(name) | Action::Mount(name),
                ) if stopping.borrow().contains_key(&name) => {
                    if let Some(dialog) = &stopping.borrow()[&name] {
                        dialog.present();
                    }
                }
                Event::Action(Action::Service(name, _) | Action::Setup(name))
                    if current
                        .profiles
                        .iter()
                        .any(|p| p.name == name && p.starting.is_some()) => {}
                Event::Action(Action::Service(name, "start")) => {
                    let Some(p) = current
                        .profiles
                        .iter_mut()
                        .find(|p| p.name == name && p.managed && p.live.is_none())
                    else {
                        continue;
                    };
                    let started = Instant::now();
                    p.starting = Some(started);
                    render(&mut view, &current);
                    let events = events.clone();
                    thread::spawn(move || {
                        match commands::run(Action::Service(name.clone(), "start")) {
                            Ok(()) => send(&events, Action::Refresh),
                            Err(e) => {
                                let _ = events.try_send(Event::StartFailed(
                                    name,
                                    started,
                                    format!("{e:#}"),
                                ));
                            }
                        }
                    });
                }
                Event::Action(Action::Service(name, verb @ ("stop" | "restart" | "update"))) => {
                    if verb == "update"
                        && !current
                            .profiles
                            .iter()
                            .any(|p| p.name == name && p.update_service)
                    {
                        let _ = events.try_send(Event::Error(
                            "The service status changed. Check the profile before trying again."
                                .into(),
                        ));
                        continue;
                    }
                    let mount = current
                        .profiles
                        .iter()
                        .find(|p| p.name == name)
                        .and_then(|p| p.mount.clone());
                    let dialog =
                        crate::stopping::start(&window, name.clone(), mount, verb, events.clone());
                    stopping.borrow_mut().insert(name, Some(dialog));
                    let _ = wake.try_send(());
                }
                Event::Action(Action::Show) => window.present(),
                Event::Action(Action::ViewOnline(name)) => {
                    let Some(url) = current
                        .profiles
                        .iter()
                        .find(|p| p.name == name)
                        .and_then(|p| p.web_url.as_deref())
                    else {
                        let _ = events
                            .try_send(Event::Error("This profile is no longer available.".into()));
                        continue;
                    };
                    let parent = window.is_visible().then_some(&window);
                    let launch = gtk::show_uri_full_future(parent, url, 0);
                    let events = events.clone();
                    glib::spawn_future_local(async move {
                        if launch.await.is_err() {
                            let _ = events.try_send(Event::Error(
                                "Could not open the link. Check your default browser.".into(),
                            ));
                        }
                    });
                }
                Event::Action(action @ (Action::SyncStatus | Action::ProfileStatus(_))) => {
                    let target = match action {
                        Action::ProfileStatus(name) => Some(name),
                        _ => None,
                    };
                    if !current.profiles.iter().any(|p| {
                        p.state.is_some() && target.as_ref().is_none_or(|name| name == &p.name)
                    }) {
                        window.present();
                        continue;
                    }
                    if !status.as_ref().is_some_and(|s| s.visible()) {
                        status = Some(crate::queue::StatusWindow::new(&app, &events));
                    }
                    status.as_ref().unwrap().present(&current, target);
                    let _ = wake.try_send(());
                }
                Event::Action(
                    action @ (Action::ArchiveProfile(..)
                    | Action::RemoveProfile(..)
                    | Action::Service(_, "uninstall" | "confirm-update")),
                ) => {
                    window.present();
                    if let Some(dialog) = setup.upgrade() {
                        dialog.present();
                        continue;
                    }
                    let (name, removal_title) = match &action {
                        Action::RemoveProfile(name, expected) => {
                            let Some(p) = current.profiles.iter().find(|p| &p.name == name) else {
                                let _ = events.try_send(Event::Error(
                                    "This profile is no longer available.".into(),
                                ));
                                continue;
                            };
                            if let Some(message) = p.removal_blocker() {
                                let _ = events.try_send(Event::Error(message.into()));
                                continue;
                            }
                            if expected.is_empty() || expected != &p.removal_identity {
                                let _ = events.try_send(Event::Error(
                                    "Profile changed. Refresh and review it again.".into(),
                                ));
                                continue;
                            }
                            (name, Some(p.removal_title()))
                        }
                        Action::ArchiveProfile(name, _) | Action::Service(name, _) => (name, None),
                        _ => unreachable!(),
                    };
                    let profile = name.as_deref().unwrap_or("Default");
                    let archive_detail = format!(
                        "All files, including pending edits, will stay in the hidden folder .archived-{profile} beside the original. Rename it back to {profile} to recover this profile. Cloud files and saved sign-in stay unchanged."
                    );
                    let (title, detail, button, command) = if matches!(
                        action,
                        Action::ArchiveProfile(..)
                    ) {
                        (
                            format!("Archive local data for {profile}?"),
                            archive_detail.as_str(),
                            "Archive local data",
                            action.clone(),
                        )
                    } else if let Some(title) = removal_title {
                        (
                            title,
                            "This checks sync again, then removes settings, saved sign-in and cached copies, including offline downloads. Your cloud files and mount folder stay in place.",
                            "Remove profile",
                            action.clone(),
                        )
                    } else if matches!(action, Action::Service(_, "confirm-update")) {
                        (
                            format!("Update service for {profile}?"),
                            "Use the system package for this profile and future upgrades. Close open files and leave mounted folders first. A running service will restart. A stopped service will stay stopped.",
                            "Update service",
                            Action::Service(name.clone(), "update"),
                        )
                    } else {
                        (
                            format!("Disable login startup for {profile}?"),
                            "This removes the profile’s systemd user service. Your profile, saved sign-in, cached files and pending edits will stay on this computer.",
                            "Disable startup",
                            action.clone(),
                        )
                    };
                    let dialog = gtk::MessageDialog::builder()
                        .transient_for(&window)
                        .modal(true)
                        .destroy_with_parent(true)
                        .text(title)
                        .secondary_text(detail)
                        .build();
                    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                    let accept = dialog.add_button(button, gtk::ResponseType::Accept);
                    if matches!(action, Action::RemoveProfile(..)) {
                        accept.add_css_class("destructive-action");
                    }
                    dialog_actions(&dialog, gtk::ResponseType::Cancel);
                    let events = events.clone();
                    dialog.connect_response(move |dialog, response| {
                        if response == gtk::ResponseType::Accept {
                            let action = command.clone();
                            if matches!(action, Action::Service(_, "update")) {
                                send(&events, action);
                            } else {
                                dispatch(action, &events);
                            }
                        }
                        dialog.close();
                    });
                    setup.set(Some(dialog.upcast_ref()));
                    dialog.present();
                }
                Event::Action(
                    action @ (Action::Add
                    | Action::Preferences
                    | Action::Defaults
                    | Action::Setup(_)
                    | Action::Mount(_)
                    | Action::Service(_, "install")),
                ) => {
                    window.present();
                    if let Some(dialog) = setup.upgrade() {
                        dialog.present();
                        continue;
                    }
                    if matches!(action, Action::Preferences) {
                        setup.set(Some(&settings(
                            &window,
                            &current,
                            &events,
                            initializing.clone(),
                        )));
                        continue;
                    }
                    // The mount may have changed while Settings was open.
                    if let Action::Setup(name) = &action
                        && !current.profiles.iter().any(|p| {
                            p.name == *name
                                && tray::profile_actions(p, &current)
                                    .iter()
                                    .any(|(_, _, candidate)| candidate == &action)
                        })
                    {
                        let _ = events.try_send(Event::Error(
                            "Profile status changed. Reopen Settings to see the available options."
                                .into(),
                        ));
                        continue;
                    }
                    let new_profile = match &action {
                        Action::Add | Action::Defaults => true,
                        Action::Setup(name) => !current
                            .profiles
                            .iter()
                            .any(|p| p.name == *name && p.configured),
                        _ => false,
                    };
                    let defaults = if new_profile {
                        let prefs = match Preferences::current().await {
                            Ok(prefs) => prefs,
                            Err(e) => {
                                let _ = events.try_send(Event::Error(format!("{e:#}")));
                                continue;
                            }
                        };
                        if matches!(action, Action::Defaults) {
                            setup.set(Some(&prefs.open(&window)));
                            continue;
                        }
                        Some(prefs.defaults())
                    } else {
                        None
                    };
                    setup.set(Some(&wizard::open(
                        &window,
                        action,
                        &current,
                        events.clone(),
                        defaults,
                        stopping.clone(),
                    )));
                }
                Event::QuitForUpdate
                    if current.starting()
                        || !stopping.borrow().is_empty()
                        || setup.upgrade().is_some()
                        || gtk::Window::list_toplevels()
                            .iter()
                            .any(|w| w.is_visible() && w != window.upcast_ref::<gtk::Window>()) =>
                {
                    continue;
                }
                Event::QuitForUpdate | Event::Action(Action::Quit) => {
                    if let Some(dialog) = setup.upgrade() {
                        dialog.present();
                        continue;
                    }
                    if let Some(tray) = &handle {
                        // Drain the menu callback before closing its D-Bus connection.
                        // Otherwise some hosts see NoReply on the final click.
                        tray.update(|_| ());
                        tray.shutdown().wait();
                    }
                    app.quit();
                    break;
                }
                Event::Action(action) => dispatch(action, &events),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn settings_routes_mounted_and_stopped_profiles_to_one_editor() {
        fn buttons(widget: &gtk::Widget, found: &mut Vec<Button>) {
            if let Some(button) = widget.downcast_ref::<Button>() {
                found.push(button.clone());
            }
            let mut child = widget.first_child();
            while let Some(item) = child {
                buttons(&item, found);
                child = item.next_sibling();
            }
        }
        let parent = gtk::ApplicationWindow::builder().build();
        let (tx, rx) = async_channel::unbounded();
        let mut state = Snapshot::default();
        for name in ["mounted", "stopped"] {
            state.profiles.push(Profile {
                name: Some(name.into()),
                configured: true,
                kind: "OneDrive",
                live: (name == "mounted").then(Default::default),
                ..Default::default()
            });
        }
        let dialog = settings(&parent, &state, &tx, None);
        let mut items = vec![];
        buttons(dialog.upcast_ref(), &mut items);
        let find = |text: &str| {
            items
                .iter()
                .filter(|b| b.label().as_deref() == Some(text))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(find("Storage settings…").is_empty());
        assert_eq!(find("Defaults for new profiles…").len(), 1);
        assert_eq!(find("Add profile…").len(), 1);
        assert_eq!(find("Remove profile…").len(), 2);
        let configure = find("Configure profile…");
        assert_eq!(configure.len(), 2);
        configure[0].emit_clicked();
        assert!(
            matches!(rx.try_recv(), Ok(Event::Action(Action::Setup(Some(name)))) if name == "mounted")
        );
        assert!(!dialog.is_visible());
        parent.destroy();
    }
}
