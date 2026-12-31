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
    // The upload caller can hold filesystem locks. Never wait for a DELETE,
    // refresh credentials, or change mount health for optional cleanup.
    pub(super) fn cancel_upload_session(&self, raw: &str) -> Result<std::thread::JoinHandle<()>> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                ACTIVE.fetch_sub(1, Relaxed);
            }
        }
        let url = Url::parse(raw)?;
        let sp = self.sharepoint.try_lock().context("Transfer host busy")?;
        let target = audience(&url, sp.as_ref())?;
        let request = self.http.delete(url).timeout(Duration::from_secs(5));
        let request = match target {
            Audience::Anonymous => request,
            Audience::Graph => {
                let auth = self.auth.try_lock().context("Token busy")?;
                ensure!(
                    !renew_token(auth.issued, auth.tokens.expires_in, None, boottime()),
                    "Token expiring"
                );
                request.bearer_auth(&auth.tokens.access_token)
            }
            Audience::SharePoint => {
                let (issued, lifetime, token) = sp
                    .as_ref()
                    .and_then(|s| s.token.as_ref())
                    .context("No cached token")?;
                ensure!(
                    !renew_token(*issued, *lifetime, None, boottime()),
                    "Token expiring"
                );
                request.bearer_auth(token)
            }
        };
        drop(sp);
        #[cfg(test)]
        let request = super::renewal_tests::route(request)?;
        ACTIVE
            .fetch_update(Relaxed, Relaxed, |n| (n < 8).then_some(n + 1))
            .map_err(|_| anyhow::anyhow!("Cleanup busy"))?;
        let slot = Slot;
        Ok(std::thread::Builder::new()
            .name("cancel-upload".into())
            .spawn(move || {
                let _slot = slot;
                match request.send() {
                    Ok(response) => event!(
                        "graph operation=cancel_upload_session http={}",
                        response.status().as_u16()
                    ),
                    Err(_) => event!("graph operation=cancel_upload_session transport_error"),
                }
            })?)
    }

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
