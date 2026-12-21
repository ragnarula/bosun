//! OpenAI Chat Completions adapter: serializes the canonical call and parses
//! the streamed response back into [`StreamEvent`]s.

use bosun_common::types::ReasoningEffort;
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
use crate::serialize::append_openai_session_context;
use crate::serialize::openai_messages;
use crate::serialize::openai_tools;
use crate::sse::SseEvent;

const DEFAULT_BASE_URL: &str = "https://api.openai.com";

/// OpenAI adapter. `base_url` is the provider root; the adapter appends
/// `/v1/chat/completions`.
pub struct OpenAi {
    inner: ProviderAdapter,
    max_output_tokens: u32,
    /// Sent as `reasoning_effort` when set; otherwise the provider's default
    /// applies.
    reasoning_effort: Option<ReasoningEffort>,
}

impl OpenAi {
    pub fn new(
        client: reqwest::Client,
        model: &str,
        api_key: &str,
        base_url: Option<&str>,
        max_output_tokens: u32,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Self {
        Self {
            inner: ProviderAdapter::new(client, model, api_key, base_url, DEFAULT_BASE_URL),
            max_output_tokens,
            reasoning_effort,
        }
    }

    fn request_body(&self, call: &ProviderCall<'_>) -> Value {
        let mut messages = openai_messages(call.system, &call.messages, call.ask_recipient);
        if let Some(context) = call.session_context {
            append_openai_session_context(&mut messages, context);
        }
        let mut body = json!({
            "model": call.model,
            "max_tokens": call.max_tokens,
            "stream": true,
            "messages": messages,
            "tools": openai_tools(&call.tools),
            "stream_options": { "include_usage": true },
        });
        if let Some(effort) = self.reasoning_effort {
            body["reasoning_effort"] = json!(effort.as_str());
        }
        body
    }
}

impl Provider for OpenAi {
    fn name(&self) -> &str {
        "openai"
    }

    fn model(&self) -> &str {
        &self.inner.model
    }

    fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens
    }

    fn chat_stream<'a>(
        &'a self,
        call: ProviderCall<'a>,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let request = self
            .inner
            .client
            .post(messages_url(&self.inner.base_url, "chat/completions"))
            .bearer_auth(&self.inner.api_key)
            .json(&self.request_body(&call));
        crate::provider::chat_stream(request, OpenAiParser::default(), parse_event)
    }
}

/// Token counts, the terminal reason and the stop guard shared by the usage
/// chunk and the `[DONE]` marker, so a completion emits exactly one
/// [`StreamEvent::Stop`].
#[derive(Default)]
struct OpenAiParser {
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    output_tokens: u64,
    finish_reason: Option<String>,
    stopped: bool,
}

impl OpenAiParser {
    fn stop(&mut self) -> Option<StreamEvent> {
        if self.stopped {
            return None;
        }
        self.stopped = true;
        // `stop`, `length` and `tool_calls` are the reasons the adapter reads:
        // `tool_calls` ends a completion that made calls, which is what most
        // turns do, so a turn with a call stays quiet. Any other reason, and a
        // completion that named none at all, maps to the catch-all, which ends
        // the turn as an ordinary stop; naming it is what tells a completion
        // cut short from a finished one.
        match self.finish_reason.as_deref() {
            Some("stop" | "length" | "tool_calls") => {}
            reason => debug!(
                msg = "openai finish reason maps to the catch-all",
                finish_reason = ?reason,
            ),
        }
        let stop_reason = match self.finish_reason.as_deref() {
            Some("stop") => StopReason::StopResponse,
            Some("length") => StopReason::MaxTokens,
            _ => StopReason::Other,
        };
        Some(StreamEvent::Stop {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            output_tokens: self.output_tokens,
            stop_reason,
        })
    }
}

