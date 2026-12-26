//! Sharing has its own worker so a long recursive pin cannot block inspection.
use super::*;
use crate::{
    drive::Version,
    sharing::{Access, Reply, Request},
};

struct Ticket {
    path: String,
    version: Version,
    issued: Instant,
}

type Tickets = BTreeMap<String, Ticket>;

// Keep raw Graph errors, recipient addresses and URLs off the desktop bus.
fn failure(error: anyhow::Error, changing: bool) -> Reply {
    let errno = error
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error());
    let message = match errno {
        Some(libc::EACCES | libc::EPERM) => {
            "Access denied. Check your permissions and the organization's sharing policy."
        }
        Some(libc::EBUSY) => "Wait for pending edits to sync before sharing.",
        Some(libc::ENOENT | libc::ESTALE) => {
            "The selection changed. Refresh the folder and try again."
        }
        _ if changing => {
            "Could not confirm the change. Check access again before retrying. The selection may have changed, expired or been blocked by sharing policy."
        }
        _ => {
            "Could not inspect access. Browse the parent folder, check connectivity and permissions, and let pending changes sync first."
        }
    };
    Reply::Failed(message.into())
}

impl Actions {
    pub(crate) fn listen_sharing(self, device: &str) -> Result<desktop::Server> {
        let mut pending = Tickets::new();
        desktop::listen("share", device, move |data, stop| {
            let request: Request = serde_json::from_slice(data)?;
            let changing = matches!(request, Request::Add { .. });
            let reply = self
                .share(request, &mut pending, stop)
                .unwrap_or_else(|error| failure(error, changing));
            Ok(serde_json::to_vec(&reply)?)
        })
    }

    fn selection(&self, path: &str) -> Result<(Version, bool)> {
        let _names = self.namespace.read();
        let relative = self.cache.relative(path)?;
        ensure!(
            relative != "/"
                && !relative
                    .split('/')
                    .any(|n| matches!(n, ".shared-dest" | ".Trash") || n.starts_with(".Trash-")),
            "Protected selection"
        );
        ensure!(!self.cache.local_only(path)?, "Local only");
        if let Some(shared) = &self.shared {
            shared.guard_mutation(relative, true)?;
        }
        self.cache.require_clean(path)?;
        self.cache.require_parent(path)?;
        let (dir, name) = split(path);
        let parent = self.index.lock().register(dir.into());
        let listing = parent.listing.lock();
        let item = match listing.as_ref() {
            Some((_, items)) => items.get(name).cloned(),
            None => self
                .cache
                .browse_snapshot(dir)?
                .and_then(|mut snapshot| snapshot.items.remove(name)),
        }
        .context("Selection missing")?;
        Ok((item.version.context("Not synchronized")?, item.folder))
    }

