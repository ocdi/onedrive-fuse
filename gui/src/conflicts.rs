//! No filenames in notifications or tray actions. Only fetch details on
//! request, directly from the selected mount's private control socket.
use crate::{
    Action, Event, Sender,
    conflict_protocol::{Choice, Conflict, Reply, Request, exchange, send},
    profiles::{Profile, Snapshot},
    window::dialog_actions,
};
use anyhow::{Context, Result, bail, ensure};
use gtk::{Dialog, ResponseType, gio, glib, prelude::*};
use std::path::PathBuf;

pub fn register(app: &gtk::Application, events: &Sender) {
    let action = gio::SimpleAction::new("review-conflicts", Some(glib::VariantTy::STRING));
    let events = events.clone();
    action.connect_activate(move |_, target| {
        if let Some(name) = target.and_then(|t| t.str()) {
            let profile = (!name.is_empty()).then(|| name.to_owned());
            let _ = events.try_send(Event::Action(Action::ProfileStatus(profile)));
        }
    });
    app.add_action(&action);
}

fn notification_id(p: &Profile) -> String {
    format!("conflicts:{}", p.name.as_deref().unwrap_or(""))
}

pub fn notify(app: &gtk::Application, old: &Snapshot, new: &Snapshot) {
    for p in &old.profiles {
        if p.shared_recovery > 0
            && !new
                .profiles
                .iter()
                .any(|n| n.name == p.name && n.shared_recovery > 0)
        {
            app.withdraw_notification(&format!("shared:{}", p.label()));
        }
        if p.conflicts > 0
            && !new
                .profiles
                .iter()
                .any(|n| n.name == p.name && n.conflicts > 0)
        {
            app.withdraw_notification(&notification_id(p));
        }
    }
    for p in &new.profiles {
        let before = old.profiles.iter().find(|o| o.name == p.name);
        if p.shared_recovery > before.map_or(0, |o| o.shared_recovery) {
            let notification = gio::Notification::new("Check a shared OneDrive edit");
            notification.set_body(Some(&format!("{} · Run onedrive-fuse status to locate the recovery copy. Check the online file before retrying.",p.label())));
            app.send_notification(Some(&format!("shared:{}", p.label())), &notification);
        }
        if p.conflicts == 0 || before.is_some_and(|o| o.conflicts >= p.conflicts) {
            continue;
        }
        let notification = gio::Notification::new("OneDrive needs your attention");
        let noun = if p.conflicts == 1 {
            "conflict"
        } else {
            "conflicts"
        };
        notification.set_body(Some(&format!(
            "{} · {} {noun} to review",
            p.label(),
            p.conflicts
        )));
        let target = p.name.as_deref().unwrap_or("").to_variant();
        notification.set_default_action_and_target_value("app.review-conflicts", Some(&target));
        notification.add_button_with_target_value("Review", "app.review-conflicts", Some(&target));
        app.send_notification(Some(&notification_id(p)), &notification);
    }
}

#[derive(Clone)]
enum Target {
    Profile(PathBuf),
    Device(String),
}

