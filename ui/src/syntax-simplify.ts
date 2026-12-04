/**
 * Hap-preserving Strudel syntax simplification for the live editor.
 *
 * Mirrors the engine-verified rules in `crates/cycletron-analysis/src/simplify.rs`:
 *   - `repeats`: uniform `*N`, consecutive slot runs `!N`, `_` elongations → `@N`,
 *     `@1` weights, and redundant `[x]` / `<x>` / `[[…]]` brackets
 *   - `slowcat`: `<a b a b>` period folding, `<a a a>` constant collapse, and
 *     consecutive identical bars `<[x] [x] [y]>` → `<[x]!2 [y]>` (skips `.pickRestart` selectors)
 *   - `ranges`: contiguous integer runs `0 1 2 3 4 5 6 7` → `0 .. 7` in numeric patterns
 *   - `euclid` (opt-in): single-atom + rest grids → Bjorklund `x(k,n)` / `x(k,n,rot)`
 *   - `chains`: strip no-op `.fast(1)` / `.late(0)` / `.add(0)`, remove overridden scalar
 *     controls and dead `.shape()` under `.dist()`, collapse bare `fastcat`/`slowcat`,
 *     and factor shared `.bank("…")` onto `stack(…)`
 *   - `adsr` (opt-in): compact `.attack(a).decay(d).sustain(s).release(r)` → `.adsr("a:d:s:r")`
 */
import type {SyntaxNode, Tree} from '@lezer/common';
import {parser} from '@lezer/javascript';

export type SimplifyRuleId =
    | 'repeats'
    | 'slowcat'
    | 'range'
    | 'euclid'
    | 'scale'
    | 'combinator'
    | 'bank-factor'
    | 'identity-call'
    | 'dead-control'
    | 'duplicate-control'
    | 'adsr';

export interface SimplifyOptions {
    repeats: boolean;
    slowcat: boolean;
    ranges: boolean;
    euclid: boolean;
    chains: boolean;
    adsr: boolean;
    /** Infer exact musical scales and rewrite `note("c4 d4 e4 ...")` to `note("0 1 2 ...").scale("C4:major")`. */
    scales: boolean;
    /** Show subtle info hints + 1-click "Simplify to …" actions in the editor. */
    liveHints: boolean;
}

export interface SimplifyEdit {
    rule: SimplifyRuleId;
    from: number;
    to: number;
    before: string;
    after: string;
    summary: string;
}

export const DEFAULT_SIMPLIFY_OPTIONS: Readonly<SimplifyOptions> = {
    repeats: true,
    slowcat: true,
    ranges: true,
    euclid: false,
    chains: true,
    adsr: false,
    scales: false,
    liveHints: false,
};

const STORAGE_KEY = 'cycletron.simplifyOptions';

export function loadSimplifyOptions(): SimplifyOptions {
    try {
        if (typeof localStorage === 'undefined' || typeof localStorage.getItem !== 'function') {
            return {...DEFAULT_SIMPLIFY_OPTIONS};
        }
        const raw = localStorage.getItem(STORAGE_KEY);
        if (!raw) return {...DEFAULT_SIMPLIFY_OPTIONS};
        const parsed = JSON.parse(raw) as Partial<SimplifyOptions>;
        return {
            repeats: typeof parsed.repeats === 'boolean' ? parsed.repeats : DEFAULT_SIMPLIFY_OPTIONS.repeats,
            slowcat: typeof parsed.slowcat === 'boolean' ? parsed.slowcat : DEFAULT_SIMPLIFY_OPTIONS.slowcat,
            ranges: typeof parsed.ranges === 'boolean' ? parsed.ranges : DEFAULT_SIMPLIFY_OPTIONS.ranges,
            euclid: typeof parsed.euclid === 'boolean' ? parsed.euclid : DEFAULT_SIMPLIFY_OPTIONS.euclid,
            chains: typeof parsed.chains === 'boolean' ? parsed.chains : DEFAULT_SIMPLIFY_OPTIONS.chains,
            adsr: typeof parsed.adsr === 'boolean' ? parsed.adsr : DEFAULT_SIMPLIFY_OPTIONS.adsr,
            scales: typeof parsed.scales === 'boolean' ? parsed.scales : DEFAULT_SIMPLIFY_OPTIONS.scales,
            liveHints: typeof parsed.liveHints === 'boolean' ? parsed.liveHints : DEFAULT_SIMPLIFY_OPTIONS.liveHints,
        };
    } catch {
        return {...DEFAULT_SIMPLIFY_OPTIONS};
    }
}

export function saveSimplifyOptions(opts: SimplifyOptions): void {
    try {
        if (typeof localStorage !== 'undefined' && typeof localStorage.setItem === 'function') {
            localStorage.setItem(STORAGE_KEY, JSON.stringify(opts));
        }
    } catch {
        // Storage unavailable in headless test or restricted iframe.
    }
}

// ---------------------------------------------------------------------------
// Bjorklund Euclidean matcher (matches strudel-mini's left-rotation semantics)
// ---------------------------------------------------------------------------

function gcd(a0: number, b0: number): number {
    let a = a0;
    let b = b0;
    while (b !== 0) {
        const r = a % b;
        a = b;
        b = r;
    }
    return a;
}

export function bjorklundBits(pulses: number, steps: number): boolean[] {
    if (pulses <= 0 || steps <= 0) return Array.from({length: Math.max(0, steps)}, () => false);
    if (pulses >= steps) return Array.from({length: steps}, () => true);

    let groups: boolean[][] = Array.from({length: pulses}, () => [true]);
    let remainder: boolean[][] = Array.from({length: steps - pulses}, () => [false]);

    while (remainder.length > 1) {
        const count = Math.min(groups.length, remainder.length);
        const nextGroups: boolean[][] = [];
        for (let i = 0; i < count; i++) {
            nextGroups.push([...groups[i], ...remainder[i]]);
        }
        const leftoverGroups = groups.slice(count);
        const leftoverRem = remainder.slice(count);
        groups = nextGroups;
        remainder = leftoverGroups.length > 0 ? leftoverGroups : leftoverRem;
    }
    return [...groups, ...remainder].flat();
}

function matchEuclid(mask: boolean[]): {pulses: number; steps: number; rot: number} | null {
    const n = mask.length;
    if (n < 5 || n > 16) return null;
    const k = mask.filter(Boolean).length;
    if (k < 2 || k >= n || gcd(k, n) !== 1) return null;

    const base = bjorklundBits(k, n);
    for (let rot = 0; rot < n; rot++) {
        let matches = true;
        for (let i = 0; i < n; i++) {
            if (base[(i + rot) % n] !== mask[i]) {
                matches = false;
                break;
            }
        }
        if (matches) return {pulses: k, steps: n, rot};
    }
    return null;
}

// ---------------------------------------------------------------------------
// Mini-notation AST & recursive simplifier
// ---------------------------------------------------------------------------

type MNode =
    | {kind: 'atom'; text: string}
    | {kind: 'rest'; ch: '~' | '-'}
    | {kind: 'elongate'}
    | {kind: 'raw'; text: string}
    | {kind: 'group'; inner: MNode}
    | {kind: 'alt'; items: MNode[]}
    | {kind: 'seq'; items: MNode[]}
    | {kind: 'stack'; items: MNode[]; spaced: boolean}
    | {kind: 'weight'; base: MNode; n: number}
    | {kind: 'rep'; base: MNode; n: number}
    | {kind: 'fast'; base: MNode; n: string}
    | {kind: 'slow'; base: MNode; n: string};

interface RuleHits {
    repeats: boolean;
    slowcat: boolean;
    range: boolean;
    euclid: boolean;
}

function emptyHits(): RuleHits {
    return {repeats: false, slowcat: false, range: false, euclid: false};
}

function anyHit(h: RuleHits): boolean {
    return h.repeats || h.slowcat || h.range || h.euclid;
}

function primaryRule(h: RuleHits): SimplifyRuleId {
    if (h.euclid) return 'euclid';
    if (h.range) return 'range';
    if (h.slowcat && !h.repeats) return 'slowcat';
    if (h.repeats) return 'repeats';
    return 'slowcat';
}

const FORBIDDEN_ATOM_CHARS = /[[\]<>{},|*!@/?()%^]/;
const NONDETERMINISTIC_RAW = /[?|{}^%]/;
const CYCLE_VARIANT_RAW = /[<>/?|{}^%]/;

function isPlainAtom(s: string): boolean {
    return s.length > 0 && s !== '~' && s !== '-' && s !== '_' && !FORBIDDEN_ATOM_CHARS.test(s);
}

function isDeterministic(node: MNode): boolean {
    switch (node.kind) {
        case 'atom':
        case 'rest':
        case 'elongate':
            return true;
        case 'raw':
            return !NONDETERMINISTIC_RAW.test(node.text);
        case 'group':
            return isDeterministic(node.inner);
        case 'weight':
        case 'rep':
        case 'fast':
        case 'slow':
            return isDeterministic(node.base);
        case 'alt':
        case 'seq':
        case 'stack':
            return node.items.every(isDeterministic);
    }
}

/**
 * True when `node` produces identical events on every cycle (so `.fast(N)` repeats it
 * identically without advancing an inner `<…>` alternation or `/N` slow cycle).
 */
function isCycleInvariant(node: MNode): boolean {
    switch (node.kind) {
        case 'atom':
        case 'rest':
        case 'elongate':
            return true;
        case 'alt':
        case 'slow':
            return false;
        case 'raw':
            return !CYCLE_VARIANT_RAW.test(node.text);
        case 'group':
            return isCycleInvariant(node.inner);
        case 'weight':
        case 'rep':
        case 'fast':
            return isCycleInvariant(node.base);
        case 'seq':
        case 'stack':
            return node.items.every(isCycleInvariant);
    }
}

