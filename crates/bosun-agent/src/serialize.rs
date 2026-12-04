use bosun_common::ask::Ask;
use bosun_common::ask::render_questions;
use bosun_common::session::Block;
use bosun_common::session::ChildEventKind;
use bosun_common::session::Message;
use bosun_common::session::Role;
use bosun_common::tool::ToolSpec;
use serde_json::Value;
use serde_json::json;

use crate::provider::AskRecipient;

/// Anthropic keeps the system prompt out of the message list. An empty system
/// prompt is omitted: some hosted APIs reject an empty system field.
pub fn anthropic_messages(
    system: &str,
    messages: &[Message],
    ask_recipient: AskRecipient,
) -> Value {
    // Anthropic accepts thinking back only as a signed `thinking` block, and
    // the signature is not carried on the transcript, so a Reasoning block is
    // dropped here rather than sent in a form the API rejects.
    let messages: Vec<Value> = messages
        .iter()
        .filter(|message| !matches!(message.block, Block::Reasoning { .. }))
        .map(|message| anthropic_message(message, ask_recipient))
        .collect();
    if system.is_empty() {
        json!({ "messages": messages })
    } else {
        json!({ "system": system, "messages": messages })
    }
}

/// Appends the session context to the end of an Anthropic message list.
pub fn append_anthropic_session_context(messages: &mut Value, context: &str) {
    if let Some(messages) = messages.as_array_mut() {
        messages.push(json!({ "type": "text", "text": context }));
    }
}

/// Anthropic names the parameters object `input_schema`.
pub fn anthropic_tools(tools: &[ToolSpec]) -> Value {
    let tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.schema,
            })
        })
        .collect();
    Value::Array(tools)
}

/// OpenAI puts the system prompt in the first message. An empty system prompt
/// is omitted: hosted APIs reject a system message without content.
///
/// Each completion goes back as the one assistant message the model wrote:
/// its reply text and all of its tool calls together, followed by the calls'
/// results. See [`openai_completion`] for why.
///
/// A thinking model may require its own reasoning back. DeepSeek rejects a
/// request whose in-flight turn carries an assistant message without
/// `reasoning_content`, and rejects a reasoning-only assistant message, so a
/// [`Block::Reasoning`] is not serialized on its own: it rides on the
/// assistant message its completion produced, and on later ones until a newer
/// Reasoning replaces it. A completed turn needs none, which is why a user
/// message clears it. Tool results sit inside a turn and serialize as role
/// `tool`, so they leave it standing.
pub fn openai_messages(system: &str, messages: &[Message], ask_recipient: AskRecipient) -> Value {
    let mut out: Vec<Value> = Vec::new();
    if !system.is_empty() {
        out.push(json!({ "role": "system", "content": system }));
    }
    let mut thinking: Option<&str> = None;
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if let Block::Reasoning { text } = &message.block {
            thinking = Some(text);
            index += 1;
            continue;
        }
        if let Some((mut completion, next)) = openai_completion(messages, index, ask_recipient) {
            if let Some(text) = thinking {
                completion[0]["reasoning_content"] = json!(text);
            }
            out.extend(completion);
            index = next;
            continue;
        }
        let value = openai_message(message, ask_recipient);
        if value["role"] == "user" {
            thinking = None;
        }
        out.push(value);
        index += 1;
    }
    fill_missing_thinking(&mut out);
    Value::Array(out)
}

