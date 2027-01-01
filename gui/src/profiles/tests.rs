use super::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use tempfile::tempdir;

fn paths(home: &Path) -> Paths {
    Paths {
        home: home.into(),
        config: home.join("config"),
        state: home.join("state"),
        override_state: None,
        counts: HashMap::new(),
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

const REPORT: &str = "Mounted for 60s | Graph: reachable | Retries: 0
Uploads: 2 active, 111 bytes remaining, 256 bytes transferred
Downloads: 0 active, 0 bytes remaining, 2048 bytes transferred
Cache hits: 3/4 (75.0%)\n";

#[test]
fn thumbnail_traffic_is_separate_from_original_downloads() {
    let mut p = Profile {
        live: Some(Activity::parse(REPORT).unwrap()),
        ..Default::default()
    };
    assert!(!crate::window::transfer_totals(&p).contains("Thumbnails"));
    p.live = Some(Activity::parse(&format!("{REPORT}Thumbnail bytes: 4096\n")).unwrap());
    let totals = crate::window::transfer_totals(&p);
    assert!(totals.contains("↓ 2.0 KiB received"));
    assert!(totals.contains("Thumbnails: 4.0 KiB received"));
}

#[test]
fn starting_survives_scans_until_the_profile_and_mount_are_ready() {
    let now = Instant::now();
    let mount = PathBuf::from("/mnt/work");
    let scan = || Snapshot {
        profiles: vec![Profile {
            managed: true,
            name: Some("work".into()),
            mount: Some(mount.clone()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut clicked = scan();
    clicked.profiles[0].starting = Some(now);
    assert_eq!(clicked.status(), Status::Busy);
    assert_eq!(clicked.summary(), "Starting service…");
    assert_eq!(clicked.profiles[0].description(), "Starting service…");

    let mut creating = scan();
    creating.profiles[0].problem = Some("Journal unavailable".into());
    let mut persistent = creating.clone();
    assert!(creating.track_starts(&clicked, now).is_empty());
    assert_eq!(creating.status(), Status::Busy);
    assert!(
        persistent
            .track_starts(&creating, now + Duration::from_secs(2))
            .is_empty()
    );
    assert_eq!(persistent.status(), Status::Error);
    assert!(!persistent.starting());

    let mut waiting = scan();
    waiting.folders.push(mount.clone());
    assert!(waiting.track_starts(&clicked, now).is_empty());
    assert!(waiting.starting());
    let mut socket = scan();
    socket.profiles[0].live = Some(Activity::default());
    assert!(socket.track_starts(&waiting, now).is_empty());
    assert!(socket.starting());
    let mut ready = scan();
    ready.profiles[0].live = Some(Activity::default());
    ready.folders.push(mount.clone());
    assert!(ready.track_starts(&socket, now).is_empty());
    assert!(!ready.starting());
    assert_eq!(ready.profiles[0].description(), "Mounted");

    let mut failed = scan();
    failed.profiles[0].startup_issue = Some(Issue::SignIn);
    assert!(failed.track_starts(&waiting, now).is_empty());
    assert!(!failed.starting());
    assert_eq!(failed.summary(), "Sign-in required");

    let mut late = scan();
    let deadline = now + Duration::from_secs(30);
    assert_eq!(late.track_starts(&waiting, deadline), ["work"]);
    assert!(!late.starting());
    assert!(scan().track_starts(&late, deadline).is_empty());
}

#[test]
fn auth_status_survives_delta_updates_and_distinguishes_connectivity() {
    let mut profile = Profile::default();
    for (line, issue, status) in [
        (
            "Authentication: sign-in required",
            Some(Issue::SignIn),
            Status::Error,
        ),
        (
            "Authentication: check keyring",
            Some(Issue::Keyring),
            Status::Error,
        ),
        (
            "Authentication: refresh retry pending",
            Some(Issue::Retrying),
            Status::Waiting,
        ),
        (
            "Authentication: refresh unavailable",
            Some(Issue::Temporary),
            Status::Waiting,
        ),
        ("Authentication: private details", None, Status::Busy),
        ("", None, Status::Busy),
    ] {
        profile.live = Some(
            Activity::parse(&format!(
                "{REPORT}Delta: last success never | checking\n{line}\n"
            ))
            .unwrap(),
        );
        assert!(profile.live.as_ref().unwrap().delta.is_some());
        assert_eq!(profile.auth_issue(), issue);
        assert_eq!(profile.status(), status);
        if let Some(issue) = issue {
            assert_eq!(profile.description(), issue.title());
        }
        assert!(!profile.description().contains("private"));
    }
}

#[test]
fn disk_pressure_warns_without_exposing_paths_and_clears_on_recovery() {
    let mut profile = Profile::default();
    for (level, expected) in [
        ("low", Status::Waiting),
        ("critical", Status::Error),
        ("deferred", Status::Waiting),
    ] {
        profile.live = Some(Activity::parse(&format!("{REPORT}Local space: {level}\n")).unwrap());
        assert_eq!(profile.status(), expected);
        assert!(profile.description().contains("disk"));
    }
    profile.live = Some(
        Activity::parse(&format!(
            "{REPORT}Local space: critical\nLocal space: deferred\n"
        ))
        .unwrap(),
    );
    assert_eq!(profile.status(), Status::Error);
    assert!(profile.description().contains("out of date"));
    profile.live = Some(Activity::parse(REPORT).unwrap());
    assert!(profile.live.unwrap().space.is_none());
}

#[test]
fn pin_progress_keeps_the_profile_busy_between_transfers() {
    let mut profile = Profile::default();
    let parse = |fields: &str| Activity::parse(&format!("{REPORT}Pin: {fields}\n")).unwrap();
    assert!(parse("3 6 5 0").pin.is_none());
    assert!(parse("3 5 5 1").pin.is_none());
    assert!(parse("3 0 0 0").pin.unwrap().caption.contains("Scanning"));
    let mut activity = parse("3 4 8 1");
    activity.uploads = 0;
    activity.downloads = 0;
    let pin = activity.pin.as_ref().unwrap();
    assert_eq!(pin.row, 3);
    assert!(pin.caption.contains("4/8 files ready · 1 failed"));
    profile.live = Some(activity);
    assert_eq!(profile.status(), Status::Busy);
}

#[test]
fn delta_status_is_optional_and_distinguishes_checks_from_retries() {
    let parse = |line: &str| Activity::parse(&format!("{REPORT}{line}\n")).unwrap().delta;
    assert!(parse("").is_none());
    assert!(parse("Delta: last success invalid | interval 300s").is_none());
    assert!(parse("Delta: last success never | interval NaNs").is_none());
    assert_eq!(
        parse("Delta: last success never | checking").unwrap(),
        "No successful delta check yet    ·    Checking…"
    );
    let time = "2026-01-01T12:00:00Z";
    let local = gtk::glib::DateTime::from_iso8601(time, None)
        .unwrap()
        .to_local()
        .unwrap()
        .format("%H:%M:%S")
        .unwrap();
    for (phase, expected) in [
        ("interval 5s", "Interval 5 s"),
        ("interval 300s", "Interval 5 min"),
        ("retry delay 120s", "Check failed · Retry delay 2 min"),
    ] {
        let caption = parse(&format!("Delta: last success {time} | {phase}")).unwrap();
        assert!(caption.contains(local.as_str()));
        assert!(caption.ends_with(expected));
    }
}

#[test]
fn reads_activity_from_a_private_profile_socket() {
    let home = tempdir().unwrap();
    let mut paths = paths(home.path());
    let state = home.path().join("cache/profiles/work_docs");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    write(
        &paths.config.join("pilvora/profiles/work_docs.toml"),
        "mountpoint = '~/Work Docs'\ndrive_id = 'b!test'\nstate = '~/cache'\nremember = true\n",
    );
    write(
        &paths.config.join("systemd/user/pilvora@work_docs.service"),
        "# Managed by pilvora service install\n[Unit]\n",
    );
    let dir = File::open(&state).unwrap();
    let marker = state.join(auth_status::STARTUP);
    let other = state.join("other");
    write(&other, Issue::Keyring.line());
    std::os::unix::fs::symlink(&other, &marker).unwrap();
    // The aggregate also sees unrelated FUSE mounts in /proc/self/mountinfo.
    assert_eq!(paths.scan().profiles[0].status(), Status::Stopped);
    fs::remove_file(&marker).unwrap();
    write(&marker, "Authentication: untrusted details");
    assert_eq!(paths.scan().profiles[0].status(), Status::Stopped);
    write(&marker, Issue::SignIn.line());
    let startup = paths.scan();
    assert_eq!(startup.status(), Status::Error);
    assert_eq!(startup.summary(), "Sign-in required");
    assert!(startup.profiles[0].live.is_none());
    let listener =
        UnixListener::bind(format!("/proc/self/fd/{}/activity.sock", dir.as_raw_fd())).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(REPORT.as_bytes()).unwrap();
    });
    let snapshot = paths.scan();
    let p = &snapshot.profiles[0];
    assert_eq!(p.label(), "work_docs");
    assert_eq!(p.mount, Some(home.path().join("Work Docs")));
    assert_eq!(p.kind, "SharePoint");
    assert_eq!(
        p.web_url.as_deref(),
        Some("https://www.microsoft365.com/launch/sharepoint")
    );
    assert!(p.managed && p.configured && p.can_install);
    assert_eq!(p.status(), Status::Busy);
    let activity = p.live.as_ref().unwrap();
    assert_eq!((activity.uploads, activity.downloads), (2, 0));
    assert_eq!((activity.sent, activity.received), (256, 2048));
    server.join().unwrap();
    File::open(&marker)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    assert_eq!(paths.scan().profiles[0].status(), Status::Stopped);
    assert!(!state.join("index.sqlite").exists());
}

#[test]
fn delete_notices_follow_the_mounted_folder_without_inflating_pending_counts() -> Result<()> {
    let home = tempdir()?;
    let mut paths = paths(home.path());
    fs::create_dir_all(paths.state.join("profiles/default"))?;
    fs::set_permissions(
        paths.state.join("profiles/default"),
        fs::Permissions::from_mode(0o700),
    )?;
    let db = Connection::open(paths.state.join("profiles/default/index.sqlite"))?;
    db.execute_batch(
        "CREATE TABLE files(state);
         CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/A');
         CREATE TABLE pins(path,complete); INSERT INTO pins VALUES('/A',0),('/A/sub',0),('/A/done',1),('/AB/outside',0);
         CREATE TABLE pending_deletes(state); INSERT INTO pending_deletes VALUES('queued'),('recycling');
         CREATE TABLE delete_notices(path,at);
         INSERT INTO delete_notices VALUES('/A/kept',unixepoch()),('/AB/other',unixepoch()),('/A/expired',0);"
    )?;
    let snapshot = paths.scan();
    let p = &snapshot.profiles[0];
    assert_eq!((p.unsynced, p.cancelled, p.conflicts), (2, 1, 0));
    assert_eq!(p.incomplete_pins, 2);
    Ok(())
}

#[test]
fn empty_state_directory_does_not_offer_sync_status() {
    let home = tempdir().unwrap();
    let mut paths = paths(home.path());
    write(
        &paths.config.join("pilvora/profiles/default.toml"),
        "mountpoint = '~/Drive'",
    );
    fs::create_dir_all(paths.state.join("profiles/default")).unwrap();
    fs::set_permissions(
        paths.state.join("profiles/default"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let snapshot = paths.scan();
    assert!(snapshot.profiles[0].problem.is_none());
    assert!(snapshot.profiles[0].state.is_none());
}

#[test]
fn existing_journal_reports_conflicts_without_running_recovery() {
    let home = tempdir().unwrap();
    let mut paths = paths(home.path());
    let dir = paths.state.join("profiles/personal");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let db = Connection::open(dir.join("index.sqlite")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
        CREATE TABLE files (state TEXT);
        INSERT INTO files VALUES ('clean'), ('editing'), ('pending'), ('queued');",
    )
    .unwrap();
    let first = paths.scan();
    let p = &first.profiles[0];
    assert!(!p.configured);
    assert_eq!((p.unsynced, p.conflicts), (3, 0));
    assert_eq!(p.status(), Status::Waiting);
    assert!(paths.scan().profiles == first.profiles);
    let copy = dir.join("shared-edits/edit-private");
    fs::create_dir_all(&copy).unwrap();
    let active = File::create(copy.join("data")).unwrap();
    active.try_lock().unwrap();
    assert!(paths.scan().profiles == first.profiles);
    active.unlock().unwrap();
    let recovered = paths.scan();
    let p = &recovered.profiles[0];
    assert_eq!((p.unsynced, p.conflicts, p.shared_recovery), (4, 0, 1));
    assert_eq!(p.status(), Status::Error);
    fs::remove_dir_all(copy).unwrap();
    assert!(paths.scan().profiles == first.profiles);
    db.execute_batch("INSERT INTO files VALUES ('conflict'), ('interrupted');")
        .unwrap();
    let next = paths.scan();
    let p = &next.profiles[0];
    assert_eq!((p.unsynced, p.conflicts), (5, 2));
    assert_eq!(next.status(), Status::Error);
    db.execute_batch(
        "CREATE TABLE pending_dirs (state TEXT);
         INSERT INTO pending_dirs VALUES ('queued'), ('creating'), ('pending'), ('conflict');",
    )
    .unwrap();
    let next = paths.scan();
    let p = &next.profiles[0];
    assert_eq!((p.unsynced, p.conflicts), (9, 3));
    db.execute_batch(
        "CREATE TABLE pending_moves (state TEXT);
         INSERT INTO pending_moves VALUES ('moving'), ('queued'), ('conflict');",
    )
    .unwrap();
    let next = paths.scan();
    let p = &next.profiles[0];
    assert_eq!((p.unsynced, p.conflicts), (12, 4));
    assert_eq!(p.state.as_ref(), Some(&dir));
    db.execute_batch("DELETE FROM files WHERE state!='editing';")
        .unwrap();
    assert_eq!(paths.scan().status(), Status::Error);
    assert!(!dir.join("lock").exists());
    let editing: i64 = db
        .query_row(
            "SELECT count(*) FROM files WHERE state='editing'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(editing, 1);
}

#[test]
fn browser_links_follow_the_cache_scope_and_reject_untrusted_links() -> Result<()> {
    let home = tempdir()?;
    let mut paths = paths(home.path());
    let config = paths.config.join("pilvora/profiles/default.toml");
    write(&config, "tenant = 'organizations'");
    fs::create_dir_all(paths.state.join("profiles/default"))?;
    fs::set_permissions(
        paths.state.join("profiles/default"),
        fs::Permissions::from_mode(0o700),
    )?;
    let db = Connection::open(paths.state.join("profiles/default/index.sqlite"))?;
    db.execute_batch(
        "CREATE TABLE files(state TEXT);
         CREATE TABLE mount_scope(singleton INTEGER, identity TEXT, path TEXT);
         INSERT INTO mount_scope VALUES(1,'folder','/Work');",
    )?;
    let mut link = || {
        let profile = paths.scan().profiles.remove(0);
        assert!(profile.problem.is_none());
        profile.web_url
    };
    let fallback = Some("https://www.microsoft365.com/launch/onedrive");
    assert_eq!(link().as_deref(), fallback);
    db.execute_batch(
        "CREATE TABLE mount_web(singleton INTEGER, identity TEXT, url TEXT);
         INSERT INTO mount_web VALUES(1,'folder','https://team-my.sharepoint.com/Work');",
    )?;
    assert_eq!(
        link().as_deref(),
        Some("https://team-my.sharepoint.com/Work")
    );
    db.execute_batch(
        "CREATE TABLE setup_pending(singleton INTEGER); INSERT INTO setup_pending VALUES(1);",
    )?;
    assert_eq!(link().as_deref(), fallback);
    db.execute("DELETE FROM setup_pending", [])?;
    assert_eq!(
        link().as_deref(),
        Some("https://team-my.sharepoint.com/Work")
    );
    db.execute("UPDATE mount_scope SET identity='other'", [])?;
    assert_eq!(link().as_deref(), fallback);
    db.execute(
        "UPDATE mount_web SET identity='other',url='file:///tmp/notes'",
        [],
    )?;
    assert_eq!(link().as_deref(), fallback);
    db.execute(
        "UPDATE mount_web SET url='https://onedrive.live.com/?id=abc'",
        [],
    )?;
    write(&config, "local = '~/sandbox'");
    assert_eq!(link(), None);
    Ok(())
}

#[test]
fn unsafe_profile_does_not_hide_other_profiles_or_leak_its_contents() {
    let home = tempdir().unwrap();
    let mut paths = paths(home.path());
    let config = paths.config.join("pilvora");
    write(
        &config.join("profiles/Default.toml"),
        "mountpoint = '~/Drive'",
    );
    write(&config.join("profiles/bad.toml"), "client_id = broken");
    write(&config.join("profiles/bad.name.toml"), "");
    write(&config.join("profiles/other.toml"), "local = '~/sandbox'");
    write(
        &paths.config.join("systemd/user/pilvora@other.service"),
        "[Unit]\n",
    );
    let snapshot = paths.scan();
    assert_eq!(
        snapshot
            .profiles
            .iter()
            .map(Profile::label)
            .collect::<Vec<_>>(),
        ["Default", "bad", "other"]
    );
    assert_eq!(snapshot.profiles[0].status(), Status::Stopped);
    assert_eq!(
        snapshot.profiles[0].web_url.as_deref(),
        Some("https://onedrive.live.com/?id=root")
    );
    assert!(snapshot.profiles[1..].iter().all(|p| p.web_url.is_none()));
    assert_eq!(snapshot.profiles[1].description(), "Check configuration");
    assert!(!snapshot.profiles[2].managed);
    assert_eq!(snapshot.profiles[2].kind, "Local");
    assert!(!paths.state.exists());
}

#[test]
fn statuses_distinguish_network_failure_from_idle_and_prioritize_conflicts() {
    let mut profile = Profile {
        live: Some(Activity::parse(&REPORT.replace("reachable", "connection failed")).unwrap()),
        ..Profile::default()
    };
    assert_eq!(profile.description(), "Connection failed");
    assert_eq!(profile.status(), Status::Waiting);
    for source in ["Write-back", "Network"] {
        profile.live = Some(Activity::parse(&format!("{REPORT}{source}: reconnecting\n")).unwrap());
        assert_eq!(profile.status(), Status::Waiting);
        assert!(profile.description().contains("Reconnecting"));
    }
    profile.live = Some(
        Activity::parse(
            &REPORT
                .replace("reachable", "no requests")
                .replace("2 active", "0 active"),
        )
        .unwrap(),
    );
    assert_eq!(profile.status(), Status::Idle);
    profile.live.as_mut().unwrap().offline = true;
    assert_eq!(profile.description(), "Offline");
    profile.conflicts = 1;
    assert_eq!(profile.status(), Status::Error);
    profile.live.as_mut().unwrap().auth = Some(Issue::Temporary);
    assert_eq!(profile.description(), "1 edit to review");
    assert_eq!(profile.status(), Status::Error);
    profile.live.as_mut().unwrap().auth = Some(Issue::SignIn);
    assert_eq!(profile.description(), "Sign-in required");
    profile.shared_recovery = 1;
    assert!(profile.description().contains("Shared file recovery"));
    assert!(Activity::parse("unrecognized\n").is_err());
}

#[test]
fn setup_rejects_a_different_profile_or_replaced_mount_at_the_same_path() {
    assert!(same_setup_mount(42, 210, 210, Some(42)));
    assert!(!same_setup_mount(42, 210, 211, Some(42)));
    assert!(!same_setup_mount(42, 210, 210, Some(43)));
    assert!(!same_setup_mount(42, 210, 210, None));
}

#[test]
fn only_offer_our_own_fuse_roots() {
    let line = r"42 33 0:99 / /home/user/My\040Drive\134040 rw,nosuid - fuse pilvora rw,user_id=1000,group_id=1000";
    let uid = "user_id=1000";
    assert_eq!(
        mount_entry(line, uid),
        Some((42, PathBuf::from(r"/home/user/My Drive\040")))
    );
    assert_eq!(mount_entry(line, "user_id=100"), None);
    assert_eq!(mount_entry(&line.replace(" / ", " /subdir "), uid), None);
    assert_eq!(mount_entry(&line.replace("pilvora", "other"), uid), None);
}
#[test]
fn private_copy_migration_survives_a_broken_journal() -> Result<()> {
    let dir = tempdir()?;
    let mut paths = paths(dir.path());
    let package = dir.path().join("package");
    write(&package, "release");
    write(
        &paths.config.join("pilvora/profiles/default.toml"),
        "mountpoint = '~/mount'\nremember = true\n",
    );
    write(
        &paths.config.join("systemd/user/pilvora@default.service"),
        "# Managed by pilvora service install\n",
    );
    write(
        &paths.home.join(".local/lib/pilvora/pilvora@default"),
        "copy",
    );
    write(
        &paths.state.join("profiles/default/index.sqlite"),
        "invalid",
    );
    fs::set_permissions(
        paths.state.join("profiles/default"),
        fs::Permissions::from_mode(0o700),
    )?;
    for pkg in [None, Some(package.as_path())] {
        let mut p = Profile {
            name: Some("default".into()),
            ..Default::default()
        };
        assert_eq!(
            paths.read_profile(&mut p, pkg).unwrap_err().to_string(),
            "Journal unavailable"
        );
        assert_eq!(p.update_service, pkg.is_some());
    }
    Ok(())
}

#[test]
fn service_upgrade_detects_copies_and_running_replaced_executables() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let package = dir.path().join("client");
    let link = dir.path().join("service");
    std::fs::write(&package, "release")?;
    std::fs::copy(&package, &link)?;
    let unit = "pilvora@work.service";
    assert!(super::needs_update(&link, &package, unit, None));
    std::fs::remove_file(&link)?;
    std::os::unix::fs::symlink(&package, &link)?;
    let peer = dir.path();
    std::fs::hard_link(&package, peer.join("exe"))?;
    let groups = peer.join("cgroup");
    std::fs::write(&groups, format!("0::/app.slice/{unit}\n"))?;
    let stale = || super::needs_update(&link, &package, unit, Some(peer));
    assert!(!stale());
    let next = dir.path().join("next");
    std::fs::write(&next, "next release")?;
    std::fs::rename(next, &package)?;
    assert!(stale());
    std::fs::write(&groups, "0::/app.slice/terminal.scope\n")?;
    assert!(!stale());
    assert!(!super::needs_update(&link, &package, unit, None));
    Ok(())
}

#[test]
fn removal_requires_a_stopped_profile_with_a_clean_journal() {
    let mut p = Profile {
        configured: true,
        ..Default::default()
    };
    assert!(p.removal_blocker().is_some());
    p.state = Some("state".into());
    assert!(p.removal_blocker().is_none());
    p.unsynced = 1;
    assert!(p.removal_blocker().unwrap().contains("previously selected"));
    p.shared_recovery = 1;
    assert!(p.removal_blocker().unwrap().contains("recovery copies"));
    p.shared_recovery = 0;
    p.unsynced = 0;
    for blocked in [
        Profile {
            managed: true,
            ..p.clone()
        },
        Profile {
            live: Some(Default::default()),
            ..p.clone()
        },
        Profile {
            unsynced: 1,
            ..p.clone()
        },
        Profile {
            problem: Some("journal".into()),
            ..p.clone()
        },
        Profile {
            incomplete_pins: 1,
            ..p.clone()
        },
        Profile {
            cancelled: 1,
            ..p.clone()
        },
        Profile {
            shared_recovery: 1,
            ..p.clone()
        },
    ] {
        assert!(blocked.removal_blocker().is_some());
    }
}

#[test]
fn removal_identifies_profiles_even_when_names_differ_only_in_case() {
    let mut profile = Profile {
        mount: Some("fixture-folder".into()),
        ..Default::default()
    };
    profile.name = Some("default".into());
    let lower = profile.removal_title();
    profile.name = Some("Default".into());
    let named = profile.removal_title();
    assert_ne!(lower, named);
    assert!(lower.contains("fixture-folder") && named.contains("fixture-folder"));
}

#[test]
fn named_defaults_and_archived_profiles_follow_the_cli_layout() -> Result<()> {
    use crate::{Action, tray::profile_actions};
    let home = tempdir()?;
    let mut paths = paths(home.path());
    let config = paths.config.join("pilvora");
    write(&config.join("profiles/work.toml"), "");
    write(&config.join("profiles/default.toml"), "");
    write(&config.join("default-profile"), "work\n");
    for name in ["personal", ".archived-other"] {
        let dir = paths.state.join("profiles").join(name);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Connection::open(dir.join("index.sqlite"))?
            .execute_batch("CREATE TABLE files(state TEXT)")?;
    }
    let snapshot = paths.scan();
    assert_eq!(snapshot.profiles.len(), 3);
    assert!(snapshot.archived.contains("other"));
    let selected = snapshot.profiles.iter().find(|p| p.is_default).unwrap();
    assert_eq!(selected.label(), "work");
    let actions = |p: &Profile| profile_actions(p, &snapshot);
    assert!(
        !actions(selected)
            .iter()
            .any(|a| matches!(a.2, Action::SetDefault(_)))
    );
    assert!(
        actions(&snapshot.profiles[0])
            .iter()
            .any(|a| matches!(&a.2,Action::SetDefault(n) if n=="default"))
    );
    let orphan = &snapshot.profiles[1];
    assert!(
        actions(orphan)
            .iter()
            .any(|a| matches!(a.2, Action::Setup(_)))
    );
    assert!(
        actions(orphan)
            .iter()
            .any(|a| matches!(a.2, Action::ArchiveProfile(..)))
    );
    assert!(
        !actions(orphan)
            .iter()
            .any(|a| matches!(a.2, Action::RemoveProfile(..)))
    );
    write(
        &paths.state.join("profiles/personal/index.sqlite"),
        "unsupported",
    );
    let broken = paths.scan();
    assert!(broken.profiles[1].problem.is_some());
    assert!(
        actions(&broken.profiles[1])
            .iter()
            .any(|a| matches!(a.2, Action::ArchiveProfile(..)))
    );
    write(&config.join("config.toml"), "");
    assert!(paths.scan().migration.is_some());
    Ok(())
}

#[test]
fn sharing_link_profile_has_its_own_kind_and_no_drive_root_link() {
    let home = tempdir().unwrap();
    let mut paths = paths(home.path());
    write(
        &paths.config.join("pilvora/profiles/shared.toml"),
        "mountpoint='~/Shared'\nremember=true\n[link_target]\ndrive='owner'\nfolder='rootid'\nuser='reader'",
    );
    let snapshot = paths.scan();
    let profile = snapshot
        .profiles
        .iter()
        .find(|p| p.label() == "shared")
        .unwrap();
    assert_eq!(profile.kind, "Shared folder");
    assert!(profile.web_url.is_none());
    assert!(profile.can_install);
}