function topCommasSpaced(s: string): boolean {
    let depth = 0;
    let spaced = 0;
    let compact = 0;
    for (let i = 0; i < s.length; i++) {
        const ch = s[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') depth++;
        else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') depth--;
        else if (ch === ',' && depth === 0) {
            if (i + 1 < s.length && /\s/.test(s[i + 1])) spaced++;
            else compact++;
        }
    }
    return spaced >= compact;
}

function isWrapped(t: string, open: string, close: string): boolean {
    if (!t.startsWith(open) || !t.endsWith(close) || t.length < 2) return false;
    let depth = 0;
    for (let i = 0; i < t.length; i++) {
        const ch = t[i];
        if (ch === open) {
            depth++;
        } else if (ch === close) {
            depth--;
            if (depth === 0 && i + 1 < t.length) return false;
        }
    }
    return depth === 0;
}

interface TokenSpan {
    text: string;
    from: number;
    to: number;
}

function splitTopWithSpans(s: string, sep: string, baseOffset = 0): TokenSpan[] {
    const out: TokenSpan[] = [];
    let depth = 0;
    let start = 0;
    const pushTrimmed = (a: number, b: number) => {
        let lo = a;
        let hi = b;
        while (lo < hi && /\s/.test(s[lo])) lo++;
        while (hi > lo && /\s/.test(s[hi - 1])) hi--;
        out.push({text: s.slice(lo, hi), from: baseOffset + lo, to: baseOffset + hi});
    };
    for (let i = 0; i < s.length; i++) {
        const ch = s[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') depth++;
        else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') depth--;
        else if (ch === sep && depth === 0) {
            pushTrimmed(start, i);
            start = i + 1;
        }
    }
    pushTrimmed(start, s.length);
    return out;
}

function splitWhitespaceTopWithSpans(s: string, baseOffset = 0): TokenSpan[] {
    const out: TokenSpan[] = [];
    let depth = 0;
    let tokStart = -1;
    for (let i = 0; i < s.length; i++) {
        const ch = s[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') {
            if (tokStart < 0) tokStart = i;
            depth++;
        } else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') {
            depth--;
        } else if (/\s/.test(ch) && depth <= 0) {
            if (tokStart >= 0) {
                out.push({text: s.slice(tokStart, i), from: baseOffset + tokStart, to: baseOffset + i});
                tokStart = -1;
            }
        } else if (tokStart < 0) {
            tokStart = i;
        }
    }
    if (tokStart >= 0) {
        out.push({text: s.slice(tokStart), from: baseOffset + tokStart, to: baseOffset + s.length});
    }
    return out;
}

function splitTop(s: string, sep: string): string[] {
    return splitTopWithSpans(s, sep, 0).map((t) => t.text);
}

function splitWhitespaceTop(s: string): string[] {
    return splitWhitespaceTopWithSpans(s, 0).map((t) => t.text);
}

function splitSuffixModifier(t: string): {base: string; op: '!' | '@' | '*' | '/'; tail: string} | null {
    let depth = 0;
    let splitIdx = -1;
    let splitOp: '!' | '@' | '*' | '/' | null = null;
    for (let i = 0; i < t.length; i++) {
        const ch = t[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') depth++;
        else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') depth--;
        else if ((ch === '!' || ch === '@' || ch === '*' || ch === '/') && depth === 0 && i > 0) {
            splitIdx = i;
            splitOp = ch;
        }
    }
    if (splitIdx < 0 || !splitOp) return null;
    const tail = t.slice(splitIdx + 1);
    if (!tail || /[[\]<>{}()!@*/?%^|]/.test(tail)) return null;
    return {base: t.slice(0, splitIdx), op: splitOp, tail};
}

function parseMini(src: string): MNode {
    const s = src.trim();
    if (!s) return {kind: 'raw', text: src};
    const commaParts = splitTop(s, ',');
    if (commaParts.length > 1) {
        return {kind: 'stack', items: commaParts.map(parseMini), spaced: topCommasSpaced(s)};
    }
    if (splitTop(s, '|').length > 1) return {kind: 'raw', text: s};
    const slots = splitWhitespaceTop(s);
    if (slots.length === 0) return {kind: 'raw', text: src};
    if (slots.length === 1) return parseSlot(slots[0]);
    if (slots.includes('..') || slots.includes('.')) return {kind: 'raw', text: s};
    return {kind: 'seq', items: slots.map(parseSlot)};
}

function parseSlot(tok: string): MNode {
    const t = tok.trim();
    if (t === '~') return {kind: 'rest', ch: '~'};
    if (t === '-') return {kind: 'rest', ch: '-'};
    if (t === '_') return {kind: 'elongate'};

    const mod = splitSuffixModifier(t);
    if (mod) {
        if (mod.op === '!' || mod.op === '@') {
            if (/^\d+$/.test(mod.tail)) {
                const n = Number(mod.tail);
                if (n >= 1) {
                    return mod.op === '!'
                        ? {kind: 'rep', base: parseSlot(mod.base), n}
                        : {kind: 'weight', base: parseSlot(mod.base), n};
                }
            }
        } else if ((mod.op === '*' || mod.op === '/') && /^\d+(?:\.\d+)?$/.test(mod.tail)) {
            return mod.op === '*'
                ? {kind: 'fast', base: parseSlot(mod.base), n: mod.tail}
                : {kind: 'slow', base: parseSlot(mod.base), n: mod.tail};
        }
        return {kind: 'raw', text: t};
    }

    if (isWrapped(t, '[', ']')) {
        return {kind: 'group', inner: parseMini(t.slice(1, -1))};
    }
    if (isWrapped(t, '<', '>')) {
        const inner = t.slice(1, -1);
        if (splitTop(inner, ',').length > 1 || splitTop(inner, '|').length > 1) return {kind: 'raw', text: t};
        const items = splitWhitespaceTop(inner);
        if (items.includes('..') || items.includes('.')) return {kind: 'raw', text: t};
        return {kind: 'alt', items: items.map(parseSlot)};
    }
    if (isPlainAtom(t)) return {kind: 'atom', text: t};
    return {kind: 'raw', text: t};
}

function emitMini(node: MNode, asSlot: boolean): string {
    switch (node.kind) {
        case 'atom':
            return node.text;
        case 'rest':
            return node.ch;
        case 'elongate':
            return '_';
        case 'raw':
            return node.text;
        case 'group':
            return `[${emitMini(node.inner, false)}]`;
        case 'alt':
            return `<${node.items.map((x) => emitMini(x, true)).join(' ')}>`;
        case 'seq': {
            const body = node.items.map((x) => emitMini(x, true)).join(' ');
            return asSlot ? `[${body}]` : body;
        }
        case 'stack': {
            const sep = node.spaced ? ', ' : ',';
            const body = node.items.map((x) => emitMini(x, false)).join(sep);
            return asSlot ? `[${body}]` : body;
        }
        case 'weight':
            return `${emitMini(node.base, true)}@${node.n}`;
        case 'rep':
            return `${emitMini(node.base, true)}!${node.n}`;
        case 'fast':
            return `${emitMini(node.base, true)}*${node.n}`;
        case 'slow':
            return `${emitMini(node.base, true)}/${node.n}`;
    }
}

function emitMiniPreservingLayout(node: MNode, original: string): string {
    const single = emitMini(node, false);
    if (!original.includes('\n') || single.length <= 96 || node.kind !== 'alt' || node.items.length <= 2) {
        return single;
    }

    const lines = original.split(/\r?\n/);
    const innerLine = lines.slice(1).find((l) => l.trim().length > 0 && l.trim() !== '>');
    const innerIndent = innerLine ? innerLine.slice(0, innerLine.length - innerLine.trimStart().length) : '  ';
    const lastLine = lines[lines.length - 1] ?? '';
    const closeIndent = lastLine.trim().startsWith('>')
        ? lastLine.slice(0, lastLine.length - lastLine.trimStart().length)
        : '';
    const trimmedStart = original.trimStart();
    const leadingNl = trimmedStart.startsWith('<\n') || trimmedStart.startsWith('<\r\n');
    const trailingNl = lastLine.trim() === '>';

    const rendered = node.items.map((x) => emitMini(x, true));
    const wrapped: string[] = [];
    let cur = '';
    let curCount = 0;
    for (const tok of rendered) {
        if (cur && (cur.length + 1 + tok.length > 96 || curCount >= 4)) {
            wrapped.push(cur);
            cur = '';
            curCount = 0;
        }
        cur = cur ? `${cur} ${tok}` : tok;
        curCount++;
    }
    if (cur) wrapped.push(cur);

    let out = '<';
    if (leadingNl) out += '\n';
    for (let idx = 0; idx < wrapped.length; idx++) {
        if (idx > 0) out += '\n';
        if (leadingNl || idx > 0) out += innerIndent;
        out += wrapped[idx];
    }
    if (trailingNl) out += `\n${closeIndent}`;
    out += '>';
    return out;
}

function nodesEqual(a: MNode, b: MNode): boolean {
    if (a.kind !== b.kind) return false;
    switch (a.kind) {
        case 'atom':
            return a.text === (b as typeof a).text;
        case 'rest':
            return true;
        case 'elongate':
            return true;
        case 'raw':
            return a.text === (b as typeof a).text;
        case 'group':
            return nodesEqual(a.inner, (b as typeof a).inner);
        case 'alt':
        case 'seq':
        case 'stack': {
            const bi = (b as typeof a).items;
            return a.items.length === bi.length && a.items.every((x, i) => nodesEqual(x, bi[i]));
        }
        case 'weight':
        case 'rep': {
            const bb = b as typeof a;
            return a.n === bb.n && nodesEqual(a.base, bb.base);
        }
        case 'fast':
        case 'slow': {
            const bb = b as typeof a;
            return a.n === bb.n && nodesEqual(a.base, bb.base);
        }
    }
}

function exactPeriod(items: MNode[]): number {
    const n = items.length;
    for (let p = 1; p <= n; p++) {
        if (n % p !== 0) continue;
        let ok = true;
        for (let i = p; i < n; i++) {
            if (!nodesEqual(items[i], items[i - p])) {
                ok = false;
                break;
            }
        }
        if (ok) return p;
    }
    return n;
}

function restCharOf(node: MNode): '~' | '-' | null {
    if (node.kind === 'rest') return node.ch;
    if (node.kind === 'weight' || node.kind === 'rep') return restCharOf(node.base);
    return null;
}

function decomposeRestSlot(node: MNode): {ch: '~' | '-'; w: number; hadWeight: boolean; hadRep: boolean} | null {
    if (node.kind === 'rest') return {ch: node.ch, w: 1, hadWeight: false, hadRep: false};
    if (node.kind === 'weight') {
        if (node.base.kind === 'rest') return {ch: node.base.ch, w: node.n, hadWeight: true, hadRep: false};
        if (node.base.kind === 'rep' && node.base.base.kind === 'rest') {
            return {ch: node.base.base.ch, w: node.base.n * node.n, hadWeight: true, hadRep: true};
        }
    }
    if (node.kind === 'rep' && node.base.kind === 'rest') {
        return {ch: node.base.ch, w: node.n, hadWeight: false, hadRep: true};
    }
    return null;
}

function decomposeRepeatSlot(node: MNode): {base: MNode; reps: number; w: number} | null {
    if (!isDeterministic(node) || node.kind === 'elongate') return null;
    if (node.kind === 'weight') {
        if (node.base.kind === 'rep') return {base: node.base.base, reps: node.base.n, w: node.n};
        if (node.base.kind === 'weight') return null;
        return {base: node.base, reps: 1, w: node.n};
    }
    if (node.kind === 'rep') {
        if (node.base.kind === 'weight' || node.base.kind === 'rep') return null;
        return {base: node.base, reps: node.n, w: 1};
    }
    return {base: node, reps: 1, w: 1};
}

function unwrapForContext(node: MNode, inSlot: boolean): MNode {
    return node.kind === 'group' && !inSlot ? node.inner : node;
}

function simplifyAltItem(node: MNode, opts: SimplifyOptions, numericCtx: boolean, hits: RuleHits): MNode {
    if (node.kind === 'group') {
        const simplified = simplifyNode(node.inner, opts, numericCtx, true, hits);
        if (
            opts.repeats &&
            (simplified.kind === 'atom' ||
                simplified.kind === 'rest' ||
                simplified.kind === 'alt' ||
                simplified.kind === 'fast' ||
                simplified.kind === 'slow' ||
                simplified.kind === 'weight' ||
                simplified.kind === 'group')
        ) {
            hits.repeats = true;
            return simplified;
        }
        return {kind: 'group', inner: simplified};
    }
    return simplifyNode(node, opts, numericCtx, true, hits);
}

function simplifyNode(
    node: MNode,
    opts: SimplifyOptions,
    numericCtx: boolean,
    inSlot: boolean,
    hits: RuleHits,
): MNode {
    switch (node.kind) {
        case 'stack':
            return {
                kind: 'stack',
                items: node.items.map((x) => simplifyNode(x, opts, numericCtx, false, hits)),
                spaced: node.spaced,
            };
        case 'weight': {
            const base = simplifyNode(node.base, opts, numericCtx, true, hits);
            if (opts.repeats && node.n === 1) {
                hits.repeats = true;
                return base;
            }
            return {kind: 'weight', base, n: node.n};
        }
        case 'rep': {
            const base = simplifyNode(node.base, opts, numericCtx, true, hits);
            if (opts.repeats && node.n === 1) {
                hits.repeats = true;
                return base;
            }
            return {kind: 'rep', base, n: node.n};
        }
        case 'fast': {
            const base = simplifyNode(node.base, opts, numericCtx, true, hits);
            if (opts.repeats && node.n === '1') {
                hits.repeats = true;
                return base;
            }
            if (opts.repeats && base.kind === 'fast' && /^\d+$/.test(base.n) && /^\d+$/.test(node.n)) {
                const a = Number(base.n);
                const c = Number(node.n);
                if (a >= 1 && c >= 1) {
                    hits.repeats = true;
                    return {kind: 'fast', base: base.base, n: String(a * c)};
                }
            }
            return {kind: 'fast', base, n: node.n};
        }
        case 'slow': {
            const base = simplifyNode(node.base, opts, numericCtx, true, hits);
            if (opts.repeats && node.n === '1') {
                hits.repeats = true;
                return base;
            }
            return {kind: 'slow', base, n: node.n};
        }
        case 'group': {
            const inner = simplifyNode(node.inner, opts, numericCtx, false, hits);
            if (
                opts.repeats &&
                (inner.kind === 'group' ||
                    inner.kind === 'atom' ||
                    inner.kind === 'rest' ||
                    inner.kind === 'alt' ||
                    inner.kind === 'fast' ||
                    inner.kind === 'slow' ||
                    inner.kind === 'weight')
            ) {
                hits.repeats = true;
                return inner;
            }
            if (!inSlot && opts.repeats && inner.kind === 'seq') {
                hits.repeats = true;
                return inner;
            }
            return {kind: 'group', inner};
        }
        case 'alt': {
            let items = node.items.map((x) => simplifyAltItem(x, opts, numericCtx, hits));
            if (items.length === 0) return {kind: 'alt', items};
            if (opts.repeats && items.length === 1) {
                hits.repeats = true;
                return unwrapForContext(items[0], inSlot);
            }
            if (opts.slowcat) {
                if (items.every(isDeterministic)) {
                    const p = exactPeriod(items);
                    if (p < items.length) {
                        hits.slowcat = true;
                        items = items.slice(0, p);
                        if (items.length === 1) {
                            return unwrapForContext(items[0], inSlot);
                        }
                    }
                }
                const rle: MNode[] = [];
                let i = 0;
                while (i < items.length) {
                    const r0 = decomposeRestSlot(items[i]);
                    if (r0) {
                        let j = i + 1;
                        let totalW = r0.w;
                        let hadWeight = r0.hadWeight;
                        while (j < items.length) {
                            const rj = decomposeRestSlot(items[j]);
                            if (!rj) break;
                            totalW += rj.w;
                            hadWeight = hadWeight || rj.hadWeight;
                            j++;
                        }
                        if (j - i >= 2) {
                            const expandedLen =
                                items.slice(i, j).reduce((acc, x) => acc + emitMini(x, true).length, 0) + (j - i - 1);
                            const cand: MNode = hadWeight
                                ? {kind: 'weight', base: {kind: 'rest', ch: r0.ch}, n: totalW}
                                : {kind: 'rep', base: {kind: 'rest', ch: r0.ch}, n: totalW};
                            if (emitMini(cand, true).length < expandedLen) {
                                hits.slowcat = true;
                                rle.push(cand);
                                i = j;
                                continue;
                            }
                        }
                        for (let k = i; k < j; k++) rle.push(items[k]);
                        i = j;
                        continue;
                    }

                    const d0 = decomposeRepeatSlot(items[i]);
                    if (d0) {
                        let j = i + 1;
                        let totalReps = d0.reps;
                        while (j < items.length) {
                            const dj = decomposeRepeatSlot(items[j]);
                            if (!dj || !nodesEqual(dj.base, d0.base) || dj.w !== d0.w) break;
                            totalReps += dj.reps;
                            j++;
                        }
                        if (j - i >= 2) {
                            const expandedLen =
                                items.slice(i, j).reduce((acc, x) => acc + emitMini(x, true).length, 0) + (j - i - 1);
                            const cand: MNode =
                                d0.w === 1
                                    ? {kind: 'rep', base: d0.base, n: totalReps}
                                    : {kind: 'weight', base: {kind: 'rep', base: d0.base, n: totalReps}, n: d0.w};
                            if (emitMini(cand, true).length < expandedLen) {
                                hits.slowcat = true;
                                rle.push(cand);
                                i = j;
                                continue;
                            }
                        }
                        for (let k = i; k < j; k++) rle.push(items[k]);
                        i = j;
                        continue;
                    }

                    rle.push(items[i]);
                    i++;
                }
                items = rle;
            }
            return {kind: 'alt', items};
        }
        case 'seq':
            return simplifySeq(node.items, opts, numericCtx, inSlot, hits);
        default:
            return node;
    }
}

function simplifySeq(
    rawItems: MNode[],
    opts: SimplifyOptions,
    numericCtx: boolean,
    inSlot: boolean,
    hits: RuleHits,
): MNode {
    let items = rawItems.map((x) => simplifyAltItem(x, opts, numericCtx, hits));

    // 1. Fold `x _ _` (>= 2 underscores) -> `x@3`, and `x@N _` (>= 1 underscore) -> `x@(N+1)`.
    if (opts.repeats && items.some((x) => x.kind === 'elongate')) {
        const folded: MNode[] = [];
        let i = 0;
        while (i < items.length) {
            if (items[i].kind !== 'elongate') {
                let j = i + 1;
                while (j < items.length && items[j].kind === 'elongate') j++;
                const underscores = j - (i + 1);
                const alreadyWeighted = items[i].kind === 'weight';
                if (underscores >= 2 || (alreadyWeighted && underscores >= 1)) {
                    const cur = items[i];
                    const base = cur.kind === 'weight' ? cur.base : cur;
                    const baseW = cur.kind === 'weight' ? cur.n : 1;
                    hits.repeats = true;
                    folded.push({kind: 'weight', base, n: baseW + underscores});
                    i = j;
                    continue;
                }
            }
            folded.push(items[i]);
            i++;
        }
        items = folded;
    }

    // 2. Common-divisor weight reduction: `[a@4 b@4 c@4]` -> `[a b c]`.
    if (
        opts.repeats &&
        items.length >= 2 &&
        !items.some((x) => x.kind === 'elongate') &&
        items.some((x) => x.kind === 'weight' && x.n > 1)
    ) {
        let g = 0;
        for (const it of items) {
            const w = it.kind === 'weight' ? it.n : 1;
            g = gcd(g, w);
            if (g === 1) break;
        }
        if (g > 1) {
            hits.repeats = true;
            items = items.map((it) => {
                if (it.kind !== 'weight') return it;
                const nw = it.n / g;
                return nw <= 1 ? it.base : {kind: 'weight', base: it.base, n: nw};
            });
        }
    }

    // 3. Contiguous integer range: `0 1 2 3 4 5 6 7` -> `0 .. 7` in numeric contexts.
    if (opts.ranges && numericCtx && items.length >= 4) {
        const nums: number[] = [];
        let allInts = true;
        for (const it of items) {
            if (it.kind === 'atom' && /^-?\d+$/.test(it.text)) {
                nums.push(Number(it.text));
            } else {
                allInts = false;
                break;
            }
        }
        if (allInts) {
            const step = nums[1] - nums[0];
            let linear = step === 1 || step === -1;
            for (let i = 1; linear && i < nums.length; i++) {
                if (nums[i] - nums[i - 1] !== step) linear = false;
            }
            if (linear) {
                hits.range = true;
                const rangeNode: MNode = {kind: 'raw', text: `${nums[0]} .. ${nums[nums.length - 1]}`};
                return inSlot ? {kind: 'group', inner: rangeNode} : rangeNode;
            }
        }
    }

    // 4. Euclidean rhythm folding (opt-in): single atom + rests over 5..=16 steps.
    if (opts.euclid && items.length >= 5 && items.length <= 16) {
        let atom: string | null = null;
        const mask: boolean[] = [];
        let valid = true;
        for (const it of items) {
            if (it.kind === 'rest') {
                mask.push(false);
            } else if (it.kind === 'atom') {
                if (atom !== null && atom !== it.text) {
                    valid = false;
                    break;
                }
                atom = it.text;
                mask.push(true);
            } else {
                valid = false;
                break;
            }
        }
        if (valid && atom !== null) {
            const m = matchEuclid(mask);
            if (m) {
                hits.euclid = true;
                const text = m.rot === 0 ? `${atom}(${m.pulses},${m.steps})` : `${atom}(${m.pulses},${m.steps},${m.rot})`;
                return {kind: 'raw', text};
            }
        }
    }

    // 5. Whole-sequence exact period folding (BEFORE RLE so boundary rests keep symmetry).
    if (
        opts.repeats &&
        items.length >= 2 &&
        !items.some((x) => x.kind === 'elongate') &&
        items.every(isCycleInvariant)
    ) {
        const p = exactPeriod(items);
        if (p === 1) {
            const reps = items.length;
            const rc = restCharOf(items[0]);
            if (rc !== null) {
                hits.repeats = true;
                return {kind: 'rest', ch: rc};
            }
            const unit = items[0].kind === 'weight' ? items[0].base : items[0];
            if (unit.kind === 'fast' && /^\d+$/.test(unit.n)) {
                const ki = Number(unit.n);
                if (ki >= 1) {
                    hits.repeats = true;
                    return {kind: 'fast', base: unit.base, n: String(ki * reps)};
                }
            }
            if (unit.kind === 'atom' || unit.kind === 'group' || unit.kind === 'raw') {
                hits.repeats = true;
                return {kind: 'fast', base: unit, n: String(reps)};
            }
        } else if (p < items.length) {
            const reps = items.length / p;
            const subHits = emptyHits();
            const periodNode = simplifySeq(items.slice(0, p), opts, numericCtx, true, subHits);
            const cand: MNode = {kind: 'fast', base: periodNode, n: String(reps)};
            const curLen = items.reduce((acc, x) => acc + emitMini(x, true).length, 0) + (items.length - 1);
            if (emitMini(cand, inSlot).length < curLen) {
                hits.repeats = true;
                hits.euclid = hits.euclid || subHits.euclid;
                hits.range = hits.range || subHits.range;
                return cand;
            }
        }
    }

    // 6. Adjacent rest consolidation & consecutive slot runs.
    if (opts.repeats && items.length >= 2) {
        const out: MNode[] = [];
        let i = 0;
        while (i < items.length) {
            const r0 = decomposeRestSlot(items[i]);
            if (r0) {
                let j = i + 1;
                let totalW = r0.w;
                let hadWeight = r0.hadWeight;
                while (j < items.length) {
                    const rj = decomposeRestSlot(items[j]);
                    if (!rj) break;
                    totalW += rj.w;
                    hadWeight = hadWeight || rj.hadWeight;
                    j++;
                }
                if (j - i >= 2) {
                    const expandedLen =
                        items.slice(i, j).reduce((acc, x) => acc + emitMini(x, true).length, 0) + (j - i - 1);
                    if (hadWeight) {
                        const cand: MNode = {kind: 'weight', base: {kind: 'rest', ch: r0.ch}, n: totalW};
                        if (emitMini(cand, true).length < expandedLen) {
                            hits.repeats = true;
                            out.push(cand);
                            i = j;
                            continue;
                        }
                    } else if (totalW >= 3) {
                        hits.repeats = true;
                        out.push({kind: 'rep', base: {kind: 'rest', ch: r0.ch}, n: totalW});
                        i = j;
                        continue;
                    }
                }
                for (let k = i; k < j; k++) out.push(items[k]);
                i = j;
                continue;
            }

            const d0 = decomposeRepeatSlot(items[i]);
            if (d0) {
                let j = i + 1;
                let totalReps = d0.reps;
                while (j < items.length) {
                    const dj = decomposeRepeatSlot(items[j]);
                    if (!dj || !nodesEqual(dj.base, d0.base) || dj.w !== d0.w) break;
                    totalReps += dj.reps;
                    j++;
                }
                if (j - i >= 2) {
                    const expandedLen =
                        items.slice(i, j).reduce((acc, x) => acc + emitMini(x, true).length, 0) + (j - i - 1);
                    const cand: MNode =
                        d0.w === 1
                            ? {kind: 'rep', base: d0.base, n: totalReps}
                            : {kind: 'weight', base: {kind: 'rep', base: d0.base, n: totalReps}, n: d0.w};
                    const candLen = emitMini(cand, true).length;
                    const shouldFold =
                        d0.w === 1
                            ? totalReps >= 3 ||
                              (totalReps === 2 &&
                                  d0.base.kind !== 'atom' &&
                                  d0.base.kind !== 'rest' &&
                                  candLen < expandedLen)
                            : totalReps >= 3 || (totalReps === 2 && expandedLen >= candLen + 3);
                    if (shouldFold) {
                        hits.repeats = true;
                        out.push(cand);
                        i = j;
                        continue;
                    }
                }
                for (let k = i; k < j; k++) out.push(items[k]);
                i = j;
                continue;
            }

            out.push(items[i]);
            i++;
        }
        items = out;
    }

    if (items.length === 1) return items[0];
    return inSlot ? {kind: 'group', inner: {kind: 'seq', items}} : {kind: 'seq', items};
}

function compactLen(s: string): number {
    const toks = s.trim().split(/\s+/).filter(Boolean);
    return toks.reduce((acc, t) => acc + t.length, 0) + Math.max(0, toks.length - 1);
}

function simplifyMiniWithRule(
    src: string,
    opts: SimplifyOptions,
    numericCtx = false,
): {after: string; rule: SimplifyRuleId} | null {
    if (!opts.repeats && !opts.slowcat && !opts.ranges && !opts.euclid) return null;
    const parsed = parseMini(src);
    if (parsed.kind === 'raw') return null;
    const hits = emptyHits();
    const simplified = simplifyNode(parsed, opts, numericCtx, false, hits);
    if (!anyHit(hits)) return null;
    const out = emitMiniPreservingLayout(simplified, src);
    const trimmed = src.trim();
    if (out === trimmed || compactLen(out) > compactLen(trimmed)) return null;
    return {after: out, rule: primaryRule(hits)};
}

export function simplifyMini(src: string, opts: SimplifyOptions, numericCtx = false): string | null {
    return simplifyMiniWithRule(src, opts, numericCtx)?.after ?? null;
}

// ---------------------------------------------------------------------------
// Lezer AST pass for Strudel JS expressions, method chains, and mini strings
// ---------------------------------------------------------------------------

const NUMERIC_CALLEES = new Set(['n', 'note', 'arp', 'struct', 'mask']);
const SKIP_MINI_CALLEES = new Set([
    'bank',
    'scale',
    'adsr',
    'orbit',
    'ir',
    'dict',
    'dictionary',
    'voicings',
    'unit',
    'setbpm',
    'setcpm',
    'log',
]);

const PICK_SELECTORS = [
    '.pickRestart(',
    '.pick(',
    '.pickmod(',
    '.pickmodRestart(',
    '.pickReset(',
    '.pickmodReset(',
    '.pickOut(',
    '.pickmodOut(',
    '.pickF(',
    '.pickmodF(',
    '.inhabit(',
    '.inhabitmod(',
];

function frontmatterEnd(code: string): number {
    if (!code.startsWith('---\n') && !code.startsWith('---\r\n')) return 0;
    let pos = code.startsWith('---\r\n') ? 5 : 4;
    while (pos < code.length) {
        const nl = code.indexOf('\n', pos);
        const lineEnd = nl === -1 ? code.length : nl + 1;
        if (code.slice(pos, lineEnd).trim() === '---') return lineEnd;
        pos = lineEnd;
    }
    return 0;
}

interface ScannedString {
    quoteStart: number;
    innerFrom: number;
    innerTo: number;
    quoteEnd: number;
    text: string;
}

/**
 * Scan `"…"`, `'…'`, and non-interpolated `` `…` `` literals (single- or multi-line),
 * skipping YAML frontmatter and `//` / `/* … *\/` comments.
 * Works even on Strudel multiline `"…"` strings where `@lezer/javascript` emits error nodes.
 */
function scanMiniStrings(code: string): ScannedString[] {
    const out: ScannedString[] = [];
    let i = frontmatterEnd(code);
    const n = code.length;
    while (i < n) {
        const ch = code[i];
        if (ch === '/' && i + 1 < n && code[i + 1] === '/') {
            i += 2;
            while (i < n && code[i] !== '\n') i++;
            continue;
        }
        if (ch === '/' && i + 1 < n && code[i + 1] === '*') {
            i += 2;
            while (i + 1 < n && !(code[i] === '*' && code[i + 1] === '/')) i++;
            i = Math.min(n, i + 2);
            continue;
        }
        if (ch === '"' || ch === "'" || ch === '`') {
            const q = ch;
            const quoteStart = i;
            const innerFrom = i + 1;
            i++;
            let hasEscape = false;
            let hasInterp = false;
            while (i < n && code[i] !== q) {
                if (code[i] === '\\') {
                    hasEscape = true;
                    i += 2;
                    continue;
                }
                if (q === '`' && code[i] === '$' && i + 1 < n && code[i + 1] === '{') {
                    hasInterp = true;
                }
                i++;
            }
            if (i < n && code[i] === q) {
                if (!hasEscape && !hasInterp) {
                    out.push({
                        quoteStart,
                        innerFrom,
                        innerTo: i,
                        quoteEnd: i + 1,
                        text: code.slice(innerFrom, i),
                    });
                }
                i++;
                continue;
            }
            break;
        }
        i++;
    }
    return out;
}

function enclosingCallName(code: string, quoteStart: number): string | null {
    const before = code.slice(0, quoteStart).trimEnd();
    if (!before.endsWith('(')) return null;
    const head = before.slice(0, -1).trimEnd();
    const m = /([A-Za-z_]\w*)$/.exec(head);
    return m ? m[1] : null;
}

function isPickSelector(code: string, quoteEnd: number): boolean {
    const tail = code.slice(quoteEnd, Math.min(code.length, quoteEnd + 80));
    return PICK_SELECTORS.some((m) => tail.includes(m));
}

function isObjectKey(code: string, quoteEnd: number): boolean {
    return code.slice(quoteEnd).trimStart().startsWith(':');
}

/**
 * Produce a concise single-line `(before, after)` preview pair focused on the
 * region that actually changed, so long edits never display identical prefixes.
 */
export function focusedDiffPreview(
    before: string,
    after: string,
    maxChars = 56,
): {before: string; after: string} {
    const flatB = before.trim().split(/\s+/).join(' ');
    const flatA = after.trim().split(/\s+/).join(' ');
    if (flatB.length <= maxChars && flatA.length <= maxChars) {
        return {before: flatB, after: flatA};
    }

    // Find common prefix/suffix lengths on the flattened strings.
    let pre = 0;
    const minLen = Math.min(flatB.length, flatA.length);
    while (pre < minLen && flatB[pre] === flatA[pre]) pre++;
    // Back up prefix to a space boundary for readability.
    if (pre > 0 && pre < minLen) {
        const sp = flatB.lastIndexOf(' ', pre - 1);
        pre = sp >= 0 ? sp + 1 : 0;
    }

    let suf = 0;
    while (
        suf < flatB.length - pre &&
        suf < flatA.length - pre &&
        flatB[flatB.length - 1 - suf] === flatA[flatA.length - 1 - suf]
    ) {
        suf++;
    }
    if (suf > 0) {
        const sp = flatB.indexOf(' ', flatB.length - suf);
        suf = sp >= 0 ? flatB.length - sp : 0;
    }

    const sliceFocused = (flat: string): string => {
        const midStart = pre;
        const midEnd = Math.max(midStart, flat.length - suf);
        let seg = flat.slice(midStart, midEnd).trim();
        const leadEllipsis = midStart > 0 ? '…' : '';
        const trailEllipsis = midEnd < flat.length ? '…' : '';
        const budget = Math.max(12, maxChars - leadEllipsis.length - trailEllipsis.length);
        if (seg.length > budget) {
            seg = `${seg.slice(0, budget - 1)}…`;
            return `${leadEllipsis}${seg}`;
        }
        return `${leadEllipsis}${seg}${trailEllipsis}`;
    };

    return {before: sliceFocused(flatB), after: sliceFocused(flatA)};
}

/**
 * Find the matching closing bracket index for `s[0] === open`, or -1.
 */
function matchingCloseIndex(s: string, open: string, close: string): number {
    if (!s.startsWith(open)) return -1;
    let depth = 0;
    for (let i = 0; i < s.length; i++) {
        if (s[i] === open) depth++;
        else if (s[i] === close) {
            depth--;
            if (depth === 0) return i;
        }
    }
    return -1;
}

/**
 * Narrow a single-bar or single-sequence edit `(from..to, before -> after)` down
 * to the exact changed token span by stripping identical outer `[…]` wrappers and
 * matching leading/trailing top-level tokens.
 */
function narrowDiffSpan(
    baseFrom: number,
    before: string,
    after: string,
    rule: SimplifyRuleId,
): {from: number; to: number; before: string; after: string} {
    const fallback = {from: baseFrom, to: baseFrom + before.length, before, after};
    if (rule === 'range' || rule === 'euclid' || after.includes(' .. ')) return fallback;

    let bFrom = baseFrom;
    let b = before;
    let a = after;

    // Peel identical balanced `[…]suffix` wrappers (e.g. `[… G#6@2 G#6@2 …]@2`).
    for (let guard = 0; guard < 4; guard++) {
        const bClose = matchingCloseIndex(b, '[', ']');
        const aClose = matchingCloseIndex(a, '[', ']');
        if (bClose <= 1 || aClose <= 1) break;
        const bTail = b.slice(bClose);
        const aTail = a.slice(aClose);
        if (bTail !== aTail) break;
        bFrom += 1;
        b = b.slice(1, bClose);
        a = a.slice(1, aClose);
    }

    const bToks = splitWhitespaceTopWithSpans(b, bFrom);
    const aToks = splitWhitespaceTopWithSpans(a, 0);
    if (bToks.length < 2 || aToks.length < 1) {
        return b === before ? fallback : {from: bFrom, to: bFrom + b.length, before: b, after: a};
    }

    let pre = 0;
    while (pre < bToks.length && pre < aToks.length && bToks[pre].text === aToks[pre].text) {
        pre++;
    }
    let bEnd = bToks.length - 1;
    let aEnd = aToks.length - 1;
    while (bEnd >= pre && aEnd >= pre && bToks[bEnd].text === aToks[aEnd].text) {
        bEnd--;
        aEnd--;
    }

    if (pre > bEnd || pre > aEnd) return fallback;
    if (pre === 0 && bEnd === bToks.length - 1) {
        return b === before ? fallback : {from: bFrom, to: bFrom + b.length, before: b, after: a};
    }

    const newFrom = bToks[pre].from;
    const newTo = bToks[bEnd].to;
    const newBefore = b.slice(newFrom - bFrom, newTo - bFrom);
    const newAfter = a.slice(aToks[pre].from, aToks[aEnd].to);
    if (!newBefore || newBefore === newAfter) return fallback;
    return {from: newFrom, to: newTo, before: newBefore, after: newAfter};
}

function makeMiniEdit(
    rule: SimplifyRuleId,
    from: number,
    to: number,
    before: string,
    after: string,
): SimplifyEdit {
    const prev = focusedDiffPreview(before, after, 56);
    return {
        rule,
        from,
        to,
        before,
        after,
        summary: `"${prev.before}" → "${prev.after}"`,
    };
}

/**
 * Emit pinpoint inline edits for a mini-notation literal:
 * - For `<…>` slowcats whose outer period does NOT collapse, emit per-bar and
 *   per-bar-run sub-span edits so multiline formatting is preserved and live
 *   squiggles underline only the exact changed bars/tokens.
 * - For multi-voice `,` stacks (when long or multiline), emit per-voice sub-span edits.
 * - Otherwise emit one narrowed edit for the string.
 */
function collectMiniEdits(
    inner: string,
    innerFrom: number,
    opts: SimplifyOptions,
    numericCtx: boolean,
    out: SimplifyEdit[],
): void {
    const leadWs = inner.length - inner.trimStart().length;
    const trimmed = inner.trim();
    if (!trimmed) return;
    const trimFrom = innerFrom + leadWs;

    // 1. Multi-voice `,` stack: emit per-voice inline edits when long or multiline.
    const commaSpans = splitTopWithSpans(trimmed, ',', trimFrom);
    if (commaSpans.length > 1) {
        if (inner.includes('\n') || trimmed.length > 64) {
            for (const voice of commaSpans) {
                if (!voice.text) continue;
                collectMiniEdits(voice.text, voice.from, opts, numericCtx, out);
            }
            return;
        }
    }

    // 2. Outer `<…>` slowcat: check if outer period collapses; if not, emit bar/run sub-spans!
    if (commaSpans.length === 1 && isWrapped(trimmed, '<', '>')) {
        const altBody = trimmed.slice(1, -1);
        if (splitTop(altBody, ',').length === 1 && splitTop(altBody, '|').length === 1) {
            const itemSpans = splitWhitespaceTopWithSpans(altBody, trimFrom + 1);
            if (itemSpans.length >= 2 && !itemSpans.some((t) => t.text === '..' || t.text === '.')) {
                const simItems: MNode[] = [];
                const itemHits: RuleHits[] = [];
                for (const sp of itemSpans) {
                    const h = emptyHits();
                    simItems.push(simplifyAltItem(parseSlot(sp.text), opts, numericCtx, h));
                    itemHits.push(h);
                }

                // If whole `<…>` collapses via period folding, emit one whole-`<…>` edit.
                const outerCollapses =
                    opts.slowcat && simItems.every(isDeterministic) && exactPeriod(simItems) < simItems.length;
                if (!outerCollapses) {
                    let i = 0;
                    while (i < simItems.length) {
                        // A. Consecutive rest bars in `<…>` (`- - - -` -> `-!4`, `[~@32] [~@32]` -> `~@64`).
                        if (opts.slowcat) {
                            const r0 = decomposeRestSlot(simItems[i]);
                            if (r0) {
                                let j = i + 1;
                                let totalW = r0.w;
                                let hadWeight = r0.hadWeight;
                                while (j < simItems.length) {
                                    const rj = decomposeRestSlot(simItems[j]);
                                    if (!rj) break;
                                    totalW += rj.w;
                                    hadWeight = hadWeight || rj.hadWeight;
                                    j++;
                                }
                                if (j - i >= 2) {
                                    const expandedLen =
                                        simItems
                                            .slice(i, j)
                                            .reduce((acc, x) => acc + emitMini(x, true).length, 0) +
                                        (j - i - 1);
                                    const cand: MNode = hadWeight
                                        ? {kind: 'weight', base: {kind: 'rest', ch: r0.ch}, n: totalW}
                                        : {kind: 'rep', base: {kind: 'rest', ch: r0.ch}, n: totalW};
                                    const afterStr = emitMini(cand, true);
                                    if (afterStr.length < expandedLen) {
                                        const from = itemSpans[i].from;
                                        const to = itemSpans[j - 1].to;
                                        const beforeStr = inner.slice(from - innerFrom, to - innerFrom);
                                        if (beforeStr !== afterStr) {
                                            out.push(makeMiniEdit('slowcat', from, to, beforeStr, afterStr));
                                        }
                                        i = j;
                                        continue;
                                    }
                                }
                            }

                            // B. Consecutive identical deterministic bars in `<…>` (`[x] [x]` -> `[x]!2`, `x@w x@w` -> `x!2@w`).
                            const d0 = decomposeRepeatSlot(simItems[i]);
                            if (d0 && !decomposeRestSlot(simItems[i])) {
                                let j = i + 1;
                                let totalReps = d0.reps;
                                while (j < simItems.length) {
                                    const dj = decomposeRepeatSlot(simItems[j]);
                                    if (!dj || !nodesEqual(dj.base, d0.base) || dj.w !== d0.w) break;
                                    totalReps += dj.reps;
                                    j++;
                                }
                                if (j - i >= 2) {
                                    const expandedLen =
                                        simItems
                                            .slice(i, j)
                                            .reduce((acc, x) => acc + emitMini(x, true).length, 0) +
                                        (j - i - 1);
                                    const cand: MNode =
                                        d0.w === 1
                                            ? {kind: 'rep', base: d0.base, n: totalReps}
                                            : {
                                                  kind: 'weight',
                                                  base: {kind: 'rep', base: d0.base, n: totalReps},
                                                  n: d0.w,
                                              };
                                    const afterStr = emitMini(cand, true);
                                    if (afterStr.length < expandedLen) {
                                        const from = itemSpans[i].from;
                                        const to = itemSpans[j - 1].to;
                                        const beforeStr = inner.slice(from - innerFrom, to - innerFrom);
                                        if (beforeStr !== afterStr) {
                                            out.push(makeMiniEdit('slowcat', from, to, beforeStr, afterStr));
                                        }
                                        i = j;
                                        continue;
                                    }
                                }
                            }
                        }

                        // C. Single bar simplified internally.
                        if (anyHit(itemHits[i])) {
                            const barAfter = emitMini(simItems[i], true);
                            const rawBar = itemSpans[i].text;
                            if (barAfter !== rawBar && compactLen(barAfter) <= compactLen(rawBar)) {
                                const rule = primaryRule(itemHits[i]);
                                const narrowed = narrowDiffSpan(itemSpans[i].from, rawBar, barAfter, rule);
                                out.push(
                                    makeMiniEdit(rule, narrowed.from, narrowed.to, narrowed.before, narrowed.after),
                                );
                            }
                        }
                        i++;
                    }
                    return;
                }
            }
        }
    }

    // 3. Fallback: whole-string simplification (narrowed if single-line).
    const res = simplifyMiniWithRule(inner, opts, numericCtx);
    if (res !== null) {
        if (!inner.includes('\n') && !res.after.includes('\n')) {
            const narrowed = narrowDiffSpan(trimFrom, trimmed, res.after, res.rule);
            out.push(makeMiniEdit(res.rule, narrowed.from, narrowed.to, narrowed.before, narrowed.after));
        } else {
            out.push(makeMiniEdit(res.rule, innerFrom, innerFrom + inner.length, inner, res.after));
        }
    }
}

const CANONICAL_CONTROLS: Record<string, string> = {
    lpf: 'lpf',
    cutoff: 'lpf',
    lp: 'lpf',
    hpf: 'hpf',
    hp: 'hpf',
    bpf: 'bpf',
    bp: 'bpf',
    gain: 'gain',
    pan: 'pan',
    room: 'room',
    roomsize: 'roomsize',
    size: 'roomsize',
    delay: 'delay',
    delaytime: 'delaytime',
    delayt: 'delaytime',
    delayfeedback: 'delayfeedback',
    delayfb: 'delayfeedback',
    resonance: 'resonance',
    lpq: 'resonance',
    s: 'sound',
    sound: 'sound',
    bank: 'bank',
    orbit: 'orbit',
};

function sameNode(a: SyntaxNode | null, b: SyntaxNode): boolean {
    return !!a && a.from === b.from && a.to === b.to && a.name === b.name;
}

function calleeInfo(call: SyntaxNode, code: string): {name: string | null; isTopLevel: boolean; dotFrom: number | null} {
    const head = call.firstChild;
    if (!head) return {name: null, isTopLevel: false, dotFrom: null};
    if (head.name === 'VariableName') {
        return {name: code.slice(head.from, head.to), isTopLevel: true, dotFrom: null};
    }
    if (head.name === 'MemberExpression') {
        const prop = head.lastChild;
        const recv = head.firstChild;
        if (prop?.name === 'PropertyName' && recv) {
            return {
                name: code.slice(prop.from, prop.to),
                isTopLevel: false,
                dotFrom: recv.to,
            };
        }
    }
    return {name: null, isTopLevel: false, dotFrom: null};
}

function argNodes(call: SyntaxNode): SyntaxNode[] {
    const list = call.getChild('ArgList');
    if (!list) return [];
    const args: SyntaxNode[] = [];
    for (let c = list.firstChild; c; c = c.nextSibling) {
        if (c.name === '(' || c.name === ')' || c.name === ',') continue;
        args.push(c);
    }
    return args;
}

function plainStringSpan(node: SyntaxNode, code: string): {innerFrom: number; innerTo: number; text: string} | null {
    if (node.name !== 'String') return null;
    if (node.to - node.from < 2) return null;
    const raw = code.slice(node.from, node.to);
    const q = raw[0];
    if ((q !== '"' && q !== "'") || raw[raw.length - 1] !== q) return null;
    const inner = raw.slice(1, -1);
    if (inner.includes('\\') || inner.includes('\n')) return null;
    return {innerFrom: node.from + 1, innerTo: node.to - 1, text: inner};
}

function isPlainScalarArgNode(node: SyntaxNode, code: string): boolean {
    if (node.name === 'Number') return true;
    if (node.name === 'UnaryExpression' && /^[+-]?\d+(?:\.\d+)?$/.test(code.slice(node.from, node.to).trim())) {
        return true;
    }
    const str = plainStringSpan(node, code);
    if (!str) return false;
    return !/[<>[\]{},|*!]/.test(str.text);
}

function chainRootedAt(rootCall: SyntaxNode, code: string): Array<{
    call: SyntaxNode;
    name: string;
    dotFrom: number;
    endTo: number;
    args: SyntaxNode[];
}> {
    const links: Array<{call: SyntaxNode; name: string; dotFrom: number; endTo: number; args: SyntaxNode[]}> = [];
    let cur = rootCall;
    for (;;) {
        const member = cur.parent;
        if (member?.name !== 'MemberExpression' || !sameNode(member.firstChild, cur)) break;
        const outer = member.parent;
        if (outer?.name !== 'CallExpression' || !sameNode(outer.firstChild, member)) break;
        const prop = member.lastChild;
        if (prop?.name !== 'PropertyName') break;
        links.push({
            call: outer,
            name: code.slice(prop.from, prop.to),
            dotFrom: cur.to,
            endTo: outer.to,
            args: argNodes(outer),
        });
        cur = outer;
    }
    return links;
}

function isChainRoot(node: SyntaxNode): boolean {
    if (node.name !== 'CallExpression') return false;
    const head = node.firstChild;
    if (!head) return false;
    if (head.name === 'VariableName') return true;
    if (head.name === 'MemberExpression') {
        // String receiver like `"<intro drop>".slow(4).pickRestart(...)` is also a chain root.
        return head.firstChild?.name !== 'CallExpression';
    }
    return false;
}

function tryCollapseCatCall(call: SyntaxNode, ident: string, code: string): SimplifyEdit | null {
    const args = argNodes(call);
    if (args.length < 2) return null;
    let ctor: string | null = null;
    const parts: string[] = [];

    for (const arg of args) {
        if (arg.name !== 'CallExpression') return null;
        const info = calleeInfo(arg, code);
        if (!info.isTopLevel || !info.name || !['s', 'sound', 'note', 'n'].includes(info.name)) {
            return null;
        }
        const canon = info.name === 'sound' ? 's' : info.name;
        if (ctor !== null && ctor !== canon) return null;
        ctor = canon;
        const subArgs = argNodes(arg);
        if (subArgs.length !== 1) return null;
        const lit = plainStringSpan(subArgs[0], code);
        if (!lit) return null;
        const body = lit.text.trim();
        if (!body || body.includes(',')) return null;
        if (splitWhitespaceTop(body).length > 1 && !isWrapped(body, '[', ']')) {
            parts.push(`[${body}]`);
        } else {
            parts.push(body);
        }
    }

    if (!ctor) return null;
    const isSlow = ident === 'slowcat' || ident === 'cat';
    const joined = parts.join(' ');
    const after = isSlow ? `${ctor}("<${joined}>")` : `${ctor}("${joined}")`;
    return {
        rule: 'combinator',
        from: call.from,
        to: call.to,
        before: code.slice(call.from, call.to),
        after,
        summary: `${ident}(…) → ${after}`,
    };
}

function tryFactorStackBank(call: SyntaxNode, code: string): SimplifyEdit | null {
    const args = argNodes(call);
    if (args.length < 2) return null;

    let commonBank: string | null = null;
    const bankDrops: Array<{from: number; to: number}> = [];

    for (const arg of args) {
        if (arg.name !== 'CallExpression') return null;
        const info = calleeInfo(arg, code);
        if (info.isTopLevel || info.name !== 'bank' || info.dotFrom === null) return null;
        const bArgs = argNodes(arg);
        if (bArgs.length !== 1 || !isPlainScalarArgNode(bArgs[0], code)) return null;
        const bankArg = code.slice(bArgs[0].from, bArgs[0].to).trim();
        if (commonBank !== null && commonBank !== bankArg) return null;
        commonBank = bankArg;
        bankDrops.push({from: info.dotFrom, to: arg.to});
    }

    if (!commonBank) return null;
    bankDrops.sort((a, b) => a.from - b.from);
    let rebuilt = '';
    let pos = call.from;
    for (const d of bankDrops) {
        rebuilt += code.slice(pos, d.from);
        pos = d.to;
    }
    rebuilt += code.slice(pos, call.to);
    const after = `${rebuilt}.bank(${commonBank})`;
    return {
        rule: 'bank-factor',
        from: call.from,
        to: call.to,
        before: code.slice(call.from, call.to),
        after,
        summary: `Factor shared .bank(${commonBank}) onto stack(…)`,
    };
}

// ---------------------------------------------------------------------------
// Scale inference & degree conversion (`note("c4 d4 e4 ...")` → `note("0 1 2 ...").scale("C4:major")`)
// ---------------------------------------------------------------------------

interface ParsedPitch {
    midi: number;
    pc: number;
    acc: -1 | 0 | 1;
}

function parseWesternPitch(tok: string): ParsedPitch | null {
    if (tok.length < 2 || tok.length > 4) return null;
    const letter = tok[0].toUpperCase();
    let base: number;
    switch (letter) {
        case 'C':
            base = 0;
            break;
        case 'D':
            base = 2;
            break;
        case 'E':
            base = 4;
            break;
        case 'F':
            base = 5;
            break;
        case 'G':
            base = 7;
            break;
        case 'A':
            base = 9;
            break;
        case 'B':
            base = 11;
            break;
        default:
            return null;
    }
    let acc: -1 | 0 | 1 = 0;
    let octStr: string;
    if (tok[1] === '#') {
        acc = 1;
        octStr = tok.slice(2);
    } else if (tok[1] === 'b') {
        acc = -1;
        octStr = tok.slice(2);
    } else {
        octStr = tok.slice(1);
    }
    let oct: number;
    if (octStr === '-1') oct = -1;
    else if (octStr.length === 1 && octStr >= '0' && octStr <= '9') oct = Number(octStr);
    else return null;

    const midi = (oct + 1) * 12 + base + acc;
    if (midi < 0 || midi > 127) return null;
    const pc = ((midi % 12) + 12) % 12;
    return {midi, pc, acc};
}

interface ScaleCandidate {
    name: string;
    intervals: readonly number[];
    isMinorThird: boolean;
    isPentatonic: boolean;
    modeBonus: number;
}

const SCALE_CANDIDATES: readonly ScaleCandidate[] = [
    {name: 'major', intervals: [0, 2, 4, 5, 7, 9, 11], isMinorThird: false, isPentatonic: false, modeBonus: 14},
    {name: 'minor', intervals: [0, 2, 3, 5, 7, 8, 10], isMinorThird: true, isPentatonic: false, modeBonus: 13},
    {name: 'pentatonic', intervals: [0, 2, 4, 7, 9], isMinorThird: false, isPentatonic: true, modeBonus: 10},
    {name: 'minor:pentatonic', intervals: [0, 3, 5, 7, 10], isMinorThird: true, isPentatonic: true, modeBonus: 10},
    {name: 'dorian', intervals: [0, 2, 3, 5, 7, 9, 10], isMinorThird: true, isPentatonic: false, modeBonus: 5},
    {name: 'mixolydian', intervals: [0, 2, 4, 5, 7, 9, 10], isMinorThird: false, isPentatonic: false, modeBonus: 4.5},
    {name: 'phrygian', intervals: [0, 1, 3, 5, 7, 8, 10], isMinorThird: true, isPentatonic: false, modeBonus: 4.5},
    {name: 'lydian', intervals: [0, 2, 4, 6, 7, 9, 11], isMinorThird: false, isPentatonic: false, modeBonus: 4},
    {name: 'harmonic:minor', intervals: [0, 2, 3, 5, 7, 8, 11], isMinorThird: true, isPentatonic: false, modeBonus: 3.5},
    {name: 'melodic:minor', intervals: [0, 2, 3, 5, 7, 9, 11], isMinorThird: true, isPentatonic: false, modeBonus: 3},
    {name: 'blues', intervals: [0, 3, 5, 6, 7, 10], isMinorThird: true, isPentatonic: false, modeBonus: 3},
];

const SHARP_NAMES = ['C', 'C#', 'D', 'D#', 'E', 'F', 'F#', 'G', 'G#', 'A', 'A#', 'B'];
const FLAT_NAMES = ['C', 'Db', 'D', 'Eb', 'E', 'F', 'Gb', 'G', 'Ab', 'A', 'Bb', 'B'];

interface InferredScale {
    scaleSpec: string;
    rootMidi: number;
    intervals: readonly number[];
}

function divEuclid(a: number, b: number): number {
    return Math.floor(a / b);
}

function remEuclid(a: number, b: number): number {
    return ((a % b) + b) % b;
}

function popcount12(mask: number): number {
    let n = mask;
    let c = 0;
    while (n) {
        n &= n - 1;
        c++;
    }
    return c;
}

function inferBestScale(notes: ParsedPitch[]): InferredScale | null {
    if (notes.length < 4) return null;
    let mask = 0;
    const pcCounts = new Array<number>(12).fill(0);
    let flats = 0;
    let sharps = 0;
    let minMidi = Infinity;
    let lowestPc = notes[0].pc;

    for (const n of notes) {
        mask |= 1 << n.pc;
        pcCounts[n.pc]++;
        if (n.acc < 0) flats++;
        else if (n.acc > 0) sharps++;
        if (n.midi < minMidi) {
            minMidi = n.midi;
            lowestPc = n.pc;
        }
    }

    const distinctPcs = popcount12(mask);
    if (distinctPcs < 3) return null;

    const firstPc = notes[0].pc;
    const lastPc = notes[notes.length - 1].pc;
    const total = notes.length;

    let bestScore = -Infinity;
    let bestRootPc = -1;
    let bestCand: ScaleCandidate | null = null;

    for (let rootPc = 0; rootPc < 12; rootPc++) {
        for (const cand of SCALE_CANDIDATES) {
            let scaleMask = 0;
            for (const iv of cand.intervals) scaleMask |= 1 << ((rootPc + iv) % 12);
            if ((mask & scaleMask) !== mask) continue;
            if (cand.isPentatonic && distinctPcs < 4) continue;

            let score = cand.modeBonus;
            if (rootPc === firstPc) score += 40;
            if (rootPc === lastPc) score += 25;
            if (rootPc === lowestPc) score += 20;
            score += (pcCounts[rootPc] / total) * 30;
            if (mask & (1 << ((rootPc + 7) % 12))) score += 15;
            const thirdIv = cand.isMinorThird ? 3 : 4;
            if (mask & (1 << ((rootPc + thirdIv) % 12))) score += 10;
            if (distinctPcs === cand.intervals.length) score += 25;
            if (cand.isPentatonic && distinctPcs >= 4) score += 15;

            if (score > bestScore) {
                bestScore = score;
                bestRootPc = rootPc;
                bestCand = cand;
            }
        }
    }

    if (!bestCand || bestRootPc < 0) return null;

    // Choose the root octave that places as many notes as possible inside the home
    // octave `0..=len` while keeping every degree within `-7..=21`.
    const len = bestCand.intervals.length;
    let bestCost = Infinity;
    let rootOct = -1;
    let rootMidi = -1;
    for (let candOct = -1; candOct <= 9; candOct++) {
        const candRootMidi = (candOct + 1) * 12 + bestRootPc;
        let cost = 0;
        let ok = true;
        for (const n of notes) {
            const diff = n.midi - candRootMidi;
            const octOff = divEuclid(diff, 12);
            const semi = remEuclid(diff, 12);
            const idx = bestCand.intervals.indexOf(semi);
            if (idx < 0) {
                ok = false;
                break;
            }
            const deg = octOff * len + idx;
            if (deg < -7 || deg > 21) {
                ok = false;
                break;
            }
            if (deg === 0) cost -= 0.5;
            else if (deg < 0) cost += 2.0 + -deg * 0.5;
            else if (deg > len) cost += 1.0 + (deg - len) * 0.5;
        }
        if (ok && cost < bestCost) {
            bestCost = cost;
            rootOct = candOct;
            rootMidi = candRootMidi;
        }
    }
    if (!Number.isFinite(bestCost)) return null;

    const pcName = flats > sharps ? FLAT_NAMES[bestRootPc] : SHARP_NAMES[bestRootPc];
    return {
        scaleSpec: `${pcName}${rootOct}:${bestCand.name}`,
        rootMidi,
        intervals: bestCand.intervals,
    };
}

function tryScaleNoteBody(
    body: string,
    quote: string,
): {after: string; scaleSpec: string; noteCount: number} | null {
    const spans: Array<{start: number; end: number; pitch: ParsedPitch}> = [];
    const n = body.length;
    let i = 0;
    while (i < n) {
        const ch = body[i];
        if (/\s/.test(ch) || '[]<>{},|^'.includes(ch)) {
            i++;
            continue;
        }
        if (ch === '(') {
            i++;
            while (i < n && body[i] !== ')') i++;
            if (i < n) i++;
            continue;
        }
        if ('*!@/?%:'.includes(ch)) {
            i++;
            while (i < n && ((body[i] >= '0' && body[i] <= '9') || body[i] === '.')) i++;
            continue;
        }
        const start = i;
        while (i < n && !/\s/.test(body[i]) && !'[]<>{}(),|*!@/?%:^'.includes(body[i])) {
            i++;
        }
        const tok = body.slice(start, i);
        if (tok === '~' || tok === '-' || tok === '_' || tok === '.' || tok === '..') continue;
        const pitch = parseWesternPitch(tok);
        if (!pitch) return null;
        spans.push({start, end: i, pitch});
    }

    const inferred = inferBestScale(spans.map((s) => s.pitch));
    if (!inferred) return null;

    let rewritten = '';
    let pos = 0;
    const len = inferred.intervals.length;
    for (const sp of spans) {
        const diff = sp.pitch.midi - inferred.rootMidi;
        const deg = divEuclid(diff, 12) * len + inferred.intervals.indexOf(remEuclid(diff, 12));
        rewritten += body.slice(pos, sp.start) + String(deg);
        pos = sp.end;
    }
    rewritten += body.slice(pos);

    return {
        after: `note(${quote}${rewritten}${quote}).scale("${inferred.scaleSpec}")`,
        scaleSpec: inferred.scaleSpec,
        noteCount: spans.length,
    };
}

/**
 * If a scanned string is the sole argument of a `note(...)` call, return the
 * `[callStart, callEnd]` span covering `note(...)`, or null.
 */
function enclosingNoteCallSpan(code: string, lit: ScannedString): {from: number; to: number} | null {
    // Check preceding `note(`
    let p = lit.quoteStart;
    while (p > 0 && /\s/.test(code[p - 1])) p--;
    if (p === 0 || code[p - 1] !== '(') return null;
    p--;
    while (p > 0 && /\s/.test(code[p - 1])) p--;
    const identEnd = p;
    while (p > 0 && /[A-Za-z0-9_$]/.test(code[p - 1])) p--;
    if (code.slice(p, identEnd) !== 'note') return null;

    // Check closing `)` right after string literal
    let q = lit.quoteEnd;
    while (q < code.length && /\s/.test(code[q])) q++;
    if (q >= code.length || code[q] !== ')') return null;

    return {from: p, to: q + 1};
}

/**
 * Check if the method chain immediately following `callEnd` already calls
 * `.scale()`, `.voicing()`, or `.scaleTranspose()` / `.scaleTrans()` / `.strans()`.
 */
function chainHasScaleOrVoicing(code: string, callEnd: number): boolean {
    const blocked = new Set(['scale', 'voicing', 'scaleTranspose', 'scaleTrans', 'strans']);
    let pos = callEnd;
    const n = code.length;
    for (;;) {
        while (pos < n) {
            if (/\s/.test(code[pos])) {
                pos++;
            } else if (code[pos] === '/' && code[pos + 1] === '/') {
                pos += 2;
                while (pos < n && code[pos] !== '\n') pos++;
            } else if (code[pos] === '/' && code[pos + 1] === '*') {
                pos += 2;
                while (pos + 1 < n && !(code[pos] === '*' && code[pos + 1] === '/')) pos++;
                pos = Math.min(n, pos + 2);
            } else {
                break;
            }
        }
        if (pos >= n || code[pos] !== '.') break;
        pos++;
        while (pos < n && /\s/.test(code[pos])) pos++;
        const nameStart = pos;
        while (pos < n && /[A-Za-z0-9_$]/.test(code[pos])) pos++;
        if (pos === nameStart) break;
        const name = code.slice(nameStart, pos);
        while (pos < n && /\s/.test(code[pos])) pos++;
        if (pos >= n || code[pos] !== '(') break;
        if (blocked.has(name)) return true;
        // Skip balanced `(...)`
        let depth = 0;
        while (pos < n) {
            const c = code[pos];
            if (c === '"' || c === "'" || c === '`') {
                pos++;
                while (pos < n && code[pos] !== c) {
                    if (code[pos] === '\\') pos++;
                    pos++;
                }
            } else if (c === '(') {
                depth++;
            } else if (c === ')') {
                depth--;
                if (depth === 0) {
                    pos++;
                    break;
                }
            }
            pos++;
        }
    }
    return false;
}

/**
 * Find non-overlapping syntax simplifications in `code` under `opts`.
 * Accepts an existing Lezer `Tree` from CodeMirror to avoid reparsing.
 */
export function findSimplifications(
    code: string,
    opts: SimplifyOptions = DEFAULT_SIMPLIFY_OPTIONS,
    tree: Tree = parser.parse(code),
): SimplifyEdit[] {
    const found: SimplifyEdit[] = [];

    // 1. Mini-notation string literals (`"…"`, `'…'`, `` `…` ``, single- or multi-line),
    //    plus opt-in scale inference on `note("...")` calls.
    if (opts.repeats || opts.slowcat || opts.ranges || opts.euclid || opts.scales) {
        for (const lit of scanMiniStrings(code)) {
            if (isPickSelector(code, lit.quoteEnd) || isObjectKey(code, lit.quoteEnd)) continue;
            const callee = enclosingCallName(code, lit.quoteStart);
            if (callee && SKIP_MINI_CALLEES.has(callee)) continue;
            if (lit.text.includes('://')) continue;

            if (opts.scales && callee === 'note') {
                const callSpan = enclosingNoteCallSpan(code, lit);
                if (callSpan && !chainHasScaleOrVoicing(code, callSpan.to)) {
                    const scaled = tryScaleNoteBody(lit.text, code[lit.quoteStart]);
                    if (scaled) {
                        const before = code.slice(callSpan.from, callSpan.to);
                        const summary =
                            before.length <= 56 && scaled.after.length <= 64 && !before.includes('\n')
                                ? `${before} → ${scaled.after}`
                                : `Convert ${scaled.noteCount} notes to degrees in .scale("${scaled.scaleSpec}")`;
                        found.push({
                            rule: 'scale',
                            from: callSpan.from,
                            to: callSpan.to,
                            before,
                            after: scaled.after,
                            summary,
                        });
                    }
                }
            }

            if (opts.repeats || opts.slowcat || opts.ranges || opts.euclid) {
                const numericCtx = callee !== null && NUMERIC_CALLEES.has(callee);
                collectMiniEdits(lit.text, lit.innerFrom, opts, numericCtx, found);
            }
        }
    }

    // 2. JS method-chain & combinator simplifications via Lezer AST.
    if (opts.chains || opts.adsr) {
        const cursor = tree.cursor();
        do {
            if (cursor.name === 'CallExpression') {
                const call = cursor.node;
                const info = calleeInfo(call, code);

                if (info.isTopLevel && info.name && opts.chains) {
                    if (['fastcat', 'seq', 'sequence', 'slowcat', 'cat'].includes(info.name)) {
                        const collapsed = tryCollapseCatCall(call, info.name, code);
                        if (collapsed) found.push(collapsed);
                    } else if (info.name === 'stack') {
                        const outerLinks = chainRootedAt(call, code);
                        if (!outerLinks.some((l) => l.name === 'bank')) {
                            const factored = tryFactorStackBank(call, code);
                            if (factored) found.push(factored);
                        }
                    }
                }

                if (isChainRoot(call)) {
                    const links = chainRootedAt(call, code);
                    if (links.length > 0) {
                        analyzeChainLinks(links, code, opts, found);
                    }
                }
            }
        } while (cursor.next());
    }

    found.sort((a, b) => a.from - b.from || b.to - a.to);
    const deduped: SimplifyEdit[] = [];
    let endCursor = 0;
    for (const item of found) {
        if (item.from >= endCursor && item.after !== item.before) {
            endCursor = item.to;
            deduped.push(item);
        }
    }
    return deduped;
}

function analyzeChainLinks(
    links: Array<{call: SyntaxNode; name: string; dotFrom: number; endTo: number; args: SyntaxNode[]}>,
    code: string,
    opts: SimplifyOptions,
    out: SimplifyEdit[],
): void {
    if (opts.chains) {
        const hasDist = links.some((l) => l.name === 'dist' || l.name === 'distort');

        for (let idx = 0; idx < links.length; idx++) {
            const link = links[idx];
            if (link.args.length === 1) {
                const argText = code.slice(link.args[0].from, link.args[0].to).trim();
                const num = /^-?\d+(?:\.\d+)?$/.test(argText) ? Number(argText) : null;

                // 1. Identity no-op calls.
                const isIdentity =
                    ((link.name === 'fast' || link.name === 'slow') && num === 1) ||
                    (['early', 'late', 'add', 'sub', 'transpose', 'trans'].includes(link.name) && num === 0);
                if (isIdentity) {
                    out.push({
                        rule: 'identity-call',
                        from: link.dotFrom,
                        to: link.endTo,
                        before: code.slice(link.dotFrom, link.endTo),
                        after: '',
                        summary: `Remove no-op .${link.name}(${argText})`,
                    });
                    continue;
                }

                // 2. Dead `.shape(...)` when `.dist(...)` is present on the same chain.
                if (hasDist && link.name === 'shape') {
                    out.push({
                        rule: 'dead-control',
                        from: link.dotFrom,
                        to: link.endTo,
                        before: code.slice(link.dotFrom, link.endTo),
                        after: '',
                        summary: 'Remove ignored .shape(…) (overridden by .dist)',
                    });
                    continue;
                }

                // 3. Duplicate scalar control overridden later in the same chain.
                const canon = CANONICAL_CONTROLS[link.name];
                if (canon && isPlainScalarArgNode(link.args[0], code)) {
                    const overriddenLater = links.slice(idx + 1).some(
                        (later) =>
                            CANONICAL_CONTROLS[later.name] === canon &&
                            later.args.length === 1 &&
                            isPlainScalarArgNode(later.args[0], code),
                    );
                    if (overriddenLater) {
                        out.push({
                            rule: 'duplicate-control',
                            from: link.dotFrom,
                            to: link.endTo,
                            before: code.slice(link.dotFrom, link.endTo),
                            after: '',
                            summary: `Remove overridden .${link.name}(${argText})`,
                        });
                    }
                }
            }
        }
    }

    // 4. Optional contiguous `.attack(a).decay(d).sustain(s).release(r)` -> `.adsr("a:d:s:r")`.
    if (opts.adsr && links.length >= 4) {
        for (let i = 0; i <= links.length - 4; i++) {
            const w0 = links[i];
            const w1 = links[i + 1];
            const w2 = links[i + 2];
            const w3 = links[i + 3];
            if (
                (w0.name === 'attack' || w0.name === 'att') &&
                (w1.name === 'decay' || w1.name === 'dec') &&
                (w2.name === 'sustain' || w2.name === 'sus') &&
                (w3.name === 'release' || w3.name === 'rel') &&
                [w0, w1, w2, w3].every(
                    (w) => w.args.length === 1 && /^\d+(?:\.\d+)?$/.test(code.slice(w.args[0].from, w.args[0].to).trim()),
                )
            ) {
                const a = code.slice(w0.args[0].from, w0.args[0].to).trim();
                const d = code.slice(w1.args[0].from, w1.args[0].to).trim();
                const s = code.slice(w2.args[0].from, w2.args[0].to).trim();
                const r = code.slice(w3.args[0].from, w3.args[0].to).trim();
                const after = `.adsr("${a}:${d}:${s}:${r}")`;
                out.push({
                    rule: 'adsr',
                    from: w0.dotFrom,
                    to: w3.endTo,
                    before: code.slice(w0.dotFrom, w3.endTo),
                    after,
                    summary: `Compact envelope to ${after}`,
                });
                break;
            }
        }
    }
}

/**
 * Apply all simplifications enabled in `opts` (up to 3 passes so nested
 * combinator→mini→repeat chains settle cleanly).
 */
export function applySimplifications(code: string, opts: SimplifyOptions = DEFAULT_SIMPLIFY_OPTIONS): {
    code: string;
    applied: number;
} {
    let current = code;
    let total = 0;
    for (let pass = 0; pass < 3; pass++) {
        const edits = findSimplifications(current, opts);
        if (edits.length === 0) break;
        let next = '';
        let pos = 0;
        for (const e of edits) {
            next += current.slice(pos, e.from) + e.after;
            pos = e.to;
        }
        next += current.slice(pos);
        if (next === current) break;
        total += edits.length;
        current = next;
    }
    return {code: current, applied: total};
}
