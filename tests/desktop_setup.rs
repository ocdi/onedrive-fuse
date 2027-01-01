//! Exercise the desktop protocol without a real Microsoft account.
use anyhow::Result;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn client(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pilvora"));
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("PILVORA_STATE")
        .env_remove("PILVORA_TENANT")
        .env_remove("PILVORA_CLIENT_ID")
        .args(["--profile=team", "desktop-setup"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    cmd
}

fn run(cmd: &mut Command, requests: &[Value]) -> Result<Vec<Value>> {
    let mut child = cmd.spawn()?;
    let mut input = child.stdin.take().unwrap();
    for request in requests {
        writeln!(input, "{request}")?;
    }
    drop(input);
    let result = child.wait_with_output()?;
    assert!(result.status.success());
    String::from_utf8(result.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn local(home: &Path) -> Result<std::path::PathBuf> {
    let config = home.join("config/pilvora/profiles/team.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::create_dir(home.join("remote"))?;
    fs::write(home.join("remote/example"), "test content")?;
    fs::write(
        &config,
        "local = '~/remote'\nmountpoint = '~/My Drive'\nttl = 45\nlocal_only = ['build']\n",
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    Ok(config)
}

fn connect() -> Value {
    json!({"request":"connect","mode":"read-only","remember":false,"fresh":false,
           "client_id":"","tenant":"common","site":null})
}

fn finish() -> Value {
    json!({"request":"finish","folder":"/","mountpoint":"~/My Drive","cache_mib":256,
           "mount":false,"login":false,"pin":false})
}

#[test]
fn directory_rules_round_trip_without_mounting() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    let ignore = tmp.path().join("ignore");
    fs::write(&ignore, "generated/")?;
    let mut update = finish();
    update["directory_rules"] = json!({
        "developer_compatibility": true, "local_only": ["build", "target"], "ignore_file": ignore
    });
    let events = run(&mut client(tmp.path()), &[connect(), update.clone()])?;
    assert_eq!(
        events[0]["options"]["directory_rules"]["developer_compatibility"],
        false
    );
    assert_eq!(events[1]["supports_directory_rules"], true);
    assert_eq!(events.last().unwrap()["event"], "done");
    let events = run(&mut client(tmp.path()), &[connect(), finish()])?;
    assert_eq!(
        events[0]["options"]["directory_rules"],
        update["directory_rules"]
    );
    let check = |preset: bool| -> Result<()> {
        let profile: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
        let names = profile["local_only"].as_array().unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(names[1].as_str(), Some("target"));
        assert_eq!(profile.get("developer_compatibility").is_some(), preset);
        assert_eq!(profile.get("ignore_file").is_some(), preset);
        Ok(())
    };
    check(true)?;
    update["directory_rules"]["developer_compatibility"] = json!(false);
    update["directory_rules"]["ignore_file"] = Value::Null;
    run(&mut client(tmp.path()), &[connect(), update])?;
    check(false)
}

#[test]
fn legacy_edit_preserves_percentage_until_explicit_fixed_choice() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    writeln!(
        fs::OpenOptions::new().append(true).open(&config)?,
        "cache_free_percent = 17"
    )?;
    run(&mut client(tmp.path()), &[connect(), finish()])?;
    assert!(fs::read_to_string(&config)?.contains("cache_free_percent = 17"));
    let mut fixed = finish();
    fixed["fixed_cache"] = json!(true);
    run(&mut client(tmp.path()), &[connect(), fixed])?;
    assert!(!fs::read_to_string(config)?.contains("cache_free_percent"));
    Ok(())
}

#[test]
fn cancelled_or_duplicate_setup_leaves_the_original_profile_alone() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    let before = fs::read(&config)?;
    let duplicate = run(client(tmp.path()).arg("--create"), &[])?;
    assert_eq!(duplicate[0]["event"], "error");
    let events = run(&mut client(tmp.path()), &[connect()])?;
    assert_eq!(events[0]["event"], "profile");
    assert_eq!(events[0]["local"], true);
    assert_eq!(events[1]["event"], "connected");
    assert_eq!(events[1]["supports_indexing"], true);
    assert_eq!(events[1]["supports_video_downloads"], true);
    assert_eq!(events[2]["event"], "error");
    assert_eq!(fs::read(config)?, before);
    assert!(!tmp.path().join(".local").exists());
    assert!(!tmp.path().join("My Drive").exists());
    Ok(())
}

#[test]
fn concurrent_config_edit_is_not_overwritten() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    let mut child = client(tmp.path()).spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line)?;
    assert_eq!(serde_json::from_str::<Value>(&line)?["event"], "profile");
    let updated = "local = '~/remote'\nttl = 31\n";
    fs::write(&config, updated)?;
    writeln!(child.stdin.as_mut().unwrap(), "{}\n{}", connect(), finish())?;
    drop(child.stdin.take());
    let result = output.lines().last().unwrap()?;
    assert!(child.wait()?.success());
    assert!(result.contains("profile changed"));
    assert_eq!(fs::read_to_string(config)?, updated);
    assert!(!tmp.path().join("My Drive").exists());
    Ok(())
}

#[test]
fn leave_unmanaged_login_units_and_profile_untouched() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    let before = fs::read(&config)?;
    let unit = tmp.path().join("config/systemd/user/pilvora@team.service");
    fs::create_dir_all(unit.parent().unwrap())?;
    fs::write(&unit, "# custom service\n")?;
    let events = run(&mut client(tmp.path()), &[])?;
    assert_eq!(events[0]["event"], "error");
    assert!(events[0]["message"].as_str().unwrap().contains("unmanaged"));
    assert_eq!(fs::read_to_string(unit)?, "# custom service\n");
    assert_eq!(fs::read(config)?, before);
    Ok(())
}