/// The completion that opens at `start`, as one assistant message followed by
/// the results of its calls, and the index just past it; `None` when
/// `messages[start]` is not an assistant reply or tool call.
///
/// The transcript stores a completion in pieces: its reply text, then each
/// call just before it runs, each followed by its result. Sent back as it is
/// stored, the reply becomes an assistant message of its own, and the chat
/// template ends it with an end-of-turn token. Every earlier turn then shows
/// the model a message that announces work and stops, and the model copies
/// that pattern: it starts ending turns with an announcement and no call.
///
/// A completion is its reply text, if any, then its calls. The first call
/// belongs to it when it follows the text directly or opens the completion
/// itself: a reply without calls ends the turn, so the next completion never
/// follows it directly. Each later call belongs when it carries
/// `continues_completion`; a call stored before that flag existed starts a
/// completion of its own. A message between calls, other than a call's result,
/// also ends the completion, so nothing is reordered past it.
fn openai_completion(
    messages: &[Message],
    start: usize,
    ask_recipient: AskRecipient,
) -> Option<(Vec<Value>, usize)> {
    let mut index = start;
    let mut content = Value::Null;
    if let Some(Message {
        role: Role::Assistant,
        block: Block::Text { text },
    }) = messages.get(index)
    {
        content = json!(text);
        index += 1;
    }
    let mut calls = Vec::new();
    let mut results = Vec::new();
    while let Some(Message {
        role: Role::Assistant,
        block:
            Block::ToolCall {
                id,
                name,
                args,
                continues_completion,
            },
    }) = messages.get(index)
    {
        if !calls.is_empty() && !continues_completion {
            break;
        }
        calls.push(openai_tool_call(id, name, args));
        index += 1;
        if let Some(
            result @ Message {
                block: Block::ToolResult { id: result_id, .. },
                ..
            },
        ) = messages.get(index)
            && result_id == id
        {
            results.push(openai_message(result, ask_recipient));
            index += 1;
        }
    }
    if index == start {
        return None;
    }
    let mut message = json!({ "role": "assistant", "content": content });
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    let mut out = vec![message];
    out.extend(results);
    Some((out, index))
}

fn openai_tool_call(id: &str, name: &str, args: &Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": { "name": name, "arguments": args.to_string() },
    })
}

/// The thinking a model owes back is not always thinking it produced:
/// deepseek-v4.1-flash returns completions with no `reasoning` at all, then
/// rejects the next completion of the same turn for not carrying any. The
/// field is validated for presence, not content, so a tool call left without
/// one is given a single space rather than losing the turn.
///
/// Every assistant message in the turn in flight is filled, not just the tool
/// calls: the provider rejects the request when any of them lacks the field,
/// and a turn in flight holds one assistant message per completion. The turn
/// in flight is the run after the last message
/// addressed to the model as `user`; a slice with no such message has no turn
/// boundary to work from and is left alone.
fn fill_missing_thinking(out: &mut [Value]) {
    let Some(last_user) = out.iter().rposition(|value| value["role"] == "user") else {
        return;
    };
    for value in &mut out[last_user + 1..] {
        if value["role"] == "assistant" && value["reasoning_content"].is_null() {
            value["reasoning_content"] = json!(" ");
        }
    }
}

/// Appends the session context to an OpenAI message list: to the content of
/// the last message the model reads as input, a user message or a tool
/// result, and as a user message of its own only when the list holds neither.
///
/// Joining a message rather than adding a user message keeps the turn as it
/// is: a user message ends the turn in flight, and the provider then stops
/// expecting that turn's reasoning. The message joined is normally the last
/// one. After compaction the session's summary, an assistant message, ends the
/// thread, and the context joins the input message before it; compaction has
/// already changed the start of the thread, so no cached prefix is lost there.
///
/// The cost is that the message the context joined differs from the same
/// message in the next request, so the provider's cached prefix ends there
/// instead of at the end of the thread.
pub fn append_openai_session_context(messages: &mut Value, context: &str) {
    let Some(messages) = messages.as_array_mut() else {
        return;
    };
    let input = messages.iter_mut().rev().find(|message| {
        matches!(message["role"].as_str(), Some("user" | "tool")) && message["content"].is_string()
    });
    if let Some(input) = input {
        let content = input["content"].as_str().unwrap_or_default();
        input["content"] = json!(format!("{content}\n\n{context}"));
        return;
    }
    messages.push(json!({ "role": "user", "content": context }));
}

/// OpenAI wraps each function in a `function` object.
pub fn openai_tools(tools: &[ToolSpec]) -> Value {
    let tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.schema,
                },
            })
        })
        .collect();
    Value::Array(tools)
}

