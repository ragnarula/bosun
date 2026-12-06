//! `bosun serve admin invite`: writes a service invitation and returns the
//! link that carries its code. The code is printed and never logged.

use anyhow::Context;
use bosun_common::config::ControlConfig;
use bosun_store::invitation::InvitationCode;
use thiserror::Error;

use crate::open_database;

#[derive(Debug, Error)]
#[error("public_url must be set in serve.toml: the command prints a link that starts with it")]
pub struct PublicUrlMissing;

#[derive(Debug, Error)]
pub enum AdminInviteError {
    #[error(transparent)]
    PublicUrlMissing(#[from] PublicUrlMissing),

    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// The configured `public_url`, which every printed link starts with.
pub fn public_url(config: &ControlConfig) -> Result<&str, PublicUrlMissing> {
    config
        .public_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .ok_or(PublicUrlMissing)
}

/// The page under `public_url` that opens the invitation with `code`.
pub fn invitation_link(public_url: &str, code: &InvitationCode) -> String {
    format!(
        "{}/invite/{}",
        public_url.trim_end_matches('/'),
        code.as_str()
    )
}

/// Writes a service invitation valid for `days` that makes a personal team,
/// and returns its link. It checks `public_url` before it writes anything.
pub async fn run_admin_invite(
    config: &ControlConfig,
    days: i64,
) -> Result<String, AdminInviteError> {
    let public_url = public_url(config)?;
    let directory = open_database(config).await?;
    let code = directory
        .create_service_invitation(days)
        .await
        .context("failed to create the invitation")?;
    Ok(invitation_link(public_url, &code))
}

#[cfg(test)]
mod tests {
    use bosun_store::invitation::invitation_hash;
    use bosun_store::testing::app_url;
    use bosun_store::testing::migrated_database;

    use super::*;

    #[tokio::test]
    async fn an_invite_without_public_url_writes_nothing() {
        let database = migrated_database().await;
        let config = ControlConfig {
            database_url: app_url(&database.database),
            ..ControlConfig::default()
        };

        let error = run_admin_invite(&config, 7).await.unwrap_err();

        assert!(matches!(error, AdminInviteError::PublicUrlMissing(_)));
        let count: i64 = database
            .app
            .query_one("SELECT COUNT(*) FROM invitations", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn an_invite_prints_a_link_and_keeps_only_the_codes_hash() {
        let database = migrated_database().await;
        let config = ControlConfig {
            database_url: app_url(&database.database),
            public_url: Some("https://bosun.example.com/".to_string()),
            ..ControlConfig::default()
        };

        let link = run_admin_invite(&config, 3).await.unwrap();

        let code = link
            .strip_prefix("https://bosun.example.com/invite/")
            .expect("the link starts with public_url and /invite/");
        assert_eq!(code.len(), 26);
        let row = database
            .app
            .query_one(
                "SELECT code_hash, kind, team_id, expires_at_secs - created_at_secs, used_at_secs
                 FROM invitations",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Vec<u8>>(0), invitation_hash(code));
        assert_eq!(row.get::<_, String>(1), "service");
        assert_eq!(row.get::<_, Option<String>>(2), None);
        assert_eq!(row.get::<_, i64>(3), 3 * 24 * 60 * 60);
        assert_eq!(row.get::<_, Option<i64>>(4), None);
    }
}
