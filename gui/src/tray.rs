use crate::profiles::{Profile, Snapshot};
use crate::{Action, Event, Sender, icon};
use ksni::menu::{StandardItem, Submenu};
use ksni::{Icon, MenuItem, ToolTip, Tray};

pub struct Indicator {
    pub snapshot: Snapshot,
    pub events: Sender,
}

type Item = MenuItem<Indicator>;

fn label(text: &str) -> String {
    text.replace('_', "__")
}

fn info(text: &str) -> Item {
    StandardItem {
        label: label(text),
        enabled: false,
        ..Default::default()
    }
    .into()
}

fn button(text: &str, icon: &str, action: Action) -> Item {
    StandardItem {
        label: label(text),
        icon_name: icon.into(),
        activate: Box::new(move |tray: &mut Indicator, _| {
            let _ = tray.events.try_send(Event::Action(action.clone()));
        }),
        ..Default::default()
    }
    .into()
}

pub fn profile_actions(
    p: &Profile,
    snapshot: &Snapshot,
) -> Vec<(&'static str, &'static str, Action)> {
    if p.starting.is_some() || p.applying {
        return Vec::new();
    }
    if p.stopping {
        return vec![(
            "Show processes…",
            "utilities-system-monitor",
            Action::ShowProcesses(p.name.clone()),
        )];
    }
    let mut items = Vec::new();
    if p.state.is_some() {
        items.push((
            "Sync status…",
            "view-refresh",
            Action::ProfileStatus(p.name.clone()),
        ));
    }
    if let Some(path) = p.folder(snapshot) {
        items.push(("Open folder", "folder-open", Action::Open(path.clone())));
    }
    if p.web_url.is_some() {
        items.push((
            "View online",
            "web-browser",
            Action::ViewOnline(p.name.clone()),
        ));
    }
    if !p.managed
        && let Some(path) = p.folder(snapshot)
    {
        items.push(("Unmount", "media-eject", Action::Unmount(path.clone())));
    }
    if p.managed {
        if p.update_service {
            items.push((
                "Update service…",
                "software-update-available",
                Action::Service(p.name.clone(), "confirm-update"),
            ));
        }
        if p.live.is_some() {
            items.push((
                "Restart service",
                "view-refresh",
                Action::Service(p.name.clone(), "restart"),
            ));
            items.push((
                "Stop service",
                "media-playback-stop",
                Action::Service(p.name.clone(), "stop"),
            ));
        } else {
            if p.auth_issue().is_some() {
                items.push((
                    "Stop service",
                    "media-playback-stop",
                    Action::Service(p.name.clone(), "stop"),
                ));
            }
            items.push((
                "Start service",
                "media-playback-start",
                Action::Service(p.name.clone(), "start"),
            ));
            items.push((
                "Disable startup…",
                "system-shutdown",
                Action::Service(p.name.clone(), "uninstall"),
            ));
        }
    }
    if p.configured && p.problem.is_none() && p.kind != "Local" {
        items.push((
            "Configure profile…",
            "preferences-system",
            Action::Setup(p.name.clone()),
        ));
    }
    if p.live.is_none() && p.problem.is_none() {
        if p.configured && !p.managed && p.mount.is_some() {
            items.push((
                "Mount",
                "media-playback-start",
                Action::Mount(p.name.clone()),
            ));
        }
        // Cloud profiles expose login startup in Configure profile.
        if p.can_install && !p.managed && p.kind == "Local" {
            items.push((
                "Install login service…",
                "system-run",
                Action::Service(p.name.clone(), "install"),
            ));
        }
        if !p.configured && p.kind != "Local" {
            items.push((
                "Recover profile…",
                "preferences-system",
                Action::Setup(p.name.clone()),
            ));
        }
    }
    if p.configured
        && !p.is_default
        && p.problem.is_none()
        && let Some(name) = &p.name
    {
        items.push((
            "Set as default",
            "emblem-favorite",
            Action::SetDefault(name.clone()),
        ));
    }
    if !p.configured && p.live.is_none() && !p.managed && !p.removal_identity.is_empty() {
        items.push((
            "Archive local data…",
            "package-x-generic",
            Action::ArchiveProfile(p.name.clone(), p.removal_identity.clone()),
        ));
    }
    if p.configured {
        items.push((
            "Remove profile…",
            "user-trash",
            Action::RemoveProfile(p.name.clone(), p.removal_identity.clone()),
        ));
    }
    items
}

