//! Optional system-browser sign-in for a public desktop client (RFC 8252).
//! Only the authorization URL leaves the setup helper. The listener and
//! verifier live for one request and disappear if the wizard cancels it.
use super::{Client, Tokens, Url, auth_response};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::event::{PollFd, PollFlags, poll};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Cannot start secure browser sign-in"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn login(
    http: &Client,
    authority: &str,
    client_id: &str,
    scope: &str,
    open: impl FnOnce(&str) -> Result<()>,
) -> Result<Tokens> {
    let state = random()?;
    let verifier = random()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    // Entra matches the registered http://localhost independently of the
    // selected port. Bind before launching the browser, never on a LAN address.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("Cannot listen on localhost. Clear browser sign-in to use a device code.")?;
    let host = format!("localhost:{}", listener.local_addr()?.port());
    let redirect = format!("http://{host}");
    let url = Url::parse_with_params(
        &format!("{authority}/authorize"),
        [
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("response_mode", "query"),
            ("scope", scope),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("prompt", "select_account"),
        ],
    )?;
    open(url.as_str())?;
    let code = wait(listener, &host, &state, Duration::from_secs(300))?;
    let response = http
        .post(format!("{authority}/token"))
        .form(&[
            ("client_id", client_id),
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
        ])
        .send()?;
    serde_json::from_value(auth_response(response, "browser sign-in", false)?)
        .map_err(|_| anyhow::anyhow!("Microsoft returned an invalid browser sign-in response"))
}

enum Callback {
    Code(String),
    Denied,
}

// Ignore speculative browser connections, unrelated requests and stale
// tabs. Even an OAuth error must match this request's state.
fn callback(request: &httparse::Request<'_, '_>, host: &str, state: &str) -> Option<Callback> {
    let mut hosts = request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    if request.method != Some("GET")
        || hosts.next()?.value != host.as_bytes()
        || hosts.next().is_some()
    {
        return None;
    }
    let query = request.path?.strip_prefix("/?")?;
    let mut matched = false;
    let mut result = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "state" if !matched && value == state => matched = true,
            "code" if result.is_none() && !value.is_empty() => {
                result = Some(Callback::Code(value.into_owned()))
            }
            "error" if result.is_none() => result = Some(Callback::Denied),
            "state" | "code" | "error" => return None,
            _ => {}
        }
    }
    if matched { result } else { None }
}

fn receive(stream: &mut TcpStream, host: &str, state: &str, deadline: Instant) -> Option<Callback> {
    let mut buffer = [0; 16384];
    let mut len = 0;
    let deadline = deadline.min(Instant::now() + Duration::from_secs(2));
    while len < buffer.len() {
        stream
            .set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?))
            .ok()?;
        let n = stream.read(&mut buffer[len..]).ok()?;
        if n == 0 {
            return None;
        }
        len += n;
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut headers);
        if request.parse(&buffer[..len]).ok()?.is_complete() {
            return callback(&request, host, state);
        }
    }
    None
}

