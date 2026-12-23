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
        .arg("setup")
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
    assert_eq!(config["mode"].as_str(), Some("write-back"));
    assert_eq!(config["tenant"].as_str(), Some("common"));
    assert_eq!(config["cache_mib"].as_integer(), Some(256));
    assert_eq!(config["remember"].as_bool(), Some(true));
    assert!(home.join("Drive With Spaces").is_dir());
    assert!(client(home).arg("status").output()?.status.success());
    assert!(
        home.join(".local/state/onedrive-fuse/profiles/personal/index.sqlite")
            .exists()
    );
    assert!(!client(home).arg("setup").output()?.status.success());
    assert_eq!(fs::read_to_string(path)?, original);
    Ok(())
}

#[test]
fn unsafe_or_misspelled_settings_fail_closed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let path = home.join("config/onedrive-fuse/profiles/personal.toml");
    fs::create_dir_all(path.parent().unwrap())?;
    for contents in ["mod = 'write'", "mode = 'rw'", "mountpoint = 'relative'"] {
        fs::write(&path, contents)?;
        assert!(!client(home).arg("status").output()?.status.success());
    }
    fs::write(&path, "mode = 'write'")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    assert!(!client(home).arg("status").output()?.status.success());
    Ok(())
}
