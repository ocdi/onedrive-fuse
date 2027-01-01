use anyhow::Result;
use pilvora::{
    cache::{Cache, Window},
    drive::{Drive, Local},
};
use std::{fs, os::unix::fs::FileExt};

fn ranges(state: &std::path::Path) -> Result<Vec<(u64, u64)>> {
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    Ok(db
        .prepare("SELECT start,size FROM ranges ORDER BY start")?
        .query_map([], |r| {
            Ok((
                u64::from(r.get::<_, u32>(0)?),
                u64::from(r.get::<_, u32>(1)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[test]
fn inventory_reads_live_and_stopped_cache_without_recovery_or_downloads() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state/profiles/default");
    let list = |path: &str| -> Result<String> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_pilvora"))
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .arg("--state")
            .arg(root.join("state"))
            .args(["cache", "list", path])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    };
    assert!(list("/")?.contains("No cache"));
    assert!(!state.join("index.sqlite").exists());
    let drive = Local(root.join("remote"));
    fs::create_dir_all(drive.0.join("Docs"))?;
    fs::write(drive.0.join("Docs/full"), b"saved")?;
    fs::File::create(drive.0.join("Docs/movie"))?.set_len(1024 * 1024)?;
    let cache = Cache::open(&state, 4 * 1024 * 1024)?;
    cache.bind(&drive)?;
    let listing = drive.list("/Docs")?;
    cache.acquire(&drive, "/Docs/full", Some(&listing["full"]), false, false)?;
    cache.read_range(
        &drive,
        "/Docs/movie",
        &listing["movie"],
        &mut Window::default(),
        0,
        &mut [0; 32],
    )?;
    let edit = cache.acquire(&drive, "/Docs2/edit", None, true, true)?;
    edit.write_all_at(b"edit", 0)?;
    let docs = list("/Docs")?;
    assert!(
        docs.contains("full ") && docs.contains("5 B") && docs.contains("\"/Docs/full\""),
        "{docs}"
    );
    assert!(
        docs.contains("partial") && docs.contains("16.0 KiB / 1.0 MiB"),
        "{docs}"
    );
    assert!(!docs.contains("Docs2"));
    drop(cache);
    let all = list("/")?;
    assert!(all.contains("editing") && all.contains("4 B"), "{all}");
    assert_eq!(Cache::live_report(&state)?.files[0].state, "editing");
    assert_eq!(list("/Docs")?, docs);
    assert!(!list("/Docs/movie")?.contains("full"));
    assert!(Cache::inventory(&state, "/../other").is_err());
    Ok(())
}

#[test]
fn small_preview_fetches_header_and_trailer_together_unless_cache_is_too_small() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let size = 512 * 1024 - 1;
    let file = fs::File::create(drive.0.join("a"))?;
    file.set_len(size)?;
    file.write_all_at(b"end", size - 3)?;
    let item = &drive.list("/")?["a"];
    let mut header = [0; 16 * 1024];
    let mut window = Window::default();
    {
        let cache = Cache::open(&state, 256 * 1024)?;
        cache.bind(&drive)?;
        cache.read_range(&drive, "/a", item, &mut window, 0, &mut header)?;
        assert_eq!(ranges(&state)?, [(0, 16 * 1024)]);
        cache.clear_clean()?;
    }
    let cache = Cache::open(&state, size)?;
    cache.bind(&drive)?;
    let mut trailer = [0; 3];
    cache.read_range(
        &drive,
        "/a",
        item,
        &mut Window::default(),
        size - 3,
        &mut trailer,
    )?;
    assert_eq!(ranges(&state)?, [(256 * 1024, size - 256 * 1024)]);
    cache.clear_clean()?;
    cache.read_range(&drive, "/a", item, &mut Window::default(), 0, &mut header)?;
    assert_eq!(ranges(&state)?, [(0, size)]);
    fs::remove_file(drive.0.join("a"))?;
    trailer.fill(0);
    cache.read_range(
        &drive,
        "/a",
        item,
        &mut Window::default(),
        size - 3,
        &mut trailer,
    )?;
    assert_eq!(&trailer, b"end");
    Ok(())
}

#[test]
fn header_seek_and_reopen_fill_only_the_gap_between_cached_ranges() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let block = 256 * 1024;
    let header = 16 * 1024;
    let data: Vec<_> = (0..block * 2).map(|i| (i % 251) as u8).collect();
    fs::write(drive.0.join("a"), &data)?;
    let item = &drive.list("/")?["a"];
    {
        let cache = Cache::open(&state, block * 2)?;
        cache.bind(&drive)?;
        let mut window = Window::default();
        cache.read_range(&drive, "/a", item, &mut window, 0, &mut [0; 16 * 1024])?;
        assert_eq!(ranges(&state)?, [(0, header)]);
        cache.read_range(&drive, "/a", item, &mut window, item.size - 1, &mut [0])?;
        assert_eq!(ranges(&state)?, [(0, header), (block, block)]);
    }
    let cache = Cache::open(&state, block * 2)?;
    cache.bind(&drive)?;
    let mut buf = vec![0; data.len()];
    let mut window = Window::default();
    // Even a non-sequential miss in the first block must skip the header.
    cache.read_range(&drive, "/a", item, &mut window, header + 1, &mut [0])?;
    assert_eq!(
        ranges(&state)?,
        [(0, header), (header, block - header), (block, block)]
    );
    fs::remove_file(drive.0.join("a"))?;
    cache.read_range(&drive, "/a", item, &mut window, 0, &mut buf)?;
    assert_eq!(buf, data);
    Ok(())
}

#[test]
fn sequential_reads_finish_short_tails_without_unbounded_read_ahead() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let mib = 1024 * 1024;
    let file = fs::File::create(drive.0.join("a"))?;
    for (index, first, size, expected) in [
        (0, 16 * 1024, mib, 2),
        (1, 128 * 1024, mib, 2),
        (2, 128 * 1024, 4 * mib, 4),
        (3, 16 * 1024, 8 * mib, 5),
        (4, 128 * 1024, 8 * mib, 6),
    ] {
        file.set_len(size)?;
        let item = &drive.list("/")?["a"];
        let state = tmp.path().join(format!("state-{index}"));
        let cache = Cache::open(&state, size)?;
        cache.bind(&drive)?;
        let mut window = Window::default();
        let mut buf = vec![0; 128 * 1024];
        let mut offset = 0;
        while offset < size {
            let len = if offset == 0 { first } else { buf.len() };
            let n = cache.read_range(&drive, "/a", item, &mut window, offset, &mut buf[..len])?;
            assert!(n > 0);
            offset += n as u64;
        }
        let spans = ranges(&state)?;
        assert_eq!(spans.len(), expected, "{spans:?}");
        assert_eq!(spans.iter().map(|s| s.1).sum::<u64>(), size);
        assert!(spans.iter().all(|s| s.1 <= 4 * mib));
    }
    Ok(())
}

#[test]
fn ranges_span_boundaries_handle_eof_and_reject_changed_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 1024 * 1024)?;
    cache.bind(&drive)?;
    let block = 256 * 1024;
    let data: Vec<_> = (0..block * 6 + 13).map(|n| (n % 251) as u8).collect();
    let file = drive.0.join("a");
    fs::write(&file, &data)?;
    let old = drive.list("/")?.remove("a").unwrap();
    let mut window = Window::default();
    let mut buf = [0; 17];
    let offset = block - 7;
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, offset as u64, &mut buf)?,
        17
    );
    assert_eq!(buf, data[offset..offset + 17]);
    let tail = (block * 6) as u64;
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, tail, &mut buf)?,
        13
    );
    assert_eq!(&buf[..13], &data[tail as usize..]);
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, u64::MAX, &mut buf)?,
        0
    );
    fs::write(&file, b"replacement")?;
    assert!(
        cache
            .read_range(
                &drive,
                "/a",
                &old,
                &mut window,
                (block * 4) as u64,
                &mut buf
            )
            .is_err()
    );
    let new = drive.list("/")?.remove("a").unwrap();
    assert_eq!(
        cache.read_range(&drive, "/a", &new, &mut Window::default(), 0, &mut buf)?,
        11
    );
    assert_eq!(&buf[..11], b"replacement");
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
    Ok(())
}

