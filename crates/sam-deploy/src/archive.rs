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
//!   Lambda resources), no data descriptors, and no extra fields except CPython 3.12's
//!   ZIP64 ones (a 0x0001 extra for sizes or offsets past `ZIP64_LIMIT`, and the ZIP64
//!   end record + locator past 65,535 entries or a 2 GiB central directory offset/size).

use std::io::Write as _;
use std::path::Path;

use md5::{Digest, Md5};

use crate::paths;
use sam_common::error::py_oserror;

/// `file_checksum`: MD5 hex of the file's bytes.
pub fn file_checksum(path: &Path) -> std::io::Result<String> {
    let data = std::fs::read(path).map_err(|e| py_oserror(e, &paths::path_str(path)))?;
    Ok(md5_hex(&data))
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
    compressed: u64,
    size: u64,
    external_attr: u32,
    offset: u64,
    /// `ZipInfo.extract_version` / `create_version` after `FileHeader` ran: 45 once the
    /// local header carried a ZIP64 extra, else 20.
    version: u8,
}

/// `zipfile.ZIP64_LIMIT`.
const ZIP64_LIMIT: u64 = (1 << 31) - 1;
/// `zipfile.ZIP_FILECOUNT_LIMIT`.
const ZIP_FILECOUNT_LIMIT: usize = (1 << 16) - 1;
const ZIP64_VERSION: u8 = 45;
const DEFAULT_VERSION: u8 = 20;

/// `make_zip_with_permissions(_, source_root, mappers)`, returned as bytes.
pub fn make_zip(source_root: &str, permissions: ZipPermissions) -> std::io::Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    for (root, _, files) in paths::walk(source_root) {
        for filename in files {
            let full = paths::join(&root, &filename);
            let rel = relpath(&full, source_root);
            let data = std::fs::read(&full).map_err(|e| py_oserror(e, &full))?;
            let mode = st_mode(Path::new(&full)).map_err(|e| py_oserror(e, &full))?;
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
            let mut e = Entry {
                name,
                utf8,
                crc,
                compressed: compressed.len() as u64,
                size: data.len() as u64,
                external_attr,
                offset: out.len() as u64,
                version: DEFAULT_VERSION,
            };
            local_header(&mut out, &mut e);
            out.extend_from_slice(&compressed);
            entries.push(e);
        }
    }
    let cd_start = out.len() as u64;
    for e in &entries {
        central_header(&mut out, e);
    }
    let cd_size = out.len() as u64 - cd_start;
    end_record(&mut out, entries.len(), cd_start, cd_size);
    Ok(out)
}

