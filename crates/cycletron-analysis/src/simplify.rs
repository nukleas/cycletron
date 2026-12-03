//! Hap-preserving Strudel syntax simplification (`*N`, `!N`, `@N`, `<…>` period
//! & RLE folding, `a .. b` integer ranges, optional Bjorklund `(k,n,r)` Euclidean
//! folding, combinator/method-chain cleanup, shared `.bank()` factoring, and
//! optional `.adsr("a:d:s:r")` compaction).
//!
//! Every candidate rewrite in [`simplify_source_verified`] is checked against
//! `strudel_dsl::execute` across 16 cycles before being accepted, guaranteeing
//! zero silent changes to event timing, pitch, sound, or controls.

use serde::{Deserialize, Serialize};

const NUMERIC_CALLEES: &[&str] = &["n", "arp", "struct", "mask"];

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
        }
    }
}

impl SimplifyOptions {
    /// All simplification rules enabled (including Euclidean and `.adsr` compaction).
    pub fn all() -> Self {
        Self {
            repeats: true,
            slowcat: true,
            ranges: true,
            euclid: true,
            chains: true,
            adsr: true,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum MNode {
    Atom(String),
    Rest,
    Elongate,
    Group(Box<MNode>),
    Alt(Vec<MNode>),
    Seq(Vec<MNode>),
    Stack(Vec<MNode>),
    Weight(Box<MNode>, usize),
    Rep(Box<MNode>, usize),
    Fast(Box<MNode>, String),
    /// Unparsed/opaque construct (`{…}`, `|`, `?`, `/`, `.`, `(…)`): preserved verbatim.
    Raw(String),
}

fn is_plain_atom(s: &str) -> bool {
    !s.is_empty()
        && s != "~"
        && s != "-"
        && s != "_"
        && !s.contains([
            '[', ']', '<', '>', '{', '}', ',', '|', '*', '!', '@', '/', '?', '(', ')',
        ])
}

/// Parse a mini-notation string into [`MNode`], falling back to `MNode::Raw`
/// on constructs we intentionally leave untouched (`{…}` polymeter, `|` choice,
/// `.` feet, `?` degrade, `/` slow).
fn parse_mini(src: &str) -> MNode {
    let s = src.trim();
    if s.is_empty() {
        return MNode::Raw(src.to_string());
    }
    // Bail out on operators whose timing semantics interact subtly with rewrites.
    if s.contains(['{', '}', '|', '?', '%', '^']) {
        return MNode::Raw(s.to_string());
    }
    let comma_parts = split_top(s, ',');
    if comma_parts.len() > 1 {
        return MNode::Stack(comma_parts.into_iter().map(parse_mini).collect());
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
    if t == "~" || t == "-" {
        return MNode::Rest;
    }
    if t == "_" {
        return MNode::Elongate;
    }
    // Suffix modifiers outside brackets: `!N`, `@N`, `*N`.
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
            _ => {}
        }
        return MNode::Raw(t.to_string());
    }
    if is_wrapped(t, '[', ']') {
        return MNode::Group(Box::new(parse_mini(&t[1..t.len() - 1])));
    }
    if is_wrapped(t, '<', '>') {
        let inner = &t[1..t.len() - 1];
        if split_top(inner, ',').len() > 1 {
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
            b'!' | b'@' | b'*' if depth == 0 && i > 0 => split_at = Some((i, b as char)),
            _ => {}
        }
    }
    let (idx, op) = split_at?;
    let tail = &t[idx + 1..];
    if tail.is_empty() || tail.contains(['[', ']', '<', '>', '(', ')', '!', '@', '*', '/']) {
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

fn split_top(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '[' | '<' | '{' | '(' => depth += 1,
            ']' | '>' | '}' | ')' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}

fn split_whitespace_top(s: &str) -> Vec<&str> {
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
                    out.push(&s[st..i]);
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
        out.push(&s[st..]);
    }
    out
}

fn emit_mini(node: &MNode, as_slot: bool) -> String {
    match node {
        MNode::Atom(a) => a.clone(),
        MNode::Rest => "~".to_string(),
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
        MNode::Stack(items) => {
            let body = items
                .iter()
                .map(|x| emit_mini(x, false))
                .collect::<Vec<_>>()
                .join(", ");
            if as_slot { format!("[{body}]") } else { body }
        }
        MNode::Weight(base, n) => format!("{}@{n}", emit_mini(base, true)),
        MNode::Rep(base, n) => format!("{}!{n}", emit_mini(base, true)),
        MNode::Fast(base, n) => format!("{}*{n}", emit_mini(base, true)),
    }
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

fn simplify_node(node: MNode, opts: &SimplifyOptions, numeric_ctx: bool, in_slot: bool) -> MNode {
    match node {
        MNode::Stack(items) => MNode::Stack(
            items
                .into_iter()
                .map(|x| simplify_node(x, opts, numeric_ctx, false))
                .collect(),
        ),
        MNode::Weight(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true);
            if opts.repeats && n == 1 {
                b
            } else {
                MNode::Weight(Box::new(b), n)
            }
        }
        MNode::Rep(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true);
            if opts.repeats && n == 1 {
                b
            } else {
                MNode::Rep(Box::new(b), n)
            }
        }
        MNode::Fast(base, n) => {
            let b = simplify_node(*base, opts, numeric_ctx, true);
            if opts.repeats && n == "1" {
                b
            } else {
                MNode::Fast(Box::new(b), n)
            }
        }
        MNode::Group(inner) => {
            let inner = simplify_node(*inner, opts, numeric_ctx, false);
            if opts.repeats {
                match inner {
                    // `[[a b]]` -> `[a b]`, `[bd]` -> `bd`, `[<a b>]` -> `<a b>`, `[bd*2]` -> `bd*2`.
                    MNode::Group(_)
                    | MNode::Atom(_)
                    | MNode::Rest
                    | MNode::Alt(_)
                    | MNode::Fast(_, _) => return inner,
                    _ => {}
                }
            }
            if !in_slot
                && opts.repeats
                && let MNode::Seq(_) | MNode::Stack(_) = inner
            {
                return inner;
            }
            MNode::Group(Box::new(inner))
        }
        MNode::Alt(items) => {
            let mut items: Vec<MNode> = items
                .into_iter()
                .map(|x| {
                    // Inside `< [a b] >`, keep `Group(Seq)` as a slot!
                    simplify_alt_item(x, opts, numeric_ctx)
                })
                .collect();
            if items.is_empty() {
                return MNode::Alt(items);
            }
            if opts.repeats && items.len() == 1 {
                return unwrap_for_context(items.pop().unwrap(), in_slot);
            }
            if opts.slowcat {
                let p = exact_period(&items);
                items.truncate(p);
                if items.len() == 1 {
                    return unwrap_for_context(items.pop().unwrap(), in_slot);
                }
                // Run-length compress consecutive identical bars inside `<...>` when strictly shorter.
                let mut rle = Vec::with_capacity(items.len());
                let mut i = 0;
                while i < items.len() {
                    let mut j = i + 1;
                    while j < items.len() && items[j] == items[i] {
                        j += 1;
                    }
                    let count = j - i;
                    if count >= 2 && !matches!(items[i], MNode::Rep(_, _) | MNode::Weight(_, _)) {
                        let single_str = emit_mini(&items[i], true);
                        let expanded_len = single_str.len() * count + (count - 1);
                        let rep_node = MNode::Rep(Box::new(items[i].clone()), count);
                        let rep_len = emit_mini(&rep_node, true).len();
                        if rep_len < expanded_len {
                            rle.push(rep_node);
                            i = j;
                            continue;
                        }
                    }
                    for item in &items[i..j] {
                        rle.push(item.clone());
                    }
                    i = j;
                }
                items = rle;
            }
            MNode::Alt(items)
        }
        MNode::Seq(items) => simplify_seq(items, opts, numeric_ctx, in_slot),
        other => other,
    }
}

fn simplify_alt_item(node: MNode, opts: &SimplifyOptions, numeric_ctx: bool) -> MNode {
    match node {
        MNode::Group(inner) => {
            let simplified = simplify_node(*inner, opts, numeric_ctx, true);
            match simplified {
                MNode::Atom(_) | MNode::Rest | MNode::Alt(_) | MNode::Fast(_, _)
                    if opts.repeats =>
                {
                    simplified
                }
                MNode::Group(_) if opts.repeats => simplified,
                MNode::Seq(_) | MNode::Stack(_) => MNode::Group(Box::new(simplified)),
                other => MNode::Group(Box::new(other)),
            }
        }
        other => simplify_node(other, opts, numeric_ctx, true),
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
) -> MNode {
    let mut items: Vec<MNode> = raw_items
        .into_iter()
        .map(|x| simplify_alt_item(x, opts, numeric_ctx))
        .collect();

    // 1. Fold `x _ _` (>= 2 underscores) -> `x@3`.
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
                if underscores >= 2 {
                    let (base, base_w) = match &items[i] {
                        MNode::Weight(b, w) => ((**b).clone(), *w),
                        other => (other.clone(), 1),
                    };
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

    // 2. Numeric contiguous range: `0 1 2 3 4 5 6 7` -> `0 .. 7` (only in numeric contexts).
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
                let range_str = format!("{} .. {}", nums[0], nums[nums.len() - 1]);
                return if in_slot {
                    MNode::Group(Box::new(MNode::Raw(range_str)))
                } else {
                    MNode::Raw(range_str)
                };
            }
        }
    }

    // 3. Euclidean rhythm folding (opt-in): single atom + rests over 5..=16 steps.
    if opts.euclid && (5..=16).contains(&items.len()) {
        let mut atom: Option<String> = None;
        let mut mask = Vec::with_capacity(items.len());
        let mut valid = true;
        for item in &items {
            match item {
                MNode::Rest => mask.push(false),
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
            let euclid_str = if rot == 0 {
                format!("{a}({k},{n})")
            } else {
                format!("{a}({k},{n},{rot})")
            };
            return MNode::Raw(euclid_str);
        }
    }

    // 4. Whole-sequence uniform repeat: `bd bd bd bd` -> `bd*4` (or `~ ~ ~ ~` -> `~`).
    if opts.repeats && items.len() >= 2 && items.iter().all(|x| *x == items[0]) {
        if items[0] == MNode::Rest {
            return MNode::Rest;
        }
        if matches!(items[0], MNode::Atom(_)) {
            return MNode::Fast(Box::new(items[0].clone()), items.len().to_string());
        }
    }

    // 5. Consecutive slot runs (>= 3 identical items in a sequence): `c4 c4 c4 g4` -> `c4!3 g4`.
    if opts.repeats && items.len() >= 3 {
        let mut out = Vec::with_capacity(items.len());
        let mut i = 0;
        while i < items.len() {
            let mut j = i + 1;
            while j < items.len() && items[j] == items[i] {
                j += 1;
            }
            let run = j - i;
            if run >= 3
                && !matches!(
                    items[i],
                    MNode::Elongate | MNode::Rep(_, _) | MNode::Weight(_, _) | MNode::Raw(_)
                )
            {
                out.push(MNode::Rep(Box::new(items[i].clone()), run));
            } else {
                for item in &items[i..j] {
                    out.push(item.clone());
                }
            }
            i = j;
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

/// Simplify a single mini-notation string under `opts`. Returns `Some(simplified)`
/// only when the result is strictly shorter or structurally cleaner than `src`.
pub fn simplify_mini(src: &str, opts: &SimplifyOptions, numeric_ctx: bool) -> Option<String> {
    if !opts.repeats && !opts.slowcat && !opts.ranges && !opts.euclid {
        return None;
    }
    let parsed = parse_mini(src);
    if matches!(parsed, MNode::Raw(_)) {
        return None;
    }
    let simplified = simplify_node(parsed, opts, numeric_ctx, false);
    let out = emit_mini(&simplified, false);
    (out != src.trim() && out.len() <= src.trim().len()).then_some(out)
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

    // 1. Mini-notation string literals inside calls (skipping `.pickRestart` selectors).
    for lit in collect_string_literals(code, &comment_ranges) {
        if is_pickrestart_selector(code, lit.quote_end) {
            continue;
        }
        let callee = enclosing_call_name(code, lit.quote_start);
        // Skip non-mini strings like `.bank("RolandTR909")` or `.scale("C4:minor")`.
        if matches!(callee.as_deref(), Some("bank" | "scale" | "adsr")) {
            continue;
        }
        let numeric_ctx = callee
            .as_deref()
            .is_some_and(|c| NUMERIC_CALLEES.contains(&c));
        let inner = &code[lit.inner_start..lit.inner_end];
        if let Some(next) = simplify_mini(inner, opts, numeric_ctx) {
            let rule = classify_mini_rule(inner, &next, opts);
            found.push(Simplification {
                rule,
                from: lit.inner_start,
                to: lit.inner_end,
                before: inner.to_string(),
                after: next.clone(),
                summary: format!("\"{inner}\" → \"{next}\""),
            });
        }
    }

    // 2. Method-chain & combinator simplifications.
    if opts.chains || opts.adsr {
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

fn classify_mini_rule(before: &str, after: &str, opts: &SimplifyOptions) -> &'static str {
    if opts.euclid && after.contains('(') && !before.contains('(') {
        "euclid"
    } else if opts.ranges && after.contains(" .. ") && !before.contains(" .. ") {
        "range"
    } else if opts.slowcat && before.contains('<') {
        "slowcat"
    } else {
        "repeats"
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
        let mut v: Vec<String> = pat
            .query_arc(0i32, cycles)
            .into_iter()
            .map(|h| {
                let whole = h
                    .whole
                    .as_ref()
                    .map(|w| format!("{:.6}..{:.6}", w.begin.to_f64(), w.end.to_f64()))
                    .unwrap_or_default();
                let part = format!("{:.6}..{:.6}", h.part.begin.to_f64(), h.part.end.to_f64());
                let mut ctx: Vec<String> = h
                    .context
                    .iter()
                    .filter(|(k, _)| {
                        let name = format!("{k:?}");
                        name != "Locations" && name != "Tags"
                    })
                    .map(|(k, val)| format!("{k:?}={val:?}"))
                    .collect();
                ctx.sort();
                format!("{whole}|{part}|{:?}|{}", h.value, ctx.join(";"))
            })
            .collect();
        v.sort();
        v
    };
    sigs(&oa.pattern) == sigs(&ob.pattern)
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

fn collect_comment_ranges(code: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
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
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let quote_start = i;
            let inner_start = i + 1;
            i += 1;
            let mut has_escape = false;
            while i < bytes.len() && bytes[i] != q && bytes[i] != b'\n' {
                if bytes[i] == b'\\' {
                    has_escape = true;
                    i += 1;
                }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == q && !has_escape {
                out.push(StrLit {
                    quote_start,
                    inner_start,
                    inner_end: i,
                    quote_end: i + 1,
                });
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_pickrestart_selector(code: &str, quote_end: usize) -> bool {
    let tail = &code[quote_end..code.len().min(quote_end + 80)];
    tail.contains(".pickRestart(")
}

fn enclosing_call_name(code: &str, quote_start: usize) -> Option<String> {
    let before = code[..quote_start].trim_end();
    let before = before.strip_suffix('(')?.trim_end();
    let end = before.len();
    let start = before
        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|i| i + 1)
        .unwrap_or(0);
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
            if !prev_is_dot
                && bytes.get(p) == Some(&b'(')
                && let Some(close) = find_matching_paren(code, p, in_comment)
            {
                let call_end = close + 1;
                let inner = &code[p + 1..close];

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
                let outer_chain = parse_method_chain(code, call_end, in_comment);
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
                if !outer_chain.is_empty() {
                    analyze_chain_links(code, &outer_chain, opts, out);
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
        let got = simplify_source_verified(before, opts, 16);
        assert_eq!(got, expected, "simplification mismatch for:\n{before}");
        assert!(
            haps_equivalent(before, &got, 16),
            "haps diverged between:\n  {before}\nand:\n  {got}"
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
        let all = SimplifyOptions::all();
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
            r#"stack(s("bd*4").gain(0.8), s("~ cp ~ cp").gain(0.5)).bank("RolandTR909")"#,
            &all,
        );
        assert_simplifies_identically(
            r#"note("c3").s("sawtooth").attack(0.01).decay(0.2).sustain(0.5).release(0.4)"#,
            r#"note("c3").s("sawtooth").adsr("0.01:0.2:0.5:0.4")"#,
            &all,
        );
    }
}
