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
    | {kind: 'rest'}
    | {kind: 'elongate'}
    | {kind: 'raw'; text: string}
    | {kind: 'group'; inner: MNode}
    | {kind: 'alt'; items: MNode[]}
    | {kind: 'seq'; items: MNode[]}
    | {kind: 'stack'; items: MNode[]}
    | {kind: 'weight'; base: MNode; n: number}
    | {kind: 'rep'; base: MNode; n: number}
    | {kind: 'fast'; base: MNode; n: string};

const FORBIDDEN_ATOM_CHARS = /[[\]<>{},|*!@/?()]/;
const BAILOUT_MINI_CHARS = /[{}|?%^]/;

function isPlainAtom(s: string): boolean {
    return s.length > 0 && s !== '~' && s !== '-' && s !== '_' && !FORBIDDEN_ATOM_CHARS.test(s);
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

function splitTop(s: string, sep: string): string[] {
    const out: string[] = [];
    let depth = 0;
    let start = 0;
    for (let i = 0; i < s.length; i++) {
        const ch = s[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') depth++;
        else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') depth--;
        else if (ch === sep && depth === 0) {
            out.push(s.slice(start, i).trim());
            start = i + 1;
        }
    }
    out.push(s.slice(start).trim());
    return out;
}

function splitWhitespaceTop(s: string): string[] {
    const out: string[] = [];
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
                out.push(s.slice(tokStart, i));
                tokStart = -1;
            }
        } else if (tokStart < 0) {
            tokStart = i;
        }
    }
    if (tokStart >= 0) out.push(s.slice(tokStart));
    return out;
}

function splitSuffixModifier(t: string): {base: string; op: '!' | '@' | '*'; tail: string} | null {
    let depth = 0;
    let splitIdx = -1;
    let splitOp: '!' | '@' | '*' | null = null;
    for (let i = 0; i < t.length; i++) {
        const ch = t[i];
        if (ch === '[' || ch === '<' || ch === '{' || ch === '(') depth++;
        else if (ch === ']' || ch === '>' || ch === '}' || ch === ')') depth--;
        else if ((ch === '!' || ch === '@' || ch === '*') && depth === 0 && i > 0) {
            splitIdx = i;
            splitOp = ch;
        }
    }
    if (splitIdx < 0 || !splitOp) return null;
    const tail = t.slice(splitIdx + 1);
    if (!tail || /[[\]<>()!@*/]/.test(tail)) return null;
    return {base: t.slice(0, splitIdx), op: splitOp, tail};
}

function parseMini(src: string): MNode {
    const s = src.trim();
    if (!s || BAILOUT_MINI_CHARS.test(s)) return {kind: 'raw', text: src};
    const commaParts = splitTop(s, ',');
    if (commaParts.length > 1) {
        return {kind: 'stack', items: commaParts.map(parseMini)};
    }
    const slots = splitWhitespaceTop(s);
    if (slots.length === 0) return {kind: 'raw', text: src};
    if (slots.length === 1) return parseSlot(slots[0]);
    if (slots.includes('..') || slots.includes('.')) return {kind: 'raw', text: s};
    return {kind: 'seq', items: slots.map(parseSlot)};
}

function parseSlot(tok: string): MNode {
    const t = tok.trim();
    if (t === '~' || t === '-') return {kind: 'rest'};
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
        } else if (mod.op === '*' && /^\d+(?:\.\d+)?$/.test(mod.tail)) {
            return {kind: 'fast', base: parseSlot(mod.base), n: mod.tail};
        }
        return {kind: 'raw', text: t};
    }

    if (isWrapped(t, '[', ']')) {
        return {kind: 'group', inner: parseMini(t.slice(1, -1))};
    }
    if (isWrapped(t, '<', '>')) {
        const inner = t.slice(1, -1);
        if (splitTop(inner, ',').length > 1) return {kind: 'raw', text: t};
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
            return '~';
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
            const body = node.items.map((x) => emitMini(x, false)).join(', ');
            return asSlot ? `[${body}]` : body;
        }
        case 'weight':
            return `${emitMini(node.base, true)}@${node.n}`;
        case 'rep':
            return `${emitMini(node.base, true)}!${node.n}`;
        case 'fast':
            return `${emitMini(node.base, true)}*${node.n}`;
    }
}

