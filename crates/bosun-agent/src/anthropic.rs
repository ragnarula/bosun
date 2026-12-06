//! Anthropic Messages API adapter: serializes the canonical call and parses
//! the streamed response back into [`StreamEvent`]s.

use std::collections::BTreeMap;

use futures_util::stream::BoxStream;
use serde_json::Value;
use serde_json::json;
use tracing::debug;

use crate::provider::Provider;
use crate::provider::ProviderAdapter;
use crate::provider::ProviderCall;
use crate::provider::ProviderError;
use crate::provider::StopReason;
use crate::provider::StreamEvent;
use crate::provider::json_shape;
use crate::provider::messages_url;
use crate::serialize::anthropic_messages;
use crate::serialize::anthropic_tools;
use crate::serialize::append_anthropic_session_context;
use crate::sse::SseEvent;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Anthropic adapter. `base_url` is the provider root; the adapter appends
/// `/v1/messages`.
pub struct Anthropic {
    inner: ProviderAdapter,
    max_output_tokens: u32,
    thinking_budget_tokens: Option<u32>,
}

impl Anthropic {
    pub fn new(
        client: reqwest::Client,
        model: &str,
        api_key: &str,
        base_url: Option<&str>,
        max_output_tokens: u32,
        thinking_budget_tokens: Option<u32>,
    ) -> Self {
        Self {
            inner: ProviderAdapter::new(client, model, api_key, base_url, DEFAULT_BASE_URL),
            max_output_tokens,
            thinking_budget_tokens,
        }
    }

    fn request_body(&self, call: &ProviderCall<'_>) -> Value {
        let mut body = anthropic_messages(call.system, &call.messages, call.ask_recipient);
        if let Some(context) = call.session_context {
            append_anthropic_session_context(&mut body["messages"], context);
        }
        body["model"] = json!(call.model);
        body["max_tokens"] = json!(call.max_tokens);
        body["stream"] = json!(true);
        body["tools"] = anthropic_tools(&call.tools);
        if let Some(budget) = self.thinking_budget_tokens {
            // Anthropic requires max_tokens to exceed the thinking budget, so
            // clamp the budget to leave at least one token for the reply.
            let max = call.max_tokens.saturating_sub(1);
            let budget = budget.min(max) as u64;
            if budget > 0 {
                body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            }
        }
        body
    }
}

impl Provider for Anthropic {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn model(&self) -> &str {
        &self.inner.model
    }

    fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens
    }

    fn thinking_budget(&self) -> Option<u32> {
        self.thinking_budget_tokens
    }

    fn chat_stream<'a>(
        &'a self,
        call: ProviderCall<'a>,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let request = self
            .inner
            .client
            .post(messages_url(&self.inner.base_url, "messages"))
            .header("x-api-key", &self.inner.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&self.request_body(&call));
        crate::provider::chat_stream(request, AnthropicParser::default(), parse_event)
    }
}

/// Token counts, the stop reason and the started tool calls carried between
/// SSE events.
#[derive(Default)]
struct AnthropicParser {
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    output_tokens: u64,
    stop_reason: Option<String>,
    /// Tool calls that have started, by the index of their `content_block`.
    /// Held in index order, so a stream that never finishes a call still emits
    /// the calls in ascending block index.
    tool_starts: BTreeMap<usize, ToolStart>,
}

/// A tool call whose `content_block_start` has arrived and whose delta has not
/// been emitted: the identity the delta carries, and the input the start block
/// held.
#[derive(Default)]
struct ToolStart {
    id: Option<String>,
    name: Option<String>,
    /// The start block's input as JSON, `{}` when it carries none. Arguments
    /// that arrive as deltas are the call's arguments and this is dropped: the
    /// loop appends each delta to the arguments it holds, so emitting the input
    /// as well would make invalid JSON.
    input: String,
}

/// The events for a tool call that sent no argument delta: the call is emitted
/// with the input its start block held, `{}` for a tool that takes none, so the
/// loop makes the call instead of ending the turn as if the model had called
/// nothing.
fn flush_tool_start(parser: &mut AnthropicParser, index: usize) -> Vec<StreamEvent> {
    let Some(start) = parser.tool_starts.remove(&index) else {
        return Vec::new();
    };
    vec![StreamEvent::ToolCallDelta {
        index,
        id: start.id,
        name: start.name,
        args_delta: start.input,
    }]
}

