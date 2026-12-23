//! Share a recent verification of a destination path between move workers.
//! Graph conditions the PATCH on the source, not on the destination folder.
use super::{encoded_path, text};
use crate::drive::{error, split};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(5);
const MAX_FOLDERS: usize = 64;

struct Verified {
    id: String,
    etag: Option<String>,
    checked: Instant,
}

type Slot = Arc<Mutex<Option<Verified>>>;

#[derive(Default)]
pub(super) struct MoveParents {
    slots: Mutex<HashMap<String, Slot>>,
}

fn verify(row: &Value, path: &str, expected: Option<&str>) -> Result<Verified> {
    if !row["folder"].is_object() || !row["remoteItem"].is_null() || !row["deleted"].is_null() {
        bail!(error(libc::ENOTDIR));
    }
    let id = text(row, "id")?;
    if id.is_empty()
        || expected.is_some_and(|want| want != id)
        || (path != "/" && row["name"].as_str() != Some(split(path).1))
    {
        bail!(error(libc::ESTALE));
    }
    // Never turn a wildcard or list into an If-None-Match validator.
    let etag = row["eTag"].as_str().filter(|tag| {
        tag.strip_prefix("W/")
            .unwrap_or(tag)
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|s| !s.is_empty() && !s.contains('"') && !s.contains(char::is_control))
    });
    Ok(Verified {
        id: id.into(),
        etag: etag.map(str::to_owned),
        checked: Instant::now(),
    })
}

/// A folder can itself move without changing its ID. Use Graph's optional
/// path as a hint only: mounts may start below the drive root, and path
/// escaping varies. Ask for the moved file by path on any ambiguity.
pub(super) fn confirmed(reference: &Value, path: &str, id: &str) -> Result<bool> {
    match reference["id"].as_str() {
        Some(actual) if actual != id => bail!(error(libc::ESTALE)),
        None => return Ok(false),
        _ => {}
    }
    if path == "/" {
        return Ok(true);
    }
    if reference["name"]
        .as_str()
        .is_some_and(|n| n != split(path).1)
    {
        return Ok(false);
    }
    Ok(reference["path"]
        .as_str()
        .is_none_or(|remote| remote.ends_with(path) || remote.ends_with(&encoded_path(path))))
}

impl MoveParents {
    pub(super) fn clear(&self) {
        self.slots.lock().clear();
    }

    pub(super) fn forget(&self, path: &str) {
        self.slots.lock().remove(path);
    }

    pub(super) fn listed(&self, dir: &str) {
        // A fresh ancestor listing may reveal a rename or replacement.
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.slots
            .lock()
            .retain(|path, _| path == dir || !path.starts_with(&prefix));
    }

