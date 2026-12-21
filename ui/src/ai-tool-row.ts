/**
 * The minimal tool row in the AI chat: one collapsed `<details>` per tool
 * call — glyph, tool name, the outcome's one-line summary, a category chip on
 * failure, and the wall time — with the input JSON and the full result text
 * inside. Built here as pure DOM so the live stream (ai-bridge) and the
 * session replay (boot) render the exact same row.
 */

import type {ToolOutcome, ToolTrace} from './types/tauri-commands.js';

function makeSpan(className: string, text = '', hidden = false): HTMLSpanElement {
    const el = document.createElement('span');
    el.className = className;
    if (text) el.textContent = text;
    if (hidden) el.hidden = true;
    return el;
}

/** Open a pending row for a tool the model just called. */
export function createToolRow(id: string, name: string, input: unknown): HTMLDetailsElement {
    const row = document.createElement('details');
    row.className = 'ai-tool ai-tool-pending';
    row.dataset.toolId = id;

    const head = document.createElement('summary');
    head.append(
        makeSpan('ai-tool-glyph', '\u2026'),
        makeSpan('ai-tool-name', name),
        makeSpan('ai-tool-summary', 'running'),
        makeSpan('ai-tool-cat', '', true),
        makeSpan('ai-tool-ms'),
    );
    row.appendChild(head);

    const inputEl = document.createElement('pre');
    inputEl.className = 'ai-tool-input';
    inputEl.textContent = formatInput(input);
    row.appendChild(inputEl);
    return row;
}

/** Close a row with its outcome. */
export function completeToolRow(row: HTMLDetailsElement, outcome: ToolOutcome, durationMs: number): void {
    row.classList.remove('ai-tool-pending');
    row.classList.add(outcome.ok ? 'ai-tool-ok' : 'ai-tool-err');
    const q = (sel: string) => row.querySelector(sel) as HTMLElement;
    q('.ai-tool-glyph').textContent = outcome.ok ? '\u2713' : '\u2717';
    q('.ai-tool-summary').textContent = outcome.summary || (outcome.ok ? 'ok' : 'failed');
    const cat = q('.ai-tool-cat');
    if (!outcome.ok && outcome.category) {
        cat.textContent = outcome.category;
        cat.hidden = false;
    }
    q('.ai-tool-ms').textContent = formatMs(durationMs);

    if (outcome.text) {
        const text = document.createElement('pre');
        text.className = 'ai-tool-text';
        text.textContent = outcome.text;
        row.appendChild(text);
    }
}

/** Close a row whose result never arrived: the turn ended under it. */
export function failToolRow(row: HTMLDetailsElement, reason: string): void {
    row.classList.remove('ai-tool-pending');
    row.classList.add('ai-tool-err');
    (row.querySelector('.ai-tool-glyph') as HTMLElement).textContent = '\u2717';
    (row.querySelector('.ai-tool-summary') as HTMLElement).textContent = reason;
}

/** A finished row from a persisted trace (session restore). */
export function toolRowFromTrace(t: ToolTrace): HTMLDetailsElement {
    const row = createToolRow(t.id, t.name, t.input);
    completeToolRow(row, t.outcome, t.duration_ms);
    return row;
}

/**
 * Find the `<details class="ai-tool">` matching `id` without interpolating `id`
 * into a CSS selector. Prefers unfinished (`ai-tool-pending`) rows if duplicate
 * tool-call IDs occur within the same assistant turn.
 */
export function findMatchingToolRow(
    container: {querySelectorAll<T extends Element>(selector: string): Iterable<T>} | null | undefined,
    id: string,
): HTMLDetailsElement | null {
    if (!container) return null;
    let fallback: HTMLDetailsElement | null = null;
    for (const row of container.querySelectorAll<HTMLDetailsElement>('.ai-tool')) {
        if (row.dataset.toolId !== id) continue;
        if (row.classList.contains('ai-tool-pending')) return row;
        fallback ??= row;
    }
    return fallback;
}

function formatInput(input: unknown): string {
    try {
        const s = JSON.stringify(input, null, 1) ?? '{}';
        return s.length > 2000 ? s.slice(0, 2000) + '\u2026' : s;
    } catch {
        return String(input);
    }
}

function formatMs(ms: number): string {
    if (!Number.isFinite(ms)) return '';
    return ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${Math.round(ms)} ms`;
}
