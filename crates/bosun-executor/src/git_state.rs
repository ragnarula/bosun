//! Reads a working copy's git state: the branch, its
//! commits since the main branch, what is not committed, and the main
//! branch's newest commits; and one file's diff from the fork point to the
//! working tree. Without a fork point, as in a repository with no main
//! branch, the whole history of `HEAD` is the branch's work.
//! Every command is a read, and every argument is passed to git separately,
//! never through a shell.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use bosun_common::crew::FileOp;
use bosun_common::crew::MAX_DIFF_LINE_CHARS;
use bosun_common::crew::clip;
use bosun_common::git_state::ChangedFile;
use bosun_common::git_state::CommitInfo;
use bosun_common::git_state::DiffLineKind;
use bosun_common::git_state::DirtyFile;
use bosun_common::git_state::FileDiff;
use bosun_common::git_state::FileDiffLine;
use bosun_common::git_state::GitState;
use bosun_common::git_state::MAX_CHANGED_FILES;
use bosun_common::git_state::MAX_DIRTY_FILES;
use bosun_common::git_state::MAX_LANE_COMMITS;
use bosun_common::git_state::MAX_MAIN_COMMITS;
use bosun_common::git_state::MAX_REMOTE_BRANCHES;
use bosun_common::git_state::working_copy_path_is_valid;
use tokio::io::AsyncBufReadExt;

use crate::tools::ToolError;

/// An untracked file larger than this is reported with no line count, so one
/// large build output does not cost a read of the whole file.
const MAX_COUNTED_FILE_BYTES: u64 = 1 << 20;

/// `git log` fields, separated by the unit separator, which no subject holds.
const LOG_FORMAT: &str = "--format=%H%x1f%s%x1f%an%x1f%ct";

