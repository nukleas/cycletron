/**
 * Samples manager: the one place for managing where sounds come from.
 *
 *   1. **Packs**: local packs under {library}/Packs/ that add banks,
 *      visualizers, songs and shows on top of the active set.
 *   2. **Sample set**: the base sounds, bundled or downloaded. The active set
 *      drives both live playback and export; switching reloads the engine.
 *
 * Browsing what's playable stays in the Sounds panel and browser.
 */

import {invoke, isTauri, listen} from './tauri.js';
import {loadLibraryPacks} from './viz/pack-loader.js';
import {dismissibleModal} from './modal-utils.js';
import {clampDescription, escapeHtml} from './html.js';
import {notify} from './notifications.js';
import {packImport} from './pack-import.js';
import {openExternal} from './external-link.js';
import {FREE_SAMPLE_SOURCES} from './sample-sources.js';
import {confirmDialog, errorDialog} from './dialog.js';
import type {PackSummary, SampleSetStatus, SampleSetProgress, SampleSetNotice, UserSettings} from './types/tauri-commands.js';

/** `3 songs`, `1 song`, or nothing for none. */
function count(n: number, noun: string): string[] {
    return n ? [`${n} ${noun}${n === 1 ? '' : 's'}`] : [];
}

/** Name and meta on one line, the detail behind a disclosure. */
function rowInfo(name: string, meta: string, detail: string[]): HTMLDetailsElement {
    const info = document.createElement('details');
    info.className = 'smp-info';
    info.innerHTML =
        `<summary><span class="smp-name">${escapeHtml(name)}</span>` +
        `<span class="smp-meta">${escapeHtml(meta)}</span></summary>` +
        detail.map((line) => `<p class="smp-detail">${escapeHtml(line)}</p>`).join('');
    return info;
}

function inlineButton(label: string, onClick: () => void): HTMLButtonElement {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'prefs-inline-btn';
    btn.textContent = label;
    btn.addEventListener('click', onClick);
    return btn;
}

/** Switch the active sample set and reload the audio stack with it. */
export async function switchSampleSet(setId: string): Promise<void> {
    const settings = await invoke<UserSettings>('get_user_settings');
    if (settings.samples?.active === setId) return;
    settings.samples = {active: setId};
    await invoke<void>('set_user_settings', {settings});
    await window.strudelApp?.reloadSampleSet?.();
    document.dispatchEvent(new CustomEvent('sounds:changed'));
}

export class SamplesModal {
    private root: HTMLElement | null = null;
    private setListEl: HTMLElement | null = null;
    private packsListEl: HTMLElement | null = null;
    private packsEmptyEl: HTMLElement | null = null;
    private packs: PackSummary[] = [];
    /** The running download. The backend allows one at a time. */
    private download: {set: string; text: string; pct: number} | null = null;
    private inited = false;
    private cleanup: (() => void) | null = null;

    init(): void {
        if (this.inited) return;
        this.root = document.getElementById('samplesModal');
        if (!this.root) return;
        this.setListEl = document.getElementById('samplesSetList');
        this.packsListEl = document.getElementById('packsList');
        this.packsEmptyEl = document.getElementById('packsEmpty');

        document.getElementById('packsOpenFolder')?.addEventListener('click', () => {
            void this.openFolder();
        });
        document.getElementById('packsImportFolder')?.addEventListener('click', () => {
            void packImport.openFolderPicker();
        });
        document.getElementById('packsImportZip')?.addEventListener('click', () => {
            void packImport.openZipPicker();
        });

        this.renderSources();

        if (isTauri) {
            void listen<SampleSetProgress>('sample-set-progress', (event) => {
                const p = event.payload;
                if (this.download?.set !== p.set) return;
                this.download.text = `${p.done}/${p.total}`;
                this.download.pct = p.total > 0 ? Math.round((p.done / p.total) * 100) : 0;
                this.paintDownload();
            });

            // A source can finish having skipped files upstream no longer has.
            // The set is usable, so this is a note rather than an error — but
            // silently dropping banks would leave the user hunting for a kit
            // that never arrived.
            void listen<SampleSetNotice>('sample-set-notice', (event) => {
                const n = event.payload;
                const banks = n.droppedBanks.length
                    ? ` Unavailable upstream: ${n.droppedBanks.join(', ')}.`
                    : '';
                notify(
                    'Sample set incomplete',
                    `${n.source}: ${n.missing} of ${n.total} files are gone from the source.${banks}`,
                );
            });
        }
        this.inited = true;
    }

    /** Links only: Cycletron does not ship any of this audio. */
    private renderSources(): void {
        document.getElementById('samplesSources')?.replaceChildren(
            ...FREE_SAMPLE_SOURCES.map((src) => {
                const btn = inlineButton(`${src.name} ↗`, () => void openExternal(src.url));
                btn.dataset.tooltip = src.license;
                return btn;
            }),
        );
    }

