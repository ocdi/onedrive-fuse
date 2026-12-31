//! Drive the real upload and journal through ambiguous HTTP outcomes.
use super::*;
use crate::cache::Cache;
use sha1::{Digest, Sha1};

fn destination(server: &TcpListener, row: &Value) -> Result<()> {
    let get = receive(server, "GET /v1.0/drives/test/root:/file", Some("old"))?;
    reply(get, 200, &row.to_string())
}

fn session(server: &TcpListener, name: &str) -> Result<()> {
    let (post, headers, _) = read_request(
        server,
        "POST /v1.0/drives/test/items/abc/createUploadSession",
        Some("old"),
    )?;
    assert!(headers.contains("\r\nif-match: original\r\n"));
    reply(
        post,
        200,
        &json!({"uploadUrl":format!("{GRAPH}/{name}?sig=test")}).to_string(),
    )
}

fn chunk(
    server: &TcpListener,
    name: &str,
    uploaded: &mut Vec<u8>,
    total: usize,
) -> Result<TcpStream> {
    let (put, headers, bytes) = read_request(server, &format!("PUT /v1.0/{name}"), None)?;
    let start = uploaded.len();
    let end = (start + CHUNK).min(total);
    assert_eq!(bytes.len(), end - start);
    assert!(headers.contains(&format!(
        "\r\ncontent-range: bytes {start}-{}/{total}\r\n",
        end - 1
    )));
    uploaded.extend(bytes);
    Ok(put)
}

fn committed(original: &Value, bytes: &[u8]) -> Value {
    let mut row = original.clone();
    row["size"] = json!(bytes.len());
    row["eTag"] = json!("saved");
    row["file"]["hashes"]["sha1Hash"] = json!(format!("{:x}", Sha1::digest(bytes)));
    row
}

fn run_upload(
    cache: &Cache,
    graph: &Graph,
    server: &TcpListener,
    respond: impl FnOnce() -> Result<()>,
) -> Result<Result<Item>> {
    let addr = server.local_addr()?;
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            LOOPBACK.set(Some(addr));
            cache.upload(graph, "/file")
        });
        respond()?;
        let result = worker.join().unwrap();
        // Even a failed extra PUT or session creation must fail the test.
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        server.set_nonblocking(false)?;
        Ok(result)
    })
}

#[test]
fn rejected_session_cleanup_does_not_request_sign_in() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    std::thread::scope(|scope| -> Result<()> {
        let (done, returned) = std::sync::mpsc::channel();
        let worker = scope.spawn(move || {
            LOOPBACK.set(Some(addr));
            let cleanup = graph
                .cancel_upload_session(&format!("{GRAPH}/locked"))
                .unwrap();
            done.send(()).unwrap();
            cleanup.join().unwrap();
            assert_eq!(graph.health.issue(), None);
        });
        let delete = receive(&server, "DELETE /v1.0/locked", Some("old"))?;
        returned.recv_timeout(Duration::from_secs(2))?;
        reply(delete, 401, "")?;
        worker.join().unwrap();
        Ok(())
    })
}

#[test]
fn locked_chunk_cancels_only_the_session_and_preserves_the_save() -> Result<()> {
    for status in [204, 409, 429, 0] {
        let (server, graph, row) = upload_fixture()?;
        graph.health.network.enable_for_test();
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
        file.write_all(b"edit")?;
        cache.enqueue("/file", &file, None)?;
        cache.release("/file")?;
        let err = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            session(&server, "locked")?;
            let mut put = chunk(&server, "locked", &mut Vec::new(), 4)?;
            put.write_all(b"HTTP/1.1 423 Locked\r\nRetry-After: 45\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            drop(put);
            let cancel = receive(&server, "DELETE /v1.0/locked", None)?;
            assert_eq!(Cache::live_report(&tmp.path().join("state"))?.files[0].state, "locked");
            if status == 0 {
                drop(cancel);
                return Ok(());
            }
            reply(cancel, status, "")
        })?.unwrap_err();
        assert!(!graph.health.network.disconnected());
        assert!(!format!("{err:?}").contains("sig=test"));
        assert_eq!(
            err.downcast_ref::<crate::drive::UploadLocked>().unwrap().0,
            Duration::from_secs(45)
        );
        assert_eq!(cache.pending()?[0].state, "locked");
        let saved = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            session(&server, "fresh")?;
            let mut bytes = Vec::new();
            let put = chunk(&server, "fresh", &mut bytes, 4)?;
            assert_eq!(bytes, b"edit");
            reply(put, 200, &committed(&row, &bytes).to_string())
        })??;
        assert_eq!(saved.version.unwrap().etag, "saved");
        assert!(cache.pending()?.is_empty());
    }
    Ok(())
}

