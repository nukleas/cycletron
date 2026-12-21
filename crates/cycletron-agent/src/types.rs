use cycletron_core::types::ToolOutcome;
use serde::{Deserialize, Serialize};

/// A message in the Claude API conversation format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiMessage {
    pub role: String,
    pub content: Vec<ContentBlock>,
}

/// Content block in the Claude API format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },

    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },

    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
}

/// Request body for Claude Messages API. Borrows everything — it exists only
/// to be serialized once per request, and the agent loop makes up to 20
/// requests per user message with the full history and tool schemas each time.
#[derive(Debug, Serialize)]
pub struct MessagesRequest<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    pub system: &'a str,
    pub messages: &'a [ApiMessage],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub tools: &'a [ToolDefinition],
    pub stream: bool,
}

/// Tool definition for the Claude API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// One model response in the canonical shape, assembled by a provider codec
/// from its stream.
#[derive(Debug)]
pub struct MessagesResponse {
    pub id: String,
    pub content: Vec<ContentBlock>,
    pub stop: StopReason,
    pub usage: Usage,
}

/// Sentinel key placed inside [`ContentBlock::ToolUse`]'s `input` when streamed
/// tool arguments were non-empty invalid JSON or truncated before block close.
pub const INVALID_TOOL_JSON_KEY: &str = "__cycletron_invalid_tool_json__";

/// Build a sentinel tool-input value preserving the JSON parse error and a
/// 240-char preview of the raw argument buffer.
pub fn make_invalid_tool_input(raw: &str, err: &str) -> serde_json::Value {
    serde_json::json!({
        INVALID_TOOL_JSON_KEY: {
            "error": err,
            "raw_preview": raw.chars().take(240).collect::<String>(),
        }
    })
}

/// Extract the parse error message if `input` was created by
/// [`make_invalid_tool_input`].
pub fn tool_input_parse_error(input: &serde_json::Value) -> Option<&str> {
    input
        .get(INVALID_TOOL_JSON_KEY)
        .and_then(|v| v.get("error"))
        .and_then(serde_json::Value::as_str)
}

/// Why a response ended. Every codec reduces its wire format to this, so the
/// agent loop never reads provider strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The model finished and wants its tool calls run.
    ToolUse,
    /// Output hit the token limit. `cut_tool` names the trailing `tool_use`
    /// whose arguments failed to parse or never closed when the cut landed
    /// inside one; completed zero-argument `{}` calls are not flagged.
    MaxTokens { cut_tool: Option<String> },
    /// The stream ended without its terminal event: the connection dropped.
    /// `content` holds whatever arrived before that.
    Dropped,
    /// The provider sent an error event mid-stream.
    Error(String),
}

impl StopReason {
    /// Stop for a stream that completed normally: `ToolUse` when the content
    /// carries a tool call, `EndTurn` otherwise.
    pub fn from_content(content: &[ContentBlock]) -> Self {
        if content
            .iter()
            .any(|c| matches!(c, ContentBlock::ToolUse { .. }))
        {
            Self::ToolUse
        } else {
            Self::EndTurn
        }
    }

    /// `MaxTokens` with the cut tool identified: the last content block, when
    /// it is a `tool_use` whose `input` carries a parse/truncation error.
    pub fn max_tokens(content: &[ContentBlock]) -> Self {
        let cut_tool = match content.last() {
            Some(ContentBlock::ToolUse { id, input, .. })
                if tool_input_parse_error(input).is_some() =>
            {
                Some(id.clone())
            }
            _ => None,
        };
        Self::MaxTokens { cut_tool }
    }
}

/// The `message_start` payload: only the id and input usage matter.
#[derive(Debug, Deserialize)]
pub struct MessageStartBody {
    pub id: String,
    pub usage: Usage,
}

#[derive(Debug, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u32,
    #[serde(default)]
    pub output_tokens: u32,
}

/// Content block header in an Anthropic `content_block_start` SSE frame.
/// Unrecognized block types (`thinking`, `redacted_thinking`, `server_tool_use`,
/// etc.) deserialize as `Other` so they never fail event parsing or shift block
/// indices.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum StreamContentBlock {
    #[serde(rename = "text")]
    Text {
        #[serde(default)]
        text: String,
    },

    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: serde_json::Value,
    },

    #[serde(other)]
    Other,
}

