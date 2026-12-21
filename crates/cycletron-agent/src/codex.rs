//! ChatGPT / Codex Responses API client (subscription OAuth).
//!
//! Hits `https://chatgpt.com/backend-api/codex/responses` with a ChatGPT
//! access token + `ChatGPT-Account-Id` header — the same surface the Codex
//! CLI uses. Translates to/from the agent loop's canonical message shape.

use crate::client::AgentError;
use crate::provider::LlmProvider;
use crate::sse::{StreamDecoder, ToolBuf, build_http_client, drive_stream, finish_tool_calls};
use crate::types::*;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// HTTP client for the Codex ChatGPT Responses backend.
#[derive(Clone)]
pub struct CodexClient {
    http: reqwest::Client,
    /// Full responses URL, e.g. `https://chatgpt.com/backend-api/codex/responses`.
    endpoint: String,
    model: String,
    max_tokens: u32,
}

impl CodexClient {
    /// `access_token` and `account_id` come from Codex/ChatGPT OAuth.
    pub fn new(
        access_token: &str,
        account_id: &str,
        model: &str,
        max_tokens: u32,
        base_url: Option<&str>,
    ) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let token = access_token.trim();
        if !token.is_empty()
            && let Ok(v) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            headers.insert(AUTHORIZATION, v);
        }
        let acct = account_id.trim();
        if !acct.is_empty()
            && let Ok(v) = HeaderValue::from_str(acct)
        {
            headers.insert("ChatGPT-Account-Id", v);
        }
        // Identity headers the Codex backend expects from CLI-class clients.
        headers.insert(
            "OpenAI-Beta",
            HeaderValue::from_static("responses=experimental"),
        );
        headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));

        let base = base_url
            .unwrap_or("https://chatgpt.com/backend-api/codex")
            .trim_end_matches('/');
        let endpoint = if base.ends_with("/responses") {
            base.to_string()
        } else {
            format!("{base}/responses")
        };

        Self {
            http: build_http_client(headers),
            endpoint,
            model: model.to_string(),
            max_tokens,
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for CodexClient {
    async fn stream_message(
        &self,
        system: &str,
        messages: &[ApiMessage],
        tools: &[ToolDefinition],
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<MessagesResponse, AgentError> {
        let mut body = json!({
            "model": self.model,
            "instructions": system,
            "input": to_responses_input(messages),
            "stream": true,
            "store": false,
            "max_output_tokens": self.max_tokens,
        });
        let tool_defs = to_responses_tools(tools);
        if !tool_defs.is_empty() {
            body["tools"] = Value::Array(tool_defs);
        }

        debug!("sending Codex Responses stream to {}", self.endpoint);

        drive_stream(
            self.http.post(&self.endpoint).json(&body),
            ResponsesAccumulator::default(),
            event_tx,
        )
        .await
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens
    }
}

// --- request adaptation ----------------------------------------------------

fn flush_assistant_text(out: &mut Vec<Value>, text: &mut String) {
    if !text.is_empty() {
        out.push(json!({
            "role": "assistant",
            "content": [{ "type": "output_text", "text": std::mem::take(text) }],
        }));
    }
}

fn flush_user_text(out: &mut Vec<Value>, text: &mut String) {
    if !text.is_empty() {
        out.push(json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": std::mem::take(text) }],
        }));
    }
}

fn to_responses_input(messages: &[ApiMessage]) -> Vec<Value> {
    let mut out = Vec::new();
    for msg in messages {
        match msg.role.as_str() {
            "assistant" => {
                let mut text = String::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => text.push_str(t),
                        ContentBlock::ToolUse { id, name, input } => {
                            flush_assistant_text(&mut out, &mut text);
                            out.push(json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": name,
                                "arguments": serde_json::to_string(input)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            }));
                        }
                        ContentBlock::ToolResult { .. } => {}
                    }
                }
                flush_assistant_text(&mut out, &mut text);
            }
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
                            flush_user_text(&mut out, &mut text);
                            out.push(json!({
                                "type": "function_call_output",
                                "call_id": tool_use_id,
                                "output": content,
                            }));
                        }
                        ContentBlock::ToolUse { .. } => {}
                    }
                }
                flush_user_text(&mut out, &mut text);
            }
        }
    }
    out
}

