//! What the Edits view reads and sends: a session's changes, its branch's
//! pull request, and the messages about one file.

use std::fmt;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::git_state::ChangedFile;
use crate::git_state::CommitInfo;
use crate::git_state::GitState;

/// The secret the control plane pushes and reads and opens pull requests
/// with.
pub const GITHUB_TOKEN_SECRET: &str = "GITHUB_TOKEN";

/// The git `-c` options that answer `https://github.com`, and no other host,
/// with the `GITHUB_TOKEN` in git's environment. The empty helper first
/// stops a helper the machine configures from answering for GitHub. Git does
/// not write `-c` options into the repository's config.
pub const GITHUB_CREDENTIAL_ARGS: [&str; 4] = [
    "-c",
    "credential.helper=",
    "-c",
    "credential.https://github.com.helper=!f() { echo username=x-access-token; echo \"password=$GITHUB_TOKEN\"; }; f",
];

/// The https form of a GitHub SSH address, such as
/// `git@github.com:owner/repo.git` or `ssh://git@github.com/owner/repo`, so a
/// machine with no SSH key can clone it with a token. None for any other
/// address.
pub fn github_https_url(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    (!path.is_empty()).then(|| format!("https://github.com/{path}"))
}

/// What a session's changes are counted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangesBase {
    /// The fork point with the main branch.
    ForkPoint,
    /// The empty tree, since `HEAD` shares no commit with a main branch or
    /// there is none: every commit of `HEAD` is the branch's.
    WholeHistory,
    /// Nothing: the repository has no commits, so only uncommitted files
    /// count.
    NoCommits,
}

/// A session's working copy against the main branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionChanges {
    /// The checked-out branch. None when `HEAD` is detached.
    pub branch: Option<String>,
    /// The main branch's ref, such as `origin/main`.
    pub main_ref: Option<String>,
    /// What the counts, files and commits are counted from.
    pub base: ChangesBase,
    /// Lines added and removed in every file.
    pub added: u32,
    pub removed: u32,
    /// Each changed file against the fork point, committed or not, at most
    /// `MAX_CHANGED_FILES`; `added` and `removed` count these files only.
    pub files: Vec<ChangedFile>,
    /// Commits since the fork point, newest first.
    pub commits: Vec<CommitInfo>,
    /// Whether the working copy has an `origin`. Without one, no commit is
    /// counted as not pushed.
    pub has_origin: bool,
    /// Commits no branch on `origin` holds.
    pub not_pushed: u32,
    /// Files with changes that are not committed, counted up to
    /// `MAX_DIRTY_FILES`.
    pub uncommitted: u32,
    /// Whether Push can run: the working copy has an `origin` and a branch.
    pub can_push: bool,
    /// When the control plane started the read of the working copy these
    /// changes come from, in milliseconds since the unix epoch. The control
    /// plane answers from its last read until an agent changes the working
    /// copy, so changes made outside the agents show only after a refresh.
    pub read_at_ms: u64,
}

impl SessionChanges {
    pub fn from_git_state(state: &GitState, read_at_ms: u64) -> Self {
        let has_origin = state.origin.is_some();
        let not_pushed = if has_origin {
            state.commits.iter().filter(|c| !c.pushed).count() as u32
        } else {
            0
        };
        let base = match (&state.head, &state.fork) {
            (None, _) => ChangesBase::NoCommits,
            (Some(_), Some(_)) => ChangesBase::ForkPoint,
            (Some(_), None) => ChangesBase::WholeHistory,
        };
        Self {
            base,
            has_origin,
            can_push: state.origin.is_some() && state.branch.is_some(),
            added: state.files.iter().map(|file| file.added).sum(),
            removed: state.files.iter().map(|file| file.removed).sum(),
            uncommitted: state.dirty.len() as u32,
            not_pushed,
            branch: state.branch.clone(),
            main_ref: state.main_ref.clone(),
            files: state.files.clone(),
            commits: state.commits.clone(),
            read_at_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Draft,
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Running,
    Passed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
}

/// One check run on the pull request's head commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
}

/// A branch's newest pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PrState,
    /// The head commit's checks, read for an open or draft pull request.
    pub checks: Vec<Check>,
    /// All checks together: a failure wins, then a check still running. None
    /// when there are no checks.
    pub checks_state: Option<CheckState>,
    /// None when nobody has approved or asked for changes.
    pub review: Option<ReviewState>,
}

