/**
 * AI Bridge — connects the Tauri backend (Claude API, corpus) to the WASM REPL.
 *
 * When the AI generates a pattern, this module:
 * 1. Primes the existing audio lifecycle during the user's chat submit gesture
 * 2. Reuses the REPL's own code-replacement + evaluate path for playback
 *
 * The WASM REPL handles all audio — the Tauri backend never touches audio.
 */

import {notify} from './notifications.js';
import {addTask, removeTask} from './dock-badge.js';
import {renderMarkdownToHtml, enhanceCodeBlocks} from './markdown.js';
import {openExternal} from './external-link.js';
import {aiConsent} from './ai-consent.js';
import {emit, invoke, isTauri, listen} from './tauri.js';
import {createToolRow, completeToolRow, failToolRow} from './ai-tool-row.js';
import type {AgentEvent, SendReply, UserSettings} from './types/tauri-commands.js';


// The chat UI + agent-event stream are wired at most once, and only after the
// user consents. Toggling AI back off later leaves the (harmless, Rust-gated)
// listeners in place and simply hides the chat behind the Enable CTA.
let chatWired = false;

/** Toggle the AI panel — the one implementation behind the arrow button,
 *  View menu, and command palette. */
export function toggleAiPanel(): void {
    document.getElementById('aiPanel')?.classList.toggle('collapsed');
}

/** Chat-UI reset hook, assigned once the chat is wired (its DOM helpers are
 *  closure-scoped inside the init). No-op before consent — there's no chat. */
let resetChatUi: (() => void) | null = null;
/** Posts a line into the transcript as a system message; same lifetime as `resetChatUi`. */
let chatNotice: ((text: string) => void) | null = null;

/**
 * Clear the AI conversation: backend history and the chat transcript. The
 * open file and the editor are untouched — this forgets what the agent was
 * told, not what the user is working on. Single implementation behind the
 * chat "New" button, Edit menu, and palette.
 */
export async function clearSession(): Promise<void> {
    try {
        await invoke('clear_session');
    } catch (e) {
        // The backend refuses while a reply is in flight; the transcript stays.
        chatNotice?.(`Not cleared: ${e}`);
        return;
    }
    resetChatUi?.();
}

// --- Main Init ---

async function initAiBridge() {
    const panel = document.getElementById('aiPanel');
    // Start collapsed on every launch — the AI panel is opt-in surface, opened
    // via the arrow, the View menu (Cmd+Shift+A), or the Command Palette.
    panel?.classList.add('collapsed');
    // Collapsing is a pure layout control — wire it up front so it works whether
    // or not AI is enabled (the chat itself stays consent-gated).
    wirePanelToggle();
    if (!isTauri) {
        console.log('[ai-bridge] Not running in Tauri — AI features disabled');
        return;
    }
    aiConsent.init();
    document.getElementById('aiEnable')?.addEventListener('click', () => aiConsent.open());
    document.addEventListener('ai-consent:changed', () => void applyConsent());
    await applyConsent();
}

/** Read consent and reflect it: show the Enable CTA, or wire the chat once. */
async function applyConsent() {
    const panel = document.getElementById('aiPanel');
    if (!panel) return;
    let consent = false;
    try {
        const s = await invoke<UserSettings>('get_user_settings');
        consent = !!s.ai_consent;
    } catch {
        /* default off */
    }
    panel.classList.toggle('ai-off', !consent);
    if (consent && !chatWired) {
        chatWired = true;
        await wireAiChat();
    }
}

/** Wire the collapse/expand arrow. Independent of AI consent: hiding the panel
 *  must work even when AI is off. Re-open a collapsed panel via the View menu
 *  (Cmd+Shift+A) or the Command Palette ("Toggle AI Panel"). */
function wirePanelToggle(): void {
    const panel = document.getElementById('aiPanel');
    const toggleBtn = document.getElementById('aiToggle');
    if (!panel || !toggleBtn) return;
    // A collapsed panel is `display:none`, so the arrow is only ever visible
    // while expanded (where it means "collapse") — no glyph swap needed.
    toggleBtn.addEventListener('click', () => toggleAiPanel());
}

