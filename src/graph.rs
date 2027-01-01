use crate::auth_status::Issue;
use crate::credentials::{Credential, Sessions};
use crate::drive::{Change, DeltaPage, UploadContent};
use crate::drive::{Drive, Item, Listing, Replacement, Version, check, error, split, valid_name};
use crate::{activity, boottime};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use reqwest::{Method, StatusCode, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime};
use time::{
    OffsetDateTime,
    format_description::well_known::{Rfc2822, Rfc3339},
};
use url::Url;

mod browser;
mod folders;
mod integrity;
mod move_parents;
#[cfg(test)]
mod renewal_tests;
#[cfg(test)]
pub(crate) use renewal_tests::LOOPBACK;
mod link;
pub use link::{LinkFolder, LinkSource, LinkTarget};
mod shared;
mod sharing;
mod target;
mod thumbnails;
mod transfer;
pub use target::{Library, Target};

const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const CHUNK: usize = 10 * 320 * 1024;
const CHECK_NEW_UPLOAD: &str = "check_new_upload";
const CHECK_LOCK: &str = "check_lock";
const MOVE_PARENT: &str = "move_parent";

fn graph_url(url: &str) -> bool {
    url.strip_prefix(GRAPH)
        .is_some_and(|path| path.starts_with('/'))
}

fn personal_drive_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: Option<String>,
    message: String,
    interval: u64,
    expires_in: u64,
}

impl DeviceCode {
    fn show(&self, sign_in: SignIn) -> Result<()> {
        match sign_in {
            SignIn::Desktop { prompt, .. } => {
                let url = self.verification_uri.as_deref()
                    .and_then(crate::online::device_login_url)
                    .context("Microsoft did not return a supported device sign-in page. Try signing in from the terminal.")?;
                prompt(&self.user_code, url)
            }
            SignIn::Terminal => {
                eprintln!("{}", self.message);
                Ok(())
            }
            SignIn::Unattended | SignIn::Verify { .. } => unreachable!(),
        }
    }
}

/// The desktop receives a user code and verification page or a public
/// authorization URL. Credentials, callback codes and tokens stay here.
#[derive(Clone, Copy)]
pub enum SignIn {
    /// Use the configured credential slot, but read scopes and memory-only renewal.
    Verify {
        writable_profile: bool,
        interactive: bool,
    },
    Unattended,
    Terminal,
    Desktop {
        prompt: fn(&str, &str) -> Result<()>,
        browser: Option<fn(&str) -> Result<()>>,
        fresh: bool,
        personal: bool,
    },
}

impl From<bool> for SignIn {
    fn from(interactive: bool) -> Self {
        if interactive {
            Self::Terminal
        } else {
            Self::Unattended
        }
    }
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

struct Auth {
    health: Arc<SessionHealth>,
    client_id: String,
    authority: String,
    credential: Option<Credential>,
    scope: &'static str,
    tokens: Tokens,
    issued: Duration,
    #[cfg(test)]
    suspended: Duration,
}

#[derive(Default)]
struct SessionHealth {
    network: Arc<crate::drive::Connectivity>,
    graph: AuthHealth,
    sharepoint: AuthHealth,
    save_failed: AtomicBool,
}

impl SessionHealth {
    fn issue(&self) -> Option<Issue> {
        let requests = [self.graph.issue(), self.sharepoint.issue()];
        if requests.contains(&Some(Issue::SignIn)) {
            Some(Issue::SignIn)
        } else if self.save_failed.load(Relaxed) {
            Some(Issue::Keyring)
        } else if requests.contains(&Some(Issue::Temporary)) {
            Some(Issue::Temporary)
        } else {
            requests.into_iter().flatten().next()
        }
    }

    // A valid access token can outlive a failed keyring update. Clear the
    // warning only when we manage to store a refresh token again.
    fn saved(&self, result: Result<()>) -> Result<()> {
        self.save_failed.store(result.is_err(), Relaxed);
        result.context(Issue::Keyring)
    }
}

// Keep status independent of the locks held over token exchanges. A late
// response from an older request must not clear a newer sign-in failure.
#[derive(Default)]
struct AuthHealth {
    sequence: AtomicU64,
    latest: Mutex<AuthReport>,
}

#[derive(Default)]
struct AuthReport {
    sequence: u64,
    issue: Option<Issue>,
    first_failure: Option<Instant>,
}

impl AuthReport {
    fn record(&mut self, sequence: u64, issue: Option<Issue>, now: Instant) {
        if sequence < self.sequence {
            // A late success interrupts the failure streak without
            // replacing the newer request's displayed status.
            if issue.is_none() {
                self.first_failure = None;
            }
            return;
        }
        self.sequence = sequence;
        // Concurrent requests can all fail while Wi-Fi reconnects. Escalate
        // only on a new failure after 30 seconds of awake time.
        self.issue = if issue == Some(Issue::Temporary) {
            let first = *self.first_failure.get_or_insert(now);
            if now.duration_since(first) < Duration::from_secs(30) {
                Some(Issue::Retrying)
            } else {
                Some(Issue::Temporary)
            }
        } else {
            self.first_failure = None;
            issue
        };
    }
}

impl AuthHealth {
    fn track<T>(&self, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let started = self.sequence.fetch_add(1, Relaxed);
        let result = run();
        let issue = match &result {
            Ok(_) => None,
            // The nested Graph request already tracked its own failure.
            // It must not start the upload host's refresh grace period.
            Err(e) if e.is::<CommitCheckFailed>() => return result,
            Err(e) => match e.downcast_ref::<Issue>() {
                Some(issue @ (Issue::SignIn | Issue::Temporary)) => Some(*issue),
                _ => return result,
            },
        };
        self.latest.lock().record(started, issue, Instant::now());
        result
    }

    fn issue(&self) -> Option<Issue> {
        self.latest.lock().issue
    }
}

// The issue time also identifies which token a 401 rejected. A concurrent
// request may already have renewed it under the same session lock.
fn renew_token(issued: Duration, lifetime: u64, rejected: Option<Duration>, now: Duration) -> bool {
    rejected == Some(issued) || now.saturating_sub(issued).as_secs() >= lifetime.saturating_sub(90)
}

fn application_id(input: &str) -> Result<String> {
    let id = input.trim();
    ensure!(
        id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            }),
        "Set PILVORA_CLIENT_ID or --client-id to the Application (client) ID from \
         Entra > App registrations > your app > Overview (a GUID, e.g. xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx). \
         Do not use a client secret."
    );
    Ok(id.to_owned())
}

fn authority(tenant: &str) -> Result<String> {
    let tenant = tenant.trim();
    ensure!(
        tenant
            .split('.')
            .all(|part| !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "Use --tenant common, consumers, organizations, a directory ID or an Entra domain"
    );
    Ok(format!(
        "https://login.microsoftonline.com/{tenant}/oauth2/v2.0"
    ))
}

pub fn validate_settings(client_id: &str, tenant: &str, folder: &str) -> Result<()> {
    application_id(client_id)?;
    authority(tenant)?;
    validate_folder(folder)
}

fn validate_folder(folder: &str) -> Result<()> {
    ensure!(
        folder == "/" || (folder.starts_with('/') && folder[1..].split('/').all(valid_name)),
        "Use an absolute path within the drive or library"
    );
    Ok(())
}

// Errors at the token endpoint can contain credentials. Only surface the OAuth
// error name and numeric Entra code. Never dump the body or form parameters.
fn auth_error(stage: &str, status: StatusCode, body: &Value) -> anyhow::Error {
    let reason = body["error"]
        .as_str()
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 64
                && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .unwrap_or("unexpected_response");
    let code = body["error_codes"][0].as_u64().or_else(|| {
        body["error_description"]
            .as_str()?
            .strip_prefix("AADSTS")?
            .split_once(':')?
            .0
            .parse()
            .ok()
    });
    let detail = code.map(|c| format!(", AADSTS{c}")).unwrap_or_default();
    event!("auth stage={stage} error={reason}{detail}");
    let hint = match code {
        Some(700016) => {
            "Check the application ID and --tenant. For --tenant consumers the app registration must support personal Microsoft accounts."
        }
        Some(700038) => {
            "Verify the Application (client) ID in Entra > App registrations > Overview and check --tenant."
        }
        Some(50059 | 50194 | 90002 | 900023) => {
            "Set PILVORA_TENANT or --tenant to the Directory (tenant) ID from Entra > App registrations > your app > Overview."
        }
        Some(7000218) => {
            "Enable Allow public client flows under the app's Authentication settings in Entra."
        }
        Some(70011) => {
            "Check the app's delegated Graph permissions for this account and access mode. SharePoint discovery also needs Sites.Read.All."
        }
        Some(9002332) => {
            "Microsoft treated the app as work/school-only. For personal OneDrive, verify that the app supports personal accounts. For a mixed registration (AzureADandPersonalMicrosoftAccount), retry with --tenant common and select Personal account in the browser."
        }
        _ if reason == "authorization_declined" => "The sign-in request was declined.",
        _ if reason == "expired_token" => "Restart the command to obtain a new sign-in code.",
        _ if code.is_some() => {
            "Look up the numeric error code at https://login.microsoftonline.com/error."
        }
        _ => "Check the app's supported account types, public client flows and --tenant.",
    };
    anyhow::anyhow!("Microsoft {stage} failed (HTTP {status}, {reason}{detail}). {hint}")
}

fn auth_response(
    response: reqwest::blocking::Response,
    stage: &str,
    polling: bool,
) -> Result<Value> {
    let status = response.status();
    let body: Value = response
        .json()
        .with_context(|| format!("Microsoft {stage} returned invalid JSON (HTTP {status})"))?;
    check_auth_response(status, stage, polling, body)
}

fn check_auth_response(
    status: StatusCode,
    stage: &str,
    polling: bool,
    body: Value,
) -> Result<Value> {
    // Microsoft uses HTTP 400 for the ordinary wait between polling attempts.
    if polling && status == StatusCode::BAD_REQUEST {
        match body["error"].as_str() {
            Some("authorization_pending") => {
                event!("auth stage={stage} waiting for user consent");
                return Ok(body);
            }
            Some("slow_down") => {
                event!("auth stage={stage} increasing polling interval");
                return Ok(body);
            }
            _ => {}
        }
    }
    event!("auth stage={stage} http={}", status.as_u16());
    if !status.is_success() || body.get("error").is_some() {
        return Err(auth_error(stage, status, &body));
    }
    Ok(body)
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("Missing Graph field {key}"))
}

impl Auth {
    fn login(
        http: &Client,
        client_id: String,
        tenant: &str,
        write: bool,
        scope: &'static str,
        open: impl FnOnce(bool) -> Result<Option<Credential>>,
        sign_in: SignIn,
    ) -> Result<Self> {
        let client_id = application_id(&client_id)?;
        let saved_authority = authority(tenant)?;
        let audience = match tenant {
            "common" | "consumers" | "organizations" => tenant,
            _ => "directory",
        };
        event!("auth audience={audience} writable={write}");
        let desktop = matches!(sign_in, SignIn::Desktop { .. });
        let verify = matches!(sign_in, SignIn::Verify { .. });
        let (slot, sign_in) = match sign_in {
            SignIn::Verify {
                writable_profile,
                interactive,
            } => {
                ensure!(!write, "Verification requires read-only access");
                (writable_profile, SignIn::from(interactive))
            }
            _ => (write, sign_in),
        };
        let credential = open(slot).context(Issue::Keyring)?;
        let saved = match &credential {
            Some(store) if desktop => store.load_for_setup(&client_id, &saved_authority),
            Some(store) => store.load(&client_id, &saved_authority),
            None => Ok(None),
        };
        let tokens = if let Some(refresh) = saved.context(Issue::Keyring).map_err(|e| {
                if verify {
                    anyhow::anyhow!("Cannot use this saved sign-in. Check the keyring, profile, app and tenant, or retry verification with --no-remember in a terminal.").context(Issue::Keyring)
                } else if desktop {
                    e.context("Check the desktop keyring or clear Remember sign-in to use this session only.")
                } else {
                    e
                }
            })?
            && !matches!(sign_in, SignIn::Desktop { fresh: true, .. })
        {
            event!("auth using saved sign-in");
            Self::refresh(http, &client_id, &saved_authority, scope, refresh)
                .context(match sign_in {
                    _ if verify => "Saved sign-in could not be refreshed. Check the selected profile and account, or retry verification with --no-remember in a terminal.",
                    SignIn::Desktop { .. } => "Saved sign-in could not be refreshed. Under Sign-in options, select Sign in again.",
                    _ => "Saved sign-in could not be refreshed. If expired, run logout for this profile and sign in again.",
                })?
        } else {
            // Only narrow interactive account selection. Keep the profile's
            // original authority for keyring isolation and token refresh.
            let authority = if tenant.trim().eq_ignore_ascii_case("common")
                && matches!(sign_in, SignIn::Desktop { personal: true, .. })
            {
                authority("consumers")?
            } else {
                saved_authority.clone()
            };
            match sign_in {
                SignIn::Unattended if verify => return Err(anyhow::anyhow!("No saved sign-in for verification. Check the selected profile and account, or retry with --no-remember in a terminal.").context(Issue::SignIn)),
                SignIn::Unattended => return Err(anyhow::anyhow!("No remembered sign-in for this profile and access mode. Stop the service and run service install in a terminal.").context(Issue::SignIn)),
                SignIn::Desktop { browser: Some(open), .. } => browser::login(http, &authority, &client_id, scope, open)?,
                _ => Self::device_login(http, &authority, &client_id, scope, sign_in)?,
            }
        };
        Ok(Self {
            health: Arc::default(),
            client_id,
            authority: saved_authority,
            // Verification never saves a token. Setup persists only after Finish.
            credential: if verify || desktop { None } else { credential },
            scope,
            tokens,
            issued: boottime(),
            #[cfg(test)]
            suspended: Duration::ZERO,
        })
    }

    fn device_login(
        http: &Client,
        authority: &str,
        client_id: &str,
        scope: &str,
        sign_in: SignIn,
    ) -> Result<Tokens> {
        let response = http
            .post(format!("{authority}/devicecode"))
            .form(&[("client_id", client_id), ("scope", scope)])
            .send()?;
        let code: DeviceCode =
            serde_json::from_value(auth_response(response, "device code request", false)?)?;
        code.show(sign_in)?;
        let start = Instant::now();
        let mut interval = code.interval.max(1);
        while start.elapsed().as_secs() < code.expires_in {
            std::thread::sleep(Duration::from_secs(interval));
            let response = http
                .post(format!("{authority}/token"))
                .form(&[
                    ("client_id", client_id),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", &code.device_code),
                ])
                .send()?;
            let response = auth_response(response, "device sign-in", true)?;
            match response["error"].as_str() {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += 5,
                _ => return Ok(serde_json::from_value(response)?),
            }
        }
        bail!("Device code expired")
    }

    fn refresh(
        http: &Client,
        client_id: &str,
        authority: &str,
        scope: &str,
        refresh: String,
    ) -> Result<Tokens> {
        let request = http
            .post(format!("{authority}/token"))
            .timeout(Duration::from_secs(30))
            .form(&[
                ("client_id", client_id),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("scope", scope),
            ]);
        #[cfg(test)]
        let request = renewal_tests::route(request)?;
        let response = request
            .send()
            .inspect_err(|_| activity::network(false))
            .context(Issue::Temporary)?;
        let status = response.status();
        // A throttled identity endpoint may return an empty body. Retain
        // both the auth warning and the server's delay before parsing JSON.
        if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
            && let Some(seconds) = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(retry_after)
        {
            return Err(error(libc::EAGAIN)
                .context(crate::drive::RetryAfter(Duration::from_secs(seconds)))
                .context(Issue::Temporary));
        }
        let body: Value = response.json().context(Issue::Temporary)?;
        let issue = match (status.as_u16(), body["error"].as_str()) {
            (_, Some("temporarily_unavailable" | "server_error")) => Issue::Temporary,
            (400 | 401 | 403, _) => Issue::SignIn,
            _ => Issue::Temporary,
        };
        let body = check_auth_response(status, "token refresh", false, body).context(issue)?;
        let mut tokens: Tokens = serde_json::from_value(body).context(Issue::Temporary)?;
        if tokens.refresh_token.is_none() {
            tokens.refresh_token = Some(refresh);
        }
        Ok(tokens)
    }

