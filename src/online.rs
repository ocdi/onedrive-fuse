//! Browser links are separate from Graph API endpoints and signed download URLs.
//! Check both the Graph response and the private cache before opening a link.
pub const PERSONAL_LOGIN: &str = "https://www.microsoft.com/link";

// The verification page belongs to the specific device-code challenge.
// Never open arbitrary response URLs or put the user's code in the browser URL.
pub fn device_login_url(value: &str) -> Option<&'static str> {
    match value.strip_suffix('/').unwrap_or(value) {
        PERSONAL_LOGIN | "https://microsoft.com/link" => Some(PERSONAL_LOGIN),
        "https://microsoft.com/devicelogin" | "https://www.microsoft.com/devicelogin" => {
            Some("https://microsoft.com/devicelogin")
        }
        "https://login.microsoft.com/device" => Some("https://login.microsoft.com/device"),
        _ => None,
    }
}

pub fn browser_url(value: &str) -> bool {
    if value.len() > 8192
        || value.contains(['\\', '#'])
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let host = location.split('/').next().unwrap_or_default();
    let sharepoint = host.strip_suffix(".sharepoint.com").is_some_and(|tenant| {
        !tenant.is_empty()
            && tenant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    if !sharepoint && host != "onedrive.live.com" {
        return false;
    }
    // Personal links often use cid and id instead of a folder path. Never
    // retain arbitrary query parameters such as authkey, sig or access_token.
    query.is_empty()
        || query.split('&').all(|part| {
            part.split_once('=').is_some_and(|(key, value)| {
                if sharepoint
                    && location
                        .to_ascii_lowercase()
                        .ends_with("/_layouts/15/doc.aspx")
                {
                    match key.to_ascii_lowercase().as_str() {
                        "sourcedoc" | "file" => return !value.is_empty(),
                        "action" => return matches!(value, "default" | "view" | "edit"),
                        "mobileredirect" => return matches!(value, "true" | "false"),
                        _ => {}
                    }
                }
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "cid" | "id" | "resid" | "rootfolder" | "viewid"
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_pages_are_exact_https_destinations_without_parameters() {
        for url in [
            PERSONAL_LOGIN,
            "https://microsoft.com/devicelogin",
            "https://login.microsoft.com/device",
        ] {
            assert_eq!(device_login_url(url), Some(url));
            assert!(!browser_url(url));
        }
        assert_eq!(
            device_login_url("https://microsoft.com/link/"),
            Some(PERSONAL_LOGIN)
        );
        for url in [
            "http://www.microsoft.com/link",
            "https://www.microsoft.com.evil.example/link",
            "https://www.microsoft.com@evil.example/link",
            "https://www.microsoft.com/link?otc=secret",
            "https://microsoft.com/devicelogin#secret",
            "https://www.microsoft.com/link/other",
            "file:///tmp/link",
        ] {
            assert_eq!(device_login_url(url), None);
        }
    }

    #[test]
    fn accepts_only_microsoft_browser_links_without_transfer_credentials() {
        for url in [
            "https://onedrive.live.com/?cid=abc&id=abc%2112",
            "https://contoso-my.sharepoint.com/personal/kai/Documents",
            "https://contoso.sharepoint.com/sites/Team/Shared%20Documents",
            "https://team.sharepoint.com/sites/Team/_layouts/15/Doc.aspx?sourcedoc=%7Babc%7D&file=Report.docx&action=default&mobileredirect=true",
        ] {
            assert!(browser_url(url));
        }
        for url in [
            "file:///tmp/notes",
            "http://onedrive.live.com/",
            "https://onedrive.live.com.example.org/",
            "https://user@work.sharepoint.com/",
            "https://example.org\\@work.sharepoint.com/",
            "https://graph.microsoft.com/v1.0/me/drive",
            "https://work.sharepoint.com/files?tempauth=private",
            "https://team.sharepoint.com/_layouts/15/Doc.aspx?file=a&sig=private",
            "https://onedrive.live.com/?id=1&authKey=private",
            "https://onedrive.live.com/#access_token=private",
        ] {
            assert!(!browser_url(url));
        }
    }
}
