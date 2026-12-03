//! Zip member names decoded as Python's `zipfile` does.

/// Code page 437 for bytes 0x80..=0xFF (Python's `cp437` codec).
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// `ZipInfo.filename` of a raw member name with general-purpose `flags`: UTF-8 when flag bit 11
/// is set, else cp437. The `zip` crate's `name()` (since 9) takes any valid UTF-8 as UTF-8 and
/// would differ from Python for UTF-8 names written without the flag. `lambda-builders`, which
/// depends on no sam-rs crate, has the same decoder (`zipinfo::decode_name`).
pub fn decode(raw: &[u8], flags: u16) -> String {
    if flags & 0x800 != 0 {
        return String::from_utf8_lossy(raw).into_owned();
    }
    raw.iter()
        .map(|&c| {
            if c < 0x80 {
                c as char
            } else {
                CP437_HIGH.chars().nth(c as usize - 0x80).unwrap_or('?')
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_decode_like_python() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
        // b"\x81\xe1".decode("cp437") == "üß"
        assert_eq!(decode(b"a\x81\xe1", 0), "aüß");
        assert_eq!(decode("aü".as_bytes(), 0x800), "aü");
        // UTF-8 bytes without the flag are cp437, as zipfile reads them:
        // "é".encode().decode("cp437") == "├⌐"
        assert_eq!(decode("é".as_bytes(), 0), "├⌐");
    }
}
