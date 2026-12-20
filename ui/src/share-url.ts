/**
 * Shareable pattern URLs for the web player (`/play/#code=<deflate-raw-base64url>`).
 * Uses the native Compression Streams API (Safari 16.4+, Chrome 109+, Firefox 113+)
 * so there are zero runtime dependencies.
 */

const HASH_PREFIX = 'code=';
const MAX_DECOMPRESSED_BYTES = 256 * 1024;

function bytesToBase64Url(bytes: Uint8Array): string {
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
        binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
    }
    return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function base64UrlToBytes(encoded: string): Uint8Array {
    const padded = encoded.replace(/-/g, '+').replace(/_/g, '/')
        + '='.repeat((4 - (encoded.length % 4)) % 4);
    const binary = atob(padded);
    const out = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) {
        out[i] = binary.charCodeAt(i);
    }
    return out;
}

async function collectStream(stream: ReadableStream<Uint8Array>, maxBytes?: number): Promise<Uint8Array> {
    const reader = stream.getReader();
    const chunks: Uint8Array[] = [];
    let total = 0;
    for (;;) {
        const {done, value} = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (maxBytes !== undefined && total > maxBytes) {
            await reader.cancel();
            throw new Error('Shared pattern exceeds maximum size');
        }
        chunks.push(value);
    }
    const out = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) {
        out.set(c, offset);
        offset += c.byteLength;
    }
    return out;
}

/** Compress pattern text into a URL-safe base64url token. */
export async function encodeSharedCode(code: string): Promise<string> {
    const input = new TextEncoder().encode(code);
    const cs = new CompressionStream('deflate-raw');
    const writer = cs.writable.getWriter();
    const writePromise = writer.write(input).then(() => writer.close());
    const [compressed] = await Promise.all([collectStream(cs.readable), writePromise]);
    return bytesToBase64Url(compressed);
}

/** Decode a URL hash (e.g. `#code=...`) back into pattern text, or null if absent/invalid. */
export async function readSharedCode(hash: string): Promise<string | null> {
    const raw = hash.startsWith('#') ? hash.slice(1) : hash;
    if (!raw.startsWith(HASH_PREFIX)) return null;
    const token = raw.slice(HASH_PREFIX.length);
    if (!token) return null;
    try {
        const compressed = base64UrlToBytes(token);
        const ds = new DecompressionStream('deflate-raw');
        const writer = ds.writable.getWriter();
        // Copy into a plain ArrayBuffer-backed view so TS's BufferSource check is satisfied.
        const copy = new Uint8Array(compressed.byteLength);
        copy.set(compressed);
        const writePromise = writer.write(copy).then(() => writer.close());
        const [decompressed] = await Promise.all([
            collectStream(ds.readable, MAX_DECOMPRESSED_BYTES),
            writePromise,
        ]);
        return new TextDecoder().decode(decompressed);
    } catch {
        return null;
    }
}

/** Build a shareable URL for `code` against `baseUrl`, dropping any `?open=` query. */
export async function buildShareUrl(code: string, baseUrl: string): Promise<string> {
    const url = new URL(baseUrl);
    url.search = '';
    url.hash = `${HASH_PREFIX}${await encodeSharedCode(code)}`;
    return url.toString();
}
