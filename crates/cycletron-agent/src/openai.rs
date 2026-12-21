//! OpenAI-compatible chat/completions codec.
//!
//! Backs any provider that speaks the OpenAI Chat Completions API: xAI Grok
//! (`https://api.x.ai/v1`), OpenAI (`https://api.openai.com/v1`), OpenRouter,
//! Together, and local servers like Ollama / LM Studio
//! (`http://localhost:11434/v1`). Only the base URL, model, and API key differ.
//!
//! This translates the canonical Anthropic-shaped messages the agent loop
//! produces into OpenAI's request shape (system relocated into `messages`,
//! content blocks flattened, `tool_use` → assistant `tool_calls`, `tool_result`
//! → `role: "tool"` messages) and parses OpenAI's streaming `choices[].delta`
//! chunks back into the canonical [`MessagesResponse`] + [`AgentEvent`]s.

use crate::client::AgentError;
use crate::provider::LlmProvider;
use crate::sse::{StreamDecoder, ToolBuf, build_http_client, drive_stream, finish_tool_calls};
use crate::types::*;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// HTTP client for any OpenAI-compatible chat/completions API.
#[derive(Clone)]
pub struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
    max_tokens: u32,
}

impl OpenAiClient {
    /// `base_url` is the API root (e.g. `https://api.x.ai/v1`); requests hit
    /// `{base_url}/chat/completions`. `api_key` may be empty for local servers
    /// (Ollama) that don't authenticate — the `Authorization` header is then
    /// omitted.
    pub fn new(api_key: &str, base_url: &str, model: &str, max_tokens: u32) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let key = api_key.trim();
        if !key.is_empty()
            && let Ok(v) = HeaderValue::from_str(&format!("Bearer {key}"))
        {
            headers.insert(AUTHORIZATION, v);
        }

        Self {
            http: build_http_client(headers),
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            max_tokens,
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

#[async_trait::async_trait]
impl LlmProvider for OpenAiClient {
    async fn stream_message(
        &self,
        system: &str,
        messages: &[ApiMessage],
        tools: &[ToolDefinition],
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<MessagesResponse, AgentError> {
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "stream": true,
            "messages": to_openai_messages(system, messages),
        });
        let tool_defs = to_openai_tools(tools);
        if !tool_defs.is_empty() {
            body["tools"] = Value::Array(tool_defs);
        }

        debug!("sending streaming request to {}", self.endpoint());

        drive_stream(
            self.http.post(self.endpoint()).json(&body),
            Accumulator::default(),
            event_tx,
        )
        .await
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens
    }
}

// --- request adaptation (canonical -> OpenAI) --------------------------------

/// Translate canonical messages + a top-level system prompt into OpenAI's
/// `messages` array. The system prompt becomes a leading `system` message;
/// assistant `tool_use` blocks become `tool_calls`; user-turn `tool_result`
/// blocks become individual `role: "tool"` messages keyed by `tool_call_id`.
fn to_openai_messages(system: &str, messages: &[ApiMessage]) -> Vec<Value> {
    let mut out = Vec::new();
    if !system.is_empty() {
        out.push(json!({ "role": "system", "content": system }));
    }

    for msg in messages {
        match msg.role.as_str() {
            "assistant" => {
                let mut text = String::new();
                let mut tool_calls = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => text.push_str(t),
                        ContentBlock::ToolUse { id, name, input } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": serde_json::to_string(input)
                                        .unwrap_or_else(|_| "{}".to_string()),
                                }
                            }));
                        }
                        ContentBlock::ToolResult { .. } => {}
                    }
                }
                let mut m = serde_json::Map::new();
                m.insert("role".to_string(), json!("assistant"));
                // `content` must be present; use null when the turn is only
                // tool calls (OpenAI rejects a missing `content` key).
                m.insert(
                    "content".to_string(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        json!(text)
                    },
                );
                if !tool_calls.is_empty() {
                    m.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
                out.push(Value::Object(m));
            }
            // user (or any non-assistant) turn.
            _ => {
                let mut text = String::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => text.push_str(t),
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            out.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": content,
                            }));
                        }
                        ContentBlock::ToolUse { .. } => {}
                    }
                }
                if !text.is_empty() {
                    out.push(json!({ "role": "user", "content": text }));
                }
            }
        }
    }

    out
}

