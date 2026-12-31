//! Only complete transfers can be compared with Graph's file checksums.
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use quickxorhash::QuickXorHash;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::fs::File;
use std::io::{self, Read, Seek, Write};

fn hashes(row: &Value) -> (Option<&str>, Option<&str>) {
    let hashes = &row["file"]["hashes"];
    (
        hashes["sha1Hash"].as_str().filter(|s| !s.is_empty()),
        // quickxorhash encodes the length as usize; Graph requires 64 bits.
        hashes["quickXorHash"]
            .as_str()
            .filter(|s| usize::BITS == 64 && !s.is_empty()),
    )
}

pub(super) fn content(row: &Value) -> Option<Box<crate::drive::FileContent>> {
    if !row["file"].is_object()
        || !row["folder"].is_null()
        || !row["remoteItem"].is_null()
        || !row["deleted"].is_null()
        || !super::single_tag(row["eTag"].as_str()?)
    {
        return None;
    }
    let tag = row["cTag"].as_str().filter(|t| super::single_tag(t));
    let (sha1, quick_xor) = hashes(row);
    if (tag.is_none() && sha1.is_none())
        || sha1.is_some_and(|s| s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || quick_xor
            .is_some_and(|s| s.len() != 28 || !STANDARD.decode(s).is_ok_and(|b| b.len() == 20))
    {
        return None;
    }
    Some(Box::new(crate::drive::FileContent {
        tag: tag.map(str::to_owned),
        sha1: sha1.map(str::to_ascii_lowercase),
        quick_xor: quick_xor.map(str::to_owned),
    }))
}

pub(super) fn check_full_range(bytes: &[u8], row: &Value) -> Result<()> {
    if hashes(row) != (None, None) {
        copy_checked(bytes, io::sink(), bytes.len() as u64, row, |_| Ok(()))?;
    }
    Ok(())
}

pub(super) fn check_upload(file: &mut File, size: u64, row: &Value) -> Result<()> {
    ensure!(row["size"].as_u64() == Some(size), "Upload size mismatch");
    if hashes(row) != (None, None) {
        // The commit response determines which hashes are available. Include
        // bytes sent in earlier sessions, even after a restart.
        file.rewind()?;
        copy_checked(file, io::sink(), size, row, |_| Ok(()))?;
    }
    Ok(())
}

pub(super) fn copy_checked(
    source: impl Read,
    dest: impl Write,
    size: u64,
    row: &Value,
    advance: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    copy_with_hashes(source, dest, size, hashes(row), advance)
}

impl crate::drive::FileHashes {
    pub(super) fn from_graph(row: &Value) -> Self {
        let (sha, xor) = hashes(row);
        Self {
            sha1: sha.map(str::to_owned),
            quick_xor: xor.map(str::to_owned),
        }
    }

    pub(crate) fn verify(&self, file: &mut File, size: u64) -> Result<bool> {
        self.verify_while(file, size, || Ok(()))
    }

    pub(crate) fn verify_while(
        &self,
        file: &mut File,
        size: u64,
        check: impl Fn() -> Result<()>,
    ) -> Result<bool> {
        let expected = (self.sha1.as_deref(), self.quick_xor.as_deref());
        if expected == (None, None) {
            return Ok(false);
        }
        copy_with_hashes(file, io::sink(), size, expected, |_| check())?;
        Ok(true)
    }
}

fn copy_with_hashes(
    mut source: impl Read,
    mut dest: impl Write,
    size: u64,
    (sha, xor): (Option<&str>, Option<&str>),
    mut advance: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut sha1 = sha.map(|_| Sha1::new());
    let mut quick = xor.map(|_| QuickXorHash::new());
    let mut remaining = size;
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(n as u64 <= remaining, "Oversized file transfer");
        let bytes = &buf[..n];
        dest.write_all(bytes)?;
        if let Some(hash) = &mut sha1 {
            hash.update(bytes);
        }
        if let Some(hash) = &mut quick {
            hash.update(bytes);
        }
        remaining -= n as u64;
        advance(n as u64)?;
    }
    ensure!(remaining == 0, "Incomplete file transfer");
    if let (Some(expected), Some(hash)) = (sha, sha1) {
        ensure!(
            expected.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())),
            "OneDrive SHA-1 mismatch"
        );
    }
    if let (Some(expected), Some(mut hash)) = (xor, quick) {
        ensure!(
            expected == STANDARD.encode(hash.finalize()),
            "OneDrive QuickXorHash mismatch"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_evidence_requires_an_ordinary_file_and_valid_tags_or_hashes() {
        let mut row = json!({"file":{}, "eTag":"revision", "cTag":"content"});
        assert_eq!(content(&row).unwrap().tag.as_deref(), Some("content"));
        for key in ["folder", "remoteItem", "deleted"] {
            row[key] = json!({});
            assert!(content(&row).is_none());
            row[key] = Value::Null;
        }
        row["cTag"] = json!("*");
        assert!(content(&row).is_none());
        row["file"]["hashes"]["sha1Hash"] = json!("A".repeat(40));
        assert_eq!(content(&row).unwrap().sha1.unwrap(), "a".repeat(40));
        row["file"]["hashes"]["quickXorHash"] = json!("invalid");
        assert!(content(&row).is_none());
    }

    #[test]
    fn cancellation_stops_before_the_next_chunk() {
        let mut staged = Vec::new();
        let result = copy_checked(io::repeat(0), &mut staged, 1 << 20, &Value::Null, |_| {
            Err(crate::drive::error(libc::EINTR))
        });
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::EINTR)
        );
        assert_eq!(staged.len(), 256 << 10);
    }

    #[test]
    fn checks_each_available_hash_even_for_same_size_corruption() -> Result<()> {
        for hashes in [
            json!({"sha1Hash": "2AAE6C35C94FCFB415DBE95F408B9CE91EE846ED"}),
            #[cfg(target_pointer_width = "64")]
            json!({"quickXorHash": "aCgDG9jwBhDc4Q1yawMZAAAAAAA="}),
        ] {
            let row = json!({"file": {"hashes": hashes}, "size": 11});
            let mut file = tempfile::tempfile()?;
            copy_checked(&b"hello world"[..], &mut file, 11, &row, |_| Ok(()))?;
            check_upload(&mut file, 11, &row)?;
            file.rewind()?;
            file.write_all(b"H")?;
            assert!(check_upload(&mut file, 11, &row).is_err());
            assert!(check_full_range(b"hello worlD", &row).is_err());
            assert!(copy_checked(&b"hello worlD"[..], io::sink(), 11, &row, |_| Ok(())).is_err());
        }
        Ok(())
    }

    #[test]
    fn disconnect_after_partial_body_does_not_report_success() {
        struct Disconnect;
        impl Read for Disconnect {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        let body = (&b"partial"[..]).chain(Disconnect);
        let mut staged = Vec::new();
        let mut progress = 0;
        let err = copy_checked(body, &mut staged, 12, &Value::Null, |n| {
            progress += n;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            err.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(staged, b"partial");
        assert_eq!(progress, 7);
    }

    #[test]
    fn checks_length_without_hashes_and_propagates_write_errors() -> Result<()> {
        let copy =
            |bytes: &[u8], dest: &mut [u8]| copy_checked(bytes, dest, 3, &Value::Null, |_| Ok(()));
        copy(b"abc", &mut [0; 3])?;
        assert!(copy(b"ab", &mut [0; 3]).is_err());
        assert!(copy(b"abcd", &mut [0; 4]).is_err());
        assert!(copy(b"abc", &mut [0; 2]).is_err());
        Ok(())
    }
}
