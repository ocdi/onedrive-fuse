//! Optional refresh token persistence using the Linux desktop Secret Service.
//! No fallback to a file when the service is unavailable or locked.
use anyhow::{Context, Result, ensure};
use keyring_core::{Entry, Error, api::CredentialStoreApi};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

const UNAVAILABLE: &str = "Cannot access the Secret Service keyring. Unlock it or omit --remember for memory-only sign-in.";

enum Account {
    Desktop(String),
    #[cfg(test)]
    Mock(Arc<Entry>),
}

impl Account {
    // Open a fresh encrypted session per operation so a Secret Service restart
    // cannot strand a long-running mount with an invalid D-Bus session.
    fn entry(&self) -> Result<Arc<Entry>> {
        let account = match self {
            Self::Desktop(account) => account,
            #[cfg(test)]
            Self::Mock(entry) => return Ok(entry.clone()),
        };
        // Preserve the target attribute used by keyring 3 for existing credentials.
        let modifiers = std::collections::HashMap::from([("target", "default")]);
        dbus_secret_service_keyring_store::Store::new_with_configuration(
            &std::collections::HashMap::from([("connect-timeout", "5")]),
        )
        .and_then(|store| store.build("onedrive-fuse", account, Some(&modifiers)))
        .map(Arc::new)
        .map_err(|_| anyhow::anyhow!(UNAVAILABLE))
    }
}

#[derive(Deserialize, Serialize)]
struct Saved {
    app: String,
    authority: String,
    refresh: String,
}

impl Saved {
    fn matches(&self, client_id: &str, authority: &str) -> bool {
        self.app.eq_ignore_ascii_case(client_id) && self.authority.eq_ignore_ascii_case(authority)
    }
}

pub(crate) struct Credential(Account);

/// Upload URLs are bearer capabilities. Keep them in a separate keyring
/// record and discard expired sessions on the next update.
pub(crate) struct Sessions(parking_lot::Mutex<Account>);

impl Sessions {
    #[cfg(test)]
    pub(crate) fn mock() -> Self {
        Self(parking_lot::Mutex::new(Credential::mock().0))
    }

    fn new(state: &Path) -> Result<Self> {
        let account = format!(
            "uploads:{}",
            state.to_str().context("Expected a UTF-8 state directory")?
        );
        Ok(Self(parking_lot::Mutex::new(Account::Desktop(account))))
    }

    pub fn open(state: Option<&Path>) -> Result<Option<Self>> {
        state.map(Self::new).transpose()
    }

    fn load(entry: &Entry) -> Result<std::collections::HashMap<String, (String, i64)>> {
        match entry.get_secret() {
            Ok(data) => {
                let mut records: std::collections::HashMap<String, (String, i64)> =
                    serde_json::from_slice(&data)
                        .map_err(|_| anyhow::anyhow!("Invalid upload session keyring data"))?;
                let now = time::OffsetDateTime::now_utc().unix_timestamp();
                records.retain(|_, (_, expiry)| *expiry > now);
                Ok(records)
            }
            Err(Error::NoEntry) => Ok(Default::default()),
            Err(_) => anyhow::bail!(UNAVAILABLE),
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(Self::load(&*self.0.lock().entry()?)?
            .remove(key)
            .map(|v| v.0))
    }

    pub fn update(&self, key: &str, value: Option<(String, i64)>) -> Result<()> {
        let account = self.0.lock();
        let entry = account.entry()?;
        let mut records = Self::load(&entry)?;
        if let Some(value) = value {
            records.insert(key.into(), value);
        } else {
            records.remove(key);
        }
        entry
            .set_secret(&serde_json::to_vec(&records)?)
            .map_err(|_| anyhow::anyhow!(UNAVAILABLE))
    }
}

impl Credential {
    #[cfg(test)]
    pub(crate) fn malformed_mock() -> Self {
        let store = Self::mock();
        store.0.entry().unwrap().set_secret(b"invalid").unwrap();
        store
    }

    #[cfg(test)]
    pub(crate) fn mock() -> Self {
        Self(Account::Mock(Arc::new(
            keyring_core::mock::Store::new()
                .unwrap()
                .build("test", "test", None)
                .unwrap(),
        )))
    }

    pub fn new(state: &Path, write: bool) -> Result<Self> {
        let state = state
            .to_str()
            .context("Keyring storage requires a UTF-8 state path")?;
        let mode = if write { "write" } else { "read" };
        let account = format!("{mode}:{state}");
        Ok(Self(Account::Desktop(account)))
    }

    fn saved(&self) -> Result<Option<Saved>> {
        let bytes = match self.0.entry()?.get_secret() {
            Ok(bytes) => bytes,
            Err(Error::NoEntry) => return Ok(None),
            Err(_) => anyhow::bail!(UNAVAILABLE),
        };
        let saved: Saved = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid keyring entry. Run logout for this profile."))?;
        Ok(Some(saved))
    }

    #[cfg(all(test, feature = "live-tests"))]
    pub fn registration(&self) -> Result<(String, String)> {
        let saved = self
            .saved()?
            .context("No remembered sign-in for the requested mode")?;
        let tenant = saved
            .authority
            .strip_prefix("https://login.microsoftonline.com/")
            .and_then(|s| s.strip_suffix("/oauth2/v2.0"))
            .context("Unexpected authority")?;
        Ok((saved.app, tenant.to_owned()))
    }