fn to_openai_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                }
            })
        })
        .collect()
}

// --- response adaptation (OpenAI stream -> canonical) ------------------------

#[derive(Default, Deserialize)]
struct ChatChunk {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    /// Servers report a mid-stream failure as a chunk with only this field.
    #[serde(default)]
    error: Option<ChatError>,
}

#[derive(Default, Deserialize)]
struct ChatError {
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
struct ChatChoice {
    #[serde(default)]
    delta: ChatDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct ChatDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Default, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FnDelta>,
}

#[derive(Default, Deserialize)]
struct FnDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

struct ToolSlot {
    wire_index: usize,
    appearance: usize,
    buf: ToolBuf,
}

/// Accumulates OpenAI streaming deltas into the canonical response. Text is
/// buffered into a single `Text` block; each tool call has its
/// `id`/`name`/`arguments` assembled from partial deltas, allocating a fresh
/// slot when an OpenAI-compatible proxy emits distinct parallel tool-call IDs
/// under the same `index`.
#[derive(Default)]
struct Accumulator {
    text: String,
    tools: Vec<ToolSlot>,
    active_slot_by_index: BTreeMap<usize, usize>,
    slot_by_id: HashMap<String, usize>,
    finish_reason: Option<String>,
    /// `[DONE]` arrived. Some local servers send it without a finish_reason,
    /// so either one marks the response complete.
    done: bool,
    error: Option<String>,
}

impl Accumulator {
    fn resolve_tool_slot(&mut self, tc: &ToolCallDelta) -> usize {
        let incoming_id = tc.id.as_deref().filter(|s| !s.is_empty());
        let incoming_name = tc
            .function
            .as_ref()
            .and_then(|f| f.name.as_deref())
            .filter(|s| !s.is_empty());

        if let Some(id) = incoming_id {
            if let Some(&existing) = self.slot_by_id.get(id) {
                self.active_slot_by_index.insert(tc.index, existing);
                return existing;
            }
            if let Some(&active) = self.active_slot_by_index.get(&tc.index)
                && self.tools[active].buf.id.is_empty()
                && (self.tools[active].buf.name.is_empty()
                    || incoming_name.is_none()
                    || self.tools[active].buf.name == incoming_name.unwrap_or(""))
            {
                self.tools[active].buf.id = id.to_string();
                self.slot_by_id.insert(id.to_string(), active);
                return active;
            }
            let slot_idx = self.tools.len();
            self.tools.push(ToolSlot {
                wire_index: tc.index,
                appearance: slot_idx,
                buf: ToolBuf {
                    id: id.to_string(),
                    ..Default::default()
                },
            });
            self.active_slot_by_index.insert(tc.index, slot_idx);
            self.slot_by_id.insert(id.to_string(), slot_idx);
            return slot_idx;
        }

        if let Some(&active) = self.active_slot_by_index.get(&tc.index) {
            let split_idless = self.tools[active].buf.id.is_empty()
                && !self.tools[active].buf.name.is_empty()
                && incoming_name.is_some_and(|new_name| {
                    new_name != self.tools[active].buf.name
                        || (!self.tools[active].buf.args.trim().is_empty()
                            && serde_json::from_str::<Value>(&self.tools[active].buf.args).is_ok())
                });
            if !split_idless {
                return active;
            }
        }

        let slot_idx = self.tools.len();
        self.tools.push(ToolSlot {
            wire_index: tc.index,
            appearance: slot_idx,
            buf: ToolBuf::default(),
        });
        self.active_slot_by_index.insert(tc.index, slot_idx);
        slot_idx
    }

