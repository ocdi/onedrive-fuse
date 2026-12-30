//! A single, passive window for the oldest full download across live profiles.
use super::{Action, Event, Sender, Snapshot, Transfer, bytes, label, padded, transfers};
use crate::{preferences::Preferences, profiles::Status};
use gtk::{Orientation, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

pub fn append_setting(body: &gtk::Box, events: &Sender) {
    let check = gtk::CheckButton::with_label("Show download progress after two seconds");
    check.set_sensitive(false);
    body.append(&check);
    let events = events.clone();
    glib::spawn_future_local(async move {
        let Ok(prefs) = Preferences::current().await else {
            check.set_tooltip_text(Some("Could not load desktop settings."));
            return;
        };
        check.set_active(prefs.defaults().download_popup);
        check.set_sensitive(true);
        check.connect_toggled(move |check| {
            if !check.is_sensitive() {
                return;
            }
            check.set_sensitive(false);
            let enabled = check.is_active();
            let check = check.clone();
            let events = events.clone();
            glib::spawn_future_local(async move {
                let event = match Preferences::set_download_popup(enabled).await {
                    Ok(()) => Event::DownloadPopup(enabled),
                    Err(e) => {
                        check.set_active(!enabled);
                        Event::Error(e.to_string())
                    }
                };
                let _ = events.try_send(event);
                check.set_sensitive(true);
            });
        });
    });
}

type Profile = Option<String>;
type Source = (Profile, PathBuf);

fn eligible(t: &Transfer) -> bool {
    !t.upload && !t.partial && t.done < t.total && t.full_download_ms.is_some_and(|ms| ms >= 2000)
}

fn cancel_download(dir: &std::path::Path, id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid download ID"
    );
    let mut stream = super::transfer_socket(dir, "cancel-download")?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(id.as_bytes())?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    // A stale ID means the transfer has already ended.
    anyhow::ensure!(reply[0] <= 1, "Invalid cancellation response");
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Download(Profile, String),
    Legacy(Profile, String, i64),
}

fn key(profile: &Profile, t: &Transfer) -> Key {
    match &t.download_id {
        Some(id) => Key::Download(profile.clone(), id.clone()),
        None => Key::Legacy(profile.clone(), t.path.clone(), t.at),
    }
}

pub struct Popup {
    window: gtk::Window,
    filename: gtk::Label,
    progress: gtk::ProgressBar,
    sizes: gtk::Label,
    cancel: gtk::Button,
    current: RefCell<Option<Key>>,
    pressed: RefCell<Option<Key>>,
    active: RefCell<HashMap<Profile, Vec<(Instant, Transfer)>>>,
    dismissed: RefCell<HashSet<Key>>,
    cancelling: RefCell<Option<String>>,
    enabled: Cell<bool>,
    sources: RefCell<Vec<Source>>,
}

