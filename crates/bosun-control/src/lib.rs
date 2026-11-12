pub mod api;
pub mod avatars;
pub mod commands;
pub(crate) mod crew;
mod extract;
pub mod loops;
pub mod mcp_client;
pub mod mcp_manager;
pub mod mcp_oauth;
pub mod projects;
pub mod push;
pub mod registry;
mod schema;
pub mod skills_repos;
pub mod spawn;
pub mod tools;
pub mod tunnel;
pub mod ui;

#[cfg(test)]
mod mcp_test_support;
