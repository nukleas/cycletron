/**
 * Shared modal helpers. Used by About, Preferences, Command Palette, and other
 * dialogs that handle Escape, backdrop dismiss, `data-dismiss` buttons,
 * keyboard Tab focus trapping, and focus restoration uniformly.
 */

const FOCUSABLE_SELECTOR = [
    'a[href]',
    'button:not(:disabled)',
    'input:not(:disabled)',
    'select:not(:disabled)',
    'textarea:not(:disabled)',
    '[tabindex]:not([tabindex="-1"])',
].join(', ');

function visibleFocusables(root: HTMLElement): HTMLElement[] {
    return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
        (el) => !el.closest('[hidden]') && el.offsetParent !== null,
    );
}

/**
 * Wire up standard modal accessibility and dismiss behaviours on `root`:
 *   - Click any descendant carrying `data-dismiss` -> close
 *   - Click the `.app-modal-backdrop` child -> close
 *   - Press Escape while visible -> close
 *   - Trap Tab / Shift+Tab focus within `root`
 *   - Restore focus to the previously focused element when closed
 *
 * Returns a cleanup function — call it when the modal is hidden.
 */
const activeCleanups = new WeakMap<HTMLElement, () => void>();

export function dismissibleModal(root: HTMLElement, close: () => void): () => void {
    // Tear down any existing listeners on this modal root so repeated open()
    // calls can never leak capture-phase keydown or click handlers.
    activeCleanups.get(root)?.();

    const previousFocus =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;

    const onClick = (e: Event) => {
        const target = e.target as Element | null;
        if (!target) return;
        if (target.closest('[data-dismiss]') || target.matches('.app-modal-backdrop')) {
            close();
        }
    };

    const onKey = (e: KeyboardEvent) => {
        if (e.key === 'Escape') {
            e.stopPropagation();
            close();
            return;
        }
        if (e.key === 'Tab' && !root.hidden) {
            const items = visibleFocusables(root);
            if (items.length === 0) {
                e.preventDefault();
                return;
            }
            const first = items[0];
            const last = items[items.length - 1];
            const active = document.activeElement as HTMLElement | null;
            if (e.shiftKey) {
                if (!active || !root.contains(active) || active === first) {
                    e.preventDefault();
                    last.focus();
                }
            } else if (!active || !root.contains(active) || active === last) {
                e.preventDefault();
                first.focus();
            }
        }
    };

    root.addEventListener('click', onClick);
    document.addEventListener('keydown', onKey, true);
    const cleanup = () => {
        root.removeEventListener('click', onClick);
        document.removeEventListener('keydown', onKey, true);
        if (activeCleanups.get(root) === cleanup) {
            activeCleanups.delete(root);
        }
        if (
            previousFocus &&
            previousFocus.isConnected &&
            (document.activeElement === document.body || root.contains(document.activeElement))
        ) {
            previousFocus.focus({preventScroll: true});
        }
    };
    activeCleanups.set(root, cleanup);
    return cleanup;
}
