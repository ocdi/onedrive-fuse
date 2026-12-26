//! Short-lived helper launched by Files. The selection comes from stdin;
//! the mount owns all authentication and permission changes.
use crate::{
    sharing::{self, Access, Grant, Permission, Reply, Request},
    window::{dialog_actions, label, padded},
};
use anyhow::{Result, ensure};
use gtk::{
    Orientation::{Horizontal, Vertical},
    ResponseType, gio, glib,
    prelude::*,
};
use std::io::Read;

fn text(value: &str, style: &str) -> gtk::Label {
    let line = label(value, style);
    line.set_wrap(true);
    line.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    line.set_max_width_chars(64);
    line.set_hexpand(true);
    line
}

fn row(description: &str, link: Option<String>) -> gtk::Box {
    let line = gtk::Box::new(Horizontal, 12);
    let title = text(description, "body");
    title.set_selectable(true);
    line.append(&title);
    if let Some(url) = link {
        let copy = gtk::Button::with_label("Copy link");
        copy.set_valign(gtk::Align::Center);
        copy.connect_clicked(move |button| {
            button.clipboard().set_text(&url);
            button.set_label("Copied");
        });
        line.append(&copy);
    }
    line
}

async fn exchange(device: &str, request: Request) -> Reply {
    let device = device.to_owned();
    let adding = matches!(request, Request::Add { .. });
    gio::spawn_blocking(move || sharing::send(&device, None, &request))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            Reply::Failed(
                if adding {
                    "Could not confirm the change. Check access again before retrying."
                } else {
                    "Cannot reach sharing on this mount. Check the service and client version."
                }
                .into(),
            )
        })
}

struct Form {
    audience: gtk::ComboBoxText,
    emails: gtk::Entry,
    edit: gtk::CheckButton,
    notify: gtk::CheckButton,
    message: gtk::Entry,
}

impl Form {
    fn new(body: &gtk::Box, work: bool) -> Self {
        body.append(&text("Add access", "heading"));
        let audience = gtk::ComboBoxText::new();
        audience.append(Some("invite"), "Specific people");
        if work {
            audience.append(
                Some("organization"),
                "Anyone in my organization with the link",
            );
        }
        audience.append(Some("anyone"), "Anyone with the link · no sign-in");
        audience.set_active(Some(0));
        body.append(&audience);
        let fields = gtk::Box::new(Vertical, 6);
        let emails = gtk::Entry::builder()
            .placeholder_text("Email addresses, separated by commas")
            .build();
        fields.append(&emails);
        let notify = gtk::CheckButton::with_label("Send email invitation");
        notify.set_active(true);
        fields.append(&notify);
        let message = gtk::Entry::builder()
            .placeholder_text("Optional message")
            .max_length(500)
            .build();
        notify
            .bind_property("active", &message, "sensitive")
            .sync_create()
            .build();
        fields.append(&message);
        body.append(&fields);
        audience.connect_changed(move |combo| {
            fields.set_visible(combo.active_id().as_deref() == Some("invite"))
        });
        let edit = gtk::CheckButton::with_label("Allow editing");
        body.append(&edit);
        Self {
            audience,
            emails,
            edit,
            notify,
            message,
        }
    }

    fn grant(&self) -> Grant {
        let edit = self.edit.is_active();
        match self.audience.active_id().as_deref() {
            Some(scope @ ("anyone" | "organization")) => Grant::Link {
                organization: scope == "organization",
                edit,
            },
            _ => Grant::Invite {
                emails: self
                    .emails
                    .text()
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .collect(),
                edit,
                notify: self.notify.is_active(),
                message: if self.notify.is_active() {
                    self.message.text().into()
                } else {
                    String::new()
                },
            },
        }
    }
}

async fn confirm(parent: &gtk::Dialog, description: &str) -> bool {
    let dialog = gtk::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .title("Confirm sharing")
        .text("Confirm sharing")
        .secondary_text(description)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Grant access", ResponseType::Accept);
    dialog_actions(&dialog, ResponseType::Cancel);
    let yes = dialog.run_future().await == ResponseType::Accept;
    dialog.close();
    yes
}

