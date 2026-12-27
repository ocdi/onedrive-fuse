//! Read journal names only while the local queue dialog is open. Neither
//! tray menus nor desktop notifications carry paths.
use crate::{
    profiles::Snapshot,
    window::{dialog_actions, padded},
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
                "{} · Open the sync queue in Activity to check what happened.",
                p.label()
            )));
            note.set_default_action("app.show-activity");
            app.send_notification(Some(&format!("delete:{}", p.label())), &note);
        }
    }
}

fn read(dir: &Path) -> Result<String> {
    let activity = crate::profiles::Activity::read(&std::fs::File::open(dir)?)
        .ok()
        .flatten();
    read_with_pin(
        dir,
        activity.as_ref().and_then(|a| a.pin.as_ref()),
        activity.as_ref().and_then(|a| a.space),
    )
}

fn read_with_pin(
    dir: &Path,
    pin: Option<&crate::profiles::Pin>,
    space: Option<crate::profiles::DiskSpace>,
) -> Result<String> {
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
    let mut lines = Vec::new();
    if let Some(space) = space {
        lines.push(space.message().into());
    }
    if let Some(p) = pin.filter(|p| p.row == 0) {
        lines.push(p.caption.clone());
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
            lines.push(format!("{caption}\n{path:?}"));
            if lines.len() > 500 {
                break;
            }
        }
    }
    for (table, fields, filter) in [
        (
            "pending_deletes",
            "CASE WHEN folder THEN 'Delete folder' ELSE 'Delete file' END,NULL",
            "",
        ),
        ("pending_moves", "'Move',source", ""),
        ("pending_dirs", "'Create folder',NULL", ""),
        ("files", "'Upload',NULL", "WHERE state!='clean'"),
    ] {
        if !db.table_exists(None, table)? {
            continue;
        }
        let mut stmt = db.prepare(&format!(
            "SELECT path,state,{fields} FROM {table} {filter} ORDER BY path LIMIT 501"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let Some(path) = relative(row.get(0)?) else {
                continue;
            };
            let state: String = row.get(1)?;
            let action: String = row.get(2)?;
            let source = row
                .get::<_, Option<String>>(3)?
                .and_then(relative)
                .map(|s| format!("{s:?} → "))
                .unwrap_or_default();
            lines.push(format!("{action} · {state}\n{source}{path:?}"));
        }
    }
    if lines.len() > 500 {
        lines.truncate(500);
        lines.push(
            "Showing the first 500 operations. Run onedrive-fuse status for the full list.".into(),
        );
    }
    if lines.is_empty() {
        lines.push("No pending operations.".into());
    }
    let mut notices = Vec::new();
    for (path, reason) in crate::delete_status::notices(&db)? {
        if let Some(path) = relative(path) {
            notices.push(format!("{path:?}\n{reason}"));
        }
    }
    if !notices.is_empty() {
        lines.insert(
            0,
            format!(
                "Cancelled deletes · last 24 hours\n\n{}\n\nSync queue",
                notices.join("\n\n")
            ),
        );
    }
    Ok(lines.join("\n\n"))
}

pub fn open(parent: &gtk::Window, profile: &str, dir: &Path) {
    let dialog = gtk::Dialog::builder()
        .title(format!("Sync queue · {profile}"))
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(540)
        .default_height(420)
        .build();
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog_actions(&dialog, gtk::ResponseType::Close);
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    text.buffer().set_text("Reading sync queue…");
    let body = padded(gtk::Orientation::Vertical, 0, 16);
    body.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&text)
            .build(),
    );
    dialog.content_area().append(&body);
    dialog.connect_response(|d, _| d.destroy());
    dialog.present();
    let dir = dir.to_owned();
    glib::spawn_future_local(async move {
        let mut previous = String::new();
        while dialog.is_visible() {
            let path = dir.clone();
            let contents = gio::spawn_blocking(move || read(&path))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_else(|| "Sync queue unavailable.".into());
            if previous != contents {
                text.buffer().set_text(&contents);
                previous = contents;
            }
            glib::timeout_future(Duration::from_secs(1)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let text = read_with_pin(tmp.path(), Some(&pin), None)?;
        assert!(
            text.contains("3/8 files ready\n\"/tree\"") && text.contains("\"/\""),
            "{text}"
        );
        assert!(
            !text.contains("private") && !text.contains("done") && !text.contains("Close open")
        );
        assert!(read(tmp.path())?.contains("Close open files"));
        db.execute("UPDATE pins SET complete=1", [])?;
        assert_eq!(read(tmp.path())?, "No pending operations.");
        assert!(
            read_with_pin(tmp.path(), None, Some(crate::profiles::DiskSpace::Deferred))?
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
        let text = read(tmp.path())?;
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
