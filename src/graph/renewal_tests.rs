//! Exercise the real token exchange and HTTP retry loop using only loopback.
use super::*;
use rustix::event::{PollFd, PollFlags, poll};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

mod shared_reads;
mod upload_recovery;

const RENEWED: &str = r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#;

// Redirect only fixture requests, after URL validation and authorization.
thread_local! {
    pub(crate) static LOOPBACK: std::cell::Cell<Option<std::net::SocketAddr>> = const { std::cell::Cell::new(None) };
}

pub(super) fn route(builder: RequestBuilder) -> Result<RequestBuilder> {
    let Some(addr) = LOOPBACK.get() else {
        return Ok(builder);
    };
    let (client, request) = builder.build_split();
    let mut request = request?;
    let url = request.url_mut();
    *url = Url::parse(&format!("http://{addr}{}", url.path()))?;
    Ok(RequestBuilder::from_parts(client, request))
}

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
        suspended: Duration::ZERO,
    };
    Ok((server, http, Mutex::new(auth)))
}

fn receive(server: &TcpListener, method_path: &str, token: Option<&str>) -> Result<TcpStream> {
    Ok(read_request(server, method_path, token)?.0)
}

fn read_request(
    server: &TcpListener,
    method_path: &str,
    token: Option<&str>,
) -> Result<(TcpStream, String, Vec<u8>)> {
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
    } else if method_path == "PATCH /item" {
        assert!(headers.contains("\r\nif-match: version\r\n"));
        assert_eq!(body, b"payload");
    } else if method_path == "DELETE /empty" {
        assert_eq!(headers.matches("if-match:").count(), 1);
        assert!(headers.contains("\r\nif-match: \"c:contents,1\"\r\n"));
    }
    Ok((stream, headers, body))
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
            false,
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

fn upload_fixture() -> Result<(TcpListener, Graph, Value)> {
    let (server, http, auth) = setup()?;
    let base = format!("{GRAPH}/drives/test");
    let health = auth.lock().health.clone();
    let graph = Graph {
        http,
        auth: Arc::new(auth),
        health,
        sharepoint: Arc::default(),
        shared_writes: false,
        link_root: None,
        owner: None,
        drive_id: "test".into(),
        work_drive: false,
        personal_drive: true,
        recycle_empty_folders_without_ctag: false,
        library_user: None,
        drive_web_url: None,
        recycle_bin: None,
        folder_web_url: None,
        root: format!("{base}/root"),
        base,
        sessions: None,
        memory_sessions: Default::default(),
        thumbnail_links: Default::default(),
        no_read_batch: AtomicBool::new(false),
        move_parents: Default::default(),
        quota: Mutex::new((Instant::now(), None)),
    };
    let row = json!({"id":"abc","eTag":"original","size":3,"file":{},
            "lastModifiedDateTime":"2026-01-01T00:00:00Z"});
    Ok((server, graph, row))
}