#[test]
fn expired_session_without_refresh_token_preserves_edit_until_manual_retry() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let bytes = b"saved bytes";
    let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    file.write_all(bytes)?;
    cache.enqueue("/file", &file, None)?;
    drop(file);
    cache.release("/file")?;

    {
        let mut auth = graph.auth.lock();
        auth.tokens.expires_in = 0;
        auth.tokens.refresh_token = None;
    }
    // run_upload rejects any connection, including an attempted token exchange.
    let start = Instant::now();
    let err = run_upload(&cache, &graph, &server, || Ok(()))?.unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(graph.health.issue(), Some(Issue::SignIn));
    assert!(format!("{err:#}").contains("Remount to sign in again"));
    drop(cache);

    // Simulate a remount with a fresh login to the same drive.
    let (server, graph, _) = upload_fixture()?;
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let pending = cache.pending()?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "pending");
    assert_eq!(std::fs::read(cache.blobs.join(&pending[0].blob))?, bytes);
    run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        session(&server, "retry")?;
        let mut uploaded = Vec::new();
        let put = chunk(&server, "retry", &mut uploaded, bytes.len())?;
        assert_eq!(uploaded, bytes);
        reply(put, 200, &committed(&row, &uploaded).to_string())
    })??;
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn locked_multipart_forgets_cancelled_session_before_retry() -> Result<()> {
    for remembered in [false, true] {
        let (server, mut graph, row) = upload_fixture()?;
        graph.sessions = remembered.then(Sessions::mock);
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let mut cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
        let data = vec![42; CHUNK + 1];
        file.write_all(&data)?;
        cache.enqueue("/file", &file, None)?;
        cache.release("/file")?;
        let addr = server.local_addr()?;
        for name in ["locked", "fresh"] {
            if name == "fresh" && remembered {
                drop(cache);
                cache = Cache::open(&state, 0)?;
                cache.bind(&graph)?;
            }
            std::thread::scope(|scope| -> Result<()> {
                let worker = scope.spawn(|| {
                    LOOPBACK.set(Some(addr));
                    crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
                });
                destination(&server, &row)?;
                let post = receive(
                    &server,
                    "POST /v1.0/drives/test/items/abc/createUploadSession",
                    Some("old"),
                )?;
                reply(post, 200, &json!({"uploadUrl":format!("{GRAPH}/{name}?sig=test"),"expirationDateTime":"2099-01-01T00:00:00Z"}).to_string())?;
                let mut bytes = Vec::new();
                let first = chunk(&server, name, &mut bytes, data.len())?;
                reply(
                    first,
                    202,
                    &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
                )?;
                destination(&server, &row)?;
                let last = chunk(&server, name, &mut bytes, data.len())?;
                if name == "locked" {
                    reply(last, 423, "")?;
                    reply(receive(&server, "DELETE /v1.0/locked", None)?, 204, "")?;
                    assert!(
                        worker
                            .join()
                            .unwrap()
                            .unwrap_err()
                            .is::<crate::drive::UploadLocked>()
                    );
                } else {
                    reply(last, 200, &committed(&row, &bytes).to_string())?;
                    worker.join().unwrap()?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
fn locked_empty_put_rechecks_content_after_remount() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    row["cTag"] = json!("original-content");
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    let put = "PUT /v1.0/drives/test/items/abc/content";
    let err = run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        reply(receive(&server, put, Some("old"))?, 423, "")
    })?
    .unwrap_err();
    assert!(err.is::<crate::drive::UploadLocked>());
    drop(cache);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    row["eTag"] = json!("metadata");
    run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        let (request, headers, bytes) = read_request(&server, put, Some("old"))?;
        assert!(headers.contains("\r\nif-match: metadata\r\n"));
        assert!(bytes.is_empty());
        let mut saved = committed(&row, &bytes);
        saved["lastModifiedDateTime"] = json!(crate::utc_millis(file.metadata()?.modified()?));
        reply(request, 200, &saved.to_string())
    })??;
    Ok(())
}

#[test]
fn locked_upload_retries_metadata_changes_across_restart_and_repeated_locks() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    row["cTag"] = json!("\"c:abc,1\"");
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    file.write_all(b"edit")?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    let err = run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        session(&server, "first")?;
        reply(chunk(&server, "first", &mut Vec::new(), 4)?, 423, "")?;
        reply(receive(&server, "DELETE /v1.0/first", None)?, 204, "")
    })?
    .unwrap_err();
    assert!(err.is::<crate::drive::UploadLocked>());
    let (mut newer, working) = cache.working_copy("/file", true)?.unwrap();
    newer.write_all(b"newer edit")?;
    cache.enqueue("/file", &newer, Some(working))?;
    drop(cache);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    for tag in ["metadata1", "metadata2"] {
        assert_eq!(cache.pending()?[0].state, "locked");
        row["eTag"] = json!(tag);
        let result = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            let (post, headers, _) = read_request(
                &server,
                "POST /v1.0/drives/test/items/abc/createUploadSession",
                Some("old"),
            )?;
            assert!(headers.contains(&format!("\r\nif-match: {tag}\r\n")));
            if tag == "metadata1" {
                return reply(post, 423, "");
            }
            reply(
                post,
                200,
                &json!({"uploadUrl":format!("{GRAPH}/retry?sig=test")}).to_string(),
            )?;
            let mut bytes = Vec::new();
            let put = chunk(&server, "retry", &mut bytes, 11)?;
            assert_eq!(bytes, b"replacement");
            reply(put, 200, &committed(&row, &bytes).to_string())
        })?;
        if tag == "metadata1" {
            assert!(result.unwrap_err().is::<crate::drive::UploadLocked>());
            // Some editors save a new file and rename it over the locked one.
            let mut temp = cache.acquire(&graph, "/temp", None, true, true)?;
            temp.write_all(b"replacement")?;
            cache.enqueue("/temp", &temp, None)?;
            cache.release("/temp")?;
            let base = cache.queued("/file")?.unwrap().version;
            cache.retarget("/temp", "/file", base.as_ref())?;
            assert!(
                cache
                    .db
                    .lock()
                    .prepare("SELECT 1 FROM locked_content WHERE path='/file'")?
                    .exists([])?
            );
        } else {
            assert_eq!(result?.version.unwrap().etag, "saved");
        }
    }
    assert!(cache.pending()?.is_empty());
    assert!(
        !cache
            .db
            .lock()
            .prepare("SELECT 1 FROM locked_content")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn locked_upload_rejects_changed_or_unverifiable_targets() -> Result<()> {
    for (key, value) in [
        ("id", json!("other")),
        ("name", json!("File")),
        ("size", json!(4)),
        ("cTag", json!("different")),
        ("cTag", Value::Null),
        ("cTag", json!("*")),
        ("eTag", json!("*")),
    ] {
        let (server, graph, mut row) = upload_fixture()?;
        row["name"] = json!("file");
        row["cTag"] = json!("original-content");
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        cache
            .acquire(&graph, "/file", Some(&item(&row)?), true, true)?
            .write_all(b"edit")?;
        let err = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            let post = receive(
                &server,
                "POST /v1.0/drives/test/items/abc/createUploadSession",
                Some("old"),
            )?;
            reply(post, 423, "")
        })?
        .unwrap_err();
        assert!(err.is::<crate::drive::UploadLocked>());
        row["eTag"] = json!("new");
        row[key] = value;
        let result = run_upload(&cache, &graph, &server, || destination(&server, &row))?;
        assert!(result.is_err());
        assert_eq!(cache.pending()?[0].state, "conflict");
    }
    Ok(())
}

#[test]
fn foreground_lock_check_requires_confirmed_absence_and_skips_throttle_retries() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    for (code, body, absent) in [
        (429, "{}", false),
        (404, "invalid", false),
        (404, r#"{"error":{"code":"other"}}"#, false),
        (404, r#"{"error":{"code":"itemNotFound"}}"#, true),
    ] {
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                graph.lock_exists("/file")
            });
            let get = receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?;
            reply(get, code, body)?;
            let result = worker.join().unwrap();
            if absent {
                assert!(!result?);
            } else {
                assert!(result.is_err());
            }
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            server.set_nonblocking(false)?;
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn final_upload_check_accepts_only_unchanged_content_on_the_same_file() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    row["cTag"] = json!("\"c:abc,1\"");
    let version = item(&row)?.version.unwrap();
    let content = UploadContent::from_row(&row).unwrap();
    let addr = server.local_addr()?;
    for (field, value, accepted) in [
        ("cTag", row["cTag"].clone(), true),
        ("cTag", json!("\"c:abc,2\""), false),
        ("cTag", Value::Null, false),
        ("cTag", json!("*"), false),
        ("id", json!("other"), false),
        ("name", json!("File"), false),
        ("name", Value::Null, false),
        ("size", json!(4), false),
        ("folder", json!({}), false),
        ("remoteItem", json!({}), false),
        ("deleted", json!({}), false),
    ] {
        let mut next = row.clone();
        next["eTag"] = json!("new");
        next[field] = value;
        let result = std::thread::scope(|s| -> Result<_> {
            let worker = s.spawn(|| {
                LOOPBACK.set(Some(addr));
                graph.check_commit("/file", Some(&version), None, Some(&content))
            });
            destination(&server, &next)?;
            Ok(worker.join().unwrap())
        })?;
        if accepted {
            result?;
        } else {
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error),
                Some(libc::ESTALE),
                "{field}"
            );
        }
    }
    Ok(())
}

#[test]
fn empty_put_does_not_replay_stale_if_match_after_metadata_change() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    row["cTag"] = json!("\"c:abc,1\"");
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    let err = run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        let (mut put, headers, bytes) = read_request(
            &server, "PUT /v1.0/drives/test/items/abc/content", Some("old"),
        )?;
        assert!(headers.contains("\r\nif-match: original\r\n"));
        assert!(bytes.is_empty());
        put.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        drop(put);
        row["eTag"] = json!("metadata");
        destination(&server, &row)
    })?.unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error),
        Some(libc::ESTALE)
    );
    assert_eq!(cache.pending()?[0].state, "conflict");
    Ok(())
}

#[test]
fn multipart_upload_keeps_initial_if_match_across_metadata_change() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    row["cTag"] = json!("\"c:abc,1\"");
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let bytes = vec![42; CHUNK + 1];
    cache
        .acquire(&graph, "/file", Some(&item(&row)?), true, true)?
        .write_all(&bytes)?;
    let mut next = row.clone();
    next["eTag"] = json!("metadata");
    let saved = run_upload(&cache, &graph, &server, || {
        destination(&server, &row)?;
        session(&server, "parts")?;
        let mut uploaded = Vec::new();
        let first = chunk(&server, "parts", &mut uploaded, bytes.len())?;
        reply(
            first,
            202,
            &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
        )?;
        destination(&server, &next)?;
        let last = chunk(&server, "parts", &mut uploaded, bytes.len())?;
        assert!(uploaded == bytes);
        reply(last, 200, &committed(&next, &uploaded).to_string())
    })??;
    assert_eq!(saved.version.unwrap().etag, "saved");
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn reconnect_uses_authenticated_metadata_and_honors_throttling() -> Result<()> {
    let (server, mut graph, _) = upload_fixture()?;
    graph.root = graph.by_id("restricted");
    let addr = server.local_addr()?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            graph.probe_connection()
        });
        let mut get = receive(
            &server,
            "GET /v1.0/drives/test/items/restricted",
            Some("old"),
        )?;
        write!(
            get,
            "HTTP/1.1 503 Busy\r\nRetry-After: 77\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        drop(get);
        let err = worker.join().unwrap().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::RetryAfter>().unwrap().0,
            Duration::from_secs(77)
        );
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            graph.probe_connection()
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/items/restricted",
                Some("old"),
            )?,
            503,
            "{}",
        )?;
        assert_eq!(
            worker
                .join()
                .unwrap()
                .unwrap_err()
                .downcast_ref::<crate::drive::RetryAfter>()
                .unwrap()
                .0,
            Duration::ZERO
        );
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            graph.probe_connection()
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/items/restricted",
                Some("old"),
            )?,
            200,
            r#"{"id":"root"}"#,
        )?;
        worker.join().unwrap()
    })
}

