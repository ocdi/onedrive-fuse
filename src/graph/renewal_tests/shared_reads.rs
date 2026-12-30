use super::*;
use crate::drive::Shortcut;

fn shortcut() -> Shortcut {
    Shortcut {
        id: "alias".into(),
        drive: "other".into(),
        folder: "rootid".into(),
        destination: String::new(),
        owner: None,
    }
}

fn alias() -> Value {
    json!({"name":"Team Files","id":"alias","remoteItem":{
        "id":"rootid","folder":{},"parentReference":{"driveId":"other"}
    }})
}

fn batch(row: &Value) -> Value {
    // Graph may return these in either order.
    json!({"responses":[
        {"id":"file","status":200,"body":row},
        {"id":"alias","status":200,"body":alias()}
    ]})
}

#[test]
fn sequential_probes_keep_both_checks_and_save_one_round_trip_each() -> Result<()> {
    for batched in [false, true] {
        let (server, graph, template) = upload_fixture()?;
        let addr = server.local_addr()?;
        let files: Vec<_> = (0..8)
            .map(|i| {
                let mut row = template.clone();
                row["name"] = json!(format!("{i}.txt"));
                row["id"] = json!(format!("id{i}"));
                row["size"] = json!(15360);
                row["parentReference"] = json!({"driveId":"other"});
                row["@microsoft.graph.downloadUrl"] = json!("https://cdn.example.org/content");
                row
            })
            .collect();
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let link = shortcut();
                graph.verify_shortcut("/Team Files", &link)?;
                let listing = graph.shared_children(&link, "/", "rootid")?;
                assert_eq!(listing.len(), 8);
                for (name, item) in listing {
                    let read = graph.prepare_shared_read(
                        "/Team Files",
                        &link,
                        batched.then_some(&item),
                        &|| Ok(()),
                    )?;
                    let mut bytes = vec![0; 4096];
                    graph.prepared_shared_range(
                        read,
                        &format!("/{name}"),
                        &item,
                        0,
                        &mut bytes,
                        &|| Ok(()),
                    )?;
                    assert_eq!(bytes, vec![b'x'; 4096]);
                }
                Ok(())
            });
            let get = |path: &str, body: Value| {
                reply(
                    receive(&server, &format!("GET /v1.0/drives/{path}"), Some("old"))?,
                    200,
                    &body.to_string(),
                )
            };
            let path = "test/root:/Team%20Files";
            get(path, alias())?;
            let mut listing = files.clone();
            for row in &mut listing {
                row.as_object_mut()
                    .unwrap()
                    .remove("@microsoft.graph.downloadUrl");
            }
            get("other/items/rootid/children", json!({"value":listing}))?;
            for (i, row) in files.iter().enumerate() {
                if batched {
                    let (stream, _, body) =
                        read_request(&server, "POST /v1.0/$batch", Some("old"))?;
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body)?,
                        json!({"requests":[
                            {"id":"alias","method":"GET","url":"/drives/test/root:/Team%20Files?$select=id,name,remoteItem,deleted"},
                            {"id":"file","method":"GET","url":format!("/drives/other/items/id{i}")}
                        ]})
                    );
                    reply(stream, 200, &batch(row).to_string())?;
                } else {
                    get(path, alias())?;
                    get(&format!("other/items/id{i}"), row.clone())?;
                }
                let (mut stream, headers, _) = read_request(&server, "GET /content", None)?;
                assert!(headers.contains("range: bytes=0-4095\r\n"));
                write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nContent-Range: bytes 0-4095/15360\r\nContent-Length: 4096\r\n\r\n{}",
                    "x".repeat(4096)
                )?;
                get(&format!("other/items/rootid:/{i}.txt"), row.clone())?;
            }
            worker.join().unwrap()
        })?;
    }
    Ok(())
}

#[test]
fn unsupported_batch_falls_back_once_and_rechecks_each_alias() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || -> Result<()> {
            LOOPBACK.set(Some(addr));
            let expected = item(&row)?;
            let prepare = || {
                graph.prepare_shared_read("/Team Files", &shortcut(), Some(&expected), &|| Ok(()))
            };
            assert!(prepare()?.metadata.is_none());
            assert!(prepare().is_err());
            Ok(())
        });
        reply(
            receive(&server, "POST /v1.0/$batch", Some("old"))?,
            405,
            "{}",
        )?;
        let path = "GET /v1.0/drives/test/root:/Team%20Files";
        reply(
            receive(&server, path, Some("old"))?,
            200,
            &alias().to_string(),
        )?;
        reply(receive(&server, path, Some("old"))?, 403, "{}")?;
        worker.join().unwrap()
    })
}