/// The state of the working copy `dir` belongs to. None when `dir` is not in a
/// git working copy.
pub async fn read_git_state(dir: &Path) -> Result<Option<GitState>, ToolError> {
    let Some(top) = git(dir, &["rev-parse", "--show-toplevel", "--git-common-dir"]).await? else {
        return Ok(None);
    };
    let mut lines = top.lines();
    let (Some(root), Some(common)) = (lines.next(), lines.next()) else {
        return Ok(None);
    };
    let root = PathBuf::from(root);
    // A relative common directory is relative to the directory git ran in.
    let common_dir = dir.join(common);
    let common_dir = common_dir.canonicalize().unwrap_or(common_dir);

    let origin = git(&root, &["config", "--get", "remote.origin.url"])
        .await?
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty());
    let main_ref = main_ref(&root, origin.is_some()).await?;
    let main = match &main_ref {
        Some(main_ref) => log(
            &root,
            &["--first-parent", &format!("-{MAX_MAIN_COMMITS}"), main_ref],
        )
        .await?
        .into_iter()
        .map(|commit| CommitInfo {
            pushed: false,
            ..commit
        })
        .collect(),
        None => Vec::new(),
    };

    let status = git(
        &root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
        ],
    )
    .await?
    .unwrap_or_default();
    let status = parse_status(&status);
    let numstat = git(&root, &["diff", "HEAD", "--numstat", "-z"])
        .await?
        .map(|out| parse_numstat(&out))
        .unwrap_or_default();
    let mut dirty = Vec::new();
    for (path, op) in status.files.iter().take(MAX_DIRTY_FILES) {
        let (added, removed) = match numstat.get(path) {
            Some(counts) => *counts,
            None if *op == FileOp::Created => (count_lines(&root.join(path)).await, 0),
            None => (0, 0),
        };
        dirty.push(DirtyFile {
            path: path.clone(),
            op: *op,
            added,
            removed,
        });
    }

    let head = status.head.clone();
    let (fork, ahead, behind, commits) = match (&head, &main_ref) {
        (Some(_), Some(main_ref)) => {
            let fork = git(&root, &["merge-base", "HEAD", main_ref])
                .await?
                .map(|sha| sha.trim().to_string());
            let (behind, ahead) = git(
                &root,
                &[
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("{main_ref}...HEAD"),
                ],
            )
            .await?
            .map(|out| parse_counts(&out))
            .unwrap_or((0, 0));
            let range = match &fork {
                Some(fork) => format!("{fork}..HEAD"),
                None => "HEAD".to_string(),
            };
            let commits = log(&root, &[&format!("-{MAX_LANE_COMMITS}"), &range]).await?;
            (fork, ahead, behind, commits)
        }
        (Some(_), None) => {
            let ahead = git(&root, &["rev-list", "--count", "HEAD"])
                .await?
                .and_then(|out| out.trim().parse().ok())
                .unwrap_or(0);
            let commits = log(&root, &[&format!("-{MAX_LANE_COMMITS}"), "HEAD"]).await?;
            (None, ahead, 0, commits)
        }
        (None, _) => (None, 0, 0, Vec::new()),
    };
    let commits = if origin.is_some() && !commits.is_empty() {
        let unpushed: HashSet<String> = git(
            &root,
            &[
                "rev-list",
                &format!("--max-count={}", MAX_LANE_COMMITS + 1),
                "HEAD",
                "--not",
                "--remotes=origin",
            ],
        )
        .await?
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default();
        commits
            .into_iter()
            .map(|commit| CommitInfo {
                pushed: !unpushed.contains(&commit.sha),
                ..commit
            })
            .collect()
    } else {
        commits
    };
    let base = diff_base(&root, head.as_deref(), fork.clone()).await?;
    let files = changed_files(&root, base.as_deref(), &dirty).await?;

    let remote_branches = if origin.is_some() {
        git(
            &root,
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=3)",
                &format!("--count={MAX_REMOTE_BRANCHES}"),
                "refs/remotes/origin",
            ],
        )
        .await?
        .map(|out| {
            out.lines()
                .filter(|name| !name.is_empty() && *name != "HEAD")
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    let branch_on_origin = match (&origin, &status.branch) {
        (Some(_), Some(branch)) => git(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .await?
        .is_some(),
        _ => false,
    };

    Ok(Some(GitState {
        root: root.to_string_lossy().into_owned(),
        common_dir: common_dir.to_string_lossy().into_owned(),
        origin,
        main_ref,
        main,
        branch: status.branch,
        branch_on_origin,
        head,
        fork,
        ahead,
        behind,
        commits,
        files,
        dirty,
        remote_branches,
    }))
}

/// The diff of `path`, relative to the top of the working copy `dir` belongs
/// to, from the fork point with the main branch to the working tree, at most
/// `max_lines` lines, with each line that is not committed marked. Without a
/// fork point the diff is from the empty tree, and an untracked file is all
/// added. None when `dir` is not in a git working copy.
pub async fn read_file_diff(
    dir: &Path,
    path: &str,
    max_lines: usize,
) -> Result<Option<FileDiff>, ToolError> {
    if !working_copy_path_is_valid(path) {
        return Err(ToolError::PathOutsideRoot {
            path: path.to_string(),
        });
    }
    let Some(top) = git(dir, &["rev-parse", "--show-toplevel"]).await? else {
        return Ok(None);
    };
    let root = PathBuf::from(top.trim());
    let head = git(&root, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .await?
        .map(|sha| sha.trim().to_string());
    let has_origin = git(&root, &["config", "--get", "remote.origin.url"])
        .await?
        .is_some();
    let fork = match (&head, main_ref(&root, has_origin).await?) {
        (Some(_), Some(main_ref)) => git(&root, &["merge-base", "HEAD", &main_ref])
            .await?
            .map(|sha| sha.trim().to_string()),
        _ => None,
    };
    let base = diff_base(&root, head.as_deref(), fork).await?;
    // `git diff` reads the file in the working tree, so a path through a link
    // that leaves the working copy is refused before it runs. A deleted file
    // has nothing to follow.
    let target = root.join(path);
    if target.exists() {
        let resolved = crate::tools::resolve_path(&root, path)?;
        if resolved.is_dir() {
            return Err(ToolError::NotAFile {
                path: path.to_string(),
            });
        }
    }
    let untracked = git(
        &root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            path,
        ],
    )
    .await?
    .is_some_and(|out| !out.is_empty());

    let diff = match (&base, &head) {
        (Some(base), Some(head)) if !untracked => {
            let diff = read_diff(&root, &[base, "--", path], path, max_lines).await?;
            if diff.lines.is_empty() && !diff.binary {
                // The working tree undoes the branch's change to the file, as
                // when it deletes a file the branch added, so the net diff is
                // empty; the change from `HEAD` is what is left to show.
                let mut diff = read_diff(&root, &[head, "--", path], path, max_lines).await?;
                mark_all_uncommitted(&mut diff);
                diff
            } else {
                let mut diff = diff;
                mark_uncommitted(&root, base, head, path, &mut diff).await?;
                diff
            }
        }
        _ => {
            let mut diff = read_diff(
                &root,
                &["--no-index", "--", "/dev/null", path],
                path,
                max_lines,
            )
            .await?;
            mark_all_uncommitted(&mut diff);
            diff
        }
    };
    Ok(Some(diff))
}

/// `git diff` with `args` for `path`, at most `max_lines` lines.
async fn read_diff(
    root: &Path,
    args: &[&str],
    path: &str,
    max_lines: usize,
) -> Result<FileDiff, ToolError> {
    let mut full = vec!["diff", "--no-color", "--no-ext-diff", "--no-renames"];
    full.extend_from_slice(args);
    let mut diff = DiffReader::new(path, max_lines);
    read_lines(root, &full, |line| diff.push(line)).await?;
    Ok(diff.finish())
}

fn mark_all_uncommitted(diff: &mut FileDiff) {
    for line in &mut diff.lines {
        line.uncommitted = line.kind != DiffLineKind::Hunk;
    }
}

/// Runs git in `root` and hands each line of its output to `take` until
/// `take` answers false, then stops git, so a long output is never held
/// whole.
async fn read_lines(
    root: &Path,
    args: &[&str],
    mut take: impl FnMut(&str) -> bool,
) -> Result<(), ToolError> {
    let mut child = tokio::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to run git in {}", root.display()))?;
    let stdout = child.stdout.take().context("git has no stdout")?;
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut line = Vec::new();
    let stopped = loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .context("failed to read git's output")?;
        if read == 0 {
            break false;
        }
        if !take(&String::from_utf8_lossy(&line)) {
            break true;
        }
    };
    if stopped {
        let _ = child.kill().await;
    } else {
        let _ = child.wait().await;
    }
    Ok(())
}

/// The tree a branch's changes are counted from: the fork point, or the empty
/// tree when `HEAD` has no fork point, so every commit counts. None in a
/// repository with no commits.
async fn diff_base(
    root: &Path,
    head: Option<&str>,
    fork: Option<String>,
) -> Result<Option<String>, ToolError> {
    if head.is_none() {
        return Ok(None);
    }
    if fork.is_some() {
        return Ok(fork);
    }
    // Asked of git, since the empty tree's name depends on the hash the
    // repository uses.
    Ok(git(root, &["hash-object", "-t", "tree", "/dev/null"])
        .await?
        .map(|sha| sha.trim().to_string()))
}

/// Marks each added or removed line of `diff`, a diff from `base` to the
/// working tree, that differs between `head` and the working tree. A removed
/// line is found in `head` through the diff from `base` to `head`. Where a
/// file repeats identical lines, git may align the three diffs differently,
/// so a mark can land on another of the identical lines; the marks are for
/// display only.
async fn mark_uncommitted(
    root: &Path,
    base: &str,
    head: &str,
    path: &str,
    diff: &mut FileDiff,
) -> Result<(), ToolError> {
    let last_removed = diff
        .lines
        .iter()
        .filter(|line| line.kind == DiffLineKind::Removed)
        .filter_map(|line| line.old_line)
        .max()
        .unwrap_or(0);
    let last_added = diff
        .lines
        .iter()
        .filter(|line| line.kind == DiffLineKind::Added)
        .filter_map(|line| line.new_line)
        .max()
        .unwrap_or(0);
    let committed = if base == head || last_removed == 0 {
        Vec::new()
    } else {
        hunks(root, &[base, head, "--", path], last_removed, 0).await?
    };
    let head_lines: Vec<Option<u32>> = diff
        .lines
        .iter()
        .map(|line| match (line.kind, line.old_line) {
            (DiffLineKind::Removed, Some(old_line)) => head_line(&committed, old_line),
            _ => None,
        })
        .collect();
    let last_head = head_lines.iter().flatten().copied().max().unwrap_or(0);
    let uncommitted = hunks(root, &[head, "--", path], last_head, last_added).await?;
    for (line, head_line) in diff.lines.iter_mut().zip(head_lines) {
        line.uncommitted = match (line.kind, line.new_line, head_line) {
            (DiffLineKind::Added, Some(new_line), _) => {
                uncommitted.iter().any(|hunk| hunk.adds(new_line))
            }
            (DiffLineKind::Removed, _, Some(head_line)) => {
                uncommitted.iter().any(|hunk| hunk.removes(head_line))
            }
            _ => false,
        };
    }
    Ok(())
}

/// The line ranges of one hunk of a diff with no context lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hunk {
    old_start: u32,
    old_count: u32,
    new_start: u32,
    new_count: u32,
}