    async open(): Promise<void> {
        this.init();
        if (!this.root) return;
        await Promise.all([this.refreshSets(), this.refreshPacks()]);
        this.root.hidden = false;
        this.cleanup = dismissibleModal(this.root, () => this.close());
    }

    close(): void {
        if (!this.root) return;
        this.root.hidden = true;
        this.cleanup?.();
        this.cleanup = null;
    }

    // -- Sample sets ---------------------------------------------------------

    private async refreshSets(): Promise<void> {
        const container = this.setListEl;
        if (!isTauri || !container) return;
        let sets: SampleSetStatus[];
        let active = 'cycletron';
        try {
            const settings = await invoke<UserSettings>('get_user_settings');
            active = settings.samples?.active ?? 'cycletron';
            sets = await invoke<SampleSetStatus[]>('list_sample_sets');
        } catch (e) {
            console.warn('[samples] list_sample_sets failed:', e);
            return;
        }
        container.replaceChildren(...sets.map((set) => this.setRow(set, sets, active)));
        this.paintDownload();
    }

    /** One set: its name and size, and the one thing you can do with it. */
    private setRow(set: SampleSetStatus, sets: SampleSetStatus[], active: string): HTMLElement {
        const isActive = set.id === active;
        const downloading = this.download?.set === set.id;
        const size = set.ready && set.bytes ? `${(set.bytes / (1024 * 1024)).toFixed(0)} MB` : '';

        const row = document.createElement('div');
        row.className = 'smp-row';
        row.dataset.set = set.id;
        if (isActive) row.dataset.state = 'active';

        const info = rowInfo(set.label, isActive ? ['in use', size].filter(Boolean).join(' · ') : size, [set.description]);
        row.append(info);

        if (downloading) {
            const bar = document.createElement('div');
            bar.className = 'snd-progress';
            bar.innerHTML = '<div class="snd-progress-fill"></div>';
            row.append(bar);
            return row;
        }
        if (!set.ready) {
            const get = inlineButton('Download', () => void this.downloadSet(set));
            get.disabled = this.download !== null;
            row.append(get);
            return row;
        }
        if (isActive) return row;

        row.append(inlineButton('Use', () => void this.useSet(set.id)));
        // Deleting keeps what the active set plays from, so offer it only when
        // something would go.
        const inUse = new Set(sets.find((s) => s.id === active)?.sources ?? []);
        const goes = set.sources.filter((url) => !inUse.has(url));
        if (goes.length) {
            const alsoLost = sets.filter(
                (s) => s.id !== set.id && s.ready && s.sources.some((url) => goes.includes(url)),
            );
            const remove = inlineButton('Delete download', () => void this.removeSet(set, alsoLost));
            remove.disabled = this.download !== null;
            info.append(remove);
        }
        return row;
    }

    /** Write the running download's progress into its row, if it is on screen. */
    private paintDownload(): void {
        const d = this.download;
        if (!d) return;
        const row = this.setListEl?.querySelector<HTMLElement>(`[data-set="${CSS.escape(d.set)}"]`);
        const meta = row?.querySelector('.smp-meta');
        const fill = row?.querySelector<HTMLElement>('.snd-progress-fill');
        if (meta) meta.textContent = `downloading ${d.text}`;
        if (fill) fill.style.width = `${d.pct}%`;
    }

    private async useSet(setId: string): Promise<void> {
        try {
            await switchSampleSet(setId);
        } catch (e) {
            await errorDialog(`Could not switch sample set:\n${e}`);
        }
        await this.refreshSets();
    }

    private async downloadSet(set: SampleSetStatus): Promise<void> {
        if (this.download) return;
        this.download = {set: set.id, text: '…', pct: 0};
        await this.refreshSets();
        let error: unknown = null;
        try {
            await invoke<SampleSetStatus[]>('download_sample_set', {setId: set.id});
        } catch (e) {
            error = e;
        }
        this.download = null;
        await this.refreshSets();
        if (error) {
            await errorDialog(`Sample set download failed:\n${error}\n\nRun it again to resume. Finished files are kept.`);
        } else {
            void notify('Sample set ready', `${set.label} is downloaded. Choose Use to switch to it.`);
        }
    }

    private async removeSet(set: SampleSetStatus, alsoLost: SampleSetStatus[]): Promise<void> {
        const lines = [`Delete the downloaded samples for ${set.label}?`];
        if (alsoLost.length) {
            lines.push('', `These sets share samples with it and will need downloading again: ${alsoLost.map((s) => s.label).join(', ')}.`);
        }
        const ok = await confirmDialog(lines.join('\n'), {title: 'Delete sample set', okLabel: 'Delete', cancelLabel: 'Cancel', kind: 'warning'});
        if (!ok) return;
        try {
            await invoke<void>('remove_sample_set', {setId: set.id});
        } catch (e) {
            await errorDialog(`Could not delete the sample set:\n${e}`);
        }
        await this.refreshSets();
    }

    // -- Packs ---------------------------------------------------------------

