/**
 * Simplify Syntax modal — interactive options + live preview for Strudel syntax
 * simplification (`*N`, `!N`, `@N`, `<…>` bar/period folding, `a .. b` ranges,
 * Euclidean `(k,n,rot)`, method-chain cleanup, shared `.bank()` factoring, and
 * `.adsr("a:d:s:r")` compaction).
 *
 * Works identically in desktop (Tauri) and web (`/play`) builds, applying edits
 * as a single undoable CodeMirror transaction.
 */

import {dismissibleModal} from './modal-utils.js';
import {
    applySimplifications,
    findSimplifications,
    focusedDiffPreview,
    loadSimplifyOptions,
    saveSimplifyOptions,
    type SimplifyEdit,
    type SimplifyOptions,
} from './syntax-simplify.js';

const RULE_BADGE_LABELS: Record<SimplifyEdit['rule'], string> = {
    repeats: 'repeat',
    slowcat: 'slowcat',
    range: 'range',
    euclid: 'euclid',
    scale: 'scale',
    combinator: 'cat',
    'bank-factor': 'bank',
    'identity-call': 'no-op',
    'dead-control': 'dead',
    'duplicate-control': 'override',
    adsr: 'adsr',
};

function getEditor() {
    return window.strudelApp?.editor ?? null;
}

class SimplifyModal {
    private root: HTMLElement | null = null;
    private listEl: HTMLElement | null = null;
    private countEl: HTMLElement | null = null;
    private applyBtn: HTMLButtonElement | null = null;
    private cleanup: (() => void) | null = null;
    private inited = false;

    private opts: SimplifyOptions = loadSimplifyOptions();
    private currentCode = '';
    private currentEdits: SimplifyEdit[] = [];
    private selectedIndices = new Set<number>();

    // Option checkboxes
    private chkRepeats: HTMLInputElement | null = null;
    private chkSlowcat: HTMLInputElement | null = null;
    private chkRanges: HTMLInputElement | null = null;
    private chkChains: HTMLInputElement | null = null;
    private chkEuclid: HTMLInputElement | null = null;
    private chkAdsr: HTMLInputElement | null = null;
    private chkScales: HTMLInputElement | null = null;
    private chkLiveHints: HTMLInputElement | null = null;

    init(): void {
        if (this.inited) return;
        this.root = document.getElementById('simplifyModal');
        if (!this.root) return;

        this.listEl = document.getElementById('simplifyList');
        this.countEl = document.getElementById('simplifyCount');
        this.applyBtn = document.getElementById('simplifyApply') as HTMLButtonElement | null;

        this.chkRepeats = document.getElementById('simplifyOptRepeats') as HTMLInputElement | null;
        this.chkSlowcat = document.getElementById('simplifyOptSlowcat') as HTMLInputElement | null;
        this.chkRanges = document.getElementById('simplifyOptRanges') as HTMLInputElement | null;
        this.chkChains = document.getElementById('simplifyOptChains') as HTMLInputElement | null;
        this.chkEuclid = document.getElementById('simplifyOptEuclid') as HTMLInputElement | null;
        this.chkAdsr = document.getElementById('simplifyOptAdsr') as HTMLInputElement | null;
        this.chkScales = document.getElementById('simplifyOptScales') as HTMLInputElement | null;
        this.chkLiveHints = document.getElementById('simplifyOptLiveHints') as HTMLInputElement | null;

        const onOptionChange = () => {
            this.readCheckboxes();
            saveSimplifyOptions(this.opts);
            getEditor()?.refreshLintNow();
            this.recompute();
        };

        for (const chk of [
            this.chkRepeats,
            this.chkSlowcat,
            this.chkRanges,
            this.chkChains,
            this.chkEuclid,
            this.chkAdsr,
            this.chkScales,
            this.chkLiveHints,
        ]) {
            chk?.addEventListener('change', onOptionChange);
        }

        this.applyBtn?.addEventListener('click', () => this.applySelected());
        document.getElementById('simplifyBtn')?.addEventListener('click', () => this.open());

        this.inited = true;
    }

    open(): void {
        if (!this.inited) this.init();
        if (!this.root) return;

        this.opts = loadSimplifyOptions();
        this.syncCheckboxes();
        this.recompute();

        this.root.hidden = false;
        this.cleanup?.();
        this.cleanup = dismissibleModal(this.root, () => this.close());
    }

    close(): void {
        if (!this.root) return;
        this.root.hidden = true;
        this.cleanup?.();
        this.cleanup = null;
    }

    private syncCheckboxes(): void {
        if (this.chkRepeats) this.chkRepeats.checked = this.opts.repeats;
        if (this.chkSlowcat) this.chkSlowcat.checked = this.opts.slowcat;
        if (this.chkRanges) this.chkRanges.checked = this.opts.ranges;
        if (this.chkChains) this.chkChains.checked = this.opts.chains;
        if (this.chkEuclid) this.chkEuclid.checked = this.opts.euclid;
        if (this.chkAdsr) this.chkAdsr.checked = this.opts.adsr;
        if (this.chkScales) this.chkScales.checked = this.opts.scales;
        if (this.chkLiveHints) this.chkLiveHints.checked = this.opts.liveHints;
    }

    private readCheckboxes(): void {
        this.opts = {
            repeats: this.chkRepeats?.checked ?? true,
            slowcat: this.chkSlowcat?.checked ?? true,
            ranges: this.chkRanges?.checked ?? true,
            chains: this.chkChains?.checked ?? true,
            euclid: this.chkEuclid?.checked ?? false,
            adsr: this.chkAdsr?.checked ?? false,
            scales: this.chkScales?.checked ?? false,
            liveHints: this.chkLiveHints?.checked ?? false,
        };
    }

