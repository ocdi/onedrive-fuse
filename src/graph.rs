use crate::drive::{Drive, Item, Listing, Version, check, error, split, valid_name};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};
use url::Url;

const AUTH: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";
const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const CHUNK: usize = 10 * 320 * 1024;

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    message: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

struct Auth {
    client_id: String,
    tokens: Tokens,
    issued: Instant,
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("Missing Graph field {key}"))
}

impl Auth {
    fn login(http: &Client, client_id: String, write: bool) -> Result<Self> {
        let scope = if write {
            "Files.ReadWrite offline_access"
        } else {
            "Files.Read offline_access"
        };
        let code: DeviceCode = http
            .post(format!("{AUTH}/devicecode"))
            .form(&[("client_id", client_id.as_str()), ("scope", scope)])
            .send()?
            .error_for_status()?
            .json()?;
        eprintln!("{}", code.message);
        let start = Instant::now();
        let mut interval = code.interval.max(1);
        while start.elapsed().as_secs() < code.expires_in {
            std::thread::sleep(Duration::from_secs(interval));
            let response: Value = http
                .post(format!("{AUTH}/token"))
                .form(&[
                    ("client_id", client_id.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", &code.device_code),
                ])
                .send()?
                .json()?;
            match response["error"].as_str() {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += 5,
                Some(reason) => bail!("Microsoft sign-in failed: {reason}"),
                None => {
                    return Ok(Self {
                        client_id,
                        tokens: serde_json::from_value(response)?,
                        issued: Instant::now(),
                    });
                }
            }
        }
        bail!("Device code expired")
    }

    fn token(&mut self, http: &Client) -> Result<&str> {
        if self.issued.elapsed().as_secs() + 90 >= self.tokens.expires_in {
            let refresh = self
                .tokens
                .refresh_token
                .as_deref()
                .context("Remount to sign in again")?;
            let mut tokens: Tokens = http
                .post(format!("{AUTH}/token"))
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh),
                ])
                .send()?
                .error_for_status()?
                .json()?;
            if tokens.refresh_token.is_none() {
                tokens.refresh_token = self.tokens.refresh_token.take();
            }
            self.tokens = tokens;
            self.issued = Instant::now();
        }
        Ok(&self.tokens.access_token)
    }
}

pub struct Graph {
    http: Client,
    auth: Mutex<Auth>,
    base: String,
    root: String,
}

fn item(row: &Value) -> Result<Item> {
    Ok(Item {
        version: Some(Version {
            id: text(row, "id")?.into(),
            etag: text(row, "eTag")?.into(),
        }),
        size: row["size"].as_u64().context("Missing file size")?,
        modified: chrono::DateTime::parse_from_rfc3339(text(row, "lastModifiedDateTime")?)?.into(),
        folder: row["folder"].is_object(),
    })
}

fn encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn endpoint(root: &str, path: &str, action: &str) -> String {
    if path == "/" {
        return format!("{root}{action}");
    }
    let path = path.split('/').map(encode).collect::<Vec<_>>().join("/");
    let colon = if action.is_empty() { "" } else { ":" };
    format!("{root}:{path}{colon}{action}")
}

// Signed transfer URLs are credentials. Suppress them in errors, and use
// separate requests without Authorization for the actual file bytes.
fn send(request: RequestBuilder) -> Result<Response> {
    let response = request.send().map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let code = match status.as_u16() {
        400 => libc::EINVAL,
        401 | 403 => libc::EACCES,
        404 => libc::ENOENT,
        409 => libc::EEXIST,
        412 => libc::ESTALE,
        423 => libc::EBUSY,
        429 => libc::EAGAIN,
        507 => libc::ENOSPC,
        _ => libc::EIO,
    };
    Err(error(code)).context(format!("OneDrive HTTP {status}"))
}

impl Graph {
    pub fn login(client_id: String, folder: &str, write: bool) -> Result<Self> {
        ensure!(
            folder == "/" || (folder.starts_with('/') && folder[1..].split('/').all(valid_name)),
            "Use an absolute OneDrive folder path"
        );
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .build()?;
        let auth = Mutex::new(Auth::login(&http, client_id, write)?);
        let mut graph = Self {
            http,
            auth,
            base: String::new(),
            root: String::new(),
        };
        let drive = graph.get(&format!("{GRAPH}/me/drive?$select=id"))?;
        graph.base = format!("{GRAPH}/drives/{}", encode(text(&drive, "id")?));
        graph.root = format!("{}/root", graph.base);
        if folder != "/" {
            let root = graph.get(&endpoint(&graph.root, folder, ""))?;
            ensure!(
                root["folder"].is_object() && root["remoteItem"].is_null(),
                "Expected a folder in your own drive"
            );
            graph.root = graph.by_id(text(&root, "id")?);
        }
        Ok(graph)
    }

