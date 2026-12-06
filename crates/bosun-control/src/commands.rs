use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bosun_common::types::CommandResult;
use bosun_common::types::NodeCommand;
use bosun_store::team_store::TeamId;
use tokio::sync::Notify;
use tokio::sync::oneshot;

/// Per-node queue of commands waiting for a poll, plus the reply channels the
/// API handlers await. The node's poll handler both takes the next command and
/// delivers the previous one's result, so one request serves both directions.
/// Node names are unique within a team only, so each node is keyed by its
/// team and its name.
pub struct CommandQueue {
    nodes: RwLock<HashMap<(TeamId, String), NodeCommands>>,
    next_id: AtomicU64,
    hold: Duration,
}

struct NodeCommands {
    queue: VecDeque<NodeCommand>,
    results: HashMap<u64, oneshot::Sender<CommandResult>>,
    notify: Arc<Notify>,
}

impl Default for NodeCommands {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            results: HashMap::new(),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl CommandQueue {
    /// `node_timeout` bounds how long a poll is held: a node that polls every
    /// `node_timeout / 2` seconds is never judged down while healthy.
    pub fn new(node_timeout: Duration) -> Self {
        Self {
            nodes: RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            hold: node_timeout / 2,
        }
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Queues a command for the node. Records `reply` when given, so the
    /// command's result reaches the awaiting handler; without one the command
    /// is fire-and-forget and its result, if any, is dropped.
    pub fn enqueue(
        &self,
        team_id: &TeamId,
        node: &str,
        command: NodeCommand,
        reply: Option<oneshot::Sender<CommandResult>>,
    ) {
        let mut nodes = self.nodes.write().unwrap();
        let entry = nodes.entry(key(team_id, node)).or_default();
        if let Some(reply) = reply {
            entry.results.insert(command.id(), reply);
        }
        entry.queue.push_back(command);
        entry.notify.notify_waiters();
    }

    /// Waits for the node's next command, up to the hold time. Returns `None`
    /// when the hold elapses with nothing queued.
    pub async fn next(&self, team_id: &TeamId, node: &str) -> Option<NodeCommand> {
        let deadline = tokio::time::Instant::now() + self.hold;
        let notify = self
            .nodes
            .write()
            .unwrap()
            .entry(key(team_id, node))
            .or_default()
            .notify
            .clone();
        loop {
            if let Some(command) = self.pop(team_id, node) {
                return Some(command);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::timeout_at(deadline, notify.notified())
                .await
                .ok()?;
        }
    }

    /// Routes a command result to the API handler that is awaiting it.
    pub fn report(&self, team_id: &TeamId, node: &str, result: CommandResult) {
        let id = result.id();
        let sender = self
            .nodes
            .write()
            .unwrap()
            .get_mut(&key(team_id, node))
            .and_then(|entry| entry.results.remove(&id));
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    }

    /// Drops the reply channel for a command that timed out on the API side.
    pub fn forget(&self, team_id: &TeamId, node: &str, id: u64) {
        if let Some(entry) = self.nodes.write().unwrap().get_mut(&key(team_id, node)) {
            entry.results.remove(&id);
        }
    }

    /// True when the node has a command queued or awaiting a result. Lets
    /// tests assert that a rejected request never reached the node.
    pub fn pending(&self, team_id: &TeamId, node: &str) -> bool {
        let nodes = self.nodes.read().unwrap();
        nodes
            .get(&key(team_id, node))
            .is_some_and(|entry| !entry.queue.is_empty() || !entry.results.is_empty())
    }

    fn pop(&self, team_id: &TeamId, node: &str) -> Option<NodeCommand> {
        self.nodes
            .write()
            .unwrap()
            .get_mut(&key(team_id, node))
            .and_then(|entry| entry.queue.pop_front())
    }
}

fn key(team_id: &TeamId, node: &str) -> (TeamId, String) {
    (team_id.clone(), node.to_string())
}

#[cfg(test)]
mod tests {
    use bosun_common::types::NodeCommand;
    use tokio::sync::oneshot;

    use super::*;

    fn team() -> TeamId {
        TeamId::trusted("team-a".into()).unwrap()
    }

    fn command(id: u64) -> NodeCommand {
        NodeCommand::Stop {
            id,
            session_id: format!("s{id}"),
        }
    }

    fn result(id: u64) -> CommandResult {
        CommandResult::Stop { id }
    }

    #[tokio::test]
    async fn next_returns_an_enqueued_command_immediately() {
        let queue = CommandQueue::new(Duration::from_secs(30));
        let (tx, _rx) = oneshot::channel();
        queue.enqueue(&team(), "n1", command(7), Some(tx));

        let next = queue
            .next(&team(), "n1")
            .await
            .expect("a command should be queued");
        assert_eq!(next.id(), 7);
    }

    #[tokio::test]
    async fn next_returns_none_after_the_hold_elapses() {
        let queue = CommandQueue::new(Duration::from_millis(50));
        let next = queue.next(&team(), "n1").await;
        assert!(next.is_none());
    }

    #[tokio::test]
    async fn next_wakes_when_a_command_is_enqueued_during_the_hold() {
        let queue = Arc::new(CommandQueue::new(Duration::from_secs(30)));
        let queue_clone = queue.clone();
        let (tx, _rx) = oneshot::channel();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            queue_clone.enqueue(&team(), "n1", command(1), Some(tx));
        });

        let next = queue
            .next(&team(), "n1")
            .await
            .expect("the command should wake the poll");
        assert_eq!(next.id(), 1);
    }

