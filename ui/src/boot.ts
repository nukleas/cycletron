/**
 * Boot wires the Tauri-only app chrome into the existing StrudelApp:
 *   - file manager (open/save/new/recents, dirty tracking)
 *   - native menu event listeners
 *   - drag-and-drop of .strudel/.js
 *   - corpus browser panel
 *   - session autosave + restore
 *   - title bar / status bar updates reflecting current file
 *   - global shortcuts (app-local): Cmd+O/S/Shift+S/N
 */

import {invoke, isTauri, isWeb, listen} from './tauri.js';
import {WEB_LIBRARY_ROOT} from './web-backend.js';
import {confirmDialog} from './dialog.js';
import {fileManager} from './file-manager.js';
import {liveShow} from './show/live.js';
import {initMenuEvents} from './menu-events.js';
import {initDragDrop} from './drag-drop.js';
import {soundsPanel} from './sounds-panel.js';
import {soundBrowser} from './sound-browser.js';
import {fileExplorer} from './file-explorer.js';
import {midiLab} from './midi-lab.js';
import {simplifyModal} from './simplify-modal.js';
import {aboutModal} from './about-modal.js';
import {samplesModal} from './samples-modal.js';
import {packImport} from './pack-import.js';
import {helpModal} from './help-modal.js';
import {releasesSince} from './changelog.js';
import {preferencesModal} from './preferences.js';
import {audioRecorder} from './audio-recorder.js';
import {commandPalette} from './command-palette.js';
import {historyModal} from './history-modal.js';
import {metronome} from './metronome.js';
import {stage} from './stage.js';
import {midiInput} from './midi-input.js';
import {welcomeModal} from './welcome-modal.js';
import {logsModal} from './logs-modal.js';
import {checkForUpdates} from './updater.js';
import {notify} from './notifications.js';
import {initPlaybackBridge} from './playback-bridge.js';
import {initDesktopTheme} from './desktop-theme.js';
import {diag} from './diagnostics.js';
import {fileMenuButton} from './file-menu-button.js';
import {editorEmptyState} from './editor-empty-state.js';
import {basename} from './paths.js';
import {buildShareUrl, readSharedCode} from './share-url.js';
import {currentBpm} from './bpm.js';
import {toolRowFromTrace} from './ai-tool-row.js';
import {loadLibraryPacks} from './viz/pack-loader.js';
import type {CurrentFile, SessionSnapshot, UserSettings, WhatsNew} from './types/tauri-commands.js';


fileManager.setShowOpener((path) => liveShow.open(path));

document.addEventListener('DOMContentLoaded', () => {
    // Scrub any coi-serviceworker left over from previous dev sessions.
    // The SW intercepts fetches, appends COOP/COEP headers, and forces a
    // reload — that reload loop leaves SharedArrayBuffer unreachable in
    // Tauri's WKWebView. Vite (dev) and Tauri (prod) both serve the
    // headers natively, so the SW is redundant and harmful here.
    void unregisterStaleServiceWorkers();

    setupPlatformShortcutLabels();
    setupTitleBar();
    setupAppShortcuts();
    // Outside boot(): Stage Mode is pure frontend — it needs neither Tauri nor
    // audio, and boot() returns early without a Tauri shell. Wiring it here
    // means ⌘⇧F works from the moment the page is up, including in a browser.
    stage.init();
    // Same reasoning for the sound views: the catalog's bundled branch is a
    // plain fetch of the generated manifest and auditions bundled samples by
    // URL, so browsing and previewing work with no Tauri shell at all. Packs,
    // synths and downloaded sets fill in once the backend is there.
    soundBrowser.init();
    simplifyModal.init();
    void soundsPanel.init();
    void boot();
});

async function unregisterStaleServiceWorkers(): Promise<void> {
    if (!('serviceWorker' in navigator)) return;
    try {
        const regs = await navigator.serviceWorker.getRegistrations();
        if (regs.length === 0) return;
        console.warn('[boot] unregistering stale service workers:', regs.length);
        await Promise.all(regs.map(r => r.unregister()));
        // A leftover SW was controlling this page; reload once so the
        // next load is SW-free and SharedArrayBuffer is exposed cleanly.
        if (navigator.serviceWorker.controller) {
            location.reload();
        }
    } catch (e) {
        console.warn('[boot] service worker scrub failed:', e);
    }
}

