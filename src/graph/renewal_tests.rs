//! Exercise the real token exchange and HTTP retry loop using only loopback.
use super::*;
use rustix::event::{PollFd, PollFlags, poll};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

const RENEWED: &str = r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#;

fn setup() -> Result<(TcpListener, Client, Mutex<Auth>)> {
    let server = TcpListener::bind("127.0.0.1:0")?;
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let auth = Auth {
        health: Arc::default(),
        client_id: "app".into(),
        authority: format!("http://{}", server.local_addr()?),
        credential: None,
        scope: "Files.ReadWrite offline_access",
        tokens: Tokens {
            access_token: "old".into(),
            refresh_token: Some("original".into()),
            expires_in: 3600,
        },
        issued: boottime(),
    };
    Ok((server, http, Mutex::new(auth)))
}

fn receive(server: &TcpListener, method_path: &str, token: Option<&str>) -> Result<TcpStream> {
    let mut fds = [PollFd::new(server, PollFlags::IN)];
    ensure!(
        poll(&mut fds, Some(&Duration::from_secs(5).try_into()?))? == 1,
        "No request"
    );
    let (stream, _) = server.accept()?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        ensure!(reader.read_line(&mut head)? != 0, "Incomplete request");
    }
    assert!(head.starts_with(&format!("{method_path} HTTP/")));
    let headers = head.to_ascii_lowercase();
    let bearer: Vec<_> = headers
        .lines()
        .filter_map(|l| l.strip_prefix("authorization: "))
        .collect();
    assert_eq!(
        bearer,
        token
            .map(|t| format!("bearer {t}"))
            .into_iter()
            .collect::<Vec<_>>()
    );
    let len = headers
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .unwrap_or("0")
        .parse()?;
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    if method_path == "POST /token" {
        let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&body).collect();
        assert_eq!(form["refresh_token"], "original");
        assert_eq!(form["scope"], "Files.ReadWrite offline_access");
    } else if method_path.starts_with("PATCH") {
        assert!(headers.contains("\r\nif-match: version\r\n"));
        assert_eq!(body, b"payload");
    } else if method_path == "DELETE /empty" {
        assert_eq!(headers.matches("if-match:").count(), 1);
        assert!(headers.contains("\r\nif-match: \"c:contents,1\"\r\n"));
    }
    Ok(stream)
}