    // Setup can prompt for a replacement. Still check keyring access before
    // opening a browser, and leave the old entry untouched until Finish.
    pub fn load_for_setup(&self, client_id: &str, authority: &str) -> Result<Option<String>> {
        Ok(self
            .saved()?
            .filter(|s| s.matches(client_id, authority))
            .map(|s| s.refresh))
    }

    pub fn load(&self, client_id: &str, authority: &str) -> Result<Option<String>> {
        let Some(saved) = self.saved()? else {
            return Ok(None);
        };
        ensure!(
            saved.matches(client_id, authority),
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
            .entry()?
            .set_secret(&bytes)
            .map_err(|_| anyhow::anyhow!(UNAVAILABLE))?;
        event!("auth refresh token saved in Secret Service");
        Ok(())
    }

    // The cache lock serializes setup for this state directory. Only undo
    // the keyring write if the profile rename has not taken place.
    pub fn store_for_setup<T>(
        &self,
        app: &str,
        authority: &str,
        refresh: &str,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let previous = self.saved()?;
        self.store(app, authority, refresh)?;
        publish().or_else(|error| {
            match previous {
                Some(old) => self.store(&old.app, &old.authority, &old.refresh),
                None => self.remove(),
            }
            .context("Profile was not saved and the previous sign-in could not be restored. Unlock the keyring and sign in again.")?;
            Err(error)
        })
    }

    fn remove(&self) -> Result<()> {
        match self.0.entry()?.delete_credential() {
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
    match Sessions::new(state)?.0.lock().entry()?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => (),
        Err(_) => anyhow::bail!(UNAVAILABLE),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumable_sessions_expire_and_are_removed() -> Result<()> {
        let store = Sessions::mock();
        store.update("old", Some(("expired".into(), 1)))?;
        store.update("blob", Some(("private".into(), i64::MAX)))?;
        assert!(store.get("old")?.is_none());
        assert_eq!(store.get("blob")?.as_deref(), Some("private"));
        store.update("blob", None)?;
        assert!(store.get("blob")?.is_none());
        Ok(())
    }

    #[test]
    fn failed_profile_publication_restores_the_previous_sign_in() -> Result<()> {
        for existing in [false, true] {
            let store = Credential::mock();
            if existing {
                store.store("original", "common", "first")?;
            }
            let result = store.store_for_setup("new", "consumers", "second", || -> Result<()> {
                assert_eq!(store.load("new", "consumers")?.as_deref(), Some("second"));
                anyhow::bail!("Configuration busy")
            });
            assert_eq!(result.unwrap_err().to_string(), "Configuration busy");
            assert_eq!(
                store.load("original", "common")?.as_deref(),
                existing.then_some("first")
            );
            store.store_for_setup("new", "consumers", "second", || Ok(()))?;
            assert_eq!(store.load("new", "consumers")?.as_deref(), Some("second"));
        }
        Ok(())
    }

    #[test]
    fn credential_rotation_and_tenant_isolation() -> Result<()> {
        let credential = Credential::mock();
        assert!(credential.load("app", "consumers")?.is_none());
        credential.store("app", "consumers", "first")?;
        assert!(credential.load("app", "organizations").is_err());
        assert!(credential.load("other", "consumers").is_err());
        // Cancelling setup after a switch must leave the original token usable.
        assert!(credential.load_for_setup("other", "consumers")?.is_none());
        assert!(credential.load_for_setup("app", "organizations")?.is_none());
        assert_eq!(
            credential.load_for_setup("APP", "Consumers")?.as_deref(),
            Some("first")
        );
        assert!(
            Credential::malformed_mock()
                .load_for_setup("app", "consumers")
                .is_err()
        );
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
    #[ignore = "requires dbus-run-session, gnome-keyring-daemon and secret-tool"]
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
        // Seed the attributes and payload written by keyring 3 independently
        // of the new backend, then verify read, rotation and logout.
        let status = std::process::Command::new("bash")
            .args([
                "-ec",
                r#"printf '%s' '{"app":"app","authority":"consumers","refresh":"old"}' |
                    secret-tool store --label=fixture service onedrive-fuse username "$1" target default"#,
                "seed",
                &format!("read:{}", personal.display()),
            ])
            .status()?;
        ensure!(status.success(), "Could not seed the test keyring");
        assert_eq!(
            Credential::new(&personal, false)?
                .load("app", "consumers")?
                .as_deref(),
            Some("old")
        );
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
        Credential::new(&personal, true)?.store("app", "consumers", "write-only")?;
        Credential::new(&work, false)?.store("other", "organizations", "work-only")?;
        forget(&personal)?;
        assert!(
            Credential::new(&personal, true)?
                .load("app", "consumers")?
                .is_none()
        );
        assert_eq!(
            Credential::new(&work, false)?
                .load("other", "organizations")?
                .as_deref(),
            Some("work-only")
        );
        assert!(
            Credential::new(&personal, false)?
                .load("app", "consumers")?
                .is_none()
        );
        Ok(())
    }
}