function setupPlatformShortcutLabels(): void {
    const isMac = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);
    const modLabel = isMac ? '⌘' : 'Ctrl';
    const altLabel = isMac ? '⌥' : 'Alt';
    for (const el of document.querySelectorAll<HTMLElement>('kbd[data-mod]')) {
        el.textContent = modLabel;
    }
    for (const el of document.querySelectorAll<HTMLElement>('kbd[data-alt]')) {
        el.textContent = altLabel;
    }
}

function setupTitleBar(): void {
    const fileNameEl = document.getElementById('currentFileName');

    const update = (detail: {name: string; dirty: boolean}) => {
        const marker = detail.dirty ? ' •' : '';
        document.title = `Cycletron — ${detail.name}${marker}`;
        if (fileNameEl) {
            fileNameEl.textContent = `${detail.name}${marker}`;
            fileNameEl.classList.toggle('status-file--dirty', detail.dirty);
        }
    };

    // Initial state
    update({name: 'untitled', dirty: false});

    document.addEventListener('file:changed', ((e: CustomEvent) => {
        update({
            name: e.detail?.name ?? 'untitled',
            dirty: !!e.detail?.dirty,
        });
    }) as EventListener);
}

function setupAppShortcuts(): void {
    document.addEventListener('keydown', (e) => {
        const meta = e.ctrlKey || e.metaKey;
        if (!meta) return;
        const key = e.key.toLowerCase();
        // Don't intercept text-level undo/redo (CodeMirror owns those).
        if (key === 'o' && !e.shiftKey) {
            e.preventDefault();
            void fileManager.openFile();
        } else if (key === 'o' && e.shiftKey) {
            e.preventDefault();
            void soundBrowser.open();
        } else if (key === 's' && !e.shiftKey) {
            e.preventDefault();
            void fileManager.saveCurrent();
        } else if (key === 's' && e.shiftKey) {
            e.preventDefault();
            void fileManager.saveAs();
        } else if (key === 'n' && !e.shiftKey) {
            e.preventDefault();
            void fileManager.newFile();
        }
    }, true);

    // Close confirmation if the buffer is dirty.
    window.addEventListener('beforeunload', (e) => {
        if (fileManager.isDirty) {
            e.preventDefault();
            e.returnValue = '';
        }
    });
}

async function boot(): Promise<void> {
    await loadVizPacks();
    if (isWeb) {
        await bootWeb();
        return;
    }
    if (!isTauri) {
        console.log('[boot] not running in Tauri — file management disabled');
        return;
    }

    // Wait for the StrudelApp instance that app.ts sets up on DOMContentLoaded.
    await waitForStrudelApp();

    // Pipe editor changes into the dirty tracker.
    hookEditorChanges();

    // Pure-DOM modals: wire eagerly so menu / Cmd+, work before the
    // parallel init below completes.
    midiLab.init();
    aboutModal.init();
    samplesModal.init();
    packImport.init();
    helpModal.init();
    preferencesModal.init();
    audioRecorder.init();
    commandPalette.init();
    historyModal.init();
    metronome.init();
    welcomeModal.init();
    logsModal.init();
    fileMenuButton.init();
    editorEmptyState.init();
    void midiInput.init();
    void applyPhase4Settings();
    setupMidiLabTriggers();
    setupOpenFilesListener();
    setupExternalChangeListener();

    // Stand up subsystems in parallel.
    await Promise.all([
        initMenuEvents(),
        initDragDrop(),
        fileManager.init(),
        fileExplorer.init(),
        initPlaybackBridge(),
        restoreIfAny(),
    ]);

    // Update check on startup — silent if nothing's available, and a no-op
    // when no endpoint is configured.
    void maybeAutoCheckUpdates();

    // After an update, show the releases since the version last launched.
    // Awaited so the welcome flow, which saves the whole settings object,
    // reads settings that already record this version.
    await maybeShowWhatsNew();

    // Onboarding: opens itself only if first_run_done is false.
    void welcomeModal.maybeOpen();

    // Autosave on significant events — the backend throttles internally.
    setupAutosave();

    // Offer to recover any interrupted `.part` audio recordings left on disk.
    void audioRecorder.checkOrphans();
}

/**
 * The web build: the read-only library in the file tree, help and the
 * command palette, `#code=<compressed>` shareable pattern links, and
 * `?open=<path in the library>` opening a song or show (the site's
 * example and pack pages link here that way).
 */