#[test]
fn shared_sign_in_narrows_common_only_for_a_cached_personal_drive() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("config/pilvora/profiles/team.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    let original = "client_id = '00001111-aaaa-2222-bbbb-3333cccc4444'\ntenant = 'common'\nmode = 'write-back'\n";
    fs::write(&config, original)?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let state = tmp.path().join(".local/state/pilvora/profiles/team");
    fs::create_dir_all(&state)?;
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    db.execute_batch("CREATE TABLE drive(identity TEXT PRIMARY KEY)")?;
    for (binding, tenant, expected) in [
        ("0123456789ABCDEF/root", "common", "consumers"),
        ("0123456789abcdef/items/abc", "common", "consumers"),
        ("b%21work/root", "common", "common"),
        ("0123456789abcdef/root#user=original", "common", "common"),
        ("0123456789abcdef/root", "organizations", "organizations"),
    ] {
        let identity = format!("https://graph.microsoft.com/v1.0/drives/{binding}");
        db.execute("DELETE FROM drive", [])?;
        db.execute("INSERT INTO drive VALUES(?)", [&identity])?;
        let mut child = client(tmp.path()).spawn()?;
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let profile: Value = serde_json::from_str(&output.next().unwrap()?)?;
        assert_eq!(profile["account"]["tenant"], "common", "{profile}");
        let mut account = connect();
        account["client_id"] = profile["account"]["client_id"].clone();
        account["tenant"] = json!(tenant);
        account["browser"] = json!(true);
        account["shared_folders"] = json!(true);
        writeln!(child.stdin.as_mut().unwrap(), "{account}")?;
        let line = output.next().unwrap()?;
        child.kill()?;
        child.wait()?;
        let event: Value = serde_json::from_str(&line)?;
        assert_eq!(event["event"], "browser");
        let url = url::Url::parse(event["url"].as_str().unwrap())?;
        assert_eq!(url.path(), format!("/{expected}/oauth2/v2.0/authorize"));
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "scope" && value == "Files.Read.All offline_access")
        );
        assert!(!line.contains(binding));
        assert_eq!(
            db.query_row("SELECT identity FROM drive", [], |row| row
                .get::<_, String>(0))?,
            identity
        );
        assert_eq!(fs::read_to_string(&config)?, original);
    }
    Ok(())
}

