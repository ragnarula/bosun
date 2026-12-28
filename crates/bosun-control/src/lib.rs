use bosun_common::seal::MasterKey;
use bosun_store::store::StoreError;
use bosun_store::team_store::Directory;
use bosun_store::team_store::TeamStore;

pub mod api;
mod api_tokens;
pub mod commands;
pub mod cors;
pub(crate) mod crew;
mod edits;
mod extract;
pub mod git_state_cache;
pub mod identity;
pub mod loops;
pub mod mcp_client;
pub mod mcp_manager;
pub mod mcp_oauth;
pub mod push;
pub mod registry;
pub mod sandboxes;
mod schema;
pub mod sign_in;
pub mod skills_repos;
pub mod spawn;
pub mod tools;
pub mod tunnel;
mod ui;
pub mod workspaces;

#[cfg(test)]
mod mcp_test_support;

/// A store for each team, for background work that serves every team.
pub async fn team_stores(
    directory: &Directory,
    master_key: &MasterKey,
) -> Result<Vec<TeamStore>, StoreError> {
    Ok(directory
        .teams()
        .await?
        .into_iter()
        .map(|team| TeamStore::for_team(directory.pool().clone(), master_key, team))
        .collect())
}
