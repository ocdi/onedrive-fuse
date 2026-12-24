//! Browse drive folders and resolve a selected folder and its ancestors by ID.
//! parentReference.path can be absent and URL escapes can be ambiguous.
use super::{GRAPH, Graph, encode, endpoint, graph_url, text};
use crate::drive::{Drive, Folder, valid_name};
use crate::scope;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

pub(super) fn children(
    root: &str,
    folder: &str,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<Vec<String>> {
    let mut next = endpoint(root, folder, "/children?$select=name,folder,remoteItem");
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    loop {
        ensure!(seen.insert(next.clone()), "Repeated folder listing page");
        let page = get(&next)?;
        for row in page["value"].as_array().context("Missing Graph children")? {
            let name = text(row, "name")?;
            if valid_name(name) && row["folder"].is_object() && row["remoteItem"].is_null() {
                names.push(name.to_owned());
            }
        }
        match &page["@odata.nextLink"] {
            Value::Null => break,
            Value::String(link) if graph_url(link) => next = link.clone(),
            _ => anyhow::bail!("Unexpected folder listing URL"),
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

impl Graph {
    /// A personal OneDrive CID can narrow a mixed-account sign-in prompt.
    /// This is a routing hint only; never use it to authorize cache access.
    pub fn cached_personal_drive(state: &Path) -> Result<bool> {
        let path = state.join("index.sqlite");
        if !path.try_exists()? {
            return Ok(false);
        }
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(scope::stored_drive(&db)?.is_some_and(|id| personal_drive(&id)))
    }

    /// Reject a different drive before the wizard browses it. Finish still
    /// verifies the binding under the cache lock before saving credentials.
    pub fn check_profile(&self, state: &Path) -> Result<()> {
        check_profile(state, &self.base, &self.drive_identity())
    }
}

fn personal_drive(identity: &str) -> bool {
    let Some((id, path)) = identity
        .strip_prefix(&format!("{GRAPH}/drives/"))
        .and_then(|v| v.split_once('/'))
    else {
        return false;
    };
    id.len() == 16
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && !path.contains('#')
        && (path == "root" || path.starts_with("items/"))
}

fn check_profile(state: &Path, base: &str, drive: &str) -> Result<()> {
    let path = state.join("index.sqlite");
    if !path.try_exists()? {
        return Ok(());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.unchecked_transaction()?;
    let Some(stored) = scope::stored_drive(&tx)? else {
        return Ok(());
    };
    // Older profiles recorded the selected folder instead of a drive root.
    // Its ancestry is still resolved by ID when binding the cache.
    if stored == drive
        || (scope::last_scope(&tx)?.is_none() && folder_id(base, drive, &stored).is_ok())
    {
        return Ok(());
    }
    let reason = if stored.eq_ignore_ascii_case(drive) {
        "Microsoft returned an ID with different capitalization. An exact match is required."
    } else if personal_drive(&stored) && base.starts_with(&format!("{GRAPH}/drives/b%21")) {
        "Microsoft opened a work or school drive. This profile needs the original personal account."
    } else if drive.contains("#user=") && stored.starts_with(&format!("{base}/")) {
        "This SharePoint library is cached for a different user."
    } else if drive.contains("#user=") {
        "This library does not match the profile’s cached drive."
    } else {
        "Microsoft returned a different OneDrive ID for this sign-in."
    };
    bail!(
        "{reason} Try the original sign-in or use Add profile for another account. The cache and saved sign-in are unchanged."
    )
}

fn folder_id<'a>(base: &str, drive: &str, identity: &'a str) -> Result<&'a str> {
    let suffix = drive
        .strip_prefix(&format!("{base}/root"))
        .context("Invalid drive identity")?;
    identity
        .strip_prefix(&format!("{base}/items/"))
        .and_then(|s| s.strip_suffix(suffix))
        .filter(|id| {
            valid_name(id)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._*%".contains(&b))
        })
        .context("State belongs to another account or drive. Choose another --profile or --state.")
}

pub(super) fn resolve(
    base: &str,
    drive: &str,
    identity: &str,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<Vec<Folder>> {
    let mut next = folder_id(base, drive, identity)?.to_owned();
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    loop {
        ensure!(
            seen.insert(next.clone()) && seen.len() <= 512,
            "Invalid folder ancestry"
        );
        let row = get(&format!("{base}/items/{next}?$select=id,name,parentReference,folder,root,remoteItem,deleted"))
            .context("Cannot resolve the original cache folder. Check its availability or choose another profile.")?;
        let id = text(&row, "id")?;
        ensure!(
            encode(id) == next
                && row["folder"].is_object()
                && row["remoteItem"].is_null()
                && row["deleted"].is_null(),
            "Unexpected cache folder identity"
        );
        if row["root"].is_object() {
            break;
        }
        let name = text(&row, "name")?;
        ensure!(valid_name(name), "Invalid folder name");
        folders.push(Folder {
            name: name.into(),
            id: id.into(),
        });
        let parent = &row["parentReference"];
        if let Some(drive_id) = parent["driveId"].as_str() {
            ensure!(
                base.ends_with(&format!("/drives/{}", encode(drive_id))),
                "Folder has a foreign parent"
            );
        }
        let parent_id = text(parent, "id")?;
        ensure!(valid_name(parent_id), "Invalid parent ID");
        next = encode(parent_id);
    }
    ensure!(!folders.is_empty(), "Expected a subfolder binding");
    folders.reverse();
    Ok(folders)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn check_drive_before_browsing_without_changing_the_cache() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let path = state.join("index.sqlite");
        let base = "https://graph.microsoft.com/v1.0/drives/PersonalID";
        let drive = format!("{base}/root");
        check_profile(state, base, &drive)?;
        assert!(!path.exists());
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE drive(identity TEXT PRIMARY KEY)")?;
        check_profile(state, base, &drive)?;
        db.execute("INSERT INTO drive VALUES(?)", [format!("{base}/items/old")])?;
        check_profile(state, base, &drive)?;
        let other = base.replace("PersonalID", "OtherID");
        let message = check_profile(state, &other, &format!("{other}/root"))
            .unwrap_err()
            .to_string();
        assert!(message.contains("different OneDrive ID"));
        assert!(!message.contains("PersonalID") && !message.contains("OtherID"));
        assert!(!db.table_exists(None, "mount_scope")?);

        scope::init(&db)?;
        db.execute(
            "INSERT INTO mount_scope VALUES(1,?, '/A')",
            [format!("{base}/items/old")],
        )?;
        assert!(check_profile(state, base, &drive).is_err());
        db.execute("UPDATE drive SET identity=?", [&drive])?;
        check_profile(state, base, &drive)?;
        assert!(
            check_profile(state, &base.to_lowercase(), &drive.to_lowercase())
                .unwrap_err()
                .to_string()
                .contains("capitalization")
        );
        assert_eq!(scope::stored_drive(&db)?.as_deref(), Some(drive.as_str()));
        assert_eq!(scope::last_scope(&db)?.unwrap().1, "/A");

        let library = format!("{drive}#user=original");
        db.execute("UPDATE drive SET identity=?", [&library])?;
        check_profile(state, base, &library)?;
        let message = check_profile(state, base, &format!("{drive}#user=someone"))
            .unwrap_err()
            .to_string();
        assert!(message.contains("different user"));
        assert!(!message.contains("someone") && !message.contains("user=original"));
        assert!(check_profile(state, base, &drive).is_err());
        Ok(())
    }

    #[test]
    fn picker_follows_graph_pages_and_skips_files_and_shortcuts() -> Result<()> {
        let root = "https://graph.microsoft.com/v1.0/drives/abc/root";
        let second = format!("{root}/children?$skiptoken=next");
        let names = children(root, "/R & D", |url| {
            if url == second {
                return Ok(json!({"value":[{"name":"Design","folder":{}}]}));
            }
            assert_eq!(
                url,
                format!("{root}:/R%20%26%20D:/children?$select=name,folder,remoteItem")
            );
            Ok(json!({"value":[
                {"name":"readme","file":{}},
                {"name":"Shared","folder":{},"remoteItem":{}},
                {"name":"..","folder":{}},
                {"name":"Reviews","folder":{}}
            ],"@odata.nextLink":second}))
        })?;
        assert_eq!(names, ["Design", "Reviews"]);
        for link in [&second[..], "https://example.org/other"] {
            assert!(
                children(root, "/", |_| Ok(
                    json!({"value":[],"@odata.nextLink":link})
                ))
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn resolves_by_id_without_decoding_names_or_crossing_accounts() -> Result<()> {
        let base = "https://graph.microsoft.com/v1.0/drives/abc";
        let drive = format!("{base}/root#user=me");
        let folder = format!("{base}/items/child%21#user=me");
        let chain = resolve(base, &drive, &folder, |url| {
            let (id, name, parent) = if url.contains("/child%21?") {
                ("child!", "100%20 #", "p")
            } else if url.contains("/p?") {
                ("p", "Parent", "r")
            } else {
                return Ok(json!({"id":"r","folder":{},"root":{}}));
            };
            Ok(
                json!({"id":id,"name":name,"folder":{},"parentReference":{"id":parent,"driveId":"abc"}}),
            )
        })?;
        assert_eq!(chain[0].name, "Parent");
        assert_eq!(chain[1].name, "100%20 #");
        for other in [
            folder.replace("user=me", "user=other"),
            folder.replace("/abc/", "/abc2/"),
            folder.replace("#user=me", ""),
        ] {
            assert!(resolve(base, &drive, &other, |_| unreachable!()).is_err());
        }
        Ok(())
    }
}
