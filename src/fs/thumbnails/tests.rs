use super::*;
use crate::drive::{Shortcut, Shortcuts, Version};
use std::sync::atomic::AtomicUsize;

struct Photos(Local, Arc<AtomicUsize>);

impl Drive for Photos {
    fn identity(&self) -> String {
        self.0.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        let mut items = self.0.list(path)?;
        for (name, item) in &mut items {
            item.has_thumbnail = Some(name != "skip.jpg");
        }
        Ok(items)
    }
    fn list_with_shortcuts(&self, path: &str) -> Result<(Listing, Shortcuts)> {
        assert_eq!(path, "/");
        let link = Shortcut {
            id: "alias".into(),
            drive: "other".into(),
            folder: "folder".into(),
            destination: String::new(),
            owner: None,
        };
        Ok((Listing::new(), Shortcuts::from([("Videos".into(), link)])))
    }
    fn verify_shortcut(&self, alias: &str, link: &Shortcut) -> Result<()> {
        assert_eq!(alias, "/Videos");
        assert_eq!(link.drive, "other");
        ensure!(
            !self.0.0.join("revoked").exists(),
            crate::drive::error(libc::EACCES)
        );
        Ok(())
    }
    fn shared_range(
        &self,
        _: &Shortcut,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        assert_eq!(path, "/nested/clip.mp4");
        self.0.read_range(path, item, offset, dest)
    }
    fn shared_children(&self, _: &Shortcut, path: &str, _: &str) -> Result<Listing> {
        self.list(path)
    }
    fn shared_thumbnail(&self, link: &Shortcut, path: &str, item: &Item) -> Result<Vec<u8>> {
        assert_eq!(link.folder, "folder");
        assert!(path.starts_with("/nested/"));
        let data = self.thumbnail(path, item.version.as_ref().unwrap())?;
        if path.ends_with("revoke.mp4") {
            fs::write(self.0.0.join("revoked"), b"")?;
        }
        Ok(data)
    }
    fn thumbnail(&self, path: &str, version: &Version) -> Result<Vec<u8>> {
        self.0.checked_file(path, version)?;
        self.1.fetch_add(1, Ordering::Relaxed);
        let mut data = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(24, 24, image::Rgb([255, 0, 255]))
            .write_to(&mut data, image::ImageFormat::Jpeg)?;
        Ok(data.into_inner())
    }
    fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
        unreachable!()
    }
    fn read_range(&self, _: &str, _: &Item, _: u64, _: &mut [u8]) -> Result<()> {
        unreachable!()
    }
    fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
        unreachable!()
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &str, _: &str, _: &Version, _: Option<Replacement<'_>>) -> Result<Item> {
        unreachable!()
    }
    fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn desktop_uri_and_bounded_decode() -> Result<()> {
    assert_eq!(
        file_uri(Path::new("/Drive/é #%;.jpg")),
        "file:///Drive/%C3%A9%20%23%25%3B.jpg"
    );
    let mut data = Cursor::new(Vec::new());
    image::RgbImage::new(2049, 1).write_to(&mut data, image::ImageFormat::Png)?;
    for invalid in [&b"bad"[..], data.get_ref()] {
        assert!(encode(invalid, "file:///test", SystemTime::now(), 4, Size::Large).is_err());
    }
    let mut valid = Cursor::new(Vec::new());
    image::RgbImage::new(640, 320).write_to(&mut valid, image::ImageFormat::Png)?;
    for (size, width) in [(Size::Normal, 128), (Size::Large, 256)] {
        let png = encode(valid.get_ref(), "file:///photo", SystemTime::now(), 4, size)?;
        let image = image::load_from_memory(&png)?;
        assert_eq!((image.width(), image.height()), (width, width / 2));
    }
    Ok(())
}