#[test]
fn empty_folder_retries_only_missing_personal_tags_and_rechecks_contents() -> Result<()> {
    for (case, expected) in [
        ("recovered", None),
        ("missing", Some(libc::EOPNOTSUPP)),
        ("malformed", Some(libc::EOPNOTSUPP)),
        ("business", Some(libc::EOPNOTSUPP)),
        ("moved", Some(libc::ESTALE)),
        ("changed", Some(libc::ESTALE)),
        ("child", Some(libc::ENOTEMPTY)),
        ("late", Some(libc::ESTALE)),
        ("fallback", None),
        ("fallback_malformed", None),
        ("fallback_child", Some(libc::ENOTEMPTY)),
        ("fallback_changed", Some(libc::ESTALE)),
        ("fallback_bad_etag", Some(libc::EOPNOTSUPP)),
        ("fallback_special", Some(libc::EOPNOTSUPP)),
    ] {
        let (server, mut graph, _) = upload_fixture()?;
        graph.work_drive = case == "business";
        graph.personal_drive = !graph.work_drive;
        if case.starts_with("fallback") || matches!(case, "business" | "recovered" | "late") {
            graph.allow_recycling_empty_folders_without_ctag();
        }
        let addr = server.local_addr()?;
        let mut row = json!({"id":"abc","name":"Docs","eTag":"current","size":0,
            "parentReference":{"driveId":"test","id":"parent"},
            "folder":{"childCount":0},"lastModifiedDateTime":"2026-01-01T00:00:00Z"});
        if matches!(case, "malformed" | "fallback_malformed") {
            row["cTag"] = json!("*");
        }
        if case == "fallback_bad_etag" {
            row["eTag"] = json!("*");
        }
        if case == "fallback_special" {
            row["specialFolder"] = json!({"name":"documents"});
        }
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(move || {
                LOOPBACK.set(Some(addr));
                graph.remove_dir(
                    "/Docs",
                    &Version {
                        id: "abc".into(),
                        etag: "original".into(),
                    },
                )
            });
            let get = |path, body: &Value| {
                reply(receive(&server, path, Some("old"))?, 200, &body.to_string())
            };
            get("GET /v1.0/drives/test/root:/Docs", &row)?;
            if !matches!(case, "malformed" | "fallback_malformed" | "business") {
                if matches!(case, "recovered" | "moved" | "changed" | "child" | "late") {
                    row["cTag"] = json!("\"c:contents,1\"");
                }
                match case {
                    "moved" => row["parentReference"]["id"] = json!("elsewhere"),
                    "changed" => row["eTag"] = json!("changed"),
                    _ => {}
                }
                get("GET /v1.0/drives/test/items/abc", &row)?;
            }
            if !matches!(case, "moved" | "changed") {
                let children = if matches!(case, "child" | "fallback_child") {
                    json!([{"id":"new"}])
                } else {
                    json!([])
                };
                get(
                    "GET /v1.0/drives/test/items/abc/children",
                    &json!({"value":children}),
                )?;
            }
            if matches!(
                case,
                "recovered" | "late" | "fallback" | "fallback_malformed" | "fallback_changed"
            ) {
                let (stream, headers, _) =
                    read_request(&server, "DELETE /v1.0/drives/test/items/abc", Some("old"))?;
                let tag = if case.starts_with("fallback") {
                    "current"
                } else {
                    "\"c:contents,1\""
                };
                assert_eq!(headers.matches("\r\nif-match:").count(), 1);
                assert!(headers.contains(&format!("\r\nif-match: {tag}\r\n")));
                reply(
                    stream,
                    if matches!(case, "late" | "fallback_changed") {
                        412
                    } else {
                        204
                    },
                    "",
                )?;
            }
            let result = worker.join().unwrap();
            if let Some(errno) = expected {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<io::Error>()
                        .unwrap()
                        .raw_os_error(),
                    Some(errno),
                    "{case}"
                );
            } else {
                result?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn folder_rename_conditions_on_current_version_of_same_folder() -> Result<()> {
    for change in [
        "children",
        "late",
        "replacement",
        "case",
        "shortcut",
        "deleted",
        "file",
        "wildcard",
    ] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row.as_object_mut().unwrap().remove("file");
        row["folder"] = json!({});
        row["name"] = json!("Docs");
        row["eTag"] = json!("current");
        match change {
            "replacement" => row["id"] = json!("other"),
            "case" => row["name"] = json!("docs"),
            "shortcut" => row["remoteItem"] = json!({}),
            "deleted" => row["deleted"] = json!({}),
            "file" => {
                row["folder"] = Value::Null;
                row["file"] = json!({});
            }
            "wildcard" => row["eTag"] = json!("*"),
            _ => {}
        }
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(move || {
                LOOPBACK.set(Some(addr));
                let old = Version {
                    id: "abc".into(),
                    etag: "original".into(),
                };
                graph.rename_folder("/Docs", "/Moved", &old)
            });
            reply(
                receive(&server, "GET /v1.0/drives/test/root:/Docs", Some("old"))?,
                200,
                &row.to_string(),
            )?;
            if matches!(change, "children" | "late") {
                let (patch, headers, body) =
                    read_request(&server, "PATCH /v1.0/drives/test/items/abc", Some("old"))?;
                assert!(headers.contains("\r\nif-match: current\r\n"));
                assert_eq!(
                    serde_json::from_slice::<Value>(&body)?,
                    json!({"name":"Moved","@microsoft.graph.conflictBehavior":"fail"})
                );
                if change == "late" {
                    reply(patch, 412, "{}")?;
                } else {
                    row["name"] = json!("Moved");
                    row["eTag"] = json!("moved");
                    reply(patch, 200, &row.to_string())?;
                }
            }
            let result = worker.join().unwrap();
            if change == "children" {
                assert_eq!(result?.version.unwrap().etag, "moved");
            } else {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error),
                    Some(libc::ESTALE),
                    "{change}"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn diagnostic_timeout_reports_outage_without_losing_retry_after() -> Result<()> {
    for stalled in [false, true] {
        let (server, graph, _) = upload_fixture()?;
        graph.health.network.enable_for_test();
        let url = format!("http://{}/children", server.local_addr()?);
        std::thread::scope(|scope| -> Result<()> {
            let work = scope.spawn(|| {
                graph.send(
                    "list_children",
                    graph.http.get(url).timeout(Duration::from_millis(500)),
                )
            });
            let mut stream = receive(&server, "GET /children", Some("old"))?;
            // A complete but malformed JSON body must not trigger an outage.
            let length = if stalled { 4 } else { 1 };
            write!(
                stream,
                "HTTP/1.1 503 Busy\r\nRetry-After: 90\r\nContent-Length: {length}\r\n\r\n{{"
            )?;
            let err = work.join().unwrap().unwrap_err();
            assert_eq!(
                err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
                Duration::from_secs(90)
            );
            assert_eq!(graph.disconnected(), stalled);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn stalled_bodies_pause_the_mount_except_for_previews() -> Result<()> {
    for operation in ["delta", "download", "thumbnail"] {
        let (server, graph, _) = upload_fixture()?;
        graph.health.network.enable_for_test();
        let url = format!("http://{}/file", server.local_addr()?);
        std::thread::scope(|scope| -> Result<()> {
            let work = scope.spawn(|| -> Result<()> {
                let mut response = graph.send(
                    operation,
                    graph.http.get(url).timeout(Duration::from_millis(300)),
                )?;
                if operation == "delta" {
                    response.json::<Value>()?;
                } else {
                    response.read_exact(&mut [0; 4])?;
                }
                Ok(())
            });
            let mut stream = receive(&server, "GET /file", Some("old"))?;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n{")?;
            assert!(work.join().unwrap().is_err());
            assert_eq!(
                graph.disconnected(),
                operation != "thumbnail",
                "{operation}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn connection_failure_blocks_other_requests_before_authorization() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    let network = &graph.health.network;
    network.enable_for_test();
    drop(server);
    let get = || graph.http.get(format!("http://{addr}/file"));
    let err = graph.send("delta", get()).unwrap_err();
    assert!(err.downcast_ref::<reqwest::Error>().unwrap().is_connect());
    assert!(graph.disconnected());
    for op in [
        "delta",
        "thumbnail",
        "socket_io",
        "upload_chunk",
        "rename",
        "create_folder",
        "recycle_file",
        "recycle_folder",
    ] {
        let err = send_checked(
            Some(network),
            op,
            get(),
            |_, _| panic!("unexpected authorization"),
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::ENETDOWN)
        );
        assert_eq!(
            err.is::<crate::drive::UploadDeferred>(),
            op == "upload_chunk"
        );
        assert_eq!(
            err.is::<crate::drive::NamespaceDeferred>(),
            matches!(
                op,
                "rename" | "create_folder" | "recycle_file" | "recycle_folder"
            )
        );
    }
    assert!(graph.auth_issue().is_none());
    Ok(())
}

#[test]
fn failed_refresh_connection_pauses_the_mount_but_http_denial_does_not() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    graph.health.network.enable_for_test();
    let url = format!("http://{}/file", server.local_addr()?);
    std::thread::scope(|s| -> Result<()> {
        let denied = s.spawn(|| graph.send("delta", graph.http.get(&url)));
        reply(receive(&server, "GET /file", Some("old"))?, 403, "{}")?;
        assert!(denied.join().unwrap().is_err());
        assert!(!graph.disconnected());
        Ok(())
    })?;
    drop(server);
    graph.auth.lock().tokens.expires_in = 1;
    let err = graph.send("delta", graph.http.get(url)).unwrap_err();
    assert_eq!(err.downcast_ref::<Issue>(), Some(&Issue::Temporary));
    assert!(graph.disconnected());
    Ok(())
}

#[test]
fn shared_thumbnail_checks_owner_path_before_and_after_download() -> Result<()> {
    for changed in [0, 1, 2] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row["name"] = json!("clip.mp4");
        row["parentReference"] = json!({"driveId":"other"});
        row["thumbnails"] = json!([{"medium":{"url":"https://cdn.example.org/preview"}}]);
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                graph.enable_thumbnail_listings(256);
                let link = crate::drive::Shortcut {
                    id: "alias".into(),
                    drive: "other".into(),
                    folder: "rootid".into(),
                    destination: String::new(),
                    owner: None,
                };
                let listing = graph.shared_children(&link, "/", "rootid")?;
                let item = &listing["clip.mp4"];
                assert_eq!(item.has_thumbnail, Some(true));
                assert!(!serde_json::to_string(&listing)?.contains("cdn.example"));
                let result = graph.shared_thumbnail(&link, "/clip.mp4", item);
                if changed == 0 {
                    assert_eq!(result?, b"preview");
                } else {
                    assert!(result.is_err());
                }
                Ok(())
            });
            let path = "GET /v1.0/drives/other/items/rootid:/clip.mp4";
            reply(
                receive(
                    &server,
                    "GET /v1.0/drives/other/items/rootid/children",
                    Some("old"),
                )?,
                200,
                &json!({"value":[row]}).to_string(),
            )?;
            if changed == 1 {
                row["parentReference"]["driveId"] = json!("wrong");
            }
            reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
            if changed != 1 {
                reply(receive(&server, "GET /preview", None)?, 200, "preview")?;
                if changed == 2 {
                    row["eTag"] = json!("replaced");
                }
                reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
            }
            worker.join().unwrap()
        })?;
    }
    Ok(())
}

#[test]
fn listed_thumbnail_is_reused_but_never_serialized() -> Result<()> {
    for (by_id, expired) in [(false, false), (false, true), (true, false)] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row["name"] = json!("report.pdf");
        row["parentReference"] = json!({"driveId":"test"});
        row["thumbnails"] = json!([
            {"small":{"url":"https://cdn.example.org/small"}},
            {"medium":{"url":"https://cdn.example.org/listed?sig=private"}}
        ]);
        let mut unsupported = row.clone();
        unsupported["id"] = json!("other");
        unsupported["name"] = json!("unsupported.jpg");
        unsupported["thumbnails"] = json!([{"source":{"url":"https://cdn.example.org/source"}}]);
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                graph.enable_thumbnail_listings(256);
                let listing = if by_id {
                    graph.list_folder_id("/tree", "selected")?.0
                } else {
                    graph.list("/")?
                };
                assert_eq!(listing["report.pdf"].has_thumbnail, Some(true));
                assert_eq!(listing["unsupported.jpg"].has_thumbnail, Some(false));
                let snapshot = serde_json::to_string(&listing)?;
                assert!(!snapshot.contains("cdn.example"));
                assert_eq!(listing, serde_json::from_str::<Listing>(&snapshot)?);
                let version = listing["report.pdf"].version.as_ref().unwrap();
                let file = if by_id {
                    "/tree/report.pdf"
                } else {
                    "/report.pdf"
                };
                assert_eq!(graph.thumbnail(file, version)?, b"preview");
                Ok(())
            });
            let (children, path) = if by_id {
                (
                    "GET /v1.0/drives/test/items/selected/children",
                    "GET /v1.0/drives/test/root:/tree/report.pdf",
                )
            } else {
                (
                    "GET /v1.0/drives/test/root/children",
                    "GET /v1.0/drives/test/root:/report.pdf",
                )
            };
            reply(
                receive(&server, children, Some("old"))?,
                200,
                &json!({"value":[row, unsupported]}).to_string(),
            )?;
            let listed = receive(&server, "GET /listed", None)?;
            if expired {
                reply(listed, 403, "")?;
                row["thumbnails"] = json!([{"small":{"url":"https://cdn.example.org/new"}}]);
                reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
                reply(receive(&server, "GET /new", None)?, 200, "preview")?;
            } else {
                reply(listed, 200, "preview")?;
            }
            reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
            worker.join().unwrap()
        })?;
    }
    Ok(())
}