    fn token_to_save(&self) -> Result<&str> {
        self.tokens
            .refresh_token
            .as_deref()
            .context("Microsoft did not issue a refresh token for --remember")
            .context(Issue::SignIn)
    }

    fn save(&self) -> Result<()> {
        if let Some(store) = &self.credential {
            let refresh = self.token_to_save()?;
            self.health
                .saved(store.store(&self.client_id, &self.authority, refresh))?;
        }
        Ok(())
    }

    fn refresh_token(&self) -> Result<String> {
        self.tokens
            .refresh_token
            .clone()
            .context("Remount to sign in again")
            .context(Issue::SignIn)
    }

    fn now(&self) -> Duration {
        let now = boottime();
        #[cfg(test)]
        let now = now + self.suspended;
        now
    }

    fn authorize(
        &mut self,
        http: &Client,
        request: RequestBuilder,
        rejected: Option<Duration>,
    ) -> Result<(RequestBuilder, Option<Duration>)> {
        if renew_token(self.issued, self.tokens.expires_in, rejected, self.now()) {
            self.tokens = self.health.network.renew(|| {
                Self::refresh(
                    http,
                    &self.client_id,
                    &self.authority,
                    self.scope,
                    self.refresh_token()?,
                )
            })?;
            self.issued = self.now();
            self.save()?;
        }
        Ok((
            request.bearer_auth(&self.tokens.access_token),
            Some(self.issued),
        ))
    }
}

pub struct Graph {
    http: Client,
    auth: Arc<Mutex<Auth>>,
    health: Arc<SessionHealth>,
    sharepoint: Arc<Mutex<Option<transfer::SharePoint>>>,
    shared_writes: bool,
    link_root: Option<String>,
    owner: Option<shared::Binding>,
    drive_id: String,
    work_drive: bool,
    personal_drive: bool,
    recycle_empty_folders_without_ctag: bool,
    library_user: Option<String>,
    drive_web_url: Option<String>,
    recycle_bin: Option<String>,
    folder_web_url: Option<String>,
    base: String,
    root: String,
    sessions: Option<Sessions>,
    // Signed capabilities for mounts without credential persistence.
    memory_sessions: Mutex<std::collections::HashMap<String, (String, Instant)>>,
    thumbnail_links: std::sync::OnceLock<thumbnails::Links>,
    no_read_batch: AtomicBool,
    move_parents: move_parents::MoveParents,
    quota: Mutex<(Instant, Option<(u64, u64)>)>,
}

fn recycle_bin_url(drive: &Value) -> Option<String> {
    match drive["driveType"].as_str()? {
        "personal" => Some("https://onedrive.live.com/recycle".into()),
        "business" | "documentLibrary" => {
            // The drive webUrl identifies the library. Only use its parent
            // for recognizable site roots, never a selected folder's URL.
            let link = web_url(drive)?;
            let url = url::Url::parse(&link).ok()?;
            target::sharepoint_host(&url)?;
            let library = url.path().trim_end_matches('/');
            let (site, _) = library.rsplit_once('/')?;
            let parts: Vec<_> = site.split('/').collect();
            if !site.is_empty()
                && !matches!(parts.as_slice(),
                ["", "personal" | "sites" | "teams", name] if !name.is_empty())
            {
                return None;
            }
            Some(format!(
                "{}{site}/_layouts/15/RecycleBin.aspx",
                url.origin().ascii_serialization()
            ))
        }
        _ => None,
    }
}

fn web_url(row: &Value) -> Option<String> {
    let url = Url::parse(row["webUrl"].as_str()?).ok()?;
    crate::online::browser_url(url.as_str()).then(|| url.into())
}

fn file_times(modified: SystemTime) -> Value {
    let time = crate::utc_millis(modified);
    json!({"lastModifiedDateTime":time})
}

fn item(row: &Value) -> Result<Item> {
    let modified = row["fileSystemInfo"]["lastModifiedDateTime"]
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
    Ok(Item {
        content: integrity::content(row),
        has_thumbnail: row
            .get("thumbnails")
            .map(|_| thumbnails::url(row).is_some()),
        shared: row["shared"].is_object(),
        version: Some(Version {
            id: text(row, "id")?.into(),
            etag: text(row, "eTag")?.into(),
        }),
        size: row["size"].as_u64().context("Missing file size")?,
        modified: match modified.filter(|_| !row["folder"].is_object()) {
            Some(time) => time.into(),
            None => OffsetDateTime::parse(text(row, "lastModifiedDateTime")?, &Rfc3339)?.into(),
        },
        folder: row["folder"].is_object(),
    })
}

impl UploadContent {
    // A folder cTag describes its children, and a shortcut has a separate owner.
    fn from_row(row: &Value) -> Option<Self> {
        if !row["file"].is_object()
            || !row["folder"].is_null()
            || !row["remoteItem"].is_null()
            || !row["deleted"].is_null()
        {
            return None;
        }
        Some(Self {
            tag: row["cTag"].as_str().filter(|tag| single_tag(tag))?.into(),
            size: row["size"].as_i64().filter(|n| *n >= 0)?,
        })
    }
}

// Graph tags may embed item IDs. Allow comparisons across retries in one
// process without recording raw tags or stable identifiers.
fn upload_versions(
    expected: &Version,
    observed: &Version,
    content: Option<&UploadContent>,
) -> String {
    use std::hash::{BuildHasher, RandomState};
    static KEY: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);
    let fingerprint = |value: &str| format!("{:016x}", KEY.hash_one(value));
    format!(
        "item={} same_item={} expected_etag={} etag={} ctag={} size={}",
        fingerprint(&expected.id),
        expected.id == observed.id,
        fingerprint(&expected.etag),
        fingerprint(&observed.etag),
        content.map_or_else(|| "unknown".into(), |c| fingerprint(&c.tag)),
        content.map_or_else(|| "unknown".into(), |c| c.size.to_string()),
    )
}

#[test]
fn upload_diagnostics_distinguish_metadata_and_content_changes() {
    let base = Version {
        id: "private-item".into(),
        etag: "private-original".into(),
    };
    let mut current = base.clone();
    let mut content = UploadContent {
        tag: "private-content".into(),
        size: 12,
    };
    let first = upload_versions(&base, &current, Some(&content));
    current.etag = "private-new".into();
    let retry = upload_versions(&base, &current, Some(&content));
    assert!(!retry.contains("private"));
    assert_ne!(first, retry);
    assert_eq!(
        first.split_once(" ctag=").unwrap().1,
        retry.split_once(" ctag=").unwrap().1
    );
    content.tag.push('2');
    assert_ne!(retry, upload_versions(&base, &current, Some(&content)));
    assert!(upload_versions(&base, &current, None).contains("ctag=unknown"));
}

fn matching_folder(row: &Value, name: &str) -> Result<Item> {
    // Don't send children to a shortcut, a renamed item or a case alias.
    if row["name"].as_str() != Some(name)
        || !row["folder"].is_object()
        || !row["remoteItem"].is_null()
        || !row["deleted"].is_null()
    {
        bail!(error(libc::EEXIST));
    }
    item(row)
}

fn encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn encoded_path(path: &str) -> String {
    path.split('/').map(encode).collect::<Vec<_>>().join("/")
}

fn endpoint(root: &str, path: &str, action: &str) -> String {
    if path == "/" {
        return format!("{root}{action}");
    }
    let path = encoded_path(path);
    let colon = if action.is_empty() { "" } else { ":" };
    format!("{root}:{path}{colon}{action}")
}

fn upload_body(behavior: &str, modified: SystemTime) -> Value {
    json!({"item": {
        "@microsoft.graph.conflictBehavior":behavior,
        "fileSystemInfo":file_times(modified)
    }})
}

fn move_body(name: &str, parent_id: Option<&str>, modified: Option<SystemTime>) -> Value {
    let mut body = json!({"name": name, "@microsoft.graph.conflictBehavior": "fail"});
    if let Some(id) = parent_id {
        body["parentReference"] = json!({"id": id});
    }
    if let Some(time) = modified {
        body["fileSystemInfo"] = file_times(time);
    }
    body
}

#[derive(Debug)]
pub(crate) struct RemoteFull(String);
impl std::fmt::Display for RemoteFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn graph_error(status: StatusCode, body: &Value) -> anyhow::Error {
    let mut detail = format!("OneDrive HTTP {status}");
    let mut node = &body["error"];
    while node.is_object() {
        if let Some(code) = node["code"].as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 80
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        }) {
            detail.push_str(&format!(" [{code}]"));
            event!("graph error_code={code}");
        }
        node = node.get("innerError").unwrap_or(&node["innererror"]);
    }
    // Read only the error fields. Do not echo raw payloads, links or tokens.
    if let Some(message) = body["error"]["message"].as_str() {
        let lower = message.to_ascii_lowercase();
        if lower.contains("tenant does not have a spo license") {
            event!("graph tenant_missing_sharepoint_license");
            detail.push_str(": This organization has no SharePoint Online license. For personal OneDrive, use --tenant consumers with an app registered for personal Microsoft accounts.");
        } else if ![
            "://",
            "bearer ",
            "access_token",
            "refresh_token",
            "authkey=",
            "tempauth=",
            "sig=",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
        {
            let line: String = message
                .chars()
                .take(400)
                .filter(|c| !c.is_control())
                .collect();
            detail.push_str(&format!(": {line}"));
        }
    }
    let code = match status.as_u16() {
        400 => libc::EINVAL,
        401 | 403 => libc::EACCES,
        404 => libc::ENOENT,
        409 => libc::EEXIST,
        410 | 412 => libc::ESTALE,
        423 => libc::EBUSY,
        429 => libc::EAGAIN,
        507 => return error(libc::ENOSPC).context(RemoteFull(detail)),
        _ => libc::EIO,
    };
    error(code).context(detail)
}

pub(crate) fn retry_after(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok().or_else(|| {
        let deadline = OffsetDateTime::parse(s, &Rfc2822).ok()?.unix_timestamp();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        Some((deadline - now).max(0) as u64)
    })
}

fn retry_delay(attempt: u32, after: Option<&str>) -> Option<Duration> {
    if attempt >= 3 {
        return None;
    }
    let seconds = match after {
        Some(s) => retry_after(s)?,
        None => 1 << attempt,
    };
    // Do not shorten a server-requested wait to fit the retry budget.
    (seconds <= 30).then(|| Duration::from_secs(seconds))
}

// Only a new file is expected to be absent. The same response when
// replacing a file is evidence of a conflict and needs full diagnostics.
fn expected_absence(operation: &str, status: StatusCode, body: &Value) -> bool {
    matches!(operation, CHECK_NEW_UPLOAD | CHECK_LOCK)
        && status == StatusCode::NOT_FOUND
        && body["error"]["code"] == "itemNotFound"
}

#[derive(Debug)]
struct ProbeLocked(Duration);

impl std::fmt::Display for ProbeLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upload check temporarily locked")
    }
}

#[derive(Debug)]
struct CommitCheckFailed;

impl std::fmt::Display for CommitCheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not verify upload destination before retry")
    }
}

#[cfg(test)]
fn send(
    operation: &'static str,
    request: RequestBuilder,
    authorize: impl FnMut(
        RequestBuilder,
        Option<Duration>,
    ) -> Result<(RequestBuilder, Option<Duration>)>,
) -> Result<Response> {
    send_checked(None, operation, request, authorize, || Ok(()))
}

// reqwest returns after headers. Watch body reads separately so a stalled
// listing or download is detected without classifying disk errors as outages.
struct Response {
    inner: reqwest::blocking::Response,
    monitor: Option<Arc<crate::drive::Connectivity>>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Response")
            .field(&self.inner.status())
            .finish()
    }
}

impl std::ops::Deref for Response {
    type Target = reqwest::blocking::Response;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Response {
    fn json<T: serde::de::DeserializeOwned>(self) -> reqwest::Result<T> {
        self.inner.json().inspect_err(|e| {
            if let Some(link) = self.monitor {
                link.failed(e);
            }
        })
    }
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).inspect_err(|e| {
            if let Some(link) = &self.monitor
                && let Some(err) = e.get_ref().and_then(|e| e.downcast_ref::<reqwest::Error>())
            {
                link.failed(err);
            }
        })
    }
}

