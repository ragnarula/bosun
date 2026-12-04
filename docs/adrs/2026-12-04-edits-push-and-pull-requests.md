# ADR: The Edits view reads the working copy on request and ships with the GITHUB_TOKEN secret

**Date:** 2026-12-04
**Author:** Raghav

## Context

The Edits view shows one session's changes and lets the reader ship them: push the branch and open a pull request on GitHub. The working copy lives on the node. The control plane reaches it only through the executor over the node tunnel (`call_executor` in `crates/bosun-control/src/tools.rs`), which already has the `git_state` read. The control plane talks to GitHub through `GitHubClient`, which carries the `github_token` from `serve.toml`, used for skill repositories. Secrets by name (`2026-12-04-secrets-by-name.md`) give a `shell` command a stored value as an environment variable and redact it from every result.

## Decision Drivers

- The reader sets one token for everything the Edits view does on GitHub.
- No token value reaches the model, a stored result or the push output a client sees, and no host other than GitHub receives it.
- Nothing runs when nobody looks: the project map's polling hub was removed in this sprint.
- A file's diff can be any size; the answer must stay bounded.
- Reading a working copy runs about a dozen git commands, including `git status --untracked-files=all`, which take long in a large repository. The cost must not grow with the number of views that poll it.

## Options Considered

### Which token push and GitHub use

- **Chosen: the `GITHUB_TOKEN` secret for push, for reading the pull request and for opening one.** The reader adds it once in Setup. It is the name an agent already uses for `gh` and `git push` in its own commands, so the reader and the agents share one token.
- **`github_token` from `serve.toml` for the GitHub API, the secret for push.** Rejected: the reader would set two tokens, and `github_token` is read once at boot, so a change needs a restart.
- **Fall back from the secret to `github_token`.** Rejected: two sources make it unclear which token opened a pull request, and `github_token` is scoped for reading skill repositories.

### How push runs

- **Chosen: an executor operation, `git_push`, that runs `git push -u origin HEAD` with fixed arguments.** It is not a model tool, like `git_state` and `git_diff`. Push is the reader's action, so the session's permission does not gate it: a read-only session's working copy can still be pushed. The call names `secrets: ["GITHUB_TOKEN"]`; the control plane resolves it as it does for `shell` and sends the value in `ToolOp::Call.env`, and git gets it as an environment variable. No shell of Bosun's own runs, so no command text is built from data.
- **A `shell` call with the push command.** Rejected: the executor refuses `shell` for a read-only session, which would block the reader, and the command would be text that `sh -c` parses.
- **Put the token in the remote URL.** Rejected: git prints and stores the URL, so the value would reach `.git/config` and the output.

### Which host gets the token

- **Chosen: a credential helper scoped to `https://github.com`.** With the token, git runs with `-c credential.helper=` and `-c credential.https://github.com.helper='!f() { echo username=x-access-token; echo "password=$GITHUB_TOKEN"; }; f'`. The empty helper stops a helper the node configures from answering for GitHub first. Git asks the scoped helper only for `https://github.com`, so an `origin` on another host, or an `insteadOf` rewrite to one, never receives the token. `GIT_TERMINAL_PROMPT=0` makes a missing credential fail instead of waiting for input.
- **A helper for every host.** Rejected: a rewritten or non-GitHub `origin` would receive the token.

### When push needs the secret

- **Chosen: only for an `origin` on GitHub over HTTPS.** An SSH `origin`, or one on another host, pushes with the node's own credentials, and the call names no secret.
- **Always.** Rejected: a node with SSH keys would need a token it never uses.

### When the working copy is read

- **Chosen: on request, answered from the control plane's last read until an agent changes the working copy.** `GET /api/v1/sessions/{id}/changes`, `GET .../pull-request` and `POST .../pull-request` read the working copy through `GitStateCache` (`crates/bosun-control/src/git_state_cache.rs`). It runs `git_state` only when the working copy has no value yet, when the request needs the working copy as it is now (`?refresh=true` on the changes, and push), or when a tool call may have changed the working copy and the last read started at least `MIN_READ_INTERVAL` (15 seconds) ago. `GET .../changes/diff?path=` runs the `git_diff` read on every request, since it reads one file the reader opened. `GET .../pull-request` then asks GitHub. The front end polls them only while a view that shows them is open.
- **Run `git_state` on every request.** Rejected: the header, the sidebar and Edits poll every 15 seconds for each tree they show, and each poll ran git on the node, even when nothing had changed.
- **A file watcher on the node that reports changes.** Rejected: it needs a watch per working copy on every node, with its own limits on large trees, and the agents' tool calls already say when a working copy may change.
- **A hub that reads every working copy and every pull request on a timer.** Rejected: it is the project map's design, removed for what it cost while nobody looked.

## Decision

