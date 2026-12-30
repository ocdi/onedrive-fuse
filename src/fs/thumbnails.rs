//! Experimental freedesktop thumbnail bridge. A separate, private FUSE
//! namespace keeps cache lookups out of the sync tree and its worker pool.
use super::*;
use md5::{Digest, Md5};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tempfile::{NamedTempFile, TempDir};

#[cfg(test)]
mod tests;

// Match g_filename_to_uri(), including its escaping of semicolons.
fn file_uri(path: &Path) -> String {
    use std::fmt::Write;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,=:@".contains(&b) {
            uri.push(b as char);
        } else {
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    uri
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Size {
    #[default]
    Large,
    Normal,
}

impl Size {
    fn other(self) -> Self {
        match self {
            Self::Large => Self::Normal,
            Self::Normal => Self::Large,
        }
    }
}

fn encode(
    bytes: &[u8],
    uri: &str,
    modified: SystemTime,
    size: u64,
    class: Size,
) -> Result<Vec<u8>> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?;
    let bound = if class == Size::Normal { 128 } else { 256 };
    let image = if image.width().max(image.height()) > bound {
        image.thumbnail(bound, bound)
    } else {
        image
    }
    .into_rgba8();
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.add_text_chunk("Thumb::URI".into(), uri.into())?;
    encoder.add_text_chunk(
        "Thumb::MTime".into(),
        modified
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs()
            .to_string(),
    )?;
    encoder.add_text_chunk("Thumb::Size".into(), size.to_string())?;
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image)?;
    writer.finish()?;
    Ok(out)
}

// Keep the destination in the temporary names so an interrupted exchange
// can be rolled back on the next mount. A hard link pins our PNG across
// process exit. Only the short local rename sequence holds the directory
// lock; other mounts cannot mistake an active exchange for a crashed one.
struct CacheExchange<'a> {
    link: &'a Path,
    saved: PathBuf,
    pin: PathBuf,
    current: PathBuf,
    expected: PathBuf,
}

impl<'a> CacheExchange<'a> {
    fn new(link: &'a Path) -> Self {
        let name = link.file_name().unwrap().to_str().unwrap();
        let side = |kind| link.with_file_name(format!(".onedrive-{kind}-{name}"));
        Self {
            link,
            saved: side("saved"),
            pin: side("pin"),
            current: side("current"),
            expected: side("expected"),
        }
    }

    fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
        match path.symlink_metadata() {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn restore(&self, path: &Path) -> io::Result<()> {
        match renameat_with(CWD, path, CWD, self.link, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::EXIST) => fs::remove_file(path),
            Err(e) => Err(e.into()),
        }
    }

    fn offer(&self, target: &Path) -> Result<()> {
        // Reserve the same name as a publisher, even when startup had to
        // skip recovery. Never fill the gap left by an unfinished restore.
        let lock = File::open(self.link.parent().unwrap())?;
        lock.try_lock_shared()?;
        symlink(target, &self.expected)?;
        let result = (|| -> Result<()> {
            for path in [&self.saved, &self.pin, &self.current] {
                ensure!(
                    Self::metadata(path)?.is_none(),
                    "Thumbnail recovery pending"
                );
            }
            renameat_with(CWD, &self.expected, CWD, self.link, RenameFlags::NOREPLACE)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&self.expected);
        }
        result
    }

    fn recover(&self) -> io::Result<()> {
        let pin = Self::metadata(&self.pin)?;
        let ours = |m: &fs::Metadata| pin.as_ref().is_some_and(|p| p.ino() == m.ino());
        if let Some(saved) = Self::metadata(&self.saved)? {
            let placeholder = saved.is_symlink()
                && fs::read_link(&self.expected)
                    .is_ok_and(|target| fs::read_link(&self.saved).is_ok_and(|p| p == target));
            if ours(&saved) || placeholder {
                // Before exchange, or after displacing a placeholder.
                fs::remove_file(&self.saved)?;
            } else {
                if Self::metadata(&self.link)?.as_ref().is_some_and(ours) {
                    // Check again after the move: a desktop writer may
                    // have won between the stat and the rename.
                    match renameat_with(CWD, self.link, CWD, &self.current, RenameFlags::NOREPLACE)
                    {
                        Ok(()) | Err(rustix::io::Errno::NOENT) => (),
                        Err(e) => return Err(e.into()),
                    }
                }
                if let Some(current) = Self::metadata(&self.current)? {
                    if ours(&current) {
                        fs::remove_file(&self.current)?;
                    } else {
                        self.restore(&self.current)?;
                    }
                }
                self.restore(&self.saved)?;
            }
        }
        if pin.is_some() {
            fs::remove_file(&self.pin)?;
        }
        Ok(())
    }