    #[tokio::test]
    async fn report_delivers_the_result_to_the_awaiting_handler() {
        let queue = CommandQueue::new(Duration::from_secs(30));
        let (tx, rx) = oneshot::channel();
        queue.enqueue(&team(), "n1", command(3), Some(tx));

        queue.report(&team(), "n1", result(3));

        let delivered = rx.await.expect("the handler should receive the result");
        assert_eq!(delivered.id(), 3);
    }

    #[tokio::test]
    async fn report_for_an_unknown_or_timeout_command_is_dropped() {
        let queue = CommandQueue::new(Duration::from_secs(30));
        queue.report(&team(), "n1", result(1));

        let (tx, rx) = oneshot::channel();
        queue.enqueue(&team(), "n1", command(2), Some(tx));
        queue.forget(&team(), "n1", 2);
        queue.report(&team(), "n1", result(2));
        drop(rx);

        queue.report(&team(), "n1", result(1));
    }

    #[tokio::test]
    async fn enqueue_without_a_reply_keeps_no_result_channel() {
        let queue = CommandQueue::new(Duration::from_secs(30));
        queue.enqueue(&team(), "n1", command(7), None);

        assert_eq!(queue.next(&team(), "n1").await.unwrap().id(), 7);
        assert!(
            !queue.pending(&team(), "n1"),
            "a fire-and-forget command must leave no result channel behind"
        );

        queue.report(&team(), "n1", result(7));
    }

    #[tokio::test]
    async fn commands_follow_fifo_order() {
        let queue = CommandQueue::new(Duration::from_secs(30));
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        queue.enqueue(&team(), "n1", command(1), Some(tx1));
        queue.enqueue(&team(), "n1", command(2), Some(tx2));

        assert_eq!(queue.next(&team(), "n1").await.unwrap().id(), 1);
        assert_eq!(queue.next(&team(), "n1").await.unwrap().id(), 2);
    }

    #[tokio::test]
    async fn a_node_of_another_team_with_the_same_name_takes_nothing() {
        let queue = CommandQueue::new(Duration::from_millis(50));
        let other = TeamId::trusted("team-b".into()).unwrap();
        let (tx, rx) = oneshot::channel();
        queue.enqueue(&team(), "alpha", command(4), Some(tx));

        assert!(queue.next(&other, "alpha").await.is_none());
        queue.report(&other, "alpha", result(4));
        assert!(queue.pending(&team(), "alpha"));

        assert_eq!(queue.next(&team(), "alpha").await.unwrap().id(), 4);
        queue.report(&team(), "alpha", result(4));
        assert_eq!(rx.await.unwrap().id(), 4);
    }
}
