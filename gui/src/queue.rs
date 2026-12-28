//! Read journal names only while Sync status is open. Neither
//! tray menus nor desktop notifications carry paths.
use crate::{
    Action, Event, Sender,
    profiles::{Profile, Snapshot},
    window::{bytes, label, padded},
};
use anyhow::Result;
use gtk::{gio, glib, prelude::*};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{path::Path, time::Duration};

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
        if let Some(space) = now
            && now != before
        {
            let note = gio::Notification::new("OneDrive · Local disk space");
            note.set_body(Some(&format!("{} · {}", p.label(), space.message())));
            note.set_default_action("app.show-activity");
            app.send_notification(Some(&id), &note);
        } else if before.is_some() && now.is_none() {
            app.withdraw_notification(&id);
        }
        if previous.is_some_and(|o| p.cancelled > o.cancelled) {
            let note = gio::Notification::new("OneDrive · Deletion cancelled");
            note.set_body(Some(&format!(
                "{} · Open Sync status in Activity to check what happened.",
                p.label()
            )));
            note.set_default_action("app.show-activity");
            app.send_notification(Some(&format!("delete:{}", p.label())), &note);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    icon: &'static str,
    title: String,
    detail: String,
}

#[derive(Debug, Default, PartialEq)]
struct Report {
    attention: Vec<Row>,
    operations: Vec<Row>,
    history: Vec<Row>,
    review: bool,
    more: bool,
}

fn display(path: &str) -> String {
    path.chars().flat_map(char::escape_debug).collect()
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
    if let Some(activity) = activity {
        let (uploads, downloads) = activity.active_transfers();
        if uploads > 0 || downloads > 0 {
            report.operations.insert(
                0,
                Row {
                    icon: "view-refresh-symbolic",
                    title: "Transferring now".into(),
                    detail: format!(
                        "Active uploads: {uploads}   ·   Active downloads: {downloads}"
                    ),
                },
            );
        }
    }
    Ok(report)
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
    if let Some(space) = space {
        report.attention.push(Row {
            icon: "drive-harddisk-symbolic",
            title: "Local disk space".into(),
            detail: space.message().into(),
        });
    }
    if let Some(p) = pin.filter(|p| p.row == 0) {
        report.operations.push(Row {
            icon: "folder-download-symbolic",
            title: "Offline download".into(),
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
            "SELECT rowid,path,{reason} FROM pins WHERE complete IN (0,2) ORDER BY rowid"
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
                icon: "folder-download-symbolic",
                title: display(&path),
                detail: caption.into(),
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
        // Scope and prioritize before limiting so a large queue cannot hide a conflict.
        let mut stmt = db.prepare(&format!(
            "SELECT path,state,{fields},{changed} FROM {table}
             WHERE {filter} AND substr(path,1,length(?1))=?1
             ORDER BY (state IN ('conflict','interrupted')) DESC,path LIMIT 501"
        ))?;
        let mut rows = stmt.query([format!("{root}/")])?;
        while let Some(row) = rows.next()? {
            let Some(path) = relative(row.get(0)?) else {
                continue;
            };
            let state: String = row.get(1)?;
            let action: String = row.get(2)?;
            let source = row.get::<_, Option<String>>(3)?.and_then(relative);
            let title = match source {
                Some(from) => format!("{} → {}", display(&from), display(&path)),
                None => display(&path),
            };
            let attention = matches!(state.as_str(), "conflict" | "interrupted");
            let detail = match state.as_str() {
                "conflict" if row.get::<_, bool>(4)? => "The original OneDrive folder was missing or replaced. Your file is saved locally. Stop the mount and use onedrive-fuse rescue to save it elsewhere.".into(),
                "conflict" if table == "pending_dirs" => "Folder conflict · Check the online folder and run onedrive-fuse status for recovery options.".into(),
                "conflict" => {
                    report.review = true;
                    format!("{action} conflict · Review the local and online versions.")
                }
                "interrupted" => "Interrupted edit · The local file may be incomplete. Stop the mount and use onedrive-fuse rescue to inspect it.".into(),
                "locked" => "Upload · File locked online".into(),
                _ => format!("{action} · {state}"),
            };
            let item = Row {
                icon,
                title,
                detail,
            };
            if attention {
                report.attention.push(item);
            } else {
                report.operations.push(item);
            }
        }
    }
    report.attention.extend(downloads);
    report.more = report.attention.len() + report.operations.len() > 500;
    report.attention.truncate(500);
    report.operations.truncate(500 - report.attention.len());
    for (path, reason) in crate::delete_status::notices(&db)? {
        if let Some(path) = relative(path) {
            report.history.push(Row {
                icon: "edit-undo-symbolic",
                title: display(&path),
                detail: reason.into(),
            });
        }
    }
    Ok(report)
}

mod view;
pub use view::StatusWindow;

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(report.attention.len(), 2);
        assert_eq!(report.operations.len(), 498);
        assert_eq!(report.attention[1].title, "/z/draft");
        assert!(report.attention[1].detail.contains("missing or replaced"));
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
        assert_eq!(read(tmp.path())?, Report::default());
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
            CREATE TABLE files(path,state); INSERT INTO files VALUES('/scope/doc','queued'),('/scope/skip','clean');
            CREATE TABLE pending_moves(path,state,source); INSERT INTO pending_moves VALUES('/scope/new','moving','/scope/old');
            CREATE TABLE pending_deletes(path,state,folder); INSERT INTO pending_deletes VALUES('/scope/folder','queued',1);
            CREATE TABLE delete_notices(path,reason,at); INSERT INTO delete_notices VALUES('/scope/kept','unsupported',unixepoch());")?;
        let report = read(tmp.path())?;
        assert_eq!(report.history.len(), 1);
        assert_eq!(report.operations.len(), 3);
        let text = format!("{report:?}");
        for expected in [
            "Upload · queued",
            "Move · moving",
            "Delete folder · queued",
            "/old",
            "/new",
            "/kept",
            "recycle the folder online",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("scope") && !text.contains("skip"));
        Ok(())
    }
}
