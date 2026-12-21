/**
 * Multi-root file explorer for the user's Cycletron Library and attached
 * project folders.
 *
 * Talks to the Rust `get_workspace_roots` / `add_workspace_folder` /
 * `remove_workspace_folder` / `list_library` / `create_library_*` /
 * `delete_library_path` / `rename_library_path` / `reveal_in_os` commands.
 * Filesystem mutations always go through the backend so the path-traversal
 * guard is enforced.
 *
 * Files are opened via the existing `fileManager` so dirty checks, session
 * tracking, and recents stay consistent with Cmd+O / Cmd+S flows.
 */

import {hasLibrary, invoke, isTauri, listen} from './tauri.js';
import {escapeHtml} from './html.js';
import {fileManager, isShowPath} from './file-manager.js';
import {confirmDialog, errorDialog, openPathDialog} from './dialog.js';
import {basename, relativePath} from './paths.js';
import {newShowText} from './show/show.js';
import {currentBpm} from './bpm.js';
import type {WorkspaceFolder, WorkspaceRoots} from './types/tauri-commands.js';

interface DirEntry {
    name: string;
    path: string;
    is_dir: boolean;
    size: number | null;
    modified_ms: number | null;
}

type ContextMenuItem =
    | {sep: true}
    | {sep?: false; label: string; danger?: boolean; action: () => void};

type RootRowSpec =
    | {kind: 'library'; path: string; name: string; available: true}
    | {kind: 'folder'; path: string; name: string; available: boolean};

const EXPANDED_KEY = 'file-explorer-expanded';
const KNOWN_ROOTS_KEY = 'file-explorer-known-roots';
const COLLAPSED_KEY = 'file-explorer-collapsed';

export class FileExplorer {
    private panel: HTMLElement | null = null;
    private treeEl: HTMLElement | null = null;
    private rootLabel: HTMLElement | null = null;
    private contextMenu: HTMLElement | null = null;
    private contextMenuCleanup: (() => void) | null = null;

    private libraryRoot: string = '';
    private folders: WorkspaceFolder[] = [];
    private childrenCache: Map<string, DirEntry[]> = new Map();
    private expanded: Set<string> = new Set();
    private knownRoots: Set<string> = new Set();
    private lastSelectedRoot: string | null = null;
    private activePath: string | null = null;
    private dirty: boolean = false;
    private recents: string[] = [];
    private recentsCollapsed: boolean = false;

    async init(): Promise<void> {
        this.panel = document.getElementById('filesPanel');
        this.treeEl = document.getElementById('fileTree');
        this.rootLabel = document.getElementById('filesRootLabel');
        this.contextMenu = document.getElementById('fileContextMenu');

        if (!this.panel || !this.treeEl) return;

        this.loadExpandedState();
        this.loadKnownRoots();
        this.applyCollapsedState();
        this.bindControls();
        this.bindFileEvents();

        if (!hasLibrary) {
            this.treeEl.innerHTML = '<div class="file-tree-empty">File explorer only available in desktop build.</div>';
            return;
        }

        this.loadRecentsCollapsed();
        await this.refreshRoot();
        await this.refreshRecents();
        await this.listenLibraryChanged();

        document.addEventListener('file:changed', () => {
            void this.refreshRecents();
        });
    }

    private async refreshRecents(): Promise<void> {
        try {
            this.recents = await fileManager.getRecents();
        } catch {
            this.recents = [];
        }
        this.render();
    }

    private loadRecentsCollapsed(): void {
        try {
            this.recentsCollapsed = localStorage.getItem('file-explorer-recents-collapsed') === '1';
        } catch { /* ignore */ }
    }

    private persistRecentsCollapsed(): void {
        try {
            localStorage.setItem('file-explorer-recents-collapsed', this.recentsCollapsed ? '1' : '0');
        } catch { /* ignore */ }
    }

    // ------------------------------------------------------------------
    // Lifecycle
    // ------------------------------------------------------------------

    private async refreshRoot(): Promise<void> {
        try {
            const roots = await invoke<WorkspaceRoots>('get_workspace_roots');
            this.applyRoots(roots);
            await this.refresh();
        } catch (e: any) {
            console.warn('[file-explorer] get_workspace_roots failed:', e);
            this.renderError(String(e));
        }
    }

    private applyRoots(roots: WorkspaceRoots): void {
        this.libraryRoot = roots.library_root;
        this.folders = roots.folders ?? [];
        let changedKnown = false;
        if (this.libraryRoot && !this.knownRoots.has(this.libraryRoot)) {
            this.knownRoots.add(this.libraryRoot);
            this.expanded.add(this.libraryRoot);
            changedKnown = true;
        }
        for (const f of this.folders) {
            if (f.available && !this.knownRoots.has(f.path)) {
                this.knownRoots.add(f.path);
                this.expanded.add(f.path);
                changedKnown = true;
            }
        }
        if (changedKnown) {
            this.persistKnownRoots();
        }
        this.updateRootLabel();
    }

