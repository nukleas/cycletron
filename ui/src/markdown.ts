/**
 * Cyberpunk-themed markdown rendering for AI chat messages.
 *
 * Split into two passes so streaming stays cheap:
 * - renderMarkdownToHtml() is the plain CommonMark parse, safe to call on
 *   every streamed chunk (including incomplete/partial markdown).
 * - enhanceCodeBlocks() is a DOM post-pass (syntax highlighting + copy
 *   button) that should only run once, on settled/final content.
 */
import {Marked} from 'marked';
import {escapeHtml} from './html.js';
import {highlightJsToHtml, isHighlightableLang} from './code-highlight.js';

const ALLOWED_LINK_PROTOCOLS = new Set(['http:', 'https:', 'mailto:']);
const EXTERNAL_IMAGE_PROTOCOLS = new Set(['http:', 'https:']);

function resolveBaseHref(): string {
    if (typeof window !== 'undefined' && window.location?.href) {
        return window.location.href;
    }
    if (typeof location !== 'undefined' && location?.href) {
        return location.href;
    }
    return 'https://cycletron.local/';
}

function sanitizeHref(href: string): string | null {
    try {
        const url = new URL(href, resolveBaseHref());
        return ALLOWED_LINK_PROTOCOLS.has(url.protocol) ? href : null;
    } catch {
        return null;
    }
}

function sanitizeExternalImageLink(href: string): string | null {
    try {
        const trimmed = href.trim();
        if (!trimmed) return null;
        const url = new URL(trimmed, resolveBaseHref());
        return EXTERNAL_IMAGE_PROTOCOLS.has(url.protocol) ? url.href : null;
    } catch {
        return null;
    }
}

function hasControlChars(s: string): boolean {
    for (let i = 0; i < s.length; i++) {
        const code = s.charCodeAt(i);
        if (code <= 0x1f || code === 0x7f) return true;
    }
    return false;
}

function sanitizeDocImageSrc(href: string): string | null {
    const trimmed = href.trim();
    if (!trimmed || hasControlChars(trimmed)) return null;
    if (/^data:image\//i.test(trimmed)) return trimmed;
    if (/^blob:/i.test(trimmed)) return trimmed;
    // Reject protocol-relative (`//host/...`) and any explicit URL scheme (`http:`, `javascript:`, `data:text/...`).
    if (trimmed.startsWith('//') || /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmed)) return null;
    return trimmed;
}

const md = new Marked({
    renderer: {
        // Marked renders raw HTML found in the source verbatim by default —
        // assistant text is LLM output, not fully trusted, so escape it.
        html({text}) {
            return escapeHtml(text);
        },
        link({href, title, tokens}) {
            const label = this.parser.parseInline(tokens);
            const safeHref = sanitizeHref(href);
            if (!safeHref) return label;
            const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
            return `<a href="${escapeHtml(safeHref)}"${titleAttr} rel="noopener">${label}</a>`;
        },
        image({href, title, text}) {
            // Never auto-load external images in untrusted LLM replies or release notes:
            // automatic GET requests allow prompt-injected markdown to exfiltrate buffer text.
            const label = escapeHtml(text ? `[image: ${text}]` : '[image]');
            const safeHref = sanitizeExternalImageLink(href);
            if (!safeHref) return label;
            const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
            return `<a href="${escapeHtml(safeHref)}"${titleAttr} rel="noopener" target="_blank">${label}</a>`;
        },
        codespan({text}) {
            return `<code class="ai-inline-code">${escapeHtml(text)}</code>`;
        },
        code({text, lang}) {
            const language = (lang || '').trim();
            return `<pre class="ai-code-block" data-lang="${escapeHtml(language)}"><code>${escapeHtml(text)}</code></pre>`;
        },
    },
});

/** `Key reference` → `doc-key-reference`, as GitHub makes heading anchors. */
function anchor(text: string): string {
    return `doc-${text.toLowerCase().replace(/<[^>]*>/g, '').replace(/[^\w\- ]/g, '').trim().replace(/ /g, '-')}`;
}

// A doc shipped with the app (Help pages): headings get anchors and `#` links
// jump to them, while raw HTML is still escaped and images are restricted to local/data/blob URLs.
const docs = new Marked({
    renderer: {
        html({text}) {
            return escapeHtml(text);
        },
        heading({tokens, depth}) {
            const html = this.parser.parseInline(tokens);
            return `<h${depth} id="${anchor(html)}" class="doc-h${depth}">${html}</h${depth}>`;
        },
        link({href, title, tokens}) {
            const label = this.parser.parseInline(tokens);
            if (href.startsWith('#')) return `<a href="#" data-doc-anchor="doc-${escapeHtml(href.slice(1))}">${label}</a>`;
            const safeHref = sanitizeHref(href);
            if (!safeHref) return label;
            const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
            return `<a href="${escapeHtml(safeHref)}"${titleAttr} rel="noopener" target="_blank">${label}</a>`;
        },
        image({href, title, text}) {
            const safeSrc = sanitizeDocImageSrc(href);
            if (!safeSrc) return escapeHtml(text ? `[image: ${text}]` : '[image]');
            const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
            return `<img src="${escapeHtml(safeSrc)}" alt="${escapeHtml(text || '')}"${titleAttr}>`;
        },
        code({text}) {
            return `<pre class="help-code"><code>${escapeHtml(text)}</code></pre>`;
        },
    },
});

export function renderDocToHtml(text: string): string {
    return docs.parse(text, {async: false});
}

export function renderMarkdownToHtml(text: string): string {
    try {
        return md.parse(text, {async: false});
    } catch {
        return `<p>${escapeHtml(text)}</p>`;
    }
}

export function enhanceCodeBlocks(container: HTMLElement): void {
    container.querySelectorAll<HTMLPreElement>('pre.ai-code-block').forEach((pre) => {
        const codeEl = pre.querySelector('code');
        if (!codeEl) return;
        if (isHighlightableLang(pre.dataset.lang)) {
            codeEl.innerHTML = highlightJsToHtml(codeEl.textContent ?? '');
        }
        attachCopyButton(pre, codeEl);
    });
}

function attachCopyButton(pre: HTMLElement, codeEl: HTMLElement): void {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'ai-code-copy-btn';
    btn.textContent = 'Copy';
    btn.addEventListener('click', async () => {
        try {
            await navigator.clipboard.writeText(codeEl.textContent ?? '');
            flashCopyBtn(btn, 'Copied!');
        } catch {
            flashCopyBtn(btn, 'Failed');
        }
    });
    pre.appendChild(btn);
}

function flashCopyBtn(btn: HTMLButtonElement, label: string): void {
    const original = btn.textContent;
    btn.textContent = label;
    btn.classList.add('ai-code-copy-btn--flash');
    setTimeout(() => {
        btn.textContent = original;
        btn.classList.remove('ai-code-copy-btn--flash');
    }, 1500);
}
