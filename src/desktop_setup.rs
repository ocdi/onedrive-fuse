//! A single setup session. The companion can abandon sign-in or browsing by
//! closing the pipes. Finish saves a profile; Mount uses its existing settings.
use crate::{
    mountpoint, separate, serve,
    service::Service,
    settings::{self, Mode, Settings},
    setup_protocol::{self, Account, Options, Reply, Request},
    state_path,
};
use anyhow::{Context, Result, bail, ensure};
use pilvora::{
    cache::Cache,
    drive::{Drive, Local},
    fs::Mount,
    graph::{Graph, Library, LinkFolder, LinkSource, SignIn, Target},
};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn reply(event: Reply) -> Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &event)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn request() -> Result<Request> {
    let mut line = String::new();
    ensure!(io::stdin().read_line(&mut line)? > 0, "Setup cancelled");
    serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("Invalid setup request"))
}

fn choose(libraries: &[Library]) -> Result<usize> {
    reply(Reply::Libraries {
        names: libraries.iter().map(|l| l.name.clone()).collect(),
    })?;
    let Request::Select { index } = request()? else {
        bail!("Expected a library selection")
    };
    ensure!(index < libraries.len(), "Invalid library selection");
    Ok(index)
}

fn open_browser(url: &str) -> Result<()> {
    reply(Reply::Browser { url: url.into() })
}

// Even if the selected access mode still has a matching token from a
// previous registration, switching the profile requires a new sign-in.
fn apply_registration_change(settings: &Settings, account: &mut Account) -> bool {
    let changed = settings.local.is_none()
        && !account.matches_registration(&settings.setup_client_id(), &settings.tenant);
    account.fresh |= changed;
    changed
}

#[test]
fn registration_switch_requires_fresh_login_independent_of_the_keyring_slot() {
    let profile = Settings {
        client_id: Some("abc".into()),
        tenant: "example.org".into(),
        ..Default::default()
    };
    for (id, tenant, changed) in [
        ("abc", "example.org", false),
        ("ABC", "Example.ORG", false),
        ("def", "example.org", true),
        ("abc", "common", true),
    ] {
        let mut account = Account {
            client_id: id.into(),
            tenant: tenant.into(),
            site: None,
            mode: Mode::ReadOnly,
            shared_folders: None,
            remember: true,
            fresh: false,
            browser: false,
        };
        assert_eq!(apply_registration_change(&profile, &mut account), changed);
        assert_eq!(account.fresh, changed);
        account.fresh = true;
        apply_registration_change(&profile, &mut account);
        assert!(account.fresh);
    }
}

enum Connection {
    Local,
    Drive(Graph),
    Link(LinkFolder, String),
}

fn sign_in(
    settings: &mut Settings,
    state: &Path,
    account: Account,
    raw: Option<&str>,
) -> Result<Connection> {
    settings.mode = account.mode;
    settings.shared_folders = account.shared_folders.unwrap_or(settings.shared_folders);
    ensure!(
        !settings.shared_folders || settings.local.is_none(),
        "Shared folders require a Microsoft profile"
    );
    if settings.local.is_some() {
        ensure!(
            !account.remember && account.site.is_none(),
            "Local profiles cannot use Microsoft sign-in"
        );
        return Ok(Connection::Local);
    }
    let target = match account.site.as_deref() {
        Some(url) => Target::Site {
            url,
            select: choose,
        },
        None => settings.drive_id.as_deref().map_or(
            if settings.shared_folders {
                Target::SharedOneDrive
            } else {
                Target::OneDrive
            },
            Target::Library,
        ),
    };
    let library = !matches!(target, Target::OneDrive | Target::SharedOneDrive);
    // Check keyring access before sending the user to the browser. A new
    // state directory must never inherit a previous profile's sign-in.
    let existing = if account.remember && state.try_exists()? {
        Some(state.canonicalize()?)
    } else {
        None
    };
    let remember = account
        .remember
        .then_some(existing.as_deref().unwrap_or(state));
    let source = raw
        .map(LinkSource::New)
        .or_else(|| settings.link_target.as_ref().map(LinkSource::Saved));
    let prompt = SignIn::Desktop {
        prompt: |code, url| {
            reply(Reply::Code {
                code: code.to_owned(),
                verification_uri: Some(url.to_owned()),
            })
        },
        browser: account.browser.then_some(open_browser),
        fresh: raw.is_some() || account.browser || account.fresh || existing.is_none(),
        personal: source.is_none()
            && !library
            && account.tenant.eq_ignore_ascii_case("common")
            && Graph::cached_personal_drive(state)?,
    };
    let connection = if let Some(source) = source {
        ensure!(
            account.site.is_none() && settings.mode != Mode::WriteBack && !settings.shared_folders,
            "Shared folder profiles support read-only or immediate writes only"
        );
        let (link, target, name) = LinkFolder::login(
            account.client_id.clone(),
            &account.tenant,
            source,
            settings.mode == Mode::Write,
            remember,
            prompt,
        )?;
        settings.link_target = Some(target);
        Connection::Link(link, name)
    } else {
        let graph = Graph::login_target(
            account.client_id.clone(),
            &account.tenant,
            target,
            "/",
            settings.mode != Mode::ReadOnly,
            remember,
            prompt,
        )?;
        graph.check_profile(state)?;
        if library {
            settings.drive_id = Some(graph.drive_id().to_owned());
        }
        Connection::Drive(graph)
    };
    settings.client_id = Some(account.client_id);
    settings.tenant = account.tenant;
    settings.remember = account.remember;
    Ok(connection)
}