    async refresh(): Promise<void> {
        this.childrenCache.clear();
        if (this.libraryRoot && this.expanded.has(this.libraryRoot)) {
            await this.loadChildren(this.libraryRoot);
        }
        for (const f of this.folders) {
            if (f.available && this.expanded.has(f.path)) {
                await this.loadChildren(f.path);
            }
        }
        for (const p of Array.from(this.expanded)) {
            if (!this.isUnderAnyRoot(p)) {
                this.expanded.delete(p);
                continue;
            }
            if (!this.isRootAvailableFor(p)) {
                continue;
            }
            if (!this.childrenCache.has(p)) {
                await this.loadChildren(p);
            }
        }
        this.persistExpanded();
        this.updateRootLabel();
        this.render();
    }

    private async loadChildren(path: string): Promise<DirEntry[]> {
        try {
            const entries = await invoke<DirEntry[]>('list_library', {path});
            this.childrenCache.set(path, entries);
            return entries;
        } catch (e: any) {
            console.warn('[file-explorer] list_library failed:', e);
            this.childrenCache.set(path, []);
            return [];
        }
    }

    private async listenLibraryChanged(): Promise<void> {
        if (!isTauri) return;
        // Returns an unlisten fn — we keep it implicit since the explorer
        // lives for the lifetime of the app.
        await listen('library-changed', () => {
            void this.refreshRoot();
        });
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    private render(): void {
        if (!this.treeEl) return;
        this.treeEl.innerHTML = '';

        // Recent section — Zed/VSCode style pseudo-folder at top of tree.
        if (this.recents.length > 0) {
            this.renderRecentSection(this.treeEl);
        }

        const roots: RootRowSpec[] = [];
        if (this.libraryRoot) {
            roots.push({
                kind: 'library',
                path: this.libraryRoot,
                name: 'Cycletron Library',
                available: true,
            });
        }
        for (const f of this.folders) {
            roots.push({
                kind: 'folder',
                path: f.path,
                name: f.name,
                available: f.available,
            });
        }

        for (const spec of roots) {
            const rootRow = this.makeRootRow(spec);
            this.treeEl.appendChild(rootRow);
            if (spec.available && this.expanded.has(spec.path)) {
                const entries = this.childrenCache.get(spec.path) ?? [];
                if (entries.length === 0 && spec.kind === 'library') {
                    const empty = document.createElement('div');
                    empty.className = 'file-tree-empty';
                    const text = document.createTextNode('Library is empty.');
                    empty.appendChild(text);
                    if (isTauri) {
                        empty.appendChild(document.createElement('br'));
                        empty.appendChild(document.createTextNode('Create your first pattern.'));
                        empty.appendChild(document.createElement('br'));
                        const btn = document.createElement('button');
                        btn.id = 'fileEmptyNew';
                        btn.type = 'button';
                        btn.textContent = '+ New File';
                        btn.addEventListener('click', () => {
                            void this.newFile(this.libraryRoot);
                        });
                        empty.appendChild(btn);
                    }
                    this.treeEl.appendChild(empty);
                } else {
                    this.renderInto(this.treeEl, entries, 1);
                }
            }
        }
    }

    private makeRootRow(spec: RootRowSpec): HTMLElement {
        const row = document.createElement('div');
        row.className = 'file-tree-row is-dir file-tree-root-row';
        if (!spec.available) row.classList.add('is-unavailable');
        row.dataset.path = spec.path;
        row.dataset.isDir = '1';
        row.dataset.isRoot = '1';
        row.style.paddingLeft = '8px';
        row.setAttribute(
            'data-tooltip',
            spec.available ? spec.path : `${spec.path} — Folder not found on disk`,
        );
        row.setAttribute('role', 'treeitem');
        row.setAttribute('aria-level', '1');

        const isExpanded = spec.available && this.expanded.has(spec.path);
        row.setAttribute('aria-expanded', String(isExpanded));
        if (isExpanded) row.classList.add('expanded');
        row.setAttribute('aria-selected', 'false');

        const chevron = document.createElement('span');
        chevron.className = 'chevron';
        chevron.setAttribute('aria-hidden', 'true');
        chevron.textContent = '▸';
        row.appendChild(chevron);

        const icon = document.createElement('span');
        icon.className = 'file-tree-icon';
        icon.setAttribute('aria-hidden', 'true');
        icon.innerHTML = folderSvg();
        row.appendChild(icon);

        const name = document.createElement('span');
        name.className = 'file-tree-name';
        name.textContent = spec.available ? spec.name : `${spec.name} (unavailable)`;
        row.appendChild(name);

        row.addEventListener('click', () => {
            if (!spec.available) {
                void this.refreshRoot();
                return;
            }
            this.lastSelectedRoot = spec.path;
            void this.toggleExpand(spec.path);
        });
        row.addEventListener('contextmenu', (e) => {
            if (!isTauri) return;
            e.preventDefault();
            this.lastSelectedRoot = spec.available ? spec.path : this.lastSelectedRoot;
            this.showRootContextMenu(spec, e.clientX, e.clientY);
        });

        return row;
    }

    private renderRecentSection(parent: HTMLElement): void {
        const header = document.createElement('div');
        header.className = 'file-tree-row file-tree-recent-header';
        if (!this.recentsCollapsed) header.classList.add('expanded');
        header.setAttribute('role', 'treeitem');
        header.setAttribute('data-tooltip', 'Recently opened files');
        header.style.paddingLeft = '8px';

        const chevron = document.createElement('span');
        chevron.className = 'chevron';
        chevron.textContent = '▸';
        header.appendChild(chevron);

        const icon = document.createElement('span');
        icon.className = 'file-tree-icon';
        icon.textContent = '↻';
        icon.style.color = 'var(--neon)';
        header.appendChild(icon);

        const name = document.createElement('span');
        name.className = 'file-tree-name';
        name.textContent = 'Recent';
        header.appendChild(name);

        header.addEventListener('click', () => {
            this.recentsCollapsed = !this.recentsCollapsed;
            this.persistRecentsCollapsed();
            this.render();
        });
        parent.appendChild(header);

        if (this.recentsCollapsed) return;

        for (const path of this.recents.slice(0, 5)) {
            const row = document.createElement('div');
            row.className = 'file-tree-row is-file file-tree-recent-row';
            row.dataset.path = path;
            row.dataset.isDir = '0';
            row.style.paddingLeft = '28px';
            row.setAttribute('data-tooltip', path);
            row.setAttribute('role', 'treeitem');
            if (this.activePath === path) {
                row.classList.add('active');
                if (this.dirty) row.classList.add('dirty');
            }

            const iconEl = document.createElement('span');
            iconEl.className = 'file-tree-icon';
            iconEl.innerHTML = fileSvg();
            row.appendChild(iconEl);

            const nameEl = document.createElement('span');
            nameEl.className = 'file-tree-name';
            nameEl.textContent = basename(path);
            row.appendChild(nameEl);

            row.addEventListener('click', () => {
                void fileManager.openPath(path);
            });
            parent.appendChild(row);
        }

        // Visual separator between Recent and library tree.
        const sep = document.createElement('div');
        sep.className = 'file-tree-recent-separator';
        parent.appendChild(sep);
    }

    private renderInto(parent: HTMLElement, entries: DirEntry[], depth: number): void {
        for (const entry of entries) {
            const row = this.makeRow(entry, depth);
            parent.appendChild(row);
            if (entry.is_dir && this.expanded.has(entry.path)) {
                const children = this.childrenCache.get(entry.path) ?? [];
                this.renderInto(parent, children, depth + 1);
            }
        }
    }

    private makeRow(entry: DirEntry, depth: number): HTMLElement {
        const row = document.createElement('div');
        row.className = 'file-tree-row';
        row.classList.add(entry.is_dir ? 'is-dir' : 'is-file');
        row.dataset.path = entry.path;
        row.dataset.isDir = entry.is_dir ? '1' : '0';
        row.style.paddingLeft = `${8 + depth * 12}px`;
        row.setAttribute('data-tooltip', entry.path);
        row.setAttribute('role', 'treeitem');
        row.setAttribute('aria-level', String(depth + 1));
        if (entry.is_dir) {
            const isExpanded = this.expanded.has(entry.path);
            row.setAttribute('aria-expanded', String(isExpanded));
            if (isExpanded) row.classList.add('expanded');
        }
        const isActive = !entry.is_dir && this.activePath === entry.path;
        row.setAttribute('aria-selected', String(isActive));
        if (isActive) {
            row.classList.add('active');
            if (this.dirty) row.classList.add('dirty');
        }

        const chevron = document.createElement('span');
        chevron.className = 'chevron';
        chevron.setAttribute('aria-hidden', 'true');
        chevron.textContent = '▸';
        row.appendChild(chevron);

        const icon = document.createElement('span');
        icon.className = 'file-tree-icon';
        icon.setAttribute('aria-hidden', 'true');
        icon.innerHTML = entry.is_dir ? folderSvg() : fileSvg();
        row.appendChild(icon);

        const name = document.createElement('span');
        name.className = 'file-tree-name';
        name.textContent = entry.name;
        row.appendChild(name);

        row.addEventListener('click', () => {
            this.lastSelectedRoot = this.owningRootOf(entry.path) ?? this.lastSelectedRoot;
            void this.onRowClick(entry);
        });
        row.addEventListener('contextmenu', (e) => {
            if (!isTauri) return;
            e.preventDefault();
            this.lastSelectedRoot = this.owningRootOf(entry.path) ?? this.lastSelectedRoot;
            this.showEntryContextMenu(entry, e.clientX, e.clientY);
        });

        return row;
    }

    private renderError(msg: string): void {
        if (!this.treeEl) return;
        this.treeEl.innerHTML = `<div class="file-tree-empty">Could not load library:<br>${escapeHtml(msg)}</div>`;
    }

    // ------------------------------------------------------------------
    // Interactions
    // ------------------------------------------------------------------

    private async onRowClick(entry: DirEntry): Promise<void> {
        if (entry.is_dir) {
            await this.toggleExpand(entry.path);
        } else {
            await this.openFileEntry(entry.path);
        }
    }

    private async toggleExpand(path: string): Promise<void> {
        if (this.expanded.has(path)) {
            this.expanded.delete(path);
        } else {
            this.expanded.add(path);
            if (!this.childrenCache.has(path)) {
                await this.loadChildren(path);
            }
        }
        this.persistExpanded();
        this.render();
    }

    private async openFileEntry(path: string): Promise<void> {
        await fileManager.openPath(path);
    }

    // ------------------------------------------------------------------
    // CRUD & Multi-Root Management
    // ------------------------------------------------------------------

    private async ensureExpandedAndLoaded(dir: string): Promise<void> {
        const owner = this.owningRootOf(dir);
        if (owner && !this.expanded.has(owner)) {
            this.expanded.add(owner);
            if (!this.childrenCache.has(owner)) {
                await this.loadChildren(owner);
            }
        }
        if (!this.expanded.has(dir)) {
            this.expanded.add(dir);
            if (!this.childrenCache.has(dir)) {
                await this.loadChildren(dir);
            }
        }
    }

    private async newFile(parentDir: string): Promise<void> {
        if (!parentDir) return;
        await this.ensureExpandedAndLoaded(parentDir);
        const name = await this.promptInline(parentDir, 'untitled.strudel');
        if (!name) return;
        const path = join(parentDir, withFileExt(name));
        const bpm = currentBpm();
        // A new show plays the open song.
        const song = fileManager.filePath;
        const text = isShowPath(path) ? newShowText(song ? relativePath(parentDir, song) : 'my-song.strudel') : null;
        try {
            await invoke('create_library_file', {path, bpm, text});
            this.expanded.add(parentDir);
            await this.refresh();
            await fileManager.openPath(path);
        } catch (e: any) {
            await errorDialog(`Could not create file:\n${e}`);
        }
    }

    private async newFolder(parentDir: string): Promise<void> {
        if (!parentDir) return;
        await this.ensureExpandedAndLoaded(parentDir);
        const name = await this.promptInline(parentDir, 'new-folder');
        if (!name) return;
        const path = join(parentDir, name);
        try {
            await invoke('create_library_folder', {path});
            this.expanded.add(parentDir);
            this.expanded.add(path);
            await this.refresh();
        } catch (e: any) {
            await errorDialog(`Could not create folder:\n${e}`);
        }
    }

    private async renameEntry(entry: DirEntry): Promise<void> {
        const parent = parentDirOf(entry.path);
        const newName = await this.promptInline(parent, entry.name, entry.name);
        if (!newName || newName === entry.name) return;
        const target = join(parent, entry.is_dir || extOf(newName) === extOf(entry.name) ? newName : withFileExt(newName));
        try {
            await invoke('rename_library_path', {from: entry.path, to: target});
            // Migrate expanded paths.
            const next = new Set<string>();
            for (const p of this.expanded) {
                if (p === entry.path) next.add(target);
                else if (isSameOrWithin(entry.path, p)) next.add(target + p.slice(entry.path.length));
                else next.add(p);
            }
            this.expanded = next;
            this.persistExpanded();
            await this.refresh();
        } catch (e: any) {
            await errorDialog(`Could not rename:\n${e}`);
        }
    }

    private async deleteEntry(entry: DirEntry): Promise<void> {
        const ok = await confirmDialog(
            `Delete ${entry.is_dir ? 'folder' : 'file'} "${entry.name}"? This cannot be undone.`,
            {kind: 'warning'},
        );
        if (!ok) return;
        try {
            await invoke('delete_library_path', {path: entry.path});
            this.expanded.delete(entry.path);
            await this.refresh();
        } catch (e: any) {
            await errorDialog(`Could not delete:\n${e}`);
        }
    }

    private async revealPath(path: string): Promise<void> {
        try {
            await invoke('reveal_in_os', {path});
        } catch (e: any) {
            await errorDialog(`Could not reveal:\n${e}`);
        }
    }

    /** Prompt the user to pick an existing directory and attach it to Files. */
    async promptAddFolder(): Promise<void> {
        const path = await openPathDialog({
            directory: true,
            title: 'Add Folder to Files',
        });
        if (!path) return;
        await this.addFolderPath(path);
    }

    /** Attach `path` as a workspace folder, expand it, and scroll it into view. */
    async addFolderPath(path: string): Promise<boolean> {
        try {
            const before = new Set(this.folders.map((f) => f.path));
            const roots = await invoke<WorkspaceRoots>('add_workspace_folder', {path});
            const added = roots.folders.find((f) => !before.has(f.path))?.path
                ?? roots.folders.find((f) => pathsEqual(f.path, path))?.path
                ?? (pathsEqual(roots.library_root, path) ? roots.library_root : path);
            this.expandPanel();
            this.knownRoots.add(added);
            this.persistKnownRoots();
            this.expanded.add(added);
            this.lastSelectedRoot = added;
            this.applyRoots(roots);
            await this.refresh();
            this.treeEl?.querySelector<HTMLElement>(`.file-tree-root-row[data-path="${cssEscape(added)}"]`)
                ?.scrollIntoView({block: 'nearest'});
            return true;
        } catch (e: any) {
            await errorDialog(`Could not add folder:\n${e}`);
            return false;
        }
    }

    /** Detach `path` from the workspace list without deleting anything on disk. */
    async removeFolder(path: string): Promise<void> {
        try {
            const roots = await invoke<WorkspaceRoots>('remove_workspace_folder', {path});
            for (const p of Array.from(this.expanded)) {
                if (isSameOrWithin(path, p)) {
                    this.expanded.delete(p);
                }
            }
            this.knownRoots.delete(path);
            this.persistKnownRoots();
            if (this.lastSelectedRoot && isSameOrWithin(path, this.lastSelectedRoot)) {
                this.lastSelectedRoot = null;
            }
            this.applyRoots(roots);
            await this.refresh();
        } catch (e: any) {
            await errorDialog(`Could not remove folder:\n${e}`);
        }
    }

    /**
     * Pick a new Cycletron Library folder and ask whether to copy built-in
     * demo songs and shows into it — shared by Preferences and Welcome so
     * demo opt-in lives in one place.
     */
    async chooseAndSetLibraryRoot(currentRoot?: string): Promise<string | null> {
        const path = await openPathDialog({
            directory: true,
            defaultPath: currentRoot || this.libraryRoot || undefined,
            title: 'Choose Cycletron Library Folder',
        });
        if (!path) return null;
        const seedDemos = await confirmDialog(
            'Copy Cycletron\'s built-in demo songs and shows into this folder?\n\nChoose "Keep Clean" to use the folder as-is without adding demo files.',
            {
                title: 'Cycletron Library',
                okLabel: 'Copy Demos',
                cancelLabel: 'Keep Clean',
                kind: 'info',
            },
        );
        const ok = await this.setLibraryRoot(path, seedDemos);
        return ok ? (this.libraryRoot || path) : null;
    }

    /**
     * Persist a new Cycletron Library root and refresh the tree — the one write
     * path for every surface that changes the primary library root.
     */
    async setLibraryRoot(path: string, seedDemos: boolean = false): Promise<boolean> {
        try {
            const prevLib = this.libraryRoot;
            const resolved = await invoke<string>('set_library_root', {path, seedDemos});
            for (const p of Array.from(this.expanded)) {
                if (prevLib && isSameOrWithin(prevLib, p) && !this.folders.some((f) => isSameOrWithin(f.path, p))) {
                    this.expanded.delete(p);
                }
            }
            if (prevLib) this.knownRoots.delete(prevLib);
            if (resolved) {
                this.knownRoots.add(resolved);
                this.expanded.add(resolved);
                this.lastSelectedRoot = resolved;
            }
            this.persistKnownRoots();
            this.persistExpanded();
            await this.refreshRoot();
            return true;
        } catch (e: any) {
            await errorDialog(`Could not change library:\n${e}`);
            return false;
        }
    }

    // ------------------------------------------------------------------
    // Inline prompt (rename / new) — inserts an input row under `parentDir`
    // ------------------------------------------------------------------

    private promptInline(
        parentDir: string,
        placeholder: string,
        initial: string = '',
    ): Promise<string | null> {
        return new Promise(resolve => {
            this.expanded.add(parentDir);
            this.render();

            const tree = this.treeEl;
            if (!tree) return resolve(null);

            const owner = this.owningRootOf(parentDir) ?? this.libraryRoot;
            const depth = 1 + depthFromRoot(parentDir, owner);

            const row = document.createElement('div');
            row.className = 'file-tree-row is-file';
            row.style.paddingLeft = `${8 + depth * 12}px`;

            const chevron = document.createElement('span');
            chevron.className = 'chevron';
            chevron.textContent = '▸';
            row.appendChild(chevron);

            const icon = document.createElement('span');
            icon.className = 'file-tree-icon';
            icon.innerHTML = fileSvg();
            row.appendChild(icon);

            const input = document.createElement('input');
            input.className = 'file-tree-input';
            input.type = 'text';
            input.value = initial;
            input.placeholder = placeholder;
            row.appendChild(input);

            const parentRow = tree.querySelector<HTMLElement>(`.file-tree-row[data-path="${cssEscape(parentDir)}"]`);
            if (parentRow && parentRow.parentElement === tree) {
                parentRow.insertAdjacentElement('afterend', row);
            } else {
                tree.appendChild(row);
            }

            input.focus();
            input.select();

            let settled = false;
            const commit = (val: string | null) => {
                if (settled) return;
                settled = true;
                row.remove();
                resolve(val);
            };
            input.addEventListener('keydown', (e) => {
                if (e.key === 'Enter') {
                    e.preventDefault();
                    commit(input.value.trim() || null);
                } else if (e.key === 'Escape') {
                    e.preventDefault();
                    commit(null);
                }
            });
            input.addEventListener('blur', () => commit(input.value.trim() || null));
        });
    }

    // ------------------------------------------------------------------
    // Context menu
    // ------------------------------------------------------------------

    private revealLabel(): string {
        const isMac = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);
        const isWin = /Win/i.test(navigator.platform || navigator.userAgent);
        return isMac ? 'Reveal in Finder' : isWin ? 'Show in Explorer' : 'Show in File Manager';
    }