/// Why a branch's pull request cannot be read or opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrUnavailable {
    /// The `GITHUB_TOKEN` secret is not stored.
    NoToken,
    /// The working copy has no `origin`.
    NoOrigin,
    /// The working copy's `origin` is not a GitHub repository.
    NotGithub,
    /// `HEAD` is detached, so there is no branch to read.
    NoBranch,
}

/// The answer of `GET /api/v1/teams/{team}/sessions/{id}/pull-request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BranchPullRequest {
    /// Why nothing can be read. None when GitHub was asked.
    pub unavailable: Option<PrUnavailable>,
    /// The branch's newest pull request. None when it has none.
    pub pull_request: Option<PullRequest>,
    /// Whether `POST /api/v1/teams/{team}/sessions/{id}/pull-request` can open one: GitHub
    /// was asked, the branch is on `origin`, and it has no open or draft
    /// pull request.
    pub can_open: bool,
}

impl BranchPullRequest {
    pub fn unavailable(reason: PrUnavailable) -> Self {
        Self {
            unavailable: Some(reason),
            pull_request: None,
            can_open: false,
        }
    }

    pub fn read(pull_request: Option<PullRequest>, branch_on_origin: bool) -> Self {
        let can_open = branch_on_origin
            && !pull_request
                .as_ref()
                .is_some_and(|pr| matches!(pr.state, PrState::Open | PrState::Draft));
        Self {
            unavailable: None,
            pull_request,
            can_open,
        }
    }
}

/// The body of `POST /api/v1/teams/{team}/sessions/{id}/pull-request`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenPullRequestRequest {
    pub title: String,
    pub body: String,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for OpenPullRequestRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenPullRequestRequest")
            .field("title_len", &self.title.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// The answer of `POST /api/v1/teams/{team}/sessions/{id}/push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PushResult {
    /// What `git push` printed, with every secret value replaced.
    pub output: String,
}

/// The query of `GET /api/v1/teams/{team}/sessions/{id}/changes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangesQuery {
    /// Read the working copy now, or wait for the read already running,
    /// instead of answering from the last read.
    #[serde(default)]
    pub refresh: bool,
    /// The clone to read, by id. A conversation with one clone needs none.
    #[serde(default)]
    pub clone: Option<String>,
}

/// The query of the Edits routes that take nothing else: the clone they act
/// on, by id. A conversation with one clone needs none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CloneQuery {
    #[serde(default)]
    pub clone: Option<String>,
}

/// The query of `GET /api/v1/teams/{team}/sessions/{id}/changes/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiffQuery {
    /// The file, relative to the top of the clone.
    pub path: String,
    /// The clone, by id. A conversation with one clone needs none.
    #[serde(default)]
    pub clone: Option<String>,
}

/// The body of `POST /api/v1/teams/{team}/sessions/{id}/changes/messages`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EditMessageRequest {
    /// The file the message is about.
    pub path: String,
    pub content: String,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for EditMessageRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditMessageRequest")
            .field("path", &self.path)
            .field("content_len", &self.content.len())
            .finish()
    }
}

