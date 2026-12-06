//! The agent loop that drives a session's turns against a provider.

pub mod adapters;
pub mod agent_loop;
pub mod anthropic;
pub mod model_url;
pub mod openai;
pub mod prompt;
pub mod provider;
pub mod serialize;
pub mod skills;
pub mod sse;
pub mod standards;
#[cfg(test)]
mod test_support;