    private showRootContextMenu(spec: RootRowSpec, x: number, y: number): void {
        const reveal = this.revealLabel();
        const items: ContextMenuItem[] = [];
        if (spec.kind === 'library') {
            items.push({label: 'New File',   action: () => void this.newFile(spec.path)});
            items.push({label: 'New Folder', action: () => void this.newFolder(spec.path)});
            items.push({label: 'Add Folder…', action: () => void this.promptAddFolder()});
            items.push({sep: true});
            items.push({label: reveal,       action: () => void this.revealPath(spec.path)});
        } else {
            if (spec.available) {
                items.push({label: 'New File',   action: () => void this.newFile(spec.path)});
                items.push({label: 'New Folder', action: () => void this.newFolder(spec.path)});
                items.push({label: reveal,       action: () => void this.revealPath(spec.path)});
                items.push({sep: true});
            }
            items.push({label: 'Remove from List', action: () => void this.removeFolder(spec.path)});
        }
        this.openContextMenu(items, x, y);
    }

    private showEntryContextMenu(entry: DirEntry, x: number, y: number): void {
        const reveal = this.revealLabel();
        const items: ContextMenuItem[] = [];
        if (!entry.is_dir) {
            items.push({label: 'Open', action: () => void this.openFileEntry(entry.path)});
        } else {
            items.push({label: 'New File',   action: () => void this.newFile(entry.path)});
            items.push({label: 'New Folder', action: () => void this.newFolder(entry.path)});
        }
        items.push({label: 'Rename', action: () => void this.renameEntry(entry)});
        items.push({label: reveal,   action: () => void this.revealPath(entry.path)});
        items.push({sep: true});
        items.push({label: 'Delete', danger: true, action: () => void this.deleteEntry(entry)});
        this.openContextMenu(items, x, y);
    }

