use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::{Engine as _, engine::general_purpose};
use rand::{Rng, thread_rng};
use sha2::{Digest, Sha256};
use std::fmt;

/// Returns the cache encryption key, or an error message if it is missing or blank.
/// There is deliberately no fallback: a key in public source code protects nothing.
pub fn require_key(value: Option<String>) -> Result<String, String> {
    match value {
        Some(key) if !key.trim().is_empty() => Ok(key),
        _ => Err("DAPS_ENCRYPTION_KEY is not set.\n\
             daps encrypts its local cache with this key and will not run without it.\n\
             Generate one with `openssl rand -base64 32`, store it safely, and export it in your shell.\n\
             If you used daps without a key before, see \"Upgrading from the default key\" in the README."
            .to_string()),
    }
}

/// A cached value that could not be decrypted, usually because the key changed.
pub struct DecryptError(pub String);

impl fmt::Display for DecryptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// `main` prints errors with Debug, so keep it readable.
impl fmt::Debug for DecryptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for DecryptError {}

/// Whether text has the shape `encrypt_value` produces: base64 of a 12-byte
/// nonce, the ciphertext and a 16-byte tag.
pub fn looks_encrypted(value: &str) -> bool {
    general_purpose::STANDARD
        .decode(value)
        .is_ok_and(|bytes| bytes.len() >= 28)
}

pub struct Encryption {
    pub enabled: bool,
    pub key: String,
}

impl Encryption {
    pub fn new(enabled: bool, key: String) -> Self {
        Self { enabled, key }
    }

    pub fn encrypt_value(&self, value: &str) -> String {
        // If encryption is disabled, return the value as is
        if !self.enabled {
            return value.to_string();
        }

        // Generate a random 96-bit nonce (12 bytes)
        let mut nonce_bytes = [0u8; 12];
        thread_rng().fill(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        // Derive key from ENCRYPTION_KEY using SHA-256
        let mut hasher = Sha256::new();
        hasher.update(self.key.as_bytes());
        let key_bytes = hasher.finalize();

        // Create cipher instance
        let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
        let cipher = Aes256Gcm::new(key);

        // Encrypt the value
        let ciphertext = cipher
            .encrypt(nonce, value.as_bytes())
            .expect("encryption failure");

        // Combine nonce and ciphertext and encode as base64
        let mut result = Vec::with_capacity(nonce_bytes.len() + ciphertext.len());
        result.extend_from_slice(&nonce_bytes);
        result.extend_from_slice(&ciphertext);

        general_purpose::STANDARD.encode(result)
    }

    pub fn decrypt_value(&self, value: &str) -> Result<String, DecryptError> {
        // If encryption is disabled, return the value as is
        if !self.enabled {
            return Ok(value.to_string());
        }

        // Check if this is our old format placeholder
        if value.starts_with("encrypted(") && value.ends_with(")") {
            return Ok(value.replace("encrypted(", "").replace(")", ""));
        }

        // Decode base64
        let decoded = match general_purpose::STANDARD.decode(value) {
            Ok(d) => d,
            Err(_) => return Err(DecryptError("invalid base64".to_string())),
        };

        // Need at least 12 bytes for the nonce
        if decoded.len() <= 12 {
            return Err(DecryptError("data too short".to_string()));
        }

        // Extract nonce and ciphertext
        let nonce = Nonce::from_slice(&decoded[0..12]);
        let ciphertext = &decoded[12..];

        // Derive key from ENCRYPTION_KEY
        let mut hasher = Sha256::new();
        hasher.update(self.key.as_bytes());
        let key_bytes = hasher.finalize();

        // Create cipher instance
        let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
        let cipher = Aes256Gcm::new(key);

        // Decrypt
        match cipher.decrypt(nonce, ciphertext) {
            Ok(plaintext) => String::from_utf8(plaintext)
                .map_err(|_| DecryptError("invalid utf8".to_string())),
            Err(_) => Err(DecryptError("wrong key or damaged data".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_blank_key_is_rejected() {
        assert!(require_key(None).is_err());
        assert!(require_key(Some(String::new())).is_err());
        assert!(require_key(Some("  ".to_string())).is_err());
    }

    #[test]
    fn provided_key_is_kept_unchanged() {
        // Trimming would change the derived key and break existing caches.
        assert_eq!(require_key(Some(" my key ".to_string())).unwrap(), " my key ");
    }

    #[test]
    fn value_round_trips_only_with_the_same_key() {
        let encrypted = Encryption::new(true, "a".to_string()).encrypt_value("secret");
        assert_eq!(Encryption::new(true, "a".to_string()).decrypt_value(&encrypted).unwrap(), "secret");
        assert!(Encryption::new(true, "b".to_string()).decrypt_value(&encrypted).is_err());
    }
}