fn send_checked(
    network: Option<&Arc<crate::drive::Connectivity>>,
    operation: &'static str,
    mut request: RequestBuilder,
    mut authorize: impl FnMut(
        RequestBuilder,
        Option<Duration>,
    ) -> Result<(RequestBuilder, Option<Duration>)>,
    before_replay: impl Fn() -> Result<()>,
) -> Result<Response> {
    event!("graph operation={operation} started");
    let start = Instant::now();
    let read = operation == "shared_read_batch"
        || request
            .try_clone()
            .and_then(|r| r.build().ok())
            .is_some_and(|r| r.method() == Method::GET);
    let mut attempt = 0;
    let mut rejected = None;
    let mut retried_auth = false;
    let monitor = network.filter(|_| !matches!(operation, "socket_io" | "thumbnail"));
    let check_link = || {
        ensure!(
            operation == "reconnect" || !network.is_some_and(|n| n.disconnected()),
            error(libc::ENETDOWN)
        );
        Ok(())
    };
    // Authorization and replay validation precede transmission. Only a
    // committing PUT we have not sent can safely be deferred here.
    let namespace = matches!(
        operation,
        "rename" | "create_folder" | "recycle_folder" | "recycle_file"
    );
    let unsent = |err| {
        if matches!(operation, "upload_empty" | "upload_chunk") {
            before_upload_commit(err)
        } else if namespace {
            crate::drive::before_mutation(err)
        } else {
            err
        }
    };
    let (response, authenticated) = loop {
        // Clone before authorization: retries must preserve the body, range
        // and preconditions, but never carry a second or expired bearer.
        let next = request.try_clone();
        check_link().map_err(unsent)?;
        let (authorized, issued) = authorize(request, rejected.take()).map_err(unsent)?;
        // A wait or token renewal can outlive the destination precondition.
        // Run after authorization releases its locks: verification uses Graph.
        if attempt > 0 || retried_auth {
            before_replay()?;
        }
        check_link().map_err(unsent)?;
        #[cfg(test)]
        let authorized = renewal_tests::route(authorized)?;
        let result = authorized.send().map_err(reqwest::Error::without_url);
        if let (Some(link), Err(err)) = (monitor, &result)
            && operation != "confirm_upload"
            // An ambiguous chunk has its own read-only session check. Let
            // that check establish connectivity before blocking recovery.
            && (operation != "upload_chunk" || (err.is_connect() && !err.is_timeout()))
        {
            link.failed(err);
        }
        // Optional discovery can fail independently of normal drive access.
        if !matches!(operation, "socket_io" | "thumbnail") {
            activity::network(result.is_ok() && !network.is_some_and(|link| link.disconnected()));
        }
        // No HTTP request reached the destination if connection setup
        // failed. Keep timeouts and lost responses on the uncertain path.
        if namespace
            && result
                .as_ref()
                .is_err_and(|e| e.is_connect() && !e.is_timeout())
        {
            return Err(unsent(result.unwrap_err().into()));
        }
        if matches!(operation, "upload_chunk" | "upload_empty")
            && crate::writeback::queue_retry()
            && result
                .as_ref()
                .is_err_and(|e| e.is_connect() && !e.is_timeout())
        {
            return Err(before_upload_commit(result.unwrap_err().into()));
        }
        // An explicit 401 means the server refused the request. Never infer
        // that from a transport failure, a permission denial or a signed URL.
        if !retried_auth
            && result
                .as_ref()
                .is_ok_and(|r| r.status() == StatusCode::UNAUTHORIZED)
            && let Some(issued) = issued
            && let Some(next) = next
        {
            retried_auth = true;
            rejected = Some(issued);
            request = next;
            activity::RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            event!("graph operation={operation} http=401 retry_auth=true");
            continue;
        }
        let retry = match &result {
            Err(e) => {
                event!("graph operation={operation} transport_error");
                read && (e.is_connect() || e.is_timeout() || e.is_request())
            }
            Ok(r) => {
                r.status() == StatusCode::TOO_MANY_REQUESTS
                    || (read && matches!(r.status().as_u16(), 408 | 500 | 502 | 503 | 504))
            }
        };
        let after = result
            .as_ref()
            .ok()
            .and_then(|r| r.headers().get("retry-after")?.to_str().ok());
        // Discovery and reconnect already have interruptible backoff.
        if retry
            && !network.is_some_and(|n| n.disconnected())
            && !matches!(
                operation,
                "socket_io" | "reconnect" | "thumbnail" | CHECK_LOCK
            )
            && !(crate::writeback::queue_retry()
                && matches!(
                    operation,
                    "check_upload"
                        | CHECK_NEW_UPLOAD
                        | "check_commit"
                        | MOVE_PARENT
                        | "create_upload_session"
                        | "upload_status"
                        | "upload_chunk"
                        | "upload_empty"
                ))
            && let Some(delay) = retry_delay(attempt, after)
            && let Some(next) = next
        {
            attempt += 1;
            activity::RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            event!(
                "graph operation={operation} retry={attempt} delay_s={}",
                delay.as_secs()
            );
            drop(result);
            if matches!(
                operation,
                "shared_read_batch"
                    | "shared_read_alias"
                    | "shared_range_metadata"
                    | "verify_shared_range"
            ) {
                shared::wait_for_retry(delay, &before_replay)?;
            } else {
                std::thread::sleep(delay);
            }
            request = next;
        } else {
            // Exhaust bounded read-only confirmation attempts before a
            // transport failure closes the gate on this upload session.
            if operation == "confirm_upload"
                && let (Some(link), Err(err)) = (monitor, &result)
            {
                link.failed(err);
            }
            break (result?, issued.is_some());
        }
    };
    // Diagnostic reads can stall after the headers too. Keep the HTTP
    // status and Retry-After even if the diagnostic body is incomplete.
    let mut response = Response {
        inner: response,
        monitor: monitor.cloned(),
    };
    let status = response.status();
    let elapsed_ms = start.elapsed().as_millis();
    let unmodified = operation == MOVE_PARENT && status == StatusCode::NOT_MODIFIED;
    let mut body = Value::Null;
    // A 429 and its deadline are authoritative in the headers. Never wait
    // for a diagnostic body with the transfer timeout while holding a save.
    if !status.is_success()
        && !unmodified
        && operation != "preview_link"
        && status != StatusCode::TOO_MANY_REQUESTS
        && !(operation == "upload_chunk" && matches!(status.as_u16(), 408 | 500 | 502 | 503 | 504))
        && (graph_url(response.url().as_str())
            || (cfg!(test)
                && matches!(operation, CHECK_LOCK | "list_children")
                && response.url().host_str() == Some("127.0.0.1")))
    {
        body = serde_json::from_reader(response.by_ref().take(16 * 1024)).unwrap_or_default();
        if expected_absence(operation, status, &body) {
            event!(
                "graph operation={operation} http=404 elapsed_ms={elapsed_ms} result=absent expected=true"
            );
            return Err(error(libc::ENOENT));
        }
    }
    event!(
        "graph operation={operation} http={} elapsed_ms={elapsed_ms}",
        status.as_u16(),
    );
    if status.is_success() || unmodified {
        return Ok(response);
    }
    if (matches!(operation, "shared_delta" | "shared_read_batch")
        && matches!(status.as_u16(), 405 | 501))
        || (operation == "socket_io" && matches!(status.as_u16(), 400 | 403 | 404 | 405 | 501))
    {
        return Err(error(libc::EOPNOTSUPP));
    }
    // Only the validated itemNotFound response above proves a lock is free.
    if operation == CHECK_LOCK && status == StatusCode::NOT_FOUND {
        return Err(error(libc::EIO));
    }
    let err = graph_error(status, &body);
    if authenticated && status == StatusCode::UNAUTHORIZED {
        return Err(err.context(Issue::SignIn));
    }
    // Preserve server deadlines across delta, pin and upload retries.
    let refused_put = status == StatusCode::TOO_MANY_REQUESTS
        && matches!(operation, "upload_empty" | "upload_chunk");
    let refused_change = namespace && status == StatusCode::TOO_MANY_REQUESTS;
    if refused_put
        || refused_change
        || matches!(
            operation,
            "delta"
                | "check_path"
                | "check_folder"
                | "check_empty"
                | MOVE_PARENT
                | "reconnect"
                | "check_upload"
                | "check_commit"
                | "upload_chunk"
                | CHECK_NEW_UPLOAD
                | "create_upload_session"
                | "upload_status"
                | "shared_delta"
                | "shared_read_batch"
                | "delta_root"
                | "socket_io"
                | "list_children"
                | "shared_children"
                | "thumbnail"
                | "download_metadata"
                | "download"
                | "verify_download"
                | "verify_folder"
        ) && (matches!(status.as_u16(), 429 | 503)
            || (matches!(
                operation,
                "check_upload"
                    | "check_path"
                    | "check_folder"
                    | "check_empty"
                    | MOVE_PARENT
                    | "check_commit"
                    | "upload_chunk"
                    | CHECK_NEW_UPLOAD
                    | "create_upload_session"
                    | "reconnect"
                    | "upload_status"
            ) && matches!(status.as_u16(), 408 | 500 | 502 | 504)))
    {
        let deadline = response
            .headers()
            .get("retry-after")
            .and_then(|s| s.to_str().ok())
            .and_then(retry_after);
        let seconds = deadline.unwrap_or(
            if operation == "reconnect" || operation == "upload_chunk" && !refused_put {
                0
            } else {
                30
            },
        );
        let err = err.context(crate::drive::RetryAfter(Duration::from_secs(seconds)));
        if deadline.is_none() && matches!(operation, "list_children" | "verify_folder") {
            return Err(err.context(crate::drive::ListingBackoff(Duration::from_secs(seconds))));
        }
        return Err(if refused_put || refused_change {
            unsent(err)
        } else {
            err
        });
    }
    // A status probe after a lost PUT response cannot establish that the
    // write failed. Only classify explicit refusals of the upload itself.
    if status == StatusCode::LOCKED
        && matches!(
            operation,
            CHECK_NEW_UPLOAD
                | "check_upload"
                | "create_upload_session"
                | "upload_empty"
                | "upload_chunk"
                | "upload_status"
                | "check_commit"
                | MOVE_PARENT
        )
    {
        let after = response
            .headers()
            .get("retry-after")
            .and_then(|s| s.to_str().ok())
            .and_then(retry_after)
            .unwrap_or_default();
        if matches!(operation, "upload_status" | "check_commit" | MOVE_PARENT) {
            return Err(err.context(ProbeLocked(Duration::from_secs(after))));
        }
        return Err(err.context(crate::drive::UploadLocked(Duration::from_secs(after))));
    }
    Err(err)
}

fn verify_range(
    status: StatusCode,
    content_range: Option<&str>,
    start: u64,
    end: u64,
    size: u64,
) -> Result<()> {
    match status {
        StatusCode::PARTIAL_CONTENT => {
            let expected = format!("bytes {start}-{end}/{size}");
            ensure!(
                content_range == Some(&expected),
                "OneDrive returned an unexpected Content-Range"
            );
        }
        // Graph may ignore Range. Never silently download a large file for a thumbnail.
        StatusCode::OK if start == 0 && end + 1 == size => {}
        _ => bail!("OneDrive did not honor the requested byte range"),
    }
    Ok(())
}

impl Graph {
    pub fn login(
        client_id: String,
        tenant: &str,
        folder: &str,
        write: bool,
        remember_in: Option<&Path>,
        interactive: bool,
    ) -> Result<Self> {
        Self::login_target(
            client_id,
            tenant,
            Target::OneDrive,
            folder,
            write,
            remember_in,
            interactive,
        )
    }

    pub fn login_target(
        client_id: String,
        tenant: &str,
        target: Target<'_>,
        folder: &str,
        write: bool,
        remember_in: Option<&Path>,
        interactive: impl Into<SignIn>,
    ) -> Result<Self> {
        validate_settings(&client_id, tenant, folder)?;
        target.validate(tenant)?;
        let mut graph = Self::authenticate(
            client_id,
            tenant,
            write,
            target.scope(write),
            remember_in,
            interactive.into(),
        )?;
        graph.shared_writes = write && !matches!(target, Target::OneDrive);
        let (drive, user) = target.resolve(|op, url| graph.get(op, url))?;
        *graph.sharepoint.lock() = transfer::SharePoint::from_drive(&drive);
        graph.drive_web_url = web_url(&drive);
        graph.work_drive = matches!(
            drive["driveType"].as_str(),
            Some("business" | "documentLibrary")
        );
        graph.personal_drive = drive["driveType"] == "personal";
        graph.recycle_bin = recycle_bin_url(&drive);
        graph.library_user = user;
        graph.drive_id = text(&drive, "id")?.into();
        graph.base = format!("{GRAPH}/drives/{}", encode(&graph.drive_id));
        *graph.quota.get_mut() = (Instant::now(), quota(&drive));
        graph.select_folder(folder)?;
        Ok(graph)
    }

    fn authenticate(
        client_id: String,
        tenant: &str,
        write: bool,
        scope: &'static str,
        remember_in: Option<&Path>,
        sign_in: SignIn,
    ) -> Result<Self> {
        // Verification only reads metadata. Avoid the long file-transfer
        // timeout on each attempt when a listing stalls.
        let timeout = if matches!(sign_in, SignIn::Verify { .. }) {
            30
        } else {
            600
        };
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(timeout))
            .build()?;
        let auth = Auth::login(
            &http,
            client_id,
            tenant,
            write,
            scope,
            |slot| {
                remember_in
                    .map(|state| Credential::new(state, slot))
                    .transpose()
            },
            sign_in,
        )?;
        let sessions = Sessions::open(remember_in.filter(|_| write && auth.credential.is_some()))
            .context(Issue::Keyring)?;
        Ok(Self {
            http,
            health: auth.health.clone(),
            auth: Arc::new(Mutex::new(auth)),
            sharepoint: Arc::new(Mutex::new(None)),
            shared_writes: false,
            link_root: None,
            owner: None,
            drive_id: String::new(),
            work_drive: false,
            personal_drive: false,
            recycle_empty_folders_without_ctag: false,
            library_user: None,
            drive_web_url: None,
            recycle_bin: None,
            folder_web_url: None,
            base: String::new(),
            root: String::new(),
            sessions,
            memory_sessions: Default::default(),
            thumbnail_links: Default::default(),
            no_read_batch: AtomicBool::new(false),
            move_parents: move_parents::MoveParents::default(),
            quota: Mutex::new((Instant::now(), None)),
        })
    }

    /// Resolve a path from the drive root, even when changing an earlier choice.
    pub fn select_folder(&mut self, folder: &str) -> Result<()> {
        validate_folder(folder)?;
        self.move_parents.clear();
        let root = format!("{}/root", self.base);
        if folder != "/" {
            let root = self
                .get("resolve_folder", &endpoint(&root, folder, ""))
                .context("Drive opened, but Graph could not resolve the requested --folder")?;
            ensure!(
                root["folder"].is_object() && root["remoteItem"].is_null(),
                "Expected a folder in the selected drive or library"
            );
            self.root = self.by_id(text(&root, "id")?);
            self.folder_web_url = web_url(&root);
        } else {
            self.root = root;
            self.folder_web_url = None;
        }
        Ok(())
    }

    /// Folder picker: avoid fetching file versions, sizes and timestamps
    /// for every item, particularly in large document libraries.
    pub fn child_folders(&self, folder: &str) -> Result<Vec<String>> {
        validate_folder(folder)?;
        folders::children(&self.root, folder, |url| self.get("list_folders", url))
    }

    /// The setup client calls this only after Cache::bind verifies the drive.
    pub fn remember_after_bind<T>(
        &mut self,
        state: &Path,
        write: bool,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let store = Credential::new(state, write)?;
        self.sessions = Sessions::open(write.then_some(state))?;
        let mut auth = self.auth.lock();
        let result = store.store_for_setup(
            &auth.client_id,
            &auth.authority,
            auth.token_to_save()?,
            publish,
        )?;
        auth.credential = Some(store);
        Ok(result)
    }

    pub fn drive_id(&self) -> &str {
        &self.drive_id
    }

    /// Enable the eTag fallback on the signed-in Personal drive.
    pub fn allow_recycling_empty_folders_without_ctag(&mut self) {
        self.recycle_empty_folders_without_ctag =
            self.personal_drive && self.owner.is_none() && self.link_root.is_none();
    }

    fn by_id(&self, id: &str) -> String {
        format!("{}/items/{}", self.base, encode(id))
    }

    fn request(&self, method: Method, url: &str) -> Result<RequestBuilder> {
        let url = Url::parse(url)?;
        ensure!(graph_url(url.as_str()), "Unexpected Graph URL");
        Ok(self.http.request(method, url))
    }

    // Publish before releasing Auth so a waiting caller sees the outage.
    fn renewal_failed(&self, operation: &str, error: &anyhow::Error) {
        if !matches!(operation, "socket_io" | "thumbnail")
            && let Some(err) = error.downcast_ref::<reqwest::Error>()
        {
            self.health.network.failed(err);
        }
    }

    fn send(&self, operation: &'static str, request: RequestBuilder) -> Result<Response> {
        self.send_checked(operation, request, || Ok(()))
    }

    fn send_checked(
        &self,
        operation: &'static str,
        request: RequestBuilder,
        before_replay: impl Fn() -> Result<()>,
    ) -> Result<Response> {
        self.health.graph.track(|| {
            send_checked(
                Some(&self.health.network),
                operation,
                request,
                |request, rejected| {
                    let mut auth = self.auth.lock();
                    // Requests waiting on an earlier token exchange must
                    // recheck before attempting another one.
                    ensure!(
                        operation == "reconnect" || !self.disconnected(),
                        error(libc::ENETDOWN)
                    );
                    auth.authorize(&self.http, request, rejected)
                        .inspect_err(|e| self.renewal_failed(operation, e))
                },
                before_replay,
            )
        })
    }

    fn verify_upload_parent(&self, parent: &str, id: &str) -> Result<()> {
        let changed = || error(libc::ESTALE).context(crate::drive::UploadParentChanged);
        match self.move_parent(parent, None) {
            Ok(actual) if actual == id => Ok(()),
            Ok(_) => Err(changed()),
            Err(e)
                if matches!(
                    e.downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ESTALE)
                ) =>
            {
                Err(changed())
            }
            Err(e) => Err(e),
        }
    }

    fn check_commit(
        &self,
        path: &str,
        version: Option<&Version>,
        parent_id: Option<&str>,
        content: Option<&UploadContent>,
    ) -> Result<()> {
        if let Some(id) = parent_id {
            self.verify_upload_parent(split(path).0, id)?;
        }
        if let Some(binding) = &self.owner {
            binding.verify(self)?;
        }
        if let Some(version) = version
            && let Err(e) = self
                .verify_path_for("check_commit", path, version, content)
                .and_then(|item| {
                    ensure!(!item.folder, error(libc::ESTALE));
                    Ok(())
                })
        {
            // Only absence at the expected path is a conflict. A missing
            // upload session or shortcut has its own recovery semantics.
            if e.downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
                == Some(libc::ENOENT)
            {
                return Err(error(libc::ESTALE));
            }
            return Err(e);
        }
        Ok(())
    }

    fn get(&self, operation: &'static str, url: &str) -> Result<Value> {
        let mut request = self.request(Method::GET, url)?;
        if matches!(
            operation,
            "check_upload" | "check_commit" | CHECK_NEW_UPLOAD | CHECK_LOCK | MOVE_PARENT
        ) {
            // Metadata must not inherit the large upload body timeout.
            request = request.timeout(Duration::from_secs(10));
            return upload_json(self.send(operation, request)?);
        }
        Ok(self
            .send(operation, request)?
            .json()
            .map_err(reqwest::Error::without_url)?)
    }

    fn verify_path(&self, path: &str, version: &Version) -> Result<Item> {
        self.verify_path_for("check_path", path, version, None)
    }

    fn verify_path_for(
        &self,
        operation: &'static str,
        path: &str,
        version: &Version,
        content: Option<&UploadContent>,
    ) -> Result<Item> {
        let row = self.get(operation, &endpoint(&self.root, path, ""))?;
        if self.shared_writes {
            shared::check_member(&row, &self.drive_id, split(path).1)?;
        }
        let current = item(&row)?;
        let observed = current.version.as_ref().context("Missing item version")?;
        let after = UploadContent::from_row(&row);
        if operation == "check_commit" {
            event!(
                "upload versions stage=check_commit {}",
                upload_versions(version, observed, after.as_ref())
            );
        }
        if observed.id != version.id || !row["remoteItem"].is_null() || !row["deleted"].is_null() {
            bail!(error(libc::ESTALE));
        }
        if self.link_root.is_some() {
            ensure!(
                observed.etag == version.etag && single_tag(&version.etag),
                error(libc::ESTALE)
            );
        }
        if let Some(before) = content
            && let Some(after) = after
        {
            ensure!(before == &after, error(libc::ESTALE));
            if observed.etag != version.etag {
                // Graph path resolution is case-insensitive. A case-only
                // rename keeps the ID and content but changes the destination.
                ensure!(
                    row["name"].as_str() == Some(split(path).1),
                    error(libc::ESTALE)
                );
                event!("upload recheck: eTag changed with unchanged file content");
            }
        } else if observed.etag != version.etag {
            bail!(error(libc::ESTALE));
        }
        Ok(current)
    }

    fn move_parent(&self, path: &str, expected: Option<&str>) -> Result<String> {
        // A shared destination may move outside the linked tree while an
        // editor is open. Never use the short-lived move cache for these.
        if let Some(root) = &self.link_root {
            let row = self.get(MOVE_PARENT, &endpoint(&self.root, path, ""))?;
            let id = text(&row, "id")?;
            shared::check_folder(&row, &self.drive_id, expected.unwrap_or(id))?;
            if path == "/" {
                ensure!(id == root, error(libc::ESTALE));
            } else {
                shared::check_member(&row, &self.drive_id, split(path).1)?;
            }
            return Ok(id.into());
        }
        self.move_parents.get(path, expected, |tag| {
            let url = endpoint(&self.root, path, "")
                + "?$select=id,name,eTag,folder,remoteItem,deleted,parentReference";
            let mut request = self.request(Method::GET, &url)?;
            if let Some(tag) = tag {
                request = request.header("If-None-Match", tag);
            }
            let response = self.send(MOVE_PARENT, request.timeout(Duration::from_secs(10)))?;
            if response.status() == StatusCode::NOT_MODIFIED {
                return Ok(None);
            }
            let row = upload_json(response)?;
            if self.shared_writes && path != "/" {
                shared::check_member(&row, &self.drive_id, split(path).1)?;
            }
            Ok(Some(row))
        })
    }

    fn resume_offset(&self, url: &str, size: u64, uncertain: bool) -> Result<u64> {
        // Only precommit status checks can hand delays to write-back.
        // Preserve bounded GET retries after a possibly committed PUT.
        let operation = if uncertain {
            "confirm_upload"
        } else {
            "upload_status"
        };
        let data = upload_json(self.transfer(operation, Method::GET, url, |r| {
            r.timeout(Duration::from_secs(15))
        })?)?;
        resume_offset(&data, size)
    }
}

