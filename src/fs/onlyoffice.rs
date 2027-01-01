//! OnlyOffice Desktop Editors rewrites a locked Office file, then ftruncates to
//! the exact byte count, retaining the writer without fsync. Recognize only
//! complete packages at that boundary. Any uncertainty leaves the ordinary
//! flush/fsync/release path in charge.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Cursor, Read},
    os::unix::fs::FileExt,
};

pub(super) fn main_part(path: &str) -> Option<&'static str> {
    let (_, ext) = path.rsplit_once('.')?;
    [
        ("docx", "word/document.xml"),
        ("xlsx", "xl/workbook.xml"),
        ("pptx", "ppt/presentation.xml"),
    ]
    .into_iter()
    .find_map(|(suffix, part)| ext.eq_ignore_ascii_case(suffix).then_some(part))
}

pub(super) fn complete(file: &File, size: u64, main_part: &str) -> Result<()> {
    // Bound work on untrusted input while holding the inode. Require the
    // single-disk, comment-free classic ZIP footer emitted by OnlyOffice.
    ensure!((22..=32 * 1024 * 1024).contains(&size));
    let mut footer = [0; 22];
    file.read_exact_at(&mut footer, size - 22)?;
    ensure!(&footer[..8] == b"PK\x05\x06\0\0\0\0" && footer[20..] == [0, 0]);
    let count = u16::from_le_bytes([footer[10], footer[11]]) as usize;
    ensure!(count <= 4096 && footer[8..10] == footer[10..12]);
    let length = u32::from_le_bytes(footer[12..16].try_into()?) as u64;
    let start = u32::from_le_bytes(footer[16..20].try_into()?) as u64;
    ensure!(start + length == size - 22 && length <= 1024 * 1024);

    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0)?;
    // ZipArchive trusts the entry count. Require those records to exhaust
    // the directory so a short count cannot hide an unchecked final member.
    let mut directory = &bytes[start as usize..bytes.len() - 22];
    for _ in 0..count {
        ensure!(directory.len() >= 46 && directory.starts_with(b"PK\x01\x02"));
        let variable = directory[28..34]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]) as usize)
            .sum::<usize>();
        directory = directory
            .get(46 + variable..)
            .context("Short ZIP directory")?;
    }
    ensure!(directory.is_empty());
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    ensure!(archive.offset() == 0 && archive.central_directory_start() == start);
    ensure!(archive.len() == count);
    for name in [
        "[Content_Types].xml",
        "_rels/.rels",
        main_part,
        "docProps/app.xml",
    ] {
        ensure!(archive.by_name(name)?.size() > 0);
    }
    // Read through EOF for CRC verification. Cap actual output as well as
    // declared sizes; never extract archive paths onto the filesystem.
    let mut remaining = 64 * 1024 * 1024;
    let mut previous_end = 0;
    for i in 0..count {
        let entry = archive.by_index(i)?;
        // OnlyOffice lists members in physical order. Even a classic ZIP
        // footer can accompany ZIP64 sizes in an individual entry.
        ensure!(entry.header_start() == previous_end);
        previous_end = entry
            .data_start()
            .and_then(|offset| offset.checked_add(entry.compressed_size()))
            .context("Invalid ZIP member range")?;
        ensure!(previous_end <= start);
        let len = entry.size();
        ensure!(len <= remaining);
        remaining -= len;
        if entry.name()? == "docProps/app.xml" {
            ensure!(len <= 64 * 1024);
            let mut app = String::new();
            entry.take(len + 1).read_to_string(&mut app)?;
            ensure!(app.len() as u64 == len && app.contains("<Application>ONLYOFFICE/"));
        } else {
            ensure!(io::copy(&mut entry.take(len + 1), &mut io::sink())? == len);
        }
    }
    ensure!(previous_end == start);
    Ok(())
}
