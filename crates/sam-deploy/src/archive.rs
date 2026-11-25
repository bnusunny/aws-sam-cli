//! Checksums and zips exactly as upstream builds them
//! (`samcli/lib/utils/hash.py`, `samcli/lib/package/utils.py::make_zip_with_permissions`,
//! `samcli/lib/package/permissions.py`).
//!
//! * The S3 key of a zipped directory is `dir_checksum` (MD5 over sorted relative paths
//!   and per-file MD5 hex digests), not the MD5 of the zip bytes.
//! * The zip is what CPython's `zipfile` writes for `ZipInfo(relpath)` +
//!   `writestr(info, data, ZIP_DEFLATED)` to a seekable file: entries in `os.walk`
//!   order, a 1980-01-01 00:00 timestamp, `create_system = 3`, versions 20, raw deflate
//!   at zlib's default level, `external_attr = st_mode << 16` (plus `0o100444` for
//!   Lambda resources), no data descriptors, no extra fields.

use std::io::Write as _;
use std::path::Path;

use md5::{Digest, Md5};

use crate::paths;

/// `file_checksum`: MD5 hex of the file's bytes.
pub fn file_checksum(path: &Path) -> std::io::Result<String> {
    Ok(md5_hex(&std::fs::read(path)?))
}

pub fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `dir_checksum(directory, followlinks=True)`.
pub fn dir_checksum(directory: &str) -> std::io::Result<String> {
    let mut files: Vec<String> = Vec::new();
    for (dirpath, _, filenames) in paths::walk(directory) {
        for f in filenames {
            files.push(paths::join(&dirpath, &f));
        }
    }
    files.sort();
    let mut h = Md5::new();
    for file in files {
        h.update(relpath(&file, directory).as_bytes());
        h.update(file_checksum(Path::new(&file))?.as_bytes());
    }
    Ok(hex(&h.finalize()))
}

/// `os.path.relpath(path, start)` for a `path` found by walking `start`.
fn relpath(path: &str, start: &str) -> String {
    let start = start.trim_end_matches('/');
    path.strip_prefix(start)
        .map(|r| r.trim_start_matches('/').to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Which permission mappers `make_zip_with_permissions` applies (on a non-Windows host
/// the Windows mappers are no-ops).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipPermissions {
    /// `make_zip`: the file's own mode.
    Plain,
    /// `make_zip_with_lambda_permissions`: files additionally get `0o444`.
    Lambda,
}

struct Entry {
    name: Vec<u8>,
    utf8: bool,
    crc: u32,
    compressed: usize,
    size: usize,
    external_attr: u32,
    offset: usize,
}

/// `make_zip_with_permissions(_, source_root, mappers)`, returned as bytes.
pub fn make_zip(source_root: &str, permissions: ZipPermissions) -> std::io::Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    for (root, _, files) in paths::walk(source_root) {
        for filename in files {
            let full = paths::join(&root, &filename);
            let rel = relpath(&full, source_root);
            let data = std::fs::read(&full)?;
            let mode = st_mode(Path::new(&full))?;
            let mut external_attr = mode << 16;
            if permissions == ZipPermissions::Lambda {
                external_attr |= 0o100444 << 16;
            }
            if external_attr == 0 {
                external_attr = 0o600 << 16;
            }
            let (name, utf8) = zip_name(&rel);
            let compressed = deflate(&data)?;
            let crc = crc32fast::hash(&data);
            let offset = out.len();
            local_header(&mut out, &name, utf8, crc, compressed.len(), data.len());
            out.extend_from_slice(&compressed);
            entries.push(Entry {
                name,
                utf8,
                crc,
                compressed: compressed.len(),
                size: data.len(),
                external_attr,
                offset,
            });
        }
    }
    let cd_start = out.len();
    for e in &entries {
        central_header(&mut out, e);
    }
    let cd_size = out.len() - cd_start;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd_size as u32).to_le_bytes());
    out.extend_from_slice(&(cd_start as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

#[cfg(unix)]
fn st_mode(p: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(p)?.mode())
}

#[cfg(not(unix))]
fn st_mode(p: &Path) -> std::io::Result<u32> {
    let m = std::fs::metadata(p)?;
    Ok(if m.permissions().readonly() {
        0o100444
    } else {
        0o100666
    })
}

/// `ZipInfo(filename)` + `_encodeFilenameFlags`: separators become `/`, a leading `/` is
/// dropped, ASCII names are stored as-is and others as UTF-8 with flag bit 11.
fn zip_name(rel: &str) -> (Vec<u8>, bool) {
    let name = rel.split('\0').next().unwrap_or("").trim_start_matches('/');
    (name.as_bytes().to_vec(), !name.is_ascii())
}

/// `zlib.compressobj(Z_DEFAULT_COMPRESSION, DEFLATED, -15)`: raw deflate, level 6.
fn deflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
    enc.write_all(data)?;
    enc.finish()
}