    fn process(&mut self, chunk: &ChatChunk, event_tx: &mpsc::UnboundedSender<AgentEvent>) {
        if let Some(err) = &chunk.error {
            warn!("OpenAI stream error chunk: {}", err.message);
            self.error = Some(err.message.clone());
            return;
        }
        let Some(choice) = chunk.choices.first() else {
            return;
        };

        if let Some(content) = &choice.delta.content
            && !content.is_empty()
        {
            self.text.push_str(content);
            let _ = event_tx.send(AgentEvent::TextDelta {
                text: content.clone(),
            });
        }

        if let Some(tool_calls) = &choice.delta.tool_calls {
            for tc in tool_calls {
                let slot_idx = self.resolve_tool_slot(tc);
                let buf = &mut self.tools[slot_idx].buf;
                if let Some(f) = &tc.function {
                    if let Some(name) = &f.name
                        && !name.is_empty()
                    {
                        buf.name = name.clone();
                    }
                    if let Some(args) = &f.arguments {
                        buf.args.push_str(args);
                    }
                }
            }
        }

        if let Some(reason) = &choice.finish_reason {
            self.finish_reason = Some(reason.clone());
        }
    }
}

impl StreamDecoder for Accumulator {
    fn on_event(&mut self, data: &str, event_tx: &mpsc::UnboundedSender<AgentEvent>) {
        match serde_json::from_str::<ChatChunk>(data) {
            Ok(chunk) => self.process(&chunk, event_tx),
            Err(e) => debug!("failed to parse OpenAI chunk: {e}, data: {data}"),
        }
    }

    fn on_done(&mut self) {
        self.done = true;
    }

    fn finalize(self, event_tx: &mpsc::UnboundedSender<AgentEvent>) -> MessagesResponse {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(ContentBlock::Text { text: self.text });
        }
        let mut slots = self.tools;
        slots.sort_by_key(|s| (s.wire_index, s.appearance));
        content.extend(finish_tool_calls(
            slots.into_iter().map(|s| s.buf),
            event_tx,
        ));

        let stop = if let Some(message) = self.error {
            StopReason::Error(message)
        } else if self.finish_reason.as_deref() == Some("length") {
            StopReason::max_tokens(&content)
        } else if self.done || self.finish_reason.is_some() {
            StopReason::from_content(&content)
        } else {
            StopReason::Dropped
        };

        MessagesResponse {
            id: String::new(),
            content,
            stop,
            usage: Usage {
                input_tokens: 0,
                output_tokens: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_relocated_and_user_text_flattened() {
        let msgs = vec![ApiMessage {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
            }],
        }];
        let out = to_openai_messages("be terse", &msgs);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[0]["content"], "be terse");
        assert_eq!(out[1]["role"], "user");
        assert_eq!(out[1]["content"], "hello");
    }