/// Logs a usage block the adapter cannot read: every count in one reads as
/// zero, so a call whose usage arrives in another shape looks free.
fn log_unread_usage(usage: &Value) {
    if !usage.is_null() && !usage.is_object() {
        debug!(
            msg = "anthropic usage is not an object; the counts read as zero",
            shape = json_shape(usage),
        );
    }
}

/// Turn one SSE event into [`StreamEvent`]s. An event the parser does not
/// understand is dropped with a debug line naming its shape, so a call the
/// stream carried in a shape the adapter does not read can be found in the
/// logs. The kinds the adapter drops on purpose stay quiet: the `ping`
/// heartbeat, the text and thinking block starts, and the thinking and
/// signature deltas.
fn parse_event(
    event: &SseEvent,
    parser: &mut AnthropicParser,
) -> Result<Vec<StreamEvent>, ProviderError> {
    let data: Value = serde_json::from_str(&event.data).map_err(|error| ProviderError::Parse {
        detail: format!("anthropic event data is not JSON: {error}"),
    })?;
    let Some(kind) = data["type"].as_str() else {
        // The heartbeat can arrive as the SSE event name alone, with data the
        // adapter has no use for.
        if event.event.as_deref() != Some("ping") {
            debug!(
                msg = "anthropic event carries no type; dropped",
                sse_event = ?event.event,
            );
        }
        return Ok(Vec::new());
    };
    match kind {
        "message_start" => {
            let usage = &data["message"]["usage"];
            log_unread_usage(usage);
            // Anthropic's `input_tokens` leaves out the tokens it read from
            // or wrote to its cache. They are added back so `input_tokens`
            // counts every input token, as it does for the other adapters.
            let cache_read = usage["cache_read_input_tokens"].as_u64();
            let cache_write = usage["cache_creation_input_tokens"].as_u64();
            parser.input_tokens = usage["input_tokens"].as_u64().unwrap_or(0)
                + cache_read.unwrap_or(0)
                + cache_write.unwrap_or(0);
            parser.cached_input_tokens = cache_read;
            Ok(Vec::new())
        }
        "content_block_start" => {
            let block = &data["content_block"];
            match block["type"].as_str() {
                Some("tool_use") => {
                    let index = data["index"].as_u64().unwrap_or(0) as usize;
                    let id = block["id"].as_str().map(str::to_string);
                    let name = block["name"].as_str().map(str::to_string);
                    // The start block holds the whole input, or `{}` when the
                    // arguments arrive as deltas instead.
                    let input = if block["input"].is_object() {
                        block["input"].to_string()
                    } else {
                        "{}".to_string()
                    };
                    parser
                        .tool_starts
                        .insert(index, ToolStart { id, name, input });
                }
                // A text or thinking block carries nothing of its own: its
                // content arrives as deltas. A redacted thinking block is what
                // the provider sends in place of thinking it withheld, and it
                // carries nothing to read either.
                Some("text" | "thinking" | "redacted_thinking") => {}
                block_type => {
                    debug!(
                        msg = "anthropic content block type is not read; dropped",
                        block_type = ?block_type,
                    );
                }
            }
            Ok(Vec::new())
        }
        "content_block_stop" => {
            let index = data["index"].as_u64().unwrap_or(0) as usize;
            Ok(flush_tool_start(parser, index))
        }
        "content_block_delta" => {
            let index = data["index"].as_u64().unwrap_or(0) as usize;
            let delta = &data["delta"];
            match delta["type"].as_str() {
                Some("text_delta") => {
                    let text = &delta["text"];
                    let Some(text) = text.as_str() else {
                        // A text delta that is not a string is dropped, and the
                        // reply reads shorter than the model sent it.
                        if !text.is_null() {
                            debug!(
                                msg = "anthropic text delta is not a string; dropped",
                                index,
                                shape = json_shape(text),
                            );
                        }
                        return Ok(Vec::new());
                    };
                    if text.is_empty() {
                        return Ok(Vec::new());
                    }
                    Ok(vec![StreamEvent::TextDelta(text.to_string())])
                }
                Some("input_json_delta") => {
                    // The deltas are the call's arguments, so the entry and the
                    // input its start block held stop here.
                    let start = parser.tool_starts.remove(&index).unwrap_or_default();
                    let partial = &delta["partial_json"];
                    // A fragment that is not a string reads as no fragment at
                    // all: the call then runs with the arguments the remaining
                    // fragments parse to, which may be valid JSON the model
                    // never sent.
                    if !partial.is_null() && partial.as_str().is_none() {
                        debug!(
                            msg = "anthropic tool argument fragment is not a string; dropped",
                            index,
                            shape = json_shape(partial),
                        );
                    }
                    let args_delta = partial.as_str().unwrap_or_default().to_string();
                    if start.id.is_none() && start.name.is_none() && args_delta.is_empty() {
                        Ok(Vec::new())
                    } else {
                        Ok(vec![StreamEvent::ToolCallDelta {
                            index,
                            id: start.id,
                            name: start.name,
                            args_delta,
                        }])
                    }
                }
                // The adapter never forwards thinking: only the reply text
                // reaches the loop, so these deltas carry nothing for it.
                Some("thinking_delta" | "signature_delta") => Ok(Vec::new()),
                delta_type => {
                    debug!(
                        msg = "anthropic content delta type is not read; dropped",
                        index,
                        delta_type = ?delta_type,
                    );
                    Ok(Vec::new())
                }
            }
        }
        "message_delta" => {
            let usage = &data["usage"];
            log_unread_usage(usage);
            parser.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
            if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                parser.stop_reason = Some(reason.to_string());
            }
            Ok(Vec::new())
        }
        "message_stop" => {
            let stop_reason = match parser.stop_reason.as_deref() {
                Some("end_turn") => StopReason::StopResponse,
                Some("max_tokens") => StopReason::MaxTokens,
                _ => StopReason::Other,
            };
            let mut events = Vec::new();
            // A tool block the stream never stopped still emits its call, so
            // the flush at the end of the message leaves no started call
            // behind.
            while let Some((&index, _)) = parser.tool_starts.first_key_value() {
                events.extend(flush_tool_start(parser, index));
            }
            events.push(StreamEvent::Stop {
                input_tokens: parser.input_tokens,
                cached_input_tokens: parser.cached_input_tokens,
                output_tokens: parser.output_tokens,
                stop_reason,
            });
            Ok(events)
        }
        "error" => {
            let message = data["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| "unknown error".to_string());
            Err(ProviderError::Parse { detail: message })
        }
        // `ping` keeps the connection open and carries nothing for the turn.
        "ping" => Ok(Vec::new()),
        kind => {
            debug!(
                msg = "anthropic event type is not read; dropped",
                kind = %kind,
                sse_event = ?event.event,
            );
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;
    use futures_util::StreamExt;
    use serde_json::json;

    use super::*;
    use crate::test_support::FakeProvider;
    use crate::test_support::assert_non_200_is_an_error_item;
    use crate::test_support::collect_stream;
    use crate::test_support::provider_call;
    use crate::test_support::sse_response;

    fn sse(name: &'static str, data: Value) -> SseEvent {
        SseEvent {
            event: Some(name.into()),
            data: data.to_string(),
        }
    }

    #[tokio::test]
    async fn request_headers_and_body_match_the_provider_shape() {
        let server = FakeProvider::start(|_| sse_response(&[])).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );
        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert!(events.is_empty());

        let captured = server.captured();
        assert_eq!(captured.path, "/v1/messages");
        assert_eq!(captured.headers["x-api-key"], "sk-test");
        assert_eq!(captured.headers["anthropic-version"], "2023-06-01");
        let body = captured.body;
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "You are Bosun.");
        assert_eq!(
            body["messages"],
            json!([{ "type": "text", "text": "hello" }])
        );
        assert_eq!(body["tools"][0]["name"], "shell");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn thinking_budget_is_sent_and_clamped_below_max_tokens() {
        let fitted = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            None,
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            Some(50),
        );
        let body = fitted.request_body(&provider_call("claude-test"));
        assert_eq!(body["thinking"]["type"].as_str(), Some("enabled"));
        assert_eq!(body["thinking"]["budget_tokens"].as_u64(), Some(50));

        // The call's max_tokens is 100, so a larger budget leaves room for a
        // reply by being clamped below it, as Anthropic requires.
        let capped = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            None,
            100,
            Some(10_000),
        );
        let body = capped.request_body(&provider_call("claude-test"));
        assert_eq!(body["thinking"]["budget_tokens"].as_u64(), Some(99));
    }

    #[tokio::test]
    async fn streams_text_and_tool_call_deltas_to_stop() {
        let server_events = vec![
            sse("ping", json!({ "type": "ping" })),
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 25, "output_tokens": 1 } },
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "" },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "Hel" },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "lo" },
                }),
            ),
            sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "shell",
                        "input": {},
                    },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"command\":" },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "input_json_delta", "partial_json": "\"ls\"}" },
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 30 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::TextDelta("lo".into()),
                StreamEvent::ToolCallDelta {
                    index: 1,
                    id: Some("toolu_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"command\":".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 1,
                    id: None,
                    name: None,
                    args_delta: "\"ls\"}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 25,
                    cached_input_tokens: None,
                    output_tokens: 30,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_tool_use_whose_whole_input_arrives_in_the_start_block_is_emitted() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 25, "output_tokens": 1 } },
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "shell",
                        "input": { "command": "ls" },
                    },
                }),
            ),
            sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 12 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("toolu_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"command\":\"ls\"}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 25,
                    cached_input_tokens: None,
                    output_tokens: 12,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_tool_use_that_streams_no_arguments_is_emitted_with_empty_arguments() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 25, "output_tokens": 1 } },
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "shell",
                        "input": {},
                    },
                }),
            ),
            sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 12 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("toolu_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 25,
                    cached_input_tokens: None,
                    output_tokens: 12,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn an_argument_delta_after_a_whole_input_start_is_the_call() {
        let server_events = vec![
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "shell",
                        "input": { "command": "ls" },
                    },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"command\":" },
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": "\"ls\"}" },
                }),
            ),
            sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        let deltas: Vec<StreamEvent> = events
            .into_iter()
            .filter(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .collect();
        assert_eq!(
            deltas,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("toolu_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"command\":".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    args_delta: "\"ls\"}".into(),
                },
            ],
            "the deltas are the call's arguments, and the start block's input is not emitted as well"
        );
    }

    #[tokio::test]
    async fn a_tool_use_block_the_stream_never_stopped_is_emitted_at_the_end() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 25, "output_tokens": 1 } },
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "shell",
                        "input": {},
                    },
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 12 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("toolu_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 25,
                    cached_input_tokens: None,
                    output_tokens: 12,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_stop_reason_of_end_turn_reports_a_clean_finish() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 3, "output_tokens": 0 } },
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "end_turn" },
                    "usage": { "output_tokens": 7 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![StreamEvent::Stop {
                input_tokens: 3,
                cached_input_tokens: None,
                output_tokens: 7,
                stop_reason: StopReason::StopResponse,
            }]
        );
    }

    #[tokio::test]
    async fn a_stop_reason_of_max_tokens_reports_a_truncation() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 3, "output_tokens": 0 } },
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "max_tokens" },
                    "usage": { "output_tokens": 7 },
                }),
            ),
            sse("message_stop", json!({ "type": "message_stop" })),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("claude-test")).await;
        assert_eq!(
            events,
            vec![StreamEvent::Stop {
                input_tokens: 3,
                cached_input_tokens: None,
                output_tokens: 7,
                stop_reason: StopReason::MaxTokens,
            }]
        );
    }

    #[test]
    fn cache_reads_and_writes_count_as_input_and_reads_count_as_cached() {
        // Anthropic's `input_tokens` leaves the cached tokens out.
        let mut parser = AnthropicParser::default();
        let start = sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": { "usage": {
                    "input_tokens": 10,
                    "cache_read_input_tokens": 4000,
                    "cache_creation_input_tokens": 200,
                    "output_tokens": 1,
                } },
            }),
        );
        parse_event(&start, &mut parser).expect("message_start parses");
        let stop = parse_event(
            &sse("message_stop", json!({ "type": "message_stop" })),
            &mut parser,
        )
        .expect("message_stop parses");
        assert!(matches!(
            stop.last(),
            Some(StreamEvent::Stop {
                input_tokens: 4210,
                cached_input_tokens: Some(4000),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn non_200_becomes_an_error_item() {
        let server = FakeProvider::start(|_| {
            (axum::http::StatusCode::BAD_REQUEST, "bad request").into_response()
        })
        .await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        assert_non_200_is_an_error_item(&provider, provider_call("claude-test")).await;
    }

    #[tokio::test]
    async fn mid_stream_error_becomes_a_parse_error() {
        let server_events = vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 3, "output_tokens": 0 } },
                }),
            ),
            sse(
                "error",
                json!({
                    "type": "error",
                    "error": { "type": "overloaded_error", "message": "Overloaded" },
                }),
            ),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = Anthropic::new(
            reqwest::Client::new(),
            "claude-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let mut stream = provider.chat_stream(provider_call("claude-test")).unwrap();
        let item = stream.next().await.unwrap();
        assert!(matches!(item, Err(ProviderError::Parse { detail }) if detail == "Overloaded"));
    }
}
