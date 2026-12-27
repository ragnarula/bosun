//! The layered system prompt: the fixed harness contract, the persona role,
//! and the session's live context.

use std::collections::HashMap;

use bosun_common::session::Block;
use bosun_common::session::Message;
use bosun_common::session::Role;
use bosun_common::session::SessionState;
use bosun_common::time::utc_minute;
use serde_json::Value;

use crate::skills::Skill;
use crate::standards::WorkingCopyFacts;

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
/// context that hold for the whole session — the repo-standard files present
/// in the working copy, the persona catalog for spawn-capable sessions, and
/// skill advertisements. The system prompt is never stored.
///
/// Everything here must stay the same from one request to the next. Providers
/// cache a request's prefix, and the system prompt is the start of that prefix:
/// a change here makes the provider read the whole thread again at full price.
/// Context that changes during a session belongs in [`session_context`].
pub(crate) fn system_prompt(
    persona: Option<&str>,
    place: &Place,
    working_copy: &WorkingCopyFacts,
    skills: &[Skill],
    catalog: Option<Vec<(String, String)>>,
) -> String {
    let mut prompt = HARNESS_CONTRACT.to_string();
    if let Some(persona) = persona {
        prompt.push_str("\n\n");
        prompt.push_str(persona);
    }
    if let Some(line) = environment_line(place, working_copy) {
        prompt.push_str("\n\n");
        prompt.push_str(&line);
    }
    if !working_copy.standards.is_empty() {
        prompt.push_str(&format!(
            "\n\nRepo standards present: {}. The contents are not in this context; \
             read the files with the file tools before you change any file, \
             unless you have already read them.",
            working_copy.standards.join(", ")
        ));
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

/// Where a session works: its working directory and the node that holds it.
pub(crate) struct Place<'a> {
    pub(crate) dir: &'a str,
    pub(crate) node: &'a str,
}

/// What the model is told about a session that has no machine yet. The tools
/// that need one say so in their descriptions, and the model's tool list
/// shows whether it can provision one.
const NO_MACHINE: &str = "This session has no machine yet: it has not been provisioned.";

/// The line that tells the model where it works. A session with no node is
/// told it has no machine. None when the session has a node but no directory
/// yet. A fact the node did not report is left out.
fn environment_line(place: &Place, working_copy: &WorkingCopyFacts) -> Option<String> {
    if place.node.is_empty() && place.dir.is_empty() {
        return Some(NO_MACHINE.to_string());
    }
    if place.dir.is_empty() {
        return None;
    }
    let mut line = format!("Working directory: {}", place.dir);
    if !place.node.is_empty() {
        line.push_str(&format!(" on node {}", place.node));
    }
    let details: Vec<&str> = [
        working_copy.os.as_deref(),
        working_copy.arch.as_deref(),
        working_copy.git.map(|git| {
            if git {
                "git repository"
            } else {
                "not a git repository"
            }
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !details.is_empty() {
        line.push_str(&format!(" ({})", details.join(", ")));
    }
    line.push('.');
    Some(line)
}

/// The heading of the session context block. It says who wrote the block,
/// because the block is appended to a message someone else wrote.
const SESSION_CONTEXT_HEADING: &str = "[session context] Written by the harness for this request: \
     the session's state as it stands now. It is not part of the message it is attached to, \
     and it replaces any earlier session context.";

/// The parts of the session's context that change during a session: the todo
/// list, and the manifest of children whose state or latest authored event
/// this wake is reacting to. `None` when there is neither.
///
/// The serializers append this block to the end of the request, after the
/// thread, so a change to it leaves the cached prefix of the thread intact.
pub(crate) fn session_context(todos: &[Value], live: &[LiveChild]) -> Option<String> {
    if todos.is_empty() && live.is_empty() {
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

    /// A session on a node that has no directory yet.
    const NOWHERE: Place = Place {
        dir: "",
        node: "egadd",
    };

    fn no_facts() -> WorkingCopyFacts {
        WorkingCopyFacts::default()
    }

    #[test]
    fn the_environment_line_states_every_fact_the_node_reported() {
        let place = Place {
            dir: "/work/s1",
            node: "egadd",
        };
        let facts = WorkingCopyFacts {
            standards: Vec::new(),
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            git: Some(true),
        };
        assert_eq!(
            environment_line(&place, &facts).as_deref(),
            Some("Working directory: /work/s1 on node egadd (linux, x86_64, git repository).")
        );
        let plain = WorkingCopyFacts {
            git: Some(false),
            ..facts
        };
        assert_eq!(
            environment_line(&place, &plain).as_deref(),
            Some(
                "Working directory: /work/s1 on node egadd (linux, x86_64, not a git repository)."
            )
        );
    }

    #[test]
    fn an_older_node_leaves_its_facts_out_of_the_environment_line() {
        let place = Place {
            dir: "/work/s1",
            node: "egadd",
        };
        assert_eq!(
            environment_line(&place, &no_facts()).as_deref(),
            Some("Working directory: /work/s1 on node egadd.")
        );
    }

    #[test]
    fn a_session_without_a_directory_has_no_environment_line() {
        assert_eq!(environment_line(&NOWHERE, &no_facts()), None);
    }

    #[test]
    fn a_session_with_no_machine_is_told_it_has_not_been_provisioned() {
        let unplaced = Place { dir: "", node: "" };
        assert_eq!(
            environment_line(&unplaced, &no_facts()).as_deref(),
            Some("This session has no machine yet: it has not been provisioned.")
        );
        let prompt = system_prompt(
            Some("You are an architect."),
            &unplaced,
            &no_facts(),
            &[],
            None,
        );
        assert!(prompt.ends_with(&format!("You are an architect.\n\n{NO_MACHINE}")));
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
        let prompt = system_prompt(Some(persona), &NOWHERE, &no_facts(), &[], None);
        assert!(prompt.starts_with(&format!("{HARNESS_CONTRACT}\n\n{persona}")));
    }

    #[test]
    fn no_persona_leaves_the_contract_alone() {
        let prompt = system_prompt(None, &NOWHERE, &no_facts(), &[], None);
        assert_eq!(prompt, HARNESS_CONTRACT);
    }

    #[test]
    fn context_blocks_follow_the_persona() {
        let prompt = system_prompt(
            Some("You are a reviewer."),
            &Place {
                dir: "/work/s1",
                node: "egadd",
            },
            &WorkingCopyFacts {
                standards: vec!["STANDARDS.md".into()],
                ..no_facts()
            },
            &[skill("checkout")],
            Some(vec![("coder".into(), "writes code".into())]),
        );
        let persona_at = prompt.find("You are a reviewer.").expect("persona text");
        let environment_at = prompt.find("Working directory:").expect("environment");
        let standards_at = prompt.find("Repo standards present:").expect("standards");
        let catalog_at = prompt.find("Personas you may spawn:").expect("catalog");
        let skills_at = prompt
            .find("Skills available in this session:")
            .expect("skills");
        assert!(
            persona_at < environment_at
                && environment_at < standards_at
                && standards_at < catalog_at
                && catalog_at < skills_at,
            "the context blocks follow the persona in order: {prompt}"
        );
    }

    #[test]
    fn a_session_with_no_todos_and_no_live_children_has_no_session_context() {
        assert_eq!(session_context(&[], &[]), None);
    }

    #[test]
    fn the_session_context_names_its_author_then_lists_todos_then_children() {
        let context = session_context(
            &[json!({ "content": "write tests", "status": "todo" })],
            &[child("child-1")],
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
