//! Browse drive folders and resolve a selected folder and its ancestors by ID.
//! parentReference.path can be absent and URL escapes can be ambiguous.
use super::{encode, endpoint, graph_url, text};
use crate::drive::{Folder, valid_name};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::HashSet;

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

pub(super) fn resolve(
    base: &str,
    drive: &str,
    identity: &str,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<Vec<Folder>> {
    let suffix = drive
        .strip_prefix(&format!("{base}/root"))
        .context("Invalid drive identity")?;
    let encoded = identity
        .strip_prefix(&format!("{base}/items/"))
        .and_then(|s| s.strip_suffix(suffix))
        .filter(|id| {
            valid_name(id)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._*%".contains(&b))
        })
        .context(
            "State belongs to another account or drive. Choose another --profile or --state.",
        )?;
    let mut next = encoded.to_owned();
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
