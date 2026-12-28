//! A conversation's workspaces and clones. A conversation is a root session
//! and every session below it, named by the root's id. A workspace is a path
//! on a machine, and a clone is a repository cloned into a subdirectory of a
//! workspace. Every agent of the conversation reads and writes the same rows.

use anyhow::Context;
use bosun_common::session::Block;
use bosun_common::session::Role;
use tokio_postgres::Row;
use tokio_postgres::error::SqlState;

use crate::sandboxes::Sandbox;
use crate::store::StoreError;
use crate::team_store::TeamStore;

/// A path on a machine where a conversation's agents work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub conversation_id: String,
    /// The node name of the machine: a sandbox or a persistent node.
    pub machine: String,
    /// The absolute path on the machine.
    pub path: String,
    pub note: String,
    /// Whether the workspace tool made the directory, so removing the
    /// workspace deletes it.
    pub made_dir: bool,
    /// The session whose agent made it.
    pub created_by: String,
    pub created_at_secs: i64,
}

/// A repository cloned into `<workspace path>/<name>`. The name `.` is the
/// workspace's own directory: only a converted session has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoClone {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub repo_url: String,
    pub git_ref: Option<String>,
    /// The repo-standard files the clone held when it was made.
    pub standards: Vec<String>,
    /// The session whose agent made it.
    pub created_by: String,
    pub created_at_secs: i64,
}

impl RepoClone {
    /// The clone's absolute path, given its workspace's path.
    pub fn path_in(&self, workspace_path: &str) -> String {
        if self.name == "." {
            workspace_path.to_string()
        } else {
            format!("{}/{}", workspace_path.trim_end_matches('/'), self.name)
        }
    }
}

/// Everything a conversation has: its sandboxes that are not destroyed, its
/// workspaces and their clones, each list the oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationPlace {
    pub sandboxes: Vec<Sandbox>,
    pub workspaces: Vec<Workspace>,
    pub clones: Vec<RepoClone>,
}

impl ConversationPlace {
    /// The clones of workspace `id`.
    pub fn clones_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a RepoClone> + 'a {
        self.clones
            .iter()
            .filter(move |clone| clone.workspace_id == id)
    }

    /// The workspace and clone at the absolute `path` on `machine`: the
    /// workspace whose path it is, or the clone whose path it is.
    pub fn at(&self, machine: &str, path: &str) -> Option<(&Workspace, Option<&RepoClone>)> {
        let path = path.trim_end_matches('/');
        for workspace in self.workspaces.iter().filter(|w| w.machine == machine) {
            let clones: Vec<&RepoClone> = self.clones_of(&workspace.id).collect();
            if let Some(clone) = clones
                .iter()
                .find(|clone| clone.name != "." && clone.path_in(&workspace.path) == path)
            {
                return Some((workspace, Some(clone)));
            }
            if workspace.path.trim_end_matches('/') == path {
                return Some((workspace, None));
            }
        }
        None
    }
}

/// How writing a workspace or a clone ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Created {
    Created,
    /// A row with the same key exists already.
    Exists,
}