fn anthropic_message(message: &Message, ask_recipient: AskRecipient) -> Value {
    match (&message.role, &message.block) {
        (_, Block::Reasoning { .. }) => unreachable!("a filtered reasoning block"),
        (Role::User, Block::Text { text }) => json!({ "type": "text", "text": text }),
        (
            Role::User,
            Block::ToolResult {
                id,
                is_error,
                content,
                ..
            },
        ) => json!({
            "type": "tool_result",
            "tool_use_id": id,
            "content": tool_result_text(*is_error, content),
        }),
        (Role::Assistant, Block::Text { text }) => json!({ "type": "text", "text": text }),
        (Role::Assistant, Block::ToolCall { id, name, args, .. }) => json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": args,
        }),
        (_, Block::Ask(ask)) => json!({
            "type": "text",
            "text": ask_text(ask_recipient, ask)
        }),
        (_, Block::Summary { text }) => json!({ "type": "text", "text": text }),
        (
            _,
            Block::ContextSize {
                tokens,
                window,
                compact_at,
            },
        ) => json!({
            "type": "text",
            "text": crate::agent_loop::context_size_line(*tokens, *window, *compact_at)
        }),
        (_, Block::ContextCleared { reason, .. }) => json!({
            "type": "text",
            "text": cleared_text(reason)
        }),
        (
            _,
            Block::ChildEvent {
                child_id,
                kind,
                text,
                ..
            },
        ) => {
            json!({ "type": "text", "text": authored_event_text(child_id, *kind, text) })
        }
        (Role::User, Block::ToolCall { name, .. }) => {
            json!({ "type": "text", "text": format!("[tool call {name}]") })
        }
        (
            Role::Assistant,
            Block::ToolResult {
                is_error, content, ..
            },
        ) => json!({ "type": "text", "text": tool_result_text(*is_error, content) }),
    }
}

fn openai_message(message: &Message, ask_recipient: AskRecipient) -> Value {
    match (&message.role, &message.block) {
        (_, Block::Reasoning { .. }) => unreachable!("a filtered reasoning block"),
        (Role::User, Block::Text { text }) => json!({ "role": "user", "content": text }),
        (
            Role::User,
            Block::ToolResult {
                id,
                is_error,
                content,
                ..
            },
        ) => json!({
            "role": "tool",
            "tool_call_id": id,
            "content": tool_result_text(*is_error, content),
        }),
        (Role::Assistant, Block::Text { text }) => json!({ "role": "assistant", "content": text }),
        (Role::Assistant, Block::ToolCall { id, name, args, .. }) => json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [openai_tool_call(id, name, args)],
        }),
        (_, Block::Ask(ask)) => json!({
            "role": message.role.as_str(),
            "content": ask_text(ask_recipient, ask)
        }),
        (_, Block::Summary { text }) => {
            json!({ "role": message.role.as_str(), "content": text })
        }
        (
            _,
            Block::ContextSize {
                tokens,
                window,
                compact_at,
            },
        ) => {
            json!({
                "role": message.role.as_str(),
                "content": crate::agent_loop::context_size_line(*tokens, *window, *compact_at)
            })
        }
        (_, Block::ContextCleared { reason, .. }) => {
            json!({ "role": message.role.as_str(), "content": cleared_text(reason) })
        }
        (
            _,
            Block::ChildEvent {
                child_id,
                kind,
                text,
                ..
            },
        ) => {
            json!({ "role": message.role.as_str(), "content": authored_event_text(child_id, *kind, text) })
        }
        (Role::User, Block::ToolCall { name, .. }) => {
            json!({ "role": "user", "content": format!("[tool call {name}]") })
        }
        (
            Role::Assistant,
            Block::ToolResult {
                id,
                is_error,
                content,
                ..
            },
        ) => json!({
            "role": "tool",
            "tool_call_id": id,
            "content": tool_result_text(*is_error, content),
        }),
    }
}

/// Tool result content as a provider string; failed calls carry an `Error: `
/// prefix so the model sees the failure.
fn tool_result_text(is_error: bool, content: &Value) -> String {
    let text = match content {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap(),
    };
    if is_error {
        format!("Error: {text}")
    } else {
        text
    }
}

/// A child's authored event as provider text: attributed to the child by
/// session id and kind so the parent does not read the words as its own.
fn authored_event_text(child_id: &str, kind: ChildEventKind, text: &str) -> String {
    let attribution = format!("[{} from child {child_id}]", kind.as_str());
    if text.is_empty() {
        attribution
    } else {
        format!("{attribution}\n{text}")
    }
}

/// The text a cleared-context marker carries. It names the reason and the
/// fresh start, and not the instructions: those stand in the transcript as the
/// row the session continues from, and repeating them would say the same thing
/// twice. The marker is archived with the history it closes, so a request holds
/// one only if something put it back in the window; this keeps it readable
/// either way, and the clients word the reader's line the same.
pub(crate) fn cleared_text(reason: &str) -> String {
    format!("context cleared: {reason} · continuing from a fresh prompt")
}