fn to_responses_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            })
        })
        .collect()
}

// --- response adaptation ---------------------------------------------------

struct CodexToolSlot {
    output_index: Option<u64>,
    appearance: usize,
    item_id: Option<String>,
    buf: ToolBuf,
}

#[derive(Default)]
struct ResponsesAccumulator {
    text: String,
    streamed_text_item_ids: HashSet<String>,
    streamed_text_output_indices: HashSet<u64>,
    had_anonymous_text_delta: bool,
    /// Ordered tool-call slots keyed by `output_index`, `item.id`, and `call_id`.
    tools: Vec<CodexToolSlot>,
    by_output_index: HashMap<u64, usize>,
    by_item_id: HashMap<String, usize>,
    by_call_id: HashMap<String, usize>,
    /// Set by the terminal event (`response.completed` / `.incomplete` /
    /// `.failed` / `error`). Absent at finalize, the stream was cut.
    stop: Option<Stop>,
}

enum Stop {
    Completed,
    MaxTokens,
    Error(String),
}

impl ResponsesAccumulator {
    fn resolve_tool_slot(
        &mut self,
        output_index: Option<u64>,
        item_id: Option<&str>,
        call_id: Option<&str>,
    ) -> usize {
        let item_id = item_id.filter(|s| !s.is_empty());
        let call_id = call_id.filter(|s| !s.is_empty());

        let mut found = None;
        if let Some(id) = item_id
            && let Some(&idx) = self.by_item_id.get(id)
        {
            found = Some(idx);
        } else if let Some(cid) = call_id
            && let Some(&idx) = self.by_call_id.get(cid)
        {
            found = Some(idx);
        } else if let Some(out_idx) = output_index
            && let Some(&idx) = self.by_output_index.get(&out_idx)
        {
            let slot = &self.tools[idx];
            let item_compatible = match (&slot.item_id, item_id) {
                (Some(existing), Some(incoming)) => existing == incoming,
                _ => true,
            };
            let call_compatible = match (slot.buf.id.as_str(), call_id) {
                (existing, Some(incoming)) if !existing.is_empty() => existing == incoming,
                _ => true,
            };
            if item_compatible && call_compatible {
                found = Some(idx);
            }
        }

        let slot_idx = if let Some(idx) = found {
            idx
        } else {
            let idx = self.tools.len();
            self.tools.push(CodexToolSlot {
                output_index,
                appearance: idx,
                item_id: item_id.map(str::to_string),
                buf: ToolBuf {
                    id: call_id.unwrap_or("").to_string(),
                    unclosed: true,
                    ..Default::default()
                },
            });
            idx
        };

        if let Some(out_idx) = output_index {
            if self.tools[slot_idx].output_index.is_none() {
                self.tools[slot_idx].output_index = Some(out_idx);
            }
            self.by_output_index.entry(out_idx).or_insert(slot_idx);
        }
        if let Some(id) = item_id {
            if self.tools[slot_idx].item_id.is_none() {
                self.tools[slot_idx].item_id = Some(id.to_string());
            }
            self.by_item_id.insert(id.to_string(), slot_idx);
        }
        if let Some(cid) = call_id {
            self.tools[slot_idx].buf.id = cid.to_string();
            self.by_call_id.insert(cid.to_string(), slot_idx);
        }

        slot_idx
    }

