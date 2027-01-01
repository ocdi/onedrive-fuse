use anyhow::Result;
use pilvora::cache::Cache;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn client(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pilvora"));
    cmd.env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"));
    cmd
}

fn save(path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, "local = '~/source'\n")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[test]
fn implicit_profile_uses_named_paths_and_ambiguous_import_needs_a_choice() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let run = |args: &[&str]| {
        client(root)
            .args(args)
            .output()
            .map(|out| out.status.success())
    };
    let state = root.join(".local/state/pilvora");
    let config = root.join("config/pilvora/profiles");
    assert!(run(&["status"])?);
    assert!(state.join("profiles/default/index.sqlite").is_file());
    assert!(!state.join("index.sqlite").exists());
    save(&config.join("work.toml"))?;
    assert!(run(&["status"])?);
    assert!(state.join("profiles/work/index.sqlite").is_file());
    save(&config.join("default.toml"))?;
    assert!(!run(&["status"])?);
    assert!(!run(&["--profile", "missing", "set-default"])?);
    assert!(run(&["--profile", "work", "set-default"])?);
    let busy = Cache::open(&state.join("profiles/default"), 0)?;
    assert!(run(&["status"])?);
    assert!(run(&["--profile", "default", "set-default"])?);
    assert!(!run(&["remove-profile", "--confirm"])?);
    drop(busy);
    assert!(run(&["remove-profile", "--confirm"])?);
    assert!(run(&["status"])?);
    assert!(!state.join("profiles/default/index.sqlite").exists());
    assert!(!root.join("config/pilvora/default-profile").exists());
    Ok(())
}

#[test]
fn migration_refuses_collisions_and_busy_state_then_preserves_siblings() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let state = root.join(".local/state/pilvora");
    let config = root.join("config/pilvora");
    save(&config.join("config.toml"))?;
    save(&config.join("profiles/default.toml"))?;
    let busy = Cache::open(&state, 0)?;
    fs::create_dir_all(state.join("profiles/other"))?;
    fs::write(state.join("profiles/other/data"), "sibling")?;
    fs::create_dir_all(state.join("local-only/dir"))?;
    fs::write(state.join("local-only/dir/data"), "saved")?;
    let migrate = |name| {
        client(root)
            .args(["--profile", name, "migrate-profile", "--confirm"])
            .output()
            .map(|out| out.status.success())
    };
    assert!(!client(root).arg("status").output()?.status.success());
    assert!(!migrate("home")?);
    drop(busy);
    assert!(!migrate("default")?);
    assert!(!migrate("other")?);
    assert!(state.join("index.sqlite").is_file());
    assert!(migrate("home")?);
    assert!(!state.join("index.sqlite").exists());
    assert!(!config.join("config.toml").exists());
    assert!(config.join("profiles/home.toml").is_file());
    assert!(state.join("profiles/home/index.sqlite").is_file());
    assert_eq!(
        fs::read(state.join("profiles/home/local-only/dir/data"))?,
        b"saved"
    );
    assert_eq!(fs::read(state.join("profiles/other/data"))?, b"sibling");
    assert_eq!(
        fs::read_to_string(config.join("default-profile"))?.trim(),
        "home"
    );
    assert!(client(root).arg("status").output()?.status.success());
    Ok(())
}

#[test]
fn archive_requires_stopped_orphan_and_never_overwrites_an_archive() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let profiles = root.join(".local/state/pilvora/profiles");
    let state = profiles.join("personal");
    let busy = Cache::open(&state, 0)?;
    fs::write(state.join("files/valuable"), "unsynced")?;
    let run = |args: &[&str]| {
        client(root)
            .args(["--profile", "personal", "archive-profile"])
            .args(args)
            .output()
            .map(|out| out.status.success())
    };
    assert!(!run(&["--confirm"])?);
    drop(busy);
    let path = root.join("config/pilvora/profiles/personal.toml");
    save(&path)?;
    assert!(!run(&["--confirm"])?);
    fs::remove_file(path)?;
    assert!(!run(&[])?);
    assert!(!run(&["--confirm", "--expected-profile", "stale"])?);
    assert!(run(&["--confirm"])?);
    assert!(!state.exists());
    for command in ["status", "setup"] {
        let out = client(root)
            .args(["--profile", "personal", command])
            .output()?;
        assert!(String::from_utf8(out.stderr)?.contains("reserved"));
    }
    assert!(!state.exists());
    fs::create_dir(&state)?;
    fs::write(state.join("index.sqlite"), "other")?;
    assert!(!run(&["--confirm"])?);
    assert_eq!(
        fs::read(profiles.join(".archived-personal/files/valuable"))?,
        b"unsynced"
    );
    assert!(state.join("index.sqlite").exists());
    Ok(())
}