/// An ask as provider text. The recipient is who the question is for: the
/// user when the thread belongs to a root session, the session's parent when
/// it belongs to a child session. A raised ask names the direct child whose
/// question it carries, so the session reading it knows which child it can
/// message to answer, deny, or cancel the question; its recorded answer is
/// included, so a later wake sees the question was resolved.
fn ask_text(recipient: AskRecipient, ask: &Ask) -> String {
    let questions = render_questions(&ask.questions);
    let mut text = match &ask.child_id {
        Some(child_id) => format!(
            "[question to {}, from child {child_id}] {questions}",
            recipient.as_str()
        ),
        None => format!("[question to {}] {questions}", recipient.as_str()),
    };
    // The answer to the session's own question follows it as a user message,
    // so only a passed-on question shows its answer here.
    if let (Some(answer), Some(_)) = (&ask.answer, &ask.child_id) {
        text.push_str(&format!("\n[user answered: {answer}]"));
    }
    text
}

#[cfg(test)]
mod tests {
    use bosun_common::ask::Question;

    use super::*;

    fn sample_messages() -> Vec<Message> {
        vec![
            Message {
                role: Role::User,
                block: Block::Text {
                    text: "hello".into(),
                },
            },
            Message {
                role: Role::Assistant,
                block: Block::Text { text: "hi".into() },
            },
            Message {
                role: Role::User,
                block: Block::ToolResult {
                    id: "call-1".into(),
                    name: "file_read".into(),
                    is_error: false,
                    content: json!("file content"),
                },
            },
            Message {
                role: Role::User,
                block: Block::ToolResult {
                    id: "call-2".into(),
                    name: "shell".into(),
                    is_error: true,
                    content: json!({ "stderr": "boom" }),
                },
            },
            Message {
                role: Role::Assistant,
                block: Block::ToolCall {
                    id: "call-3".into(),
                    name: "shell".into(),
                    args: json!({ "command": "ls" }),
                    continues_completion: false,
                },
            },
            Message {
                role: Role::User,
                block: Block::Ask(Ask::new(vec![Question::plain("continue?", vec![])])),
            },
            Message {
                role: Role::Assistant,
                block: Block::Summary {
                    text: "did things".into(),
                },
            },
            Message {
                role: Role::User,
                block: Block::ChildEvent {
                    child_id: "child-1".into(),
                    kind: ChildEventKind::Report,
                    text: "sub done".into(),
                    origin: None,
                },
            },
            Message {
                role: Role::User,
                block: Block::ToolCall {
                    id: "call-4".into(),
                    name: "git".into(),
                    args: json!({ "args": ["status"] }),
                    continues_completion: false,
                },
            },
            Message {
                role: Role::Assistant,
                block: Block::ToolResult {
                    id: "call-5".into(),
                    name: "file_write".into(),
                    is_error: false,
                    content: json!({ "ok": true }),
                },
            },
        ]
    }

