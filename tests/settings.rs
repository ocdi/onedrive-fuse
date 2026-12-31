use anyhow::Result;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

fn client(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_onedrive-fuse"));
    cmd.env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("ONEDRIVE_FUSE_STATE")
        .env_remove("ONEDRIVE_TENANT")
        .env_remove("ONEDRIVE_CLIENT_ID")
        .args(["--profile", "personal"]);
    cmd
}

#[test]
fn setup_creates_private_named_profile_and_keeps_existing_settings_on_cancel() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let mut setup = client(home)
        .args(["setup", "--advanced"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    setup.stdin.take().unwrap().write_all(
        b"00001111-aaaa-2222-bbbb-3333cccc4444\n\n\n~/Drive With Spaces\nwrite-back\n\n256\n~/drive.log\nn\n"
    )?;
    assert!(setup.wait()?.success());
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    let original = fs::read_to_string(&path)?;
    let config: toml::Value = toml::from_str(&original)?;
    assert_eq!(
        config["client_id"].as_str(),
        Some("00001111-aaaa-2222-bbbb-3333cccc4444")
    );
    assert_eq!(config["mode"].as_str(), Some("write-back"));
    assert_eq!(config["indexing"].as_str(), Some("exclude-all"));
    assert_eq!(config["tenant"].as_str(), Some("common"));
    assert_eq!(config["cache_mib"].as_integer(), Some(256));
    assert!(config.get("cache_free_percent").is_none());
    assert_eq!(config["remember"].as_bool(), Some(true));
    assert!(home.join("Drive With Spaces").is_dir());
    assert!(client(home).arg("status").output()?.status.success());
    assert!(
        home.join(".local/state/onedrive-fuse/profiles/personal/index.sqlite")
            .exists()
    );
    assert!(!client(home).arg("setup").output()?.status.success());
    assert_eq!(fs::read_to_string(&path)?, original);
    let mut edit = client(home)
        .arg("setup")
        .env("ONEDRIVE_CLIENT_ID", "11111111-aaaa-2222-bbbb-3333cccc4444")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    edit.stdin
        .take()
        .unwrap()
        .write_all(b"y\n\n\n\n\n\nn\n\n-\n")?;
    assert!(edit.wait()?.success());
    let edited: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
    assert_eq!(edited["client_id"], config["client_id"]);
    Ok(())
}

#[test]
fn fresh_setup_saves_the_builtin_registration_without_overrides() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut setup = client(tmp.path())
        .arg("setup")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    setup.stdin.take().unwrap().write_all(b"\n\nn\n")?;
    assert!(setup.wait()?.success());
    let config: toml::Value = toml::from_str(&fs::read_to_string(
        tmp.path()
            .join("config/onedrive-fuse/profiles/personal.toml"),
    )?)?;
    assert_eq!(
        config["client_id"].as_str(),
        Some("9643f2f6-6b3c-42c3-a52e-5e00d5bd2f96")
    );
    assert_eq!(config["tenant"].as_str(), Some("common"));
    Ok(())
}

#[test]
fn simple_setup_skips_registration_prompts_and_rejects_occupied_folders() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let config = home.join("config/onedrive-fuse/profiles/personal.toml");
    let setup = |input: &[u8]| -> Result<std::process::Output> {
        let mut child = client(home)
            .args(["setup", "--tenant", "consumers"])
            .env("ONEDRIVE_TENANT", "organizations")
            .env("ONEDRIVE_CLIENT_ID", "00001111-aaaa-2222-bbbb-3333cccc4444")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input)?;
        Ok(child.wait_with_output()?)
    };
    let cancelled = setup(b"\n\n\n")?;
    assert!(!cancelled.status.success());
    assert!(!config.exists());
    fs::create_dir(home.join("taken"))?;
    fs::write(home.join("taken/keep"), "untouched")?;
    let occupied = setup(b"~/taken\n\nn\n")?;
    assert!(!occupied.status.success());
    assert!(String::from_utf8_lossy(&occupied.stderr).contains("must be empty"));
    assert!(!config.exists());
    let result = setup(b"\n\nn\n")?;
    assert!(result.status.success());
    let output = String::from_utf8(result.stdout)?;
    assert!(output.contains("https://onedrive-fuse.ocdi.au/privacy"));
    assert!(!output.contains("Application (client) ID"));
    assert!(!output.contains("Local space to keep free"));
    let saved: toml::Value = toml::from_str(&fs::read_to_string(config)?)?;
    assert_eq!(saved["mode"].as_str(), Some("write-back"));
    assert_eq!(saved["tenant"].as_str(), Some("consumers"));
    assert_eq!(
        saved["client_id"].as_str(),
        Some("00001111-aaaa-2222-bbbb-3333cccc4444")
    );
    assert!(home.join("OneDrive - personal").is_dir());
    Ok(())
}