    private openContextMenu(items: ContextMenuItem[], x: number, y: number): void {
        if (!this.contextMenu) return;
        this.hideContextMenu();
        const menu = this.contextMenu;

        const prevFocus =
            document.activeElement instanceof HTMLElement ? document.activeElement : null;
        menu.replaceChildren();
        const buttons: HTMLButtonElement[] = [];
        for (const item of items) {
            if (item.sep) {
                menu.appendChild(document.createElement('hr'));
                continue;
            }
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.setAttribute('role', 'menuitem');
            btn.textContent = item.label;
            if (item.danger) btn.classList.add('danger');
            btn.addEventListener('click', () => {
                this.hideContextMenu();
                item.action();
            });
            menu.appendChild(btn);
            buttons.push(btn);
        }
        // Position with a tiny clamp so it doesn't overflow the viewport.
        menu.hidden = false;
        const w = menu.offsetWidth;
        const h = menu.offsetHeight;
        const px = Math.min(x, window.innerWidth - w - 8);
        const py = Math.min(y, window.innerHeight - h - 8);
        menu.style.left = `${px}px`;
        menu.style.top = `${py}px`;
        buttons[0]?.focus({preventScroll: true});

        const dismiss = (ev: Event) => {
            if (ev.target instanceof Node && menu.contains(ev.target)) return;
            this.hideContextMenu();
        };
        const menuKeyHandler = (ev: KeyboardEvent) => {
            if (ev.key === 'Escape') {
                ev.preventDefault();
                ev.stopPropagation();
                this.hideContextMenu();
                prevFocus?.focus({preventScroll: true});
                return;
            }
            if (buttons.length === 0) return;
            const idx = buttons.indexOf(document.activeElement as HTMLButtonElement);
            if (ev.key === 'ArrowDown') {
                ev.preventDefault();
                buttons[(idx + 1) % buttons.length]?.focus();
            } else if (ev.key === 'ArrowUp') {
                ev.preventDefault();
                buttons[(idx - 1 + buttons.length) % buttons.length]?.focus();
            } else if (ev.key === 'Home') {
                ev.preventDefault();
                buttons[0]?.focus();
            } else if (ev.key === 'End') {
                ev.preventDefault();
                buttons[buttons.length - 1]?.focus();
            }
        };
        const timer = window.setTimeout(() => {
            document.addEventListener('mousedown', dismiss, true);
            document.addEventListener('keydown', menuKeyHandler, true);
            window.addEventListener('resize', dismiss, true);
        }, 0);
        this.contextMenuCleanup = () => {
            window.clearTimeout(timer);
            document.removeEventListener('mousedown', dismiss, true);
            document.removeEventListener('keydown', menuKeyHandler, true);
            window.removeEventListener('resize', dismiss, true);
        };
    }

