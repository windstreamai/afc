use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Provenance receipt identifying the exact resolved charter applied to a run or turn.
///
/// The `sha256` field is the lowercase hexadecimal SHA-256 digest computed over
/// the UTF-8 bytes of [`crate::CharterSpec::render_canonical`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharterReceipt {
    /// Stable identifier of the charter (for example `"acme.engineering-charter"`).
    pub id: String,
    /// Revision string of the charter (for example `"2026-01"` or `"1"`).
    pub revision: String,
    /// Lowercase hexadecimal SHA-256 digest of the canonical resolved charter text.
    pub sha256: String,
}

impl CharterReceipt {
    /// Computes a [`CharterReceipt`] from a charter identifier, revision, and
    /// canonical resolved charter text.
    #[must_use]
    pub fn from_canonical(
        id: impl Into<String>,
        revision: impl Into<String>,
        canonical_text: &str,
    ) -> Self {
        Self {
            id: id.into(),
            revision: revision.into(),
            sha256: sha256_hex(canonical_text),
        }
    }

    /// Returns `true` if this receipt matches the given `id`, `revision`, and
    /// canonical resolved charter text.
    #[must_use]
    pub fn verify_canonical(&self, id: &str, revision: &str, canonical_text: &str) -> bool {
        if self.id != id || self.revision != revision {
            return false;
        }
        if !Self::is_valid_sha256_hex(&self.sha256) {
            return false;
        }
        self.sha256 == sha256_hex(canonical_text)
    }

    /// Returns `true` if `hex` is a 64-character lowercase hexadecimal SHA-256 digest.
    #[must_use]
    pub fn is_valid_sha256_hex(hex: &str) -> bool {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// Computes the lowercase hexadecimal SHA-256 digest of UTF-8 text.
#[must_use]
pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        // Known FIPS 180-4 test vector for "abc".
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn receipt_verification_rejects_uppercase_or_tampered_digest() {
        let receipt = CharterReceipt::from_canonical("org.charter", "1", "canonical text");
        assert!(CharterReceipt::is_valid_sha256_hex(&receipt.sha256));
        assert!(receipt.verify_canonical("org.charter", "1", "canonical text"));
        assert!(!receipt.verify_canonical("org.charter", "2", "canonical text"));
        assert!(!receipt.verify_canonical("other.charter", "1", "canonical text"));
        assert!(!receipt.verify_canonical("org.charter", "1", "modified text"));

        let uppercase = CharterReceipt {
            sha256: receipt.sha256.to_uppercase(),
            ..receipt
        };
        assert!(!CharterReceipt::is_valid_sha256_hex(&uppercase.sha256));
        assert!(!uppercase.verify_canonical("org.charter", "1", "canonical text"));
    }
}