#[test]
fn cache_without_configuration_still_prompts_for_remote_folder() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let state = home.join("custom-state");
    let profile = state.join("profiles/personal");
    fs::create_dir_all(&profile)?;
    fs::write(profile.join("index.sqlite"), b"fixture")?;
    let mut child = client(home)
        .arg("setup")
        .env("ONEDRIVE_FUSE_STATE", &state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\n\n/Documents\n\n\nn\n\n-\n")?;
    let result = child.wait_with_output()?;
    assert!(result.status.success());
    assert!(String::from_utf8(result.stdout)?.contains("OneDrive folder"));
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    let config: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
    assert_eq!(config["folder"].as_str(), Some("/Documents"));
    assert_eq!(config["mode"].as_str(), Some("read-only"));
    assert_eq!(fs::read(profile.join("index.sqlite"))?, b"fixture");
    Ok(())
}

#[test]
fn percentage_cache_defaults_and_legacy_profile_overrides() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    let setup = |input: &[u8]| -> Result<toml::Value> {
        let mut p = client(home)
            .arg("setup")
            .env(
                "ONEDRIVE_TENANT",
                if path.exists() {
                    "organizations"
                } else {
                    "consumers"
                },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        p.stdin.take().unwrap().write_all(input)?;
        assert!(p.wait()?.success());
        Ok(toml::from_str(&fs::read_to_string(&path)?)?)
    };
    let config = setup(b"~/Drive\nread-only\nn\n")?;
    assert_eq!(config["mode"].as_str(), Some("read-only"));
    assert_eq!(config["tenant"].as_str(), Some("consumers"));
    assert_eq!(
        config["client_id"].as_str(),
        Some("9643f2f6-6b3c-42c3-a52e-5e00d5bd2f96")
    );
    assert_eq!(config["cache_free_percent"].as_integer(), Some(10));
    let config = setup(b"y\n\n\n\n\n\nn\n17%\n-\n")?;
    assert_eq!(config["tenant"].as_str(), Some("consumers"));
    assert_eq!(config["cache_free_percent"].as_integer(), Some(17));
    assert_eq!(config["mode"].as_str(), Some("read-only"));
    let config = setup(b"y\n\n\n\n\n\nn\n128\n-\n")?;
    assert_eq!(config["cache_mib"].as_integer(), Some(128));
    let config = setup(b"y\n\n\n\n\n\nn\n\n-\n")?;
    assert!(config.get("cache_free_percent").is_none());
    assert_eq!(config["cache_mib"].as_integer(), Some(128));
    for invalid in ["0", "100", "256"] {
        assert!(
            !client(home)
                .args(["status", "--cache-free-percent", invalid])
                .output()?
                .status
                .success()
        );
    }
    assert!(
        !client(home)
            .args(["--cache-mib", "20", "--cache-free-percent", "10", "status"])
            .output()?
            .status
            .success()
    );
    fs::write(path, "cache_free_percent = 100\n")?;
    assert!(!client(home).arg("status").output()?.status.success());
    Ok(())
}

#[test]
fn known_library_setup_defaults_to_write_back_and_preserves_the_selected_id() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let mut setup = client(home)
        .args(["setup", "--drive-id", "b!team_1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    setup
        .stdin
        .take()
        .unwrap()
        .write_all(b"00001111-aaaa-2222-bbbb-3333cccc4444\n\n/Design Team\n\n\nn\n\n\n")?;
    assert!(setup.wait()?.success());
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    let original = fs::read_to_string(&path)?;
    let config: toml::Value = toml::from_str(&original)?;
    assert_eq!(config["drive_id"].as_str(), Some("b!team_1"));
    assert_eq!(config["folder"].as_str(), Some("/Design Team"));
    assert_eq!(config["tenant"].as_str(), Some("organizations"));
    assert_eq!(config["mode"].as_str(), Some("write-back"));
    assert!(home.join("SharePoint/personal").is_dir());
    let out = client(home)
        .args(["setup", "--drive-id", "other"])
        .output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("new --profile"));
    assert_eq!(fs::read_to_string(path)?, original);
    for args in [
        &["mount", "--non-interactive"][..],
        &["cache", "pin", "/", "--non-interactive"],
        &["sync", "--non-interactive"],
    ] {
        let out = client(home)
            .args(args)
            .env("ONEDRIVE_TENANT", "consumers")
            .output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("work or school"));
    }
    Ok(())
}