    private hideContextMenu(): void {
        this.contextMenuCleanup?.();
        this.contextMenuCleanup = null;
        if (!this.contextMenu) return;
        this.contextMenu.hidden = true;
        this.contextMenu.style.left = '-9999px';
    }

    // ------------------------------------------------------------------
    // State + persistence
    // ------------------------------------------------------------------

    private loadExpandedState(): void {
        try {
            const raw = localStorage.getItem(EXPANDED_KEY);
            if (raw) this.expanded = new Set(JSON.parse(raw));
        } catch { /* ignore */ }
    }

    private persistExpanded(): void {
        try {
            localStorage.setItem(EXPANDED_KEY, JSON.stringify([...this.expanded]));
        } catch { /* ignore */ }
    }

    private loadKnownRoots(): void {
        try {
            const raw = localStorage.getItem(KNOWN_ROOTS_KEY);
            if (raw) this.knownRoots = new Set(JSON.parse(raw));
        } catch { /* ignore */ }
    }

    private persistKnownRoots(): void {
        try {
            localStorage.setItem(KNOWN_ROOTS_KEY, JSON.stringify([...this.knownRoots]));
        } catch { /* ignore */ }
    }

    private applyCollapsedState(): void {
        if (!this.panel) return;
        const collapsed = localStorage.getItem(COLLAPSED_KEY) === '1';
        this.panel.classList.toggle('collapsed', collapsed);
        document.getElementById('filesToggle')?.setAttribute('aria-expanded', String(!collapsed));
    }