    fn share(&self, request: Request, pending: &mut Tickets, stop: &AtomicBool) -> Result<Reply> {
        let work = self.drive.sharing().context("Sharing unavailable")?;
        ensure!(
            !self.drive.offline() && !stop.load(Ordering::Acquire),
            "Unavailable"
        );
        pending.retain(|_, t| t.issued.elapsed() < Duration::from_secs(600));
        match request {
            Request::Inspect(relative) => {
                let path = scope::absolute(self.cache.root(), &relative)?;
                let (version, folder) = self.selection(&path)?;
                let permissions = self.drive.permissions(&relative, &version)?;
                let ticket = if self.write {
                    ensure!(self.selection(&path)?.0 == version, "Changed");
                    let key: String = self.cache.lookup.lock().query_row(
                        "SELECT hex(randomblob(16))",
                        [],
                        |r| r.get(0),
                    )?;
                    if pending.len() >= 64
                        && let Some(old) = pending
                            .iter()
                            .min_by_key(|(_, t)| t.issued)
                            .map(|(k, _)| k.clone())
                    {
                        pending.remove(&old);
                    }
                    pending.insert(
                        key.clone(),
                        Ticket {
                            path,
                            version,
                            issued: Instant::now(),
                        },
                    );
                    Some(key)
                } else {
                    None
                };
                Ok(Reply::Access(Access {
                    permissions,
                    ticket,
                    folder,
                    work,
                }))
            }
            Request::Add { ticket, grant } => {
                ensure!(self.write, "Read only");
                grant.validate(work)?;
                let Ticket { path, version, .. } =
                    pending.remove(&ticket).context("Review expired")?;
                ensure!(
                    self.selection(&path)?.0 == version && !stop.load(Ordering::Acquire),
                    "Selection changed"
                );
                let result = self
                    .drive
                    .grant(self.cache.relative(&path)?, &version, &grant);
                // A failed response can still mean that access changed.
                // Refresh independently of the outcome; never repeat the grant.
                let _ = self.list(split(&path).0, Instant::now(), stop);
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drive::{Local, Replacement},
        sharing::{Grant, Permission, send},
    };
    use std::{
        fs::{self, File},
        path::Path,
        sync::atomic::AtomicUsize,
    };

    struct TestDrive(Local, Arc<AtomicUsize>);
    impl Drive for TestDrive {
        fn identity(&self) -> String {
            self.0.identity()
        }
        fn list(&self, path: &str) -> Result<Listing> {
            self.0.list(path)
        }
        fn sharing(&self) -> Option<bool> {
            Some(false)
        }
        fn permissions(&self, path: &str, _: &Version) -> Result<Vec<Permission>> {
            assert_eq!(path, "/docs");
            Ok(vec![Permission {
                description: "Test · read".into(),
                link: None,
            }])
        }
        fn grant(&self, path: &str, version: &Version, _: &Grant) -> Result<Reply> {
            ensure!(
                self.existing_folder(path)?.version.as_ref() == Some(version),
                "Stale"
            );
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(Reply::Invited)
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
        fn rename(
            &self,
            _: &str,
            _: &str,
            _: &Version,
            _: Option<Replacement<'_>>,
        ) -> Result<Item> {
            unreachable!()
        }
        fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn sharing_socket_checks_scope_mode_and_single_use_selection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        fs::create_dir_all(remote.join("docs"))?;
        let calls = Arc::new(AtomicUsize::new(0));
        let device = format!("999:{}", std::process::id());
        let ask = |req: &Request| send(&device, Some(std::process::id() as i32), req);
        let inspect = || -> Result<_> {
            let Reply::Access(a) = ask(&Request::Inspect("/docs".into()))? else {
                anyhow::bail!("Expected access")
            };
            assert!(a.folder && !a.work && a.permissions.len() == 1);
            Ok(a.ticket)
        };
        let add = |ticket| Request::Add {
            ticket,
            grant: Grant::Invite {
                emails: vec!["example@example.org".into()],
                edit: false,
                notify: false,
                message: String::new(),
            },
        };
        for write in [false, true] {
            let mount = Mount::new(
                Box::new(TestDrive(Local(remote.clone()), calls.clone())),
                Cache::open(&tmp.path().join("state"), 0)?,
                write,
                Duration::from_secs(30),
            )?;
            mount.cache.store_directory("/", &mount.drive.list("/")?)?;
            let _server = Actions::new(&mount).listen_sharing(&device)?;
            for bad in ["/", "/../docs", "/.Trash/docs", "/.shared-dest/docs"] {
                assert!(matches!(
                    ask(&Request::Inspect(bad.into()))?,
                    Reply::Failed(_)
                ));
            }
            assert!(matches!(ask(&add("invalid".into()))?, Reply::Failed(_)));
            let ticket = inspect()?;
            assert_eq!(ticket.is_some(), write);
            if let Some(ticket) = ticket {
                let request = add(ticket);
                assert!(matches!(ask(&request)?, Reply::Invited));
                assert!(matches!(ask(&request)?, Reply::Failed(_)));
                let stale = add(inspect()?.unwrap());
                fs::rename(remote.join("docs"), remote.join("old"))?;
                fs::create_dir(remote.join("docs"))?;
                assert!(matches!(ask(&stale)?, Reply::Failed(_)));
            }
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        Ok(())
    }
}
