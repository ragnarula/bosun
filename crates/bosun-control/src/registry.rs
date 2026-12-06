use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;
use std::time::SystemTime;

use bosun_common::types::UpdateStatus;
use bosun_store::team_store::TeamId;
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct NodeHealth {
    pub name: String,
    pub version: String,
    pub update_status: UpdateStatus,
    pub up: bool,
    /// When the node last sent a heartbeat, in unix seconds. Null for an
    /// enrolled node that has not polled since the control plane started.
    pub last_seen_at_secs: Option<u64>,
    /// The version the control plane runs, so a client can show whether the
    /// node runs the same one without a second request.
    pub control_plane_version: String,
    /// How many sessions on the node have not stopped. The registry holds no
    /// sessions, so it leaves this 0 and the nodes route counts them from
    /// the store.
    pub sessions: u32,
}

impl NodeHealth {
    /// An enrolled node that has not polled since the control plane started:
    /// down, with no version.
    pub fn not_polled(name: String) -> Self {
        Self {
            name,
            version: String::new(),
            update_status: UpdateStatus::default(),
            up: false,
            last_seen_at_secs: None,
            control_plane_version: bosun_common::version::VERSION.to_string(),
            sessions: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub last_seen: SystemTime,
    pub version: String,
    pub update_status: UpdateStatus,
}

/// Node names are unique within a team only, so each node is keyed by its
/// team and its name.
pub struct NodeRegistry {
    nodes: RwLock<HashMap<(TeamId, String), NodeRecord>>,
    timeout: Duration,
}

impl NodeRegistry {
    pub fn new(timeout: Duration) -> Self {
        Self {
            nodes: RwLock::new(HashMap::new()),
            timeout,
        }
    }

    /// Records a node's heartbeat. The registry holds liveness, the reported
    /// version, and the reported update status only; sessions live in the
    /// control-plane store.
    pub fn upsert(
        &self,
        team_id: &TeamId,
        node_name: &str,
        version: &str,
        update_status: UpdateStatus,
        now: SystemTime,
    ) {
        let record = NodeRecord {
            last_seen: now,
            version: version.to_string(),
            update_status,
        };
        self.nodes
            .write()
            .unwrap()
            .insert((team_id.clone(), node_name.to_string()), record);
    }

    /// Forgets the team's node named `node_name`. True when it was forgotten.
    pub fn remove(&self, team_id: &TeamId, node_name: &str) -> bool {
        self.nodes
            .write()
            .unwrap()
            .remove(&(team_id.clone(), node_name.to_string()))
            .is_some()
    }

    /// The team's nodes that have polled since the control plane started,
    /// ordered by name.
    pub fn list(&self, team_id: &TeamId, now: SystemTime) -> Vec<NodeHealth> {
        let mut health: Vec<NodeHealth> = self
            .nodes
            .read()
            .unwrap()
            .iter()
            .filter(|((team, _), _)| team == team_id)
            .map(|((_, name), record)| self.health(name, record, now))
            .collect();
        health.sort_by(|a, b| a.name.cmp(&b.name));
        health
    }

    /// The team's node named `name`, when it is up.
    pub fn node(&self, team_id: &TeamId, name: &str, now: SystemTime) -> Option<NodeHealth> {
        let nodes = self.nodes.read().unwrap();
        let record = nodes.get(&(team_id.clone(), name.to_string()))?;
        Some(self.health(name, record, now)).filter(|health| health.up)
    }

    fn health(&self, name: &str, record: &NodeRecord, now: SystemTime) -> NodeHealth {
        NodeHealth {
            name: name.to_string(),
            version: record.version.clone(),
            update_status: record.update_status.clone(),
            up: is_up(record.last_seen, now, self.timeout),
            last_seen_at_secs: Some(bosun_common::time::unix_secs(record.last_seen) as u64),
            control_plane_version: bosun_common::version::VERSION.to_string(),
            sessions: 0,
        }
    }
}

/// The up node with the fewest sessions that have not stopped, for a session
/// that names no node. A tie goes to the first name, so the choice does not
/// depend on the order of `nodes`.
pub fn least_busy(nodes: &[NodeHealth]) -> Option<&NodeHealth> {
    nodes
        .iter()
        .filter(|node| node.up)
        .min_by(|a, b| (a.sessions, &a.name).cmp(&(b.sessions, &b.name)))
}

fn is_up(last_seen: SystemTime, now: SystemTime, timeout: Duration) -> bool {
    now.duration_since(last_seen)
        .map(|since| since <= timeout)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::UNIX_EPOCH;

    use super::*;

    fn epoch(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn team() -> TeamId {
        TeamId::trusted("team-a".into()).unwrap()
    }

    fn other_team() -> TeamId {
        TeamId::trusted("team-b".into()).unwrap()
    }

    #[test]
    fn remove_forgets_only_the_named_teams_node() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        registry.upsert(
            &other_team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );

        assert!(registry.remove(&team(), "node-1"));
        assert!(registry.list(&team(), epoch(110)).is_empty());
        assert_eq!(registry.list(&other_team(), epoch(110)).len(), 1);
        assert!(!registry.remove(&team(), "node-1"));
    }

    #[test]
    fn nodes_of_the_same_name_in_two_teams_are_kept_apart() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "alpha",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        registry.upsert(
            &other_team(),
            "alpha",
            "0.6.0",
            UpdateStatus::default(),
            epoch(100),
        );
        registry.upsert(
            &other_team(),
            "beta",
            "0.6.0",
            UpdateStatus::default(),
            epoch(100),
        );

        let own = registry.list(&team(), epoch(110));
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].version, "0.5.5");
        assert_eq!(
            registry
                .node(&other_team(), "alpha", epoch(110))
                .unwrap()
                .version,
            "0.6.0"
        );
        assert!(registry.node(&team(), "beta", epoch(110)).is_none());
    }

    #[test]
    fn empty_registry_lists_nothing() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        assert!(registry.list(&team(), epoch(100)).is_empty());
    }

    #[test]
    fn recent_upsert_is_up() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(110));
        assert_eq!(health.len(), 1);
        assert!(health[0].up);
        assert_eq!(health[0].name, "node-1");
        assert_eq!(health[0].last_seen_at_secs, Some(100));
    }

    #[test]
    fn a_listed_node_carries_the_control_plane_version() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(110));
        assert_eq!(health[0].version, "0.5.5");
        assert_eq!(
            health[0].control_plane_version,
            bosun_common::version::VERSION
        );
    }

    #[test]
    fn stale_node_is_down() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(200));
        assert!(!health[0].up);
    }

    #[test]
    fn upsert_updates_last_seen_instead_of_duplicating() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        registry.upsert(
            &team(),
            "node-1",
            "0.6.0",
            UpdateStatus::default(),
            epoch(110),
        );
        let health = registry.list(&team(), epoch(120));
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].last_seen_at_secs, Some(110));
        assert_eq!(health[0].version, "0.6.0");
    }

    #[test]
    fn upsert_stores_the_reported_version() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.9.0",
            UpdateStatus::default(),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(110));
        assert_eq!(health[0].version, "0.9.0");
    }

    #[test]
    fn upsert_stores_the_reported_update_status() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::Failed("checksum mismatch".into()),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(110));
        assert_eq!(
            health[0].update_status,
            UpdateStatus::Failed("checksum mismatch".into())
        );
    }

    #[test]
    fn list_is_sorted_by_name() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        registry.upsert(
            &team(),
            "node-b",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        registry.upsert(
            &team(),
            "node-a",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );
        let health = registry.list(&team(), epoch(110));
        assert_eq!(health[0].name, "node-a");
        assert_eq!(health[1].name, "node-b");
    }

    #[test]
    fn node_is_none_for_unknown_or_down_nodes() {
        let registry = NodeRegistry::new(Duration::from_secs(30));
        assert!(registry.node(&team(), "node-1", epoch(100)).is_none());

        registry.upsert(
            &team(),
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            epoch(100),
        );

        assert!(registry.node(&team(), "node-1", epoch(200)).is_none());
        let node = registry
            .node(&team(), "node-1", epoch(110))
            .expect("node should be up");
        assert_eq!(node.name, "node-1");
        assert_eq!(node.version, "0.5.5");
        assert_eq!(node.update_status, UpdateStatus::UpToDate);
        assert!(node.up);
    }

    fn health(name: &str, up: bool, sessions: u32) -> NodeHealth {
        NodeHealth {
            name: name.into(),
            version: "0.5.5".into(),
            update_status: UpdateStatus::default(),
            up,
            last_seen_at_secs: Some(100),
            control_plane_version: bosun_common::version::VERSION.to_string(),
            sessions,
        }
    }

    #[test]
    fn the_least_busy_up_node_is_picked() {
        let nodes = [health("node-a", true, 2), health("node-b", true, 0)];
        assert_eq!(
            least_busy(&nodes).map(|node| node.name.as_str()),
            Some("node-b")
        );
    }

    #[test]
    fn a_tie_picks_the_first_name() {
        let nodes = [health("node-b", true, 1), health("node-a", true, 1)];
        assert_eq!(
            least_busy(&nodes).map(|node| node.name.as_str()),
            Some("node-a")
        );
    }

    #[test]
    fn a_node_that_is_down_is_never_picked() {
        let nodes = [health("node-a", false, 0), health("node-b", true, 3)];
        assert_eq!(
            least_busy(&nodes).map(|node| node.name.as_str()),
            Some("node-b")
        );
        assert!(least_busy(&[health("node-a", false, 0)]).is_none());
        assert!(least_busy(&[]).is_none());
    }
}