#[test]
fn cancellation_interrupts_throttled_cached_owner_verification() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let cancelled = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| -> Result<()> {
        s.spawn(|| {
            LOOPBACK.set(Some(addr));
            let result =
                graph.verify_shared_file(&shortcut(), "/notes", &item(&row).unwrap(), &|| {
                    ensure!(!cancelled.load(Relaxed), error(libc::EINTR));
                    Ok(())
                });
            tx.send(result.err().and_then(|e| {
                e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
            }))
            .unwrap();
        });
        let mut stream = receive(
            &server,
            "GET /v1.0/drives/other/items/rootid:/notes",
            Some("old"),
        )?;
        write!(
            stream,
            "HTTP/1.1 429 Busy\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        cancelled.store(true, Relaxed);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, Some(libc::EINTR));
        Ok(())
    })
}

#[test]
fn cancellation_interrupts_throttled_alias_get_after_batch_fallback() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let cancelled = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| -> Result<()> {
        s.spawn(|| {
            LOOPBACK.set(Some(addr));
            let result = graph.prepare_shared_read(
                "/Team Files",
                &shortcut(),
                Some(&item(&row).unwrap()),
                &|| {
                    ensure!(!cancelled.load(Relaxed), error(libc::EINTR));
                    Ok(())
                },
            );
            tx.send(result.err().and_then(|e| {
                e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
            }))
            .unwrap();
        });
        reply(
            receive(&server, "POST /v1.0/$batch", Some("old"))?,
            405,
            "{}",
        )?;
        let mut stream = receive(
            &server,
            "GET /v1.0/drives/test/root:/Team%20Files",
            Some("old"),
        )?;
        write!(
            stream,
            "HTTP/1.1 429 Busy\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        cancelled.store(true, Relaxed);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, Some(libc::EINTR));
        Ok(())
    })
}

#[test]
fn temporary_batch_errors_allow_retry_and_interruptible_fallback() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(|| -> Result<()> {
            LOOPBACK.set(Some(addr));
            let expected = item(&row)?;
            let prepare = |check: &dyn Fn() -> Result<()>| {
                graph.prepare_shared_read("/Team Files", &shortcut(), Some(&expected), check)
            };
            assert!(prepare(&|| Ok(()))?.metadata.is_none());
            let calls = std::cell::Cell::new(0);
            let cancelled = prepare(&|| {
                calls.set(calls.get() + 1);
                ensure!(calls.get() < 3, error(libc::EINTR));
                Ok(())
            });
            assert_eq!(
                cancelled
                    .err()
                    .unwrap()
                    .downcast_ref::<io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EINTR)
            );
            assert!(prepare(&|| Ok(()))?.metadata.is_some());
            Ok(())
        });
        let post = || receive(&server, "POST /v1.0/$batch", Some("old"));
        let mut response = batch(&row);
        response["responses"][0]["status"] = json!(401);
        reply(post()?, 200, &response.to_string())?;
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/Team%20Files",
                Some("old"),
            )?,
            200,
            &alias().to_string(),
        )?;
        response["responses"][0]["status"] = json!(429);
        response["responses"][0]["headers"] = json!({"Retry-After":"15"});
        reply(post()?, 200, &response.to_string())?;
        reply(post()?, 200, &batch(&row).to_string())?;
        worker.join().unwrap()
    })
}

