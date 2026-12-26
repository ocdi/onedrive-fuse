//! Inspect the private cache without acquiring the mount lock, running
//! journal recovery, or touching the LRU. Paths are scoped as in `status`.
use super::Cache;
use crate::{drive::valid_name, scope};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use std::{fmt::Write, fs, path::Path};

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{bytes} B")
}

impl Cache {
    pub fn inventory(root: &Path, path: &str) -> Result<String> {
        let index = root.join("index.sqlite");
        if !index.try_exists()? {
            return Ok("No cache for this profile.\n".into());
        }
        let mut db = Connection::open_with_flags(
            index,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let tx = db.transaction()?;
        let selected = scope::selected(&tx)?;
        let target = scope::absolute(&selected, path)?;
        let base = target.trim_end_matches('/');
        // A full copy and preview ranges can coexist at different versions.
        // Never combine them to claim a complete download.
        let mut query = tx.prepare(
            "SELECT path,state,size,blob,NULL FROM files
             WHERE path=?1 OR (path>=?2 AND path<?3)
             UNION ALL
             SELECT path,'ranges',sum(size),NULL,max(total) FROM ranges
             WHERE path=?1 OR (path>=?2 AND path<?3)
             GROUP BY path,id,etag ORDER BY path",
        )?;
        let mut rows = query.query(params![target, format!("{base}/"), format!("{base}0")])?;
        let mut out = String::new();
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let name = scope::relative(&selected, &key)?;
            let state: String = row.get(1)?;
            let bytes = u64::try_from(row.get::<_, i64>(2)?)?;
            let (label, usage) = match state.as_str() {
                "clean" => ("full", size(bytes)),
                "ranges" => match row
                    .get::<_, Option<i64>>(4)?
                    .map(u64::try_from)
                    .transpose()?
                {
                    Some(total) if bytes < total => {
                        ("partial", format!("{} / {}", size(bytes), size(total)))
                    }
                    _ => ("ranges", size(bytes)),
                },
                other => {
                    // The journal's size can still refer to the pre-edit version.
                    let blob: String = row.get(3)?;
                    ensure!(valid_name(&blob), "Invalid cache entry");
                    let actual = fs::symlink_metadata(root.join("files").join(blob))
                        .ok()
                        .filter(|m| m.is_file())
                        .map(|m| size(m.len()));
                    (other, actual.unwrap_or_else(|| "unavailable".into()))
                }
            };
            writeln!(out, "{label:<12} {usage:<24} {name:?}")?;
        }
        if out.is_empty() {
            writeln!(out, "No cached files under {path:?}.")?;
        }
        Ok(out)
    }
}
