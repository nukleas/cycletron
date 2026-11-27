import {webCommand} from './web-backend.js';

/**
 * Shared Tauri IPC and event gateway. Every frontend module that talks to the
 * desktop host imports from here rather than reading `window.__TAURI__`
 * directly (enforced by `.oxlintrc.json`).
 */
export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
    const api = window.__TAURI__?.core;
    if (!api) {
        // The web build answers the commands it can (src/web-backend.ts).
        const web = isWeb ? webCommand<T>(cmd, args) : undefined;
        if (web) return web;
        throw new Error('Tauri not available');
    }
    return api.invoke<T>(cmd, args).catch((e: unknown) => failed(cmd, e));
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
    const api = window.__TAURI__?.core;
    if (!api) return undefined;
    return api.invoke<T>(cmd, args);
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
    const api = window.__TAURI__?.core;
    if (!api) throw new Error('Tauri not available');
    return api.invoke<T>(cmd, body, {headers}).catch((e: unknown) => failed(cmd, e));
}

/** Subscribe to a backend event. Throws when there's no Tauri shell — callers
 *  that can run in a browser should guard with `isTauri` first. */
export async function listen<T = unknown>(
    event: string,
    handler: (event: {payload: T}) => void,
): Promise<() => void> {
    const api = window.__TAURI__?.event;
    if (!api) throw new Error('Tauri not available');
    return api.listen<T>(event, handler);
}

/** Emit a Tauri event when running inside the desktop shell (no-op otherwise). */
export async function emit(event: string, payload?: unknown): Promise<void> {
    const api = window.__TAURI__?.event;
    if (!api?.emit) return;
    await api.emit(event, payload);
}

/** True when running inside the Tauri desktop shell (vs. a plain browser). */
export const isTauri = !!window.__TAURI__;

/** The web build (`vite build --mode web`): the app on cycletron.naderlabs.io. */
export const isWeb = !isTauri && import.meta.env.MODE === 'web';

/** A library to browse and open: the desktop's folder, or the web build's read-only copy. */
export const hasLibrary = isTauri || isWeb;
