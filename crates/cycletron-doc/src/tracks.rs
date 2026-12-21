//! Track-aware document model — the backbone of the agent's *surgical* editing.
//!
//! A `.strudel` document is a preamble (directives / comments) followed by one
//! or more **tracks**: `$:`-prefixed lines that the engine stacks together (a
//! bare top-level expression counts as one implicit track). Historically the
//! only agent→audio path replaced the *entire* buffer, so "add a bass" rewrote
//! the whole song. This module lets the agent address one track by a stable id
//! and rewrite only that track's text, leaving every other line byte-identical.
//!
//! # Addressing
//! A track carries an id via a trailing `// @<id>` marker (the canonical form the
//! agent writes: `$: s("bd*4") // @drums`). A pre-existing labeled track
//! (`drums: s("bd*4")`) is recognised too, with id = the label. Tracks with no
//! id are addressable by 1-based index.
//!
//! # Mute
//! Muting prefixes each of a track's lines with the sentinel `//@mute ` (no space
//! after the slashes — distinct from the `// @id` marker, which requires the
//! space). The line becomes a comment the lexer ignores, so the track goes
//! silent while its text — and its id — are preserved for un-muting.
//!
//! Every operation is *text/line-span* based: untouched tracks are never
//! reparsed or reformatted (unlike round-tripping through the AST's `Display`,
//! which would normalise the whole file). Correctness of the *result* is still
//! enforced by the caller, which re-validates the full buffer through the real
//! evaluator before anything reaches audio — so this module can be coarse on
//! exotic input without ever injecting broken code.

use crate::DocError;

/// The `//@mute ` sentinel prefix a muted track's lines carry.
const MUTE: &str = "//@mute ";

/// How a track is written in the source — affects how we re-emit a replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    /// `$: <expr>` line.
    Dollar,
    /// `label: <expr>` line (id = label).
    Labeled,
    /// A bare top-level expression (no `$:`/label) — one implicit track.
    Bare,
}

/// One addressable track, mapped to its source line span `[start, end)`.
#[derive(Debug, Clone)]
struct Track {
    id: Option<String>,
    /// 1-based position among tracks.
    index: usize,
    muted: bool,
    kind: TrackKind,
    /// Inclusive start line, exclusive end line (indices into the line vec).
    start: usize,
    end: usize,
}

/// Public, serialisable view of a track for the `list_parts` tool.
#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub id: Option<String>,
    pub index: usize,
    pub muted: bool,
    /// A short single-line preview of the track's code.
    pub preview: String,
}

/// True when a trimmed line begins a `$:` or `label:` track (mute sentinel
/// stripped first). Directives like `setbpm(120);` are `name(…)`, never
/// `name:`, so they don't match.
fn anchor_id(trimmed: &str) -> Option<(TrackKind, Option<String>)> {
    let t = trimmed.strip_prefix(MUTE).unwrap_or(trimmed).trim_start();
    if let Some(rest) = t.strip_prefix("$:") {
        return Some((TrackKind::Dollar, marker_id(rest)));
    }
    // `label:` — identifier then a single colon (not `::` or `://`).
    let mut chars = t.char_indices();
    let mut end = 0;
    let mut seen = false;
    for (i, c) in chars.by_ref() {
        if c == '_' || c.is_ascii_alphanumeric() {
            end = i + c.len_utf8();
            seen = true;
        } else {
            break;
        }
    }
    if seen {
        let raw_ident = &t[..end];
        if raw_ident.as_bytes()[0].is_ascii_digit() {
            return None;
        }
        let label = raw_ident.to_ascii_lowercase();
        if matches!(
            label.as_str(),
            "const" | "let" | "var" | "function" | "return" | "default" | "case"
        ) {
            return None;
        }
        let after = &t[end..];
        if after.starts_with("://") {
            return None;
        }
        let after_trim = after.trim_start();
        if let Some(rest) = after_trim.strip_prefix(':')
            && !rest.starts_with(':')
        {
            // A `// @id` marker still wins over the label if both are present.
            let id = marker_id(rest).or(Some(label));
            return Some((TrackKind::Labeled, id));
        }
    }
    None
}