#[test]
fn mounted_throttle_does_not_wait_for_unfinished_body() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            let result = crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"));
            let _ = tx.send(result);
        });
        destination(&server, &row)?;
        let mut put = receive(
            &server,
            "PUT /v1.0/drives/test/items/abc/content",
            Some("old"),
        )?;
        put.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 2\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{")?;
        let err = rx.recv_timeout(Duration::from_secs(2))?.unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::UploadDeferred>()
                .unwrap()
                .0,
            Duration::from_secs(2)
        );
        drop(put);
        Ok(())
    })
}

#[test]
fn memory_only_mount_resumes_after_interrupted_chunk() -> Result<()> {
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    let data = vec![42; CHUNK + 1];
    file.write_all(&data)?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    std::thread::scope(|scope| -> Result<()> {
        let upload = || {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
        };
        let first = scope.spawn(upload);
        destination(&server, &row)?;
        session(&server, "memory")?;
        let mut bytes = Vec::new();
        drop(chunk(&server, "memory", &mut bytes, data.len())?);
        assert!(
            first
                .join()
                .unwrap()
                .unwrap_err()
                .is::<crate::drive::UploadDeferred>()
        );
        assert_eq!(cache.pending()?[0].state, "queued");
        let locked = scope.spawn(upload);
        destination(&server, &row)?;
        reply(receive(&server, "GET /v1.0/memory", None)?, 423, "")?;
        assert!(
            locked
                .join()
                .unwrap()
                .unwrap_err()
                .is::<crate::drive::UploadLocked>()
        );
        assert_eq!(cache.pending()?[0].state, "locked");
        let second = scope.spawn(upload);
        destination(&server, &row)?;
        reply(
            receive(&server, "GET /v1.0/memory", None)?,
            200,
            &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
        )?;
        destination(&server, &row)?;
        let last = chunk(&server, "memory", &mut bytes, data.len())?;
        reply(last, 200, &committed(&row, &bytes).to_string())?;
        second.join().unwrap()?;
        assert!(bytes == data);
        assert!(graph.memory_sessions.lock().is_empty());
        Ok(())
    })
}

#[test]
fn mounted_session_resume_and_token_refresh_preserve_delays() -> Result<()> {
    let (server, mut graph, row) = upload_fixture()?;
    graph.sessions = Some(Sessions::mock());
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    file.write_all(&vec![42; CHUNK + 1])?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    for stage in ["create", "resume", "refresh"] {
        if stage == "refresh" {
            graph.auth.lock().tokens.expires_in = 1;
        }
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file").map(drop))
            });
            let mut request = if stage == "refresh" {
                receive(&server, "POST /token", None)?
            } else {
                destination(&server, &row)?;
                if stage == "create" {
                    reply(receive(&server,"POST /v1.0/drives/test/items/abc/createUploadSession",Some("old"))?,200,&json!({"uploadUrl":format!("{GRAPH}/resume?sig=test"),"expirationDateTime":"2099-01-01T00:00:00Z"}).to_string())?;
                    chunk(&server, "resume", &mut Vec::new(), CHUNK + 1)?
                } else {
                    receive(&server, "GET /v1.0/resume", None)?
                }
            };
            write!(
                request,
                "HTTP/1.1 429 Busy\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            drop(request);
            let err = worker.join().unwrap().unwrap_err();
            if stage == "refresh" {
                assert_eq!(err.downcast_ref::<Issue>(), Some(&Issue::Temporary));
                cache.queue_delete("/old", false, item(&row)?.version.as_ref().unwrap())?;
                let delete = cache.claim_delete("/old")?.unwrap();
                let blocked = delete.send(&graph, "/old").unwrap_err();
                let delay = blocked
                    .downcast_ref::<crate::drive::NamespaceDeferred>()
                    .unwrap();
                assert!(!delay.0.is_zero() && delay.0 <= Duration::from_secs(2));
                cache.defer_delete("/old")?;
                assert!(cache.delete_ready("/old")?);
                graph.health.network.manager(Some(false));
                graph.health.network.manager(Some(true));
                let blocked = graph.probe_connection().unwrap_err();
                assert!(blocked.is::<crate::drive::RetryAfter>());
                assert_eq!(blocked.downcast_ref::<Issue>(), Some(&Issue::Temporary));
            }
            assert_eq!(
                err.downcast_ref::<crate::drive::UploadDeferred>()
                    .unwrap()
                    .0,
                Duration::from_secs(2)
            );
            assert_eq!(cache.pending()?[0].state, "queued");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn unsent_puts_and_short_preflight_throttles_return_to_queue() -> Result<()> {
    let (server, http, _) = setup()?;
    let address = server.local_addr()?;
    drop(server);
    for op in ["upload_chunk", "upload_empty"] {
        let err = crate::writeback::with_queue_retry(|| {
            send(op, http.put(format!("http://{address}")), |r, _| {
                Ok((r, None))
            })
        })
        .unwrap_err();
        assert!(err.is::<crate::drive::UploadDeferred>(), "{err:#}");
    }
    let (server, graph, row) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    cache.enqueue("/file", &file, None)?;
    cache.release("/file")?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
        });
        receive(&server,"GET /v1.0/drives/test/root:/file",Some("old"))?.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        let err = worker.join().unwrap().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::UploadDeferred>()
                .unwrap()
                .0,
            Duration::from_secs(1)
        );
        assert_eq!(cache.pending()?[0].state, "queued");
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })
}

