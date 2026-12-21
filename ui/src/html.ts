/** Shared HTML escaping — safe for text content and quoted attribute values. */
export function escapeHtml(s: string): string {
    return s
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
}

/**
 * Clamp untrusted multi-line metadata (such as pack descriptions) to at most
 * `maxChars` characters and `maxLines` lines so modal warnings stay in view.
 */
export function clampDescription(text: string, maxChars: number, maxLines: number): string {
    const normalized = text.replace(/\r\n?/g, '\n').trim();
    if (!normalized) return '';
    const lines = normalized.split('\n');
    const lineTruncated = lines.length > maxLines;
    let out = lines.slice(0, maxLines).join('\n');
    const charTruncated = out.length > maxChars;
    if (charTruncated) {
        out = out.slice(0, Math.max(0, maxChars - 1)).trimEnd();
    } else if (lineTruncated && out.length >= maxChars) {
        out = out.slice(0, Math.max(0, maxChars - 1)).trimEnd();
    }
    if (lineTruncated || charTruncated) {
        out = `${out}…`;
    }
    return out;
}