#[test]
fn setup_keeps_the_first_profile_selected_when_adding_a_second() -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let home = tempfile::tempdir()?;
    let root = home.path();
    for name in ["work", "default"] {
        let mut setup = client(root)
            .args(["--profile", name, "setup"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        setup
            .stdin
            .take()
            .unwrap()
            .write_all(b"\n\n\n\n\n\n\n\n\n\n")?;
        assert!(setup.wait()?.success());
    }
    let marker = root.join("config/pilvora/default-profile");
    assert_eq!(fs::read_to_string(&marker)?.trim(), "work");
    assert!(client(root).arg("status").output()?.status.success());
    assert!(
        root.join(".local/state/pilvora/profiles/work/index.sqlite")
            .exists()
    );
    fs::write(&marker, "../escape")?;
    assert!(!client(root).arg("status").output()?.status.success());
    assert!(
        client(root)
            .args(["--profile", "default", "set-default"])
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(marker)?.trim(), "default");
    Ok(())
}

#[test]
fn state_only_migration_keeps_the_custom_base_and_never_creates_settings() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let state = root.join("custom");
    drop(Cache::open(&state, 0)?);
    let run = |args: &[&str]| {
        client(root)
            .arg("--state")
            .arg(&state)
            .args(["--profile", "personal"])
            .args(args)
            .output()
            .map(|out| out.status.success())
    };
    assert!(!run(&["migrate-profile"])?);
    fs::create_dir(state.join(".migrating"))?;
    assert!(!run(&["migrate-profile", "--confirm"])?);
    fs::remove_dir(state.join(".migrating"))?;
    let migrated = client(root)
        .arg("--state")
        .arg(&state)
        .args(["--profile", "personal", "migrate-profile", "--confirm"])
        .output()?;
    assert!(migrated.status.success());
    assert!(String::from_utf8(migrated.stdout)?.contains("--state BASE"));
    assert!(state.join("profiles/personal/index.sqlite").is_file());
    assert!(!root.join("config/pilvora/profiles/personal.toml").exists());
    use std::{io::Write, process::Stdio};
    let mut setup = client(root)
        .arg("--state")
        .arg(&state)
        .args(["--profile", "personal", "setup"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    setup
        .stdin
        .take()
        .unwrap()
        .write_all(b"\n\n/\n\n\nn\n\n-\n")?;
    assert!(setup.wait()?.success());
    let saved: toml::Value = toml::from_str(&fs::read_to_string(
        root.join("config/pilvora/profiles/personal.toml"),
    )?)?;
    assert_eq!(saved["state"].as_str(), state.to_str());
    assert!(client(root).arg("status").output()?.status.success());
    assert!(!state.join("index.sqlite").exists());
    Ok(())
}

#[test]
fn interrupted_migration_can_only_resume_with_the_original_files_and_name() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let home = tempfile::tempdir()?;
    let root = home.path();
    let config = root.join("config/pilvora");
    let old = config.join("config.toml");
    save(&old)?;
    let target = root.join(".local/state/pilvora/profiles/home");
    drop(Cache::open(&target, 0)?);
    let cfg = old.metadata()?;
    let db = target.join("index.sqlite").metadata()?;
    let marker = config.join(".profile-migration");
    fs::write(
        &marker,
        format!(
            "home\n{}:{}\n{}:{}\n",
            cfg.dev(),
            cfg.ino(),
            db.dev(),
            db.ino()
        ),
    )?;
    let migrate = |name| {
        client(root)
            .args(["--profile", name, "migrate-profile", "--confirm"])
            .output()
    };
    assert!(!migrate("wrong")?.status.success());
    assert!(
        !client(root)
            .args(["--profile", "home", "status"])
            .output()?
            .status
            .success()
    );
    let setup = client(root)
        .args(["--profile", "home", "desktop-setup"])
        .output()?;
    assert!(String::from_utf8(setup.stdout)?.contains("Resume the interrupted migration"));
    assert!(migrate("home")?.status.success());
    assert!(!marker.exists());
    assert_eq!(
        config.join("profiles/home.toml").metadata()?.ino(),
        cfg.ino()
    );
    assert_eq!(target.join("index.sqlite").metadata()?.ino(), db.ino());
    Ok(())
}

#[test]
fn unmigrated_custom_state_blocks_named_removal_and_archival() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let config = root.join("config/pilvora");
    let path = config.join("profiles/work.toml");
    save(&path)?;
    save(&config.join("config.toml"))?;
    let state = root.join(".local/state/pilvora/profiles/work");
    drop(Cache::open(&state, 0)?);
    fs::write(
        config.join("config.toml"),
        "state = '~/.local/state/pilvora/profiles/work'\n",
    )?;
    let result = client(root)
        .args(["--profile", "home", "migrate-profile", "--confirm"])
        .output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr)?.contains("Another saved profile"));
    assert!(state.join("index.sqlite").is_file());
    assert!(!state.join("profiles").exists());
    for command in ["remove-profile", "archive-profile"] {
        let output = client(root)
            .args(["--profile", "work", command, "--confirm"])
            .output()?;
        assert!(String::from_utf8(output.stderr)?.contains("Migrate the unnamed profile"));
        assert!(state.join("index.sqlite").is_file());
        if path.exists() {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[test]
fn migration_compares_relative_overrides_to_the_saved_absolute_base() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let old = root.join("config/pilvora/config.toml");
    save(&old)?;
    fs::write(&old, "state = '~/cache'\n")?;
    drop(Cache::open(&root.join("cache"), 0)?);
    let migrate = |base: &str| {
        client(root)
            .current_dir(root)
            .args([
                "--profile",
                "home",
                "--state",
                base,
                "migrate-profile",
                "--confirm",
            ])
            .output()
    };
    assert!(!migrate("./other")?.status.success());
    assert!(old.exists());
    assert!(migrate("./cache")?.status.success());
    assert!(root.join("cache/profiles/home/index.sqlite").is_file());
    Ok(())
}

#[test]
fn settings_only_migration_resumes_after_default_selection_fails() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let config = root.join("config/pilvora");
    save(&config.join("config.toml"))?;
    let selector = config.join("default-profile");
    fs::create_dir(&selector)?;
    let migrate = |name: &str| {
        client(root)
            .args(["--profile", name, "migrate-profile", "--confirm"])
            .output()
    };
    assert!(!migrate("home")?.status.success());
    assert!(config.join("profiles/home.toml").exists());
    fs::remove_dir(&selector)?;
    assert!(!migrate("other")?.status.success());
    assert!(migrate("home")?.status.success());
    assert_eq!(fs::read_to_string(selector)?.trim(), "home");
    assert!(!config.join(".profile-migration").exists());
    assert!(!root.join(".local/state/pilvora").exists());
    Ok(())
}

#[test]
fn orphan_without_files_still_checks_for_shared_journals_before_archive() -> Result<()> {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir()?;
    let root = home.path();
    let profiles = root.join(".local/state/pilvora/profiles");
    let orphan = profiles.join("orphan");
    let sibling = profiles.join("work");
    save(&root.join("config/pilvora/profiles/work.toml"))?;
    drop(Cache::open(&orphan, 0)?);
    fs::remove_dir(orphan.join("files"))?;
    fs::create_dir_all(sibling.join("files"))?;
    let link = sibling.join("index.sqlite");
    symlink(orphan.join("index.sqlite"), &link)?;
    let archive = || {
        client(root)
            .args(["--profile", "orphan", "archive-profile", "--confirm"])
            .output()
    };
    let blocked = archive()?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8(blocked.stderr)?.contains("uses this sync journal"));
    fs::remove_file(&link)?;
    fs::write(&link, b"unrelated")?;
    assert!(archive()?.status.success());
    assert!(profiles.join(".archived-orphan/index.sqlite").exists());
    assert_eq!(fs::read(link)?, b"unrelated");
    Ok(())
}
