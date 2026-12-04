//! What a node reads from one session's git working copy: its state through
//! the executor's `git_state` call, and one file's diff through `git_diff`.

use std::path::Component;
use std::path::Path;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::crew::FileOp;

/// The newest commits of the main branch a node reads, first parent only.
pub const MAX_MAIN_COMMITS: usize = 12;
/// The newest commits since the fork point a node reads for one branch.
pub const MAX_LANE_COMMITS: usize = 30;
/// The files a branch changed since its fork point that a node reports.
pub const MAX_CHANGED_FILES: usize = 500;
/// The files with uncommitted changes a node reports.
pub const MAX_DIRTY_FILES: usize = 200;
/// The remote-tracking branches a node lists.
pub const MAX_REMOTE_BRANCHES: usize = 200;

/// One commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitInfo {
    pub sha: String,
    pub subject: String,
    pub author: String,
    pub time_secs: i64,
    /// Whether a branch on `origin` already holds the commit. Always false for
    /// the main branch's commits, which are read from `origin` itself.
    #[serde(default)]
    pub pushed: bool,
}

/// A file with changes that are not committed, and its line counts against
/// `HEAD`. An untracked file counts every line as added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DirtyFile {
    pub path: String,
    pub op: FileOp,
    pub added: u32,
    pub removed: u32,
}

/// A file the branch changed since its fork point, committed or not, with its
/// line counts against the fork point. Without a fork point, as when there is
/// no main branch, the counts are against the empty tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangedFile {
    /// Relative to the top of the working copy.
    pub path: String,
    pub op: FileOp,
    pub added: u32,
    pub removed: u32,
    /// Whether the file also has changes that are not committed.
    pub uncommitted: bool,
}

/// What a node reads from one session's working copy. The executor's
/// `git_state` call answers it; a directory that is not a git working copy
/// answers `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitState {
    /// The top of the working copy, which may be above the session's directory.
    pub root: String,
    /// The repository's shared git directory. Two working copies with the same
    /// common directory are worktrees of one repository.
    pub common_dir: String,
    /// `remote.origin.url`, as configured.
    pub origin: Option<String>,
    /// The ref the main branch is read from, such as `origin/main`, or a local
    /// `main` when the repository has no `origin`.
    pub main_ref: Option<String>,
    /// The main branch's newest commits, newest first.
    pub main: Vec<CommitInfo>,
    /// The checked-out branch. None when `HEAD` is detached.
    pub branch: Option<String>,
    /// Whether `origin` has a branch of the checked-out branch's name.
    #[serde(default)]
    pub branch_on_origin: bool,
    /// None in a repository with no commits.
    pub head: Option<String>,
    /// The merge base of `HEAD` and the main branch. None when there is no
    /// main branch or no common commit, and then every commit of `HEAD` is
    /// the branch's.
    pub fork: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    /// Commits since the fork point, or every commit of `HEAD` without one,
    /// newest first.
    pub commits: Vec<CommitInfo>,
    /// Files changed since the fork point, or since the empty tree without
    /// one, committed or not, at most
    /// `MAX_CHANGED_FILES`.
    pub files: Vec<ChangedFile>,
    /// At most `MAX_DIRTY_FILES`.
    pub dirty: Vec<DirtyFile>,
    /// Branch names on `origin`, without the remote prefix.
    pub remote_branches: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    /// A hunk header, such as `@@ -40,7 +40,17 @@ fn heartbeat_loop`.
    Hunk,
    Context,
    Added,
    Removed,
}

/// One line of a file's unified diff, with its line numbers in the old and
/// the new file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDiffLine {
    pub kind: DiffLineKind,
    /// None for an added line and a hunk header.
    pub old_line: Option<u32>,
    /// None for a removed line and a hunk header.
    pub new_line: Option<u32>,
    /// The line without its `+`, `-` or space marker.
    pub text: String,
    /// Whether the line is added or removed in the working tree, not in a
    /// commit. Every line of an untracked file is.
    #[serde(default)]
    pub uncommitted: bool,
}

/// One file's diff from the fork point, or from the empty tree when there is
/// none, to the working tree, so committed and uncommitted changes
/// show together. The executor's `git_diff` call answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDiff {
    pub path: String,
    pub lines: Vec<FileDiffLine>,
    /// Whether the diff has more lines than `lines` holds.
    pub truncated: bool,
    /// Whether git reports the file as binary, which has no lines to show.
    pub binary: bool,
}

/// Whether `path` names a file inside a working copy: relative, with no
/// `..` part, and naming something below the top, so a read of it cannot
/// leave the working copy or name the copy itself.
pub fn working_copy_path_is_valid(path: &str) -> bool {
    let mut parts = Path::new(path).components();
    parts
        .clone()
        .any(|part| matches!(part, Component::Normal(_)))
        && parts.all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_working_copy_path_stays_inside_the_copy() {
        for path in ["src/a.rs", "a.rs", "./a.rs", "dir with space/b.txt"] {
            assert!(working_copy_path_is_valid(path), "{path}");
        }
        for path in [
            "",
            ".",
            "./.",
            "/etc/passwd",
            "../a.rs",
            "src/../../a.rs",
            "src/..",
        ] {
            assert!(!working_copy_path_is_valid(path), "{path}");
        }
    }
}
