use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use crate::ask::MAX_OPTIONS;
use crate::ask::MAX_QUESTIONS;
use crate::decision::MAX_DECISION_ENTRIES;
use crate::decision::MAX_TITLE_CHARS;
use crate::decision::MAX_WHY_CHARS;
use crate::secrets::SecretEnv;
use crate::session::Permission;

/// The most sandboxes one conversation may have at once. The store keeps the
/// limit; the `provision` tool's description says it.
pub const MAX_CONVERSATION_SANDBOXES: usize = 3;
/// The most characters a workspace's note may have.
pub const MAX_NOTE_CHARS: usize = 2000;

/// A persona's `allowed_tools` value that allows every canonical tool.
pub const ALL_TOOLS: &str = "*";

/// One canonical tool, as advertised to providers. `schema` is the JSON Schema
/// of the parameters object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// One typed operation the control plane sends to a session's executor on a
/// fresh logical connection. The node relay reads exactly one operation as the
/// first message of the connection, dispatches it to the session's in-process
/// `ExecutorState`, and writes the response frames on the same connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ToolOp {
    /// Runs one tool: a JSON tool answers with one `Result`, the `shell` tool
    /// streams `Event` frames and ends with `Done`. `env` holds the values
    /// of the secrets a `shell` call named; no other tool reads it.
    ///
    /// `permission` is the session's, as the store holds it when the call is
    /// sent: the store is the one record of it. A session's first call on a
    /// machine starts its executor there.
    Call {
        run_id: String,
        tool: String,
        args: Value,
        #[serde(default, skip_serializing_if = "SecretEnv::is_empty")]
        env: SecretEnv,
        permission: Permission,
    },
    /// Kills the running `shell` named by `run_id`. Always answered with
    /// `Ack`, even for an unknown run id.
    Cancel { run_id: String },
}

/// One typed response frame the node relay writes back to the control plane on
/// the connection an operation arrived on. `Ack`, `Error`, and `Result` are
/// terminal; `Event` and `Done` belong to one `shell` run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum ToolMsg {
    /// A `Cancel` operation was applied.
    Ack,
    /// A call was refused or failed; carries the message the executor's tool
    /// error describes.
    Error { message: String },
    /// A non-streaming tool's JSON result.
    Result { content: Value },
    /// One chunk of a running shell's streamed output.
    Event { text: String },
    /// A shell run ended; carries its exit code.
    Done { exit_code: i32 },
    /// A tool's result was too large to keep inline and was spilled to a file
    /// in the session's working copy. `file` is the path relative to the
    /// working copy the model can read with `file_read`; `preview` is the
    /// leading portion of the output, capped at `SPILLED_PREVIEW_BYTES`.
    /// `exit_code` is the shell run's code when the spill came from a shell
    /// run, and None for a non-streaming result.
    Spilled {
        file: String,
        preview: String,
        exit_code: Option<i32>,
    },
}

/// A tool result is spilled to a file instead of kept inline when its text
/// exceeds this many lines. The threshold prevents a result from overwhelming
/// the model context; the spilled file holds the whole output.
pub const SPILL_LINE_LIMIT: usize = 2000;
/// A tool result is spilled to a file instead of kept inline when its text
/// exceeds this many bytes. A single-line dump can be thousands of characters
/// while staying under the line count; the byte threshold bounds that too.
pub const SPILL_BYTE_LIMIT: usize = 50 * 1024;
/// The leading portion of a spilled result kept inline as the preview, after
/// the file name it was spilled to.
pub const SPILLED_PREVIEW_BYTES: usize = 512;

/// Whether a tool result's text is large enough to spill to a file. Either
/// threshold on its own is enough: a result of many lines is a context flood,
/// and a result of many bytes is one even when it is a single line.
pub fn should_spill(text: &str) -> bool {
    text.lines().count() > SPILL_LINE_LIMIT || text.len() > SPILL_BYTE_LIMIT
}

/// Largest serialized tool frame, in bytes. Both ends enforce it: the writer
/// refuses a payload over the cap instead of emitting a frame the peer will
/// reject, and the reader rejects a length header over it, so neither side can
/// be driven into an unbounded allocation. `file_read` windows are capped to
/// the spill budget and grep caps at 500 matches, so every legitimate response
/// stays well under this.
pub const MAX_TOOL_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Serialized payload is written in chunks of this size. A logical tunnel
/// connection rejects any single write above its frame limit, so one frame is
/// never handed over in a single oversized write.
const TOOL_FRAME_WRITE_CHUNK: usize = 32 * 1024;

/// Serializes `message` and writes it as one length-prefixed JSON frame: a
/// little-endian `u32` payload length followed by the payload.
pub async fn write_tool_frame<W>(write: &mut W, message: &impl Serialize) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let payload = serde_json::to_vec(message)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_TOOL_FRAME_BYTES as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "tool frame of {} bytes exceeds the {MAX_TOOL_FRAME_BYTES} byte limit",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame is too large"))?;
    write.write_all(&len.to_le_bytes()).await?;
    for chunk in payload.chunks(TOOL_FRAME_WRITE_CHUNK) {
        write.write_all(chunk).await?;
    }
    Ok(())
}