impl Hunk {
    fn adds(&self, new_line: u32) -> bool {
        (self.new_start..self.new_start + self.new_count).contains(&new_line)
    }

    fn removes(&self, old_line: u32) -> bool {
        (self.old_start..self.old_start + self.old_count).contains(&old_line)
    }

    /// Whether the hunk ends before old line `old_line`. A hunk that removes
    /// nothing adds its lines after its `old_start`.
    fn before(&self, old_line: u32) -> bool {
        if self.old_count == 0 {
            self.old_start < old_line
        } else {
            self.old_start + self.old_count <= old_line
        }
    }
}

/// The hunks of `git diff -U0` with `args`, read until one starts after old
/// line `last_old` and new line `last_new`. Hunks come in order, so none
/// after that one touches a line up to those.
async fn hunks(
    root: &Path,
    args: &[&str],
    last_old: u32,
    last_new: u32,
) -> Result<Vec<Hunk>, ToolError> {
    let mut full = vec!["diff", "--no-color", "--no-ext-diff", "--no-renames", "-U0"];
    full.extend_from_slice(args);
    let mut hunks = Vec::new();
    read_lines(root, &full, |line| {
        let Some(hunk) = line.strip_prefix("@@").and_then(parse_hunk) else {
            return true;
        };
        if hunk.old_start > last_old && hunk.new_start > last_new {
            return false;
        }
        hunks.push(hunk);
        true
    })
    .await?;
    Ok(hunks)
}

/// Where old line `old_line` is in the new file of the diff `hunks`. None when
/// a hunk removes it.
fn head_line(hunks: &[Hunk], old_line: u32) -> Option<u32> {
    if hunks.iter().any(|hunk| hunk.removes(old_line)) {
        return None;
    }
    let shift: i64 = hunks
        .iter()
        .filter(|hunk| hunk.before(old_line))
        .map(|hunk| i64::from(hunk.new_count) - i64::from(hunk.old_count))
        .sum();
    u32::try_from(i64::from(old_line) + shift).ok()
}

/// Reads `git diff` output one line at a time into a [`FileDiff`], keeping
/// the line numbers each hunk header starts.
struct DiffReader {
    diff: FileDiff,
    max_lines: usize,
    old_line: u32,
    new_line: u32,
    in_hunk: bool,
}

impl DiffReader {
    fn new(path: &str, max_lines: usize) -> Self {
        Self {
            diff: FileDiff {
                path: path.to_string(),
                lines: Vec::new(),
                truncated: false,
                binary: false,
            },
            max_lines,
            old_line: 0,
            new_line: 0,
            in_hunk: false,
        }
    }

