//! Values sealed at rest with a key for each team: AES-256-GCM under a team
//! key that HKDF-SHA256 derives from the control plane's master key.

use anyhow::Context;
use ring::aead::AES_256_GCM;
use ring::aead::Aad;
use ring::aead::LessSafeKey;
use ring::aead::NONCE_LEN;
use ring::aead::Nonce;
use ring::aead::UnboundKey;
use ring::hkdf::HKDF_SHA256;
use ring::hkdf::Salt;
use ring::rand::SecureRandom;
use ring::rand::SystemRandom;
use thiserror::Error;
use zeroize::Zeroizing;

/// The length of a master key, in bytes.
pub const MASTER_KEY_BYTES: usize = 32;

/// The control plane's master key. Every team key is derived from it.
#[derive(Clone)]
pub struct MasterKey(Zeroizing<[u8; MASTER_KEY_BYTES]>);

impl MasterKey {
    pub fn new(bytes: [u8; MASTER_KEY_BYTES]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The key in `bytes`, or None when it is not `MASTER_KEY_BYTES` long.
    /// The bytes are copied straight into memory that is cleared on drop.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != MASTER_KEY_BYTES {
            return None;
        }
        let mut key = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
        key.copy_from_slice(bytes);
        Some(Self(key))
    }
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// The start of a team key's HKDF `info`: its purpose and version, so a
/// key derived later from the same master key for another purpose differs.
const TEAM_KEY_INFO: &[u8] = b"bosun team key v1\0";

/// One team's key. Values sealed with it open only with the same team's
/// key.
#[derive(Clone)]
pub struct TeamKey(LessSafeKey);

impl TeamKey {
    /// HKDF-SHA256 of `master` with an empty salt and `TEAM_KEY_INFO`
    /// followed by `team_id` as `info`.
    pub fn derive(master: &MasterKey, team_id: &str) -> Self {
        let info = [TEAM_KEY_INFO, team_id.as_bytes()];
        let key: UnboundKey = Salt::new(HKDF_SHA256, &[])
            .extract(master.0.as_slice())
            .expand(&info, &AES_256_GCM)
            .expect("32 bytes is a valid HKDF-SHA256 output length")
            .into();
        Self(LessSafeKey::new(key))
    }
}

impl std::fmt::Debug for TeamKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Where a sealed value is stored: the table, the column and the name of
/// the row. It is the associated data of the seal, so a value copied to
/// another table, column or row does not open.
#[derive(Debug, Clone, Copy)]
pub struct SealedAt<'a> {
    pub table: &'static str,
    pub column: &'static str,
    pub row: &'a str,
}

impl SealedAt<'_> {
    /// `table.column`, a zero byte, and `row`. Table and column names hold
    /// neither `.` nor a zero byte, so two places never give the same bytes.
    fn aad(&self) -> Vec<u8> {
        let mut aad = Vec::with_capacity(self.table.len() + self.column.len() + self.row.len() + 2);
        aad.extend_from_slice(self.table.as_bytes());
        aad.push(b'.');
        aad.extend_from_slice(self.column.as_bytes());
        aad.push(0);
        aad.extend_from_slice(self.row.as_bytes());
        aad
    }
}

/// A sealed value as one `BYTEA` holds it: the 96-bit nonce, then the
/// ciphertext with its 128-bit tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed(Vec<u8>);

impl Sealed {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

#[derive(Debug, Error)]
pub enum SealError {
    /// The value was sealed with another key or for another place, or was
    /// changed after it was sealed.
    #[error("the sealed value does not open with this team's key at this place")]
    DoesNotOpen,
}

/// Seals `plaintext` for `at` with a new random nonce.
pub fn seal(key: &TeamKey, at: SealedAt<'_>, plaintext: &str) -> Result<Sealed, anyhow::Error> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .ok()
        .context("failed to make a random nonce")?;
    let mut sealed = Vec::with_capacity(NONCE_LEN + plaintext.len() + AES_256_GCM.tag_len());
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(plaintext.as_bytes());
    let (_, in_out) = sealed.split_at_mut(NONCE_LEN);
    let tag = key
        .0
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(at.aad()),
            in_out,
        )
        .ok()
        .context("failed to seal a value")?;
    sealed.extend_from_slice(tag.as_ref());
    Ok(Sealed(sealed))
}