/// The text the tree's root receives when the reader writes about the edit
/// to `path`.
pub fn edit_message(path: &str, content: &str) -> String {
    format!("About the edit to {path}: {content}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_github_ssh_address_has_an_https_form_and_no_other_address_does() {
        for (url, https) in [
            ("git@github.com:o/r.git", Some("https://github.com/o/r.git")),
            ("ssh://git@github.com/o/r", Some("https://github.com/o/r")),
            ("https://github.com/o/r.git", None),
            ("git@gitlab.com:o/r.git", None),
            ("git@github.com:", None),
        ] {
            assert_eq!(github_https_url(url).as_deref(), https, "{url}");
        }
    }
    use crate::crew::FileOp;

    fn commit(sha: &str, pushed: bool) -> CommitInfo {
        CommitInfo {
            sha: sha.into(),
            subject: format!("commit {sha}"),
            author: "Ann".into(),
            time_secs: 1,
            pushed,
        }
    }

    fn file(path: &str, added: u32, removed: u32, uncommitted: bool) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            op: FileOp::Edited,
            added,
            removed,
            uncommitted,
        }
    }

    fn git_state() -> GitState {
        GitState {
            root: "/work".into(),
            common_dir: "/work/.git".into(),
            origin: Some("git@github.com:o/r.git".into()),
            main_ref: Some("origin/main".into()),
            main: Vec::new(),
            branch: Some("fix/heartbeat".into()),
            branch_on_origin: true,
            head: Some("c3".into()),
            fork: Some("c0".into()),
            ahead: 3,
            behind: 0,
            commits: vec![commit("c3", false), commit("c2", true), commit("c1", true)],
            files: vec![
                file("node/health.rs", 88, 31, false),
                file("tests/drops.rs", 31, 0, true),
            ],
            dirty: vec![crate::git_state::DirtyFile {
                path: "tests/drops.rs".into(),
                op: FileOp::Created,
                added: 31,
                removed: 0,
            }],
            remote_branches: Vec::new(),
        }
    }

    #[test]
    fn changes_list_the_commits_and_files_with_their_totals() {
        let changes = SessionChanges::from_git_state(&git_state(), 0);
        assert_eq!(changes.branch.as_deref(), Some("fix/heartbeat"));
        assert_eq!((changes.added, changes.removed), (119, 31));
        assert_eq!(
            changes
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["node/health.rs", "tests/drops.rs"]
        );
        assert_eq!(changes.commits.len(), 3);
        assert_eq!((changes.not_pushed, changes.uncommitted), (1, 1));
        assert!(changes.can_push);
    }

    #[test]
    fn a_copy_with_no_origin_or_no_branch_cannot_push() {
        let mut no_origin = git_state();
        no_origin.origin = None;
        assert!(!SessionChanges::from_git_state(&no_origin, 0).can_push);
        let mut detached = git_state();
        detached.branch = None;
        assert!(!SessionChanges::from_git_state(&detached, 0).can_push);
    }

    #[test]
    fn a_copy_with_no_origin_has_nothing_to_push() {
        let mut no_origin = git_state();
        no_origin.origin = None;
        let changes = SessionChanges::from_git_state(&no_origin, 0);
        assert_eq!(changes.not_pushed, 0);
        assert!(!changes.has_origin);
        assert!(SessionChanges::from_git_state(&git_state(), 0).has_origin);
    }

    #[test]
    fn changes_say_what_they_are_counted_from() {
        assert_eq!(
            SessionChanges::from_git_state(&git_state(), 0).base,
            ChangesBase::ForkPoint
        );
        let mut no_fork = git_state();
        no_fork.fork = None;
        assert_eq!(
            SessionChanges::from_git_state(&no_fork, 0).base,
            ChangesBase::WholeHistory
        );
        let mut no_commits = git_state();
        no_commits.fork = None;
        no_commits.head = None;
        assert_eq!(
            SessionChanges::from_git_state(&no_commits, 0).base,
            ChangesBase::NoCommits
        );
    }

    #[test]
    fn a_pull_request_can_be_opened_unless_one_is_open() {
        let pr = |state| PullRequest {
            number: 1,
            title: "t".into(),
            url: "u".into(),
            state,
            checks: Vec::new(),
            checks_state: None,
            review: None,
        };
        assert!(BranchPullRequest::read(None, true).can_open);
        assert!(
            !BranchPullRequest::read(None, false).can_open,
            "the branch is not pushed"
        );
        assert!(BranchPullRequest::read(Some(pr(PrState::Merged)), true).can_open);
        assert!(BranchPullRequest::read(Some(pr(PrState::Closed)), true).can_open);
        assert!(!BranchPullRequest::read(Some(pr(PrState::Open)), true).can_open);
        assert!(!BranchPullRequest::read(Some(pr(PrState::Draft)), true).can_open);
        assert!(!BranchPullRequest::unavailable(PrUnavailable::NoToken).can_open);
    }
}