    /// Takes one line. False once the diff is full and reading can stop.
    fn push(&mut self, raw: &str) -> bool {
        let raw = raw.strip_suffix('\n').unwrap_or(raw);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let line = if let Some(header) = raw.strip_prefix("@@") {
            let Some((old_line, new_line)) = parse_hunk_header(header) else {
                return true;
            };
            self.old_line = old_line;
            self.new_line = new_line;
            self.in_hunk = true;
            FileDiffLine {
                kind: DiffLineKind::Hunk,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
                uncommitted: false,
            }
        } else if !self.in_hunk {
            if raw.starts_with("Binary files ") {
                self.diff.binary = true;
            }
            return true;
        } else if let Some(text) = raw.strip_prefix('+') {
            self.new_line += 1;
            FileDiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(self.new_line - 1),
                text: text.to_string(),
                uncommitted: false,
            }
        } else if let Some(text) = raw.strip_prefix('-') {
            self.old_line += 1;
            FileDiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(self.old_line - 1),
                new_line: None,
                text: text.to_string(),
                uncommitted: false,
            }
        } else if let Some(text) = raw.strip_prefix(' ') {
            self.old_line += 1;
            self.new_line += 1;
            FileDiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(self.old_line - 1),
                new_line: Some(self.new_line - 1),
                text: text.to_string(),
                uncommitted: false,
            }
        } else {
            // `\ No newline at end of file`, or the next file's header.
            return true;
        };
        if self.diff.lines.len() == self.max_lines {
            self.diff.truncated = true;
            return false;
        }
        self.diff.lines.push(FileDiffLine {
            text: clip(&line.text, MAX_DIFF_LINE_CHARS),
            ..line
        });
        true
    }

    fn finish(self) -> FileDiff {
        self.diff
    }
}

/// The first old and new line numbers of a hunk header after its `@@`:
/// ` -40,7 +40,17 @@ fn heartbeat_loop`.
fn parse_hunk_header(header: &str) -> Option<(u32, u32)> {
    let hunk = parse_hunk(header)?;
    Some((hunk.old_start, hunk.new_start))
}