#[test]
fn disconnected_delete_preserves_preflight_and_refusal_delays() -> Result<()> {
    for (preflight, status) in [(true, 429), (false, 429), (true, 504)] {
        let (server, graph, row) = upload_fixture()?;
        let addr = server.local_addr()?;
        let version = item(&row)?.version.unwrap();
        std::thread::scope(|scope| -> Result<()> {
            let work = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                graph.remove_file("/file", &version)
            });
            let mut request = if preflight {
                receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?
            } else {
                destination(&server, &row)?;
                receive(&server, "DELETE /v1.0/drives/test/items/abc", Some("old"))?
            };
            graph.health.network.manager(Some(false));
            write!(
                request,
                "HTTP/1.1 {status} Busy\r\nRetry-After: 90\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            let err = work.join().unwrap().unwrap_err();
            assert_eq!(
                err.downcast_ref::<crate::drive::NamespaceDeferred>()
                    .unwrap()
                    .0,
                Duration::from_secs(90)
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn interrupted_delete_preflight_defers_only_transport_errors() -> Result<()> {
    for length in [1, 10] {
        let (server, graph, row) = upload_fixture()?;
        graph.health.network.enable_for_test();
        let addr = server.local_addr()?;
        let version = item(&row)?.version.unwrap();
        std::thread::scope(|scope| -> Result<()> {
            let work = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                graph.remove_file("/file", &version)
            });
            let mut request = receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?;
            write!(
                request,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{{"
            )?;
            drop(request);
            let err = work.join().unwrap().unwrap_err();
            assert_eq!(
                err.is::<crate::drive::NamespaceDeferred>(),
                length > 1,
                "{err:?}"
            );
            assert_eq!(graph.disconnected(), length > 1);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn unsent_namespace_changes_remain_queued() -> Result<()> {
    let (_server, graph, row) = upload_fixture()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    graph.health.network.manager(Some(false));
    let original = item(&row)?;
    cache.queue_move("/file", "/dir/renamed", &original, Some("parent"))?;
    let err = cache
        .transfer_move(&graph, "/dir/renamed", false)
        .unwrap_err();
    assert!(err.is::<crate::drive::NamespaceDeferred>());
    assert_eq!(cache.pending_moves()?[0].state, "queued");
    cache.queue_folder("/new")?;
    for prior in ["queued", "pending"] {
        cache
            .db
            .lock()
            .execute("UPDATE pending_dirs SET state=? WHERE path='/new'", [prior])?;
        let claim = cache.claim_folder("/new")?.unwrap();
        let err = cache
            .reconcile_folder(&graph, "/new", Some(claim), |_, _| unreachable!())
            .unwrap_err();
        assert_eq!(
            err.is::<crate::drive::NamespaceDeferred>(),
            prior == "queued"
        );
        assert_eq!(cache.pending_folders()?[0].1, prior);
    }
    cache.queue_delete("/old", false, original.version.as_ref().unwrap())?;
    let delete = cache.claim_delete("/old")?.unwrap();
    let err = delete.send(&graph, "/old").unwrap_err();
    assert!(err.is::<crate::drive::NamespaceDeferred>());
    cache.defer_delete("/old")?;
    assert!(cache.delete_ready("/old")?);
    Ok(())
}

#[test]
fn uncertain_final_put_retries_only_after_confirmed_offset() -> Result<()> {
    for (long_delay, timeout) in [(false, false), (true, false), (false, true)] {
        let (server, mut graph, row) = upload_fixture()?;
        if timeout {
            graph.health.network.enable_for_test();
            graph.http = Client::builder()
                .no_proxy()
                .timeout(Duration::from_millis(500))
                .build()?;
        }
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
        file.write_all(b"new")?;
        cache.enqueue("/file", &file, None)?;
        cache.release("/file")?;
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
            });
            destination(&server, &row)?;
            session(&server, "last")?;
            let mut first = chunk(&server, "last", &mut Vec::new(), 3)?;
            if long_delay {
                first.write_all(b"HTTP/1.1 503 Busy\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                drop(first);
                assert!(
                    !worker
                        .join()
                        .unwrap()
                        .unwrap_err()
                        .is::<crate::drive::UploadDeferred>()
                );
                assert_eq!(cache.pending()?[0].state, "pending");
            } else {
                // Keep the socket open without headers for the timeout case.
                let _stalled = timeout.then_some(first);
                let mut check = receive(&server, "GET /v1.0/last", None)?;
                if !timeout {
                    check.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                }
                drop(check);
                reply(
                    receive(&server, "GET /v1.0/last", None)?,
                    200,
                    r#"{"nextExpectedRanges":["0-"]}"#,
                )?;
                destination(&server, &row)?;
                let mut uploaded = Vec::new();
                let put = chunk(&server, "last", &mut uploaded, 3)?;
                assert_eq!(uploaded, b"new");
                reply(put, 200, &committed(&row, &uploaded).to_string())?;
                worker.join().unwrap()?;
                assert!(cache.pending()?.is_empty());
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
fn temporary_authorization_failure_defers_only_unsent_puts() -> Result<()> {
    let (server, http, _) = setup()?;
    for operation in ["upload_chunk", "upload_empty"] {
        for issue in [Issue::Temporary, Issue::SignIn] {
            let result = send(
                operation,
                http.put(format!("http://{}", server.local_addr()?)),
                |_, _| Err(anyhow::anyhow!("authorization failed").context(issue)),
            );
            assert_eq!(
                result.unwrap_err().is::<crate::drive::UploadDeferred>(),
                issue == Issue::Temporary
            );
        }
    }
    Ok(())
}

#[test]
fn queued_creation_survives_remote_parent_deletion_before_upload() -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    cache
        .db
        .lock()
        .execute("INSERT INTO members VALUES('/','nested','original',1)", [])?;
    let path = "/nested/file";
    let mut file = cache.acquire(&graph, path, None, true, true)?;
    file.write_all(b"local draft")?;
    cache.enqueue(path, &file, None)?;
    drop(file);
    cache.release(path)?;

    // A refresh has already removed the folder from the visible tree.
    cache.store_directory("/", &Listing::new())?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, path))
        });
        for target in ["nested/file", "nested"] {
            let request = format!("GET /v1.0/drives/test/root:/{target}");
            reply(receive(&server, &request, Some("old"))?, 404, "{}")?;
        }
        assert!(worker.join().unwrap().is_err());
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })?;
    drop(cache);

    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let pending = cache.pending()?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].path, path);
    assert_eq!(pending[0].state, "conflict");
    let flagged = || {
        cache.db.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM upload_parent_conflicts WHERE path=?)",
            [path],
            |row| row.get::<_, bool>(0),
        )
    };
    assert!(flagged()?);
    let rescued = tmp.path().join("rescued");
    cache.rescue(path, &rescued)?;
    assert!(!flagged()?);
    assert_eq!(std::fs::read(rescued)?, b"local draft");
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn queued_creation_rejects_replaced_parent_after_reopen() -> Result<()> {
    for (collision, folder) in [(false, "nested"), (true, "nested"), (true, "Nested")] {
        replaced_parent_after_reopen(collision, folder)?;
    }
    Ok(())
}

fn replaced_parent_after_reopen(collision: bool, folder: &str) -> Result<()> {
    let (server, graph, _) = upload_fixture()?;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    cache
        .db
        .lock()
        .execute("INSERT INTO members VALUES('/','nested','original',1)", [])?;
    let mut file = cache.acquire(&graph, "/nested/temp", None, true, true)?;
    file.write_all(b"private")?;
    cache.enqueue("/nested/temp", &file, None)?;
    cache.release("/nested/temp")?;
    cache
        .db
        .lock()
        .execute("UPDATE members SET id='replacement'", [])?;
    let path = "/nested/file";
    let occupied = Version {
        id: "other".into(),
        etag: "v1".into(),
    };
    assert!(
        cache
            .retarget("/nested/temp", path, Some(&occupied))
            .is_err()
    );
    let other = cache.acquire(&graph, "/nested/other", None, true, true)?;
    cache.enqueue("/nested/other", &other, None)?;
    cache.release("/nested/other")?;
    assert!(
        cache
            .retarget("/nested/temp", "/nested/other", None)
            .is_err()
    );
    cache
        .db
        .lock()
        .execute("UPDATE members SET id='original'", [])?;
    assert!(
        cache
            .retarget("/nested/temp", "/nested/other", None)
            .is_err()
    );
    cache.retarget("/nested/temp", path, None)?;
    drop(cache);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, path))
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/nested/file",
                Some("old"),
            )?,
            if collision { 200 } else { 404 },
            if collision {
                r#"{"id":"other","name":"file","file":{},"eTag":"v1","size":4}"#
            } else {
                "{}"
            },
        )?;
        reply(
            receive(&server, "GET /v1.0/drives/test/root:/nested", Some("old"))?,
            200,
            &json!({"id":"replacement","name":folder,"folder":{}}).to_string(),
        )?;
        assert!(worker.join().unwrap().is_err());
        let pending = cache.pending()?;
        assert_eq!(pending[0].state, "conflict");
        assert!(
            cache
                .db
                .lock()
                .prepare("SELECT 1 FROM upload_parent_conflicts WHERE path=?")?
                .exists([path])?
        );
        assert_eq!(
            std::fs::read(cache.blobs.join(&pending[0].blob))?,
            b"private"
        );
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })
}

