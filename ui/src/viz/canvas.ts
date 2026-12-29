/**
 * Canvas 2D context options for surfaces read back with `getImageData()`.
 *
 * Chromium (Playwright seam tests and Windows WebView2) starts a canvas on the
 * GPU and silently demotes it to CPU after repeated readbacks, shifting pixels
 * mid-render and breaking chunk-seam determinism; passing `willReadFrequently:
 * true` keeps it on the CPU from frame 0.
 *
 * macOS WebKit (`WKWebView`) has the opposite failure: `willReadFrequently:
 * true` forces CPU rasterization inside the shared `com.apple.WebKit.GPU`
 * process, where multiple concurrent render windows corrupt each other's
 * color/alpha state mid-draw (bright staticy scanline bands and recolored or
 * stippled strokes) and run ~3–5× slower. Keeping `willReadFrequently: false`
 * on macOS WebKit stays GPU-backed, bit-identical across concurrent windows
 * and chunk seams, and avoids the shared-state race.
 */
export function preferCpuCanvas2d(
    userAgent = typeof navigator !== 'undefined' ? navigator.userAgent : '',
): boolean {
    const isMacWebKit = /Macintosh|Mac OS X/.test(userAgent)
        && /AppleWebKit\//.test(userAgent)
        && !/Chrome\/|Chromium\/|Edg\//.test(userAgent);
    return !isMacWebKit;
}

/** `getContext('2d', ...)` settings for canvases involved in frame readback. */
export function readbackCanvasOptions(
    opts: {alpha?: boolean} = {},
    userAgent?: string,
): CanvasRenderingContext2DSettings {
    return {
        ...opts,
        willReadFrequently: preferCpuCanvas2d(userAgent),
    };
}
