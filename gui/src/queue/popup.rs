//! A single, passive window for the oldest full download across live profiles.
use super::{Action, Event, Sender, Snapshot, Transfer, bytes, label, padded, transfers};
use crate::{preferences::Preferences, profiles::Status};
use gtk::{Orientation, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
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

fn oldest(sources: &[Source]) -> Option<(Profile, Transfer)> {
    sources
        .iter()
        .filter_map(|(name, dir)| {
            let transfer = transfers(dir)
                .ok()?
                .into_iter()
                .filter(eligible)
                .max_by_key(|t| t.full_download_ms)?;
            Some((name.clone(), transfer))
        })
        .max_by_key(|(_, t)| t.full_download_ms)
}

pub struct Popup {
    window: gtk::Window,
    filename: gtk::Label,
    progress: gtk::ProgressBar,
    sizes: gtk::Label,
    target: Rc<RefCell<Profile>>,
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
            .default_width(340)
            .child(&body)
            .build();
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
        top.append(&filename);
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
        let target = Rc::new(RefCell::new(None));
        let profile = target.clone();
        let events = events.clone();
        status.connect_clicked(move |_| {
            let _ = events.try_send(Event::Action(Action::ProfileStatus(
                profile.borrow().clone(),
            )));
        });
        footer.append(&status);
        body.append(&footer);
        let popup = Rc::new(Self {
            window,
            filename,
            progress,
            sizes,
            target,
            enabled: Cell::new(false),
            sources: RefCell::default(),
        });
        let weak = Rc::downgrade(&popup);
        glib::spawn_future_local(async move {
            while let Some(popup) = weak.upgrade() {
                let sources = popup.sources.borrow().clone();
                if popup.enabled.get() && !sources.is_empty() {
                    let query = sources.clone();
                    let next = gio::spawn_blocking(move || oldest(&query))
                        .await
                        .ok()
                        .flatten();
                    if popup.enabled.get() && *popup.sources.borrow() == sources {
                        popup.show(next);
                    }
                }
                drop(popup);
                glib::timeout_future(Duration::from_millis(400)).await;
            }
        });
        popup
    }

    pub fn enable(&self, enabled: bool) {
        self.enabled.set(enabled);
        if !enabled {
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
            self.show(None);
            self.sources.replace(sources);
        }
    }

    fn show(&self, next: Option<(Profile, Transfer)>) {
        let Some((profile, t)) = next else {
            self.window.set_visible(false);
            self.filename.set_text("");
            return;
        };
        self.target.replace(profile);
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
    async fn follows_download_and_opens_its_profile() {
        let tmp = tempfile::tempdir().unwrap();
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
        popup
            .sources
            .replace(vec![(Some("work".into()), tmp.path().into())]);
        popup.enable(true);
        glib::future_with_timeout(Duration::from_secs(5), async {
            for fraction in [0.25, 0.5] {
                while popup.progress.fraction() != fraction {
                    glib::timeout_future(Duration::from_millis(10)).await;
                }
                assert!(popup.window.is_visible());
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
        popup.show(Some((None, row())));
        popup.enable(false);
        assert!(!popup.window.is_visible());
        popup.window.destroy();
    }
}