#[test]
fn sharepoint_selection_cannot_be_ignored_on_a_local_or_offline_mount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for args in [
        &["mount", "--local", "test", "--drive-id", "b!lib"][..],
        &["mount", "--offline", "--drive-id", "b!lib"],
        &[
            "setup",
            "--sharepoint",
            "https://team.sharepoint.com",
            "--drive-id",
            "b!lib",
        ],
    ] {
        let output = client(tmp.path()).args(args).output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
    Ok(())
}

#[test]
fn unsafe_or_misspelled_settings_fail_closed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(path.parent().unwrap())?;
    for contents in [
        "mod = 'write'",
        "mode = 'rw'",
        "mountpoint = 'relative'",
        "drive_id = ''",
        "drive_id = 'b!lib'\nlocal = '~/test'",
        "drive_id = 'b!lib'\ntenant = 'consumers'",
    ] {
        fs::write(&path, contents)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(!client(home).arg("status").output()?.status.success());
    }
    fs::write(&path, "mode = 'write'")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    assert!(!client(home).arg("status").output()?.status.success());
    Ok(())
}

#[test]
fn missing_named_service_explains_the_default_without_acting_on_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let unit = home.join("config/systemd/user/onedrive-fuse.service");
    fs::create_dir_all(unit.parent().unwrap())?;
    let run = |action| -> Result<String> {
        let out = client(home)
            .env("PATH", home)
            .args(["service", action])
            .output()?;
        assert!(!out.status.success());
        Ok(String::from_utf8(out.stderr)?)
    };
    assert!(run("stop")?.contains("Run service install first"));
    fs::write(&unit, "# unrelated unit\n")?;
    assert!(run("install")?.contains("Run setup first"));
    let contents = "# Managed by onedrive-fuse service install\n";
    fs::write(&unit, contents)?;
    for action in ["stop", "install", "update", "uninstall"] {
        let message = run(action)?;
        assert!(message.contains("onedrive-fuse@personal.service"));
        assert!(message.contains("onedrive-fuse.service"));
        assert!(message.contains("omit `--profile personal`"));
        assert_eq!(fs::read_to_string(&unit)?, contents);
    }
    assert!(!home.join("config/onedrive-fuse").exists());
    Ok(())
}

#[test]
fn service_refuses_unattended_device_login_or_an_unmanaged_unit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::create_dir(home.join("mnt"))?;
    fs::write(
        &path,
        "mountpoint = '~/mnt'\nclient_id = '00001111-aaaa-2222-bbbb-3333cccc4444'\n",
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let install = client(home).args(["service", "install"]).output()?;
    assert!(!install.status.success());
    assert!(String::from_utf8_lossy(&install.stderr).contains("remember = true"));
    let run = client(home).args(["mount", "--non-interactive"]).output()?;
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("No remembered sign-in"));
    let marker = home.join(".local/state/onedrive-fuse/profiles/personal/auth-startup");
    assert_eq!(fs::metadata(&marker)?.mode() & 0o777, 0o600);
    assert_eq!(
        fs::read_to_string(&marker)?,
        "Authentication: sign-in required"
    );
    let report = client(home).args(["status", "--details"]).output()?;
    assert!(report.status.success());
    assert!(
        String::from_utf8_lossy(&report.stdout)
            .contains("Last mount attempt | Authentication: sign-in required")
    );
    let unit = home.join("config/systemd/user/onedrive-fuse@personal.service");
    fs::create_dir_all(unit.parent().unwrap())?;
    fs::write(&unit, "# existing unit")?;
    for command in ["install", "update", "uninstall"] {
        let out = client(home).args(["service", command]).output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("unmanaged unit"));
        assert_eq!(fs::read_to_string(&unit)?, "# existing unit");
    }
    Ok(())
}