#[test]
fn browser_sign_in_is_one_shot_and_denial_leaves_no_profile() -> Result<()> {
    use std::{io::Read, net::TcpStream, time::Duration};
    let tmp = tempfile::tempdir()?;
    let mut account = connect();
    account["client_id"] = json!("00001111-aaaa-2222-bbbb-3333cccc4444");
    account["browser"] = json!(true);
    let mut child = client(tmp.path()).arg("--create").spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{account}")?;
    let mut line = String::new();
    output.read_line(&mut line)?;
    let event: Value = serde_json::from_str(&line)?;
    assert_eq!(event["event"], "browser");
    assert_eq!(event.as_object().unwrap().len(), 2);
    let url = url::Url::parse(event["url"].as_str().unwrap())?;
    assert_eq!(
        url.origin().ascii_serialization(),
        "https://login.microsoftonline.com"
    );
    assert_eq!(url.path(), "/common/oauth2/v2.0/authorize");
    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["response_type"], "code");
    assert!(!query.contains_key("code_verifier"));
    let host = query["redirect_uri"].strip_prefix("http://").unwrap();
    let port = host.strip_prefix("localhost:").unwrap().parse::<u16>()?;
    let address = (std::net::Ipv4Addr::LOCALHOST, port);
    for (state, status) in [("wrong", "400"), (query["state"].as_ref(), "200")] {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            stream,
            "GET /?error=access_denied&error_description=private&state={state} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        )?;
        let mut page = String::new();
        stream.read_to_string(&mut page)?;
        assert!(page.starts_with(&format!("HTTP/1.1 {status}")));
        assert!(!page.contains("private"));
    }
    line.clear();
    output.read_line(&mut line)?;
    assert_eq!(serde_json::from_str::<Value>(&line)?["event"], "error");
    assert!(!line.contains("private"));
    assert!(child.wait()?.success());
    assert!(TcpStream::connect(address).is_err());
    assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    Ok(())
}

#[test]
fn invalid_sharepoint_site_fails_before_login_or_saving() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut account = connect();
    account["client_id"] = json!("00001111-aaaa-2222-bbbb-3333cccc4444");
    account["site"] = json!("https://example.sharepoint.com.invalid/sites/Team");
    let events = run(client(tmp.path()).arg("--create"), &[account])?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "error");
    assert!(events[0]["message"].as_str().unwrap().contains("site URL"));
    assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    Ok(())
}

