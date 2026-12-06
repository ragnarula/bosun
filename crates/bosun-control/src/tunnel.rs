use std::collections::HashMap;
use std::sync::Arc;
use std::sync::RwLock;

use bosun_common::tunnel::LogicalStream;
use bosun_common::tunnel::Tunnel;
use bosun_store::team_store::TeamId;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TunnelError {
    #[error("node {node} has no tunnel")]
    NoTunnel { node: String },

    #[error("node {node} tunnel is closed")]
    TunnelClosed { node: String },
}

/// Maps each node to its one outbound tunnel. A tool call opens a logical
/// connection on the tunnel of the session's node, addressed with the session
/// id so the node's relay can dispatch it to that session's in-process
/// executor. Node names are unique within a team only, so each tunnel is
/// keyed by its node's team and name: a node can never replace or serve the
/// tunnel of another team's node.
#[derive(Clone)]
pub struct TunnelRegistry {
    tunnels: Arc<RwLock<HashMap<(TeamId, String), Tunnel>>>,
}

impl TunnelRegistry {
    pub fn new() -> Self {
        Self {
            tunnels: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Records a node's tunnel. Replaces any previous tunnel.
    pub fn register(&self, team_id: &TeamId, node: &str, tunnel: Tunnel) {
        self.tunnels
            .write()
            .unwrap()
            .insert(key(team_id, node), tunnel);
    }

    /// Removes the registration only when `tunnel` is still the registered
    /// one, so a stale close can never drop a newer tunnel for the same node.
    pub fn unregister_if_current(&self, team_id: &TeamId, node: &str, tunnel: &Tunnel) {
        let key = key(team_id, node);
        let mut tunnels = self.tunnels.write().unwrap();
        if tunnels
            .get(&key)
            .is_some_and(|current| current.same_as(tunnel))
        {
            tunnels.remove(&key);
        }
    }

    /// Removes the node's tunnel and ends its connection, so the node has to
    /// dial in again.
    pub fn close(&self, team_id: &TeamId, node: &str) {
        let tunnel = self.tunnels.write().unwrap().remove(&key(team_id, node));
        if let Some(tunnel) = tunnel {
            tunnel.close();
        }
    }

    /// Whether the node has a live tunnel: the control plane's view of whether a
    /// call to one of its sessions can reach it. The tree registers a tunnel when
    /// the node dials in and drops it when the connection closes, so this is what
    /// a caller waits on after a restart, when the nodes are re-dialling.
    pub fn has_tunnel(&self, team_id: &TeamId, node: &str) -> bool {
        self.tunnels
            .read()
            .unwrap()
            .contains_key(&key(team_id, node))
    }

    /// Opens a logical connection for one session on its node's tunnel.
    /// `team_id` is the session's team, so a session reaches only a node of
    /// its own team. The connection names the session, so the node relay
    /// dispatches it to the session's in-process executor.
    pub async fn open(
        &self,
        team_id: &TeamId,
        node: &str,
        session_id: &str,
    ) -> Result<LogicalStream, TunnelError> {
        let tunnel = self
            .tunnels
            .read()
            .unwrap()
            .get(&key(team_id, node))
            .cloned()
            .ok_or_else(|| TunnelError::NoTunnel {
                node: node.to_string(),
            })?;
        tunnel
            .open(session_id)
            .await
            .ok_or_else(|| TunnelError::TunnelClosed {
                node: node.to_string(),
            })
    }
}

impl Default for TunnelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn key(team_id: &TeamId, node: &str) -> (TeamId, String) {
    (team_id.clone(), node.to_string())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;
    use tokio::io::duplex;

    use super::*;

    fn team() -> TeamId {
        TeamId::trusted("team-a".into()).unwrap()
    }

    #[tokio::test]
    async fn open_returns_a_stream_once_a_node_tunnel_is_registered() {
        let (a, _b) = duplex(1024);
        let (tunnel, _opens) = Tunnel::new(a);

        let registry = TunnelRegistry::new();
        registry.register(&team(), "node-1", tunnel);
        let mut stream = registry
            .open(&team(), "node-1", "s1")
            .await
            .expect("a tunnel is registered");
        stream.write_all(b"x").await.unwrap();
    }

    #[tokio::test]
    async fn one_node_tunnel_serves_every_session_on_the_node() {
        let (a, _b) = duplex(1024);
        let (tunnel, _opens) = Tunnel::new(a);

        let registry = TunnelRegistry::new();
        registry.register(&team(), "node-1", tunnel);

        // A second session on the same node opens on the same tunnel.
        let mut s2 = registry
            .open(&team(), "node-1", "s2")
            .await
            .expect("s2 has a tunnel");
        s2.write_all(b"y").await.unwrap();

        // A session on an unregistered node fails with the node's identity.
        assert!(matches!(
            registry.open(&team(), "ghost-node", "s3").await,
            Err(TunnelError::NoTunnel { node }) if node == "ghost-node"
        ));
    }

    #[tokio::test]
    async fn close_removes_the_tunnel_and_ends_its_connection() {
        let (a, b) = duplex(1024);
        let (tunnel, _opens) = Tunnel::new(a);
        let (peer, _peer_opens) = Tunnel::new(b);
        let registry = TunnelRegistry::new();
        registry.register(&team(), "node-1", tunnel);

        registry.close(&team(), "node-1");

        assert!(!registry.has_tunnel(&team(), "node-1"));
        tokio::time::timeout(std::time::Duration::from_secs(5), peer.closed())
            .await
            .expect("the node's end must see the connection end");
        registry.close(&team(), "node-1");
    }

    #[tokio::test]
    async fn open_fails_without_a_registered_tunnel() {
        let registry = TunnelRegistry::new();
        assert!(matches!(
            registry.open(&team(), "node-1", "ghost").await,
            Err(TunnelError::NoTunnel { .. })
        ));
    }

    #[tokio::test]
    async fn unregister_if_current_removes_only_a_matching_tunnel() {
        let (a, _b) = duplex(1024);
        let (tunnel, _opens) = Tunnel::new(a);
        let (c, _d) = duplex(1024);
        let (other, _opens) = Tunnel::new(c);

        let registry = TunnelRegistry::new();
        registry.register(&team(), "node-1", tunnel.clone());
        registry.register(&team(), "node-2", other.clone());
        // A stale close of an older tunnel must not remove the newer tunnel
        // that replaced it.
        registry.register(&team(), "node-1", other.clone());
        registry.unregister_if_current(&team(), "node-1", &tunnel);
        let mut stream = registry
            .open(&team(), "node-1", "s1")
            .await
            .expect("the newer tunnel survives a stale close");
        stream.write_all(b"z").await.unwrap();

        registry.unregister_if_current(&team(), "node-1", &other);
        assert!(matches!(
            registry.open(&team(), "node-1", "s1").await,
            Err(TunnelError::NoTunnel { .. })
        ));
        // A tunnel that never was registered for the node changes nothing.
        let (e, _f) = duplex(1024);
        let (unrelated, _opens) = Tunnel::new(e);
        registry.unregister_if_current(&team(), "node-2", &unrelated);
        let mut stream = registry
            .open(&team(), "node-2", "s1")
            .await
            .expect("node-2 keeps its tunnel");
        stream.write_all(b"q").await.unwrap();
    }

    #[tokio::test]
    async fn a_node_of_another_team_neither_replaces_nor_serves_the_tunnel() {
        let (a, _b) = duplex(1024);
        let (own, _opens) = Tunnel::new(a);
        let (c, _d) = duplex(1024);
        let (foreign, _opens) = Tunnel::new(c);
        let other = TeamId::trusted("team-b".into()).unwrap();

        let registry = TunnelRegistry::new();
        registry.register(&team(), "alpha", own.clone());
        registry.register(&other, "alpha", foreign.clone());
        registry.close(&other, "alpha");

        assert!(registry.has_tunnel(&team(), "alpha"));
        assert!(!registry.has_tunnel(&other, "alpha"));
        assert!(matches!(
            registry.open(&other, "alpha", "s1").await,
            Err(TunnelError::NoTunnel { .. })
        ));
        let mut stream = registry
            .open(&team(), "alpha", "s1")
            .await
            .expect("the team's own tunnel is kept");
        stream.write_all(b"a").await.unwrap();
    }
}