fn prepare(
    settings: &Settings,
    graph: &mut Connection,
    options: &Options,
    state: &Path,
    managed: bool,
) -> Result<PathBuf> {
    ensure!(
        !managed || options.login,
        "This profile already has a login service"
    );
    ensure!(
        !options.login || settings.remember || settings.local.is_some(),
        "Login startup needs a remembered sign-in"
    );
    let mount = settings::expand(&options.mountpoint)?;
    separate(&mount, state)?;
    if matches!(graph, Connection::Link(..)) {
        ensure!(
            options.folder == "/" && !options.pin && !options.cloud_thumbnails.unwrap_or(false),
            "Shared folder profiles use the linked folder without offline downloads or cloud thumbnails"
        );
    }
    if matches!(graph, Connection::Local) {
        ensure!(
            options.folder == "/",
            "Local profiles use the entire test folder"
        );
    }
    if !mount.try_exists()? {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&mount)
            .context("Cannot create the mount folder")?;
    }
    let mount = mountpoint::prepare(&mount)?;
    separate(&mount, state)?;
    if let Some(path) = &settings.local {
        let local = path.canonicalize()?;
        ensure!(local.is_dir(), "Expected a local test directory");
        separate(&local, &mount)?;
        separate(&local, state)?;
    }
    // Keep browsing relative to the drive root on validation failures.
    if let Connection::Drive(graph) = graph {
        graph.select_folder(&options.folder)?;
    }
    Ok(mount)
}

fn preserve_overrides(original: &Settings, settings: &mut Settings) {
    // Sign-in resolves an omitted ID before the profile is published.
    if original.setup_client_id() == settings.setup_client_id() {
        settings.state.clone_from(&original.state);
        settings.client_id.clone_from(&original.client_id);
    }
}

#[test]
fn resolved_application_id_keeps_the_original_cache() {
    let original = Settings::default();
    assert!(original.client_id.is_none());
    let mut resolved = original.clone();
    resolved.client_id = Some(original.setup_client_id());
    resolved.state = Some("temporary-cache".into());
    let mut saved = resolved.clone();
    preserve_overrides(&original, &mut saved);
    let text = toml::to_string(&saved).unwrap();
    assert!(!text.contains("client_id =") && !text.contains("state ="));
    resolved.client_id.as_mut().unwrap().push_str("-other");
    preserve_overrides(&original, &mut resolved);
    assert!(resolved.state.is_some() && resolved.client_id.is_some());
}

