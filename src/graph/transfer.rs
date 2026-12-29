//! Graph can return a signed link, a Graph URL, or a SharePoint URL that
//! requires a separate Entra access token. Never forward tokens on redirects.
use super::{
    Auth, Graph, Response, boottime, graph_url, renew_token, send_checked, target::sharepoint_host,
};
use anyhow::{Context, Result, ensure};
use reqwest::{Method, blocking::RequestBuilder};
use serde_json::Value;
use std::time::Duration;
use url::Url;

pub(super) struct SharePoint {
    host: String,
    token: Option<(Duration, u64, String)>,
}

impl SharePoint {
    pub(super) fn from_drive(drive: &Value) -> Option<Self> {
        let url = Url::parse(drive["webUrl"].as_str()?).ok()?;
        Some(Self {
            host: sharepoint_host(&url)?.into(),
            token: None,
        })
    }
}

#[derive(Debug, PartialEq)]
enum Audience {
    Anonymous,
    Graph,
    SharePoint,
}

fn audience(url: &Url, sharepoint: Option<&SharePoint>) -> Result<Audience> {
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "Invalid Microsoft file transfer URL"
    );
    if url.query_pairs().any(|(name, _)| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "tempauth" | "access_token" | "sig" | "authkey"
        )
    }) {
        return Ok(Audience::Anonymous);
    }
    if graph_url(url.as_str()) {
        return Ok(Audience::Graph);
    }
    if let Some(sharepoint) = sharepoint
        && sharepoint_host(url) == Some(&sharepoint.host)
    {
        return Ok(Audience::SharePoint);
    }
    // Other hosts (e.g. OneDrive Personal CDNs) only get the link itself.
    Ok(Audience::Anonymous)
}

impl Graph {
    pub(super) fn transfer(
        &self,
        operation: &'static str,
        method: Method,
        raw: &str,
        prepare: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<Response> {
        self.transfer_checked(operation, method, raw, prepare, || Ok(()))
    }

    pub(super) fn transfer_checked(
        &self,
        operation: &'static str,
        method: Method,
        raw: &str,
        prepare: impl FnOnce(RequestBuilder) -> RequestBuilder,
        before_replay: impl Fn() -> Result<()>,
    ) -> Result<Response> {
        let url = Url::parse(raw).context("Invalid Microsoft file transfer URL")?;
        let target = audience(&url, self.sharepoint.lock().as_ref())?;
        let request = prepare(self.http.request(method, url));
        match target {
            Audience::Anonymous => send_checked(
                Some(&self.health.network),
                operation,
                request,
                |r, _| Ok((r, None)),
                before_replay,
            ),
            Audience::Graph => self.send_checked(operation, request, before_replay),
            Audience::SharePoint => self.health.sharepoint.track(|| {
                send_checked(
                    Some(&self.health.network),
                    operation,
                    request,
                    |r, rejected| self.authorize_sharepoint(operation, r, rejected),
                    before_replay,
                )
            }),
        }
    }

    fn authorize_sharepoint(
        &self,
        operation: &str,
        request: RequestBuilder,
        rejected: Option<Duration>,
    ) -> Result<(RequestBuilder, Option<Duration>)> {
        let mut sp = self.sharepoint.lock();
        let sp = sp.as_mut().context("Missing SharePoint host")?;
        if sp.token.as_ref().is_none_or(|(issued, lifetime, _)| {
            renew_token(*issued, *lifetime, rejected, boottime())
        }) {
            let mut auth = self.auth.lock();
            ensure!(
                !self.health.network.disconnected(),
                super::error(libc::ENETDOWN)
            );
            // Only use the previously consented resource from drive metadata.
            let tokens = auth.health.network.renew(|| Auth::refresh(
                &self.http,
                &auth.client_id,
                &auth.authority,
                &format!("https://{}/.default", sp.host),
                auth.refresh_token()?,
            )).inspect_err(|e| self.renewal_failed(operation, e))
                .context("Cannot authorize file transfers. Check delegated SharePoint Online permissions and consent")?;
            auth.tokens.refresh_token = tokens.refresh_token;
            auth.save()?;
            sp.token = Some((boottime(), tokens.expires_in, tokens.access_token));
        }
        let (issued, _, token) = sp.token.as_ref().unwrap();
        Ok((request.bearer_auth(token), Some(*issued)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_only_go_to_their_own_origin_and_never_on_signed_links() -> Result<()> {
        let sp = SharePoint::from_drive(&serde_json::json!({
            "webUrl": "https://work.sharepoint.com/sites/team/Documents"
        }))
        .unwrap();
        let classify = |raw: &str| audience(&Url::parse(raw).unwrap(), Some(&sp));
        assert_eq!(
            classify("https://work.sharepoint.com/upload")?,
            Audience::SharePoint
        );
        assert_eq!(
            classify("https://graph.microsoft.com/v1.0/content")?,
            Audience::Graph
        );
        for raw in [
            "https://work.sharepoint.com/download?tempAuth=secret",
            "https://graph.microsoft.com/v1.0/download?sig=secret",
            "https://work.sharepoint.com.evil.example/file",
            "https://work.sharepoint.com:8443/file",
            "https://another.sharepoint.com/file",
            "https://graph.microsoft.com.example/v1.0/content",
            "https://example.1drv.com/file",
        ] {
            assert_eq!(classify(raw)?, Audience::Anonymous);
        }
        assert!(classify("https://user@work.sharepoint.com/file").is_err());
        assert!(classify("http://work.sharepoint.com/file").is_err());
        Ok(())
    }
}