function nodesEqual(a: MNode, b: MNode): boolean {
    return emitMini(a, true) === emitMini(b, true) && a.kind === b.kind;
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

function unwrapForContext(node: MNode, inSlot: boolean): MNode {
    return node.kind === 'group' && !inSlot ? node.inner : node;
}

function simplifyAltItem(node: MNode, opts: SimplifyOptions, numericCtx: boolean): MNode {
    if (node.kind === 'group') {
        const simplified = simplifyNode(node.inner, opts, numericCtx, true);
        if (
            opts.repeats &&
            (simplified.kind === 'atom' ||
                simplified.kind === 'rest' ||
                simplified.kind === 'alt' ||
                simplified.kind === 'fast' ||
                simplified.kind === 'group')
        ) {
            return simplified;
        }
        return {kind: 'group', inner: simplified};
    }
    return simplifyNode(node, opts, numericCtx, true);
}

function simplifyNode(node: MNode, opts: SimplifyOptions, numericCtx: boolean, inSlot: boolean): MNode {
    switch (node.kind) {
        case 'stack':
            return {kind: 'stack', items: node.items.map((x) => simplifyNode(x, opts, numericCtx, false))};
        case 'weight': {
            const base = simplifyNode(node.base, opts, numericCtx, true);
            return opts.repeats && node.n === 1 ? base : {kind: 'weight', base, n: node.n};
        }
        case 'rep': {
            const base = simplifyNode(node.base, opts, numericCtx, true);
            return opts.repeats && node.n === 1 ? base : {kind: 'rep', base, n: node.n};
        }
        case 'fast': {
            const base = simplifyNode(node.base, opts, numericCtx, true);
            return opts.repeats && node.n === '1' ? base : {kind: 'fast', base, n: node.n};
        }
        case 'group': {
            const inner = simplifyNode(node.inner, opts, numericCtx, false);
            if (
                opts.repeats &&
                (inner.kind === 'group' ||
                    inner.kind === 'atom' ||
                    inner.kind === 'rest' ||
                    inner.kind === 'alt' ||
                    inner.kind === 'fast')
            ) {
                return inner;
            }
            if (!inSlot && opts.repeats && (inner.kind === 'seq' || inner.kind === 'stack')) {
                return inner;
            }
            return {kind: 'group', inner};
        }
        case 'alt': {
            let items = node.items.map((x) => simplifyAltItem(x, opts, numericCtx));
            if (items.length === 0) return {kind: 'alt', items};
            if (opts.repeats && items.length === 1) {
                return unwrapForContext(items[0], inSlot);
            }
            if (opts.slowcat) {
                const p = exactPeriod(items);
                items = items.slice(0, p);
                if (items.length === 1) {
                    return unwrapForContext(items[0], inSlot);
                }
                const rle: MNode[] = [];
                let i = 0;
                while (i < items.length) {
                    let j = i + 1;
                    while (j < items.length && nodesEqual(items[j], items[i])) j++;
                    const count = j - i;
                    if (count >= 2 && items[i].kind !== 'rep' && items[i].kind !== 'weight') {
                        const singleStr = emitMini(items[i], true);
                        const expandedLen = singleStr.length * count + (count - 1);
                        const repNode: MNode = {kind: 'rep', base: items[i], n: count};
                        if (emitMini(repNode, true).length < expandedLen) {
                            rle.push(repNode);
                            i = j;
                            continue;
                        }
                    }
                    for (let k = i; k < j; k++) rle.push(items[k]);
                    i = j;
                }
                items = rle;
            }
            return {kind: 'alt', items};
        }
        case 'seq':
            return simplifySeq(node.items, opts, numericCtx, inSlot);
        default:
            return node;
    }
}

function simplifySeq(rawItems: MNode[], opts: SimplifyOptions, numericCtx: boolean, inSlot: boolean): MNode {
    let items = rawItems.map((x) => simplifyAltItem(x, opts, numericCtx));

    // 1. Fold `x _ _` (>= 2 underscores) -> `x@3`.
    if (opts.repeats && items.some((x) => x.kind === 'elongate')) {
        const folded: MNode[] = [];
        let i = 0;
        while (i < items.length) {
            if (items[i].kind !== 'elongate') {
                let j = i + 1;
                while (j < items.length && items[j].kind === 'elongate') j++;
                const underscores = j - (i + 1);
                if (underscores >= 2) {
                    const cur = items[i];
                    const base = cur.kind === 'weight' ? cur.base : cur;
                    const baseW = cur.kind === 'weight' ? cur.n : 1;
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

    // 2. Contiguous integer range: `0 1 2 3 4 5 6 7` -> `0 .. 7` in numeric contexts.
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
                const rangeNode: MNode = {kind: 'raw', text: `${nums[0]} .. ${nums[nums.length - 1]}`};
                return inSlot ? {kind: 'group', inner: rangeNode} : rangeNode;
            }
        }
    }

    // 3. Euclidean rhythm folding (opt-in): single atom + rests over 5..=16 steps.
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
                const text = m.rot === 0 ? `${atom}(${m.pulses},${m.steps})` : `${atom}(${m.pulses},${m.steps},${m.rot})`;
                return {kind: 'raw', text};
            }
        }
    }

    // 4. Whole-sequence uniform repeat: `bd bd bd bd` -> `bd*4` (`~ ~ ~ ~` -> `~`).
    if (opts.repeats && items.length >= 2 && items.every((x) => nodesEqual(x, items[0]))) {
        if (items[0].kind === 'rest') return {kind: 'rest'};
        if (items[0].kind === 'atom') return {kind: 'fast', base: items[0], n: String(items.length)};
    }

    // 5. Consecutive slot runs (>= 3 identical items): `c4 c4 c4 g4` -> `c4!3 g4`.
    if (opts.repeats && items.length >= 3) {
        const out: MNode[] = [];
        let i = 0;
        while (i < items.length) {
            let j = i + 1;
            while (j < items.length && nodesEqual(items[j], items[i])) j++;
            const run = j - i;
            const kind = items[i].kind;
            if (run >= 3 && kind !== 'elongate' && kind !== 'rep' && kind !== 'weight' && kind !== 'raw') {
                out.push({kind: 'rep', base: items[i], n: run});
            } else {
                for (let k = i; k < j; k++) out.push(items[k]);
            }
            i = j;
        }
        items = out;
    }

    if (items.length === 1) return items[0];
    return inSlot ? {kind: 'group', inner: {kind: 'seq', items}} : {kind: 'seq', items};
}