#[test]
fn ignored_range_requires_a_complete_verified_small_shared_file() -> Result<()> {
    for case in [
        "prefix", "offset", "short", "oversize", "bad_hash", "large", "changed",
    ] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row["parentReference"] = json!({"driveId":"other"});
        row["@microsoft.graph.downloadUrl"] = json!("https://cdn.example.org/content");
        if case == "bad_hash" {
            row["file"]["hashes"]["sha1Hash"] = json!("invalid");
        }
        if case == "large" {
            row["size"] = json!(65537);
        }
        let expected = item(&row)?;
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let read = graph.prepare_shared_read(
                    "/Team Files",
                    &shortcut(),
                    Some(&expected),
                    &|| Ok(()),
                )?;
                let mut bytes = [0; 2];
                let offset = u64::from(case == "offset");
                let full = graph.prepared_shared_range(
                    read,
                    "/notes",
                    &expected,
                    offset,
                    &mut bytes,
                    &|| Ok(()),
                )?;
                assert_eq!(full.unwrap(), b"abc");
                assert_eq!(&bytes, if offset == 0 { b"ab" } else { b"bc" });
                Ok(())
            });
            reply(
                receive(&server, "POST /v1.0/$batch", Some("old"))?,
                200,
                &batch(&row).to_string(),
            )?;
            let body = match case {
                "short" => "ab",
                "oversize" => "abcd",
                _ => "abc",
            };
            reply(receive(&server, "GET /content", None)?, 200, body)?;
            if matches!(case, "prefix" | "offset" | "changed") {
                if case == "changed" {
                    row["eTag"] = json!("new");
                }
                reply(
                    receive(
                        &server,
                        "GET /v1.0/drives/other/items/rootid:/notes",
                        Some("old"),
                    )?,
                    200,
                    &row.to_string(),
                )?;
            }
            let result = worker.join().unwrap();
            if matches!(case, "prefix" | "offset") {
                result?;
            } else {
                assert!(result.is_err(), "{case}");
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn shared_batch_fails_closed_before_and_after_transfer() -> Result<()> {
    for case in [
        "revoked",
        "owner_revoked",
        "retargeted",
        "duplicate",
        "malformed",
        "wrong_file",
        "cancel",
        "replaced",
    ] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row["parentReference"] = json!({"driveId":"other"});
        row["@microsoft.graph.downloadUrl"] = json!("https://cdn.example.org/content");
        let expected = item(&row)?;
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let read = graph.prepare_shared_read(
                    "/Team Files",
                    &shortcut(),
                    Some(&expected),
                    &|| Ok(()),
                )?;
                graph
                    .prepared_shared_range(read, "/notes", &expected, 0, &mut [0; 3], &|| {
                        ensure!(case != "cancel", error(libc::EINTR));
                        Ok(())
                    })
                    .map(|_| ())
            });
            let mut response = batch(&row);
            let rows = &mut response["responses"];
            let errno = match case {
                "owner_revoked" => {
                    rows[0]["status"] = json!(403);
                    libc::EACCES
                }
                "revoked" => {
                    rows[1]["status"] = json!(403);
                    libc::EACCES
                }
                "retargeted" => {
                    rows[1]["body"]["remoteItem"]["id"] = json!("other");
                    libc::ESTALE
                }
                "duplicate" => {
                    rows[1]["id"] = json!("file");
                    libc::EIO
                }
                "malformed" => {
                    response = json!([]);
                    libc::EIO
                }
                "wrong_file" => {
                    rows[0]["body"]["id"] = json!("other");
                    libc::ESTALE
                }
                "cancel" => libc::EINTR,
                _ => libc::ESTALE,
            };
            reply(
                receive(&server, "POST /v1.0/$batch", Some("old"))?,
                200,
                &response.to_string(),
            )?;
            if case == "replaced" {
                reply(receive(&server, "GET /content", None)?, 200, "abc")?;
                row["eTag"] = json!("new");
                reply(
                    receive(
                        &server,
                        "GET /v1.0/drives/other/items/rootid:/notes",
                        Some("old"),
                    )?,
                    200,
                    &row.to_string(),
                )?;
            }
            let e = worker.join().unwrap().unwrap_err();
            assert_eq!(
                e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    .unwrap_or(libc::EIO),
                errno,
                "{case}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn shared_video_uses_one_full_get_and_checks_the_owner_path() -> Result<()> {
    for changed in [false, true] {
        let (server, graph, mut row) = upload_fixture()?;
        let addr = server.local_addr()?;
        row["parentReference"] = json!({"driveId":"other"});
        row["@microsoft.graph.downloadUrl"] = json!("https://cdn.example.org/content");
        let expected = item(&row)?;
        std::thread::scope(|s| -> Result<()> {
            let worker = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let read = graph.prepare_shared_read(
                    "/Team Files",
                    &shortcut(),
                    Some(&expected),
                    &|| Ok(()),
                )?;
                let mut file = tempfile::tempfile()?;
                graph.download_shared(read, "/clip.mp4", &expected, &mut file, &|| Ok(()))?;
                assert_eq!(file.metadata()?.len(), 3);
                Ok(())
            });
            reply(
                receive(&server, "POST /v1.0/$batch", Some("old"))?,
                200,
                &batch(&row).to_string(),
            )?;
            let (stream, headers, _) = read_request(&server, "GET /content", None)?;
            assert!(!headers.contains("range:"));
            reply(stream, 200, "abc")?;
            if changed {
                row["eTag"] = json!("changed");
            }
            reply(
                receive(
                    &server,
                    "GET /v1.0/drives/other/items/rootid:/clip.mp4",
                    Some("old"),
                )?,
                200,
                &row.to_string(),
            )?;
            let result = worker.join().unwrap();
            if changed {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error),
                    Some(libc::ESTALE)
                );
            } else {
                result?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
