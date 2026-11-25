//! The raw zip central directory: what Python's `zipfile.ZipInfo` exposes and the `zip` crate does
//! not (the raw `external_attr`), plus timestamp masking for archive comparison in the parity harness.
//!
//! shortcut: no zip64 (an archive with more than 65535 entries or over 4 GiB returns `None`); the
//! .NET packages and jars this serves are far smaller.

/// One central-directory record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdEntry {
    pub name_raw: Vec<u8>,
    pub flags: u16,
    pub external_attr: u32,
    /// Offset of this record in the archive.
    pub cd_offset: usize,
    /// Offset of the entry's local file header.
    pub local_offset: usize,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The central directory, in archive order (Python's `infolist()` order), or `None` when `b` is not
/// a zip this reader understands.
pub fn central_directory(b: &[u8]) -> Option<Vec<CdEntry>> {
    // End of central directory: last "PK\5\6" with room for its 22 bytes.
    let eocd = (0..=b.len().checked_sub(22)?)
        .rev()
        .find(|&i| b[i..].starts_with(b"PK\x05\x06"))?;
    let count = u16_at(b, eocd + 10)? as usize;
    let mut off = u32_at(b, eocd + 16)? as usize;
    if count == 0xFFFF || off == 0xFFFF_FFFF {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if !b.get(off..)?.starts_with(b"PK\x01\x02") {
            return None;
        }
        let name_len = u16_at(b, off + 28)? as usize;
        let extra_len = u16_at(b, off + 30)? as usize;
        let comment_len = u16_at(b, off + 32)? as usize;
        out.push(CdEntry {
            name_raw: b.get(off + 46..off + 46 + name_len)?.to_vec(),
            flags: u16_at(b, off + 8)?,
            external_attr: u32_at(b, off + 38)?,
            cd_offset: off,
            local_offset: u32_at(b, off + 42)? as usize,
        });
        off += 46 + name_len + extra_len + comment_len;
    }
    Some(out)
}

/// Zero the data of the timestamp extra fields (0x5455 extended timestamp, 0x000a NTFS times).
fn mask_extra(b: &mut [u8], start: usize, len: usize) {
    let end = (start + len).min(b.len());
    let mut i = start;
    while i + 4 <= end {
        let id = u16::from_le_bytes([b[i], b[i + 1]]);
        let size = u16::from_le_bytes([b[i + 2], b[i + 3]]) as usize;
        let data = (i + 4)..(i + 4 + size).min(end);
        if id == 0x5455 || id == 0x000a {
            b[data].fill(0);
        }
        i += 4 + size;
    }
}

/// Zero every timestamp in a zip (DOS time/date in local and central headers, timestamp extra
/// fields); every other byte is left as is. Returns `false` (and leaves `b` alone) when `b` is not a
/// readable zip.
pub fn mask_timestamps(b: &mut [u8]) -> bool {
    let Some(entries) = central_directory(b) else {
        return false;
    };
    for e in entries {
        let c = e.cd_offset;
        let (name_len, extra_len) = (
            u16_at(b, c + 28).unwrap_or(0) as usize,
            u16_at(b, c + 30).unwrap_or(0) as usize,
        );
        b[c + 12..c + 16].fill(0);
        mask_extra(b, c + 46 + name_len, extra_len);
        let l = e.local_offset;
        if b.get(l..).is_some_and(|s| s.starts_with(b"PK\x03\x04")) && l + 30 <= b.len() {
            let name_len = u16_at(b, l + 26).unwrap_or(0) as usize;
            let extra_len = u16_at(b, l + 28).unwrap_or(0) as usize;
            b[l + 10..l + 14].fill(0);
            mask_extra(b, l + 30 + name_len, extra_len);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_with(time: zip::DateTime) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .last_modified_time(time)
            .unix_permissions(0o755);
        w.start_file("bin/run", o).unwrap();
        w.write_all(b"hello").unwrap();
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_external_attr_and_masks_only_times() {
        let a = zip_with(zip::DateTime::from_date_and_time(2020, 1, 2, 3, 4, 6).unwrap());
        let b = zip_with(zip::DateTime::from_date_and_time(2024, 5, 6, 7, 8, 10).unwrap());
        assert_ne!(a, b);
        let cd = central_directory(&a).unwrap();
        assert_eq!(cd.len(), 1);
        assert_eq!(cd[0].name_raw, b"bin/run");
        assert_eq!(cd[0].external_attr >> 16 & 0o7777, 0o755);
        let (mut ma, mut mb) = (a.clone(), b.clone());
        assert!(mask_timestamps(&mut ma) && mask_timestamps(&mut mb));
        assert_eq!(ma, mb);
        assert!(!mask_timestamps(&mut b"not a zip".to_vec()));
    }
}
