//! Short-lived helper launched by Files. The selection comes from stdin;
//! the mount owns all authentication and permission changes.
use crate::{
    sharing::{self, Access, Grant, Removal, Reply, Request},
    window::{dialog_actions, label, padded},
};
use anyhow::{Result, ensure};
use gtk::{
    Orientation::{Horizontal, Vertical},
    ResponseType, gio, glib,
    prelude::*,
};
use std::{cell::Cell, io::Read, rc::Rc};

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
    let changing = !matches!(request, Request::Inspect(_));
    gio::spawn_blocking(move || sharing::send(&device, None, &request))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            Reply::Failed(
                if changing {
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

async fn confirm(parent: &gtk::Dialog, description: &str, removal: Option<Removal>) -> bool {
    let title = if removal.is_some() {
        "Confirm removal"
    } else {
        "Confirm sharing"
    };
    let dialog = gtk::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .text(title)
        .secondary_text(description)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    let accept = dialog.add_button(
        removal.map_or("Grant access", Removal::label),
        ResponseType::Accept,
    );
    if removal.is_some() {
        accept.add_css_class("destructive-action");
    }
    dialog_actions(&dialog, ResponseType::Cancel);
    let yes = dialog.run_future().await == ResponseType::Accept;
    dialog.close();
    yes
}

type Selection = Rc<Cell<Option<(usize, Removal)>>>;

fn removal_button(selection: &Selection, index: usize, action: Removal) -> gtk::Button {
    let button = gtk::Button::with_label(&format!("{}…", action.label()));
    button.set_valign(gtk::Align::Center);
    let selection = selection.clone();
    button.connect_clicked(move |b| {
        if let Some(parent) = b.root().and_downcast::<gtk::Dialog>() {
            selection.set(Some((index, action)));
            parent.response(ResponseType::Other(1));
        }
    });
    button
}

fn access_panel(list: &gtk::Box, max_height: i32) -> gtk::ScrolledWindow {
    // The dialog is already mapped when Graph replies. Natural height alone
    // lets GTK keep the tiny allocation from the loading state.
    let (_, natural, _, _) = list.measure(Vertical, 500);
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .overlay_scrolling(false)
        .has_frame(true)
        .min_content_height(natural.clamp(64, max_height.min(260)))
        .propagate_natural_height(true)
        .max_content_height(max_height)
        .vexpand(true)
        .child(list)
        .build()
}

async fn run(device: String, path: String) {
    let dialog = gtk::Dialog::builder()
        .title("Share · OneDrive")
        .default_width(580)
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
        body.append(&text(
            &format!("People and links ({})", permissions.len()),
            "heading",
        ));
        let list = padded(Vertical, 10, 12);
        if permissions.is_empty() {
            list.append(&text("No visible permissions.", "dim-label"));
        }
        let selection = Selection::default();
        for (index, p) in permissions.iter().enumerate() {
            if list.first_child().is_some() {
                list.append(&gtk::Separator::new(Horizontal));
            }
            let line = row(&p.description, p.link.clone());
            list.append(&line);
            if ticket.is_some() && p.removable {
                line.append(&removal_button(&selection, index, Removal::DisableLink));
                for (person, email) in p.recipients.iter().enumerate() {
                    let recipient = row(email, None);
                    recipient.set_margin_start(16);
                    recipient.append(&removal_button(
                        &selection,
                        index,
                        Removal::Recipient(person),
                    ));
                    list.append(&recipient);
                }
            }
        }
        // Leave room for the invitation form and confirmation controls on
        // short or scaled displays. Resizing still expands the list.
        let max_height = dialog
            .surface()
            .and_then(|surface| surface.display().monitor_at_surface(&surface))
            .map_or(300, |monitor| {
                (monitor.geometry().height() - 600).clamp(96, 300)
            });
        body.append(&access_panel(&list, max_height));
        let Some(ticket) = ticket else {
            body.append(&text(
                "Read-only mount. A writable mount is required to change access.",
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
            let request = match dialog.run_future().await {
                ResponseType::Apply => continue 'refresh,
                ResponseType::Other(1) => {
                    let Some((index, action)) = selection.take() else {
                        continue;
                    };
                    if !confirm(
                        &dialog,
                        &action.confirmation(&path, &permissions[index]),
                        Some(action),
                    )
                    .await
                    {
                        continue;
                    }
                    Request::Revoke {
                        ticket,
                        index,
                        action,
                    }
                }
                ResponseType::Accept => {
                    let grant = form.grant();
                    if let Err(e) = grant.validate(work) {
                        feedback.set_text(&e.to_string());
                        continue;
                    }
                    if !confirm(&dialog, &grant.confirmation(&path, folder), None).await {
                        continue;
                    }
                    Request::Add { ticket, grant }
                }
                _ => break 'refresh,
            };
            feedback.set_text("Updating access…");
            dialog.set_sensitive(false);
            let reply = exchange(&device, request).await;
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
                Reply::Revoked => ("Access through this link was removed.".into(),None),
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
    use crate::sharing::Permission;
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
    fn permission_panel_grows_then_scrolls() {
        let panel = |n| {
            let list = padded(Vertical, 10, 12);
            for _ in 0..n {
                list.append(&row("Example · read", None));
            }
            access_panel(&list, 300)
        };
        let small = panel(1);
        let medium = panel(5);
        let large = panel(50);
        assert!(small.min_content_height() < medium.min_content_height());
        assert!(medium.min_content_height() < large.min_content_height());
        assert_eq!(large.min_content_height(), 260);
        assert!(!large.is_overlay_scrolling());
        assert!(large.vexpands());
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
            for n in 0..5 {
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
                } else if n == 3 {
                    assert!(
                        matches!(request,Request::Revoke{ticket,index:0,action:Removal::DisableLink} if ticket=="two")
                    );
                    Reply::Revoked
                } else {
                    assert!(matches!(request,Request::Inspect(path) if path=="/docs"));
                    Reply::Access(Access {
                        permissions: vec![Permission {
                            description: "Sam · read".into(),
                            link: None,
                            removable: n == 2,
                            ..Default::default()
                        }],
                        folder: true,
                        work: true,
                        ticket: match n {
                            0 => Some("one".into()),
                            2 => Some("two".into()),
                            _ => None,
                        },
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
        fn find_button(w: &gtk::Widget) -> Option<gtk::Button> {
            if let Some(button) = w.downcast_ref::<gtk::Button>()
                && button.label().as_deref() == Some("Disable link…")
            {
                return Some(button.clone());
            }
            let mut child = w.first_child();
            while let Some(c) = child {
                if let Some(button) = find_button(&c) {
                    return Some(button);
                }
                child = c.next_sibling();
            }
            None
        }
        let disable = wait_for(|| find_button(&body)).await;
        for response in [ResponseType::Cancel, ResponseType::Accept] {
            disable.emit_clicked();
            let prompt = wait_for(|| window("Confirm removal")).await;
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