    fn sample_tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "shell".into(),
                description: "Run a command.".into(),
                schema: json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"],
                }),
            },
            ToolSpec {
                name: "file_read".into(),
                description: "Read a file.".into(),
                schema: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"],
                }),
            },
        ]
    }

    #[test]
    fn anthropic_messages_match_the_provider_shape() {
        let expected = json!({
            "system": "You are Bosun.",
            "messages": [
                { "type": "text", "text": "hello" },
                { "type": "text", "text": "hi" },
                { "type": "tool_result", "tool_use_id": "call-1", "content": "file content" },
                { "type": "tool_result", "tool_use_id": "call-2", "content": "Error: {\"stderr\":\"boom\"}" },
                { "type": "tool_use", "id": "call-3", "name": "shell", "input": { "command": "ls" } },
                { "type": "text", "text": "[question to user] continue?" },
                { "type": "text", "text": "did things" },
                { "type": "text", "text": "[report from child child-1]\nsub done" },
                { "type": "text", "text": "[tool call git]" },
                { "type": "text", "text": "{\"ok\":true}" },
            ],
        });
        assert_eq!(
            anthropic_messages("You are Bosun.", &sample_messages(), AskRecipient::User),
            expected
        );
    }

    #[test]
    fn anthropic_tools_match_the_provider_shape() {
        let expected = json!([
            {
                "name": "shell",
                "description": "Run a command.",
                "input_schema": {
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"],
                },
            },
            {
                "name": "file_read",
                "description": "Read a file.",
                "input_schema": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"],
                },
            },
        ]);
        assert_eq!(anthropic_tools(&sample_tools()), expected);
    }

    #[test]
    fn openai_messages_match_the_provider_shape() {
        let expected = json!([
            { "role": "system", "content": "You are Bosun." },
            { "role": "user", "content": "hello" },
            { "role": "assistant", "content": "hi" },
            { "role": "tool", "tool_call_id": "call-1", "content": "file content" },
            { "role": "tool", "tool_call_id": "call-2", "content": "Error: {\"stderr\":\"boom\"}" },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-3",
                    "type": "function",
                    "function": { "name": "shell", "arguments": "{\"command\":\"ls\"}" },
                }],
            },
            { "role": "user", "content": "[question to user] continue?" },
            { "role": "assistant", "content": "did things" },
            { "role": "user", "content": "[report from child child-1]\nsub done" },
            { "role": "user", "content": "[tool call git]" },
            { "role": "tool", "tool_call_id": "call-5", "content": "{\"ok\":true}" },
        ]);
        assert_eq!(
            openai_messages("You are Bosun.", &sample_messages(), AskRecipient::User),
            expected
        );
    }

    #[test]
    fn openai_tools_match_the_provider_shape() {
        let expected = json!([
            {
                "type": "function",
                "function": {
                    "name": "shell",
                    "description": "Run a command.",
                    "parameters": {
                        "type": "object",
                        "properties": { "command": { "type": "string" } },
                        "required": ["command"],
                    },
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "file_read",
                    "description": "Read a file.",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"],
                    },
                },
            },
        ]);
        assert_eq!(openai_tools(&sample_tools()), expected);
    }

    #[test]
    fn authored_events_render_their_kind_and_attribution() {
        let message = |kind: ChildEventKind, text: &str| Message {
            role: Role::User,
            block: Block::ChildEvent {
                child_id: "child-1".into(),
                kind,
                text: text.into(),
                origin: None,
            },
        };

        let anthropic = |message: &Message| {
            anthropic_messages("", std::slice::from_ref(message), AskRecipient::User)
        };
        assert_eq!(
            anthropic(&message(ChildEventKind::Report, "done")),
            json!({ "messages": [
                { "type": "text", "text": "[report from child child-1]\ndone" }
            ] })
        );
        assert_eq!(
            anthropic(&message(ChildEventKind::Ask, "may I push?")),
            json!({ "messages": [
                { "type": "text", "text": "[ask from child child-1]\nmay I push?" }
            ] })
        );
        assert_eq!(
            anthropic(&message(ChildEventKind::Failure, "")),
            json!({ "messages": [
                { "type": "text", "text": "[failure from child child-1]" }
            ] })
        );

        let openai = |message: &Message| {
            openai_messages("", std::slice::from_ref(message), AskRecipient::User)
        };
        assert_eq!(
            openai(&message(ChildEventKind::Report, "done")),
            json!([{
                "role": "user",
                "content": "[report from child child-1]\ndone"
            }])
        );
    }

    #[test]
    fn an_empty_system_prompt_is_omitted() {
        // A summarizer call sends no system prompt; hosted APIs reject a
        // system message without content, so the empty prompt must not appear
        // in the serialized request.
        let message = Message {
            role: Role::User,
            block: Block::Text {
                text: "hello".into(),
            },
        };
        let messages = std::slice::from_ref(&message);
        assert_eq!(
            anthropic_messages("", messages, AskRecipient::User),
            json!({ "messages": [{ "type": "text", "text": "hello" }] })
        );
        assert_eq!(
            openai_messages("", messages, AskRecipient::User),
            json!([{ "role": "user", "content": "hello" }])
        );
    }

    #[test]
    fn a_bound_ask_names_its_child_and_a_plain_ask_does_not() {
        let ask = |child_id: Option<&str>| Message {
            role: Role::Assistant,
            block: Block::Ask(Ask {
                child_id: child_id.map(String::from),
                answer: None,
                origin: None,
                ..Ask::new(vec![Question::plain(
                    "may I push?",
                    vec!["yes".into(), "no".into()],
                )])
            }),
        };

        let anthropic = |message: &Message| {
            anthropic_messages("", std::slice::from_ref(message), AskRecipient::User)
        };
        assert_eq!(
            anthropic(&ask(Some("child-1"))),
            json!({ "messages": [
                { "type": "text", "text": "[question to user, from child child-1] may I push?\n- yes\n- no" }
            ] })
        );
        assert_eq!(
            anthropic(&ask(None)),
            json!({ "messages": [
                { "type": "text", "text": "[question to user] may I push?\n- yes\n- no" }
            ] })
        );

        let openai = |message: &Message| {
            openai_messages("", std::slice::from_ref(message), AskRecipient::User)
        };
        assert_eq!(
            openai(&ask(Some("child-1"))),
            json!([{
                "role": "assistant",
                "content": "[question to user, from child child-1] may I push?\n- yes\n- no"
            }])
        );
    }

    #[test]
    fn a_recorded_answer_is_visible_in_later_serialized_asks() {
        // The mechanical answer route records the user's words on the
        // surfaced Ask block, so a later wake reads the question as resolved
        // instead of dangling.
        let message = Message {
            role: Role::Assistant,
            block: Block::Ask(Ask {
                child_id: Some("child-1".into()),
                answer: Some("yes, push to main".into()),
                origin: None,
                ..Ask::new(vec![Question::plain("may I push?", vec!["yes".into()])])
            }),
        };

        let anthropic = anthropic_messages("", std::slice::from_ref(&message), AskRecipient::User);
        assert_eq!(
            anthropic,
            json!({ "messages": [{
                "type": "text",
                "text": "[question to user, from child child-1] may I push?\n- yes\n[user answered: yes, push to main]"
            }] })
        );
        let openai = openai_messages("", std::slice::from_ref(&message), AskRecipient::User);
        assert_eq!(
            openai,
            json!([{
                "role": "assistant",
                "content": "[question to user, from child child-1] may I push?\n- yes\n[user answered: yes, push to main]"
            }])
        );
    }

    #[test]
    fn a_childs_own_ask_is_rendered_as_a_question_to_its_parent() {
        // A child session's ask goes to its parent, never to the user, so the
        // resumed child reads its own question as addressed to the parent.
        let ask = Message {
            role: Role::Assistant,
            block: Block::Ask(Ask {
                child_id: None,
                answer: None,
                origin: None,
                ..Ask::new(vec![Question::plain(
                    "may I push?",
                    vec!["yes".into(), "no".into()],
                )])
            }),
        };

        let anthropic = anthropic_messages("", std::slice::from_ref(&ask), AskRecipient::Parent);
        assert_eq!(
            anthropic,
            json!({ "messages": [
                { "type": "text", "text": "[question to parent] may I push?\n- yes\n- no" }
            ] })
        );
        let openai = openai_messages("", std::slice::from_ref(&ask), AskRecipient::Parent);
        assert_eq!(
            openai,
            json!([{
                "role": "assistant",
                "content": "[question to parent] may I push?\n- yes\n- no"
            }])
        );
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            block: Block::Text { text: text.into() },
        }
    }

    fn thinking(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            block: Block::Reasoning { text: text.into() },
        }
    }

    fn tool_call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            block: Block::ToolCall {
                id: id.into(),
                name: "shell".into(),
                args: json!({ "command": "ls" }),
                continues_completion: false,
            },
        }
    }

    fn tool_result(id: &str) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: id.into(),
                name: "shell".into(),
                is_error: false,
                content: json!("out"),
            },
        }
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            block: Block::Text { text: text.into() },
        }
    }

    #[test]
    fn thinking_rides_on_the_assistant_messages_of_its_turn() {
        // DeepSeek rejects an in-flight turn whose assistant messages do not
        // carry the reasoning back, and rejects a reasoning-only assistant
        // message, so the block must not serialize as a message of its own.
        // A tool result is not an assistant message and carries none.
        let messages = vec![
            user("go"),
            thinking("plan it"),
            tool_call("c1"),
            tool_result("c1"),
            assistant("done"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 4);
        assert_eq!(out[0]["reasoning_content"], Value::Null);
        assert_eq!(out[1]["reasoning_content"], json!("plan it"));
        assert_eq!(out[2]["role"], json!("tool"));
        assert_eq!(out[2]["reasoning_content"], Value::Null);
        // Still the same turn: the reply after the tool result needs it too.
        assert_eq!(out[3]["reasoning_content"], json!("plan it"));
    }

    fn continuing_call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            block: Block::ToolCall {
                id: id.into(),
                name: "shell".into(),
                args: json!({ "command": "ls" }),
                continues_completion: true,
            },
        }
    }

    #[test]
    fn an_assistant_message_in_flight_without_thinking_is_filled() {
        // deepseek-v4.1-flash returns some completions with no reasoning and
        // then rejects the next one for not carrying any, so the turn in
        // flight must always present the field, on every completion in it.
        let messages = vec![
            user("go"),
            assistant("reading it"),
            tool_call("c1"),
            tool_result("c1"),
            assistant("done"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out[1]["reasoning_content"], json!(" "));
        assert_eq!(
            out[2]["reasoning_content"],
            Value::Null,
            "a tool result carries none"
        );
        assert_eq!(out[3]["reasoning_content"], json!(" "));
    }

    #[test]
    fn a_completion_goes_back_as_one_assistant_message() {
        // Sent as a reply message and one message per call, every earlier
        // turn shows the model a message that announces work and ends, and
        // the model copies it.
        let messages = vec![
            user("go"),
            assistant("reading both"),
            tool_call("c1"),
            tool_result("c1"),
            continuing_call("c2"),
            tool_result("c2"),
            assistant("done"),
        ];
        let call = |id: &str| {
            json!({
                "id": id,
                "type": "function",
                "function": { "name": "shell", "arguments": "{\"command\":\"ls\"}" },
            })
        };
        assert_eq!(
            openai_messages("", &messages, AskRecipient::User),
            json!([
                { "role": "user", "content": "go" },
                {
                    "role": "assistant",
                    "content": "reading both",
                    "tool_calls": [call("c1"), call("c2")],
                    "reasoning_content": " ",
                },
                { "role": "tool", "tool_call_id": "c1", "content": "out" },
                { "role": "tool", "tool_call_id": "c2", "content": "out" },
                { "role": "assistant", "content": "done", "reasoning_content": " " },
            ])
        );
    }

    #[test]
    fn a_completion_without_text_still_carries_all_its_calls() {
        let messages = vec![
            user("go"),
            tool_call("c1"),
            tool_result("c1"),
            continuing_call("c2"),
            tool_result("c2"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 4);
        assert_eq!(out[1]["content"], Value::Null);
        assert_eq!(out[1]["tool_calls"][0]["id"], json!("c1"));
        assert_eq!(out[1]["tool_calls"][1]["id"], json!("c2"));
        assert_eq!(out[2]["tool_call_id"], json!("c1"));
        assert_eq!(out[3]["tool_call_id"], json!("c2"));
    }

    #[test]
    fn a_call_without_the_flag_opens_the_next_completion() {
        // The model wrote c2 after it read c1's result, so c2 must not read
        // as a call made alongside c1. A call stored before the flag existed
        // reads the same way.
        let messages = vec![
            user("go"),
            tool_call("c1"),
            tool_result("c1"),
            tool_call("c2"),
            tool_result("c2"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant", "tool"]);
        assert_eq!(out[1]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(out[3]["tool_calls"][0]["id"], json!("c2"));
    }

    #[test]
    fn a_message_between_calls_ends_the_completion() {
        // A user message that landed mid-completion stays where it is rather
        // than being moved past the completion's later calls.
        let messages = vec![
            user("go"),
            tool_call("c1"),
            tool_result("c1"),
            user("also check the tests"),
            continuing_call("c2"),
            tool_result("c2"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["user", "assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(out[4]["tool_calls"][0]["id"], json!("c2"));
    }

    #[test]
    fn a_completions_thinking_is_sent_once() {
        let messages = vec![
            user("go"),
            thinking("plan it"),
            assistant("reading both"),
            tool_call("c1"),
            tool_result("c1"),
            continuing_call("c2"),
            tool_result("c2"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 4);
        assert_eq!(out[1]["reasoning_content"], json!("plan it"));
        assert_eq!(out[2]["reasoning_content"], Value::Null);
        assert_eq!(out[3]["reasoning_content"], Value::Null);
    }

    #[test]
    fn a_completed_turn_is_not_filled() {
        let messages = vec![user("go"), assistant("done"), user("again")];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out[1]["reasoning_content"], Value::Null);
        assert_eq!(out[2]["role"], json!("user"));
    }

    #[test]
    fn a_completed_turn_carries_no_thinking() {
        // The requirement covers the turn in flight. Once the user speaks
        // again the model has discarded its thinking, and an earlier turn
        // that never had a Reasoning block must not borrow a later one.
        let messages = vec![
            user("go"),
            thinking("plan it"),
            assistant("done"),
            user("again"),
            assistant("sure"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 4);
        assert_eq!(out[1]["reasoning_content"], json!("plan it"));
        // out[3] closes the new turn, so it is filled rather than left bare.
        assert_eq!(out[3]["reasoning_content"], json!(" "));
    }

    #[test]
    fn a_later_completions_thinking_replaces_an_earlier_one() {
        let messages = vec![
            user("go"),
            thinking("first"),
            tool_call("c1"),
            tool_result("c1"),
            thinking("second"),
            assistant("done"),
        ];
        let value = openai_messages("", &messages, AskRecipient::User);
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out[1]["reasoning_content"], json!("first"));
        assert_eq!(out[3]["reasoning_content"], json!("second"));
    }

    #[test]
    fn anthropic_drops_a_reasoning_block() {
        // Anthropic accepts thinking back only as a signed `thinking` block,
        // and the transcript does not carry the signature.
        let messages = vec![user("go"), thinking("plan it"), assistant("done")];
        assert_eq!(
            anthropic_messages("", &messages, AskRecipient::User),
            json!({ "messages": [
                { "type": "text", "text": "go" },
                { "type": "text", "text": "done" },
            ] })
        );
    }

    #[test]
    fn the_session_context_joins_a_final_tool_result() {
        let mut value = openai_messages(
            "",
            &[user("go"), tool_call("c1"), tool_result("c1")],
            AskRecipient::User,
        );
        append_openai_session_context(&mut value, "[session context] todos");
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 3, "no message is added");
        assert_eq!(out[2]["role"], json!("tool"));
        assert_eq!(out[2]["content"], json!("out\n\n[session context] todos"));
    }

    #[test]
    fn the_session_context_joins_a_final_user_message() {
        let mut value = openai_messages("", &[user("go")], AskRecipient::User);
        append_openai_session_context(&mut value, "[session context] todos");

        assert_eq!(
            value,
            json!([{ "role": "user", "content": "go\n\n[session context] todos" }])
        );
    }

    #[test]
    fn the_session_context_after_a_final_summary_joins_the_input_before_it() {
        // Compaction appends the session's summary, an assistant message, at
        // the end of the thread. A user message after it would start a turn
        // nobody asked for.
        let summary = Message {
            role: Role::Assistant,
            block: Block::Summary {
                text: "did things".into(),
            },
        };
        let mut value = openai_messages(
            "",
            &[user("go"), tool_call("c1"), tool_result("c1"), summary],
            AskRecipient::User,
        );
        append_openai_session_context(&mut value, "[session context] todos");
        let out = value.as_array().expect("messages serialize as an array");

        assert_eq!(out.len(), 4, "no message is added");
        assert_eq!(out[2]["content"], json!("out\n\n[session context] todos"));
        assert_eq!(out[3]["content"], json!("did things"));
    }

    #[test]
    fn the_session_context_with_no_input_message_is_a_user_message() {
        let mut value = openai_messages("", &[assistant("hello")], AskRecipient::User);
        append_openai_session_context(&mut value, "[session context] todos");

        assert_eq!(
            value,
            json!([
                { "role": "assistant", "content": "hello" },
                { "role": "user", "content": "[session context] todos" },
            ])
        );
    }

    #[test]
    fn the_anthropic_session_context_is_the_final_text_block() {
        let mut value = anthropic_messages("", &[user("go")], AskRecipient::User);
        append_anthropic_session_context(&mut value["messages"], "[session context] todos");

        assert_eq!(
            value["messages"],
            json!([
                { "type": "text", "text": "go" },
                { "type": "text", "text": "[session context] todos" },
            ])
        );
    }

    #[test]
    fn the_thread_before_the_session_context_is_unchanged() {
        // The provider caches the request's prefix, so everything before the
        // last message must serialize the same with and without the context.
        let messages = vec![user("go"), tool_call("c1"), tool_result("c1")];
        let plain = openai_messages("system", &messages, AskRecipient::User);
        let mut with_context = plain.clone();
        append_openai_session_context(&mut with_context, "[session context] todos");

        let plain = plain.as_array().unwrap();
        let with_context = with_context.as_array().unwrap();
        assert_eq!(
            plain[..plain.len() - 1],
            with_context[..with_context.len() - 1]
        );
    }

    #[test]
    fn the_answer_to_a_sessions_own_ask_is_not_repeated_on_the_ask() {
        // The answer follows the ask as the next user message.
        let message = Message {
            role: Role::Assistant,
            block: Block::Ask(Ask {
                answer: Some("yes".into()),
                ..Ask::new(vec![Question::plain("may I push?", vec![])])
            }),
        };
        let anthropic = anthropic_messages("", std::slice::from_ref(&message), AskRecipient::User);
        assert_eq!(
            anthropic["messages"][0]["text"],
            "[question to user] may I push?"
        );
    }
}