#[test]
fn thumbnail_body_stall_requests_cooldown() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let version = item(&row)?.version.unwrap();
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || {
            LOOPBACK.set(Some(addr));
            graph.thumbnail("/sample.jpg", &version)
        });
        let mut stream = receive(
            &server,
            "GET /v1.0/drives/test/root:/sample.jpg",
            Some("old"),
        )?;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\n{{")?;
        let err = worker.join().unwrap().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
            Duration::from_secs(5)
        );
        Ok(())
    })
}

#[test]
fn prefetch_addresses_verified_folder_and_yields_between_pages() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || {
            LOOPBACK.set(Some(addr));
            let first = std::cell::Cell::new(true);
            let err = graph
                .prefetch_listing("/tree", Some("selected"), &|| first.replace(false))
                .unwrap_err();
            assert!(err.to_string().contains("Prefetch deferred"));
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/items/selected/children",
                Some("old"),
            )?,
            200,
            r#"{"value":[],"@odata.nextLink":"https://graph.microsoft.com/v1.0/drives/test/items/selected/children?token=2"}"#,
        )?;
        worker.join().unwrap();
        Ok(())
    })
}

#[test]
fn thumbnail_returns_server_backoff_without_retrying() -> Result<()> {
    for shortcut in [true, false] {
        let (server, graph, row) = upload_fixture()?;
        let addr = server.local_addr()?;
        let version = item(&row)?.version.unwrap();
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                if shortcut {
                    graph.verify_thumbnail_shortcut(
                        "/sample.jpg",
                        &crate::drive::Shortcut {
                            id: "alias".into(),
                            drive: "other".into(),
                            folder: "rootid".into(),
                            destination: String::new(),
                            owner: None,
                        },
                    )
                } else {
                    graph.thumbnail("/sample.jpg", &version).map(drop)
                }
            });
            let mut stream = receive(
                &server,
                "GET /v1.0/drives/test/root:/sample.jpg",
                Some("old"),
            )?;
            write!(
                stream,
                "HTTP/1.1 429 Slow down\r\nRetry-After: 45\r\nContent-Length: 0\r\n\r\n"
            )?;
            let err = worker.join().unwrap().unwrap_err();
            assert_eq!(
                err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
                Duration::from_secs(45)
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn thumbnail_checks_versions_and_does_not_send_bearer_to_cdn() -> Result<()> {
    for changed in ["", "version", "drive", "name"] {
        let (server, graph, mut row) = upload_fixture()?;
        row["name"] = json!("sample.jpg");
        row["parentReference"] = json!({"driveId":"test"});
        let addr = server.local_addr()?;
        let version = item(&row)?.version.unwrap();
        row["thumbnails"] = json!([{"medium":{"url":"https://cdn.example.org/medium"}}]);
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                graph.thumbnail("/sample.jpg", &version)
            });
            let path = "GET /v1.0/drives/test/root:/sample.jpg";
            reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
            reply(receive(&server, "GET /medium", None)?, 200, "preview")?;
            match changed {
                "version" => row["eTag"] = json!("edited"),
                "drive" => row["parentReference"]["driveId"] = json!("other"),
                "name" => row["name"] = json!("different.jpg"),
                _ => {}
            }
            reply(receive(&server, path, Some("old"))?, 200, &row.to_string())?;
            let result = worker.join().unwrap();
            if !changed.is_empty() {
                assert!(result.is_err());
            } else {
                assert_eq!(result?, b"preview");
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn checked_listing_invalidates_moves_and_preserves_folder_throttle() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || -> Result<()> {
            LOOPBACK.set(Some(addr));
            let folder = json!({"id":"dest","name":"Docs","folder":{}});
            graph
                .move_parents
                .get("/tree/Docs", Some("dest"), |_| Ok(Some(folder.clone())))?;
            graph.list_folder_id("/tree", "selected")?;
            let mut fetched = false;
            graph.move_parents.get("/tree/Docs", Some("dest"), |_| {
                fetched = true;
                Ok(Some(folder.clone()))
            })?;
            assert!(fetched, "stale destination reused");
            let err = graph.verify_folder_id("/tree", "selected").unwrap_err();
            assert_eq!(
                err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
                Duration::from_secs(600)
            );
            Ok(())
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/items/selected/children",
                Some("old"),
            )?,
            200,
            r#"{"value":[]}"#,
        )?;
        receive(&server, "GET /v1.0/drives/test/root:/tree", Some("old"))?.write_all(
            b"HTTP/1.1 429 Busy\r\nRetry-After: 600\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        worker.join().unwrap()
    })
}

