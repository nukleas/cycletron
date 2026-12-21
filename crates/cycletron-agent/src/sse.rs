//! Shared SSE plumbing for the streaming provider codecs.
//!
//! Every backend (Anthropic Messages, OpenAI chat/completions, Codex Responses)
//! drives the same request → SSE → canonical-response pipeline: POST a streaming
//! request, bail on a non-2xx status, then read `data:` events one at a time,
//! skip the empty / `[DONE]` terminators, and hand each payload to a
//! provider-specific [`StreamDecoder`]. Only the request body, the per-event
//! decode, and the finalize step differ — those stay in each codec; the loop
//! lives here so a streaming fix lands in one place instead of three.

use crate::client::AgentError;
use crate::types::{AgentEvent, ContentBlock, MessagesResponse, make_invalid_tool_input};
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, warn};

/// Per-chunk idle read timeout for active SSE streams and response headers.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Maximum bytes read from a non-2xx HTTP error response body.
pub const MAX_ERROR_BODY_BYTES: usize = 4096;

/// Maximum bytes buffered for a single SSE line or accumulated `data:` event.
pub const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// Shared HTTP client configuration for all streaming LLM providers: bounded
/// TCP connect timeout (so dead local/remote endpoints cannot hang a turn
/// indefinitely) and TCP keepalive across long SSE streams, with no total
/// wall-clock cap on active token streaming.
pub fn build_http_client(headers: HeaderMap) -> reqwest::Client {
    reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .expect("failed to build HTTP client")
}

/// The decode half of a streaming response. The shared [`drive_stream`] loop
/// owns the transport; the decoder owns the wire format (it parses its own
/// events and logs+ignores its own parse errors).
pub trait StreamDecoder {
    /// Handle one SSE `data:` payload (never empty, never `[DONE]`).
    fn on_event(&mut self, data: &str, event_tx: &mpsc::UnboundedSender<AgentEvent>);

    /// The `[DONE]` terminator arrived. Only the OpenAI chat wire sends one.
    fn on_done(&mut self) {}

    /// Consume the decoder and produce the canonical response. A stream that
    /// ended early must come back as `StopReason::Dropped`, never as an error:
    /// the text that did arrive is kept.
    fn finalize(self, event_tx: &mpsc::UnboundedSender<AgentEvent>) -> MessagesResponse;
}

/// Framing errors produced by [`SseFramer`] when a single line or accumulated
/// `data:` event exceeds [`MAX_SSE_EVENT_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SseFrameError {
    #[error("SSE line exceeded {max_bytes} bytes")]
    LineTooLarge { max_bytes: usize },
    #[error("SSE data event exceeded {max_bytes} bytes")]
    EventTooLarge { max_bytes: usize },
}

/// Owned WHATWG-compliant SSE `data:` framer.
///
/// Handles leading UTF-8 BOM stripping (even when split across chunks),
/// incremental UTF-8 decoding with lossy replacement of invalid sequences,
/// `\r\n` / `\n` / `\r` line endings across arbitrary chunk boundaries,
/// `:` comment lines, multi-line `data:` concatenation, strict per-line and
/// per-event memory bounds, and flushing pending non-empty `data:` on clean EOF.
pub struct SseFramer {
    max_event_bytes: usize,
    at_stream_start: bool,
    utf8_tail: [u8; 3],
    utf8_tail_len: usize,
    pending_cr: bool,
    line_buf: String,
    line_overflow: bool,
    data_buf: String,
    has_data: bool,
    event_overflow: bool,
}

impl Default for SseFramer {
    fn default() -> Self {
        Self::new(MAX_SSE_EVENT_BYTES)
    }
}