async fn run(device: String, path: String) {
    let dialog = gtk::Dialog::builder()
        .title("Share · OneDrive")
        .default_width(520)
        .build();
    dialog.add_button("Close", ResponseType::Close);
    dialog.add_button("Refresh", ResponseType::Apply);
    let review = dialog.add_button("Review…", ResponseType::Accept);
    dialog.connect_response(|dialog, response| {
        if response == ResponseType::Close {
            dialog.set_visible(false);
        }
    });
    dialog_actions(&dialog, ResponseType::Close);
    let body = padded(Vertical, 10, 20);
    dialog.content_area().append(&body);
    let mut result: Option<(String, Option<String>)> = None;
    'refresh: loop {
        while let Some(child) = body.first_child() {
            body.remove(&child);
        }
        body.append(&text(&format!("{path:?}"), "title-4"));
        if let Some((message, url)) = result.take() {
            body.append(&row(&message, url));
        }
        review.set_visible(false);
        let status = text("Checking access…", "dim-label");
        body.append(&status);
        dialog.set_response_sensitive(ResponseType::Apply, false);
        dialog.present();
        let reply = exchange(&device, Request::Inspect(path.clone())).await;
        if !dialog.is_visible() {
            break;
        }
        dialog.set_response_sensitive(ResponseType::Apply, true);
        let Reply::Access(Access {
            permissions,
            ticket,
            folder,
            work,
        }) = reply
        else {
            if let Reply::Failed(msg) = reply {
                status.set_text(&msg);
            }
            if dialog.run_future().await == ResponseType::Apply {
                continue;
            }
            break;
        };
        status.set_text("Microsoft may show only some permissions or omit inheritance details.");
        body.append(&text("People and links", "heading"));
        let list = gtk::Box::new(Vertical, 8);
        if permissions.is_empty() {
            list.append(&text("No visible permissions.", "dim-label"));
        }
        for Permission { description, link } in permissions {
            list.append(&row(&description, link));
        }
        body.append(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .propagate_natural_height(true)
                .max_content_height(200)
                .child(&list)
                .build(),
        );
        let Some(ticket) = ticket else {
            body.append(&text(
                "Read-only mount. A writable mount is required to grant access.",
                "dim-label",
            ));
            if dialog.run_future().await == ResponseType::Apply {
                continue;
            }
            break;
        };
        let form = Form::new(&body, work);
        let feedback = text(
            "View access by default. Review the audience before granting access.",
            "dim-label",
        );
        body.append(&feedback);
        review.set_visible(true);
        loop {
            match dialog.run_future().await {
                ResponseType::Apply => continue 'refresh,
                ResponseType::Accept => {}
                _ => break 'refresh,
            }
            let grant = form.grant();
            if let Err(e) = grant.validate(work) {
                feedback.set_text(&e.to_string());
                continue;
            }
            if !confirm(&dialog, &grant.confirmation(&path, folder)).await {
                continue;
            }
            feedback.set_text("Updating access…");
            dialog.set_sensitive(false);
            let reply = exchange(&device, Request::Add { ticket, grant }).await;
            dialog.set_sensitive(true);
            if !dialog.is_visible() {
                break 'refresh;
            }
            result = Some(match reply {
                Reply::Link { url, created } => (
                    if created {
                        "Link created."
                    } else {
                        "Existing link returned."
                    }.into(),
                    Some(url),
                ),
                Reply::Invited => ("Access granted.".into(), None),
                Reply::Partial => (
                    "Some invitations or notifications failed. Check access before retrying.".into(),
                    None,
                ),
                Reply::Failed(message)=>(message,None),
                _ => (
                    "Could not confirm the change. Check access and sharing policy before retrying.".into(),
                    None,
                ),
            });
            continue 'refresh;
        }
    }
    dialog.close();
}

pub fn selection() -> Result<()> {
    let (device, paths): (String, Vec<String>) =
        serde_json::from_reader(std::io::stdin().take(32769))?;
    ensure!(
        paths.len() == 1 && paths[0].starts_with('/'),
        "Select one item"
    );
    glib::set_application_name("OneDrive");
    gtk::init()?;
    glib::MainContext::default().block_on(run(device, paths.into_iter().next().unwrap()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixListener},
        },
        time::{Duration, Instant},
    };

    async fn wait_for<T>(mut get: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = get() {
                return value;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(10)).await;
        }
    }

    fn window(title: &str) -> Option<gtk::Dialog> {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
            .find(|d| d.is_visible() && d.title().as_deref() == Some(title))
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn sharing_requires_review_and_confirmation_then_reloads() {
        let device = format!("888:{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(format!(
            "onedrive-fuse.share.v1.{}.{device}",
            rustix::process::getuid().as_raw()
        ))
        .unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let server = std::thread::spawn(move || {
            for n in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request: Request = serde_json::from_reader(&mut stream).unwrap();
                let reply = if n == 1 {
                    assert!(
                        matches!(request,Request::Add{ticket,grant:Grant::Link{edit:false,organization:true}} if ticket=="one")
                    );
                    Reply::Link {
                        url: "https://tenant.sharepoint.com/example".into(),
                        created: true,
                    }
                } else {
                    assert!(matches!(request,Request::Inspect(path) if path=="/docs"));
                    Reply::Access(Access {
                        permissions: vec![Permission {
                            description: "Sam · read".into(),
                            link: None,
                        }],
                        folder: true,
                        work: true,
                        ticket: (n == 0).then(|| "one".into()),
                    })
                };
                serde_json::to_writer(stream, &reply).unwrap();
            }
        });
        let task = glib::spawn_future_local(run(device, "/docs".into()));
        let dialog = wait_for(|| {
            window("Share · OneDrive").filter(|d| {
                d.widget_for_response(ResponseType::Accept)
                    .unwrap()
                    .is_visible()
            })
        })
        .await;
        let body = dialog.content_area().first_child().unwrap();
        let audience = body
            .observe_children()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|w| w.downcast::<gtk::ComboBoxText>().ok())
            .unwrap();
        assert_eq!(audience.active_id().as_deref(), Some("invite"));
        assert!(audience.set_active_id(Some("organization")));
        for response in [ResponseType::Cancel, ResponseType::Accept] {
            dialog.response(ResponseType::Accept);
            let prompt = wait_for(|| window("Confirm sharing")).await;
            assert_eq!(
                prompt.default_widget(),
                prompt.widget_for_response(ResponseType::Cancel)
            );
            prompt.response(response);
            wait_for(|| (!prompt.is_visible()).then_some(())).await;
        }
        wait_for(|| {
            (!dialog
                .widget_for_response(ResponseType::Accept)
                .unwrap()
                .is_visible()
                && dialog
                    .widget_for_response(ResponseType::Apply)
                    .unwrap()
                    .is_sensitive())
            .then_some(())
        })
        .await;
        dialog.response(ResponseType::Close);
        task.await.unwrap();
        server.join().unwrap();
    }
}