async function bootWeb(): Promise<void> {
    await waitForStrudelApp();
    helpModal.init();
    commandPalette.init();
    editorEmptyState.init();
    await fileExplorer.init();

    document.getElementById('webShareBtn')?.addEventListener('click', () => {
        const app = window.strudelApp;
        if (!app?.editor) return;
        const code = app.editor.getCode().trim();
        if (!code) {
            app.setStatus('Write a pattern first, then share');
            return;
        }
        void (async () => {
            try {
                const url = await buildShareUrl(code, location.href);
                history.replaceState(null, '', url);
                if (navigator.clipboard?.writeText) {
                    await navigator.clipboard.writeText(url);
                    app.setStatus('Link copied');
                } else {
                    app.setStatus('Link updated in address bar');
                }
            } catch {
                app.setStatus('Could not build share link');
            }
        })();
    });

    const shared = await readSharedCode(location.hash);
    if (shared !== null) {
        const app = window.strudelApp;
        if (app?.editor) {
            app.editor.setCode(shared);
            app.setStatus('Shared pattern loaded — press Play');
        }
        return;
    }

    const open = new URLSearchParams(location.search).get('open');
    if (open) {
        const path = `${WEB_LIBRARY_ROOT}/${open.replace(/^\/+/, '')}`;
        await fileManager.openPath(path, {force: true});
        await fileExplorer.reveal(path);
    }
}

function setupMidiLabTriggers(): void {
    document.getElementById('editorMidiBtn')?.addEventListener('click', () => {
        void midiLab.openEmpty();
    });
    document.getElementById('filesMidiImport')?.addEventListener('click', () => {
        void midiLab.openEmpty();
    });
    document.getElementById('historyBtn')?.addEventListener('click', () => {
        void historyModal.open();
    });
    // Allow keyboard shortcut Cmd+, for Preferences alongside the menu.
    document.addEventListener('keydown', (e) => {
        if ((e.metaKey || e.ctrlKey) && e.key === ',') {
            e.preventDefault();
            void preferencesModal.open();
        }
    });
}

/** Listen for the Rust `open-files` event emitted by the single-instance
 *  hand-off (i.e. user double-clicks a .strudel/.mid in Finder). */
function setupOpenFilesListener(): void {
    if (!isTauri) return;
    void listen<string[]>('open-files', async (e) => {
        const paths: string[] = e.payload ?? [];
        void diag('info', 'open-files', `received ${paths.length} path(s): ${paths.join(', ')}`);
        for (const p of paths) {
            if (/\.(mid|midi)$/i.test(p)) {
                await midiLab.openWithFile(p);
            } else if (/\.(strudel|js)$/i.test(p)) {
                await fileManager.openPath(p);
            }
        }
    });
}

/** Listen for the Rust `file-externally-changed` event and reconcile:
 *  - clean buffer → silently reload
 *  - dirty buffer → prompt the user
 *  - window not focused → also fire a notification */
function setupExternalChangeListener(): void {
    if (!isTauri) return;
    void listen<string | null>('file-externally-changed', async (e) => {
        const path: string | null = e.payload ?? null;
        if (!path) return;
        // Rust already drops our own saves; only the open file matters here.
        if (fileManager.filePath !== path) return;

        if (!document.hasFocus()) {
            void notify('File changed on disk', basename(path));
        }

        if (!fileManager.isDirty) {
            await fileManager.openPath(path, {force: true});
            return;
        }
        const reload = await confirmDialog(
            `"${basename(path)}" changed on disk. Discard your unsaved changes and reload?`,
            {kind: 'warning'},
        );
        if (reload) await fileManager.openPath(path, {force: true});
    });
}

async function maybeShowWhatsNew(): Promise<void> {
    if (!isTauri) return;
    try {
        const whatsNew = await invoke<WhatsNew | null>('take_whats_new');
        if (!whatsNew) return;
        const releases = releasesSince(whatsNew.since, whatsNew.current);
        if (releases.length > 0) helpModal.openWhatsNew(releases);
    } catch (e) {
        console.warn('[boot] what\'s new check failed:', e);
    }
}

async function maybeAutoCheckUpdates(): Promise<void> {
    if (!isTauri) return;
    try {
        const settings = await invoke<UserSettings>('get_user_settings');
        if (!settings.updater.auto_check) return;
        await checkForUpdates(false);
    } catch (e) {
        console.warn('[boot] auto update check failed:', e);
    }
}

