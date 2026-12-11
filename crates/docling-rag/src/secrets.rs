//! Secrets at rest (#1359): what the server stores for itself — LLM and
//! embedding API keys, webhook signing secrets, later OAuth refresh tokens —
//! is encrypted with AES-256-GCM under a key taken from the environment
//! (`RAG_MASTER_KEY`), never from the database it protects.
//!
//! The key is derived as SHA-256 over a fixed label and the variable's value,
//! so any string works; give it a random one (`openssl rand -base64 32`) —
//! the derivation is no password hash, and a guessable value makes the
//! stored secrets guessable. A ciphertext reads `enc:v1:` + base64 of the
//! 12-byte random nonce followed by the sealed bytes; the tag authenticates
//! it, so a value tampered with, or sealed under another key, fails to open
//! instead of decrypting to garbage.

use crate::{RagError, Result};
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine as _;
use sha2::{Digest, Sha256};

/// The prefix of a sealed value.
const PREFIX: &str = "enc:v1:";

/// The shortest master key accepted: below it the key is guessable.
pub const MIN_KEY_LEN: usize = 16;

/// Seals and opens stored secrets.
#[derive(Clone)]
pub struct Cipher {
    cipher: Aes256Gcm,
}

impl std::fmt::Debug for Cipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cipher(..)")
    }
}

impl Cipher {
    /// The cipher under `RAG_MASTER_KEY`; `Ok(None)` when it is unset, an
    /// error when it is too short to be a key.
    pub fn from_env() -> Result<Option<Self>> {
        match docling_core::env::nonempty("RAG_MASTER_KEY") {
            Some(k) => Self::from_passphrase(&k).map(Some),
            None => Ok(None),
        }
    }

    /// The cipher for a master key value.
    pub fn from_passphrase(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.len() < MIN_KEY_LEN {
            return Err(RagError::config(format!(
                "RAG_MASTER_KEY must be at least {MIN_KEY_LEN} characters \
                 (use a random value, e.g. `openssl rand -base64 32`)"
            )));
        }
        let mut h = Sha256::new();
        h.update(b"docling-rag secrets v1\0");
        h.update(value.as_bytes());
        let key = Key::<Aes256Gcm>::from(<[u8; 32]>::from(h.finalize()));
        Ok(Cipher {
            cipher: Aes256Gcm::new(&key),
        })
    }

    /// Seal `plain` into an `enc:v1:` value (a fresh nonce every call).
    pub fn seal(&self, plain: &str) -> Result<String> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let sealed = self
            .cipher
            .encrypt(&nonce, plain.as_bytes())
            .map_err(|_| RagError::config("failed to encrypt a secret"))?;
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&sealed);
        Ok(format!(
            "{PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(blob)
        ))
    }

    /// Open an `enc:v1:` value sealed under this key.
    pub fn open(&self, sealed: &str) -> Result<String> {
        let body = sealed
            .strip_prefix(PREFIX)
            .ok_or_else(|| RagError::config("stored secret is not an encrypted value"))?;
        let blob = base64::engine::general_purpose::STANDARD
            .decode(body)
            .map_err(|_| RagError::config("stored secret is not valid base64"))?;
        if blob.len() < 12 {
            return Err(RagError::config("stored secret is truncated"));
        }
        let (nonce, sealed) = blob.split_at(12);
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), sealed)
            .map_err(|_| {
                RagError::config(
                    "a stored secret does not open under RAG_MASTER_KEY \
                     (the key changed, or the value was tampered with)",
                )
            })?;
        String::from_utf8(plain).map_err(|_| RagError::config("stored secret is not UTF-8"))
    }
}

/// Whether a stored string is a sealed value.
pub fn is_sealed(s: &str) -> bool {
    s.starts_with(PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seals_and_opens_with_a_fresh_nonce() {
        let c = Cipher::from_passphrase("correct horse battery staple").unwrap();
        let a = c.seal("sk-secret").unwrap();
        let b = c.seal("sk-secret").unwrap();
        assert!(is_sealed(&a));
        assert_ne!(a, b, "every seal draws a new nonce");
        assert!(!a.contains("sk-secret"));
        assert_eq!(c.open(&a).unwrap(), "sk-secret");
        assert_eq!(c.open(&b).unwrap(), "sk-secret");
    }

    #[test]
    fn another_key_or_a_tampered_value_does_not_open() {
        let c = Cipher::from_passphrase("correct horse battery staple").unwrap();
        let other = Cipher::from_passphrase("another sixteen+ chars").unwrap();
        let sealed = c.seal("token").unwrap();
        assert!(other.open(&sealed).is_err());
        let mut bytes = sealed.into_bytes();
        let last = bytes.len() - 2;
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        assert!(c.open(&String::from_utf8(bytes).unwrap()).is_err());
        assert!(c.open("plain").is_err());
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(Cipher::from_passphrase("short").is_err());
    }
}