#[test]
fn multipart_retarget_never_reuses_original_folder_session() -> Result<()> {
    for remembered in [false, true] {
        let (server, mut graph, _) = upload_fixture()?;
        graph.sessions = remembered.then(Sessions::mock);
        let addr = server.local_addr()?;
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        cache
            .db
            .lock()
            .execute("INSERT INTO members VALUES('/','nested','original',1)", [])?;
        let path = "/nested/file";
        let mut file = cache.acquire(&graph, path, None, true, true)?;
        file.write_all(&vec![42; CHUNK + 1])?;
        cache.enqueue(path, &file, None)?;
        cache.release(path)?;
        for id in ["original", "replacement"] {
            if id == "replacement" {
                cache.retarget(path, "/other", None)?;
                cache
                    .db
                    .lock()
                    .execute("UPDATE members SET id='replacement'", [])?;
                cache.retarget("/other", path, None)?;
            }
            std::thread::scope(|scope| -> Result<()> {
                let worker = scope.spawn(|| {
                    LOOPBACK.set(Some(addr));
                    crate::writeback::with_queue_retry(|| cache.upload(&graph, path))
                });
                reply(
                    receive(
                        &server,
                        "GET /v1.0/drives/test/root:/nested/file",
                        Some("old"),
                    )?,
                    404,
                    "{}",
                )?;
                reply(
                    receive(&server, "GET /v1.0/drives/test/root:/nested", Some("old"))?,
                    200,
                    &json!({"id":id,"name":"nested","folder":{}}).to_string(),
                )?;
                let post = receive(
                    &server,
                    &format!("POST /v1.0/drives/test/items/{id}:/file:/createUploadSession"),
                    Some("old"),
                )?;
                reply(post,200,&json!({"uploadUrl":format!("{GRAPH}/{id}?sig=test"),"expirationDateTime":"2099-01-01T00:00:00Z"}).to_string())?;
                drop(chunk(&server, id, &mut Vec::new(), CHUNK + 1)?);
                assert!(
                    worker
                        .join()
                        .unwrap()
                        .unwrap_err()
                        .is::<crate::drive::UploadDeferred>()
                );
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
fn multipart_creation_rechecks_parent_before_final_chunk() -> Result<()> {
    let (server, mut graph, _) = upload_fixture()?;
    graph.sessions = Some(Sessions::mock());
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    cache
        .db
        .lock()
        .execute("INSERT INTO members VALUES('/','nested','original',1)", [])?;
    let path = "/nested/file";
    let mut file = cache.acquire(&graph, path, None, true, true)?;
    file.write_all(&vec![42; CHUNK + 1])?;
    cache.enqueue(path, &file, None)?;
    cache.release(path)?;
    std::thread::scope(|scope| -> Result<()> {
        let upload = || {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, path))
        };
        let worker = scope.spawn(upload);
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/nested/file",
                Some("old"),
            )?,
            404,
            "{}",
        )?;
        let parent = || receive(&server, "GET /v1.0/drives/test/root:/nested", Some("old"));
        reply(
            parent()?,
            200,
            r#"{"id":"original","name":"nested","folder":{}}"#,
        )?;
        reply(
            receive(
                &server,
                "POST /v1.0/drives/test/items/original:/file:/createUploadSession",
                Some("old"),
            )?,
            200,
            &json!({"uploadUrl":format!("{GRAPH}/nested?sig=test"),"expirationDateTime":"2099-01-01T00:00:00Z"}).to_string(),
        )?;
        reply(
            chunk(&server, "nested", &mut Vec::new(), CHUNK + 1)?,
            202,
            // An incomplete reply leaves recovery restricted to this session.
            "{}",
        )?;
        assert!(worker.join().unwrap().is_err());
        assert_eq!(cache.pending()?[0].state, "pending");
        let worker = scope.spawn(upload);
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/nested/file",
                Some("old"),
            )?,
            404,
            "{}",
        )?;
        reply(parent()?, 423, "")?;
        assert!(
            worker
                .join()
                .unwrap()
                .unwrap_err()
                .is::<crate::drive::UploadLocked>()
        );
        assert_eq!(cache.pending()?[0].state, "pending");
        let worker = scope.spawn(upload);
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/nested/file",
                Some("old"),
            )?,
            404,
            "{}",
        )?;
        reply(
            parent()?,
            200,
            r#"{"id":"original","name":"nested","folder":{}}"#,
        )?;
        reply(
            receive(&server, "GET /v1.0/nested", None)?,
            200,
            &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
        )?;
        reply(parent()?, 404, "{}")?;
        assert!(worker.join().unwrap().is_err());
        assert_eq!(cache.pending()?[0].state, "conflict");
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })
}

#[test]
fn unbound_nested_create_keeps_delay_but_stays_pending_after_manual_sync() -> Result<()> {
    let (server, mut graph, _) = upload_fixture()?;
    graph.shared_writes = true;
    let addr = server.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&graph)?;
    let path = "/nested/file";
    let file = cache.acquire(&graph, path, None, true, true)?;
    cache.enqueue(path, &file, None)?;
    cache.release(path)?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            cache.upload(&graph, path)
        });
        reply(
            receive(
                &server,
                "GET /v1.0/drives/test/root:/nested/file",
                Some("old"),
            )?,
            404,
            "{}",
        )?;
        receive(&server,"GET /v1.0/drives/test/root:/nested",Some("old"))?.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        let err = worker.join().unwrap().unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::drive::UploadDeferred>()
                .unwrap()
                .0,
            Duration::from_secs(120)
        );
        assert_eq!(cache.pending()?[0].state, "pending");
        Ok(())
    })?;
    drop(cache);
    let reopened = Cache::open(&tmp.path().join("state"), 0)?;
    reopened.bind(&graph)?;
    assert!(reopened.queued(path)?.is_none());
    Ok(())
}