/// Reads one length-prefixed JSON frame. Returns `Ok(None)` when the peer
/// closed the connection at a frame boundary, and an error on a truncated or
/// oversized frame or invalid JSON.
pub async fn read_tool_frame<R, M>(read: &mut R) -> std::io::Result<Option<M>>
where
    R: AsyncRead + Unpin,
    M: DeserializeOwned,
{
    let mut len_bytes = [0u8; 4];
    let mut read_count = 0;
    while read_count < len_bytes.len() {
        match read.read(&mut len_bytes[read_count..]).await {
            Ok(0) => break,
            Ok(n) => read_count += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if read_count == 0 {
        return Ok(None);
    }
    if read_count < len_bytes.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "truncated tool frame length",
        ));
    }
    let len = u32::from_le_bytes(len_bytes);
    if len > MAX_TOOL_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("tool frame of {len} bytes exceeds the {MAX_TOOL_FRAME_BYTES} byte limit"),
        ));
    }
    let mut payload = vec![0u8; len as usize];
    read.read_exact(&mut payload).await?;
    let message = serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(message))
}

/// Live streaming delta from a running tool (shell output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDelta {
    pub text: String,
}

/// The one canonical tool list every provider adapter exposes. Read-only
/// sessions drop the mutating tools from the model's schema; the executor
/// refuses them regardless.
pub fn canonical_tools(permission: Permission) -> Vec<ToolSpec> {
    let mut all = vec![
        ToolSpec {
            name: "shell".into(),
            description: "Run a command with `sh -c` in the directory `dir`. Output streams until the command exits. Every run has a time limit and is killed when it passes: the default is 600 seconds, and `timeout_secs` raises or lowers it up to 3600. A killed run answers with exit code 124 and says it timed out. Raise the limit for a command you expect to be slow, such as a full build or test suite; do not disable a network call's own timeout and rely on this one. To use a secret the reader stored, list its name in `secrets` and write `$NAME` in the command: the command gets the value as that environment variable, and you never see it. Any value a result contains comes back as `[secret NAME]`.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"dir":{"type":"string"},"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":3600},"secrets":{"type":"array","items":{"type":"string"}}},"required":["machine","dir","command"]}),
        },
        ToolSpec {
            name: "file_read".into(),
            description: "Read the file at `path`. A file too large to return inline is refused; read it in ranges by passing `offset` (the first line, 1-based, default 1) and `limit` (the maximum number of lines, default to the end of the file). A read past the end of the file returns empty content. Pass `ref` to read the file as it stood at a commit or branch of its repository; `offset` and `limit` do not apply to that form.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1},"ref":{"type":"string"}},"required":["machine","path"]}),
        },
        ToolSpec {
            name: "file_write".into(),
            description: "Write the file at `path`, replacing its content. Missing directories are made.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"content":{"type":"string"}},"required":["machine","path","content"]}),
        },
        ToolSpec {
            name: "edit".into(),
            description: "Replace `old` with `new` in the file at `path`. `old` must match the file exactly, including whitespace and indentation, and must occur exactly once: include enough of the lines around it to make it unique. The edit is refused when `old` is not found or occurs more than once.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["machine","path","old","new"]}),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Search for a regex pattern in the file or under the directory at `path`. Each match names its file's absolute path.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"pattern":{"type":"string"}},"required":["machine","path","pattern"]}),
        },
        ToolSpec {
            name: "glob".into(),
            description: "List the paths under the directory `dir` that match a glob pattern, such as `src/**/*.rs`. The paths are relative to `dir`.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"dir":{"type":"string"},"pattern":{"type":"string"}},"required":["machine","dir","pattern"]}),
        },
        ToolSpec {
            name: "ask".into(),
            description: format!("Ask one or more questions that end the turn and wait for the answers. Give each question its `message` and the `options` you offer: each option has a short `label`, a `detail` that says what it costs and gives, and `recommended: true` on the one option you would pick. Ask at most {MAX_QUESTIONS} questions, each with at most {MAX_OPTIONS} options; the reader may also answer in their own words. At the root the questions reach the user. In a child session they reach your parent instead: the parent answers, denies with a reason, or passes them up, and you wait for the parent's message. To pass one of your child sessions' questions upward, call ask with only the child's id from your manifest as child_id: the surfaced ask carries the child's questions and names that child — the session you can message to answer or cancel it — and the user's answer is routed automatically to the session that originally asked, so the answer is never paraphrased on its way back. While a question you raised awaits an answer you may ask nothing else: message the child whose question you raised to cancel it first."),
            schema: json!({"type":"object","properties":{"questions":{"type":"array","minItems":1,"maxItems":MAX_QUESTIONS,"items":{"type":"object","properties":{"message":{"type":"string"},"options":{"type":"array","maxItems":MAX_OPTIONS,"items":{"type":"object","properties":{"label":{"type":"string"},"detail":{"type":"string"},"recommended":{"type":"boolean"}},"required":["label"]}}},"required":["message"]}},"child_id":{"type":"string"}}}),
        },
        // A read-only session keeps this one: the record is kept on the
        // control plane and changes nothing on the node.
        ToolSpec {
            name: "decide".into(),
            description: format!("Record a key decision you made without asking the reader, so the reader can review it later and keep it or ask for a change. Give the decision as a one-line `title` and the reason as `why`. `why` is Markdown: separate paragraphs with real line breaks, never the two characters `\\n`. List the other options you looked at in `options_considered` and the files the decision changes in `files`. The call does not end the turn and asks nothing: carry on with the work. Your instructions and skills say which decisions to record. A title is at most {MAX_TITLE_CHARS} characters, `why` at most {MAX_WHY_CHARS}, and each list at most {MAX_DECISION_ENTRIES} entries."),
            schema: json!({"type":"object","properties":{"title":{"type":"string","maxLength":MAX_TITLE_CHARS},"why":{"type":"string","maxLength":MAX_WHY_CHARS},"options_considered":{"type":"array","maxItems":MAX_DECISION_ENTRIES,"items":{"type":"string"}},"files":{"type":"array","maxItems":MAX_DECISION_ENTRIES,"items":{"type":"string"}}},"required":["title","why"]}),
        },
        ToolSpec {
            name: "todowrite".into(),
            description: "Replace the session todo list. The user sees it as the crew's task list: give each item its kind of work, and once a child session has it, that child's id as owner.".into(),
            schema: json!({"type":"object","properties":{"items":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"content":{"type":"string"},"status":{"type":"string","enum":["todo","in_progress","done"]},"kind":{"type":"string","enum":["build","test","review","design","research","other"]},"owner":{"type":"string"}},"required":["id","content","status"]}}},"required":["items"]}),
        },
        // A read-only session keeps this one: it changes the session's own
        // context and nothing else, not a file, a machine or another session.
        ToolSpec {
            name: "clear_context".into(),
            description: "Start over from a fresh prompt: the thread you read is discarded, and your next request holds `instructions` as its task, after whatever arrived while you were running. The transcript the reader sees keeps everything and marks the break with your `reason`, so `reason` is required — say what the clear is for, because clearing a thread is not a way around a hard problem. The working copy is untouched.".into(),
            schema: json!({"type":"object","properties":{"instructions":{"type":"string"},"reason":{"type":"string"}},"required":["instructions","reason"]}),
        },
        ToolSpec {
            name: "history_read".into(),
            description: "Read the history of the repository that holds the directory `path`. `op` is one of: `diff` (what changed; `ref` compares against a commit or branch, `summary` gives a per-file stat instead of the full patch), `status` (what is uncommitted, in porcelain form), `log` (recent commits, newest first; `limit` defaults to 20 and caps at 200, and `grep` and `author` filter them), or `show` (one commit, named by a required `ref`; `summary` gives its stat). `paths` narrows diff, status and log to those files, relative to `path`. To read a file as it stood at a commit, use `file_read` with its `ref` instead. This tool never writes: use `shell` to commit, tag, or push.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"op":{"type":"string","enum":["diff","status","log","show"]},"paths":{"type":"array","items":{"type":"string"}},"ref":{"type":"string"},"summary":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":200},"grep":{"type":"string"},"author":{"type":"string"}},"required":["machine","path","op"]}),
        },
        ToolSpec {
            name: "webfetch".into(),
            description: "Fetch a URL from `machine` and return its content as text.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"url":{"type":"string"}},"required":["machine","url"]}),
        },
        ToolSpec {
            name: "skill".into(),
            description: "Load a skill's instructions into context. Skills come from the team's remote packages. `name` is the short name when unique, or a full package address like `github.com/owner/repo/<path...>/skills/<name>`. A load returns the instructions plus the reference paths the body references; `reference` returns that chunk.".into(),
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"reference":{"type":"string"}},"required":["name"]}),
        },
        // Read-only sessions drop this one with the mutating tools: a child
        // may write where its parent may only read.
        ToolSpec {
            name: "spawn".into(),
            description: "Create a child session under a configured persona and hand it a task. Returns the child session's id; the child reports back when done. The child sees the same machines, workspaces and clones as you, so say in the instructions where it should work, or let it make its own workspace.".into(),
            schema: json!({"type":"object","properties":{"persona":{"type":"string"},"instructions":{"type":"string"}},"required":["persona","instructions"]}),
        },
        ToolSpec {
            name: "message_child".into(),
            description: "Send a message to one of your child sessions, named in your live-children manifest. A child waiting for input has asked you a question: answer it or deny it with a reason here, and the child resumes from its own thread. If you surfaced a child's question to the user and the user redirects instead of answering, message that child to cancel its pending question. You can also use it to ask a working child for detail or to redirect it.".into(),
            schema: json!({"type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},"required":["id","text"]}),
        },
        // The setup tools. Read-only sessions keep them: an agent that only
        // reads still needs a machine and a clone to read.
        ToolSpec {
            name: "provision".into(),
            description: format!("Make a sandbox for this conversation from one of the team's templates, and answer its machine name. A sandbox is the conversation's own machine: work anywhere on it. A conversation has at most {MAX_CONVERSATION_SANDBOXES} sandboxes at once, counted across all its agents. Call it with no `template` to list the templates and the persistent machines that are up. It waits until the sandbox is ready or has failed, which can take minutes."),
            schema: json!({"type":"object","properties":{"template":{"type":"string"}}}),
        },
        ToolSpec {
            name: "release".into(),
            description: "Destroy a sandbox of this conversation, with everything on it, and forget its workspaces and clones.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"}},"required":["machine"]}),
        },
        ToolSpec {
            name: "workspace".into(),
            description: format!("Make a workspace: a directory at the absolute `path` on `machine` where work happens, with a `note` that says what it is for. A path that does not exist is made; an existing directory is used as it is. On a sandbox, make it under the home directory that the list of workspaces names: the commands there may not write elsewhere. A persistent machine can be used only when the person named it in this conversation, and the path must be inside its browse roots. Every agent of the conversation sees the workspace and its note. A note is at most {MAX_NOTE_CHARS} characters."),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"note":{"type":"string","maxLength":MAX_NOTE_CHARS}},"required":["machine","path","note"]}),
        },
        ToolSpec {
            name: "clone".into(),
            description: "Clone the repository `repo` into a subdirectory of a workspace: `<workspace>/<name>`. `workspace` is the workspace's absolute path, `ref` a branch or tag to check out, and `name` defaults to the repository's name. A name that exists in the workspace is refused. The answer names the clone's path and the repo-standard files it holds, such as AGENTS.md.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"workspace":{"type":"string"},"repo":{"type":"string"},"ref":{"type":"string"},"name":{"type":"string"}},"required":["machine","workspace","repo"]}),
        },
        ToolSpec {
            name: "remove".into(),
            description: "Remove the workspace or clone at the absolute `path`. A clone's directory is deleted, and so is a workspace's when the workspace tool made it; a workspace at a directory that was there before is only forgotten. Removing a workspace removes its clones.".into(),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"}},"required":["machine","path"]}),
        },
        ToolSpec {
            name: "note".into(),
            description: format!("Replace the note of the workspace at the absolute `path`, so every agent of the conversation reads what it is used for now. A note is at most {MAX_NOTE_CHARS} characters."),
            schema: json!({"type":"object","properties":{"machine":{"type":"string"},"path":{"type":"string"},"text":{"type":"string","maxLength":MAX_NOTE_CHARS}},"required":["machine","path","text"]}),
        },
        // Read-only sessions keep this tool: the answer is read from the
        // control-plane store, so the call changes nothing.
        ToolSpec {
            name: "session_status".into(),
            description: "Read one session's status from the control plane, without reading that session's files and without sending it anything: its state, persona, model, node, working directory, the summary it wrote about what it is doing now, when it was created, and when it last did anything (unix seconds, from its newest dated event; null when it has none). `id` names the session; you may ask about yourself, a session on your parent chain up to the tree root, and any session below you. Any other session, and an id that does not exist, comes back as an error that says why. The answer carries no transcript text.".into(),
            schema: json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
        },
    ];
    for tool in &mut all {
        if MACHINE_TOOLS.contains(&tool.name.as_str()) {
            tool.description.push(' ');
            tool.description.push_str(NEEDS_MACHINE);
        }
    }

    match permission {
        Permission::ReadWrite => all,
        // A child may write where its parent may only read, so a read-only
        // session drops `spawn` with the writing tools. The loop refuses a
        // call too.
        Permission::ReadOnly => all
            .into_iter()
            .filter(|tool| {
                !matches!(
                    tool.name.as_str(),
                    "shell" | "file_write" | "edit" | "spawn"
                )
            })
            .collect(),
    }
}