/// Extract the id from a `// @<id>` marker anywhere in `text` (requires the space
/// after `//`, so it never collides with the `//@mute` sentinel). Ids are
/// lowercased and limited to `[a-z0-9_-]`.
fn marker_id(text: &str) -> Option<String> {
    let at = text.find("// @")? + "// @".len();
    let id: String = text[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if id.is_empty() { None } else { Some(id) }
}

/// A purely-numeric handle (`"2"`, `"@3"`) addresses a track by 1-based index;
/// anything else is an id.
fn is_index_handle(handle: &str) -> bool {
    let h = handle.trim().trim_start_matches('@');
    !h.is_empty() && h.chars().all(|c| c.is_ascii_digit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    Binding,
    Function,
}

fn starts_with_kw(code_tail: &str, kw: &str) -> bool {
    code_tail.strip_prefix(kw).is_some_and(|rest| {
        !rest.is_empty()
            && !rest.as_bytes()[0].is_ascii_alphanumeric()
            && rest.as_bytes()[0] != b'_'
    })
}

fn is_declaration_start(code_tail: &str) -> Option<DeclKind> {
    if starts_with_kw(code_tail, "const")
        || starts_with_kw(code_tail, "let")
        || starts_with_kw(code_tail, "var")
    {
        Some(DeclKind::Binding)
    } else if starts_with_kw(code_tail, "function") {
        Some(DeclKind::Function)
    } else {
        None
    }
}

/// `setbpm(120);` / `setcps(…)` / `hush` / `samples(…)` — top-of-file directives.
fn is_directive_code(code_tail: &str) -> bool {
    const DIRECTIVES: &[&str] = &["setbpm", "setcps", "setcpm", "hush", "samples"];
    DIRECTIVES.iter().any(|d| {
        code_tail == *d
            || code_tail.strip_prefix(d).is_some_and(|rest| {
                if rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                {
                    return false;
                }
                let r = rest.trim_start();
                r.is_empty() || r.starts_with('(') || r.starts_with(';') || r.starts_with("//")
            })
    })
}

fn frontmatter_end_line(lines: &[&str]) -> usize {
    let mut start = 0usize;
    while start < lines.len() {
        let t = lines[start].trim_start_matches('\u{feff}').trim();
        if t.is_empty() {
            start += 1;
            continue;
        }
        if t != "---" {
            return 0;
        }
        for (idx, line) in lines.iter().enumerate().skip(start + 1) {
            if line.trim().starts_with("---") {
                return idx + 1;
            }
        }
        return 0;
    }
    0
}

#[derive(Debug, Clone, Copy, Default)]
struct ScanState {
    paren: i32,
    bracket: i32,
    brace: i32,
    in_block_comment: bool,
    in_str: Option<u8>,
}

impl ScanState {
    fn is_top_level(self) -> bool {
        !self.in_block_comment && !self.has_open_expr()
    }

    fn has_open_expr(self) -> bool {
        self.in_str.is_some() || self.paren > 0 || self.bracket > 0 || self.brace > 0
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LineScan {
    has_code: bool,
    first_code_pos: Option<usize>,
    last_code_byte: Option<u8>,
    saw_open_brace: bool,
}

fn scan_line(line: &str, state: &mut ScanState) -> LineScan {
    let bytes = line.as_bytes();
    let mut out = LineScan::default();
    let mut k = 0usize;

    while k < bytes.len() {
        if state.in_block_comment {
            if bytes[k] == b'*' && bytes.get(k + 1) == Some(&b'/') {
                state.in_block_comment = false;
                k += 2;
            } else {
                k += 1;
            }
            continue;
        }

        if let Some(q) = state.in_str {
            out.has_code = true;
            if out.first_code_pos.is_none() {
                out.first_code_pos = Some(k);
            }
            if bytes[k] == b'\\' {
                out.last_code_byte = bytes.get(k + 1).copied().or(Some(b'\\'));
                k = (k + 2).min(bytes.len());
                continue;
            }
            out.last_code_byte = Some(bytes[k]);
            if bytes[k] == q {
                state.in_str = None;
            }
            k += 1;
            continue;
        }

        let b = bytes[k];
        if b.is_ascii_whitespace() {
            k += 1;
            continue;
        }
        if b == b'/' && bytes.get(k + 1) == Some(&b'/') {
            break;
        }
        if b == b'/' && bytes.get(k + 1) == Some(&b'*') {
            state.in_block_comment = true;
            k += 2;
            continue;
        }

        out.has_code = true;
        if out.first_code_pos.is_none() {
            out.first_code_pos = Some(k);
        }
        out.last_code_byte = Some(b);

        match b {
            b'"' | b'\'' | b'`' => state.in_str = Some(b),
            b'(' => state.paren += 1,
            b')' => state.paren = (state.paren - 1).max(0),
            b'[' => state.bracket += 1,
            b']' => state.bracket = (state.bracket - 1).max(0),
            b'{' => {
                state.brace += 1;
                out.saw_open_brace = true;
            }
            b'}' => state.brace = (state.brace - 1).max(0),
            _ => {}
        }
        k += 1;
    }

    // Single- and double-quoted JS strings do not span raw unescaped newlines.
    if matches!(state.in_str, Some(b'"' | b'\'')) {
        state.in_str = None;
    }
    out
}

fn strip_mute_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    trimmed.strip_prefix(MUTE).unwrap_or(line)
}

fn peek_next_code_tail<'a>(
    lines: &[&'a str],
    mut idx: usize,
    mut state: ScanState,
) -> Option<&'a str> {
    while idx < lines.len() {
        let info = scan_line(lines[idx], &mut state);
        if let Some(pos) = info.first_code_pos {
            return Some(&lines[idx][pos..]);
        }
        idx += 1;
    }
    None
}

/// Advance past a top-level non-track statement (`const`/`let`/`var`/`function`
/// declaration or directive like `setbpm`/`samples`), including multi-line
/// `{...}` / `(...)` bodies and method chains.
fn skip_non_track_statement(
    lines: &[&str],
    start: usize,
    state: &mut ScanState,
    decl: Option<DeclKind>,
) -> usize {
    let mut k = start;
    let mut saw_brace = false;
    while k < lines.len() {
        let info = scan_line(lines[k], state);
        saw_brace |= info.saw_open_brace;
        k += 1;
        if !state.is_top_level() {
            continue;
        }
        if decl == Some(DeclKind::Function)
            && !saw_brace
            && peek_next_code_tail(lines, k, *state).is_some_and(|t| t.starts_with('{'))
        {
            continue;
        }
        if decl == Some(DeclKind::Binding) {
            if matches!(info.last_code_byte, Some(b'=' | b',' | b'+' | b'?' | b'>'))
                && k < lines.len()
            {
                continue;
            }
            if info.last_code_byte != Some(b';')
                && peek_next_code_tail(lines, k, *state).is_some_and(|t| t.starts_with('.'))
            {
                continue;
            }
        }
        break;
    }
    k
}

/// Parse `code` into its tracks. Preamble (YAML frontmatter, comments,
/// directives, and top-level `const`/`let`/`var`/`function` bindings) is
/// excluded; `$:` and top-level `label:` lines each begin a track; a bare
/// top-level expression starts one implicit track. Each track's `[start, end)`
/// span stops before trailing blank lines and standalone header comments that
/// precede the next statement.
fn parse_tracks(code: &str) -> Vec<Track> {
    let lines: Vec<&str> = code.lines().collect();
    let mut i = frontmatter_end_line(&lines);
    let mut state = ScanState::default();
    let mut tracks: Vec<Track> = Vec::new();
    let mut index = 0usize;

    while i < lines.len() {
        if !state.is_top_level() {
            let _ = scan_line(lines[i], &mut state);
            i += 1;
            continue;
        }

        let line = lines[i];
        let trimmed = line.trim_start();
        let muted = trimmed.starts_with(MUTE);
        let anchor = anchor_id(trimmed);

        if anchor.is_none() {
            if muted {
                // Non-anchor muted line outside any track: skip cleanly.
                i += 1;
                continue;
            }
            let mut probe = state;
            let info = scan_line(line, &mut probe);
            let Some(pos) = info.first_code_pos else {
                // Blank line, `//` comment, or `/* ... */` block comment.
                state = probe;
                i += 1;
                continue;
            };
            let tail = &line[pos..];
            if let Some(decl) = is_declaration_start(tail) {
                i = skip_non_track_statement(&lines, i, &mut state, Some(decl));
                continue;
            }
            if is_directive_code(tail) {
                i = skip_non_track_statement(&lines, i, &mut state, None);
                continue;
            }
            // Also check if an anchor appeared after an inline leading `/* ... */` comment.
            let inline_anchor = anchor_id(tail);
            if inline_anchor.is_none() && !tracks.is_empty() {
                state = probe;
                i += 1;
                continue;
            }
            index += 1;
            let (kind, mut id) = match inline_anchor {
                Some((k, id)) => (k, id),
                None => (TrackKind::Bare, marker_id(line)),
            };
            state = probe;
            let start = i;
            let (end, next_i) = scan_track_span(&lines, start, false, &mut state);
            if id.is_none() {
                id = lines[start..end].iter().find_map(|l| marker_id(l));
            }
            tracks.push(Track {
                id,
                index,
                muted: false,
                kind,
                start,
                end,
            });
            i = next_i;
            continue;
        }

        index += 1;
        let (kind, mut id) = anchor.unwrap();
        let first_scan = if muted { strip_mute_prefix(line) } else { line };
        let _ = scan_line(first_scan, &mut state);
        let start = i;
        let (end, next_i) = scan_track_span(&lines, start, muted, &mut state);
        if id.is_none() {
            id = lines[start..end].iter().find_map(|l| marker_id(l));
        }
        tracks.push(Track {
            id,
            index,
            muted,
            kind,
            start,
            end,
        });
        i = next_i;
    }
    tracks
}

/// Scan the remaining lines of a track starting at `start` (`state` has already
/// scanned `lines[start]`). Returns `(end, next_i)` where `end` excludes
/// trailing blank lines and standalone comments before `next_i`.
fn scan_track_span(
    lines: &[&str],
    start: usize,
    muted: bool,
    state: &mut ScanState,
) -> (usize, usize) {
    let mut end = start + 1;
    let mut k = start + 1;

    while k < lines.len() {
        let expr_open = state.has_open_expr();
        if expr_open {
            let line_k = if muted {
                strip_mute_prefix(lines[k])
            } else {
                lines[k]
            };
            let _ = scan_line(line_k, state);
            k += 1;
            end = k;
            continue;
        }

        if state.in_block_comment {
            let line_k = if muted {
                strip_mute_prefix(lines[k])
            } else {
                lines[k]
            };
            let info = scan_line(line_k, state);
            k += 1;
            if info.has_code || state.has_open_expr() {
                end = k;
            }
            continue;
        }

        // Top-level (`!in_block_comment && !has_open_expr()`).
        let trimmed_k = lines[k].trim_start();
        if anchor_id(trimmed_k).is_some() {
            break;
        }

        if muted && trimmed_k.starts_with(MUTE) {
            let unmuted_k = strip_mute_prefix(lines[k]);
            let mut probe = *state;
            let info = scan_line(unmuted_k, &mut probe);
            if let Some(pos) = info.first_code_pos {
                let tail = &unmuted_k[pos..];
                if is_declaration_start(tail).is_some() || is_directive_code(tail) {
                    break;
                }
            }
            *state = probe;
            k += 1;
            if info.has_code || state.has_open_expr() {
                end = k;
            }
            continue;
        }

        let mut probe = *state;
        let info = scan_line(lines[k], &mut probe);
        if let Some(pos) = info.first_code_pos {
            let tail = &lines[k][pos..];
            if is_declaration_start(tail).is_some()
                || is_directive_code(tail)
                || anchor_id(tail).is_some()
                || muted
            {
                break;
            }
            *state = probe;
            k += 1;
            end = k;
        } else {
            *state = probe;
            k += 1;
        }
    }

    (end, k)
}

/// One-line preview of a track's source (first line, mute sentinel stripped,
/// clipped). For the `list_parts` display.
fn preview(lines: &[&str], t: &Track) -> String {
    let first = lines.get(t.start).copied().unwrap_or("");
    let s = first
        .trim()
        .strip_prefix(MUTE)
        .unwrap_or(first.trim())
        .trim();
    let clipped: String = s.chars().take(72).collect();
    if s.chars().count() > 72 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

/// List the tracks in `code` (empty when the document has no track content yet).
pub fn list_tracks(code: &str) -> Vec<TrackInfo> {
    let lines: Vec<&str> = code.lines().collect();
    parse_tracks(code)
        .iter()
        .map(|t| TrackInfo {
            id: t.id.clone(),
            index: t.index,
            muted: t.muted,
            preview: preview(&lines, t),
        })
        .collect()
}

/// Resolve a caller-supplied handle (an `@id` or a 1-based index string) to a
/// track. Ids are compared through [`clean_id`] on BOTH sides so a handle and a
/// stored marker match regardless of separator style: `@bass_line`, `@bass-line`
/// and `@bass line` all resolve to the same track. (Ids are always *written* via
/// `clean_id`, so matching on the raw handle would miss any id containing `_`,
/// spaces, or punctuation — appending a duplicate track instead of replacing it.)
fn find<'a>(tracks: &'a [Track], handle: &str) -> Option<&'a Track> {
    let h = handle.trim().trim_start_matches('@');
    let key = clean_id(handle);
    if !key.is_empty()
        && let Some(t) = tracks
            .iter()
            .find(|t| t.id.as_deref().map(clean_id).as_deref() == Some(key.as_str()))
    {
        return Some(t);
    }
    if let Ok(n) = h.parse::<usize>() {
        return tracks.iter().find(|t| t.index == n);
    }
    None
}

/// Normalise a caller-supplied id to the `[a-z0-9_-]` marker charset.
fn clean_id(id: &str) -> String {
    id.trim()
        .trim_start_matches('@')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Rebuild `code` with `tracks[idx]`'s span replaced by `replacement_lines`
/// (already newline-free strings, one per line). Preserves every other line.
fn splice(code: &str, span: (usize, usize), replacement: &[String]) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let trailing_newline = code.ends_with('\n');
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    out.extend(lines[..span.0].iter().map(std::string::ToString::to_string));
    out.extend(replacement.iter().cloned());
    out.extend(lines[span.1..].iter().map(std::string::ToString::to_string));
    let mut joined = out.join("\n");
    if trailing_newline {
        joined.push('\n');
    }
    joined
}

/// Apply several track upserts sequentially (re-parse each time so later
/// patches see earlier inserts). Returns the final document and the ids written.
///
/// MIDI dumps arrive as N unnamed `$:` tracks. Rebuilding them with new names
/// used to *append* N copies (the names didn't match, so each patch was a
/// create). When every patch is a fresh id and there are exactly as many
/// unnamed tracks as patches (2+), replace those unnamed tracks in order and
/// stamp the new ids instead.
pub fn upsert_tracks(
    code: &str,
    patches: &[(String, String)],
) -> Result<(String, Vec<String>), DocError> {
    let tracks = parse_tracks(code);
    if let Some(plan) = unnamed_rebuild_plan(&tracks, patches) {
        let mut doc = code.to_string();
        let mut wrote = Vec::with_capacity(plan.len());
        for (index, id, expr) in plan {
            let (next, w) = replace_index(&doc, index, id, expr)?;
            doc = next;
            wrote.push(w);
        }
        return Ok((doc, wrote));
    }
    let mut doc = code.to_string();
    let mut wrote = Vec::with_capacity(patches.len());
    for (id, expr) in patches {
        let (next, w) = upsert_track(&doc, id, expr)?;
        doc = next;
        wrote.push(w);
    }
    Ok((doc, wrote))
}

/// True when `expr` is a sound-design chain to wrap around an existing body
/// (`.s("supersaw").lpf(800)`), not a full replacement.
fn is_chain_suffix(expr: &str) -> bool {
    expr.starts_with('.')
}

/// 1-based index + new id + expr, in document order, when a batch is a
/// rename-in-place of every unnamed track.
fn unnamed_rebuild_plan<'a>(
    tracks: &[Track],
    patches: &'a [(String, String)],
) -> Option<Vec<(usize, &'a str, &'a str)>> {
    if patches.len() < 2 {
        return None;
    }
    let unnamed: Vec<&Track> = tracks.iter().filter(|t| t.id.is_none()).collect();
    if unnamed.len() != patches.len() {
        return None;
    }
    for (id, _) in patches {
        if is_index_handle(id) || clean_id(id).is_empty() || find(tracks, id).is_some() {
            return None;
        }
    }
    Some(
        unnamed
            .iter()
            .zip(patches)
            .map(|(t, (id, expr))| (t.index, id.as_str(), expr.as_str()))
            .collect(),
    )
}