    fn recover_directory(directory: &File) -> io::Result<()> {
        let dir = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name();
            let Some(file) = name.to_str().and_then(|s| {
                s.strip_prefix(".onedrive-saved-")
                    .or_else(|| s.strip_prefix(".onedrive-pin-"))
                    .or_else(|| s.strip_prefix(".onedrive-expected-"))
            }) else {
                continue;
            };
            if file
                .strip_suffix(".png")
                .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                let lock = File::open(&dir)?;
                match lock.try_lock() {
                    Ok(()) => {
                        let link = dir.join(file);
                        let change = CacheExchange::new(&link);
                        change.recover()?;
                        if Self::metadata(&change.expected)?.is_some() {
                            fs::remove_file(change.expected)?;
                        }
                    }
                    Err(fs::TryLockError::WouldBlock) => continue,
                    Err(fs::TryLockError::Error(e)) => return Err(e),
                }
            }
        }
        Ok(())
    }
}

struct Preview {
    class: Size,
    path: String,
    item: Item,
    shared: Option<Arc<shared::PreviewFolder>>,
    uri: String,
    link: PathBuf,
    target: PathBuf,
    data: OnceLock<Option<Vec<u8>>>,
}

impl Preview {
    fn owns_link(&self) -> io::Result<bool> {
        match fs::read_link(&self.link) {
            Ok(path) => Ok(path == self.target),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EINVAL)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn unlink(&self) -> bool {
        match self.owns_link() {
            Ok(false) => true,
            Ok(true) => self.claim(None).is_ok() || matches!(self.owns_link(), Ok(false)),
            Err(_) => false,
        }
    }

    // Inspect the entry actually displaced by rename, not just the name we
    // checked before it. Exchange keeps the published path continuously valid.
    fn claim(&self, png: Option<NamedTempFile>) -> Result<()> {
        self.claim_with(png, || {})
    }

    fn claim_with(
        &self,
        png: Option<NamedTempFile>,
        mut before_restore: impl FnMut(),
    ) -> Result<()> {
        let lock = File::open(self.link.parent().unwrap())?;
        // Active operations use different cache names. Only crash recovery
        // needs exclusive access; never wait for a suspended mount.
        lock.try_lock_shared()?;
        let change = CacheExchange::new(&self.link);
        // The marker doubles as a per-name reservation. A missing marker
        // during recovery is never evidence that we own a symlink.
        symlink(&self.target, &change.expected)?;
        let result = self.exchange(&change, png, &mut before_restore);
        if CacheExchange::metadata(&change.saved)?.is_none() {
            let _ = fs::remove_file(&change.expected);
        }
        result
    }

    fn exchange(
        &self,
        change: &CacheExchange<'_>,
        png: Option<NamedTempFile>,
        before_restore: &mut impl FnMut(),
    ) -> Result<()> {
        if let Some(file) = png {
            file.persist_noclobber(&change.pin)?;
            if let Err(e) = fs::hard_link(&change.pin, &change.saved) {
                fs::remove_file(&change.pin)?;
                return Err(e.into());
            }
            if let Err(e) =
                renameat_with(CWD, &change.saved, CWD, &self.link, RenameFlags::EXCHANGE)
            {
                change.recover()?;
                return Err(io::Error::from(e).into());
            }
        } else {
            renameat_with(CWD, &self.link, CWD, &change.saved, RenameFlags::NOREPLACE)
                .map_err(io::Error::from)?;
        }
        if fs::read_link(&change.saved).is_ok_and(|p| p == self.target) {
            fs::remove_file(&change.saved)?;
            if change.pin.try_exists()? {
                fs::remove_file(&change.pin)?;
            }
            return Ok(());
        }
        before_restore();
        change.recover()?;
        bail!("Thumbnail link changed")
    }

    fn publish(&self, bytes: &[u8]) -> Result<()> {
        let mut file = NamedTempFile::new_in(self.link.parent().unwrap())?;
        file.write_all(bytes)?;
        // The desktop may have evicted the link or supplied its own preview
        // while the request was running. Never open the destination for write.
        ensure!(self.owns_link()?, "Thumbnail link changed");
        self.claim(Some(file))
    }

    fn fetch(&self, drive: &dyn Drive, cache: &Cache) -> Result<Vec<u8>> {
        ensure!(self.owns_link()?, "Thumbnail link expired");
        let clean = || {
            ensure!(!cache.local_only(&self.path)?, "Local-only file");
            cache.require_clean(&self.path)
        };
        let bytes = if let Some(folder) = &self.shared {
            folder.fetch(drive, &self.path, &self.item)?
        } else {
            clean()?;
            drive.thumbnail(
                cache.relative(&self.path)?,
                self.item
                    .version
                    .as_ref()
                    .context("Missing thumbnail version")?,
            )?
        };
        let png = encode(
            &bytes,
            &self.uri,
            self.item.modified,
            self.item.size,
            self.class,
        )?;
        if let Some(folder) = &self.shared {
            folder.check(&self.path)?;
        } else {
            clean()?;
        }
        self.publish(&png)?;
        Ok(png)
    }
}

struct Slot {
    preview: Arc<Preview>,
    opens: usize,
    created: Instant,
}

#[derive(Default)]
struct Registry {
    preferred: Size,
    prefer_kde_uri: bool,
    sizes: [std::collections::BTreeSet<u64>; 2],
    uploads: std::sync::Weak<WriteBack>,
    next: u64,
    slots: BTreeMap<u64, Slot>,
    alternate: std::collections::BTreeSet<u64>,
    last_open: Option<(String, Instant)>,
    retry_at: Duration,
}

impl Registry {
    // Nautilus stats children while counting subfolders. A scan can be
    // larger than the entire link budget. Don't let it displace the
    // parent before the kernel's attribute TTL expires or while its
    // previews are in use. An actual preview open moves focus immediately.
    fn victim(&self, uri: &str) -> Option<u64> {
        if let Some(id) = self.alternate.iter().find(|id| self.slots[id].opens == 0) {
            return Some(*id);
        }
        // Keep one way to detect a zoom change in the current folder.
        // Otherwise only the preferred size could ever receive an open.
        let incoming = uri.rsplit_once('/')?.0;
        let other = &self.sizes[self.preferred.other() as usize];
        let spare = other.iter().copied().find(|id| self.slots[id].opens == 0);
        if let Some(id) = spare
            && other.len() > 1
        {
            return Some(id);
        }
        let Some((&id, slot)) = self
            .slots
            .iter()
            .find(|(_, slot)| slot.opens == 0 && slot.preview.class == self.preferred)
        else {
            // The first open at a new zoom can still be in flight.
            return spare;
        };
        let parent = slot.preview.uri.rsplit_once('/')?.0;
        if incoming
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
            && !self
                .last_open
                .as_ref()
                .is_some_and(|(dir, when)| dir == incoming && when.elapsed() < TTL)
            && (slot.created.elapsed() < TTL
                || self.last_open.as_ref().is_some_and(|(dir, when)| {
                    dir == parent && when.elapsed() < Duration::from_secs(30)
                }))
        {
            // Leave a way into a child when the parent took the entire
            // budget. One child open can then transfer focus to that folder.
            let &latest = self.sizes[self.preferred as usize].last()?;
            let newest = &self.slots[&latest];
            let dir = newest.preview.uri.rsplit_once('/')?.0;
            if newest.opens != 0 || dir == incoming {
                return None;
            }
            if dir != parent {
                return dir
                    .strip_prefix(parent)
                    .filter(|rest| rest.starts_with('/'))
                    .map(|_| latest);
            }
        }
        Some(id)
    }