/// The tools that run on a machine of the conversation. Each names the
/// machine, and every path it takes is absolute.
pub const MACHINE_TOOLS: &[&str] = &[
    "shell",
    "file_read",
    "file_write",
    "edit",
    "grep",
    "glob",
    "history_read",
    "webfetch",
];

/// The tools that set up where a conversation works. The control plane runs
/// them, and they are advertised when it can.
pub const SETUP_TOOLS: &[&str] = &[
    "provision",
    "release",
    "workspace",
    "clone",
    "remove",
    "note",
];

/// The sentence each machine tool's description ends with.
const NEEDS_MACHINE: &str = "`machine` names a machine of this conversation, as the list of its workspaces shows them; a conversation with none gets one with `provision`, or uses a persistent machine the person named. Every path is absolute and, on a persistent machine, inside its browse roots.";

/// Whether `name` is a canonical tool, one a model may call. The executor's
/// other operations, such as `git_state`, `git_diff` and `git_push`, are the
/// control plane's own, and the loop never forwards a model's call to them.
pub fn is_canonical_tool(name: &str) -> bool {
    canonical_tools(Permission::ReadWrite)
        .iter()
        .any(|tool| tool.name == name)
}

/// An `allowed_tools` value named tools that are not canonical. Carries the
/// unknown names so boot validation can report them and a session can refuse
/// to run rather than silently widen its tool set.
#[derive(Debug, thiserror::Error)]
#[error("unknown tool name(s): {}", self.unknown.join(", "))]
pub struct UnknownToolsError {
    pub unknown: Vec<String>,
}