/** Restore Phase 4 user state (metronome enabled/volume, MIDI device + CC
 *  mappings) once settings load. Persisting the *enabled* state for the
 *  metronome is intentionally fire-and-forget — toggling shouldn't block. */
async function applyPhase4Settings(): Promise<void> {
    if (!isTauri) return;
    try {
        const settings = await invoke<UserSettings>('get_user_settings');
        // Rust settings are authoritative — reconcile the editor's localStorage-
        // seeded assist state with the saved value (skip if already in sync so we
        // don't reconfigure the editor on every launch).
        const assist = settings.editor?.assist_enabled ?? true;
        const editor = window.strudelApp?.editor;
        if (editor && editor.isAssistEnabled() !== assist) editor.setAssistEnabled(assist);
        metronome.applyFromSettings(settings.metronome ?? {enabled: false, volume: 0.4});
        await initDesktopTheme(!!settings.follow_desktop_theme);
        midiInput.applyFromSettings(settings.midi_input ?? {
            device_id: null, cc_gain: 7, cc_bpm: 74,
            monitor_enabled: false, monitor_instrument: 'sawtooth', monitor_gain: 0.8,
            pad_assignments: [],
        });
    } catch (e) {
        console.warn('[boot] Phase 4 settings restore failed:', e);
    }
}

function waitForStrudelApp(): Promise<void> {
    return new Promise(resolve => {
        const check = () => {
            if (window.strudelApp?.editor) return resolve();
            requestAnimationFrame(check);
        };
        check();
    });
}

let autosaveHook: ((code: string) => void) | null = null;

function hookEditorChanges(): void {
    const app = window.strudelApp;
    if (!app) return;
    const orig = app.onCodeChange;
    app.onCodeChange = (code: string) => {
        fileManager.onEditorChange(code);
        autosaveHook?.(code);
        orig.call(app, code);
    };
}

async function restoreIfAny(): Promise<void> {
    try {
        const snap = await invoke<SessionSnapshot | null>('restore_session');
        if (!snap) return;

        // Restore the chat history into the DOM (ai-bridge owns the container).
        const msgsEl = document.getElementById('aiMessages');
        if (msgsEl && snap.messages.length > 0) {
            document.dispatchEvent(new Event('session:restored'));
            msgsEl.replaceChildren();
            for (const m of snap.messages) {
                const div = document.createElement('div');
                div.className = `ai-msg ai-msg-${m.role}`;
                // Same shape as a live assistant turn: tool rows, then prose.
                if (m.tools?.length) {
                    const tools = document.createElement('div');
                    tools.className = 'ai-tools';
                    for (const t of m.tools) tools.appendChild(toolRowFromTrace(t));
                    div.appendChild(tools);
                }
                const body = document.createElement('div');
                body.className = 'ai-msg-body';
                body.textContent = m.content;
                div.appendChild(body);
                msgsEl.appendChild(div);
            }
        }

        // BPM and code
        if (snap.bpm) window.strudelApp?.applyBpm?.(snap.bpm);
        if (snap.code) window.strudelApp?.editor?.setCode?.(snap.code);

        // File metadata: dirty when the restored code differs from the file on disk.
        if (snap.file_path) {
            fileManager.applyCurrentFile(await invoke<CurrentFile>('get_current_file'));
        }
    } catch (e) {
        console.warn('[boot] restore failed:', e);
    }
}

function setupAutosave(): void {
    let scheduled = false;
    const trigger = () => {
        if (scheduled) return;
        scheduled = true;
        setTimeout(async () => {
            scheduled = false;
            const code = window.strudelApp?.editor?.getCode?.() ?? '';
            const bpm = currentBpm();
            try {
                await invoke('autosave_session', {code, bpm});
            } catch (e) {
                console.warn('[autosave] failed:', e);
            }
        }, 1500);
    };

    // hookEditorChanges already wrapped app.onCodeChange; we just install
    // the autosave trigger into the shared hook slot.
    autosaveHook = () => trigger();

    // Autosave on window blur so the most recent state is always on disk.
    window.addEventListener('blur', trigger);
}

/** Register the library's enabled visualizer packs before anything draws. A broken pack is reported, not fatal. */
async function loadVizPacks(): Promise<void> {
    await loadLibraryPacks((id, message) => notify('Visualizer pack failed', `${id}: ${message}`));
}
