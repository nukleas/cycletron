/**
 * Static Strudel-rs dialect diagnostics and numeric parameter scrubbing.
 *
 * Inspects the JavaScript syntax tree (`@lezer/javascript`) so comments are
 * ignored automatically and character spans stay exact. Catches valid JS
 * constructs that silently misbehave or produce silence in `strudel-rs`
 * (see `docs/DIALECT.md`).
 */
import type {SyntaxNode, Tree} from '@lezer/common';
import {parser} from '@lezer/javascript';

export interface DialectRepair {
    label: string;
    from: number;
    to: number;
    insert: string;
}

export interface DialectWarning {
    code: 'pan-range' | 'scale-root' | 'vowel-letters' | 'unvoiced-chord' | 'angle-comma';
    from: number;
    to: number;
    message: string;
    repair?: DialectRepair;
}

const STRING_NODES = new Set(['String', 'TemplateString']);

const UNIT_CONTROLS = new Set([
    'gain', 'pan', 'room', 'size', 'delay', 'delayfeedback', 'delaytime',
    'chorus', 'phaser', 'shape', 'resonance', 'lpq', 'hpq', 'bpq',
    'attack', 'decay', 'sustain', 'release',
    'lpattack', 'lpdecay', 'lpsustain', 'lprelease',
    'fmattack', 'fmdecay', 'fmsustain', 'fmrelease',
    'degradeBy', 'sometimesBy', 'swingBy', 'scatter',
]);

const FREQ_CONTROLS = new Set(['lpf', 'hpf', 'bpf']);
const TEMPO_CONTROLS = new Set(['setbpm', 'setcpm', 'cpm']);

const MINI_STRING_CALLEES = new Set([
    's', 'sound', 'note', 'n', 'chord', 'arp', 'struct', 'mask',
    'gain', 'pan', 'lpf', 'hpf', 'bpf', 'speed', 'vowel',
    'fast', 'slow', 'ply', 'early', 'late', 'room', 'delay',
]);

function sameNode(a: SyntaxNode | null, b: SyntaxNode): boolean {
    return !!a && a.from === b.from && a.to === b.to && a.name === b.name;
}

function calleeinfo(call: SyntaxNode, code: string): {name: string | null; isTopLevel: boolean} {
    const head = call.firstChild;
    if (!head) return {name: null, isTopLevel: false};
    if (head.name === 'VariableName') {
        return {name: code.slice(head.from, head.to), isTopLevel: true};
    }
    if (head.name === 'MemberExpression') {
        const prop = head.lastChild;
        if (prop?.name === 'PropertyName') {
            return {name: code.slice(prop.from, prop.to), isTopLevel: false};
        }
    }
    return {name: null, isTopLevel: false};
}

function chainCalls(call: SyntaxNode): SyntaxNode[] {
    const calls = [call];
    for (let c: SyntaxNode | null = call; c; ) {
        const member: SyntaxNode | null = c.firstChild;
        const receiver: SyntaxNode | null = member?.name === 'MemberExpression' ? member.firstChild : null;
        c = receiver?.name === 'CallExpression' ? receiver : null;
        if (c) calls.push(c);
    }
    for (let c = call; ; ) {
        const member = c.parent;
        if (member?.name !== 'MemberExpression' || !sameNode(member.firstChild, c)) break;
        const outer = member.parent;
        if (outer?.name !== 'CallExpression') break;
        calls.push(outer);
        c = outer;
    }
    return calls;
}

function argNodes(call: SyntaxNode): SyntaxNode[] {
    const list = call.getChild('ArgList');
    if (!list) return [];
    const args: SyntaxNode[] = [];
    for (let child = list.firstChild; child; child = child.nextSibling) {
        if (child.name === '(' || child.name === ')' || child.name === ',') continue;
        args.push(child);
    }
    return args;
}

function numericLiteral(node: SyntaxNode, code: string): number | null {
    if (node.name === 'Number') {
        const v = Number(code.slice(node.from, node.to));
        return Number.isFinite(v) ? v : null;
    }
    if (node.name === 'UnaryExpression') {
        const text = code.slice(node.from, node.to).replace(/\s+/g, '');
        if (/^[+-](\d+\.?\d*|\.\d+)$/.test(text)) {
            const v = Number(text);
            return Number.isFinite(v) ? v : null;
        }
    }
    return null;
}