    fn throttled(&self) -> bool {
        self.retry_at > crate::boottime()
            || self.uploads.upgrade().is_some_and(|u| u.reconnecting())
    }

    fn remove(&mut self, id: u64) -> bool {
        if self
            .slots
            .get(&id)
            .is_some_and(|slot| !slot.preview.unlink())
        {
            return false;
        }
        self.alternate.remove(&id);
        if let Some(slot) = self.slots.remove(&id) {
            self.sizes[slot.preview.class as usize].remove(&id);
        }
        true
    }
}

pub(super) fn eligible(path: &str, item: &Item) -> bool {
    let name = split(path).1;
    !item.folder
        && item.version.is_some()
        && !name.starts_with('.')
        && valid_name(name)
        && item.has_thumbnail.unwrap_or_else(|| {
            // Disk listings from before thumbnail support lack this field.
            name.rsplit_once('.').is_some_and(|(_, ext)| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "heic" | "heif" | "webp" | "mp4"
                )
            })
        })
}

pub(super) struct Provider {
    // Stop the private filesystem before dropping the pinned cache directory.
    _session: BackgroundSession,
    runtime: TempDir,
    directories: [Option<File>; 2],
    limit: usize,
    mount: PathBuf,
    registry: Arc<Mutex<Registry>>,
}