#[test]
fn verify_uses_listing_hashes_without_downloading_or_repairing() -> Result<()> {
    use crate::cache::Cache;
    let (server, graph, mut row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    row["parentReference"] = json!({"driveId":"test"});
    row["file"]["hashes"]["sha1Hash"] = json!("a9993e364706816aba3e25717850c26c9cd0d89d");
    let mut children = Vec::new();
    for (name, bytes) in [
        ("good", b"abc"),
        ("damaged", b"abd"),
        ("retagged", b"abc"),
        ("modified", b"abd"),
        ("replaced", b"abc"),
        ("metadata", b"abc"),
        ("unknown", b"abc"),
    ] {
        let path = format!("/{name}");
        row["name"] = json!(name);
        row["id"] = json!(name);
        if name == "metadata" {
            row["file"] = json!({});
        }
        let entry = item(&row)?;
        cache
            .acquire(&graph, &path, Some(&entry), true, true)?
            .write_all(bytes)?;
        cache.commit_upload(&path, &entry)?;
        let mut online = row.clone();
        match name {
            "retagged" | "modified" | "unknown" => online["eTag"] = json!("new"),
            "replaced" => online["id"] = json!("other"),
            _ => (),
        }
        children.push(online);
    }
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || {
            LOOPBACK.set(Some(addr));
            Cache::verify(&state, "/", true, |_| Ok(Box::new(graph)))
        });
        let list = receive(&server, "GET /v1.0/drives/test/root/children", Some("old"))?;
        reply(list, 200, &json!({"value":children}).to_string())?;
        let report = worker.join().unwrap()?;
        assert!(report.attention);
        for line in [
            "Content verified\t\"/good\"",
            "Size/checksum mismatch\t\"/damaged\"",
            "Metadata only\t\"/metadata\"",
            "Version changed\t\"/retagged\" (same item, eTag changed, checksums match)",
            "Version changed\t\"/modified\" (same item, eTag changed, size or checksum mismatch)",
            "Version changed\t\"/replaced\" (different item ID)",
            "Version changed\t\"/unknown\" (same item, eTag changed, size matches, no supported checksum)",
        ] {
            assert!(report.text.contains(line), "{}", report.text);
        }
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })
}