/// Replace the track at 1-based `index`, stamping `new_id` (must be a real id).
fn replace_index(
    code: &str,
    index: usize,
    new_id: &str,
    expr: &str,
) -> Result<(String, String), DocError> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Err(DocError::BadArgument(
            "upsert_track: 'code' is empty".to_string(),
        ));
    }
    let write_id = clean_id(new_id);
    if write_id.is_empty() {
        return Err(DocError::BadArgument(
            "upsert_track: a new track needs a non-empty id".to_string(),
        ));
    }
    let tracks = parse_tracks(code);
    let t = tracks
        .iter()
        .find(|t| t.index == index)
        .ok_or_else(|| no_match(&tracks, &index.to_string()))?
        .clone();
    if is_chain_suffix(expr) {
        return Ok((append_chain(code, &t, expr, &write_id), write_id));
    }
    Ok((emit_replacement(code, &t, expr, &write_id), write_id))
}

/// Insert or replace a track. If a track matching `handle` (id or index) exists,
/// its span is replaced; otherwise a new `$: <expr> // @<id>` track is appended.
///
/// `code` starting with `.` is a chain suffix: the existing note/sample body is
/// kept and the chain is appended (so restyling a MIDI dump does not re-stream
/// the mini-notation). A chain suffix on a handle that matches nothing is an
/// error — there is nothing to wrap.
///
/// Returns the new document and the id that was written.
pub fn upsert_track(code: &str, handle: &str, expr: &str) -> Result<(String, String), DocError> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Err(DocError::BadArgument(
            "upsert_track: 'code' is empty".to_string(),
        ));
    }
    let numeric = is_index_handle(handle);
    // A numeric handle names an index, never a new id.
    let id = if numeric {
        String::new()
    } else {
        clean_id(handle)
    };
    let tracks = parse_tracks(code);

    if let Some(t) = find(&tracks, handle) {
        // Replace in place, preserving the track's written form. Keep the
        // track's own id; only fall back to the handle when it names an id
        // (not a bare index) and the track had none.
        let write_id = t.id.clone().unwrap_or_else(|| id.clone());
        if is_chain_suffix(expr) {
            return Ok((append_chain(code, t, expr, &write_id), write_id));
        }
        return Ok((emit_replacement(code, t, expr, &write_id), write_id));
    }

    if is_chain_suffix(expr) {
        return Err(DocError::BadArgument(format!(
            "upsert_track: a chain starting with '.' can only wrap an existing track. \
             Address it by @id or 1-based index (list_parts). No track matches '{handle}'."
        )));
    }

    // No match → append a new $: track.
    if numeric {
        // A bare index that matched nothing is out of range, not a request to
        // create a track literally named after the number.
        return Err(no_match(&tracks, handle));
    }
    if id.is_empty() {
        return Err(DocError::BadArgument(format!(
            "upsert_track: no track matches '{handle}', and a new track needs a \
             non-empty id (letters/digits) to be addressable later."
        )));
    }
    let sep = if code.is_empty() || code.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let new_code = format!("{code}{sep}$: {expr} // @{id}\n");
    Ok((new_code, id))
}

