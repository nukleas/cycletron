/**
 * About modal — shows app metadata, AGPL-3.0 Corresponding Source links, and
 * bundled third-party audio license notices on both desktop and `/play`.
 * Triggered by Help → About, the `/play` header's "Source & Licenses" button,
 * and the palette's "About Cycletron".
 */

import {invoke, isTauri} from './tauri.js';
import {checkForUpdates} from './updater.js';
import type {AppInfo} from './types/tauri-commands.js';
import {dismissibleModal} from './modal-utils.js';
import {openExternal} from './external-link.js';
import {helpModal} from './help-modal.js';

const WEB_FALLBACK_VERSION = '0.1.0';

export class AboutModal {
    private root: HTMLElement | null = null;
    private versionEl: HTMLElement | null = null;
    private identifierEl: HTMLElement | null = null;
    private tauriEl: HTMLElement | null = null;
    private inited = false;
    private cleanup: (() => void) | null = null;

    init(): void {
        if (this.inited) return;
        this.root = document.getElementById('aboutModal');
        if (!this.root) return;
        this.versionEl = document.getElementById('aboutVersion');
        this.identifierEl = document.getElementById('aboutIdentifier');
        this.tauriEl = document.getElementById('aboutTauri');

        document.getElementById('webAboutBtn')?.addEventListener('click', () => {
            void this.open();
        });
        document.getElementById('aboutGuideBtn')?.addEventListener('click', () => {
            this.close();
            helpModal.open('guide');
        });
        document.getElementById('aboutDialectBtn')?.addEventListener('click', () => {
            this.close();
            helpModal.open('dialect');
        });
        document.getElementById('aboutWhatsNewBtn')?.addEventListener('click', () => {
            this.close();
            helpModal.open('changes');
        });
        document.getElementById('aboutDocsBtn')?.addEventListener('click', () => {
            void openExternal('https://strudel.cc/learn/');
        });
        const updatesBtn = document.getElementById('aboutCheckUpdates');
        if (updatesBtn) {
            updatesBtn.hidden = !isTauri;
            updatesBtn.addEventListener('click', () => {
                this.close();
                void checkForUpdates(true);
            });
        }
        this.root.addEventListener('click', (e) => {
            if (!isTauri) return;
            const link = (e.target as HTMLElement).closest('a[href]') as HTMLAnchorElement | null;
            if (!link) return;
            const href = link.getAttribute('href') ?? '';
            if (href.startsWith('https://') || href.startsWith('http://')) {
                e.preventDefault();
                void openExternal(href);
            }
        });
        this.inited = true;
    }

    async open(): Promise<void> {
        this.init();
        if (!this.root) return;
        await this.populate();
        this.root.hidden = false;
        this.cleanup = dismissibleModal(this.root, () => this.close());
    }

    close(): void {
        if (!this.root) return;
        this.root.hidden = true;
        this.cleanup?.();
        this.cleanup = null;
    }

    private async populate(): Promise<void> {
        if (!isTauri) {
            this.set(this.versionEl, WEB_FALLBACK_VERSION);
            this.set(this.identifierEl, 'cycletron.naderlabs.io/play');
            this.set(this.tauriEl, 'Web');
            return;
        }
        try {
            const info = await invoke<AppInfo>('get_app_info');
            this.set(this.versionEl, info.version);
            this.set(this.identifierEl, info.identifier);
            this.set(this.tauriEl, info.tauri_version);
        } catch (e) {
            console.warn('[about] get_app_info failed:', e);
            this.set(this.versionEl, WEB_FALLBACK_VERSION);
            this.set(this.identifierEl, 'unknown');
            this.set(this.tauriEl, 'unknown');
        }
    }

    private set(el: HTMLElement | null, text: string): void {
        if (el) el.textContent = text;
    }
}

export const aboutModal = new AboutModal();
window.aboutModal = aboutModal;