    fn process(&mut self, v: &Value, event_tx: &mpsc::UnboundedSender<AgentEvent>) {
        let event_type = v.get("type").and_then(Value::as_str).unwrap_or("");

        match event_type {
            // Text deltas — Responses API variants.
            "response.output_text.delta" | "response.content_part.delta" => {
                let delta = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .or_else(|| v.pointer("/delta/text").and_then(Value::as_str))
                    .unwrap_or("");
                if !delta.is_empty() {
                    self.text.push_str(delta);
                    let _ = event_tx.send(AgentEvent::TextDelta {
                        text: delta.to_string(),
                    });
                    let item_id = v
                        .get("item_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let output_index = v.get("output_index").and_then(Value::as_u64);
                    if item_id.is_some() || output_index.is_some() {
                        if let Some(id) = item_id {
                            self.streamed_text_item_ids.insert(id.to_string());
                        }
                        if let Some(idx) = output_index {
                            self.streamed_text_output_indices.insert(idx);
                        }
                    } else {
                        self.had_anonymous_text_delta = true;
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                let output_index = v.get("output_index").and_then(Value::as_u64);
                let item_id = v.get("item_id").and_then(Value::as_str);
                let call_id = v.get("call_id").and_then(Value::as_str);
                let effective_item_id =
                    item_id.or(if output_index.is_none() && call_id.is_none() {
                        Some("default")
                    } else {
                        None
                    });
                let slot_idx = self.resolve_tool_slot(output_index, effective_item_id, call_id);
                self.tools[slot_idx].buf.args.push_str(delta);
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                let output_index = v.get("output_index").and_then(Value::as_u64);
                let item_id = v.get("item_id").and_then(Value::as_str);
                let call_id = v.get("call_id").and_then(Value::as_str);
                let effective_item_id =
                    item_id.or(if output_index.is_none() && call_id.is_none() {
                        Some("default")
                    } else {
                        None
                    });
                let slot_idx = self.resolve_tool_slot(output_index, effective_item_id, call_id);
                if let Some(args) = v
                    .get("arguments")
                    .or_else(|| v.get("input"))
                    .and_then(Value::as_str)
                    && !args.is_empty()
                {
                    self.tools[slot_idx].buf.args = args.to_string();
                }
                self.tools[slot_idx].buf.unclosed = false;
            }
            "response.output_item.added" | "response.output_item.done" => {
                let is_done = event_type == "response.output_item.done";
                let output_index = v.get("output_index").and_then(Value::as_u64);
                let item = v.get("item").unwrap_or(v);
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "function_call" || item_type == "custom_tool_call" {
                    let item_id = item.get("id").and_then(Value::as_str);
                    let call_id = item.get("call_id").and_then(Value::as_str);
                    let effective_item_id =
                        item_id.or(if output_index.is_none() && call_id.is_none() {
                            Some("default")
                        } else {
                            None
                        });
                    let slot_idx = self.resolve_tool_slot(output_index, effective_item_id, call_id);
                    let buf = &mut self.tools[slot_idx].buf;
                    if let Some(name) = item.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        buf.name = name.to_string();
                    }
                    if let Some(args) = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
                        .and_then(Value::as_str)
                        && !args.is_empty()
                    {
                        buf.args = args.to_string();
                    }
                    if is_done {
                        buf.unclosed = false;
                    }
                } else if item_type == "message" && is_done {
                    let item_id = item
                        .get("id")
                        .or_else(|| v.get("item_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let already_streamed = item_id
                        .is_some_and(|id| self.streamed_text_item_ids.contains(id))
                        || output_index
                            .is_some_and(|idx| self.streamed_text_output_indices.contains(&idx))
                        || std::mem::take(&mut self.had_anonymous_text_delta);
                    if !already_streamed
                        && let Some(arr) = item.get("content").and_then(Value::as_array)
                    {
                        for part in arr {
                            let t = part.get("type").and_then(Value::as_str).unwrap_or("");
                            if (t == "output_text" || t == "text")
                                && let Some(text) = part.get("text").and_then(Value::as_str)
                            {
                                self.text.push_str(text);
                            }
                        }
                    }
                }
            }
            "response.completed" => {
                for slot in &mut self.tools {
                    slot.buf.unclosed = false;
                }
                self.stop = Some(Stop::Completed);
            }
            "response.incomplete" => self.stop = Some(Stop::MaxTokens),
            "response.failed" | "error" => {
                let msg = v
                    .pointer("/response/error/message")
                    .or_else(|| v.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown Codex stream error");
                warn!("Codex stream error event: {msg}");
                self.stop = Some(Stop::Error(msg.to_string()));
            }
            _ => {}
        }
    }
}

impl StreamDecoder for ResponsesAccumulator {
    fn on_event(&mut self, data: &str, event_tx: &mpsc::UnboundedSender<AgentEvent>) {
        match serde_json::from_str::<Value>(data) {
            Ok(v) => self.process(&v, event_tx),
            Err(e) => debug!("failed to parse Codex event: {e}"),
        }
    }

    fn finalize(self, event_tx: &mpsc::UnboundedSender<AgentEvent>) -> MessagesResponse {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(ContentBlock::Text { text: self.text });
        }
        let mut slots = self.tools;
        slots.sort_by_key(|s| (s.output_index.unwrap_or(s.appearance as u64), s.appearance));
        let tool_bufs = slots.into_iter().map(|mut s| {
            if s.buf.id.is_empty()
                && let Some(item_id) = s.item_id
            {
                s.buf.id = item_id;
            }
            s.buf
        });
        content.extend(finish_tool_calls(tool_bufs, event_tx));

        let stop = match self.stop {
            Some(Stop::Completed) => StopReason::from_content(&content),
            Some(Stop::MaxTokens) => StopReason::max_tokens(&content),
            Some(Stop::Error(message)) => StopReason::Error(message),
            None => StopReason::Dropped,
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
    fn tool_exchange_becomes_function_call_and_output() {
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
                    // The agent loop renders the envelope header into the
                    // content, so the Responses wire (which has no is_error)
                    // still carries the failure class.
                    content: "[result ok=false category=invalid-code retryable=yes]\nINVALID: x"
                        .to_string(),
                    is_error: Some(true),
                }],
            },
        ];
        let out = to_responses_input(&msgs);
        assert_eq!(out[0]["type"], "function_call");
        assert_eq!(out[0]["call_id"], "call_1");
        assert_eq!(out[0]["name"], "play_pattern");
        assert_eq!(out[0]["arguments"], "{\"code\":\"bd sd\"}");
        assert_eq!(out[1]["type"], "function_call_output");
        assert_eq!(out[1]["call_id"], "call_1");
        assert!(
            out[1]["output"]
                .as_str()
                .unwrap()
                .starts_with("[result ok=false category=invalid-code")
        );
    }

    #[test]
    fn to_responses_input_preserves_assistant_text_before_function_call() {
        let msgs = vec![ApiMessage {
            role: "assistant".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "Checking sections first.".to_string(),
                },
                ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "list_sections".to_string(),
                    input: json!({}),
                },
            ],
        }];
        let out = to_responses_input(&msgs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"], "assistant");
        assert_eq!(out[0]["content"][0]["type"], "output_text");
        assert_eq!(out[0]["content"][0]["text"], "Checking sections first.");
        assert_eq!(out[1]["type"], "function_call");
        assert_eq!(out[1]["call_id"], "call_1");
    }

