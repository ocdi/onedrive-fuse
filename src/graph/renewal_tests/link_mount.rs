use super::*;
use crate::graph::link::endpoint_for_link;

fn folder() -> Value {
    json!({"name":"Team","id":"folder","folder":{},"parentReference":{"driveId":"owner"}})
}

#[test]
fn link_encoding_preserves_query_and_uses_unpadded_base64url() -> Result<()> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    for raw in [
        "https://1drv.ms/f/fixture?a=b%20c&x=+/",
        "https://tenant.sharepoint.com/:f:/s/site/test",
        "https://onedrive.live.com/?id=abc",
    ] {
        let url = endpoint_for_link(raw)?;
        let token = url
            .strip_prefix(&format!("{GRAPH}/shares/u!"))
            .unwrap()
            .strip_suffix("/driveItem")
            .unwrap();
        assert!(!token.contains(['=', '+', '/']));
        assert_eq!(URL_SAFE_NO_PAD.decode(token)?, raw.as_bytes());
    }
    for raw in [
        "http://1drv.ms/file",
        "https://name@1drv.ms/",
        "https://evilsharepoint.com/x",
        "https://1drv.ms:1234/x",
    ] {
        assert!(endpoint_for_link(raw).is_err());
    }
    Ok(())
}

#[test]
fn link_mount_reads_only_selected_folder_and_refuses_writes() -> Result<()> {
    let (server, graph, mut file) = upload_fixture()?;
    file["parentReference"] = json!({"driveId":"owner"});
    file["name"] = json!("note");
    file["@microsoft.graph.downloadUrl"] = json!("https://cdn.example.org/content");
    let addr = server.local_addr()?;
    std::thread::scope(|s| -> Result<()> {
        let work = s.spawn(move || -> Result<()> {
            LOOPBACK.set(Some(addr));
            let drive =
                graph.resolve_link(&format!("{GRAPH}/shares/u!fixture/driveItem"), |name| {
                    assert_eq!(name, "Team");
                    Ok(())
                })?;
            assert_eq!(
                drive.identity(),
                format!("{GRAPH}/drives/owner/items/folder")
            );
            assert!(drive.delta_root()?.is_none());
            assert!(drive.sharing().is_none());
            assert!(drive.mkdir("/new").is_err());
            assert!(drive.upload("/new", None, Path::new("unused")).is_err());
            let listing = drive.list("/")?;
            assert_eq!(listing.len(), 1);
            let item = &listing["note"];
            let mut bytes = [0; 3];
            drive.read_range("/note", item, 0, &mut bytes)?;
            assert_eq!(&bytes, b"abc");
            let mut output = tempfile::tempfile()?;
            drive.download("/note", item.version.as_ref().unwrap(), &mut output)?;
            assert_eq!(output.metadata()?.len(), 3);
            let tmp = tempfile::tempdir()?;
            let cache = crate::cache::Cache::open(&tmp.path().join("cache"), 1024)?;
            crate::fs::Mount::new(drive, cache, false, Duration::ZERO)?;
            Ok(())
        });
        let (stream, headers, _) =
            read_request(&server, "GET /v1.0/shares/u!fixture/driveItem", Some("old"))?;
        assert!(headers.contains("prefer: redeemsharinglinkifnecessary\r\n"));
        reply(stream, 200, &folder().to_string())?;
        let get = |suffix: &str, body: &Value| {
            reply(
                receive(
                    &server,
                    &format!("GET /v1.0/drives/owner/items/folder{suffix}"),
                    Some("old"),
                )?,
                200,
                &body.to_string(),
            )
        };
        get("", &folder())?;
        get(
            "/children",
            &json!({"value":[], "@odata.nextLink":format!("{GRAPH}/drives/owner/items/folder/children?skip=2")}),
        )?;
        get(
            "/children",
            &json!({"value":[file,{"name":"loop","remoteItem":folder()}]}),
        )?;
        for _ in 0..2 {
            get(":/note", &file)?;
            reply(receive(&server, "GET /content", None)?, 200, "abc")?;
            get(":/note", &file)?;
        }
        work.join().unwrap()
    })
}

