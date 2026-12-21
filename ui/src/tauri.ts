import {webCommand} from './web-backend.js';

/**
 * Capture Tauri's injected global facets once at module evaluation and remove
 * `window.__TAURI__` from the global scope so dynamically imported Blob modules
 * (visualizer packs) cannot reach raw IPC globals directly.
 */
const tauriCore = typeof window !== 'undefined' ? window.__TAURI__?.core : undefined;
const tauriEvent = typeof window !== 'undefined' ? window.__TAURI__?.event : undefined;
const tauriWindow = typeof window !== 'undefined' ? window.__TAURI__?.window : undefined;

if (typeof window !== 'undefined') {
    try {
        delete (window as unknown as Record<string, unknown>).__TAURI__;
    } catch {
        // Non-configurable property in synthetic test harnesses.
    }
}

/** True when running inside the Tauri desktop shell (vs. a plain browser). */
export const isTauri = Boolean(tauriCore);

/** The web build (`vite build --mode web`): the app on cycletron.naderlabs.io. */
export const isWeb = !isTauri && import.meta.env.MODE === 'web';

/** A library to browse and open: the desktop's folder, or the web build's read-only copy. */
export const hasLibrary = isTauri || isWeb;

/**
 * Shared Tauri IPC and event gateway. Every frontend module that talks to the
 * desktop host imports from here rather than reading `window.__TAURI__`
 * directly (enforced by `.oxlintrc.json`).
 */
export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
    if (!tauriCore) {
        // The web build answers the commands it can (src/web-backend.ts).
        const web = isWeb ? webCommand<T>(cmd, args) : undefined;
        if (web) return web;
        throw new Error('Tauri not available');
    }
    return tauriCore.invoke<T>(cmd, args).catch((e: unknown) => failed(cmd, e));
}

/**
 * Invoke without diagnostic-log side effects (and resolve `undefined` outside
 * Tauri). Used by `diagnostics.ts` so log forwarding cannot recurse into
 * `failed()`.
 */
export async function invokeSilent<T = void>(
    cmd: string,
    args?: Record<string, unknown>,
): Promise<T | undefined> {
    if (!tauriCore) return undefined;
    return tauriCore.invoke<T>(cmd, args);
}

/** Log a rejected command, then rethrow. Callers may fall back to a default;
 *  the log keeps failures like "not allowed" visible in the Logs modal. */
function failed(cmd: string, e: unknown): never {
    console.warn(`[ipc] ${cmd} failed:`, e);
    void invokeSilent('log_diagnostic', {
        level: 'warn',
        target: 'ipc',
        message: `${cmd} failed: ${String(e)}`,
    }).catch(() => {});
    throw e;
}

/**
 * Invoke with a raw binary payload instead of JSON arguments.
 *
 * The buffer must be the *top-level* payload: Tauri delivers that as
 * `InvokeBody::Raw`, whereas a buffer nested inside an args object is
 * JSON-encoded into a number array — roughly 5x inflation, which matters once
 * you are streaming a recording. Small scalars ride along in `headers`.
 */
export async function invokeRaw<T>(
    cmd: string,
    body: Uint8Array,
    headers: Record<string, string>,
): Promise<T> {
    if (!tauriCore) throw new Error('Tauri not available');
    return tauriCore.invoke<T>(cmd, body, {headers}).catch((e: unknown) => failed(cmd, e));
}

/** Subscribe to a backend event. Throws when there's no Tauri shell — callers
 *  that can run in a browser should guard with `isTauri` first. */
export async function listen<T = unknown>(
    event: string,
    handler: (event: {payload: T}) => void,
): Promise<() => void> {
    if (!tauriEvent) throw new Error('Tauri not available');
    return tauriEvent.listen<T>(event, handler);
}

/** Emit a Tauri event when running inside the desktop shell (no-op otherwise). */
export async function emit(event: string, payload?: unknown): Promise<void> {
    if (!tauriEvent?.emit) return;
    await tauriEvent.emit(event, payload);
}

/** Subscribe to the main window's close-requested event inside the desktop shell. */
export async function onWindowCloseRequested(
    handler: (event: {preventDefault(): void}) => Promise<void> | void,
): Promise<() => void> {
    if (!isTauri) return () => {};
    const current = tauriWindow?.getCurrentWindow?.()
        ?? (await import('@tauri-apps/api/window')).getCurrentWindow();
    return current.onCloseRequested(handler);
}

/** Close the current desktop window after unsaved-changes confirmation finishes. */
export async function closeCurrentWindow(): Promise<void> {
    if (!isTauri) return;
    const current = tauriWindow?.getCurrentWindow?.()
        ?? (await import('@tauri-apps/api/window')).getCurrentWindow();
    try {
        await current.destroy();
    } catch {
        await current.close();
    }
}
