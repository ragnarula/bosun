//! Invitation codes. The store keeps only a code's SHA-256 hash, so a code is
//! readable only in the link printed when it is made.

use std::time::SystemTime;

use anyhow::Context;
use ring::digest;
use ring::rand::SecureRandom;
use ring::rand::SystemRandom;
use tokio_postgres::Transaction;

use crate::team_store::TeamId;

/// How long a new invitation is valid.
pub const INVITATION_DAYS: i64 = 7;

const DAY_SECS: i64 = 24 * 60 * 60;

/// RFC 4648 base32 in lower case, which reads well in a URL path.
const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// An invitation code: 128 random bits in base32 without padding.
pub struct InvitationCode(String);

impl InvitationCode {
    pub fn generate() -> Result<Self, anyhow::Error> {
        Ok(Self(
            random_base32::<16>().context("failed to make an invitation code")?,
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The SHA-256 hash of the code, as `invitations.code_hash` holds it.
    pub fn hash(&self) -> Vec<u8> {
        invitation_hash(&self.0)
    }
}

/// The SHA-256 hash of a code a person sent, to look it up in
/// `invitations`.
pub fn invitation_hash(code: &str) -> Vec<u8> {
    digest::digest(&digest::SHA256, code.as_bytes())
        .as_ref()
        .to_vec()
}

/// Writes a new service invitation, valid for `days` from now, and returns
/// its code. `team_id` is the imported team its user will own, or None for
/// an invitation that makes a personal team.
pub(crate) async fn insert_service_invitation(
    tx: &Transaction<'_>,
    team_id: Option<&TeamId>,
    days: i64,
) -> Result<InvitationCode, anyhow::Error> {
    let code = InvitationCode::generate()?;
    let now = bosun_common::time::unix_secs(SystemTime::now());
    tx.execute(
        "INSERT INTO invitations (code_hash, kind, team_id, created_at_secs, expires_at_secs)
         VALUES ($1, 'service', $2, $3, $4)",
        &[
            &code.hash(),
            &team_id.map(TeamId::as_str),
            &now,
            &(now + days * DAY_SECS),
        ],
    )
    .await
    .context("failed to create the invitation")?;
    Ok(code)
}

/// `N` random bytes in base32 without padding.
pub(crate) fn random_base32<const N: usize>() -> Result<String, anyhow::Error> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .ok()
        .context("failed to make random bytes")?;
    Ok(base32(&bytes))
}

pub(crate) fn base32(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text.push(BASE32_ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        text.push(BASE32_ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_matches_the_rfc_4648_test_vectors() {
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(base32(b"fo"), "mzxq");
        assert_eq!(base32(b"foo"), "mzxw6");
        assert_eq!(base32(b"foob"), "mzxw6yq");
        assert_eq!(base32(b"fooba"), "mzxw6ytb");
        assert_eq!(base32(b"foobar"), "mzxw6ytboi");
    }

    #[test]
    fn a_code_is_128_bits_in_26_characters_and_codes_differ() {
        let first = InvitationCode::generate().unwrap();
        let second = InvitationCode::generate().unwrap();
        assert_eq!(first.as_str().len(), 26);
        assert_ne!(first.as_str(), second.as_str());
        assert_eq!(first.hash().len(), 32);
    }
}