    /// `fetch` reads by path and returns None only for HTTP 304.
    pub(super) fn get(
        &self,
        path: &str,
        expected: Option<&str>,
        mut fetch: impl FnMut(Option<&str>) -> Result<Option<Value>>,
    ) -> Result<String> {
        // Only reuse checks for a journaled identity or the fixed mount
        // root. If invalidations keep racing the GET, fall back to a direct
        // check instead of starving the move or blocking shutdown.
        for _ in 0..2 {
            if expected.is_none() && path != "/" {
                break;
            }
            let slot = {
                let mut slots = self.slots.lock();
                if slots.len() >= MAX_FOLDERS && !slots.contains_key(path) {
                    slots.retain(|_, slot| Arc::strong_count(slot) > 1);
                }
                slots.entry(path.into()).or_default().clone()
            };
            // Hold only this path's lock across the GET. A delta or listing
            // can remove the slot without blocking on the network.
            let mut cached = slot.lock();
            let current = || {
                self.slots
                    .lock()
                    .get(path)
                    .is_some_and(|s| Arc::ptr_eq(s, &slot))
            };
            if !current() {
                continue;
            }
            let matches_id = |p: &Verified| expected.is_none_or(|id| id == p.id);
            if let Some(p) = cached.as_ref()
                && matches_id(p)
                && p.checked.elapsed() < FRESH
            {
                event!("move parent verification reused");
                return Ok(p.id.clone());
            }
            let old = cached.take().filter(matches_id);
            let response = fetch(old.as_ref().and_then(|p| p.etag.as_deref()))?;
            // Don't publish an in-flight response invalidated by a change.
            if !current() {
                continue;
            }
            let parent = match response {
                Some(row) => verify(&row, path, expected)?,
                None => {
                    let mut old = old
                        .filter(|p| p.etag.is_some())
                        .context("Unexpected unconditional 304")?;
                    old.checked = Instant::now();
                    old
                }
            };
            let id = parent.id.clone();
            *cached = Some(parent);
            return Ok(id);
        }
        self.forget(path);
        let row = fetch(None)?.ok_or_else(|| error(libc::ESTALE))?;
        Ok(verify(&row, path, expected)?.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    fn folder(id: &str) -> Value {
        json!({"id": id, "name": "Docs", "folder": {}, "eTag": "\"{folder},7\""})
    }

    fn expire(cache: &MoveParents) {
        let slot = cache.slots.lock()["/Docs"].clone();
        slot.lock().as_mut().unwrap().checked -= FRESH;
    }

    #[test]
    fn three_workers_share_one_verification_for_a_burst_of_45_moves() {
        let cache = MoveParents::default();
        let barrier = Barrier::new(3);
        let calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    barrier.wait();
                    for _ in 0..15 {
                        let id = cache
                            .get("/Docs", Some("a"), |tag| {
                                assert!(tag.is_none());
                                calls.fetch_add(1, Ordering::Relaxed);
                                Ok(Some(folder("a")))
                            })
                            .unwrap();
                        assert_eq!(id, "a");
                    }
                });
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn expiry_revalidates_by_tag_without_extending_on_hits() -> Result<()> {
        let cache = MoveParents::default();
        cache.get("/Docs", Some("a"), |_| Ok(Some(folder("a"))))?;
        let checked = || cache.slots.lock()["/Docs"].lock().as_ref().unwrap().checked;
        let first = checked();
        cache.get("/Docs", Some("a"), |_| panic!("unexpected GET"))?;
        assert_eq!(first, checked());
        expire(&cache);
        assert_eq!(
            cache.get("/Docs", Some("a"), |tag| {
                assert_eq!(tag, Some("\"{folder},7\""));
                Ok(None) // 304
            })?,
            "a"
        );
        cache.get("/Docs", Some("a"), |_| panic!("unexpected GET after 304"))?;
        expire(&cache);
        let err = cache
            .get("/Docs", Some("a"), |_| Ok(Some(folder("replacement"))))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::ESTALE)
        );
        // A failed refresh must not revive the old tag or folder.
        assert!(
            cache
                .get("/Docs", Some("a"), |tag| {
                    assert!(tag.is_none());
                    Ok(None)
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reject_aliases_shortcuts_and_unrelated_identities() -> Result<()> {
        let cache = MoveParents::default();
        for (field, value) in [
            ("name", json!("docs")),
            ("folder", Value::Null),
            ("remoteItem", json!({})),
            ("deleted", json!({})),
        ] {
            let mut row = folder("a");
            row[field] = value;
            assert!(
                cache
                    .get("/Docs", Some("a"), |_| Ok(Some(row.clone())))
                    .is_err()
            );
        }
        cache.get("/Docs", Some("a"), |_| Ok(Some(folder("a"))))?;
        assert_eq!(
            cache.get("/Docs", Some("b"), |tag| {
                assert!(tag.is_none());
                Ok(Some(folder("b")))
            })?,
            "b"
        );
        assert_eq!(
            cache.get("/Docs", None, |_| Ok(Some(folder("fresh"))))?,
            "fresh"
        );
        assert_eq!(cache.get("/", None, |_| Ok(Some(folder("root"))))?, "root");
        assert_eq!(
            cache.get("/", None, |_| panic!("unexpected root GET"))?,
            "root"
        );
        Ok(())
    }

    #[test]
    fn an_ancestor_refresh_or_failed_move_discards_verification() -> Result<()> {
        let cache = MoveParents::default();
        let path = "/Work/Docs";
        cache.get(path, Some("a"), |_| Ok(Some(folder("a"))))?;
        cache.listed("/Workshop");
        cache.get(path, Some("a"), |_| panic!("unrelated refresh"))?;
        cache.listed("/Work");
        let mut requests = 0;
        cache.get(path, Some("a"), |tag| {
            requests += 1;
            assert!(tag.is_none());
            Ok(Some(folder("a")))
        })?;
        assert_eq!(requests, 1);
        cache.forget(path);
        assert!(
            cache
                .get(path, Some("a"), |_| Ok(Some(folder("b"))))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn invalidating_an_inflight_lookup_does_not_block_other_folders_or_republish_it() {
        let cache = MoveParents::default();
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let wait = wait;
                let mut calls = 0;
                let result = cache.get("/Docs", Some("a"), |_| {
                    calls += 1;
                    if calls == 1 {
                        started.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(3)).unwrap();
                        Ok(Some(folder("a")))
                    } else {
                        Ok(Some(folder("replacement")))
                    }
                });
                assert!(result.is_err());
                assert_eq!(calls, 2);
            });
            ready.recv_timeout(Duration::from_secs(3)).unwrap();
            cache
                .get("/Other/Docs", Some("b"), |_| Ok(Some(folder("b"))))
                .unwrap();
            cache.clear();
            release.send(()).unwrap();
            worker.join().unwrap();
        });
    }

    #[test]
    fn check_patch_parent_identity_and_fall_back_on_ambiguous_paths() -> Result<()> {
        let path = "/Work/Two Words";
        let check = |row| confirmed(&row, path, "a");
        assert!(check(
            json!({"id":"a","path":"/drive/root:/Mounted/Work/Two%20Words"})
        )?);
        assert!(check(
            json!({"id":"a","path":"/drive/root:/Work/Two Words"})
        )?);
        assert!(!check(
            json!({"id":"a","path":"/drive/root:/Moved/Two Words"})
        )?);
        assert!(!check(json!({"id":"a","name":"Renamed"}))?);
        assert!(!check(json!({}))?);
        assert!(check(json!({"id":"b"})).is_err());
        Ok(())
    }
}
