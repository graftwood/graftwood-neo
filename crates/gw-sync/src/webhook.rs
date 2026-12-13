//! GitHub `push` webhook parsing and constant-time HMAC-SHA256 (`X-Hub-Signature-256`) verification.

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubPushEvent {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub before: String,
    pub after: String,
}

/// Computes `sha256=<hex>` matching GitHub's `X-Hub-Signature-256` header (RFC 2104 HMAC-SHA256).
pub fn compute_github_signature(secret: &[u8], payload: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if secret.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(secret);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(payload);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    format!("sha256={}", hex::encode(mac))
}

/// Constant-time verification of GitHub's `X-Hub-Signature-256` header.
pub fn verify_github_signature(secret: &str, payload: &[u8], header_value: &str) -> bool {
    let expected = compute_github_signature(secret.as_bytes(), payload);
    let a = expected.as_bytes();
    let b = header_value.trim().as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_valid_github_hmac_and_rejects_tampered_payload() {
        let secret = "super-secret-webhook-key";
        let body = br#"{"ref":"refs/heads/main","before":"0000","after":"1111"}"#;
        let sig = compute_github_signature(secret.as_bytes(), body);

        assert!(sig.starts_with("sha256="));
        assert!(verify_github_signature(secret, body, &sig));
        assert!(!verify_github_signature(secret, b"tampered", &sig));
        assert!(!verify_github_signature("wrong-secret", body, &sig));
    }
}