    /** Expand the owning root and ancestor folders down to `path`, then scroll into view. */
    async reveal(path: string): Promise<void> {
        const owner = this.owningRootOf(path);
        if (!owner || !this.isRootAvailableFor(owner)) return;
        const ancestors: string[] = [owner];
        let dir = parentDirOf(path);
        const subDirs: string[] = [];
        while (dir && isSameOrWithin(owner, dir) && !pathsEqual(dir, owner)) {
            subDirs.unshift(dir);
            const next = parentDirOf(dir);
            if (next === dir) break;
            dir = next;
        }
        ancestors.push(...subDirs);
        for (const a of ancestors) {
            this.expanded.add(a);
            await this.loadChildren(a);
        }
        this.persistExpanded();
        this.render();
        this.treeEl?.querySelector<HTMLElement>(`.file-tree-row[data-path="${cssEscape(path)}"]`)
            ?.scrollIntoView({block: 'center'});
    }

    /** Toggle the panel and persist the state — shared by the collapse arrow and command palette. */
    toggleCollapsed(): void {
        if (!this.panel) return;
        const collapsed = !this.panel.classList.contains('collapsed');
        this.panel.classList.toggle('collapsed', collapsed);
        document.getElementById('filesToggle')?.setAttribute('aria-expanded', String(!collapsed));
        try {
            localStorage.setItem(COLLAPSED_KEY, collapsed ? '1' : '0');
        } catch { /* ignore */ }
    }