#[test]
fn range_cache_evicts_the_least_recently_read_extent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let block = 256 * 1024;
    let cache = Cache::open(&state, block * 2)?;
    cache.bind(&drive)?;
    fs::File::create(drive.0.join("a"))?.set_len(block * 6)?;
    let item = drive.list("/")?.remove("a").unwrap();
    let mut one = [0];
    for index in [0, 2, 0, 4] {
        cache.read_range(
            &drive,
            "/a",
            &item,
            &mut Window::default(),
            index * block,
            &mut one,
        )?;
    }
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 2);
    // Removing the test source makes cache hits distinguishable from downloads.
    fs::remove_file(drive.0.join("a"))?;
    for index in [0, 4] {
        cache.read_range(
            &drive,
            "/a",
            &item,
            &mut Window::default(),
            index * block,
            &mut one,
        )?;
    }
    assert!(
        cache
            .read_range(
                &drive,
                "/a",
                &item,
                &mut Window::default(),
                2 * block,
                &mut one
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn reopening_a_changed_file_replaces_all_cached_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 1024 * 1024)?;
    cache.bind(&drive)?;
    for bytes in [b"original contents".as_slice(), b"new"] {
        fs::write(drive.0.join("a"), bytes)?;
        let listing = drive.list("/")?;
        let file = cache.acquire(&drive, "/a", listing.get("a"), false, false)?;
        assert_eq!(file.metadata()?.len(), bytes.len() as u64);
        let mut actual = vec![0; bytes.len()];
        file.read_exact_at(&mut actual, 0)?;
        assert_eq!(actual, bytes);
        drop(file);
        cache.release("/a")?;
        assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
    }
    Ok(())
}