#[test]
fn empty_delete_conditions_on_contents_and_stops_on_a_late_arrival() -> Result<()> {
    let (server, http, auth) = setup()?;
    let version = Version {
        id: "folder".into(),
        etag: "unchanged".into(),
    };
    let row = json!({"id":"folder","eTag":"unchanged","cTag":"\"c:contents,1\"",
        "folder":{"childCount":0},"size":0,"lastModifiedDateTime":"2026-01-01T00:00:00Z"});
    for status in [204, 412] {
        let delete = empty_delete(
            http.delete(format!("http://{}/empty", server.local_addr()?)),
            &row,
            &json!({"value":[]}),
            &version,
        )?;
        std::thread::scope(|s| -> Result<()> {
            let response = s.spawn(|| {
                send("recycle_folder", delete, |r, t| {
                    auth.lock().authorize(&http, r, t)
                })
            });
            reply(receive(&server, "DELETE /empty", Some("old"))?, status, "")?;
            let result = response.join().unwrap();
            if status == 204 {
                assert_eq!(result?.status(), StatusCode::NO_CONTENT);
            } else {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<io::Error>()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::ESTALE)
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn reply(mut stream: TcpStream, code: u16, body: &str) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 {code} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

#[test]
fn suspend_counts_toward_expiry_and_first_request_renews() -> Result<()> {
    let issued = Duration::from_secs(800);
    let due = |age| renew_token(issued, 3600, None, issued + Duration::from_secs(age));
    assert!(!due(3509));
    assert!(due(3510));
    assert!(due(45 * 60 + 12 * 3600));
    let (server, http, mut auth) = setup()?;
    auth.get_mut().tokens.expires_in = 90;
    let request = http.get(format!("http://{}/delta", server.local_addr()?));
    std::thread::scope(|s| -> Result<()> {
        let result = s.spawn(|| send("delta", request, |r, t| auth.lock().authorize(&http, r, t)));
        reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
        reply(receive(&server, "GET /delta", Some("new"))?, 200, "{}")?;
        result.join().unwrap()?;
        assert_eq!(auth.lock().tokens.refresh_token.as_deref(), Some("rotated"));
        Ok(())
    })
}

#[test]
fn concurrent_unauthorized_responses_renew_once_and_preserve_preconditions() -> Result<()> {
    let (server, http, auth) = setup()?;
    let url = format!("http://{}/item", server.local_addr()?);
    std::thread::scope(|s| -> Result<()> {
        let run = || {
            let request = http
                .patch(&url)
                .header("If-Match", "version")
                .body("payload");
            send("rename", request, |r, t| auth.lock().authorize(&http, r, t))
        };
        let a = s.spawn(run);
        let b = s.spawn(run);
        let first = receive(&server, "PATCH /item", Some("old"))?;
        let second = receive(&server, "PATCH /item", Some("old"))?;
        reply(first, 401, "")?;
        reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
        reply(receive(&server, "PATCH /item", Some("new"))?, 200, "")?;
        reply(second, 401, "")?;
        reply(receive(&server, "PATCH /item", Some("new"))?, 200, "")?;
        a.join().unwrap()?;
        b.join().unwrap()?;
        Ok(())
    })
}

#[test]
fn second_unauthorized_forbidden_and_anonymous_denials_stop() -> Result<()> {
    for (status, anonymous) in [(401, false), (403, false), (401, true)] {
        let (server, http, auth) = setup()?;
        let request = http.get(format!("http://{}/file", server.local_addr()?));
        std::thread::scope(|s| -> Result<()> {
            let result = s.spawn(|| {
                send("download", request, |r, t| {
                    if anonymous {
                        Ok((r, None))
                    } else {
                        auth.lock().authorize(&http, r, t)
                    }
                })
            });
            reply(
                receive(&server, "GET /file", (!anonymous).then_some("old"))?,
                status,
                "",
            )?;
            if !anonymous && status == 401 {
                reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
                reply(receive(&server, "GET /file", Some("new"))?, 401, "")?;
            }
            let e = result.join().unwrap().unwrap_err();
            assert_eq!(
                e.downcast_ref::<Issue>(),
                (!anonymous && status == 401).then_some(&Issue::SignIn)
            );
            assert_eq!(
                e.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(libc::EACCES)
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn refresh_reports_a_safe_reason_and_recovers_only_on_authenticated_success() -> Result<()> {
    let health = AuthHealth::default();
    for (code, reason, issue) in [
        (400, "invalid_grant", Issue::SignIn),
        (400, "temporarily_unavailable", Issue::Temporary),
        (503, "temporarily_unavailable", Issue::Temporary),
    ] {
        let (server, http, mut auth) = setup()?;
        auth.get_mut().tokens.expires_in = 1;
        let url = format!("http://{}/delta", server.local_addr()?);
        let poll = || {
            health.track(|| {
                send("delta", http.get(&url), |r, t| {
                    auth.lock().authorize(&http, r, t)
                })
            })
        };
        std::thread::scope(|s| -> Result<()> {
            let failed = s.spawn(poll);
            let body = format!(r#"{{"error":"{reason}","error_description":"private details"}}"#);
            reply(receive(&server, "POST /token", None)?, code, &body)?;
            let error = failed.join().unwrap().unwrap_err();
            assert!(!format!("{error:#}").contains("private details"));
            assert_eq!(health.issue(), Some(issue));
            assert!(health.track::<()>(|| bail!("unrelated error")).is_err());
            assert_eq!(health.issue(), Some(issue));
            let next = s.spawn(poll);
            reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
            reply(receive(&server, "GET /delta", Some("new"))?, 200, "{}")?;
            next.join().unwrap()?;
            assert_eq!(health.issue(), None);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn delayed_success_does_not_hide_a_newer_auth_failure() -> Result<()> {
    let health = AuthHealth::default();
    health.track(|| {
        let failed = health.track::<()>(|| Err(anyhow::anyhow!("failed").context(Issue::SignIn)));
        assert!(failed.is_err());
        Ok(())
    })?;
    assert_eq!(health.issue(), Some(Issue::SignIn));
    Ok(())
}

#[test]
fn graph_success_cannot_clear_sharepoint_or_keyring_failures() -> Result<()> {
    let health = SessionHealth::default();
    assert!(health.saved(Err(anyhow::anyhow!("locked"))).is_err());
    health.graph.track(|| Ok(()))?;
    assert_eq!(health.issue(), Some(Issue::Keyring));
    let failure = health
        .sharepoint
        .track::<()>(|| Err(anyhow::anyhow!("401").context(Issue::SignIn)));
    assert!(failure.is_err());
    health.graph.track(|| Ok(()))?;
    assert_eq!(health.issue(), Some(Issue::SignIn));
    health.sharepoint.track(|| Ok(()))?;
    assert_eq!(health.issue(), Some(Issue::Keyring));
    health.saved(Ok(()))?;
    assert_eq!(health.issue(), None);
    Ok(())
}