/// SSE streaming event types from Claude API.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum StreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageStartBody },

    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: StreamContentBlock,
    },

    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: DeltaBlock },

    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },

    #[serde(rename = "message_delta")]
    MessageDelta {
        delta: MessageDeltaBody,
        usage: Option<Usage>,
    },

    #[serde(rename = "message_stop")]
    MessageStop,

    #[serde(rename = "ping")]
    Ping,

    #[serde(rename = "error")]
    Error { error: ApiError },

    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum DeltaBlock {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },

    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },

    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub struct MessageDeltaBody {
    pub stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub message: String,
}

/// Events emitted by the agent loop to the UI.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum AgentEvent {
    /// Streaming text token from AI.
    #[serde(rename = "text_delta")]
    TextDelta { text: String },

    /// AI is calling a tool. `id` pairs it with its `tool_result`.
    #[serde(rename = "tool_call")]
    ToolCall {
        id: String,
        name: String,
        input: serde_json::Value,
    },

    /// A tool finished: its typed envelope and how long it ran.
    #[serde(rename = "tool_result")]
    ToolResult {
        id: String,
        name: String,
        outcome: ToolOutcome,
        duration_ms: u64,
    },

    /// A tool asks the frontend to act: `__set_code_and_play` (payload = the
    /// code), `__stop_playback`, `__set_tempo` (payload = bpm),
    /// `__library_changed` (payload = the song's @path). Tools have no
    /// AppHandle, so this is how they reach the REPL and the file tree.
    #[serde(rename = "ui_action")]
    UiAction { name: String, payload: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invalid_tool_input_round_trips_parse_error_and_truncates_preview() {
        let long_raw = format!("{{\"code\":\"{}", "a".repeat(300));
        let val = make_invalid_tool_input(&long_raw, "EOF while parsing a string");
        assert_eq!(
            tool_input_parse_error(&val),
            Some("EOF while parsing a string")
        );
        let preview = val[INVALID_TOOL_JSON_KEY]["raw_preview"]
            .as_str()
            .expect("raw_preview string");
        assert_eq!(preview.chars().count(), 240);
        assert!(tool_input_parse_error(&json!({})).is_none());
        assert!(tool_input_parse_error(&json!({"code": "bd sd"})).is_none());
    }

    #[test]
    fn max_tokens_does_not_flag_complete_zero_arg_tool() {
        let blocks = vec![ContentBlock::ToolUse {
            id: "t1".to_string(),
            name: "list_sections".to_string(),
            input: json!({}),
        }];
        assert_eq!(
            StopReason::max_tokens(&blocks),
            StopReason::MaxTokens { cut_tool: None }
        );
    }

    #[test]
    fn max_tokens_flags_trailing_tool_with_invalid_json_sentinel() {
        let blocks = vec![
            ContentBlock::ToolUse {
                id: "t1".to_string(),
                name: "list_sections".to_string(),
                input: json!({}),
            },
            ContentBlock::ToolUse {
                id: "t2".to_string(),
                name: "play_pattern".to_string(),
                input: make_invalid_tool_input("{\"code\":\"bd", "EOF while parsing a string"),
            },
        ];
        assert_eq!(
            StopReason::max_tokens(&blocks),
            StopReason::MaxTokens {
                cut_tool: Some("t2".to_string())
            }
        );
    }

    #[test]
    fn stream_event_tolerates_thinking_and_unknown_blocks() {
        let thinking: StreamEvent = serde_json::from_str(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        )
        .expect("thinking start");
        assert!(matches!(
            thinking,
            StreamEvent::ContentBlockStart {
                index: 0,
                content_block: StreamContentBlock::Other
            }
        ));

        let redacted: StreamEvent = serde_json::from_str(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"abc"}}"#,
        )
        .expect("redacted_thinking start");
        assert!(matches!(
            redacted,
            StreamEvent::ContentBlockStart {
                index: 1,
                content_block: StreamContentBlock::Other
            }
        ));

        let delta: StreamEvent = serde_json::from_str(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
        )
        .expect("thinking_delta");
        assert!(matches!(
            delta,
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: DeltaBlock::Other
            }
        ));
    }
}