impl Popup {
    pub fn new(events: &Sender) -> Rc<Self> {
        let body = padded(Orientation::Vertical, 8, 14);
        // Keep this out of Application::windows() and never request activation.
        let window = gtk::Window::builder()
            .title("OneDrive download")
            .decorated(false)
            .resizable(false)
            .focusable(false)
            .default_width(390)
            .child(&body)
            .build();
        let css = gtk::CssProvider::new();
        css.load_from_data("window.download-popup { border-radius: 16px; border: 1px solid alpha(currentColor, 0.20); background-clip: padding-box; }");
        window.add_css_class("download-popup");
        window
            .style_context()
            .add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        let top = gtk::Box::new(Orientation::Horizontal, 8);
        let icon = crate::icon::cloud(Status::Busy, 56);
        let cloud = gtk::Image::from_paintable(Some(&gtk::gdk::MemoryTexture::new(
            icon.width,
            icon.height,
            gtk::gdk::MemoryFormat::A8r8g8b8,
            &glib::Bytes::from_owned(icon.data),
            (icon.width * 4) as usize,
        )));
        cloud.set_pixel_size(28);
        top.append(&cloud);
        let filename = label("", "heading");
        filename.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        filename.set_single_line_mode(true);
        filename.set_max_width_chars(32);
        filename.set_hexpand(true);
        top.append(&filename);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.set_tooltip_text(Some("Close and keep downloading"));
        close.set_focusable(false);
        close.add_css_class("flat");
        close.add_css_class("circular");
        top.append(&close);
        body.append(&top);
        let progress = gtk::ProgressBar::new();
        body.append(&progress);
        let footer = gtk::Box::new(Orientation::Horizontal, 8);
        let sizes = label("", "dim-label");
        sizes.set_hexpand(true);
        footer.append(&sizes);
        let status = gtk::Button::with_label("Sync status");
        status.add_css_class("flat");
        status.set_focusable(false);
        footer.append(&status);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_focusable(false);
        cancel.set_tooltip_text(Some(
            "Stop this download. The app opening the file may report a read error.",
        ));
        footer.append(&cancel);
        body.append(&footer);
        let popup = Rc::new(Self {
            window,
            filename,
            progress,
            sizes,
            cancel: cancel.clone(),
            current: RefCell::default(),
            pressed: RefCell::default(),
            active: RefCell::default(),
            dismissed: RefCell::default(),
            cancelling: RefCell::default(),
            enabled: Cell::new(false),
            sources: RefCell::default(),
        });
        let tx = events.clone();
        popup.on_click(&status, move |_, key| {
            let (Key::Download(profile, _) | Key::Legacy(profile, ..)) = key;
            let _ = tx.try_send(Event::Action(Action::ProfileStatus(profile)));
        });
        popup.on_click(&close, |popup, _| popup.window.close());
        let weak = Rc::downgrade(&popup);
        popup.window.connect_close_request(move |_| {
            if let Some(popup) = weak.upgrade() {
                if let Some(key) = popup.current.take() {
                    popup.dismissed.borrow_mut().insert(key);
                }
                popup.show(None);
            }
            glib::Propagation::Stop
        });
        let events = events.clone();
        popup.on_click(&cancel, move |popup, key| {
            let Key::Download(profile, id) = key else { return };
            let Some((_, dir)) = popup.sources.borrow().iter()
                .find(|(p, _)| p == &profile).cloned() else { return };
            popup.cancelling.replace(Some(id.clone()));
            popup.cancel.set_sensitive(false);
            popup.cancel.set_label("Cancelling…");
            let events = events.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || cancel_download(&dir, &id)).await;
                if !matches!(result, Ok(Ok(()))) {
                    let _ = events.try_send(Event::Error(
                        "Could not confirm cancellation. Check Sync status and try again if needed.".into(),
                    ));
                }
                popup.cancelling.take();
            });
        });
        let weak = Rc::downgrade(&popup);
        glib::spawn_future_local(async move {
            let pending = Rc::new(RefCell::new(HashSet::new()));
            while let Some(popup) = weak.upgrade() {
                if popup.enabled.get() {
                    for source in popup.sources.borrow().iter().cloned() {
                        if !pending.borrow_mut().insert(source.clone()) {
                            continue;
                        }
                        let pending = pending.clone();
                        let weak = weak.clone();
                        let dir = source.1.clone();
                        glib::spawn_future_local(async move {
                            let result = gio::spawn_blocking(move || {
                                let rows = transfers(&dir);
                                (Instant::now(), rows.ok())
                            })
                            .await;
                            pending.borrow_mut().remove(&source);
                            if let Some(popup) = weak.upgrade()
                                && popup.enabled.get()
                                && popup.sources.borrow().contains(&source)
                            {
                                let (at, rows) = result.unwrap_or_else(|_| (Instant::now(), None));
                                popup.update(source.0, at, rows);
                            }
                        });
                    }
                }
                drop(popup);
                glib::timeout_future(Duration::from_millis(400)).await;
            }
        });
        popup
    }

    fn on_click(self: &Rc<Self>, button: &gtk::Button, action: impl Fn(Rc<Self>, Key) + 'static) {
        let weak = Rc::downgrade(self);
        let press = gtk::GestureClick::new();
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        press.connect_pressed(move |_, _, _, _| {
            if let Some(popup) = weak.upgrade() {
                popup.pressed.replace(popup.current.borrow().clone());
            }
        });
        button.add_controller(press);
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(popup) = weak.upgrade() else { return };
            let Some(current) = popup.current.borrow().clone() else {
                return;
            };
            if popup
                .pressed
                .take()
                .is_none_or(|pressed| pressed == current)
            {
                action(popup, current);
            }
        });
    }

    fn update(&self, profile: Profile, at: Instant, rows: Option<Vec<Transfer>>) {
        let mut active = self.active.borrow_mut();
        let mut dismissed = self.dismissed.borrow_mut();
        if let Some(rows) = rows {
            // Keep the first estimate stable across socket scheduling jitter.
            let starts: HashMap<_, _> = active
                .get(&profile)
                .into_iter()
                .flatten()
                .filter_map(|(start, t)| Some((t.download_id.as_deref()?, *start)))
                .collect();
            let entries: Vec<_> = rows
                .into_iter()
                .filter(eligible)
                .filter_map(|t| {
                    let start = t
                        .download_id
                        .as_deref()
                        .and_then(|id| starts.get(id).copied())
                        .or_else(|| at.checked_sub(Duration::from_millis(t.full_download_ms?)))?;
                    Some((start, t))
                })
                .collect();
            dismissed.retain(|k| {
                let (Key::Download(p, _) | Key::Legacy(p, ..)) = k;
                p != &profile || entries.iter().any(|(_, t)| &key(p, t) == k)
            });
            active.insert(profile, entries);
        } else {
            // A transient socket failure doesn't mean a dismissed transfer ended.
            active.remove(&profile);
        }
        let next = active
            .iter()
            .flat_map(|(p, rows)| rows.iter().map(move |(start, t)| (p, start, t)))
            .filter(|(p, _, t)| !dismissed.contains(&key(p, t)))
            .min_by_key(|(_, start, _)| *start)
            .map(|(p, _, t)| (p.clone(), t));
        drop(dismissed);
        self.show(next);
    }

    pub fn enable(&self, enabled: bool) {
        self.enabled.set(enabled);
        if !enabled {
            self.active.borrow_mut().clear();
            self.show(None);
        }
    }

    pub fn profiles(&self, state: &Snapshot) {
        let sources: Vec<_> = state
            .profiles
            .iter()
            .filter(|p| p.live.is_some())
            .filter_map(|p| Some((p.name.clone(), p.state.clone()?)))
            .collect();
        if *self.sources.borrow() != sources {
            self.active.borrow_mut().clear();
            self.show(None);
            self.sources.replace(sources);
        }
    }

    fn show(&self, next: Option<(Profile, &Transfer)>) {
        let Some((profile, t)) = next else {
            self.current.take();
            self.window.set_visible(false);
            self.filename.set_text("");
            return;
        };
        self.current.replace(Some(key(&profile, t)));
        let cancelling =
            t.cancelling || (t.download_id.is_some() && *self.cancelling.borrow() == t.download_id);
        self.cancel.set_visible(t.download_id.is_some());
        self.cancel.set_sensitive(!cancelling);
        self.cancel.set_label(if cancelling {
            "Cancelling…"
        } else {
            "Cancel"
        });
        self.filename.set_text(&super::display(
            t.path.rsplit('/').next().unwrap_or_default(),
        ));
        let fraction = t.done as f64 / t.total as f64;
        self.progress.set_fraction(fraction);
        self.sizes.set_text(&format!(
            "{}% · {} of {}",
            (fraction * 100.) as u32,
            bytes(t.done),
            bytes(t.total)
        ));
        self.window.set_visible(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixListener};

    fn row() -> Transfer {
        Transfer {
            path: "/private/clip.mp4".into(),
            upload: false,
            at: 1,
            partial: false,
            total: 1024,
            done: 256,
            full_download_ms: Some(2000),
            download_id: Some("a".repeat(32)),
            cancelling: false,
        }
    }

    #[test]
    fn only_slow_unfinished_full_downloads() {
        assert!(eligible(&row()));
        assert!(!eligible(&Transfer {
            full_download_ms: Some(1999),
            ..row()
        }));
        assert!(!eligible(&Transfer {
            upload: true,
            ..row()
        }));
        assert!(!eligible(&Transfer {
            partial: true,
            ..row()
        }));
        assert!(!eligible(&Transfer {
            done: 1024,
            ..row()
        }));
        let legacy = serde_json::from_str::<Transfer>(
            r#"{"path":"x","upload":false,"at":1,"partial":false,"total":100,"done":5}"#,
        )
        .unwrap();
        assert!(!eligible(&legacy));
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn close_suppresses_one_download_and_cancel_targets_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(tmp.path().join("cancel-download.sock")).unwrap();
        let (tx, rx) = async_channel::unbounded();
        let popup = Popup::new(&tx);
        popup.sources.replace(vec![(None, tmp.path().into())]);
        popup.update(None, Instant::now(), Some(vec![row()]));
        let close = popup
            .filename
            .next_sibling()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(close.icon_name().as_deref(), Some("window-close-symbolic"));
        close.emit_clicked();
        popup.update(None, Instant::now(), None);
        popup.update(None, Instant::now(), Some(vec![row()]));
        assert!(!popup.window.is_visible());
        let next = Transfer {
            download_id: Some("b".repeat(32)),
            ..row()
        };
        popup.pressed.replace(Some(key(&None, &row())));
        popup.update(None, Instant::now(), Some(vec![row(), next]));
        assert!(popup.window.is_visible());
        close.emit_clicked();
        assert!(popup.window.is_visible());
        popup.pressed.replace(Some(key(&None, &row())));
        popup.cancel.emit_clicked();
        assert!(popup.cancel.is_sensitive());
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut id = [0; 32];
            client.read_exact(&mut id).unwrap();
            assert_eq!(id, [b'b'; 32]);
            client.write_all(&[1]).unwrap();
        });
        popup.cancel.emit_clicked();
        assert!(!popup.cancel.is_sensitive());
        glib::future_with_timeout(Duration::from_secs(3), async {
            while popup.cancelling.borrow().is_some() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        server.join().unwrap();
        assert!(rx.is_empty());
        popup.window.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn oldest_download_uses_each_profiles_sample_time() {
        let (tx, _) = async_channel::unbounded();
        let popup = Popup::new(&tx);
        let now = Instant::now();
        popup.update(None, now, Some(vec![row()]));
        popup.update(
            Some("work".into()),
            now + Duration::from_secs(1),
            Some(vec![Transfer {
                full_download_ms: Some(2500),
                path: "/later.mp4".into(),
                ..row()
            }]),
        );
        assert_eq!(popup.filename.text(), "clip.mp4");
        popup.update(
            None,
            now + Duration::from_secs(2),
            Some(vec![Transfer {
                full_download_ms: Some(3200),
                ..row()
            }]),
        );
        assert_eq!(popup.filename.text(), "clip.mp4");
        popup.window.destroy();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn follows_download_and_opens_its_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let _stalled = UnixListener::bind(slow.path().join("transfers.sock")).unwrap();
        let listener = UnixListener::bind(tmp.path().join("transfers.sock")).unwrap();
        let server = std::thread::spawn(move || {
            for done in [256, 512] {
                let (mut client, _) = listener.accept().unwrap();
                write!(client, r#"[{{"path":"/private/clip.mp4","upload":false,"at":1,"partial":false,"total":1024,"done":{done},"full_download_ms":2500}}]"#).unwrap();
            }
            listener.accept().unwrap().0.write_all(b"[]").unwrap();
        });
        let (tx, rx) = async_channel::unbounded();
        let popup = Popup::new(&tx);
        popup.sources.replace(vec![
            (None, slow.path().into()),
            (Some("work".into()), tmp.path().into()),
        ]);
        popup.enable(true);
        let started = Instant::now();
        glib::future_with_timeout(Duration::from_secs(5), async {
            for fraction in [0.25, 0.5] {
                while popup.progress.fraction() != fraction {
                    glib::timeout_future(Duration::from_millis(10)).await;
                }
                assert!(popup.window.is_visible());
                assert!(started.elapsed() < Duration::from_secs(1));
                assert!(!popup.window.is_focusable());
                assert_eq!(popup.filename.text(), "clip.mp4");
            }
            assert_eq!(popup.sizes.text(), "50% · 512 B of 1.0 KiB");
            let button = popup.sizes.next_sibling().unwrap().downcast::<gtk::Button>().unwrap();
            button.emit_clicked();
            assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::ProfileStatus(Some(name)))) if name == "work"));
            while popup.window.is_visible() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        server.join().unwrap();
        popup.show(Some((None, &row())));
        popup.enable(false);
        assert!(!popup.window.is_visible());
        popup.window.destroy();
    }
}