#[test]
fn precommit_disconnect_requeues_but_denial_and_unknown_commit_do_not() -> Result<()> {
    use crate::drive::UploadDeferred;
    for outcome in ["disconnect", "throttle", "denial", "uncertain"] {
        let (server, graph, row) = upload_fixture()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
        file.write_all(b"saved bytes")?;
        cache.enqueue("/file", &file, None)?;
        cache.release("/file")?;
        let result = run_upload(&cache, &graph, &server, || {
            if outcome == "throttle" {
                let mut get = receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?;
                write!(
                    get,
                    "HTTP/1.1 429 Busy\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
                return Ok(());
            }
            if outcome == "denial" {
                return reply(
                    receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?,
                    403,
                    "{}",
                );
            }
            destination(&server, &row)?;
            if outcome == "disconnect" {
                drop(receive(
                    &server,
                    "POST /v1.0/drives/test/items/abc/createUploadSession",
                    Some("old"),
                )?);
                return Ok(());
            }
            session(&server, "commit")?;
            let mut bytes = Vec::new();
            drop(chunk(&server, "commit", &mut bytes, 11)?);
            assert_eq!(bytes, b"saved bytes");
            reply(receive(&server, "GET /v1.0/commit", None)?, 404, "{}")
        })?;
        let err = result.err().context("expected failed upload")?;
        let retry = matches!(outcome, "disconnect" | "throttle");
        assert_eq!(err.is::<UploadDeferred>(), retry, "{outcome}: {err:#}");
        if outcome == "throttle" {
            assert_eq!(
                err.downcast_ref::<UploadDeferred>().unwrap().0,
                Duration::from_secs(120)
            );
        }
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let pending = cache.pending()?;
        assert_eq!(pending[0].state, if retry { "queued" } else { "pending" });
        assert_eq!(
            std::fs::read(cache.blobs.join(&pending[0].blob))?,
            b"saved bytes"
        );
    }
    Ok(())
}

#[test]
fn interrupted_bodies_and_multipart_throttles_only_defer_before_commit() -> Result<()> {
    fn truncated(mut stream: TcpStream) -> Result<()> {
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 80\r\nConnection: close\r\n\r\n{")?;
        Ok(())
    }
    fn throttle(mut stream: TcpStream, seconds: u32) -> Result<()> {
        write!(
            stream,
            "HTTP/1.1 429 Busy\r\nRetry-After: {seconds}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        Ok(())
    }
    for stage in [
        "metadata",
        "session",
        "intermediate",
        "chunk throttle",
        "empty throttle",
        "single throttle",
        "final throttle",
        "check throttle",
        "guard throttle",
        "final",
        "exhausted",
    ] {
        let (server, graph, row) = upload_fixture()?;
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
        let total = match stage {
            "empty throttle" => 0,
            "single throttle" => 1,
            _ => CHUNK + 1,
        };
        file.write_all(&vec![42; total])?;
        cache.enqueue("/file", &file, None)?;
        cache.release("/file")?;
        let err = run_upload(&cache, &graph, &server, || {
            let get = || receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"));
            if stage == "metadata" {
                return truncated(get()?);
            }
            destination(&server, &row)?;
            if total == 0 {
                return throttle(
                    receive(
                        &server,
                        "PUT /v1.0/drives/test/items/abc/content",
                        Some("old"),
                    )?,
                    120,
                );
            }
            if stage == "session" {
                return truncated(receive(
                    &server,
                    "POST /v1.0/drives/test/items/abc/createUploadSession",
                    Some("old"),
                )?);
            }
            session(&server, "parts")?;
            let mut uploaded = Vec::new();
            let first = chunk(&server, "parts", &mut uploaded, total)?;
            match stage {
                "intermediate" => return truncated(first),
                "chunk throttle" | "single throttle" => return throttle(first, 120),
                "exhausted" => {
                    drop(first);
                    for _ in 0..3 {
                        reply(
                            receive(&server, "GET /v1.0/parts", None)?,
                            200,
                            r#"{"nextExpectedRanges":["0-"]}"#,
                        )?;
                        drop(chunk(&server, "parts", &mut Vec::new(), total)?);
                    }
                    return Ok(());
                }
                _ => {}
            }
            reply(
                first,
                202,
                &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
            )?;
            if stage == "check throttle" {
                return throttle(get()?, 120);
            }
            destination(&server, &row)?;
            let last = chunk(&server, "parts", &mut uploaded, total)?;
            if stage == "final throttle" {
                return throttle(last, 120);
            }
            if stage == "guard throttle" {
                throttle(last, 0)?;
                return throttle(get()?, 120);
            }
            truncated(last)
        })?
        .unwrap_err();
        let deferred = err.downcast_ref::<crate::drive::UploadDeferred>();
        assert_eq!(deferred.is_some(), stage != "final", "{stage}: {err:#}");
        if stage.ends_with("throttle") {
            assert_eq!(deferred.unwrap().0, Duration::from_secs(120));
        }
        assert_eq!(
            cache.pending()?[0].state,
            if stage == "final" {
                "pending"
            } else {
                "queued"
            }
        );
    }
    Ok(())
}

#[test]
fn lost_chunk_response_resumes_at_confirmed_offset_without_duplicate_bytes() -> Result<()> {
    for unavailable in [false, true] {
        let (server, graph, row) = upload_fixture()?;
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&graph)?;
        let mut bytes = vec![42; CHUNK];
        bytes.extend_from_slice(b"distinct final bytes");
        cache
            .acquire(&graph, "/file", Some(&item(&row)?), true, true)?
            .write_all(&bytes)?;
        let mut uploaded = Vec::new();
        let saved = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            session(&server, "first")?;
            let first = chunk(&server, "first", &mut uploaded, bytes.len())?;
            if unavailable {
                reply(first, 503, "{}")?;
            } else {
                drop(first);
            }
            let probe = receive(&server, "GET /v1.0/first", None)?;
            reply(
                probe,
                200,
                &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
            )?;
            destination(&server, &row)?;
            let put = chunk(&server, "first", &mut uploaded, bytes.len())?;
            reply(put, 200, &committed(&row, &uploaded).to_string())
        })??;
        assert!(uploaded == bytes);
        assert_eq!(saved.version.unwrap().etag, "saved");
        assert!(cache.pending()?.is_empty());
    }
    Ok(())
}

#[test]
fn vanished_session_after_lost_final_response_rechecks_destination_on_restart() -> Result<()> {
    enum Outcome {
        Committed,
        Expired,
        CompetingEdit,
        Replaced,
    }
    use Outcome::*;
    for outcome in [Committed, Expired, CompetingEdit, Replaced] {
        let (server, graph, row) = upload_fixture()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let bytes = b"acknowledged edit";
        cache
            .acquire(&graph, "/file", Some(&item(&row)?), true, true)?
            .write_all(bytes)?;
        let mut remote = b"old".to_vec();
        let mut version = row.clone();
        let failure = run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            session(&server, "first")?;
            let mut staged = Vec::new();
            let put = chunk(&server, "first", &mut staged, bytes.len())?;
            assert_eq!(staged, bytes);
            match outcome {
                Committed => {
                    remote = staged;
                    version = committed(&row, &remote);
                }
                Expired => {}
                Replaced => {
                    // Same name, size and eTag: only the item ID changed.
                    remote = b"new".to_vec();
                    version["id"] = json!("replacement");
                }
                CompetingEdit => {
                    remote = b"another writer".to_vec();
                    version = committed(&row, &remote);
                    version["eTag"] = json!("competing");
                }
            }
            drop(put);
            reply(receive(&server, "GET /v1.0/first", None)?, 404, "{}")
        })?;
        assert_eq!(
            failure
                .err()
                .context("Unconfirmed upload marked successful")?
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error),
            Some(libc::ENOENT)
        );
        assert_eq!(cache.pending()?[0].state, "pending");
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let entries = cache.pending()?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, "pending");
        let retry = run_upload(&cache, &graph, &server, || {
            destination(&server, &version)?;
            if matches!(outcome, Expired) {
                session(&server, "replacement")?;
                let mut staged = Vec::new();
                let put = chunk(&server, "replacement", &mut staged, bytes.len())?;
                remote = staged;
                reply(put, 200, &committed(&row, &remote).to_string())?;
            }
            Ok(())
        })?;
        match outcome {
            CompetingEdit => assert_eq!(remote, b"another writer"),
            Replaced => assert_eq!(remote, b"new"),
            _ => assert_eq!(remote, bytes),
        }
        if !matches!(outcome, Expired) {
            assert_eq!(
                retry
                    .err()
                    .context("Changed version was overwritten")?
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error),
                Some(libc::ESTALE)
            );
            assert_eq!(cache.pending()?[0].state, "conflict");
            let rescued = tmp.path().join("rescued");
            cache.rescue("/file", &rescued)?;
            assert_eq!(std::fs::read(rescued)?, bytes);
            assert!(cache.pending()?.is_empty());
        } else {
            assert_eq!(retry?.version.unwrap().etag, "saved");
            assert!(cache.pending()?.is_empty());
        }
    }
    Ok(())
}

fn editor_cache(state: &Path, graph: &Graph, row: &Value) -> Result<Cache> {
    let cache = Cache::open(state, 16 * 1024 * 1024)?;
    cache.bind(graph)?;
    let original = item(row)?;
    cache.store_directory("/", &Listing::from([("file".into(), original.clone())]))?;
    let mut staged = tempfile::NamedTempFile::new_in(&cache.blobs)?;
    staged.write_all(b"old")?;
    cache.install("/file", Some(&original), false, staged)?;
    cache.release("/file")?;
    Ok(cache)
}

