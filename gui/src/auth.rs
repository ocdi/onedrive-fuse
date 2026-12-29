//! Authentication alerts open Activity. Never stop a mount or prompt for
//! credentials from a desktop notification.
use crate::{
    Action, Event, Sender,
    auth_status::Issue,
    profiles::{Profile, Snapshot},
};
use gtk::{gio, prelude::*};

impl Issue {
    pub fn title(self) -> &'static str {
        match self {
            Self::SignIn => "Sign-in required",
            Self::Keyring => "Check keyring",
            Self::Retrying | Self::Temporary => "Sign-in refresh delayed",
        }
    }

    pub fn advice(self, p: &Profile) -> &'static str {
        match self {
            Self::SignIn if p.managed => {
                "Stop the service, then choose Configure profile → Sign-in options → Sign in again. Use the same Microsoft account."
            }
            Self::SignIn if p.configured => {
                "Unmount, then choose Configure profile → Sign-in options → Sign in again. Use the same Microsoft account."
            }
            Self::SignIn => "Unmount and sign in again with the same Microsoft account.",
            Self::Keyring => {
                "Check that your desktop keyring is unlocked and can store the saved sign-in."
            }
            Self::Retrying | Self::Temporary => {
                "Could not refresh your Microsoft sign-in. Check your connection and try again when Microsoft is reachable."
            }
        }
    }
}

pub fn register(app: &gtk::Application, events: &Sender) {
    let action = gio::SimpleAction::new("show-activity", None);
    let events = events.clone();
    action.connect_activate(move |_, _| {
        let _ = events.try_send(Event::Action(Action::Show));
    });
    app.add_action(&action);
}

fn alert(profile: &Profile) -> Option<Issue> {
    profile.auth_issue().filter(|i| *i != Issue::Retrying)
}

fn changes(old: &Snapshot, new: &Snapshot, mut emit: impl FnMut(&Profile, Option<Issue>)) {
    for p in &old.profiles {
        if alert(p).is_some() && !new.profiles.iter().any(|n| n.name == p.name) {
            emit(p, None);
        }
    }
    for p in &new.profiles {
        let previous = old
            .profiles
            .iter()
            .find(|o| o.name == p.name)
            .and_then(alert);
        if alert(p) != previous {
            emit(p, alert(p));
        }
    }
}

pub fn notify(app: &impl IsA<gio::Application>, old: &Snapshot, new: &Snapshot) {
    changes(old, new, |profile, issue| {
        let id = format!("auth:{}", profile.name.as_deref().unwrap_or(""));
        let Some(issue) = issue else {
            app.withdraw_notification(&id);
            return;
        };
        let notification = gio::Notification::new(&format!("OneDrive · {}", issue.title()));
        notification.set_body(Some(&format!(
            "{} · {}",
            profile.label(),
            issue.advice(profile)
        )));
        notification.set_default_action("app.show-activity");
        notification.add_button("Manage profiles", "app.show-activity");
        app.send_notification(Some(&id), &notification);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires dbus-run-session"]
    fn desktop_notification_delivery() -> anyhow::Result<()> {
        use gtk::glib;
        const CHILD: &str = "ONEDRIVE_TEST_NOTIFICATION_BUS";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new("dbus-run-session")
                .arg("--")
                .arg(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--exact",
                    "auth::tests::desktop_notification_delivery",
                ])
                .env(CHILD, "1")
                .env("GNOTIFICATION_BACKEND", "gtk")
                .status()?;
            anyhow::ensure!(status.success(), "Private notification test failed");
            return Ok(());
        }

        // Receive the actual GIO messages without a display or a user's bus.
        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        let interface = gio::DBusNodeInfo::for_xml(
            r#"<node><interface name="org.gtk.Notifications">
            <method name="AddNotification"><arg type="s"/><arg type="s"/><arg type="a{sv}"/></method>
            <method name="RemoveNotification"><arg type="s"/><arg type="s"/></method>
            </interface></node>"#,
        )?.lookup_interface("org.gtk.Notifications").unwrap();
        let (tx, rx) = async_channel::unbounded();
        let _registration = bus
            .register_object("/org/gtk/Notifications", &interface)
            .method_call(move |_, _, _, _, method, args, call| {
                let _ = tx.try_send((method.to_owned(), args));
                call.return_value(None);
            })
            .build()?;
        bus.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            Some(&("org.gtk.Notifications", 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            gio::Cancellable::NONE,
        )?;
        let app = gio::Application::new(
            Some("org.example.OneDriveTest"),
            gio::ApplicationFlags::empty(),
        );
        app.register(gio::Cancellable::NONE)?;
        let clear = Snapshot::default();
        let mut retry = Snapshot::default();
        retry.profiles.push(Profile {
            name: Some("work".into()),
            startup_issue: Some(Issue::Retrying),
            ..Default::default()
        });
        let mut alert = retry.clone();
        alert.profiles[0].startup_issue = Some(Issue::Temporary);
        notify(&app, &clear, &retry);
        notify(&app, &retry, &alert);
        notify(&app, &alert, &alert);
        notify(&app, &alert, &clear);
        glib::MainContext::default().block_on(async {
            for expected in ["AddNotification", "RemoveNotification"] {
                let (method, args) =
                    glib::future_with_timeout(std::time::Duration::from_secs(5), rx.recv())
                        .await??;
                assert_eq!(method, expected);
                assert_eq!(args.child_get::<String>(0), "org.example.OneDriveTest");
                assert_eq!(args.child_get::<String>(1), "auth:work");
                if method == "AddNotification" {
                    let note = glib::VariantDict::new(Some(&args.child_value(2)));
                    assert_eq!(
                        note.lookup::<String>("title")?.as_deref(),
                        Some("OneDrive · Sign-in refresh delayed")
                    );
                }
            }
            Ok(())
        })
    }

    #[test]
    fn notify_once_per_profile_and_withdraw_on_recovery_or_removal() {
        let mut state = Snapshot::default();
        let mut update = |new: Snapshot| {
            let mut events = vec![];
            changes(&state, &new, |p, issue| {
                events.push((p.name.clone(), issue))
            });
            state = new;
            events
        };
        let mut warning = Snapshot::default();
        let work = Some("work".to_owned());
        warning.profiles.push(Profile {
            name: work.clone(),
            startup_issue: Some(Issue::Retrying),
            ..Default::default()
        });
        assert!(update(warning.clone()).is_empty());
        assert!(update(Snapshot::default()).is_empty());
        assert!(update(warning.clone()).is_empty());
        warning.profiles[0].startup_issue = Some(Issue::Temporary);
        assert_eq!(
            update(warning.clone()),
            [(work.clone(), Some(Issue::Temporary))]
        );
        warning.profiles[0].unsynced += 1;
        assert!(update(warning.clone()).is_empty());
        warning.profiles[0].startup_issue = Some(Issue::Retrying);
        assert_eq!(update(warning.clone()), [(work.clone(), None)]);
        assert!(update(warning.clone()).is_empty());
        warning.profiles[0].startup_issue = Some(Issue::SignIn);
        warning.profiles.push(Profile {
            startup_issue: Some(Issue::Keyring),
            ..Default::default()
        });
        assert_eq!(
            update(warning.clone()),
            [
                (work.clone(), Some(Issue::SignIn)),
                (None, Some(Issue::Keyring))
            ]
        );
        warning.profiles[0].startup_issue = None;
        assert_eq!(update(warning), [(work, None)]);
        assert_eq!(update(Snapshot::default()), [(None, None)]);
    }
}
