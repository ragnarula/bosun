//! The layered system prompt: the fixed harness contract, the persona role,
//! and the session's live context.

use std::collections::HashMap;
use std::collections::HashSet;

use bosun_common::session::Block;
use bosun_common::session::Message;
use bosun_common::session::Role;
use bosun_common::session::SessionState;
use bosun_common::time::utc_minute;
use bosun_store::sandboxes::MAX_CONVERSATION_SANDBOXES;
use bosun_store::sandboxes::SandboxStatus;
use bosun_store::workspaces::ConversationPlace;
use serde_json::Value;

use crate::skills::Skill;

/// The fixed harness contract, included at compile time. It is the first text
/// of every request and no persona or untrusted input changes it.
pub const HARNESS_CONTRACT: &str = include_str!("prompts/harness.md");

/// One child session in the per-wake manifest: id, persona, state, and its
/// last authored message to this session, when it has authored one.
#[derive(Debug, Clone)]
pub(crate) struct LiveChild {
    pub(crate) id: String,
    pub(crate) persona: Option<String>,
    pub(crate) state: SessionState,
    pub(crate) last_authored: Option<String>,
}

/// How many characters of a skill's description the advertisement shows; the
/// full text loads on demand through the `skill` tool.
const SKILL_DESCRIPTION_CAP: usize = 500;

/// One skill as the system prompt advertises it: the name with its
/// provenance — the package address for a remote package, "working copy"
/// otherwise — and the description truncated to the advertisement cap.
fn skill_ad_line(skill: &Skill) -> String {
    let provenance = skill.package.as_deref().unwrap_or("working copy");
    let description: String = skill
        .description
        .chars()
        .take(SKILL_DESCRIPTION_CAP)
        .collect();
    format!("- {} ({}): {}", skill.name, provenance, description)
}

/// Builds the system prompt in layers: the fixed harness contract first, then
/// the persona's role text when it has one, then the parts of the session's
/// context that hold for the whole session — the persona catalog for
/// spawn-capable sessions and skill advertisements. The system prompt is
/// never stored.
///
/// Everything here must stay the same from one request to the next. Providers
/// cache a request's prefix, and the system prompt is the start of that prefix:
/// a change here makes the provider read the whole thread again at full price.
/// Context that changes during a session belongs in [`session_context`].
pub(crate) fn system_prompt(
    persona: Option<&str>,
    skills: &[Skill],
    catalog: Option<Vec<(String, String)>>,
) -> String {
    let mut prompt = HARNESS_CONTRACT.to_string();
    if let Some(persona) = persona {
        prompt.push_str("\n\n");
        prompt.push_str(persona);
    }
    if let Some(catalog) = catalog {
        prompt.push_str("\n\nPersonas you may spawn:");
        for (name, description) in catalog {
            if description.is_empty() {
                prompt.push_str(&format!("\n- {name}"));
            } else {
                prompt.push_str(&format!("\n- {name}: {description}"));
            }
        }
    }
    if !skills.is_empty() {
        prompt.push_str("\n\nSkills available in this session:");
        for skill in skills {
            prompt.push_str(&format!("\n{}", skill_ad_line(skill)));
        }
    }
    prompt
}

/// Whether a message is an input that wakes the session: a message to it, or
/// an event a child wrote into its thread.
fn is_wake_input(message: &Message) -> bool {
    matches!(
        (&message.role, &message.block),
        (Role::User, Block::Text { .. }) | (_, Block::ChildEvent { .. })
    )
}

/// The ids of the window's wake inputs, whose times the loop reads.
pub(crate) fn wake_input_ids(window: &[(i64, Message)]) -> Vec<i64> {
    window
        .iter()
        .filter(|(_, message)| is_wake_input(message))
        .map(|(id, _)| *id)
        .collect()
}