#[test]
fn thumbnail_offers_leave_skipped_recovery_pending() -> Result<()> {
    for marker in [false, true] {
        let tmp = tempfile::tempdir()?;
        let dir = File::open(tmp.path())?;
        let link = tmp.path().join("0123456789abcdef0123456789abcdef.png");
        let tx = CacheExchange::new(&link);
        fs::write(&tx.saved, b"desktop")?;
        if marker {
            symlink("previous", &tx.expected)?;
        }
        dir.try_lock_shared()?;
        CacheExchange::recover_directory(&dir)?;
        assert!(tx.offer(Path::new("new")).is_err());
        assert!(link.symlink_metadata().is_err());
        assert_eq!(fs::read(&tx.saved)?, b"desktop");
        dir.unlock()?;
        CacheExchange::recover_directory(&dir)?;
        assert_eq!(fs::read(&link)?, b"desktop");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    }
    Ok(())
}

#[test]
fn thumbnail_recovery_respects_other_symlinks_and_active_mounts() -> Result<()> {
    for publish in [false, true] {
        for foreign in [false, true] {
            let tmp = tempfile::tempdir()?;
            let dir = File::open(tmp.path())?;
            let link = tmp.path().join("0123456789abcdef0123456789abcdef.png");
            let tx = CacheExchange::new(&link);
            symlink("provider", &tx.expected)?;
            symlink(if foreign { "desktop" } else { "provider" }, &tx.saved)?;
            if publish {
                fs::write(&tx.pin, b"preview")?;
                fs::hard_link(&tx.pin, &link)?;
            }
            dir.try_lock_shared()?;
            CacheExchange::recover_directory(&dir)?;
            assert!(tx.saved.is_symlink());
            dir.unlock()?;
            CacheExchange::recover_directory(&dir)?;
            if foreign {
                assert_eq!(fs::read_link(&link)?, Path::new("desktop"));
            } else if publish {
                assert_eq!(fs::read(&link)?, b"preview");
            } else {
                assert!(link.symlink_metadata().is_err());
            }
            assert_eq!(
                fs::read_dir(tmp.path())?.count(),
                usize::from(publish || foreign)
            );
        }
    }
    Ok(())
}

#[test]
fn thumbnail_recovery_after_interrupted_desktop_replacement() -> Result<()> {
    for stage in [
        "cleanup",
        "staged",
        "published",
        "moved",
        "newer",
        "visible",
    ] {
        let tmp = tempfile::tempdir()?;
        let dir = File::open(tmp.path())?;
        let link = tmp.path().join("0123456789abcdef0123456789abcdef.png");
        let tx = CacheExchange::new(&link);
        fs::write(&link, b"desktop")?;
        if stage == "cleanup" {
            fs::rename(&link, &tx.saved)?;
        } else {
            fs::write(&tx.pin, b"provider")?;
            fs::hard_link(&tx.pin, &tx.saved)?;
            if stage != "staged" {
                renameat_with(CWD, &tx.saved, CWD, &link, RenameFlags::EXCHANGE)?;
            }
            if matches!(stage, "moved" | "newer" | "visible") {
                fs::rename(&link, &tx.current)?;
            }
            if stage == "newer" {
                fs::remove_file(&tx.current)?;
                fs::write(&tx.current, b"newer")?;
            }
            if stage == "visible" {
                fs::write(&link, b"newer")?;
            }
        }
        CacheExchange::recover_directory(&dir)?;
        CacheExchange::recover_directory(&dir)?;
        let expected = if matches!(stage, "newer" | "visible") {
            "newer"
        } else {
            "desktop"
        };
        assert_eq!(fs::read_to_string(&link)?, expected, "{stage}");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    }
    Ok(())
}

