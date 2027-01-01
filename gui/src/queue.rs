//! Read journal names only while Sync status is open. Neither
//! tray menus nor desktop notifications carry paths.
use crate::{
    Action, Event, Sender,
    conflicts::FileSelection,
    profiles::{Profile, Snapshot},
    window::{bytes, label, padded},
};
use anyhow::Result;
use gtk::{gio, glib, prelude::*};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{path::Path, time::Duration};

pub mod popup;

pub fn notify(app: &gtk::Application, old: &Snapshot, new: &Snapshot) {
    let disk_id = |name: Option<&str>| format!("disk-space:{}", name.unwrap_or(""));
    for p in &old.profiles {
        if p.live.as_ref().is_some_and(|a| a.space.is_some())
            && !new.profiles.iter().any(|n| n.name == p.name)
        {
            app.withdraw_notification(&disk_id(p.name.as_deref()));
        }
    }
    for p in &new.profiles {
        let previous = old.profiles.iter().find(|o| o.name == p.name);
        let before = previous.and_then(|p| p.live.as_ref()?.space);
        let now = p.live.as_ref().and_then(|a| a.space);
        let id = disk_id(p.name.as_deref());
        let profile = p.name.as_deref().unwrap_or("").to_variant();
        if let Some(space) = now
            && now != before
        {
            let note = gio::Notification::new("Pilvora · Local disk space");
            note.set_body(Some(&format!("{} · {}", p.label(), space.message())));
            note.set_default_action_and_target_value("app.review-conflicts", Some(&profile));
            app.send_notification(Some(&id), &note);
        } else if before.is_some() && now.is_none() {
            app.withdraw_notification(&id);
        }
        if previous.is_some_and(|o| p.cancelled > o.cancelled) {
            let note = gio::Notification::new("Pilvora · Deletion cancelled");
            note.set_body(Some(&format!(
                "{} · Open Sync status to check what happened.",
                p.label()
            )));
            note.set_default_action_and_target_value("app.review-conflicts", Some(&profile));
            app.send_notification(Some(&format!("delete:{}", p.label())), &note);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    resolve: Option<(Option<String>, FileSelection)>,
    retrieved: Option<u64>,
    size: Option<u64>,
    icon: &'static str,
    title: String,
    detail: String,
    at: Option<i64>,
    progress: Option<f64>,
}

#[derive(Debug, Default, PartialEq)]
struct Report {
    notices: Vec<String>,
    conflicts: Vec<Row>,
    more_conflicts: bool,
    attention: Vec<Row>,
    operations: Vec<Row>,
    history: Vec<Row>,
    history_unavailable: bool,
    cancelled: Vec<Row>,
    review: bool,
    more: bool,
}

fn display(path: &str) -> String {
    path.chars().flat_map(char::escape_debug).collect()
}

fn move_detail(from: &str, to: &str, pending: bool) -> String {
    if let (Some((old_dir, name)), Some((new_dir, _))) =
        (from.rsplit_once('/'), to.rsplit_once('/'))
        && old_dir == new_dir
    {
        let action = if pending { "Rename" } else { "Renamed" };
        format!("{action} from {}", display(name))
    } else {
        let action = if pending { "Move" } else { "Moved" };
        format!("{action} from {}", display(from))
    }
}

fn read(dir: &Path) -> Result<Report> {
    let activity = crate::profiles::Activity::read(&std::fs::File::open(dir)?)
        .ok()
        .flatten();
    let mut report = read_with_pin(
        dir,
        activity.as_ref().and_then(|a| a.pin.as_ref()),
        activity.as_ref().and_then(|a| a.space),
    )?;
    if let Ok(active) = transfers(dir) {
        report.merge(active);
    }
    Ok(report)
}

#[derive(serde::Deserialize)]
struct Transfer {
    download_id: Option<String>,
    #[serde(default)]
    cancelling: bool,
    full_download_ms: Option<u64>,
    path: String,
    upload: bool,
    at: i64,
    done: u64,
    total: u64,
    partial: bool,
}

fn transfer_socket(dir: &Path, name: &str) -> Result<std::os::unix::net::UnixStream> {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    let dir = std::fs::File::open(dir)?;
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    let addr = SocketAddrUnix::new(format!("/proc/self/fd/{}/{name}.sock", dir.as_raw_fd()))?;
    // Linux AF_UNIX connects immediately or returns EAGAIN for a full backlog.
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    connect(&fd, &addr)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    anyhow::ensure!(
        rustix::net::sockopt::socket_peercred(&stream)?.uid == rustix::process::getuid(),
        "Unexpected transfer socket owner"
    );
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    Ok(stream)
}

#[test]
fn saturated_transfer_listener_fails_promptly() -> Result<()> {
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transfers.sock");
    let listener = UnixListener::bind(&path)?;
    rustix::net::listen(&listener, 0)?;
    let _queued = UnixStream::connect(path)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(transfer_socket(dir.path(), "transfers").is_err());
    });
    assert!(rx.recv_timeout(Duration::from_secs(2))?);
    Ok(())
}