    #[test]
    fn parallel_tool_calls_preserve_output_index_order_and_merge_added_with_done() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut acc = ResponsesAccumulator::default();

        // First call (`output_index: 1`) has lexically larger `call_z`, arrives
        // via `added` with only `item.id`, streams deltas by `item_id`, and
        // attaches `call_id` on `done`.
        for ev in [
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "id": "fc_first", "type": "function_call", "name": "upsert_track", "arguments": "" }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "item": { "id": "fc_second", "type": "function_call", "name": "set_tempo", "arguments": "" }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "item_id": "fc_first",
                "delta": "{\"id\":\"bass\","
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 2,
                "item_id": "fc_second",
                "delta": "{\"bpm\":132}"
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "item_id": "fc_first",
                "delta": "\"code\":\"s(\\\"saw\\\")\"}"
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": { "id": "fc_first", "call_id": "call_z", "type": "function_call", "name": "upsert_track", "arguments": "" }
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": { "id": "fc_second", "call_id": "call_a", "type": "function_call", "name": "set_tempo", "arguments": "{\"bpm\":132}" }
            }),
            json!({ "type": "response.completed" }),
        ] {
            acc.process(&ev, &tx);
        }

        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.content.len(), 2);
        match &resp.content[0] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_z");
                assert_eq!(name, "upsert_track");
                assert_eq!(input["id"], "bass");
                assert_eq!(input["code"], "s(\"saw\")");
            }
            other => panic!("expected first tool_use, got {other:?}"),
        }
        match &resp.content[1] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_a");
                assert_eq!(name, "set_tempo");
                assert_eq!(input["bpm"], 132);
            }
            other => panic!("expected second tool_use, got {other:?}"),
        }
    }

    #[test]
    fn message_done_assembles_all_output_text_parts_and_skips_delta_streamed_items() {
        let (tx, _rx) = mpsc::unbounded_channel();
        // Case 1: no deltas arrived; `output_item.done` carries multiple parts.
        let mut acc = ResponsesAccumulator::default();
        acc.process(
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "msg_1",
                    "type": "message",
                    "content": [
                        { "type": "output_text", "text": "First part. " },
                        { "type": "output_text", "text": "Second part." }
                    ]
                }
            }),
            &tx,
        );
        acc.process(&json!({ "type": "response.completed" }), &tx);
        let resp = acc.finalize(&tx);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "First part. Second part."),
            other => panic!("expected text, got {other:?}"),
        }

        // Case 2: `msg_1` streamed via `output_text.delta`, then `msg_1` done
        // (must not duplicate), followed by `msg_2` done without deltas (must
        // append).
        let mut acc2 = ResponsesAccumulator::default();
        acc2.process(
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_1",
                "output_index": 0,
                "delta": "Streamed. "
            }),
            &tx,
        );
        acc2.process(
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "msg_1",
                    "type": "message",
                    "content": [{ "type": "output_text", "text": "Streamed. " }]
                }
            }),
            &tx,
        );
        acc2.process(
            &json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "id": "msg_2",
                    "type": "message",
                    "content": [
                        { "type": "output_text", "text": "Follow-up A. " },
                        { "type": "output_text", "text": "Follow-up B." }
                    ]
                }
            }),
            &tx,
        );
        acc2.process(&json!({ "type": "response.completed" }), &tx);
        let resp2 = acc2.finalize(&tx);
        match &resp2.content[0] {
            ContentBlock::Text { text } => {
                assert_eq!(text, "Streamed. Follow-up A. Follow-up B.");
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn incomplete_response_preserves_parse_error_and_distinguishes_zero_arg_calls() {
        let (tx, _rx) = mpsc::unbounded_channel();
        // Completed zero-arg call followed by `response.incomplete` -> no cut_tool.
        let mut acc_ok = ResponsesAccumulator::default();
        acc_ok.process(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": "fc_0", "call_id": "call_0", "type": "function_call", "name": "list_sections", "arguments": "" }
            }),
            &tx,
        );
        acc_ok.process(
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": { "id": "fc_0", "call_id": "call_0", "type": "function_call", "name": "list_sections", "arguments": "{}" }
            }),
            &tx,
        );
        acc_ok.process(&json!({ "type": "response.incomplete" }), &tx);
        let resp_ok = acc_ok.finalize(&tx);
        assert_eq!(resp_ok.stop, StopReason::MaxTokens { cut_tool: None });

        // Unclosed call cut mid-JSON -> preserves parse error and sets cut_tool.
        let mut acc_cut = ResponsesAccumulator::default();
        acc_cut.process(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": "fc_1", "call_id": "call_cut", "type": "function_call", "name": "play_pattern", "arguments": "" }
            }),
            &tx,
        );
        acc_cut.process(
            &json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_1",
                "delta": "{\"code\":\"s(\\\"bd"
            }),
            &tx,
        );
        acc_cut.process(&json!({ "type": "response.incomplete" }), &tx);
        let resp_cut = acc_cut.finalize(&tx);
        assert_eq!(
            resp_cut.stop,
            StopReason::MaxTokens {
                cut_tool: Some("call_cut".to_string())
            }
        );
        match &resp_cut.content[0] {
            ContentBlock::ToolUse { input, .. } => {
                assert!(tool_input_parse_error(input).is_some());
            }
            other => panic!("expected tool_use, got {other:?}"),
        }

        // Unclosed call cut before any arguments arrived -> still flagged as cut_tool.
        let mut acc_empty_cut = ResponsesAccumulator::default();
        acc_empty_cut.process(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": "fc_2", "call_id": "call_empty_cut", "type": "function_call", "name": "play_pattern", "arguments": "" }
            }),
            &tx,
        );
        acc_empty_cut.process(&json!({ "type": "response.incomplete" }), &tx);
        let resp_empty_cut = acc_empty_cut.finalize(&tx);
        assert_eq!(
            resp_empty_cut.stop,
            StopReason::MaxTokens {
                cut_tool: Some("call_empty_cut".to_string())
            }
        );
    }
}