#[test]
fn preserve_entries_replaced_by_the_desktop() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let p = Preview {
        class: Size::Large,
        link: tmp.path().join("entry.png"),
        target: tmp.path().join("private"),
        path: "/photo.jpg".into(),
        uri: "file:///photo.jpg".into(),
        shared: None,
        item: Item {
            shared: false,
            folder: false,
            content: None,
            has_thumbnail: Some(true),
            size: 1,
            version: Some(Version {
                id: "id".into(),
                etag: "tag".into(),
            }),
            modified: SystemTime::now(),
        },
        data: OnceLock::new(),
    };
    let lock = File::open(tmp.path())?;
    lock.try_lock()?;
    symlink(&p.target, &p.link)?;
    assert!(!p.unlink());
    assert!(p.publish(b"data").is_err());
    assert!(p.owns_link()?);
    lock.unlock()?;
    assert!(p.unlink());
    symlink("other", &p.link)?;
    assert!(p.publish(b"data").is_err());
    p.unlink();
    assert_eq!(fs::read_link(&p.link)?, Path::new("other"));
    fs::remove_file(&p.link)?;
    fs::write(&p.link, b"native")?;
    assert!(p.publish(b"data").is_err());
    p.unlink();
    assert_eq!(fs::read(&p.link)?, b"native");
    // Simulate replacement between the ownership check and the rename.
    for publish in [true, false] {
        fs::remove_file(&p.link)?;
        symlink(&p.target, &p.link)?;
        assert!(p.owns_link()?);
        let mut native = NamedTempFile::new_in(tmp.path())?;
        native.write_all(b"native")?;
        native.persist(&p.link)?;
        let png = if publish {
            Some(NamedTempFile::new_in(tmp.path())?)
        } else {
            None
        };
        assert!(p.claim(png).is_err());
        assert_eq!(fs::read(&p.link)?, b"native");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    }
    for replacements in [1, 4, 5] {
        let mut written = 0;
        let result = p.claim_with(Some(NamedTempFile::new_in(tmp.path())?), || {
            while written < replacements {
                written += 1;
                let mut next = NamedTempFile::new_in(tmp.path()).unwrap();
                write!(next, "native-{written}").unwrap();
                next.persist(&p.link).unwrap();
            }
        });
        assert!(result.is_err());
        assert_eq!(written, replacements);
        assert_eq!(fs::read_to_string(&p.link)?, format!("native-{written}"));
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    }
    let result = p.claim_with(Some(NamedTempFile::new_in(tmp.path())?), || {
        fs::remove_file(&p.link).unwrap();
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&p.link)?, b"native-5");
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    Ok(())
}

#[test]
fn thumbnail_startup_failure_keeps_ordinary_listing_available() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("readme.txt"), b"hello")?;
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    // Every absolute cache directory overlaps this synthetic mount root.
    // Startup must reject it before creating a directory or attempting FUSE.
    let err = Provider::start_in(
        Path::new("/"),
        mount.drive.clone(),
        mount.cache.clone(),
        tmp.path(),
        &tmp.path().join("cache"),
        10,
    )
    .err()
    .expect("overlapping mount");
    assert_eq!(err.to_string(), "Overlapping thumbnail directories");
    let mount = mount.with_cloud_thumbnails(Path::new("/"), true, 10u16.try_into()?);
    assert!(mount.thumbnails.is_none());
    assert_eq!(mount.drive.list("/")?["readme.txt"].size, 5);
    Ok(())
}

