use crate::sse::StreamDecoder;
use crate::types::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::sync::mpsc;
use tracing::{debug, warn};

enum TrackedBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        initial_input: Value,
        input_buf: String,
        final_input: Option<Value>,
    },
    /// Occupies a wire index for non-canonical blocks (`thinking`,
    /// `redacted_thinking`, `server_tool_use`, etc.) so subsequent blocks keep
    /// their exact wire indices.
    Ignored,
}

fn resolve_tool_input(name: &str, initial_input: &Value, input_buf: &str, closed: bool) -> Value {
    if input_buf.trim().is_empty() {
        if initial_input.as_object().is_some_and(|m| !m.is_empty()) {
            initial_input.clone()
        } else if closed {
            json!({})
        } else {
            make_invalid_tool_input(
                input_buf,
                "incomplete tool input: stream ended before content_block_stop",
            )
        }
    } else {
        match serde_json::from_str::<Value>(input_buf) {
            Ok(parsed) => parsed,
            Err(e) => {
                warn!(
                    "tool '{name}' input JSON unparseable ({e}); {} bytes buffered",
                    input_buf.len()
                );
                make_invalid_tool_input(input_buf, &e.to_string())
            }
        }
    }
}

/// Accumulates streaming SSE events into a complete MessagesResponse.
pub struct StreamAccumulator {
    blocks: BTreeMap<usize, TrackedBlock>,
    stop_reason: Option<String>,
    /// `message_stop` arrived. Without it the stream ended early.
    complete: bool,
    /// An `error` event arrived; the API gave up on this response.
    error: Option<String>,
    message_id: Option<String>,
    input_tokens: u32,
    output_tokens: u32,
}

impl Default for StreamAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self {
            blocks: BTreeMap::new(),
            stop_reason: None,
            complete: false,
            error: None,
            message_id: None,
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    pub fn process_event(
        &mut self,
        event: &StreamEvent,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        match event {
            StreamEvent::MessageStart { message } => {
                self.message_id = Some(message.id.clone());
                self.input_tokens = message.usage.input_tokens;
                debug!("message started: {}", message.id);
            }

            StreamEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                let tracked = match content_block {
                    StreamContentBlock::Text { text } => TrackedBlock::Text { text: text.clone() },
                    StreamContentBlock::ToolUse { id, name, input } => TrackedBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        initial_input: input.clone(),
                        input_buf: String::new(),
                        final_input: None,
                    },
                    StreamContentBlock::Other => TrackedBlock::Ignored,
                };
                self.blocks.insert(*index, tracked);
            }

            StreamEvent::ContentBlockDelta { index, delta } => match delta {
                DeltaBlock::TextDelta { text } => {
                    match self.blocks.get_mut(index) {
                        Some(TrackedBlock::Text { text: buf }) => buf.push_str(text),
                        None => {
                            self.blocks
                                .insert(*index, TrackedBlock::Text { text: text.clone() });
                        }
                        _ => {}
                    }
                    let _ = event_tx.send(AgentEvent::TextDelta { text: text.clone() });
                }
                DeltaBlock::InputJsonDelta { partial_json } => {
                    if let Some(TrackedBlock::ToolUse { input_buf, .. }) =
                        self.blocks.get_mut(index)
                    {
                        input_buf.push_str(partial_json);
                    }
                }
                DeltaBlock::Other => {}
            },