    #[test]
    fn tool_use_becomes_tool_calls_and_result_becomes_tool_message() {
        let msgs = vec![
            ApiMessage {
                role: "assistant".to_string(),
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "play_pattern".to_string(),
                    input: serde_json::json!({"code": "bd sd"}),
                }],
            },
            ApiMessage {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: "ok".to_string(),
                    is_error: None,
                }],
            },
        ];
        let out = to_openai_messages("", &msgs);
        // assistant turn: content null, one tool_call whose arguments is a JSON string.
        assert_eq!(out[0]["role"], "assistant");
        assert!(out[0]["content"].is_null());
        let tc = &out[0]["tool_calls"][0];
        assert_eq!(tc["id"], "call_1");
        assert_eq!(tc["function"]["name"], "play_pattern");
        assert_eq!(tc["function"]["arguments"], "{\"code\":\"bd sd\"}");
        // tool result becomes a `tool` message keyed by the same id.
        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["tool_call_id"], "call_1");
        assert_eq!(out[1]["content"], "ok");
    }

    #[test]
    fn tools_wrapped_in_function_envelope() {
        let tools = vec![ToolDefinition {
            name: "t".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        let out = to_openai_tools(&tools);
        assert_eq!(out[0]["type"], "function");
        assert_eq!(out[0]["function"]["name"], "t");
        assert_eq!(out[0]["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn accumulator_assembles_streamed_tool_call() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        // First chunk: text + tool call opener (id + name + partial args).
        acc.process(
            &serde_json::from_str(
                r#"{"choices":[{"delta":{"content":"hi ","tool_calls":[{"index":0,"id":"call_9","function":{"name":"play_pattern","arguments":"{\"co"}}]}}]}"#,
            )
            .unwrap(),
            &tx,
        );
        // Second chunk: rest of the arguments.
        acc.process(
            &serde_json::from_str(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"de\":\"bd\"}"}}]}}]}"#,
            )
            .unwrap(),
            &tx,
        );
        // Final chunk: finish_reason.
        acc.process(
            &serde_json::from_str(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#)
                .unwrap(),
            &tx,
        );
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::ToolUse);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "hi "),
            other => panic!("expected text block, got {other:?}"),
        }
        match &resp.content[1] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_9");
                assert_eq!(name, "play_pattern");
                assert_eq!(input["code"], "bd");
            }
            other => panic!("expected tool_use block, got {other:?}"),
        }
    }

    #[test]
    fn length_finish_reason_maps_to_max_tokens() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(
            &serde_json::from_str(
                r#"{"choices":[{"delta":{"content":"partial"},"finish_reason":"length"}]}"#,
            )
            .unwrap(),
            &tx,
        );
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::MaxTokens { cut_tool: None });
    }

    fn chunk(json: &str) -> ChatChunk {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn length_stop_names_only_the_cut_tool() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        // A complete zero-arg call, then a second call cut mid-arguments.
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"get_current_code","arguments":"{}"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"play_pattern","arguments":"{\"code\":\"s(\\\"bd"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#),
            &tx,
        );
        let resp = acc.finalize(&tx);
        assert_eq!(
            resp.stop,
            StopReason::MaxTokens {
                cut_tool: Some("call_b".to_string())
            }
        );
        match &resp.content[1] {
            ContentBlock::ToolUse { input, .. } => {
                assert!(tool_input_parse_error(input).is_some());
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn length_stop_after_complete_zero_arg_tool_has_no_cut_tool() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"list_sections","arguments":"{}"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#),
            &tx,
        );
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::MaxTokens { cut_tool: None });
    }

    #[test]
    fn parallel_tool_calls_colliding_on_index_zero_keep_separate_slots_and_order() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        // Proxy/Gemini pattern: both parallel tool calls omit `index` (or emit 0)
        // while carrying distinct IDs across streamed argument deltas.
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_z","function":{"name":"upsert_track","arguments":"{\"id\":\"1\","}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"code\":\"s(\\\"bd\\\")\"}"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"upsert_track","arguments":"{\"id\":\"2\","}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"code\":\"s(\\\"sd\\\")\"}"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            &tx,
        );

        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.content.len(), 2);
        match &resp.content[0] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_z");
                assert_eq!(name, "upsert_track");
                assert_eq!(input["id"], "1");
                assert_eq!(input["code"], "s(\"bd\")");
            }
            other => panic!("expected first tool_use, got {other:?}"),
        }
        match &resp.content[1] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_a");
                assert_eq!(name, "upsert_track");
                assert_eq!(input["id"], "2");
                assert_eq!(input["code"], "s(\"sd\")");
            }
            other => panic!("expected second tool_use, got {other:?}"),
        }
    }

    #[test]
    fn idless_parallel_calls_get_distinct_synthetic_ids_and_malformed_json_is_kept() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(
            &chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"mute_track","arguments":"{\"id\":\"1\"}"}},{"function":{"name":"mute_track","arguments":"{\"id\":broken"}}]}}]}"#,
            ),
            &tx,
        );
        acc.process(
            &chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            &tx,
        );

        let resp = acc.finalize(&tx);
        assert_eq!(resp.content.len(), 2);
        match &resp.content[0] {
            ContentBlock::ToolUse { id, input, .. } => {
                assert_eq!(id, "call_0_mute_track");
                assert_eq!(input["id"], "1");
            }
            other => panic!("expected first tool_use, got {other:?}"),
        }
        match &resp.content[1] {
            ContentBlock::ToolUse { id, input, .. } => {
                assert_eq!(id, "call_1_mute_track");
                assert!(tool_input_parse_error(input).is_some());
            }
            other => panic!("expected second tool_use, got {other:?}"),
        }
    }

    #[test]
    fn done_without_finish_reason_is_complete() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(
            &chunk(r#"{"choices":[{"delta":{"content":"hello"}}]}"#),
            &tx,
        );
        acc.on_done();
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::EndTurn);
    }

    #[test]
    fn stream_ending_without_terminator_is_dropped() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(
            &chunk(r#"{"choices":[{"delta":{"content":"half a"}}]}"#),
            &tx,
        );
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::Dropped);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "half a"),
            other => panic!("expected text block, got {other:?}"),
        }
    }

    #[test]
    fn error_chunk_becomes_error_stop() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = Accumulator::default();
        acc.process(&chunk(r#"{"error":{"message":"overloaded"}}"#), &tx);
        acc.on_done();
        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::Error("overloaded".to_string()));
    }
}