#[test]
fn thumbnail_directory_failures_are_isolated() -> Result<()> {
    for (index, size) in ["large", "normal"].into_iter().enumerate() {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let prepare = || Provider::prepare_directories(&root.join("Drive"), root, root);
        let desktop = root.join("thumbnails");
        let dir = desktop.join(size);
        assert!(prepare()?.iter().all(Option::is_some));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500))?;
        assert!(prepare()?[index].is_none());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        fs::create_dir(dir.join(".onedrive-pin-0123456789abcdef0123456789abcdef.png"))?;
        assert!(prepare()?[index].is_none());
        let other = desktop.join(["normal", "large"][index]);
        fs::remove_dir(&other)?;
        symlink(root, other)?;
        assert!(prepare().is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn thumbnail_sizes_survive_independent_startup_failures() -> Result<()> {
    for (broken, working) in [("normal", "large"), ("large", "normal")] {
        for recovery_error in [false, true] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
            let mount = root.join("Drive");
            let base = root.join("cache");
            let desktop = base.join("thumbnails");
            let local = Local(root.join("remote"));
            fs::create_dir(&mount)?;
            fs::create_dir(&local.0)?;
            fs::write(local.0.join("a.jpg"), b"original")?;
            let drive = Arc::new(Photos(local, Arc::default()));
            let item = drive.list("/")?.remove("a.jpg").unwrap();
            let cache = Arc::new(Cache::open(&root.join("state"), 0)?);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&desktop)?;
            let bad = desktop.join(broken);
            if recovery_error {
                fs::DirBuilder::new().mode(0o700).create(&bad)?;
                fs::create_dir(bad.join(".onedrive-pin-0123456789abcdef0123456789abcdef.png"))?;
            } else {
                symlink(&mount, &bad)?;
            }
            let provider = Provider::start_in(&mount, drive, cache, root, &base, 1)?;
            let entry = |name: &str| {
                desktop.join(working).join(format!(
                    "{:x}.png",
                    Md5::digest(file_uri(&mount.join(name)).as_bytes())
                ))
            };
            for name in ["first.jpg", "a.jpg"] {
                let path = format!("/{name}");
                provider.offer_at(&path, &path, &item, None, true);
            }
            assert!(!entry("first.jpg").is_symlink());
            assert!(entry("a.jpg").is_symlink());
            assert!(fs::read(entry("a.jpg"))?.starts_with(b"\x89PNG"));
            assert_eq!(fs::read_dir(&mount)?.count(), 0);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn dolphin_and_gnome_thumbnail_keys_share_one_budget() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let base = root.join("cache");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir(&local.0)?;
    let name = "a; b%3B.JPG";
    let path = format!("/{name}");
    fs::write(local.0.join(name), b"original")?;
    let calls = Arc::new(AtomicUsize::new(0));
    let drive = Arc::new(Photos(local, calls.clone()));
    let item = drive.list("/")?.remove(name).unwrap();
    let cache = Arc::new(Cache::open(&root.join("state"), 0)?);
    let recovered = ["normal", "large"].map(|size| {
        base.join("thumbnails")
            .join(size)
            .join("0123456789abcdef0123456789abcdef.png")
    });
    for link in &recovered {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(link.parent().unwrap())?;
        fs::write(CacheExchange::new(link).saved, b"desktop")?;
    }
    let provider = Provider::start_in(&mount, drive.clone(), cache.clone(), root, &base, 3)?;
    for link in recovered {
        assert_eq!(fs::read(link)?, b"desktop");
    }
    provider.offer_at(&path, &path, &item, None, true);
    let entry = |size: &str, suffix: &str| {
        let uri = format!("{}/{suffix}", file_uri(&mount));
        let file = format!("{:x}.png", Md5::digest(uri.as_bytes()));
        (base.join("thumbnails").join(size).join(file), uri)
    };
    let (gnome, _) = entry("large", "a%3B%20b%253B.JPG");
    let (normal, kde_uri) = entry("normal", "a;%20b%253B.JPG");
    let (large, _) = entry("large", "a;%20b%253B.JPG");
    assert!(gnome.is_symlink() && normal.is_symlink() && large.is_symlink());
    assert_eq!(provider.registry.lock().slots.len(), 3);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    for link in [&normal, &large] {
        let data = fs::read(link)?;
        assert!(data.windows(kde_uri.len()).any(|w| w == kde_uri.as_bytes()));
        assert!(!link.is_symlink());
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    provider.offer_at(&path, &path, &item, None, true);
    assert!(gnome.is_symlink());
    // After a Dolphin large open, keep the Qt spelling at capacity.
    for n in 0..3 {
        let next = format!("/{n};.JPG");
        provider.offer_at(&next, &next, &item, None, true);
    }
    assert!(entry("large", "2;.JPG").0.is_symlink());
    assert!(!entry("large", "2%3B.JPG").0.is_symlink());
    assert_eq!(provider.registry.lock().slots.len(), 3);
    drop(provider);
    assert!(!gnome.is_symlink());
    assert!(!entry("large", "2;.JPG").0.is_symlink());
    assert!(normal.is_file() && large.is_file());
    fs::remove_file(&normal)?;
    fs::remove_file(&large)?;
    let provider = Provider::start_in(&mount, drive, cache, root, &base, 2)?;
    provider.offer_at(&path, &path, &item, None, true);
    assert!(gnome.is_symlink() && normal.is_symlink());
    assert!(!large.is_symlink());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn thumbnail_zoom_switch_at_capacity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let base = root.join("cache");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir(&local.0)?;
    fs::create_dir(local.0.join("child"))?;
    for name in ["a.jpg", "b.jpg", "c.jpg", "child/a.jpg", "child/b.jpg"] {
        fs::write(local.0.join(name), b"original")?;
    }
    let drive = Arc::new(Photos(local, Arc::default()));
    let items = drive.list("/")?;
    let children = drive.list("/child")?;
    let cache = Arc::new(Cache::open(&root.join("state"), 0)?);
    let provider = Provider::start_in(&mount, drive, cache, root, &base, 2)?;
    provider.registry.lock().preferred = Size::Normal;
    let offer = |name: &str| {
        let path = format!("/{name}");
        provider.offer_at(&path, &path, &items[name], None, true);
    };
    offer("a.jpg");
    offer("b.jpg");
    let large = |name: &str| {
        base.join("thumbnails/large").join(format!(
            "{:x}.png",
            Md5::digest(file_uri(&mount.join(name)).as_bytes())
        ))
    };
    assert_eq!(provider.registry.lock().slots.len(), 2);
    assert!(large("a.jpg").is_symlink());
    fs::remove_file(large("a.jpg"))?;
    offer("c.jpg");
    assert!(large("c.jpg").is_symlink());
    fs::remove_file(large("c.jpg"))?;
    fs::write(large("c.jpg"), b"replacement")?;
    offer("a.jpg");
    assert!(large("a.jpg").is_symlink());
    assert_eq!(fs::read(large("c.jpg"))?, b"replacement");
    fs::remove_file(large("c.jpg"))?;
    provider.offer_at(
        "/child/a.jpg",
        "/child/a.jpg",
        &children["a.jpg"],
        None,
        true,
    );
    assert!(large("child/a.jpg").is_symlink());
    let cached = base
        .join("thumbnails/normal")
        .join(large("b.jpg").file_name().unwrap());
    fs::write(&cached, b"desktop")?;
    offer("b.jpg");
    assert_eq!(fs::read(&cached)?, b"desktop");
    assert!(fs::read(large("b.jpg"))?.starts_with(b"\x89PNG"));
    assert!(provider.registry.lock().preferred == Size::Large);
    offer("c.jpg");
    assert!(large("c.jpg").is_symlink());
    assert!(provider.registry.lock().slots.len() <= 2);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn thumbnail_refresh_and_child_navigation_at_capacity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    fs::create_dir(&mount)?;
    let local = Local(root.join("remote"));
    fs::create_dir_all(local.0.join("child"))?;
    fs::create_dir(local.0.join("sibling"))?;
    for name in [
        "a.jpg",
        "b.jpg",
        "sibling/d.jpg",
        "child/c.jpg",
        "child/e.jpg",
        "child/f.jpg",
    ] {
        fs::write(local.0.join(name), b"original")?;
    }
    let drive = Arc::new(Photos(local, Arc::default()));
    let cache = Arc::new(Cache::open(&root.join("state"), 0)?);
    symlink(&mount, root.join("alias"))?;
    assert!(
        Provider::start_in(
            &mount,
            drive.clone(),
            cache.clone(),
            root,
            &root.join("alias/cache"),
            2
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&mount)?.count(), 0);
    let base = root.join("cache");
    // Two active links plus one slot to detect a zoom change.
    let provider = Provider::start_in(&mount, drive.clone(), cache, root, &base, 3)?;
    let offer = |path: &str, item: &Item| provider.offer_at(path, path, item, None, true);
    let initial = drive.list("/")?;
    offer("/a.jpg", &initial["a.jpg"]);
    offer("/b.jpg", &initial["b.jpg"]);
    fs::write(drive.0.0.join("b.jpg"), b"new version")?;
    let updated = drive.list("/")?;
    assert_ne!(initial["b.jpg"].version, updated["b.jpg"].version);
    offer("/b.jpg", &updated["b.jpg"]);
    offer("/sibling/d.jpg", &drive.list("/sibling")?["d.jpg"]);
    offer("/child/c.jpg", &drive.list("/child")?["c.jpg"]);
    for name in ["child/c.jpg", "b.jpg"] {
        let uri = file_uri(&mount.join(name));
        let path = base
            .join("thumbnails/large")
            .join(format!("{:x}.png", Md5::digest(uri.as_bytes())));
        assert!(fs::read(path)?.starts_with(b"\x89PNG"));
    }
    offer("/a.jpg", &updated["a.jpg"]);
    let children = drive.list("/child")?;
    offer("/child/e.jpg", &children["e.jpg"]);
    let uri = file_uri(&mount.join("child/e.jpg"));
    let _open = File::open(
        base.join("thumbnails/large")
            .join(format!("{:x}.png", Md5::digest(uri.as_bytes()))),
    )?;
    offer("/child/f.jpg", &children["f.jpg"]);
    assert!(
        provider
            .registry
            .lock()
            .slots
            .values()
            .any(|slot| slot.preview.path == "/child/f.jpg")
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_thumbnails_verify_shortcuts_before_publication() -> Result<()> {
    shared_preview_revocation(false)?;
    shared_preview_revocation(true)
}

fn shared_preview_revocation(owner_replaced: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir_all(local.0.join("nested"))?;
    fs::create_dir_all(local.0.join("large"))?;
    for i in 0..295 {
        fs::write(local.0.join(format!("large/{i:03}.mp4")), b"original")?;
    }
    for file in ["clip.mp4", "revoke.mp4", "after.mp4"] {
        fs::write(local.0.join("nested").join(file), b"original")?;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let mut main = Mount::new(
        Box::new(Photos(local, calls.clone())),
        Cache::open(&root.join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?
    .with_shared_folders(true)?;
    let base = root.join("cache");
    main.thumbnails = Some(Provider::start_in(
        &mount,
        main.drive.clone(),
        main.cache.clone(),
        root,
        &base,
        256,
    )?);
    let session = fuser::spawn_mount(main, &mount, &Config::default())?;
    fs::read_dir(&mount)?.collect::<io::Result<Vec<_>>>()?;
    let folder = mount.join("Videos/nested");
    fs::read_dir(&folder)?.collect::<io::Result<Vec<_>>>()?;
    let cache = |path: &Path| {
        base.join("thumbnails/large")
            .join(format!("{:x}.png", Md5::digest(file_uri(path).as_bytes())))
    };
    let resolved = cache(&folder.canonicalize()?.join("clip.mp4"));
    fs::metadata(folder.join("clip.mp4"))?;
    assert!(resolved.is_symlink());
    let large = mount.join("Videos/large");
    fs::read_dir(&large)?.collect::<io::Result<Vec<_>>>()?;
    assert!(
        resolved.is_symlink(),
        "counting another folder evicted a preview"
    );
    assert_eq!(fs::read_dir(base.join("thumbnails/large"))?.count(), 2);
    for i in 0..295 {
        fs::metadata(large.join(format!("{i:03}.mp4")))?;
    }
    for i in 0..295 {
        assert_eq!(
            cache(&large.join(format!("{i:03}.mp4"))).is_symlink(),
            i >= 295 - 255
        );
    }
    assert_eq!(fs::read_dir(base.join("thumbnails/large"))?.count(), 255);
    assert_eq!(fs::read_dir(base.join("thumbnails/normal"))?.count(), 1);
    // Looking up a file again should reclaim a slot from the large folder.
    fs::metadata(folder.join("clip.mp4"))?;
    let clip = cache(&folder.join("clip.mp4"));
    assert!(clip.is_symlink());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(image::load_from_memory(&fs::read(&clip)?)?.width(), 24);
    assert!(!clip.is_symlink());
    let original = File::open(folder.join("clip.mp4"))?;
    let mut buf = [0; 8];
    std::os::unix::fs::FileExt::read_exact_at(&original, &mut buf, 0)?;
    assert_eq!(&buf, b"original");
    if owner_replaced {
        fs::write(
            root.join("remote/nested/clip.mp4"),
            "replacement from owner",
        )?;
        assert!(fs::read(&resolved).is_err());
        assert!(std::os::unix::fs::FileExt::read_at(&original, &mut buf, 0).is_err());
        drop(original);
        session.umount_and_join()?;
        return Ok(());
    }
    // Prepare both links before the first one discovers the revocation.
    for file in ["revoke.mp4", "after.mp4"] {
        fs::metadata(folder.join(file))?;
    }
    for file in ["revoke.mp4", "after.mp4"] {
        let path = cache(&folder.join(file));
        assert!(path.is_symlink());
        assert!(fs::read(&path).is_err());
        assert!(!path.is_file());
        assert!(std::os::unix::fs::FileExt::read_at(&original, &mut buf, 0).is_err());
    }
    drop(original);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    session.umount_and_join()?;
    assert!(!resolved.is_symlink());
    Ok(())
}

#[test]
#[ignore = "requires a private Xvfb and D-Bus session with Nautilus"]
fn nautilus_folder_counts_leave_parent_thumbnails_available() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir_all(local.0.join("child"))?;
    for i in 0..900 {
        fs::write(local.0.join(format!("{i:03}.JPG")), b"original")?;
    }
    for i in 0..1800 {
        fs::write(local.0.join(format!("child/{i:04}.JPG")), b"original")?;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let mut main = Mount::new(
        Box::new(Photos(local, calls.clone())),
        Cache::open(&root.join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    let base = root.join("cache");
    main.thumbnails = Some(Provider::start_in(
        &mount,
        main.drive.clone(),
        main.cache.clone(),
        root,
        &base,
        1000,
    )?);
    let session = fuser::spawn_mount(main, &mount, &Config::default())?;
    let config = root.join("bus.conf");
    fs::write(
        &config,
        format!(
            r#"<busconfig><type>session</type><listen>unix:tmpdir={}</listen><policy context="default"><allow send_destination="*" eavesdrop="true"/><allow receive_sender="*" eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
            root.display()
        ),
    )?;
    let status = std::process::Command::new("xvfb-run")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CACHE_HOME", &base)
        .env("XDG_RUNTIME_DIR", root)
        .env("GIO_USE_VFS", "local")
        .env("GDK_BACKEND", "x11")
        .env("GSETTINGS_BACKEND", "keyfile")
        .env("GSK_RENDERER", "cairo")
        .env("GTK_A11Y", "none")
        .args(["-a", "dbus-run-session", "--config-file"])
        .arg(config)
        .args(["--", "timeout", "6", "nautilus", "--new-window"])
        .arg(&mount)
        .status()?;
    assert_eq!(status.code(), Some(124));
    let entries = fs::read_dir(base.join("thumbnails/large"))?.collect::<io::Result<Vec<_>>>()?;
    let pending = entries.iter().filter(|e| e.path().is_symlink()).count();
    eprintln!(
        "preview calls {}, pending {pending}, total {}",
        calls.load(Ordering::Relaxed),
        entries.len()
    );
    let covered = (0..900)
        .filter(|i| {
            let uri = file_uri(&mount.join(format!("{i:03}.JPG")));
            base.join("thumbnails/large")
                .join(format!("{:x}.png", Md5::digest(uri.as_bytes())))
                .symlink_metadata()
                .is_ok()
        })
        .count();
    assert!(calls.load(Ordering::Relaxed) > 0);
    assert_eq!(covered, 900);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn cached_photos_offer_thumbnails_before_the_listing_refreshes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir(&local.0)?;
    let photos = ["one.JPG", "two.jpg", "three.JpEg", "clip.Mp4"];
    for file in photos
        .into_iter()
        .chain(["skip.jpg", "skip.mp4", "other.txt"])
    {
        fs::write(local.0.join(file), b"original")?;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let drive = Photos(local, calls.clone());
    let mut saved = serde_json::to_value(drive.list("/")?)?;
    for name in photos.into_iter().chain(["other.txt"]) {
        saved[name].as_object_mut().unwrap().remove("has_thumbnail");
    }
    saved["skip.jpg"]["has_thumbnail"] = serde_json::json!(false);
    saved["skip.mp4"]["has_thumbnail"] = serde_json::json!(false);
    let mut main = Mount::new(
        Box::new(drive),
        Cache::open(&root.join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    main.cache
        .store_directory("/", &serde_json::from_value(saved)?)?;
    let base = root.join("cache");
    main.thumbnails = Some(Provider::start_in(
        &mount,
        main.drive.clone(),
        main.cache.clone(),
        root,
        &base,
        10_000,
    )?);
    let session = fuser::spawn_mount(main, &mount, &Config::default())?;
    fs::read_dir(&mount)?.collect::<io::Result<Vec<_>>>()?;
    let cache = |file: &str| {
        base.join("thumbnails/large").join(format!(
            "{:x}.png",
            Md5::digest(file_uri(&mount.join(file)).as_bytes())
        ))
    };
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    fs::metadata(mount.join("skip.jpg"))?;
    fs::metadata(mount.join("skip.mp4"))?;
    assert!(!cache("skip.mp4").is_symlink());
    fs::metadata(mount.join("other.txt"))?;
    assert!(!cache("skip.jpg").is_symlink());
    assert!(!cache("other.txt").is_symlink());
    for name in photos {
        fs::metadata(mount.join(name))?;
        let link = cache(name);
        assert!(link.is_symlink(), "missing preview for {name}");
        assert_eq!(image::load_from_memory(&fs::read(&link)?)?.width(), 24);
    }
    assert_eq!(calls.load(Ordering::Relaxed), photos.len());
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and gio"]
fn desktop_opens_once_and_unmount_removes_only_pending_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mount = root.join("Drive");
    let local = Local(root.join("remote"));
    fs::create_dir(&mount)?;
    fs::create_dir(&local.0)?;
    fs::create_dir(local.0.join("child"))?;
    for i in 0..20 {
        fs::write(local.0.join(format!("child/{i}.jpg")), b"original")?;
    }
    let name = "a #é;.pdf";
    for file in [
        name,
        "unused",
        "other.mp4",
        "kept.docx",
        "skip.jpg",
        "bigger.jpg",
    ] {
        fs::write(local.0.join(file), b"original")?;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let mut main = Mount::new(
        Box::new(Photos(local, calls.clone())),
        Cache::open(&root.join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    let base = root.join("cache");
    let provider = Provider::start_in(
        &mount,
        main.drive.clone(),
        main.cache.clone(),
        root,
        &base,
        4,
    )?;
    let runtime = provider.runtime.path().to_owned();
    main.thumbnails = Some(provider);
    let cache = |file: &str| {
        base.join("thumbnails/large").join(format!(
            "{:x}.png",
            Md5::digest(file_uri(&mount.join(file)).as_bytes())
        ))
    };
    fs::write(cache("kept.docx"), b"keep")?;
    let xl = base.join("thumbnails/x-large");
    fs::create_dir(&xl)?;
    let existing = xl.join(cache("bigger.jpg").file_name().unwrap());
    fs::write(&existing, b"existing")?;
    let session = fuser::spawn_mount(main, &mount, &Config::default())?;
    fs::read_dir(&mount)?.collect::<io::Result<Vec<_>>>()?;
    let dest = cache(name);
    assert!(!dest.is_symlink());
    for file in [
        name,
        "unused",
        "other.mp4",
        "kept.docx",
        "skip.jpg",
        "bigger.jpg",
    ] {
        fs::metadata(mount.join(file))?;
    }
    fs::read_dir(mount.join("child"))?.collect::<io::Result<Vec<_>>>()?;
    assert!(!cache("child/0.jpg").is_symlink());
    assert!(dest.is_symlink() && cache("unused").is_symlink());
    assert!(!cache("skip.jpg").exists());
    assert!(!cache("bigger.jpg").is_symlink());
    assert_eq!(fs::read(&existing)?, b"existing");
    fs::metadata(&dest)?;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    fs::remove_file(cache("other.mp4"))?;
    symlink("replacement", cache("other.mp4"))?;
    let output = std::process::Command::new("gio")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("XDG_CACHE_HOME", &base)
        .env("GIO_USE_VFS", "local")
        .args(["info", "-a", "thumbnail::is-valid"])
        .arg(mount.join(name))
        .output()?;
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("thumbnail::is-valid: TRUE"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(!dest.is_symlink());
    let bytes = fs::read(&dest)?;
    assert_eq!(image::load_from_memory(&bytes)?.width(), 24);
    session.umount_and_join()?;
    assert!(!runtime.exists());
    assert!(!cache("unused").is_symlink());
    assert_eq!(fs::read_link(cache("other.mp4"))?, Path::new("replacement"));
    assert_eq!(fs::read(cache("kept.docx"))?, b"keep");
    assert_eq!(fs::read(dest)?, bytes);
    Ok(())
}