/// The window's messages, with each wake input's text opened by the time it
/// was written, such as `[2026-12-21 14:03 UTC]`. An input with no stored
/// time is left as it is. Tool results and the model's own messages carry no
/// time: they arrive within a turn, and a time on each would cost tokens on
/// every request for no meaning.
pub(crate) fn stamp_wake_inputs(
    window: &[(i64, Message)],
    times: &HashMap<i64, u64>,
) -> Vec<Message> {
    window
        .iter()
        .map(|(id, message)| {
            let mut message = message.clone();
            if let Some(at_ms) = times.get(id).filter(|_| is_wake_input(&message)) {
                let stamp = format!("[{}]", utc_minute(*at_ms));
                match &mut message.block {
                    Block::Text { text } | Block::ChildEvent { text, .. } => {
                        *text = format!("{stamp} {text}");
                    }
                    _ => {}
                }
            }
            message
        })
        .collect()
}

/// What the list of a conversation's workspaces says when it has none.
pub(crate) const NO_MACHINES: &str = "This conversation has no machines yet.";

/// The conversation's machines, workspaces and clones as every agent of it
/// reads them, late in each request. `names` gives each session id the label
/// the list shows for who made an entry, such as `architect 41c2a9d0`;
/// `lost` names the machines whose node is not up.
pub(crate) fn place_section(
    place: &ConversationPlace,
    names: &HashMap<String, String>,
    lost: &HashSet<String>,
    homes: &HashMap<String, String>,
) -> String {
    let by = |session: &str, at_secs: i64| {
        let who = names
            .get(session)
            .cloned()
            .unwrap_or_else(|| format!("session {}", short_id(session)));
        format!(
            "made by {who} at {}",
            utc_minute(at_secs.max(0) as u64 * 1000)
        )
    };
    let mut machines: Vec<&str> = Vec::new();
    for sandbox in &place.sandboxes {
        if !machines.contains(&sandbox.node_name.as_str()) {
            machines.push(&sandbox.node_name);
        }
    }
    for workspace in &place.workspaces {
        if !machines.contains(&workspace.machine.as_str()) {
            machines.push(&workspace.machine);
        }
    }
    if machines.is_empty() {
        return NO_MACHINES.to_string();
    }
    let mut text = String::from("Workspaces of this conversation:");
    for machine in machines {
        let sandbox = place
            .sandboxes
            .iter()
            .find(|sandbox| sandbox.node_name == machine);
        let state = if lost.contains(machine) {
            Some("lost")
        } else {
            sandbox.map(|sandbox| match sandbox.status {
                SandboxStatus::Provisioning => "provisioning",
                SandboxStatus::Ready => "ready",
                SandboxStatus::Failed => "failed",
                SandboxStatus::Destroying | SandboxStatus::Destroyed => "being destroyed",
            })
        };
        match sandbox {
            Some(sandbox) => text.push_str(&format!(
                "\n- machine {machine} (sandbox, template {}, {}, {}{})",
                sandbox.template,
                state.unwrap_or("ready"),
                homes
                    .get(machine)
                    .map(|home| format!("home {home}, "))
                    .unwrap_or_default(),
                by(&sandbox.session_id, sandbox.created_at_secs)
            )),
            None => text.push_str(&format!(
                "\n- machine {machine} (persistent{})",
                state.map(|state| format!(", {state}")).unwrap_or_default()
            )),
        }
        for workspace in place.workspaces.iter().filter(|w| w.machine == machine) {
            text.push_str(&format!(
                "\n  - {} ({})",
                workspace.path,
                by(&workspace.created_by, workspace.created_at_secs)
            ));
            if !workspace.note.is_empty() {
                text.push_str(&format!("\n    note: {}", workspace.note));
            }
            for clone in place.clones_of(&workspace.id) {
                let at = clone
                    .git_ref
                    .as_deref()
                    .map(|git_ref| format!(" at {git_ref}"))
                    .unwrap_or_default();
                let standards = if clone.standards.is_empty() {
                    String::new()
                } else {
                    format!(", holds {}", clone.standards.join(" and "))
                };
                text.push_str(&format!(
                    "\n    - clone {}: {}{at}{standards} ({})",
                    clone.path_in(&workspace.path),
                    clone.repo_url,
                    by(&clone.created_by, clone.created_at_secs)
                ));
            }
        }
    }
    let live_sandboxes = place
        .sandboxes
        .iter()
        .filter(|sandbox| {
            matches!(
                sandbox.status,
                SandboxStatus::Provisioning | SandboxStatus::Ready
            )
        })
        .count();
    text.push_str(&format!(
        "\nSandboxes: {live_sandboxes} of {MAX_CONVERSATION_SANDBOXES}."
    ));
    text
}