export function simplifyMini(src: string, opts: SimplifyOptions, numericCtx = false): string | null {
    if (!opts.repeats && !opts.slowcat && !opts.ranges && !opts.euclid) return null;
    const parsed = parseMini(src);
    if (parsed.kind === 'raw') return null;
    const simplified = simplifyNode(parsed, opts, numericCtx, false);
    const out = emitMini(simplified, false);
    return out !== src.trim() && out.length <= src.trim().length ? out : null;
}

// ---------------------------------------------------------------------------
// Lezer AST pass for Strudel JS expressions, method chains, and mini strings
// ---------------------------------------------------------------------------

const NUMERIC_CALLEES = new Set(['n', 'arp', 'struct', 'mask']);
const SKIP_MINI_CALLEES = new Set(['bank', 'scale', 'adsr', 'orbit', 'ir']);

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

function isPickRestartReceiver(strNode: SyntaxNode, code: string): boolean {
    let cur: SyntaxNode | null = strNode;
    while (cur?.parent?.name === 'MemberExpression' && sameNode(cur.parent.firstChild, cur)) {
        const prop = cur.parent.lastChild;
        if (prop?.name === 'PropertyName' && code.slice(prop.from, prop.to) === 'pickRestart') {
            return true;
        }
        const outer: SyntaxNode | null = cur.parent.parent;
        if (outer?.name !== 'CallExpression') break;
        cur = outer;
    }
    return false;
}

function classifyMiniRule(before: string, after: string, opts: SimplifyOptions): SimplifyRuleId {
    if (opts.euclid && after.includes('(') && !before.includes('(')) return 'euclid';
    if (opts.ranges && after.includes(' .. ') && !before.includes(' .. ')) return 'range';
    if (opts.slowcat && before.includes('<')) return 'slowcat';
    return 'repeats';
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
    const cursor = tree.cursor();

    do {
        if (cursor.name === 'String') {
            const node = cursor.node;
            if (isPickRestartReceiver(node, code)) continue;
            const str = plainStringSpan(node, code);
            if (!str) continue;

            // Check enclosing call if this string is an argument.
            let callee: string | null = null;
            if (node.parent?.name === 'ArgList' && node.parent.parent?.name === 'CallExpression') {
                callee = calleeInfo(node.parent.parent, code).name;
            } else if (node.parent?.name === 'MemberExpression') {
                // Standalone string receiver (not pickRestart), e.g. `"bd bd bd bd".gain(0.5)`.
                callee = 's';
            }
            if (!callee || SKIP_MINI_CALLEES.has(callee)) continue;

            const numericCtx = NUMERIC_CALLEES.has(callee);
            const next = simplifyMini(str.text, opts, numericCtx);
            if (next !== null) {
                found.push({
                    rule: classifyMiniRule(str.text, next, opts),
                    from: str.innerFrom,
                    to: str.innerTo,
                    before: str.text,
                    after: next,
                    summary: `"${str.text}" → "${next}"`,
                });
            }
        } else if (cursor.name === 'CallExpression') {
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

            if ((opts.chains || opts.adsr) && isChainRoot(call)) {
                const links = chainRootedAt(call, code);
                if (links.length > 0) {
                    analyzeChainLinks(links, code, opts, found);
                }
            }
        }
    } while (cursor.next());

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