            StreamEvent::ContentBlockStop { index } => {
                if let Some(TrackedBlock::ToolUse {
                    id,
                    name,
                    initial_input,
                    input_buf,
                    final_input,
                }) = self.blocks.get_mut(index)
                    && final_input.is_none()
                {
                    let parsed = resolve_tool_input(name, initial_input, input_buf, true);
                    let _ = event_tx.send(AgentEvent::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: parsed.clone(),
                    });
                    *final_input = Some(parsed);
                }
            }

            StreamEvent::MessageDelta { delta, usage } => {
                if let Some(reason) = &delta.stop_reason {
                    self.stop_reason = Some(reason.clone());
                }
                if let Some(u) = usage {
                    self.output_tokens = u.output_tokens;
                }
            }

            StreamEvent::MessageStop => {
                debug!("message complete");
                self.complete = true;
            }

            StreamEvent::Ping | StreamEvent::Other => {}

            StreamEvent::Error { error } => {
                warn!("Anthropic stream error event: {}", error.message);
                self.error = Some(error.message.clone());
            }
        }
    }

    pub fn into_response(self) -> MessagesResponse {
        let mut content = Vec::new();
        let mut tool_idx = 0usize;
        for block in self.blocks.into_values() {
            match block {
                TrackedBlock::Text { text } => content.push(ContentBlock::Text { text }),
                TrackedBlock::ToolUse {
                    id,
                    name,
                    initial_input,
                    input_buf,
                    final_input,
                } => {
                    let input = final_input.unwrap_or_else(|| {
                        resolve_tool_input(&name, &initial_input, &input_buf, false)
                    });
                    let resolved_id = if id.is_empty() {
                        format!("call_{tool_idx}_{name}")
                    } else {
                        id
                    };
                    tool_idx += 1;
                    content.push(ContentBlock::ToolUse {
                        id: resolved_id,
                        name,
                        input,
                    });
                }
                TrackedBlock::Ignored => {}
            }
        }

        let stop = if let Some(message) = self.error {
            StopReason::Error(message)
        } else if !self.complete {
            StopReason::Dropped
        } else if self.stop_reason.as_deref() == Some("max_tokens") {
            StopReason::max_tokens(&content)
        } else {
            StopReason::from_content(&content)
        };
        MessagesResponse {
            id: self.message_id.unwrap_or_default(),
            content,
            stop,
            usage: Usage {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
            },
        }
    }
}

impl StreamDecoder for StreamAccumulator {
    fn on_event(&mut self, data: &str, event_tx: &mpsc::UnboundedSender<AgentEvent>) {
        match serde_json::from_str::<StreamEvent>(data) {
            Ok(stream_event) => self.process_event(&stream_event, event_tx),
            Err(e) => debug!("failed to parse SSE event: {e}, data: {data}"),
        }
    }

