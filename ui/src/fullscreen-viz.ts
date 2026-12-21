/**
 * Fullscreen Immersive Visualizations for Cycletron — the host.
 *
 * Owns the canvas, the rAF loop, resize/DPR handling, FFT feature extraction,
 * theming, and the scanline/vignette chrome. The actual visuals are
 * self-contained modes registered in `viz/registry.ts`; a fresh mode instance
 * is created on every entry, so per-mode state can never leak across
 * switches. See `viz/types.ts` for the mode API and how to add one.
 *
 * Design notes:
 * - Motion is driven by the scheduler's cycle position (via `updateCycle`) so
 *   the viz visibly locks to musical time. FFT only modulates intensity, not
 *   timing.
 * - Palette is pulled from the app's CSS variables so it tracks theme changes.
 * - Canvas 2D only — no extra runtime deps.
 */

import {currentBpm} from './bpm.js';
import {pauseWhileHidden} from './viz-visibility.js';
import {advanceScanlines, bandEnergies, paintFrame} from './viz/frame.js';
import {VIZ_MODES} from './viz/registry.js';
import {defaultTheme, readTheme} from './viz/theme.js';
import type {View} from './viz/edit.js';
import {applyFinish, type Finish, wash} from './viz/finish.js';
import {paletteTheme} from './viz/palettes.js';
import {type Entering, Transitions} from './viz/transitions.js';
import type {PatternSource, VizLayer, VizMode, VizServices} from '@cycletron/viz-sdk';

type MutableServices = { -readonly [K in keyof VizServices]: VizServices[K] };

/** What a show's playing section shows. */
export interface Shot {
    /** Registry mode id. */
    mode: string;
    /** Opaque take identity from `Director.at`, changing at every shot cut. */
    take?: object;
    /** The camera's framing of the mode, or null to show it as is. */
    view: View | null;
    /** Drawn over the mode and the stage's layers (title cards), or null. */
    overlay: VizLayer | null;
    /** The transition into this shot while it lasts, else null. */
    entering: Entering | null;
    /** Whether the show fades anywhere: keep each frame to fade from. */
    fades: boolean;
    palette: string;
    finish: Finish;
    scanlines: boolean;
    /** Song seconds, for the grain. */
    time: number;
    /** White over the visuals (the strobe), and black over everything (a fade), 0 to 1. */
    strobe: number;
    dim: number;
    /** How fast the mode moves, against the music's pace. */
    speed: number;
}

/** A locked output size for Stage Mode. See {@link FullscreenVisualizer.setFixedResolution}. */
export interface FixedResolution {
    width: number;
    height: number;
}

export class FullscreenVisualizer {
    private container: HTMLDivElement;
    private readonly canvas: HTMLCanvasElement;
    private readonly ctx: CanvasRenderingContext2D;

    private analyser: AnalyserNode | null = null;

    private modeIndex = 0;
    private modeImpl: VizMode = VIZ_MODES[0].create();
    private sensitivity = 1.0;

    private readonly services: MutableServices = {
        width: 0,
        height: 0,
        dpr: 1,
        theme: defaultTheme(),
        cycle: 0,
        bpm: 120,
        low: 0,
        mid: 0,
        high: 0,
        freqData: null,
        timeData: null,
        sampleRate: 48000,
        sensitivity: 1.0,
        patternSource: null,
    };

    private running = false;
    private animationId: number | null = null;
    private lastFrame = 0;
    private scanlineOffset = 0;

    /** Non-null in Stage Mode: bitmap is locked to this size and letterboxed. */
    private fixed: FixedResolution | null = null;
    private layers: readonly VizLayer[] = [];
    /** A show's framing and overlay, kept apart from the stage's layers. */
    private shot: Shot | null = null;
    /** {@link layers}, then the shot's overlay. */
    private painted: readonly VizLayer[] = [];
    private readonly transitions = new Transitions();
    private readonly overShot = (ctx: CanvasRenderingContext2D): void => {
        if (!this.shot) return;
        this.transitions.apply(ctx, this.services, this.shot.entering, this.shot.fades, this.shot.take);
        wash(ctx, '#ffffff', this.shot.strobe);
        applyFinish(ctx, this.shot.finish, this.shot.time);
    };
    private readonly afterShot = (ctx: CanvasRenderingContext2D): void => {
        if (this.shot) wash(ctx, '#000000', this.shot.dim);
    };
    /** The app's own palette; a show's shot may draw in another. */
    private baseTheme = defaultTheme();

