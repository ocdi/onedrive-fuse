use crate::profiles::{Paths, Profile, Snapshot, valid_name};
use crate::{Action, Event, Sender, commands, icon, tray};
use gtk::prelude::*;
use gtk::{Align, Box, Button, Label, Orientation, ResponseType, gdk, glib};
use ksni::blocking::TrayMethods;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn send(events: &Sender, action: Action) {
    let _ = events.try_send(Event::Action(action));
}

fn on_click(button: &Button, events: &Sender, action: Action) {
    let events = events.clone();
    button.connect_clicked(move |_| send(&events, action.clone()));
}

fn padded(direction: Orientation, gap: i32, padding: i32) -> Box {
    let container = Box::new(direction, gap);
    container.set_margin_start(padding);
    container.set_margin_end(padding);
    container.set_margin_top(padding);
    container.set_margin_bottom(padding);
    container
}

fn label(text: &str, class: &str) -> Label {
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

fn profile_row(p: &Profile, state: &Snapshot, events: &Sender) -> gtk::Frame {
    let card = gtk::Frame::new(None);
    let body = padded(Orientation::Vertical, 6, 14);
    card.set_child(Some(&body));
    let heading = Box::new(Orientation::Horizontal, 8);
    let name = label(p.label(), "heading");
    name.set_hexpand(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_tooltip_text(Some(p.label()));
    heading.append(&name);
    heading.append(&gtk::Image::from_icon_name(p.status().symbol()));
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
    if let Some(live) = &p.live {
        body.append(&label(
            &format!(
                "↑ {} sent    ↓ {} received    ·    {} unsynced",
                bytes(live.sent),
                bytes(live.received),
                p.unsynced
            ),
            "caption",
        ));
    }
    let actions = tray::profile_actions(p, state);
    if !actions.is_empty() {
        let controls = Box::new(Orientation::Horizontal, 8);
        controls.set_margin_top(6);
        for (title, _, action) in actions {
            let button = Button::with_label(title);
            on_click(&button, events, action);
            controls.append(&button);
        }
        body.append(&controls);
    }
    card
}

fn add_profile(window: &gtk::ApplicationWindow, state: &Snapshot, events: &Sender) {
    let dialog = gtk::Dialog::builder()
        .title("Add profile")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(410)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    let next = dialog.add_button("Continue in terminal", ResponseType::Accept);
    next.add_css_class("suggested-action");
    dialog.set_default_response(ResponseType::Accept);
    let form = padded(Orientation::Vertical, 10, 20);
    dialog.content_area().append(&form);
    form.append(&label("Profile name", "heading"));
    let name = gtk::Entry::builder()
        .placeholder_text("e.g. work")
        .activates_default(true)
        .build();
    form.append(&name);
    let sharepoint = gtk::CheckButton::with_label("SharePoint document library");
    form.append(&sharepoint);
    let site = gtk::Entry::builder()
        .placeholder_text("https://contoso.sharepoint.com/sites/Team")
        .activates_default(true)
        .visible(false)
        .build();
    form.append(&site);
    sharepoint.bind_property("active", &site, "visible").build();
    let hint = label(
        "Finish sign-in and choose a mount folder in the terminal.",
        "dim-label",
    );
    hint.set_wrap(true);
    form.append(&hint);
    let events = events.clone();
    let names: Vec<_> = state
        .profiles
        .iter()
        .filter_map(|p| p.name.clone())
        .collect();
    dialog.connect_response(move |dialog, response| {
        if response == ResponseType::Accept {
            let profile = name.text().trim().to_string();
            let url = sharepoint
                .is_active()
                .then(|| site.text().trim().to_string());
            if !valid_name(&profile) {
                hint.set_text("Use 1–64 letters (A–Z), digits, underscores or hyphens.");
                return;
            }
            if names.contains(&profile) {
                hint.set_text("That profile already exists. Choose another name.");
                return;
            }
            if url
                .as_ref()
                .is_some_and(|s| !s.starts_with("https://") || s.contains(['?', '#', '@']))
            {
                hint.set_text("Enter the HTTPS site address, without a sharing link or query.");
                return;
            }
            send(&events, Action::Setup(Some(profile), url));
        }
        dialog.close();
    });
    dialog.present();
}

fn confirm_install(window: &gtk::ApplicationWindow, name: Option<&str>) -> gtk::MessageDialog {
    gtk::MessageDialog::builder()
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .text(format!("Install the login service for {}?", name.unwrap_or("Default")))
        .secondary_text("A terminal will open to check sign-in. The service will mount this profile now and each time you log in.")
        .buttons(gtk::ButtonsType::OkCancel)
        .build()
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
        }
    }

    fn render(&self, state: &Snapshot, events: &Sender) {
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
        for p in &state.profiles {
            self.rows.append(&profile_row(p, state, events));
        }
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
    let view = View::new(app, &events);
    let window = view.window.clone();

    let indicator = tray::Indicator {
        snapshot: Snapshot::default(),
        events: events.clone(),
    };
    let handle = indicator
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
        let mut initialized = false;
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Update(state) => {
                    if initialized && state == current {
                        continue;
                    }
                    initialized = true;
                    current = state;
                    if let Some(tray) = &handle {
                        tray.update(|i| i.snapshot = current.clone());
                    }
                    view.render(&current, &events);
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
                    dialog.connect_response(|dialog, _| dialog.close());
                    dialog.present();
                }
                Event::Action(Action::Refresh) => {
                    let _ = wake.try_send(());
                }
                Event::Action(Action::Show) => window.present(),
                Event::Action(Action::Add) => {
                    window.present();
                    add_profile(&window, &current, &events);
                }
                Event::Action(Action::Service(name, "install")) => {
                    window.present();
                    let dialog = confirm_install(&window, name.as_deref());
                    let events = events.clone();
                    dialog.connect_response(move |dialog, response| {
                        if response == ResponseType::Ok {
                            dispatch(Action::Service(name.clone(), "install"), &events);
                        }
                        dialog.close();
                    });
                    dialog.present();
                }
                Event::Action(Action::Quit) => {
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
