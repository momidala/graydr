//! SHA-256 helpers for module integrity verification (S3).
//!
//! The registry server computes a digest of every published `.gmod` file and
//! publishes it via `meta.json` / the `/meta` endpoint (and, for convenience,
//! as a response header on `/content`). The client re-computes this digest on
//! every download and on every cache read so that a compromised or corrupted
//! transport / disk can never silently inline unverified bytes into compile
//! output.

use sha2::{Digest, Sha256};

/// Compute the lowercase hex-encoded SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_known_vector() {
        // sha256("") — well-known empty-string digest.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // sha256("abc")
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_deterministic_and_case_insensitive_comparable() {
        let a = sha256_hex(b"module content");
        let b = sha256_hex(b"module content");
        assert_eq!(a, b);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn test_different_content_different_digest() {
        assert_ne!(sha256_hex(b"a"), sha256_hex(b"b"));
    }
}
