//! Resolve a SharePoint site during setup only. File operations use the same
//! stable /drives/{id} endpoints as the account's default OneDrive.
use super::{GRAPH, encode, graph_url, text};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::HashSet;
use url::Url;

pub struct Library {
    pub id: String,
    pub name: String,
}

pub enum Target<'a> {
    OneDrive,
    SharedOneDrive,
    Library(&'a str),
    Site {
        url: &'a str,
        select: fn(&[Library]) -> Result<usize>,
    },
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !matches!(id, "" | "." | "..")
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!-_.=".contains(&b)),
        "Expected a SharePoint document library drive ID"
    );
    Ok(())
}

pub(super) fn sharepoint_host(url: &Url) -> Option<&str> {
    let host = url.host_str()?;
    let tenant = host.strip_suffix(".sharepoint.com")?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && !tenant.is_empty()
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    .then_some(host)
}

fn site_endpoint(input: &str) -> Result<String> {
    const HINT: &str = "Use the site URL, e.g. https://contoso.sharepoint.com/sites/Team";
    let url = Url::parse(input).context(HINT)?;
    let host = sharepoint_host(&url).context(HINT)?;
    // Url::path already contains escapes. Avoid encoding '%20' a second time.
    let path = url.path().trim_end_matches('/');
    ensure!(
        url.query().is_none()
            && url.fragment().is_none()
            && !input.contains('\\')
            && !path.contains(':')
            && !path.to_ascii_lowercase().ends_with(".aspx"),
        HINT
    );
    let suffix = if path.is_empty() { "/" } else { path };
    Ok(format!("{GRAPH}/sites/{host}:{suffix}?$select=id"))
}

