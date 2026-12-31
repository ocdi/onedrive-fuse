//! Graph returns an alias in the selected drive and a remoteItem in the
//! owner's drive. Resolve the parent by ID before writing. Never accept a target URL.
use super::{GRAPH, encode, endpoint, graph_url, item, text};
use crate::drive::{Item, Listing, Shortcut, Shortcuts, error, split, valid_name};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub(super) fn wait_for_retry(delay: Duration, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let start = Instant::now();
    while let Some(remaining) = delay.checked_sub(start.elapsed()) {
        check()?;
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    check()
}

pub(super) struct ReadBatch {
    pub alias: Value,
    pub file: Result<Value>,
}

impl super::Graph {
    pub(super) fn shared_read_get(
        &self,
        operation: &'static str,
        url: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        let request = self.request(reqwest::Method::GET, url)?;
        Ok(self
            .send_checked(operation, request, check)?
            .json()
            .map_err(reqwest::Error::without_url)?)
    }

    // Only fetch metadata in parallel. The signed URL must not be used until
    // both responses pass the same checks as the individual GETs.
    fn read_batch_request(&self, alias: &str, file: &str) -> Result<super::RequestBuilder> {
        ensure!(graph_url(alias) && graph_url(file), "Unexpected Graph URL");
        Ok(self
            .request(reqwest::Method::POST, &format!("{GRAPH}/$batch"))?
            .json(&serde_json::json!({"requests":[
                {"id":"alias","method":"GET","url":&alias[GRAPH.len()..]},
                {"id":"file","method":"GET","url":&file[GRAPH.len()..]}
            ]})))
    }

    pub(super) fn shared_read_batch(
        &self,
        alias: &str,
        file: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<ReadBatch>> {
        let request = self.read_batch_request(alias, file)?;
        let response = match self.send_checked("shared_read_batch", request, check) {
            Ok(response) => response,
            // Some endpoints reject the batch envelope. Fall back to the
            // ordinary authenticated GETs, never to cached authorization.
            Err(e)
                if matches!(
                    e.downcast_ref::<std::io::Error>()
                        .and_then(std::io::Error::raw_os_error),
                    Some(libc::EINVAL | libc::ENOENT | libc::EOPNOTSUPP)
                ) =>
            {
                if e.downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error)
                    == Some(libc::EOPNOTSUPP)
                {
                    self.no_read_batch.store(true, super::Relaxed);
                }
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let mut body: Value = response.json().map_err(reqwest::Error::without_url)?;
        let rows = body
            .get_mut("responses")
            .and_then(Value::as_array_mut)
            .context("Missing batch responses")?;
        ensure!(rows.len() == 2, "Unexpected batch size");
        if rows[0]["id"] == "file" {
            rows.swap(0, 1);
        }
        ensure!(
            rows[0]["id"] == "alias" && rows[1]["id"] == "file",
            "Unexpected batch IDs"
        );
        // Keep owner errors separate: only a shortcut failure should try
        // the next alias. Another alias cannot fix a missing or throttled file.
        let result = |row: &mut Value| -> Result<Value> {
            let status = row["status"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .and_then(|n| reqwest::StatusCode::from_u16(n).ok())
                .context("Missing batch status")?;
            if status.as_u16() != 200 {
                return Err(super::graph_error(status, &row["body"]));
            }
            Ok(row["body"].take())
        };
        if let Some(delay) = fallback_delay(rows)? {
            wait_for_retry(delay, check)?;
            return Ok(None);
        }
        Ok(Some(ReadBatch {
            alias: result(&mut rows[0])?,
            file: result(&mut rows[1]),
        }))
    }
}

// Graph can return HTTP 200 with throttled subrequests. Respect the longest
// delay before reverting to individual GETs and their normal retry/renewal
// policy. Never retry a denial as an unsupported route.
fn fallback_delay(rows: &[Value]) -> Result<Option<Duration>> {
    let mut delay = None;
    let mut denied = false;
    for row in rows {
        let wait = match row["status"].as_u64() {
            Some(200) => continue,
            Some(400 | 401 | 405 | 501) => Duration::ZERO,
            Some(408 | 429 | 500 | 502 | 503 | 504) => {
                let after = row["headers"].as_object().and_then(|headers| {
                    headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                        .and_then(|(_, value)| value.as_str())
                });
                match super::retry_delay(0, after) {
                    Some(wait) => wait,
                    None => {
                        let seconds = after.and_then(super::retry_after).unwrap_or(30);
                        return Err(error(libc::EAGAIN)
                            .context(crate::drive::RetryAfter(Duration::from_secs(seconds))));
                    }
                }
            }
            _ => {
                denied = true;
                continue;
            }
        };
        delay = delay.max(Some(wait));
    }
    // A different shortcut would still hit the same throttled owner.
    if let Some(wait) = delay
        && denied
        && !wait.is_zero()
    {
        return Err(error(libc::EAGAIN).context(crate::drive::RetryAfter(wait)));
    }
    Ok(if denied { None } else { delay })
}

#[test]
fn batch_fallback_respects_throttling_and_denials() {
    use serde_json::json;
    let slow = json!({"status":429,"headers":{"Retry-After":"12"}});
    let busy = json!({"status":503,"headers":{"retry-after":"3"}});
    assert_eq!(
        fallback_delay(&[slow.clone(), busy]).unwrap(),
        Some(std::time::Duration::from_secs(12))
    );
    let denied = json!({"status":403});
    for rows in [[slow.clone(), denied.clone()], [denied, slow]] {
        let err = fallback_delay(&rows).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
            Duration::from_secs(12)
        );
    }
    assert!(fallback_delay(&[json!({"status":429,"headers":{"retry-after":"90"}})]).is_err());
}

fn valid_id(id: &str) -> bool {
    valid_name(id) && id.len() <= 512 && !id.contains(['\\', ':']) && !id.contains(char::is_control)
}

// OneDrive Personal can return a lowercase owner CID on remoteItem and
// uppercase on the owner drive's children. Other drive IDs are opaque.
fn same_drive(expected: &str, actual: &str) -> bool {
    expected == actual
        || (super::personal_drive_id(expected) && expected.eq_ignore_ascii_case(actual))
}

fn in_drive(row: &Value, drive: &str) -> bool {
    row["parentReference"]["driveId"]
        .as_str()
        .is_some_and(|id| same_drive(drive, id))
}

/// Retain both endpoints for a final check after a long upload session.
pub(super) struct Binding {
    pub source: String,
    pub alias: String,
    pub alias_url: String,
    pub link: Shortcut,
    pub folder_url: String,
    pub folder_id: String,
}

impl Binding {
    pub fn verify(&self, graph: &super::Graph) -> Result<()> {
        let alias = graph.get("verify_shortcut", &self.alias_url)?;
        verify(&alias, &self.source, &self.alias, &self.link)?;
        let folder = graph.get("verify_shared_parent", &self.folder_url)?;
        check_folder(&folder, &self.link.drive, &self.folder_id)
    }
}

pub(super) fn address(drive: &str, id: &str) -> Result<String> {
    ensure!(valid_id(drive) && valid_id(id), "Invalid shared item ID");
    Ok(format!(
        "{GRAPH}/drives/{}/items/{}",
        encode(drive),
        encode(id)
    ))
}

// Graph can unescape '!' and change the case of a personal drive ID.
// Check both saved and returned cursors. Never accept an owner-wide feed.
fn scoped(cursor: &str, link: &Shortcut) -> bool {
    let Ok(url) = url::Url::parse(cursor) else {
        return false;
    };
    if !graph_url(url.as_str()) || url.fragment().is_some() || url.query().is_none() {
        return false;
    }
    let parts = url.path().split('/').collect::<Vec<_>>();
    let ["", "v1.0", "drives", drive, "items", folder, "delta"] = parts.as_slice() else {
        return false;
    };
    let decode = percent_encoding::percent_decode_str;
    decode(drive)
        .decode_utf8()
        .is_ok_and(|d| same_drive(&link.drive, &d))
        && decode(folder).decode_utf8().is_ok_and(|f| f == link.folder)
}

pub(super) fn delta(
    link: &Shortcut,
    cursor: Option<&str>,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<Option<crate::drive::SharedDelta>> {
    let initial = format!(
        "{}/delta?token=latest&$select=id",
        address(&link.drive, &link.folder)?
    );
    let mut changed = cursor.is_none();
    let mut url = cursor.filter(|c| scoped(c, link)).unwrap_or(&initial);
    loop {
        let page = match get(url) {
            Ok(page) => page,
            Err(e) => {
                // Some libraries only support root delta. A refusal never
                // certifies a snapshot: require a verified listing instead.
                let errno = e
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error);
                if !matches!(
                    errno,
                    Some(
                        libc::EINVAL
                            | libc::ESTALE
                            | libc::ENOENT
                            | libc::EACCES
                            | libc::EOPNOTSUPP
                    )
                ) {
                    return Err(e);
                }
                if url == initial {
                    return Ok(None);
                }
                Value::Null
            }
        };
        changed |= url == initial;
        if let Some(rows) = page["value"].as_array()
            && page["@odata.nextLink"].is_null()
            && let Some(next) = page["@odata.deltaLink"]
                .as_str()
                .filter(|s| scoped(s, link))
        {
            return Ok(Some(crate::drive::SharedDelta {
                cursor: next.into(),
                changed: changed || !rows.is_empty(),
            }));
        }
        // A paged round, expired token or scope mismatch already requires a
        // fresh listing. Take a new baseline before listing, never crawl.
        if url == initial {
            return Ok(None);
        }
        url = &initial;
    }
}

pub(super) fn check_member(row: &Value, drive: &str, name: &str) -> Result<()> {
    if !in_drive(row, drive)
        || row["name"] != name
        || !row["deleted"].is_null()
        || !row["remoteItem"].is_null()
        || !row["id"].as_str().is_some_and(valid_id)
        || row["eTag"]
            .as_str()
            .is_some_and(|tag| matches!(tag.trim(), "" | "*"))
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

fn shortcut(row: &Value, source: &str) -> Option<Shortcut> {
    let remote = &row["remoteItem"];
    let drive = remote["parentReference"]["driveId"].as_str()?;
    let folder = remote["id"].as_str()?;
    let id = row["id"].as_str()?;
    if !remote["folder"].is_object()
        || !remote["file"].is_null()
        || !remote["deleted"].is_null()
        || !row["deleted"].is_null()
        || !remote["remoteItem"].is_null()
        || drive.eq_ignore_ascii_case(source)
        || ![drive, folder, id].into_iter().all(valid_id)
    {
        return None;
    }
    let destination = remote["name"]
        .as_str()
        .filter(|n| valid_name(n))
        .unwrap_or(row["name"].as_str()?);
    Some(Shortcut {
        id: id.into(),
        drive: drive.into(),
        folder: folder.into(),
        destination: destination.into(),
        owner: remote["shared"]["owner"]["user"]["displayName"]
            .as_str()
            .map(String::from),
    })
}

pub(super) fn verify(row: &Value, source: &str, path: &str, link: &Shortcut) -> Result<()> {
    if row["name"] != split(path).1
        || !shortcut(row, source).is_some_and(|current| {
            current.id == link.id
                && same_drive(&link.drive, &current.drive)
                && current.folder == link.folder
        })
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

pub(super) fn check_folder(row: &Value, drive: &str, folder_id: &str) -> Result<()> {
    if row["id"] != folder_id
        || !in_drive(row, drive)
        || !row["folder"].is_object()
        || !row["remoteItem"].is_null()
        || !row["deleted"].is_null()
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

pub(super) fn check_file(row: &Value, drive: &str, expected: &Item) -> Result<()> {
    let current = item(row)?;
    if !in_drive(row, drive)
        || !row["remoteItem"].is_null()
        || !row["deleted"].is_null()
        || !row["file"].is_object()
        || current.folder
        || current.version != expected.version
        || current.size != expected.size
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

// Personal Vault can look like an incoming folder with no specialFolder
// marker. Ask Graph for Add to OneDrive shortcuts without opting into Vault.
// Never guess from a localized display name or the shape of an owner ID.
pub(super) fn listing_preference(root: &str, path: &str, drive: &str) -> Option<&'static str> {
    (path == "/"
        && super::personal_drive_id(drive)
        && root == format!("{GRAPH}/drives/{drive}/root"))
    .then_some("Include-Feature=AddToOneDrive")
}

#[cfg(test)]
fn children(
    root: &str,
    path: &str,
    drive: &str,
    aliases: bool,
    get: impl FnMut(&str) -> Result<Value>,
) -> Result<(Listing, Shortcuts)> {
    inspect_children(root, path, drive, aliases, false, get, |_| {})
}

pub(super) fn inspect_children(
    root: &str,
    path: &str,
    drive: &str,
    aliases: bool,
    mut thumbnails: bool,
    mut get: impl FnMut(&str) -> Result<Value>,
    mut observe: impl FnMut(Option<(&str, &Value)>),
) -> Result<(Listing, Shortcuts)> {
    let requested = thumbnails;
    let default_page = endpoint(
        root,
        path,
        "/children?$select=id,name,size,eTag,cTag,lastModifiedDateTime,fileSystemInfo,file,folder,remoteItem,deleted,shared,parentReference",
    );
    // Graph normally returns 200 children. Ask for more on the first
    // request only; subsequent pages must use the exact continuation URL.
    let mut url = if thumbnails {
        // Keep the default page size when including potentially large signed URLs.
        format!("{default_page},thumbnails&$expand=thumbnails")
    } else {
        format!("{default_page}&$top=999")
    };
    let mut seen = HashSet::new();
    let mut entries = Listing::new();
    let mut links = Shortcuts::new();
    let mut remote_names = HashSet::new();
    loop {
        ensure!(seen.insert(url.clone()), "Repeated folder listing page");
        let page = match get(&url) {
            // Restart from page one, discarding *all* partial results,
            // including hashes and signed URLs. Respect server backoff.
            Err(e)
                if thumbnails
                    && !e.is::<crate::drive::RetryAfter>()
                    && !e.is::<crate::auth_status::Issue>() =>
            {
                thumbnails = false;
                url = default_page.clone();
                entries.clear();
                links.clear();
                remote_names.clear();
                seen.clear();
                observe(None);
                continue;
            }
            // Some backends reject large page sizes with HTTP 400.
            Err(e)
                if seen.len() == 1
                    && url != default_page
                    && e.downcast_ref::<std::io::Error>()
                        .and_then(std::io::Error::raw_os_error)
                        == Some(libc::EINVAL) =>
            {
                url = default_page.clone();
                thumbnails = false;
                continue;
            }
            other => other?,
        };
        for row in page["value"].as_array().context("Missing Graph children")? {
            let name = text(row, "name")?;
            if !valid_name(name) || !row["deleted"].is_null() {
                continue;
            }
            observe(Some((name, row)));
            if !row["remoteItem"].is_null() {
                remote_names.insert(name.to_lowercase());
                // Do not follow another reference within a target, even to
                // a third drive. This also cuts all shortcut cycles.
                if aliases && let Some(link) = shortcut(row, drive) {
                    links.insert(name.into(), link);
                }
            } else if row["file"].is_object() || row["folder"].is_object() {
                // A cached ordinary ancestor may have become a shortcut.
                // Never import an owner's children into the local drive.
                if !in_drive(row, drive) {
                    bail!(error(libc::ESTALE));
                }
                let mut entry = item(row)?;
                if requested && !entry.folder {
                    // Some drives omit the relationship for files without
                    // previews. Also mark fallback snapshots as checked
                    // until the next ordinary refresh.
                    entry.has_thumbnail.get_or_insert(false);
                }
                entries.insert(name.into(), entry);
            }
        }
        match &page["@odata.nextLink"] {
            Value::Null => break,
            Value::String(link) if graph_url(link) => url = link.clone(),
            _ => bail!("Unexpected folder listing URL"),
        }
    }
    // A folder can be replaced between pages. Do not publish an ambiguous
    // path as an ordinary folder eligible for speculative child requests.
    if !remote_names.is_empty()
        && entries
            .iter()
            .any(|(name, item)| item.folder && remote_names.contains(&name.to_lowercase()))
    {
        return Err(error(libc::ESTALE).context("Graph returned an inconsistent folder listing"));
    }
    if seen.len() > 1 {
        event!(
            "directory listing requests={} entries={}",
            seen.len(),
            entries.len() + links.len()
        );
    }
    Ok((entries, links))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_shortcuts_without_vault_only_at_the_personal_drive_root() -> Result<()> {
        let drive = "0123456789abcdef";
        let root = format!("{GRAPH}/drives/{drive}/root");
        assert_eq!(
            listing_preference(&root, "/", drive),
            Some("Include-Feature=AddToOneDrive")
        );
        assert_eq!(listing_preference(&root, "/nested", drive), None);
        assert_eq!(
            listing_preference(&address(drive, "folder")?, "/", drive),
            None
        );
        assert_eq!(
            listing_preference(&format!("{GRAPH}/drives/work/root"), "/", "work"),
            None
        );
        let (_, links) = children(&root, "/", drive, true, |_| {
            Ok(
                json!({"value":[{"name":"Personal Vault","id":"normal-alias","remoteItem":{
                    "id":"folder","folder":{},"parentReference":{"driveId":"other"}
                }}]}),
            )
        })?;
        assert!(links.contains_key("Personal Vault"));
        Ok(())
    }

    #[test]
    fn delta_never_follows_a_cursor_outside_the_shared_folder() -> Result<()> {
        let link = shortcut(
            &json!({"name":"team","id":"alias","remoteItem":{
                "id":"ABC!123","folder":{},"parentReference":{"driveId":"0123456789abcdef"}
            }}),
            "mine",
        )
        .unwrap();
        let owner = format!("{GRAPH}/drives/0123456789ABCDEF");
        let cursor = format!("{owner}/items/ABC!123/delta?token=one");
        let page = json!({"value":[],"@odata.deltaLink":cursor});
        assert!(
            !delta(&link, Some(&cursor), |url| {
                assert_eq!(url, cursor);
                Ok(page.clone())
            })?
            .unwrap()
            .changed
        );
        for bad in [
            format!("{owner}/root/delta?token=bad"),
            cursor.replace("ABC!", "abc!"),
            cursor.replace("ABC!", "ABC%2F!"),
            cursor.replace("graph.microsoft.com", "example.com"),
            cursor.replace("0123", "4567"),
        ] {
            let result = delta(&link, Some(&bad), |url| {
                assert!(url.ends_with("/items/ABC%21123/delta?token=latest&$select=id"));
                Ok(page.clone())
            })?
            .unwrap();
            assert!(result.changed);
            assert!(
                delta(&link, None, |_| Ok(
                    json!({"value":[],"@odata.deltaLink":bad})
                ))?
                .is_none()
            );
        }
        for reset in [false, true] {
            let result = delta(&link, Some(&cursor), |url| {
                if url == cursor {
                    if reset {
                        bail!(error(libc::ESTALE));
                    }
                    return Ok(json!({"value":[],"@odata.nextLink":"unexpected"}));
                }
                assert!(url.contains("token=latest"));
                Ok(page.clone())
            })?
            .unwrap();
            assert!(result.changed);
        }
        assert!(delta(&link, None, |_| Err(error(libc::EINVAL)))?.is_none());
        assert!(delta(&link, None, |_| Err(error(libc::EAGAIN))).is_err());
        Ok(())
    }

    #[test]
    fn personal_owner_cid_can_change_case_between_shortcut_and_listing() -> Result<()> {
        let lower = "0123456789abcdef";
        let upper = "0123456789ABCDEF";
        let mut alias = json!({"name":"team","id":"alias","remoteItem":{
            "id":"sharedFolder","folder":{},"parentReference":{"driveId":lower}
        }});
        let link = shortcut(&alias, "mine").unwrap();
        assert_eq!(link.drive, lower);
        alias["remoteItem"]["parentReference"]["driveId"] = json!(upper);
        verify(&alias, "mine", "/team", &link)?;
        assert!(shortcut(&alias, lower).is_none());
        alias["remoteItem"]["id"] = json!("sharedfolder");
        assert!(verify(&alias, "mine", "/team", &link).is_err());

        let parent = json!({"driveId":upper, "id":"sharedFolder"});
        let mut file = json!({"name":"notes","id":"FileID","eTag":"v1","file":{},
            "size":42,"lastModifiedDateTime":"2026-01-02T03:04:05Z","parentReference":parent});
        let mut folder = json!({"name":"sub","id":"FolderID","eTag":"v2","folder":{},
            "size":0,"lastModifiedDateTime":"2026-01-02T03:04:05Z","parentReference":parent});
        let (items, _) = children("root", "/", &link.drive, false, |_| {
            Ok(json!({"value":[file,folder]}))
        })?;
        assert_eq!(items.len(), 2);
        check_folder(&folder, &link.drive, "FolderID")?;
        check_file(&file, &link.drive, &items["notes"])?;
        assert!(check_folder(&folder, &link.drive, "folderid").is_err());
        file["id"] = json!("fileid");
        assert!(check_file(&file, &link.drive, &items["notes"]).is_err());
        file["id"] = json!("FileID");
        for other in [json!("0123456789ABCDE0"), Value::Null] {
            file["parentReference"]["driveId"] = other.clone();
            folder["parentReference"]["driveId"] = other;
            assert!(check_file(&file, &link.drive, &items["notes"]).is_err());
            assert!(check_folder(&folder, &link.drive, "FolderID").is_err());
            assert!(
                children("root", "/", &link.drive, false, |_| {
                    Ok(json!({"value":[file]}))
                })
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn mutations_require_an_exact_ordinary_owner_item() -> Result<()> {
        let mut row =
            json!({"name":"note","id":"abc","file":{},"parentReference":{"driveId":"owner"}});
        check_member(&row, "owner", "note")?;
        assert!(check_member(&row, "other", "note").is_err());
        assert!(check_member(&row, "owner", "Note").is_err());
        for key in ["remoteItem", "deleted"] {
            row[key] = json!({});
            assert!(check_member(&row, "owner", "note").is_err());
            row[key] = Value::Null;
        }
        row["id"] = json!("..");
        assert!(check_member(&row, "owner", "note").is_err());
        Ok(())
    }

    #[test]
    fn opaque_owner_ids_are_case_sensitive() {
        for drive in [
            "b!AbCdEf012345678",
            "0123456789abcdeg",
            "0123abcd",
            "0123456789abcdef0",
        ] {
            assert!(same_drive(drive, drive));
            assert!(!same_drive(drive, &drive.to_ascii_uppercase()));
        }
    }

    #[test]
    fn separate_alias_and_owner_and_reject_retargeting() -> Result<()> {
        let mut row = json!({"id":"alias", "name":"team", "remoteItem":{
            "id":"owner!123", "parentReference":{"driveId":"their-drive"},
            "folder":{}, "name":"Design", "shared":{"owner":{"user":{"displayName":"Alex"}}}
        }});
        let link = shortcut(&row, "mine").unwrap();
        assert_eq!(link.owner.as_deref(), Some("Alex"));
        assert_eq!(link.destination, "Design");
        assert_eq!(
            address(&link.drive, &link.folder)?,
            format!("{GRAPH}/drives/their-drive/items/owner%21123")
        );
        assert!(address("..", "id").is_err());
        assert!(address("drive", "../other").is_err());
        verify(&row, "mine", "/folder/team", &link)?;
        assert!(shortcut(&row, "their-drive").is_none());
        row["remoteItem"]["id"] = json!("new");
        assert!(verify(&row, "mine", "/team", &link).is_err());
        row["remoteItem"]["id"] = json!("owner!123");
        row["id"] = json!("other");
        assert!(verify(&row, "mine", "/team", &link).is_err());
        row["remoteItem"]["folder"] = Value::Null;
        assert!(shortcut(&row, "mine").is_none());
        Ok(())
    }

    #[test]
    fn thumbnail_expansion_preserves_continuations_and_can_fall_back() -> Result<()> {
        let next = format!("{GRAPH}/drives/mine/items/p/children?token=next");
        for rejected in [false, true] {
            let mut requests = Vec::new();
            let (items, _) = inspect_children(
                "root",
                "/media",
                "mine",
                true,
                true,
                |url| {
                    requests.push(url.to_owned());
                    if rejected && requests.len() == 1 {
                        bail!(error(libc::EINVAL));
                    }
                    Ok(if url == next {
                        json!({"value":[{"name":"one.JPG","id":"1","eTag":"v","size":1,
                            "parentReference":{"driveId":"mine"},"file":{},
                            "lastModifiedDateTime":"2026-01-01T00:00:00Z"}]})
                    } else {
                        json!({"value":[], "@odata.nextLink": next})
                    })
                },
                |_| {},
            )?;
            assert!(requests[0].contains("/children?"));
            assert_eq!(items["one.JPG"].has_thumbnail, Some(false));
            assert!(requests[0].ends_with("&$expand=thumbnails"));
            if rejected {
                assert!(!requests[1].contains("thumbnails"));
            }
            assert_eq!(requests.len(), 2 + usize::from(rejected));
            assert_eq!(requests.last(), Some(&next));
        }
        Ok(())
    }

    #[test]
    fn thumbnail_fallback_discards_partial_pages_and_respects_backoff() -> Result<()> {
        let next = format!("{GRAPH}/drives/mine/items/p/children?token=next");
        for aliases in [true, false] {
            for fail_at in [1, 2] {
                let mut calls = 0;
                let mut observed = Vec::new();
                let (items, links) = inspect_children(
                    "root",
                    "/",
                    "mine",
                    aliases,
                    true,
                    |url| {
                        calls += 1;
                        if calls == fail_at {
                            assert!(if calls == 1 {
                                url.contains("$expand")
                            } else {
                                url == next
                            });
                            bail!(error(libc::EIO));
                        }
                        let row = json!({"name":"one.JPG","id":"1","eTag":"v","size":1,
                        "parentReference":{"driveId":"mine"},"file":{},
                        "lastModifiedDateTime":"2026-01-01T00:00:00Z"});
                        if calls < fail_at {
                            Ok(
                                json!({"value":[row,{"name":"old","id":"alias","remoteItem":{
                            "id":"folder","folder":{},"parentReference":{"driveId":"other"}
                        }}],"@odata.nextLink":next}),
                            )
                        } else {
                            assert!(!url.contains("thumbnails") && url != next);
                            Ok(
                                json!({"value":[row,{"name":"Old","id":"ordinary","eTag":"v","size":0,
                                "parentReference":{"driveId":"mine"},"folder":{},
                                "lastModifiedDateTime":"2026-01-01T00:00:00Z"}]}),
                            )
                        }
                    },
                    |entry| match entry {
                        Some((name, _)) => observed.push(name.to_owned()),
                        None => observed.clear(),
                    },
                )?;
                assert_eq!(calls, fail_at + 1);
                assert_eq!(observed, ["one.JPG", "Old"]);
                assert!(items["Old"].folder);
                assert!(links.is_empty());
                assert_eq!(items["one.JPG"].has_thumbnail, Some(false));
            }
        }
        let mut calls = 0;
        let result = inspect_children(
            "root",
            "/",
            "mine",
            true,
            true,
            |_| {
                calls += 1;
                Err(error(libc::EAGAIN)
                    .context(crate::drive::RetryAfter(std::time::Duration::from_secs(10))))
            },
            |_| {},
        );
        assert!(result.unwrap_err().is::<crate::drive::RetryAfter>());
        assert_eq!(calls, 1);
        Ok(())
    }

    #[test]
    fn large_page_falls_back_only_on_an_invalid_initial_query() -> Result<()> {
        let mut requests = Vec::new();
        children("root", "/", "mine", true, |url| {
            requests.push(url.to_owned());
            if requests.len() == 1 {
                bail!(error(libc::EINVAL));
            }
            Ok(json!({"value":[]}))
        })?;
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].contains("thumbnails"));
        assert_eq!(requests[0], format!("{}&$top=999", requests[1]));
        let mut calls = 0;
        assert!(
            children("root", "/", "mine", true, |_| {
                calls += 1;
                bail!(error(libc::EACCES))
            })
            .is_err()
        );
        assert_eq!(calls, 1);
        Ok(())
    }

    #[test]
    fn pages_separate_links_and_skip_cycles_inside_shares() -> Result<()> {
        let alias = json!({"name":"alias","id":"a","remoteItem":{"id":"b",
            "parentReference":{"driveId":"owner"},"folder":{}}});
        let mut file = json!({"name":"doc","id":"f","eTag":"v","file":{}, "size":42,
            "shared":{}, "lastModifiedDateTime":"2026-01-02T03:04:05Z","parentReference":{"driveId":"mine"}});
        let next = format!("{GRAPH}/drives/mine/items/p/children?token=2");
        let (entries, links) = children("root", "/", "mine", true, |url| {
            Ok(if url == next {
                json!({"value":[alias]})
            } else {
                assert!(url.ends_with("&$top=999"));
                json!({"value":[file],"@odata.nextLink":next})
            })
        })?;
        assert!(entries["doc"].shared);
        let folder = json!({"name":"Alias","id":"ordinary","eTag":"v","folder":{},"size":0,
            "lastModifiedDateTime":"2026-01-02T03:04:05Z","parentReference":{"driveId":"mine"}});
        let ambiguous = children("root", "/", "mine", true, |url| {
            Ok(if url == next {
                json!({"value":[alias]})
            } else {
                json!({"value":[folder],"@odata.nextLink":next})
            })
        });
        assert_eq!(
            ambiguous
                .unwrap_err()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::ESTALE)
        );
        assert!(
            children("root", "/old-folder", "other", true, |_| Ok(
                json!({"value":[file]})
            ))
            .is_err()
        );
        assert_eq!((entries.len(), links.len()), (1, 1));
        let (_, links) = children("root", "/", "mine", false, |_| Ok(json!({"value":[alias]})))?;
        assert!(links.is_empty());
        assert!(
            children("root", "/", "mine", false, |_| Ok(
                json!({"value":[],"@odata.nextLink":next})
            ))
            .is_err()
        );
        check_file(&file, "mine", &entries["doc"])?;
        assert!(check_file(&file, "other", &entries["doc"]).is_err());
        file["eTag"] = json!("changed");
        assert!(check_file(&file, "mine", &entries["doc"]).is_err());
        Ok(())
    }
}