    fn by_id(&self, id: &str) -> String {
        format!("{}/items/{}", self.base, encode(id))
    }

    fn request(&self, method: Method, url: &str) -> Result<RequestBuilder> {
        let url = Url::parse(url)?;
        ensure!(
            url.as_str()
                .starts_with("https://graph.microsoft.com/v1.0/"),
            "Unexpected Graph URL"
        );
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(self.auth.lock().token(&self.http)?))
    }

    fn get(&self, url: &str) -> Result<Value> {
        Ok(send(self.request(Method::GET, url)?)?
            .json()
            .map_err(reqwest::Error::without_url)?)
    }
}

impl Drive for Graph {
    fn identity(&self) -> String {
        self.root.clone()
    }

    fn list(&self, path: &str) -> Result<Listing> {
        let url = endpoint(
            &self.root,
            path,
            "/children?$select=id,name,size,eTag,lastModifiedDateTime,file,folder,remoteItem",
        );
        let mut next = Some(url);
        let mut entries = Listing::new();
        while let Some(url) = next {
            let page = self.get(&url)?;
            for row in page["value"].as_array().context("Missing Graph children")? {
                let name = text(row, "name")?;
                if valid_name(name)
                    && row["remoteItem"].is_null()
                    && (row["file"].is_object() || row["folder"].is_object())
                {
                    entries.insert(name.into(), item(row)?);
                }
            }
            next = page["@odata.nextLink"].as_str().map(str::to_owned);
        }
        Ok(entries)
    }

    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        let row = self.get(&self.by_id(&version.id))?;
        check(Some(&item(&row)?), Some(version))?;
        let mut response = send(self.http.get(text(&row, "@microsoft.graph.downloadUrl")?))?;
        io::copy(&mut response, dest).context("Download interrupted")?;
        let after = self.get(&endpoint(&self.root, path, ""))?;
        check(Some(&item(&after)?), Some(version))
    }

    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        let current = match self.get(&endpoint(&self.root, path, "")) {
            Ok(row) => Some(item(&row)?),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(libc::ENOENT) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        check(current.as_ref(), version)?;
        let behavior = if version.is_some() { "replace" } else { "fail" };
        let conditional = |method, action: &str| -> Result<RequestBuilder> {
            if let Some(v) = version {
                Ok(self
                    .request(method, &format!("{}{action}", self.by_id(&v.id)))?
                    .header("If-Match", &v.etag))
            } else {
                Ok(self
                    .request(method, &endpoint(&self.root, path, action))?
                    .header("If-None-Match", "*"))
            }
        };
        let mut file = File::open(source)?;
        let size = file.metadata()?.len();
        if size == 0 {
            // Upload sessions require nonempty byte ranges.
            let put = conditional(Method::PUT, "/content")?
                .query(&[("@microsoft.graph.conflictBehavior", behavior)])
                .header("Content-Type", "application/octet-stream")
                .body(Vec::new());
            return item(&send(put)?.json()?);
        }
        let session: Value = send(
            conditional(Method::POST, "/createUploadSession")?
                .json(&json!({"item":{"@microsoft.graph.conflictBehavior":behavior}})),
        )?
        .json()?;
        let url = text(&session, "uploadUrl")?;
        let mut offset = 0;
        while offset < size {
            let end = (offset + CHUNK as u64).min(size);
            let mut bytes = vec![0; (end - offset) as usize];
            file.read_exact(&mut bytes)?;
            let response = send(self.http.put(url).body(bytes).header(
                "Content-Range",
                format!("bytes {offset}-{}/{size}", end - 1),
            ))?;
            let status = response.status();
            let data: Value = response.json().map_err(reqwest::Error::without_url)?;
            if end == size && matches!(status, StatusCode::OK | StatusCode::CREATED) {
                return item(&data);
            }
            ensure!(
                status == StatusCode::ACCEPTED && text_range(&data) == Some(end),
                "Unexpected upload progress"
            );
            offset = end;
        }
        bail!("Upload did not commit")
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        let (parent, name) = split(path);
        let url = endpoint(&self.root, parent, "/children");
        send(
            self.request(Method::POST, &url)?
                .json(&json!({"name":name,"folder":{},"@microsoft.graph.conflictBehavior":"fail"})),
        )?;
        Ok(())
    }
}

fn text_range(data: &Value) -> Option<u64> {
    data["nextExpectedRanges"][0]
        .as_str()?
        .split_once('-')?
        .0
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(
            text_range(&json!({"nextExpectedRanges":["3276800-"]})),
            Some(3276800)
        );
        assert_eq!(text_range(&json!({})), None);
    }
}
