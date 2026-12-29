//! Sharing has its own worker so a long recursive pin cannot block inspection.
use super::*;
use crate::{
    drive::Version,
    sharing::{Access, Permission, Removal, Reply, Request},
};

struct Ticket {
    path: String,
    version: Version,
    issued: Instant,
    reviewed: BTreeMap<usize, Permission>,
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

fn encode_reply(mut reply: Reply) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&reply)?;
    if bytes.len() > 8 * 1024 * 1024
        && let Reply::Access(access) = &mut reply
    {
        // Keep large inspections compatible with the desktop socket limit.
        // People descriptions still carry the names, as on older mounts.
        for p in &mut access.permissions {
            if p.section == crate::sharing::Section::People {
                p.associated_identities.clear();
            }
        }
        return Ok(serde_json::to_vec(&reply)?);
    }
    Ok(bytes)
}

#[test]
fn large_reviews_preserve_descriptions_and_link_details() -> Result<()> {
    use crate::sharing::Section;
    let person = Permission {
        section: Section::People,
        description: "x".repeat(1000),
        associated_identities: vec!["x".repeat(1000)],
        ..Default::default()
    };
    let mut permissions = vec![person; 4500];
    permissions.push(Permission {
        section: Section::Links,
        associated_identities: vec!["Sam".into()],
        ..Default::default()
    });
    let bytes = encode_reply(Reply::Access(Access {
        permissions,
        ticket: None,
        folder: false,
        work: false,
    }))?;
    assert!(bytes.len() <= 8 * 1024 * 1024);
    let Reply::Access(access) = serde_json::from_slice(&bytes)? else {
        panic!()
    };
    assert_eq!(access.permissions[0].description.len(), 1000);
    assert!(access.permissions[0].associated_identities.is_empty());
    assert_eq!(access.permissions[4500].associated_identities, ["Sam"]);
    Ok(())
}

impl Actions {
    pub(crate) fn listen_sharing(self, device: &str) -> Result<desktop::Server> {
        let mut pending = Tickets::new();
        desktop::listen("share", device, move |data, stop| {
            let request: Request = serde_json::from_slice(data)?;
            let changing = !matches!(request, Request::Inspect(_));
            let reply = self
                .share(request, &mut pending, stop)
                .unwrap_or_else(|error| failure(error, changing));
            encode_reply(reply)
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
            !self.drive.offline() && !self.drive.disconnected() && !stop.load(Ordering::Acquire),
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
                            reviewed: permissions
                                .iter()
                                .enumerate()
                                .filter(|(_, p)| p.removable || p.can_edit.is_some())
                                .map(|(i, p)| (i, p.clone()))
                                .collect(),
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
            Request::Add { ref ticket, .. }
            | Request::Revoke { ref ticket, .. }
            | Request::ChangeRole { ref ticket, .. } => {
                ensure!(self.write, "Read only");
                let Ticket {
                    path,
                    version,
                    reviewed,
                    ..
                } = pending.remove(ticket).context("Review expired")?;
                ensure!(
                    self.selection(&path)?.0 == version && !stop.load(Ordering::Acquire),
                    "Selection changed"
                );
                let relative = self.cache.relative(&path)?;
                let result = match request {
                    Request::Add { grant, .. } => {
                        grant.validate(work)?;
                        self.drive.grant(relative, &version, &grant)
                    }
                    Request::ChangeRole { index, role, .. } => {
                        let p = reviewed.get(&index).context("Permission unavailable")?;
                        ensure!(role.allowed(p.can_edit), "Unsupported role change");
                        self.drive
                            .change_role(relative, &version, p, role)
                            .map(|()| Reply::RoleChanged)
                    }
                    Request::Revoke { index, action, .. } => {
                        let permission = reviewed
                            .get(&index)
                            .filter(|p| p.removable)
                            .context("Link unavailable")?;
                        if let Removal::Recipient(i) = action {
                            ensure!(
                                work && i < permission.recipients.len(),
                                "Recipient unavailable"
                            );
                        }
                        self.drive
                            .revoke(relative, &version, permission, action)
                            .map(|()| Reply::Revoked)
                    }
                    _ => unreachable!(),
                };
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
        sharing::{Grant, send},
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
            Ok(vec![
                Permission {
                    description: "Anyone with the link · read".into(),
                    id: Some("reviewed".into()),
                    removable: true,
                    ..Default::default()
                },
                Permission {
                    id: Some("person".into()),
                    can_edit: Some(true),
                    ..Default::default()
                },
            ])
        }
        fn change_role(
            &self,
            path: &str,
            _: &Version,
            p: &Permission,
            role: crate::sharing::Direct,
        ) -> Result<()> {
            assert_eq!(path, "/docs");
            assert_eq!(p.id.as_deref(), Some("person"));
            assert!(role.allowed(p.can_edit));
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn revoke(&self, path: &str, _: &Version, p: &Permission, action: Removal) -> Result<()> {
            assert_eq!(path, "/docs");
            assert_eq!(p.id.as_deref(), Some("reviewed"));
            assert!(matches!(action, Removal::DisableLink));
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(())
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
            assert!(a.folder && !a.work && a.permissions.len() == 2);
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
            let revoke = |ticket, index, action| Request::Revoke {
                ticket,
                index,
                action,
            };
            assert!(matches!(
                ask(&revoke("invalid".into(), 0, Removal::DisableLink))?,
                Reply::Failed(_)
            ));
            let ticket = inspect()?;
            assert_eq!(ticket.is_some(), write);
            if let Some(ticket) = ticket {
                use crate::sharing::Direct;
                for (index, role, allowed) in [
                    (0, Direct::Remove, false),
                    (1, Direct::Edit, false),
                    (1, Direct::View, true),
                    (1, Direct::Remove, true),
                ] {
                    let req = Request::ChangeRole {
                        ticket: inspect()?.unwrap(),
                        index,
                        role,
                    };
                    assert_eq!(matches!(ask(&req)?, Reply::RoleChanged), allowed);
                    assert!(matches!(ask(&req)?, Reply::Failed(_)));
                }
                let request = add(ticket);
                assert!(matches!(ask(&request)?, Reply::Invited));
                assert!(matches!(ask(&request)?, Reply::Failed(_)));
                for (index, action) in [(1, Removal::DisableLink), (0, Removal::Recipient(0))] {
                    assert!(matches!(
                        ask(&revoke(inspect()?.unwrap(), index, action))?,
                        Reply::Failed(_)
                    ));
                }
                let remove = revoke(inspect()?.unwrap(), 0, Removal::DisableLink);
                assert!(matches!(ask(&remove)?, Reply::Revoked));
                assert!(matches!(ask(&remove)?, Reply::Failed(_)));
                let stale = add(inspect()?.unwrap());
                fs::rename(remote.join("docs"), remote.join("old"))?;
                fs::create_dir(remote.join("docs"))?;
                assert!(matches!(ask(&stale)?, Reply::Failed(_)));
            }
        }
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        Ok(())
    }
}