    /** Open the Files panel if it is currently collapsed. */
    expandPanel(): void {
        if (!this.panel || !this.panel.classList.contains('collapsed')) return;
        this.panel.classList.remove('collapsed');
        document.getElementById('filesToggle')?.setAttribute('aria-expanded', 'true');
        try {
            localStorage.setItem(COLLAPSED_KEY, '0');
        } catch { /* ignore */ }
    }

    private updateRootLabel(): void {
        if (!this.rootLabel) return;
        const activeOwner = this.activePath ? this.owningRootOf(this.activePath) : null;
        let label: string;
        if (activeOwner) {
            label = activeOwner;
        } else if (this.folders.length === 0) {
            label = this.libraryRoot;
        } else {
            label = `${this.libraryRoot} (+${this.folders.length})`;
        }
        const tooltip = this.folders.length === 0
            ? this.libraryRoot
            : [
                this.libraryRoot,
                ...this.folders.map((f) => f.available ? f.path : `${f.path} (unavailable)`),
            ].filter(Boolean).join('\n');
        this.rootLabel.textContent = label;
        this.rootLabel.setAttribute('data-tooltip', tooltip);
    }

    /** Longest workspace root (`libraryRoot` or an attached folder) containing `path`. */
    private owningRootOf(path: string): string | null {
        const candidates = [
            ...(this.libraryRoot ? [this.libraryRoot] : []),
            ...this.folders.map((f) => f.path),
        ];
        return resolveOwningRoot(path, candidates);
    }

    private isUnderAnyRoot(path: string): boolean {
        return this.owningRootOf(path) !== null;
    }

    private isRootAvailableFor(path: string): boolean {
        const owner = this.owningRootOf(path);
        if (!owner) return false;
        if (this.libraryRoot && pathsEqual(owner, this.libraryRoot)) return true;
        const folder = this.folders.find((f) => pathsEqual(f.path, owner));
        return folder ? folder.available : false;
    }

    // ------------------------------------------------------------------
    // Wiring
    // ------------------------------------------------------------------