impl TeamStore {
    /// The sandboxes, workspaces and clones of conversation
    /// `conversation_id`, in one read.
    pub async fn conversation_place(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationPlace, StoreError> {
        self.in_team(async |tx| {
            let sandboxes = tx
                .query(
                    "SELECT * FROM sandboxes
                     WHERE conversation_id = $1 AND purpose = 'session' AND status <> 'destroyed'
                     ORDER BY created_at_secs, id",
                    &[&conversation_id],
                )
                .await
                .context("failed to read the conversation's sandboxes")?
                .iter()
                .map(crate::sandboxes::sandbox_from_row)
                .collect::<Result<_, _>>()?;
            let workspaces = tx
                .query(
                    "SELECT * FROM workspaces WHERE conversation_id = $1
                     ORDER BY created_at_secs, id",
                    &[&conversation_id],
                )
                .await
                .context("failed to read the conversation's workspaces")?
                .iter()
                .map(workspace_from_row)
                .collect::<Result<_, _>>()?;
            let clones = tx
                .query(
                    "SELECT c.* FROM clones c JOIN workspaces w
                       ON w.team_id = c.team_id AND w.id = c.workspace_id
                     WHERE w.conversation_id = $1
                     ORDER BY c.created_at_secs, c.id",
                    &[&conversation_id],
                )
                .await
                .context("failed to read the conversation's clones")?
                .iter()
                .map(clone_from_row)
                .collect::<Result<_, _>>()?;
            Ok(ConversationPlace {
                sandboxes,
                workspaces,
                clones,
            })
        })
        .await
    }

    /// Writes `workspace`, unless its conversation has one at the same path
    /// on the same machine.
    pub async fn create_workspace(&self, workspace: &Workspace) -> Result<Created, StoreError> {
        self.in_team_write(async |tx| {
            let result = tx
                .execute(
                    "INSERT INTO workspaces (team_id, id, conversation_id, machine, path, note,
                       made_dir, created_by, created_at_secs)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    &[
                        &self.team(),
                        &workspace.id,
                        &workspace.conversation_id,
                        &workspace.machine,
                        &workspace.path,
                        &workspace.note,
                        &workspace.made_dir,
                        &workspace.created_by,
                        &workspace.created_at_secs,
                    ],
                )
                .await;
            created(result).context("failed to write the workspace")
        })
        .await
    }

    /// Writes `clone`, unless its workspace has a clone with the same name.
    pub async fn create_clone(&self, clone: &RepoClone) -> Result<Created, StoreError> {
        self.in_team_write(async |tx| {
            let result = tx
                .execute(
                    "INSERT INTO clones (team_id, id, workspace_id, name, repo_url, git_ref,
                       standards, created_by, created_at_secs)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    &[
                        &self.team(),
                        &clone.id,
                        &clone.workspace_id,
                        &clone.name,
                        &clone.repo_url,
                        &clone.git_ref,
                        &clone.standards,
                        &clone.created_by,
                        &clone.created_at_secs,
                    ],
                )
                .await;
            created(result).context("failed to write the clone")
        })
        .await
    }

    /// Forgets workspace `id` of conversation `conversation_id`, and its
    /// clones. False when it does not exist.
    pub async fn remove_workspace(
        &self,
        conversation_id: &str,
        id: &str,
    ) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let removed = tx
                .execute(
                    "DELETE FROM workspaces WHERE conversation_id = $1 AND id = $2",
                    &[&conversation_id, &id],
                )
                .await
                .context("failed to remove the workspace")?;
            Ok(removed > 0)
        })
        .await
    }

    /// Forgets clone `id` of conversation `conversation_id`. False when it
    /// does not exist.
    pub async fn remove_clone(&self, conversation_id: &str, id: &str) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let removed = tx
                .execute(
                    "DELETE FROM clones c USING workspaces w
                     WHERE w.team_id = c.team_id AND w.id = c.workspace_id
                       AND w.conversation_id = $1 AND c.id = $2",
                    &[&conversation_id, &id],
                )
                .await
                .context("failed to remove the clone")?;
            Ok(removed > 0)
        })
        .await
    }

    /// Forgets every workspace of conversation `conversation_id` on
    /// `machine`, and their clones: what `release` leaves when a sandbox goes.
    pub async fn forget_machine(
        &self,
        conversation_id: &str,
        machine: &str,
    ) -> Result<u64, StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "DELETE FROM workspaces WHERE conversation_id = $1 AND machine = $2",
                &[&conversation_id, &machine],
            )
            .await
            .context("failed to forget the machine's workspaces")
        })
        .await
    }

    /// Replaces the note of workspace `id` of conversation
    /// `conversation_id`. False when it does not exist.
    pub async fn set_workspace_note(
        &self,
        conversation_id: &str,
        id: &str,
        note: &str,
    ) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let changed = tx
                .execute(
                    "UPDATE workspaces SET note = $3 WHERE conversation_id = $1 AND id = $2",
                    &[&conversation_id, &id, &note],
                )
                .await
                .context("failed to write the workspace's note")?;
            Ok(changed > 0)
        })
        .await
    }
}