/** Wire the chat form, quick prompts, and agent-event stream. Runs once. */
async function wireAiChat() {
    if (!isTauri) return;

    const messagesEl = document.getElementById('aiMessages')!;
    const form = document.getElementById('aiForm') as HTMLFormElement;
    const input = document.getElementById('aiInput') as HTMLInputElement;
    const submitBtn = form.querySelector('button')!;
    const clearBtn = document.getElementById('aiClear')!;
    const quickPromptsEl = document.getElementById('aiQuickPrompts')!;

    // The assistant turn being streamed: its tool rows (in call order) sit
    // above the prose body, so re-rendering the markdown never wipes them.
    let streamingEl: HTMLDivElement | null = null;
    let streamingBody: HTMLDivElement | null = null;
    let streamingTools: HTMLDivElement | null = null;
    let streamingText = '';
    let isProcessing = false;

    // --- Helpers ---

    function addMessage(role: 'user' | 'assistant' | 'system', content: string): HTMLDivElement {
        const div = document.createElement('div');
        div.className = `ai-msg ai-msg-${role}`;

        if (role === 'assistant') {
            div.innerHTML = renderMarkdownToHtml(content);
            enhanceCodeBlocks(div);
        } else {
            div.textContent = content;
        }

        messagesEl.appendChild(div);
        messagesEl.scrollTop = messagesEl.scrollHeight;
        return div;
    }

    function getApp(): any {
        return window.strudelApp;
    }

    function setProcessing(busy: boolean) {
        isProcessing = busy;
        input.disabled = busy;
        submitBtn.disabled = false;
        submitBtn.classList.toggle('is-stop', busy);
        // Clearing mid-request would drop the reply into a cleared session.
        (clearBtn as HTMLButtonElement).disabled = busy;
        if (busy) {
            submitBtn.type = 'button';
            submitBtn.textContent = 'Stop';
            submitBtn.setAttribute('aria-label', 'Stop AI response');
            input.placeholder = 'Thinking...';
        } else {
            submitBtn.type = 'submit';
            submitBtn.textContent = 'Send';
            submitBtn.removeAttribute('aria-label');
            input.placeholder = 'Describe the music you want...';
        }
    }

    async function requestCancel() {
        if (!isProcessing) return;
        submitBtn.disabled = true;
        submitBtn.textContent = 'Stopping…';
        try {
            await invoke<boolean>('cancel_message');
        } catch (e) {
            console.warn('[ai-bridge] cancel_message failed:', e);
        }
    }

    // --- Submit message (shared by form + quick prompts) ---

    async function submitMessage(text: string) {
        if (!text || isProcessing) return;

        addMessage('user', text);
        input.value = '';
        setProcessing(true);

        streamingText = '';
        streamingEl = addMessage('assistant', '');
        streamingEl.innerHTML = '';
        streamingTools = document.createElement('div');
        streamingTools.className = 'ai-tools';
        streamingTools.hidden = true;
        streamingBody = document.createElement('div');
        streamingBody.className = 'ai-msg-body';
        streamingBody.innerHTML = '<span class="ai-loading">Thinking</span>';
        streamingEl.append(streamingTools, streamingBody);

        try {
            const app = getApp();
            if (app && !app.isInitialized && typeof app.ensureAudioInitialized === 'function') {
                try { await app.ensureAudioInitialized(); } catch { /* ok */ }
            }

            const editorCode = app?.editor?.getCode?.() ?? '';
            const startedAt = performance.now();
            addTask('ai-response');
            const reply: SendReply = await invoke('send_message', {
                message: text,
                editorCode: editorCode || null,
            });
            removeTask('ai-response');
            const response = reply.text || streamingText;
            if (streamingEl && streamingBody) {
                streamingBody.innerHTML = renderMarkdownToHtml(response);
                enhanceCodeBlocks(streamingBody);
                if (reply.notice) {
                    // The turn ended under any tool still waiting for its result.
                    streamingTools
                        ?.querySelectorAll<HTMLDetailsElement>('.ai-tool-pending')
                        .forEach((row) => failToolRow(row, 'interrupted'));
                    // Nothing arrived at all: the notice is the whole reply.
                    if (!response && streamingTools?.hidden) streamingEl.remove();
                    addMessage('system', reply.notice);
                }
            }
            // If the AI took more than ~6s and the user has switched away,
            // ping them with a system notification so they don't miss it.
            const elapsedMs = performance.now() - startedAt;
            if (elapsedMs > 6000 && !document.hasFocus()) {
                const preview = (reply.notice ?? response).replace(/\s+/g, ' ').slice(0, 120);
                void notify('AI response ready', preview || 'Open Cycletron to see the result.');
            }
        } catch (err: any) {
            removeTask('ai-response');
            if (streamingEl && streamingBody) {
                streamingBody.textContent = `Error: ${err}`;
                streamingEl.classList.add('ai-msg-error');
            }
        } finally {
            streamingEl = null;
            streamingBody = null;
            streamingTools = null;
            streamingText = '';
            setProcessing(false);
            input.focus();
        }
    }

    // --- Clear / New Song ---

    resetChatUi = () => {
        messagesEl.innerHTML = '';
        addMessage('assistant', 'Fresh start! Describe what you want to create.');
    };
    chatNotice = (text) => void addMessage('system', text);
    clearBtn.addEventListener('click', () => void clearSession());

    // --- Form Submit & Stop ---

    submitBtn.addEventListener('click', (e) => {
        if (!isProcessing) return;
        e.preventDefault();
        void requestCancel();
    });

    form.addEventListener('submit', async (e) => {
        e.preventDefault();
        if (isProcessing) return;
        await submitMessage(input.value.trim());
    });

    // --- Quick Prompt Buttons ---

    quickPromptsEl.addEventListener('click', async (e) => {
        const btn = (e.target as HTMLElement).closest('.ai-quick') as HTMLElement | null;
        if (!btn) return;
        const prompt = btn.dataset.prompt;
        if (prompt) {
            await submitMessage(prompt);
        }
    });

    // --- Markdown Links (open externally) ---

    messagesEl.addEventListener('click', (e) => {
        const link = (e.target as HTMLElement).closest('.ai-msg-assistant a') as HTMLAnchorElement | null;
        if (!link) return;
        e.preventDefault();
        void openExternal(link.href);
    });

    // --- Streaming Agent Events ---

    await listen('agent-event', (event: {payload?: AgentEvent}) => {
        const data = event.payload;
        if (!data) return;

        switch (data.type) {
            case 'text_delta':
                streamingText += data.text;
                if (streamingBody) {
                    streamingBody.innerHTML = renderMarkdownToHtml(streamingText);
                    messagesEl.scrollTop = messagesEl.scrollHeight;
                }
                break;

            case 'tool_call':
                if (streamingTools) {
                    streamingTools.hidden = false;
                    streamingTools.appendChild(createToolRow(data.id, data.name, data.input));
                    messagesEl.scrollTop = messagesEl.scrollHeight;
                }
                break;

            case 'tool_result': {
                const row = streamingTools?.querySelector<HTMLDetailsElement>(
                    `.ai-tool[data-tool-id="${CSS.escape(data.id)}"]`,
                );
                if (row) completeToolRow(row, data.outcome, data.duration_ms);
                break;
            }

            case 'ui_action':
                if (data.name === '__set_code_and_play') {
                    void injectCodeAndPlay(data.payload);
                } else if (data.name === '__stop_playback') {
                    stopPlayback();
                } else if (data.name === '__set_tempo') {
                    setTempo(parseFloat(data.payload));
                } else if (data.name === '__library_changed') {
                    // Agent wrote to the library — refresh the file tree + toast.
                    void emit('library-changed', data.payload);
                    void notify('Library updated', data.payload);
                }
                break;
        }
    });

    // --- Bridge: Inject code into WASM REPL ---

    function addUndoableNotice(label: string) {
        const div = document.createElement('div');
        div.className = 'ai-msg ai-msg-system ai-msg-with-action';
        const span = document.createElement('span');
        span.textContent = label;
        const undoBtn = document.createElement('button');
        undoBtn.type = 'button';
        undoBtn.className = 'ai-undo-btn';
        undoBtn.textContent = 'Undo';
        undoBtn.addEventListener('click', async () => {
            undoBtn.disabled = true;
            try {
                const prev = await invoke<string | null>('session_undo');
                if (prev != null) {
                    const app = getApp();
                    if (typeof app?.replaceCodeAndPlay === 'function') {
                        await app.replaceCodeAndPlay(prev);
                    } else if (app?.editor) {
                        app.editor.setCode(prev);
                    }
                    undoBtn.textContent = 'Reverted';
                } else {
                    undoBtn.textContent = 'Nothing to undo';
                }
            } catch (err) {
                console.warn('[ai-bridge] session_undo failed:', err);
                undoBtn.disabled = false;
            }
        });
        div.append(span, undoBtn);
        messagesEl.appendChild(div);
        messagesEl.scrollTop = messagesEl.scrollHeight;
    }

    async function injectCodeAndPlay(code: string) {
        const app = getApp();
        if (!app) {
            addMessage('system', 'WASM REPL not ready yet \u2014 press Play first');
            return;
        }

        try {
            if (!app.isInitialized) {
                if (app.editor) app.editor.setCode(code);
                addUndoableNotice('\u{270F} Code ready \u2014 press Play (Ctrl+Enter)');
                return;
            }

            if (typeof app.replaceCodeAndPlay === 'function') {
                await app.replaceCodeAndPlay(code);
            } else {
                if (app.editor) app.editor.setCode(code);
                await app.evaluate?.(code);
            }

            if (app.playbackState === 1) {
                addUndoableNotice('\u{25B6} Pattern updated');
            } else {
                addUndoableNotice('\u{270F} Code ready \u2014 press Play (Ctrl+Enter)');
            }
        } catch (e: any) {
            console.error('[ai-bridge] injectCodeAndPlay error:', e);
            addMessage('system', `Error: ${e.message || e}`);
        }
    }

    function stopPlayback() {
        const app = getApp();
        if (!app) return;
        try { app.stop?.(); } catch { /* ok */ }
    }

    function setTempo(bpm: number) {
        // applyBpm is the sole writer — it updates every BPM display itself.
        try { getApp()?.applyBpm?.(bpm); } catch { /* ok */ }
    }

    // --- Welcome ---
    // Skip the welcome when boot.ts is about to replay a restored session;
    // signaled by the `session:restored` event before ai-bridge has finished.
    let suppressWelcome = false;
    document.addEventListener('session:restored', () => {
        suppressWelcome = true;
        // Also scrub any welcome that slipped in before this event fired.
        const first = messagesEl.firstElementChild;
        if (first && first.textContent?.startsWith('Welcome to Cycletron')) {
            first.remove();
        }
    });

    // Delay the welcome briefly so restore has a chance to run first.
    setTimeout(() => {
        if (suppressWelcome || messagesEl.children.length > 0) return;
        addMessage('assistant',
            '**Welcome to Cycletron!**\n\n' +
            '1. Press **Play** to arm audio\n' +
            '2. Open **Examples → Lesson 1** (or describe a groove here)\n' +
            '3. Edit the code, Play again — I can rewrite the editor from chat\n\n' +
            'Help → **User Guide** / **Dialect** covers shortcuts and where this engine differs from web Strudel.'
        );
    }, 150);
}

document.addEventListener('DOMContentLoaded', initAiBridge);