    fn finalize(mut self, event_tx: &mpsc::UnboundedSender<AgentEvent>) -> MessagesResponse {
        if self.complete {
            let mut tool_idx = 0usize;
            for block in self.blocks.values_mut() {
                if let TrackedBlock::ToolUse {
                    id,
                    name,
                    initial_input,
                    input_buf,
                    final_input,
                } = block
                {
                    if final_input.is_none() {
                        let parsed = resolve_tool_input(name, initial_input, input_buf, false);
                        let resolved_id = if id.is_empty() {
                            format!("call_{tool_idx}_{name}")
                        } else {
                            id.clone()
                        };
                        let _ = event_tx.send(AgentEvent::ToolCall {
                            id: resolved_id,
                            name: name.clone(),
                            input: parsed.clone(),
                        });
                        *final_input = Some(parsed);
                    }
                    tool_idx += 1;
                }
            }
        }
        self.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(acc: &mut StreamAccumulator, json: &str) {
        let (tx, _rx) = mpsc::unbounded_channel();
        acc.on_event(json, &tx);
    }

    fn start() -> StreamAccumulator {
        let mut acc = StreamAccumulator::new();
        feed(
            &mut acc,
            r#"{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":3,"output_tokens":0}}}"#,
        );
        acc
    }

    #[test]
    fn missing_message_stop_is_dropped_with_text_kept() {
        let mut acc = start();
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        );
        feed(
            &mut acc,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half a"}}"#,
        );
        let resp = acc.into_response();
        assert_eq!(resp.stop, StopReason::Dropped);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "half a"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn error_event_is_error_stop() {
        let mut acc = start();
        feed(
            &mut acc,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        );
        assert_eq!(
            acc.into_response().stop,
            StopReason::Error("Overloaded".to_string())
        );
    }

    #[test]
    fn max_tokens_names_only_the_cut_tool_and_preserves_parse_error() {
        let mut acc = start();
        // A complete zero-arg call.
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"list_sections","input":{}}}"#,
        );
        feed(
            &mut acc,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        );
        feed(&mut acc, r#"{"type":"content_block_stop","index":0}"#);
        // A second call cut mid-arguments.
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t2","name":"play_pattern","input":{}}}"#,
        );
        feed(
            &mut acc,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"code\": \"s(\\\"bd"}}"#,
        );
        feed(&mut acc, r#"{"type":"content_block_stop","index":1}"#);
        feed(
            &mut acc,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"input_tokens":3,"output_tokens":9}}"#,
        );
        feed(&mut acc, r#"{"type":"message_stop"}"#);
        let resp = acc.into_response();
        assert_eq!(
            resp.stop,
            StopReason::MaxTokens {
                cut_tool: Some("t2".to_string())
            }
        );
        match &resp.content[1] {
            ContentBlock::ToolUse { input, .. } => {
                assert!(
                    tool_input_parse_error(input).is_some(),
                    "expected invalid JSON sentinel, got {input:?}"
                );
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn max_tokens_after_complete_zero_arg_tool_has_no_cut_tool() {
        let mut acc = start();
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"list_sections","input":{}}}"#,
        );
        feed(&mut acc, r#"{"type":"content_block_stop","index":0}"#);
        feed(
            &mut acc,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":5}}"#,
        );
        feed(&mut acc, r#"{"type":"message_stop"}"#);
        let resp = acc.into_response();
        assert_eq!(resp.stop, StopReason::MaxTokens { cut_tool: None });
        match &resp.content[0] {
            ContentBlock::ToolUse { input, .. } => assert_eq!(input, &json!({})),
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn max_tokens_with_unclosed_empty_tool_block_flags_cut_tool() {
        let mut acc = start();
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t_cut","name":"play_pattern","input":{}}}"#,
        );
        feed(
            &mut acc,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":4}}"#,
        );
        feed(&mut acc, r#"{"type":"message_stop"}"#);
        let resp = acc.into_response();
        assert_eq!(
            resp.stop,
            StopReason::MaxTokens {
                cut_tool: Some("t_cut".to_string())
            }
        );
    }

    #[test]
    fn thinking_and_server_blocks_do_not_shift_tool_use_indices() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StreamAccumulator::new();
        for ev in [
            r#"{"type":"message_start","message":{"id":"m2","usage":{"input_tokens":12,"output_tokens":0}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"planning beat..."}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_abc"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"enc_xyz"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Dropping kick"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_3","name":"play_pattern","input":{}}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"code\":\"s(\\\"bd*4\\\")\"}"}}"#,
            r#"{"type":"content_block_stop","index":3}"#,
            r#"{"type":"content_block_start","index":4,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{}}}"#,
            r#"{"type":"content_block_stop","index":4}"#,
            r#"{"type":"content_block_start","index":5,"content_block":{"type":"tool_use","id":"toolu_5","name":"set_tempo","input":{}}}"#,
            r#"{"type":"content_block_delta","index":5,"delta":{"type":"input_json_delta","partial_json":"{\"bpm\":128}"}}"#,
            r#"{"type":"content_block_stop","index":5}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":44}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            acc.on_event(ev, &tx);
        }

        let resp = acc.finalize(&tx);
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.content.len(), 3);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "Dropping kick"),
            other => panic!("expected text, got {other:?}"),
        }
        match &resp.content[1] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_3");
                assert_eq!(name, "play_pattern");
                assert_eq!(input["code"], "s(\"bd*4\")");
            }
            other => panic!("expected first tool_use, got {other:?}"),
        }
        match &resp.content[2] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_5");
                assert_eq!(name, "set_tempo");
                assert_eq!(input["bpm"], 128);
            }
            other => panic!("expected second tool_use, got {other:?}"),
        }

        let mut emitted_tools = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::ToolCall { id, name, input } = ev {
                emitted_tools.push((id, name, input));
            }
        }
        assert_eq!(emitted_tools.len(), 2);
        assert_eq!(emitted_tools[0].0, "toolu_3");
        assert_eq!(emitted_tools[0].2["code"], "s(\"bd*4\")");
        assert_eq!(emitted_tools[1].0, "toolu_5");
        assert_eq!(emitted_tools[1].2["bpm"], 128);
    }

    #[test]
    fn max_tokens_in_prose_has_no_cut_tool() {
        let mut acc = start();
        feed(
            &mut acc,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        );
        feed(
            &mut acc,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"long"}}"#,
        );
        feed(&mut acc, r#"{"type":"content_block_stop","index":0}"#);
        feed(
            &mut acc,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":null}"#,
        );
        feed(&mut acc, r#"{"type":"message_stop"}"#);
        assert_eq!(
            acc.into_response().stop,
            StopReason::MaxTokens { cut_tool: None }
        );
    }
}
