/**
 * Offline visualizer render page (`viz-render.html`), driven by `cycletron
 * render` (see `viz-render-driver.ts`) and by the seam test under Playwright. Evaluates a pattern in the engine (no audio
 * thread), replays the song's WAV through an {@link OfflineAnalyser}, and
 * paints one exact frame per `frame()` call on a fixed clock, so any length
 * renders identically at any speed. Frames are read back as raw pixels (or
 * PNG, for the test), rasterized on the CPU from the first frame so every run,
 * and every chunk, is bit-identical.
 */

import wasmInit, {getActiveLocsBufPtr, getCycleViewBufPtr, parsePattern} from '../pkg/strudel_audio_wasm.js';
import wasmUrl from '../pkg/strudel_audio_wasm_bg.wasm?url';
import {ActiveLocations} from './active-locations.js';
import {direct, type Director, showCode} from './show/director.js';
import type {Cue, ShowSong} from './show/show.js';
import {advanceScanlines, bandEnergies, paintFrame} from './viz/frame.js';
import {readbackCanvasOptions} from './viz/canvas.js';
import {decodeMonoAudio, OfflineAnalyser, type MonoPcm} from './viz/offline-analyser.js';
import {applyFinish, wash} from './viz/finish.js';
import {paletteTheme} from './viz/palettes.js';
import {Transitions} from './viz/transitions.js';
import {loadPackSource} from './viz/pack-loader.js';
import {VIZ_MODES} from './viz/registry.js';
import {DEFAULT_FONT_PX, StageCodeLayer} from './viz/stage/code-layer.js';
import {readTheme} from './viz/theme.js';
import {isTauri} from './tauri.js';
import {runDriver} from './viz-render-driver.js';
import type {Theme, VizLayer, VizMode, VizModeDef, VizServices} from '@cycletron/viz-sdk';

type MutableServices = { -readonly [K in keyof VizServices]: VizServices[K] };

/**
 * Seconds painted (not returned) before the first frame when any scheduled
 * mode leaves trails, so its smear matches a render that started earlier:
 * long enough that 8-bit fades settle to the same pixels.
 */
const TRAIL_PREROLL_SECONDS = 3;

/** Canonical frame-index → musical cycle conversion shared across fade detection, warm-up, and rendering. */
export function cycleAtFrame(frame: number, fps: number, cps: number): number {
    return (frame / fps) * cps;
}

/**
 * True iff `frameIndex` is the first frame of a `'fade'` transition, detected
 * by comparing `take` identity against `frameIndex - 1` rather than floating-point
 * `entering.since < 1 / fps` (which misses dissolves under IEEE-754 rounding at
 * tempos such as 90 BPM @ 30 fps or 69 BPM @ 30 fps).
 */
export function isDirectorFadeStart(director: Director, frameIndex: number, fps: number, cps: number): boolean {
    if (!director.fades || frameIndex <= 0) return false;
    const prev = director.at(cycleAtFrame(frameIndex - 1, fps, cps));
    const curr = director.at(cycleAtFrame(frameIndex, fps, cps));
    return curr.take !== prev.take && curr.entering?.kind === 'fade';
}

/**
 * Earliest frame at which chunk warm-up must begin painting so both the active
 * mode's trail buffer at `startFrame` AND any `Transitions.kept` dissolve source
 * still visible at `startFrame` receive a full `TRAIL_PREROLL_SECONDS` preroll.
 */
export function computeWarmPaintStart(
    director: Director,
    hasTrailMode: (modeId: string) => boolean,
    startFrame: number,
    anyTrails: boolean,
    fps: number,
    cps: number,
): number {
    const trailFrames = Math.round(TRAIL_PREROLL_SECONDS * fps);
    let paintFrom = Math.max(0, startFrame - (anyTrails ? trailFrames : 0));
    if (!director.fades || startFrame <= 0) return paintFrom;

    let probe = startFrame;
    while (probe > 0) {
        if (director.at(cycleAtFrame(probe, fps, cps)).entering?.kind !== 'fade') {
            if (probe <= paintFrom) break;
            probe = paintFrom;
            if (director.at(cycleAtFrame(probe, fps, cps)).entering?.kind !== 'fade') break;
        }
        let fadeStart = probe;
        while (fadeStart > 0 && !isDirectorFadeStart(director, fadeStart, fps, cps)) {
            fadeStart--;
        }
        if (fadeStart <= 0) break;
        const outFrame = fadeStart - 1;
        const outMode = director.at(cycleAtFrame(outFrame, fps, cps)).mode;
        const outPreroll = hasTrailMode(outMode) ? trailFrames : 0;
        const needed = Math.max(0, outFrame - outPreroll);
        if (needed < paintFrom) {
            paintFrom = needed;
        }
        probe = outFrame;
        if (probe <= paintFrom && director.at(cycleAtFrame(probe, fps, cps)).entering?.kind !== 'fade') {
            break;
        }
    }
    return paintFrom;
}

