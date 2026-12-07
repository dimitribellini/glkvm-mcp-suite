//! Bearer API key generation, SHA-256 hashing, and constant-time verification.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;

/// Prefix for issued `glkvm-mcpd` Bearer keys.
pub const API_KEY_PREFIX: &str = "glk_mcp_";

/// Digest prefix stored in `/etc/kvmd/user/mcp/config.json`.
pub const SHA256_PREFIX: &str = "sha256:";

/// Compute `"sha256:<64 lowercase hex>"` for a plaintext Bearer key.
pub fn hash_api_key(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.as_bytes());
    format!("{SHA256_PREFIX}{}", hex::encode(digest))
}

/// Generate a fresh 256-bit Bearer key (`glk_mcp_<64 hex>`) and its `sha256:<hex>` digest.
pub fn generate_api_key() -> Result<(String, String)> {
    let mut bytes = [0u8; 32];
    let mut f = File::open("/dev/urandom").context("open /dev/urandom for API key generation")?;
    f.read_exact(&mut bytes)
        .context("read 32 random bytes from /dev/urandom")?;
    let plaintext = format!("{API_KEY_PREFIX}{}", hex::encode(bytes));
    let digest = hash_api_key(&plaintext);
    Ok((plaintext, digest))
}

/// Constant-time comparison of two byte slices of arbitrary length.
/// Note: leaks length difference only if slices differ in length; both SHA-256 digests are fixed 71 bytes.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify an `Authorization: Bearer <token>` header against `expected_sha256` (`sha256:<hex>`).
///
/// Rejects empty stored digests, missing headers, or non-Bearer schemes.
pub fn verify_bearer_constant_time(auth_header: Option<&str>, expected_sha256: &str) -> bool {
    let expected = expected_sha256.trim();
    if expected.is_empty() || !expected.starts_with(SHA256_PREFIX) {
        return false;
    }
    let Some(header) = auth_header else {
        return false;
    };
    let mut parts = header.splitn(2, ' ');
    let Some(scheme) = parts.next() else {
        return false;
    };
    let Some(token) = parts.next() else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    let candidate_hash = hash_api_key(token);
    ct_eq(
        candidate_hash.as_bytes(),
        expected.to_ascii_lowercase().as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_verifies_bearer_key() {
        let (plain, digest) = generate_api_key().expect("generate key");
        assert!(plain.starts_with("glk_mcp_"));
        assert_eq!(plain.len(), 8 + 64);
        assert!(digest.starts_with("sha256:"));
        assert_eq!(digest.len(), 7 + 64);

        let hdr = format!("Bearer {plain}");
        assert!(verify_bearer_constant_time(Some(&hdr), &digest));
        assert!(verify_bearer_constant_time(
            Some(&format!("bearer {plain}")),
            &digest
        ));
        assert!(!verify_bearer_constant_time(
            Some(&format!("Bearer {plain}x")),
            &digest
        ));
        assert!(!verify_bearer_constant_time(None, &digest));
        assert!(!verify_bearer_constant_time(Some(&hdr), ""));
    }
}