#[test]
fn retry_invalid_mount_and_pin_without_losing_other_settings() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = local(tmp.path())?;
    let mut bad = finish();
    bad["mountpoint"] = json!("~/remote");
    let mut pin = finish();
    pin["pin"] = json!(true);
    pin["no_trash"] = json!(true);
    pin["indexing"] = json!("selected");
    pin["cloud_thumbnails"] = json!(true);
    pin["video_downloads"] = json!("conservative");
    pin["thumbnail_limit"] = json!(2345);
    let events = run(&mut client(tmp.path()), &[connect(), bad, pin])?;
    assert_eq!(events[0]["options"]["indexing"], "allow");
    assert_eq!(events[2]["event"], "invalid");
    assert!(events.iter().any(|e| e["event"] == "progress"));
    assert_eq!(events.last().unwrap()["event"], "done", "{events:?}");
    let settings: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(settings["ttl"].as_integer(), Some(45));
    assert_eq!(settings["local_only"][0].as_str(), Some("build"));
    assert_eq!(settings["cache_mib"].as_integer(), Some(256));
    assert_eq!(settings["no_trash"].as_bool(), Some(true));
    assert_eq!(settings["cloud_thumbnails"].as_bool(), Some(true));
    assert_eq!(settings["video_downloads"].as_str(), Some("conservative"));
    assert_eq!(settings["thumbnail_limit"].as_integer(), Some(2345));
    // A helper predating the setting can still edit this profile safely.
    let events = run(&mut client(tmp.path()), &[connect(), finish()])?;
    assert_eq!(events[0]["options"]["no_trash"], true);
    assert_eq!(events[0]["options"]["indexing"], "selected");
    assert_eq!(events[0]["options"]["cloud_thumbnails"], true);
    assert_eq!(events[0]["options"]["video_downloads"], "conservative");
    assert_eq!(events[0]["options"]["thumbnail_limit"], 2345);
    assert_eq!(events.last().unwrap()["event"], "done");
    let saved: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(saved["no_trash"].as_bool(), Some(true));
    assert_eq!(saved["cloud_thumbnails"].as_bool(), Some(true));
    assert_eq!(saved["video_downloads"].as_str(), Some("conservative"));
    assert_eq!(saved["indexing"].as_str(), Some("selected"));
    assert_eq!(saved["thumbnail_limit"].as_integer(), Some(2345));
    assert_eq!(config.metadata()?.permissions().mode() & 0o777, 0o600);
    let db = rusqlite::Connection::open(
        tmp.path()
            .join(".local/state/pilvora/profiles/team/index.sqlite"),
    )?;
    assert_eq!(
        db.query_row("SELECT complete FROM pins WHERE path='/'", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn login_service_can_be_enabled_without_mounting_now() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    local(tmp.path())?;
    let ctl = tmp.path().join("systemctl");
    fs::write(
        &ctl,
        "#!/bin/sh\necho 'unrelated output'\necho \"$@\" >> \"$HOME/calls\"\n",
    )?;
    fs::set_permissions(ctl, fs::Permissions::from_mode(0o700))?;
    let mut login = finish();
    login["login"] = json!(true);
    let events = run(
        client(tmp.path()).env("PATH", tmp.path()),
        &[connect(), login.clone()],
    )?;
    assert_eq!(events.last().unwrap()["event"], "done", "{events:?}");
    assert!(events.last().unwrap()["state"].is_null());
    let calls = fs::read_to_string(tmp.path().join("calls"))?;
    assert!(calls.contains("enable pilvora@team.service"));
    assert!(!calls.contains("--now"));
    login["mount"] = json!(true);
    let events = run(
        client(tmp.path()).env("PATH", tmp.path()),
        &[connect(), login],
    )?;
    let done = events.last().unwrap();
    assert_eq!(done["event"], "done", "{events:?}");
    assert_eq!(done["mountpoint"], json!(tmp.path().join("My Drive")));
    assert_eq!(
        done["state"],
        json!(tmp.path().join(".local/state/pilvora/profiles/team"))
    );
    Ok(())
}

#[test]
#[ignore = "requires FUSE"]
fn immediate_mount_survives_closing_the_wizard() -> Result<()> {
    let mut setup = finish();
    setup["mount"] = json!(true);
    check_mount(setup, true)
}

#[test]
#[ignore = "requires FUSE"]
fn failed_worker_startup_returns_without_announcing_readiness() -> Result<()> {
    use pilvora::{cache::Cache, drive::Local, fs::Mount, shutdown};
    use std::time::Duration;

    let tmp = tempfile::tempdir()?;
    let mount = tmp.path().join("mount");
    let remote = tmp.path().join("remote");
    fs::create_dir(&mount)?;
    fs::create_dir(&remote)?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    let drive = Mount::new(Box::new(Local(remote)), cache, false, Duration::ZERO)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let path = mount.clone();
    let worker = std::thread::spawn(move || {
        // fuser rejects zero workers in Session::run, after the handshake.
        let mut config = fuser::Config::default();
        config.n_threads = Some(0);
        let mut ready = false;
        let result = shutdown::run_with_ready(drive, &path, &config, || ready = true);
        let _ = tx.send((ready, result));
    });
    let outcome = rx.recv_timeout(Duration::from_secs(5));
    if outcome.is_err() {
        let _ = Command::new("fusermount3")
            .args(["-uz", "--"])
            .arg(&mount)
            .status();
    }
    let (ready, result) = outcome?;
    worker.join().unwrap();
    assert!(!ready);
    assert!(result.unwrap_err().to_string().contains("n_threads"));
    Ok(())
}

#[test]
#[ignore = "requires FUSE"]
fn first_read_after_done_succeeds_on_fresh_mounts() -> Result<()> {
    // The race only affects the first lookup on a cold mount. Repeat the
    // mount, not the read: a retry would hide a transient permission error.
    for _ in 0..20 {
        check_mount(json!({"request":"mount"}), false)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires FUSE"]
fn mount_saved_profile_never_rewrites_settings_with_environment_overrides() -> Result<()> {
    check_mount(json!({"request":"mount"}), false)
}

fn check_mount(request: Value, saving: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = local(tmp.path())?;
    let before = fs::read(&path)?;
    let mount = tmp.path().join("My Drive");
    let mut child = client(tmp.path())
        .env("PILVORA_STATE", tmp.path().join("other"))
        .spawn()?;
    writeln!(child.stdin.as_mut().unwrap(), "{}\n{request}", connect())?;
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for expected in ["profile", "connected", "done"] {
        let mut line = String::new();
        output.read_line(&mut line)?;
        assert_eq!(
            serde_json::from_str::<Value>(&line)?["event"],
            expected,
            "{line}"
        );
    }
    drop(child.stdin.take());
    drop(output);
    let text = fs::read_to_string(mount.join("example"));
    // Detach this disposable mount even if a desktop process is briefly
    // inspecting it. Still wait for the server to finish before cleanup.
    let unmount = Command::new("fusermount3")
        .args(["-uz", "--"])
        .arg(mount)
        .status();
    if !unmount.as_ref().is_ok_and(|status| status.success()) {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("Could not detach test mount: {unmount:?}");
    }
    assert!(child.wait()?.success());
    assert_eq!(text?, "test content");
    assert_eq!(fs::read(path)? != before, saving);
    Ok(())
}

#[test]
fn shared_link_desktop_setup_protects_saved_target_and_read_only_mode() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let mut account = connect();
    account["client_id"] = json!("00000000-0000-0000-0000-000000000001");
    account.as_object_mut().unwrap().remove("request");
    let request = json!({"request":"connect_link","account":account,"link":"https://untrusted.invalid/secret"});
    let rejected = run(client(home).arg("--create"), std::slice::from_ref(&request))?;
    assert!(
        rejected[0]["message"]
            .as_str()
            .unwrap()
            .contains("Expected an HTTPS")
    );
    assert!(!format!("{rejected:?}").contains("secret"));
    let config = home.join("config/pilvora/profiles/team.toml");
    assert!(!config.exists());
    fs::create_dir_all(config.parent().unwrap())?;
    let original = "mountpoint = '~/Shared'\nmode = 'read-only'\n[link_target]\ndrive='owner'\nfolder='folder'\nuser='reader'\n";
    fs::write(&config, original)?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let events = run(&mut client(home), &[request])?;
    assert_eq!(events[0]["link_profile"], true);
    assert_eq!(events[0]["account"]["mode"], "read-only");
    assert_eq!(events[1]["event"], "error");
    let mut edit = connect();
    edit["mode"] = json!("write-back");
    let events = run(&mut client(home), &[edit])?;
    assert!(events[1]["message"].as_str().unwrap().contains("read-only"));
    for flags in [
        &["--offline"][..],
        &["--shared-folders"],
        &["--cloud-thumbnails"],
        &["--write", "--write-back"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pilvora"))
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env_remove("PILVORA_STATE")
            .args(["--profile=team", "mount"])
            .args(flags)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains("require online access"));
    }
    assert_eq!(fs::read_to_string(config)?, original);
    Ok(())
}