#[test]
fn editor_save_survives_suspend_and_access_changes() -> Result<()> {
    use crate::fs::Mount;
    use Outcome::*;

    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Unchanged,
        CompetingEdit,
        ReadRevoked,
        WriteRevoked,
    }

    for replace in [false, true] {
        for outcome in [Unchanged, CompetingEdit, ReadRevoked, WriteRevoked] {
            let (server, graph, mut row) = upload_fixture()?;
            row["name"] = json!("file");
            let tmp = tempfile::tempdir()?;
            let state = tmp.path().join("state");
            let cache = editor_cache(&state, &graph, &row)?;
            let original = item(&row)?;
            let saved = b"local revision";
            let auth = graph.auth.clone();
            let link = graph.health.network.clone();
            let addr = server.local_addr()?;
            // Confine the redirect to this mount and its background workers.
            let mount = std::thread::spawn(move || -> Result<Mount> {
                LOOPBACK.set(Some(addr));
                let mount =
                    Mount::new(Box::new(graph), cache, true, Duration::MAX)?.with_write_back()?;
                mount.queue_disconnected_save(saved, replace)?;
                Ok(mount)
            })
            .join()
            .unwrap()?;
            let pending = mount.cache.pending()?;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].path, "/file");
            assert_eq!(pending[0].state, "queued");
            assert_eq!(pending[0].version, original.version);
            assert_eq!(
                std::fs::read(mount.cache.blobs.join(&pending[0].blob))?,
                saved
            );

            // Only this fixture's token clock advances. The same mount and
            // write-back workers must recover without a restart or manual sync.
            assert!(link.disconnected());
            auth.lock().suspended = Duration::from_secs(12 * 3600);
            let mut remote = b"old".to_vec();
            if matches!(outcome, CompetingEdit) {
                remote = b"another writer".to_vec();
                row = committed(&row, &remote);
            }
            link.manager(Some(true));
            reply(receive(&server, "POST /token", None)?, 200, RENEWED)?;
            reply(
                receive(&server, "GET /v1.0/drives/test/root", Some("new"))?,
                200,
                r#"{"id":"root"}"#,
            )?;
            let get = receive(&server, "GET /v1.0/drives/test/root:/file", Some("new"))?;
            let denied = r#"{"error":{"code":"accessDenied"}}"#;
            match outcome {
                ReadRevoked => reply(get, 403, denied)?,
                CompetingEdit => reply(get, 200, &row.to_string())?,
                WriteRevoked | Unchanged => {
                    reply(get, 200, &row.to_string())?;
                    let (post, headers, _) = read_request(
                        &server,
                        "POST /v1.0/drives/test/items/abc/createUploadSession",
                        Some("new"),
                    )?;
                    assert!(headers.contains("\r\nif-match: original\r\n"));
                    if matches!(outcome, WriteRevoked) {
                        reply(post, 403, denied)?;
                    } else {
                        reply(
                            post,
                            200,
                            &json!({"uploadUrl": format!("{GRAPH}/wake?sig=test")}).to_string(),
                        )?;
                        let mut bytes = Vec::new();
                        let put = chunk(&server, "wake", &mut bytes, saved.len())?;
                        assert_eq!(bytes, saved);
                        remote = bytes;
                        reply(put, 200, &committed(&row, &remote).to_string())?;
                    }
                }
            }
            mount.wait_for_editor_save();
            assert!(!link.disconnected());
            let expected = match outcome {
                Unchanged => None,
                CompetingEdit => Some("conflict"),
                ReadRevoked | WriteRevoked => Some("pending"),
            };
            let pending = mount.cache.pending()?;
            assert_eq!(pending.len(), usize::from(expected.is_some()));
            assert_eq!(pending.first().map(|e| e.state.as_str()), expected);
            assert!(mount.auth_reporter()().is_none());
            drop(mount);
            server.set_nonblocking(true)?;
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );

            let cache = Cache::open(&state, 16 << 20)?;
            let (_, online, _) = upload_fixture()?;
            cache.bind(&online)?;
            let pending = cache.pending()?;
            if matches!(outcome, Unchanged) {
                assert_eq!(remote, saved);
                assert!(pending.is_empty());
                let uploaded = item(&committed(&row, saved))?;
                let file = cache.cached("/file", Some(&uploaded), false)?.unwrap();
                assert_eq!(std::io::read_to_string(file)?.as_bytes(), saved);
                cache.release("/file")?;
            } else {
                let conflict = matches!(outcome, CompetingEdit);
                assert_eq!(
                    remote,
                    if conflict {
                        &b"another writer"[..]
                    } else {
                        b"old"
                    }
                );
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0].path, "/file");
                assert_eq!(Some(pending[0].state.as_str()), expected);
                let rescue = tmp.path().join("rescued");
                cache.rescue("/file", &rescue)?;
                assert_eq!(std::fs::read(rescue)?, saved);
                assert!(cache.pending()?.is_empty());
            }
        }
    }
    Ok(())
}