function unquotedSpan(node: SyntaxNode, code: string): {from: number; to: number; text: string} | null {
    if (!STRING_NODES.has(node.name)) return null;
    if (node.name === 'TemplateString' && node.getChild('Interpolation')) return null;
    if (node.to - node.from < 2) return null;
    const q = code[node.from];
    if (code[node.to - 1] !== q) return null;
    return {
        from: node.from + 1,
        to: node.to - 1,
        text: code.slice(node.from + 1, node.to - 1),
    };
}

function clamp01(v: number): number {
    return Math.min(1, Math.max(0, v));
}

function formatNum(v: number): string {
    const clean = Number(v.toFixed(4));
    return Object.is(clean, -0) ? '0' : String(clean);
}

function checkPanCall(call: SyntaxNode, code: string, out: DialectWarning[]): void {
    const args = argNodes(call);
    if (args.length === 0) return;
    const first = args[0];

    const direct = numericLiteral(first, code);
    if (direct !== null) {
        if (direct < 0 || direct > 1) {
            const clamped = formatNum(clamp01(direct));
            const detail = direct < 0
                ? 'negative pan produces NaN in the panner and silences the event'
                : '0 = left, 0.5 = centre, 1 = right';
            out.push({
                code: 'pan-range',
                from: first.from,
                to: first.to,
                message: `Pan ${direct} is outside 0..1 (${detail}).`,
                repair: {
                    label: `Clamp pan to ${clamped}`,
                    from: first.from,
                    to: first.to,
                    insert: clamped,
                },
            });
        }
        return;
    }

    const str = unquotedSpan(first, code);
    if (str) {
        const tokenRe = /(^|[\s[\]<>~,])(-?(?:\d+\.?\d*|\.\d+))(?=[\s[\]<>~,*@/!?:]|$)/g;
        let m: RegExpExecArray | null;
        while ((m = tokenRe.exec(str.text)) !== null) {
            const val = Number(m[2]);
            if (Number.isFinite(val) && (val < 0 || val > 1)) {
                const tokStart = str.from + m.index + m[1].length;
                const tokEnd = tokStart + m[2].length;
                const clamped = formatNum(clamp01(val));
                out.push({
                    code: 'pan-range',
                    from: tokStart,
                    to: tokEnd,
                    message: `Pan ${val} is outside 0..1 — out-of-range pan silences events in strudel-rs.`,
                    repair: {
                        label: `Clamp pan to ${clamped}`,
                        from: tokStart,
                        to: tokEnd,
                        insert: clamped,
                    },
                });
                return;
            }
        }
        return;
    }

    // Walk nested calls inside `.pan(...)` for `.range(lo, hi)` bounds outside 0..1.
    const cursor = first.cursor();
    do {
        if (cursor.name === 'CallExpression') {
            const sub = cursor.node;
            if (calleeinfo(sub, code).name === 'range') {
                const rArgs = argNodes(sub);
                if (rArgs.length >= 2) {
                    const lo = numericLiteral(rArgs[0], code);
                    const hi = numericLiteral(rArgs[1], code);
                    if ((lo !== null && (lo < 0 || lo > 1)) || (hi !== null && (hi < 0 || hi > 1))) {
                        let repair: DialectRepair | undefined;
                        if (lo !== null && hi !== null) {
                            let cLo = clamp01(lo);
                            let cHi = clamp01(hi);
                            if (cLo === cHi) {
                                cLo = 0.2;
                                cHi = 0.8;
                            }
                            repair = {
                                label: `Use range(${formatNum(cLo)}, ${formatNum(cHi)})`,
                                from: rArgs[0].from,
                                to: rArgs[1].to,
                                insert: `${formatNum(cLo)}, ${formatNum(cHi)}`,
                            };
                        }
                        out.push({
                            code: 'pan-range',
                            from: rArgs[0].from,
                            to: rArgs[1].to,
                            message: 'Pan range is outside 0..1 — negative pan produces NaN and silences events. Try .pan(sine.range(0.2, 0.8)).',
                            repair,
                        });
                        return;
                    }
                }
            }
        }
    } while (cursor.next() && cursor.from < first.to);
}

function checkScaleCall(call: SyntaxNode, code: string, out: DialectWarning[]): void {
    const args = argNodes(call);
    if (args.length === 0) return;
    const str = unquotedSpan(args[0], code);
    if (!str) return;
    const trimmed = str.text.trim();
    if (!trimmed || trimmed.includes(':')) return;

    const canPrependRoot = !trimmed.includes('<') && !trimmed.includes('[');
    out.push({
        code: 'scale-root',
        from: args[0].from,
        to: args[0].to,
        message: '.scale() needs a root note prefix in strudel-rs (e.g. "C4:minor"); a bare mode name has no effect.',
        repair: canPrependRoot
            ? {
                label: `Use "C4:${trimmed}"`,
                from: str.from,
                to: str.to,
                insert: `C4:${trimmed}`,
            }
            : undefined,
    });
}