impl SseFramer {
    pub fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            at_stream_start: true,
            utf8_tail: [0; 3],
            utf8_tail_len: 0,
            pending_cr: false,
            line_buf: String::new(),
            line_overflow: false,
            data_buf: String::new(),
            has_data: false,
            event_overflow: false,
        }
    }

    /// Feed a raw byte chunk into the framer, invoking `on_frame` for each
    /// completed `data:` event (or size-limit violation).
    pub fn push_bytes<F>(&mut self, mut chunk: &[u8], mut on_frame: F)
    where
        F: FnMut(Result<String, SseFrameError>),
    {
        self.push_bytes_inner(&mut chunk, &mut on_frame);
    }

    fn push_bytes_inner<F>(&mut self, chunk: &mut &[u8], on_frame: &mut F)
    where
        F: FnMut(Result<String, SseFrameError>),
    {
        while self.utf8_tail_len > 0 && !chunk.is_empty() {
            let take = chunk.len().min(4 - self.utf8_tail_len);
            let mut combined = [0u8; 4];
            combined[..self.utf8_tail_len].copy_from_slice(&self.utf8_tail[..self.utf8_tail_len]);
            combined[self.utf8_tail_len..self.utf8_tail_len + take].copy_from_slice(&chunk[..take]);
            let combined_len = self.utf8_tail_len + take;

            match std::str::from_utf8(&combined[..combined_len]) {
                Ok(valid) => {
                    self.utf8_tail_len = 0;
                    self.push_str(valid, on_frame);
                    *chunk = &chunk[take..];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&combined[..valid_up_to]) {
                            self.push_str(valid, on_frame);
                        }
                        let consumed_from_chunk = valid_up_to - self.utf8_tail_len;
                        self.utf8_tail_len = 0;
                        *chunk = &chunk[consumed_from_chunk..];
                    } else if let Some(invalid_len) = err.error_len() {
                        self.push_str("\u{FFFD}", on_frame);
                        if invalid_len <= self.utf8_tail_len {
                            self.utf8_tail
                                .copy_within(invalid_len..self.utf8_tail_len, 0);
                            self.utf8_tail_len -= invalid_len;
                        } else {
                            let consumed_from_chunk = invalid_len - self.utf8_tail_len;
                            self.utf8_tail_len = 0;
                            *chunk = &chunk[consumed_from_chunk..];
                        }
                    } else {
                        self.utf8_tail[..combined_len].copy_from_slice(&combined[..combined_len]);
                        self.utf8_tail_len = combined_len;
                        *chunk = &chunk[take..];
                    }
                }
            }
        }

        while !chunk.is_empty() {
            match std::str::from_utf8(chunk) {
                Ok(valid) => {
                    self.push_str(valid, on_frame);
                    *chunk = &[];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&chunk[..valid_up_to]) {
                            self.push_str(valid, on_frame);
                        }
                        *chunk = &chunk[valid_up_to..];
                    }
                    if let Some(invalid_len) = err.error_len() {
                        self.push_str("\u{FFFD}", on_frame);
                        *chunk = &chunk[invalid_len..];
                    } else {
                        let rem = chunk.len();
                        self.utf8_tail[..rem].copy_from_slice(chunk);
                        self.utf8_tail_len = rem;
                        *chunk = &[];
                    }
                }
            }
        }
    }

    /// Complete the stream on clean EOF, flushing any trailing incomplete UTF-8
    /// sequence, final unterminated line, and pending non-empty `data:` event.
    pub fn finish<F>(&mut self, mut on_frame: F)
    where
        F: FnMut(Result<String, SseFrameError>),
    {
        if self.utf8_tail_len > 0 {
            self.utf8_tail_len = 0;
            self.push_str("\u{FFFD}", &mut on_frame);
        }
        self.pending_cr = false;
        if !self.line_buf.is_empty() || self.line_overflow {
            self.finish_line(&mut on_frame);
        }
        if self.event_overflow {
            self.event_overflow = false;
            self.data_buf.clear();
            self.has_data = false;
        } else if self.has_data && !self.data_buf.is_empty() {
            let data = std::mem::take(&mut self.data_buf);
            self.has_data = false;
            on_frame(Ok(data));
        } else {
            self.data_buf.clear();
            self.has_data = false;
        }
    }

    fn push_str<F>(&mut self, mut s: &str, on_frame: &mut F)
    where
        F: FnMut(Result<String, SseFrameError>),
    {
        if s.is_empty() {
            return;
        }
        if self.at_stream_start {
            self.at_stream_start = false;
            s = s.strip_prefix('\u{feff}').unwrap_or(s);
            if s.is_empty() {
                return;
            }
        }
        if self.pending_cr {
            self.pending_cr = false;
            if let Some(rest) = s.strip_prefix('\n') {
                s = rest;
                if s.is_empty() {
                    return;
                }
            }
        }

        while !s.is_empty() {
            if let Some(pos) = s.bytes().position(|b| b == b'\r' || b == b'\n') {
                let segment = &s[..pos];
                let sep = s.as_bytes()[pos];
                self.append_to_line(segment);
                self.finish_line(on_frame);

                if sep == b'\r' {
                    if s.as_bytes().get(pos + 1) == Some(&b'\n') {
                        s = &s[pos + 2..];
                    } else {
                        s = &s[pos + 1..];
                        if s.is_empty() {
                            self.pending_cr = true;
                            break;
                        }
                    }
                } else {
                    s = &s[pos + 1..];
                }
            } else {
                self.append_to_line(s);
                break;
            }
        }
    }

    fn append_to_line(&mut self, segment: &str) {
        if segment.is_empty() || self.line_overflow {
            return;
        }
        if self.line_buf.len().saturating_add(segment.len()) > self.max_event_bytes {
            self.line_buf.clear();
            self.line_buf.shrink_to(4096);
            self.line_overflow = true;
        } else {
            self.line_buf.push_str(segment);
        }
    }

    fn finish_line<F>(&mut self, on_frame: &mut F)
    where
        F: FnMut(Result<String, SseFrameError>),
    {
        if self.line_overflow {
            self.line_overflow = false;
            self.line_buf.clear();
            if !self.event_overflow {
                self.data_buf.clear();
                self.data_buf.shrink_to(4096);
                self.has_data = false;
                self.event_overflow = true;
                on_frame(Err(SseFrameError::LineTooLarge {
                    max_bytes: self.max_event_bytes,
                }));
            }
            return;
        }

        if self.line_buf.is_empty() {
            if self.event_overflow {
                self.event_overflow = false;
                self.data_buf.clear();
                self.has_data = false;
            } else if self.has_data {
                let data = std::mem::take(&mut self.data_buf);
                self.has_data = false;
                on_frame(Ok(data));
            }
            return;
        }

        if self.line_buf.starts_with(':') {
            self.line_buf.clear();
            return;
        }

        if !self.event_overflow {
            let (field, value) = match self.line_buf.split_once(':') {
                Some((f, rest)) => (f, rest.strip_prefix(' ').unwrap_or(rest)),
                None => (self.line_buf.as_str(), ""),
            };
            if field == "data" {
                let sep_bytes = usize::from(self.has_data);
                let needed = self
                    .data_buf
                    .len()
                    .saturating_add(sep_bytes)
                    .saturating_add(value.len());
                if needed > self.max_event_bytes {
                    self.data_buf.clear();
                    self.data_buf.shrink_to(4096);
                    self.has_data = false;
                    self.event_overflow = true;
                    on_frame(Err(SseFrameError::EventTooLarge {
                        max_bytes: self.max_event_bytes,
                    }));
                } else {
                    if self.has_data {
                        self.data_buf.push('\n');
                    }
                    self.data_buf.push_str(value);
                    self.has_data = true;
                }
            }
        }

        self.line_buf.clear();
    }
}