#[test]
fn editor_upload_crash_between_fragments_or_before_final_reply() -> Result<()> {
    use crate::fs::Mount;
    use std::os::unix::process::ExitStatusExt;

    // Child does not reap itself on drop. Also clean up when a request
    // assertion panics or the fixture returns early with an I/O error.
    struct UploadChild(std::process::Child);
    impl Drop for UploadChild {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    const CHILD: &str = "ONEDRIVE_FUSE_TEST_UPLOAD_PORT";
    let (server, graph, mut row) = upload_fixture()?;
    row["name"] = json!("file");
    let mut bytes = vec![42; CHUNK];
    bytes.extend_from_slice(b"last editor fragment");
    if let Ok(port) = std::env::var(CHILD) {
        LOOPBACK.set(Some(([127, 0, 0, 1], port.parse::<u16>()?).into()));
        let cache = editor_cache(Path::new("state"), &graph, &row)?;
        let mount = if std::env::var_os("ONEDRIVE_FUSE_TEST_REPLACE").is_some() {
            Mount::new(cache.offline()?, cache, true, Duration::MAX)?.with_write_back()?
        } else {
            let (_, online, _) = upload_fixture()?;
            Mount::new(Box::new(online), cache, true, Duration::MAX)?
        };
        return mount.exercise_editor_upload(&bytes, &graph);
    }

    for replace in [false, true] {
        for commit in [false, true] {
            let tmp = tempfile::tempdir()?;
            let mut cmd = std::process::Command::new(std::env::current_exe()?);
            cmd.current_dir(tmp.path())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, server.local_addr()?.port().to_string())
                .env_remove("ONEDRIVE_FUSE_TEST_REPLACE");
            if replace {
                cmd.env("ONEDRIVE_FUSE_TEST_REPLACE", "1");
            }
            let mut child = UploadChild(cmd.spawn()?);
            let mut remote = b"old".to_vec();
            let mut version = row.clone();
            // Keep the connection open until SIGKILL. No error handler or
            // graceful shutdown can update the journal after this point.
            destination(&server, &row)?;
            session(&server, "interrupted")?;
            let mut staged = Vec::new();
            let first = chunk(&server, "interrupted", &mut staged, bytes.len())?;
            assert!(staged == bytes[..CHUNK]);
            reply(
                first,
                202,
                &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
            )?;
            let blocked = if commit {
                destination(&server, &row)?;
                let last = chunk(&server, "interrupted", &mut staged, bytes.len())?;
                assert!(staged == bytes);
                remote = staged;
                version = committed(&row, &remote);
                last
            } else {
                receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?
            };
            child.0.kill()?;
            let status = child.0.wait()?;
            drop(blocked);
            assert_eq!(status.signal(), Some(libc::SIGKILL));

            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            cache.bind(&graph)?;
            let pending = cache.pending()?;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].path, "/file");
            assert_eq!(pending[0].state, "pending");
            assert!(std::fs::read(cache.blobs.join(&pending[0].blob))? == bytes);
            let retry = run_upload(&cache, &graph, &server, || {
                destination(&server, &version)?;
                if commit {
                    return Ok(());
                }
                assert_eq!(remote, b"old");
                session(&server, "retry")?;
                let mut staged = Vec::new();
                let first = chunk(&server, "retry", &mut staged, bytes.len())?;
                reply(
                    first,
                    202,
                    &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
                )?;
                destination(&server, &row)?;
                let last = chunk(&server, "retry", &mut staged, bytes.len())?;
                remote = staged;
                reply(last, 200, &committed(&row, &remote).to_string())
            })?;
            if commit {
                assert!(retry.is_err());
                assert_eq!(cache.pending()?[0].state, "conflict");
                let rescue = tmp.path().join("recovered");
                cache.rescue("/file", &rescue)?;
                assert!(std::fs::read(rescue)? == bytes);
            } else {
                retry?;
            }
            assert!(remote == bytes);
            assert!(cache.pending()?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn remount_resumes_only_the_original_exclusive_upload() -> Result<()> {
    use crate::fs::Mount;
    use Outcome::*;
    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Missing,
        Empty,
        Expired,
        EmptyExpired,
        Competing,
        NameTaken,
        ChangedBlob,
        AmbiguousOffset,
        NoKeyring,
    }
    for outcome in [
        Missing,
        Empty,
        Expired,
        EmptyExpired,
        Competing,
        NameTaken,
        ChangedBlob,
        AmbiguousOffset,
        NoKeyring,
    ] {
        let (server, mut graph, mut row) = upload_fixture()?;
        graph.sessions = (!matches!(outcome, NoKeyring)).then(Sessions::mock);
        row["name"] = json!("file");
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&graph)?;
        let mut bytes = vec![42; CHUNK];
        bytes.extend_from_slice(b"last bytes");
        let mut file = cache.acquire(&graph, "/file", None, true, true)?;
        file.write_all(&bytes)?;
        cache.enqueue("/file", &file, None)?;
        drop(file);
        cache.release("/file")?;
        let absent = || {
            reply(
                receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?,
                404,
                "{}",
            )
        };
        let mut staged = Vec::new();
        let failure = run_upload(&cache, &graph, &server, || {
            absent()?;
            let (post, headers, body) = read_request(
                &server,
                "POST /v1.0/drives/test/root:/file:/createUploadSession",
                Some("old"),
            )?;
            assert!(headers.contains("\r\nif-none-match: *\r\n"));
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?["item"]["@microsoft.graph.conflictBehavior"],
                "fail"
            );
            let session = json!({
                "uploadUrl": format!("{GRAPH}/video?sig=test"),
                "expirationDateTime": "2099-01-01T00:00:00Z"
            });
            reply(post, 200, &session.to_string())?;
            let first = chunk(&server, "video", &mut staged, bytes.len())?;
            // The server kept the first fragment, but its progress reply was incomplete.
            reply(first, 202, "{}")
        })?;
        assert!(failure.is_err());
        let pending = cache.pending()?;
        assert_eq!(pending[0].state, "pending");
        if matches!(outcome, ChangedBlob) {
            bytes.push(1);
            std::fs::write(cache.blobs.join(&pending[0].blob), &bytes)?;
        }
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        if matches!(outcome, Expired) {
            // A 423 before the session probe must not authorize a new POST
            // when the subsequent remount discovers the session is gone.
            cache.bind(&graph)?;
            let addr = server.local_addr()?;
            std::thread::scope(|scope| -> Result<()> {
                let worker = scope.spawn(|| {
                    LOOPBACK.set(Some(addr));
                    crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
                });
                reply(
                    receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?,
                    423,
                    "",
                )?;
                assert!(
                    worker
                        .join()
                        .unwrap()
                        .unwrap_err()
                        .is::<crate::drive::UploadLocked>()
                );
                assert_eq!(cache.pending()?[0].state, "pending");
                Ok(())
            })?;
        }
        let mount = Mount::new(Box::new(graph), cache, true, Duration::ZERO)?;
        LOOPBACK.set(Some(server.local_addr()?));
        let mount = mount.with_write_back()?;
        LOOPBACK.set(None);
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| mount.recover_saved_files("/file"));
            match outcome {
                Empty | EmptyExpired | NameTaken => destination(&server, &committed(&row, b""))?,
                Competing => destination(&server, &row)?,
                NoKeyring => (),
                _ => absent()?,
            }
            if !matches!(outcome, Competing | ChangedBlob | NoKeyring) {
                let probe = receive(&server, "GET /v1.0/video", None)?;
                if matches!(outcome, Expired | EmptyExpired) {
                    reply(probe, 404, "{}")?;
                } else if matches!(outcome, AmbiguousOffset) {
                    reply(probe, 200, r#"{"nextExpectedRanges":["0-1","4-"]}"#)?;
                } else {
                    let range = if matches!(outcome, Empty) {
                        format!("{CHUNK}-{}", bytes.len() - 1)
                    } else {
                        format!("{CHUNK}-")
                    };
                    reply(
                        probe,
                        200,
                        &json!({"nextExpectedRanges":[range]}).to_string(),
                    )?;
                    let last = chunk(&server, "video", &mut staged, bytes.len())?;
                    assert!(staged == bytes);
                    if matches!(outcome, NameTaken) {
                        reply(last, 409, r#"{"error":{"code":"nameAlreadyExists"}}"#)?;
                    } else {
                        reply(last, 201, &committed(&row, &staged).to_string())?;
                    }
                }
            }
            worker.join().unwrap()?;
            Ok(())
        })?;
        server.set_nonblocking(true)?;
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let pending = mount.cache.pending()?;
        match outcome {
            Missing | Empty => assert!(pending.is_empty(), "{outcome:?}"),
            _ => {
                assert_eq!(pending.len(), 1);
                let expected =
                    if matches!(outcome, Expired | ChangedBlob | AmbiguousOffset | NoKeyring) {
                        "pending"
                    } else {
                        "conflict"
                    };
                assert_eq!(pending[0].state, expected, "{outcome:?}");
                assert!(std::fs::read(mount.cache.blobs.join(&pending[0].blob))? == bytes);
            }
        }
    }
    Ok(())
}

#[test]
fn remount_recovers_session_created_after_a_verified_lock_retry() -> Result<()> {
    let (server, mut graph, mut row) = upload_fixture()?;
    graph.sessions = Some(Sessions::mock());
    row["name"] = json!("file");
    row["cTag"] = json!("content");
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let bytes = vec![42; CHUNK + 1];
    let mut file = cache.acquire(&graph, "/file", Some(&item(&row)?), true, true)?;
    file.write_all(&bytes)?;
    cache.enqueue("/file", &file, None)?;
    drop(file);
    cache.release("/file")?;
    let post = "POST /v1.0/drives/test/items/abc/createUploadSession";
    assert!(
        run_upload(&cache, &graph, &server, || {
            destination(&server, &row)?;
            reply(receive(&server, post, Some("old"))?, 423, "")
        })?
        .unwrap_err()
        .is::<crate::drive::UploadLocked>()
    );
    row["eTag"] = json!("metadata");
    let mut staged = Vec::new();
    assert!(run_upload(&cache,&graph,&server,|| {
        destination(&server,&row)?;
        let (request, headers, _) = read_request(&server,post,Some("old"))?;
        assert!(headers.contains("\r\nif-match: metadata\r\n"));
        let session = json!({"uploadUrl":format!("{GRAPH}/retry?sig=test"),"expirationDateTime":"2099-01-01T00:00:00Z"});
        reply(request,200,&session.to_string())?;
        reply(chunk(&server,"retry",&mut staged,bytes.len())?,202,"{}")
    })?.is_err());
    assert_eq!(cache.pending()?[0].state, "pending");
    drop(cache);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&graph)?;
    let addr = server.local_addr()?;
    for locked_probe in [true, false] {
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| {
                LOOPBACK.set(Some(addr));
                crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
            });
            destination(&server, &row)?;
            let probe = receive(&server, "GET /v1.0/retry", None)?;
            if locked_probe {
                reply(probe, 423, "")?;
            } else {
                reply(
                    probe,
                    200,
                    &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
                )?;
                reply(
                    receive(&server, "GET /v1.0/drives/test/root:/file", Some("old"))?,
                    423,
                    "",
                )?;
            }
            assert!(
                worker
                    .join()
                    .unwrap()
                    .unwrap_err()
                    .is::<crate::drive::UploadLocked>()
            );
            assert_eq!(cache.pending()?[0].state, "pending");
            Ok(())
        })?;
    }
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            LOOPBACK.set(Some(addr));
            crate::writeback::with_queue_retry(|| cache.upload(&graph, "/file"))
        });
        destination(&server, &row)?;
        reply(
            receive(&server, "GET /v1.0/retry", None)?,
            200,
            &json!({"nextExpectedRanges":[format!("{CHUNK}-")]}).to_string(),
        )?;
        destination(&server, &row)?;
        let last = chunk(&server, "retry", &mut staged, bytes.len())?;
        assert!(staged == bytes);
        reply(last, 200, &committed(&row, &staged).to_string())?;
        worker.join().unwrap()?;
        Ok(())
    })?;
    assert!(cache.pending()?.is_empty());
    Ok(())
}
