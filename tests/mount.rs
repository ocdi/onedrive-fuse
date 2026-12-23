//! Real kernel integration test. Run with `cargo test --test mount -- --ignored`.
use anyhow::{Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_onedrive-fuse");

#[test]
fn named_profiles_do_not_share_state() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for name in ["personal", "work"] {
        let result = Command::new(BIN)
            .arg("--state")
            .arg(tmp.path())
            .args(["--profile", name, "status"])
            .output()?;
        assert!(result.status.success());
        assert!(
            tmp.path()
                .join("profiles")
                .join(name)
                .join("index.sqlite")
                .exists()
        );
    }
    let invalid = Command::new(BIN)
        .arg("--state")
        .arg(tmp.path())
        .args(["--profile", "../outside", "status"])
        .output()?;
    assert!(!invalid.status.success());
    Ok(())
}

struct Session {
    child: Child,
    mount: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let unmounted = Command::new("fusermount3")
                .arg("-u")
                .arg(&self.mount)
                .status()
                .is_ok_and(|s| s.success());
            if !unmounted {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }
}

fn start(root: &Path, write: bool) -> Result<Session> {
    let mount = root.join("mnt");
    let mut cmd = Command::new(BIN);
    cmd.arg("--state")
        .arg(root.join("state"))
        .arg("--log-file")
        .arg(root.join("events.log"))
        .arg("mount")
        .arg(&mount)
        .arg("--local")
        .arg(root.join("remote"))
        .args(["--ttl", "0"]);
    if write {
        cmd.arg("--write");
    }
    let mut session = Session {
        child: cmd.spawn()?,
        mount,
    };
    let start = Instant::now();
    loop {
        // A cached lookup can still succeed on a disconnected mount.
        // Require a fresh directory read from the new session.
        match fs::read_dir(&session.mount).and_then(|entries| {
            for entry in entries {
                if entry?.file_name() == "notes" {
                    return Ok(true);
                }
            }
            Ok(false)
        }) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            session.child.try_wait()?.is_none(),
            "Mount exited at startup"
        );
        ensure!(start.elapsed().as_secs() < 5, "Mount timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(session)
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn restart_disconnected_mount() -> Result<()> {
    let tmp = tempfile::Builder::new().prefix("restart test ").tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    fs::create_dir(&mount)?;
    fs::create_dir(root.join("remote"))?;
    fs::write(root.join("remote/notes"), "test")?;
    let mut first = start(root, false)?;
    first.child.kill()?;
    first.child.wait()?;
    assert_eq!(
        mount
            .read_dir()
            .and_then(|mut entries| entries.next().transpose())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTCONN)
    );
    let _session = start(root, false).inspect_err(|_| {
        let _ = Command::new("fusermount3").arg("-uz").arg(&mount).status();
    })?;
    assert_eq!(fs::read_to_string(mount.join("notes"))?, "test");

    // A second client with a different state directory must not detach it.
    let second = Command::new(BIN)
        .arg("--state")
        .arg(root.join("second"))
        .arg("mount")
        .arg(&mount)
        .arg("--local")
        .arg(root.join("remote"))
        .output()?;
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("Already mounted"));
    assert_eq!(fs::read_to_string(mount.join("notes"))?, "test");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn interrupt_unmounts_before_exiting() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("mnt"))?;
    fs::create_dir(root.join("remote"))?;
    fs::write(root.join("remote/notes"), "test")?;
    let mut session = start(root, false)?;
    let result = Command::new("kill")
        .arg("-INT")
        .arg(session.child.id().to_string())
        .status()?;
    assert!(result.success());
    let start = Instant::now();
    while session.child.try_wait()?.is_none() {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Signal did not shut down client"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session.child.wait()?.success());
    assert!(!session.mount.join("notes").try_exists()?);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn kernel_mount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let r = root.join("remote");
    let state = root.join("state");
    fs::create_dir(&m)?;
    fs::create_dir(&r)?;
    fs::write(r.join("notes"), "initial")?;
    {
        let _session = start(root, false)?;
        assert_eq!(fs::read_dir(&m)?.count(), 1);
        assert_eq!(fs::read_dir(state.join("files"))?.count(), 0);
        assert_eq!(fs::read_to_string(m.join("notes"))?, "initial");
        assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
        assert!(fs::write(m.join("notes"), "denied").is_err());
    }
    fs::write(r.join("notes"), "online change")?;
    {
        let _session = start(root, true)?;
        assert_eq!(fs::read_to_string(m.join("notes"))?, "online change");
        fs::create_dir(m.join("dir"))?;
        let mut f = File::create(m.join("dir/new"))?;
        f.write_all(b"hello")?;
        f.sync_all()?;
        assert_eq!(fs::read_to_string(r.join("dir/new"))?, "hello");
        drop(f);
        fs::write(m.join("notes"), "local")?;
        assert_eq!(fs::read_to_string(r.join("notes"))?, "local");
        let mut writer = OpenOptions::new().append(true).open(m.join("notes"))?;
        writer.write_all(b" edit")?;
        fs::write(r.join("notes"), "concurrent")?;
        assert!(writer.sync_all().is_err());
    }
    assert_eq!(fs::read_to_string(r.join("notes"))?, "concurrent");
    {
        let _session = start(root, true)?;
        let _reader = File::open(m.join("notes"))?;
        assert!(File::create(m.join("notes")).is_err());
        assert_eq!(fs::read_to_string(m.join("notes"))?, "local edit");
    }
    let saved = root.join("saved");
    let status = Command::new(BIN)
        .arg("--state")
        .arg(state)
        .args(["rescue", "/notes"])
        .arg(&saved)
        .status()?;
    assert!(status.success());
    assert_eq!(fs::read_to_string(saved)?, "local edit");
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("range miss offset=0 bytes=7"));
    assert!(log.contains("upload conflict"));
    assert!(!log.contains("notes"));
    assert!(!log.contains("local edit"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn preview_then_edit() -> Result<()> {
    const BLOCK: u64 = 256 * 1024;
    const SIZE: u64 = 32 * 1024 * 1024;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir(&mount)?;
    fs::create_dir(&remote)?;
    fs::write(remote.join("notes"), "ready")?;
    let path = mount.join("document.pdf");
    let source = remote.join("document.pdf");
    let f = File::create(&source)?;
    f.set_len(SIZE)?;
    f.write_all_at(b"%PDF", 0)?;
    f.write_all_at(b"body", SIZE / 2)?;
    f.write_all_at(b"%EOF", SIZE - 4)?;
    drop(f);

    let cached_bytes = || -> Result<u64> {
        let mut sum = 0;
        for entry in fs::read_dir(root.join("state/files"))? {
            sum += entry?.metadata()?.len();
        }
        Ok(sum)
    };
    let mut buf = [0; 4];
    {
        let _session = start(root, false)?;
        let reader = File::open(&path)?;
        assert_eq!(reader.metadata()?.len(), SIZE);
        assert_eq!(cached_bytes()?, 0);
        reader.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"%PDF");
        assert_eq!(cached_bytes()?, BLOCK);
        reader.read_exact_at(&mut buf, SIZE - 4)?;
        assert_eq!(&buf, b"%EOF");
        assert_eq!(cached_bytes()?, 2 * BLOCK);
        assert_eq!(reader.read_at(&mut buf, SIZE)?, 0);
    }
    {
        let _session = start(root, true)?;
        let reader = File::open(&path)?;
        reader.read_exact_at(&mut buf, SIZE - 4)?;
        assert_eq!(&buf, b"%EOF");
        let log = fs::read_to_string(root.join("events.log"))?;
        assert_eq!(log.matches("range miss").count(), 2);
        assert!(log.contains("range hit"));

        let writer = OpenOptions::new().write(true).open(&path)?;
        writer.write_all_at(b"edit", 0)?;
        reader.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"edit");
        writer.sync_all()?;
        assert_eq!(cached_bytes()?, SIZE);
    }
    let f = File::open(source)?;
    f.read_exact_at(&mut buf, SIZE / 2)?;
    assert_eq!(&buf, b"body");
    f.read_exact_at(&mut buf, SIZE - 4)?;
    assert_eq!(&buf, b"%EOF");
    Ok(())
}
