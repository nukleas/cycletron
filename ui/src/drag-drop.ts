/**
 * Tauri drag-drop: dropping a .strudel or .js file onto the window loads it.
 *
 * Tauri v2 emits three related events on the webview:
 *   - tauri://drag-enter   (preview of paths)
 *   - tauri://drag-leave
 *   - tauri://drag-drop    (final — contains paths)
 */

import {invoke, isTauri} from './tauri.js';
import {fileManager, isShowPath} from './file-manager.js';
import {fileExplorer} from './file-explorer.js';
import {packImport} from './pack-import.js';
import {midiLab} from './midi-lab.js';
import {diag} from './diagnostics.js';
import {basename} from './paths.js';

const STRUDEL_EXT = /\.(strudel|js)$/i;
const ZIP_EXT = /\.zip$/i;
/** A dropped folder arrives as a path with no extension. */
const NO_EXT = /(^|[\\/])[^.\\/]+$/;
const MIDI_EXT = /\.(mid|midi)$/i;

// Tracks the last seen Shift state — Tauri drag-drop events don't carry
// modifier flags, so we sample whatever keydown last told us.
let shiftHeld = false;

export async function initDragDrop(): Promise<void> {
    if (!isTauri) {
        void diag('info', 'drag-drop', 'init skipped: not in Tauri');
        return;
    }

    window.addEventListener('keydown', (e) => {
        if (e.key === 'Shift') shiftHeld = true;
    }, true);
    window.addEventListener('keyup', (e) => {
        if (e.key === 'Shift') shiftHeld = false;
    }, true);

    try {
        const {getCurrentWebview} = await import('@tauri-apps/api/webview');
        const webview = getCurrentWebview();

        await webview.onDragDropEvent((e: any) => {
            const type = e.payload?.type;
            if (type === 'enter' || type === 'over') {
                document.body.classList.add('is-drop-target');
                return;
            }
            if (type === 'leave') {
                document.body.classList.remove('is-drop-target');
                return;
            }
            if (type === 'drop') {
                document.body.classList.remove('is-drop-target');
                const paths: string[] = e.payload?.paths ?? [];
                void diag('info', 'drag-drop', `drop received: ${paths.length} path(s) [${paths.join(', ')}]`);
                handleDrop(paths);
            }
        });
        void diag('info', 'drag-drop', 'onDragDropEvent listener registered');
    } catch (e: any) {
        void diag('error', 'drag-drop', `init failed: ${e?.message ?? e}`);
    }
}

function handleDrop(paths: string[]): void {
    // MIDI takes precedence if present.
    // Default: open the MIDI Lab pre-loaded so the user can tune options.
    // Hold Shift while dropping to bypass the Lab and convert silently
    // (the legacy fast path).
    const midi = paths.find(p => MIDI_EXT.test(p));
    if (midi) {
        if (shiftHeld) {
            flash(`Converting ${basename(midi)}…`);
            void fileManager.importMidiPath(midi);
        } else {
            void midiLab.openWithFile(midi);
        }
        return;
    }
    const strudel = paths.find(p => STRUDEL_EXT.test(p) || isShowPath(p));
    if (strudel) {
        void fileManager.openPath(strudel);
        return;
    }
    const zip = paths.find(p => ZIP_EXT.test(p));
    if (zip) {
        flash(`Reading ${basename(zip)}…`);
        void packImport.openFromPath(zip);
        return;
    }
    const folderPath = paths.find(p => NO_EXT.test(p));
    if (folderPath) {
        void handleDroppedFolder(folderPath);
        return;
    }
    flash(`Unsupported file. Drop .strudel, .js, .show.toml, .mid, a .zip sample pack, or a folder.`);
}

async function handleDroppedFolder(folderPath: string): Promise<void> {
    let kind: 'pack' | 'workspace_folder' | 'other';
    try {
        kind = await invoke<'pack' | 'workspace_folder' | 'other'>('classify_dropped_path', {path: folderPath});
    } catch (e: any) {
        void diag('warn', 'drag-drop', `classify_dropped_path failed: ${e?.message ?? e}`);
        flash(`Could not inspect ${basename(folderPath)}.`);
        return;
    }
    if (kind === 'workspace_folder') {
        fileExplorer.expandPanel();
        const added = await fileExplorer.addFolderPath(folderPath);
        if (added) {
            flash(`Added folder ${basename(folderPath)}`);
        }
        return;
    }
    if (kind === 'pack') {
        flash(`Reading ${basename(folderPath)}…`);
        await packImport.openFromPath(folderPath);
        return;
    }
    flash(`Unsupported item. Drop .strudel, .js, .show.toml, .mid, a .zip sample pack, or a folder.`);
}


/** Quick status toast via the existing status bar. */
function flash(message: string): void {
    const el = document.getElementById('status');
    if (!el) return;
    const prev = el.textContent;
    el.textContent = message;
    setTimeout(() => {
        if (el.textContent === message) el.textContent = prev;
    }, 2500);
}