fn wait(listener: TcpListener, host: &str, state: &str, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    listener.set_nonblocking(true)?;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let mut fds = [PollFd::new(&listener, PollFlags::IN)];
        match poll(&mut fds, Some(&remaining.try_into()?)) {
            Ok(0) => break,
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let mut stream = match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => stream,
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let reply = receive(&mut stream, host, state, deadline);
        let (status, text) = match reply {
            Some(Callback::Code(_)) => (
                "200 OK",
                "Return to OneDrive Activity to finish signing in. You can close this tab.",
            ),
            Some(Callback::Denied) => (
                "200 OK",
                "Sign-in was not completed. Return to OneDrive Activity to try again.",
            ),
            None => ("400 Bad Request", "This sign-in request is not valid."),
        };
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
        match reply {
            Some(Callback::Code(code)) => return Ok(code),
            Some(Callback::Denied) => {
                bail!("Microsoft did not complete browser sign-in. Try again or use a device code.")
            }
            None => {}
        }
    }
    bail!("Browser sign-in timed out. Try again or use a device code.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader},
    };

    #[test]
    fn local_exchange_binds_the_code_to_the_original_challenge() -> Result<()> {
        let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let authority = format!("http://{}/common/oauth2/v2.0", endpoint.local_addr()?);
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let (tx, rx) = std::sync::mpsc::channel();
        let login = std::thread::spawn(move || {
            login(
                &http,
                &authority,
                "app",
                "Files.Read offline_access",
                |url| {
                    tx.send(Url::parse(url)?)?;
                    Ok(())
                },
            )
        });
        let url = rx.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(url.path(), "/common/oauth2/v2.0/authorize");
        let args: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(args["scope"], "Files.Read offline_access");
        assert_eq!(args["client_id"], "app");
        assert_eq!(args["code_challenge_method"], "S256");
        assert_eq!(args["state"].len(), 43);
        assert!(!args.contains_key("code_verifier"));
        let host = args["redirect_uri"].strip_prefix("http://").unwrap();
        let port = host.strip_prefix("localhost:").unwrap().parse::<u16>()?;
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            stream,
            "GET /?code=test%2Bcode&state={}&session_state=extra HTTP/1.1\r\nHost: {host}\r\n\r\n",
            args["state"]
        )?;
        let mut page = String::new();
        stream.read_to_string(&mut page)?;
        assert!(page.starts_with("HTTP/1.1 200"));
        assert!(page.contains("no-store") && !page.contains("test"));

        let mut fds = [PollFd::new(&endpoint, PollFlags::IN)];
        assert_eq!(
            poll(&mut fds, Some(&Duration::from_secs(5).try_into()?))?,
            1
        );
        let (mut token, _) = endpoint.accept()?;
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        token.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(&token);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head)? > 0);
        }
        assert!(head.starts_with("POST /common/oauth2/v2.0/token "));
        let length = head
            .to_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()?;
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let form: HashMap<_, _> = url::form_urlencoded::parse(&body).collect();
        assert_eq!(form["client_id"], "app");
        assert_eq!(form["code"], "test+code");
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["redirect_uri"], args["redirect_uri"]);
        assert!(!form.contains_key("client_secret"));
        let verifier = &form["code_verifier"];
        assert_eq!(verifier.len(), 43);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            args["code_challenge"]
        );
        let json = r#"{"access_token":"access","refresh_token":"refresh","expires_in":3600}"#;
        write!(
            token,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        )?;
        let tokens = login.join().unwrap()?;
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh"));
        Ok(())
    }

    #[test]
    fn reject_unrelated_or_ambiguous_requests_and_expire() -> Result<()> {
        for request in [
            "POST /?code=a&state=s HTTP/1.1\r\nHost: localhost:42",
            "GET /?code=a&state=s HTTP/1.1\r\nHost: example.org",
            "GET /?code=a&state=s HTTP/1.1\r\nHost: localhost:42\r\nHost: other",
            "GET /other?code=a&state=s HTTP/1.1\r\nHost: localhost:42",
            "GET /?code=a HTTP/1.1\r\nHost: localhost:42",
            "GET /?state=s&code= HTTP/1.1\r\nHost: localhost:42",
            "GET /?code=a&state=s&state=s HTTP/1.1\r\nHost: localhost:42",
            "GET /?code=a&state=s&code=b HTTP/1.1\r\nHost: localhost:42",
            "GET /?code=a&state=s&error=x HTTP/1.1\r\nHost: localhost:42",
            "GET /?error=x&state=old HTTP/1.1\r\nHost: localhost:42",
        ] {
            let bytes = format!("{request}\r\n\r\n");
            let mut headers = [httparse::EMPTY_HEADER; 8];
            let mut parsed = httparse::Request::new(&mut headers);
            assert!(parsed.parse(bytes.as_bytes())?.is_complete());
            assert!(callback(&parsed, "localhost:42", "s").is_none());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        assert!(
            wait(listener, "unused", "unused", Duration::from_millis(10))
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        assert!(TcpStream::connect(addr).is_err());
        Ok(())
    }
}