impl TeamStore {
    /// Whether a person named `name` in conversation `conversation_id`: a
    /// message to its root holds `name` as a whole word.
    pub async fn person_named(
        &self,
        conversation_id: &str,
        name: &str,
    ) -> Result<bool, StoreError> {
        if name.is_empty() {
            return Ok(false);
        }
        let user = serde_json::to_string(&Role::User).context("failed to write a role")?;
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT block FROM messages
                     WHERE session_id = $1 AND role = $3 AND strpos(block, $2) > 0",
                    &[&conversation_id, &name, &user],
                )
                .await
                .context("failed to read the conversation's messages")?;
            for row in rows {
                let block: String = row.try_get("block").context("failed to read a message")?;
                let Ok(Block::Text { text }) = serde_json::from_str::<Block>(&block) else {
                    continue;
                };
                if holds_word(&text, name) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }

    /// Copies the workspaces and clones of conversation `from` into
    /// conversation `to`, so a session of `to` reads where `from` works. The
    /// copies made no directory, so removing one deletes nothing of `from`'s.
    pub async fn copy_place(&self, from: &str, to: &str) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "INSERT INTO workspaces (team_id, id, conversation_id, machine, path, note,
                   made_dir, created_by, created_at_secs)
                 SELECT team_id, $2 || ':' || id, $2, machine, path, note, false, created_by,
                   created_at_secs
                 FROM workspaces WHERE conversation_id = $1",
                &[&from, &to],
            )
            .await
            .context("failed to copy the workspaces")?;
            tx.execute(
                "INSERT INTO clones (team_id, id, workspace_id, name, repo_url, git_ref,
                   standards, created_by, created_at_secs)
                 SELECT c.team_id, $2 || ':' || c.id, $2 || ':' || c.workspace_id, c.name,
                   c.repo_url, c.git_ref, c.standards, c.created_by, c.created_at_secs
                 FROM clones c JOIN workspaces w
                   ON w.team_id = c.team_id AND w.id = c.workspace_id
                 WHERE w.conversation_id = $1",
                &[&from, &to],
            )
            .await
            .context("failed to copy the clones")?;
            Ok(())
        })
        .await
    }

    /// The sandbox whose node is `node_name`, if the node is one.
    pub async fn sandbox_of_node(&self, node_name: &str) -> Result<Option<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_opt(
                    "SELECT * FROM sandboxes WHERE node_name = $1",
                    &[&node_name],
                )
                .await
                .context("failed to read the node's sandbox")?;
            row.as_ref()
                .map(crate::sandboxes::sandbox_from_row)
                .transpose()
        })
        .await
    }
}

/// Whether `text` holds `word` with no name character on either side, so
/// `egadd` is found in "work on egadd." and not in "egadd2".
fn holds_word(text: &str, word: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '-' || c == '_' || c == '.';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        let after_ok = match after {
            None => true,
            // A sentence's full stop ends the name.
            Some('.') => text[at + word.len() + 1..]
                .chars()
                .next()
                .is_none_or(|c| !is_name(c)),
            Some(c) => !is_name(c),
        };
        before.is_none_or(|c| !is_name(c)) && after_ok
    })
}

/// `Exists` for a unique violation, else the insert's own result.
fn created(result: Result<u64, tokio_postgres::Error>) -> Result<Created, anyhow::Error> {
    match result {
        Ok(_) => Ok(Created::Created),
        Err(error) if error.code() == Some(&SqlState::UNIQUE_VIOLATION) => Ok(Created::Exists),
        Err(error) => Err(error.into()),
    }
}