fn profile_menu(p: &Profile, snapshot: &Snapshot) -> Item {
    let mut items = if p.problem.is_some() {
        vec![info(p.kind)]
    } else {
        vec![info(&format!("{}  ·  {} unsynced", p.kind, p.unsynced))]
    };
    items.extend(
        profile_actions(p, snapshot)
            .into_iter()
            .map(|(text, icon, action)| button(text, icon, action)),
    );
    Submenu {
        label: label(&format!("{}  ·  {}", p.label(), p.description())),
        icon_name: p.status().symbol().into(),
        submenu: items,
        ..Default::default()
    }
    .into()
}

impl Tray for Indicator {
    fn activate(&mut self, _: i32, _: i32, _: Option<String>) {
        let _ = self.events.try_send(Event::Action(Action::SyncStatus));
    }

    fn id(&self) -> String {
        "pilvora-tray".into()
    }

    fn title(&self) -> String {
        "Pilvora".into()
    }

    fn tray_unavailable(&self, _: ksni::Error) -> bool {
        let _ = self.events.try_send(Event::TrayAvailable(false));
        true
    }

    fn tray_available(&self) {
        let _ = self.events.try_send(Event::TrayAvailable(true));
    }

    fn menu_about_to_show(&mut self) {
        let _ = self.events.try_send(Event::Action(Action::Refresh));
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        [22, 32, 64]
            .map(|size| icon::cloud(self.snapshot.status(), size))
            .into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.title(),
            description: self.snapshot.summary(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<Item> {
        let mut items = vec![
            info(&format!("Pilvora  ·  {}", self.snapshot.summary())),
            button("Sync status…", "view-refresh", Action::SyncStatus),
            button("Manage profiles…", "preferences-system-users", Action::Show),
        ];
        match self.snapshot.folders.as_slice() {
            [] => (),
            [path] => items.push(button(
                "Open folder",
                "folder-open",
                Action::Open(path.clone()),
            )),
            paths => items.push(
                Submenu {
                    label: "Open folder".into(),
                    icon_name: "folder-open".into(),
                    submenu: paths
                        .iter()
                        .map(|path| {
                            button(
                                &path.display().to_string(),
                                "folder",
                                Action::Open(path.clone()),
                            )
                        })
                        .collect(),
                    ..Default::default()
                }
                .into(),
            ),
        }
        let mut cloud = self
            .snapshot
            .profiles
            .iter()
            .filter(|p| p.web_url.is_some());
        if let (Some(p), None) = (cloud.next(), cloud.next()) {
            items.push(button(
                "View online",
                "web-browser",
                Action::ViewOnline(p.name.clone()),
            ));
        }
        items.push(MenuItem::Separator);
        items.extend(
            self.snapshot
                .profiles
                .iter()
                .map(|p| profile_menu(p, &self.snapshot)),
        );
        items.push(button("Add profile…", "list-add", Action::Add));
        items.push(MenuItem::Separator);
        items.push(button(
            "Settings…",
            "preferences-system",
            Action::Preferences,
        ));
        items.push(button("Refresh", "view-refresh", Action::Refresh));
        items.push(button("Quit tray", "application-exit", Action::Quit));
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_clicks_are_delivered_without_touching_the_mount() {
        let (events, rx) = async_channel::unbounded();
        let mut tray = Indicator {
            snapshot: Snapshot::default(),
            events,
        };
        tray.activate(0, 0, None);
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::Action(Action::SyncStatus))
        ));
        for item in tray.menu() {
            if let MenuItem::Standard(item) = item
                && item.enabled
            {
                (item.activate)(&mut tray, None);
            }
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::Action(Action::SyncStatus))
        ));
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Show))));
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Add))));
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::Action(Action::Preferences))
        ));
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Refresh))));
        assert!(matches!(rx.try_recv(), Ok(Event::Action(Action::Quit))));
        assert!(rx.is_empty());
        for icon in tray.icon_pixmap() {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            assert!(icon.data.chunks_exact(4).any(|p| p[0] == 255));
        }
    }

    #[test]
    fn online_shortcut_targets_the_only_cloud_profile() {
        let (events, rx) = async_channel::unbounded();
        let mut tray = Indicator {
            snapshot: Snapshot::default(),
            events,
        };
        let cloud = Profile {
            name: Some("work".into()),
            web_url: Some("https://team.sharepoint.com/sites/Design".into()),
            ..Profile::default()
        };
        let local = Profile {
            kind: "Local",
            ..Profile::default()
        };
        let shortcut = |tray: &Indicator| {
            tray.menu().into_iter().find_map(|item| match item {
                MenuItem::Standard(button) if button.label == "View online" => Some(button),
                _ => None,
            })
        };
        tray.snapshot.profiles.push(local);
        assert!(shortcut(&tray).is_none());
        tray.snapshot.profiles.push(cloud.clone());
        (shortcut(&tray).unwrap().activate)(&mut tray, None);
        assert!(
            matches!(rx.try_recv(), Ok(Event::Action(Action::ViewOnline(Some(n)))) if n == "work")
        );
        tray.snapshot.profiles.push(Profile {
            name: Some("home".into()),
            ..cloud
        });
        assert!(shortcut(&tray).is_none());
        for p in &tray.snapshot.profiles {
            let actions = profile_actions(p, &tray.snapshot);
            assert_eq!(
                actions
                    .iter()
                    .any(|(_, _, action)| matches!(action, Action::ViewOnline(n) if n == &p.name)),
                p.web_url.is_some()
            );
        }
    }

    #[test]
    fn settings_are_available_for_mounted_and_stopped_cloud_profiles() {
        let mut profile = Profile {
            configured: true,
            can_install: true,
            kind: "OneDrive",
            ..Default::default()
        };
        let available = |p: &Profile| {
            profile_actions(p, &Snapshot::default())
                .iter()
                .any(|(label, _, a)| {
                    *label == "Configure profile…"
                        && matches!(a, Action::Setup(name) if *name == p.name)
                })
        };
        assert!(available(&profile));
        assert!(
            !profile_actions(&profile, &Snapshot::default())
                .iter()
                .any(|(_, _, a)| matches!(a, Action::Service(_, "install")))
        );
        profile.name = Some("work".into());
        profile.live = Some(Default::default());
        profile.managed = true;
        assert!(available(&profile));
        profile.kind = "Local";
        assert!(!available(&profile));
        profile.kind = "OneDrive";
        profile.configured = false;
        assert!(!available(&profile));
    }

    #[test]
    fn service_controls_follow_managed_profiles_only() {
        let mut profile = Profile {
            name: Some("work_team".into()),
            ..Profile::default()
        };
        let state = Snapshot::default();
        let actions = |p: &Profile| profile_actions(p, &state);
        assert!(
            actions(&profile)
                .iter()
                .all(|(_, _, a)| !matches!(a, Action::Service(..)))
        );
        profile.managed = true;
        assert!(
            matches!(&actions(&profile)[0].2, Action::Service(Some(name), "start") if name == "work_team")
        );
        assert!(matches!(
            actions(&profile)[1].2,
            Action::Service(_, "uninstall")
        ));
        profile.starting = Some(std::time::Instant::now());
        assert!(actions(&profile).is_empty());
        profile.starting = None;
        profile.startup_issue = Some(crate::auth_status::Issue::SignIn);
        assert!(matches!(actions(&profile)[0].2, Action::Service(_, "stop")));
        assert!(
            actions(&profile)
                .iter()
                .any(|(_, _, a)| matches!(a, Action::Setup(_)))
        );
        profile.live = Some(Default::default());
        let managed = actions(&profile);
        assert!(
            !managed
                .iter()
                .any(|(_, _, a)| matches!(a, Action::Setup(_)))
        );
        assert!(matches!(managed[0].2, Action::Service(_, "restart")));
        assert!(matches!(managed[1].2, Action::Service(_, "stop")));
        profile.update_service = true;
        assert!(matches!(&actions(&profile)[0].2,
            Action::Service(Some(name), "confirm-update") if name == "work_team"));
        profile.stopping = true;
        assert!(matches!(
            actions(&profile).as_slice(),
            [(_, _, Action::ShowProcesses(Some(name)))] if name == "work_team"
        ));
        profile.stopping = false;
        assert!(
            !managed
                .iter()
                .any(|(_, _, a)| matches!(a, Action::Service(_, "uninstall")))
        );
        profile.managed = false;
        assert!(actions(&profile).is_empty());
        assert_eq!(label(profile.label()), "work__team");
    }
}