fn resume_offset(data: &Value, size: u64) -> Result<u64> {
    let ranges = data["nextExpectedRanges"]
        .as_array()
        .context("Missing session ranges")?;
    let [range] = ranges.as_slice() else {
        bail!(
            "Expected one remaining upload range, received {}. Local copy kept",
            ranges.len()
        );
    };
    let (start, end) = range
        .as_str()
        .and_then(|s| s.split_once('-'))
        .context("Invalid upload range")?;
    let number = |s: &str| -> Result<u64> {
        ensure!(
            s.bytes().all(|b| b.is_ascii_digit()),
            "Invalid upload range"
        );
        s.parse().context("Invalid upload range")
    };
    let offset = number(start)?;
    ensure!(
        offset < size && offset % (CHUNK as u64) == 0,
        "Unexpected upload offset {offset} for {size} bytes"
    );
    // Graph may spell the remaining suffix as either "start-" or
    // "start-last". A shorter range could lead us to resend accepted bytes.
    if !end.is_empty() {
        let last = number(end)?;
        ensure!(
            last == size - 1,
            "Upload range {offset}-{last} does not end at the last byte of {size} bytes"
        );
    }
    Ok(offset)
}

fn parse_delta(page: &Value) -> Result<DeltaPage> {
    let (link, more) = match (
        page["@odata.nextLink"].as_str(),
        page["@odata.deltaLink"].as_str(),
    ) {
        (Some(link), None) => (link, true),
        (None, Some(link)) => (link, false),
        _ => bail!("Missing or ambiguous Graph delta link"),
    };
    ensure!(graph_url(link), "Unexpected delta URL");
    let changes = page["value"]
        .as_array()
        .context("Missing changes")?
        .iter()
        .map(|row| {
            let deleted = !row["deleted"].is_null();
            Ok(Change {
                id: text(row, "id")?.into(),
                deleted,
                // Older cursors have a smaller $select. Partial changes
                // still invalidate their parents, even if parsing fails.
                file: if !deleted
                    && row["file"].is_object()
                    && row["folder"].is_null()
                    && row["remoteItem"].is_null()
                    // Old cursors omit client times. Refresh the directory
                    // instead of replacing a preserved time with upload time.
                    && row["fileSystemInfo"]["lastModifiedDateTime"].is_string()
                {
                    item(row).ok()
                } else {
                    None
                },
                parent: if deleted {
                    None
                } else {
                    row["parentReference"]["id"].as_str().map(str::to_owned)
                },
                name: if deleted {
                    None
                } else {
                    row["name"].as_str().map(str::to_owned)
                },
            })
        })
        .collect::<Result<_>>()?;
    Ok(DeltaPage {
        changes,
        link: link.into(),
        more,
    })
}

fn quota(drive: &Value) -> Option<(u64, u64)> {
    let q = &drive["quota"];
    Some((q["total"].as_u64()?, q["remaining"].as_u64()?))
}

fn check_empty_metadata(row: &Value, expected: &Version) -> Result<()> {
    let item = item(row)?;
    let current = item.version.context("Missing directory version")?;
    if !item.folder
        || !row["remoteItem"].is_null()
        || !row["deleted"].is_null()
        || current.id != expected.id
    {
        bail!(error(libc::ESTALE));
    }
    if row["folder"]["childCount"].as_u64() != Some(0) {
        bail!(error(libc::ENOTEMPTY));
    }
    Ok(())
}

fn empty_folder<'a>(
    row: &'a Value,
    children: &Value,
    expected: &Version,
    allow_etag: bool,
) -> Result<&'a str> {
    check_empty_metadata(row, expected)?;
    if !children["value"].as_array().is_some_and(Vec::is_empty)
        || !children["@odata.nextLink"].is_null()
    {
        bail!(error(libc::ENOTEMPTY));
    }
    // A folder eTag need not change when a child is added. Only the cTag
    // protects the observed empty contents against a concurrent insertion.
    if let Some(tag) = row["cTag"].as_str().filter(|tag| single_tag(tag)) {
        return Ok(tag);
    }
    let reason = if row["cTag"].is_null() {
        "missing"
    } else {
        "malformed"
    };
    if allow_etag
        && row["root"].is_null()
        && row["specialFolder"].is_null()
        && let Some(tag) = row["eTag"].as_str().filter(|tag| single_tag(tag))
    {
        event!("graph operation=check_folder ctag={reason} recycle_with_etag=true");
        return Ok(tag);
    }
    event!("graph operation=check_folder ctag={reason}");
    Err(error(libc::EOPNOTSUPP))
}

fn single_tag(tag: &str) -> bool {
    // Allow commas inside a single quoted OneDrive tag, never an
    // If-Match list, wildcard, weak tag or invalid header value.
    let inner = tag.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    let value = inner.unwrap_or(tag);
    !value.is_empty()
        && value != "*"
        && !value.contains('"')
        && (inner.is_some() || !value.contains(','))
        && value.bytes().all(|b| b.is_ascii_graphic())
}

fn empty_delete(
    request: RequestBuilder,
    row: &Value,
    children: &Value,
    expected: &Version,
    allow_etag: bool,
) -> Result<RequestBuilder> {
    Ok(request.header(
        "If-Match",
        empty_folder(row, children, expected, allow_etag)?,
    ))
}

fn confirmed_tree(row: &Value, drive: &str, path: &str, expected: &Version) -> Result<()> {
    shared::check_member(row, drive, split(path).1)?;
    if path == "/"
        || !row["folder"].is_object()
        || !row["specialFolder"].is_null()
        || !row["root"].is_null()
        || row["id"] != expected.id
        || row["eTag"] != expected.etag
        || !single_tag(&expected.etag)
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

impl Graph {
    fn list_observed(
        &self,
        path: &str,
        folder_id: Option<&str>,
        allow: &dyn Fn() -> bool,
        mut observe: impl FnMut(Option<(&str, &Value)>),
    ) -> Result<(Listing, crate::drive::Shortcuts)> {
        let preference = shared::listing_preference(&self.root, path, &self.drive_id);
        let root = folder_id.map(|id| self.by_id(id));
        let links = self.thumbnail_links.get();
        let mut previews = thumbnails::Batch::default();
        let mut requests = 0;
        let entries = shared::inspect_children(
            root.as_deref().unwrap_or(&self.root),
            if folder_id.is_some() { "/" } else { path },
            &self.drive_id,
            true,
            links.is_some(),
            |url| {
                ensure!(allow(), "Prefetch deferred");
                requests += 1;
                if requests > 1 {
                    event!("directory listing continuing request={requests}");
                }
                let mut request = self.request(Method::GET, url)?;
                if let Some(value) = preference {
                    request = request.header("Prefer", value);
                }
                Ok(self
                    .send("list_children", request)?
                    .json()
                    .map_err(reqwest::Error::without_url)?)
            },
            |entry| {
                if entry.is_none() {
                    previews = thumbnails::Batch::default();
                } else if let (Some(links), Some((name, row))) = (links, entry) {
                    previews.observe(name, row, links.limit);
                }
                observe(entry);
            },
        )?;
        if let Some(links) = links {
            links.remember(previews, &entries.0);
        }
        // A listing by ID can reveal the same descendant moves as a path
        // listing. Invalidate even if subsequent path verification fails.
        self.move_parents.listed(path);
        Ok(entries)
    }
}

// Separate interrupted body reads (including reqwest decode errors) from
// malformed JSON. Only the caller knows whether a commit was possible.
fn upload_json(response: Response) -> Result<Value> {
    let bytes = response
        .inner
        .bytes()
        .inspect_err(|e| {
            if let Some(link) = response.monitor {
                link.failed(e);
            }
        })
        .map_err(reqwest::Error::without_url)?;
    Ok(serde_json::from_slice(&bytes)?)
}

// Only use at stages before a committing PUT. An interrupted response
// after the final chunk must not make a second upload eligible.
fn before_upload_commit(err: anyhow::Error) -> anyhow::Error {
    // Keep the existing session. A queued save remains retryable, while
    // the journal keeps an uncertain save pending and resume-only.
    if crate::writeback::queue_retry()
        && let Some(delay) = err.downcast_ref::<ProbeLocked>().map(|l| l.0)
    {
        return err.context(crate::drive::UploadLocked(delay));
    }
    if let Some(after) = err.downcast_ref::<crate::drive::RetryAfter>() {
        let delay = after.0;
        return err.context(crate::drive::UploadDeferred(delay));
    }
    if err.downcast_ref::<Issue>() == Some(&Issue::Temporary)
        || err
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
            == Some(libc::ENETDOWN)
        || err.downcast_ref::<reqwest::Error>().is_some_and(|e| {
            e.is_connect() || e.is_timeout() || e.is_request() || e.is_body() || e.is_decode()
        })
    {
        return err.context(crate::drive::UploadDeferred(Duration::ZERO));
    }
    err
}

// The cancellation URL is a bearer capability. Keep it out of diagnostics.
struct RefusedSession {
    url: String,
    key: Option<String>,
}

impl std::fmt::Display for RefusedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upload session refused a chunk")
    }
}

impl std::fmt::Debug for RefusedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl Drive for Graph {
    fn connectivity(&self) -> Option<&Arc<crate::drive::Connectivity>> {
        Some(&self.health.network)
    }