/**
 * Warm-up steps between yields to the event loop. At 120, six jobs on a
 * four-core Linux machine still grew a page to 6 GB; at 12 every page stayed
 * under 0.9 GB (2026-11-10). A yield is one message turn, so this costs nothing.
 */
const WARM_YIELD_FRAMES = 12;

/** A task-queue turn that hidden pages don't throttle, unlike `setTimeout`. */
function yieldToEventLoop(): Promise<void> {
    return new Promise((resolve) => {
        const channel = new MessageChannel();
        channel.port1.onmessage = () => resolve();
        channel.port2.postMessage(null);
    });
}

/**
 * WASM module + linear memory are process-wide singletons: `wasmInit` returns
 * early on subsequent calls (`if (wasm !== undefined) return wasm`), so a
 * second `setup()` in the same worker MUST reuse the original `WebAssembly.Memory`.
 * Creating a fresh 65-page memory caused chunk 2+ to read stale offsets from an
 * unattached buffer (`RangeError: Length out of range of buffer`).
 */
let wasmMemoryPromise: Promise<WebAssembly.Memory> | null = null;

function ensureWasm(): Promise<WebAssembly.Memory> {
    if (!wasmMemoryPromise) {
        const memory = new WebAssembly.Memory({initial: 65, maximum: 16384, shared: true});
        wasmMemoryPromise = wasmInit({module_or_path: wasmUrl, memory}).then(() => memory);
    }
    return wasmMemoryPromise;
}

export interface DecodedAudio {
    mono: Float32Array;
    sampleRate: number;
}

export interface RenderSetup {
    code: string;
    bpm: number;
    /** One pass of the song's form, in cycles, each section with its look from the show. Time past it wraps. */
    cues: Cue[];
    /** The song's passes and fades. */
    song: Pick<ShowSong, 'passes' | 'fade'>;
    width: number;
    height: number;
    fps: number;
    /** Song frame (at `fps`) this render starts on. Earlier frames still run to warm up state. */
    startFrame: number;
    sensitivity: number;
    /** Built visualizer packs (their `dist/index.js` text) to load before the modes resolve. */
    packs?: string[];
    /** The song's mix: a URL, raw WAV bytes, or already-decoded mono PCM. */
    audio: string | ArrayBuffer | DecodedAudio;
}

interface Track {
    def: VizModeDef;
    mode: VizMode;
}

export class OfflineRender {
    private readonly ctx: CanvasRenderingContext2D;
    /** One instance per mode the show uses, by id; all step every frame so each is warm when cut to. */
    private tracks = new Map<string, Track>();
    private shown: Track | null = null;
    private director!: Director;
    private transitions = new Transitions();
    /** The app's palette; a shot may draw in another. */
    private baseTheme!: Theme;
    private analyser!: OfflineAnalyser;
    private s!: MutableServices;
    private fps = 60;
    private cps = 0.5;
    private next = 0;
    /** Milliseconds spent updating every mode, and drawing the shown one, since last taken. */
    private costs = {update: 0, draw: 0};
    private scanlineOffset = 0;
    private pattern: ReturnType<typeof parsePattern> | null = null;
    private stageCode: {layer: StageCodeLayer; locations: ActiveLocations; code: string;
        pattern: ReturnType<typeof parsePattern>} | null = null;

    constructor(private readonly canvas: HTMLCanvasElement) {
        // CPU raster from the start on Chromium (which otherwise demotes a
        // canvas mid-render after repeated readbacks), but GPU-backed on macOS
        // WebKit where `willReadFrequently: true` corrupts concurrent windows.
        this.ctx = canvas.getContext('2d', readbackCanvasOptions({alpha: false}))!;
    }