/// Rewrite `t`'s span as a full expression, preserving `$:` vs bare form.
fn emit_replacement(code: &str, t: &Track, expr: &str, write_id: &str) -> String {
    let line = match t.kind {
        TrackKind::Bare => {
            if write_id.is_empty() {
                expr.to_string()
            } else {
                format!("{expr} // @{write_id}")
            }
        }
        _ => {
            if write_id.is_empty() {
                format!("$: {expr}")
            } else {
                format!("$: {expr} // @{write_id}")
            }
        }
    };
    splice(code, (t.start, t.end), &[line])
}

/// Split a line into (code, trailing line-comment) at the first `//` that is
/// not inside a string literal. Strudel bodies quote with `"`, `'` and
/// backticks, so a `//` inside one of those (a sample URL, say) is code.
fn split_trailing_comment(line: &str) -> (&str, &str) {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '"' || c == '\'' || c == '`' {
                    quote = Some(c);
                } else if c == '/' && matches!(chars.peek(), Some((_, '/'))) {
                    return (&line[..i], &line[i..]);
                }
            }
        }
    }
    (line, "")
}

/// Keep the existing body and append `chain` (must start with `.`) on the last
/// line of the span. Unmutes: a wrap is an audible edit. Re-stamps `write_id`
/// when it is non-empty.
fn append_chain(code: &str, t: &Track, chain: &str, write_id: &str) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let span = &lines[t.start..t.end];
    let mut new_span: Vec<String> = Vec::with_capacity(span.len());
    for (i, line) in span.iter().enumerate() {
        let trimmed = line.trim_start();
        let indent_len = line.len() - trimmed.len();
        let unmuted = trimmed
            .strip_prefix(MUTE)
            .map(|rest| format!("{}{rest}", &line[..indent_len]))
            .unwrap_or_else(|| (*line).to_string());
        if i + 1 != span.len() {
            new_span.push(unmuted);
            continue;
        }
        // The chain must land on the code, never inside a trailing comment —
        // appending after `// lead` would silently comment the edit out. The
        // `// @id` marker is re-stamped below; anything else the user wrote
        // survives the wrap.
        let (body, comment) = split_trailing_comment(&unmuted);
        let keep = match comment.find("// @") {
            Some(idx) => comment[..idx].trim_end(),
            None => comment.trim_end(),
        };
        let mut wrapped = format!("{}{}", body.trim_end(), chain);
        if !keep.is_empty() {
            wrapped.push(' ');
            wrapped.push_str(keep);
        }
        if !write_id.is_empty() {
            wrapped.push_str(&format!(" // @{write_id}"));
        }
        new_span.push(wrapped);
    }
    splice(code, (t.start, t.end), &new_span)
}