/// The first eight characters of a session id, as the list shows it.
pub(crate) fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The heading of the session context block. It says who wrote the block,
/// because the block is appended to a message someone else wrote.
const SESSION_CONTEXT_HEADING: &str = "[session context] Written by the harness for this request: \
     the session's state as it stands now. It is not part of the message it is attached to, \
     and it replaces any earlier session context.";

/// The parts of the session's context that change during a session: the todo
/// list, the manifest of children whose state or latest authored event this
/// wake is reacting to, and the conversation's workspaces. `None` when there
/// is none of them.
///
/// The serializers append this block to the end of the request, after the
/// thread, so a change to it leaves the cached prefix of the thread intact.
pub(crate) fn session_context(
    todos: &[Value],
    live: &[LiveChild],
    place: Option<&str>,
) -> Option<String> {
    if todos.is_empty() && live.is_empty() && place.is_none() {
        return None;
    }
    let mut context = SESSION_CONTEXT_HEADING.to_string();
    if !todos.is_empty() {
        context.push_str("\n\nCurrent todo list:");
        for (index, todo) in todos.iter().enumerate() {
            let content = todo["content"].as_str().unwrap_or_default();
            let status = todo["status"].as_str().unwrap_or_default();
            context.push_str(&format!("\n{index}. [{status}] {content}"));
        }
    }
    if !live.is_empty() {
        context.push_str("\n\nLive children:");
        for child in live {
            let persona = child.persona.as_deref().unwrap_or("default");
            let last = child.last_authored.as_deref().unwrap_or("none");
            context.push_str(&format!(
                "\n- {} (persona: {persona}, state: {}, last message: {last})",
                child.id,
                child.state.as_str()
            ));
        }
    }
    if let Some(place) = place {
        context.push_str("\n\n");
        context.push_str(place);
    }
    Some(context)
}

#[cfg(test)]
mod tests {
    use bosun_common::session::ChildEventKind;
    use serde_json::json;

