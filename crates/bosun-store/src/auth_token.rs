//! The tokens that keep a person signed in. The store keeps only a token's
//! SHA-256 hash, so a token is readable only in the cookie it was sent in.

use anyhow::Context;
use ring::digest;

use crate::invitation::random_base32;

/// A token unused for this long is refused and deleted.
pub const UNUSED_TOKEN_LIMIT_SECS: i64 = 30 * 24 * 60 * 60;

/// A token's `last_used_at_secs` is written at most this often, so most
/// requests only read the token's row.
pub const TOKEN_TOUCH_INTERVAL_SECS: i64 = 60;

/// A sign-in token: 256 random bits in base32 without padding.
pub struct AuthToken(String);

impl AuthToken {
    pub fn generate() -> Result<Self, anyhow::Error> {
        Ok(Self(
            random_base32::<32>().context("failed to make a sign-in token")?,
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The SHA-256 hash of the token, as `auth_tokens.token_hash` holds it.
    pub fn hash(&self) -> Vec<u8> {
        token_hash(&self.0)
    }
}

/// The SHA-256 hash of a token a client sent, to look it up in
/// `auth_tokens`.
pub fn token_hash(token: &str) -> Vec<u8> {
    digest::digest(&digest::SHA256, token.as_bytes())
        .as_ref()
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_256_bits_in_52_characters_and_tokens_differ() {
        let first = AuthToken::generate().unwrap();
        let second = AuthToken::generate().unwrap();
        assert_eq!(first.as_str().len(), 52);
        assert_ne!(first.as_str(), second.as_str());
        assert_eq!(first.hash(), token_hash(first.as_str()));
        assert_eq!(first.hash().len(), 32);
    }
}