#[test]
fn desktop_refreshes_matching_custom_registration_without_saving_before_finish() -> Result<()> {
    let (server, http, _) = setup()?;
    let addr = server.local_addr()?;
    let app = "00000000-0000-0000-0000-000000000001";
    let store = Credential::mock();
    store.store(app, &authority("example.org")?, "original")?;
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(|| {
            LOOPBACK.set(Some(addr));
            Auth::login(
                &http,
                app.into(),
                "example.org",
                true,
                Target::OneDrive.scope(true),
                |write| {
                    assert!(write);
                    Ok(Some(store))
                },
                SignIn::Desktop {
                    prompt: |_, _| panic!("unexpected device code"),
                    browser: None,
                    fresh: false,
                    personal: false,
                },
            )
        });
        let (stream, _, data) = read_request(&server, "POST /example.org/oauth2/v2.0/token", None)?;
        let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&data).collect();
        assert_eq!(form["client_id"], app);
        assert_eq!(form["refresh_token"], "original");
        reply(stream, 200, RENEWED)?;
        let auth = worker.join().unwrap()?;
        assert_eq!(auth.tokens.refresh_token.as_deref(), Some("rotated"));
        assert!(auth.credential.is_none());
        Ok(())
    })
}

#[test]
fn desktop_registration_switch_prompts_instead_of_refreshing() -> Result<()> {
    const APP: &str = "00000000-0000-0000-0000-000000000001";
    let (server, http, _) = setup()?;
    let addr = server.local_addr()?;
    for (old_app, old_tenant, fresh) in [
        ("00000000-0000-0000-0000-000000000002", "example.org", false),
        (APP, "common", false),
        (APP, "example.org", true),
    ] {
        let store = Credential::mock();
        store.store(old_app, &authority(old_tenant)?, "original")?;
        let result = std::thread::scope(|s| {
            s.spawn(|| {
                LOOPBACK.set(Some(addr));
                Auth::login(
                    &http,
                    APP.into(),
                    "example.org",
                    false,
                    Target::OneDrive.scope(false),
                    |_| Ok(Some(store)),
                    SignIn::Desktop {
                        prompt: |_, _| panic!("unexpected device code"),
                        browser: Some(|url| {
                            let url = Url::parse(url)?;
                            assert_eq!(url.path(), "/example.org/oauth2/v2.0/authorize");
                            assert!(url.query_pairs().any(|(k, v)| k == "client_id" && v == APP));
                            bail!("cancelled by test")
                        }),
                        fresh,
                        personal: false,
                    },
                )
            })
            .join()
            .unwrap()
        });
        assert_eq!(
            result.err().context("expected cancellation")?.to_string(),
            "cancelled by test"
        );
    }
    server.set_nonblocking(true)?;
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn verify_missing_login_preserves_saved_sessions_in_recovery_advice() -> Result<()> {
    let (_, http, _) = setup()?;
    let other = Credential::mock();
    other.store("other", "other", "token")?;
    for credential in [Credential::mock(), Credential::malformed_mock(), other] {
        let error = Auth::login(
            &http,
            "00000000-0000-0000-0000-000000000001".into(),
            "common",
            false,
            Target::OneDrive.scope(false),
            |_| Ok(Some(credential)),
            SignIn::Verify {
                writable_profile: true,
                interactive: false,
            },
        )
        .err()
        .context("Expected missing login")?;
        let message = format!("{error:#}");
        assert!(
            message.contains("--no-remember")
                && !message.contains("logout")
                && !message.contains("service install")
        );
    }
    Ok(())
}

#[test]
fn verify_reuses_profile_slot_with_read_scopes_and_no_saved_renewals() -> Result<()> {
    for writable_profile in [false, true] {
        let (server, http, _) = setup()?;
        let addr = server.local_addr()?;
        let app = "00000000-0000-0000-0000-000000000001";
        let store = Credential::mock();
        store.store(app, &authority("common")?, "original")?;
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(|| -> Result<()> {
                LOOPBACK.set(Some(addr));
                let mut auth = Auth::login(
                    &http,
                    app.into(),
                    "common",
                    false,
                    Target::OneDrive.scope(false),
                    |slot| {
                        assert_eq!(slot, writable_profile);
                        Ok(Some(store))
                    },
                    SignIn::Verify {
                        writable_profile,
                        interactive: false,
                    },
                )?;
                assert!(auth.credential.is_none());
                auth.save()?;
                let _ = auth.authorize(&http, http.get(GRAPH), Some(auth.issued))?;
                assert!(auth.credential.is_none());
                Ok(())
            });
            for token in ["original", "rotated"] {
                let (stream, _, data) =
                    read_request(&server, "POST /common/oauth2/v2.0/token", None)?;
                let form: std::collections::HashMap<_, _> =
                    url::form_urlencoded::parse(&data).collect();
                assert_eq!(form["refresh_token"], token);
                assert_eq!(form["scope"], "Files.Read offline_access");
                reply(stream, 200, RENEWED)?;
            }
            worker.join().unwrap()
        })?;
    }
    Ok(())
}