    async setup(opts: RenderSetup): Promise<void> {
        const memory = await ensureWasm();
        this.pattern?.free();
        this.pattern = null;
        const pattern = parsePattern(opts.code);
        this.pattern = pattern;

        let audio: MonoPcm;
        if (typeof opts.audio === 'string') {
            audio = await decodeMonoAudio(await (await fetch(opts.audio)).arrayBuffer());
        } else if (opts.audio instanceof ArrayBuffer) {
            audio = await decodeMonoAudio(opts.audio);
        } else {
            audio = opts.audio;
        }
        this.analyser = new OfflineAnalyser(audio);

        for (const src of opts.packs ?? []) await loadPackSource(src, 'a show pack');
        this.tracks = new Map();
        for (const id of opts.cues.flatMap(({look}) => [look.mode, ...(look.shots ?? []).map((shot) => shot.mode)])) {
            if (this.tracks.has(id)) continue;
            const def = VIZ_MODES.find((m) => m.id === id);
            if (!def) throw new Error(`unknown mode '${id}' (have: ${VIZ_MODES.map((m) => m.id).join(', ')})`);
            this.tracks.set(id, {def, mode: def.create()});
        }
        this.shown = null;

        this.canvas.width = opts.width;
        this.canvas.height = opts.height;
        this.canvas.style.cssText = `display:block; width:${opts.width}px; height:${opts.height}px;`;
        this.fps = opts.fps;
        this.cps = opts.bpm / 240;
        const bins = this.analyser.frequencyBinCount;
        const patternSource = {scheduler: {pattern}, memory, cycleViewPtr: getCycleViewBufPtr()};
        this.baseTheme = readTheme();
        this.s = {
            width: opts.width,
            height: opts.height,
            dpr: 1,
            theme: this.baseTheme,
            cycle: 0,
            bpm: opts.bpm,
            low: 0,
            mid: 0,
            high: 0,
            freqData: new Uint8Array(bins),
            timeData: new Float32Array(bins),
            sampleRate: this.analyser.sampleRate,
            sensitivity: opts.sensitivity,
            patternSource,
        };
        // The same cut the live show makes: kicks read from the pattern, as it plays.
        this.director = direct(opts.cues, this.cps, opts.song, pattern, patternSource);
        this.transitions = new Transitions();
        this.stageCode = null;
        if (opts.cues.some((c) => c.look.code.follow !== 'hide')) {
            const layer = new StageCodeLayer();
            layer.setCaretVisible(false);
            layer.setSnapshot({code: opts.code, cursor: 0, selFrom: 0, selTo: 0});
            this.stageCode = {layer, locations: new ActiveLocations(memory, getActiveLocsBufPtr()), code: opts.code, pattern};
            layer.layout(this.s);
        }
        for (const {mode} of this.tracks.values()) mode.layout(this.s);

        // Simulate from song start so state at `start` matches a live run.
        this.next = 0;
        // Only trails, and the frame a fade dissolves from, need painting to warm.
        const warm = opts.startFrame;
        const trails = [...this.tracks.values()].some((t) => t.def.trailFade !== undefined);
        const paintFrom = computeWarmPaintStart(
            this.director,
            (modeId) => this.tracks.get(modeId)?.def.trailFade !== undefined,
            warm,
            trails,
            this.fps,
            this.cps,
        );
        while (this.next < warm) {
            this.step(this.next >= paintFrom || this.isFadeStart(this.next + 1));
            // A long synchronous warm-up starves WebKitGTK's garbage collector, which
            // runs off the event loop: pages grew to 6–8 GB on Linux and WebKit
            // killed the hidden ones (2026-11-10). Yield often.
            if (this.next % WARM_YIELD_FRAMES === 0) await yieldToEventLoop();
        }
    }

    /** Advance one frame, paint it, and return it as base64 PNG. */
    frame(): string {
        this.step(true);
        const url = this.canvas.toDataURL('image/png');
        return url.slice(url.indexOf(',') + 1);
    }

    /** Frames advanced so far. */
    frameIndex(): number {
        return this.next;
    }