    fn lock_exists(&self, path: &str) -> Result<bool> {
        match self.get(CHECK_LOCK, &endpoint(&self.root, path, "")) {
            Ok(_) => Ok(true),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(libc::ENOENT) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn probe_connection(&self) -> Result<()> {
        let request = self
            .request(Method::GET, &format!("{}?$select=id", self.root))?
            .timeout(Duration::from_secs(5));
        let row = self
            .send("reconnect", request)?
            .json()
            .map_err(reqwest::Error::without_url)?;
        text(&row, "id")?;
        Ok(())
    }

    fn list_folder_id(&self, path: &str, id: &str) -> Result<(Listing, crate::drive::Shortcuts)> {
        self.list_observed(path, Some(id), &|| true, |_| {})
    }

    fn verify_folder_id(&self, path: &str, id: &str) -> Result<()> {
        let url = endpoint(&self.root, path, "") + "?$select=id,folder,remoteItem,deleted";
        let row = self.get("verify_folder", &url)?;
        ensure!(
            row["id"].as_str() == Some(id)
                && row["folder"].is_object()
                && row["remoteItem"].is_null()
                && row["deleted"].is_null(),
            crate::drive::FolderChanged
        );
        Ok(())
    }
    fn sharing(&self) -> Option<bool> {
        self.owner.is_none().then_some(self.work_drive)
    }
    fn permissions(
        &self,
        path: &str,
        version: &Version,
    ) -> Result<Vec<crate::sharing::Permission>> {
        self.list_access(path, version)
    }
    fn grant(
        &self,
        path: &str,
        version: &Version,
        grant: &crate::sharing::Grant,
    ) -> Result<crate::sharing::Reply> {
        self.add_access(path, version, grant)
    }
    fn change_role(
        &self,
        path: &str,
        version: &Version,
        permission: &crate::sharing::Permission,
        role: crate::sharing::Direct,
    ) -> Result<()> {
        self.update_role(path, version, permission, role)
    }
    fn revoke(
        &self,
        path: &str,
        version: &Version,
        permission: &crate::sharing::Permission,
        action: crate::sharing::Removal,
    ) -> Result<()> {
        self.revoke_access(path, version, permission, action)
    }
    fn auth_issue(&self) -> Option<Issue> {
        self.health.issue()
    }

    fn quota(&self) -> Result<Option<(u64, u64)>> {
        let mut snapshot = self.quota.lock();
        // Some libraries omit quota. Cache that result too so each statfs
        // from the file manager doesn't trigger another network request.
        if snapshot.0.elapsed() >= Duration::from_secs(300) {
            let row = self.get("quota", &format!("{}?$select=quota", self.base))?;
            *snapshot = (Instant::now(), quota(&row));
        }
        Ok(snapshot.1)
    }

    fn can_recycle_tree(&self) -> bool {
        self.owner.is_none()
    }

    fn recycle_tree(&self, path: &str, version: &Version) -> Result<()> {
        ensure!(self.can_recycle_tree() && path != "/", "Protected folder");
        let row = self.get("check_tree", &endpoint(&self.root, path, ""))?;
        confirmed_tree(&row, &self.drive_id, path, version)?;
        // Explicit consent covers the whole online tree, including arrivals
        // that leave the folder eTag unchanged. rmdir never takes this path.
        let delete = self
            .request(Method::DELETE, &self.by_id(&version.id))?
            .header("If-Match", &version.etag);
        let result = self.send("recycle_tree", delete);
        self.move_parents.forget(path);
        self.move_parents.listed(path);
        ensure!(
            result?.status() == StatusCode::NO_CONTENT,
            "Unexpected tree recycle response"
        );
        Ok(())
    }

    fn remove_dir(&self, path: &str, version: &Version) -> Result<()> {
        // Check raw children including types hidden by the mount. Graph can
        // otherwise recycle an entire tree with a single DELETE.
        const SELECT: &str = "?$select=id,name,eTag,cTag,folder,size,lastModifiedDateTime,remoteItem,deleted,parentReference,root,specialFolder";
        let name = split(path).1;
        let metadata = |url: &str| -> Result<Value> {
            let row = self
                .get("check_folder", &format!("{url}{SELECT}"))
                .map_err(crate::drive::before_mutation)?;
            if row["name"] != name || row["id"] != version.id {
                bail!(error(libc::ESTALE));
            }
            if self.shared_writes {
                shared::check_member(&row, &self.drive_id, name)?;
            }
            Ok(row)
        };
        let mut row = metadata(&endpoint(&self.root, path, ""))?;
        let url = self.by_id(&version.id);
        // Personal may omit the content tag on a path lookup. Bind the
        // second observation to the same location before listing children.
        let parent = &row["parentReference"];
        if row["cTag"].is_null()
            && !self.work_drive
            && parent["id"].as_str().is_some_and(|id| !id.is_empty())
        {
            check_empty_metadata(&row, version)?;
            event!("graph operation=check_folder ctag=missing retry_by_id=true");
            let fresh = metadata(&url)?;
            if fresh["parentReference"]["id"] != parent["id"]
                || fresh["parentReference"]["driveId"] != parent["driveId"]
                || fresh["eTag"] != row["eTag"]
            {
                bail!(error(libc::ESTALE));
            }
            row = fresh;
        }
        let children = self
            .get("check_empty", &format!("{url}/children?$top=1&$select=id"))
            .map_err(crate::drive::before_mutation)?;
        let delete = empty_delete(
            self.request(Method::DELETE, &url)?,
            &row,
            &children,
            version,
            self.recycle_empty_folders_without_ctag && path != "/",
        )?;
        let result = self.send("recycle_folder", delete);
        self.move_parents.forget(path);
        ensure!(
            result?.status() == StatusCode::NO_CONTENT,
            "Unexpected folder recycle response"
        );
        Ok(())
    }
    fn recycle_bin_url(&self) -> Option<&str> {
        self.recycle_bin.as_deref()
    }

    fn web_url(&self) -> Option<&str> {
        self.folder_web_url
            .as_deref()
            .or(self.drive_web_url.as_deref())
    }

    fn item_url(&self, path: &str) -> Result<String> {
        let url = endpoint(&self.root, path, "") + "?$select=name,webUrl,remoteItem,deleted";
        let row = self.get("view_online", &url)?;
        ensure!(
            row["remoteItem"].is_null()
                && row["deleted"].is_null()
                && (path == "/" || row["name"].as_str() == Some(split(path).1)),
            "Item unavailable"
        );
        web_url(&row).context("No supported browser address")
    }

    fn drive_identity(&self) -> String {
        match &self.library_user {
            Some(user) => format!("{}/root#user={}", self.base, encode(user)),
            None => format!("{}/root", self.base),
        }
    }

    fn folder_chain(&self, identity: &str) -> Result<Vec<crate::drive::Folder>> {
        folders::resolve(&self.base, &self.drive_identity(), identity, |url| {
            self.get("resolve_cache_folder", url)
        })
    }

    fn delta_root(&self) -> Result<Option<String>> {
        let request = self
            .request(Method::GET, &format!("{}/root?$select=id", self.base))?
            .timeout(Duration::from_secs(15));
        let row = self
            .send("delta_root", request)?
            .json()
            .map_err(reqwest::Error::without_url)?;
        Ok(Some(text(&row, "id")?.into()))
    }

    fn notification_url(&self) -> Result<Option<String>> {
        let request = self
            .request(
                Method::GET,
                &format!("{}/root/subscriptions/socketIo", self.base),
            )?
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(5));
        // Discovery is optional. Leave token renewal and credential writes to
        // normal Graph requests so shutdown never waits for a refresh here.
        let response = send_checked(
            Some(&self.health.network),
            "socket_io",
            request,
            |request, _| {
                let auth = self.auth.try_lock().context("Authorization in progress")?;
                ensure!(
                    !renew_token(auth.issued, auth.tokens.expires_in, None, auth.now()),
                    "Waiting for token renewal"
                );
                Ok((request.bearer_auth(&auth.tokens.access_token), None))
            },
            || Ok(()),
        );
        match response {
            Ok(response) => {
                let row = response.json().map_err(reqwest::Error::without_url)?;
                Ok(Some(text(&row, "notificationUrl")?.into()))
            }
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(libc::EOPNOTSUPP) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn delta_page(&self, link: Option<&str>) -> Result<DeltaPage> {
        // A single drive-wide cursor covers every cached view of the drive.
        let initial = format!(
            "{}/root/delta?token=latest&$select=id,name,parentReference,deleted,size,eTag,cTag,lastModifiedDateTime,fileSystemInfo,file,folder,remoteItem,shared",
            self.base
        );
        let request = self
            .request(Method::GET, link.unwrap_or(&initial))?
            .header("deltaExcludeParent", "true")
            .timeout(Duration::from_secs(15));
        let page = self
            .send("delta", request)?
            .json()
            .map_err(reqwest::Error::without_url)?;
        let page = parse_delta(&page)?;
        if link.is_none() || !page.changes.is_empty() {
            // The feed can report a renamed ancestor without its descendants.
            self.move_parents.clear();
        }
        Ok(page)
    }
    fn save_login(&self) -> Result<()> {
        self.auth.lock().save()
    }

    fn identity(&self) -> String {
        match &self.library_user {
            Some(user) => format!("{}#user={}", self.root, encode(user)),
            None => self.root.clone(),
        }
    }

    fn list(&self, path: &str) -> Result<Listing> {
        Ok(self.list_with_shortcuts(path)?.0)
    }

    fn checked_file(&self, path: &str, version: &Version) -> Result<Item> {
        let item = self.verify_path(path, version)?;
        check(Some(&item), Some(version))?;
        Ok(item)
    }

    fn enable_thumbnail_listings(&self, limit: usize) {
        self.thumbnail_links
            .get_or_init(|| thumbnails::Links::new(limit));
    }

    fn thumbnail(&self, path: &str, version: &Version) -> Result<Vec<u8>> {
        self.fetch_thumbnail(path, version)
    }

    fn list_with_shortcuts(&self, path: &str) -> Result<(Listing, crate::drive::Shortcuts)> {
        self.list_observed(path, None, &|| true, |_| {})
    }

    fn prefetch_listing(
        &self,
        path: &str,
        folder_id: Option<&str>,
        allow: &dyn Fn() -> bool,
    ) -> Result<(Listing, crate::drive::Shortcuts)> {
        self.list_observed(path, folder_id, allow, |_| {})
    }

    fn verification_listing(&self, path: &str) -> Result<crate::drive::VerificationListing> {
        let mut hashes = std::collections::BTreeMap::new();
        let mut duplicate = false;
        let (items, shortcuts) = self.list_observed(path, None, &|| true, |entry| {
            let Some((name, row)) = entry else {
                hashes.clear();
                duplicate = false;
                return;
            };
            // Include folder and alias names so a changing page cannot
            // silently replace an earlier entry or hide its descendants.
            duplicate |= hashes
                .insert(name.to_owned(), crate::drive::FileHashes::from_graph(row))
                .is_some();
        })?;
        ensure!(
            !duplicate,
            "Incomplete verification: inconsistent folder listing. Retry."
        );
        Ok(crate::drive::VerificationListing {
            items,
            shortcuts,
            hashes,
        })
    }

    fn verify_thumbnail_shortcut(&self, path: &str, link: &crate::drive::Shortcut) -> Result<()> {
        let url = endpoint(&self.root, path, "") + "?$select=id,name,remoteItem,deleted";
        let row = self.thumbnail_row(&url)?;
        shared::verify(&row, &self.drive_id, path, link)
    }

    fn verify_shortcut(&self, path: &str, link: &crate::drive::Shortcut) -> Result<()> {
        let url = endpoint(&self.root, path, "") + "?$select=id,name,remoteItem,deleted";
        shared::verify(
            &self.get("verify_shortcut", &url)?,
            &self.drive_id,
            path,
            link,
        )
    }

    fn prepare_shared_read(
        &self,
        alias: &str,
        link: &crate::drive::Shortcut,
        probe: Option<&Item>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<crate::drive::SharedRead> {
        check()?;
        let alias_url = endpoint(&self.root, alias, "") + "?$select=id,name,remoteItem,deleted";
        if !self.no_read_batch.load(Relaxed)
            && let Some(version) = probe.and_then(|item| item.version.as_ref())
        {
            let file_url = shared::address(&link.drive, &version.id)?;
            if let Some(batch) = self.shared_read_batch(&alias_url, &file_url, check)? {
                shared::verify(&batch.alias, &self.drive_id, alias, link)?;
                return Ok(crate::drive::SharedRead {
                    link: link.clone(),
                    metadata: Some(batch.file),
                });
            }
            check()?;
        }
        let row = self.shared_read_get("shared_read_alias", &alias_url, check)?;
        shared::verify(&row, &self.drive_id, alias, link)?;
        Ok(crate::drive::SharedRead {
            link: link.clone(),
            metadata: None,
        })
    }

    fn shared_delta(
        &self,
        link: &crate::drive::Shortcut,
        cursor: Option<&str>,
    ) -> Result<Option<crate::drive::SharedDelta>> {
        shared::delta(link, cursor, |url| {
            let request = self
                .request(Method::GET, url)?
                .timeout(Duration::from_secs(15));
            Ok(self
                .send("shared_delta", request)?
                .json()
                .map_err(reqwest::Error::without_url)?)
        })
    }

    fn shared_children(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        folder_id: &str,
    ) -> Result<Listing> {
        let root = shared::address(&link.drive, &link.folder)?;
        let folder = shared::address(&link.drive, folder_id)?;
        let listing = shared::inspect_children(
            &folder,
            "/",
            &link.drive,
            false,
            self.thumbnail_links.get().is_some(),
            |url| self.get("shared_children", url),
            |_| {},
        )?
        .0;
        // A stale open directory must never follow a replacement at its path
        // or expose children of a folder moved out of the shared subtree.
        if path != "/" {
            let url =
                endpoint(&root, path, "") + "?$select=id,folder,remoteItem,deleted,parentReference";
            shared::check_folder(
                &self.get("verify_shared_folder", &url)?,
                &link.drive,
                folder_id,
            )?;
        }
        Ok(listing)
    }

    fn shared_thumbnail(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        item: &Item,
    ) -> Result<Vec<u8>> {
        self.fetch_shared_thumbnail(link, path, item)
    }

    fn shared_parent(
        &self,
        alias: &str,
        link: &crate::drive::Shortcut,
        path: &str,
        folder_id: &str,
    ) -> Result<Box<dyn Drive>> {
        if !self.shared_writes || self.owner.is_some() {
            bail!(error(libc::EROFS));
        }
        let target = shared::address(&link.drive, &link.folder)?;
        let root = shared::address(&link.drive, folder_id)?;
        let url = endpoint(&target, path, "")
            + "?$select=id,name,folder,remoteItem,deleted,parentReference";
        let row = self.get("verify_shared_parent", &url)?;
        shared::check_folder(&row, &link.drive, folder_id)?;
        if path != "/" {
            shared::check_member(&row, &link.drive, split(path).1)?;
        }
        // Share only the signed-in session and its existing transfer policy.
        // No persistent upload URLs or cached moves across owner operations.
        Ok(Box::new(Self {
            http: self.http.clone(),
            auth: self.auth.clone(),
            health: self.health.clone(),
            sharepoint: self.sharepoint.clone(),
            shared_writes: true,
            link_root: None,
            owner: Some(shared::Binding {
                source: self.drive_id.clone(),
                alias: alias.into(),
                alias_url: endpoint(&self.root, alias, "") + "?$select=id,name,remoteItem,deleted",
                link: link.clone(),
                folder_url: url,
                folder_id: folder_id.into(),
            }),
            drive_id: link.drive.clone(),
            work_drive: self.work_drive,
            personal_drive: false,
            recycle_empty_folders_without_ctag: false,
            library_user: None,
            drive_web_url: None,
            recycle_bin: None,
            folder_web_url: None,
            base: format!("{GRAPH}/drives/{}", encode(&link.drive)),
            root,
            sessions: None,
            memory_sessions: Default::default(),
            thumbnail_links: Default::default(),
            no_read_batch: AtomicBool::new(false),
            move_parents: Default::default(),
            quota: Mutex::new((Instant::now(), None)),
        }))
    }

    fn shared_range(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        remote: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.prepared_shared_range(
            crate::drive::SharedRead {
                link: link.clone(),
                metadata: None,
            },
            path,
            remote,
            offset,
            dest,
            check,
        )
        .map(|_| ())
    }

    fn verify_shared_file(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        remote: &Item,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.verify_shared_content(link, path, remote, check)
    }

    fn download_shared(
        &self,
        read: crate::drive::SharedRead,
        path: &str,
        remote: &Item,
        dest: &mut File,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let (link, row) = self.shared_download_metadata(read, remote, check)?;
        self.download_body(&row, remote.size, dest, check)?;
        self.verify_shared_content(&link, path, remote, check)
    }

    fn prepared_shared_range(
        &self,
        read: crate::drive::SharedRead,
        path: &str,
        remote: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Vec<u8>>> {
        let (link, row) = self.shared_download_metadata(read, remote, check)?;
        let full = self.fetch_range(&row, remote.size, offset, dest, true, check)?;
        check()?;
        self.verify_shared_content(&link, path, remote, check)?;
        Ok(full)
    }

    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        self.download_checked(path, version, dest, &|| Ok(()))
    }

    fn download_checked(
        &self,
        path: &str,
        version: &Version,
        dest: &mut File,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        wanted()?;
        let row = self.get("download_metadata", &self.by_id(&version.id))?;
        let remote = item(&row)?;
        check(Some(&remote), Some(version))?;
        self.download_body(&row, remote.size, dest, wanted)?;
        let after = self.get("verify_download", &endpoint(&self.root, path, ""))?;
        check(Some(&item(&after)?), Some(version))
    }

    fn read_range(&self, path: &str, remote: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.read_range_checked(path, remote, offset, dest, &|| Ok(()))
    }

    fn read_range_checked(
        &self,
        path: &str,
        remote: &Item,
        offset: u64,
        dest: &mut [u8],
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let version = remote.version.as_ref().context("Missing range version")?;
        wanted()?;
        let row = self.get("range_metadata", &self.by_id(&version.id))?;
        check(Some(&item(&row)?), Some(version))?;
        wanted()?;
        self.fetch_range(&row, remote.size, offset, dest, false, wanted)?;
        wanted()?;
        let after = self.get("verify_range", &endpoint(&self.root, path, ""))?;
        check(Some(&item(&after)?), Some(version))
    }

    fn set_modified(&self, path: &str, version: &Version, time: SystemTime) -> Result<Item> {
        ensure!(
            time.duration_since(SystemTime::UNIX_EPOCH).map_or_else(
                |err| err.duration().as_secs() <= 62_135_596_800,
                |age| age.as_secs() < 253_402_300_800
            ),
            "Timestamp outside supported calendar range"
        );
        let current = self.verify_path(path, version)?;
        check(Some(&current), Some(version))?;
        ensure!(single_tag(&version.etag), "Invalid timestamp validator");
        let patch = self
            .request(Method::PATCH, &self.by_id(&version.id))?
            .header("If-Match", &version.etag)
            .json(&json!({"fileSystemInfo":file_times(time)}));
        let row: Value = self
            .send("set_modified", patch)?
            .json()
            .map_err(reqwest::Error::without_url)?;
        let saved = self.upload_result(&row, split(path).1, Some(version))?;
        ensure!(
            row["id"] == version.id
                && row["name"] == split(path).1
                && !saved.folder
                && saved.size == current.size
                && row["remoteItem"].is_null(),
            "Unexpected timestamp update"
        );
        Ok(saved)
    }

    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        self.upload_in(path, version, source, None)
    }

    fn upload_in(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
    ) -> Result<Item> {
        self.upload_with_lock(path, version, source, parent_id, None)
            .inspect_err(|err| self.cleanup_locked_upload(err))
    }

    fn cleanup_locked_upload(&self, err: &anyhow::Error) {
        let Some(RefusedSession { url, key }) = err.downcast_ref::<RefusedSession>() else {
            return;
        };
        if let Some(key) = key {
            self.forget_upload_session(key);
        }
        if self.cancel_upload_session(url).is_err() {
            event!("locked upload session cancellation skipped");
        }
    }

    fn upload_with_lock(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
        locked: Option<&UploadContent>,
    ) -> Result<Item> {
        self.upload_revision(path, version, source, parent_id, locked, false)
    }

    fn can_resume_upload(&self, source: &Path) -> bool {
        self.sessions.is_some() && source.metadata().is_ok_and(|m| m.len() > CHUNK as u64)
    }

    fn upload_revision(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
        locked: Option<&UploadContent>,
        resume_only: bool,
    ) -> Result<Item> {
        // Carry the verified destination through the final chunk of an
        // exclusive creation, including creates in the linked root.
        let linked_parent;
        let parent_id = if self.link_root.is_some() && version.is_none() && parent_id.is_none() {
            linked_parent = self
                .move_parent(split(path).0, None)
                .map_err(before_upload_commit)?;
            Some(linked_parent.as_str())
        } else {
            parent_id
        };
        let operation = if version.is_none() {
            CHECK_NEW_UPLOAD
        } else {
            "check_upload"
        };
        let mut content = None;
        let mut exact_name = false;
        let mut empty_file = false;
        let current = match self.get(operation, &endpoint(&self.root, path, "")) {
            Ok(row) => {
                // A same-named item in a replacement folder cannot be
                // resolved by ordinary conflict review.
                if version.is_none()
                    && let Some(id) = parent_id
                {
                    self.verify_upload_parent(split(path).0, id)
                        .map_err(before_upload_commit)?;
                }
                if self.shared_writes {
                    shared::check_member(&row, &self.drive_id, split(path).1)?;
                }
                if !row["remoteItem"].is_null() {
                    bail!(error(libc::EEXIST));
                }
                content = UploadContent::from_row(&row);
                exact_name = row["name"].as_str() == Some(split(path).1);
                empty_file =
                    row["file"].is_object() && row["size"] == 0 && row["deleted"].is_null();
                Some(item(&row)?)
            }
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(libc::ENOENT) =>
            {
                None
            }
            Err(e) => return Err(before_upload_commit(e)),
        };
        if let Some(expected) = version
            && let Some(observed) = current.as_ref().and_then(|item| item.version.as_ref())
        {
            event!(
                "upload versions stage=check_upload {}",
                upload_versions(expected, observed, content.as_ref())
            );
        }
        // Only a previously verified, explicitly refused upload may advance
        // its If-Match across attempts. A fresh lookup alone is insufficient.
        let version = if let (Some(before), Some(expected), Some(observed)) = (
            locked,
            version,
            current.as_ref().and_then(|i| i.version.as_ref()),
        ) {
            ensure!(
                exact_name
                    && expected.id == observed.id
                    && content.as_ref() == Some(before)
                    && single_tag(&observed.etag),
                error(libc::ESTALE)
            );
            if expected.etag != observed.etag {
                event!("locked upload retry: eTag changed with unchanged file content");
            }
            Some(observed)
        } else {
            version
        };
        // A new upload may expose an empty name while its session is
        // active. Never adopt that item's ID or eTag. Only the original
        // exclusive ("fail") session may proceed, never a replacement.
        let occupied = version.is_none()
            && exact_name
            && empty_file
            && current.as_ref().is_some_and(|i| !i.folder)
            && self.can_resume_upload(source);
        if !occupied {
            check(current.as_ref(), version)?;
        }
        let retain_content = |err: anyhow::Error| {
            if err.is::<crate::drive::UploadLocked>()
                && exact_name
                && version.is_some_and(|v| single_tag(&v.etag))
                && let Some(verified) = &content
            {
                return err.context(verified.clone());
            }
            err
        };
        let behavior = if version.is_some() { "replace" } else { "fail" };
        let (parent, name) = split(path);
        let create_root = if let Some(id) = parent_id {
            self.verify_upload_parent(parent, id)
                .map_err(before_upload_commit)?;
            Some(self.by_id(id))
        } else if self.shared_writes && version.is_none() && parent != "/" {
            // Fetch afresh, then address the creation by ID so a replacement
            // between this check and the PUT cannot receive the file.
            let actual = self
                .move_parent(parent, None)
                .map_err(before_upload_commit)?;
            Some(self.by_id(&actual))
        } else {
            None
        };
        let conditional = |method, action: &str| -> Result<RequestBuilder> {
            if let Some(v) = version {
                Ok(self
                    .request(method, &format!("{}{action}", self.by_id(&v.id)))?
                    .header("If-Match", &v.etag))
            } else {
                let url = match &create_root {
                    Some(root) => endpoint(root, &format!("/{name}"), action),
                    None => endpoint(&self.root, path, action),
                };
                Ok(self.request(method, &url)?.header("If-None-Match", "*"))
            }
        };
        let mut file = File::open(source)?;
        let size = file.metadata()?.len();
        let mut progress = activity::UPLOAD.start(size);
        if size == 0 {
            ensure!(!resume_only && !occupied, error(libc::ESTALE));
            // Upload sessions require nonempty byte ranges.
            let put = conditional(Method::PUT, "/content")?
                .query(&[("@microsoft.graph.conflictBehavior", behavior)])
                .header("Content-Type", "application/octet-stream")
                .body(Vec::new());
            let row = self
                .send_checked("upload_empty", put, || {
                    // Replaying the PUT retains its original If-Match.
                    self.check_commit(path, version, parent_id, None)
                        .map_err(before_upload_commit)
                })
                .map_err(retain_content)?
                .json()
                .map_err(reqwest::Error::without_url)?;
            let saved = self.upload_result(&row, name, version)?;
            integrity::check_upload(&mut file, size, &row)?;
            let modified = file.metadata()?.modified()?;
            // Empty PUTs cannot carry metadata. Never classify a failure
            // after the PUT as a refused upload eligible for automatic retry.
            // Avoid extra requests for a just-created placeholder (shared
            // creates reserve the name with an empty PUT before writing).
            if saved
                .modified
                .duration_since(modified)
                .unwrap_or_else(|e| e.duration())
                >= Duration::from_secs(1)
            {
                let v = saved
                    .version
                    .as_ref()
                    .context("Missing empty file version")?;
                return self.set_modified(path, v, modified).map_err(|_| {
                    anyhow::anyhow!("Empty file saved; timestamp update unconfirmed")
                });
            }
            return Ok(saved);
        }
        let meta = file.metadata()?;
        let key = serde_json::to_string(&(
            self.identity(),
            path,
            version,
            // A rename away and back can preserve the blob while the
            // folder at this path has changed. Sessions target an ID.
            &create_root,
            size,
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))?;
        let sessions = self.sessions.as_ref().filter(|_| size > CHUNK as u64);
        let memory = sessions.is_none() && size > CHUNK as u64 && crate::writeback::queue_retry();
        let saved = if let Some(store) = sessions {
            store.get(&key)?
        } else if memory {
            let mut entries = self.memory_sessions.lock();
            entries.retain(|_, (_, start)| start.elapsed() < Duration::from_secs(3600));
            entries.get(&key).map(|(url, _)| url.clone())
        } else {
            None
        };
        let mut resume = None;
        if let Some(url) = saved {
            match self.resume_offset(&url, size, false) {
                Ok(offset) => {
                    event!("upload session resumed offset={offset}");
                    resume = Some((url, offset));
                }
                Err(e)
                    if matches!(
                        e.downcast_ref::<io::Error>()
                            .and_then(io::Error::raw_os_error),
                        Some(libc::ENOENT | libc::ESTALE)
                    ) =>
                {
                    if let Some(store) = sessions {
                        store.update(&key, None)?;
                    } else {
                        self.memory_sessions.lock().remove(&key);
                    }
                }
                Err(e) => return Err(before_upload_commit(e)),
            }
        }
        let (url, mut offset) = if let Some(saved) = resume {
            saved
        } else {
            ensure!(!occupied, error(libc::ESTALE));
            ensure!(
                !resume_only,
                "No active upload session. Check OneDrive and run sync while unmounted"
            );
            event!("upload session requested conflict_behavior={behavior}");
            let session: Value = self
                .send(
                    "create_upload_session",
                    conditional(Method::POST, "/createUploadSession")?
                        .timeout(Duration::from_secs(15))
                        .json(&upload_body(behavior, meta.modified()?)),
                )
                .and_then(upload_json)
                .map_err(before_upload_commit)
                .map_err(retain_content)?;
            let url = text(&session, "uploadUrl")?.to_owned();
            if let Some(store) = sessions {
                let expiry =
                    OffsetDateTime::parse(text(&session, "expirationDateTime")?, &Rfc3339)?
                        .unix_timestamp();
                store.update(&key, Some((url.clone(), expiry)))?;
            } else if memory {
                let mut entries = self.memory_sessions.lock();
                if entries.len() >= 64
                    && let Some(old) = entries
                        .iter()
                        .min_by_key(|(_, (_, time))| *time)
                        .map(|(key, _)| key.clone())
                {
                    entries.remove(&old);
                }
                entries.insert(key.clone(), (url.clone(), Instant::now()));
            }
            (url, 0)
        };
        file.seek(io::SeekFrom::Start(offset))?;
        progress.advance(offset);
        let mut failures = 0;
        while offset < size {
            let end = (offset + CHUNK as u64).min(size);
            let mut bytes = vec![0; (end - offset) as usize];
            file.read_exact(&mut bytes)?;
            // Graph accepts If-Match at session creation. Recheck before
            // sending a committing chunk after a multi-part transfer.
            if end == size
                && (offset > 0 || failures > 0 || parent_id.is_some() || self.link_root.is_some())
            {
                self.check_commit(path, version, parent_id, content.as_ref())
                    .map_err(before_upload_commit)?;
            }
            let result = self.transfer_checked(
                "upload_chunk",
                Method::PUT,
                &url,
                |r| {
                    r.body(bytes).header(
                        "Content-Range",
                        format!("bytes {offset}-{}/{size}", end - 1),
                    )
                },
                || {
                    if end == size {
                        self.check_commit(path, version, parent_id, content.as_ref())
                            .context(CommitCheckFailed)?;
                    }
                    Ok(())
                },
            );
            let response = match result {
                Ok(response) => response,
                // A failed lookup did not send a PUT. Do not probe or retry
                // the upload session as if its response had been lost.
                Err(e) if e.is::<CommitCheckFailed>() => return Err(before_upload_commit(e)),
                // Only a refused chunk establishes that this session did not
                // commit. Never cancel on a lost response or a failed probe.
                Err(e) if e.is::<crate::drive::UploadLocked>() => {
                    return Err(retain_content(e.context(RefusedSession {
                        url,
                        key: (memory || sessions.is_some()).then_some(key),
                    })));
                }
                Err(e) if e.is::<crate::drive::UploadDeferred>() => return Err(e),
                Err(e)
                    if end < size
                        && crate::writeback::queue_retry()
                        && (e.is::<crate::drive::RetryAfter>() || e.is::<reqwest::Error>()) =>
                {
                    if let Some(err) = e.downcast_ref::<reqwest::Error>() {
                        self.health.network.failed(err);
                    }
                    return Err(before_upload_commit(e));
                }
                Err(e)
                    if failures < 3
                        && (e.is::<reqwest::Error>()
                            || e.downcast_ref::<io::Error>()
                                .and_then(io::Error::raw_os_error)
                                == Some(libc::EIO)) =>
                {
                    // Never blindly repeat a PUT after losing its response.
                    let mut wait = Duration::from_secs(1 << failures);
                    if let Some(after) = e.downcast_ref::<crate::drive::RetryAfter>() {
                        // An ambiguous final 5xx cannot be requeued. Leave
                        // long waits pending rather than probing too soon.
                        if after.0 > Duration::from_secs(30)
                            || (crate::writeback::queue_retry() && after.0 > wait)
                        {
                            return Err(e);
                        }
                        wait = wait.max(after.0);
                    }
                    std::thread::sleep(wait);
                    failures += 1;
                    let confirmed = self.resume_offset(&url, size, end == size).map_err(|e| {
                        if end < size {
                            before_upload_commit(e)
                        } else {
                            e
                        }
                    })?;
                    ensure!(
                        confirmed == offset || confirmed == end,
                        "Unexpected remote upload position"
                    );
                    progress.advance(confirmed - offset);
                    offset = confirmed;
                    file.seek(io::SeekFrom::Start(offset))?;
                    activity::RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                Err(e) => {
                    if let Some(err) = e.downcast_ref::<reqwest::Error>() {
                        self.health.network.failed(err);
                    }
                    return Err(if end < size {
                        before_upload_commit(e)
                    } else {
                        e
                    });
                }
            };
            let status = response.status();
            progress.advance(end - offset);
            let data = upload_json(response).map_err(|e| {
                if end < size {
                    before_upload_commit(e)
                } else {
                    e
                }
            })?;
            if end == size && matches!(status, StatusCode::OK | StatusCode::CREATED) {
                if memory || sessions.is_some() {
                    self.forget_upload_session(&key);
                }
                let saved = self.upload_result(&data, name, version)?;
                integrity::check_upload(&mut file, size, &data)?;
                return Ok(saved);
            }
            ensure!(
                status == StatusCode::ACCEPTED && resume_offset(&data, size)? == end,
                "Unexpected upload progress"
            );
            offset = end;
        }
        bail!("Upload did not commit")
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        self.create_folder(path).map(drop)
    }

    fn create_folder(&self, path: &str) -> Result<Item> {
        self.create_folder_in(path, None)
    }

    fn verify_folder(&self, path: &str, id: &str) -> Result<()> {
        self.verify_upload_parent(path, id)
    }

    fn create_folder_in(&self, path: &str, parent_id: Option<&str>) -> Result<Item> {
        let (parent, name) = split(path);
        self.move_parents.forget(path);
        let url = if let Some(id) = parent_id {
            format!("{}/children", self.by_id(id))
        } else if self.shared_writes && parent != "/" {
            format!(
                "{}/children",
                self.by_id(
                    &self
                        .move_parent(parent, None)
                        .map_err(crate::drive::before_mutation)?
                )
            )
        } else {
            endpoint(&self.root, parent, "/children")
        };
        let response = self.send(
            "create_folder",
            self.request(Method::POST, &url)?
                .json(&json!({"name":name,"folder":{},"@microsoft.graph.conflictBehavior":"fail"})),
        )?;
        let row = response.json().map_err(reqwest::Error::without_url)?;
        if self.owner.is_some() || self.link_root.is_some() {
            shared::check_member(&row, &self.drive_id, name)?;
        }
        matching_folder(&row, name)
    }

    fn existing_folder(&self, path: &str) -> Result<Item> {
        self.move_parents.forget(path);
        let row = self.get("reconcile_folder", &endpoint(&self.root, path, ""))?;
        matching_folder(&row, split(path).1)
    }

    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        if let Some(replace) = replace {
            let current = self.verify_path(from, version)?;
            // PATCH can only condition the source. Update the destination by
            // ID first, then recycle the original only if it is still ours.
            check(Some(&current), Some(version))?;
            ensure!(
                version.id != replace.target.id,
                "Cannot replace the source itself"
            );
            let saved = self.upload(to, Some(replace.target), replace.contents)?;
            ensure!(
                !saved.folder
                    && saved.size == current.size
                    && saved
                        .version
                        .as_ref()
                        .is_some_and(|v| v.id == replace.target.id),
                "Unexpected OneDrive replacement result; source retained"
            );
            let saved_version = saved
                .version
                .as_ref()
                .context("Missing replacement version")?;
            self.verify_path(to, saved_version)
                .and_then(|_| self.remove_file(from, version))
                .inspect_err(|_| {
                event!("replacement uploaded; source removal failed");
                eprintln!("OneDrive saved the destination but could not confirm removal of the source. Check both files.");
            })?;
            return Ok(saved);
        }
        self.move_file(from, to, version, None)
    }

    fn move_file(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        parent_id: Option<&str>,
    ) -> Result<Item> {
        let source = self
            .verify_path(from, version)
            .map_err(crate::drive::before_mutation)?;
        self.patch_move(from, to, &source, parent_id)
    }

    fn rename_folder(&self, from: &str, to: &str, expected: &Version) -> Result<Item> {
        // Reuse the normal move preflight. A path lookup can resolve a case
        // alias, a shortcut or a replacement, none of which we may follow.
        let row = self
            .get("check_path", &endpoint(&self.root, from, ""))
            .map_err(crate::drive::before_mutation)?;
        let name = split(from).1;
        if self.shared_writes {
            shared::check_member(&row, &self.drive_id, name)?;
        }
        ensure!(
            row["id"] == expected.id
                && row["name"] == name
                && row["folder"].is_object()
                && row["remoteItem"].is_null()
                && row["deleted"].is_null()
                && single_tag(text(&row, "eTag")?),
            error(libc::ESTALE)
        );
        self.patch_move(from, to, &item(&row)?, None)
    }

    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        let current = self
            .verify_path(path, version)
            .map_err(crate::drive::before_mutation)?;
        check(Some(&current), Some(version))?;
        let delete = self
            .request(Method::DELETE, &self.by_id(&version.id))?
            .header("If-Match", &version.etag);
        ensure!(
            self.send("recycle_file", delete)?.status() == StatusCode::NO_CONTENT,
            "Unexpected OneDrive delete response"
        );
        Ok(())
    }
}

impl Graph {
    fn patch_move(
        &self,
        from: &str,
        to: &str,
        source: &Item,
        parent_id: Option<&str>,
    ) -> Result<Item> {
        let version = source
            .version
            .as_ref()
            .context("Missing move source version")?;
        let (parent, name) = split(to);
        let folder = if parent == split(from).0 {
            None
        } else {
            // Even the drive root requires its actual item ID.
            Some(
                self.move_parent(parent, parent_id)
                    .map_err(crate::drive::before_mutation)?,
            )
        };
        let body = move_body(
            name,
            folder.as_deref(),
            (!source.folder).then_some(source.modified),
        );
        let patch = self
            .request(Method::PATCH, &self.by_id(&version.id))?
            .header("If-Match", &version.etag)
            .json(&body);
        let result = (|| {
            let row: Value = self
                .send("rename", patch)?
                .json()
                .map_err(reqwest::Error::without_url)?;
            if self.owner.is_some() || self.link_root.is_some() {
                shared::check_member(&row, &self.drive_id, name)?;
            }
            ensure!(
                text(&row, "id")? == version.id && text(&row, "name")? == name,
                "Unexpected OneDrive move result"
            );
            let moved = item(&row)?;
            if let Some(id) = &folder
                && !move_parents::confirmed(&row["parentReference"], parent, id)?
            {
                self.verify_path(to, moved.version.as_ref().context("Missing moved version")?)?;
            }
            Ok(moved)
        })();
        if source.folder {
            self.move_parents.clear();
        } else if result.is_err() && folder.is_some() {
            self.move_parents.forget(parent);
        }
        result
    }

    fn forget_upload_session(&self, key: &str) {
        if let Some(store) = &self.sessions {
            if store.update(key, None).is_err() {
                event!("could not forget upload session");
            }
        } else {
            self.memory_sessions.lock().remove(key);
        }
    }

    fn upload_result(&self, row: &Value, name: &str, version: Option<&Version>) -> Result<Item> {
        if self.owner.is_some() || self.link_root.is_some() {
            shared::check_member(row, &self.drive_id, name)?;
            if !row["file"].is_object() || version.is_some_and(|v| row["id"] != v.id) {
                bail!(error(libc::ESTALE));
            }
        }
        item(row)
    }

    fn verify_shared_content(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        remote: &Item,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let root = shared::address(&link.drive, &link.folder)?;
        let row = self.shared_read_get("verify_shared_range", &endpoint(&root, path, ""), check)?;
        shared::check_file(&row, &link.drive, remote)
    }

    fn shared_download_metadata(
        &self,
        read: crate::drive::SharedRead,
        remote: &Item,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(crate::drive::Shortcut, Value)> {
        let link = read.link;
        let version = remote
            .version
            .as_ref()
            .context("Missing shared file version")?;
        let url = shared::address(&link.drive, &version.id)?;
        let row = match read.metadata.transpose()? {
            Some(row) if row["@microsoft.graph.downloadUrl"].is_null() => {
                shared::check_file(&row, &link.drive, remote)?;
                check()?;
                self.shared_read_get("shared_range_metadata", &url, check)?
            }
            Some(row) => row,
            None => self.shared_read_get("shared_range_metadata", &url, check)?,
        };
        shared::check_file(&row, &link.drive, remote)?;
        check()?;
        Ok((link, row))
    }

    fn download_body(
        &self,
        row: &Value,
        size: u64,
        dest: &mut File,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        wanted()?;
        let response = self.transfer(
            "download",
            Method::GET,
            text(row, "@microsoft.graph.downloadUrl")?,
            |r| r,
        )?;
        let mut progress = activity::DOWNLOAD.start(size);
        wanted()?;
        integrity::copy_checked(response, dest, size, row, |n| {
            progress.advance(n);
            wanted()
        })
        .context("Download verification failed")?;
        wanted()
    }

    fn fetch_range(
        &self,
        row: &Value,
        size: u64,
        offset: u64,
        dest: &mut [u8],
        shared: bool,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Vec<u8>>> {
        ensure!(
            !dest.is_empty() && dest.len() as u64 <= size.saturating_sub(offset),
            "Invalid range"
        );
        let end = offset + dest.len() as u64 - 1;
        let mut progress = activity::DOWNLOAD.start(dest.len() as u64);
        // Send Range directly to the content URL to avoid any redirects.
        let mut response = self.transfer(
            "download_range",
            Method::GET,
            text(row, "@microsoft.graph.downloadUrl")?,
            |r| {
                r.header(RANGE, format!("bytes={offset}-{end}"))
                    .header(ACCEPT_ENCODING, "identity")
            },
        )?;
        // A small shared file used to fit in the first window. Some CDNs
        // still send it whole even when we now ask for a short prefix.
        if shared
            && response.status() == StatusCode::OK
            && size <= crate::drive::SMALL_SHARED_FILE as u64
            && dest.len() as u64 != size
        {
            ensure!(
                response.headers().get(CONTENT_RANGE).is_none(),
                "Unexpected Content-Range"
            );
            progress = activity::DOWNLOAD.start(size);
            let mut full = Vec::with_capacity(size as usize);
            integrity::copy_checked(response.take(size + 1), &mut full, size, row, |n| {
                progress.advance(n);
                Ok(())
            })?;
            dest.copy_from_slice(&full[offset as usize..=end as usize]);
            return Ok(Some(full));
        }
        verify_range(
            response.status(),
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|h| h.to_str().ok()),
            offset,
            end,
            size,
        )?;
        for chunk in dest.chunks_mut(64 * 1024) {
            wanted()?;
            response
                .read_exact(chunk)
                .context("Incomplete OneDrive range")?;
            progress.advance(chunk.len() as u64);
        }
        ensure!(response.read(&mut [0])? == 0, "Oversized OneDrive range");
        if offset == 0 && dest.len() as u64 == size {
            integrity::check_full_range(dest, row)?;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bin_links_belong_to_the_drive_or_site() {
        let bin = |kind: &str, url: &str| recycle_bin_url(&json!({"driveType":kind,"webUrl":url}));
        assert_eq!(
            bin("personal", "").as_deref(),
            Some("https://onedrive.live.com/recycle")
        );
        assert_eq!(
            bin(
                "business",
                "https://example-my.sharepoint.com/personal/user/Documents"
            )
            .as_deref(),
            Some("https://example-my.sharepoint.com/personal/user/_layouts/15/RecycleBin.aspx")
        );
        assert_eq!(
            bin(
                "documentLibrary",
                "https://example.sharepoint.com/sites/Team%20A/Docs/"
            )
            .as_deref(),
            Some("https://example.sharepoint.com/sites/Team%20A/_layouts/15/RecycleBin.aspx")
        );
        for link in [
            "https://example.sharepoint.com/sites/team",
            "https://example.org/Documents",
            "https://onedrive.live.com/Documents",
        ] {
            assert!(bin("business", link).is_none());
        }
    }

    #[test]
    fn browser_link_only_uses_web_url() {
        let mut row = json!({"@microsoft.graph.downloadUrl":"https://onedrive.live.com/download"});
        assert_eq!(web_url(&row), None);
        row["webUrl"] = json!("https://team.sharepoint.com/sites/Design/Shared Documents");
        assert_eq!(
            web_url(&row).as_deref(),
            Some("https://team.sharepoint.com/sites/Design/Shared%20Documents")
        );
        row["webUrl"] = json!("https://team.sharepoint.com/download?sig=private");
        assert_eq!(web_url(&row), None);
    }

    /// Metadata only. Never save a login, change the drive cursor, follow
    /// redirects, or fall back to enumerating the owner's drive.
    #[cfg(feature = "live-tests")]
    #[test]
    #[ignore = "needs an explicitly selected OneDrive root profile with shared shortcuts"]
    fn live_shared_folder_delta() -> Result<()> {
        use std::env;
        let state = std::path::PathBuf::from(
            env::var_os("ONEDRIVE_TEST_PROFILE_STATE")
                .context("Select a profile state directory")?,
        )
        .canonicalize()?;
        let db = rusqlite::Connection::open_with_flags(
            state.join("index.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let identity: String = match crate::scope::last_scope(&db)? {
            Some((identity, _)) => identity,
            None => db.query_row("SELECT identity FROM drive", [], |r| r.get(0))?,
        };
        let write = env::var("ONEDRIVE_TEST_CREDENTIAL").as_deref() == Ok("write");
        let (app, tenant) = Credential::new(&state, write)?.registration()?;
        let graph = Graph::login_target(
            app,
            &tenant,
            Target::SharedOneDrive,
            "/",
            write,
            Some(&state),
            false,
        )?;
        graph.auth.lock().credential = None;
        ensure!(
            identity == graph.identity(),
            "Expected the selected OneDrive root"
        );
        let (_, links) = graph.list_with_shortcuts("/")?;
        let mut seen = std::collections::HashSet::new();
        let mut confirmed = 0;
        for (name, link) in &links {
            if !seen.insert((&link.drive, &link.folder)) {
                continue;
            }
            let Ok(()) = graph.verify_shortcut(&format!("/{name}"), link) else {
                eprintln!("Shortcut verification failed");
                continue;
            };
            let Some(start) = graph.shared_delta(link, None)? else {
                eprintln!("No scoped baseline");
                continue;
            };
            if let Some(check) = graph.shared_delta(link, Some(&start.cursor))? {
                eprintln!("Scoped round trip; refresh required={}", check.changed);
                confirmed += 1;
            }
        }
        eprintln!("Confirmed {confirmed} of {} destinations", seen.len());
        ensure!(confirmed > 0, "No confirmed incoming folders");
        Ok(())
    }

    /// Opt in separately from the disposable local FUSE and keyring tests.
    /// Reuse the mount's verified drive/folder binding. Only request metadata
    /// and start a new delta round, without changing the real cache cursor.
    #[cfg(feature = "live-tests")]
    #[test]
    #[ignore = "needs an unmounted profile with a remembered Graph sign-in"]
    fn live_delta_round_trip() -> Result<()> {
        use std::env;
        let state = std::path::PathBuf::from(
            env::var_os("ONEDRIVE_TEST_PROFILE_STATE")
                .context("Set ONEDRIVE_TEST_PROFILE_STATE to the profile's own state directory")?,
        )
        .canonicalize()?;
        let lock = File::open(state.join("lock"))?;
        lock.try_lock().context("Unmount the test profile first")?;
        let db = rusqlite::Connection::open_with_flags(
            state.join("index.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let identity: String = match crate::scope::last_scope(&db)? {
            Some((identity, _)) => identity,
            None => db.query_row("SELECT identity FROM drive", [], |r| r.get(0))?,
        };
        let write = env::var("ONEDRIVE_TEST_CREDENTIAL").as_deref() == Ok("write");
        let (app, tenant) = Credential::new(&state, write)?.registration()?;
        let drive_id = env::var("ONEDRIVE_TEST_DRIVE_ID").ok();
        ensure!(
            identity.contains("#user=") == drive_id.is_some(),
            "Set ONEDRIVE_TEST_DRIVE_ID only for a SharePoint profile"
        );
        let target = drive_id
            .as_deref()
            .map_or(Target::OneDrive, Target::Library);
        let mut graph = Graph::login_target(app, &tenant, target, "/", write, Some(&state), false)?;
        let root = identity.split('#').next().unwrap();
        if root != graph.root {
            let id = root
                .strip_prefix(&format!("{}/items/", graph.base))
                .context("Saved drive does not match the authenticated account")?;
            ensure!(
                !id.is_empty() && !id.contains(['/', '?', '#']) && id != "." && id != "..",
                "Invalid folder binding"
            );
            ensure!(
                !graph.folder_chain(&identity)?.is_empty(),
                "Missing folder ID"
            );
            graph.root = root.into();
        }
        ensure!(
            identity == graph.identity(),
            "Saved profile does not match this account"
        );
        graph.save_login()?;
        ensure!(graph.delta_root()?.is_some(), "Missing root ID");
        let mut link = None;
        for _ in 0..2 {
            let mut pages = 0;
            loop {
                let page = graph.delta_page(link.as_deref())?;
                link = Some(page.link);
                pages += 1;
                ensure!(pages <= 100, "Too many pages");
                if !page.more {
                    break;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn folder_reconciliation_requires_an_exact_ordinary_directory() -> Result<()> {
        let row = json!({"id":"id","eTag":"v","folder":{},"name":"Work",
            "size":0,"lastModifiedDateTime":"2026-01-01T00:00:00Z"});
        assert!(matching_folder(&row, "Work")?.folder);
        assert!(matching_folder(&row, "work").is_err());
        for (field, value) in [
            ("folder", Value::Null),
            ("remoteItem", json!({"id":"shortcut"})),
            ("deleted", json!({})),
            ("id", Value::Null),
        ] {
            let mut other = row.clone();
            other[field] = value;
            assert!(matching_folder(&other, "Work").is_err());
        }
        Ok(())
    }

    #[test]
    fn explicit_tree_recycle_requires_the_confirmed_folder_on_the_selected_drive() {
        let row = json!({"id":"folder","name":"tree","parentReference":{"driveId":"drive"},
            "folder":{"childCount":42},"eTag":"\"{folder},2\""});
        let version = Version {
            id: "folder".into(),
            etag: "\"{folder},2\"".into(),
        };
        assert!(confirmed_tree(&row, "drive", "/tree", &version).is_ok());
        assert!(confirmed_tree(&row, "other", "/tree", &version).is_err());
        for (key, value) in [
            ("name", json!("other")),
            ("id", json!("changed")),
            ("eTag", json!("new")),
            ("folder", Value::Null),
            ("remoteItem", json!({})),
            ("deleted", json!({})),
            ("specialFolder", json!({})),
            ("root", json!({})),
        ] {
            let mut other = row.clone();
            other[key] = value;
            assert!(confirmed_tree(&other, "drive", "/tree", &version).is_err());
        }
    }
    #[test]
    fn folder_deletion_requires_consistent_empty_results() {
        let mut row = json!({"id":"id","eTag":"new","folder":{"childCount":0},"size":0,"lastModifiedDateTime":"2026-01-01T00:00:00Z"});
        let mut version = Version {
            id: "id".into(),
            etag: "old".into(),
        };
        let assert_unsupported = |row: &Value| {
            let err = empty_folder(row, &json!({"value":[]}), &version, false).unwrap_err();
            assert_eq!(
                err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
                Some(libc::EOPNOTSUPP)
            );
        };
        assert_unsupported(&row);
        for invalid in [
            "",
            " ",
            "*",
            " * ",
            "\"\"",
            "\"*\"",
            "*,other",
            "\"a\",\"b\"",
            "W/\"weak\"",
            "tag\r\n",
        ] {
            row["cTag"] = json!(invalid);
            assert_unsupported(&row);
        }
        row["cTag"] = json!("\"c:{content},1\"");
        assert_eq!(
            empty_folder(&row, &json!({"value":[]}), &version, false).unwrap(),
            "\"c:{content},1\""
        );
        assert!(empty_folder(&row, &json!({"value":[{"id":"hidden"}]}), &version, false).is_err());
        assert!(
            empty_folder(
                &row,
                &json!({"value":[],"@odata.nextLink":"more"}),
                &version,
                false
            )
            .is_err()
        );
        version.id = "other".into();
        assert!(empty_folder(&row, &json!({"value":[]}), &version, false).is_err());
    }
    #[test]
    fn delta_tombstones_and_untrusted_continuations() {
        let page = parse_delta(&json!({"value":[{"id":"gone","deleted":{}}],
            "@odata.deltaLink":"https://graph.microsoft.com/v1.0/drives/id/root/delta?token=x"}))
        .unwrap();
        assert!(page.changes[0].deleted && page.changes[0].name.is_none() && !page.more);
        assert!(
            parse_delta(&json!({"value":[],"@odata.nextLink":"https://example.com/"})).is_err()
        );
    }
    #[test]
    fn timestamps_preserve_offsets_and_subsecond_precision() -> Result<()> {
        let row = json!({"id":"id","eTag":"v","size":1,
            "lastModifiedDateTime":"2026-01-02T04:04:05.1234567+01:00"});
        let file = item(&row)?;
        assert_eq!(
            file_times(file.modified)["lastModifiedDateTime"],
            "2026-01-02T03:04:05.123Z"
        );
        let cached: Item = serde_json::from_value(serde_json::to_value(&file)?)?;
        assert_eq!(cached.modified, file.modified);
        assert_eq!(retry_after("Sun, 06 Nov 1994 08:49:37 GMT"), Some(0));
        Ok(())
    }

    #[test]
    fn delta_only_supplies_complete_ordinary_files() -> Result<()> {
        let full = json!({"id":"id","name":"note","parentReference":{"id":"parent"},
            "fileSystemInfo":{"lastModifiedDateTime":"2010-01-02T03:04:05.123Z"},
            "file":{},"size":7,"eTag":"tag","lastModifiedDateTime":"2026-01-02T03:04:05Z","shared":{}});
        let mut alias = full.clone();
        alias["remoteItem"] = json!({});
        let mut partial = full.clone();
        partial["size"] = Value::Null;
        let mut legacy = full.clone();
        legacy["fileSystemInfo"] = Value::Null;
        assert_eq!(
            file_times(item(&legacy)?.modified)["lastModifiedDateTime"],
            "2026-01-02T03:04:05.000Z"
        );
        let page = parse_delta(&json!({"value":[full,alias,partial,legacy],
            "@odata.deltaLink":"https://graph.microsoft.com/v1.0/drives/id/root/delta?token=x"}))?;
        assert!(page.changes[0].file.as_ref().unwrap().shared);
        assert_eq!(
            file_times(page.changes[0].file.as_ref().unwrap().modified),
            json!({"lastModifiedDateTime":"2010-01-02T03:04:05.123Z"})
        );
        assert!(
            page.changes[1..]
                .iter()
                .all(|c| c.file.is_none() && !c.deleted)
        );
        Ok(())
    }
    use super::*;

    #[test]
    fn rename_requests_fail_on_collision_and_only_move_when_needed() {
        let rename = move_body("A #1.pdf", None, None);
        assert_eq!(rename["name"], "A #1.pdf");
        assert_eq!(rename["@microsoft.graph.conflictBehavior"], "fail");
        assert!(rename.get("parentReference").is_none());
        assert!(rename.get("fileSystemInfo").is_none());
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_600_000_001_123);
        let moved = move_body("notes", Some("drive!42"), Some(time));
        assert_eq!(moved["parentReference"], json!({"id":"drive!42"}));
        let times = json!({"lastModifiedDateTime":"2020-09-13T12:26:41.123Z"});
        assert_eq!(moved["fileSystemInfo"], times);
        for behavior in ["fail", "replace"] {
            let body = upload_body(behavior, time);
            assert_eq!(body["item"]["fileSystemInfo"], times);
            assert_eq!(body["item"]["@microsoft.graph.conflictBehavior"], behavior);
        }
    }

    #[test]
    fn only_accept_exact_ranges_or_a_requested_whole_file() {
        let partial = StatusCode::PARTIAL_CONTENT;
        assert!(verify_range(partial, Some("bytes 64-99/100"), 64, 99, 100).is_ok());
        for header in [None, Some("bytes 0-35/100"), Some("bytes 64-99/101")] {
            assert!(verify_range(partial, header, 64, 99, 100).is_err());
        }
        assert!(verify_range(StatusCode::OK, None, 64, 99, 100).is_err());
        assert!(verify_range(StatusCode::OK, None, 0, 35, 100).is_err());
        assert!(verify_range(StatusCode::OK, None, 0, 99, 100).is_ok());
    }

    #[test]
    fn desktop_uses_the_verification_page_from_each_device_challenge() -> Result<()> {
        let mut body = json!({
            "device_code": "private-device-credential", "user_code": "TEST-CODE",
            "verification_uri": "https://www.microsoft.com/link",
            "message": "Terminal instructions", "interval": 5, "expires_in": 900,
        });
        let show = |body: &Value, prompt| -> Result<()> {
            let code: DeviceCode = serde_json::from_value(body.clone())?;
            code.show(SignIn::Desktop {
                fresh: false,
                browser: None,
                personal: false,
                prompt,
            })
        };
        show(&body, |code, url| {
            assert_eq!(code, "TEST-CODE");
            assert_eq!(url, "https://www.microsoft.com/link");
            Ok(())
        })?;
        body["verification_uri"] = json!("https://microsoft.com/devicelogin");
        show(&body, |_, url| {
            assert_eq!(url, "https://microsoft.com/devicelogin");
            Ok(())
        })?;
        for uri in [
            Value::Null,
            json!("https://www.microsoft.com/link?token=private"),
        ] {
            body["verification_uri"] = uri;
            let err = show(&body, |_, _| panic!("unexpected prompt")).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
        Ok(())
    }

    #[test]
    fn consent_waits_are_only_normal_during_polling() {
        for name in ["authorization_pending", "slow_down"] {
            let reply = json!({"error": name});
            let status = StatusCode::BAD_REQUEST;
            let result = check_auth_response(status, "device sign-in", true, reply.clone());
            assert_eq!(result.unwrap(), reply);
            assert!(check_auth_response(status, "token refresh", false, reply).is_err());
        }
    }

    #[test]
    fn personal_account_rejection_stops_polling_and_explains_mixed_sign_in() {
        let reply = json!({"error":"invalid_request", "error_codes":[9002332]});
        let message = check_auth_response(StatusCode::BAD_REQUEST, "device sign-in", true, reply)
            .unwrap_err()
            .to_string();
        assert!(message.contains("AADSTS9002332"));
        assert!(message.contains("--tenant common"));
        assert!(message.contains("Personal account"));
        assert!(!message.contains("--tenant organizations"));
    }

    #[test]
    fn validate_sign_in_parameters() {
        let guid = "00001111-aaaa-2222-bbbb-3333cccc4444";
        assert_eq!(application_id(&format!(" {guid}\n")).unwrap(), guid);
        assert!(application_id("your-application-client-id").is_err());
        for tenant in [
            guid,
            "common",
            "consumers",
            "organizations",
            "example.onmicrosoft.com",
        ] {
            assert_eq!(
                authority(tenant).unwrap(),
                format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0")
            );
        }
        for tenant in ["", "..", "a/b", "a?b", "https://example.org"] {
            assert!(authority(tenant).is_err());
        }
    }

    #[test]
    fn missing_tenant_has_actionable_error_without_raw_response() {
        let body = json!({
            "error": "invalid_request",
            "error_codes": [50059],
            "error_description": "AADSTS50059: sensitive information",
            "device_code": "sensitive device code"
        });
        let message = auth_error("device code request", StatusCode::BAD_REQUEST, &body).to_string();
        assert!(message.contains("AADSTS50059"));
        assert!(message.contains("--tenant"));
        assert!(!message.contains("sensitive"));
    }

    #[test]
    fn extract_code_when_only_description_is_present() {
        let body = json!({"error_description": "AADSTS7000218: private details"});
        let message = auth_error("device sign-in", StatusCode::BAD_REQUEST, &body).to_string();
        assert!(message.contains("AADSTS7000218"));
        assert!(message.contains("Allow public client flows"));
        assert!(!message.contains("private details"));
    }

    #[test]
    fn only_a_new_upload_expects_item_not_found() {
        let missing = json!({"error":{"code":"itemNotFound"}});
        let status = StatusCode::NOT_FOUND;
        assert!(expected_absence(CHECK_NEW_UPLOAD, status, &missing));
        for operation in [
            "check_upload",
            "create_upload_session",
            "verify_range",
            "list_children",
        ] {
            assert!(!expected_absence(operation, status, &missing));
        }
        assert!(!expected_absence(
            CHECK_NEW_UPLOAD,
            StatusCode::FORBIDDEN,
            &missing
        ));
        assert!(!expected_absence(CHECK_NEW_UPLOAD, status, &Value::Null));
        assert!(!expected_absence(
            CHECK_NEW_UPLOAD,
            status,
            &json!({"error":{"code":"other"}})
        ));
    }

    #[test]
    fn background_requests_preserve_long_throttle_delays_for_the_worker() -> Result<()> {
        use std::{io::Write, net::TcpListener};
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", server.local_addr()?);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        for (operation, status, seconds) in [
            ("delta", 429, Some(600)),
            ("delta_root", 503, Some(600)),
            ("socket_io", 429, Some(600)),
            ("list_children", 429, Some(600)),
            ("verify_folder", 503, Some(600)),
            ("list_children", 429, None),
            ("verify_folder", 503, None),
            ("download", 503, Some(600)),
        ] {
            let err = std::thread::scope(|scope| -> Result<_> {
                // A non-replayable request exercises the exhausted-retry
                // branch without waiting for the inline retry timer.
                let request = if seconds.is_none() {
                    client
                        .get(&url)
                        .body(reqwest::blocking::Body::new(std::io::empty()))
                } else {
                    client.get(&url)
                };
                let response = scope.spawn(move || send(operation, request, |r, _| Ok((r, None))));
                let (mut stream, _) = server.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                assert!(stream.read(&mut [0; 1024])? > 0);
                let header = seconds
                    .map(|n| format!("Retry-After: {n}\r\n"))
                    .unwrap_or_default();
                write!(
                    stream,
                    "HTTP/1.1 {status} Throttled\r\n{header}Connection: close\r\nContent-Length: 0\r\n\r\n"
                )?;
                Ok(response.join().unwrap().unwrap_err())
            })?;
            assert_eq!(err.is::<crate::drive::ListingBackoff>(), seconds.is_none());
            assert_eq!(
                err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
                Duration::from_secs(seconds.unwrap_or(30))
            );
        }
        Ok(())
    }

    #[test]
    fn only_explicit_upload_refusals_are_retryable_locks() -> Result<()> {
        use std::{io::Write, net::TcpListener};
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", server.local_addr()?);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        for (op, locked) in [
            ("upload_chunk", true),
            ("create_upload_session", true),
            ("upload_status", false),
            ("confirm_upload", false),
            ("move_file", false),
        ] {
            let err = std::thread::scope(|scope| -> Result<_> {
                let request = client.put(&url);
                let response = scope.spawn(move || send(op, request, |r, _| Ok((r, None))));
                let (mut stream, _) = server.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0; 1024];
                assert!(stream.read(&mut buf)? > 0);
                stream.write_all(b"HTTP/1.1 423 Locked\r\nRetry-After: 180\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
                Ok(response.join().unwrap().unwrap_err())
            })?;
            assert_eq!(
                err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(libc::EBUSY)
            );
            assert_eq!(
                err.downcast_ref::<crate::drive::UploadLocked>()
                    .map(|l| l.0),
                locked.then_some(Duration::from_secs(180))
            );
        }
        Ok(())
    }

    #[test]
    fn graph_failure_preserves_diagnostics_and_filesystem_errno() {
        let body = json!({"error":{
            "code":"BadRequest",
            "message":"Tenant does not have a SPO license.",
            "innerError":{"code":"serviceUnavailable","request-id":"private"}
        }});
        let err = graph_error(StatusCode::BAD_REQUEST, &body);
        assert!(
            err.to_string()
                .contains("[BadRequest] [serviceUnavailable]")
        );
        assert!(err.to_string().contains("--tenant consumers"));
        assert!(!err.to_string().contains("private"));
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn graph_failure_hides_signed_links_and_handles_empty_responses() {
        let body =
            json!({"error":{"code":"invalidRequest","message":"URL https://example.org/?secret"}});
        let err = graph_error(StatusCode::BAD_REQUEST, &body);
        assert!(!err.to_string().contains("secret"));
        assert!(err.to_string().contains("invalidRequest"));
        let err = graph_error(StatusCode::NOT_FOUND, &Value::Null);
        let full = graph_error(StatusCode::INSUFFICIENT_STORAGE, &Value::Null);
        assert!(!crate::cache::Cache::allocation_failed(&full));
        assert_eq!(
            full.downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::ENOSPC)
        );
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    #[test]
    fn paths_keep_graph_delimiters() {
        assert_eq!(endpoint("root", "/", "/children"), "root/children");
        assert_eq!(
            endpoint("root", "/a b/#%+?", "/content"),
            "root:/a%20b/%23%25%2B%3F:/content"
        );
        assert_eq!(endpoint("root", "/a", ""), "root:/a");
    }

    #[test]
    fn upload_progress() {
        assert_eq!(retry_delay(0, Some("12")), Some(Duration::from_secs(12)));
        assert_eq!(retry_delay(0, Some("180")), None);
        assert_eq!(retry_delay(3, None), None);
        for range in ["3276800-", "3276800-4999999"] {
            assert_eq!(
                resume_offset(&json!({"nextExpectedRanges":[range]}), 5_000_000).unwrap(),
                CHUNK as u64
            );
        }
        for ranges in [
            json!([]),
            json!(["0-", "5-"]),
            json!(["0-4", "5-"]),
            json!(["1-"]),
            json!(["3276800-3276799"]),
            json!(["3276800-4999998"]),
            json!(["3276800-5000000"]),
            json!(["6553600-"]),
            json!(["0--"]),
            json!(["+0-"]),
            json!(["0-18446744073709551616"]),
            json!([null]),
        ] {
            assert!(resume_offset(&json!({"nextExpectedRanges":ranges}), 5_000_000).is_err());
        }
        assert!(resume_offset(&json!({}), 500).is_err());
        assert!(resume_offset(&json!({"nextExpectedRanges":["0-0"]}), 0).is_err());
    }
}
