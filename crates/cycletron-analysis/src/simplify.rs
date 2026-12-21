//! Hap-preserving Strudel syntax simplification (`*N`, `!N`, `@N`, `<…>` period
//! & RLE folding, `a .. b` integer ranges, optional Bjorklund `(k,n,r)` Euclidean
//! folding, combinator/method-chain cleanup, shared `.bank()` factoring, and
//! optional `.adsr("a:d:s:r")` compaction).
//!
//! Every candidate rewrite in [`simplify_source_verified`] is checked against
//! `strudel_dsl::execute` across 16 cycles before being accepted, guaranteeing
//! zero silent changes to event timing, pitch, sound, or controls.

use serde::{Deserialize, Serialize};

const NUMERIC_CALLEES: &[&str] = &["n", "note", "arp", "struct", "mask"];
const SKIP_MINI_CALLEES: &[&str] = &[
    "bank",
    "scale",
    "adsr",
    "orbit",
    "ir",
    "dict",
    "dictionary",
    "voicings",
    "unit",
    "setbpm",
    "setcpm",
    "log",
];

/// User-configurable toggles controlling which syntax simplifications apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimplifyOptions {
    /// Fold uniform repeats (`*N`), consecutive runs (`!N`), `_` elongations (`@N`),
    /// `@1` weights, and redundant `[x]` / `<x>` / `[[…]]` brackets.
    pub repeats: bool,
    /// Fold periodic `<a b a b>` → `<a b>`, `<a a a>` → `a`, and consecutive
    /// identical bars `<[x] [x] [y]>` → `<[x]!2 [y]>`.
    pub slowcat: bool,
    /// Fold contiguous integer runs (`0 1 2 3 4 5 6 7` → `0 .. 7`) in numeric patterns.
    pub ranges: bool,
    /// Fold asymmetric single-hit step grids (`bd ~ ~ bd ~ ~ bd ~` → `bd(3,8)`) into
    /// Euclidean Bjorklund notation. Off by default since explicit step grids are
    /// sometimes preferred visually.
    pub euclid: bool,
    /// Strip identity method calls (`.fast(1)`), dead overridden scalar controls,
    /// bare `fastcat`/`slowcat` wrappers, and factor shared `.bank("…")` onto `stack(…)`.
    pub chains: bool,
    /// Compact literal `.attack(a).decay(d).sustain(s).release(r)` chains into
    /// `.adsr("a:d:s:r")`. Off by default.
    pub adsr: bool,
    /// Infer an exact musical scale for concrete `note("c4 d4 e4 ...")` patterns and
    /// convert them to scale degrees `n("0 1 2 ...").scale("C4:major")`. Off by default.
    #[serde(default)]
    pub scales: bool,
}

impl Default for SimplifyOptions {
    fn default() -> Self {
        Self {
            repeats: true,
            slowcat: true,
            ranges: true,
            euclid: false,
            chains: true,
            adsr: false,
            scales: false,
        }
    }
}

impl SimplifyOptions {
    /// All simplification rules enabled (including Euclidean, `.adsr`, and scale inference).
    pub fn all() -> Self {
        Self {
            repeats: true,
            slowcat: true,
            ranges: true,
            euclid: true,
            chains: true,
            adsr: true,
            scales: true,
        }
    }
}

/// One concrete source-span simplification suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Simplification {
    pub rule: &'static str,
    pub from: usize,
    pub to: usize,
    pub before: String,
    pub after: String,
    pub summary: String,
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Exact Bjorklund pattern matching `strudel-mini`'s evaluator (`true` = pulse,
/// `false` = rest), before rotation.
pub fn bjorklund_bits(pulses: usize, steps: usize) -> Vec<bool> {
    if pulses == 0 || steps == 0 {
        return vec![false; steps];
    }
    if pulses >= steps {
        return vec![true; steps];
    }
    let mut groups: Vec<Vec<bool>> = (0..pulses).map(|_| vec![true]).collect();
    let mut remainder: Vec<Vec<bool>> = (0..(steps - pulses)).map(|_| vec![false]).collect();

    while remainder.len() > 1 {
        let count = groups.len().min(remainder.len());
        let mut next_groups = Vec::with_capacity(groups.len());
        for i in 0..count {
            let mut g = groups[i].clone();
            g.extend_from_slice(&remainder[i]);
            next_groups.push(g);
        }
        let leftover_groups = groups[count..].to_vec();
        let leftover_rem = remainder[count..].to_vec();
        groups = next_groups;
        remainder = if !leftover_groups.is_empty() {
            leftover_groups
        } else {
            leftover_rem
        };
    }
    groups.extend(remainder);
    groups.into_iter().flatten().collect()
}

/// Match a step mask (`true` = hit, `false` = rest) to `(pulses, steps, rot)`
/// under `strudel-rs`'s left-rotation convention (`rot` shifts index `i` from `(i + rot) % n`).
fn match_euclid(mask: &[bool]) -> Option<(usize, usize, usize)> {
    let n = mask.len();
    if !(5..=16).contains(&n) {
        return None;
    }
    let k = mask.iter().filter(|&&b| b).count();
    if k < 2 || k >= n || gcd(k, n) != 1 {
        return None;
    }
    let base = bjorklund_bits(k, n);
    for rot in 0..n {
        if (0..n).all(|i| base[(i + rot) % n] == mask[i]) {
            return Some((k, n, rot));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Mini-notation AST & recursive simplifier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum MNode {
    Atom(String),
    /// Rest token preserving the author's character (`'~'` or `'-'`).
    Rest(char),
    Elongate,
    Group(Box<MNode>),
    Alt(Vec<MNode>),
    Seq(Vec<MNode>),
    /// Parallel stack (`a, b` vs `a,b`), remembering whether commas had spaces.
    Stack(Vec<MNode>, bool),
    Weight(Box<MNode>, usize),
    Rep(Box<MNode>, usize),
    Fast(Box<MNode>, String),
    Slow(Box<MNode>, String),
    /// Unparsed/opaque construct (`{…}`, `|`, `?`, `.`, `(…)`): preserved verbatim.
    Raw(String),
}

impl PartialEq for MNode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (MNode::Atom(a), MNode::Atom(b)) => a == b,
            (MNode::Rest(_), MNode::Rest(_)) => true,
            (MNode::Elongate, MNode::Elongate) => true,
            (MNode::Group(a), MNode::Group(b)) => a == b,
            (MNode::Alt(a), MNode::Alt(b)) => a == b,
            (MNode::Seq(a), MNode::Seq(b)) => a == b,
            (MNode::Stack(a, _), MNode::Stack(b, _)) => a == b,
            (MNode::Weight(a, wa), MNode::Weight(b, wb)) => wa == wb && a == b,
            (MNode::Rep(a, ra), MNode::Rep(b, rb)) => ra == rb && a == b,
            (MNode::Fast(a, fa), MNode::Fast(b, fb)) => fa == fb && a == b,
            (MNode::Slow(a, sa), MNode::Slow(b, sb)) => sa == sb && a == b,
            (MNode::Raw(a), MNode::Raw(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for MNode {}

#[derive(Debug, Default, Clone, Copy)]
struct RuleHits {
    repeats: bool,
    slowcat: bool,
    range: bool,
    euclid: bool,
}

impl RuleHits {
    fn any(self) -> bool {
        self.repeats || self.slowcat || self.range || self.euclid
    }

    fn primary_rule(self) -> &'static str {
        if self.euclid {
            "euclid"
        } else if self.range {
            "range"
        } else if self.slowcat && !self.repeats {
            "slowcat"
        } else if self.repeats {
            "repeats"
        } else {
            "slowcat"
        }
    }
}

fn is_deterministic(node: &MNode) -> bool {
    match node {
        MNode::Atom(_) | MNode::Rest(_) | MNode::Elongate => true,
        MNode::Raw(s) => !s.contains(['?', '|', '{', '}', '^', '%']),
        MNode::Group(x)
        | MNode::Weight(x, _)
        | MNode::Rep(x, _)
        | MNode::Fast(x, _)
        | MNode::Slow(x, _) => is_deterministic(x),
        MNode::Alt(xs) | MNode::Seq(xs) | MNode::Stack(xs, _) => xs.iter().all(is_deterministic),
    }
}

/// True when `node` produces identical events on every cycle (so `.fast(N)` repeats it
/// identically without advancing an inner `<…>` alternation or `/N` slow cycle).
fn is_cycle_invariant(node: &MNode) -> bool {
    match node {
        MNode::Atom(_) | MNode::Rest(_) | MNode::Elongate => true,
        MNode::Alt(_) | MNode::Slow(_, _) => false,
        MNode::Raw(s) => !s.contains(['<', '>', '/', '?', '|', '{', '}', '^', '%']),
        MNode::Group(x) | MNode::Weight(x, _) | MNode::Rep(x, _) | MNode::Fast(x, _) => {
            is_cycle_invariant(x)
        }
        MNode::Seq(xs) | MNode::Stack(xs, _) => xs.iter().all(is_cycle_invariant),
    }
}

fn is_plain_atom(s: &str) -> bool {
    !s.is_empty()
        && s != "~"
        && s != "-"
        && s != "_"
        && !s.contains([
            '[', ']', '<', '>', '{', '}', ',', '|', '*', '!', '@', '/', '?', '(', ')', '%', '^',
        ])
}

/// Detect whether top-level commas in `s` are followed by whitespace (e.g. `a, b` vs `a,b`).
fn top_commas_spaced(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut spaced = 0usize;
    let mut compact = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' | b'<' | b'{' | b'(' => depth += 1,
            b']' | b'>' | b'}' | b')' => depth -= 1,
            b',' if depth == 0 => {
                if bytes.get(i + 1).is_some_and(u8::is_ascii_whitespace) {
                    spaced += 1;
                } else {
                    compact += 1;
                }
            }
            _ => {}
        }
    }
    spaced >= compact
}

/// Parse a mini-notation string into [`MNode`], scoping opaque constructs
/// (`{…}`, `|`, `?`, `.`, `..`) to the narrowest affected node so surrounding
/// sequences and `<…>` bars can still be simplified.
fn parse_mini(src: &str) -> MNode {
    let s = src.trim();
    if s.is_empty() {
        return MNode::Raw(src.to_string());
    }
    let comma_parts = split_top(s, ',');
    if comma_parts.len() > 1 {
        let spaced = top_commas_spaced(s);
        return MNode::Stack(comma_parts.into_iter().map(parse_mini).collect(), spaced);
    }
    if split_top(s, '|').len() > 1 {
        return MNode::Raw(s.to_string());
    }
    let slots = split_whitespace_top(s);
    if slots.is_empty() {
        return MNode::Raw(s.to_string());
    }
    if slots.len() == 1 {
        return parse_slot(slots[0]);
    }
    // Check for `a .. b` already present or `.` feet operator.
    if slots.contains(&"..") || slots.contains(&".") {
        return MNode::Raw(s.to_string());
    }
    MNode::Seq(slots.into_iter().map(parse_slot).collect())
}

fn parse_slot(tok: &str) -> MNode {
    let t = tok.trim();
    if t == "~" {
        return MNode::Rest('~');
    }
    if t == "-" {
        return MNode::Rest('-');
    }
    if t == "_" {
        return MNode::Elongate;
    }
    // Suffix modifiers outside brackets: `!N`, `@N`, `*N`, `/N`.
    if let Some((base, op, num)) = split_suffix_modifier(t) {
        match op {
            '!' => {
                if let Ok(n) = num.parse::<usize>()
                    && n >= 1
                {
                    return MNode::Rep(Box::new(parse_slot(base)), n);
                }
            }
            '@' => {
                if let Ok(n) = num.parse::<usize>()
                    && n >= 1
                {
                    return MNode::Weight(Box::new(parse_slot(base)), n);
                }
            }
            '*' if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit() || c == '.') => {
                return MNode::Fast(Box::new(parse_slot(base)), num.to_string());
            }
            '/' if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit() || c == '.') => {
                return MNode::Slow(Box::new(parse_slot(base)), num.to_string());
            }
            _ => {}
        }
        return MNode::Raw(t.to_string());
    }
    if is_wrapped(t, '[', ']') {
        return MNode::Group(Box::new(parse_mini(&t[1..t.len() - 1])));
    }
    if is_wrapped(t, '<', '>') {
        let inner = &t[1..t.len() - 1];
        if split_top(inner, ',').len() > 1 || split_top(inner, '|').len() > 1 {
            return MNode::Raw(t.to_string());
        }
        let items = split_whitespace_top(inner);
        if items.contains(&"..") || items.contains(&".") {
            return MNode::Raw(t.to_string());
        }
        return MNode::Alt(items.into_iter().map(parse_slot).collect());
    }
    if is_plain_atom(t) {
        return MNode::Atom(t.to_string());
    }
    MNode::Raw(t.to_string())
}

fn split_suffix_modifier(t: &str) -> Option<(&str, char, &str)> {
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut split_at: Option<(usize, char)> = None;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' | b'<' | b'{' | b'(' => depth += 1,
            b']' | b'>' | b'}' | b')' => depth -= 1,
            b'!' | b'@' | b'*' | b'/' if depth == 0 && i > 0 => split_at = Some((i, b as char)),
            _ => {}
        }
    }
    let (idx, op) = split_at?;
    let tail = &t[idx + 1..];
    if tail.is_empty()
        || tail.contains([
            '[', ']', '<', '>', '{', '}', '(', ')', '!', '@', '*', '/', '?', '%', '^', '|',
        ])
    {
        return None;
    }
    Some((&t[..idx], op, tail))
}

fn is_wrapped(t: &str, open: char, close: char) -> bool {
    if !t.starts_with(open) || !t.ends_with(close) || t.len() < 2 {
        return false;
    }
    let mut depth = 0i32;
    for (i, ch) in t.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 && i + ch.len_utf8() < t.len() {
                return false;
            }
        }
    }
    depth == 0
}

