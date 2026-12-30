//! Service shutdown can outlive the mountpoint. Capture its ID before
//! calling systemctl, and keep checking it until the command completes.
use crate::window::{dialog_actions, label, padded};
use crate::{Action, Event, Sender, commands, profiles};
use gtk::{Dialog, Orientation, ResponseType, gio, glib, prelude::*};
use std::path::PathBuf;
use std::time::Duration;

#[path = "../../src/shutdown/holders.rs"]
mod holders;
use holders::Holder;
pub(crate) use holders::mount_id;

// None keeps service commands blocked while setup owns the stopped profile.
pub type Registry =
    std::rc::Rc<std::cell::RefCell<std::collections::HashMap<Option<String>, Option<Dialog>>>>;

pub fn start(
    parent: &gtk::ApplicationWindow,
    name: Option<String>,
    mount: Option<PathBuf>,
    verb: &'static str,
    events: Sender,
) -> Dialog {
    let progress = Progress::new(parent, name.as_deref().unwrap_or("Default"), verb);
    let dialog = progress.dialog.clone();
    glib::spawn_future_local(async move {
        // Never open the mount itself, or fall back to scanning the parent
        // filesystem when a profile's mountpoint is no longer present.
        let id = gio::spawn_blocking(move || {
            let path = mount?;
            profiles::mounts()
                .into_iter()
                .find_map(|(id, folder)| (path == folder).then_some(id))
        })
        .await
        .unwrap_or_default();
        let action = Action::Service(name.clone(), verb);
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(commands::run(action));
        });
        let result = progress.wait(id, rx).await;
        let _ = events.try_send(Event::ServiceFinished(name));
        if let Err(e) = result {
            let _ = events.try_send(Event::Error(format!("{e:#}")));
        }
    });
    dialog
}

pub(crate) struct Progress {
    pub(crate) dialog: Dialog,
    status: gtk::Label,
    list: gtk::Box,
    scroll: gtk::ScrolledWindow,
}