#[test]
fn verify_rejects_folder_becoming_shortcut_or_file_between_pages() -> Result<()> {
    for shortcut in [true, false] {
        let (server, graph, mut folder) = upload_fixture()?;
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = crate::cache::Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        folder["name"] = json!("docs");
        folder["file"] = Value::Null;
        folder["folder"] = json!({});
        folder["parentReference"] = json!({"driveId":"test"});
        let alias = json!({"name":"docs","id":"alias","remoteItem":{"id":"b",
        "parentReference":{"driveId":"owner"},"folder":{}}});
        let mut replacement = folder.clone();
        replacement["folder"] = Value::Null;
        replacement["file"] = json!({});
        replacement["id"] = json!("other");
        let second = if shortcut { alias } else { replacement };
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                crate::cache::Cache::verify(&state, "/", false, |_| Ok(Box::new(graph)))
            });
            let list = receive(&server, "GET /v1.0/drives/test/root/children", Some("old"))?;
            reply(
                list,
                200,
                &json!({"value":[folder],"@odata.nextLink":format!("{GRAPH}/page2")}).to_string(),
            )?;
            reply(
                receive(&server, "GET /v1.0/page2", Some("old"))?,
                200,
                &json!({"value":[second]}).to_string(),
            )?;
            let err = worker
                .join()
                .unwrap()
                .err()
                .context("Expected inconsistent listing")?;
            assert!(format!("{err:#}").contains("inconsistent folder listing"));
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn shortcut_never_hides_an_ordinary_edit_or_pin() -> Result<()> {
    for target in ["/", "/docs", "/docs/notes"] {
        let (server, graph, _) = upload_fixture()?;
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = crate::cache::Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        cache
            .acquire(&graph, "/docs/notes", None, true, true)?
            .write_all(b"saved")?;
        cache
            .db
            .lock()
            .execute("INSERT INTO pins VALUES('/docs',1)", [])?;
        let alias = json!({"name":"docs","id":"alias","remoteItem":{"id":"b",
        "parentReference":{"driveId":"owner"},"folder":{}}});
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                crate::cache::Cache::verify(&state, target, false, |_| Ok(Box::new(graph)))
            });
            let list = receive(&server, "GET /v1.0/drives/test/root/children", Some("old"))?;
            reply(list, 200, &json!({"value":[alias]}).to_string())?;
            let report = worker.join().unwrap()?;
            assert!(report.attention);
            assert!(report.text.contains("Pending edits\t\"/docs/notes\""));
            assert!(report.text.contains("Pin not listed online\t\"/docs\""));
            if target != "/" {
                assert!(
                    report
                        .text
                        .contains("incoming shortcuts cannot be verified")
                );
            }
            assert_eq!(cache.pending()?.len(), 1);
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn verify_stops_on_denial_or_long_throttle_without_reporting_absence() -> Result<()> {
    for status in [403, 429] {
        let (server, graph, mut folder) = upload_fixture()?;
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = crate::cache::Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                crate::cache::Cache::verify(&state, "/", false, |_| Ok(Box::new(graph)))
            });
            let root = receive(&server, "GET /v1.0/drives/test/root/children", Some("old"))?;
            folder["name"] = json!("nested");
            folder["file"] = Value::Null;
            folder["folder"] = json!({});
            folder["parentReference"] = json!({"driveId":"test"});
            reply(root, 200, &json!({"value":[folder]}).to_string())?;
            let mut list = receive(
                &server,
                "GET /v1.0/drives/test/root:/nested:/children",
                Some("old"),
            )?;
            write!(
                list,
                "HTTP/1.1 {status} Test\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            drop(list);
            let err = worker
                .join()
                .unwrap()
                .err()
                .context("Unexpected successful report")?;
            assert!(err.to_string().contains("Incomplete verification"));
            assert!(err.to_string().contains("\"/nested\""));
            if status == 429 {
                assert!(err.to_string().contains("120 seconds"));
            }
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn delta_retries_short_throttles_before_returning_to_scheduler() -> Result<()> {
    let (server, http, _) = setup()?;
    let url = format!("http://{}/delta", server.local_addr()?);
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(|| send("delta", http.get(url), |r, _| Ok((r, None))));
        receive(&server, "GET /delta", None)?.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        reply(receive(&server, "GET /delta", None)?, 200, "{}")?;
        worker.join().unwrap()?;
        Ok(())
    })
}