fn session(profile: &str, create: bool, override_state: Option<PathBuf>) -> Result<()> {
    super::check_pending_migration(profile)?;
    let path = settings::path(profile)?;
    let exists = path.try_exists()?;
    let service = Service::new(profile)?;
    let managed = service.managed()?;
    ensure!(
        !create || (!exists && !managed),
        "Profile already exists. Choose a new name."
    );
    let original = Settings::load(&path)?;
    let mut settings = original.clone();
    if !managed && let Some(base) = override_state {
        settings.state = Some(std::path::absolute(base)?);
    }
    let state = state_path(settings.state.clone(), profile)?;
    ensure!(
        !create || !state.join("index.sqlite").try_exists()?,
        "This profile already has a cache. Choose a new name."
    );
    let saved = Options {
        directory_rules: Some(setup_protocol::DirectoryRules {
            local_only: settings.local_only.clone(),
            developer_compatibility: settings.developer_compatibility,
            ignore_file: settings.ignore_file.clone(),
        }),
        folder: settings.folder.clone(),
        mountpoint: settings.mountpoint.clone().unwrap_or_default(),
        cache_mib: settings.cache_mib,
        cache_free_percent: settings.cache_free_percent,
        fixed_cache: settings.cache_free_percent.is_none(),
        no_trash: Some(settings.no_trash),
        indexing: Some(if exists {
            settings.indexing
        } else {
            settings::Indexing::ExcludeAll
        }),
        cloud_thumbnails: Some(settings.cloud_thumbnails),
        video_downloads: Some(settings.video_downloads),
        thumbnail_limit: Some(settings.thumbnail_limit),
        pin: false,
        login: managed,
        mount: true,
    };
    if !create {
        reply(Reply::Profile {
            account: Account {
                client_id: if settings.local.is_some() {
                    String::new()
                } else {
                    settings.setup_client_id()
                },
                tenant: settings.tenant.clone(),
                site: None,
                mode: settings.mode,
                shared_folders: Some(settings.shared_folders),
                remember: if exists { settings.remember } else { true },
                fresh: false,
                browser: false,
            },
            options: saved.clone(),
            library: settings.drive_id.is_some(),
            link_profile: settings.link_target.is_some(),
            local: settings.local.is_some(),
            managed,
        })?;
    }
    let (mut account, link) = match request()? {
        Request::Connect(account) => (account, None),
        Request::ConnectLink { account, link }
            if !exists && !managed && settings.local.is_none() =>
        {
            (account, Some(link))
        }
        _ => bail!("Use a new profile to connect a sharing link"),
    };
    ensure!(
        !exists || account.site.is_none(),
        "Use a new profile for a different SharePoint library"
    );
    let changed_registration = apply_registration_change(&settings, &mut account);
    let mut graph = sign_in(&mut settings, &state, account, link.as_deref())?;
    drop(link);
    reply(Reply::Connected {
        link_name: match &graph {
            Connection::Link(_, name) => Some(name.clone()),
            _ => None,
        },
        supports_indexing: true,
        supports_video_downloads: true,
        supports_directory_rules: true,
    })?;
    let unchanged = || -> Result<()> {
        ensure!(
            path.try_exists()? == exists
                && Settings::load(&path)? == original
                && service.managed()? == managed,
            "The profile changed during setup. Reopen it before saving."
        );
        Ok(())
    };
    let (options, mount, save) = loop {
        let command = request()?;
        let result = match command {
            Request::Browse { folder } => {
                let Connection::Drive(drive) = &graph else {
                    bail!("Remote folder selection is unavailable for this profile")
                };
                drive
                    .child_folders(&folder)
                    .map(|names| Reply::Folders { names })
            }
            Request::Mount | Request::Finish(_) => {
                unchanged()?;
                let (options, save) = if let Request::Finish(options) = command {
                    (options, true)
                } else {
                    ensure!(
                        exists
                            && !managed
                            && (settings.link_target.is_none() || settings.mode == original.mode)
                            && !changed_registration
                            && original.mountpoint.is_some(),
                        "Reopen the profile to check its mount settings."
                    );
                    (saved.clone(), false)
                };
                match prepare(&settings, &mut graph, &options, &state, managed) {
                    Ok(mount) => break (options, mount, save),
                    Err(e) => Err(e),
                }
            }
            _ => bail!("Unexpected setup request"),
        };
        reply(result.unwrap_or_else(|e| Reply::Invalid {
            message: format!("{e:#}"),
        }))?;
    };
    if options.login {
        service.check_install()?;
    }
    if let Some(rules) = options.directory_rules {
        settings.local_only = rules.local_only;
        settings.developer_compatibility = rules.developer_compatibility;
        settings.ignore_file = rules
            .ignore_file
            .as_deref()
            .map(settings::expand)
            .transpose()?;
    }
    settings.folder = options.folder;
    settings.mountpoint = Some(mount.clone());
    settings.cache_mib = options.cache_mib;
    if create || options.fixed_cache || options.cache_free_percent.is_some() {
        settings.cache_free_percent = options.cache_free_percent;
    }
    settings.no_trash = options.no_trash.unwrap_or(settings.no_trash);
    settings.indexing = options.indexing.or(saved.indexing).unwrap_or_default();
    settings.cloud_thumbnails = options
        .cloud_thumbnails
        .unwrap_or(settings.cloud_thumbnails);
    settings.thumbnail_limit = options.thumbnail_limit.unwrap_or(settings.thumbnail_limit);
    settings.video_downloads = options.video_downloads.unwrap_or(settings.video_downloads);
    // Preference-only remounts keep runtime overrides temporary. If the
    // destination or identity changes, retain the cache verified by setup.
    if exists
        && !options.login
        && settings.folder == original.folder
        && original
            .mountpoint
            .as_deref()
            .and_then(|path| settings::expand(path).ok())
            .as_ref()
            == Some(&mount)
        && settings.drive_id == original.drive_id
        && settings.tenant == original.tenant
        && settings.mode == original.mode
        && settings.shared_folders == original.shared_folders
        && settings.remember == original.remember
    {
        preserve_overrides(&original, &mut settings);
    }
    let write = settings.mode != Mode::ReadOnly;
    let rules = settings.rules()?;
    pilvora::logging::init(settings.verbose, settings.log_file.as_deref())?;
    let cache = Cache::open_checked(
        &state,
        u64::from(settings.cache_mib) * 1024 * 1024,
        true,
        unchanged,
    )?
    .with_video_downloads(settings.video_downloads)
    .with_free_percent(settings.cache_free_percent)?
    .with_profile_path(&path);
    let state = state.canonicalize()?;
    separate(&mount, &state)?;
    let publishing = save && (!exists || settings != original);
    if publishing {
        Settings::prepare_directory(&path)?;
    }
    let save_profile = || -> Result<Option<std::fs::File>> {
        if publishing {
            unchanged()?;
            return settings
                .publish(&path, exists.then_some(&original))
                .map(Some);
        }
        Ok(None)
    };
    let drive: Box<dyn Drive> = match graph {
        Connection::Link(mut link, _) => {
            cache.bind_for_setup(&mut link, publishing, |link| {
                unchanged()?;
                if settings.remember {
                    link.remember_after_bind(&state, save_profile)
                } else {
                    save_profile()
                }
            })?;
            Box::new(link)
        }
        Connection::Drive(mut graph) => {
            cache.bind_for_setup(&mut graph, publishing, |graph| {
                unchanged()?;
                if settings.remember {
                    return graph.remember_after_bind(&state, write, save_profile).with_context(|| {
                        if !exists {
                            "Could not save the profile or sign-in. Keep the cache. In Manage profiles choose Recover profile for this account, unlock the keyring or clear Remember sign-in, and use the same drive and folder."
                        } else {
                            "Could not save the profile or sign-in. Check the configuration and keyring, then retry."
                        }
                    });
                }
                save_profile()
            })?;
            if options.mount
                && !options.login
                && write
                && settings.recycle_empty_folders_without_ctag
            {
                graph.allow_recycling_empty_folders_without_ctag();
            }
            Box::new(graph)
        }
        Connection::Local => {
            let local = settings
                .local
                .as_deref()
                .context("Missing local test folder")?
                .canonicalize()?;
            separate(&local, &state)?;
            let drive = Local(local);
            cache.bind(&drive)?;
            if let Some(directory) = save_profile()? {
                directory.sync_all()?;
            }
            Box::new(drive)
        }
    };
    super::startup_issue(&state, None);
    if options.pin {
        let _ = reply(Reply::Progress {
            message: "Finding files to keep offline…".into(),
        });
        cache
            .pin_with_progress(&*drive, "/", |i, total, _| {
                let _ = reply(Reply::Progress {
                    message: format!("Keeping file {i} of {total} offline…"),
                });
            })
            .context("Profile saved, but the offline download is incomplete")?;
    }
    if options.login {
        drop(cache);
        service
            .enable_verified(profile, options.mount, &settings)
            .context("Profile saved, but login service setup failed")?;
    } else if options.mount {
        // Stay in this process: even memory-only sign-ins need just one
        // browser visit. Losing the tray must never tear down the mount.
        let mut fs = Mount::new(
            drive,
            cache,
            write,
            if settings.link_target.is_some() {
                Duration::ZERO
            } else {
                Duration::from_secs(settings.ttl)
            },
        )?
        .with_cache_refresh_mib(settings.cache_refresh_mib)
        .with_rules(rules)
        .with_no_trash(settings.no_trash)
        .with_shared_folders(settings.shared_folders)?
        .with_cloud_thumbnails(
            &mount,
            settings.cloud_thumbnails && settings.local.is_none(),
            settings.thumbnail_limit,
        )
        .with_delta_options(
            Duration::from_secs(settings.delta_interval),
            settings.polling_only,
        )?;
        if settings.mode == Mode::WriteBack {
            fs = fs.with_write_back()?;
        }
        return serve(fs, &mount, &state, write, settings.indexing, || {
            let _ = reply(Reply::Done {
                mountpoint: Some(mount.clone()),
                state: Some(state.clone()),
            });
        })
        .context(if save {
            "Profile saved, but the mount failed"
        } else {
            "Could not mount this profile"
        });
    }
    reply(Reply::Done {
        mountpoint: options.mount.then_some(mount),
        state: options.mount.then_some(state),
    })
}

pub fn run(profile: &str, create: bool, state: Option<PathBuf>) -> Result<()> {
    if let Err(e) = session(profile, create, state) {
        reply(Reply::Error {
            message: format!("{e:#}"),
        })?;
    }
    Ok(())
}