    private recompute(): void {
        const editor = getEditor();
        const code = editor?.getCode() ?? '';
        this.currentCode = code;
        this.currentEdits = code ? findSimplifications(code, this.opts) : [];
        this.selectedIndices = new Set(this.currentEdits.map((_, idx) => idx));
        this.renderList();
    }

    private computeLineStarts(code: string): number[] {
        const starts = [0];
        for (let i = 0; i < code.length; i++) {
            if (code.charCodeAt(i) === 10) starts.push(i + 1);
        }
        return starts;
    }

    private lineForOffset(starts: number[], offset: number): number {
        let lo = 0;
        let hi = starts.length - 1;
        while (lo < hi) {
            const mid = (lo + hi + 1) >> 1;
            if (starts[mid] <= offset) lo = mid;
            else hi = mid - 1;
        }
        return lo + 1;
    }

    private renderList(): void {
        if (!this.listEl) return;
        this.listEl.replaceChildren();

        if (this.currentEdits.length === 0) {
            const empty = document.createElement('div');
            empty.className = 'simplify-empty';
            empty.textContent = 'No simplifications found with the selected options — this pattern is already concise.';
            this.listEl.appendChild(empty);
            this.updateFooter();
            return;
        }

        const lineStarts = this.computeLineStarts(this.currentCode);

        this.currentEdits.forEach((edit, idx) => {
            const row = document.createElement('label');
            row.className = 'simplify-row';

            const chk = document.createElement('input');
            chk.type = 'checkbox';
            chk.checked = this.selectedIndices.has(idx);
            chk.addEventListener('change', () => {
                if (chk.checked) this.selectedIndices.add(idx);
                else this.selectedIndices.delete(idx);
                this.updateFooter();
            });

            const lineEl = document.createElement('span');
            lineEl.className = 'simplify-line';
            lineEl.textContent = `L${this.lineForOffset(lineStarts, edit.from)}`;

            const badge = document.createElement('span');
            badge.className = 'simplify-badge';
            badge.textContent = RULE_BADGE_LABELS[edit.rule];

            const diff = document.createElement('div');
            diff.className = 'simplify-diff';

            const preview = edit.after
                ? focusedDiffPreview(edit.before, edit.after, 52)
                : {before: edit.before.trim().split(/\s+/).join(' '), after: ''};

            let afterText = preview.after || '(removed)';
            if (edit.rule === 'scale' && preview.after.endsWith('…')) {
                const scaleTail = edit.after.match(/\.scale\("[^"]+"\)$/);
                if (scaleTail && !preview.after.includes(scaleTail[0])) {
                    afterText = `${preview.after}${scaleTail[0]}`;
                }
            }

            const before = document.createElement('code');
            before.className = 'simplify-before';
            before.textContent = preview.before;
            before.title = edit.before;

            const arrow = document.createElement('span');
            arrow.className = 'simplify-arrow';
            arrow.textContent = '→';

            const after = document.createElement('code');
            after.className = 'simplify-after';
            after.textContent = afterText;
            after.title = edit.after || '(removed)';

            diff.append(before, arrow, after);
            row.append(chk, lineEl, badge, diff);
            this.listEl?.appendChild(row);
        });

        this.updateFooter();
    }

    private updateFooter(): void {
        const total = this.currentEdits.length;
        const selected = this.selectedIndices.size;
        if (this.countEl) {
            this.countEl.textContent =
                total === 0
                    ? '0 changes'
                    : `${selected} of ${total} simplification${total === 1 ? '' : 's'} selected (⌘Z to undo)`;
        }
        if (this.applyBtn) {
            this.applyBtn.disabled = selected === 0;
            this.applyBtn.textContent = selected > 0 ? `Apply (${selected})` : 'Apply';
        }
    }

    private applySelected(): void {
        const editor = getEditor();
        if (!editor || this.selectedIndices.size === 0) return;

        // If every edit is selected, run multi-pass `applySimplifications` via a
        // single full-range replacement when pass 2+ finds chained simplifications;
        // otherwise apply the exact selected spans so untouched regions stay intact.
        const selectedEdits = this.currentEdits.filter((_, idx) => this.selectedIndices.has(idx));
        if (selectedEdits.length === this.currentEdits.length) {
            const current = editor.getCode();
            const {code: multiPass} = applySimplifications(current, this.opts);
            let singlePass = '';
            let pos = 0;
            for (const e of selectedEdits) {
                singlePass += current.slice(pos, e.from) + e.after;
                pos = e.to;
            }
            singlePass += current.slice(pos);

            if (multiPass !== singlePass) {
                editor.applyChanges([{from: 0, to: current.length, insert: multiPass}]);
                this.close();
                return;
            }
        }

        editor.applyChanges(
            selectedEdits.map((e) => ({
                from: e.from,
                to: e.to,
                insert: e.after,
            })),
        );
        this.close();
    }
}

export const simplifyModal = new SimplifyModal();

/**
 * Immediate 1-shot simplification using the user's saved `SimplifyOptions`
 * (invocable from the Command Palette). Returns the number of edits applied.
 */
export function simplifyEditorNow(): number {
    const editor = getEditor();
    if (!editor) throw new Error('The editor is still loading — try again in a moment.');
    const current = editor.getCode();
    if (!current.trim()) return 0;
    const opts = loadSimplifyOptions();
    const {code, applied} = applySimplifications(current, opts);
    if (applied > 0 && code !== current) {
        editor.applyChanges([{from: 0, to: current.length, insert: code}]);
    }
    return applied;
}
