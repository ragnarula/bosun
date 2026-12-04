//! Reads a working copy's git state: the branch, its
//! commits since the main branch, what is not committed, and the main
//! branch's newest commits; and one file's diff against the fork point.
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
            let commits = match &fork {
                Some(fork) => {
                    log(
                        &root,
                        &[&format!("-{MAX_LANE_COMMITS}"), &format!("{fork}..HEAD")],
                    )
                    .await?
                }
                None => Vec::new(),
            };
            (fork, ahead, behind, commits)
        }
        _ => (None, 0, 0, Vec::new()),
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
    let base = fork.as_deref().or(head.as_deref());
    let files = changed_files(&root, base, &dirty).await?;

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
/// to, against the fork point with the main branch, uncommitted changes
/// included, at most `max_lines` lines. Without a fork point the diff is
/// against `HEAD`, and an untracked file is all added. None when `dir` is not
/// in a git working copy.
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

    let diff_args = ["diff", "--no-color", "--no-ext-diff", "--no-renames"];
    let mut args: Vec<&str> = diff_args.to_vec();
    match fork.as_deref().or(head.as_deref()) {
        Some(base) if !untracked => args.extend([base, "--", path]),
        _ => args.extend(["--no-index", "--", "/dev/null", path]),
    }

    let mut child = tokio::process::Command::new("git")
        .args(&args)
        .current_dir(&root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to run git diff in {}", root.display()))?;
    let stdout = child.stdout.take().context("git diff has no stdout")?;
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut diff = DiffReader::new(path, max_lines);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .context("failed to read git diff")?;
        if read == 0 || !diff.push(&String::from_utf8_lossy(&line)) {
            break;
        }
    }
    let diff = diff.finish();
    if diff.truncated {
        let _ = child.kill().await;
    } else {
        let _ = child.wait().await;
    }
    Ok(Some(diff))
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
            }
        } else if let Some(text) = raw.strip_prefix('-') {
            self.old_line += 1;
            FileDiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(self.old_line - 1),
                new_line: None,
                text: text.to_string(),
            }
        } else if let Some(text) = raw.strip_prefix(' ') {
            self.old_line += 1;
            self.new_line += 1;
            FileDiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(self.old_line - 1),
                new_line: Some(self.new_line - 1),
                text: text.to_string(),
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
    let mut ranges = header.split_whitespace();
    let old = ranges.next()?.strip_prefix('-')?;
    let new = ranges.next()?.strip_prefix('+')?;
    let start = |range: &str| range.split(',').next()?.parse().ok();
    Some((start(old)?, start(new)?))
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
}