#[test]
fn eviction_only_removes_closed_clean_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("a"), b"old")?;
    let drive = Local(root);
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let list = drive.list("/")?;
    let file = cache.acquire(&drive, "/a", list.get("a"), false, false)?;
    cache.evict()?;
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
    drop(file);
    cache.release("/a")?;
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 0);
    Ok(())
}

#[test]
fn conflict_survives_restart_until_rescued() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let remote = drive.0.join("a");
    fs::write(&remote, "old")?;
    let state = tmp.path().join("state");
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert!(Cache::open(&state, 0).is_err());
        let list = drive.list("/")?;
        let file = cache.acquire(&drive, "/a", list.get("a"), false, true)?;
        cache.start_edit("/a")?;
        file.write_all_at(b"new", 0)?;
        fs::write(&remote, "other device")?;
        assert!(cache.upload(&drive, "/a").is_err());
        cache.release("/a")?;
    }
    let cache = Cache::open(&state, 0)?;
    assert!(cache.bind(&Local(tmp.path().to_owned())).is_err());
    assert_eq!(cache.pending()?[0].state, "conflict");
    let local = cache.unsynced("/a")?;
    let _reader = cache.acquire(&drive, "/a", local.as_ref(), false, false)?;
    assert!(cache.start_edit("/a").is_err());
    cache.release("/a")?;
    assert!(cache.rescue("/a", &remote).is_err());
    let saved = tmp.path().join("recovered");
    cache.rescue("/a", &saved)?;
    assert_eq!(fs::read_to_string(saved)?, "new");
    assert_eq!(fs::read_to_string(remote)?, "other device");
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn retry_completed_writes_only() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let state = tmp.path().join("state");
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let a = cache.acquire(&drive, "/a", None, false, true)?;
        a.write_all_at(b"save", 0)?;
        fs::remove_dir(&drive.0)?;
        assert!(cache.upload(&drive, "/a").is_err());
        let b = cache.acquire(&drive, "/b", None, false, true)?;
        b.write_all_at(b"incomplete", 0)?;
    }
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let edits = cache.pending()?;
    assert_eq!(edits[0].state, "pending");
    assert_eq!(edits[1].state, "interrupted");
    cache.upload(&drive, "/a")?;
    assert!(cache.upload(&drive, "/b").is_err());
    cache.evict()?;
    assert_eq!(fs::read(drive.0.join("a"))?, b"save");
    assert!(!drive.0.join("b").exists());
    assert_eq!(cache.pending()?.len(), 1);
    Ok(())
}

#[test]
fn manual_state_rename_keeps_named_profile_journal_and_cached_content() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let old = home.join(".local/state/onedrive-fuse");
    let drive = Local(home.join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("example"), b"cached")?;
    let listing = drive.list("/")?;
    {
        let cache = Cache::open(&old.join("profiles/demo"), 1024 * 1024)?;
        cache.bind(&drive)?;
        cache.acquire(&drive, "/example", Some(&listing["example"]), false, false)?;
    }
    fs::rename(&old, home.join(".local/state/pilvora"))?;
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_pilvora"))
        .env_clear()
        .env("HOME", home)
        .args(["--profile", "demo", "cache", "list", "/"])
        .output()?;
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout)?;
    assert!(
        text.contains("6 B") && text.contains("\"/example\""),
        "{text}"
    );
    fs::remove_file(drive.0.join("example"))?;
    let cache = Cache::open(
        &home.join(".local/state/pilvora/profiles/demo"),
        1024 * 1024,
    )?;
    cache.bind(&drive)?;
    let file = cache.acquire(&drive, "/example", Some(&listing["example"]), false, false)?;
    let mut bytes = [0; 6];
    file.read_exact_at(&mut bytes, 0)?;
    assert_eq!(&bytes, b"cached");
    assert!(!old.exists());
    Ok(())
}