/// Comment out a track (silence it) by prefixing its lines with `//@mute `.
pub fn mute_track(code: &str, handle: &str) -> Result<String, DocError> {
    toggle_mute(code, handle, true)
}

/// Restore a muted track.
pub fn unmute_track(code: &str, handle: &str) -> Result<String, DocError> {
    toggle_mute(code, handle, false)
}

fn toggle_mute(code: &str, handle: &str, mute: bool) -> Result<String, DocError> {
    let tracks = parse_tracks(code);
    let t = find(&tracks, handle)
        .ok_or_else(|| no_match(&tracks, handle))?
        .clone();
    let lines: Vec<&str> = code.lines().collect();
    let replacement: Vec<String> = lines[t.start..t.end]
        .iter()
        .map(|line| {
            let trimmed = line.trim_start();
            if mute {
                if trimmed.starts_with(MUTE) {
                    line.to_string() // already muted
                } else {
                    format!("{MUTE}{line}")
                }
            } else if let Some(idx) = line.find(MUTE) {
                // Strip the sentinel wherever it sits (leading whitespace kept).
                format!("{}{}", &line[..idx], &line[idx + MUTE.len()..])
            } else {
                line.to_string()
            }
        })
        .collect();
    Ok(splice(code, (t.start, t.end), &replacement))
}

/// Delete a track entirely. Not yet exposed as an agent tool (mute is the
/// reversible default); kept for the UI mixer strip and future wiring.
#[allow(dead_code)]
pub fn remove_track(code: &str, handle: &str) -> Result<String, DocError> {
    let tracks = parse_tracks(code);
    let t = find(&tracks, handle)
        .ok_or_else(|| no_match(&tracks, handle))?
        .clone();
    Ok(splice(code, (t.start, t.end), &[]))
}