    private resizeObserver: ResizeObserver | null = null;
    private resizeRaf: number | null = null;

    constructor(container: HTMLDivElement) {
        this.container = container;

        this.canvas = document.createElement('canvas');
        this.canvas.style.cssText = 'display:block; width:100%; height:100%;';
        this.container.appendChild(this.canvas);

        this.ctx = this.canvas.getContext('2d', { alpha: false })!;

        // Observe the container directly so the canvas re-measures when side
        // panels collapse/expand — not just on window resize. Coalesce via rAF
        // so a drag-resize doesn't reallocate the bitmap on every notification.
        this.resizeObserver = new ResizeObserver(() => {
            if (this.resizeRaf !== null) return;
            this.resizeRaf = requestAnimationFrame(() => {
                this.resizeRaf = null;
                this.handleResize();
            });
        });
        this.resizeObserver.observe(this.container);

        pauseWhileHidden({
            pause: () => {
                if (this.animationId !== null) {
                    cancelAnimationFrame(this.animationId);
                    this.animationId = null;
                }
            },
            resume: () => {
                if (this.running && this.animationId === null) {
                    this.lastFrame = performance.now();
                    this.animationId = requestAnimationFrame(this.draw);
                }
            },
        });
        // NOTE: initial geometry seeding still happens in start() — the
        // container is `hidden` until then, so getBoundingClientRect() = 0×0.
    }

    setAnalyser(analyser: AnalyserNode): void {
        this.analyser = analyser;
        const binCount = analyser.frequencyBinCount;
        this.services.freqData = new Uint8Array(binCount);
        this.services.timeData = new Float32Array(binCount);
        this.services.sampleRate = analyser.context.sampleRate;
    }

    /** Wire in pattern-data access for schedule-driven modes. */
    setPatternSource(source: PatternSource): void {
        this.services.patternSource = source;
    }

    /**
     * Move the canvas to a different container and re-measure.
     *
     * Stage Mode reparents the one existing instance rather than creating a
     * second: two instances would mean two rAF loops, two FFT reads per frame,
     * and a mode that visibly restarts every time you go on stage.
     */
    reparent(next: HTMLDivElement): void {
        if (next === this.container) return;
        // Unobserve first — observing both would thrash handleResize.
        this.resizeObserver?.unobserve(this.container);
        this.container = next;
        next.appendChild(this.canvas); // appendChild moves an attached node
        this.resizeObserver?.observe(next);
        if (this.running) this.handleResize();
    }

    /**
     * Lock the bitmap to a fixed output size, letterboxed inside the container
     * by CSS; `null` restores container-derived, DPR-scaled sizing.
     *
     * A locked size is what makes the stage recordable: `captureStream()` reads
     * the bitmap, so the output stays 1920×1080 no matter how the window is
     * resized. `dpr` is forced to 1 so modes author in output pixels.
     */
    setFixedResolution(size: FixedResolution | null): void {
        this.fixed = size;
        if (!size) this.canvas.style.cssText = 'display:block; width:100%; height:100%;';
        this.handleResize();
    }

    /** Overlays composited on top of the active mode, into the same canvas. */
    setLayers(layers: readonly VizLayer[]): void {
        this.layers = layers;
        if (this.services.width > 0) {
            for (const layer of layers) layer.layout(this.services);
        }
        this.compose();
    }

    /** Frame the mode and overlay it as a show's playing section asks; `null` for neither. */
    setShot(shot: Shot | null): void {
        const overlay = shot?.overlay ?? null;
        const changed = overlay !== (this.shot?.overlay ?? null);
        this.shot = shot;
        if (!changed) return;
        if (overlay && this.services.width > 0) overlay.layout(this.services);
        this.compose();
    }

    private compose(): void {
        const overlay = this.shot?.overlay;
        this.painted = overlay ? [...this.layers, overlay] : this.layers;
    }


    /** Called from the app's cycle-update callback so motion locks to musical time. */
    updateCycle(cycle: number): void {
        this.services.cycle = cycle;
    }

    getMode(): number {
        return this.modeIndex;
    }

    setMode(index: number): void {
        const next = ((index % VIZ_MODES.length) + VIZ_MODES.length) % VIZ_MODES.length;
        if (next === this.modeIndex) return;
        this.modeIndex = next;
        // Fresh instance per entry — all mode state starts clean, by design.
        this.modeImpl = VIZ_MODES[next].create();
        if (this.services.width > 0) this.modeImpl.layout(this.services);
    }