fn libraries(
    url: &str,
    mut get: impl FnMut(&'static str, &str) -> Result<Value>,
) -> Result<Vec<Library>> {
    let site = get("resolve_site", &site_endpoint(url)?).context(
        "Cannot open the SharePoint site. Check the site URL and Sites.Read.All consent",
    )?;
    let id = text(&site, "id")?;
    ensure!(!matches!(id, "" | "." | ".."), "Invalid site ID");
    let mut next = format!(
        "{GRAPH}/sites/{}/drives?$select=id,name,driveType",
        encode(id)
    );
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    loop {
        ensure!(seen.insert(next.clone()), "Repeated library listing page");
        let page = get("list_libraries", &next)?;
        for row in page["value"]
            .as_array()
            .context("Missing SharePoint drives")?
        {
            if row["driveType"] == "documentLibrary" {
                let id = text(row, "id")?;
                validate_id(id)?;
                result.push(Library {
                    id: id.into(),
                    name: text(row, "name")?.into(),
                });
            }
        }
        match &page["@odata.nextLink"] {
            Value::Null => break,
            Value::String(link) if graph_url(link) => next = link.clone(),
            _ => anyhow::bail!("Unexpected library listing URL"),
        }
    }
    ensure!(
        !result.is_empty(),
        "No accessible document libraries on this site"
    );
    Ok(result)
}

impl Target<'_> {
    pub fn validate(&self, tenant: &str) -> Result<()> {
        ensure!(
            matches!(self, Self::OneDrive | Self::SharedOneDrive)
                || !tenant.trim().eq_ignore_ascii_case("consumers"),
            "SharePoint requires a work or school account; use --tenant organizations or a directory ID"
        );
        match self {
            Self::OneDrive | Self::SharedOneDrive => Ok(()),
            Self::Library(id) => validate_id(id),
            Self::Site { url, .. } => site_endpoint(url).map(|_| ()),
        }
    }

    pub(super) fn scope(&self, write: bool) -> &'static str {
        match (self, write) {
            (Self::OneDrive, false) => "Files.Read offline_access",
            (Self::OneDrive, true) => "Files.ReadWrite offline_access",
            (Self::SharedOneDrive, false) => "Files.Read.All offline_access",
            (Self::SharedOneDrive, true) => "Files.ReadWrite.All offline_access",
            (Self::Library(_), false) => "User.Read Files.Read.All offline_access",
            (Self::Library(_), true) => "User.Read Files.ReadWrite.All offline_access",
            (Self::Site { .. }, false) => "User.Read Files.Read.All Sites.Read.All offline_access",
            (Self::Site { .. }, true) => {
                "User.Read Files.ReadWrite.All Sites.Read.All offline_access"
            }
        }
    }

    pub(super) fn resolve(
        self,
        mut get: impl FnMut(&'static str, &str) -> Result<Value>,
    ) -> Result<(Value, Option<String>)> {
        let id = match self {
            Self::OneDrive | Self::SharedOneDrive => {
                let drive = get("default_drive", &format!("{GRAPH}/me/drive"))
                    .context("Signed in, but Microsoft Graph could not open the account's default OneDrive (GET /me/drive)")?;
                return Ok((drive, None));
            }
            Self::Library(id) => id.to_owned(),
            Self::Site { url, select } => {
                let choices = libraries(url, &mut get)?;
                let index = select(&choices)?;
                choices
                    .get(index)
                    .context("Invalid library number")?
                    .id
                    .clone()
            }
        };
        let drive = get("open_library", &format!("{GRAPH}/drives/{}", encode(&id))).context(
            "Cannot open this SharePoint document library. Check the drive ID and file permissions",
        )?;
        ensure!(
            drive["id"] == id && drive["driveType"] == "documentLibrary",
            "Graph did not return the requested SharePoint document library"
        );
        // Different people may have access to the same drive but different
        // files inside it. Never reuse their cache or replay each other's edits.
        let me = get("library_user", &format!("{GRAPH}/me?$select=id"))
            .context("Cannot identify the SharePoint user. Check User.Read consent")?;
        let user = text(&me, "id")?;
        ensure!(!user.is_empty(), "Missing SharePoint user ID");
        Ok((drive, Some(user.into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SITE: &str = "https://contoso.sharepoint.com/sites/Design%20Team/";

    #[test]
    fn site_picker_follows_pages_and_opens_only_the_selected_library() -> Result<()> {
        let target = Target::Site {
            url: SITE,
            select: |choices| {
                assert_eq!(choices.len(), 2);
                assert_eq!(choices[0].name, "Documents");
                assert_eq!(choices[1].name, "Drawings");
                Ok(1)
            },
        };
        let next = format!("{GRAPH}/sites/id/drives?$skiptoken=opaque");
        let (drive, user) = target.resolve(|op, url| {
            Ok(match op {
                "resolve_site" => {
                    assert_eq!(
                        url,
                        format!(
                            "{GRAPH}/sites/contoso.sharepoint.com:/sites/Design%20Team?$select=id"
                        )
                    );
                    json!({"id": "contoso.sharepoint.com,site,web"})
                }
                "list_libraries" if url == next => json!({"value":[
                    {"driveType":"documentLibrary","id":"b!lib-2","name":"Drawings"}
                ]}),
                "list_libraries" => {
                    assert!(url.starts_with(&format!(
                        "{GRAPH}/sites/contoso.sharepoint.com%2Csite%2Cweb/drives?"
                    )));
                    json!({"value":[
                        {"driveType":"business","id":"other"},
                        {"driveType":"documentLibrary","id":"b!lib-1","name":"Documents"}
                    ],"@odata.nextLink":next})
                }
                "open_library" => {
                    assert_eq!(url, format!("{GRAPH}/drives/b%21lib-2"));
                    json!({"driveType":"documentLibrary","id":"b!lib-2"})
                }
                "library_user" => {
                    assert_eq!(url, format!("{GRAPH}/me?$select=id"));
                    json!({"id":"reader"})
                }
                _ => panic!("Unexpected request: {op}"),
            })
        })?;
        assert_eq!(drive["id"], "b!lib-2");
        assert_eq!(user.as_deref(), Some("reader"));
        Ok(())
    }

    #[test]
    fn saved_library_skips_discovery_and_never_falls_back_to_onedrive() -> Result<()> {
        let target = Target::Library("b!lib");
        assert!(!target.scope(false).contains("Write"));
        assert!(!target.scope(true).contains("Sites."));
        let mut calls = Vec::new();
        let (_, user) = target.resolve(|op, _| {
            calls.push(op);
            Ok(match op {
                "open_library" => json!({"id":"b!lib","driveType":"documentLibrary"}),
                "library_user" => json!({"id":"alice"}),
                _ => panic!("Unexpected request: {op}"),
            })
        })?;
        assert_eq!(calls, ["open_library", "library_user"]);
        assert_eq!(user.as_deref(), Some("alice"));
        for wrong in [
            json!({"id":"b!other","driveType":"documentLibrary"}),
            json!({"id":"b!lib","driveType":"business"}),
        ] {
            assert!(
                Target::Library("b!lib")
                    .resolve(|_, _| Ok(wrong.clone()))
                    .is_err()
            );
        }
        assert_eq!(Target::OneDrive.scope(false), "Files.Read offline_access");
        assert_eq!(
            Target::SharedOneDrive.scope(false),
            "Files.Read.All offline_access"
        );
        assert_eq!(
            Target::SharedOneDrive.scope(true),
            "Files.ReadWrite.All offline_access"
        );
        assert_eq!(
            Target::OneDrive.scope(true),
            "Files.ReadWrite offline_access"
        );
        let (_, user) = Target::OneDrive.resolve(|_, url| {
            assert_eq!(url, format!("{GRAPH}/me/drive"));
            Ok(json!({"id":"personal"}))
        })?;
        assert!(user.is_none());
        Ok(())
    }

    #[test]
    fn invalid_site_inputs_and_listing_failures_do_not_select_a_library() {
        for url in [
            "http://contoso.sharepoint.com/sites/team",
            "https://contoso.sharepoint.com.example/sites/team",
            "https://user@contoso.sharepoint.com/sites/team",
            "https://contoso.sharepoint.com/:f:/s/Team/share",
            "https://contoso.sharepoint.com/sites/team?authkey=private",
            "https://contoso.sharepoint.com/sites/team/SitePages/Home.aspx",
        ] {
            assert!(site_endpoint(url).is_err());
        }
        for id in ["", "..", "path/to/file", "bad?query", "%2f"] {
            assert!(Target::Library(id).validate("organizations").is_err());
        }
        assert!(Target::Library("b!test").validate("consumers").is_err());
        for page in [
            json!({"value":[]}),
            json!({"value":[],"@odata.nextLink":"https://example.org/"}),
            json!({"value":[],"@odata.nextLink":format!("{GRAPH}/repeat")}),
        ] {
            let result = libraries(SITE, |op, _| {
                Ok(if op == "resolve_site" {
                    json!({"id":"site"})
                } else {
                    page.clone()
                })
            });
            assert!(result.is_err());
        }
    }
}