impl Progress {
    pub(crate) fn new(parent: &impl IsA<gtk::Window>, profile: &str, verb: &str) -> Self {
        let dialog = Dialog::builder()
            .title("OneDrive")
            .transient_for(parent)
            .destroy_with_parent(true)
            .hide_on_close(true)
            .default_width(470)
            .build();
        let body = padded(Orientation::Vertical, 12, 20);
        let row = gtk::Box::new(Orientation::Horizontal, 10);
        row.append(&gtk::Spinner::builder().spinning(true).build());
        let operation = match verb {
            "restart" => "Restarting",
            "update" => "Updating",
            _ => "Stopping",
        };
        let heading = label(&format!("{operation} service · {profile}"), "title-3");
        heading.set_wrap(true);
        heading.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        row.append(&heading);
        body.append(&row);
        let status = label("Waiting for the service…", "body");
        status.set_wrap(true);
        body.append(&status);
        let list = gtk::Box::new(Orientation::Vertical, 10);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(280)
            .child(&list)
            .visible(false)
            .build();
        body.append(&scroll);
        dialog.content_area().append(&body);
        let hide = dialog.add_button("Hide", ResponseType::Close);
        gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&hide));
        dialog_actions(&dialog, ResponseType::Close);
        dialog.connect_response(|d, _| d.hide());
        Self {
            dialog,
            status,
            list,
            scroll,
        }
    }

    pub(crate) async fn wait(
        &self,
        id: Option<u64>,
        done: async_channel::Receiver<anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        // Avoid flashing a window for fast stops. Only present once so a
        // user can hide the list without interrupting the service command.
        let mut delay = Duration::from_millis(600);
        let mut previous = None;
        loop {
            if let Ok(result) = glib::future_with_timeout(delay, done.recv()).await {
                return result.map_err(|_| anyhow::anyhow!("Service command interrupted."))?;
            }
            let current = gio::spawn_blocking(move || holders::scan(id?).ok())
                .await
                .unwrap_or_default();
            if done.is_closed() {
                continue;
            }
            if previous.as_ref() != Some(&current) {
                self.update(current.as_deref());
                if previous.is_none() {
                    self.dialog.present();
                }
                previous = Some(current);
            }
            delay = Duration::from_secs(2);
        }
    }

    pub(crate) fn close(self) {
        self.dialog.destroy();
    }

    fn update(&self, holders: Option<&[Holder]>) {
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        self.status.set_text(match holders {
            None => "Waiting for the service. Process details are unavailable. Close open files and leave mounted folders.",
            Some([]) => "No open files or working directories detected. Waiting for the service…",
            Some(_) => "These processes are using the mount. The list updates automatically.",
        });
        self.scroll
            .set_visible(holders.is_some_and(|h| !h.is_empty()));
        for holder in holders.unwrap_or_default() {
            let name: String = holder.name.chars().flat_map(char::escape_debug).collect();
            let name = if name.is_empty() { "Process" } else { &name };
            let mut title = format!("{name}  ·  PID {}", holder.pid);
            if let Some(pts) = holder.terminal {
                title.push_str(&format!("  ·  pts/{pts}"));
            }
            let row = gtk::Box::new(Orientation::Vertical, 2);
            let title = label(&title, "heading");
            title.set_selectable(true);
            title.set_focusable(false);
            title.set_wrap(true);
            title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            row.append(&title);
            let hint = match (holder.cwd, holder.open) {
                (true, true) => {
                    "Working directory and open files. Leave the folder (cd ~) and close open files or tabs."
                }
                (true, false) => "Working directory. Leave the folder or run cd ~ in that shell.",
                _ => "Open file or directory. Close the file or folder tab.",
            };
            let hint = label(hint, "body");
            hint.set_wrap(true);
            row.append(&hint);
            self.list.append(&row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn show_holders_and_clear_stale_rows() {
        let parent = gtk::Window::new();
        let progress = Progress::new(&parent, "demo", "stop");
        let (tx, rx) = async_channel::bounded(1);
        tx.try_send(Err(anyhow::anyhow!("test failure"))).unwrap();
        assert_eq!(
            progress.wait(None, rx).await.unwrap_err().to_string(),
            "test failure"
        );
        assert!(!progress.dialog.is_visible());

        let (tx, rx) = async_channel::bounded(1);
        progress.dialog.connect_map(move |_| {
            let _ = tx.try_send(Ok(()));
        });
        glib::future_with_timeout(Duration::from_secs(5), progress.wait(None, rx))
            .await
            .unwrap()
            .unwrap();
        assert!(progress.status.text().contains("unavailable"));
        assert!(!progress.scroll.is_visible());

        let holders = [
            Holder {
                name: "shell\n<test>".into(),
                pid: 123,
                terminal: Some(7),
                cwd: true,
                open: false,
            },
            Holder {
                name: "editor".into(),
                pid: 456,
                terminal: None,
                cwd: false,
                open: true,
            },
        ];
        progress.update(Some(&holders));
        assert!(progress.scroll.is_visible());
        let first = progress.list.first_child().unwrap();
        let title = first.first_child().and_downcast::<gtk::Label>().unwrap();
        assert_eq!(title.text(), r"shell\n<test>  ·  PID 123  ·  pts/7");
        let hint = first.last_child().and_downcast::<gtk::Label>().unwrap();
        assert!(hint.text().contains("cd ~"));
        assert!(first.next_sibling().is_some());
        progress.update(Some(&holders[1..]));
        let row = progress.list.first_child().unwrap();
        assert!(row.next_sibling().is_none());
        assert!(
            row.last_child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .text()
                .contains("Close the file")
        );
        progress.dialog.response(ResponseType::Close);
        assert!(!progress.dialog.is_visible());
        progress.update(Some(&[]));
        assert!(progress.list.first_child().is_none());
        assert!(progress.status.text().contains("No open files"));
        assert!(!progress.dialog.is_visible());
        progress.dialog.destroy();
        parent.destroy();
    }
}
