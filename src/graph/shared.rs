//! Graph returns an alias in the selected drive and a remoteItem in the
//! owner's drive. Only GETs may use the latter. Never accept a target URL.
use super::{GRAPH, encode, endpoint, graph_url, item, text};
use crate::drive::{Item, Listing, Shortcut, Shortcuts, error, split, valid_name};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::HashSet;

fn valid_id(id: &str) -> bool {
    valid_name(id) && id.len() <= 512 && !id.contains(['\\', ':']) && !id.contains(char::is_control)
}

pub(super) fn address(drive: &str, id: &str) -> Result<String> {
    ensure!(valid_id(drive) && valid_id(id), "Invalid shared item ID");
    Ok(format!(
        "{GRAPH}/drives/{}/items/{}",
        encode(drive),
        encode(id)
    ))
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
            current.id == link.id && current.drive == link.drive && current.folder == link.folder
        })
    {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

pub(super) fn check_file(row: &Value, drive: &str, expected: &Item) -> Result<()> {
    let current = item(row)?;
    if row["parentReference"]["driveId"] != drive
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

pub(super) fn children(
    root: &str,
    path: &str,
    drive: &str,
    aliases: bool,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<(Listing, Shortcuts)> {
    let mut url = endpoint(
        root,
        path,
        "/children?$select=id,name,size,eTag,lastModifiedDateTime,file,folder,remoteItem,deleted,shared,parentReference",
    );
    let mut seen = HashSet::new();
    let mut entries = Listing::new();
    let mut links = Shortcuts::new();
    loop {
        ensure!(seen.insert(url.clone()), "Repeated folder listing page");
        let page = get(&url)?;
        for row in page["value"].as_array().context("Missing Graph children")? {
            let name = text(row, "name")?;
            if !valid_name(name) || !row["deleted"].is_null() {
                continue;
            }
            if !row["remoteItem"].is_null() {
                // Do not follow another reference within a target, even to
                // a third drive. This also cuts all shortcut cycles.
                if aliases && let Some(link) = shortcut(row, drive) {
                    links.insert(name.into(), link);
                }
            } else if row["file"].is_object() || row["folder"].is_object() {
                if !aliases && row["parentReference"]["driveId"] != drive {
                    bail!(error(libc::ESTALE));
                }
                entries.insert(name.into(), item(row)?);
            }
        }
        match &page["@odata.nextLink"] {
            Value::Null => break,
            Value::String(link) if graph_url(link) => url = link.clone(),
            _ => bail!("Unexpected folder listing URL"),
        }
    }
    Ok((entries, links))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
                json!({"value":[file],"@odata.nextLink":next})
            })
        })?;
        assert!(entries["doc"].shared);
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
