//! Spawning real child sessions from an agent loop's `spawn` tool. The child
//! is a full session of its parent's conversation: it sees the same
//! machines, workspaces and clones, and its first tool call on a machine
//! starts its executor there. The control plane creates the child's session
//! row and starts its own loop. The parent's turn gets the child's id back
//! and continues; the child runs concurrently and reports when it completes.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;
use std::time::SystemTime;

use bosun_agent::agent_loop::ChildSpawner;
use bosun_agent::agent_loop::SpawnChild;
use bosun_agent::agent_loop::SpawnError;
use bosun_common::session::Block;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionState;
use bosun_store::store::StoreError;
use bosun_store::team_store::TeamStore;
use tracing::info;

use crate::loops::AgentRegistry;
use crate::tunnel::TunnelRegistry;

/// The registry-owned child spawner. It holds a weak reference back to the
/// registry: the registry starts the child's loop and owns this spawner, so
/// a strong reference would leak the whole registry.
pub struct ChildSessionSpawner {
    pub registry: Weak<AgentRegistry>,
    pub tunnels: Arc<TunnelRegistry>,
}

impl ChildSpawner for ChildSessionSpawner {
    fn spawn(
        &self,
        store: TeamStore,
        request: SpawnChild,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<String, SpawnError>> + Send>> {
        let registry = self.registry.clone();
        let tunnels = self.tunnels.clone();
        Box::pin(async move { spawn_child(&registry, tunnels, store, request).await })
    }
}

/// The child of `parent` under `persona_name`: a session of the parent's
/// conversation with no node and no directory of its own.
fn child_session(
    id: String,
    parent: Session,
    persona_name: String,
    persona: &bosun_common::config::PersonaConfig,
    instructions: &str,
) -> Session {
    Session {
        id,
        node: String::new(),
        repo_url: None,
        git_ref: None,
        dir: String::new(),
        model: persona.model.clone(),
        persona: Some(persona_name),
        owner_id: parent.conversation_id().to_string(),
        parent_id: Some(parent.id),
        permission: persona.permission,
        allowed_tools: persona.allowed_tools.clone(),
        mcp_servers: "".into(),
        state: SessionState::Creating,
        interrupt_cause: None,
        created_at_secs: bosun_common::time::unix_secs(SystemTime::now()),
        prompt: Some(instructions.to_string()),
        summary: None,
    }
}

/// Creates the child's session row, starts its loop, hands it the
/// assignment as its first user message, and returns the child's id.
async fn spawn_child(
    registry: &Weak<AgentRegistry>,
    tunnels: Arc<TunnelRegistry>,
    store: TeamStore,
    request: SpawnChild,
) -> Result<String, SpawnError> {
    let registry = registry
        .upgrade()
        .ok_or_else(|| SpawnError::Failed("the agent registry is shutting down".to_string()))?;
    let SpawnChild {
        parent,
        persona_name,
        persona,
        instructions,
    } = request;
    if !registry.models.contains(&persona.model) {
        return Err(SpawnError::Failed(format!(
            "no provider for model {}",
            persona.model
        )));
    }
    let parent_log_id = parent.id.clone();
    let persona_log_name = persona_name.clone();
    let child_id = uuid::Uuid::new_v4().to_string();
    let child = child_session(
        child_id.clone(),
        parent,
        persona_name,
        &persona,
        &instructions,
    );
    store
        .create_child_session(&child)
        .await
        .map_err(store_error)?;
    registry.start(&child_id, store.clone(), tunnels, &persona.model);
    store
        .append_message(&child_id, Role::User, &Block::Text { text: instructions })
        .await
        .map_err(store_error)?;
    registry.wake(store.team_id(), &child_id);
    info!(
        session_id = %child_id,
        parent_id = %parent_log_id,
        persona = %persona_log_name,
        "child session spawned"
    );
    Ok(child_id)
}

fn store_error(error: StoreError) -> SpawnError {
    SpawnError::Internal(anyhow::Error::new(error))
}

#[cfg(test)]
mod tests {
    use bosun_common::config::PersonaConfig;
    use bosun_common::session::Permission;

    use super::*;

    #[test]
    fn a_child_belongs_to_its_parents_conversation_with_no_place_of_its_own() {
        let parent = Session {
            id: "parent".into(),
            node: "egadd".into(),
            repo_url: Some("https://github.com/o/r".into()),
            git_ref: None,
            dir: "/work/parent".into(),
            model: "m".into(),
            persona: None,
            parent_id: Some("root".into()),
            owner_id: "root".into(),
            permission: Permission::ReadWrite,
            allowed_tools: "*".into(),
            mcp_servers: String::new(),
            state: SessionState::Running,
            interrupt_cause: None,
            created_at_secs: 0,
            prompt: None,
            summary: None,
        };
        let persona = PersonaConfig {
            model: "m".into(),
            permission: Permission::ReadOnly,
            allowed_tools: "*".into(),
            description: String::new(),
            system_prompt: None,
        };
        let child = child_session(
            "child".into(),
            parent,
            "reviewer".into(),
            &persona,
            "review",
        );
        assert_eq!(child.owner_id, "root");
        assert_eq!(child.parent_id.as_deref(), Some("parent"));
        assert!(child.node.is_empty() && child.dir.is_empty());
        assert_eq!(child.repo_url, None);
        assert_eq!(child.permission, Permission::ReadOnly);
    }
}