const VOWEL_MAP: Record<string, string> = {
    a: '0', A: '0',
    e: '1', E: '1',
    i: '2', I: '2',
    o: '3', O: '3',
    u: '4', U: '4',
};

function checkVowelCall(call: SyntaxNode, code: string, out: DialectWarning[]): void {
    const args = argNodes(call);
    if (args.length === 0) return;
    const str = unquotedSpan(args[0], code);
    if (!str) return;
    // Flag standalone vowel tokens when no multi-letter identifiers appear.
    if (/[a-zA-Z]{2,}/.test(str.text)) return;
    if (!/(^|[^a-zA-Z0-9_])[aeiouAEIOU](?=[^a-zA-Z0-9_]|$)/.test(str.text)) return;

    const converted = str.text.replace(
        /(^|[^a-zA-Z0-9_])([aeiouAEIOU])(?=[^a-zA-Z0-9_]|$)/g,
        (_, lead: string, v: string) => `${lead}${VOWEL_MAP[v] ?? v}`,
    );
    out.push({
        code: 'vowel-letters',
        from: args[0].from,
        to: args[0].to,
        message: 'vowel() takes numbers 0..4 in strudel-rs (0=a, 1=e, 2=i, 3=o, 4=u); vowel letters are ignored.',
        repair: {
            label: `Convert to "${converted}"`,
            from: str.from,
            to: str.to,
            insert: converted,
        },
    });
}

function assignedVarHasVoicing(outerCall: SyntaxNode, code: string): boolean {
    const parent = outerCall.parent;
    if (parent?.name === 'VariableDeclaration') {
        const def = parent.getChild('VariableDefinition');
        if (def) {
            const name = code.slice(def.from, def.to);
            if (name && new RegExp(`\\b${name}\\s*\\.\\s*voicing\\s*\\(`).test(code)) {
                return true;
            }
        }
    }
    return false;
}

function checkChordCall(call: SyntaxNode, code: string, out: DialectWarning[]): void {
    const chain = chainCalls(call);
    for (const c of chain) {
        if (calleeinfo(c, code).name === 'voicing') return;
    }
    const outermost = chain[chain.length - 1];
    if (assignedVarHasVoicing(outermost, code)) return;

    out.push({
        code: 'unvoiced-chord',
        from: call.from,
        to: call.to,
        message: 'chord() needs .voicing() in its chain to expand chord symbols into notes; without it the layer is silent.',
        repair: {
            label: 'Insert .voicing()',
            from: call.to,
            to: call.to,
            insert: '.voicing()',
        },
    });
}

/**
 * Find the first comma sitting directly inside `< ... >` (not nested inside
 * `[...]`, `{...}`, or Euclidean `(...)`).
 */
function findAngleCommaOffset(text: string): number | null {
    // Precheck that `<` and `>` both appear.
    if (!text.includes('<') || !text.includes('>') || !text.includes(',')) return null;

    let angle = 0;
    let square = 0;
    let curly = 0;
    let paren = 0;

    for (let i = 0; i < text.length; i++) {
        const ch = text[i];
        if (ch === '<') {
            // Only enter angle-group if a matching `>` exists later in the string.
            if (text.indexOf('>', i + 1) !== -1) angle++;
        } else if (ch === '>' && angle > 0) {
            angle--;
        } else if (ch === '[') {
            square++;
        } else if (ch === ']' && square > 0) {
            square--;
        } else if (ch === '{') {
            curly++;
        } else if (ch === '}' && curly > 0) {
            curly--;
        } else if (ch === '(') {
            paren++;
        } else if (ch === ')' && paren > 0) {
            paren--;
        } else if (ch === ',' && angle > 0 && square === 0 && curly === 0 && paren === 0) {
            return i;
        }
    }
    return null;
}

function checkAngleCommaInCall(call: SyntaxNode, callee: string, code: string, out: DialectWarning[]): void {
    if (!MINI_STRING_CALLEES.has(callee)) return;
    for (const arg of argNodes(call)) {
        const str = unquotedSpan(arg, code);
        if (!str) continue;
        const commaIdx = findAngleCommaOffset(str.text);
        if (commaIdx !== null) {
            out.push({
                code: 'angle-comma',
                from: arg.from,
                to: arg.to,
                message: 'Commas directly inside < > split into alternating slots instead of stacking in strudel-rs; wrap simultaneous notes in [ ] like "<[c3,e3,g3] [f3,a3,c4]>".',
            });
        }
    }
}