/// `ZipFile._write_end_record` after the central directory: the ZIP64 end record and
/// locator when the count, offset or size overflows, then the classic record with
/// clamped fields.
fn end_record(out: &mut Vec<u8>, count: usize, cd_start: u64, cd_size: u64) {
    let pos2 = cd_start + cd_size;
    if count > ZIP_FILECOUNT_LIMIT || cd_start > ZIP64_LIMIT || cd_size > ZIP64_LIMIT {
        out.extend_from_slice(b"PK\x06\x06");
        out.extend_from_slice(&44u64.to_le_bytes()); // sizeEndCentDir64 - 12
        out.push(ZIP64_VERSION);
        out.push(0);
        out.push(ZIP64_VERSION);
        out.push(0);
        out.extend_from_slice(&0u32.to_le_bytes()); // this disk
        out.extend_from_slice(&0u32.to_le_bytes()); // disk with the central directory
        out.extend_from_slice(&(count as u64).to_le_bytes());
        out.extend_from_slice(&(count as u64).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_start.to_le_bytes());
        out.extend_from_slice(b"PK\x06\x07");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&pos2.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
    }
    let count = count.min(0xFFFF) as u16;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(cd_size.min(0xFFFF_FFFF) as u32).to_le_bytes());
    out.extend_from_slice(&(cd_start.min(0xFFFF_FFFF) as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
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

/// The final `ZipInfo.FileHeader(zip64)` that `_ZipWriteFile.close` seeks back to write
/// (CPython 3.12). `zip64` is `_open_to_write`'s `file_size * 1.05 > ZIP64_LIMIT`;
/// when set, both 32-bit sizes become `0xffffffff`, the real ones go in a 0x0001 extra and
/// the entry's versions are raised to 45 (which the central directory then reuses).
fn local_header(out: &mut Vec<u8>, e: &mut Entry) {
    let zip64 = e.size as f64 * 1.05 > ZIP64_LIMIT as f64;
    let (csize, size) = if zip64 {
        e.version = ZIP64_VERSION;
        (0xFFFF_FFFF, 0xFFFF_FFFF)
    } else {
        (e.compressed as u32, e.size as u32)
    };
    out.extend_from_slice(b"PK\x03\x04");
    out.push(e.version); // extract_version
    out.push(0); // reserved
    out.extend_from_slice(&(if e.utf8 { 0x800u16 } else { 0 }).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // ZIP_DEFLATED
    out.extend_from_slice(&DOS_TIME.to_le_bytes());
    out.extend_from_slice(&DOS_DATE.to_le_bytes());
    out.extend_from_slice(&e.crc.to_le_bytes());
    out.extend_from_slice(&csize.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    out.extend_from_slice(&(if zip64 { 20u16 } else { 0 }).to_le_bytes());
    out.extend_from_slice(&e.name);
    if zip64 {
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(&e.size.to_le_bytes());
        out.extend_from_slice(&e.compressed.to_le_bytes());
    }
}

/// One `_write_end_record` central-directory entry: a 0x0001 extra holding, in order,
/// the sizes (when either exceeds `ZIP64_LIMIT`) and the header offset (when it does).
fn central_header(out: &mut Vec<u8>, e: &Entry) {
    let mut extra: Vec<u64> = Vec::new();
    let (csize, size) = if e.size > ZIP64_LIMIT || e.compressed > ZIP64_LIMIT {
        extra.extend([e.size, e.compressed]);
        (0xFFFF_FFFF, 0xFFFF_FFFF)
    } else {
        (e.compressed as u32, e.size as u32)
    };
    let offset = if e.offset > ZIP64_LIMIT {
        extra.push(e.offset);
        0xFFFF_FFFF
    } else {
        e.offset as u32
    };
    let version = if extra.is_empty() {
        e.version
    } else {
        ZIP64_VERSION
    };
    let extra_len = if extra.is_empty() {
        0
    } else {
        4 + 8 * extra.len()
    };
    out.extend_from_slice(b"PK\x01\x02");
    out.push(version); // create_version
    out.push(3); // create_system: Unix
    out.push(version); // extract_version
    out.push(0); // reserved
    out.extend_from_slice(&(if e.utf8 { 0x800u16 } else { 0 }).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&DOS_TIME.to_le_bytes());
    out.extend_from_slice(&DOS_DATE.to_le_bytes());
    out.extend_from_slice(&e.crc.to_le_bytes());
    out.extend_from_slice(&csize.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    out.extend_from_slice(&(extra_len as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // internal_attr
    out.extend_from_slice(&e.external_attr.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&e.name);
    if !extra.is_empty() {
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&((8 * extra.len()) as u16).to_le_bytes());
        for v in extra {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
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

    // F8: Python's `open()` text, not Rust's `No such file or directory (os error 2)`.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_reports_python_oserror_text() {
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/nonexistent/zzz", d.path().join("broken.py")).unwrap();
        let root = paths::path_str(d.path());
        let want = format!("[Errno 2] No such file or directory: '{root}/broken.py'");
        assert_eq!(dir_checksum(&root).unwrap_err().to_string(), want);
        let err = make_zip(&root, ZipPermissions::Lambda).unwrap_err();
        assert_eq!(err.to_string(), want);
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn synthetic(name: &str, size: u64, compressed: u64, offset: u64) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            utf8: false,
            crc: 0x1234_5678,
            compressed,
            size,
            external_attr: 0o100644 << 16,
            offset,
            version: DEFAULT_VERSION,
        }
    }

    // Expected bytes are CPython 3.12's `ZipInfo.FileHeader(zip64)` and
    // `ZipFile._write_end_record` for the same ZipInfo (analysis/fix-r3-deploy.md has
    // the generator).
    #[test]
    fn zip64_headers_match_cpython() {
        let cases = [
            (
                synthetic("big.bin", 5 << 30, (5 << 30) + 10, 3 << 30),
                "504b03042d00000008000000210078563412ffffffffffffffff070014006269672e62696e0100100000000040010000000a00004001000000",
                "504b01022d032d00000008000000210078563412ffffffffffffffff07001c000000000000000000a481ffffffff6269672e62696e0100180000000040010000000a00004001000000000000c000000000",
            ),
            (
                synthetic("mid.bin", 2_050_000_000, 2_000_000_000, 7),
                "504b03042d00000008000000210078563412ffffffffffffffff070014006d69642e62696e010010008084307a000000000094357700000000",
                "504b01022d032d00000008000000210078563412009435778084307a070000000000000000000000a481070000006d69642e62696e",
            ),
            (
                synthetic("off.bin", 10, 12, 1 << 31),
                "504b030414000000080000002100785634120c0000000a000000070000006f66662e62696e",
                "504b01022d032d000000080000002100785634120c0000000a00000007000c000000000000000000a481ffffffff6f66662e62696e010008000000008000000000",
            ),
        ];
        for (mut e, local, central) in cases {
            let mut out = Vec::new();
            local_header(&mut out, &mut e);
            assert_eq!(out, unhex(local), "local header");
            let mut out = Vec::new();
            central_header(&mut out, &e);
            assert_eq!(out, unhex(central), "central entry");
        }
    }

    #[test]
    fn zip64_end_record_for_a_central_directory_past_2_gib() {
        // structEndArchive64 / structEndArchive64Locator / structEndArchive as
        // `_write_end_record` packs them for 1 entry, start_dir = 2^32 + 5, size 51.
        let mut out = Vec::new();
        end_record(&mut out, 1, (1 << 32) + 5, 51);
        let mut want = b"PK\x06\x06".to_vec();
        want.extend(44u64.to_le_bytes());
        want.extend([45, 0, 45, 0]);
        want.extend([0u8; 8]);
        want.extend(1u64.to_le_bytes());
        want.extend(1u64.to_le_bytes());
        want.extend(51u64.to_le_bytes());
        want.extend(((1u64 << 32) + 5).to_le_bytes());
        want.extend(b"PK\x06\x07");
        want.extend(0u32.to_le_bytes());
        want.extend(((1u64 << 32) + 56).to_le_bytes());
        want.extend(1u32.to_le_bytes());
        want.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        want.extend(51u32.to_le_bytes());
        want.extend(0xFFFF_FFFFu32.to_le_bytes());
        want.extend([0, 0]);
        assert_eq!(out, want);
    }

    // F1: 65,536 entries need CPython's ZIP64 end record and locator (56 + 20 bytes) and
    // the classic record's counts clamped to 0xFFFF.
    #[test]
    fn more_than_65535_entries_write_zip64_end_records() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..65_536 {
            std::fs::write(d.path().join(format!("{i}")), b"").unwrap();
        }
        let z = make_zip(&paths::path_str(d.path()), ZipPermissions::Plain).unwrap();
        let n = z.len();
        let eocd = &z[n - 22..];
        assert_eq!(&eocd[..4], b"PK\x05\x06");
        assert_eq!(u16::from_le_bytes([eocd[8], eocd[9]]), 0xFFFF);
        assert_eq!(u16::from_le_bytes([eocd[10], eocd[11]]), 0xFFFF);
        let loc = &z[n - 42..n - 22];
        assert_eq!(&loc[..4], b"PK\x06\x07");
        let rec_at = u64::from_le_bytes(loc[8..16].try_into().unwrap()) as usize;
        assert_eq!(rec_at, n - 42 - 56);
        let rec = &z[rec_at..rec_at + 56];
        assert_eq!(&rec[..4], b"PK\x06\x06");
        assert_eq!(u64::from_le_bytes(rec[24..32].try_into().unwrap()), 65_536);
        assert_eq!(u64::from_le_bytes(rec[32..40].try_into().unwrap()), 65_536);
        let cd_size = u64::from_le_bytes(rec[40..48].try_into().unwrap()) as usize;
        let cd_start = u64::from_le_bytes(rec[48..56].try_into().unwrap()) as usize;
        assert_eq!(cd_start + cd_size, rec_at);
        assert_eq!(&z[cd_start..cd_start + 4], b"PK\x01\x02");
    }
}