    use super::*;

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.into(),
            description: "Does things".into(),
            package: None,
        }
    }

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            block: Block::Text { text: text.into() },
        }
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|message| match &message.block {
                Block::Text { text } | Block::ChildEvent { text, .. } => text.clone(),
                Block::ToolResult { content, .. } => content.to_string(),
                other => panic!("unexpected block {other:?}"),
            })
            .collect()
    }

    // 2026-12-21 14:03 UTC.
    const AT: u64 = 1_797_861_780_000;

    #[test]
    fn wake_inputs_open_with_the_time_they_were_written() {
        let window = vec![
            (1, text(Role::User, "fix the login test")),
            (
                2,
                Message {
                    role: Role::User,
                    block: Block::ChildEvent {
                        child_id: "c-12".into(),
                        kind: ChildEventKind::Report,
                        text: "done".into(),
                        origin: None,
                    },
                },
            ),
        ];
        assert_eq!(wake_input_ids(&window), [1, 2]);
        let times = HashMap::from([(1, AT), (2, AT + 3 * 3_600_000)]);
        assert_eq!(
            texts(&stamp_wake_inputs(&window, &times)),
            [
                "[2026-12-21 14:03 UTC] fix the login test",
                "[2026-12-21 17:03 UTC] done"
            ]
        );
    }

    #[test]
    fn tool_results_and_the_models_own_messages_carry_no_time() {
        let window = vec![
            (1, text(Role::Assistant, "reading the file")),
            (
                2,
                Message {
                    role: Role::User,
                    block: Block::ToolResult {
                        id: "call-1".into(),
                        name: "file_read".into(),
                        content: serde_json::json!("fn main() {}"),
                        is_error: false,
                    },
                },
            ),
        ];
        assert!(wake_input_ids(&window).is_empty());
        // Even a time stored for them is not shown.
        let times = HashMap::from([(1, AT), (2, AT)]);
        assert_eq!(
            texts(&stamp_wake_inputs(&window, &times)),
            texts(&window.into_iter().map(|(_, m)| m).collect::<Vec<_>>())
        );
    }

    #[test]
    fn an_input_without_a_stored_time_is_unchanged() {
        let window = vec![(1, text(Role::User, "hello"))];
        assert_eq!(
            texts(&stamp_wake_inputs(&window, &HashMap::new())),
            ["hello"]
        );
    }

    fn child(id: &str) -> LiveChild {
        LiveChild {
            id: id.into(),
            persona: Some("coder".into()),
            state: SessionState::Running,
            last_authored: None,
        }
    }

    #[test]
    fn the_harness_contract_is_within_the_length_cap() {
        // The cap keeps the fixed contract small, so it stays readable as
        // prose and cheap to send on every request.
        assert!(!HARNESS_CONTRACT.is_empty());
        assert!(
            HARNESS_CONTRACT.chars().count() <= 4000,
            "the contract is {} characters, over the 4000 cap",
            HARNESS_CONTRACT.chars().count()
        );
    }

    #[test]
    fn a_persona_body_follows_the_contract() {
        let persona = "You are a reviewer.";
        let prompt = system_prompt(Some(persona), &[], None);
        assert!(prompt.starts_with(&format!("{HARNESS_CONTRACT}\n\n{persona}")));
    }

    #[test]
    fn no_persona_leaves_the_contract_alone() {
        let prompt = system_prompt(None, &[], None);
        assert_eq!(prompt, HARNESS_CONTRACT);
    }

    #[test]
    fn context_blocks_follow_the_persona() {
        let prompt = system_prompt(
            Some("You are a reviewer."),
            &[skill("checkout")],
            Some(vec![("coder".into(), "writes code".into())]),
        );
        let persona_at = prompt.find("You are a reviewer.").expect("persona text");
        let catalog_at = prompt.find("Personas you may spawn:").expect("catalog");
        let skills_at = prompt
            .find("Skills available in this session:")
            .expect("skills");
        assert!(
            persona_at < catalog_at && catalog_at < skills_at,
            "the context blocks follow the persona in order: {prompt}"
        );
    }

    #[test]
    fn a_session_with_no_todos_and_no_live_children_has_no_session_context() {
        assert_eq!(session_context(&[], &[], None), None);
    }

    fn place() -> ConversationPlace {
        use bosun_store::sandboxes::Sandbox;
        use bosun_store::sandboxes::SandboxPurpose;
        use bosun_store::workspaces::RepoClone;
        use bosun_store::workspaces::Workspace;
        // 2026-12-28 10:02 UTC.
        let at = 1_798_452_120;
        ConversationPlace {
            sandboxes: vec![Sandbox {
                id: "3f2a".into(),
                purpose: SandboxPurpose::Session,
                session_id: "41c2a9d0aaaa".into(),
                conversation_id: "41c2a9d0aaaa".into(),
                created_by: "u1".into(),
                template: "lanyard-vm".into(),
                template_version: 1,
                node_name: "sandbox-3f2a".into(),
                status: SandboxStatus::Ready,
                error: None,
                created_at_secs: at,
                updated_at_secs: at,
                ready_at_secs: Some(at),
            }],
            workspaces: vec![
                Workspace {
                    id: "w1".into(),
                    conversation_id: "41c2a9d0aaaa".into(),
                    machine: "sandbox-3f2a".into(),
                    path: "/home/dev/fix".into(),
                    note: "reproduce the timeout".into(),
                    made_dir: true,
                    created_by: "41c2a9d0aaaa".into(),
                    created_at_secs: at + 60,
                },
                Workspace {
                    id: "w2".into(),
                    conversation_id: "41c2a9d0aaaa".into(),
                    machine: "egadd".into(),
                    path: "/home/rag/code/lanyard".into(),
                    note: String::new(),
                    made_dir: false,
                    created_by: "52b1c0d0bbbb".into(),
                    created_at_secs: at + 360,
                },
            ],
            clones: vec![RepoClone {
                id: "k1".into(),
                workspace_id: "w1".into(),
                name: "lanyard-rs".into(),
                repo_url: "https://github.com/o/lanyard-rs".into(),
                git_ref: Some("main".into()),
                standards: vec!["AGENTS.md".into()],
                created_by: "52b1c0d0bbbb".into(),
                created_at_secs: at + 180,
            }],
        }
    }

    #[test]
    fn the_list_shows_each_machine_its_workspaces_and_their_clones() {
        let names = HashMap::from([
            ("41c2a9d0aaaa".to_string(), "architect 41c2a9d0".to_string()),
            ("52b1c0d0bbbb".to_string(), "builder 52b1c0d0".to_string()),
        ]);
        let homes = HashMap::from([("sandbox-3f2a".to_string(), "/home/dev".to_string())]);
        let text = place_section(&place(), &names, &HashSet::new(), &homes);
        assert_eq!(
            text,
            "Workspaces of this conversation:\n\
             - machine sandbox-3f2a (sandbox, template lanyard-vm, ready, home /home/dev, made by architect 41c2a9d0 at 2026-12-28 10:02 UTC)\n\
             \x20 - /home/dev/fix (made by architect 41c2a9d0 at 2026-12-28 10:03 UTC)\n\
             \x20   note: reproduce the timeout\n\
             \x20   - clone /home/dev/fix/lanyard-rs: https://github.com/o/lanyard-rs at main, holds AGENTS.md (made by builder 52b1c0d0 at 2026-12-28 10:05 UTC)\n\
             - machine egadd (persistent)\n\
             \x20 - /home/rag/code/lanyard (made by builder 52b1c0d0 at 2026-12-28 10:08 UTC)\n\
             Sandboxes: 1 of 3."
        );
    }

    #[test]
    fn a_lost_machine_says_so_and_an_empty_conversation_says_it_has_none() {
        let lost = HashSet::from(["sandbox-3f2a".to_string()]);
        let text = place_section(&place(), &HashMap::new(), &lost, &HashMap::new());
        assert!(text.contains("(sandbox, template lanyard-vm, lost, made by session 41c2a9d0"));
        assert_eq!(
            place_section(
                &ConversationPlace::default(),
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new()
            ),
            NO_MACHINES
        );
    }

    #[test]
    fn the_list_comes_last_in_the_session_context() {
        let context = session_context(
            &[json!({ "content": "write tests", "status": "todo" })],
            &[],
            Some(NO_MACHINES),
        )
        .expect("a context with a todo and the list");
        assert!(context.ends_with(&format!("\n\n{NO_MACHINES}")));
    }

    #[test]
    fn the_session_context_names_its_author_then_lists_todos_then_children() {
        let context = session_context(
            &[json!({ "content": "write tests", "status": "todo" })],
            &[child("child-1")],
            None,
        )
        .expect("a context with a todo and a child");
        assert!(context.starts_with(SESSION_CONTEXT_HEADING));
        let todos_at = context.find("0. [todo] write tests").expect("todos");
        let live_at = context
            .find("- child-1 (persona: coder, state: running, last message: none)")
            .expect("live children");
        assert!(todos_at < live_at, "todos come before children: {context}");
    }

    #[test]
    fn skill_ad_line_renders_working_copy_provenance() {
        let skill = Skill {
            name: "my-skill".into(),
            description: "Does things".into(),
            package: None,
        };
        assert_eq!(
            skill_ad_line(&skill),
            "- my-skill (working copy): Does things"
        );
    }

    #[test]
    fn skill_ad_line_renders_the_package_address_for_a_remote_skill() {
        let skill = Skill {
            name: "checkout".into(),
            description: "does checkout".into(),
            package: Some("github.com/owner/acme/tools/skills/checkout".into()),
        };
        assert_eq!(
            skill_ad_line(&skill),
            "- checkout (github.com/owner/acme/tools/skills/checkout): does checkout"
        );
    }

    #[test]
    fn skill_ad_line_truncates_the_description_at_the_cap() {
        let skill = Skill {
            name: "wordy".into(),
            description: "x".repeat(600),
            package: None,
        };
        assert_eq!(
            skill_ad_line(&skill),
            format!("- wordy (working copy): {}", "x".repeat(500)),
            "the advertisement keeps only the first 500 characters"
        );
        let unicode = Skill {
            name: "accented".into(),
            description: "é".repeat(600),
            package: None,
        };
        assert_eq!(
            skill_ad_line(&unicode),
            format!("- accented (working copy): {}", "é".repeat(500)),
            "the truncation cuts at a character boundary"
        );
    }
}