/// The ranges of a hunk header after its `@@`. A range with no count has one
/// line.
fn parse_hunk(header: &str) -> Option<Hunk> {
    let mut ranges = header.split_whitespace();
    let old = ranges.next()?.strip_prefix('-')?;
    let new = ranges.next()?.strip_prefix('+')?;
    let range = |range: &str| -> Option<(u32, u32)> {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        Some((start.parse().ok()?, count.parse().ok()?))
    };
    let (old_start, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some(Hunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

/// Each file that differs from `base`, in the working tree or in a commit,
/// with its line counts against `base`. Untracked files come from `dirty`.
/// With no `base`, a repository with no commits, only `dirty` counts.
async fn changed_files(
    root: &Path,
    base: Option<&str>,
    dirty: &[DirtyFile],
) -> Result<Vec<ChangedFile>, ToolError> {
    let mut files: BTreeMap<String, ChangedFile> = BTreeMap::new();
    if let Some(base) = base {
        let counts = git(root, &["diff", "--no-renames", "--numstat", "-z", base])
            .await?
            .map(|out| parse_numstat(&out))
            .unwrap_or_default();
        let ops = git(root, &["diff", "--no-renames", "--name-status", "-z", base])
            .await?
            .map(|out| parse_name_status(&out))
            .unwrap_or_default();
        for (path, op) in ops {
            let (added, removed) = counts.get(&path).copied().unwrap_or((0, 0));
            files.insert(
                path.clone(),
                ChangedFile {
                    path,
                    op,
                    added,
                    removed,
                    uncommitted: false,
                },
            );
        }
    }
    for file in dirty {
        files
            .entry(file.path.clone())
            .and_modify(|changed| changed.uncommitted = true)
            .or_insert_with(|| ChangedFile {
                path: file.path.clone(),
                op: file.op,
                added: file.added,
                removed: file.removed,
                uncommitted: true,
            });
    }
    Ok(files.into_values().take(MAX_CHANGED_FILES).collect())
}

/// The ref the main branch is read from: `origin`'s default branch, else
/// `origin/main` or `origin/master`, else a local `main` or `master`.
async fn main_ref(root: &Path, has_origin: bool) -> Result<Option<String>, ToolError> {
    if has_origin
        && let Some(name) = git(
            root,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
        .await?
    {
        return Ok(Some(name.trim().to_string()));
    }
    let candidates: &[&str] = if has_origin {
        &["origin/main", "origin/master", "main", "master"]
    } else {
        &["main", "master"]
    };
    for candidate in candidates {
        if git(root, &["rev-parse", "--verify", "--quiet", candidate])
            .await?
            .is_some()
        {
            return Ok(Some((*candidate).to_string()));
        }
    }
    Ok(None)
}

/// Runs git in `dir`. None when git exits non-zero: an unknown ref, a
/// repository with no commits, or a directory outside any repository.
async fn git(dir: &Path, args: &[&str]) -> Result<Option<String>, ToolError> {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .await
        .with_context(|| format!("failed to run git in {}", dir.display()))?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

async fn log(root: &Path, args: &[&str]) -> Result<Vec<CommitInfo>, ToolError> {
    let mut full = vec!["log", LOG_FORMAT];
    full.extend_from_slice(args);
    Ok(git(root, &full)
        .await?
        .map(|out| parse_log(&out))
        .unwrap_or_default())
}

fn parse_log(out: &str) -> Vec<CommitInfo> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            Some(CommitInfo {
                sha: fields.next()?.to_string(),
                subject: fields.next()?.to_string(),
                author: fields.next()?.to_string(),
                time_secs: fields.next()?.parse().ok()?,
                pushed: false,
            })
        })
        .collect()
}

/// `git rev-list --left-right --count A...B`: commits only in A, then only in B.
fn parse_counts(out: &str) -> (u32, u32) {
    let mut parts = out.split_whitespace().map(|part| part.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// `git diff --name-status --no-renames -z`: `status<NUL>path<NUL>` for each
/// file.
fn parse_name_status(out: &str) -> Vec<(String, FileOp)> {
    let mut files = Vec::new();
    let mut fields = out.split('\0');
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let op = match status.chars().next() {
            Some('A') => FileOp::Created,
            Some('D') => FileOp::Deleted,
            Some(_) => FileOp::Edited,
            None => continue,
        };
        files.push((path.to_string(), op));
    }
    files
}

#[derive(Debug, Default, PartialEq)]
struct Status {
    branch: Option<String>,
    head: Option<String>,
    files: Vec<(String, FileOp)>,
}

/// `git status --porcelain=v2 --branch -z`. Each record ends with a NUL; a
/// rename's record is followed by one more holding the old path.
fn parse_status(out: &str) -> Status {
    let mut status = Status::default();
    let mut records = out.split('\0');
    while let Some(record) = records.next() {
        if let Some(header) = record.strip_prefix("# ") {
            if let Some(oid) = header.strip_prefix("branch.oid ") {
                status.head = (oid != "(initial)").then(|| oid.to_string());
            } else if let Some(head) = header.strip_prefix("branch.head ") {
                status.branch = (head != "(detached)").then(|| head.to_string());
            }
            continue;
        }
        let (kind, fields) = match record.split_once(' ') {
            Some(split) => split,
            None => continue,
        };
        let (xy, path) = match kind {
            "1" => match fields.splitn(8, ' ').collect::<Vec<_>>()[..] {
                [xy, _, _, _, _, _, _, path] => (xy, path),
                _ => continue,
            },
            "2" => {
                records.next();
                match fields.splitn(9, ' ').collect::<Vec<_>>()[..] {
                    [xy, _, _, _, _, _, _, _, path] => (xy, path),
                    _ => continue,
                }
            }
            "u" => match fields.splitn(10, ' ').collect::<Vec<_>>()[..] {
                [xy, _, _, _, _, _, _, _, _, path] => (xy, path),
                _ => continue,
            },
            "?" => ("??", fields),
            _ => continue,
        };
        let op = if xy.contains('D') {
            FileOp::Deleted
        } else if xy == "??" || xy.starts_with('A') {
            FileOp::Created
        } else {
            FileOp::Edited
        };
        status.files.push((path.to_string(), op));
    }
    status
}

/// `git diff --numstat -z`: `added<TAB>removed<TAB>path<NUL>`, or for a rename
/// `added<TAB>removed<TAB><NUL>old<NUL>new<NUL>`. A binary file counts `-`,
/// read as zero.
fn parse_numstat(out: &str) -> BTreeMap<String, (u32, u32)> {
    let mut counts = BTreeMap::new();
    let mut records = out.split('\0');
    while let Some(record) = records.next() {
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            records.next();
            match records.next() {
                Some(new) => new,
                None => continue,
            }
        } else {
            path
        };
        counts.insert(
            path.to_string(),
            (added.parse().unwrap_or(0), removed.parse().unwrap_or(0)),
        );
    }
    counts
}

/// The lines in a new file: zero for a file too large to read, a binary file,
/// or one that cannot be read.
async fn count_lines(path: &Path) -> u32 {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return 0;
    };
    if !meta.is_file() || meta.len() > MAX_COUNTED_FILE_BYTES {
        return 0;
    }
    let Ok(bytes) = tokio::fs::read(path).await else {
        return 0;
    };
    if bytes.contains(&0) {
        return 0;
    }
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    let unterminated = usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
    (newlines + unterminated) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Ann")
            .env("GIT_AUTHOR_EMAIL", "ann@example.com")
            .env("GIT_COMMITTER_NAME", "Ann")
            .env("GIT_COMMITTER_EMAIL", "ann@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn commit(dir: &Path, file: &str, text: &str, subject: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        run(dir, &["add", file]);
        run(dir, &["commit", "-q", "-m", subject]);
    }

    #[test]
    fn status_reads_branch_head_and_each_kind_of_entry() {
        let out = "# branch.oid abc123\0# branch.head feature\0# branch.upstream origin/feature\0# branch.ab +1 -0\0\
1 .M N... 100644 100644 100644 aaa bbb src/a b.rs\0\
1 A. N... 000000 100644 100644 000 ccc new.rs\0\
1 .D N... 100644 100644 000000 ddd ddd gone.rs\0\
2 R. N... 100644 100644 100644 eee eee R100 moved.rs\0old.rs\0\
u UU N... 100644 100644 100644 100644 f1 f2 f3 both.rs\0\
? untracked.txt\0";
        let status = parse_status(out);
        assert_eq!(status.branch.as_deref(), Some("feature"));
        assert_eq!(status.head.as_deref(), Some("abc123"));
        assert_eq!(
            status.files,
            vec![
                ("src/a b.rs".to_string(), FileOp::Edited),
                ("new.rs".to_string(), FileOp::Created),
                ("gone.rs".to_string(), FileOp::Deleted),
                ("moved.rs".to_string(), FileOp::Edited),
                ("both.rs".to_string(), FileOp::Edited),
                ("untracked.txt".to_string(), FileOp::Created),
            ]
        );
    }

    #[test]
    fn status_of_a_detached_head_and_an_empty_repository_has_no_branch_or_head() {
        let status = parse_status("# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!(status.branch, None);
        assert_eq!(status.head, None);
    }

    #[test]
    fn numstat_reads_renames_and_binary_files() {
        let out = "3\t1\tsrc/a.rs\0-\t-\timage.png\0\
2\t0\t\0old.rs\0new.rs\0";
        let counts = parse_numstat(out);
        assert_eq!(counts.get("src/a.rs"), Some(&(3, 1)));
        assert_eq!(counts.get("image.png"), Some(&(0, 0)));
        assert_eq!(counts.get("new.rs"), Some(&(2, 0)));
        assert_eq!(counts.get("old.rs"), None);
    }

    #[tokio::test]
    async fn a_folder_outside_git_has_no_state() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_git_state(dir.path()).await.unwrap(), None);
    }

    /// A clone on a branch with one pushed and one local commit, an edit and a
    /// new file, read from a subdirectory of the working copy.
    #[tokio::test]
    async fn a_branch_reports_its_commits_fork_and_uncommitted_work() {
        let base = tempfile::tempdir().unwrap();
        let upstream = base.path().join("upstream");
        std::fs::create_dir(&upstream).unwrap();
        run(&upstream, &["init", "-q", "-b", "main"]);
        commit(&upstream, "a.txt", "one\n", "First");
        commit(&upstream, "b.txt", "two\n", "Second");

        let clone = base.path().join("clone");
        run(
            base.path(),
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        run(&clone, &["checkout", "-q", "-b", "feature"]);
        commit(&clone, "c.txt", "three\n", "Pushed work");
        run(&clone, &["push", "-q", "origin", "feature"]);
        commit(&clone, "a.txt", "one\nmore\n", "Local work");
        commit(&upstream, "d.txt", "four\n", "Third on main");
        run(&clone, &["fetch", "-q"]);
        std::fs::write(clone.join("b.txt"), "two\nthree\nfour\n").unwrap();
        std::fs::create_dir(clone.join("sub")).unwrap();
        std::fs::write(clone.join("sub/new.txt"), "x\ny").unwrap();

        let state = read_git_state(&clone.join("sub")).await.unwrap().unwrap();

        assert_eq!(PathBuf::from(&state.root), clone.canonicalize().unwrap());
        assert_eq!(state.main_ref.as_deref(), Some("origin/main"));
        assert_eq!(
            state
                .main
                .iter()
                .map(|c| c.subject.as_str())
                .collect::<Vec<_>>(),
            ["Third on main", "Second", "First"]
        );
        assert_eq!(state.branch.as_deref(), Some("feature"));
        assert!(state.branch_on_origin);
        assert_eq!(state.fork.as_deref(), Some(state.main[1].sha.as_str()));
        assert_eq!((state.ahead, state.behind), (2, 1));
        assert_eq!(
            state
                .commits
                .iter()
                .map(|c| (c.subject.as_str(), c.pushed))
                .collect::<Vec<_>>(),
            [("Local work", false), ("Pushed work", true)]
        );
        assert_eq!(
            state.dirty,
            vec![
                DirtyFile {
                    path: "b.txt".into(),
                    op: FileOp::Edited,
                    added: 2,
                    removed: 0
                },
                DirtyFile {
                    path: "sub/new.txt".into(),
                    op: FileOp::Created,
                    added: 2,
                    removed: 0
                },
            ]
        );
        let file = |path: &str, op, added, uncommitted| ChangedFile {
            path: path.into(),
            op,
            added,
            removed: 0,
            uncommitted,
        };
        assert_eq!(
            state.files,
            [
                file("a.txt", FileOp::Edited, 1, false),
                file("b.txt", FileOp::Edited, 2, true),
                file("c.txt", FileOp::Created, 1, false),
                file("sub/new.txt", FileOp::Created, 2, true),
            ]
        );
        assert_eq!(state.remote_branches, ["feature", "main"]);
    }

    /// A clone on a branch whose fork point holds `one`, with `two` committed
    /// on the branch and `three` not committed.
    fn branch_with_an_edit(base: &Path) -> PathBuf {
        let upstream = base.join("upstream");
        std::fs::create_dir(&upstream).unwrap();
        run(&upstream, &["init", "-q", "-b", "main"]);
        commit(&upstream, "a.txt", "one\n", "First");
        let clone = base.join("clone");
        run(
            base,
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        run(&clone, &["checkout", "-q", "-b", "feature"]);
        commit(&clone, "a.txt", "one\ntwo\n", "Two");
        std::fs::write(clone.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        clone
    }

    fn kinds_and_text(diff: &FileDiff) -> Vec<(DiffLineKind, Option<u32>, Option<u32>, &str)> {
        diff.lines
            .iter()
            .map(|line| (line.kind, line.old_line, line.new_line, line.text.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn a_diff_is_against_the_fork_point_with_uncommitted_changes() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());

        let diff = read_file_diff(&clone, "a.txt", 100).await.unwrap().unwrap();

        assert_eq!(
            kinds_and_text(&diff),
            [
                (DiffLineKind::Hunk, None, None, "@@ -1 +1,3 @@"),
                (DiffLineKind::Context, Some(1), Some(1), "one"),
                (DiffLineKind::Added, None, Some(2), "two"),
                (DiffLineKind::Added, None, Some(3), "three"),
            ]
        );
        assert_eq!(uncommitted_text(&diff), [(DiffLineKind::Added, "three")]);
        assert!(!diff.truncated && !diff.binary);
    }

    #[tokio::test]
    async fn an_untracked_file_is_all_added() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        std::fs::create_dir(clone.join("sub")).unwrap();
        std::fs::write(clone.join("sub/new.txt"), "x\ny\n").unwrap();

        let diff = read_file_diff(&clone.join("sub"), "sub/new.txt", 100)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            kinds_and_text(&diff)[1..],
            [
                (DiffLineKind::Added, None, Some(1), "x"),
                (DiffLineKind::Added, None, Some(2), "y"),
            ]
        );
    }

    #[tokio::test]
    async fn a_long_diff_is_cut() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        let long: String = (0..50).map(|n| format!("line {n}\n")).collect();
        std::fs::write(clone.join("a.txt"), long).unwrap();

        let diff = read_file_diff(&clone, "a.txt", 5).await.unwrap().unwrap();

        assert_eq!(diff.lines.len(), 5);
        assert!(diff.truncated);
    }

    #[tokio::test]
    async fn a_path_that_leaves_the_working_copy_is_refused() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        std::fs::write(base.path().join("outside.txt"), "secret\n").unwrap();
        std::os::unix::fs::symlink(base.path(), clone.join("link")).unwrap();

        for path in ["../outside.txt", "/etc/hosts", "", "link/outside.txt"] {
            assert!(
                matches!(
                    read_file_diff(&clone, path, 100).await,
                    Err(ToolError::PathOutsideRoot { .. })
                ),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_directory_has_no_diff() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        std::fs::create_dir(clone.join("sub")).unwrap();

        assert!(matches!(
            read_file_diff(&clone, "sub", 100).await,
            Err(ToolError::NotAFile { .. })
        ));
    }

    #[tokio::test]
    async fn a_folder_outside_git_has_no_diff() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_file_diff(dir.path(), "a.txt", 100).await.unwrap(),
            None
        );
    }

    #[test]
    fn a_binary_diff_is_marked_and_has_no_lines() {
        let mut reader = DiffReader::new("image.png", 10);
        for line in [
            "diff --git a/image.png b/image.png",
            "index 1..2 100644",
            "Binary files a/image.png and b/image.png differ",
        ] {
            assert!(reader.push(line));
        }
        let diff = reader.finish();
        assert!(diff.binary);
        assert!(diff.lines.is_empty());
    }

    /// A linked worktree shares its repository's common directory.
    #[tokio::test]
    async fn a_worktree_names_the_repository_it_belongs_to() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a.txt", "one\n", "First");
        let tree = base.path().join("tree");
        run(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                tree.to_str().unwrap(),
            ],
        );

        let main = read_git_state(&repo).await.unwrap().unwrap();
        let side = read_git_state(&tree).await.unwrap().unwrap();

        assert_eq!(main.common_dir, side.common_dir);
        assert_ne!(main.root, side.root);
        assert_eq!(side.branch.as_deref(), Some("side"));
        assert_eq!(side.main_ref.as_deref(), Some("main"));
        assert_eq!(side.origin, None);
        assert!(side.commits.iter().all(|c| !c.pushed));
    }

    /// A repository started with `git init` on a branch, with no main branch
    /// and no `origin`, as an agent leaves a new project.
    fn repository_with_no_base(base: &Path) -> PathBuf {
        let repo = base.join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "bosun/benchmark"]);
        commit(&repo, "a.txt", "one\n", "First");
        commit(&repo, "b.txt", "two\nthree\n", "Second");
        repo
    }

    #[tokio::test]
    async fn with_no_base_branch_the_whole_history_is_the_branch() {
        let base = tempfile::tempdir().unwrap();
        let repo = repository_with_no_base(base.path());
        std::fs::write(repo.join("a.txt"), "one\nmore\n").unwrap();

        let state = read_git_state(&repo).await.unwrap().unwrap();

        assert_eq!(
            (state.main_ref.as_deref(), state.fork.as_deref()),
            (None, None)
        );
        assert_eq!(state.branch.as_deref(), Some("bosun/benchmark"));
        assert_eq!(
            state
                .commits
                .iter()
                .map(|c| c.subject.as_str())
                .collect::<Vec<_>>(),
            ["Second", "First"]
        );
        assert_eq!(state.ahead, 2);
        let file = |path: &str, added, uncommitted| ChangedFile {
            path: path.into(),
            op: FileOp::Created,
            added,
            removed: 0,
            uncommitted,
        };
        assert_eq!(
            state.files,
            [file("a.txt", 2, true), file("b.txt", 2, false)]
        );
    }

    #[tokio::test]
    async fn with_no_base_branch_a_diff_is_against_the_empty_tree() {
        let base = tempfile::tempdir().unwrap();
        let repo = repository_with_no_base(base.path());

        let diff = read_file_diff(&repo, "b.txt", 100).await.unwrap().unwrap();

        assert_eq!(
            kinds_and_text(&diff),
            [
                (DiffLineKind::Hunk, None, None, "@@ -0,0 +1,2 @@"),
                (DiffLineKind::Added, None, Some(1), "two"),
                (DiffLineKind::Added, None, Some(2), "three"),
            ]
        );
        assert!(diff.lines.iter().all(|line| !line.uncommitted));
    }

    fn uncommitted_text(diff: &FileDiff) -> Vec<(DiffLineKind, &str)> {
        diff.lines
            .iter()
            .filter(|line| line.uncommitted)
            .map(|line| (line.kind, line.text.as_str()))
            .collect()
    }

    /// The fork point holds `one two three`; a commit removes `one` and adds
    /// `x`; the working tree then removes `three` and adds `y`.
    #[tokio::test]
    async fn a_diff_marks_the_lines_that_are_not_committed() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a.txt", "one\ntwo\nthree\n", "First");
        run(&repo, &["checkout", "-q", "-b", "feature"]);
        commit(&repo, "a.txt", "two\nthree\nx\n", "Second");
        std::fs::write(repo.join("a.txt"), "two\nx\ny\n").unwrap();

        let diff = read_file_diff(&repo, "a.txt", 100).await.unwrap().unwrap();

        assert_eq!(
            kinds_and_text(&diff)[1..],
            [
                (DiffLineKind::Removed, Some(1), None, "one"),
                (DiffLineKind::Context, Some(2), Some(1), "two"),
                (DiffLineKind::Removed, Some(3), None, "three"),
                (DiffLineKind::Added, None, Some(2), "x"),
                (DiffLineKind::Added, None, Some(3), "y"),
            ]
        );
        assert_eq!(
            uncommitted_text(&diff),
            [(DiffLineKind::Removed, "three"), (DiffLineKind::Added, "y")]
        );
    }

    #[tokio::test]
    async fn an_untracked_file_is_all_uncommitted() {
        let base = tempfile::tempdir().unwrap();
        let repo = repository_with_no_base(base.path());
        std::fs::write(repo.join("new.txt"), "x\ny\n").unwrap();

        let diff = read_file_diff(&repo, "new.txt", 100)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            uncommitted_text(&diff),
            [(DiffLineKind::Added, "x"), (DiffLineKind::Added, "y")]
        );
    }

    #[tokio::test]
    async fn with_no_base_branch_a_file_deleted_in_the_working_tree_shows_its_removal() {
        let base = tempfile::tempdir().unwrap();
        let repo = repository_with_no_base(base.path());
        std::fs::remove_file(repo.join("b.txt")).unwrap();

        let state = read_git_state(&repo).await.unwrap().unwrap();
        let diff = read_file_diff(&repo, "b.txt", 100).await.unwrap().unwrap();

        assert!(state.files.contains(&ChangedFile {
            path: "b.txt".into(),
            op: FileOp::Deleted,
            added: 0,
            removed: 2,
            uncommitted: true,
        }));
        assert_eq!(
            uncommitted_text(&diff),
            [
                (DiffLineKind::Removed, "two"),
                (DiffLineKind::Removed, "three")
            ]
        );
    }

    #[tokio::test]
    async fn a_file_the_branch_added_and_the_working_tree_deleted_shows_its_removal() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        commit(&clone, "g.txt", "x\ny\n", "Add g");
        std::fs::remove_file(clone.join("g.txt")).unwrap();

        let state = read_git_state(&clone).await.unwrap().unwrap();
        let diff = read_file_diff(&clone, "g.txt", 100).await.unwrap().unwrap();

        assert!(
            state
                .files
                .iter()
                .any(|file| file.path == "g.txt" && file.op == FileOp::Deleted)
        );
        assert_eq!(
            uncommitted_text(&diff),
            [(DiffLineKind::Removed, "x"), (DiffLineKind::Removed, "y")]
        );
    }

    #[tokio::test]
    async fn a_staged_change_is_not_committed() {
        let base = tempfile::tempdir().unwrap();
        let clone = branch_with_an_edit(base.path());
        run(&clone, &["add", "a.txt"]);

        let diff = read_file_diff(&clone, "a.txt", 100).await.unwrap().unwrap();

        assert_eq!(uncommitted_text(&diff), [(DiffLineKind::Added, "three")]);
    }

    #[tokio::test]
    async fn a_main_branch_with_no_common_commit_gives_the_whole_history() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a.txt", "one\n", "On main");
        run(&repo, &["checkout", "-q", "--orphan", "side"]);
        run(&repo, &["rm", "-q", "-rf", "."]);
        commit(&repo, "b.txt", "two\n", "On side");

        let state = read_git_state(&repo).await.unwrap().unwrap();

        assert_eq!(state.main_ref.as_deref(), Some("main"));
        assert_eq!(state.fork, None);
        assert_eq!(
            state
                .commits
                .iter()
                .map(|c| c.subject.as_str())
                .collect::<Vec<_>>(),
            ["On side"]
        );
        assert_eq!(
            state
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.op))
                .collect::<Vec<_>>(),
            [("b.txt", FileOp::Created)]
        );
    }

    /// Line 2 changes in a commit, lines 3 and 9 in the working tree; the
    /// diff is cut after the removal of line 3.
    #[tokio::test]
    async fn a_cut_diff_marks_the_lines_it_shows() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        let text = |changed: &[usize]| -> String {
            (1..=10)
                .map(|n| {
                    if changed.contains(&n) {
                        format!("L{n}\n")
                    } else {
                        format!("l{n}\n")
                    }
                })
                .collect()
        };
        commit(&repo, "a.txt", &text(&[]), "First");
        run(&repo, &["checkout", "-q", "-b", "feature"]);
        commit(&repo, "a.txt", &text(&[2]), "Second");
        std::fs::write(repo.join("a.txt"), text(&[2, 3, 9])).unwrap();

        let diff = read_file_diff(&repo, "a.txt", 4).await.unwrap().unwrap();

        assert!(diff.truncated);
        assert_eq!(
            kinds_and_text(&diff)[1..],
            [
                (DiffLineKind::Context, Some(1), Some(1), "l1"),
                (DiffLineKind::Removed, Some(2), None, "l2"),
                (DiffLineKind::Removed, Some(3), None, "l3"),
            ]
        );
        assert_eq!(uncommitted_text(&diff), [(DiffLineKind::Removed, "l3")]);
    }
}