#[test]
fn link_mount_stops_on_denial_cancellation_or_changed_target() -> Result<()> {
    for case in [
        "file", "cancel", "deleted", "shortcut", "changed", "denied", "expired",
    ] {
        let (server, graph, _) = upload_fixture()?;
        let addr = server.local_addr()?;
        std::thread::scope(|s| -> Result<()> {
            let work = s.spawn(move || {
                LOOPBACK.set(Some(addr));
                let result =
                    graph.resolve_link(&format!("{GRAPH}/shares/u!fixture/driveItem"), |_| {
                        assert!(matches!(case, "cancel" | "changed" | "denied"));
                        ensure!(case != "cancel", "cancel");
                        Ok(())
                    });
                let err = result.err().expect("unsafe mount");
                assert!(!format!("{err:#}").contains("fixture"));
            });
            let mut row = folder();
            match case {
                "file" => {
                    row["folder"] = Value::Null;
                    row["file"] = json!({});
                }
                "deleted" => row["deleted"] = json!({}),
                "shortcut" => row["remoteItem"] = folder(),
                _ => {}
            }
            let preview = receive(&server, "GET /v1.0/shares/u!fixture/driveItem", Some("old"))?;
            if case == "expired" {
                reply(preview, 404, r#"{"error":{"message":"u!fixture"}}"#)?;
            } else {
                reply(preview, 200, &row.to_string())?;
            }
            if matches!(case, "changed" | "denied") {
                row["id"] = json!("other");
                reply(
                    receive(&server, "GET /v1.0/drives/owner/items/folder", Some("old"))?,
                    if case == "denied" { 403 } else { 200 },
                    &row.to_string(),
                )?;
            }
            work.join().unwrap();
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn saved_link_reopens_by_identity_only_after_checking_user_and_access() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("cache");
    let mut saved = None::<String>;
    for case in ["create", "reopen", "wrong_user", "revoked", "replaced"] {
        let (server, graph, _) = upload_fixture()?;
        let addr = server.local_addr()?;
        let prior = saved.clone();
        let result = std::thread::scope(|s| -> Result<_> {
            let work = s.spawn(move || -> Result<_> {
                LOOPBACK.set(Some(addr));
                let prior = prior
                    .as_deref()
                    .map(toml::from_str::<LinkTarget>)
                    .transpose()?;
                let source = prior
                    .as_ref()
                    .map(LinkSource::Saved)
                    .unwrap_or(LinkSource::New("https://1drv.ms/f/fixture"));
                LinkFolder::connect(source, false, |scope| {
                    assert_eq!(scope.contains("Write"), case == "create");
                    Ok(graph)
                })
            });
            let user = if case == "wrong_user" {
                "other"
            } else {
                "reader"
            };
            reply(
                receive(&server, "GET /v1.0/me", Some("old"))?,
                200,
                &json!({"id":user}).to_string(),
            )?;
            if case == "create" {
                let url = endpoint_for_link("https://1drv.ms/f/fixture")?;
                let path = url.strip_prefix("https://graph.microsoft.com").unwrap();
                reply(
                    receive(&server, &format!("GET {path}"), Some("old"))?,
                    200,
                    &folder().to_string(),
                )?;
            }
            if case != "wrong_user" {
                let mut row = folder();
                if case == "replaced" {
                    row["id"] = json!("another");
                }
                reply(
                    receive(&server, "GET /v1.0/drives/owner/items/folder", Some("old"))?,
                    if case == "revoked" { 403 } else { 200 },
                    &row.to_string(),
                )?;
            }
            Ok(work.join().unwrap())
        })?;
        if matches!(case, "create" | "reopen") {
            let (mut drive, target, name) = result?;
            assert_eq!(name, "Team");
            assert_eq!(
                drive.drive_identity(),
                format!("{GRAPH}/drives/owner/items/folder#user=reader")
            );
            let cache = crate::cache::Cache::open(&state, 1024)?;
            if case == "create" {
                cache.bind_for_setup(&mut drive, true, |_| {
                    let serialized = toml::to_string(&target)?;
                    assert!(!serialized.contains("fixture"));
                    assert!(!serialized.contains("https"));
                    saved = Some(serialized);
                    Ok(None)
                })?;
            } else {
                cache.bind(&drive)?;
            }
        } else {
            assert!(result.is_err());
        }
    }
    Ok(())
}

fn writable_link(graph: Graph) -> Result<LinkFolder> {
    let target: LinkTarget = toml::from_str("drive='owner'\nfolder='folder'\nuser='reader'")?;
    let (drive, _, _) = LinkFolder::connect(LinkSource::Saved(&target), true, |scope| {
        assert_eq!(scope, "User.Read Files.ReadWrite.All offline_access");
        Ok(graph)
    })?;
    Ok(drive)
}

fn accept_writer(server: &TcpListener) -> Result<()> {
    reply(
        receive(server, "GET /v1.0/me", Some("old"))?,
        200,
        r#"{"id":"reader"}"#,
    )?;
    reply(
        receive(server, "GET /v1.0/drives/owner/items/folder", Some("old"))?,
        200,
        &folder().to_string(),
    )
}

#[test]
fn immediate_link_upload_rechecks_version_and_keeps_failed_edits() -> Result<()> {
    use crate::cache::Cache;
    for case in ["saved", "conflict", "denied"] {
        let (server, graph, mut row) = upload_fixture()?;
        row["name"] = json!("file");
        row["parentReference"] = json!({"driveId":"owner"});
        let addr = server.local_addr()?;
        let original = item(&row)?;
        std::thread::scope(|s| -> Result<()> {
            let work = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let drive = writable_link(graph)?;
                let tmp = tempfile::tempdir()?;
                let state = tmp.path().join("cache");
                let cache = Cache::open(&state, 1024 * 1024)?;
                cache.bind(&drive)?;
                cache.store_directory("/", &Listing::from([("file".into(), original.clone())]))?;
                let mut staged = tempfile::NamedTempFile::new_in(&cache.blobs)?;
                staged.write_all(b"new")?;
                drop(cache.install("/file", Some(&original), true, staged)?);
                let result = cache.upload(&drive, "/file");
                cache.release("/file")?;
                if case == "saved" {
                    assert_eq!(result?.version.unwrap().etag, "saved");
                    assert!(cache.pending()?.is_empty());
                } else {
                    assert!(result.is_err());
                    drop(cache);
                    let cache = Cache::open(&state, 1024 * 1024)?;
                    assert_eq!(cache.pending()?.len(), 1);
                    let copy = tmp.path().join("recovered");
                    cache.rescue("/file", &copy)?;
                    assert_eq!(std::fs::read(copy)?, b"new");
                }
                Ok(())
            });
            accept_writer(&server)?;
            let get = || {
                receive(
                    &server,
                    "GET /v1.0/drives/owner/items/folder:/file",
                    Some("old"),
                )
            };
            reply(get()?, 200, &row.to_string())?;
            let (post, headers, _) = read_request(
                &server,
                "POST /v1.0/drives/owner/items/abc/createUploadSession",
                Some("old"),
            )?;
            assert!(headers.contains("if-match: original\r\n"));
            if case == "denied" {
                reply(post, 403, "{}")?;
            } else {
                reply(
                    post,
                    200,
                    &json!({"uploadUrl":format!("{GRAPH}/upload?sig=test")}).to_string(),
                )?;
                if case == "conflict" {
                    row["eTag"] = json!("changed");
                }
                reply(get()?, 200, &row.to_string())?;
                if case == "saved" {
                    let (put, _, bytes) = read_request(&server, "PUT /v1.0/upload", None)?;
                    assert_eq!(bytes, b"new");
                    row["eTag"] = json!("saved");
                    reply(put, 200, &row.to_string())?;
                }
            }
            work.join().unwrap()?;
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
fn immediate_link_namespace_uses_owner_ids_and_conditionals() -> Result<()> {
    let (server, graph, mut row) = upload_fixture()?;
    let addr = server.local_addr()?;
    row["name"] = json!("file");
    row["parentReference"] = json!({"driveId":"owner","id":"folder"});
    let version = item(&row)?.version.unwrap();
    std::thread::scope(|s| -> Result<()> {
        let worker = s.spawn(move || -> Result<()> {
            LOOPBACK.set(Some(addr));
            let drive = writable_link(graph)?;
            assert!(drive.remove_dir("/", &version).is_err());
            assert!(
                drive
                    .rename("/file", "/../outside", &version, None)
                    .is_err()
            );
            drive.mkdir("/sub")?;
            let moved = drive.rename("/file", "/sub/new", &version, None)?;
            drive.remove_file("/sub/new", moved.version.as_ref().unwrap())?;
            Ok(())
        });
        accept_writer(&server)?;
        let (post, _, body) = read_request(
            &server,
            "POST /v1.0/drives/owner/items/folder/children",
            Some("old"),
        )?;
        assert_eq!(
            serde_json::from_slice::<Value>(&body)?["@microsoft.graph.conflictBehavior"],
            "fail"
        );
        let sub = json!({"name":"sub","id":"child","folder":{},"parentReference":{"driveId":"owner"},"eTag":"subtag","lastModifiedDateTime":"2026-01-01T00:00:00Z","size":0});
        reply(post, 201, &sub.to_string())?;
        let get = |path: &str, value: &Value| {
            reply(
                receive(
                    &server,
                    &format!("GET /v1.0/drives/owner/items/folder:/{path}"),
                    Some("old"),
                )?,
                200,
                &value.to_string(),
            )
        };
        get("file", &row)?;
        get("sub", &sub)?;
        let (patch, headers, body) =
            read_request(&server, "PATCH /v1.0/drives/owner/items/abc", Some("old"))?;
        assert!(headers.contains("if-match: original\r\n"));
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(body["parentReference"]["id"], "child");
        assert_eq!(body["name"], "new");
        row["name"] = json!("new");
        row["parentReference"]["id"] = json!("child");
        row["eTag"] = json!("moved");
        reply(patch, 200, &row.to_string())?;
        get("sub/new", &row)?;
        let (delete, headers, _) =
            read_request(&server, "DELETE /v1.0/drives/owner/items/abc", Some("old"))?;
        assert!(headers.contains("if-match: moved\r\n"));
        reply(delete, 204, "")?;
        worker.join().unwrap()
    })
}

#[test]
fn immediate_link_creation_is_exclusive_and_stops_at_a_replaced_parent() -> Result<()> {
    for replaced in [false, true] {
        let (server, graph, mut file) = upload_fixture()?;
        let addr = server.local_addr()?;
        std::thread::scope(|s| -> Result<()> {
            let work = s.spawn(move || -> Result<()> {
                LOOPBACK.set(Some(addr));
                let drive = writable_link(graph)?;
                let mut tmp = tempfile::NamedTempFile::new()?;
                tmp.write_all(b"new")?;
                let result = drive.upload("/sub/file", None, tmp.path());
                if replaced {
                    assert!(
                        result
                            .unwrap_err()
                            .is::<crate::drive::UploadParentChanged>()
                    );
                } else {
                    assert_eq!(result?.size, 3);
                }
                Ok(())
            });
            accept_writer(&server)?;
            let parent = |id: &str| {
                reply(receive(&server,"GET /v1.0/drives/owner/items/folder:/sub",Some("old"))?,200,&json!({"id":id,"name":"sub","folder":{},"parentReference":{"driveId":"owner"}}).to_string())
            };
            parent("child")?;
            reply(
                receive(
                    &server,
                    "GET /v1.0/drives/owner/items/folder:/sub/file",
                    Some("old"),
                )?,
                404,
                r#"{"error":{"code":"itemNotFound"}}"#,
            )?;
            parent("child")?;
            let (post, headers, body) = read_request(
                &server,
                "POST /v1.0/drives/owner/items/child:/file:/createUploadSession",
                Some("old"),
            )?;
            assert!(headers.contains("if-none-match: *\r\n"));
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?["item"]["@microsoft.graph.conflictBehavior"],
                "fail"
            );
            reply(
                post,
                200,
                &json!({"uploadUrl":format!("{GRAPH}/create?sig=test")}).to_string(),
            )?;
            parent(if replaced { "other" } else { "child" })?;
            if !replaced {
                file["name"] = json!("file");
                file["parentReference"] = json!({"driveId":"owner","id":"child"});
                reply(
                    receive(&server, "PUT /v1.0/create", None)?,
                    201,
                    &file.to_string(),
                )?;
            }
            work.join().unwrap()?;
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