impl Provider {
    pub(super) fn watch_reconnect(&self, uploads: &Arc<WriteBack>) {
        self.registry.lock().uploads = Arc::downgrade(uploads);
    }

    pub(super) fn start(
        mount: &Path,
        drive: Arc<dyn Drive>,
        cache: Arc<Cache>,
        limit: usize,
    ) -> Result<Self> {
        let runtime =
            PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("Missing XDG_RUNTIME_DIR")?);
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".cache")))
            .context("Missing desktop cache location")?;
        let provider = Self::start_in(mount, drive, cache, &runtime, &base, limit)?;
        if std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|v| v.split(':').any(|s| s.eq_ignore_ascii_case("KDE")))
        {
            let mut registry = provider.registry.lock();
            if provider.directories[Size::Normal as usize].is_some() {
                registry.preferred = Size::Normal;
            }
            registry.prefer_kde_uri = true;
        }
        Ok(provider)
    }

    fn prepare_directories(mount: &Path, runtime: &Path, base: &Path) -> Result<[Option<File>; 2]> {
        let desktop = base.join("thumbnails");
        ensure!(
            runtime.is_absolute() && !desktop.starts_with(mount) && !runtime.starts_with(mount),
            "Overlapping thumbnail directories"
        );
        for ancestor in desktop.ancestors() {
            if ancestor.try_exists()? {
                ensure!(
                    !ancestor.canonicalize()?.starts_with(mount),
                    "Overlapping thumbnail directories"
                );
                break;
            }
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&desktop)?;
        let sizes = desktop.canonicalize()?;
        for dir in [runtime, &desktop] {
            let meta = dir.metadata()?;
            ensure!(
                meta.is_dir()
                    && meta.uid() == unsafe { libc::getuid() }
                    && meta.mode() & 0o022 == 0
                    && !dir.canonicalize()?.starts_with(mount),
                "Expected an owned thumbnail directory outside the mount"
            );
        }
        use std::os::unix::fs::OpenOptionsExt;
        let pin = |size: &str| -> Result<File> {
            ensure!(
                !sizes.join(size).starts_with(mount),
                "Overlapping thumbnail directories"
            );
            if size == "large" {
                // Large offers also check the two higher-resolution caches.
                ensure!(
                    !sizes.join("x-large").starts_with(mount)
                        && !sizes.join("xx-large").starts_with(mount),
                    "Overlapping thumbnail directories"
                );
            }
            let dir = sizes.join(size);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            let directory = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)?;
            let meta = directory.metadata()?;
            ensure!(
                meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o722 == 0o700,
                "Expected a writable private thumbnail directory"
            );
            CacheExchange::recover_directory(&directory)?;
            Ok(directory)
        };
        let directories = ["large", "normal"].map(|size| {
            pin(size).inspect_err(|e| eprintln!("Warning: {size} OneDrive thumbnails unavailable: {e:#}. Desktop previews may download originals.")).ok()
        });
        ensure!(
            directories.iter().any(Option::is_some),
            "No usable thumbnail cache size"
        );
        Ok(directories)
    }

    fn start_in(
        mount: &Path,
        drive: Arc<dyn Drive>,
        cache: Arc<Cache>,
        runtime: &Path,
        base: &Path,
        limit: usize,
    ) -> Result<Self> {
        let directories = Self::prepare_directories(mount, runtime, base)?;
        let runtime = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .prefix(".onedrive-previews-")
            .tempdir_in(runtime)?;
        let registry = Arc::new(Mutex::new(Registry::default()));
        if directories[Size::Large as usize].is_none() {
            registry.lock().preferred = Size::Normal;
        }
        let fs = Targets {
            drive: drive.clone(),
            cache,
            registry: registry.clone(),
        };
        let mut config = Config::default();
        config.n_threads = Some(3);
        config.mount_options = vec![
            MountOption::RO,
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoExec,
            MountOption::NoSuid,
            MountOption::FSName("onedrive-previews".into()),
        ];
        let session = fuser::spawn_mount(fs, runtime.path(), &config)?;
        drive.enable_thumbnail_listings(limit);
        Ok(Self {
            _session: session,
            runtime,
            directories,
            limit,
            mount: mount.into(),
            registry,
        })
    }

    pub(super) fn offer_at(
        &self,
        path: &str,
        relative: &str,
        item: &Item,
        shared: Option<Arc<shared::PreviewFolder>>,
        primary: bool,
    ) {
        let uri = file_uri(&self.mount.join(relative.trim_start_matches('/')));
        // Qt retains literal semicolons in fully encoded local URLs. An
        // escaped percent in a real filename is already encoded as %25.
        let kde = uri.contains("%3B").then(|| uri.replace("%3B", ";"));
        let (preferred, prefer_kde_uri) = {
            let registry = self.registry.lock();
            (registry.preferred, registry.prefer_kde_uri)
        };
        for class in [preferred, preferred.other()] {
            let qt = class == Size::Normal || prefer_kde_uri;
            let key = if qt {
                kde.as_ref().unwrap_or(&uri)
            } else {
                &uri
            };
            self.offer_size(path, key, item, shared.clone(), class, primary);
        }
        if let Some(kde) = &kde {
            self.offer_size(
                path,
                if prefer_kde_uri { &uri } else { kde },
                item,
                shared,
                Size::Large,
                false,
            );
        }
    }

    fn offer_size(
        &self,
        path: &str,
        uri: &str,
        item: &Item,
        shared: Option<Arc<shared::PreviewFolder>>,
        class: Size,
        primary: bool,
    ) {
        let Some(directory) = &self.directories[class as usize] else {
            return;
        };
        let filename = format!("{:x}.png", Md5::digest(uri.as_bytes()));
        // Pin the directory even if a cache cleaner moves it during this mount.
        let dir = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let link = dir.join(&filename);
        if let Ok(meta) = link.symlink_metadata() {
            // Refresh the target in place, without disturbing open handles
            // or following a link supplied by another process.
            if meta.is_symlink()
                && let Ok(target) = fs::read_link(&link)
                && let Some(id) = target
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(|s| s.parse::<u64>().ok())
                && let Some(slot) = self.registry.lock().slots.get_mut(&id)
                && slot.opens == 0
                && let Some(preview) = Arc::get_mut(&mut slot.preview)
                && preview.target == target
                && preview.uri == uri
                && preview.link == link
            {
                preview.item = item.clone();
                preview.path = path.into();
                preview.shared = shared;
                preview.data.take();
            }
            return;
        }
        // Never follow a size directory symlink back into the mount.
        use std::os::unix::fs::OpenOptionsExt;
        if class == Size::Large
            && ["x-large", "xx-large"]
                .into_iter()
                .filter_map(|size| {
                    File::options()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(dir.join("..").join(size))
                        .ok()
                })
                .any(|folder| {
                    fs::symlink_metadata(format!("/proc/self/fd/{}/{filename}", folder.as_raw_fd()))
                        .is_ok()
                })
        {
            return;
        }
        let mut registry = self.registry.lock();
        if registry.throttled() {
            return;
        }
        if registry.slots.len() >= self.limit {
            // Alternate spellings must never evict the shortcut links
            // just prepared for this directory.
            if !primary {
                return;
            }
            let old = if class != registry.preferred {
                // Move the spare link independently of preferred-size
                // navigation, even if the preferred PNG is already cached.
                let sizes = &registry.sizes[class as usize];
                let parent = uri.rsplit_once('/').map(|v| v.0);
                if self.limit < 2 {
                    return;
                }
                if let Some(&id) = sizes.iter().find(|id| registry.slots[id].opens == 0) {
                    let spare = &registry.slots[&id].preview;
                    if spare.uri.rsplit_once('/').map(|v| v.0) == parent
                        && matches!(spare.owns_link(), Ok(true))
                    {
                        return;
                    }
                    id
                } else if sizes.is_empty() {
                    let Some((&id, _)) = registry
                        .slots
                        .iter()
                        .find(|(_, slot)| slot.opens == 0 && slot.preview.path != path)
                    else {
                        return;
                    };
                    id
                } else {
                    return;
                }
            } else {
                let Some(old) = registry.victim(uri) else {
                    return;
                };
                old
            };
            if !registry.remove(old) {
                return;
            }
        }
        registry.next += 1;
        let id = registry.next + 1;
        let target = self.runtime.path().join(id.to_string());
        if CacheExchange::new(&link).offer(&target).is_err() {
            return;
        }
        registry.sizes[class as usize].insert(id);
        if !primary {
            registry.alternate.insert(id);
        }
        let preview = Preview {
            class,
            path: path.into(),
            item: item.clone(),
            shared,
            uri: uri.to_owned(),
            link,
            target,
            data: OnceLock::new(),
        };
        registry.slots.insert(
            id,
            Slot {
                preview: Arc::new(preview),
                opens: 0,
                created: Instant::now(),
            },
        );
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        for slot in self.registry.lock().slots.values() {
            slot.preview.unlink();
        }
    }
}

