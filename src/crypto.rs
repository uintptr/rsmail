//! Encryption of secrets stored in the database, such as mail passwords.
//!
//! Each secret is sealed with XChaCha20-Poly1305 under `RSMAIL_SECRET_KEY` and stored as
//! `nonce || ciphertext || tag`. The caller supplies a context (for example the account id).
//! The context is authenticated but not stored, so a sealed value copied to another row will
//! not decrypt.

use chacha20poly1305::aead::Generate;
use chacha20poly1305::{AeadInOut, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use secrecy::{ExposeSecret, SecretBox, SecretString};
use thiserror::Error;

/// Length in bytes of the key in `RSMAIL_SECRET_KEY`.
pub const KEY_LEN: usize = 32;

const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

/// Failure to seal or open a stored secret.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CryptoError {
    /// The operating system could not supply random bytes for a nonce.
    #[error("the system random number generator failed")]
    Random,
    /// The plaintext exceeds what the cipher can encrypt in one message.
    #[error("secret is too long to encrypt")]
    TooLong,
    /// Wrong key, tampered or truncated data, or a context that does not match.
    #[error("stored secret cannot be decrypted (wrong RSMAIL_SECRET_KEY or damaged data)")]
    Undecryptable,
}

/// Seals and opens secrets with the server key.
pub struct SecretCipher {
    cipher: XChaCha20Poly1305,
}

impl SecretCipher {
    /// Creates a cipher from the server key.
    ///
    /// # Arguments
    ///
    /// * `key` - The 32-byte key decoded from `RSMAIL_SECRET_KEY`
    pub fn new(key: &SecretBox<[u8; KEY_LEN]>) -> Self {
        // `.into()` turns the fixed-size array into the cipher's key type; both are 32 bytes,
        // so the conversion is checked by the compiler.
        let cipher = XChaCha20Poly1305::new(&(*key.expose_secret()).into());
        Self { cipher }
    }

    /// Encrypts `plaintext`, bound to `context`.
    ///
    /// # Arguments
    ///
    /// * `plaintext` - The secret bytes
    /// * `context` - Bytes that must be given again to decrypt, such as a row id
    ///
    /// # Returns
    ///
    /// `nonce || ciphertext || tag`, ready to store in a BLOB column.
    ///
    /// # Errors
    ///
    /// Returns `CryptoError::Random` if no nonce can be generated and
    /// `CryptoError::TooLong` if the plaintext is too large.
    pub fn encrypt(&self, plaintext: &[u8], context: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let nonce = XNonce::try_generate().map_err(|_| CryptoError::Random)?;
        // One allocation: the nonce, then the plaintext (encrypted in place), then the tag.
        let length = plaintext.len().saturating_add(NONCE_LEN + TAG_LEN);
        let mut sealed = Vec::with_capacity(length);
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(plaintext);
        let (_, body) = sealed.split_at_mut(NONCE_LEN);
        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce, context, body.into())
            .map_err(|_| CryptoError::TooLong)?;
        sealed.extend_from_slice(&tag);
        Ok(sealed)
    }

    /// Decrypts a value produced by [`SecretCipher::encrypt`].
    ///
    /// # Arguments
    ///
    /// * `sealed` - `nonce || ciphertext || tag` as stored
    /// * `context` - The same context bytes given to `encrypt`
    ///
    /// # Returns
    ///
    /// The plaintext as a secret string.
    ///
    /// # Errors
    ///
    /// Returns `CryptoError::Undecryptable` if the data is truncated, was tampered with,
    /// was sealed with another key or context, or is not UTF-8.
    pub fn decrypt(&self, sealed: &[u8], context: &[u8]) -> Result<SecretString, CryptoError> {
        let body_len = sealed
            .len()
            .checked_sub(NONCE_LEN + TAG_LEN)
            .ok_or(CryptoError::Undecryptable)?;
        let (nonce, rest) = sealed.split_at(NONCE_LEN);
        let (ciphertext, tag) = rest.split_at(body_len);
        let nonce = XNonce::try_from(nonce).map_err(|_| CryptoError::Undecryptable)?;
        let tag = Tag::try_from(tag).map_err(|_| CryptoError::Undecryptable)?;
        let mut plaintext = ciphertext.to_vec();
        self.cipher
            .decrypt_inout_detached(&nonce, context, plaintext.as_mut_slice().into(), &tag)
            .map_err(|_| CryptoError::Undecryptable)?;
        let text = String::from_utf8(plaintext).map_err(|_| CryptoError::Undecryptable)?;
        Ok(SecretString::from(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(byte: u8) -> SecretCipher {
        SecretCipher::new(&SecretBox::new(Box::new([byte; KEY_LEN])))
    }

    #[test]
    fn round_trip_returns_plaintext() {
        let cipher = cipher(7);

        let sealed = cipher.encrypt(b"hunter2", b"ctx").expect("encrypts");
        let opened = cipher.decrypt(&sealed, b"ctx").expect("decrypts");

        assert_eq!(opened.expose_secret(), "hunter2");
        assert_eq!(sealed.len(), NONCE_LEN + "hunter2".len() + TAG_LEN);
    }

    #[test]
    fn same_plaintext_seals_differently_each_time() {
        let cipher = cipher(7);

        let first = cipher.encrypt(b"same", b"ctx").expect("encrypts");
        let second = cipher.encrypt(b"same", b"ctx").expect("encrypts");

        assert_ne!(first, second);
    }

    #[test]
    fn wrong_context_key_or_tampering_is_rejected() {
        let sealed = cipher(7).encrypt(b"secret", b"row-1").expect("encrypts");
        let mut tampered = sealed.clone();
        if let Some(byte) = tampered.last_mut() {
            *byte ^= 1;
        }

        assert_eq!(
            cipher(7).decrypt(&sealed, b"row-2").err(),
            Some(CryptoError::Undecryptable)
        );
        assert_eq!(
            cipher(8).decrypt(&sealed, b"row-1").err(),
            Some(CryptoError::Undecryptable)
        );
        assert_eq!(
            cipher(7).decrypt(&tampered, b"row-1").err(),
            Some(CryptoError::Undecryptable)
        );
    }

    #[test]
    fn truncated_input_is_rejected() {
        assert_eq!(
            cipher(7).decrypt(&[0; NONCE_LEN + TAG_LEN - 1], b"").err(),
            Some(CryptoError::Undecryptable)
        );
    }
}