#[test]
fn update_preserves_stopped_service_and_refuses_uncertain_states() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let unit = home.join("config/systemd/user/onedrive-fuse@personal.service");
    let binary = home.join(".local/lib/onedrive-fuse/onedrive-fuse@personal");
    let config = home.join("config/onedrive-fuse/profiles/personal.toml");
    for path in [&unit, &binary, &config] {
        fs::create_dir_all(path.parent().unwrap())?;
    }
    fs::create_dir(home.join("mount"))?;
    fs::write(&unit, "# Managed by onedrive-fuse service install\n")?;
    fs::write(&binary, "old")?;
    let settings = "mountpoint = '~/mount'\nlocal = '~/remote'\n";
    fs::write(&config, settings)?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let ctl = home.join("systemctl");
    fs::write(
        &ctl,
        r#"#!/bin/sh
echo "$@" >> "$HOME/calls"
case "$2" in
    show) echo "$STATE" ;;
    --no-pager) [ "$3" = daemon-reload ] ;;
    *) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&ctl, fs::Permissions::from_mode(0o700))?;
    let update = |state: &str| {
        client(home)
            .env("PATH", home)
            .env("STATE", state)
            .args(["service", "update"])
            .output()
    };
    for state in ["deactivating", "active", "unknown"] {
        assert!(!update(state)?.status.success());
        assert_eq!(fs::read(&binary)?, b"old");
    }
    let result = update("inactive")?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8(result.stdout)?.contains("left stopped"));
    assert_eq!(
        binary.metadata()?.len(),
        fs::metadata(env!("CARGO_BIN_EXE_onedrive-fuse"))?.len()
    );
    assert!(fs::read_to_string(unit)?.contains("--profile=personal mount --non-interactive"));
    assert_eq!(fs::read_to_string(config)?, settings);
    assert!(!home.join(".local/state").exists());
    let calls = fs::read_to_string(home.join("calls"))?;
    assert_eq!(
        calls
            .lines()
            .filter(|s| !s.contains(" show "))
            .collect::<Vec<_>>(),
        ["--user --no-pager daemon-reload"]
    );
    Ok(())
}

#[test]
fn user_service_installs_and_removes_only_its_own_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let config = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::create_dir(home.join("mnt with spaces"))?;
    fs::create_dir(home.join("remote"))?;
    fs::write(
        &config,
        "mountpoint = '~/mnt with spaces'\nlocal = '~/remote'\nmode = 'write-back'\n",
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let systemctl = home.join("systemctl");
    fs::write(&systemctl, "#!/bin/sh\necho \"$@\" >> \"$HOME/calls\"\n")?;
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700))?;
    let action = |name| -> Result<()> {
        let output = client(home)
            .env("PATH", home)
            .args(["service", name])
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    let unit = home.join("config/systemd/user/onedrive-fuse@personal.service");
    let directory = fs::File::open(config.parent().unwrap())?;
    directory.try_lock()?;
    assert!(
        action("install")
            .unwrap_err()
            .to_string()
            .contains("Configuration busy")
    );
    assert!(!unit.exists());
    drop(directory);
    action("install")?;
    let binary = home.join(".local/lib/onedrive-fuse/onedrive-fuse@personal");
    let contents = fs::read_to_string(&unit)?;
    assert!(contents.contains("--profile=personal mount --non-interactive"));
    assert!(contents.contains("WantedBy=default.target"));
    assert!(!contents.contains("mnt with spaces"));
    assert_eq!(binary.metadata()?.mode() & 0o777, 0o700);
    assert!(
        Command::new(&binary)
            .arg("--version")
            .output()?
            .status
            .success()
    );
    action("stop")?;
    action("restart")?;
    action("uninstall")?;
    let calls = fs::read_to_string(home.join("calls"))?;
    assert!(calls.contains("--user --no-pager enable --now onedrive-fuse@personal.service"));
    assert!(calls.contains("--user --no-pager disable --now onedrive-fuse@personal.service"));
    assert!(!unit.exists() && !binary.exists());
    assert!(config.exists());
    assert!(
        home.join(".local/state/onedrive-fuse/profiles/personal/index.sqlite")
            .exists()
    );
    Ok(())
}