fn workspace_from_row(row: &Row) -> Result<Workspace, anyhow::Error> {
    Ok(Workspace {
        id: row.try_get("id").context("failed to read the id")?,
        conversation_id: row
            .try_get("conversation_id")
            .context("failed to read the conversation")?,
        machine: row
            .try_get("machine")
            .context("failed to read the machine")?,
        path: row.try_get("path").context("failed to read the path")?,
        note: row.try_get("note").context("failed to read the note")?,
        made_dir: row
            .try_get("made_dir")
            .context("failed to read whether the directory was made")?,
        created_by: row
            .try_get("created_by")
            .context("failed to read who made the workspace")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
    })
}

fn clone_from_row(row: &Row) -> Result<RepoClone, anyhow::Error> {
    Ok(RepoClone {
        id: row.try_get("id").context("failed to read the id")?,
        workspace_id: row
            .try_get("workspace_id")
            .context("failed to read the workspace")?,
        name: row.try_get("name").context("failed to read the name")?,
        repo_url: row
            .try_get("repo_url")
            .context("failed to read the repository")?,
        git_ref: row.try_get("git_ref").context("failed to read the ref")?,
        standards: row
            .try_get("standards")
            .context("failed to read the standards")?,
        created_by: row
            .try_get("created_by")
            .context("failed to read who made the clone")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandboxes::CreatedSandbox;
    use crate::sandboxes::Isolation;
    use crate::sandboxes::SandboxPurpose;
    use crate::sandboxes::SandboxStatus;
    use crate::sandboxes::TemplateFields;
    use crate::testing::TEST_USER;
    use crate::testing::test_store;

    fn workspace(id: &str, conversation: &str, machine: &str, path: &str) -> Workspace {
        Workspace {
            id: id.into(),
            conversation_id: conversation.into(),
            machine: machine.into(),
            path: path.into(),
            note: String::new(),
            made_dir: true,
            created_by: "s1".into(),
            created_at_secs: 10,
        }
    }

    fn clone(id: &str, workspace: &str, name: &str) -> RepoClone {
        RepoClone {
            id: id.into(),
            workspace_id: workspace.into(),
            name: name.into(),
            repo_url: "https://github.com/o/r".into(),
            git_ref: None,
            standards: vec!["AGENTS.md".into()],
            created_by: "s1".into(),
            created_at_secs: 11,
        }
    }

    #[tokio::test]
    async fn the_place_of_one_conversation_never_shows_anothers() {
        let store = test_store().await;
        store
            .create_workspace(&workspace("w1", "c1", "egadd", "/home/a"))
            .await
            .unwrap();
        store
            .create_workspace(&workspace("w2", "c2", "egadd", "/home/b"))
            .await
            .unwrap();
        store.create_clone(&clone("k1", "w1", "r")).await.unwrap();
        store.create_clone(&clone("k2", "w2", "r")).await.unwrap();
        let place = store.conversation_place("c1").await.unwrap();
        assert_eq!(place.workspaces.len(), 1);
        assert_eq!(place.workspaces[0].id, "w1");
        assert_eq!(place.clones.len(), 1);
        assert_eq!(place.clones[0].id, "k1");
        assert_eq!(place.clones[0].standards, vec!["AGENTS.md".to_string()]);
    }

    #[tokio::test]
    async fn a_second_workspace_at_one_path_and_a_second_clone_with_one_name_are_refused() {
        let store = test_store().await;
        let first = workspace("w1", "c1", "egadd", "/home/a");
        assert_eq!(
            store.create_workspace(&first).await.unwrap(),
            Created::Created
        );
        assert_eq!(
            store
                .create_workspace(&workspace("w2", "c1", "egadd", "/home/a"))
                .await
                .unwrap(),
            Created::Exists
        );
        // Another conversation may work at the same path.
        assert_eq!(
            store
                .create_workspace(&workspace("w3", "c2", "egadd", "/home/a"))
                .await
                .unwrap(),
            Created::Created
        );
        assert_eq!(
            store.create_clone(&clone("k1", "w1", "r")).await.unwrap(),
            Created::Created
        );
        assert_eq!(
            store.create_clone(&clone("k2", "w1", "r")).await.unwrap(),
            Created::Exists
        );
    }

    #[tokio::test]
    async fn removing_a_workspace_forgets_its_clones_and_a_note_can_be_replaced() {
        let store = test_store().await;
        store
            .create_workspace(&workspace("w1", "c1", "egadd", "/home/a"))
            .await
            .unwrap();
        store.create_clone(&clone("k1", "w1", "r")).await.unwrap();
        assert!(
            store
                .set_workspace_note("c1", "w1", "fix the bug")
                .await
                .unwrap()
        );
        assert!(!store.set_workspace_note("c2", "w1", "x").await.unwrap());
        let place = store.conversation_place("c1").await.unwrap();
        assert_eq!(place.workspaces[0].note, "fix the bug");
        assert!(!store.remove_workspace("c2", "w1").await.unwrap());
        assert!(store.remove_workspace("c1", "w1").await.unwrap());
        let place = store.conversation_place("c1").await.unwrap();
        assert!(place.workspaces.is_empty());
        assert!(place.clones.is_empty());
    }

    #[tokio::test]
    async fn a_copied_place_lists_the_same_paths_and_made_no_directory() {
        let store = test_store().await;
        store
            .create_workspace(&workspace("w1", "c1", "egadd", "/home/a"))
            .await
            .unwrap();
        store.create_clone(&clone("k1", "w1", "r")).await.unwrap();
        store.copy_place("c1", "chat").await.unwrap();
        let copy = store.conversation_place("chat").await.unwrap();
        assert_eq!(copy.workspaces.len(), 1);
        assert_eq!(copy.workspaces[0].path, "/home/a");
        assert!(!copy.workspaces[0].made_dir);
        assert_eq!(copy.clones_of(&copy.workspaces[0].id).count(), 1);
        assert_eq!(
            store
                .conversation_place("c1")
                .await
                .unwrap()
                .workspaces
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn forgetting_a_machine_forgets_only_its_workspaces() {
        let store = test_store().await;
        store
            .create_workspace(&workspace("w1", "c1", "sandbox-a", "/w"))
            .await
            .unwrap();
        store
            .create_workspace(&workspace("w2", "c1", "egadd", "/w"))
            .await
            .unwrap();
        assert_eq!(store.forget_machine("c1", "sandbox-a").await.unwrap(), 1);
        let place = store.conversation_place("c1").await.unwrap();
        assert_eq!(place.workspaces.len(), 1);
        assert_eq!(place.workspaces[0].machine, "egadd");
    }

    #[tokio::test]
    async fn a_machine_the_person_named_in_a_message_to_the_root_counts() {
        use bosun_common::session::Permission;
        use bosun_common::session::Session;
        use bosun_common::session::SessionState;
        let store = test_store().await;
        store
            .create_session(
                &Session {
                    id: "c1".into(),
                    node: String::new(),
                    repo_url: None,
                    git_ref: None,
                    dir: String::new(),
                    model: "m".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: "c1".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: String::new(),
                    state: SessionState::WaitingForInput,
                    interrupt_cause: None,
                    created_at_secs: 1,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();
        store
            .append_message(
                "c1",
                Role::User,
                &Block::Text {
                    text: "fix it on egadd, in ~/code".into(),
                },
            )
            .await
            .unwrap();
        assert!(store.person_named("c1", "egadd").await.unwrap());
        assert!(!store.person_named("c1", "beta").await.unwrap());
    }

    #[test]
    fn a_machine_is_named_only_as_a_whole_word() {
        assert!(holds_word("work on egadd.", "egadd"));
        assert!(holds_word("egadd: fix it", "egadd"));
        assert!(!holds_word("work on egadd2", "egadd"));
        assert!(!holds_word("see egadd.lan", "egadd"));
        assert!(!holds_word("my-egadd box", "egadd"));
    }

    #[test]
    fn a_path_names_the_clone_or_the_workspace_it_is() {
        let place = ConversationPlace {
            sandboxes: Vec::new(),
            workspaces: vec![workspace("w1", "c1", "m", "/w")],
            clones: vec![clone("k1", "w1", "r")],
        };
        let (found, clone) = place.at("m", "/w/r/").unwrap();
        assert_eq!(
            (found.id.as_str(), clone.map(|c| c.id.as_str())),
            ("w1", Some("k1"))
        );
        let (found, clone) = place.at("m", "/w").unwrap();
        assert_eq!((found.id.as_str(), clone), ("w1", None));
        assert!(place.at("m", "/w/other").is_none());
        assert!(place.at("other", "/w").is_none());
    }

    async fn template(store: &TeamStore) -> crate::sandboxes::SandboxTemplate {
        store
            .save_template(
                "docker",
                &TemplateFields {
                    description: "d",
                    isolation: Isolation::Container,
                    labels: &[],
                    main_tf: "#",
                },
                TEST_USER,
                1,
            )
            .await
            .unwrap()
    }

    fn sandbox(id: &str, conversation: &str, version: i64) -> Sandbox {
        Sandbox {
            id: id.into(),
            purpose: SandboxPurpose::Session,
            session_id: "s1".into(),
            conversation_id: conversation.into(),
            created_by: TEST_USER.into(),
            template: "docker".into(),
            template_version: version,
            node_name: format!("sandbox-{id}"),
            status: SandboxStatus::Provisioning,
            error: None,
            created_at_secs: 10,
            updated_at_secs: 10,
            ready_at_secs: None,
        }
    }

    #[tokio::test]
    async fn a_fourth_sandbox_of_a_conversation_is_refused_until_one_is_released() {
        let store = test_store().await;
        let version = template(&store).await.version;
        for id in ["a", "b", "c"] {
            assert_eq!(
                store
                    .create_sandbox(&sandbox(id, "c1", version), &format!("j-{id}"))
                    .await
                    .unwrap(),
                CreatedSandbox::Created
            );
        }
        let refused = store
            .create_sandbox(&sandbox("d", "c1", version), "j-d")
            .await
            .unwrap();
        let CreatedSandbox::TooMany { sandboxes } = refused else {
            panic!("a fourth sandbox should be refused");
        };
        assert_eq!(sandboxes.len(), 3);
        // Another conversation has its own limit.
        assert_eq!(
            store
                .create_sandbox(&sandbox("e", "c2", version), "j-e")
                .await
                .unwrap(),
            CreatedSandbox::Created
        );
        store.queue_destroy("a", "j-a2", 20).await.unwrap();
        assert_eq!(
            store
                .create_sandbox(&sandbox("d", "c1", version), "j-d")
                .await
                .unwrap(),
            CreatedSandbox::Created
        );
    }

    #[tokio::test]
    async fn two_sandboxes_at_once_cannot_pass_the_limit() {
        let store = test_store().await;
        let version = template(&store).await.version;
        for id in ["a", "b"] {
            store
                .create_sandbox(&sandbox(id, "c1", version), &format!("j-{id}"))
                .await
                .unwrap();
        }
        let (c, d) = (sandbox("c", "c1", version), sandbox("d", "c1", version));
        let (first, second) = tokio::join!(
            store.create_sandbox(&c, "j-c"),
            store.create_sandbox(&d, "j-d"),
        );
        let made = [first.unwrap(), second.unwrap()]
            .into_iter()
            .filter(|created| *created == CreatedSandbox::Created)
            .count();
        assert_eq!(made, 1);
    }
}
