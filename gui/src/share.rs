//! Short-lived helper launched by Files. The selection comes from stdin;
//! the mount owns all authentication and permission changes.
use crate::{
    sharing::{self, Access, Direct, Grant, Permission, Removal, Reply, Request, Section},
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

fn person_row(
    p: &Permission,
    writable: bool,
    index: usize,
    selected: &Rc<Cell<Option<usize>>>,
) -> gtk::Box {
    let role = p
        .can_edit
        .filter(|_| writable)
        .map(|edit| if edit { "Can edit" } else { "Can view" });
    // Older mounts include the role in the description. Keep any expiry
    // after it, and never strip a matching phrase from the person's name.
    let description = role
        .and_then(|label| p.description.rsplit_once(&format!(" · {label}")))
        .map(|(name, rest)| format!("{name}{rest}"));
    let line = row(description.as_deref().unwrap_or(&p.description), None);
    line.prepend(&gtk::Label::new(Some(&initials(&p.description))));
    if let Some(label) = role {
        let content = gtk::Box::new(Horizontal, 6);
        content.append(&gtk::Image::from_icon_name("document-edit-symbolic"));
        content.append(&gtk::Label::new(Some(label)));
        let button = gtk::Button::builder()
            .child(&content)
            .valign(gtk::Align::Center)
            .tooltip_text("Change direct access")
            .build();
        let person = selected.clone();
        button.connect_clicked(move |button| {
            if let Some(parent) = button.root().and_downcast::<gtk::Dialog>() {
                person.set(Some(index));
                parent.response(ResponseType::Other(3));
            }
        });
        line.append(&button);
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

async fn confirm(
    parent: &gtk::Dialog,
    description: &str,
    title: &str,
    action: &str,
    destructive: bool,
) -> bool {
    let dialog = gtk::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .text(title)
        .secondary_text(description)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    let accept = dialog.add_button(action, ResponseType::Accept);
    if destructive {
        accept.add_css_class("destructive-action");
    }
    dialog_actions(&dialog, ResponseType::Cancel);
    let yes = dialog.run_future().await == ResponseType::Accept;
    dialog.close();
    yes
}

async fn direct_access(
    parent: &gtk::Dialog,
    path: &str,
    p: &Permission,
    folder: bool,
) -> Option<Direct> {
    let editing = p.can_edit?;
    let dialog = gtk::Dialog::builder()
        .title("Direct access")
        .transient_for(parent)
        .modal(true)
        .default_width(420)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    let apply = dialog.add_button("Apply", ResponseType::Accept);
    dialog_actions(&dialog, ResponseType::Cancel);
    let body = padded(Vertical, 12, 20);
    dialog.content_area().append(&body);
    body.append(&text(&p.description, "heading"));
    body.append(&text(&format!("{path:?}"), "body"));
    let edit = gtk::CheckButton::with_label("Can edit");
    let view = gtk::CheckButton::with_label("Can view");
    let remove = gtk::CheckButton::with_label("No direct access");
    view.set_group(Some(&edit));
    remove.set_group(Some(&edit));
    for button in [&edit, &view, &remove] {
        body.append(button);
    }
    let current = if editing { &edit } else { &view };
    current.set_active(true);
    current
        .bind_property("active", &apply, "sensitive")
        .invert_boolean()
        .sync_create()
        .build();
    body.append(&text("This changes only direct access. Links and group membership may still give this person access.","dim-label"));
    if folder {
        body.append(&text(
            "This change can also affect files and subfolders.",
            "dim-label",
        ));
    }
    let accepted = dialog.run_future().await == ResponseType::Accept;
    dialog.close();
    if !accepted {
        return None;
    }
    let role = if remove.is_active() {
        Direct::Remove
    } else if edit.is_active() {
        Direct::Edit
    } else if view.is_active() {
        Direct::View
    } else {
        return None;
    };
    if !role.allowed(p.can_edit) {
        return None;
    }
    if role==Direct::Remove && !confirm(parent,&format!("{path:?}\n{}\n\nRemove this person's direct access? Links and group permissions will remain unchanged.",p.description),"Confirm removal","Remove direct access",true).await{return None;}
    Some(role)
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

fn initials(description: &str) -> String {
    let name = description
        .split(" · ")
        .next()
        .unwrap_or_default()
        .split(" <")
        .next()
        .unwrap_or_default();
    let mut words = name.split_whitespace();
    words
        .next()
        .into_iter()
        .chain(words.next_back())
        .filter_map(|s| s.chars().next())
        .flat_map(char::to_uppercase)
        .take(2)
        .collect()
}

fn navigation(label: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_halign(gtk::Align::Start);
    button.add_css_class("flat");
    button.connect_clicked(|b| {
        if let Some(dialog) = b.root().and_downcast::<gtk::Dialog>() {
            dialog.response(ResponseType::Other(2));
        }
    });
    button
}

fn link_details(p: &Permission) -> gtk::Expander {
    let heading = gtk::Label::builder()
        .label(p.link.as_deref().unwrap_or("Link details"))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(48)
        .build();
    let details = padded(Vertical, 6, 10);
    details.append(&text("Settings", "heading"));
    details.append(&text(
        match p.password_required {
            Some(true) => "Password required",
            Some(false) => "No password required",
            None => "Password status unavailable",
        },
        "body",
    ));
    let expiration = match p.expiration.as_deref() {
        Some(date) if date.starts_with("0001-01-01T00:00:00") => "No expiration".into(),
        Some(date) => format!("Expires {date}"),
        None => "Expiration unavailable".into(),
    };
    details.append(&text(&expiration, "body"));
    details.append(&text("Shared with", "heading"));
    if p.associated_identities.is_empty() {
        details.append(&text("No names reported for this link.", "dim-label"));
    }
    for person in &p.associated_identities {
        let line = row(person, None);
        line.prepend(&gtk::Label::new(Some(&initials(person))));
        details.append(&line);
    }
    details.append(&text(
        "Microsoft may omit names. Manage link settings in OneDrive on the web.",
        "dim-label",
    ));
    gtk::Expander::builder()
        .label_widget(&heading)
        .child(&details)
        .build()
}

fn manage_button(permissions: &[Permission]) -> gtk::Button {
    let button = navigation("Manage access");
    let content = gtk::Box::new(Horizontal, 6);
    let people = permissions.iter().filter(|p| p.section == Section::People);
    let count = people.clone().count();
    let css = gtk::CssProvider::new();
    css.load_from_data("label { background-color: @theme_selected_bg_color; color: @theme_selected_fg_color; border-radius: 50%; font-weight: bold; }");
    for p in people.take(4) {
        let avatar = gtk::Label::new(Some(&initials(&p.description)));
        avatar.set_size_request(32, 32);
        avatar
            .style_context()
            .add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        content.append(&avatar);
    }
    if count > 4 {
        content.append(&gtk::Label::new(Some(&format!("+{}", count - 4))));
    }
    content.append(&gtk::Label::new(Some("Manage access")));
    content.append(&gtk::Image::from_icon_name("go-next-symbolic"));
    button.set_child(Some(&content));
    button.set_tooltip_text(Some("Manage access"));
    button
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
    let mut active = None;
    let mut managing = false;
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
        let manage = gtk::Box::new(Vertical, 10);
        body.append(&manage);
        if ticket.is_some() {
            manage.append(&navigation("← Back to Share"));
        }
        manage.append(&text("Manage access", "title-4"));
        let selection = Selection::default();
        let selected_person = Rc::new(Cell::new(None));
        let tabs = gtk::Stack::new();
        let switcher = gtk::StackSwitcher::builder().stack(&tabs).build();
        manage.append(&switcher);
        let max_height = dialog
            .surface()
            .and_then(|surface| surface.display().monitor_at_surface(&surface))
            .map_or(300, |monitor| {
                (monitor.geometry().height() - 600).clamp(96, 300)
            });
        for section in [
            Section::People,
            Section::Groups,
            Section::Links,
            Section::Other,
        ] {
            let count = permissions.iter().filter(|p| p.section == section).count();
            if section == Section::Other && count == 0 {
                continue;
            }
            let list = padded(Vertical, 10, 12);
            if count == 0 {
                list.append(&text("No visible entries.", "dim-label"));
            } else if active.is_none() {
                active = Some(section);
            }
            for (index, p) in permissions
                .iter()
                .enumerate()
                .filter(|(_, p)| p.section == section)
            {
                if list.first_child().is_some() {
                    list.append(&gtk::Separator::new(Horizontal));
                }
                let line = if section == Section::People {
                    person_row(p, ticket.is_some(), index, &selected_person)
                } else {
                    row(&p.description, p.link.clone())
                };
                if section == Section::Links {
                    list.append(&link_details(p));
                }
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
            let panel = access_panel(&list, max_height);
            if section == Section::Links && count > 0 {
                panel.set_min_content_height(panel.min_content_height().max(max_height.min(180)));
            }
            tabs.add_titled(
                &panel,
                Some(section.title()),
                &format!("{} ({count})", section.title()),
            );
        }
        if let Some(section) = active
            && tabs.child_by_name(section.title()).is_some()
        {
            tabs.set_visible_child_name(section.title());
        }
        manage.append(&tabs);
        let selected = || {
            permissions
                .iter()
                .find(|p| tabs.visible_child_name().as_deref() == Some(p.section.title()))
                .map(|p| p.section)
        };
        let Some(ticket) = ticket else {
            body.append(&text(
                "Read-only mount. A writable mount is required to change access.",
                "dim-label",
            ));
            if dialog.run_future().await == ResponseType::Apply {
                active = selected();
                continue;
            }
            break;
        };
        let share = gtk::Box::new(Vertical, 10);
        body.append(&share);
        let form = Form::new(&share, work);
        let feedback = text(
            "View access by default. Review the audience before granting access.",
            "dim-label",
        );
        share.append(&feedback);
        let links = permissions.iter().filter(|p| p.section == Section::Links);
        if let [link] = links.collect::<Vec<_>>().as_slice()
            && link.link.is_some()
        {
            share.append(&row(&link.description, link.link.clone()));
        }
        share.append(&manage_button(&permissions));
        loop {
            share.set_visible(!managing);
            manage.set_visible(managing);
            status.set_visible(managing);
            review.set_visible(!managing);
            let request = match dialog.run_future().await {
                ResponseType::Other(2) => {
                    managing = !managing;
                    continue;
                }
                ResponseType::Apply => {
                    active = selected();
                    continue 'refresh;
                }
                ResponseType::Other(3) if managing => {
                    let Some(index) = selected_person.take() else {
                        continue;
                    };
                    let Some(role) =
                        direct_access(&dialog, &path, &permissions[index], folder).await
                    else {
                        continue;
                    };
                    Request::ChangeRole {
                        ticket,
                        index,
                        role,
                    }
                }
                ResponseType::Other(1) if managing => {
                    let Some((index, action)) = selection.take() else {
                        continue;
                    };
                    if !confirm(
                        &dialog,
                        &action.confirmation(&path, &permissions[index]),
                        "Confirm removal",
                        action.label(),
                        true,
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
                ResponseType::Accept if !managing => {
                    let grant = form.grant();
                    if let Err(e) = grant.validate(work) {
                        feedback.set_text(&e.to_string());
                        continue;
                    }
                    if !confirm(
                        &dialog,
                        &grant.confirmation(&path, folder),
                        "Confirm sharing",
                        "Grant access",
                        false,
                    )
                    .await
                    {
                        continue;
                    }
                    Request::Add { ticket, grant }
                }
                _ => break 'refresh,
            };
            feedback.set_text("Updating access…");
            status.set_text("Updating access…");
            active = selected();
            dialog.set_sensitive(false);
            let reply = exchange(&device, request).await;
            if matches!(reply, Reply::Link { .. }) {
                active = Some(Section::Links);
                managing = true;
            }
            if matches!(reply, Reply::Invited) {
                active = Some(Section::People);
                managing = true;
            }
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
                Reply::RoleChanged=>("Direct access updated.".into(),None),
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
    fn person_role_is_shown_once_and_only_actionable_when_writable() {
        let selection = Rc::new(Cell::new(None));
        for (edit, label) in [(true, "Can edit"), (false, "Can view")] {
            let p = Permission {
                description: format!("Sam · {label} · Expires tomorrow"),
                can_edit: Some(edit),
                ..Default::default()
            };
            let line = person_row(&p, true, 1, &selection);
            let button = line
                .last_child()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            assert_eq!(
                button
                    .prev_sibling()
                    .unwrap()
                    .downcast::<gtk::Label>()
                    .unwrap()
                    .text(),
                "Sam · Expires tomorrow"
            );
            assert_eq!(
                button
                    .child()
                    .unwrap()
                    .last_child()
                    .unwrap()
                    .downcast::<gtk::Label>()
                    .unwrap()
                    .text(),
                label
            );
            let readonly = person_row(&p, false, 1, &selection);
            assert_eq!(
                readonly
                    .last_child()
                    .unwrap()
                    .downcast::<gtk::Label>()
                    .unwrap()
                    .text(),
                p.description
            );
        }
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn direct_access_reviews_changes_and_confirms_removal() {
        let parent = gtk::Dialog::new();
        parent.present();
        for (choice, expected) in [
            ("Can view", Some(Direct::View)),
            ("Can edit", Some(Direct::Edit)),
            ("No direct access", None),
            ("No direct access", Some(Direct::Remove)),
        ] {
            let p = Permission {
                can_edit: Some(choice != "Can edit"),
                description: "Example".into(),
                ..Default::default()
            };
            let window_parent = parent.clone();
            let task = glib::spawn_future_local(async move {
                direct_access(&window_parent, "/docs", &p, true).await
            });
            let dialog = wait_for(|| window("Direct access")).await;
            let apply = dialog.widget_for_response(ResponseType::Accept).unwrap();
            assert!(!apply.is_sensitive());
            let body = dialog.content_area().first_child().unwrap();
            let button = body
                .observe_children()
                .iter::<glib::Object>()
                .flatten()
                .filter_map(|w| w.downcast::<gtk::CheckButton>().ok())
                .find(|b| b.label().as_deref() == Some(choice))
                .unwrap();
            button.set_active(true);
            assert!(apply.is_sensitive());
            dialog.response(ResponseType::Accept);
            if choice == "No direct access" {
                let prompt = wait_for(|| window("Confirm removal")).await;
                assert_eq!(
                    prompt.default_widget(),
                    prompt.widget_for_response(ResponseType::Cancel)
                );
                prompt.response(if expected.is_some() {
                    ResponseType::Accept
                } else {
                    ResponseType::Cancel
                });
            }
            assert!(task.await.unwrap() == expected);
        }
        parent.close();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    fn link_details_reveal_reported_names_and_settings() {
        let details = link_details(&Permission {
            section: Section::Links,
            associated_identities: vec!["Sam".into()],
            password_required: Some(true),
            expiration: Some("0001-01-01T00:00:00Z".into()),
            ..Default::default()
        });
        assert!(!details.is_expanded());
        details.set_expanded(true);
        let children = details.child().unwrap().observe_children();
        let labels = children
            .iter::<glib::Object>()
            .flatten()
            .filter_map(|w| w.downcast::<gtk::Label>().ok())
            .map(|l| l.text().to_string())
            .collect::<Vec<_>>();
        assert!(labels.iter().any(|s| s == "Password required"));
        assert!(labels.iter().any(|s| s == "No expiration"));
        let person = children.item(4).unwrap().downcast::<gtk::Box>().unwrap();
        assert_eq!(
            person
                .last_child()
                .unwrap()
                .downcast::<gtk::Label>()
                .unwrap()
                .text(),
            "Sam"
        );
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
                        matches!(request,Request::Revoke{ticket,index:2,action:Removal::DisableLink} if ticket=="two")
                    );
                    Reply::Revoked
                } else {
                    assert!(matches!(request,Request::Inspect(path) if path=="/docs"));
                    Reply::Access(Access {
                        permissions: vec![
                            Permission {
                                section: Section::People,
                                description: "Sam Smith <sam@example.org> · Owner".into(),
                                ..Default::default()
                            },
                            Permission {
                                section: Section::People,
                                description: "Jo · Can edit".into(),
                                ..Default::default()
                            },
                            Permission {
                                section: Section::Links,
                                description: "Organization link · Can view".into(),
                                link: Some("https://tenant.sharepoint.com/example".into()),
                                removable: n == 2,
                                ..Default::default()
                            },
                        ],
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
        let share = body.last_child().unwrap();
        let audience = share
            .observe_children()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|w| w.downcast::<gtk::ComboBoxText>().ok())
            .unwrap();
        assert_eq!(audience.active_id().as_deref(), Some("invite"));
        assert!(audience.set_active_id(Some("organization")));
        assert_eq!(initials("Sam Smith <sam@example.org> · Owner"), "SS");
        assert_eq!(initials("Jo · Can edit"), "J");
        let manage = share.prev_sibling().unwrap();
        assert!(!manage.is_visible());
        share
            .last_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
        wait_for(|| manage.is_visible().then_some(())).await;
        let tabs = manage
            .last_child()
            .unwrap()
            .downcast::<gtk::Stack>()
            .unwrap();
        assert_eq!(tabs.visible_child_name().as_deref(), Some("People"));
        for title in ["People (2)", "Groups / family (0)", "Links (1)"] {
            let child = tabs
                .child_by_name(title.split(" (").next().unwrap())
                .unwrap();
            assert_eq!(tabs.page(&child).title().as_deref(), Some(title));
        }
        manage
            .first_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
        wait_for(|| share.is_visible().then_some(())).await;
        assert_eq!(audience.active_id().as_deref(), Some("organization"));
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
        assert!(disable.is_mapped());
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
            (find_button(&body).is_none()
                && !dialog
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