- `GitState.files` lists each file changed since the fork point, committed or not, with line counts against the fork point and whether it has uncommitted changes. When `HEAD` has no fork point, as in a repository with no main branch, the branch's work is the whole history of `HEAD`: the commits are its log and the counts are against the empty tree. `SessionChanges.base` says which: `fork_point`, `whole_history` or `no_commits`. A repository with no `origin/HEAD`, `origin/main`, `origin/master`, `main` or `master` is read this way, so every file in its tree is listed as new; Bosun looks for no other main branch names. Without an `origin`, `not_pushed` is 0 and no commit is marked as not pushed. `SessionChanges` in `bosun_common::edits` is what the route serves: the branch, the totals, the files, the commits with pushed or not, and `can_push`.
- `GitStateCache` keeps one `GitState` per working copy, with the time its read started, keyed by `WorkingCopy`, the session's node and directory, so the sessions of one tree that share a working copy share its value. The changes route builds `SessionChanges` from it. `TunnelToolExecutor` resolves the working copy before a `shell`, `file_write` or `edit` call and marks it stale when the call ends, fails or is dropped by an interrupt; a read-only tool, an MCP tool or a tool the control plane runs marks nothing. Push reads the working copy as it is now and, after `git_push`, marks it stale and due at once, since the reader expects to see the result. A change during a read leaves the new value stale. One working copy never has two reads at once: a request that finds a read running answers the cached value at once, and waits for that read only when there is no value yet. A request that needs the working copy as it is now waits for the running read and takes it only if it started after the request arrived; otherwise it reads again after it. A failed read leaves the cached value in place and answers its error to the request that ran it. Before answering from the cache, a request checks that the session's node is up and answers `node_not_up` if not. A working copy nobody asks about for 10 minutes is dropped. `SessionChanges.read_at_ms` says when the read started, and the Edits view shows it beside a Refresh button. Edits asks with `refresh` when it opens, on Refresh and after a push, and shows that answer in the shared poll's place.
- `git_diff` takes a path relative to the top of the working copy. A path that is absolute, holds `..`, or leads out through a link fails with `path_invalid` on the control plane and `PathOutsideRoot` on the node. The diff runs from the fork point, or the empty tree without one, to the working tree, so committed and uncommitted changes show together. The node marks each added or removed line that differs between `HEAD` and the working tree as `uncommitted`, and every line of an untracked file; the view draws those lines in their own colour with a legend. When the working tree undoes the branch's whole change to a file, as when it deletes a file the branch added, the diff from the base is empty, so the diff from `HEAD` is shown instead with every line uncommitted. A limit remains: an uncommitted removal of a line the branch itself added does not show, since that line is in neither end of the diff from the base. The two `git diff -U0` runs that find the uncommitted lines are read as a stream and stop after the last line the cut diff shows. The node reads at most `MAX_DIFF_LINES` lines of `git diff` output, each cut to `MAX_DIFF_LINE_CHARS`, and stops git there.
- `git_state`, `git_diff` and `git_push` are executor operations of the control plane's own. The agent loop sends the executor only canonical tools (`is_canonical_tool` in `bosun_common::tool`) and advertised MCP tools, and answers any other name with `unknown tool`, so a model cannot call them. `tools.rs` resolves `secrets` for `git_push` only on the control plane's path (`call_executor`); a model's call resolves them for `shell` alone.
- `POST /api/v1/sessions/{id}/push` reads `git_state` as it is now, then calls `git_push`. For an `origin` on GitHub over HTTPS it fails with `github_token_missing` when the secret is not stored. It fails with `push_failed` and the output when git exits non-zero. The executor replaces the token in the output, keeps at most 16 KiB of it, and stops git after 120 seconds; the control plane replaces every stored value again. `POST /api/v1/sessions/{id}/pull-request` opens a pull request from the branch into the repository's default branch, read from GitHub. `GET` answers `unavailable` (`no_token`, `no_origin`, `not_github`, `no_branch`) rather than an error, so the view can say what to do.
- Push and opening a pull request count a use of the secret. Reading the pull request reads the value without counting a use, because the view reads it every minute.
- `can_open` is true only when `origin` has the branch (`GitState.branch_on_origin`), so Open PR is offered after a push.
- `POST /api/v1/sessions/{id}/changes/messages` with `{path, content}` sends the tree's root a message that names the file.

## Consequences

- The reader manages one token in one place, and can replace it without a restart.
- A read-only session can be pushed by the reader, though its agent cannot push.
- The repository's own git hooks run during push, with the token in their environment. A hook already runs with the node's environment and can read the working copy, so this adds no new exposure.
- An `origin` on GitHub Enterprise or another host gets no token and pushes with the node's credentials.
- A working copy that no agent changes is read once, however many views poll it. One that agents keep changing is read at most once each 15 seconds while a view polls it. Each open Edits view reads GitHub every minute.
- A change the reader or a program makes on the machine, outside the agents, shows only when Edits opens, on Refresh, or after the next agent change. So does a change by an agent in another directory of the same repository, such as another worktree.
- The values live in the control plane's memory, at most `MAX_CHANGED_FILES` changed files each, and are lost on restart, after which the first request reads again.
- The pull request's `can_open` comes from the cached read, so after a push made outside Bosun, Open PR shows only after the next read.
- A diff longer than `MAX_DIFF_LINES` shows its first lines only.

## Revisit When

- Bosun gains a second user, and a token belongs to a person rather than to the control plane.
- A repository host other than GitHub is needed.
- The reader needs to see a whole large diff.
- Agents change working copies through a path other than `TunnelToolExecutor`'s `shell`, `file_write` and `edit`, or changes outside the agents must show without a refresh.