    /** Advance one frame and paint it. */
    advance(): void {
        this.step(true);
    }

    /** Modes stepped each frame (every mode the show uses), and the costs since last taken. */
    takeCosts(): {modes: number; update: number; draw: number} {
        const costs = {modes: this.tracks.size, ...this.costs};
        this.costs = {update: 0, draw: 0};
        return costs;
    }

    /** The painted frame's pixels, RGBA. */
    rgba(): Uint8ClampedArray<ArrayBuffer> {
        return this.ctx.getImageData(0, 0, this.canvas.width, this.canvas.height).data;
    }

    /** The painted frame as PNG. */
    png(): Promise<Blob> {
        return new Promise((resolve, reject) => this.canvas.toBlob((b) => (b ? resolve(b) : reject(new Error('toBlob failed'))), 'image/png'));
    }

    private cycleOf(frame: number): number {
        return cycleAtFrame(frame, this.fps, this.cps);
    }

    /** Whether `frameIndex` is the first frame of a `fade` transition (so the preceding frame must be kept). */
    private isFadeStart(frameIndex: number): boolean {
        return isDirectorFadeStart(this.director, frameIndex, this.fps, this.cps);
    }

    private step(paint: boolean): void {
        const frameIndex = this.next;
        const dt = 1 / this.fps;
        const t = frameIndex / this.fps;
        this.next = frameIndex + 1;
        const s = this.s;
        this.analyser.read(t, s.freqData!, s.timeData!);
        Object.assign(s, bandEnergies(s.freqData!, s.sensitivity));
        s.cycle = this.cycleOf(frameIndex);
        // Probe `frameIndex + 1` BEFORE `director.at(s.cycle)` so the director's
        // internal overlay clock (`this.t`) stays anchored to the current frame.
        const keepForFade = paint && this.isFadeStart(this.next);
        const frame = this.director.at(s.cycle);
        const theme = paletteTheme(frame.palette, this.baseTheme);
        if (theme !== s.theme) {
            // Modes bake their colors at layout.
            s.theme = theme;
            for (const {mode} of this.tracks.values()) mode.layout(s);
        }
        const updating = performance.now();
        for (const {mode} of this.tracks.values()) mode.update(dt * frame.speed, s);
        this.costs.update += performance.now() - updating;
        const layers: VizLayer[] = [];
        if (this.stageCode) {
            // Same query and lookahead as the live app's per-frame highlight.
            const {layer, locations, code, pattern} = this.stageCode;
            const count = pattern.queryActiveLocations(s.cycle, 0.5);
            if (count > 0) layer.setActiveRanges(locations.ranges(count, code));
            else layer.clearActiveRanges();
            showCode(layer, frame, DEFAULT_FONT_PX);
            layer.update(dt, s);
            layers.push(layer);
        }
        layers.push(this.director.overlay);
        this.scanlineOffset = advanceScanlines(this.scanlineOffset, dt);
        if (!paint) return;
        const track = this.tracks.get(frame.mode)!;
        // A cut must not inherit the previous mode's pixels through a trail fade.
        if (track !== this.shown && track.def.trailFade !== undefined) {
            this.ctx.fillStyle = s.theme.bg;
            this.ctx.fillRect(0, 0, s.width, s.height);
        }
        this.shown = track;
        const drawing = performance.now();
        paintFrame(this.ctx, track.def, track.mode, layers, s, {
            scanlines: frame.scanlines ? this.scanlineOffset : null,
            view: frame.view ?? undefined,
            over: (ctx) => {
                this.transitions.apply(ctx, s, frame.entering, keepForFade);
                wash(ctx, '#ffffff', frame.strobe);
                applyFinish(ctx, frame.finish, frame.time);
            },
            after: (ctx) => wash(ctx, '#000000', frame.dim),
        });
        this.costs.draw += performance.now() - drawing;
    }
}

const stageCanvas = typeof document !== 'undefined'
    ? (document.getElementById('stage') as HTMLCanvasElement | null)
    : null;
if (stageCanvas) {
    const render = new OfflineRender(stageCanvas);
    (window as unknown as {vizRender: OfflineRender}).vizRender = render;
    // Inside `cycletron render` the page is a worker; under Playwright it waits to be driven.
    if (isTauri) void runDriver(render);
}