/// Opens a value `seal` sealed for `at` with the same team's key.
pub fn open(
    key: &TeamKey,
    at: SealedAt<'_>,
    sealed: &Sealed,
) -> Result<Zeroizing<String>, SealError> {
    let Some((nonce, ciphertext)) = sealed.0.split_first_chunk::<NONCE_LEN>() else {
        return Err(SealError::DoesNotOpen);
    };
    let mut in_out = Zeroizing::new(ciphertext.to_vec());
    let plaintext = key
        .0
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(at.aad()),
            &mut in_out,
        )
        .map_err(|_| SealError::DoesNotOpen)?;
    // A sealed value is always text, so bytes that are not UTF-8 were not
    // made by `seal`.
    let text = std::str::from_utf8(plaintext).map_err(|_| SealError::DoesNotOpen)?;
    Ok(Zeroizing::new(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: SealedAt<'static> = SealedAt {
        table: "secrets",
        column: "value",
        row: "TOKEN",
    };

    fn master(byte: u8) -> MasterKey {
        MasterKey::new([byte; MASTER_KEY_BYTES])
    }

    #[test]
    fn a_sealed_value_opens_to_the_value_sealed() {
        let key = TeamKey::derive(&master(1), "team-a");
        let sealed = seal(&key, AT, "a secret value").unwrap();
        assert_eq!(open(&key, AT, &sealed).unwrap().as_str(), "a secret value");
    }

    #[test]
    fn a_sealed_value_holds_a_nonce_the_ciphertext_and_a_tag() {
        let key = TeamKey::derive(&master(1), "team-a");
        let sealed = seal(&key, AT, "a secret value").unwrap();
        assert_eq!(sealed.as_bytes().len(), NONCE_LEN + 14 + 16);
        assert!(
            !sealed
                .as_bytes()
                .windows(14)
                .any(|window| window == b"a secret value")
        );
    }

    #[test]
    fn two_seals_of_one_value_differ() {
        let key = TeamKey::derive(&master(1), "team-a");
        assert_ne!(
            seal(&key, AT, "a secret value").unwrap(),
            seal(&key, AT, "a secret value").unwrap()
        );
    }

    #[test]
    fn a_value_sealed_for_one_team_does_not_open_with_another_teams_key() {
        let a = TeamKey::derive(&master(1), "team-a");
        let b = TeamKey::derive(&master(1), "team-b");
        let sealed = seal(&a, AT, "a secret value").unwrap();
        assert!(matches!(open(&b, AT, &sealed), Err(SealError::DoesNotOpen)));
    }

    #[test]
    fn a_value_does_not_open_with_a_key_from_another_master_key() {
        let one = TeamKey::derive(&master(1), "team-a");
        let two = TeamKey::derive(&master(2), "team-a");
        let sealed = seal(&one, AT, "a secret value").unwrap();
        assert!(matches!(
            open(&two, AT, &sealed),
            Err(SealError::DoesNotOpen)
        ));
    }

    #[test]
    fn a_changed_byte_does_not_open() {
        let key = TeamKey::derive(&master(1), "team-a");
        let sealed = seal(&key, AT, "a secret value").unwrap();
        for index in 0..sealed.as_bytes().len() {
            let mut bytes = sealed.as_bytes().to_vec();
            bytes[index] ^= 1;
            assert!(
                matches!(
                    open(&key, AT, &Sealed::from_bytes(bytes)),
                    Err(SealError::DoesNotOpen)
                ),
                "byte {index} was changed and the value still opened"
            );
        }
    }

    #[test]
    fn a_value_does_not_open_at_another_table_column_or_row() {
        let key = TeamKey::derive(&master(1), "team-a");
        let sealed = seal(&key, AT, "a secret value").unwrap();
        for other in [
            SealedAt { row: "OTHER", ..AT },
            SealedAt {
                column: "bearer_token",
                ..AT
            },
            SealedAt {
                table: "mcp_servers",
                ..AT
            },
        ] {
            assert!(matches!(
                open(&key, other, &sealed),
                Err(SealError::DoesNotOpen)
            ));
        }
    }

    #[test]
    fn a_value_shorter_than_a_nonce_does_not_open() {
        let key = TeamKey::derive(&master(1), "team-a");
        assert!(matches!(
            open(&key, AT, &Sealed::from_bytes(vec![0; 4])),
            Err(SealError::DoesNotOpen)
        ));
    }

    #[test]
    fn the_team_key_info_starts_with_its_purpose_and_version() {
        let derive_with = |info: &[&[u8]]| -> TeamKey {
            let key: UnboundKey = Salt::new(HKDF_SHA256, &[])
                .extract(&[1; MASTER_KEY_BYTES])
                .expand(info, &AES_256_GCM)
                .unwrap()
                .into();
            TeamKey(LessSafeKey::new(key))
        };
        let sealed = seal(&TeamKey::derive(&master(1), "team-a"), AT, "a secret value").unwrap();
        let expected = derive_with(&[b"bosun team key v1\0team-a"]);
        assert_eq!(
            open(&expected, AT, &sealed).unwrap().as_str(),
            "a secret value"
        );
        let team_id_only = derive_with(&[b"team-a"]);
        assert!(matches!(
            open(&team_id_only, AT, &sealed),
            Err(SealError::DoesNotOpen)
        ));
    }

    #[test]
    fn a_master_key_is_exactly_32_bytes() {
        assert!(MasterKey::from_slice(&[1; MASTER_KEY_BYTES]).is_some());
        assert!(MasterKey::from_slice(&[1; MASTER_KEY_BYTES - 1]).is_none());
        assert!(MasterKey::from_slice(&[1; MASTER_KEY_BYTES + 1]).is_none());
    }

    #[test]
    fn keys_print_redacted() {
        assert_eq!(format!("{:?}", master(1)), "[redacted]");
        assert_eq!(
            format!("{:?}", TeamKey::derive(&master(1), "team-a")),
            "[redacted]"
        );
    }
}