async fn request(target: Target, req: Request) -> Result<Reply> {
    gio::spawn_blocking(move || match target {
        Target::Profile(state) => send(&state, &req),
        Target::Device(device) => {
            use std::os::{
                linux::net::SocketAddrExt,
                unix::net::{SocketAddr, UnixStream},
            };
            let uid = rustix::process::getuid().as_raw();
            let address =
                SocketAddr::from_abstract_name(format!("onedrive-fuse.review.v1.{uid}.{device}"))?;
            let stream = UnixStream::connect_addr(&address).context(
                "Start the updated mount in online write-back mode to review conflicts.",
            )?;
            exchange(stream, &req)
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("Could not contact the mount"))?
}

fn text(body: &gtk::Box, value: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(value));
    label.add_css_class(class);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_max_width_chars(58);
    label.set_xalign(0.);
    body.append(&label);
    label
}

// Show control characters literally, including newlines in a filename.
fn path(name: &str) -> String {
    name.chars().flat_map(char::escape_debug).collect()
}

fn saved(at: Option<i64>) -> String {
    at.and_then(|s| glib::DateTime::from_unix_local(s).ok())
        .and_then(|date| date.format("%Y-%m-%d %H:%M:%S").ok())
        .map_or_else(
            || "Save time unknown".into(),
            |date| format!("Saved {date}"),
        )
}

fn descriptions(file: &Conflict) -> (String, String) {
    let local = match &file.source {
        Some(from) => format!("Moving from {}", path(from)),
        None => "Your local edit".to_owned(),
    };
    let remote = match file.overwrite_size {
        Some(size) => format!(
            "OneDrive version · {} · {}",
            glib::format_size(size),
            saved(file.online_modified)
        ),
        None => "Overwrite unavailable. Keep both to use a new name.".to_owned(),
    };
    (
        format!(
            "{local} · {} · {}",
            glib::format_size(file.size),
            saved(file.local_modified)
        ),
        remote,
    )
}

async fn confirm(parent: &Dialog, files: &[Conflict], local: bool) -> bool {
    let dialog = Dialog::builder()
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .title("Confirm overwrite")
        .build();
    layout(&dialog, 460);
    let body = dialog.content_area();
    let question = match (local, files.len()) {
        (true, 1) => "Replace your local file?".to_owned(),
        (true, n) => format!("Replace {n} local files?"),
        (false, 1) => "Replace this OneDrive file?".to_owned(),
        (false, n) => format!("Replace these {n} OneDrive files?"),
    };
    text(&body, &question, "title-3");
    text(
        &body,
        if local && files.len() == 1 {
            "This downloads the OneDrive version and permanently discards your unsynced local edit. The online file stays unchanged."
        } else if local {
            "This downloads the reviewed OneDrive versions and permanently discards your unsynced local edits. OneDrive stays unchanged."
        } else if files.len() == 1 {
            "This replaces the OneDrive version with your file. If the online version has changed again, the conflict stays unresolved."
        } else {
            "This replaces the listed OneDrive versions with your incoming files. A newer change will cause another conflict."
        },
        "body",
    );
    let names = files
        .iter()
        .map(|f| path(&f.path))
        .collect::<Vec<_>>()
        .join("\n");
    let label = gtk::Label::new(Some(&names));
    label.set_xalign(0.);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    body.append(
        &gtk::ScrolledWindow::builder()
            .child(&label)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(220)
            .build(),
    );
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog
        .add_button(
            if local {
                "Overwrite local"
            } else {
                "Overwrite online"
            },
            ResponseType::Accept,
        )
        .add_css_class("destructive-action");
    dialog_actions(&dialog, ResponseType::Cancel);
    let accepted = dialog.run_future().await == ResponseType::Accept;
    dialog.close();
    accepted
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FileSelection {
    pub path: String,
    pub source: Option<String>,
}

async fn review(
    dialog: &Dialog,
    state: Option<Target>,
    initial: Request,
    exact: Option<FileSelection>,
    events: Option<&Sender>,
) -> Result<()> {
    let state =
        state.context("Start the profile in online write-back mode, then review conflicts.")?;
    let body = dialog.content_area();
    let heading = text(&body, "Checking current OneDrive versions…", "heading");
    // Mapping the loading window and adding the buttons in the same frame
    // can leave X11 at the loading size. Present fast reviews fully populated.
    let mut check = std::pin::pin!(request(state.clone(), initial));
    let reply =
        match glib::future_with_timeout(std::time::Duration::from_millis(150), &mut check).await {
            Ok(reply) => reply,
            Err(_) => {
                dialog.present();
                let reply = check.await;
                if !dialog.is_visible() {
                    return Ok(());
                }
                reply
            }
        };
    let Reply::Review { mut files, manual } = reply? else {
        bail!("Could not read current OneDrive versions. Check the connection and try again.");
    };
    // ReviewSelection also matches descendants and move sources. A row
    // must never offer decisions for those or for a different kind of edit.
    if let Some(selected) = &exact {
        files.retain(|f| f.path == selected.path && f.source == selected.source);
        ensure!(
            files.len() <= 1,
            "The conflict changed. Refresh Sync status and try again."
        );
    }
    if manual > 0 {
        text(
            &body,
            &format!(
                "{manual} other item(s) need manual recovery. Check onedrive-fuse status before making changes."
            ),
            "warning",
        );
    }
    if files.is_empty() {
        heading.set_text(if manual > 0 {
            "Manual recovery required"
        } else if exact.is_some() {
            "This conflict is no longer available for review."
        } else {
            "No file conflicts remain"
        });
        dialog.add_button("Close", ResponseType::Close);
        dialog_actions(dialog, ResponseType::Close);
        dialog.run_future().await;
        return Ok(());
    }
    let name = text(&body, "", "title-3");
    name.set_selectable(true);
    let incoming = text(&body, "", "body");
    let remote = text(&body, "", "body");
    let sibling = text(&body, "", "dim-label");
    let closing = text(&body, "", "dim-label");
    let all = gtk::CheckButton::new();
    body.append(&all);
    dialog.add_button("Close review", ResponseType::Cancel);
    let skip = dialog.add_button("Skip this file", ResponseType::Reject);
    skip.set_tooltip_text(Some(
        "Leave this conflict unresolved and review the next file.",
    ));
    let local = dialog.add_button("Overwrite local…", ResponseType::Other(2));
    local.set_tooltip_text(Some(
        "Discard your local edit and download the OneDrive version.",
    ));
    let overwrite = dialog.add_button("Overwrite online…", ResponseType::Other(1));
    dialog
        .add_button("Keep both", ResponseType::Accept)
        .add_css_class("suggested-action");
    dialog_actions(dialog, ResponseType::Accept);
    let mut index = 0;
    while let Some(file) = files.get(index) {
        let remaining = &files[index..];
        heading.set_text(&format!("Conflict {} of {}", index + 1, files.len()));
        name.set_text(&path(&file.path));
        let (ours, theirs) = descriptions(file);
        incoming.set_text(&ours);
        remote.set_text(&theirs);
        sibling.set_text(&format!(
            "Keep both saves your file as {}",
            path(&file.alternative)
        ));
        closing.set_text(if remaining.len() == 1 {
            "If you close now, this file stays unsynced until you resolve the conflict."
        } else {
            "If you close now, the remaining files stay unsynced until you resolve their conflicts."
        });
        skip.set_visible(remaining.len() > 1);
        all.set_visible(remaining.len() > 1);
        all.set_active(false);
        all.set_label(Some(&format!(
            "Apply to all {} remaining files in this review",
            remaining.len()
        )));
        let one_allowed = file.overwrite_size.is_some();
        let all_allowed = remaining.iter().all(|f| f.overwrite_size.is_some());
        let all_local = remaining.iter().all(|f| f.can_overwrite_local);
        local.set_visible(file.can_overwrite_local);
        local.set_sensitive(true);
        overwrite.set_sensitive(one_allowed);
        let button = overwrite.clone();
        let download = local.clone();
        let handler = all.connect_toggled(move |all| {
            download.set_sensitive(!all.is_active() || all_local);
            button.set_sensitive(if all.is_active() {
                all_allowed
            } else {
                one_allowed
            });
            button.set_tooltip_text((all.is_active() && !all_allowed).then_some(
                "Some files have no safe overwrite target. Review them individually or keep both.",
            ));
        });
        let response = dialog.run_future().await;
        all.disconnect(handler);
        overwrite.set_tooltip_text(None);
        let choice = match response {
            ResponseType::Reject => {
                index += 1;
                continue;
            }
            ResponseType::Accept => Choice::KeepBoth,
            ResponseType::Other(1) => Choice::Overwrite,
            ResponseType::Other(2) => Choice::OverwriteLocal,
            _ => break,
        };
        let selected = if all.is_active() {
            remaining
        } else {
            &remaining[..1]
        };
        let restore = choice == Choice::OverwriteLocal;
        if choice != Choice::KeepBoth {
            if selected
                .iter()
                .any(|f| f.overwrite_size.is_none() || (restore && !f.can_overwrite_local))
            {
                bail!(
                    "Some files cannot be overwritten. Review them individually or choose Keep both."
                );
            }
            if !confirm(dialog, selected, restore).await {
                continue;
            }
        }
        let tickets = selected.iter().map(|f| f.ticket.clone()).collect();
        if restore {
            heading.set_text("Downloading and verifying OneDrive files…");
        }
        dialog.set_sensitive(false);
        let result = request(state.clone(), Request::Apply { tickets, choice }).await;
        dialog.set_sensitive(true);
        if let Some(events) = events {
            let _ = events.try_send(Event::Action(Action::Refresh));
        }
        if events.is_none()
            && matches!(
                &result,
                Ok(Reply::Applied { queued: 1.., .. } | Reply::Restored { restored: 1.., .. })
            )
        {
            // Refresh names and sizes in the original Files tab.
            println!("changed");
        }
        if !dialog.is_visible() {
            break;
        }
        match result? {
            Reply::Restored {
                skipped: 0,
                restored,
            } if restore && restored == selected.len() => index += restored,
            Reply::Restored { restored, skipped } => bail!(
                "Replaced {restored} local file(s). Kept {skipped} unresolved. Close open files, check connectivity and disk space, then review the current versions again."
            ),
            Reply::Applied { skipped: 0, queued } if queued == selected.len() => index += queued,
            Reply::Applied { queued, skipped } => bail!(
                "Queued {queued}. {skipped} file(s) were busy or changed. Close open files and review again."
            ),
            _ => bail!("Could not apply the decision. Check activity before retrying."),
        }
    }
    Ok(())
}

fn layout(dialog: &Dialog, width: i32) {
    dialog.set_default_width(width);
    let body = dialog.content_area();
    body.set_spacing(12);
    body.set_margin_top(18);
    body.set_margin_bottom(18);
    body.set_margin_start(20);
    body.set_margin_end(20);
}

// Nautilus supplies the selection over a pipe, never in the process list.
// A standalone dialog works without a running tray or a configured profile.
pub fn selection() -> Result<()> {
    use std::io::Read;
    let (device, paths): (String, Vec<String>) =
        serde_json::from_reader(std::io::stdin().take(32769))?;
    ensure!(
        device
            .split_once(':')
            .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
            && !paths.is_empty()
            && paths.len() <= 256,
        "Invalid selection"
    );
    glib::set_application_name("OneDrive");
    gtk::init()?;
    let dialog = Dialog::builder()
        .title("Resolve OneDrive conflicts")
        .build();
    layout(&dialog, 490);
    glib::MainContext::default().block_on(async {
        let result = review(
            &dialog,
            Some(Target::Device(device)),
            Request::ReviewSelection(paths),
            None,
            None,
        )
        .await;
        if let Err(err) = result {
            dialog.set_visible(false);
            let error = gtk::MessageDialog::builder()
                .text("Could not complete conflict review")
                .secondary_text(err.to_string())
                .buttons(gtk::ButtonsType::Close)
                .build();
            dialog_actions(&error, ResponseType::Close);
            error.run_future().await;
            error.close();
        }
        dialog.close();
    });
    Ok(())
}

pub fn open(
    parent: &gtk::ApplicationWindow,
    profile: &Profile,
    events: Sender,
    exact: Option<FileSelection>,
) -> Dialog {
    let dialog = Dialog::builder()
        .title(format!("Resolve conflicts — {}", profile.label()))
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    layout(&dialog, 490);
    let state = profile.state.clone().map(Target::Profile);
    let window = dialog.clone();
    glib::spawn_future_local(async move {
        let initial = match &exact {
            Some(file) => Request::ReviewSelection(vec![file.path.clone()]),
            None => Request::Review,
        };
        if let Err(err) = review(&window, state, initial, exact, Some(&events)).await {
            let _ = events.try_send(Event::Error(format!("{err:#}")));
        }
        window.close();
    });
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, File},
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::{Duration, Instant},
    };

    #[test]
    fn review_shows_each_save_time_and_handles_older_mounts() {
        let mut file: Conflict = serde_json::from_str(
            r#"{"ticket":"t","path":"/a","size":1,"alternative":"/b","overwrite_size":2}"#,
        )
        .unwrap();
        let (local, online) = descriptions(&file);
        assert!(local.ends_with("Save time unknown"));
        assert!(online.ends_with("Save time unknown"));
        file.local_modified = Some(1_700_000_000);
        file.online_modified = Some(1_800_000_000);
        let (local, online) = descriptions(&file);
        assert!(local.contains("Saved 2023-11-"));
        assert!(online.contains("Saved 2027-01-"));
    }

    async fn until(mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(10)).await;
        }
    }

    fn confirmation() -> Option<Dialog> {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<Dialog>().ok())
            .find(|d| d.is_visible() && d.title().as_deref() == Some("Confirm overwrite"))
    }

    async fn check_spacing(dialog: &Dialog, count: usize) {
        use ResponseType::*;
        let buttons: Vec<_> = [Cancel, Reject, Other(2), Other(1), Accept]
            .into_iter()
            .filter_map(|id| dialog.widget_for_response(id))
            .filter(|button| button.is_visible())
            .collect();
        assert_eq!(buttons.len(), count);
        // X11 can allocate the buttons before resizing the loading window.
        let content = dialog.child().unwrap();
        until(|| {
            let mut bounds: Vec<_> = buttons
                .iter()
                .filter(|b| b.width() > 0)
                .filter_map(|b| b.compute_bounds(&content))
                .collect();
            bounds.sort_by(|a, b| a.x().total_cmp(&b.x()));
            bounds.len() == count
                && bounds[0].x() >= 20.
                && bounds
                    .windows(2)
                    .all(|p| p[1].x() - p[0].x() - p[0].width() >= 8.)
                && bounds.iter().all(|b| {
                    b.x() + b.width() + 20. <= content.width() as f32
                        && b.y() + b.height() + 16. <= content.height() as f32
                })
        })
        .await;
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn notification_and_dialog_apply_only_reviewed_tickets() {
        let (tx, rx) = async_channel::unbounded();
        let app = gtk::Application::builder()
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        register(&app, &tx);
        app.activate_action("review-conflicts", Some(&"work".to_variant()));
        assert!(
            matches!(rx.try_recv(), Ok(Event::Action(Action::ProfileStatus(Some(s)))) if s == "work")
        );

        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(tmp.path()).unwrap();
        let listener = UnixListener::bind(crate::conflict_protocol::socket(&dir)).unwrap();
        let server = std::thread::spawn(move || {
            for n in 0..7 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).unwrap();
                let request = serde_json::from_slice::<Request>(&bytes).unwrap();
                let reply = if n % 2 == 0 {
                    assert!(matches!(request, Request::Review));
                    let files = ["a", "b", "c"]
                        .into_iter()
                        .take(match n {
                            0 => 2,
                            6 => 1,
                            _ => 3,
                        })
                        .map(|id| Conflict {
                            ticket: id.into(),
                            path: format!("/{id}"),
                            size: 42,
                            source: None,
                            alternative: format!("/{id} (2)"),
                            overwrite_size: (n != 0 || id != "b").then_some(51),
                            local_modified: Some(1_700_000_000),
                            online_modified: None,
                            can_overwrite_local: n != 6 && (n != 0 || id != "b"),
                        })
                        .collect();
                    Reply::Review { files, manual: 0 }
                } else if n == 5 {
                    assert!(
                        matches!(request, Request::Apply {tickets, choice: Choice::OverwriteLocal} if tickets == ["b", "c"])
                    );
                    Reply::Restored {
                        restored: 2,
                        skipped: 0,
                    }
                } else {
                    if n == 1 {
                        assert!(
                            matches!(request, Request::Apply {tickets, choice: Choice::KeepBoth} if tickets == ["a", "b"])
                        );
                    } else {
                        assert!(
                            matches!(request, Request::Apply {tickets, choice: Choice::Overwrite} if tickets == ["b", "c"])
                        );
                    }
                    Reply::Applied {
                        queued: 2,
                        skipped: 0,
                    }
                };
                stream
                    .write_all(&serde_json::to_vec(&reply).unwrap())
                    .unwrap();
            }
        });
        let parent = gtk::ApplicationWindow::new(&app);
        let profile = Profile {
            name: Some("work".into()),
            state: Some(tmp.path().to_owned()),
            ..Default::default()
        };
        let controls = || async {
            let dialog = open(&parent, &profile, tx.clone(), None);
            until(|| dialog.widget_for_response(ResponseType::Accept).is_some()).await;
            let all = dialog
                .content_area()
                .last_child()
                .unwrap()
                .downcast::<gtk::CheckButton>()
                .unwrap();
            (dialog, all)
        };
        let (dialog, all) = controls().await;
        check_spacing(&dialog, 5).await;
        let overwrite = dialog.widget_for_response(ResponseType::Other(1)).unwrap();
        let local = dialog.widget_for_response(ResponseType::Other(2)).unwrap();
        assert!(!all.is_active());
        assert!(overwrite.is_sensitive());
        assert!(local.is_visible() && local.is_sensitive());
        all.set_active(true);
        assert!(!overwrite.is_sensitive());
        assert!(!local.is_sensitive());
        dialog.response(ResponseType::Accept);
        until(|| !dialog.is_visible()).await;
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Refresh))));

        let (dialog, all) = controls().await;
        let initial = all.label();
        dialog.response(ResponseType::Reject); // Skip a.
        until(|| all.label() != initial).await;
        all.set_active(true);
        dialog.response(ResponseType::Other(1));
        until(|| confirmation().is_some()).await;
        check_spacing(&confirmation().unwrap(), 2).await;
        confirmation().unwrap().response(ResponseType::Cancel);
        until(|| confirmation().is_none() && !all.is_active()).await;
        assert!(rx.is_empty() && dialog.is_visible());
        all.set_active(true);
        dialog.response(ResponseType::Other(1));
        until(|| confirmation().is_some()).await;
        confirmation().unwrap().response(ResponseType::Accept);
        until(|| !dialog.is_visible()).await;
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Refresh))));

        let (dialog, all) = controls().await;
        let initial = all.label();
        dialog.response(ResponseType::Reject);
        until(|| all.label() != initial).await;
        all.set_active(true);
        dialog.response(ResponseType::Other(2));
        until(|| confirmation().is_some()).await;
        let confirm = confirmation().unwrap();
        check_spacing(&confirm, 2).await;
        let accept = confirm
            .widget_for_response(ResponseType::Accept)
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(accept.label().as_deref(), Some("Overwrite local"));
        assert_eq!(
            confirm.default_widget(),
            confirm.widget_for_response(ResponseType::Cancel)
        );
        confirm.response(ResponseType::Cancel);
        until(|| confirmation().is_none() && !all.is_active()).await;
        assert!(rx.is_empty() && dialog.is_visible());
        all.set_active(true);
        dialog.response(ResponseType::Other(2));
        until(|| confirmation().is_some()).await;
        confirmation().unwrap().response(ResponseType::Accept);
        until(|| !dialog.is_visible()).await;
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Refresh))));

        let (dialog, all) = controls().await;
        check_spacing(&dialog, 3).await;
        assert!(
            !dialog
                .widget_for_response(ResponseType::Other(2))
                .unwrap()
                .is_visible()
        );
        assert!(!all.is_visible());
        assert!(
            !dialog
                .widget_for_response(ResponseType::Reject)
                .unwrap()
                .is_visible()
        );
        let close = dialog
            .widget_for_response(ResponseType::Cancel)
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(close.label().as_deref(), Some("Close review"));
        close.emit_clicked();
        until(|| !dialog.is_visible()).await;
        assert!(rx.is_empty());
        server.join().unwrap();
        parent.destroy();
    }
}