struct TokenSpan<'a> {
    text: &'a str,
    from: usize,
    to: usize,
}

fn split_top_with_spans<'a>(s: &'a str, sep: char, base_offset: usize) -> Vec<TokenSpan<'a>> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let push_trimmed = |out: &mut Vec<TokenSpan<'a>>, a: usize, b: usize| {
        let slice = &s[a..b];
        let trimmed_start = slice.trim_start();
        let lo = a + (slice.len() - trimmed_start.len());
        let trimmed = trimmed_start.trim_end();
        let hi = lo + trimmed.len();
        out.push(TokenSpan {
            text: trimmed,
            from: base_offset + lo,
            to: base_offset + hi,
        });
    };
    for (i, ch) in s.char_indices() {
        match ch {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            c if c == sep && depth == 0 => {
                push_trimmed(&mut out, start, i);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    push_trimmed(&mut out, start, s.len());
    out
}

fn split_whitespace_top_with_spans<'a>(s: &'a str, base_offset: usize) -> Vec<TokenSpan<'a>> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut tok_start: Option<usize> = None;
    for (i, ch) in s.char_indices() {
        match ch {
            '[' | '<' | '{' | '(' => {
                if tok_start.is_none() {
                    tok_start = Some(i);
                }
                depth += 1;
            }
            ']' | '>' | '}' | ')' => {
                depth -= 1;
            }
            c if c.is_whitespace() && depth <= 0 => {
                if let Some(st) = tok_start.take() {
                    out.push(TokenSpan {
                        text: &s[st..i],
                        from: base_offset + st,
                        to: base_offset + i,
                    });
                }
            }
            _ => {
                if tok_start.is_none() {
                    tok_start = Some(i);
                }
            }
        }
    }
    if let Some(st) = tok_start {
        out.push(TokenSpan {
            text: &s[st..],
            from: base_offset + st,
            to: base_offset + s.len(),
        });
    }
    out
}

