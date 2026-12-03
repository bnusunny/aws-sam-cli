//! Random values from the operating system's CSPRNG (Python's `os.urandom` / `uuid.uuid4()`).
//!
//! The one source of random bytes and UUIDs in sam-rs (r24 F18): build definition ids,
//! scratch names, API Gateway request ids, `installationId`, Kinesis `PartitionKey`, terraform
//! hook file names and cookiecutter's `uuid4()`. It fails closed: when the OS cannot supply
//! random bytes it panics (as `os.urandom` raises), never falling back to the clock or the pid.

/// `os.urandom(N)`.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the operating system could not supply random bytes");
    b
}

/// `str(uuid.uuid4())`: a random version-4 UUID, lower-case hex in 8-4-4-4-12 groups.
pub fn uuid4() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid4_has_the_v4_shape_and_never_repeats() {
        let all: std::collections::HashSet<String> = (0..1000).map(|_| uuid4()).collect();
        assert_eq!(all.len(), 1000);
        for u in all.iter().take(50) {
            let groups: Vec<usize> = u.split('-').map(str::len).collect();
            assert_eq!(groups, [8, 4, 4, 4, 12], "{u}");
            assert_eq!(&u[14..15], "4", "{u}");
            assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"), "{u}");
            assert!(u
                .chars()
                .all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        }
    }

    #[test]
    fn random_bytes_differ() {
        assert_ne!(random_bytes::<32>(), random_bytes::<32>());
    }
}