/// Whether a tool name matches the pattern every tool-calling spec requires:
/// `^[a-zA-Z0-9_-]{1,64}$`. OpenAI and Anthropic MUST enforce it; MCP is
/// loosest and still stops at the dot. A name outside it makes a strict
/// provider reject the whole request with a 400.
pub fn tool_name_is_valid(name: &str) -> bool {
    let mut length = 0;
    for byte in name.bytes() {
        if !(byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
            return false;
        }
        length += 1;
    }
    length > 0 && length <= 64
}

/// The canonical tool names that violate the provider name pattern, if any.
/// The surface is static, so the control plane checks this at boot and a bad
/// name fails startup, never a per-request provider 400.
pub fn invalid_canonical_tool_names() -> Vec<String> {
    canonical_tools(Permission::ReadWrite)
        .into_iter()
        .filter(|tool| !tool_name_is_valid(&tool.name))
        .map(|tool| tool.name)
        .collect()
}

/// Parses a persona's `allowed_tools` value into the tool names it allows.
/// `"*"` allows every canonical tool (`Ok(None)`); anything else is a list of
/// canonical names split on commas and whitespace. Unknown names come back as
/// errors so a typo fails boot validation instead of silently narrowing the
/// tool set; duplicates are dropped.
///
/// Two legacy names are folded onto their canonical form: sessions created
/// before `file/read` and `file/write` were renamed to `file_read` and
/// `file_write` keep their stored allowlists working.
pub fn parse_allowed_tools(value: &str) -> Result<Option<Vec<String>>, UnknownToolsError> {
    if value.trim() == ALL_TOOLS {
        return Ok(None);
    }
    let canonical: Vec<String> = canonical_tools(Permission::ReadWrite)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let mut names = Vec::new();
    let mut unknown = Vec::new();
    for raw in value.split([',', ' ', '\t', '\n']) {
        let mut name = raw.trim();
        if name.is_empty() {
            continue;
        }
        match name {
            "file/read" => name = "file_read",
            "file/write" => name = "file_write",
            _ => {}
        }
        if names.iter().any(|n| n == name) || unknown.iter().any(|n| n == name) {
            continue;
        }
        if canonical.iter().any(|n| n == name) {
            names.push(name.to_string());
        } else {
            unknown.push(name.to_string());
        }
    }
    if unknown.is_empty() {
        Ok(Some(names))
    } else {
        Err(UnknownToolsError { unknown })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_machine_tool_requires_a_machine() {
        for tool in canonical_tools(Permission::ReadWrite) {
            if MACHINE_TOOLS.contains(&tool.name.as_str()) {
                let required = tool.schema["required"].as_array().unwrap();
                assert!(required.contains(&json!("machine")), "{}", tool.name);
            }
        }
    }

    #[test]
    fn a_read_only_session_keeps_the_setup_tools_and_loses_the_writing_ones() {
        let names: Vec<String> = canonical_tools(Permission::ReadOnly)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        for setup in SETUP_TOOLS {
            assert!(names.iter().any(|name| name == setup), "{setup}");
        }
        for writing in ["shell", "file_write", "edit", "spawn"] {
            assert!(!names.iter().any(|name| name == writing), "{writing}");
        }
    }

    #[test]
    fn each_tool_that_runs_on_the_machine_says_it_needs_one() {
        for tool in canonical_tools(Permission::ReadWrite) {
            let says = tool.description.ends_with(NEEDS_MACHINE);
            assert_eq!(
                says,
                MACHINE_TOOLS.contains(&tool.name.as_str()),
                "{}: {}",
                tool.name,
                tool.description
            );
        }
        for name in MACHINE_TOOLS {
            assert!(is_canonical_tool(name), "{name} is not a canonical tool");
        }
    }

    #[test]
    fn read_write_returns_all_tools_in_order() {
        let tools = canonical_tools(Permission::ReadWrite);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "shell",
                "file_read",
                "file_write",
                "edit",
                "grep",
                "glob",
                "ask",
                "decide",
                "todowrite",
                "clear_context",
                "history_read",
                "webfetch",
                "skill",
                "spawn",
                "message_child",
                "provision",
                "release",
                "workspace",
                "clone",
                "remove",
                "note",
                "session_status",
            ]
        );
        for tool in &tools {
            assert!(!tool.description.is_empty());
            assert_eq!(tool.schema["type"], "object");
        }
    }

    #[test]
    fn read_only_omits_mutating_tools() {
        let tools = canonical_tools(Permission::ReadOnly);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "file_read",
                "grep",
                "glob",
                "ask",
                // `decide` keeps a record on the control plane only.
                "decide",
                "todowrite",
                // `clear_context` stays: it changes the session's own context
                // and nothing outside it.
                "clear_context",
                "history_read",
                "webfetch",
                "skill",
                // `spawn` is absent: a child may write.
                "message_child",
                // The setup tools stay: a read-only agent still needs a
                // machine and a clone to read.
                "provision",
                "release",
                "workspace",
                "clone",
                "remove",
                "note",
                // `session_status` answers from the store and changes
                // nothing, so a read-only session keeps it.
                "session_status",
            ]
        );
    }

    #[test]
    fn shell_schema_requires_command() {
        let tools = canonical_tools(Permission::ReadWrite);
        let shell = tools.iter().find(|tool| tool.name == "shell").unwrap();
        assert_eq!(
            shell.schema["required"],
            json!(["machine", "dir", "command"])
        );
    }

    #[test]
    fn spawn_schema_takes_a_persona_and_a_task_only() {
        let tools = canonical_tools(Permission::ReadWrite);
        let spawn = tools.iter().find(|tool| tool.name == "spawn").unwrap();
        assert_eq!(spawn.schema["required"], json!(["persona", "instructions"]));
        let properties = spawn.schema["properties"].as_object().unwrap();
        let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["instructions", "persona"]);
    }

    #[test]
    fn clear_context_schema_requires_instructions_and_a_reason() {
        let tools = canonical_tools(Permission::ReadWrite);
        let clear = tools
            .iter()
            .find(|tool| tool.name == "clear_context")
            .unwrap();
        assert_eq!(
            clear.schema["required"],
            json!(["instructions", "reason"]),
            "a clear says what to do next and why it is being cleared"
        );
        assert!(
            clear.description.contains("`reason` is required"),
            "the description has to say the reason is not optional"
        );
    }

    #[test]
    fn file_read_schema_has_optional_ranged_read_arguments() {
        let tools = canonical_tools(Permission::ReadWrite);
        let file_read = tools.iter().find(|tool| tool.name == "file_read").unwrap();
        assert_eq!(file_read.schema["required"], json!(["machine", "path"]));
        assert_eq!(
            file_read.schema["properties"]["offset"],
            json!({"type": "integer", "minimum": 1})
        );
        assert_eq!(
            file_read.schema["properties"]["limit"],
            json!({"type": "integer", "minimum": 1})
        );
        assert!(file_read.description.contains("offset"));
        assert!(file_read.description.contains("limit"));
    }

    #[test]
    fn message_child_schema_requires_id_and_text() {
        let tools = canonical_tools(Permission::ReadWrite);
        let message_child = tools
            .iter()
            .find(|tool| tool.name == "message_child")
            .unwrap();
        assert_eq!(message_child.schema["required"], json!(["id", "text"]));
    }

    #[test]
    fn session_status_schema_requires_the_session_id() {
        let tools = canonical_tools(Permission::ReadWrite);
        let session_status = tools
            .iter()
            .find(|tool| tool.name == "session_status")
            .unwrap();
        assert_eq!(session_status.schema["required"], json!(["id"]));
    }

    #[test]
    fn ask_schema_takes_questions_with_options_and_an_optional_child_id() {
        let tools = canonical_tools(Permission::ReadWrite);
        let ask = tools.iter().find(|tool| tool.name == "ask").unwrap();
        // A pass-up names only the child, so nothing is required.
        assert!(ask.schema.get("required").is_none());
        let question = &ask.schema["properties"]["questions"]["items"];
        assert_eq!(question["required"], json!(["message"]));
        assert_eq!(
            question["properties"]["options"]["items"]["required"],
            json!(["label"])
        );
        assert_eq!(
            ask.schema["properties"]["child_id"],
            json!({"type": "string"})
        );
        assert!(ask.description.contains("child_id"));
    }

    #[test]
    fn skill_schema_keeps_name_required_and_allows_an_optional_reference() {
        let tools = canonical_tools(Permission::ReadWrite);
        let skill = tools.iter().find(|tool| tool.name == "skill").unwrap();
        assert_eq!(skill.schema["required"], json!(["name"]));
        assert_eq!(
            skill.schema["properties"]["reference"],
            json!({"type": "string"})
        );
        assert!(skill.description.contains("reference"));
    }

    #[test]
    fn star_allowed_tools_parses_to_no_restriction() {
        assert!(matches!(parse_allowed_tools("*"), Ok(None)));
        assert!(matches!(parse_allowed_tools(" * "), Ok(None)));
        assert_eq!(ALL_TOOLS, "*");
    }

    #[test]
    fn allowed_tools_splits_on_commas_and_whitespace() {
        let parsed = parse_allowed_tools("shell, file_read  grep\nglob").unwrap();
        assert_eq!(
            parsed.unwrap(),
            ["shell", "file_read", "grep", "glob"],
            "names keep their given order"
        );
    }

    #[test]
    fn allowed_tools_drops_duplicates() {
        let parsed = parse_allowed_tools("shell shell, shell").unwrap();
        assert_eq!(parsed.unwrap(), ["shell"]);
    }

    #[test]
    fn empty_allowed_tools_allows_nothing() {
        for value in ["", "   ", ","] {
            let parsed = parse_allowed_tools(value).unwrap();
            assert_eq!(parsed.unwrap(), Vec::<String>::new(), "{value:?}");
        }
    }

    #[test]
    fn allowed_tools_rejects_unknown_names_in_order() {
        let err = parse_allowed_tools("shell, websurf, file_read, nope").unwrap_err();
        assert_eq!(err.unknown, ["websurf", "nope"]);
        assert_eq!(err.to_string(), "unknown tool name(s): websurf, nope");
    }

    #[test]
    fn every_canonical_name_is_accepted_as_allowed() {
        let tools = canonical_tools(Permission::ReadWrite);
        let spec: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        let parsed = parse_allowed_tools(&spec.join(" ")).unwrap();
        assert_eq!(parsed.unwrap().len(), tools.len());
    }

    #[test]
    fn every_canonical_name_matches_the_provider_pattern() {
        let tools = canonical_tools(Permission::ReadWrite);
        assert!(
            tools.iter().all(|tool| tool_name_is_valid(&tool.name)),
            "invalid names: {:?}",
            invalid_canonical_tool_names()
        );
        // The pattern is one to 64 of [a-zA-Z0-9_-].
        assert!(tool_name_is_valid("file_read"));
        assert!(tool_name_is_valid("a"));
        assert!(tool_name_is_valid(&"a".repeat(64)));
        assert!(!tool_name_is_valid(""));
        assert!(!tool_name_is_valid("file/read"));
        assert!(!tool_name_is_valid("file.read"));
        assert!(!tool_name_is_valid("file read"));
        assert!(!tool_name_is_valid(&"a".repeat(65)));
    }

    #[test]
    fn legacy_slash_tool_names_fold_onto_the_renamed_canonical_names() {
        // Sessions created before the rename stored "file/read" and
        // "file/write" in their allowlists; parsing must keep them running on
        // the renamed tools.
        let parsed = parse_allowed_tools("file/read, file/write, grep").unwrap();
        assert_eq!(parsed.unwrap(), ["file_read", "file_write", "grep"]);
        assert_eq!(
            parse_allowed_tools("file/read").unwrap().unwrap(),
            ["file_read"]
        );
    }

    /// A node of an earlier release reads a call without `env`, and a call
    /// with secrets carries their values to the node.
    #[test]
    fn a_call_carries_its_env_only_when_it_has_one() {
        let plain = serde_json::to_value(ToolOp::Call {
            run_id: "run-1".into(),
            tool: "shell".into(),
            args: json!({ "command": "true" }),
            env: SecretEnv::default(),
            permission: Permission::ReadWrite,
        })
        .unwrap();
        assert!(plain.get("env").is_none());

        let call = ToolOp::Call {
            run_id: "run-1".into(),
            tool: "shell".into(),
            args: json!({ "command": "echo $GITHUB_TOKEN" }),
            env: SecretEnv([("GITHUB_TOKEN".to_string(), "ghp_value123".to_string())].into()),
            permission: Permission::ReadWrite,
        };
        let json = serde_json::to_value(&call).unwrap();
        assert_eq!(json["env"], json!({ "GITHUB_TOKEN": "ghp_value123" }));
        assert_eq!(serde_json::from_value::<ToolOp>(json).unwrap(), call);
    }

    #[test]
    fn tool_ops_and_msgs_round_trip_snake_case() {
        for op in [
            ToolOp::Call {
                run_id: "run-1".into(),
                tool: "file_read".into(),
                args: json!({ "path": "a.txt" }),
                env: SecretEnv::default(),
                permission: Permission::ReadWrite,
            },
            ToolOp::Cancel {
                run_id: "run-2".into(),
            },
        ] {
            let json = serde_json::to_value(&op).unwrap();
            let decoded: ToolOp = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(decoded, op);
        }

        let json = serde_json::to_value(ToolOp::Call {
            run_id: "run-1".into(),
            tool: "shell".into(),
            args: json!({}),
            env: SecretEnv::default(),
            permission: Permission::ReadWrite,
        })
        .unwrap();
        assert_eq!(json["op"], "call");

        assert_eq!(json["permission"], "read_write");

        for msg in [
            ToolMsg::Ack,
            ToolMsg::Error {
                message: "boom".into(),
            },
            ToolMsg::Result { content: json!({}) },
            ToolMsg::Event { text: "hi".into() },
            ToolMsg::Done { exit_code: 3 },
            ToolMsg::Spilled {
                file: "tool-output/run-1.txt".into(),
                preview: "head".into(),
                exit_code: None,
            },
        ] {
            let json = serde_json::to_value(&msg).unwrap();
            let decoded: ToolMsg = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(decoded, msg);
        }

        let json = serde_json::to_value(ToolMsg::Done { exit_code: 3 }).unwrap();
        assert_eq!(json["msg"], "done");
        let json = serde_json::to_value(ToolMsg::Spilled {
            file: "tool-output/run-1.txt".into(),
            preview: "head".into(),
            exit_code: None,
        })
        .unwrap();
        assert_eq!(json["msg"], "spilled");
    }

    #[test]
    fn should_spill_flags_long_or_large_text_only() {
        assert!(!should_spill("short line\n"));
        assert!(!should_spill(&"x".repeat(SPILL_BYTE_LIMIT - 1)));
        assert!(should_spill(&"x".repeat(SPILL_BYTE_LIMIT + 1)));
        let mut lines = String::new();
        for i in 0..(SPILL_LINE_LIMIT + 1) {
            lines.push_str(&format!("line {i}\n"));
        }
        assert!(should_spill(&lines));
        let mut under = String::new();
        for i in 0..SPILL_LINE_LIMIT {
            under.push_str(&format!("line {i}\n"));
        }
        assert!(!should_spill(&under));
    }

    #[tokio::test]
    async fn tool_frames_round_trip_over_a_stream() {
        use tokio::io::AsyncWriteExt;
        use tokio::io::duplex;

        let (mut client, mut node) = duplex(64 * 1024);
        let messages = vec![
            ToolMsg::Event {
                text: "building...".into(),
            },
            ToolMsg::Done { exit_code: 0 },
        ];
        for message in &messages {
            write_tool_frame(&mut client, message).await.unwrap();
        }
        client.shutdown().await.unwrap();

        let mut received = Vec::new();
        while let Some(message) = read_tool_frame::<_, ToolMsg>(&mut node).await.unwrap() {
            received.push(message);
        }
        assert_eq!(received, messages);
    }

    #[tokio::test]
    async fn read_tool_frame_reports_eof_and_truncation() {
        use tokio::io::AsyncWriteExt;
        use tokio::io::duplex;

        let (client, mut node) = duplex(1024);
        drop(client);
        assert!(
            read_tool_frame::<_, ToolMsg>(&mut node)
                .await
                .unwrap()
                .is_none(),
            "a clean close at a frame boundary reads as no frame"
        );

        let (mut client, mut node) = duplex(1024);
        client.write_all(&[0x10, 0x00]).await.unwrap();
        drop(client);
        let error = read_tool_frame::<_, ToolMsg>(&mut node)
            .await
            .expect_err("a truncated length must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn read_tool_frame_rejects_oversized_lengths() {
        use tokio::io::AsyncWriteExt;
        use tokio::io::duplex;

        let (mut client, mut node) = duplex(1024);
        let huge = (MAX_TOOL_FRAME_BYTES + 1).to_le_bytes();
        client.write_all(&huge).await.unwrap();
        let error = read_tool_frame::<_, ToolMsg>(&mut node)
            .await
            .expect_err("an oversized length must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn write_tool_frame_rejects_an_oversized_payload() {
        use tokio::io::duplex;

        let (mut client, _node) = duplex(1024);
        let oversized = "x".repeat(MAX_TOOL_FRAME_BYTES as usize + 1);
        let error = write_tool_frame(&mut client, &ToolMsg::Event { text: oversized })
            .await
            .expect_err("a payload over the cap must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_large_frame_writes_and_reads_across_chunks() {
        use tokio::io::AsyncWriteExt;
        use tokio::io::duplex;

        let (mut client, mut node) = duplex(1024 * 1024);
        let content = "x".repeat(300 * 1024);
        write_tool_frame(
            &mut client,
            &ToolMsg::Result {
                content: json!({ "content": content }),
            },
        )
        .await
        .unwrap();
        client.shutdown().await.unwrap();

        let message: ToolMsg = read_tool_frame(&mut node).await.unwrap().expect("a frame");
        let ToolMsg::Result { content } = message else {
            panic!("expected a result frame");
        };
        assert_eq!(content["content"].as_str().unwrap().len(), 300 * 1024);
    }
}
