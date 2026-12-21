/**
 * Central, typed wrapper around `@tauri-apps/plugin-dialog`.
 *
 * Every module used to inline `await import('@tauri-apps/plugin-dialog')` and
 * call message/ask/save/open directly, each with its own slightly-different
 * out-of-Tauri fallback. This collapses that duplication into a handful of
 * intention-revealing functions and one place that owns the lazy import and
 * the "not running under Tauri" behaviour.
 *
 * Titles default to the app name; pass one only when a call needs its own.
 */

import type {OpenDialogOptions, SaveDialogOptions} from '@tauri-apps/plugin-dialog';
import {invoke, isTauri} from './tauri.js';

const TITLE = 'Cycletron';

function plugin(): Promise<typeof import('@tauri-apps/plugin-dialog')> {
    return import('@tauri-apps/plugin-dialog');
}

/** Modal error alert. Logs to the console when there's no Tauri shell. */
export async function errorDialog(message: string, title = TITLE): Promise<void> {
    if (!isTauri) { console.error('[dialog]', message); return; }
    const {message: show} = await plugin();
    await show(message, {title, kind: 'error'});
}

/** Modal warning alert. Logs to the console when there's no Tauri shell. */
export async function warnDialog(message: string, title = TITLE): Promise<void> {
    if (!isTauri) { console.warn('[dialog]', message); return; }
    const {message: show} = await plugin();
    await show(message, {title, kind: 'warning'});
}

/** Modal informational alert. Logs to the console when there's no Tauri shell. */
export async function infoDialog(message: string, title = TITLE): Promise<void> {
    if (!isTauri) { console.info('[dialog]', message); return; }
    const {message: show} = await plugin();
    await show(message, {title});
}

export interface ConfirmOptions {
    title?: string;
    kind?: 'info' | 'warning' | 'error';
    okLabel?: string;
    cancelLabel?: string;
}

/** OK/Cancel prompt. Resolves `false` outside Tauri so a missing shell never
 *  greenlights a destructive or irreversible action by default. */
export async function confirmDialog(message: string, opts: ConfirmOptions = {}): Promise<boolean> {
    if (!isTauri) { console.warn('[dialog] confirm suppressed (no Tauri shell):', message); return false; }
    const {ask} = await plugin();
    return ask(message, {title: TITLE, ...opts});
}

/** Save / Discard / Cancel before closing an edited document. Resolves `'cancel'` outside Tauri. */
export async function saveChangesDialog(message: string): Promise<'save' | 'discard' | 'cancel'> {
    if (!isTauri) { console.warn('[dialog] save prompt suppressed (no Tauri shell):', message); return 'cancel'; }
    const {message: show} = await plugin();
    const picked = await show(message, {title: TITLE, kind: 'warning', buttons: {yes: 'Save', no: 'Discard', cancel: 'Cancel'}});
    return picked === 'Save' ? 'save' : picked === 'Discard' ? 'discard' : 'cancel';
}

/** Native save-file picker routed through the backend so the chosen destination
 *  is authorized in `AppState`. Resolves `null` when cancelled or outside Tauri. */
export async function saveFileDialog(opts: SaveDialogOptions): Promise<string | null> {
    if (!isTauri) return null;
    return invoke<string | null>('pick_save_path', {
        title: opts.title ?? null,
        defaultPath: typeof opts.defaultPath === 'string' ? opts.defaultPath : null,
        filters: opts.filters ?? null,
    });
}

/** Native single-selection open picker (file or, with `directory: true`, a
 *  folder) routed through the backend so the chosen path is authorized in `AppState`.
 *  Resolves `null` when cancelled or outside Tauri. */
export async function openPathDialog(opts: Omit<OpenDialogOptions, 'multiple'> = {}): Promise<string | null> {
    if (!isTauri) return null;
    return invoke<string | null>('pick_open_path', {
        directory: Boolean(opts.directory),
        title: opts.title ?? null,
        defaultPath: typeof opts.defaultPath === 'string' ? opts.defaultPath : null,
        filters: opts.filters ?? null,
    });
}