const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = (1 << 5) | 1; // 1980-01-01

fn local_header(out: &mut Vec<u8>, name: &[u8], utf8: bool, crc: u32, csize: usize, size: usize) {
    out.extend_from_slice(b"PK\x03\x04");
    out.push(20); // extract_version
    out.push(0); // reserved
    out.extend_from_slice(&(if utf8 { 0x800u16 } else { 0 }).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // ZIP_DEFLATED
    out.extend_from_slice(&DOS_TIME.to_le_bytes());
    out.extend_from_slice(&DOS_DATE.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(csize as u32).to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name);
}

fn central_header(out: &mut Vec<u8>, e: &Entry) {
    out.extend_from_slice(b"PK\x01\x02");
    out.push(20); // create_version
    out.push(3); // create_system: Unix
    out.push(20); // extract_version
    out.push(0); // reserved
    out.extend_from_slice(&(if e.utf8 { 0x800u16 } else { 0 }).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&DOS_TIME.to_le_bytes());
    out.extend_from_slice(&DOS_DATE.to_le_bytes());
    out.extend_from_slice(&e.crc.to_le_bytes());
    out.extend_from_slice(&(e.compressed as u32).to_le_bytes());
    out.extend_from_slice(&(e.size as u32).to_le_bytes());
    out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // internal_attr
    out.extend_from_slice(&e.external_attr.to_le_bytes());
    out.extend_from_slice(&(e.offset as u32).to_le_bytes());
    out.extend_from_slice(&e.name);
}

/// `zipfile.is_zipfile`: an end-of-central-directory record is found at the end of the
/// file (no comment) or within the last 64 KiB (with a comment that fits).
pub fn is_zip_file(path: &Path) -> bool {
    let Ok(data) = std::fs::read(path) else {
        return false;
    };
    if data.len() < 22 {
        return false;
    }
    let tail_start = data.len().saturating_sub(22 + 65535);
    let tail = &data[tail_start..];
    let mut i = tail.len() - 22;
    loop {
        if &tail[i..i + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len <= tail.len() {
                return true;
            }
        }
        if i == 0 {
            return false;
        }
        i -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("app.py"),
            "def handler(e, c):\n    return 1\n",
        )
        .unwrap();
        std::fs::create_dir(d.path().join("pkg")).unwrap();
        std::fs::write(d.path().join("pkg").join("mod.txt"), "hello").unwrap();
        d
    }

    // tests/unit/lib/utils/test_hash.py::TestHash::test_dir_hash_independent_of_location
    #[test]
    fn dir_checksum_is_location_independent() {
        let a = tree();
        let b = tree();
        let ha = dir_checksum(&paths::path_str(a.path())).unwrap();
        let hb = dir_checksum(&paths::path_str(b.path())).unwrap();
        assert_eq!(ha, hb);
        // md5("app.py" + md5(app.py) + "pkg/mod.txt" + md5("hello"))
        let expect = md5_hex(
            format!(
                "app.py{}pkg/mod.txt{}",
                md5_hex(b"def handler(e, c):\n    return 1\n"),
                md5_hex(b"hello")
            )
            .as_bytes(),
        );
        assert_eq!(ha, expect);
    }

    #[test]
    fn zip_is_deterministic_and_readable_shape() {
        let a = tree();
        let z1 = make_zip(&paths::path_str(a.path()), ZipPermissions::Lambda).unwrap();
        let z2 = make_zip(&paths::path_str(a.path()), ZipPermissions::Lambda).unwrap();
        assert_eq!(z1, z2);
        assert_eq!(&z1[..4], b"PK\x03\x04");
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), &z1).unwrap();
        assert!(is_zip_file(f.path()));
        assert!(!is_zip_file(Path::new("/nonexistent")));
    }
}