/// Turn one SSE chunk into [`StreamEvent`]s. The `[DONE]` marker and the
/// final usage chunk both stop the completion; empty deltas are skipped.
/// A chunk may carry text, tool call fragments, one per index, or both.
///
/// A field the adapter does not read — text or reasoning in a shape that is
/// not a string, tool calls that are not an array, a call carrying nothing —
/// is dropped with a debug line naming its shape, so a call the stream sent in
/// a shape the adapter cannot read can be found in the logs.
///
/// A usage chunk is parsed like any other before its stop is emitted. The
/// Vercel AI Gateway carries `usage`, `finish_reason` and the turn's last
/// delta on one chunk, so returning at the counts drops the finish reason for
/// every completion it serves: `length` then reads as an ordinary stop and a
/// truncated turn is indistinguishable from a complete one.
fn parse_event(
    event: &SseEvent,
    parser: &mut OpenAiParser,
) -> Result<Vec<StreamEvent>, ProviderError> {
    if event.data == "[DONE]" {
        return Ok(parser.stop().into_iter().collect());
    }
    let chunk: Value = serde_json::from_str(&event.data).map_err(|error| ProviderError::Parse {
        detail: format!("openai event data is not JSON: {error}"),
    })?;
    // Recorded here, but the chunk still falls through: its `choices` carry
    // the finish reason and may carry the turn's last delta. The stop is
    // appended after those events so their order on the stream is preserved.
    let mut usage_chunk = false;
    if let Some(usage) = chunk.get("usage")
        && !usage.is_null()
    {
        // A usage in a shape the adapter does not read leaves both counts at
        // zero, which reads as a call that cost nothing.
        if !usage.is_object() {
            debug!(
                msg = "openai usage is not an object; the call's tokens read as zero",
                shape = json_shape(usage),
            );
        }
        parser.input_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        parser.output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
        // OpenAI and the gateways that follow it report cache reads in
        // `prompt_tokens_details`; DeepSeek's own API reports them as
        // `prompt_cache_hit_tokens`.
        parser.cached_input_tokens = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| usage["prompt_cache_hit_tokens"].as_u64());
        usage_chunk = true;
    }
    let mut out = Vec::new();
    let choices_field = &chunk["choices"];
    if let Some(choices) = choices_field.as_array() {
        if let Some(first) = choices.first()
            && let Some(reason) = first["finish_reason"].as_str()
        {
            parser.finish_reason = Some(reason.to_string());
        }
        for choice in choices {
            let delta = &choice["delta"];
            let mut events = Vec::new();
            // The field name differs by host: DeepSeek's own API streams
            // `reasoning_content`, the Vercel AI Gateway streams `reasoning`.
            // Requests carry it back as `reasoning_content` either way.
            if let Some(thinking) = delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str())
                && !thinking.is_empty()
            {
                events.push(StreamEvent::ReasoningDelta(thinking.to_string()));
            }
            // A reasoning field holding anything but a string is dropped, and
            // the reply reads as if the model had sent no reasoning at all.
            for field in ["reasoning_content", "reasoning"] {
                if !delta[field].is_null() && delta[field].as_str().is_none() {
                    debug!(
                        msg = "openai reasoning is not a string; dropped",
                        field,
                        shape = json_shape(&delta[field]),
                    );
                }
            }
            let content = &delta["content"];
            if let Some(text) = content.as_str()
                && !text.is_empty()
            {
                events.push(StreamEvent::TextDelta(text.to_string()));
            } else if !content.is_null() && content.as_str().is_none() {
                debug!(
                    msg = "openai content is not a string; dropped",
                    shape = json_shape(content),
                );
            }
            let tool_calls = &delta["tool_calls"];
            if let Some(calls) = tool_calls.as_array() {
                for call in calls {
                    let index = call["index"].as_u64().unwrap_or(0) as usize;
                    let id = call["id"].as_str().map(str::to_string);
                    let name = call["function"]["name"].as_str().map(str::to_string);
                    let arguments = &call["function"]["arguments"];
                    // Arguments in another shape read as no arguments at all:
                    // the call then runs with `null` arguments, and the loop
                    // warns that the argument JSON did not parse.
                    if !arguments.is_null() && arguments.as_str().is_none() {
                        debug!(
                            msg = "openai tool call arguments are not a string; dropped",
                            index,
                            shape = json_shape(arguments),
                        );
                    }
                    let args_delta = arguments.as_str().unwrap_or_default().to_string();
                    if id.is_none() && name.is_none() && args_delta.is_empty() {
                        debug!(
                            msg = "openai tool call carries no name, no id and no arguments; \
                                   dropped",
                            index,
                        );
                        continue;
                    }
                    events.push(StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        args_delta,
                    });
                }
            } else if !tool_calls.is_null() {
                debug!(
                    msg = "openai tool_calls is not an array; dropped",
                    shape = json_shape(tool_calls),
                );
            }
            if !events.is_empty() {
                out = events;
                break;
            }
        }
    } else if !choices_field.is_null() {
        debug!(
            msg = "openai choices is not an array; the chunk is dropped",
            shape = json_shape(choices_field),
        );
    }
    if usage_chunk {
        out.extend(parser.stop());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;
    use serde_json::json;

    use super::*;
    use crate::test_support::FakeProvider;
    use crate::test_support::assert_non_200_is_an_error_item;
    use crate::test_support::collect_stream;
    use crate::test_support::provider_call;
    use crate::test_support::sse_response;

    fn sse(data: Value) -> SseEvent {
        SseEvent {
            event: None,
            data: data.to_string(),
        }
    }

    #[tokio::test]
    async fn request_headers_and_body_match_the_provider_shape() {
        let server = FakeProvider::start(|_| sse_response(&[])).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert!(events.is_empty());

        let captured = server.captured();
        assert_eq!(captured.path, "/v1/chat/completions");
        assert_eq!(captured.headers["authorization"], "Bearer sk-test");
        let body = captured.body;
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(
            body.get("reasoning_effort"),
            None,
            "no effort set sends none, so the provider's default applies"
        );
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert_eq!(
            body["messages"],
            json!([
                { "role": "system", "content": "You are Bosun." },
                { "role": "user", "content": "hello" },
            ])
        );
        assert_eq!(body["tools"][0]["function"]["name"], "shell");
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }

    #[tokio::test]
    async fn a_set_reasoning_effort_is_sent_with_the_request() {
        for (effort, sent) in [
            (ReasoningEffort::None, "none"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "max"),
        ] {
            let server = FakeProvider::start(|_| sse_response(&[])).await;
            let provider = OpenAi::new(
                reqwest::Client::new(),
                "deepseek-flash",
                "sk-test",
                Some(&server.url()),
                crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
                Some(effort),
            );
            collect_stream(&provider, provider_call("deepseek-flash")).await;
            assert_eq!(server.captured().body["reasoning_effort"], sent);
        }
    }

    #[tokio::test]
    async fn the_session_context_ends_the_request_and_the_system_prompt_is_untouched() {
        let server = FakeProvider::start(|_| sse_response(&[])).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );
        let mut call = provider_call("gpt-test");
        call.session_context = Some("[session context] todos");

        collect_stream(&provider, call).await;

        assert_eq!(
            server.captured().body["messages"],
            json!([
                { "role": "system", "content": "You are Bosun." },
                { "role": "user", "content": "hello\n\n[session context] todos" },
            ])
        );
    }

    #[tokio::test]
    async fn streams_text_and_tool_call_deltas_to_a_single_stop() {
        let server_events = vec![
            sse(json!({
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" } }],
            })),
            sse(json!({
                "choices": [{ "index": 0, "delta": { "content": "Hel" } }],
            })),
            sse(json!({
                "choices": [{ "index": 0, "delta": { "content": "lo" } }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "shell", "arguments": "" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "{\"command\":" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "\"ls\"}" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::TextDelta("lo".into()),
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("shell".into()),
                    args_delta: "".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    args_delta: "{\"command\":".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    args_delta: "\"ls\"}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 10,
                    cached_input_tokens: None,
                    output_tokens: 5,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_finish_reason_of_stop_reports_a_clean_finish() {
        let server_events = vec![
            sse(json!({
                "choices": [{ "index": 0, "delta": { "content": "Hi" } }],
            })),
            sse(json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            })),
            sse(json!({
                "choices": [],
                "usage": { "prompt_tokens": 4, "completion_tokens": 2 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hi".into()),
                StreamEvent::Stop {
                    input_tokens: 4,
                    cached_input_tokens: None,
                    output_tokens: 2,
                    stop_reason: StopReason::StopResponse,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_finish_reason_of_length_reports_a_truncation() {
        let server_events = vec![
            sse(json!({
                "choices": [{ "index": 0, "delta": { "content": "Bye" } }],
            })),
            sse(json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
            })),
            sse(json!({
                "choices": [],
                "usage": { "prompt_tokens": 4, "completion_tokens": 2 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Bye".into()),
                StreamEvent::Stop {
                    input_tokens: 4,
                    cached_input_tokens: None,
                    output_tokens: 2,
                    stop_reason: StopReason::MaxTokens,
                },
            ]
        );
    }

    /// The Vercel AI Gateway puts `usage`, `finish_reason` and the turn's last
    /// delta on one chunk. Reading the counts and returning there loses the
    /// finish reason, so every completion it serves stops as `Other` and a
    /// truncated turn cannot be told from a complete one.
    #[tokio::test]
    async fn a_usage_chunk_carrying_the_finish_reason_still_sets_the_stop_reason() {
        let server_events = vec![
            sse(json!({
                "choices": [{ "index": 0, "delta": { "content": "Bye" } }],
            })),
            sse(json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
                "usage": { "prompt_tokens": 4, "completion_tokens": 2 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Bye".into()),
                StreamEvent::Stop {
                    input_tokens: 4,
                    cached_input_tokens: None,
                    output_tokens: 2,
                    stop_reason: StopReason::MaxTokens,
                },
            ]
        );
    }

    /// The same chunk may also carry a delta. It is emitted before the stop,
    /// so a tool call that closes on the usage chunk is not dropped.
    #[tokio::test]
    async fn a_delta_on_the_usage_chunk_is_emitted_before_the_stop() {
        let server_events = vec![
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "function": { "name": "shell", "arguments": "{\"cmd\":" },
                    }] },
                }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "\"ls\"}" },
                    }] },
                    "finish_reason": "tool_calls",
                }],
                "usage": { "prompt_tokens": 7, "completion_tokens": 3 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"cmd\":".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    args_delta: "\"ls\"}".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 7,
                    cached_input_tokens: None,
                    output_tokens: 3,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_chunk_with_content_and_a_tool_call_emits_both() {
        let server_events = vec![
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "content": "Hel",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "shell", "arguments": "{\"c" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"c".into(),
                },
                StreamEvent::Stop {
                    input_tokens: 1,
                    cached_input_tokens: None,
                    output_tokens: 1,
                    stop_reason: StopReason::Other,
                },
            ]
        );
    }

    #[tokio::test]
    async fn non_200_becomes_an_error_item() {
        let server = FakeProvider::start(|_| {
            (axum::http::StatusCode::BAD_REQUEST, "bad request").into_response()
        })
        .await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        assert_non_200_is_an_error_item(&provider, provider_call("gpt-test")).await;
    }

    #[tokio::test]
    async fn a_delta_with_two_tool_calls_emits_a_delta_for_each() {
        let server_events = vec![
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "a",
                                "type": "function",
                                "function": { "name": "shell", "arguments": "{\"c" },
                            },
                            {
                                "index": 1,
                                "id": "b",
                                "type": "function",
                                "function": { "name": "file_read", "arguments": "{\"p" },
                            },
                        ],
                    },
                }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "ommand\": \"ls\"}" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 1,
                            "function": { "arguments": "ath\": \"/tmp/\"}" },
                        }],
                    },
                }],
            })),
            sse(json!({
                "choices": [],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1 },
            })),
            sse(json!("[DONE]")),
        ];
        let server = FakeProvider::start(move |_| sse_response(&server_events)).await;
        let provider = OpenAi::new(
            reqwest::Client::new(),
            "gpt-test",
            "sk-test",
            Some(&server.url()),
            crate::provider::DEFAULT_MAX_OUTPUT_TOKENS,
            None,
        );

        let events = collect_stream(&provider, provider_call("gpt-test")).await;
        let deltas: Vec<StreamEvent> = events
            .iter()
            .filter(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            .cloned()
            .collect();
        assert_eq!(
            deltas,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("a".into()),
                    name: Some("shell".into()),
                    args_delta: "{\"c".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 1,
                    id: Some("b".into()),
                    name: Some("file_read".into()),
                    args_delta: "{\"p".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    args_delta: "ommand\": \"ls\"}".into(),
                },
                StreamEvent::ToolCallDelta {
                    index: 1,
                    id: None,
                    name: None,
                    args_delta: "ath\": \"/tmp/\"}".into(),
                },
            ]
        );

        let mut joined: Vec<(usize, String)> = Vec::new();
        for delta in deltas {
            if let StreamEvent::ToolCallDelta {
                index, args_delta, ..
            } = delta
            {
                match joined.iter_mut().find(|(i, _)| *i == index) {
                    Some((_, args)) => args.push_str(&args_delta),
                    None => joined.push((index, args_delta)),
                }
            }
        }
        assert_eq!(
            joined,
            vec![
                (0, "{\"command\": \"ls\"}".to_string()),
                (1, "{\"path\": \"/tmp/\"}".to_string())
            ]
        );
        assert!(matches!(events.last(), Some(StreamEvent::Stop { .. })));
    }

    /// The stop a completion reports once its usage chunk arrives.
    fn stop_for_usage(usage: Value) -> StreamEvent {
        let mut parser = OpenAiParser::default();
        let events = parse_event(&sse(json!({ "choices": [], "usage": usage })), &mut parser)
            .expect("a usage chunk parses");
        events
            .last()
            .cloned()
            .expect("a usage chunk stops the call")
    }

    #[test]
    fn cached_tokens_are_read_from_either_field() {
        // OpenAI and the gateways that follow it nest the count; DeepSeek's
        // own API reports it flat.
        for usage in [
            json!({
                "prompt_tokens": 4232,
                "completion_tokens": 3,
                "prompt_tokens_details": { "cached_tokens": 4096 },
            }),
            json!({
                "prompt_tokens": 4232,
                "completion_tokens": 3,
                "prompt_cache_hit_tokens": 4096,
            }),
        ] {
            assert_eq!(
                stop_for_usage(usage.clone()),
                StreamEvent::Stop {
                    input_tokens: 4232,
                    cached_input_tokens: Some(4096),
                    output_tokens: 3,
                    stop_reason: StopReason::Other,
                },
                "for {usage}"
            );
        }
    }

    #[test]
    fn a_usage_without_a_cache_count_reports_none_rather_than_zero() {
        let stop = stop_for_usage(json!({ "prompt_tokens": 10, "completion_tokens": 1 }));
        assert!(matches!(
            stop,
            StreamEvent::Stop {
                cached_input_tokens: None,
                ..
            }
        ));
    }

    #[test]
    fn thinking_parses_under_either_field_name() {
        // DeepSeek's own API streams `reasoning_content`; the Vercel AI
        // Gateway streams `reasoning` for the same model.
        let mut parser = OpenAiParser::default();
        assert_eq!(
            parse_event(
                &sse(json!({ "choices": [{ "delta": { "reasoning": "we" } }] })),
                &mut parser,
            )
            .expect("a reasoning delta parses"),
            vec![StreamEvent::ReasoningDelta("we".into())],
        );
        assert_eq!(
            parse_event(
                &sse(json!({ "choices": [{ "delta": { "reasoning_content": "think" } }] })),
                &mut parser,
            )
            .expect("a reasoning delta parses"),
            vec![StreamEvent::ReasoningDelta("think".into())],
        );
    }

    #[test]
    fn a_chunk_carrying_thinking_and_text_yields_both_in_order() {
        let mut parser = OpenAiParser::default();
        assert_eq!(
            parse_event(
                &sse(json!({ "choices": [{ "delta": {
                    "reasoning": "why",
                    "content": "because",
                } }] })),
                &mut parser,
            )
            .expect("both deltas parse"),
            vec![
                StreamEvent::ReasoningDelta("why".into()),
                StreamEvent::TextDelta("because".into()),
            ],
        );
    }

    #[test]
    fn an_empty_thinking_delta_yields_nothing() {
        let mut parser = OpenAiParser::default();
        assert!(
            parse_event(
                &sse(json!({ "choices": [{ "delta": { "reasoning": "" } }] })),
                &mut parser,
            )
            .expect("an empty delta parses")
            .is_empty(),
        );
    }
}