#[test]
fn remove_profile_requires_confirmation_and_a_verified_saved_journal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let config = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::write(&config, "local = '~/source'\nstate = '~/custom'\n")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let root = home.join("custom/profiles/personal");
    let remove = || client(home).args(["remove-profile", "--confirm"]).output();
    assert!(!remove()?.status.success());
    assert!(!root.exists());
    drop(onedrive_fuse::cache::Cache::open(&root, 0)?);
    assert!(
        !client(home)
            .arg("remove-profile")
            .output()?
            .status
            .success()
    );
    assert!(
        !client(home)
            .args(["--state", "other", "remove-profile", "--confirm"])
            .output()?
            .status
            .success()
    );
    assert!(config.is_file() && root.join("index.sqlite").is_file());
    let default = home.join("config/onedrive-fuse/config.toml");
    std::os::unix::fs::symlink(&root, home.join("alias"))?;
    fs::write(&default, "state = '~/alias'\n")?;
    fs::set_permissions(&default, fs::Permissions::from_mode(0o600))?;
    let blocked = remove()?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("Another saved profile"));
    assert!(config.exists() && root.join("index.sqlite").exists());
    fs::write(&default, "tenant = 'PRIVATE_SENTINEL")?;
    let blocked = remove()?;
    assert!(!blocked.status.success());
    let message = String::from_utf8_lossy(&blocked.stderr);
    assert!(message.contains("unnamed default profile") && !message.contains("PRIVATE_SENTINEL"));
    fs::remove_file(default)?;
    let identity = || -> Result<String> {
        Ok(onedrive_fuse::setup_protocol::removal_identity(
            &config.metadata()?,
            &root.join("index.sqlite").metadata()?,
        ))
    };
    let confirmed = |expected: &str| {
        client(home)
            .args([
                "remove-profile",
                "--confirm",
                "--expected-profile",
                expected,
            ])
            .output()
    };
    let stale = identity()?;
    let replacement = home.join("replacement");
    fs::copy(&config, &replacement)?;
    fs::rename(replacement, &config)?;
    let blocked = confirmed(&stale)?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("Profile changed"));
    assert!(config.exists() && root.join("index.sqlite").exists());
    let output = confirmed(&identity()?)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!config.exists() && !root.join("index.sqlite").exists());
    Ok(())
}

#[test]
fn removal_preserves_queued_data_in_another_profiles_linked_cache() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let config = home.join("config/onedrive-fuse");
    fs::create_dir_all(config.join("profiles"))?;
    for path in [
        config.join("config.toml"),
        config.join("profiles/personal.toml"),
    ] {
        fs::write(&path, "local = '~/source'\n")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let default = home.join(".local/state/onedrive-fuse");
    let named = default.join("profiles/personal");
    for root in [&default, &named] {
        drop(onedrive_fuse::cache::Cache::open(root, 0)?);
    }
    let journal = default.join("index.sqlite");
    fs::remove_file(&journal)?;
    std::os::unix::fs::symlink(named.join("index.sqlite"), &journal)?;
    let blocked = client(home)
        .args(["remove-profile", "--confirm"])
        .output()?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("uses this sync journal"));
    for root in [&default, &named] {
        drop(onedrive_fuse::cache::Cache::open(root, 0)?);
        assert!(root.join("index.sqlite").is_file());
    }
    fs::remove_file(&journal)?;
    drop(onedrive_fuse::cache::Cache::open(&default, 0)?);
    fs::remove_dir(default.join("files"))?;
    std::os::unix::fs::symlink(named.join("files"), default.join("files"))?;
    let blob = default.join("files/.revision-queued");
    fs::write(&blob, "edit")?;
    rusqlite::Connection::open(default.join("index.sqlite"))?.execute_batch(
        "INSERT INTO files VALUES('/a','/','.revision-queued',NULL,NULL,4,0,'queued',0)",
    )?;
    let output = client(home)
        .args(["remove-profile", "--confirm"])
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("uses this cache directory"));
    assert_eq!(fs::read(&blob)?, b"edit");
    fs::remove_file(default.join("files"))?;
    fs::create_dir(default.join("files"))?;
    std::os::unix::fs::symlink(named.join("files/.revision-queued"), &blob)?;
    let blocked = client(home)
        .args(["remove-profile", "--confirm"])
        .output()?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("links to files in this cache"));
    assert_eq!(fs::read(&blob)?, b"edit");
    assert!(named.join("index.sqlite").is_file());
    Ok(())
}

#[test]
fn local_sync_cannot_rebind_a_profile_pending_removal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let config = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::write(&config, "removal_pending = true\n")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let source = home.join("source");
    fs::create_dir(&source)?;
    let state = home.join(".local/state/onedrive-fuse/profiles/personal");
    drop(onedrive_fuse::cache::Cache::open(&state, 0)?);
    let output = client(home)
        .args(["sync", "--local"])
        .arg(source)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("removal was interrupted"));
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    assert!(
        !db.query_row("SELECT EXISTS(SELECT 1 FROM drive)", [], |r| r
            .get::<_, bool>(0))?
    );
    Ok(())
}