/// A helpful "no such track" error listing the handles that DO exist.
fn no_match(tracks: &[Track], handle: &str) -> DocError {
    let avail: Vec<String> = tracks
        .iter()
        .map(|t| match &t.id {
            Some(id) => format!("@{id}"),
            None => format!("#{}", t.index),
        })
        .collect();
    DocError::NotFound(format!(
        "no track matches '{handle}'. Tracks: {}. Address by @id or 1-based index.",
        if avail.is_empty() {
            "(none)".to_string()
        } else {
            avail.join(", ")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MULTI: &str = "setbpm(120);\n$: s(\"bd*4\") // @drums\n$: s(\"hh*8\") // @hats\n";

    #[test]
    fn lists_marked_tracks() {
        let t = list_tracks(MULTI);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].id.as_deref(), Some("drums"));
        assert_eq!(t[1].id.as_deref(), Some("hats"));
        assert_eq!(t[0].index, 1);
        assert!(!t[0].muted);
        assert!(t[0].preview.contains("bd*4"));
    }

    #[test]
    fn recognises_labeled_tracks() {
        let code = "setbpm(120);\ndrums: s(\"bd*4\")\nbass: note(\"c2\").s(\"sawtooth\")\n";
        let t = list_tracks(code);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].id.as_deref(), Some("drums"));
        assert_eq!(t[1].id.as_deref(), Some("bass"));
    }

    #[test]
    fn upsert_replaces_only_target_line() {
        let (out, id) = upsert_track(MULTI, "drums", "s(\"bd*2\")").unwrap();
        assert_eq!(id, "drums");
        // hats line is byte-identical.
        assert!(out.contains("$: s(\"hh*8\") // @hats"));
        assert!(out.contains("$: s(\"bd*2\") // @drums"));
        assert!(!out.contains("bd*4"));
        // preamble preserved.
        assert!(out.starts_with("setbpm(120);\n"));
    }

    #[test]
    fn upsert_by_index() {
        let (out, id) = upsert_track(MULTI, "2", "s(\"oh*4\")").unwrap();
        assert_eq!(id, "hats");
        assert!(out.contains("$: s(\"oh*4\") // @hats"));
        assert!(out.contains("@drums"));
    }

    #[test]
    fn upsert_appends_new_track() {
        let (out, id) = upsert_track(MULTI, "bass", "note(\"c2\").s(\"sawtooth\")").unwrap();
        assert_eq!(id, "bass");
        assert!(out.contains("$: s(\"bd*4\") // @drums"));
        assert!(out.contains("$: note(\"c2\").s(\"sawtooth\") // @bass"));
        // appended after existing tracks.
        let di = out.find("@drums").unwrap();
        let bi = out.find("@bass").unwrap();
        assert!(bi > di);
    }

    #[test]
    fn upsert_new_requires_id() {
        assert!(upsert_track(MULTI, "99", "s(\"cp\")").is_err());
    }

    #[test]
    fn upsert_underscore_handle_replaces_not_duplicates() {
        // Handle with a `_` is written as `@bass-line` (clean_id maps `_`→`-`);
        // re-upserting the same handle must REPLACE that track, not append a
        // second one. Regression: `find` used to match the raw handle and miss.
        let (once, id) = upsert_track(MULTI, "bass_line", "note(\"c2\")").unwrap();
        assert_eq!(id, "bass-line");
        let (twice, id2) = upsert_track(&once, "bass_line", "note(\"e2\")").unwrap();
        assert_eq!(id2, "bass-line");
        assert_eq!(
            twice.matches("@bass-line").count(),
            1,
            "should be one track:\n{twice}"
        );
        assert!(twice.contains("note(\"e2\")") && !twice.contains("note(\"c2\")"));
        // The hyphen spelling of the same handle also resolves to it.
        let (thrice, _) = upsert_track(&twice, "bass-line", "note(\"g2\")").unwrap();
        assert_eq!(
            thrice.matches("@bass-line").count(),
            1,
            "hyphen alias must match:\n{thrice}"
        );
    }

    #[test]
    fn mute_and_unmute_roundtrip() {
        let muted = mute_track(MULTI, "drums").unwrap();
        let t = list_tracks(&muted);
        assert!(t[0].muted, "drums should read as muted");
        assert!(t[0].id.as_deref() == Some("drums"), "id survives mute");
        assert!(!t[1].muted, "hats untouched");
        assert!(muted.contains("//@mute $: s(\"bd*4\") // @drums"));

        let restored = unmute_track(&muted, "drums").unwrap();
        assert_eq!(restored, MULTI);
    }

    #[test]
    fn remove_drops_span() {
        let out = remove_track(MULTI, "drums").unwrap();
        assert!(!out.contains("bd*4"));
        assert!(out.contains("@hats"));
        assert_eq!(list_tracks(&out).len(), 1);
    }

    #[test]
    fn bare_expression_is_one_implicit_track() {
        let code = "setbpm(120);\nstack(s(\"bd*4\"), s(\"hh*8\"))\n";
        let t = list_tracks(code);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].id, None);
        assert_eq!(t[0].index, 1);
    }

    #[test]
    fn upsert_new_onto_bare_doc_appends_dollar_track() {
        let code = "setbpm(120);\nstack(s(\"bd*4\"))\n";
        let (out, _) = upsert_track(code, "hats", "s(\"hh*8\")").unwrap();
        // bare expression preserved, new $: track appended (mixed form is valid).
        assert!(out.contains("stack(s(\"bd*4\"))"));
        assert!(out.contains("$: s(\"hh*8\") // @hats"));
    }

    #[test]
    fn replace_bare_track_keeps_bare_form() {
        let code = "setbpm(120);\nstack(s(\"bd*4\"))\n";
        let (out, id) = upsert_track(code, "1", "stack(s(\"bd*2\"))").unwrap();
        assert!(out.contains("stack(s(\"bd*2\"))"));
        // no id was present; index-addressed bare replacement stays bare.
        assert!(id.is_empty());
        assert!(!out.contains("$:"));
    }

    #[test]
    fn multiline_dollar_track_span_is_captured() {
        let code = "setbpm(120);\n$: stack(\n  s(\"bd*4\"),\n  s(\"hh*8\")\n) // @drums\n$: s(\"cp\") // @clap\n";
        let t = list_tracks(code);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].id.as_deref(), Some("drums"));
        // Replacing @clap must not disturb the multi-line drums block.
        let (out, _) = upsert_track(code, "clap", "s(\"rs\")").unwrap();
        assert!(out.contains("  s(\"bd*4\"),\n  s(\"hh*8\")\n) // @drums"));
        assert!(out.contains("$: s(\"rs\") // @clap"));
    }

    #[test]
    fn missing_track_error_lists_available() {
        let e = mute_track(MULTI, "lead").unwrap_err().to_string();
        assert!(e.contains("@drums"));
        assert!(e.contains("@hats"));
    }

    fn unnamed_midi(n: usize) -> String {
        let mut s = String::from("setcpm(31)\n");
        for i in 1..=n {
            s.push_str(&format!(
                "$: note(`<C{i} D{i} E{i}>`).s(\"sine\").gain(0.5)\n"
            ));
        }
        s
    }

    #[test]
    fn chain_suffix_keeps_note_body() {
        let code = "setbpm(120);\n$: note(`<[D4@2 D4@3]>`).s(\"sine\").gain(0.5)\n";
        let (out, id) = upsert_track(code, "1", ".s(\"supersaw\").lpf(800).gain(0.7)").unwrap();
        assert!(
            id.is_empty(),
            "index replace of unnamed stays unnamed: {id:?}"
        );
        assert!(
            out.contains(
                "note(`<[D4@2 D4@3]>`).s(\"sine\").gain(0.5).s(\"supersaw\").lpf(800).gain(0.7)"
            ),
            "body kept, chain appended:\n{out}"
        );
        assert!(!out.contains("// @"), "no id was stamped");
    }

    #[test]
    fn chain_suffix_on_named_track_keeps_id() {
        let (out, id) = upsert_track(MULTI, "drums", ".gain(0.9)").unwrap();
        assert_eq!(id, "drums");
        assert!(
            out.contains("$: s(\"bd*4\").gain(0.9) // @drums"),
            "chain appended, id kept:\n{out}"
        );
        assert!(
            out.contains("$: s(\"hh*8\") // @hats"),
            "other track untouched"
        );
    }

    #[test]
    fn chain_suffix_missing_track_is_an_error() {
        let e = upsert_track(MULTI, "lead", ".s(\"supersaw\")")
            .unwrap_err()
            .to_string();
        assert!(e.contains("chain starting with '.'"), "{e}");
        assert!(e.contains("lead"), "{e}");
    }

    #[test]
    fn upsert_tracks_rebuilds_unnamed_midi_in_place() {
        let src = unnamed_midi(3);
        let patches = vec![
            ("lead".into(), "note(`<C1 D1 E1>`).s(\"supersaw\")".into()),
            ("bass".into(), "note(`<C2 D2 E2>`).s(\"sawtooth\")".into()),
            ("drums".into(), "s(\"bd*4\")".into()),
        ];
        let (out, wrote) = upsert_tracks(&src, &patches).unwrap();
        assert_eq!(wrote, vec!["lead", "bass", "drums"]);
        let listed = list_tracks(&out);
        assert_eq!(listed.len(), 3, "must not append copies:\n{out}");
        assert_eq!(listed[0].id.as_deref(), Some("lead"));
        assert_eq!(listed[1].id.as_deref(), Some("bass"));
        assert_eq!(listed[2].id.as_deref(), Some("drums"));
        assert!(out.contains(".s(\"supersaw\") // @lead"));
        assert!(!out.contains(".s(\"sine\")"), "old chains gone:\n{out}");
    }

    #[test]
    fn upsert_tracks_chain_suffix_on_unnamed_rebuild_keeps_bodies() {
        let src = unnamed_midi(2);
        let patches = vec![
            ("lead".into(), ".s(\"supersaw\").lpf(900)".into()),
            ("bass".into(), ".s(\"sawtooth\").lpf(400)".into()),
        ];
        let (out, wrote) = upsert_tracks(&src, &patches).unwrap();
        assert_eq!(wrote, vec!["lead", "bass"]);
        assert_eq!(list_tracks(&out).len(), 2, "no copies:\n{out}");
        assert!(
            out.contains(
                "note(`<C1 D1 E1>`).s(\"sine\").gain(0.5).s(\"supersaw\").lpf(900) // @lead"
            ),
            "lead body kept:\n{out}"
        );
        assert!(
            out.contains(
                "note(`<C2 D2 E2>`).s(\"sine\").gain(0.5).s(\"sawtooth\").lpf(400) // @bass"
            ),
            "bass body kept:\n{out}"
        );
    }

    #[test]
    fn upsert_tracks_single_new_id_still_appends() {
        // "add a pad" on a 3-track MIDI dump must not eat track 1.
        let src = unnamed_midi(3);
        let (out, wrote) =
            upsert_tracks(&src, &[("pad".into(), "note(\"c4\").s(\"wt_pad\")".into())]).unwrap();
        assert_eq!(wrote, vec!["pad"]);
        assert_eq!(list_tracks(&out).len(), 4, "pad is a 4th track:\n{out}");
        assert!(out.contains("note(`<C1 D1 E1>`)"), "originals kept");
        assert!(out.contains("// @pad"));
    }
    #[test]
    fn chain_suffix_lands_on_code_not_inside_a_comment() {
        // Regression: the chain used to be appended after the comment, which
        // commented the edit out — a silent no-op that still validated.
        let code = "$: note(\"c4\").s(\"sine\") // punchy lead\n";
        let (out, _) = upsert_track(code, "1", ".lpf(800)").unwrap();
        assert!(
            out.contains("note(\"c4\").s(\"sine\").lpf(800)"),
            "chain must attach to the code:\n{out}"
        );
        assert!(out.contains("// punchy lead"), "user comment kept:\n{out}");
        assert!(
            !out.contains("lead.lpf(800)"),
            "chain must not be swallowed by the comment:\n{out}"
        );
    }

    #[test]
    fn chain_suffix_keeps_user_comment_and_restamps_id() {
        let code = "$: s(\"bd*4\") // four on the floor // @drums\n";
        let (out, id) = upsert_track(code, "drums", ".gain(0.9)").unwrap();
        assert_eq!(id, "drums");
        assert!(
            out.contains("s(\"bd*4\").gain(0.9) // four on the floor // @drums"),
            "comment kept, marker re-stamped last:\n{out}"
        );
        assert_eq!(
            list_tracks(&out)[0].id.as_deref(),
            Some("drums"),
            "still addressable"
        );
    }

    #[test]
    fn chain_suffix_ignores_slashes_inside_strings() {
        let code = "$: s(\"gm/acoustic//grand\")\n";
        let (out, _) = upsert_track(code, "1", ".room(0.3)").unwrap();
        assert!(
            out.contains("s(\"gm/acoustic//grand\").room(0.3)"),
            "a // inside a string is code, not a comment:\n{out}"
        );
    }

    #[test]
    fn split_trailing_comment_cases() {
        assert_eq!(split_trailing_comment("a.b() // c"), ("a.b() ", "// c"));
        assert_eq!(split_trailing_comment("a.b()"), ("a.b()", ""));
        assert_eq!(split_trailing_comment("s(\"x//y\")"), ("s(\"x//y\")", ""));
        assert_eq!(split_trailing_comment("s(`x//y`)"), ("s(`x//y`)", ""));
        assert_eq!(split_trailing_comment("// only"), ("", "// only"));
    }

    #[test]
    fn ignores_frontmatter_block_comments_consts_and_object_properties() {
        let code = r#"---
name: "Lockout"
bpm: 132
tags: [techno]
---
/*
  Song notes
  intro: 4 bars (not a track!)
*/
setbpm(132);

const kick = s("bd*4").gain(0.9);
let hatGain = 0.35;
var swingAmt = 0.1;
function makeFill(n) {
  return s("sd*8").fast(n);
}

const sections = {
  intro: stack(
    kick, // don't clip )
    s("hh*8").gain(hatGain)
  ),
  drop: stack(
    kick,
    makeFill(2)
  )
};

// Master arrangement
$: "<intro@4 drop@8>".pickRestart({
  intro: sections.intro,
  drop: sections.drop
}) // @form
"#;
        let tracks = list_tracks(code);
        assert_eq!(tracks.len(), 1, "got tracks: {tracks:?}");
        assert_eq!(tracks[0].id.as_deref(), Some("form"));
        assert_eq!(tracks[0].index, 1);

        // Muting @form must not touch frontmatter, const helpers, or const sections.
        let muted = mute_track(code, "form").unwrap();
        assert!(muted.contains("const kick = s(\"bd*4\").gain(0.9);"));
        assert!(muted.contains("const sections = {"));
        assert!(muted.contains("  intro: stack("));
        assert!(muted.contains("// Master arrangement\n//@mute $: \"<intro@4 drop@8>\""));
        let unmuted = unmute_track(&muted, "form").unwrap();
        assert_eq!(unmuted, code);
    }

    #[test]
    fn track_spans_preserve_blank_lines_and_following_header_comments() {
        let code = r#"setbpm(124);

// Track 1: Drums
$: stack(
  s("bd*4"), // don't drop )
  s("hh*8")
) // @drums

// Track 2: Acid Bass
$: note("c2 c3 g2 bb2")
  .s("sawtooth")
  .lpf(900) // @bass

// Track 3: Pad
$: note("[c4,eb4,g4]").s("wt_pad") // @pad
"#;
        let tracks = list_tracks(code);
        assert_eq!(tracks.len(), 3);

        // Updating Track 1 must keep the blank line and `// Track 2: Acid Bass`.
        let (updated, _) = upsert_track(code, "drums", r#"s("bd*2")"#).unwrap();
        assert!(
            updated.contains("$: s(\"bd*2\") // @drums\n\n// Track 2: Acid Bass\n$: note("),
            "header comment or blank line lost:\n{updated}"
        );

        // Removing Track 2 must keep `// Track 3: Pad`.
        let removed = remove_track(&updated, "bass").unwrap();
        assert!(
            removed.contains("// Track 3: Pad\n$: note(\"[c4,eb4,g4]\")"),
            "Track 3 header comment lost:\n{removed}"
        );

        // Chain-wrapping Track 1 must attach to Track 1's last code line, not the comment below.
        let (wrapped, _) = upsert_track(code, "drums", ".gain(0.85)").unwrap();
        assert!(
            wrapped.contains(").gain(0.85) // @drums\n\n// Track 2: Acid Bass"),
            "chain wrap landed on wrong line:\n{wrapped}"
        );
    }
}