fn split_top(s: &str, sep: char) -> Vec<&str> {
    split_top_with_spans(s, sep, 0)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

fn split_whitespace_top(s: &str) -> Vec<&str> {
    split_whitespace_top_with_spans(s, 0)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

fn emit_mini(node: &MNode, as_slot: bool) -> String {
    match node {
        MNode::Atom(a) => a.clone(),
        MNode::Rest(ch) => ch.to_string(),
        MNode::Elongate => "_".to_string(),
        MNode::Raw(r) => r.clone(),
        MNode::Group(inner) => format!("[{}]", emit_mini(inner, false)),
        MNode::Alt(items) => {
            let body = items
                .iter()
                .map(|x| emit_mini(x, true))
                .collect::<Vec<_>>()
                .join(" ");
            format!("<{body}>")
        }
        MNode::Seq(items) => {
            let body = items
                .iter()
                .map(|x| emit_mini(x, true))
                .collect::<Vec<_>>()
                .join(" ");
            if as_slot { format!("[{body}]") } else { body }
        }
        MNode::Stack(items, spaced) => {
            let sep = if *spaced { ", " } else { "," };
            let body = items
                .iter()
                .map(|x| emit_mini(x, false))
                .collect::<Vec<_>>()
                .join(sep);
            if as_slot { format!("[{body}]") } else { body }
        }
        MNode::Weight(base, n) => format!("{}@{n}", emit_mini(base, true)),
        MNode::Rep(base, n) => format!("{}!{n}", emit_mini(base, true)),
        MNode::Fast(base, n) => format!("{}*{n}", emit_mini(base, true)),
        MNode::Slow(base, n) => format!("{}/{n}", emit_mini(base, true)),
    }
}

/// Format a simplified top-level `<…>` across multiple lines when the original
/// string was multiline and the single-line form would exceed `max_line_len`.
fn emit_mini_preserving_layout(node: &MNode, original: &str) -> String {
    let single = emit_mini(node, false);
    if !original.contains('\n') || single.len() <= 96 {
        return single;
    }
    let MNode::Alt(items) = node else {
        return single;
    };
    if items.len() <= 2 {
        return single;
    }

    // Detect inner line indent and closing `>` indent from the original string.
    let lines: Vec<&str> = original.lines().collect();
    let inner_indent = lines
        .iter()
        .skip(1)
        .find(|l| !l.trim().is_empty() && l.trim() != ">")
        .map(|l| {
            let n = l.len() - l.trim_start().len();
            &l[..n]
        })
        .unwrap_or("  ");
    let close_indent = lines
        .last()
        .filter(|l| l.trim().starts_with('>'))
        .map(|l| {
            let n = l.len() - l.trim_start().len();
            &l[..n]
        })
        .unwrap_or("");
    let leading_nl =
        original.trim_start().starts_with("<\n") || original.trim_start().starts_with("<\r\n");
    let trailing_nl = original.lines().last().is_some_and(|l| l.trim() == ">");

    let rendered: Vec<String> = items.iter().map(|x| emit_mini(x, true)).collect();
    let mut wrapped_lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_count = 0usize;
    for tok in rendered {
        if !cur.is_empty() && (cur.len() + 1 + tok.len() > 96 || cur_count >= 4) {
            wrapped_lines.push(cur);
            cur = String::new();
            cur_count = 0;
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(&tok);
        cur_count += 1;
    }
    if !cur.is_empty() {
        wrapped_lines.push(cur);
    }

    let mut out = String::from("<");
    if leading_nl {
        out.push('\n');
    }
    for (idx, line) in wrapped_lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if leading_nl || idx > 0 {
            out.push_str(inner_indent);
        }
        out.push_str(line);
    }
    if trailing_nl {
        out.push('\n');
        out.push_str(close_indent);
    }
    out.push('>');
    out
}

fn exact_period(items: &[MNode]) -> usize {
    let n = items.len();
    for p in 1..=n {
        if n.is_multiple_of(p) && (p..n).all(|i| items[i] == items[i - p]) {
            return p;
        }
    }
    n
}

fn rest_char_of(node: &MNode) -> Option<char> {
    match node {
        MNode::Rest(c) => Some(*c),
        MNode::Weight(b, _) | MNode::Rep(b, _) => rest_char_of(b),
        _ => None,
    }
}

/// Decompose a rest-like slot (`~`, `~@4`, `~!3`) into `(char, total_weight, had_weight, had_rep)`.
fn decompose_rest_slot(node: &MNode) -> Option<(char, usize, bool, bool)> {
    match node {
        MNode::Rest(c) => Some((*c, 1, false, false)),
        MNode::Weight(b, w) => match b.as_ref() {
            MNode::Rest(c) => Some((*c, *w, true, false)),
            MNode::Rep(rb, r) => match rb.as_ref() {
                MNode::Rest(c) => Some((*c, r.saturating_mul(*w), true, true)),
                _ => None,
            },
            _ => None,
        },
        MNode::Rep(b, r) => match b.as_ref() {
            MNode::Rest(c) => Some((*c, *r, false, true)),
            _ => None,
        },
        _ => None,
    }
}

/// Decompose a deterministic non-rest slot into `(base, reps, per_hit_weight)`.
/// Note: in `strudel-mini`, `x!r@w` has `reps = r` and `total_weight = r * w`
/// (each hit lasts `w` units).
fn decompose_repeat_slot(node: &MNode) -> Option<(MNode, usize, usize)> {
    if !is_deterministic(node) || matches!(node, MNode::Elongate) {
        return None;
    }
    match node {
        MNode::Weight(b, w) => match b.as_ref() {
            MNode::Rep(rb, r) => Some(((**rb).clone(), *r, *w)),
            MNode::Weight(_, _) => None,
            other => Some((other.clone(), 1, *w)),
        },
        MNode::Rep(b, r) => match b.as_ref() {
            MNode::Weight(_, _) | MNode::Rep(_, _) => None,
            other => Some((other.clone(), *r, 1)),
        },
        other => Some((other.clone(), 1, 1)),
    }
}

fn simplify_node(
    node: MNode,
    opts: &SimplifyOptions,
    numeric_ctx: bool,
    in_slot: bool,
    hits: &mut RuleHits,
) -> MNode {
    match node {
        MNode::Stack(items, spaced) => MNode::Stack(
            items
                .into_iter()
                .map(|x| simplify_node(x, opts, numeric_ctx, false, hits))
                .collect(),
            spaced,
        ),
        MNode::Weight(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true, hits);
            if opts.repeats && n == 1 {
                hits.repeats = true;
                b
            } else {
                MNode::Weight(Box::new(b), n)
            }
        }
        MNode::Rep(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true, hits);
            if opts.repeats && n == 1 {
                hits.repeats = true;
                b
            } else {
                MNode::Rep(Box::new(b), n)
            }
        }
        MNode::Fast(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true, hits);
            if opts.repeats && n == "1" {
                hits.repeats = true;
                b
            } else if opts.repeats
                && let MNode::Fast(inner_b, inner_n) = &b
                && let (Ok(a), Ok(c)) = (inner_n.parse::<usize>(), n.parse::<usize>())
                && a >= 1
                && c >= 1
            {
                hits.repeats = true;
                MNode::Fast(inner_b.clone(), (a * c).to_string())
            } else {
                MNode::Fast(Box::new(b), n)
            }
        }
        MNode::Slow(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true, hits);
            if opts.repeats && n == "1" {
                hits.repeats = true;
                b
            } else {
                MNode::Slow(Box::new(b), n)
            }
        }
        MNode::Group(inner) => {
            let inner = simplify_node(*inner, opts, numeric_ctx, false, hits);
            if opts.repeats {
                match inner {
                    // `[[a b]]` -> `[a b]`, `[bd]` -> `bd`, `[<a b>]` -> `<a b>`,
                    // `[bd*2]` -> `bd*2`, `[~@32]` -> `~@32` (note: `strudel-mini`
                    // propagates weight out of single-child brackets, so keep `@N`!).
                    MNode::Group(_)
                    | MNode::Atom(_)
                    | MNode::Rest(_)
                    | MNode::Alt(_)
                    | MNode::Fast(_, _)
                    | MNode::Slow(_, _)
                    | MNode::Weight(_, _) => {
                        hits.repeats = true;
                        return inner;
                    }
                    _ => {}
                }
            }
            if !in_slot && opts.repeats && matches!(inner, MNode::Seq(_)) {
                hits.repeats = true;
                return inner;
            }
            MNode::Group(Box::new(inner))
        }
        MNode::Alt(items) => {
            let mut items: Vec<MNode> = items
                .into_iter()
                .map(|x| simplify_alt_item(x, opts, numeric_ctx, hits))
                .collect();
            if items.is_empty() {
                return MNode::Alt(items);
            }
            if opts.repeats && items.len() == 1 {
                hits.repeats = true;
                return unwrap_for_context(items.pop().unwrap(), in_slot);
            }
            if opts.slowcat {
                if items.iter().all(is_deterministic) {
                    let p = exact_period(&items);
                    if p < items.len() {
                        hits.slowcat = true;
                        items.truncate(p);
                        if items.len() == 1 {
                            return unwrap_for_context(items.pop().unwrap(), in_slot);
                        }
                    }
                }
                // Run-length compress consecutive identical bars inside `<...>` when strictly shorter.
                let mut rle = Vec::with_capacity(items.len());
                let mut i = 0;
                while i < items.len() {
                    // Merge consecutive rest bars (`~`, `~!N`, `~@N`).
                    if let Some((rc, w0, hw0, _)) = decompose_rest_slot(&items[i]) {
                        let mut j = i + 1;
                        let mut total_w = w0;
                        let mut had_weight = hw0;
                        while j < items.len() {
                            if let Some((_, wj, hwj, _)) = decompose_rest_slot(&items[j]) {
                                total_w += wj;
                                had_weight |= hwj;
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        if j - i >= 2 {
                            let expanded_len: usize = items[i..j]
                                .iter()
                                .map(|x| emit_mini(x, true).len())
                                .sum::<usize>()
                                + (j - i - 1);
                            let cand = if had_weight {
                                MNode::Weight(Box::new(MNode::Rest(rc)), total_w)
                            } else {
                                MNode::Rep(Box::new(MNode::Rest(rc)), total_w)
                            };
                            if emit_mini(&cand, true).len() < expanded_len {
                                hits.slowcat = true;
                                rle.push(cand);
                                i = j;
                                continue;
                            }
                        }
                        for item in &items[i..j] {
                            rle.push(item.clone());
                        }
                        i = j;
                        continue;
                    }

                    // Merge consecutive identical deterministic bars (including `x!r` and `x@w`).
                    if let Some((base0, r0, w0)) = decompose_repeat_slot(&items[i]) {
                        let mut j = i + 1;
                        let mut total_reps = r0;
                        while j < items.len() {
                            if let Some((bj, rj, wj)) = decompose_repeat_slot(&items[j])
                                && bj == base0
                                && wj == w0
                            {
                                total_reps += rj;
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        if j - i >= 2 {
                            let expanded_len: usize = items[i..j]
                                .iter()
                                .map(|x| emit_mini(x, true).len())
                                .sum::<usize>()
                                + (j - i - 1);
                            let cand = if w0 == 1 {
                                MNode::Rep(Box::new(base0), total_reps)
                            } else {
                                MNode::Weight(Box::new(MNode::Rep(Box::new(base0), total_reps)), w0)
                            };
                            if emit_mini(&cand, true).len() < expanded_len {
                                hits.slowcat = true;
                                rle.push(cand);
                                i = j;
                                continue;
                            }
                        }
                        for item in &items[i..j] {
                            rle.push(item.clone());
                        }
                        i = j;
                        continue;
                    }

                    rle.push(items[i].clone());
                    i += 1;
                }
                items = rle;
            }
            MNode::Alt(items)
        }
        MNode::Seq(items) => simplify_seq(items, opts, numeric_ctx, in_slot, hits),
        other => other,
    }
}

fn simplify_alt_item(
    node: MNode,
    opts: &SimplifyOptions,
    numeric_ctx: bool,
    hits: &mut RuleHits,
) -> MNode {
    match node {
        MNode::Group(inner) => {
            let simplified = simplify_node(*inner, opts, numeric_ctx, true, hits);
            match simplified {
                MNode::Atom(_)
                | MNode::Rest(_)
                | MNode::Alt(_)
                | MNode::Fast(_, _)
                | MNode::Slow(_, _)
                | MNode::Weight(_, _)
                    if opts.repeats =>
                {
                    hits.repeats = true;
                    simplified
                }
                MNode::Group(_) if opts.repeats => {
                    hits.repeats = true;
                    simplified
                }
                MNode::Seq(_) | MNode::Stack(_, _) => MNode::Group(Box::new(simplified)),
                other => MNode::Group(Box::new(other)),
            }
        }
        other => simplify_node(other, opts, numeric_ctx, true, hits),
    }
}

fn unwrap_for_context(node: MNode, in_slot: bool) -> MNode {
    match node {
        MNode::Group(inner) if !in_slot => *inner,
        other => other,
    }
}

fn simplify_seq(
    raw_items: Vec<MNode>,
    opts: &SimplifyOptions,
    numeric_ctx: bool,
    in_slot: bool,
    hits: &mut RuleHits,
) -> MNode {
    let mut items: Vec<MNode> = raw_items
        .into_iter()
        .map(|x| simplify_alt_item(x, opts, numeric_ctx, hits))
        .collect();

    // 1. Fold `x _ _` (>= 2 underscores) -> `x@3`, and `x@N _` (>= 1 underscore) -> `x@(N+1)`.
    if opts.repeats && items.contains(&MNode::Elongate) {
        let mut folded: Vec<MNode> = Vec::with_capacity(items.len());
        let mut i = 0;
        while i < items.len() {
            if items[i] != MNode::Elongate {
                let mut j = i + 1;
                while j < items.len() && items[j] == MNode::Elongate {
                    j += 1;
                }
                let underscores = j - (i + 1);
                let already_weighted = matches!(items[i], MNode::Weight(_, _));
                if underscores >= 2 || (already_weighted && underscores >= 1) {
                    let (base, base_w) = match &items[i] {
                        MNode::Weight(b, w) => ((**b).clone(), *w),
                        other => (other.clone(), 1),
                    };
                    hits.repeats = true;
                    folded.push(MNode::Weight(Box::new(base), base_w + underscores));
                    i = j;
                    continue;
                }
            }
            folded.push(items[i].clone());
            i += 1;
        }
        items = folded;
    }

    // 2. Common-divisor weight reduction: `[a@4 b@4 c@4]` -> `[a b c]`, `[~@8 sd@8 ~@8 sd@8]` -> `[~ sd ~ sd]`.
    if opts.repeats
        && items.len() >= 2
        && !items.contains(&MNode::Elongate)
        && items
            .iter()
            .any(|x| matches!(x, MNode::Weight(_, w) if *w > 1))
    {
        let mut g = 0usize;
        for item in &items {
            let w = match item {
                MNode::Weight(_, w) => *w,
                _ => 1,
            };
            g = gcd(g, w);
            if g == 1 {
                break;
            }
        }
        if g > 1 {
            hits.repeats = true;
            items = items
                .into_iter()
                .map(|item| match item {
                    MNode::Weight(base, w) => {
                        let nw = w / g;
                        if nw <= 1 {
                            *base
                        } else {
                            MNode::Weight(base, nw)
                        }
                    }
                    other => other,
                })
                .collect();
        }
    }

    // 3. Numeric contiguous range: `0 1 2 3 4 5 6 7` -> `0 .. 7` (only in numeric contexts).
    if opts.ranges && numeric_ctx && items.len() >= 4 {
        let ints: Option<Vec<i64>> = items
            .iter()
            .map(|n| match n {
                MNode::Atom(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .collect();
        if let Some(nums) = ints {
            let step = nums[1] - nums[0];
            if (step == 1 || step == -1) && nums.windows(2).all(|w| w[1] - w[0] == step) {
                hits.range = true;
                let range_str = format!("{} .. {}", nums[0], nums[nums.len() - 1]);
                return if in_slot {
                    MNode::Group(Box::new(MNode::Raw(range_str)))
                } else {
                    MNode::Raw(range_str)
                };
            }
        }
    }

    // 4. Euclidean rhythm folding (opt-in): single atom + rests over 5..=16 steps.
    if opts.euclid && (5..=16).contains(&items.len()) {
        let mut atom: Option<String> = None;
        let mut mask = Vec::with_capacity(items.len());
        let mut valid = true;
        for item in &items {
            match item {
                MNode::Rest(_) => mask.push(false),
                MNode::Atom(a) => {
                    if let Some(prev) = &atom {
                        if prev != a {
                            valid = false;
                            break;
                        }
                    } else {
                        atom = Some(a.clone());
                    }
                    mask.push(true);
                }
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if valid
            && let Some(a) = atom
            && let Some((k, n, rot)) = match_euclid(&mask)
        {
            hits.euclid = true;
            let euclid_str = if rot == 0 {
                format!("{a}({k},{n})")
            } else {
                format!("{a}({k},{n},{rot})")
            };
            return MNode::Raw(euclid_str);
        }
    }

    // 5. Whole-sequence exact period folding (BEFORE RLE so boundary rests don't break symmetry!):
    //    - `p == 1`: `bd bd bd bd` -> `bd*4`, `[bd sd] [bd sd]` -> `[bd sd]*2`,
    //      `sd*4 sd*4` -> `sd*8`, `~ ~ ~ ~` -> `~`, `e4@4 e4@4` -> `e4*2`.
    //    - `2 <= p < len`: `~ hh ~ hh ~ hh ~ hh` -> `[~ hh]*4`,
    //      `~ ~ ~ ~ sd ~ ~ ~ ~ ~ ~ ~ sd ~ ~ ~` -> `[~!4 sd ~!3]*2`.
    if opts.repeats
        && items.len() >= 2
        && !items.contains(&MNode::Elongate)
        && items.iter().all(is_cycle_invariant)
    {
        let p = exact_period(&items);
        if p == 1 {
            let reps = items.len();
            if let Some(rc) = rest_char_of(&items[0]) {
                hits.repeats = true;
                return MNode::Rest(rc);
            }
            // Equal weights across all identical slots cancel out (`e4@4 e4@4` -> `e4*2`).
            let unit = match &items[0] {
                MNode::Weight(b, _) => (**b).clone(),
                other => other.clone(),
            };
            match unit {
                MNode::Fast(inner_b, k) => {
                    if let Ok(ki) = k.parse::<usize>()
                        && ki >= 1
                    {
                        hits.repeats = true;
                        return MNode::Fast(inner_b, (ki * reps).to_string());
                    }
                }
                MNode::Atom(_) | MNode::Group(_) | MNode::Raw(_) => {
                    hits.repeats = true;
                    return MNode::Fast(Box::new(unit), reps.to_string());
                }
                _ => {}
            }
        } else if p < items.len() {
            let reps = items.len() / p;
            let mut sub_hits = RuleHits::default();
            let period_node =
                simplify_seq(items[..p].to_vec(), opts, numeric_ctx, true, &mut sub_hits);
            let cand = MNode::Fast(Box::new(period_node), reps.to_string());
            let cur_len: usize = items
                .iter()
                .map(|x| emit_mini(x, true).len())
                .sum::<usize>()
                + (items.len() - 1);
            let cand_len = emit_mini(&cand, in_slot).len();
            if cand_len < cur_len {
                hits.repeats = true;
                hits.euclid |= sub_hits.euclid;
                hits.range |= sub_hits.range;
                return cand;
            }
        }
    }

    // 6. Adjacent rest consolidation & consecutive slot runs in a sequence:
    //    - `~@4 ~` -> `~@5`, `~ ~ ~ cp` -> `~!3 cp`
    //    - `c4 c4 c4 g4` -> `c4!3 g4`, `c4!2 c4 g4` -> `c4!3 g4`
    //    - `[a3,c4,e4] [a3,c4,e4] g4` -> `[a3,c4,e4]!2 g4` (run-of-2 for complex nodes)
    //    - `a4@4 a4@4 a4@4` -> `a4!3@4`, `e4@4 e4@4` -> `e4!2@4`
    if opts.repeats && items.len() >= 2 {
        let mut out = Vec::with_capacity(items.len());
        let mut i = 0;
        while i < items.len() {
            // A. Consecutive rests (`~`, `~!N`, `~@N`).
            if let Some((rc, w0, hw0, _)) = decompose_rest_slot(&items[i]) {
                let mut j = i + 1;
                let mut total_w = w0;
                let mut had_weight = hw0;
                while j < items.len() {
                    if let Some((_, wj, hwj, _)) = decompose_rest_slot(&items[j]) {
                        total_w += wj;
                        had_weight |= hwj;
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j - i >= 2 {
                    let expanded_len: usize = items[i..j]
                        .iter()
                        .map(|x| emit_mini(x, true).len())
                        .sum::<usize>()
                        + (j - i - 1);
                    if had_weight {
                        let cand = MNode::Weight(Box::new(MNode::Rest(rc)), total_w);
                        if emit_mini(&cand, true).len() < expanded_len {
                            hits.repeats = true;
                            out.push(cand);
                            i = j;
                            continue;
                        }
                    } else if total_w >= 3 {
                        hits.repeats = true;
                        out.push(MNode::Rep(Box::new(MNode::Rest(rc)), total_w));
                        i = j;
                        continue;
                    }
                }
                for item in &items[i..j] {
                    out.push(item.clone());
                }
                i = j;
                continue;
            }

            // B. Consecutive identical deterministic non-rest items (unweighted or weighted).
            if let Some((base0, r0, w0)) = decompose_repeat_slot(&items[i]) {
                let mut j = i + 1;
                let mut total_reps = r0;
                while j < items.len() {
                    if let Some((bj, rj, wj)) = decompose_repeat_slot(&items[j])
                        && bj == base0
                        && wj == w0
                    {
                        total_reps += rj;
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j - i >= 2 {
                    let expanded_len: usize = items[i..j]
                        .iter()
                        .map(|x| emit_mini(x, true).len())
                        .sum::<usize>()
                        + (j - i - 1);
                    let cand = if w0 == 1 {
                        MNode::Rep(Box::new(base0.clone()), total_reps)
                    } else {
                        MNode::Weight(
                            Box::new(MNode::Rep(Box::new(base0.clone()), total_reps)),
                            w0,
                        )
                    };
                    let cand_len = emit_mini(&cand, true).len();
                    let should_fold = if w0 == 1 {
                        total_reps >= 3
                            || (total_reps == 2
                                && !matches!(base0, MNode::Atom(_) | MNode::Rest(_))
                                && cand_len < expanded_len)
                    } else {
                        total_reps >= 3 || (total_reps == 2 && expanded_len >= cand_len + 3)
                    };
                    if should_fold {
                        hits.repeats = true;
                        out.push(cand);
                        i = j;
                        continue;
                    }
                }
                for item in &items[i..j] {
                    out.push(item.clone());
                }
                i = j;
                continue;
            }

            out.push(items[i].clone());
            i += 1;
        }
        items = out;
    }

    if items.len() == 1 {
        return items.pop().unwrap();
    }
    if in_slot {
        MNode::Group(Box::new(MNode::Seq(items)))
    } else {
        MNode::Seq(items)
    }
}

fn compact_len(s: &str) -> usize {
    s.split_whitespace().map(str::len).sum::<usize>()
        + s.split_whitespace().count().saturating_sub(1)
}

fn simplify_mini_with_rule(
    src: &str,
    opts: &SimplifyOptions,
    numeric_ctx: bool,
) -> Option<(String, &'static str)> {
    if !opts.repeats && !opts.slowcat && !opts.ranges && !opts.euclid {
        return None;
    }
    let parsed = parse_mini(src);
    if matches!(parsed, MNode::Raw(_)) {
        return None;
    }
    let mut hits = RuleHits::default();
    let simplified = simplify_node(parsed, opts, numeric_ctx, false, &mut hits);
    if !hits.any() {
        return None;
    }
    let out = emit_mini_preserving_layout(&simplified, src);
    let trimmed = src.trim();
    if out == trimmed || compact_len(&out) > compact_len(trimmed) {
        return None;
    }
    Some((out, hits.primary_rule()))
}

/// Simplify a single mini-notation string under `opts`. Returns `Some(simplified)`
/// only when a real simplification occurred and the result is no longer than `src`.
pub fn simplify_mini(src: &str, opts: &SimplifyOptions, numeric_ctx: bool) -> Option<String> {
    simplify_mini_with_rule(src, opts, numeric_ctx).map(|(out, _)| out)
}

// ---------------------------------------------------------------------------
// Source-level Strudel JS + mini-notation simplifier
// ---------------------------------------------------------------------------

const IDEMPOTENT_SCALAR_CONTROLS: &[&str] = &[
    "lpf",
    "cutoff",
    "lp",
    "hpf",
    "hp",
    "bpf",
    "bp",
    "gain",
    "pan",
    "room",
    "roomsize",
    "size",
    "delay",
    "delaytime",
    "delayt",
    "delayfeedback",
    "delayfb",
    "resonance",
    "lpq",
    "s",
    "sound",
    "bank",
    "orbit",
];

fn canonical_control_key(method: &str) -> Option<&'static str> {
    match method {
        "lpf" | "cutoff" | "lp" => Some("lpf"),
        "hpf" | "hp" => Some("hpf"),
        "bpf" | "bp" => Some("bpf"),
        "roomsize" | "size" => Some("roomsize"),
        "delaytime" | "delayt" => Some("delaytime"),
        "delayfeedback" | "delayfb" => Some("delayfeedback"),
        "resonance" | "lpq" => Some("resonance"),
        "s" | "sound" => Some("sound"),
        other if IDEMPOTENT_SCALAR_CONTROLS.contains(&other) => IDEMPOTENT_SCALAR_CONTROLS
            .iter()
            .copied()
            .find(|&k| k == other),
        _ => None,
    }
}

/// Find non-overlapping simplification edits in `code` under `opts`.
pub fn find_simplifications(code: &str, opts: &SimplifyOptions) -> Vec<Simplification> {
    let mut found: Vec<Simplification> = Vec::new();
    let comment_ranges = collect_comment_ranges(code);
    let in_comment = |pos: usize| comment_ranges.iter().any(|&(s, e)| pos >= s && pos < e);

    // 1. Mini-notation string literals (`"…"`, `'…'`, `` `…` ``, single or multiline),
    // skipping `.pick*` / `.inhabit*` selectors, object keys, and non-mini calls.
    for lit in collect_string_literals(code, &comment_ranges) {
        if is_pick_selector(code, lit.quote_end) || is_object_key(code, lit.quote_end) {
            continue;
        }
        let callee = enclosing_call_name(code, lit.quote_start);
        // Skip non-mini strings like `.bank("RolandTR909")` or `.scale("C4:minor")`.
        if callee
            .as_deref()
            .is_some_and(|c| SKIP_MINI_CALLEES.contains(&c))
        {
            continue;
        }
        let inner = &code[lit.inner_start..lit.inner_end];
        if inner.contains("://") {
            continue;
        }
        let numeric_ctx = callee
            .as_deref()
            .is_some_and(|c| NUMERIC_CALLEES.contains(&c));
        collect_mini_edits(inner, lit.inner_start, opts, numeric_ctx, &mut found);
    }

    // 2. Method-chain, combinator, and optional scale-inference simplifications.
    if opts.chains || opts.adsr || opts.scales {
        collect_chain_simplifications(code, opts, &in_comment, &mut found);
    }

    // Sort and drop any overlapping edits (prefer outer/earlier spans).
    found.sort_by(|a, b| a.from.cmp(&b.from).then_with(|| b.to.cmp(&a.to)));
    let mut deduped: Vec<Simplification> = Vec::with_capacity(found.len());
    let mut cursor = 0usize;
    for item in found {
        if item.from >= cursor && item.after != item.before {
            cursor = item.to;
            deduped.push(item);
        }
    }
    deduped
}

fn focused_diff_preview(before: &str, after: &str, max_chars: usize) -> (String, String) {
    let flat_b: Vec<char> = before
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect();
    let flat_a: Vec<char> = after
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect();
    if flat_b.len() <= max_chars && flat_a.len() <= max_chars {
        return (flat_b.into_iter().collect(), flat_a.into_iter().collect());
    }

    let min_len = flat_b.len().min(flat_a.len());
    let mut pre = 0usize;
    while pre < min_len && flat_b[pre] == flat_a[pre] {
        pre += 1;
    }
    if pre > 0 && pre < min_len {
        pre = flat_b[..pre]
            .iter()
            .rposition(|&c| c == ' ')
            .map(|idx| idx + 1)
            .unwrap_or(0);
    }

    let mut suf = 0usize;
    while suf < flat_b.len() - pre
        && suf < flat_a.len() - pre
        && flat_b[flat_b.len() - 1 - suf] == flat_a[flat_a.len() - 1 - suf]
    {
        suf += 1;
    }
    if suf > 0 {
        let start = flat_b.len() - suf;
        suf = flat_b[start..]
            .iter()
            .position(|&c| c == ' ')
            .map(|off| flat_b.len() - (start + off))
            .unwrap_or(0);
    }

    let slice_focused = |flat: &[char]| -> String {
        let mid_start = pre;
        let mid_end = mid_start.max(flat.len().saturating_sub(suf));
        let seg: String = flat[mid_start..mid_end].iter().collect();
        let seg = seg.trim();
        let lead = if mid_start > 0 { "…" } else { "" };
        let trail = if mid_end < flat.len() { "…" } else { "" };
        let budget = max_chars
            .saturating_sub(lead.chars().count() + trail.chars().count())
            .max(12);
        if seg.chars().count() > budget {
            let cut: String = seg.chars().take(budget.saturating_sub(1)).collect();
            format!("{lead}{cut}…")
        } else {
            format!("{lead}{seg}{trail}")
        }
    };

    (slice_focused(&flat_b), slice_focused(&flat_a))
}

fn matching_close_index(s: &str, open: char, close: char) -> Option<usize> {
    if !s.starts_with(open) {
        return None;
    }
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn narrow_diff_span(
    base_from: usize,
    before: &str,
    after: &str,
    rule: &'static str,
) -> (usize, usize, String, String) {
    let fallback = || {
        (
            base_from,
            base_from + before.len(),
            before.to_string(),
            after.to_string(),
        )
    };
    if rule == "range" || rule == "euclid" || after.contains(" .. ") {
        return fallback();
    }

    let mut b_from = base_from;
    let mut b = before;
    let mut a = after;

    for _ in 0..4 {
        let (Some(b_close), Some(a_close)) = (
            matching_close_index(b, '[', ']'),
            matching_close_index(a, '[', ']'),
        ) else {
            break;
        };
        if b_close <= 1 || a_close <= 1 {
            break;
        }
        if b[b_close..] != a[a_close..] {
            break;
        }
        b_from += 1;
        b = &b[1..b_close];
        a = &a[1..a_close];
    }

    let b_toks = split_whitespace_top_with_spans(b, b_from);
    let a_toks = split_whitespace_top_with_spans(a, 0);
    if b_toks.len() < 2 || a_toks.is_empty() {
        return if b == before {
            fallback()
        } else {
            (b_from, b_from + b.len(), b.to_string(), a.to_string())
        };
    }

    let mut pre = 0usize;
    while pre < b_toks.len() && pre < a_toks.len() && b_toks[pre].text == a_toks[pre].text {
        pre += 1;
    }
    let mut b_end = b_toks.len() - 1;
    let mut a_end = a_toks.len() - 1;
    while b_end >= pre && a_end >= pre && b_toks[b_end].text == a_toks[a_end].text {
        if b_end == 0 || a_end == 0 {
            return fallback();
        }
        b_end -= 1;
        a_end -= 1;
    }

    if pre > b_end || pre > a_end {
        return fallback();
    }
    if pre == 0 && b_end == b_toks.len() - 1 {
        return if b == before {
            fallback()
        } else {
            (b_from, b_from + b.len(), b.to_string(), a.to_string())
        };
    }

    let new_from = b_toks[pre].from;
    let new_to = b_toks[b_end].to;
    let new_before = &b[new_from - b_from..new_to - b_from];
    let new_after = &a[a_toks[pre].from..a_toks[a_end].to];
    if new_before.is_empty() || new_before == new_after {
        return fallback();
    }
    (
        new_from,
        new_to,
        new_before.to_string(),
        new_after.to_string(),
    )
}

fn make_mini_edit(
    rule: &'static str,
    from: usize,
    to: usize,
    before: String,
    after: String,
) -> Simplification {
    let (pb, pa) = focused_diff_preview(&before, &after, 56);
    Simplification {
        rule,
        from,
        to,
        before,
        after,
        summary: format!("\"{pb}\" → \"{pa}\""),
    }
}

fn collect_mini_edits(
    inner: &str,
    inner_from: usize,
    opts: &SimplifyOptions,
    numeric_ctx: bool,
    out: &mut Vec<Simplification>,
) {
    let trimmed_start = inner.trim_start();
    let lead_ws = inner.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    if trimmed.is_empty() {
        return;
    }
    let trim_from = inner_from + lead_ws;

    // 1. Multi-voice `,` stack: emit per-voice inline edits when long or multiline.
    let comma_spans = split_top_with_spans(trimmed, ',', trim_from);
    if comma_spans.len() > 1 && (inner.contains('\n') || trimmed.len() > 64) {
        for voice in comma_spans {
            if !voice.text.is_empty() {
                collect_mini_edits(voice.text, voice.from, opts, numeric_ctx, out);
            }
        }
        return;
    }

    // 2. Outer `<…>` slowcat: emit bar/run sub-span edits unless the outer period collapses.
    if comma_spans.len() == 1 && is_wrapped(trimmed, '<', '>') {
        let alt_body = &trimmed[1..trimmed.len() - 1];
        if split_top(alt_body, ',').len() == 1 && split_top(alt_body, '|').len() == 1 {
            let item_spans = split_whitespace_top_with_spans(alt_body, trim_from + 1);
            if item_spans.len() >= 2 && !item_spans.iter().any(|t| t.text == ".." || t.text == ".")
            {
                let mut sim_items = Vec::with_capacity(item_spans.len());
                let mut item_hits = Vec::with_capacity(item_spans.len());
                for sp in &item_spans {
                    let mut h = RuleHits::default();
                    sim_items.push(simplify_alt_item(
                        parse_slot(sp.text),
                        opts,
                        numeric_ctx,
                        &mut h,
                    ));
                    item_hits.push(h);
                }

                let outer_collapses = opts.slowcat
                    && sim_items.iter().all(is_deterministic)
                    && exact_period(&sim_items) < sim_items.len();
                if !outer_collapses {
                    let mut i = 0;
                    while i < sim_items.len() {
                        if opts.slowcat {
                            // A. Consecutive rest bars in `<…>`.
                            if let Some((rc, w0, hw0, _)) = decompose_rest_slot(&sim_items[i]) {
                                let mut j = i + 1;
                                let mut total_w = w0;
                                let mut had_weight = hw0;
                                while j < sim_items.len() {
                                    if let Some((_, wj, hwj, _)) =
                                        decompose_rest_slot(&sim_items[j])
                                    {
                                        total_w += wj;
                                        had_weight |= hwj;
                                        j += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if j - i >= 2 {
                                    let expanded_len: usize = sim_items[i..j]
                                        .iter()
                                        .map(|x| emit_mini(x, true).len())
                                        .sum::<usize>()
                                        + (j - i - 1);
                                    let cand = if had_weight {
                                        MNode::Weight(Box::new(MNode::Rest(rc)), total_w)
                                    } else {
                                        MNode::Rep(Box::new(MNode::Rest(rc)), total_w)
                                    };
                                    let after_str = emit_mini(&cand, true);
                                    if after_str.len() < expanded_len {
                                        let from = item_spans[i].from;
                                        let to = item_spans[j - 1].to;
                                        let before_str = &inner[from - inner_from..to - inner_from];
                                        if before_str != after_str {
                                            out.push(make_mini_edit(
                                                "slowcat",
                                                from,
                                                to,
                                                before_str.to_string(),
                                                after_str,
                                            ));
                                        }
                                        i = j;
                                        continue;
                                    }
                                }
                            }

                            // B. Consecutive identical deterministic bars in `<…>`.
                            if decompose_rest_slot(&sim_items[i]).is_none()
                                && let Some((base0, r0, w0)) = decompose_repeat_slot(&sim_items[i])
                            {
                                let mut j = i + 1;
                                let mut total_reps = r0;
                                while j < sim_items.len() {
                                    if let Some((bj, rj, wj)) = decompose_repeat_slot(&sim_items[j])
                                        && bj == base0
                                        && wj == w0
                                    {
                                        total_reps += rj;
                                        j += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if j - i >= 2 {
                                    let expanded_len: usize = sim_items[i..j]
                                        .iter()
                                        .map(|x| emit_mini(x, true).len())
                                        .sum::<usize>()
                                        + (j - i - 1);
                                    let cand = if w0 == 1 {
                                        MNode::Rep(Box::new(base0), total_reps)
                                    } else {
                                        MNode::Weight(
                                            Box::new(MNode::Rep(Box::new(base0), total_reps)),
                                            w0,
                                        )
                                    };
                                    let after_str = emit_mini(&cand, true);
                                    if after_str.len() < expanded_len {
                                        let from = item_spans[i].from;
                                        let to = item_spans[j - 1].to;
                                        let before_str = &inner[from - inner_from..to - inner_from];
                                        if before_str != after_str {
                                            out.push(make_mini_edit(
                                                "slowcat",
                                                from,
                                                to,
                                                before_str.to_string(),
                                                after_str,
                                            ));
                                        }
                                        i = j;
                                        continue;
                                    }
                                }
                            }
                        }

                        // C. Single bar simplified internally.
                        if item_hits[i].any() {
                            let bar_after = emit_mini(&sim_items[i], true);
                            let raw_bar = item_spans[i].text;
                            if bar_after != raw_bar
                                && compact_len(&bar_after) <= compact_len(raw_bar)
                            {
                                let rule = item_hits[i].primary_rule();
                                let (from, to, before, after) =
                                    narrow_diff_span(item_spans[i].from, raw_bar, &bar_after, rule);
                                out.push(make_mini_edit(rule, from, to, before, after));
                            }
                        }
                        i += 1;
                    }
                    return;
                }
            }
        }
    }

    // 3. Fallback: whole-string simplification (narrowed if single-line).
    if let Some((next, rule)) = simplify_mini_with_rule(inner, opts, numeric_ctx) {
        if !inner.contains('\n') && !next.contains('\n') {
            let (from, to, before, after) = narrow_diff_span(trim_from, trimmed, &next, rule);
            out.push(make_mini_edit(rule, from, to, before, after));
        } else {
            out.push(make_mini_edit(
                rule,
                inner_from,
                inner_from + inner.len(),
                inner.to_string(),
                next,
            ));
        }
    }
}

/// Apply all simplifications under `opts` without running the evaluator check.
pub fn simplify_source(code: &str, opts: &SimplifyOptions) -> String {
    let mut current = code.to_string();
    // Run up to 3 passes so e.g. `fastcat(s("bd"), s("bd"), s("bd"), s("bd"))`
    // first collapses to `s("bd bd bd bd")` and then to `s("bd*4")`.
    for _ in 0..3 {
        let edits = find_simplifications(&current, opts);
        if edits.is_empty() {
            break;
        }
        let mut next = String::with_capacity(current.len());
        let mut pos = 0usize;
        for e in &edits {
            next.push_str(&current[pos..e.from]);
            next.push_str(&e.after);
            pos = e.to;
        }
        next.push_str(&current[pos..]);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

/// Simplify `code` under `opts` and verify against `strudel_dsl::execute` over
/// `cycles` cycles that the emitted haps are 100% identical. Falls back to the
/// original `code` if any hap differs.
pub fn simplify_source_verified(code: &str, opts: &SimplifyOptions, cycles: i32) -> String {
    let candidate = simplify_source(code, opts);
    if candidate == code {
        return candidate;
    }
    if haps_equivalent(code, &candidate, cycles) {
        candidate
    } else {
        code.to_string()
    }
}

/// Check whether two Strudel documents produce identical `(whole, part, value, context)`
/// multisets across `0..cycles`.
pub fn haps_equivalent(a: &str, b: &str, cycles: i32) -> bool {
    let (Ok(oa), Ok(ob)) = (strudel_dsl::execute(a), strudel_dsl::execute(b)) else {
        return false;
    };
    if oa.tempo.map(|t| t.cps.to_bits()) != ob.tempo.map(|t| t.cps.to_bits()) {
        return false;
    }
    let sigs = |pat: &strudel_core::Pattern| -> Vec<String> {
        // Query one cycle at a time so `span_cycles()` internal caps on dense
        // 16-/32-step `Fastcat` patterns don't truncate multi-cycle arcs.
        let mut v: Vec<String> = (0..cycles)
            .flat_map(|c| pat.query_arc(c, c + 1))
            .map(|h| {
                let whole = h
                    .whole
                    .as_ref()
                    .map(|w| format!("{:.6}..{:.6}", w.begin.to_f64(), w.end.to_f64()))
                    .unwrap_or_default();
                let part = format!("{:.6}..{:.6}", h.part.begin.to_f64(), h.part.end.to_f64());
                let is_note = h
                    .context
                    .iter()
                    .any(|(k, v)| format!("{k:?}") == "Type" && format!("{v:?}").contains("Note"));
                let mut ctx: Vec<String> = h
                    .context
                    .iter()
                    .filter(|(k, _)| {
                        let name = format!("{k:?}");
                        name != "Locations"
                            && name != "SectionLoc"
                            && name != "Tags"
                            && name != "Scale"
                    })
                    .map(|(k, val)| {
                        let kname = format!("{k:?}");
                        let vsig = if kname == "Note" {
                            canonical_hap_value(val, true)
                        } else {
                            format!("{val:?}")
                        };
                        format!("{kname}={vsig}")
                    })
                    .collect();
                ctx.sort();
                let val_sig = canonical_hap_value(&h.value, is_note);
                format!("{whole}|{part}|{val_sig}|{}", ctx.join(";"))
            })
            .collect();
        v.sort();
        v
    };
    sigs(&oa.pattern) == sigs(&ob.pattern)
}

fn canonical_hap_value(value: &strudel_core::Value, is_note: bool) -> String {
    if is_note {
        match value {
            strudel_core::Value::String(s) => {
                if let Some(p) = parse_western_pitch(s) {
                    return format!("midi:{}", p.midi);
                }
            }
            strudel_core::Value::Number(n) if (*n - n.round()).abs() < 1e-6 => {
                return format!("midi:{}", n.round() as i32);
            }
            _ => {}
        }
    }
    format!("{value:?}")
}

// ---------------------------------------------------------------------------
// Scale inference & degree conversion (`note("c4 d4 e4 ...")` → `n("0 1 2 ...").scale("C4:major")`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ParsedPitch {
    midi: i32,
    pc: u8,
    acc: i8, // -1 flat, 0 natural, +1 sharp
}

/// Parse a concrete Western pitch (`c4`, `F#3`, `bb2`, `C-1`) into MIDI (0..=127).
fn parse_western_pitch(tok: &str) -> Option<ParsedPitch> {
    if !tok.is_ascii() {
        return None;
    }
    let bytes = tok.as_bytes();
    if bytes.len() < 2 || bytes.len() > 4 {
        return None;
    }
    let base: i32 = match bytes[0].to_ascii_uppercase() {
        b'C' => 0,
        b'D' => 2,
        b'E' => 4,
        b'F' => 5,
        b'G' => 7,
        b'A' => 9,
        b'B' => 11,
        _ => return None,
    };
    let (acc, oct_slice) = match bytes[1] {
        b'#' => (1i8, &tok[2..]),
        b'b' => (-1i8, &tok[2..]),
        _ => (0i8, &tok[1..]),
    };
    if oct_slice.is_empty() {
        return None;
    }
    let oct: i32 = match oct_slice {
        "-1" => -1,
        s if s.len() == 1 && s.as_bytes()[0].is_ascii_digit() => (s.as_bytes()[0] - b'0') as i32,
        _ => return None,
    };
    let midi = (oct + 1) * 12 + base + i32::from(acc);
    if !(0..=127).contains(&midi) {
        return None;
    }
    let pc = midi.rem_euclid(12) as u8;
    Some(ParsedPitch { midi, pc, acc })
}

struct ScaleCandidate {
    name: &'static str,
    intervals: &'static [u8],
    is_minor_third: bool,
    is_pentatonic: bool,
    mode_bonus: f64,
}

const SCALE_CANDIDATES: &[ScaleCandidate] = &[
    ScaleCandidate {
        name: "major",
        intervals: &[0, 2, 4, 5, 7, 9, 11],
        is_minor_third: false,
        is_pentatonic: false,
        mode_bonus: 14.0,
    },
    ScaleCandidate {
        name: "minor",
        intervals: &[0, 2, 3, 5, 7, 8, 10],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 13.0,
    },
    ScaleCandidate {
        name: "pentatonic",
        intervals: &[0, 2, 4, 7, 9],
        is_minor_third: false,
        is_pentatonic: true,
        mode_bonus: 10.0,
    },
    ScaleCandidate {
        name: "minor:pentatonic",
        intervals: &[0, 3, 5, 7, 10],
        is_minor_third: true,
        is_pentatonic: true,
        mode_bonus: 10.0,
    },
    ScaleCandidate {
        name: "dorian",
        intervals: &[0, 2, 3, 5, 7, 9, 10],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 5.0,
    },
    ScaleCandidate {
        name: "mixolydian",
        intervals: &[0, 2, 4, 5, 7, 9, 10],
        is_minor_third: false,
        is_pentatonic: false,
        mode_bonus: 4.5,
    },
    ScaleCandidate {
        name: "phrygian",
        intervals: &[0, 1, 3, 5, 7, 8, 10],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 4.5,
    },
    ScaleCandidate {
        name: "lydian",
        intervals: &[0, 2, 4, 6, 7, 9, 11],
        is_minor_third: false,
        is_pentatonic: false,
        mode_bonus: 4.0,
    },
    ScaleCandidate {
        name: "harmonic:minor",
        intervals: &[0, 2, 3, 5, 7, 8, 11],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 3.5,
    },
    ScaleCandidate {
        name: "melodic:minor",
        intervals: &[0, 2, 3, 5, 7, 9, 11],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 3.0,
    },
    ScaleCandidate {
        name: "blues",
        intervals: &[0, 3, 5, 6, 7, 10],
        is_minor_third: true,
        is_pentatonic: false,
        mode_bonus: 3.0,
    },
];

const SHARP_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];
const FLAT_NAMES: [&str; 12] = [
    "C", "Db", "D", "Eb", "E", "F", "Gb", "G", "Ab", "A", "Bb", "B",
];

struct InferredScale {
    scale_spec: String,
    root_midi: i32,
    intervals: &'static [u8],
}

fn infer_best_scale(notes: &[ParsedPitch]) -> Option<InferredScale> {
    if notes.len() < 4 {
        return None;
    }
    let mut mask = 0u16;
    let mut pc_counts = [0usize; 12];
    let mut flats = 0usize;
    let mut sharps = 0usize;
    let mut min_midi = i32::MAX;
    let mut lowest_pc = notes[0].pc;

    for n in notes {
        mask |= 1u16 << n.pc;
        pc_counts[n.pc as usize] += 1;
        if n.acc < 0 {
            flats += 1;
        } else if n.acc > 0 {
            sharps += 1;
        }
        if n.midi < min_midi {
            min_midi = n.midi;
            lowest_pc = n.pc;
        }
    }

    let distinct_pcs = mask.count_ones() as usize;
    if distinct_pcs < 3 {
        return None;
    }

    let first_pc = notes[0].pc;
    let last_pc = notes[notes.len() - 1].pc;
    let total = notes.len() as f64;

    let mut best: Option<(f64, u8, &'static ScaleCandidate)> = None;

    for root_pc in 0u8..12 {
        for cand in SCALE_CANDIDATES {
            let mut scale_mask = 0u16;
            for &iv in cand.intervals {
                scale_mask |= 1u16 << ((root_pc + iv) % 12);
            }
            // Require 100% lossless containment of every note in the pattern.
            if (mask & scale_mask) != mask {
                continue;
            }
            // Avoid turning 3-note triads (`c4 e4 g4`) into pentatonic (`0 2 3`).
            if cand.is_pentatonic && distinct_pcs < 4 {
                continue;
            }

            let mut score = cand.mode_bonus;
            if root_pc == first_pc {
                score += 40.0;
            }
            if root_pc == last_pc {
                score += 25.0;
            }
            if root_pc == lowest_pc {
                score += 20.0;
            }
            score += (pc_counts[root_pc as usize] as f64 / total) * 30.0;
            if (mask & (1u16 << ((root_pc + 7) % 12))) != 0 {
                score += 15.0;
            }
            let third_iv = if cand.is_minor_third { 3 } else { 4 };
            if (mask & (1u16 << ((root_pc + third_iv) % 12))) != 0 {
                score += 10.0;
            }
            if distinct_pcs == cand.intervals.len() {
                score += 25.0;
            }
            if cand.is_pentatonic && distinct_pcs >= 4 {
                score += 15.0;
            }

            if best.is_none_or(|(bs, _, _)| score > bs) {
                best = Some((score, root_pc, cand));
            }
        }
    }

    let (_, root_pc, cand) = best?;

    // Choose the root octave that places as many notes as possible inside the home
    // octave `0..=len` while keeping every degree within `-7..=21`.
    let len = cand.intervals.len() as i32;
    let mut best_octave: Option<(f64, i32, i32)> = None;
    for cand_oct in -1..=9 {
        let cand_root_midi = (cand_oct + 1) * 12 + i32::from(root_pc);
        let mut cost = 0.0_f64;
        let mut ok = true;
        for n in notes {
            let diff = n.midi - cand_root_midi;
            let oct_off = diff.div_euclid(12);
            let semi = diff.rem_euclid(12) as u8;
            let Some(idx) = cand.intervals.iter().position(|&iv| iv == semi) else {
                ok = false;
                break;
            };
            let deg = oct_off * len + idx as i32;
            if !(-7..=21).contains(&deg) {
                ok = false;
                break;
            }
            if deg == 0 {
                cost -= 0.5;
            } else if deg < 0 {
                cost += 2.0 + f64::from(-deg) * 0.5;
            } else if deg > len {
                cost += 1.0 + f64::from(deg - len) * 0.5;
            }
        }
        if ok && best_octave.is_none_or(|(bc, _, _)| cost < bc) {
            best_octave = Some((cost, cand_oct, cand_root_midi));
        }
    }

    let (_, root_oct, root_midi) = best_octave?;

    let use_flats = flats > sharps;
    let pc_name = if use_flats {
        FLAT_NAMES[root_pc as usize]
    } else {
        SHARP_NAMES[root_pc as usize]
    };
    let scale_spec = format!("{pc_name}{root_oct}:{}", cand.name);

    Some(InferredScale {
        scale_spec,
        root_midi,
        intervals: cand.intervals,
    })
}

fn midi_to_degree(midi: i32, scale: &InferredScale) -> Option<i32> {
    let diff = midi - scale.root_midi;
    let oct_off = diff.div_euclid(12);
    let semi = diff.rem_euclid(12) as u8;
    let idx = scale.intervals.iter().position(|&iv| iv == semi)? as i32;
    Some(oct_off * (scale.intervals.len() as i32) + idx)
}

/// Scan all note atom spans inside a mini-notation string and rewrite them in-place
/// to scale degrees if EVERY atom is a concrete Western pitch fitting one exact scale.
fn try_scale_note_call(inner_arg: &str) -> Option<(String, String, usize)> {
    let trimmed = inner_arg.trim();
    if trimmed.len() < 2 {
        return None;
    }
    let q = trimmed.as_bytes()[0];
    if !matches!(q, b'"' | b'\'' | b'`') || trimmed.as_bytes()[trimmed.len() - 1] != q {
        return None;
    }
    let body = &trimmed[1..trimmed.len() - 1];
    if body.contains('\\') || (q == b'`' && body.contains("${")) {
        return None;
    }

    // Collect every atom span inside `body`, skipping operators, modifier numbers, and Euclidean `(...)`.
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut spans: Vec<(usize, usize, ParsedPitch)> = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace()
            || matches!(
                b,
                b'[' | b']' | b'<' | b'>' | b'{' | b'}' | b',' | b'|' | b'^'
            )
        {
            i += 1;
            continue;
        }
        // Skip Euclidean `(k,n,r)` parameters.
        if b == b'(' {
            i += 1;
            while i < bytes.len() && bytes[i] != b')' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        // Skip suffix modifiers and their numeric tails (`*4`, `!3`, `@2`, `/2`, `?0.5`, `%4`, `:0`).
        if matches!(b, b'*' | b'!' | b'@' | b'/' | b'?' | b'%' | b':') {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b'[' | b']'
                    | b'<'
                    | b'>'
                    | b'{'
                    | b'}'
                    | b'('
                    | b')'
                    | b','
                    | b'|'
                    | b'*'
                    | b'!'
                    | b'@'
                    | b'/'
                    | b'?'
                    | b':'
                    | b'%'
                    | b'^'
            )
        {
            i += 1;
        }
        let tok = &body[start..i];
        if matches!(tok, "~" | "-" | "_" | "." | "..") {
            continue;
        }
        let pitch = parse_western_pitch(tok)?;
        spans.push((start, i, pitch));
    }

    let pitches: Vec<ParsedPitch> = spans.iter().map(|(_, _, p)| *p).collect();
    let inferred = infer_best_scale(&pitches)?;

    let mut rewritten = String::with_capacity(body.len());
    let mut pos = 0usize;
    for (s, e, p) in &spans {
        let deg = midi_to_degree(p.midi, &inferred)?;
        rewritten.push_str(&body[pos..*s]);
        rewritten.push_str(&deg.to_string());
        pos = *e;
    }
    rewritten.push_str(&body[pos..]);

    let qc = q as char;
    let after = format!(
        "note({qc}{rewritten}{qc}).scale(\"{}\")",
        inferred.scale_spec
    );
    Some((after, inferred.scale_spec, spans.len()))
}

// ---------------------------------------------------------------------------
// Lightweight lexical/call scanner for JS method chains & combinators
// ---------------------------------------------------------------------------

struct StrLit {
    quote_start: usize,
    inner_start: usize,
    inner_end: usize,
    quote_end: usize,
}

fn frontmatter_end(code: &str) -> usize {
    if !(code.starts_with("---\n") || code.starts_with("---\r\n")) {
        return 0;
    }
    let mut pos = if code.starts_with("---\r\n") { 5 } else { 4 };
    while pos < code.len() {
        let line_end = code[pos..]
            .find('\n')
            .map(|off| pos + off + 1)
            .unwrap_or(code.len());
        if code[pos..line_end].trim() == "---" {
            return line_end;
        }
        pos = line_end;
    }
    0
}

fn collect_comment_ranges(code: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = code.as_bytes();
    let mut i = frontmatter_end(code);
    if i > 0 {
        ranges.push((0, i));
    }
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                let start = i;
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                ranges.push((start, i));
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let start = i;
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                ranges.push((start, i));
            }
            _ => i += 1,
        }
    }
    ranges
}

fn collect_string_literals(code: &str, comments: &[(usize, usize)]) -> Vec<StrLit> {
    let mut out = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    let in_comment = |pos: usize| comments.iter().any(|&(s, e)| pos >= s && pos < e);
    while i < bytes.len() {
        if in_comment(i) {
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' || bytes[i] == b'`' {
            let q = bytes[i];
            let quote_start = i;
            let inner_start = i + 1;
            i += 1;
            let mut has_escape = false;
            let mut has_interp = false;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' {
                    has_escape = true;
                    i += 1;
                } else if q == b'`'
                    && bytes[i] == b'$'
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'{'
                {
                    has_interp = true;
                }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == q {
                if !has_escape && !has_interp {
                    out.push(StrLit {
                        quote_start,
                        inner_start,
                        inner_end: i,
                        quote_end: i + 1,
                    });
                }
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_pick_selector(code: &str, quote_end: usize) -> bool {
    let end = code.floor_char_boundary(code.len().min(quote_end.saturating_add(80)));
    let tail = &code[quote_end..end];
    [
        ".pickRestart(",
        ".pick(",
        ".pickmod(",
        ".pickmodRestart(",
        ".pickReset(",
        ".pickmodReset(",
        ".pickOut(",
        ".pickmodOut(",
        ".pickF(",
        ".pickmodF(",
        ".inhabit(",
        ".inhabitmod(",
    ]
    .iter()
    .any(|m| tail.contains(m))
}

fn is_object_key(code: &str, quote_end: usize) -> bool {
    code[quote_end..].trim_start().starts_with(':')
}

fn enclosing_call_name(code: &str, quote_start: usize) -> Option<String> {
    let before = code[..quote_start].trim_end();
    let before = before.strip_suffix('(')?.trim_end();
    let end = before.len();
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !c.is_ascii_alphanumeric() && c != '_')
        .map_or(0, |(i, c)| i + c.len_utf8());
    (start < end).then(|| before[start..end].to_string())
}

fn find_matching_paren(
    code: &str,
    open_paren: usize,
    in_comment: &dyn Fn(usize) -> bool,
) -> Option<usize> {
    let bytes = code.as_bytes();
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut depth = 0i32;
    let mut i = open_paren;
    while i < bytes.len() {
        if in_comment(i) {
            i += 1;
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_call_args(inner: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                let slice = &inner[start..i];
                if !slice.trim().is_empty() {
                    out.push((start, i, slice.trim()));
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = &inner[start..];
    if !tail.trim().is_empty() {
        out.push((start, inner.len(), tail.trim()));
    }
    out
}

#[derive(Debug, Clone)]
struct ChainLink {
    dot_pos: usize,
    end_pos: usize,
    name: String,
    arg: String,
}

fn parse_method_chain(
    code: &str,
    mut pos: usize,
    in_comment: &dyn Fn(usize) -> bool,
) -> Vec<ChainLink> {
    let mut links = Vec::new();
    let bytes = code.as_bytes();
    loop {
        let mut p = pos;
        while p < bytes.len() && (bytes[p].is_ascii_whitespace() || in_comment(p)) {
            p += 1;
        }
        if bytes.get(p) != Some(&b'.') {
            break;
        }
        let dot_pos = p;
        p += 1;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        let name_start = p;
        while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
            p += 1;
        }
        if p == name_start {
            break;
        }
        let name = code[name_start..p].to_string();
        let mut q = p;
        while q < bytes.len() && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
        if bytes.get(q) != Some(&b'(') {
            break;
        }
        let Some(close) = find_matching_paren(code, q, in_comment) else {
            break;
        };
        let arg = code[q + 1..close].trim().to_string();
        links.push(ChainLink {
            dot_pos,
            end_pos: close + 1,
            name,
            arg,
        });
        pos = close + 1;
    }
    links
}

fn is_plain_scalar_arg(arg: &str) -> bool {
    if arg.is_empty() || arg.contains(',') {
        return false;
    }
    if arg.parse::<f64>().is_ok() {
        return true;
    }
    (arg.starts_with('"') && arg.ends_with('"') || arg.starts_with('\'') && arg.ends_with('\''))
        && arg.len() >= 2
        && !arg[1..arg.len() - 1].contains(['<', '>', '[', ']', '{', '}', ',', '|', '*', '!'])
}

fn collect_chain_simplifications(
    code: &str,
    opts: &SimplifyOptions,
    in_comment: &dyn Fn(usize) -> bool,
    out: &mut Vec<Simplification>,
) {
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if in_comment(i) {
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' || bytes[i] == b'`' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let prev_is_dot = i > 0 && bytes[i - 1] == b'.';
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            let mut p = i;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if bytes.get(p) == Some(&b'(')
                && let Some(close) = find_matching_paren(code, p, in_comment)
            {
                let call_end = close + 1;
                let inner = &code[p + 1..close];
                let outer_chain = parse_method_chain(code, call_end, in_comment);

                // Opt-in scale inference: `note("c4 d4 e4 ...")` → `n("0 1 2 ...").scale("C4:major")`.
                if opts.scales
                    && ident == "note"
                    && !outer_chain.iter().any(|l| {
                        matches!(
                            l.name.as_str(),
                            "scale" | "voicing" | "scaleTranspose" | "scaleTrans" | "strans"
                        )
                    })
                    && let Some((rewritten, scale_spec, note_count)) = try_scale_note_call(inner)
                {
                    let before = code[start..call_end].to_string();
                    let summary = if before.len() <= 56
                        && rewritten.len() <= 64
                        && !before.contains('\n')
                    {
                        format!("{before} → {rewritten}")
                    } else {
                        format!("Convert {note_count} notes to degrees in .scale(\"{scale_spec}\")")
                    };
                    out.push(Simplification {
                        rule: "scale",
                        from: start,
                        to: call_end,
                        before,
                        after: rewritten,
                        summary,
                    });
                }

                if !prev_is_dot {
                    // A. Bare `fastcat` / `slowcat` combinators -> single mini-notation call.
                    if opts.chains
                        && matches!(ident, "fastcat" | "seq" | "sequence" | "slowcat" | "cat")
                        && let Some(collapsed) = try_collapse_cat_call(ident, inner)
                    {
                        out.push(Simplification {
                            rule: "combinator",
                            from: start,
                            to: call_end,
                            before: code[start..call_end].to_string(),
                            after: collapsed.clone(),
                            summary: format!("{ident}(…) → {collapsed}"),
                        });
                    }

                    // B. Shared `.bank("X")` factoring on `stack(...)`.
                    if opts.chains
                        && ident == "stack"
                        && !outer_chain.iter().any(|l| l.name == "bank")
                        && let Some(factored) =
                            try_factor_stack_bank(&code[start..call_end], p - start, inner)
                    {
                        out.push(Simplification {
                            rule: "bank-factor",
                            from: start,
                            to: call_end,
                            before: code[start..call_end].to_string(),
                            after: factored,
                            summary: "Factor shared .bank(…) onto stack(…)".to_string(),
                        });
                    }

                    // C. Method-chain cleanup on top-level constructor/combinator chains.
                    if (opts.chains || opts.adsr) && !outer_chain.is_empty() {
                        analyze_chain_links(code, &outer_chain, opts, out);
                    }
                }
            }
            continue;
        }
        i += 1;
    }
}

fn try_collapse_cat_call(ident: &str, inner: &str) -> Option<String> {
    let args = split_call_args(inner);
    if args.len() < 2 {
        return None;
    }
    let mut ctor: Option<&str> = None;
    let mut parts: Vec<String> = Vec::with_capacity(args.len());
    for (_, _, arg) in args {
        let open = arg.find('(')?;
        if !arg.ends_with(')') {
            return None;
        }
        let name = arg[..open].trim();
        if !matches!(name, "s" | "sound" | "note" | "n") {
            return None;
        }
        let canon = match name {
            "sound" => "s",
            other => other,
        };
        if let Some(prev) = ctor {
            if prev != canon {
                return None;
            }
        } else {
            ctor = Some(canon);
        }
        let lit = arg[open + 1..arg.len() - 1].trim();
        if !((lit.starts_with('"') && lit.ends_with('"'))
            || (lit.starts_with('\'') && lit.ends_with('\'')))
            || lit.len() < 2
        {
            return None;
        }
        let body = lit[1..lit.len() - 1].trim();
        if body.is_empty() || body.contains(',') {
            return None;
        }
        if split_whitespace_top(body).len() > 1 && !is_wrapped(body, '[', ']') {
            parts.push(format!("[{body}]"));
        } else {
            parts.push(body.to_string());
        }
    }
    let ctor = ctor?;
    let is_slow = matches!(ident, "slowcat" | "cat");
    let joined = parts.join(" ");
    Some(if is_slow {
        format!("{ctor}(\"<{joined}>\")")
    } else {
        format!("{ctor}(\"{joined}\")")
    })
}

fn try_factor_stack_bank(full_call: &str, open_rel: usize, inner: &str) -> Option<String> {
    let args = split_call_args(inner);
    if args.len() < 2 {
        return None;
    }
    let mut common_bank: Option<&str> = None;
    let mut stripped_ranges: Vec<(usize, usize)> = Vec::with_capacity(args.len());

    for (arg_start, _, arg_trim) in &args {
        // Locate `.bank("...")` at the very end of each stack child.
        let bank_idx = arg_trim.rfind(".bank(")?;
        let bank_call = &arg_trim[bank_idx..];
        if !bank_call.ends_with(')') {
            return None;
        }
        let bank_arg = bank_call[".bank(".len()..bank_call.len() - 1].trim();
        if !is_plain_scalar_arg(bank_arg) {
            return None;
        }
        // Only factor if the child uses samples (`s(` / `sound(`) or all children match;
        // `.bank()` no-ops on synths anyway, so factoring across all children is safe!
        if let Some(prev) = common_bank {
            if prev != bank_arg {
                return None;
            }
        } else {
            common_bank = Some(bank_arg);
        }
        // Find exact byte offset of `arg_trim` inside `inner`.
        let trim_offset_in_slice = inner[*arg_start..].find(arg_trim)?;
        let abs_in_inner = arg_start + trim_offset_in_slice + bank_idx;
        stripped_ranges.push((abs_in_inner, abs_in_inner + bank_call.len()));
    }

    let bank_arg = common_bank?;
    let mut rebuilt_inner = String::with_capacity(inner.len());
    let mut pos = 0usize;
    for (s, e) in stripped_ranges {
        rebuilt_inner.push_str(&inner[pos..s]);
        pos = e;
    }
    rebuilt_inner.push_str(&inner[pos..]);
    let head = &full_call[..=open_rel];
    Some(format!("{head}{rebuilt_inner}).bank({bank_arg})"))
}

fn analyze_chain_links(
    code: &str,
    links: &[ChainLink],
    opts: &SimplifyOptions,
    out: &mut Vec<Simplification>,
) {
    if opts.chains {
        let has_dist = links
            .iter()
            .any(|l| matches!(l.name.as_str(), "dist" | "distort"));

        for (idx, link) in links.iter().enumerate() {
            // 1. Identity no-op calls: `.fast(1)`, `.slow(1)`, `.early(0)`, `.late(0)`, `.add(0)`, `.transpose(0)`.
            let is_identity = match link.name.as_str() {
                "fast" | "slow" => link.arg.parse::<f64>().ok() == Some(1.0),
                "early" | "late" | "add" | "sub" | "transpose" | "trans" => {
                    link.arg.parse::<f64>().ok() == Some(0.0)
                }
                _ => false,
            };
            if is_identity {
                out.push(Simplification {
                    rule: "identity-call",
                    from: link.dot_pos,
                    to: link.end_pos,
                    before: code[link.dot_pos..link.end_pos].to_string(),
                    after: String::new(),
                    summary: format!("Remove no-op .{}({})", link.name, link.arg),
                });
                continue;
            }

            // 2. Dead `.shape(...)` when `.dist(...)` is present on the same chain.
            if has_dist && link.name == "shape" {
                out.push(Simplification {
                    rule: "dead-control",
                    from: link.dot_pos,
                    to: link.end_pos,
                    before: code[link.dot_pos..link.end_pos].to_string(),
                    after: String::new(),
                    summary: "Remove ignored .shape(…) (overridden by .dist)".to_string(),
                });
                continue;
            }

            // 3. Duplicate scalar control overridden later in the same chain.
            if let Some(canon) = canonical_control_key(&link.name)
                && is_plain_scalar_arg(&link.arg)
                && links[idx + 1..].iter().any(|later| {
                    canonical_control_key(&later.name) == Some(canon)
                        && is_plain_scalar_arg(&later.arg)
                })
            {
                out.push(Simplification {
                    rule: "duplicate-control",
                    from: link.dot_pos,
                    to: link.end_pos,
                    before: code[link.dot_pos..link.end_pos].to_string(),
                    after: String::new(),
                    summary: format!("Remove overridden .{}({})", link.name, link.arg),
                });
            }
        }
    }

    // 4. Optional contiguous `.attack(a).decay(d).sustain(s).release(r)` -> `.adsr("a:d:s:r")`.
    if opts.adsr && links.len() >= 4 {
        for win in links.windows(4) {
            if matches!(win[0].name.as_str(), "attack" | "att")
                && matches!(win[1].name.as_str(), "decay" | "dec")
                && matches!(win[2].name.as_str(), "sustain" | "sus")
                && matches!(win[3].name.as_str(), "release" | "rel")
                && win.iter().all(|w| w.arg.parse::<f64>().is_ok())
            {
                let adsr = format!(
                    ".adsr(\"{}:{}:{}:{}\")",
                    win[0].arg, win[1].arg, win[2].arg, win[3].arg
                );
                out.push(Simplification {
                    rule: "adsr",
                    from: win[0].dot_pos,
                    to: win[3].end_pos,
                    before: code[win[0].dot_pos..win[3].end_pos].to_string(),
                    after: adsr.clone(),
                    summary: format!("Compact envelope to {adsr}"),
                });
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_simplifies_identically(before: &str, expected: &str, opts: &SimplifyOptions) {
        let raw = simplify_source(before, opts);
        assert_eq!(raw, expected, "raw simplification mismatch for:\n{before}");
        assert!(
            haps_equivalent(before, &raw, 16),
            "haps diverged between:\n  {before}\nand:\n  {raw}"
        );
        let got = simplify_source_verified(before, opts, 16);
        assert_eq!(
            got, expected,
            "verified simplification mismatch for:\n{before}"
        );
    }

    #[test]
    fn repeats_and_weights_preserve_exact_haps() {
        let def = SimplifyOptions::default();
        assert_simplifies_identically(r#"s("bd bd bd bd")"#, r#"s("bd*4")"#, &def);
        assert_simplifies_identically(
            r#"s("bd [hh hh] sd [hh hh hh hh]")"#,
            r#"s("bd hh*2 sd hh*4")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("c4 c4 c4 g4").s("sine")"#,
            r#"note("c4!3 g4").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"s("[bd sd] [bd sd] [bd sd] cp")"#,
            r#"s("[bd sd]!3 cp")"#,
            &def,
        );
        assert_simplifies_identically(r#"s("~ ~ ~ cp")"#, r#"s("~!3 cp")"#, &def);
        assert_simplifies_identically(
            r#"note("c4 _ _ g4").s("sine")"#,
            r#"note("c4@3 g4").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("c4@1 g4").s("sine")"#,
            r#"note("c4 g4").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(r#"s("[[bd sd]] <hh> [cp]")"#, r#"s("[bd sd] hh cp")"#, &def);
    }

    #[test]
    fn slowcat_period_and_bar_rle_preserve_exact_haps() {
        let def = SimplifyOptions::default();
        assert_simplifies_identically(
            r#"note("<c2 g2 c2 g2>").s("sawtooth")"#,
            r#"note("<c2 g2>").s("sawtooth")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("<c3 c3 c3 c3>").s("sine")"#,
            r#"note("c3").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("<[f3, ab3, c4, eb4] [f3, ab3, c4, eb4] [db3, f3, ab3, c4] [eb3, gb3, bb3, db4]>").s("supersaw")"#,
            r#"note("<[f3, ab3, c4, eb4]!2 [db3, f3, ab3, c4] [eb3, gb3, bb3, db4]>").s("supersaw")"#,
            &def,
        );
        // Non-dividing tail `<a b a>` has period 3, NOT 2 — must NOT corrupt cycle 3!
        assert_simplifies_identically(
            r#"note("<c3 e3 c3>").s("sine")"#,
            r#"note("<c3 e3 c3>").s("sine")"#,
            &def,
        );
        // `.pickRestart` selector labels must stay untouched.
        let pr = r#""<intro drop drop outro>".slow(4).pickRestart({ intro: s("bd"), drop: s("sd"), outro: s("hh") })"#;
        assert_eq!(simplify_source_verified(pr, &def, 16), pr);
    }

    #[test]
    fn numeric_ranges_and_opt_in_euclid_preserve_exact_haps() {
        let def = SimplifyOptions::default();
        assert_simplifies_identically(
            r#"n("0 1 2 3 4 5 6 7").s("hh")"#,
            r#"n("0 .. 7").s("hh")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("[c3,e3,g3,b3]").arp("3 2 1 0").s("sine")"#,
            r#"note("[c3,e3,g3,b3]").arp("3 .. 0").s("sine")"#,
            &def,
        );

        // Euclid is off by default, on with `SimplifyOptions::all()`.
        assert_eq!(
            simplify_source_verified(r#"s("bd ~ ~ bd ~ ~ bd ~")"#, &def, 8),
            r#"s("bd ~ ~ bd ~ ~ bd ~")"#
        );
        let all = SimplifyOptions::all();
        assert_simplifies_identically(r#"s("bd ~ ~ bd ~ ~ bd ~")"#, r#"s("bd(3,8)")"#, &all);
        assert_simplifies_identically(r#"s("~ bd ~ ~ bd ~ ~ bd")"#, r#"s("bd(3,8,7)")"#, &all);
        assert_simplifies_identically(r#"s("sd ~ sd sd ~ sd sd ~")"#, r#"s("sd(5,8)")"#, &all);
    }

    #[test]
    fn chains_combinators_bank_factor_and_adsr_preserve_exact_haps() {
        let all = SimplifyOptions {
            scales: false,
            ..SimplifyOptions::all()
        };
        assert_simplifies_identically(
            r#"fastcat(s("bd"), s("sd"), s("hh"), s("cp"))"#,
            r#"s("bd sd hh cp")"#,
            &all,
        );
        assert_simplifies_identically(
            r#"slowcat(note("c3"), note("e3"), note("g3"), note("b3")).s("sine")"#,
            r#"note("<c3 e3 g3 b3>").s("sine")"#,
            &all,
        );
        assert_simplifies_identically(
            r#"note("c3 e3").s("sawtooth").lpf(1200).gain(0.5).lpf(800).fast(1).late(0)"#,
            r#"note("c3 e3").s("sawtooth").gain(0.5).lpf(800)"#,
            &all,
        );
        assert_simplifies_identically(
            r#"stack(s("bd*4").gain(0.8).bank("RolandTR909"), s("~ cp ~ cp").gain(0.5).bank("RolandTR909"))"#,
            r#"stack(s("bd*4").gain(0.8), s("[~ cp]*2").gain(0.5)).bank("RolandTR909")"#,
            &all,
        );
        assert_simplifies_identically(
            r#"note("c3").s("sawtooth").attack(0.01).decay(0.2).sustain(0.5).release(0.4)"#,
            r#"note("c3").s("sawtooth").adsr("0.01:0.2:0.5:0.4")"#,
            &all,
        );
    }

    #[test]
    fn inline_periodic_weights_templates_and_style_preserve_exact_haps() {
        let def = SimplifyOptions::default();
        let all = SimplifyOptions::all();

        // Periodic multi-token sequences (before RLE so boundary rests don't break symmetry!)
        assert_simplifies_identically(r#"s("~ hh ~ hh ~ hh ~ hh")"#, r#"s("[~ hh]*4")"#, &def);
        assert_simplifies_identically(
            r#"s("bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~")"#,
            r#"s("[bd ~!3]*4")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"s("~ ~ ~ ~ sd ~ ~ ~ ~ ~ ~ ~ sd ~ ~ ~")"#,
            r#"s("[~!4 sd ~!3]*2")"#,
            &def,
        );
        // Periodic + Euclid opt-in folds inner period cleanly
        assert_simplifies_identically(
            r#"note("c4").struct("1 ~ ~ 1 ~ ~ 1 ~ 1 ~ ~ 1 ~ ~ 1 ~").s("sine")"#,
            r#"note("c4").struct("1(3,8)*2").s("sine")"#,
            &all,
        );

        // Whole-sequence uniform repeat on non-atoms (`Group`, `Fast`, `Weight`, deterministic `Raw`)
        assert_simplifies_identically(r#"s("[bd sd] [bd sd]")"#, r#"s("[bd sd]*2")"#, &def);
        assert_simplifies_identically(
            r#"note("[d3,f3,a3] [d3,f3,a3]").s("sine")"#,
            r#"note("[d3,f3,a3]*2").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(r#"s("sd*4 sd*4")"#, r#"s("sd*8")"#, &def);
        assert_simplifies_identically(r#"s("bd*2 bd*2 bd*2 bd*2")"#, r#"s("bd*8")"#, &def);
        assert_simplifies_identically(r#"s("bd(3,8) bd(3,8)")"#, r#"s("bd(3,8)*2")"#, &def);
        assert_simplifies_identically(
            r#"note("e4@4 e4@4").s("sine")"#,
            r#"note("e4*2").s("sine")"#,
            &def,
        );

        // Cycle-variant `<a b> <a b>` must NOT become `<a b>*2` (which advances cycles)!
        // It folds safely to `<a b>!2` via replicate(2) instead.
        assert_simplifies_identically(
            r#"note("<c4 e4> <c4 e4>").s("sine")"#,
            r#"note("<c4 e4>!2").s("sine")"#,
            &def,
        );

        // Run-of-2 on complex tokens & weighted runs (`x!r@w`)
        assert_simplifies_identically(
            r#"note("[a3,c4,e4] [a3,c4,e4] [f3,a3,c4] [g3,b3,d4]").s("sine")"#,
            r#"note("[a3,c4,e4]!2 [f3,a3,c4] [g3,b3,d4]").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(r#"s("sd*4 sd*4 sd*8 sd*8")"#, r#"s("sd*4!2 sd*8!2")"#, &def);
        assert_simplifies_identically(
            r#"note("e4@4 e4@4 e4@3 ~").s("sine")"#,
            r#"note("e4!2@4 e4@3 ~").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("<e1@4 e1@4 c2>").s("sine")"#,
            r#"note("<e1!2@4 c2>").s("sine")"#,
            &def,
        );

        // Common-divisor weight reduction & singleton weighted group unwrapping
        assert_simplifies_identically(
            r#"s("[~@8 sd:14@8 ~@8 sd:14@8]")"#,
            r#"s("[~ sd:14]*2")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("[a4@4 a4@4 a4@4 g4@4 g4@4 e4@4 d4@4 [d4,e4]@4]").s("sine")"#,
            r#"note("a4!3 g4 g4 e4 d4 [d4,e4]").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("<[~@32] [~@32] [~@32] [g2@6 ~@26]>").s("sine")"#,
            r#"note("<~@96 [g2@3 ~@13]>").s("sine")"#,
            &def,
        );

        // Adjacent rest/rep/elongation consolidation
        assert_simplifies_identically(
            r#"note("~@4 ~ c4").s("sine")"#,
            r#"note("~@5 c4").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("c4!2 c4 g4").s("sine")"#,
            r#"note("c4!3 g4").s("sine")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("c4@2 _ d4").s("sine")"#,
            r#"note("c4@3 d4").s("sine")"#,
            &def,
        );

        // Preserves compact `,` spacing (so chord-heavy `<...>` isn't dropped by length gate!)
        assert_simplifies_identically(
            r#"note("<[a3,c#4,e4,g#4] [a3,c#4,e4,g#4] [a3,d4,f#4,a4] [a3,c#4,f#4,a4]>").s("sine")"#,
            r#"note("<[a3,c#4,e4,g#4]!2 [a3,d4,f#4,a4] [a3,c#4,f#4,a4]>").s("sine")"#,
            &def,
        );

        // Preserves `-` rest style and never emits false-positive `-` -> `~` edits
        assert_eq!(
            simplify_source(r#"s("bd - sd -")"#, &def),
            r#"s("bd - sd -")"#
        );
        assert_simplifies_identically(
            r#"note(`<
  [- a2 - a2 - a2 - a2] [- f2 - f2 - f2 - f2]
  [- a2 - a2 - a2 - a2] [- f2 - f2 - f2 - f2]
>`).s("sine")"#,
            r#"note(`<[- a2]*4 [- f2]*4>`).s("sine")"#,
            &def,
        );

        // Scoped bailout: `?` stays opaque without blocking surrounding repeats, and `bd? bd?` is NOT folded
        assert_simplifies_identically(r#"s("bd? hh hh hh hh")"#, r#"s("bd? hh!4")"#, &def);
        assert_eq!(
            simplify_source(r#"s("bd? bd? bd? bd?")"#, &def),
            r#"s("bd? bd? bd? bd?")"#
        );

        // `const` variable declarations with mini-notation strings are simplified too
        assert_simplifies_identically(
            "const hat = \"~ hh ~ hh ~ hh ~ hh\";\ns(hat)",
            "const hat = \"[~ hh]*4\";\ns(hat)",
            &def,
        );

        // Chained `*N!M` inside `<...>` and `0!3@32` weighted numeric runs (from real songs)
        assert_simplifies_identically(
            r#"note("<[[- f#2]*2 [- c#2]*2] [- d#2]*4 [- d#2]*4 [[- f#2]*2 - -]>").s("sawtooth")"#,
            r#"note("<[[- f#2]*2 [- c#2]*2] [- d#2]*4!2 [[- f#2]*2 - -]>").s("sawtooth")"#,
            &def,
        );
        assert_simplifies_identically(
            r#"note("<[e4@4 e4@4 e4@3 ~ d4@4 d4@4 d4@3 ~ c4@4 c4@4] [e4@4 e4@4 e4@3 ~ d4@4 d4@4 d4@3 ~ c4@4 c4@4] [a4@4 a4@4 a4@4 g4@4 g4@4 e4@4 d4@4 [d4,e4]@4]>").s("sine")"#,
            r#"note("<[e4!2@4 e4@3 ~ d4!2@4 d4@3 ~ c4!2@4]!2 [a4!3 g4 g4 e4 d4 [d4,e4]]>").s("sine")"#,
            &def,
        );

        // Pinpoint sub-span edits on multiline `<...>` preserve surrounding lines & indentation
        let multiline = "note(`<\n  [c#6 - c#6] [g#6 g6 f#6 e6]\n  - - - -\n  [-@2 g#6@2 g#6@2 g#6@2 g#6@2 f#6@2 e6]@2\n>`).s(\"sine\")";
        let edits = find_simplifications(multiline, &def);
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].before, "- - - -");
        assert_eq!(edits[0].after, "-!4");
        assert_eq!(edits[1].before, "g#6@2 g#6@2 g#6@2 g#6@2");
        assert_eq!(edits[1].after, "g#6!4@2");
        assert_simplifies_identically(
            multiline,
            "note(`<\n  [c#6 - c#6] [g#6 g6 f#6 e6]\n  -!4\n  [-@2 g#6!4@2 f#6@2 e6]@2\n>`).s(\"sine\")",
            &def,
        );
    }

    #[test]
    fn scale_inference_preserves_exact_pitches_and_composes_with_ranges() {
        let scales_only = SimplifyOptions {
            scales: true,
            ..SimplifyOptions::default()
        };
        let def = SimplifyOptions::default();

        // Off by default:
        assert_eq!(
            simplify_source(r#"note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")"#, &def),
            r#"note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")"#
        );

        // C major ascending -> degrees -> pass 2 folds contiguous `0 .. 7`!
        assert_simplifies_identically(
            r#"note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")"#,
            r#"note("0 .. 7").scale("C4:major").s("sine")"#,
            &scales_only,
        );

        // A minor pentatonic -> `0 .. 5`!
        assert_simplifies_identically(
            r#"note("a3 c4 d4 e4 g4 a4").s("sine")"#,
            r#"note("0 .. 5").scale("A3:minor:pentatonic").s("sine")"#,
            &scales_only,
        );

        // D dorian recognized via tonic evidence (not confused with C major!)
        assert_simplifies_identically(
            r#"note("d4 e4 f4 g4 a4 b4 c5 d5").s("sine")"#,
            r#"note("0 .. 7").scale("D4:dorian").s("sine")"#,
            &scales_only,
        );

        // Flat spelling preserved (Eb major) + negative leading-tone degree + chords + weights
        assert_simplifies_identically(
            r#"note("eb4 f4 g4 ab4 bb4 d4 eb4").s("sine")"#,
            r#"note("0 1 2 3 4 -1 0").scale("Eb4:major").s("sine")"#,
            &scales_only,
        );

        // Chords & multiline `<...>` preserve structure & weights while rewriting pitches
        assert_simplifies_identically(
            "note(`<\n  [a3,c4,e4]@2 [f3,a3,c4]@2\n  [g3,b3,d4]@2 [a3,c4,e4]@2\n>`).s(\"piano\")",
            "note(`<\n  [0,2,4]@2 [-2,0,2]@2\n  [-1,1,3]@2 [0,2,4]@2\n>`).scale(\"A3:minor\").s(\"piano\")",
            &scales_only,
        );

        // Descending range crossing zero into negative degrees (`2 .. -1`)
        assert_simplifies_identically(
            r#"note("<[f#5@3 c#6@3 b5 a5] [a5@2 g5@2 f#5@2 e5@2] [f#5]>").s("sine")"#,
            r#"note("<[0@3 4@3 3 2] [2 .. -1] 0>").scale("F#5:phrygian").s("sine")"#,
            &scales_only,
        );

        // Chromatic (out-of-scale) melody must NOT be altered/quantized
        assert_eq!(
            simplify_source(r#"note("c4 c#4 d4 d#4 e4 f4").s("sine")"#, &scales_only),
            r#"note("c4 c#4 d4 d#4 e4 f4").s("sine")"#
        );

        // Already-scaled chain or too-few-notes (`< 3` distinct pitch classes) left untouched
        assert_eq!(
            simplify_source(r#"note("c2 g2 c2 g2").s("sine")"#, &scales_only),
            r#"note("[c2 g2]*2").s("sine")"#
        );
    }

    #[test]
    fn curated_corpus_simplifications_are_hap_identical() {
        let corpus_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
        let curated_dirs = [
            "rhythm", "melody", "harmony", "form", "timbre", "motion", "patterns", "lessons",
            "showcase",
        ];
        let mut checked = 0usize;
        let mut simplified_count = 0usize;
        let mut stack: Vec<std::path::PathBuf> = curated_dirs
            .iter()
            .map(|d| corpus_root.join(d))
            .filter(|p| p.exists())
            .collect();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|e| e == "strudel") {
                    let code = std::fs::read_to_string(&p).unwrap();
                    if strudel_dsl::execute(&code).is_err() {
                        continue;
                    }
                    checked += 1;
                    for opts in [SimplifyOptions::default(), SimplifyOptions::all()] {
                        let next = simplify_source(&code, &opts);
                        if next != code {
                            simplified_count += 1;
                            assert!(
                                haps_equivalent(&code, &next, 8),
                                "corpus file diverged after simplify ({opts:?}): {}\nAFTER:\n{next}",
                                p.display()
                            );
                        }
                    }
                }
            }
        }
        assert!(checked > 0, "expected curated corpus .strudel files");
        assert!(
            simplified_count > 0,
            "expected at least one corpus simplification"
        );
    }

    #[test]
    fn multibyte_utf8_at_char_boundaries_never_panics() {
        let def = SimplifyOptions::all();
        // 2-byte (ø), 3-byte (—, “”), and 4-byte (🎵) characters straddling
        // offset +80 after a closing quote in `is_pick_selector`.
        for glyph in ["ø", "—", "“", "🎵"] {
            for pad in 74..=84 {
                let filler = " ".repeat(pad);
                let src = format!("s(\"bd bd bd bd\"){filler}// {glyph} comment\n");
                let out = simplify_source(&src, &def);
                assert!(out.contains("s(\"bd*4\")"), "failed for {glyph} pad={pad}");
            }
        }

        // Multi-byte characters immediately preceding `(` or the callee name
        // in `enclosing_call_name`.
        for prefix in [
            "// —\ns(\"bd bd bd bd\")",
            "/* ø */note(\"c4 c4 c4 g4\")",
            "—s(\"bd bd bd bd\")",
            "ønote(\"c4 c4 c4 g4\")",
            "“s(\"bd bd bd bd\")",
            "🎵s(\"bd bd bd bd\")",
            "sø(\"bd bd bd bd\")",
        ] {
            let _ = find_simplifications(prefix, &def);
            let _ = simplify_source(prefix, &def);
        }
    }
}