    /** Rotate forward (+1) or backward (-1) through available modes. */
    cycleMode(delta: number): number {
        this.setMode(this.modeIndex + delta);
        return this.modeIndex;
    }

    setSensitivity(value: number): void {
        this.sensitivity = Math.max(0.3, Math.min(2.5, value));
        this.services.sensitivity = this.sensitivity;
    }

    start(): void {
        if (this.running) return;
        this.baseTheme = readTheme();
        this.services.theme = this.baseTheme;
        // Container is now visible — safe to measure and seed geometry.
        this.handleResize();
        this.running = true;
        this.lastFrame = performance.now();
        this.animationId = requestAnimationFrame(this.draw);
    }

    stop(): void {
        this.running = false;
        if (this.animationId !== null) {
            cancelAnimationFrame(this.animationId);
            this.animationId = null;
        }
    }

    handleResize = (): void => {
        const rect = this.container.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) return;

        if (this.fixed) {
            const {width: fw, height: fh} = this.fixed;
            // Assigning canvas.width CLEARS the bitmap and renegotiates any live
            // captureStream() track, so only touch it when the value actually
            // changed — a window drag must move the letterbox, not the output.
            if (this.canvas.width !== fw) this.canvas.width = fw;
            if (this.canvas.height !== fh) this.canvas.height = fh;
            this.ctx.setTransform(1, 0, 0, 1, 0, 0);

            this.services.width = fw;
            this.services.height = fh;
            // dpr 1: modes author stroke weights in output pixels. Only
            // matrix-rain and ascii-scope read dpr, both to size offscreen
            // layers, which become 1:1 here.
            this.services.dpr = 1;

            // Contain-fit; the container's flex centering supplies the bars.
            const scale = Math.min(rect.width / fw, rect.height / fh);
            this.canvas.style.cssText =
                `display:block; width:${fw * scale}px; height:${fh * scale}px;`;
        } else {
            const dpr = window.devicePixelRatio || 1;
            this.canvas.width = Math.floor(rect.width * dpr);
            this.canvas.height = Math.floor(rect.height * dpr);
            this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

            this.services.width = rect.width;
            this.services.height = rect.height;
            this.services.dpr = dpr;
        }

        this.modeImpl.layout(this.services);
        for (const layer of this.painted) layer.layout(this.services);
    };

    private readonly draw = (now: number): void => {
        if (!this.running) return;

        const dt = Math.min((now - this.lastFrame) / 1000, 0.1);
        this.lastFrame = now;

        this.services.bpm = currentBpm();
        const theme = this.shot ? paletteTheme(this.shot.palette, this.baseTheme) : this.baseTheme;
        if (theme !== this.services.theme) {
            // Modes bake their colors at layout.
            this.services.theme = theme;
            this.modeImpl.layout(this.services);
        }
        this.updateAudioFeatures();
        this.modeImpl.update(dt * (this.shot?.speed ?? 1), this.services);
        for (const layer of this.painted) layer.update(dt, this.services);
        this.scanlineOffset = advanceScanlines(this.scanlineOffset, dt);
        paintFrame(this.ctx, VIZ_MODES[this.modeIndex], this.modeImpl, this.painted, this.services, {
            scanlines: this.shot?.scanlines === false ? null : this.scanlineOffset,
            view: this.shot?.view ?? undefined,
            over: this.overShot,
            after: this.afterShot,
        });

        this.animationId = requestAnimationFrame(this.draw);
    };

    private updateAudioFeatures(): void {
        const s = this.services;
        if (!this.analyser || !s.freqData || !s.timeData) return;

        // Cast is required by current TS DOM lib (ArrayBufferLike constraint).
        this.analyser.getByteFrequencyData(s.freqData as Uint8Array<ArrayBuffer>);
        this.analyser.getFloatTimeDomainData(s.timeData as Float32Array<ArrayBuffer>);

        const {low, mid, high} = bandEnergies(s.freqData, this.sensitivity);
        s.low = low;
        s.mid = mid;
        s.high = high;
    }

    destroy(): void {
        this.stop();
        this.resizeObserver?.disconnect();
        this.resizeObserver = null;
        if (this.resizeRaf !== null) {
            cancelAnimationFrame(this.resizeRaf);
            this.resizeRaf = null;
        }
        if (this.canvas.parentNode) {
            this.canvas.parentNode.removeChild(this.canvas);
        }
    }
}
