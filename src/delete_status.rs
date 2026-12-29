//! Fixed local explanations, shared by `status` and Activity. Never store
//! service error bodies, account identifiers or URLs in the notice history.
use rusqlite::Connection;

pub fn notices(db: &Connection) -> rusqlite::Result<Vec<(String, &'static str, i64)>> {
    if !db.table_exists(None, "delete_notices")? {
        return Ok(Vec::new());
    }
    db.prepare(
        "SELECT path,reason,at FROM delete_notices WHERE at>=unixepoch()-86400
         ORDER BY at DESC,rowid DESC LIMIT 100",
    )?
    .query_map([], |row| {
        let reason = match row.get::<_, String>(1)?.as_str() {
            "unsupported" => "OneDrive supplied no usable folder content tag. Check the contents and recycle the folder online, or use OneDrive → Recycle folder… in Files to include the whole tree.",
            "nonempty" => "Folder is no longer empty. Review its contents before retrying.",
            "changed" => "Item changed online. Check the current version before retrying.",
            "denied" => "Access denied. Check sign-in and permissions.",
            "child" => "A child could not be removed. Review the folder before retrying.",
            _ => "Deletion could not be confirmed. Check online before retrying.",
        };
        Ok((row.get(0)?, reason, row.get(2)?))
    })?
    .collect()
}
