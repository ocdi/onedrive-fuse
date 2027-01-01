use super::*;
use crate::sharing::{Direct, Grant, Permission, Removal, Reply, Section};

pub(super) fn sharing_url(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    if raw.len() > 8192
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && (matches!(host, "1drv.ms" | "onedrive.live.com")
            || target::sharepoint_host(&url).is_some()))
    .then(|| raw.to_string())
}

fn display(value: &Value) -> Option<String> {
    let s = value.as_str()?.trim();
    (!s.is_empty()).then(|| {
        s.chars()
            .filter(|c| {
                !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
            .take(300)
            .collect()
    })
}

fn identity(row: &Value) -> Option<String> {
    for kind in ["user", "siteUser", "group", "siteGroup", "application"] {
        let entry = &row[kind];
        let email = display(&entry["email"]);
        if let Some(name) = display(&entry["displayName"]) {
            return Some(match email {
                Some(address) if address != name => format!("{name} <{address}>"),
                _ => name,
            });
        }
        if email.is_some() {
            return email;
        }
    }
    None
}

fn recipient(user: &Value) -> Option<&str> {
    let email = user["user"]["email"]
        .as_str()
        .or_else(|| user["siteUser"]["email"].as_str())?;
    let (local, domain) = email.split_once('@')?;
    (!local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && email.len() <= 254
        && email
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@.-_+'%".contains(&c)))
    .then_some(email)
}

fn bare_url(row: &Value) -> Option<&str> {
    let link = row["link"].as_object()?;
    if link.len() != 1 {
        return None;
    }
    link.get("webUrl")?
        .as_str()
        .filter(|url| !url.is_empty() && url.len() <= 8192)
}

fn permissions(rows: &[Value], work: bool) -> Vec<Permission> {
    // OneDrive Personal also includes a URL on direct permissions. Only
    // accept the exact URL-only facet found on this item's owner record.
    let mut owners = rows.iter().filter(
        |r| matches!(r["roles"].as_array().map(Vec::as_slice),Some([role]) if role=="owner"),
    );
    let owner_url = owners
        .next()
        .and_then(bare_url)
        .filter(|_| !work && owners.next().is_none());
    rows.iter().map(|r| classify(r, work, owner_url)).collect()
}

#[cfg(test)]
fn permission(row: &Value, work: bool) -> Permission {
    classify(row, work, None)
}

fn classify(row: &Value, work: bool, owner_url: Option<&str>) -> Permission {
    let link = &row["link"];
    let mut identities: Vec<_> = identity(&row["grantedToV2"])
        .or_else(|| identity(&row["grantedTo"]))
        .or_else(|| display(&row["invitation"]["email"]))
        .into_iter()
        .collect();
    let users = row["grantedToIdentitiesV2"]
        .as_array()
        .or_else(|| row["grantedToIdentities"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    identities.extend(users.iter().filter_map(identity));
    let mut roles: Vec<_> = row["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(display)
        .collect();
    // Personal can attach a URL without a recognizable audience to a
    // named permission, including the owner's. This doesn't tell us how
    // that person acquired access. Don't offer that URL for redistribution.
    let audience = match link["scope"].as_str() {
        Some("anonymous") => Some("Anyone with the link"),
        Some("organization") => Some("Organization link"),
        Some("users") => Some("Specific people link"),
        Some("existingAccess") => Some("Existing access link"),
        _ => None,
    };
    let owner = roles.iter().any(|r| r == "owner");
    let section =
        if !owner && link.is_object() && (audience.is_some() || work || identities.is_empty()) {
            Section::Links
        } else if [&row["grantedToV2"], &row["grantedTo"]]
            .into_iter()
            .chain(users)
            .any(|v| v["group"].is_object() || v["siteGroup"].is_object())
        {
            Section::Groups
        } else if !identities.is_empty() || owner {
            Section::People
        } else {
            Section::Other
        };
    let mut parts = Vec::new();
    if section == Section::Links {
        parts.push(
            audience
                .unwrap_or("Sharing link (audience unknown)")
                .to_string(),
        );
    }
    if section != Section::Links
        || !matches!(link["scope"].as_str(), Some("anonymous" | "organization"))
    {
        parts.extend(identities.iter().cloned());
    }
    if parts.is_empty() {
        parts.push("Unidentified recipient".into());
    }
    if roles.is_empty()
        && let Some(kind) = display(&link["type"])
    {
        roles.push(kind);
    }
    parts.push(if roles.is_empty() {
        "Role unknown".into()
    } else {
        roles
            .iter()
            .map(|role| match role.as_str() {
                "owner" => "Owner",
                "write" | "edit" => "Can edit",
                "read" | "view" => "Can view",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(", ")
    });
    let password_required = row["hasPassword"]
        .as_bool()
        .or_else(|| link["hasPassword"].as_bool());
    if section == Section::Links && password_required == Some(true) {
        parts.push("Password required".into());
    }
    if row["inheritedFrom"].is_object() {
        parts.push("Inherited".into())
    }
    let expiration = display(&row["expirationDateTime"]);
    if let Some(date) = &expiration
        && !date.starts_with("0001-01-01T00:00:00")
    {
        parts.push(format!("Expires {date}"))
    }
    let id = row["id"]
        .as_str()
        .filter(|s| valid_name(s) && s.len() <= 1024 && !s.contains(char::is_control))
        .map(String::from);
    let url = if section == Section::Links {
        sharing_url(&link["webUrl"])
    } else {
        None
    };
    let removable = id.is_some()
        && url.is_some()
        && row["inheritedFrom"].is_null()
        && matches!(
            link["scope"].as_str(),
            Some("anonymous" | "organization" | "users")
        )
        && matches!(link["type"].as_str(), Some("view" | "edit"))
        && row["roles"].as_array().is_some_and(|values| {
            !values.is_empty()
                && values
                    .iter()
                    .all(|v| matches!(v.as_str(), Some("read" | "write")))
        });
    let recipients = if removable && work && link["scope"] == "users" {
        users
            .iter()
            .filter_map(recipient)
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };
    // Bind the identifier to the same identity used for the displayed name.
    let principal = [&row["grantedToV2"], &row["grantedTo"]]
        .into_iter()
        .find(|v| identity(v).is_some())
        .and_then(|v| {
            let kind = if v["user"].is_object() {
                "user"
            } else {
                "siteUser"
            };
            v[kind]["id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|id| format!("{kind}:{id}"))
        });
    let owner_url = owner_url.filter(|url| {
        !work
            && !owner
            && bare_url(row) == Some(*url)
            && row["grantedToIdentities"].is_null()
            && row["grantedToIdentitiesV2"].is_null()
            && row["hasPassword"].is_null()
            && row["invitation"].is_null()
            && row["grantedToV2"]["siteUser"]["email"]
                .as_str()
                .is_some_and(|email| {
                    !email.is_empty()
                        && row["grantedTo"]["user"]["email"]
                            .as_str()
                            .is_some_and(|e| e.eq_ignore_ascii_case(email))
                })
    });
    let can_edit = if section == Section::People
        && principal.is_some()
        && id.is_some()
        && (link.is_null() || owner_url.is_some())
        && users.is_empty()
        && row["inheritedFrom"].is_null()
    {
        match row["roles"].as_array().map(Vec::as_slice) {
            Some([role]) if role == "write" => Some(true),
            Some([role]) if role == "read" => Some(false),
            _ => None,
        }
    } else {
        None
    };
    Permission {
        owner_url: owner_url.map(str::to_owned),
        principal,
        can_edit,
        section,
        associated_identities: if matches!(section, Section::Links | Section::People) {
            identities
        } else {
            Vec::new()
        },
        password_required,
        expiration,
        description: parts.join(" · "),
        link: url,
        id,
        removable,
        recipients,
    }
}

fn payload(grant: &Grant) -> (&'static str, Value) {
    match grant {
        Grant::Invite {
            emails,
            edit,
            notify,
            message,
        } => {
            let mut body = json!({
                "recipients": emails.iter().map(|email|json!({"email":email})).collect::<Vec<_>>(),
                "roles": [if *edit {"write"} else {"read"}],
                "sendInvitation": notify,
                "requireSignIn": true,
                "retainInheritedPermissions": true
            });
            if !message.is_empty() {
                body["message"] = json!(message)
            }
            ("invite", body)
        }
        Grant::Link { organization, edit } => (
            "createLink",
            json!({
                "type": if *edit {"edit"} else {"view"},
                "scope": if *organization {"organization"} else {"anonymous"},
                "retainInheritedPermissions": true
            }),
        ),
    }
}

fn added(status: StatusCode, body: &Value, data: &Value) -> Result<Reply> {
    if status == StatusCode::MULTI_STATUS {
        return Ok(Reply::Partial);
    }
    if let Some(recipients) = data["recipients"].as_array() {
        let rows = body["value"].as_array().context("Unconfirmed invitation")?;
        ensure!(!rows.is_empty(), "Unconfirmed invitation");
        return Ok(
            if rows.len() < recipients.len()
                || rows
                    .iter()
                    .any(|r| !r["error"].is_null() || !r["id"].is_string())
            {
                Reply::Partial
            } else {
                Reply::Invited
            },
        );
    }
    let link = &body["link"];
    ensure!(
        link["scope"] == data["scope"] && link["type"] == data["type"],
        "Different link returned"
    );
    Ok(Reply::Link {
        url: sharing_url(&link["webUrl"]).context("Unexpected link")?,
        created: status == StatusCode::CREATED,
    })
}

fn check_target(row: &Value, drive: &str, path: &str, version: &Version) -> Result<()> {
    shared::check_member(row, drive, split(path).1)?;
    ensure!(
        row["id"] == version.id
            && row["eTag"] == version.etag
            && row["root"].is_null()
            && row["specialFolder"].is_null()
            && row["package"].is_null()
            && (row["file"].is_object() || row["folder"].is_object()),
        "Selection changed"
    );
    Ok(())
}

impl Graph {
    fn share_target(&self, path: &str, version: &Version) -> Result<String> {
        ensure!(
            self.owner.is_none() && path != "/" && single_tag(&version.etag),
            "Protected item"
        );
        let row = self.get("check_share", &endpoint(&self.root, path, ""))?;
        check_target(&row, &self.drive_id, path, version)?;
        Ok(self.by_id(&version.id))
    }

    pub(super) fn list_access(&self, path: &str, version: &Version) -> Result<Vec<Permission>> {
        let mut url = format!("{}/permissions", self.share_target(path, version)?);
        let mut result = Vec::new();
        for _ in 0..100 {
            let mut page = self.get("list_permissions", &url)?;
            let rows = page["value"]
                .as_array_mut()
                .context("Invalid permissions")?;
            result.append(rows);
            ensure!(result.len() <= 5000, "Too many permissions");
            if page["@odata.nextLink"].is_null() {
                let mut parsed = permissions(&result, self.work_drive);
                parsed.sort_by_key(|p| p.section);
                return Ok(parsed);
            }
            url = text(&page, "@odata.nextLink")?.into();
            ensure!(graph_url(&url), "Unexpected permission page");
        }
        bail!("Too many permission pages")
    }

    fn reviewed_permission(
        &self,
        path: &str,
        version: &Version,
        reviewed: &Permission,
    ) -> Result<(String, Value)> {
        let id = reviewed.id.as_deref().context("Missing permission")?;
        ensure!(valid_name(id), "Invalid permission");
        if reviewed.owner_url.is_some() {
            ensure!(
                self.list_access(path, version)?.contains(reviewed),
                "Personal access changed"
            );
        }
        let item = self.share_target(path, version)?;
        // Never follow inheritedFrom to a parent.
        let url = format!("{item}/permissions/{}", encode(id));
        let current = self.get("check_permission", &url)?;
        ensure!(
            classify(&current, self.work_drive, reviewed.owner_url.as_deref()) == *reviewed,
            "Permission changed"
        );
        Ok((url, current))
    }

    pub(super) fn update_role(
        &self,
        path: &str,
        version: &Version,
        reviewed: &Permission,
        role: Direct,
    ) -> Result<()> {
        ensure!(role.allowed(reviewed.can_edit), "Protected permission");
        let (url, _) = self.reviewed_permission(path, version, reviewed)?;
        let edit = match role {
            Direct::Remove => {
                let request = self
                    .request(Method::DELETE, &url)?
                    .header("If-Match", &version.etag);
                ensure!(
                    self.send("remove_direct_access", request)?.status() == StatusCode::NO_CONTENT,
                    "Unconfirmed removal"
                );
                return Ok(());
            }
            Direct::View => false,
            Direct::Edit => true,
        };
        let request = self
            .request(Method::PATCH, &url)?
            .header("If-Match", &version.etag)
            .json(&json!({"roles":[if edit {"write"} else {"read"}]}));
        let response = self.send("change_person_role", request)?;
        ensure!(response.status() == StatusCode::OK, "Unconfirmed change");
        let updated: Value = response.json().map_err(reqwest::Error::without_url)?;
        let p = classify(&updated, self.work_drive, reviewed.owner_url.as_deref());
        ensure!(
            p.id == reviewed.id && p.principal == reviewed.principal && p.can_edit == Some(edit),
            "Unconfirmed change"
        );
        Ok(())
    }

    pub(super) fn revoke_access(
        &self,
        path: &str,
        version: &Version,
        reviewed: &Permission,
        action: Removal,
    ) -> Result<()> {
        let id = reviewed.id.as_deref().context("Missing permission")?;
        ensure!(reviewed.removable, "Protected permission");
        let (url, current) = self.reviewed_permission(path, version, reviewed)?;
        match action {
            Removal::DisableLink => {
                let request = self
                    .request(Method::DELETE, &url)?
                    .header("If-Match", &version.etag);
                ensure!(
                    self.send("disable_link", request)?.status() == StatusCode::NO_CONTENT,
                    "Unconfirmed removal"
                );
            }
            Removal::Recipient(index) => {
                let email = reviewed
                    .recipients
                    .get(index)
                    .context("Recipient changed")?;
                ensure!(
                    self.work_drive && current["link"]["scope"] == "users",
                    "Unsupported link"
                );
                let request = self
                    .request(Method::POST, &format!("{url}/revokeGrants"))?
                    .json(&json!({"grantees":[{"email":email}]}));
                let response = self.send("remove_link_recipient", request)?;
                ensure!(response.status() == StatusCode::OK, "Unconfirmed removal");
                let updated: Value = response.json().map_err(reqwest::Error::without_url)?;
                ensure!(
                    updated["id"] == id
                        && updated["grantedToIdentitiesV2"]
                            .as_array()
                            .is_some_and(|rows| rows
                                .iter()
                                .all(|r| !recipient(r)
                                    .is_some_and(|e| e.eq_ignore_ascii_case(email)))),
                    "Unconfirmed removal"
                );
            }
        }
        Ok(())
    }

    pub(super) fn add_access(&self, path: &str, version: &Version, grant: &Grant) -> Result<Reply> {
        grant.validate(self.work_drive)?;
        let url = self.share_target(path, version)?;
        let (operation, body) = payload(grant);
        // These Graph actions do not promise atomic If-Match semantics.
        // Check immediately before POST and always address the reviewed ID.
        let request = self
            .request(Method::POST, &format!("{url}/{operation}"))?
            .json(&body);
        let response = self.send(operation, request)?;
        added(
            response.status(),
            &response
                .json::<Value>()
                .map_err(reqwest::Error::without_url)?,
            &body,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_bound_to_the_named_drive_item_and_version() -> Result<()> {
        let version = Version {
            id: "123".into(),
            etag: "v1".into(),
        };
        let row = json!({"parentReference":{"driveId":"drive"},"name":"report","id":"123","eTag":"v1","file":{}});
        let check = |value: &Value| check_target(value, "drive", "/dir/report", &version);
        check(&row)?;
        for field in [
            "name",
            "id",
            "eTag",
            "parentReference",
            "deleted",
            "remoteItem",
            "specialFolder",
            "root",
            "package",
        ] {
            let mut changed = row.clone();
            changed[field] = json!("different");
            assert!(check(&changed).is_err(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn revocation_is_limited_to_reviewed_links_and_specific_work_recipients() {
        let mut link = json!({"id":"private-id","roles":["read"],
            "link":{"scope":"users","type":"view","webUrl":"https://tenant.sharepoint.com/:f:/x"},
            "grantedToIdentitiesV2":[{"user":{"email":"jo@example.org"}},{"group":{"displayName":"Staff"}}]});
        let reviewed = permission(&link, true);
        assert!(reviewed.removable);
        assert_eq!(reviewed.recipients, ["jo@example.org"]);
        assert!(
            !serde_json::to_string(&reviewed)
                .unwrap()
                .contains("private-id")
        );
        assert!(permission(&link, false).recipients.is_empty());
        for (field, value) in [
            ("id", json!("..")),
            ("roles", json!(["owner"])),
            ("inheritedFrom", json!({})),
            ("link", Value::Null),
        ] {
            let mut changed = link.clone();
            changed[field] = value;
            assert!(!permission(&changed, true).removable);
        }
        for scope in ["anonymous", "organization"] {
            link["link"]["scope"] = json!(scope);
            let broad = permission(&link, true);
            assert!(broad.removable && broad.recipients.is_empty() && broad != reviewed);
            assert!(
                Removal::DisableLink
                    .confirmation("/example", &broad)
                    .contains("everyone")
            );
        }
    }

    #[test]
    fn personal_direct_access_requires_matching_owner_url_and_identity() {
        let owner = json!({"id":"one","roles":["owner"],"link":{"webUrl":"https://1drv.ms/f/common"},
            "grantedToV2":{"siteUser":{"id":"1","email":"owner@example.org"}},
            "grantedTo":{"user":{"id":"owner","email":"owner@example.org"}}});
        let person = json!({"id":"two","roles":["write"],"link":owner["link"],
            "grantedToV2":{"siteUser":{"id":"2","email":"jo@example.org"}},
            "grantedTo":{"user":{"id":"jo","email":"jo@example.org"}}});
        let rows = [person.clone(), owner.clone()];
        let parsed = permissions(&rows, false);
        let editor = &parsed[0];
        assert_eq!(editor.can_edit, Some(true));
        assert!(editor.link.is_none() && !editor.removable && parsed[1].can_edit.is_none());
        assert!(!serde_json::to_string(editor).unwrap().contains("1drv.ms"));
        assert!(classify(&person, false, editor.owner_url.as_deref()) == *editor);
        assert!(permissions(&rows, true)[0].can_edit.is_none());
        assert!(permissions(&rows[..1], false)[0].can_edit.is_none());
        let mut viewer = person.clone();
        viewer["roles"] = json!(["read"]);
        assert_eq!(
            permissions(&[viewer, owner.clone()], false)[0].can_edit,
            Some(false)
        );
        for (field, value) in [
            ("link", json!({"webUrl":"https://1drv.ms/f/other"})),
            (
                "link",
                json!({"webUrl":"https://1drv.ms/f/common","type":"edit"}),
            ),
            (
                "link",
                json!({"webUrl":"https://1drv.ms/f/common","scope":"anonymous"}),
            ),
            ("grantedToIdentities", json!([{}])),
            ("grantedTo", json!({"user":{"email":"else@example.org"}})),
            ("inheritedFrom", json!({})),
            ("hasPassword", json!(true)),
        ] {
            let mut changed = person.clone();
            changed[field] = value;
            assert!(
                permissions(&[changed, owner.clone()], false)[0]
                    .can_edit
                    .is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn only_identified_individual_roles_are_changeable() {
        let mut row = json!({"id":"p","grantedToV2":{"user":{"id":"u","displayName":"Sam"}},"roles":["read"]});
        assert_eq!(permission(&row, false).can_edit, Some(false));
        row["roles"] = json!(["write"]);
        let p = permission(&row, true);
        assert_eq!(p.can_edit, Some(true));
        assert_eq!(p.associated_identities, ["Sam"]);
        assert!(!p.removable);
        for (field, value) in [
            ("roles", json!(["owner"])),
            ("roles", json!(["write", "read"])),
            ("link", json!({"type":"edit"})),
            ("inheritedFrom", json!({})),
            ("id", Value::Null),
            (
                "grantedToV2",
                json!({"group":{"id":"g","displayName":"Team"}}),
            ),
        ] {
            let mut changed = row.clone();
            changed[field] = value;
            assert!(permission(&changed, false).can_edit.is_none());
        }
        row["grantedToV2"]["user"]["id"] = json!("different");
        assert!(permission(&row, true) != p);
    }

    #[test]
    fn personal_named_permissions_and_password_link_are_separate() {
        let mut row = json!({"id":"link","roles":["write"],"grantedTo":{"user":{"displayName":"Sam"}},
            "hasPassword":true,"link":{"type":"edit","scope":"anonymous","webUrl":"https://1drv.ms/f/example"}});
        let link = permission(&row, false);
        assert!(link.section == Section::Links && link.removable);
        assert_eq!(link.associated_identities, ["Sam"]);
        assert_eq!(link.password_required, Some(true));
        assert_eq!(
            link.description,
            "Anyone with the link · Can edit · Password required"
        );
        row["link"]["scope"] = Value::Null;
        for (role, label) in [("owner", "Owner"), ("write", "Can edit")] {
            row["roles"] = json!([role]);
            let person = permission(&row, false);
            assert!(
                person.section == Section::People && person.link.is_none() && !person.removable
            );
            assert_eq!(person.description, format!("Sam · {label}"));
        }
        row["grantedTo"] = json!({"group":{"displayName":"Team"}});
        assert!(permission(&row, false).section == Section::Groups);
        row["grantedTo"] = Value::Null;
        assert!(permission(&row, false).section == Section::Links);
    }

    #[test]
    fn access_includes_identity_role_inheritance_and_copyable_links_only() {
        let p = permission(
            &json!({"roles":["write"],"grantedToV2":{"user":{"displayName":"Sam","email":"sam@example.org"}},"inheritedFrom":{"id":"123"}}),
            true,
        );
        assert_eq!(
            p.description,
            "Sam <sam@example.org> · Can edit · Inherited"
        );
        assert!(p.link.is_none());
        let p = permission(
            &json!({"link":{"scope":"users","type":"view","webUrl":"https://tenant.sharepoint.com/:f:/x?e=demo"},"grantedToIdentities":[{"user":{"displayName":"Jo"}}]}),
            true,
        );
        assert_eq!(p.description, "Specific people link · Jo · Can view");
        assert!(p.link.is_some());
        for bad in [
            "https://1drv.ms.evil.test/a",
            "http://1drv.ms/a",
            "https://evil@1drv.ms/a",
            "https://example.org/",
            "file:///tmp/link",
        ] {
            assert!(sharing_url(&json!(bad)).is_none());
        }
    }

    #[test]
    fn invitations_require_sign_in_and_keep_inherited_access() -> Result<()> {
        let invite = Grant::Invite {
            emails: vec!["sam+docs@example.org".into()],
            edit: false,
            notify: false,
            message: String::new(),
        };
        invite.validate(false)?;
        let (op, data) = payload(&invite);
        assert_eq!(op, "invite");
        assert_eq!(
            data,
            json!({"recipients":[{"email":"sam+docs@example.org"}],"roles":["read"],"sendInvitation":false,"requireSignIn":true,"retainInheritedPermissions":true})
        );
        let (_, emailed) = payload(&Grant::Invite {
            emails: vec!["test@example.org".into()],
            edit: false,
            notify: true,
            message: "Please review".into(),
        });
        assert_eq!(emailed["message"], "Please review");
        assert_eq!(emailed["sendInvitation"], true);
        let ok = json!({"value":[{"id":"p1"}]});
        assert!(matches!(added(StatusCode::OK, &ok, &data)?, Reply::Invited));
        assert!(matches!(
            added(StatusCode::MULTI_STATUS, &ok, &data)?,
            Reply::Partial
        ));
        assert!(matches!(
            added(StatusCode::OK, &json!({"value":[{"error":{}}]}), &data)?,
            Reply::Partial
        ));
        assert!(
            Grant::Invite {
                emails: vec!["bad@@test".into()],
                edit: true,
                notify: true,
                message: String::new()
            }
            .validate(true)
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn reused_links_must_match_the_reviewed_scope_and_role() -> Result<()> {
        let grant = Grant::Link {
            organization: true,
            edit: true,
        };
        assert!(grant.validate(false).is_err());
        let (op, data) = payload(&grant);
        assert_eq!(op, "createLink");
        assert_eq!(
            data,
            json!({"type":"edit","scope":"organization","retainInheritedPermissions":true})
        );
        let mut body = json!({"link":{"scope":"organization","type":"edit","webUrl":"https://tenant.sharepoint.com/:f:/x"}});
        assert!(matches!(
            added(StatusCode::OK, &body, &data)?,
            Reply::Link { created: false, .. }
        ));
        assert!(matches!(
            added(StatusCode::CREATED, &body, &data)?,
            Reply::Link { created: true, .. }
        ));
        body["link"]["scope"] = json!("anonymous");
        assert!(added(StatusCode::OK, &body, &data).is_err());
        let public = Grant::Link {
            organization: false,
            edit: false,
        };
        assert!(
            public
                .confirmation("/folder", true)
                .contains("without signing in")
        );
        assert!(added(StatusCode::OK, &body, &payload(&public).1).is_err());
        Ok(())
    }
}
