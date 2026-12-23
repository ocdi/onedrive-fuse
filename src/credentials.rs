//! Optional refresh token persistence using the Linux desktop Secret Service.
//! No fallback to a file when the service is unavailable or locked.
use anyhow::{Context, Result, ensure};
use keyring::{Entry, Error};
use serde::{Deserialize, Serialize};
use std::path::Path;

const UNAVAILABLE: &str = "Cannot access the Secret Service keyring. Unlock it or omit --remember for memory-only sign-in.";

#[derive(Deserialize, Serialize)]
struct Saved {
    app: String,
    authority: String,
    refresh: String,
}

pub(crate) struct Credential(Entry);

impl Credential {
    pub fn new(state: &Path, write: bool) -> Result<Self> {
        let state = state
            .to_str()
            .context("Keyring storage requires a UTF-8 state path")?;
        let mode = if write { "write" } else { "read" };
        let account = format!("{mode}:{state}");
        Ok(Self(
            Entry::new("onedrive-fuse", &account).map_err(|_| anyhow::anyhow!(UNAVAILABLE))?,
        ))
    }

    pub fn load(&self, client_id: &str, authority: &str) -> Result<Option<String>> {
        let bytes = match self.0.get_secret() {
            Ok(bytes) => bytes,
            Err(Error::NoEntry) => return Ok(None),
            Err(_) => anyhow::bail!(UNAVAILABLE),
        };
        let saved: Saved = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid keyring entry. Run logout for this profile."))?;
        ensure!(
            saved.app.eq_ignore_ascii_case(client_id)
                && saved.authority.eq_ignore_ascii_case(authority),
            "This profile has a saved sign-in for another app or tenant. Use a different --profile or run logout first."
        );
        Ok(Some(saved.refresh))
    }

    pub fn store(&self, client_id: &str, authority: &str, refresh: &str) -> Result<()> {
        let bytes = serde_json::to_vec(&Saved {
            app: client_id.to_owned(),
            authority: authority.to_owned(),
            refresh: refresh.to_owned(),
        })?;
        self.0
            .set_secret(&bytes)
            .map_err(|_| anyhow::anyhow!(UNAVAILABLE))?;
        event!("auth refresh token saved in Secret Service");
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        match self.0.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(_) => {
                anyhow::bail!("Could not remove saved sign-in. Check the Secret Service keyring.")
            }
        }
    }
}

pub fn forget(state: &Path) -> Result<()> {
    for write in [false, true] {
        Credential::new(state, write)?.remove()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_rotation_and_tenant_isolation() -> Result<()> {
        let entry = Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()));
        let credential = Credential(entry);
        assert!(credential.load("app", "consumers")?.is_none());
        credential.store("app", "consumers", "first")?;
        assert!(credential.load("app", "organizations").is_err());
        assert!(credential.load("other", "consumers").is_err());
        credential.store("app", "consumers", "second")?;
        assert_eq!(
            credential.load("app", "consumers")?.as_deref(),
            Some("second")
        );
        credential.remove()?;
        assert!(credential.load("app", "consumers")?.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires dbus-run-session and gnome-keyring-daemon"]
    fn secret_service_profiles() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))?;
        if std::env::var_os("ONEDRIVE_FUSE_TEST_KEYRING").is_none() {
            // Exercise the actual D-Bus implementation without using the
            // developer's desktop session or existing login keyring.
            let result = std::process::Command::new("dbus-run-session")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", tmp.path())
                .env("XDG_RUNTIME_DIR", tmp.path())
                .env("XDG_DATA_HOME", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path())
                .env("TMPDIR", tmp.path())
                .env("ONEDRIVE_FUSE_TEST_KEYRING", "yes")
                .args([
                    "--",
                    "bash",
                    "-ec",
                    r#"
                    gnome-keyring-daemon --login <<< disposable-test-only
                    gnome-keyring-daemon --start --components=secrets
                    exec "$1" --exact credentials::tests::secret_service_profiles --ignored
                "#,
                    "keyring-test",
                ])
                .arg(std::env::current_exe()?)
                .status()?;
            ensure!(result.success(), "Isolated Secret Service test failed");
            return Ok(());
        }
        let personal = tmp.path().join("personal");
        let work = tmp.path().join("work");
        Credential::new(&personal, false)?.store("app", "consumers", "test-only")?;
        assert_eq!(
            Credential::new(&personal, false)?
                .load("app", "consumers")?
                .as_deref(),
            Some("test-only")
        );
        assert!(
            Credential::new(&personal, true)?
                .load("app", "consumers")?
                .is_none()
        );
        assert!(
            Credential::new(&work, false)?
                .load("app", "organizations")?
                .is_none()
        );
        forget(&personal)?;
        assert!(
            Credential::new(&personal, false)?
                .load("app", "consumers")?
                .is_none()
        );
        Ok(())
    }
}