    private async refreshPacks(): Promise<void> {
        if (!this.packsListEl || !this.packsEmptyEl) return;
        if (!isTauri) {
            this.packsListEl.innerHTML = '';
            this.packsEmptyEl.hidden = false;
            this.packsEmptyEl.textContent = 'Sample packs are only available in the desktop app.';
            return;
        }
        try {
            const packs = await invoke<PackSummary[]>('list_packs');
            this.packs = packs;
            if (!packs.length) {
                this.packsListEl.innerHTML = '';
                this.packsEmptyEl.hidden = false;
                this.packsEmptyEl.textContent =
                    'No packs installed. Import one, or drop a .zip or folder onto the window.';
                return;
            }
            this.packsEmptyEl.hidden = true;
            this.packsListEl.replaceChildren(...packs.map((p) => this.packRow(p)));
        } catch (e) {
            this.packsListEl.innerHTML = '';
            this.packsEmptyEl.hidden = false;
            this.packsEmptyEl.textContent = String(e);
        }
    }

    private packRow(p: PackSummary): HTMLElement {
        const modes = p.viz.flatMap((v) => v.modes);
        const meta = [
            ...count(p.banks.length, 'bank'),
            ...count(modes.length, 'visualizer'),
            ...count(p.songs.length, 'song'),
            ...count(p.shows.length, 'show'),
        ].join(' · ');
        const detail = [`${p.id} · v${p.version} · ${p.spdx}`];
        const desc = clampDescription(p.description, 240, 3);
        if (desc) detail.unshift(desc);
        if (p.banks.length) detail.push(`Banks: ${p.banks.map((b) => b.name).join(', ')}`);
        if (modes.length) detail.push(`Visualizers: ${modes.join(', ')}`);
        const unbuilt = p.viz.filter((v) => !v.built).map((v) => v.id);
        if (unbuilt.length) detail.push(`Not built: ${unbuilt.join(', ')}`);

        const row = document.createElement('div');
        row.className = 'smp-row';
        const box = document.createElement('input');
        box.type = 'checkbox';
        box.checked = p.enabled;
        box.setAttribute('aria-label', `Enable ${p.name}`);
        box.addEventListener('change', () => void this.toggle(p.id, box.checked, box));
        row.append(box, rowInfo(p.name, meta, detail));
        return row;
    }

    private async toggle(id: string, enable: boolean, checkbox: HTMLInputElement): Promise<void> {
        try {
            if (enable) {
                const pack = this.packs.find((p) => p.id === id);
                let trustViz = Boolean(pack?.viz_trusted);
                if (pack && (pack.viz?.length ?? 0) > 0 && !pack.viz_trusted) {
                    const lines = [`${pack.name} v${pack.version} (${pack.id})`];
                    const desc = clampDescription(pack.description ?? '', 240, 3);
                    if (desc) lines.push('', desc);
                    lines.push(
                        '',
                        'This pack includes visualizer code that runs inside Cycletron. Trust and enable it?',
                    );
                    const confirmed = await confirmDialog(lines.join('\n'), {
                        title: 'Trust visualizer pack',
                        okLabel: 'Trust & Enable',
                        cancelLabel: 'Cancel',
                        kind: 'warning',
                    });
                    if (!confirmed) {
                        checkbox.checked = false;
                        return;
                    }
                    trustViz = true;
                }
                const result = await invoke<{
                    id: string;
                    banks: Array<{name: string; files: string[]}>;
                    skipped: string[];
                }>('enable_pack', {id, trustViz});
                if (pack) {
                    pack.enabled = true;
                    if (trustViz) pack.viz_trusted = true;
                }
                if (result.banks.length) await window.strudelApp?.loadPackBanks?.(result.banks);
                if (result.skipped.length) {
                    console.warn('[samples] skipped core collisions:', result.skipped);
                }
                const viz = await loadLibraryPacks((pid, message) => notify('Visualizer pack failed', `${pid}: ${message}`));
                const parts = count(result.banks.length, 'bank');
                if (viz.length) parts.push(`visualizers ${viz.join(', ')} ready`);
                void notify('Pack enabled', [pack?.name ?? id, ...parts].join(' · '));
            } else {
                await invoke('disable_pack', {id});
                const pack = this.packs.find((p) => p.id === id);
                if (pack) pack.enabled = false;
                const loaded = pack && (pack.banks.length || pack.viz.length);
                void notify(
                    'Pack disabled',
                    `${pack?.name ?? id}${loaded ? ': restart to unload its banks and visualizers.' : ''}`,
                );
            }
            document.dispatchEvent(new CustomEvent('sounds:changed'));
        } catch (e) {
            checkbox.checked = !enable;
            await errorDialog(`Could not ${enable ? 'enable' : 'disable'} the pack:\n${e}`);
        }
    }

    private async openFolder(): Promise<void> {
        if (!isTauri) return;
        try {
            const dir = await invoke<string>('packs_dir');
            await invoke('reveal_in_os', {path: dir});
        } catch (e) {
            await errorDialog(`Could not open the Packs folder:\n${e}`);
        }
    }

}

export const samplesModal = new SamplesModal();