struct Targets {
    drive: Arc<dyn Drive>,
    cache: Arc<Cache>,
    registry: Arc<Mutex<Registry>>,
}

impl Targets {
    fn fetch(&self, entry: &Preview) -> Option<Vec<u8>> {
        if self.drive.disconnected() || self.registry.lock().throttled() {
            return None;
        }
        match entry.fetch(&*self.drive, &self.cache) {
            Ok(data) => Some(data),
            Err(err) => {
                let delay = err
                    .downcast_ref::<crate::drive::RetryAfter>()
                    .map(|d| d.0)
                    .or_else(|| {
                        err.downcast_ref::<reqwest::Error>()
                            .filter(|e| e.is_connect() || e.is_timeout())
                            .map(|_| Duration::from_secs(5))
                    });
                if let Some(after) = delay {
                    let mut map = self.registry.lock();
                    map.retry_at = map.retry_at.max(crate::boottime().saturating_add(after));
                }
                None
            }
        }
    }

    fn attr(&self, ino: INodeNo) -> Option<FileAttr> {
        let root = ino.0 == 1;
        // Housekeeping stats cache entries. Fetch only on open, then report
        // the exact encoded length to GLib's fstat before its private mmap.
        let size = if root {
            0
        } else {
            let map = self.registry.lock();
            let entry = &map.slots.get(&ino.0)?.preview;
            entry
                .data
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |data| data.len() as u64)
        };
        let now = SystemTime::now();
        Some(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: if root {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if root { 0o500 } else { 0o400 },
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    fn close(&self, ino: INodeNo) {
        let mut map = self.registry.lock();
        if let Some(slot) = map.slots.get_mut(&ino.0) {
            slot.opens -= 1;
            if slot.opens == 0 {
                map.remove(ino.0);
            }
        }
    }
}

impl Filesystem for Targets {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let id = name.to_str().and_then(|s| s.parse::<u64>().ok());
        if parent.0 == 1
            && let Some(id) = id
            && id > 1
            && let Some(attr) = self.attr(INodeNo(id))
        {
            reply.entry(&Duration::ZERO, &attr, Generation(0));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(ino) {
            Some(attr) => reply.attr(&Duration::ZERO, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        let entry = {
            let mut map = self.registry.lock();
            let Some(slot) = map.slots.get_mut(&ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            slot.opens += 1;
            let entry = slot.preview.clone();
            map.preferred = entry.class;
            // Large previews are shared. Only switch spelling when an
            // open distinguishes the two clients.
            if entry.class == Size::Normal || entry.uri.contains(';') {
                map.prefer_kde_uri = true;
            } else if entry.uri.contains("%3B") {
                map.prefer_kde_uri = false;
            }
            if let Some((dir, _)) = entry.uri.rsplit_once('/') {
                map.last_open = Some((dir.to_owned(), Instant::now()));
            }
            entry
        };
        if entry.data.get_or_init(|| self.fetch(&entry)).is_some() {
            reply.opened(FileHandle(ino.0), FopenFlags::empty());
        } else {
            self.close(ino);
            reply.error(Errno::ENOENT);
        }
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let map = self.registry.lock();
        let Some(data) = map
            .slots
            .get(&ino.0)
            .and_then(|s| s.preview.data.get())
            .and_then(Option::as_ref)
        else {
            return reply.error(Errno::EIO);
        };
        let start = offset.min(data.len() as u64) as usize;
        reply.data(&data[start..(start + size as usize).min(data.len())]);
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.close(ino);
        reply.ok();
    }
}