#[test]
fn discovery_leaves_expired_token_renewal_to_delta() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    graph.auth.lock().tokens.expires_in = 0;
    assert!(graph.notification_url().is_err());
    server.set_nonblocking(true)?;
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn notifications_use_selected_drive_and_existing_token() -> Result<()> {
    for status in [200, 403, 404, 501] {
        let (server, graph, _) = upload_fixture()?;
        let addr = server.local_addr()?;
        std::thread::scope(|s| -> Result<()> {
            let result = s.spawn(|| {
                LOOPBACK.set(Some(addr));
                graph.notification_url()
            });
            let request = receive(
                &server,
                "GET /v1.0/drives/test/root/subscriptions/socketIo",
                Some("old"),
            )?;
            reply(
                request,
                status,
                r#"{"notificationUrl":"https://example.invalid/channel?key=test"}"#,
            )?;
            assert_eq!(
                result.join().unwrap()?.as_deref(),
                (status == 200).then_some("https://example.invalid/channel?key=test")
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn final_put_checks_destination_after_throttle_renewal_and_before_multipart_commit() -> Result<()> {
    for status in [429, 401, 404, 403] {
        let (server, graph, row) = upload_fixture()?;
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let cache = crate::cache::Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        let multipart = matches!(status, 404 | 403);
        let bytes = vec![42; if multipart { CHUNK + 1 } else { 7 }];
        cache
            .acquire(&graph, "/file", Some(&item(&row)?), true, true)?
            .write_all(&bytes)?;
        std::thread::scope(|s| -> Result<()> {
            let result = s.spawn(|| {
                LOOPBACK.set(Some(addr));
                cache.upload(&graph, "/file")
            });
            let get = "GET /v1.0/drives/test/root:/file";
            reply(receive(&server, get, Some("old"))?, 200, &row.to_string())?;
            let create = receive(
                &server,
                "POST /v1.0/drives/test/items/abc/createUploadSession",
                Some("old"),
            )?;
            let (suffix, bearer) = if status == 429 {
                ("?sig=test", None)
            } else {
                ("", Some("old"))
            };
            reply(
                create,
                200,
                &json!({"uploadUrl":format!("{GRAPH}/session{suffix}")}).to_string(),
            )?;
            let put = receive(&server, "PUT /v1.0/session", bearer)?;
            if multipart {
                reply(
                    put,
                    202,
                    &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
                )?;
                reply(receive(&server, get, Some("old"))?, status, "{}")?;
            } else {
                if status == 401 {
                    reply(put, 401, "")?;
                    reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
                } else {
                    write!(
                        &put,
                        "HTTP/1.1 429 Test\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                    drop(put);
                }
                let token = if status == 401 { "new" } else { "old" };
                let mut changed = row.clone();
                changed["eTag"] = json!("competing");
                reply(
                    receive(&server, get, Some(token))?,
                    200,
                    &changed.to_string(),
                )?;
            }
            let err = result
                .join()
                .unwrap()
                .err()
                .context("Unexpected upload success")?;
            let expected = if status == 403 {
                libc::EACCES
            } else {
                libc::ESTALE
            };
            assert_eq!(
                err.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error),
                Some(expected),
                "{err:#}"
            );
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(())
        })?;
        let entries = cache.pending()?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].state,
            if status == 403 { "pending" } else { "conflict" }
        );
        let saved = tmp.path().join("rescued");
        cache.rescue("/file", &saved)?;
        assert_eq!(std::fs::read(saved)?, bytes);
    }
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
fn replay_commit_failure_only_counts_against_graph() -> Result<()> {
    let health = SessionHealth::default();
    let fail = || -> Result<()> { Err(anyhow::anyhow!("offline").context(Issue::Temporary)) };
    let error = health
        .sharepoint
        .track(|| health.graph.track(fail).context(CommitCheckFailed))
        .unwrap_err();
    assert!(error.is::<CommitCheckFailed>());
    assert_eq!(health.graph.issue(), Some(Issue::Retrying));
    health.graph.track(|| Ok(()))?;
    assert_eq!(health.issue(), None);
    assert!(health.sharepoint.track(fail).is_err());
    assert_eq!(health.issue(), Some(Issue::Retrying));
    Ok(())
}

#[test]
fn late_success_restarts_grace_without_overwriting_newer_status() {
    let mut report = AuthReport::default();
    let start = Instant::now();
    report.record(1, Some(Issue::Temporary), start);
    report.record(0, None, start + Duration::from_secs(5));
    assert_eq!(report.issue, Some(Issue::Retrying));
    report.record(2, Some(Issue::Temporary), start + Duration::from_secs(30));
    assert_eq!(report.issue, Some(Issue::Retrying));
    report.record(3, Some(Issue::Temporary), start + Duration::from_secs(60));
    assert_eq!(report.issue, Some(Issue::Temporary));
}

#[test]
fn refresh_alert_requires_another_failure_after_the_grace_period() {
    let health = SessionHealth::default();
    let start = Instant::now();
    let fail = |resource: &AuthHealth, seq, seconds| {
        resource.latest.lock().record(
            seq,
            Some(Issue::Temporary),
            start + Duration::from_secs(seconds),
        );
    };
    fail(&health.sharepoint, 0, 0);
    fail(&health.graph, 0, 10);
    fail(&health.sharepoint, 1, 29);
    fail(&health.graph, 1, 30);
    assert_eq!(health.issue(), Some(Issue::Retrying));
    fail(&health.sharepoint, 2, 30);
    assert_eq!(health.issue(), Some(Issue::Temporary));
    health
        .sharepoint
        .latest
        .lock()
        .record(3, None, start + Duration::from_secs(31));
    fail(&health.sharepoint, 4, 60);
    assert_eq!(health.issue(), Some(Issue::Retrying));
}

#[test]
fn refresh_reports_a_safe_reason_and_recovers_only_on_authenticated_success() -> Result<()> {
    let health = AuthHealth::default();
    for (code, reason, issue) in [
        (400, "invalid_grant", Issue::SignIn),
        (400, "temporarily_unavailable", Issue::Retrying),
        (503, "temporarily_unavailable", Issue::Retrying),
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

mod link_mount;
