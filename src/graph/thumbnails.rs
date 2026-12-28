//! Thumbnail links are temporary capabilities. Keep a bounded set in memory,
//! separate from serializable listings and debug output.
use super::*;
use hashlink::LinkedHashMap;
use std::collections::BTreeMap;

const LIMIT: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const LINK_TTL: Duration = Duration::from_secs(120);

pub(super) fn url(row: &Value) -> Option<&str> {
    if !row["file"].is_object() || !row["remoteItem"].is_null() || !row["deleted"].is_null() {
        return None;
    }
    let sets = row["thumbnails"].as_array()?;
    // Never use "source": it can be the original image.
    ["medium", "small", "large"].into_iter().find_map(|size| {
        sets.iter()
            .filter_map(|set| set[size]["url"].as_str())
            .find(|s| s.len() <= 8192 && s.starts_with("https://"))
    })
}

#[derive(Default)]
pub(super) struct Batch(BTreeMap<String, (Version, String)>);

impl Batch {
    pub(super) fn observe(&mut self, name: &str, row: &Value, limit: usize) {
        if name.starts_with('.') {
            return;
        }
        if let Some(link) = url(row)
            && let (Some(id), Some(etag)) = (row["id"].as_str(), row["eTag"].as_str())
        {
            let version = Version {
                id: id.into(),
                etag: etag.into(),
            };
            self.0.insert(name.into(), (version, link.into()));
            if self.0.len() > limit {
                self.0.pop_last();
            }
        }
    }
}

struct Link {
    etag: String,
    url: String,
    expiry: Duration,
}

pub(super) struct Links {
    pub(super) limit: usize,
    // Index by item ID so a large listing doesn't rescan the whole cache
    // for every insert. Insertion order also gives us expiry order.
    by_id: Mutex<LinkedHashMap<String, Link>>,
}

impl Links {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            by_id: Mutex::default(),
        }
    }

    pub(super) fn remember(&self, batch: Batch, items: &Listing) {
        let mut links = self.by_id.lock();
        let now = boottime();
        while links.front().is_some_and(|(_, link)| link.expiry <= now) {
            links.pop_front();
        }
        for (name, (version, link)) in batch.0 {
            if items.get(&name).is_some_and(|i| {
                i.has_thumbnail == Some(true) && i.version.as_ref() == Some(&version)
            }) {
                links.insert(
                    version.id,
                    Link {
                        etag: version.etag,
                        url: link,
                        expiry: now + LINK_TTL,
                    },
                );
                if links.len() > self.limit {
                    links.pop_front();
                }
            }
        }
    }

    fn take(&self, version: &Version) -> Option<String> {
        let mut links = self.by_id.lock();
        if links.get(&version.id)?.etag != version.etag {
            return None;
        }
        let link = links.remove(&version.id)?;
        (link.expiry > boottime()).then_some(link.url)
    }
}

#[test]
fn thumbnail_links_respect_large_listings_and_version_changes() {
    let links = Links::new(10_000);
    let mut batch = Batch::default();
    let mut items = Listing::new();
    for i in (0..=10_000).rev() {
        let name = format!("{i:05}.jpg");
        let row = json!({"id": name, "eTag": "first", "size": 3, "file": {},
            "lastModifiedDateTime":"2026-01-01T00:00:00Z",
            "thumbnails":[{"medium":{"url":"https://cdn.example.org/preview"}}]});
        batch.observe(&name, &row, links.limit);
        items.insert(name, item(&row).unwrap());
    }
    assert_eq!(batch.0.len(), links.limit);
    links.remember(batch, &items);
    let version = |name: &str| items[name].version.as_ref().unwrap();
    assert!(links.take(version("10000.jpg")).is_none());
    let mut changed = version("09999.jpg").clone();
    changed.etag = "changed".into();
    assert!(links.take(&changed).is_none());
    assert!(links.take(version("09999.jpg")).is_some());
    assert!(links.take(version("00000.jpg")).is_some());
    assert!(links.take(version("00000.jpg")).is_none());
}

impl Graph {
    pub(super) fn thumbnail_row(&self, address: &str) -> Result<Value> {
        let request = self.request(Method::GET, address)?.timeout(TIMEOUT);
        let row = serde_json::from_reader(self.send("thumbnail", request)?.take(LIMIT));
        // Blocking response timeouts during body reads surface as I/O errors.
        if row.as_ref().is_err_and(serde_json::Error::is_io) {
            return row.context(crate::drive::RetryAfter(TIMEOUT));
        }
        Ok(row?)
    }

    pub(super) fn fetch_shared_thumbnail(
        &self,
        link: &crate::drive::Shortcut,
        path: &str,
        item: &Item,
    ) -> Result<Vec<u8>> {
        // A cached owner URL could outlive the share. Obtain a fresh one
        // through the exact subtree and check membership again after transfer.
        let root = shared::address(&link.drive, &link.folder)?;
        let address = endpoint(&root, path, "");
        let checked = |query: &str| -> Result<Value> {
            let row = self.thumbnail_row(&format!("{address}{query}"))?;
            shared::check_file(&row, &link.drive, item)?;
            Ok(row)
        };
        ensure!(item.version.is_some(), "Missing shared file version");
        let row = checked("?$expand=thumbnails")?;
        let bytes = self.preview_bytes(url(&row).context("No shared thumbnail available")?)?;
        checked("")?;
        Ok(bytes)
    }

    fn preview_metadata(&self, path: &str, version: &Version, expand: &str) -> Result<Value> {
        let address = endpoint(&self.root, path, "") + expand;
        let row = self.thumbnail_row(&address)?;
        shared::check_member(&row, &self.drive_id, crate::drive::split(path).1)?;
        ensure!(
            row["file"].is_object() && item(&row)?.version.as_ref() == Some(version),
            "Stale preview"
        );
        Ok(row)
    }

    fn preview_bytes(&self, link: &str) -> Result<Vec<u8>> {
        let response = self.transfer("thumbnail", Method::GET, link, |r| r.timeout(TIMEOUT))?;
        let mut data = Vec::new();
        let result = response.take(LIMIT + 1).read_to_end(&mut data);
        activity::THUMBNAIL_BYTES.fetch_add(data.len() as u64, Relaxed);
        result.context(crate::drive::RetryAfter(TIMEOUT))?;
        ensure!(data.len() as u64 <= LIMIT, "Oversized preview");
        Ok(data)
    }

    pub(super) fn fetch_thumbnail(&self, path: &str, version: &Version) -> Result<Vec<u8>> {
        let listed = self
            .thumbnail_links
            .get()
            .and_then(|links| links.take(version));
        let data = match listed.map(|link| self.preview_bytes(&link)) {
            Some(Ok(data)) => data,
            Some(Err(e))
                if !matches!(
                    e.downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error),
                    Some(libc::EACCES | libc::ENOENT | libc::ESTALE)
                ) =>
            {
                return Err(e);
            }
            // Disk snapshots have no signed link. Refresh an expired link once.
            _ => {
                let row = self.preview_metadata(path, version, "?$expand=thumbnails")?;
                self.preview_bytes(url(&row).context("No thumbnail available")?)?
            }
        };
        self.preview_metadata(path, version, "")?;
        Ok(data)
    }
}