fn format_timeout_message(idle_timeout: Duration) -> String {
    if idle_timeout.as_secs() > 0 && idle_timeout.subsec_nanos() == 0 {
        format!(
            "Stream timed out after {}s with no data from provider",
            idle_timeout.as_secs()
        )
    } else {
        format!(
            "Stream timed out after {}ms with no data from provider",
            idle_timeout.as_millis()
        )
    }
}

async fn read_bounded_error_body(
    response: &mut reqwest::Response,
    idle_timeout: Duration,
) -> String {
    let mut buf = Vec::new();
    while buf.len() < MAX_ERROR_BODY_BYTES {
        match tokio::time::timeout(idle_timeout, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let remaining = MAX_ERROR_BODY_BYTES - buf.len();
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn dispatch_sse_frame<D: StreamDecoder>(
    frame: Result<String, SseFrameError>,
    decoder: &mut D,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) {
    let data = match frame {
        Ok(d) => d,
        Err(e) => {
            warn!("skipping malformed SSE frame: {e}");
            return;
        }
    };
    if data == "[DONE]" {
        decoder.on_done();
        return;
    }
    if data.is_empty() {
        return;
    }
    decoder.on_event(&data, event_tx);
}

/// POST a streaming `request` and fold its SSE stream into a [`MessagesResponse`]
/// via `decoder`. Errors on a failed request, a non-success HTTP status, or a
/// stalled stream exceeding [`STREAM_IDLE_TIMEOUT`]. Once the stream is open,
/// an oversized frame is logged and skipped, and a transport reset ends the
/// stream so the decoder reports `Dropped`.
pub async fn drive_stream<D: StreamDecoder + Send>(
    request: reqwest::RequestBuilder,
    decoder: D,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Result<MessagesResponse, AgentError> {
    drive_stream_with_timeout(request, decoder, event_tx, STREAM_IDLE_TIMEOUT).await
}

/// Same as [`drive_stream`], with a caller-specified per-chunk `idle_timeout`.
pub async fn drive_stream_with_timeout<D: StreamDecoder + Send>(
    request: reqwest::RequestBuilder,
    mut decoder: D,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    idle_timeout: Duration,
) -> Result<MessagesResponse, AgentError> {
    let mut response = match tokio::time::timeout(idle_timeout, request.send()).await {
        Err(_) => {
            let msg = format_timeout_message(idle_timeout);
            error!("{msg}");
            return Err(AgentError::Http(msg));
        }
        Ok(Err(e)) => return Err(AgentError::Http(e.to_string())),
        Ok(Ok(resp)) => resp,
    };

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = read_bounded_error_body(&mut response, idle_timeout).await;
        return Err(AgentError::Api { status, body });
    }

    let mut framer = SseFramer::new(MAX_SSE_EVENT_BYTES);
    let mut clean_eof = false;

    loop {
        match tokio::time::timeout(idle_timeout, response.chunk()).await {
            Err(_) => {
                let msg = format_timeout_message(idle_timeout);
                error!("{msg}");
                return Err(AgentError::Http(msg));
            }
            Ok(Err(e)) => {
                error!("connection lost mid-stream: {e}");
                break;
            }
            Ok(Ok(None)) => {
                clean_eof = true;
                break;
            }
            Ok(Ok(Some(chunk))) => {
                framer.push_bytes(&chunk, |frame| {
                    dispatch_sse_frame(frame, &mut decoder, event_tx);
                });
            }
        }
    }

    if clean_eof {
        framer.finish(|frame| {
            dispatch_sse_frame(frame, &mut decoder, event_tx);
        });
    }

    Ok(decoder.finalize(event_tx))
}

/// A tool call assembled from streamed deltas — shared by the OpenAI-family
/// codecs (chat/completions and Codex Responses), which both reconstruct a call
/// from `id` / `name` / partial `arguments` fragments.
#[derive(Default)]
pub struct ToolBuf {
    pub id: String,
    pub name: String,
    pub args: String,
    /// Set when the wire protocol opens a tool item explicitly and the stream
    /// ends before its closing event arrives.
    pub unclosed: bool,
}

/// Turn streamed tool-call buffers into canonical [`ContentBlock::ToolUse`]
/// blocks, emitting an [`AgentEvent::ToolCall`] for each. Empty arguments on a
/// closed item become `{}`; non-empty unparseable JSON (or an unclosed empty
/// item) is preserved via [`make_invalid_tool_input`] so
/// [`crate::types::StopReason::max_tokens`] accurately distinguishes truncated
/// calls from valid zero-argument calls. Missing IDs are synthesized with the
/// call index (`call_{i}_{name}`) so parallel calls never collide.
pub fn finish_tool_calls(
    tools: impl IntoIterator<Item = ToolBuf>,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();

    for (i, buf) in tools.into_iter().enumerate() {
        let input: Value = if buf.args.trim().is_empty() {
            if buf.unclosed {
                make_invalid_tool_input(
                    &buf.args,
                    "incomplete tool input: stream ended before item completed",
                )
            } else {
                json!({})
            }
        } else {
            match serde_json::from_str(&buf.args) {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        "tool '{}' input JSON unparseable ({e}); {} bytes buffered",
                        buf.name,
                        buf.args.len()
                    );
                    make_invalid_tool_input(&buf.args, &e.to_string())
                }
            }
        };

        let id = if buf.id.is_empty() {
            format!("call_{i}_{}", buf.name)
        } else {
            buf.id
        };
        let _ = event_tx.send(AgentEvent::ToolCall {
            id: id.clone(),
            name: buf.name.clone(),
            input: input.clone(),
        });

        blocks.push(ContentBlock::ToolUse {
            id,
            name: buf.name,
            input,
        });
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StopReason, Usage, tool_input_parse_error};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn collect_frames(chunks: &[&[u8]], max_bytes: usize) -> Vec<Result<String, SseFrameError>> {
        let mut framer = SseFramer::new(max_bytes);
        let mut out = Vec::new();
        for chunk in chunks {
            framer.push_bytes(chunk, |f| out.push(f));
        }
        framer.finish(|f| out.push(f));
        out
    }

    #[test]
    fn strips_leading_utf8_bom_single_and_split_chunks_without_panic() {
        let full = b"\xEF\xBB\xBFdata: {\"ok\":true}\n\n";
        assert_eq!(
            collect_frames(&[full], 1024),
            vec![Ok("{\"ok\":true}".to_string())]
        );

        // Split the 3-byte BOM across three 1-byte chunks; interior U+FEFF must
        // remain intact.
        let rest = "data: \u{feff}hello\n\n".as_bytes();
        assert_eq!(
            collect_frames(&[&[0xEF], &[0xBB], &[0xBF], rest], 1024),
            vec![Ok("\u{feff}hello".to_string())]
        );

        // Incomplete 2-byte prefix followed by ASCII is invalid UTF-8, not a BOM.
        assert!(collect_frames(&[&[0xEF, 0xBB], b"data: hi\n\n"], 1024).is_empty());
    }

    #[test]
    fn invalid_two_byte_prefix_before_field_does_not_drop_subsequent_events() {
        // `\xEF\xBBdata: first\n\ndata: second\n\n` -> first line becomes
        // `\u{FFFD}data: first` (unknown field name, ignored), second event
        // still frames cleanly.
        let frames = collect_frames(&[&[0xEF, 0xBB], b"data: first\n\ndata: second\n\n"], 1024);
        assert_eq!(frames, vec![Ok("second".to_string())]);
    }

    #[test]
    fn decodes_multibyte_utf8_across_every_byte_boundary_and_replaces_invalid_bytes() {
        let payload = "\u{feff}: keep-alive\r\ndata: 🎵 café — ♩♪♫\r\ndata: line 2\r\r";
        let one_shot = collect_frames(&[payload.as_bytes()], 1024);
        assert_eq!(one_shot, vec![Ok("🎵 café — ♩♪♫\nline 2".to_string())]);

        for step in 1..=5 {
            let pieces: Vec<&[u8]> = payload.as_bytes().chunks(step).collect();
            assert_eq!(
                collect_frames(&pieces, 1024),
                one_shot,
                "mismatch at chunk step {step}"
            );
        }

        // Genuinely invalid UTF-8 bytes become U+FFFD without unbounded buffering.
        let mut raw = Vec::from(&b"data: pre "[..]);
        raw.extend_from_slice(&[0xFF, 0x80]);
        raw.extend_from_slice(b" post\n\n");
        let pieces: Vec<&[u8]> = raw.chunks(1).collect();
        assert_eq!(
            collect_frames(&pieces, 1024),
            vec![Ok("pre \u{FFFD}\u{FFFD} post".to_string())]
        );
    }

    #[test]
    fn supports_crlf_lf_and_cr_line_endings_and_flushes_pending_data_on_eof() {
        let stream = concat!(
            ": comment\r",
            "data: cr-event\r\r",
            "event: custom\r\n",
            "data:  leading-space-kept\r\n",
            "data:second-line\r\n",
            "\r\n",
            "data: eof-with-newline\n",
        );
        for step in [1usize, 2, 3, 7, stream.len()] {
            let pieces: Vec<&[u8]> = stream.as_bytes().chunks(step).collect();
            assert_eq!(
                collect_frames(&pieces, 1024),
                vec![
                    Ok("cr-event".to_string()),
                    Ok(" leading-space-kept\nsecond-line".to_string()),
                    Ok("eof-with-newline".to_string()),
                ],
                "failed at chunk step {step}"
            );
        }

        // Also flushes when the final line lacks even a trailing newline on clean EOF.
        assert_eq!(
            collect_frames(&[b"data: eof-no-newline"], 1024),
            vec![Ok("eof-no-newline".to_string())]
        );
    }

    #[test]
    fn caps_oversized_line_and_event_buffers_and_recovers_on_next_event() {
        // Single line without newline exceeding max_bytes (32 bytes).
        let mut huge_line = Vec::from(&b"data: "[..]);
        huge_line.extend(std::iter::repeat_n(b'x', 200));
        huge_line.extend_from_slice(b"\n\ndata: after_line_overflow\n\n");
        let frames = collect_frames(&[&huge_line], 32);
        assert_eq!(
            frames,
            vec![
                Err(SseFrameError::LineTooLarge { max_bytes: 32 }),
                Ok("after_line_overflow".to_string()),
            ]
        );

        // Multi-line data event exceeding max_bytes without blank lines.
        let multi = b"data: 0123456789\ndata: 0123456789\ndata: 0123456789\n\ndata: ok\n\n";
        let frames = collect_frames(&[multi], 25);
        assert_eq!(
            frames,
            vec![
                Err(SseFrameError::EventTooLarge { max_bytes: 25 }),
                Ok("ok".to_string()),
            ]
        );
    }

    #[test]
    fn finish_tool_calls_preserves_invalid_json_and_synthesizes_unique_ids() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let blocks = finish_tool_calls(
            vec![
                ToolBuf {
                    id: String::new(),
                    name: "mute_track".to_string(),
                    args: String::new(),
                    unclosed: false,
                },
                ToolBuf {
                    id: String::new(),
                    name: "mute_track".to_string(),
                    args: "{\"id\":\"bass".to_string(),
                    unclosed: false,
                },
            ],
            &tx,
        );
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_0_mute_track");
                assert_eq!(name, "mute_track");
                assert_eq!(input, &json!({}));
            }
            other => panic!("expected tool_use, got {other:?}"),
        }
        match &blocks[1] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_1_mute_track");
                assert_eq!(name, "mute_track");
                assert!(tool_input_parse_error(input).is_some());
            }
            other => panic!("expected tool_use, got {other:?}"),
        }

        let mut seen_ids = Vec::new();
        while let Ok(AgentEvent::ToolCall { id, .. }) = rx.try_recv() {
            seen_ids.push(id);
        }
        assert_eq!(seen_ids, vec!["call_0_mute_track", "call_1_mute_track"]);
    }

    #[derive(Default)]
    struct CollectDecoder {
        events: Vec<String>,
        done: bool,
    }

    impl StreamDecoder for CollectDecoder {
        fn on_event(&mut self, data: &str, _event_tx: &mpsc::UnboundedSender<AgentEvent>) {
            self.events.push(data.to_string());
        }

        fn on_done(&mut self) {
            self.done = true;
        }

        fn finalize(self, _event_tx: &mpsc::UnboundedSender<AgentEvent>) -> MessagesResponse {
            let content = vec![ContentBlock::Text {
                text: self.events.join("|"),
            }];
            let stop = if self.done {
                StopReason::EndTurn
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

    #[tokio::test]
    async fn drive_stream_bounds_non_2xx_error_body_to_4kb() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let body = "E".repeat(16 * 1024);
            let header = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(body.as_bytes()).await;
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = drive_stream_with_timeout(
            client.post(format!("http://{addr}/v1/messages")),
            CollectDecoder::default(),
            &tx,
            Duration::from_secs(5),
        )
        .await
        .expect_err("expected 502 error");

        match err {
            AgentError::Api { status, body } => {
                assert_eq!(status, 502);
                assert_eq!(body.len(), MAX_ERROR_BODY_BYTES);
                assert!(body.chars().all(|c| c == 'E'));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
        let _ = server.await;
    }

    #[tokio::test]
    async fn drive_stream_times_out_cleanly_when_tcp_stream_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let headers = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n\r\n",
                "10\r\ndata: first_ev\n\n\r\n",
            );
            let _ = sock.write_all(headers.as_bytes()).await;
            // Hold socket open past the client's idle timeout.
            tokio::time::sleep(Duration::from_millis(250)).await;
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = drive_stream_with_timeout(
            client.post(format!("http://{addr}/v1/chat/completions")),
            CollectDecoder::default(),
            &tx,
            Duration::from_millis(60),
        )
        .await
        .expect_err("expected idle timeout error");

        match err {
            AgentError::Http(msg) => assert!(msg.contains("timed out"), "unexpected msg: {msg}"),
            other => panic!("expected Http timeout error, got {other:?}"),
        }
        let _ = server.await;
    }

    #[tokio::test]
    async fn drive_stream_flushes_bom_and_unterminated_eof_event() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let payload = b"\xEF\xBB\xBFdata: hello\r\n\r\ndata: world\r\n\r\ndata: [DONE]";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(payload).await;
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let resp = drive_stream_with_timeout(
            client.post(format!("http://{addr}/v1/chat/completions")),
            CollectDecoder::default(),
            &tx,
            Duration::from_secs(5),
        )
        .await
        .expect("stream succeeds");

        // `[DONE]` lacked a trailing newline and blank line, yet clean EOF
        // flushes it so `on_done()` marks the turn complete.
        assert_eq!(resp.stop, StopReason::EndTurn);
        match &resp.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "hello|world"),
            other => panic!("expected text, got {other:?}"),
        }
        let _ = server.await;
    }
}