fn transfers(dir: &Path) -> Result<Vec<Transfer>> {
    use std::io::Read;
    let stream = transfer_socket(dir, "transfers")?;
    let mut data = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

impl Report {
    fn merge(&mut self, active: Vec<Transfer>) {
        let mut live = Vec::new();
        for transfer in active {
            let title = display(&transfer.path);
            if !transfer.upload {
                self.history
                    .retain(|row| row.icon != PARTIAL || row.title != title);
            }
            let icon = if transfer.upload {
                "go-up-symbolic"
            } else {
                "go-down-symbolic"
            };
            let pending_icon = if transfer.upload {
                "go-up-symbolic"
            } else {
                "folder-download-symbolic"
            };
            self.operations
                .retain(|r| r.title != title || r.icon != pending_icon);
            let action = if transfer.upload {
                "Uploading"
            } else if transfer.partial {
                "Reading part of file"
            } else {
                "Downloading"
            };
            let progress = (!transfer.partial && transfer.total >= 1024 * 1024)
                .then(|| transfer.done.min(transfer.total) as f64 / transfer.total as f64);
            let detail = match progress {
                Some(_) => format!(
                    "{action} · {} of {}",
                    bytes(transfer.done),
                    bytes(transfer.total)
                ),
                None => format!("{action} · {}", bytes(transfer.total)),
            };
            live.push(Row {
                resolve: None,
                retrieved: None,
                size: None,
                icon,
                title,
                detail,
                at: Some(transfer.at),
                progress,
            });
        }
        live.append(&mut self.operations);
        self.operations = live;
    }
}

fn read_with_pin(
    dir: &Path,
    pin: Option<&crate::profiles::Pin>,
    space: Option<crate::profiles::DiskSpace>,
) -> Result<Report> {
    let conn = Connection::open_with_flags(
        dir.join("index.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_millis(200))?;
    let db = conn.unchecked_transaction()?;
    let root = if db.table_exists(None, "mount_scope")? {
        db.query_row("SELECT path FROM mount_scope", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
    } else {
        None
    };
    let root = root.as_deref().unwrap_or("/").trim_end_matches('/');
    let relative = |path: String| {
        path.strip_prefix(root)
            .filter(|s| s.starts_with('/'))
            .map(String::from)
    };
    let mut report = Report::default();
    let timed = db
        .prepare("SELECT journal,path,at FROM sync_times LIMIT 0")
        .is_ok();
    let timestamp = |table: &str| {
        if timed {
            format!(
                "(SELECT at FROM sync_times t WHERE t.journal='{table}' AND t.path={table}.path AND typeof(at)='integer')"
            )
        } else {
            "NULL".into()
        }
    };
    if let Some(space) = space {
        report.attention.push(Row {
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            icon: "drive-harddisk-symbolic",
            title: "Local disk space".into(),
            at: None,
            detail: space.message().into(),
        });
    }
    if let Some(p) = pin.filter(|p| p.row == 0) {
        report.operations.push(Row {
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            icon: "folder-download-symbolic",
            title: "Offline download".into(),
            at: None,
            detail: p.caption.clone(),
        });
    }
    if db.table_exists(None, "pins")? {
        let reason = if db.table_exists(None, "pin_failures")? {
            "(SELECT reason FROM pin_failures WHERE path=pins.path)"
        } else {
            "NULL"
        };
        let mut stmt = db.prepare(&format!(
            "SELECT rowid,path,{reason},{} AS since FROM pins WHERE complete IN (0,2) ORDER BY since DESC,rowid",timestamp("pins")
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let path: String = row.get(1)?;
            let path = if path == root {
                "/".into()
            } else if let Some(p) = relative(path) {
                p
            } else {
                continue;
            };
            let caption = match pin.filter(|p| p.row == id) {
                Some(p) => p.caption.as_str(),
                None => match row.get::<_, Option<String>>(2)?.as_deref() {
                    Some("busy") => {
                        "Offline download incomplete · Close open files and check pending edits."
                    }
                    Some("changed") => {
                        "Offline download incomplete · The listing or file changed. Retry after sync."
                    }
                    Some("space") => "Offline download incomplete · Check available disk space.",
                    Some("network") => {
                        "Offline download incomplete · Check connectivity or wait for OneDrive."
                    }
                    _ => {
                        "Offline download incomplete · Retry Always keep on this device when online."
                    }
                },
            };
            let group = if pin.is_some_and(|p| p.row == id) {
                &mut report.operations
            } else {
                &mut report.attention
            };
            group.push(Row {
                resolve: None,
                retrieved: None,
                size: None,
                progress: None,
                icon: "folder-download-symbolic",
                title: display(&path),
                detail: caption.into(),
                at: row.get(3)?,
            });
            if report.attention.len() + report.operations.len() > 500 {
                break;
            }
        }
    }
    let downloads = std::mem::take(&mut report.attention);
    let parent_conflicts = db.table_exists(None, "upload_parent_conflicts")?;
    for (table, fields, filter, icon) in [
        ("files", "'Upload',NULL", "state!='clean'", "go-up-symbolic"),
        (
            "pending_times",
            "'Update timestamp',NULL",
            "1",
            "document-properties-symbolic",
        ),
        ("pending_moves", "'Move',source", "1", "go-next-symbolic"),
        (
            "pending_dirs",
            "'Create folder',NULL",
            "1",
            "folder-new-symbolic",
        ),
        (
            "pending_deletes",
            "CASE WHEN folder THEN 'Delete folder' ELSE 'Delete file' END,NULL",
            "1",
            "user-trash-symbolic",
        ),
    ] {
        if !db.table_exists(None, table)? {
            continue;
        }
        let changed = if table == "files" && parent_conflicts {
            "EXISTS(SELECT 1 FROM upload_parent_conflicts c WHERE c.path=files.path)"
        } else {
            "0"
        };
        // Interrupted edits and rescue-only conflicts can fill the visible
        // list. Keep the review action reachable for older conflicts too.
        if matches!(table, "files" | "pending_moves") && !report.review {
            report.review = db
                .prepare(&format!(
                    "SELECT 1 FROM {table} WHERE {filter} AND state='conflict' AND NOT ({changed})
                 AND substr(path,1,length(?1))=?1 LIMIT 1"
                ))?
                .exists([format!("{root}/")])?;
        }
        let mut stmt = db.prepare(&format!(
            "SELECT path,state,{fields},{changed},{} AS since FROM {table}
             WHERE {filter} AND substr(path,1,length(?1))=?1
             ORDER BY (state='conflict') DESC,(state='interrupted') DESC,since DESC,path LIMIT 501",
            timestamp(table)
        ))?;
        let mut rows = stmt.query([format!("{root}/")])?;
        while let Some(row) = rows.next()? {
            let Some(path) = relative(row.get(0)?) else {
                continue;
            };
            let state: String = row.get(1)?;
            let action: String = row.get(2)?;
            let source = row.get::<_, Option<String>>(3)?.and_then(relative);
            let title = display(&path);
            let action = source
                .as_deref()
                .map_or(action, |from| move_detail(from, &path, true));
            let resolvable = state == "conflict"
                && !row.get::<_, bool>(4)?
                && (table == "files" || (table == "pending_moves" && source.is_some()));
            let detail = match state.as_str() {
                "conflict" if row.get::<_, bool>(4)? => "The original OneDrive folder was missing or replaced. Your file is saved locally. Stop the mount and use pilvora rescue to save it elsewhere.".into(),
                "conflict" if table == "pending_dirs" => "Folder conflict · Check the online folder and run pilvora status for recovery options.".into(),
                "conflict" if resolvable => format!("Conflict · {action}"),
                "conflict" => format!("Conflict · {action} · Run pilvora status for recovery options."),
                "interrupted" => "Interrupted edit · The local file may be incomplete. Stop the mount and use pilvora rescue to inspect it.".into(),
                "locked" => "Upload pending · Locked online · The last save is stored locally. Online write-back retries automatically. Unfinished edits pause retries until you save or close the file.".into(),
                _ => format!("{action} · {state}"),
            };
            let item = Row {
                resolve: resolvable.then_some((None, FileSelection { path, source })),
                retrieved: None,
                size: None,
                progress: None,
                icon,
                title,
                detail,
                at: row.get(5)?,
            };
            if state == "conflict" {
                report.conflicts.push(item);
            } else if state == "interrupted" {
                report.attention.push(item);
            } else {
                report.operations.push(item);
            }
        }
    }
    report.attention.extend(downloads);
    report
        .operations
        .sort_by_key(|row| std::cmp::Reverse(row.at));
    report
        .conflicts
        .sort_by_key(|row| (row.resolve.is_none(), std::cmp::Reverse(row.at)));
    report.more = report.conflicts.len() + report.attention.len() + report.operations.len() > 500;
    report.more_conflicts = report.conflicts.len() > 500;
    report.conflicts.truncate(500);
    report.attention.truncate(500 - report.conflicts.len());
    report
        .operations
        .truncate(500 - report.conflicts.len() - report.attention.len());
    // Optional metadata must never hide the recovery journal.
    let history = || -> Result<Vec<Row>> {
        let mut entries = Vec::new();
        let size = if db.column_exists(None, "sync_history", "size")? {
            "size"
        } else {
            "NULL"
        };
        let counts = if db.column_exists(None, "sync_history", "retrieved")?
            && db.column_exists(None, "sync_history", "read_bytes")?
        {
            "retrieved,read_bytes"
        } else {
            "NULL,NULL"
        };
        let mut stmt = db.prepare(&format!(
            "SELECT operation,path,source,at,{size},{counts} FROM sync_history
             WHERE at >= unixepoch()-86400 ORDER BY at DESC,id DESC LIMIT 100",
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let operation: String = row.get(0)?;
            let path: String = row.get(1)?;
            let path = if operation == "pin" && path == root {
                "/".into()
            } else if let Some(path) = relative(path) {
                path
            } else {
                continue;
            };
            let amount = |i: usize| row.get::<_, i64>(i).ok().and_then(|n| n.try_into().ok());
            let detail = match operation.as_str() {
                "upload" => "Uploaded",
                "download" => "Downloaded",
                "partial" => "Partially downloaded",
                "move" => "Moved or renamed",
                "folder" => "Folder synced",
                "delete" => "File deleted",
                "delete_folder" => "Folder deleted",
                "pin" => "Available offline",
                _ => continue,
            };
            let title = display(&path);
            let source = row.get::<_, Option<String>>(2)?.and_then(relative);
            entries.push(Row {
                resolve: None,
                retrieved: amount(5),
                size: amount(4),
                progress: None,
                icon: if operation == "partial" {
                    PARTIAL
                } else {
                    COMPLETE
                },
                title,
                detail: match (operation.as_str(), amount(6)) {
                    ("partial", Some(read)) => format!("Partial read · {}", bytes(read)),
                    ("move", _) => source
                        .as_deref()
                        .map_or_else(|| detail.into(), |from| move_detail(from, &path, false)),
                    _ => detail.into(),
                },
                at: row.get(3)?,
            });
        }
        Ok(entries)
    };
    match history() {
        Ok(rows) => report.history = rows,
        Err(_) => report.history_unavailable = true,
    }
    for (path, reason, at) in crate::delete_status::notices(&db)? {
        if let Some(path) = relative(path) {
            report.cancelled.push(Row {
                resolve: None,
                retrieved: None,
                size: None,
                progress: None,
                icon: "edit-undo-symbolic",
                title: display(&path),
                detail: reason.into(),
                at: Some(at),
            });
        }
    }
    Ok(report)
}

const PARTIAL: &str = "pilvora-partial";
const COMPLETE: &str = "pilvora-downloaded";
mod view;
pub use view::StatusWindow;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recent_activity_is_scoped_timestamped_and_newest_first() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("index.sqlite"))?;
        db.execute_batch(
            "CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/scope');
            CREATE TABLE files(path,state); INSERT INTO files VALUES('/scope/note','queued');
            CREATE TABLE sync_times(journal,path,at);
            INSERT INTO sync_times VALUES('files','/scope/note',123);
            CREATE TABLE sync_history(id INTEGER PRIMARY KEY,operation,path,source,at);
            INSERT INTO sync_history(operation,path,source,at) VALUES
              ('upload','/scope/note',NULL,unixepoch()),
              ('move','/scope/new','/scope/note',unixepoch()),
              ('move','/scope/incoming','/scope2/private',unixepoch()),
              ('delete','/scope2/private',NULL,unixepoch()),
              ('pin','/scope',NULL,unixepoch()-20),
              ('folder','/scope/expired',NULL,unixepoch()-86401);",
        )?;
        let report = read(tmp.path())?;
        assert_eq!(report.operations[0].at, Some(123));
        assert_eq!(report.history.len(), 4);
        assert_eq!(report.history[0].title, "/incoming");
        assert_eq!(report.history[1].title, "/new");
        assert_eq!(report.history[1].detail, "Renamed from note");
        assert_eq!(report.history[0].detail, "Moved or renamed");
        assert_eq!(
            move_detail("/docs/a", "/archive/b", false),
            "Moved from /docs/a"
        );
        assert_eq!(report.history[2].detail, "Uploaded");
        assert_eq!(report.history[3].title, "/");
        assert!(report.history.iter().all(|r| r.at.is_some()));
        Ok(())
    }

    #[test]
    fn malformed_history_does_not_hide_conflict_review() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("index.sqlite"))?;
        db.execute_batch(
            "CREATE TABLE files(path,state);
            INSERT INTO files VALUES('/draft','conflict');
            CREATE TABLE sync_times(bad_schema);
            CREATE TABLE sync_history(bad_schema);",
        )?;
        let report = read(tmp.path())?;
        assert!(report.review && report.history_unavailable);
        assert_eq!(report.conflicts[0].title, "/draft");
        assert_eq!(report.conflicts[0].at, None);
        Ok(())
    }

    #[test]
    fn conflicts_precede_the_queue_limit_and_stay_in_scope() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("index.sqlite"))?;
        db.execute_batch("CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/scope');
            CREATE TABLE files(path,state);
            CREATE TABLE upload_parent_conflicts(path PRIMARY KEY);
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<510)
            INSERT INTO files SELECT '/scope/a'||i,'queued' FROM n;
            INSERT INTO files VALUES('/scope2/secret','conflict'),('/scope/z/draft','conflict'),('/scope/other','conflict');
            INSERT INTO upload_parent_conflicts VALUES('/scope/z/draft');")?;
        let report = read(tmp.path())?;
        assert!(report.more && report.review);
        assert_eq!(report.conflicts.len(), 2);
        assert_eq!(report.operations.len(), 498);
        assert_eq!(
            report.conflicts[0].resolve.as_ref().unwrap().1.path,
            "/other"
        );
        assert_eq!(report.conflicts[1].title, "/z/draft");
        assert!(report.conflicts[1].resolve.is_none());
        assert!(report.conflicts[1].detail.contains("missing or replaced"));
        db.execute(
            "UPDATE files SET state='interrupted' WHERE state='queued'",
            [],
        )?;
        assert!(read(tmp.path())?.review);
        db.execute("DELETE FROM files WHERE path='/scope/other'", [])?;
        assert!(!read(tmp.path())?.review);
        assert_eq!(display("/line\nbreak"), "/line\\nbreak");
        Ok(())
    }
    #[test]
    fn offline_downloads_match_the_live_pin_and_hide_completed_or_unrelated_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("index.sqlite"))?;
        db.execute_batch("CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/scope');
        CREATE TABLE pins(path,complete); INSERT INTO pins VALUES('/scope',0),('/scope/tree',2),('/scope/tree/done',1),('/scope2/private',0);
        CREATE TABLE pin_failures(path,reason); INSERT INTO pin_failures VALUES('/scope/tree','busy');")?;
        let pin = crate::profiles::Pin {
            row: 2,
            caption: "3/8 files ready".into(),
        };
        let report = read_with_pin(tmp.path(), Some(&pin), None)?;
        assert_eq!(report.operations.len(), 1);
        assert_eq!(report.operations[0].title, "/tree");
        assert_eq!(report.operations[0].detail, "3/8 files ready");
        assert_eq!(report.attention.len(), 1);
        assert_eq!(report.attention[0].title, "/");
        assert!(
            read(tmp.path())?.attention[1]
                .detail
                .contains("Close open files")
        );
        db.execute("UPDATE pins SET complete=1", [])?;
        let empty = read(tmp.path())?;
        assert!(empty.history_unavailable);
        assert!(empty.operations.is_empty() && empty.attention.is_empty());
        assert!(
            read_with_pin(tmp.path(), None, Some(crate::profiles::DiskSpace::Deferred))?.attention
                [0]
            .detail
            .contains("out of date")
        );
        Ok(())
    }
    #[test]
    fn queue_lists_relative_paths_and_separates_cancelled_operations() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("index.sqlite"))?;
        db.execute_batch("CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/scope');
            CREATE TABLE files(path,state); INSERT INTO files VALUES('/scope/doc','queued'),('/scope/skip','clean'),('/scope/report','locked');
            CREATE TABLE pending_times(path,state); INSERT INTO pending_times VALUES('/scope/touched','queued');
            CREATE TABLE pending_moves(path,state,source); INSERT INTO pending_moves VALUES('/scope/new','moving','/scope/old');
            CREATE TABLE pending_deletes(path,state,folder); INSERT INTO pending_deletes VALUES('/scope/folder','queued',1);
            CREATE TABLE delete_notices(path,reason,at); INSERT INTO delete_notices VALUES('/scope/kept','unsupported',unixepoch());")?;
        let report = read(tmp.path())?;
        assert_eq!(report.cancelled.len(), 1);
        assert!(report.cancelled[0].at.is_some());
        assert_eq!(report.operations.len(), 5);
        assert!(report.conflicts.is_empty());
        let text = format!("{report:?}");
        for expected in [
            "Upload · queued",
            "Upload pending · Locked online",
            "Unfinished edits pause retries until you save or close the file",
            "Rename from old · moving",
            "Update timestamp · queued",
            "/touched",
            "Delete folder · queued",
            "/new",
            "/kept",
            "OneDrive Recycle Bin",
            "recycle the folder online",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("scope") && !text.contains("skip"));
        Ok(())
    }
}