/**
 * Collect static Strudel-rs dialect warnings for `code`.
 * Accepts an existing Lezer `Tree` when called from CodeMirror so no second
 * parse is needed.
 */
export function lintDialect(code: string, tree: Tree = parser.parse(code)): DialectWarning[] {
    const warnings: DialectWarning[] = [];
    const cursor = tree.cursor();
    do {
        if (cursor.name === 'CallExpression') {
            const call = cursor.node;
            const {name, isTopLevel} = calleeinfo(call, code);
            if (name === 'pan') {
                checkPanCall(call, code, warnings);
            } else if (name === 'scale' && !isTopLevel) {
                checkScaleCall(call, code, warnings);
            } else if (name === 'vowel') {
                checkVowelCall(call, code, warnings);
            } else if (name === 'chord' && isTopLevel) {
                checkChordCall(call, code, warnings);
            }
            if (name) {
                checkAngleCommaInCall(call, name, code, warnings);
            }
        }
    } while (cursor.next());

    warnings.sort((a, b) => a.from - b.from || a.to - b.to);
    return warnings;
}

export interface NumberStepEdit {
    from: number;
    to: number;
    insert: string;
}

function enclosingCallee(node: SyntaxNode, code: string): string | null {
    for (let cur: SyntaxNode | null = node.parent; cur; cur = cur.parent) {
        if (cur.name === 'ArgList' && cur.parent?.name === 'CallExpression') {
            return calleeinfo(cur.parent, code).name;
        }
        if (cur.name === 'Statement' || cur.name === 'ArrowFunction') break;
    }
    return null;
}

function findNumberNodeAt(tree: Tree, code: string, pos: number): SyntaxNode | null {
    for (const side of [1, -1] as const) {
        for (let n: SyntaxNode | null = tree.resolveInner(pos, side); n; n = n.parent) {
            if (n.name === 'LineComment' || n.name === 'BlockComment' || STRING_NODES.has(n.name)) {
                break;
            }
            if (n.name === 'Number') {
                const parent = n.parent;
                if (
                    parent?.name === 'UnaryExpression' &&
                    /^[+-]/.test(code.slice(parent.from, parent.to).trim())
                ) {
                    return parent;
                }
                return n;
            }
            if (
                n.name === 'UnaryExpression' &&
                numericLiteral(n, code) !== null &&
                pos >= n.from &&
                pos <= n.to
            ) {
                return n;
            }
        }
    }
    return null;
}

/**
 * Step the numeric literal under `pos` up (`delta = 1`) or down (`delta = -1`)
 * using musical increments tailored to the enclosing Strudel control.
 * Returns `null` when `pos` is not on a code numeric literal.
 */
export function stepNumberAt(
    code: string,
    pos: number,
    delta: 1 | -1,
    fine = false,
    tree: Tree = parser.parse(code),
): NumberStepEdit | null {
    const target = findNumberNodeAt(tree, code, pos);
    if (!target) return null;
    const raw = code.slice(target.from, target.to);
    const val = numericLiteral(target, code);
    if (val === null) return null;

    const callee = enclosingCallee(target, code);
    let step: number;
    let min = -Infinity;
    let max = Infinity;

    if (callee && UNIT_CONTROLS.has(callee)) {
        step = fine ? 0.01 : 0.05;
        min = 0;
        if (callee === 'pan') max = 1;
    } else if (callee && FREQ_CONTROLS.has(callee)) {
        step = Math.abs(val) >= 1000 ? (fine ? 10 : 50) : (fine ? 1 : 10);
        min = 20;
    } else if (callee && TEMPO_CONTROLS.has(callee)) {
        step = fine ? 0.5 : 1;
        min = 1;
    } else if (raw.includes('.')) {
        const decimals = raw.split('.')[1]?.length ?? 1;
        if (Math.abs(val) <= 2) {
            step = fine ? 0.01 : (decimals >= 2 ? 0.05 : 0.1);
        } else {
            step = fine ? 0.1 : 0.5;
        }
    } else if (Math.abs(val) >= 100) {
        step = fine ? 1 : 10;
    } else {
        step = fine ? 0.1 : 1;
    }

    const next = Math.min(max, Math.max(min, val + delta * step));
    return {
        from: target.from,
        to: target.to,
        insert: formatNum(next),
    };
}