    private bindControls(): void {
        document.getElementById('filesToggle')?.addEventListener('click', () => this.toggleCollapsed());
        document.getElementById('filesNewFile')?.addEventListener('click', () => void this.newFile(this.activeDir()));
        document.getElementById('filesNewFolder')?.addEventListener('click', () => void this.newFolder(this.activeDir()));
        document.getElementById('filesRefresh')?.addEventListener('click', () => void this.refreshRoot());
        document.getElementById('filesAddFolder')?.addEventListener('click', () => void this.promptAddFolder());
    }

    /**
     * Pick where new files/folders from the toolbar should land:
     * the open file's parent directory when under any available root, else the
     * focused or first expanded available root, falling back to `libraryRoot`.
     */
    private activeDir(): string {
        if (this.activePath && this.isRootAvailableFor(this.activePath)) {
            return parentDirOf(this.activePath);
        }
        if (this.lastSelectedRoot && this.isRootAvailableFor(this.lastSelectedRoot)) {
            return this.lastSelectedRoot;
        }
        const availableRoots = [
            ...(this.libraryRoot ? [this.libraryRoot] : []),
            ...this.folders.filter((f) => f.available).map((f) => f.path),
        ];
        const firstExpanded = availableRoots.find((r) => this.expanded.has(r));
        return firstExpanded ?? this.libraryRoot;
    }

    private bindFileEvents(): void {
        document.addEventListener('file:changed', ((e: CustomEvent) => {
            this.activePath = e.detail?.path ?? null;
            this.dirty = !!e.detail?.dirty;
            if (this.activePath) {
                const owner = this.owningRootOf(this.activePath);
                if (owner) this.lastSelectedRoot = owner;
            }
            this.updateActiveHighlight();
            this.updateRootLabel();
        }) as EventListener);
    }

    private updateActiveHighlight(): void {
        if (!this.treeEl) return;
        const rows = this.treeEl.querySelectorAll<HTMLElement>('.file-tree-row');
        rows.forEach(r => {
            r.classList.remove('active', 'dirty');
            if (r.dataset.path === this.activePath && r.dataset.isDir === '0') {
                r.classList.add('active');
                if (this.dirty) rowMarkDirty(r);
            }
        });
    }
}

function rowMarkDirty(row: HTMLElement): void {
    row.classList.add('dirty');
}

// ------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------

function cssEscape(s: string): string {
    if (typeof (window as any).CSS?.escape === 'function') {
        return (window as any).CSS.escape(s);
    }
    return s.replace(/["\\]/g, '\\$&');
}

function trimTrailingSep(p: string): string {
    if (p === '/' || p === '\\' || /^[A-Za-z]:[\\/]$/.test(p)) return p;
    return p.replace(/[\\/]+$/, '');
}

export function pathsEqual(a: string, b: string): boolean {
    return trimTrailingSep(a) === trimTrailingSep(b);
}

export function isSameOrWithin(root: string, candidate: string): boolean {
    if (!root || !candidate) return false;
    const r = trimTrailingSep(root);
    const c = trimTrailingSep(candidate);
    if (c === r) return true;
    if (r.endsWith('/') || r.endsWith('\\')) return c.startsWith(r);
    return c.startsWith(r + '/') || c.startsWith(r + '\\');
}

export function resolveOwningRoot(path: string, roots: readonly string[]): string | null {
    if (!path) return null;
    let best: string | null = null;
    for (const root of roots) {
        if (isSameOrWithin(root, path)) {
            const normLen = trimTrailingSep(root).length;
            if (!best || normLen > trimTrailingSep(best).length) {
                best = root;
            }
        }
    }
    return best;
}

function join(parent: string, name: string): string {
    const sep = parent.includes('\\') && !parent.includes('/') ? '\\' : '/';
    return parent.endsWith(sep) ? `${parent}${name}` : `${parent}${sep}${name}`;
}

export function parentDirOf(path: string): string {
    const clean = trimTrailingSep(path);
    const idx = Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\'));
    if (idx < 0) return clean;
    if (idx === 0) return clean[0];
    if (idx === 2 && /^[A-Za-z]:/.test(clean)) return clean.slice(0, 3);
    return clean.slice(0, idx);
}

/** The extension, lowercased: `toml` for `a.show.toml`, '' for none. */
function extOf(name: string): string {
    return /\.([^.\\/]+)$/.exec(name)?.[1].toLowerCase() ?? '';
}

/** Songs (`.strudel`, `.js`) and shows (`.show.toml`) keep their name; anything else becomes a song. */
function withFileExt(name: string): string {
    return /\.(strudel|js)$/i.test(name) || isShowPath(name) ? name : `${name}.strudel`;
}

export function depthFromRoot(path: string, root: string): number {
    if (!root || pathsEqual(path, root)) return 0;
    const r = trimTrailingSep(root);
    const p = trimTrailingSep(path);
    const rel = p.startsWith(r) ? p.slice(r.length) : p;
    return rel.split(/[\\/]/).filter(Boolean).length;
}

function folderSvg(): string {
    return `<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>`;
}

function fileSvg(): string {
    return `<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>`;
}

export const fileExplorer = new FileExplorer();
window.fileExplorer = fileExplorer;
