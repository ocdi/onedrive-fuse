use crate::profiles::{Paths, Profile, Snapshot};
use crate::{Action, Event, Sender, commands, icon, preferences::Preferences, tray, wizard};
use gtk::prelude::*;
use gtk::{Align, Box, Button, Label, Orientation, gdk, glib};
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

fn bytes(size: u64) -> String {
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
    heading.append(&label(&p.description(), "body"));
    body.append(&heading);

    let mut details = p.kind.to_string();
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
        body.append(&label(&transfer_totals(p), "caption"));
        delta.set_wrap(true);
        delta.set_tooltip_text(Some("Last successful check for remote changes, in local time. The polling interval adjusts to filesystem activity."));
        body.append(delta);
    }
    if p.incomplete_pins > 0 && p.live.as_ref().is_none_or(|a| a.pin.is_none()) {
        let warning = label(
            &format!(
                "Incomplete offline downloads: {} · Check the sync queue.",
                p.incomplete_pins
            ),
            "warning",
        );
        warning.set_wrap(true);
        body.append(&warning);
    }
    if p.cancelled > 0 {
        let warning = label(
            "Recent deletion cancelled. Check the sync queue for details.",
            "warning",
        );
        warning.set_wrap(true);
        body.append(&warning);
    }
    let actions = tray::profile_actions(p, state);
    if !actions.is_empty() || p.state.is_some() {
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
        if let Some(dir) = p.state.clone() {
            let button = Button::with_label("Sync queue…");
            let profile = p.label().to_owned();
            button.connect_clicked(move |button| {
                if let Some(parent) = button.root().and_downcast::<gtk::Window>() {
                    crate::queue::open(&parent, &profile, &dir);
                }
            });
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
    summary: Label,
    cloud: gtk::Image,
    rows: Box,
    delta_labels: Vec<Label>,
}

impl View {
    fn new(app: &gtk::Application, events: &Sender) -> Self {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("OneDrive")
            .default_width(500)
            .default_height(540)
            .build();
        let bar = gtk::HeaderBar::new();
        let refresh = Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh activity"));
        on_click(&refresh, events, Action::Refresh);
        bar.pack_start(&refresh);
        let settings = Button::from_icon_name("preferences-system-symbolic");
        settings.set_tooltip_text(Some("General settings"));
        on_click(&settings, events, Action::Preferences);
        bar.pack_end(&settings);
        window.set_titlebar(Some(&bar));
        let body = Box::new(Orientation::Vertical, 0);
        window.set_child(Some(&body));
        let top = padded(Orientation::Horizontal, 16, 20);
        let cloud = gtk::Image::new();
        cloud.set_pixel_size(52);
        top.append(&cloud);
        let title = Box::new(Orientation::Vertical, 4);
        title.set_valign(Align::Center);
        title.append(&label("Activity", "title-1"));
        let summary = label("Checking profiles…", "dim-label");
        title.append(&summary);
        top.append(&title);
        body.append(&top);
        let rows = padded(Orientation::Vertical, 10, 20);
        rows.set_margin_top(0);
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
            summary,
            cloud,
            rows,
            delta_labels: Vec::new(),
        }
    }

    fn update_delta(&self, state: &Snapshot) {
        for (label, p) in self.delta_labels.iter().zip(&state.profiles) {
            let Some(a) = &p.live else { continue };
            let caption = [
                a.pin.as_ref().map(|p| p.caption.as_str()),
                a.delta.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
            label.set_visible(!caption.is_empty());
            label.set_text(&caption);
        }
    }

    fn render(&mut self, state: &Snapshot, events: &Sender) {
        // Most of the time only the panel icon is visible. Defer widget creation
        // until the activity window is mapped, including after a second launch.
        if !self.window.is_mapped() {
            return;
        }
        self.summary.set_text(&state.summary());
        let image = icon::cloud(state.status(), 104);
        self.cloud.set_paintable(Some(&gdk::MemoryTexture::new(
            image.width,
            image.height,
            gdk::MemoryFormat::A8r8g8b8,
            &glib::Bytes::from_owned(image.data),
            (image.width * 4) as usize,
        )));
        while let Some(row) = self.rows.first_child() {
            self.rows.remove(&row);
        }
        self.delta_labels.clear();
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

pub fn run(app: &gtk::Application, show: bool) {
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
        // Keep listening when the panel starts late. watcher_offline still
        // opens Activity on desktops without a tray.
        .assume_sni_available(true)
        .spawn()
        .map_err(|err| eprintln!("Tray unavailable: {err}"))
        .ok();
    window.set_hide_on_close(handle.is_some());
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
        let mut stopping = std::collections::HashMap::<Option<String>, gtk::Dialog>::new();
        let review = glib::WeakRef::<gtk::Dialog>::new();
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
                Event::Update(mut state) => {
                    for profile in state.track_starts(&current, Instant::now()) {
                        let _ = events.try_send(Event::Error(format!(
                            "{profile} hasn’t mounted after 30 seconds. Check the service status and sign-in. The service may still be starting."
                        )));
                    }
                    for profile in &mut state.profiles {
                        profile.stopping = stopping.contains_key(&profile.name);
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
                    crate::conflicts::notify(&app, &current, &state);
                    crate::auth::notify(&app, &current, &state);
                    crate::queue::notify(&app, &current, &state);
                    current = state;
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
                    if !available {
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
                        .text("OneDrive")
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
                    if let Some(dialog) = stopping.remove(&name) {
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
                    if let Some(dialog) = stopping.get(&name) {
                        dialog.present();
                    }
                }
                Event::Action(Action::Service(name, _)) if stopping.contains_key(&name) => {
                    stopping[&name].present();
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
                Event::Action(Action::Service(name, verb @ ("stop" | "restart"))) => {
                    let mount = current
                        .profiles
                        .iter()
                        .find(|p| p.name == name)
                        .and_then(|p| p.mount.clone());
                    let dialog =
                        crate::stopping::start(&window, name.clone(), mount, verb, events.clone());
                    stopping.insert(name, dialog);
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
                Event::Action(Action::Conflicts(name)) => {
                    window.present();
                    if let Some(dialog) = review.upgrade() {
                        dialog.present();
                    } else if let Some(profile) = current.profiles.iter().find(|p| p.name == name) {
                        review.set(Some(&crate::conflicts::open(
                            &window,
                            profile,
                            events.clone(),
                        )));
                    }
                }
                Event::Action(Action::Service(name, "uninstall")) => {
                    window.present();
                    if let Some(dialog) = setup.upgrade() {
                        dialog.present();
                        continue;
                    }
                    let dialog = gtk::MessageDialog::builder()
                        .transient_for(&window)
                        .modal(true)
                        .destroy_with_parent(true)
                        .text(format!("Disable login startup for {}?", name.as_deref().unwrap_or("Default")))
                        .secondary_text("This removes the profile’s systemd user service. Your profile, saved sign-in, cached files and pending edits will stay on this computer.")
                        .build();
                    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                    dialog.add_button("Disable startup", gtk::ResponseType::Accept);
                    dialog_actions(&dialog, gtk::ResponseType::Cancel);
                    let events = events.clone();
                    dialog.connect_response(move |dialog, response| {
                        if response == gtk::ResponseType::Accept {
                            dispatch(Action::Service(name.clone(), "uninstall"), &events);
                        }
                        dialog.close();
                    });
                    setup.set(Some(dialog.upcast_ref()));
                    dialog.present();
                }
                Event::Action(
                    action @ (Action::Add
                    | Action::Preferences
                    | Action::Setup(_)
                    | Action::Mount(_)
                    | Action::Service(_, "install")),
                ) => {
                    window.present();
                    if let Some(dialog) = setup.upgrade() {
                        dialog.present();
                        continue;
                    }
                    let new_profile = match &action {
                        Action::Add | Action::Preferences => true,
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
                        if matches!(action, Action::Preferences) {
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
                    )));
                }
                Event::QuitForUpdate
                    if current.starting()
                        || !stopping.is_empty()
                        || setup.upgrade().is_some()
                        || review.upgrade().is_some()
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
