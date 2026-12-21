/**
 * Strudel WASM REPL - Main Application
 *
 * Rust/WASM pattern evaluation and audio synthesis
 * with CodeMirror editor and pattern visualization
 */

import type {MainThreadProcessor, PatternHandle} from '../pkg';
import type {StrudelAudioManager} from '../audio-manager.js';
import type {PatternScheduler} from '../scheduler.js';
import type {SampleLoader} from '../sample-loader.js';
import {GM_FONT_FILES, GM_BANK_NAMES} from '../soundfont-tables.js';
import {ActiveLocations} from './active-locations.js';
import {measure, setWasmMemory} from '../query-profiler.js';
import {PlaybackState} from "./types/app.js";
import {StrudelEditor} from './editor.js';
import {PatternVisualizer, ScopeVisualizer, VizMode} from './visualizer.js';
import {ambientViz} from './ambient-viz.js';
import type {PatternSource} from '@cycletron/viz-sdk';
import {stage} from './stage.js';
import {audioRecorder} from './audio-recorder.js';
import {visualsMenu} from './visuals-menu.js';
import {launchQuantum} from './launch-quantum.js';
import {mixer} from './mixer.js';
import {oscOut} from './osc-out.js';
import {linkSync} from './link-sync.js';
import {currentBpm} from './bpm.js';
import {ExamplesBrowser} from './examples.js';
import {metronome} from './metronome.js';
import {midiMonitor} from './midi-monitor.js';
import {invoke, isTauri} from './tauri.js';
import type {SampleSourceManifest} from './types/tauri-commands.js';
import {initTooltips} from './tooltip.js';

const RETRY_BACKOFF_MS = [3_000, 9_000, 30_000] as const;

function nextRetryDelayMs(attemptIndex: number): number {
    return RETRY_BACKOFF_MS[Math.min(Math.max(0, attemptIndex), RETRY_BACKOFF_MS.length - 1)];
}

/** Decodes bank names out of the missing-manifest-banks ring. */
const MANIFEST_NAME_DECODER = new TextDecoder();

/** How many cycles the skip-back / skip-forward transport buttons jump. */
const SKIP_CYCLES = 5;

type TransportIcon = 'play' | 'pause' | 'restart';

const SVG_NS = 'http://www.w3.org/2000/svg';

function buildTransportSvg(icon: TransportIcon): SVGSVGElement {
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('class', 'btn-icon');
    svg.setAttribute('width', '12');
    svg.setAttribute('height', '12');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    if (icon === 'play') {
        svg.setAttribute('fill', 'currentColor');
        const poly = document.createElementNS(SVG_NS, 'polygon');
        poly.setAttribute('points', '7,4 21,12 7,20');
        svg.appendChild(poly);
    } else if (icon === 'pause') {
        svg.setAttribute('fill', 'currentColor');
        for (const x of ['6', '14']) {
            const rect = document.createElementNS(SVG_NS, 'rect');
            rect.setAttribute('x', x);
            rect.setAttribute('y', '5');
            rect.setAttribute('width', '4');
            rect.setAttribute('height', '14');
            svg.appendChild(rect);
        }
    } else {
        svg.setAttribute('fill', 'none');
        svg.setAttribute('stroke', 'currentColor');
        svg.setAttribute('stroke-width', '2');
        svg.setAttribute('stroke-linecap', 'round');
        svg.setAttribute('stroke-linejoin', 'round');
        const poly = document.createElementNS(SVG_NS, 'polyline');
        poly.setAttribute('points', '23 4 23 10 17 10');
        const path = document.createElementNS(SVG_NS, 'path');
        path.setAttribute('d', 'M20.49 15a9 9 0 1 1-2.12-9.36L23 10');
        svg.append(poly, path);
    }
    return svg;
}

/** Rebuild the transport button as SVG + label so Linux never paints color emoji. */
function setTransportLabel(btn: HTMLButtonElement, text: string, icon?: TransportIcon): void {
    const span = document.createElement('span');
    span.className = 'btn-text';
    span.textContent = text;
    if (icon) btn.replaceChildren(buildTransportSvg(icon), span);
    else btn.replaceChildren(span);
}

/** An optional numeric browser property, or 0 when the engine doesn't implement it.
 *  Guards against `undefined` silently turning arithmetic into NaN. */
function finiteOr0(value: number | undefined): number {
    return Number.isFinite(value) ? value! : 0;
}

interface AppElements {
    // -- Header controls --
    transportBtn: HTMLButtonElement;
    stopBtn: HTMLButtonElement;
    skipBackBtn: HTMLButtonElement;
    skipFwdBtn: HTMLButtonElement;
    bpmSlider: HTMLInputElement;
    bpmValue: HTMLInputElement;
    gainSlider: HTMLInputElement;
    gainValue: HTMLSpanElement;
    copyBtn: HTMLButtonElement;
    // -- Main panels --
    editor: HTMLDivElement;
    error: HTMLDivElement;
    // -- Sidebar --
    visualizer: HTMLDivElement;
    scope: HTMLDivElement;
    cycleCount: HTMLDivElement;
    voiceCount: HTMLDivElement;
    sampleCount: HTMLDivElement;
    bpmDisplay: HTMLDivElement;
    // -- Status bar --
    status: HTMLDivElement;
    liveIndicator: HTMLSpanElement;
}

declare module '../pkg/strudel_audio_wasm.js' {
    function __drop_wasm(): void;
}

type WasmModule = typeof import('../pkg/strudel_audio_wasm.js');

/** Mirrors the Rust `PatternDigest` returned by the `inspect_pattern` command. */
interface PatternDigest {
    cycles_queried: number;
    bpm: number | null;
    seconds_per_cycle: number | null;
    total_events: number;
    period_cycles: number | null;
    silent_cycles: number[];
    max_voices: number;
    sounds: string[];
    note_low: {name: string; midi: number} | null;
    note_high: {name: string; midi: number} | null;
    uses_pan: boolean;
}

/**
 * The audio engine's lifecycle. Starting and Restarting are busy: a transport
 * press during either is dropped rather than racing the work in flight.
 */
const enum EngineState {
    /** No audio graph yet; the first Play builds it. */
    Off,
    /** initAudio is running. */
    Starting,
    /** Built and playable. */
    Ready,
    /** The worklet threw; nothing plays until the graph is rebuilt. */
    Crashed,
    /** The graph is being torn down, ahead of a rebuild or for good. */
    Restarting,
}

export class StrudelApp {
    editor: StrudelEditor | null;
    visualizer: PatternVisualizer | null;
    scope: ScopeVisualizer | null;
    audioManager: StrudelAudioManager | null;
    scheduler: PatternScheduler | null;
    sampleLoader: SampleLoader | null;
    processor: MainThreadProcessor | null;
    /** The scheduled pattern's data, for anything reading the song's structure; set on audio init. */
    patternSource: PatternSource | null = null;

    private _playbackState: PlaybackState = PlaybackState.Stopped;
    /** Counts calls to stop(), so a start waiting on the Link bar can tell it was cancelled. */
    private _stopPresses = 0;
    /** True while play() or resume() is waiting for the next Ableton Link bar line. */
    private _awaitingLinkBar = false;
    private _outputDeviceId: string | null = null;
    private playbackListeners: Array<(state: PlaybackState) => void> = [];

    get playbackState(): PlaybackState {
        return this._playbackState;
    }

    /** Assigning transport state notifies everything outside the app that
     *  tracks it — the tray, the state file, MPRIS — from one place. */
    set playbackState(next: PlaybackState) {
        if (next === this._playbackState) return;
        this._playbackState = next;
        for (const listener of this.playbackListeners) listener(next);
    }

    onPlaybackStateChange(listener: (state: PlaybackState) => void): void {
        this.playbackListeners.push(listener);
    }

    /** Where the audio engine is in its life. Every transport entry point
     *  reads this one field; see _engineForTransport. */
    private engine: EngineState = EngineState.Off;

    /** True once the audio graph is built and playable. */
    get isInitialized(): boolean {
        return this.engine === EngineState.Ready;
    }

    // WASM modules (loaded dynamically)
    private wasm: WasmModule | null;

    private latestCycle: number;
    // Flag to prevent over-rendering
    private vizPending: boolean;

    elements: AppElements;
    private statsInterval: ReturnType<typeof setInterval> | null;
    private _resizeMoveRafId: number | null;
    private _activeLocations: ActiveLocations | null;
    /** Whether any active-note highlight is currently lit. See applyActiveNotes. */
    private _activeNotesLit = false;
    private _wasmMemory: WebAssembly.Memory | null;
    private bpmView: Float64Array | null;
    /** The BPM string applyBpm last wrote to the readouts. Not the slider's own
     *  value: dragging the slider (or typing in the box) changes that control
     *  before applyBpm runs, so comparing against it skipped the others. */
    private _shownBpm = '';
    private _exactBpm = 120;
    /** The `setbpm` of the last installed pattern, to tell an edit from a re-evaluate. */
    private _patternBpm: number | undefined = undefined;
    /** 128-bit set (4×u32) of GM instruments referenced but not yet loaded. */
    private gmBitsView: Uint32Array | null;
    /** Per-instrument 32-bit set of which soundfont variants are missing. */
    private gmSampleBitsView: Uint32Array | null;
    /** De-dupe key `(instrumentIndex << 16) | sampleIdx` for in-flight/loaded soundfonts. */
    private _loadedSoundfonts: Set<number>;
    private _soundfontRetries: Map<number, {attempts: number; retryAfter: number}>;
    /** Missing-manifest-bank ring the engine fills: u32 count + 32×32-byte name slots. */
    private manifestBuf: Uint8Array | null;
    private manifestCountView: Uint32Array | null;
    /** Active downloadable sample set: bank name → owning source (first
     *  source wins, matching strudio's first-manifest-wins registration order). */
    private _bankToSetSource: Map<string, SampleSourceManifest>;
    /** Manifest banks loaded or in flight (name is the de-dupe key). */
    private _loadedManifestBanks: Set<string>;
    private _manifestBankRetries: Map<string, {attempts: number; retryAfter: number}>;
    private _suppressNextCodeChange: boolean;

    constructor() {
        this.editor = null;
        this.visualizer = null;
        this.scope = null;
        this.audioManager = null;
        this.scheduler = null;
        this.sampleLoader = null;
        this.processor = null;

        // WASM modules (loaded dynamically)
        this.wasm = null;

        this.latestCycle = 0;
        // Flag to prevent over-rendering
        this.vizPending = false;

        this.elements = null!;
        this.statsInterval = null;
        this._resizeMoveRafId = null;
        this._activeLocations = null;
        this._wasmMemory = null;
        this.bpmView = null;
        this.gmBitsView = null;
        this.gmSampleBitsView = null;
        this._loadedSoundfonts = new Set();
        this._soundfontRetries = new Map();
        this.manifestBuf = null;
        this.manifestCountView = null;
        this._bankToSetSource = new Map();
        this._loadedManifestBanks = new Set();
        this._manifestBankRetries = new Map();
        this._suppressNextCodeChange = false;
    }

    renderFrame = (): void => {
        if (this.isInitialized && this.visualizer) {
            this.visualizer.setCycle(this.latestCycle);
        }
        this.updateActiveNotes(this.latestCycle);
        oscOut.frame(this.latestCycle);
        this.vizPending = false;
    };

    updateStats = (): void => {
        if (!this.audioManager || !this.isInitialized || !this.wasm) return;
        this.elements.voiceCount.textContent = String(this.audioManager.getActiveVoices());
    };

    /**
     * Route highlight ranges to every renderer that draws the document: the
     * editor, and Stage Mode's canvas code layer.
     *
     * Tracks whether anything is currently lit so a clear dispatches once
     * instead of on every cycle update, and so a full-buffer replace can't
     * strand the previous pattern's spans lit.
     */
    private applyActiveNotes(ranges: { from: number; to: number }[] | null): void {
        if (ranges && ranges.length > 0) {
            this.editor?.setActiveNotes(ranges);
            stage.setActiveRanges(ranges);
            this._activeNotesLit = true;
        } else if (this._activeNotesLit) {
            this.editor?.clearActiveNotes();
            stage.clearActiveRanges();
            this._activeNotesLit = false;
        }
    }

    private updateActiveNotes(cycle: number): void {
        if (!this.scheduler?.pattern || !this.editor || !this._activeLocations) return;
        // Full-buffer replace (file open / examples) until the new code
        // actually evaluates — otherwise old-pattern byte spans light up
        // the wrong tokens in the new document.
        if (this.editor.replaced) {
            this.applyActiveNotes(null);
            return;
        }

        // queryActiveLocations(now, lookahead) — the 2nd arg is a RELATIVE
        // duration (Rust queries [now, now + lookahead]), not an absolute end.
        // Passing `cycle + 0.5` made the window grow with the cycle index, so
        // every frame queried tens of thousands of haps after a few minutes of
        // playback — the source of the progressive choppiness. 0.5 = look half
        // a cycle ahead for active notes.
        const count = measure('queryActiveLocations', cycle, () =>
            this.scheduler!.pattern!.queryActiveLocations(cycle, 0.5));

        if (count === 0) {
            this.applyActiveNotes(null);
            return;
        }

        this.applyActiveNotes(this._activeLocations.ranges(count, this.editor.getCode()));
    }

    handleCycleUpdate = (cycle: number): void => {
        // Forward cycle position to the fullscreen viz so its motion locks to
        // musical time (cheap; bypasses the vizPending gate).
        ambientViz.updateCycle(cycle);
        launchQuantum.tick(cycle);

        // If a frame is already waiting, don't even update the cycle count!
        if (this.vizPending || !this.isInitialized) return;
        this.elements.cycleCount.textContent = cycle.toFixed(2);
        this.latestCycle = cycle;
        this.vizPending = true;
        requestAnimationFrame(this.renderFrame);
    };

    onCodeChange = (code: string): void => {
        // Track the buffer whether or not we're playing — opening a file should
        // populate the mixer before the first evaluate.
        mixer.refresh(code);

        if (this._suppressNextCodeChange) {
            this._suppressNextCodeChange = false;
            this.hideError();
            return;
        }

        if ((this.playbackState === PlaybackState.Playing || this.playbackState === PlaybackState.Paused) && this.scheduler) {
            this.debouncedEvaluate(code);
        } else {
            this.hideError();
        }
    };

    init(): void {
        this.setupUI();

        this.editor = new StrudelEditor(this.elements.editor, {
            // Dispatch through the property, not a captured reference: boot's
            // dirty/autosave hook and the editor empty-state both wrap
            // app.onCodeChange after construction and must see every change.
            onChange: (code) => this.onCodeChange(code),
            onEvaluate: (code) => this.evaluate(code),
            onStop: () => this.stop(),
        });

        // Restore persisted font size now that the editor exists
        const savedSize = parseInt(localStorage.getItem('editor-font-size') || '14', 10);
        this.editor.setFontSize(savedSize);

        window.addEventListener('beforeunload', this._onBeforeUnload);
        // WKWebView throttles main-thread timers when unfocused; audio schedule
        // runs on a Worker, and we drop rAF/stats work while hidden.
        document.addEventListener('visibilitychange', this._onVisibilityChange);
        window.addEventListener('focus', this._onWindowFocus);

        // Update status
        this.setStatus('Press Play to begin');
    }

    /**
     * When the window is backgrounded, pause visual loops (cheap) while the
     * Worker-driven scheduler keeps filling the audio lookahead. On return,
     * resume visuals, force a schedule tick, and re-wake AudioContext if
     * WebKit suspended it.
     */
    private _onVisibilityChange = (): void => {
        const hidden = document.hidden;
        this.scheduler?.setUiPaused(hidden);
        if (hidden) {
            this.scope?.pauseAnimation?.();
            this.visualizer?.stopAnimation?.();
            if (this.statsInterval) {
                clearInterval(this.statsInterval);
                this.statsInterval = null;
            }
        } else {
            this._onBecameVisible();
        }
    };

    private _onWindowFocus = (): void => {
        // focus can fire without a visibilitychange in some Tauri/WKWebView paths.
        if (!document.hidden) this._onBecameVisible();
    };

    private _onBecameVisible(): void {
        this._wakeAudio();
        this.scheduler?.setUiPaused(false);
        this.scheduler?.kickSchedule();
        if (this.playbackState === PlaybackState.Playing) {
            this.scope?.startAnimation?.();
            this.visualizer?.startAnimation?.();
            this.startStatsUpdate();
        }
    }

    _onBeforeUnload = (): void => {
        if (this.editor) {
            localStorage.setItem('editor-code', this.editor.getCode());
        }
    };

    setupUI(): void {
        // The scheduler may not exist yet (audio arms on first Play), so the
        // setting is stashed here and re-applied when it is constructed.
        launchQuantum.init(cycles => {
            if (this.scheduler) this.scheduler.launchQuantum = cycles;
        });
        mixer.init(this._reapplyMix);
        const oscError = (error: string) => this.setStatus(`OSC: ${error}`);
        void oscOut.init(oscError).then(error => {
            if (error) oscError(error);
        });
        // A peer's tempo change comes in through applyBpm exactly like the
        // slider's does.
        void linkSync.init(bpm => this.applyBpm(bpm), currentBpm()).then(error => {
            if (error) this.setStatus(`Ableton Link: ${error}`);
        });
        document.getElementById('mixerClear')?.addEventListener('click', () => mixer.clear());

        // Returns a touchend handler that fires callback on double-tap
        const doubleTap = (callback: () => void) => {
            let lastTap = 0;
            return () => {
                const now = Date.now();
                if (now - lastTap < 300) callback();
                lastTap = now;
            };
        };

        // Get all control elements
        this.elements = {
            // -- Header controls --
            transportBtn: document.getElementById('transportBtn') as HTMLButtonElement,
            stopBtn: document.getElementById('stopBtn') as HTMLButtonElement,
            skipBackBtn: document.getElementById('skipBackBtn') as HTMLButtonElement,
            skipFwdBtn: document.getElementById('skipFwdBtn') as HTMLButtonElement,
            bpmSlider: document.getElementById('bpmSlider') as HTMLInputElement,
            bpmValue: document.getElementById('bpmValue') as HTMLInputElement,
            gainSlider: document.getElementById('gainSlider') as HTMLInputElement,
            gainValue: document.getElementById('gainValue') as HTMLSpanElement,
            copyBtn: document.getElementById('copyBtn') as HTMLButtonElement,
            // -- Main panels --
            editor: document.getElementById('editor') as HTMLDivElement,
            error: document.getElementById('error') as HTMLDivElement,
            visualizer: document.getElementById('visualizer') as HTMLDivElement,
            // -- Sidebar --
            scope: document.getElementById('scope') as HTMLDivElement,
            cycleCount: document.getElementById('cycleCount') as HTMLDivElement,
            voiceCount: document.getElementById('voiceCount') as HTMLDivElement,
            sampleCount: document.getElementById('sampleCount') as HTMLDivElement,
            bpmDisplay: document.getElementById('bpmDisplay') as HTMLDivElement,
            // -- Status bar --
            status: document.getElementById('status') as HTMLDivElement,
            liveIndicator: document.getElementById('liveIndicator') as HTMLSpanElement,
        };

        // Event listener handlers
        const handleTransport = async () => this.togglePlayPause();

        const handleStop = () => this.stop();

        const handleSkip = (delta: number) => () => this.skipCycles(delta);

        const resetBpm = () => this.applyBpm(120);

        const onBpmSliderInput = (e: Event) => {
            this.applyBpm(parseInt((e.target as HTMLInputElement).value, 10));
        };

        let bpmValueEdited = false;
        let bpmFocusText = '';

        const onBpmValueInput = () => {
            bpmValueEdited = this.elements.bpmValue.value !== bpmFocusText;
        };

        const commitBpmValue = () => {
            if (!bpmValueEdited) return;
            bpmValueEdited = false;
            const parsed = parseFloat(this.elements.bpmValue.value);
            if (!Number.isFinite(parsed)) {
                const restored = this._shownBpm || String(Math.round(this._exactBpm));
                this.elements.bpmValue.value = restored;
                bpmFocusText = restored;
                return;
            }
            this.applyBpm(parsed);
            const shown = this._shownBpm || String(Math.round(this._exactBpm));
            this.elements.bpmValue.value = shown;
            bpmFocusText = shown;
        };

        const onBpmKeydown = (e: KeyboardEvent) => {
            if (e.key === 'Enter') {
                e.preventDefault();
                bpmValueEdited = this.elements.bpmValue.value !== bpmFocusText;
                commitBpmValue();
                this.elements.bpmValue.blur();
            }
            if (e.key === 'Escape') {
                e.stopPropagation(); // prevent stopping playback
                bpmValueEdited = false;
                const restored = this._shownBpm || String(Math.round(this._exactBpm));
                this.elements.bpmValue.value = restored;
                bpmFocusText = restored;
                this.elements.bpmValue.blur();
            }
        };

        // Select all text on focus so typing immediately replaces the value.
        const onBpmFocus = (e: FocusEvent) => {
            const input = e.target as HTMLInputElement;
            bpmFocusText = input.value;
            bpmValueEdited = false;
            input.select();
        };

        const onBpmWheel = (e: WheelEvent) => {
            e.preventDefault();
            const delta = e.deltaY < 0 ? 1 : -1;
            const step = e.shiftKey ? 10 : 1;
            const current = parseInt(this.elements.bpmSlider.value, 10);
            this.applyBpm(current + delta * step);
        };

        const onBpmValueWheel = (e: WheelEvent) => {
            // Only handle when the input is focused to avoid hijacking page scroll.
            if (document.activeElement !== this.elements.bpmValue) return;
            e.preventDefault();
            const delta = e.deltaY < 0 ? 1 : -1;
            const step = e.shiftKey ? 10 : 1;
            const current = parseInt(this.elements.bpmValue.value, 10) || Math.round(this._exactBpm);
            this.applyBpm(current + delta * step);
            bpmFocusText = this.elements.bpmValue.value;
            bpmValueEdited = false;
        };

        const onGainInput = (e: Event) => {
            const pct = parseInt((e.target as HTMLInputElement).value, 10);
            this.elements.gainValue.textContent = `${pct}%`;
            this.audioManager?.setMonitorGain(pct / 100);
        };

        const resetGain = () => {
            this.elements.gainSlider.value = "100";
            this.elements.gainValue.textContent = '100%';
            this.audioManager?.setMonitorGain(1.0);
        };

        const onGainWheel = (e: WheelEvent) => {
            e.preventDefault();
            const delta = e.deltaY < 0 ? 1 : -1;
            const step = e.shiftKey ? 10 : 1;
            const current = parseInt(this.elements.gainSlider.value, 10);
            const next = Math.max(0, Math.min(200, current + delta * step));
            this.elements.gainSlider.value = String(next);
            this.elements.gainValue.textContent = `${next}%`;
            this.audioManager?.setMonitorGain(next / 100);
        };

        const onCopyCode = async () => {
            const code = this.editor?.getCode() ?? '';
            try {
                await navigator.clipboard.writeText(code);
                this._flashCopyBtn('Copied!');
            } catch {
                // Fallback for browsers without Clipboard API
                this._flashCopyBtn('Failed');
            }
        };

        const onGlobalKeydown = async (e: KeyboardEvent) => {
            // Ctrl+Enter anywhere to play/pause/resume — unless the editor's
            // own keymap already handled it as "evaluate" (it preventDefaults).
            // Without this guard the same keystroke used to evaluate AND then
            // immediately pause.
            if ((e.ctrlKey || e.metaKey) && e.key === 'Enter' && !e.defaultPrevented) {
                e.preventDefault();
                await this.togglePlayPause();
            }
            // Escape anywhere to stop — unless something already handled it
            // (e.g. the editor dismissed an open autocomplete popup, or already
            // stopped from its own keymap). Those call preventDefault.
            if (e.key === 'Escape' && !e.defaultPrevented) {
                this.stop();
            }
        };

        // Examples browser
        const examplesBrowser = new ExamplesBrowser((code: string) => {
            if (window.fileManager) {
                return window.fileManager.loadExampleCode(code);
            }
            this.editor?.setCode(code);
            return true;
        });
        document.getElementById('browseExamples')?.addEventListener('click', () => {
            examplesBrowser.toggle();
        });

        // Event listeners
        this.elements.transportBtn.addEventListener('click', handleTransport);
        this.elements.stopBtn.addEventListener('click', handleStop);
        this.elements.skipBackBtn.addEventListener('click', handleSkip(-SKIP_CYCLES));
        this.elements.skipFwdBtn.addEventListener('click', handleSkip(SKIP_CYCLES));

        this.elements.bpmSlider.addEventListener('input', onBpmSliderInput);
        this.elements.bpmSlider.addEventListener('dblclick', resetBpm);
        this.elements.bpmSlider.addEventListener('touchend', doubleTap(resetBpm));
        this.elements.bpmSlider.addEventListener('wheel', onBpmWheel, {passive: false});

        this.elements.bpmValue.addEventListener('input', onBpmValueInput);
        this.elements.bpmValue.addEventListener('change', commitBpmValue);
        this.elements.bpmValue.addEventListener('blur', commitBpmValue);
        this.elements.bpmValue.addEventListener('focus', onBpmFocus);
        this.elements.bpmValue.addEventListener('keydown', onBpmKeydown);
        this.elements.bpmValue.addEventListener('wheel', onBpmValueWheel, {passive: false});

        this.elements.gainSlider.addEventListener('input', onGainInput);
        this.elements.gainSlider.addEventListener('dblclick', resetGain);
        this.elements.gainSlider.addEventListener('touchend', doubleTap(resetGain));
        this.elements.gainSlider.addEventListener('wheel', onGainWheel, {passive: false});

        this.elements.copyBtn.addEventListener('click', onCopyCode);

        visualsMenu.init({
            onGridModeChange: (mode: VizMode) => {
                // Pre-init the visualizer doesn't exist yet; the persisted mode
                // (written by the menu) is picked up by its constructor.
                this.visualizer?.setMode(mode);
            },
        });

        this._initResizeHandle();
        this._initEditorZoom();

        // Keyboard shortcuts (global)
        document.addEventListener('keydown', onGlobalKeydown);

        // (examples browser is wired above via ExamplesBrowser class)
    }

    private _flashCopyBtn(label: string): void {
        const btn = this.elements.copyBtn;
        const textSpan = btn.querySelector('.btn-text');

        if (!textSpan) return;

        const original = textSpan.textContent;
        textSpan.textContent = label;
        btn.classList.add('copy-btn--flash');

        setTimeout(() => {
            textSpan.textContent = original;
            btn.classList.remove('copy-btn--flash');
        }, 1500);
    }

    _initResizeHandle(): void {
        const handle = document.getElementById('resizeHandle');
        const main = document.querySelector('main');
        if (!handle || !main) return;

        const onMove = (e: MouseEvent | TouchEvent) => {
            const clientX = 'touches' in e ? (e as TouchEvent).touches[0].clientX : (e as MouseEvent).clientX;
            if (this._resizeMoveRafId !== null) return;
            this._resizeMoveRafId = requestAnimationFrame(() => {
                this._resizeMoveRafId = null;
                const mainRect = main.getBoundingClientRect();
                const desiredWidth = mainRect.right - clientX;
                document.documentElement.style.setProperty('--sidebar-width', `${desiredWidth}px`);
            });
        };

        const endDrag = () => {
            if (this._resizeMoveRafId !== null) {
                cancelAnimationFrame(this._resizeMoveRafId);
                this._resizeMoveRafId = null;
            }
            document.removeEventListener('mousemove', onMove as EventListener);
            document.removeEventListener('touchmove', onMove as EventListener);
            document.removeEventListener('mouseup', endDrag);
            document.removeEventListener('touchend', endDrag);

            const finalWidth = getComputedStyle(document.documentElement).getPropertyValue('--sidebar-width').replace('px', '').trim();
            if (finalWidth) {
                localStorage.setItem('sidebar-width', finalWidth);
            }
            document.body.classList.remove('is-resizing');
        };

        const startDragMouse = () => {
            document.addEventListener('mousemove', onMove as EventListener);
            document.addEventListener('mouseup', endDrag);
            document.body.classList.add('is-resizing');
        };

        const startDragTouch = (e: TouchEvent) => {
            // prevent scroll interference
            if (e.cancelable) e.preventDefault();
            document.addEventListener('touchmove', onMove as EventListener, {passive: false});
            document.addEventListener('touchend', endDrag);
            document.body.classList.add('is-resizing');
        };

        const resetSidebar = () => {
            document.documentElement.style.setProperty('--sidebar-width', '300px');
            localStorage.removeItem('sidebar-width');
        };

        handle.addEventListener('mousedown', startDragMouse);
        handle.addEventListener('touchstart', startDragTouch as EventListener, {passive: false});
        handle.addEventListener('dblclick', resetSidebar);
    }

    _initEditorZoom(): void {
        const MIN = 10;
        const MAX = 32;
        const STEP = 2;

        let size = parseInt(localStorage.getItem('editor-font-size') || '14', 10);

        const apply = (s: number) => {
            size = Math.max(MIN, Math.min(MAX, s));
            const pxValue = `${size}px`;
            document.documentElement.style.setProperty('--editor-font-size', pxValue);
            localStorage.setItem('editor-font-size', String(size));
            (document.getElementById('editorZoomValue') as HTMLElement).textContent = pxValue;
            // Reconfigure font size through CodeMirror's compartment system
            // so it triggers a full layout pass including gutter recalculation
            this.editor?.setFontSize(size);
        };

        const handleZoomOut = () => apply(size - STEP);
        const handleZoomIn = () => apply(size + STEP);

        const onEditorKeydown = (e: KeyboardEvent) => {
            if (!e.ctrlKey && !e.metaKey) return;
            if (e.key === '=' || e.key === '+') {
                e.preventDefault();
                apply(size + STEP);
            } else if (e.key === '-') {
                e.preventDefault();
                apply(size - STEP);
            }
        };

        const onEditorWheel = (e: WheelEvent) => {
            if (!e.ctrlKey && !e.metaKey) return;
            e.preventDefault();
            const delta = e.deltaY < 0 ? 1 : -1;
            apply(size + delta * STEP);
        };

        (document.getElementById('editorZoomValue') as HTMLElement).textContent = `${size}px`;
        document.getElementById('editorZoomOut')!.addEventListener('click', handleZoomOut);
        document.getElementById('editorZoomIn')!.addEventListener('click', handleZoomIn);

        // Ctrl+= / Ctrl+- / Ctrl+Scroll when editor is focused
        this.elements.editor.addEventListener('keydown', onEditorKeydown);
        this.elements.editor.addEventListener('wheel', onEditorWheel, {passive: false});
    }

    resetUI(): void {
        const el = this.elements;

        el.transportBtn.classList.remove('transport--playing', 'transport--paused');
        setTransportLabel(el.transportBtn, 'Play', 'play');
        el.transportBtn.disabled = false;
        el.stopBtn.disabled = true;
        el.skipBackBtn.disabled = true;
        el.skipFwdBtn.disabled = true;
        el.cycleCount.textContent = '0.00';
        el.voiceCount.textContent = '0';
    }

    async initAudio(): Promise<void> {
        this.setStatus('Loading WASM...');

        let wasmModule: WasmModule;
        let StrudelAudioManagerCtor: typeof import('../audio-manager.js').StrudelAudioManager;
        let PatternSchedulerCtor: typeof import('../scheduler.js').PatternScheduler;
        let SampleLoaderCtor: typeof import('../sample-loader.js').SampleLoader;
        let sampleRate: number;

        try {
            [wasmModule, {StrudelAudioManager: StrudelAudioManagerCtor}, {PatternScheduler: PatternSchedulerCtor}, {SampleLoader: SampleLoaderCtor}] = await Promise.all([
                import('../pkg/strudel_audio_wasm.js') as Promise<WasmModule>,
                import('../audio-manager.js'),
                import('../scheduler.js'),
                import('../sample-loader.js'),
            ]);

            // Initialize WASM
            this.wasm = wasmModule;

            // Create audio manager
            this.audioManager = new StrudelAudioManagerCtor();
            this.audioManager.configureOutputDevice(this._outputDeviceId);
            this.audioManager.onCrash = () => this._handleAudioCrash();
            sampleRate = await this.audioManager.init(wasmModule.default, wasmModule.MainThreadProcessor);
        } catch (e) {
            this.setStatus('Error: ' + (e as Error).message);
            console.error('Init failed:', e);
            return;
        }

        this.processor = this.audioManager.getProcessor();
        // A new graph starts at unity; the slider may say otherwise.
        this.audioManager.setMonitorGain(Number(this.elements.gainSlider.value) / 100);

        const audioContext = this.audioManager.getAudioContext()!;

        // Create scheduler
        this.scheduler = new PatternSchedulerCtor(
            this.processor!,
            audioContext
        );
        this.scheduler.audioManager = this.audioManager;
        // Both are optional in the Web Audio spec. WebKit only shipped
        // outputLatency in Safari 18.4 (March 2025), so on macOS 15.x it reads
        // `undefined` and `undefined + baseLatency` is NaN. visualLatency feeds
        // only the rAF loop, never _liveCurrentCycle, so a NaN there keeps audio
        // playing while every cycle-driven visual — the cycle strip, Stage /
        // COCKPIT, and the active-note flash — silently draws nothing and the
        // Cycle readout shows NaN (#80).
        this.scheduler.visualLatency =
            finiteOr0(audioContext.outputLatency) + finiteOr0(audioContext.baseLatency);

        // Scheduler callbacks
        this.scheduler.onCycleUpdate = this.handleCycleUpdate;
        this.scheduler.onPatternInstalled = this._onPatternInstalled;
        this.scheduler.onLaunchArmed = (b) => launchQuantum.setArmed(b);
        this.scheduler.onSongStarted = () => this.onSongStarted?.();
        this.scheduler.onTick = (cycle) => this.onTick?.(cycle);
        this.scheduler.launchQuantum = launchQuantum.cycles;

        const analyser = this.audioManager.getAnalyser()!;

        // Create visualizer and wire scheduler into visualizer so it can borrow the pattern during render
        this.visualizer = new PatternVisualizer(
            this.elements.visualizer,
            this.audioManager.getWasmMemory()!,
            wasmModule.getCycleViewBufPtr(),
            wasmModule.getPianoRectsBufPtr(),
        );
        this.visualizer.scheduler = this.scheduler;

        // Create scope visualizer using the analyser already connected in audio manager
        this.scope = new ScopeVisualizer(this.elements.scope);
        this.scope.setAnalyser(analyser);

        this.visualizer.setAudioAnalyser(analyser);

        // Ambient music-reactive visualization — lives behind #editor in the
        // pattern console pane. Auto-starts and stays on by default; safe to
        // call again after a worklet-crash re-init, it just swaps analysers
        // (and refreshes the pattern-source memory reference).
        const patternSource = {
            scheduler: this.scheduler,
            memory: this.audioManager.getWasmMemory()!,
            cycleViewPtr: wasmModule.getCycleViewBufPtr(),
        };
        this.patternSource = patternSource;
        ambientViz.attach(analyser, patternSource);
        oscOut.attach(patternSource);

        // Capture pointers for active-note highlighting
        this._wasmMemory = this.audioManager.getWasmMemory()!;
        this._activeLocations = new ActiveLocations(this._wasmMemory, wasmModule.getActiveLocsBufPtr());
        setWasmMemory(this._wasmMemory);

        // BPM is published by parsePattern into a single-f64 cell; we just keep
        // a view over it and read `[0]` after each parse. NaN = no value in code.
        const currentBpmPtr = wasmModule.getCurrentBpmPtr();
        this.bpmView = new Float64Array(this._wasmMemory.buffer, currentBpmPtr, 1);

        // Missing-soundfont bitsets, populated by pattern.queryMissingBanks().
        // gmBits: 4×u32 = 128 GM instruments. gmSampleBits: one u32 per
        // instrument selecting which soundfont variants are referenced.
        this.gmBitsView = new Uint32Array(this._wasmMemory.buffer, wasmModule.getMissingGMBitsPtr(), 4);
        this.gmSampleBitsView = new Uint32Array(this._wasmMemory.buffer, wasmModule.getMissingGMSampleBitsPtr(), 128);

        // Missing-manifest-bank ring (u32 count + 32 name slots of 32 bytes),
        // populated by queryMissingBanks with referenced-but-unloaded bank
        // names. The trigger only acts on names the strudel sample set owns,
        // so this stays inert in Cycletron mode.
        const missingManifestBufPtr = wasmModule.getMissingManifestBanksBufPtr();
        this.manifestBuf = new Uint8Array(this._wasmMemory.buffer, missingManifestBufPtr, 4 + 32 * 32);
        this.manifestCountView = new Uint32Array(this._wasmMemory.buffer, missingManifestBufPtr, 1);

        this.hideError();
        // A worklet that threw during init already moved us to Crashed.
        if (this.engine === EngineState.Starting) this.engine = EngineState.Ready;

        // Create sample loader
        this.sampleLoader = new SampleLoaderCtor(
            this.processor!,
            audioContext,
            this.audioManager
        );

        // When the scheduler scans ahead and finds GM instruments that aren't
        // loaded yet (e.g. `s("piano")`), fetch + register their soundfonts.
        this.scheduler.onMissingBanks = () => this._loadMissingBanks();

        try {
            this.elements.sampleCount.textContent = 'Loading...';
            if (await this._initActiveSampleSet()) {
                // A downloaded sample set is active; banks come from its manifests.
            } else {
                const drums = await this.sampleLoader!.loadEssentialDrums();
                if (!this.isInitialized) return;

                // Load bundled kits + colors + melodic/speech expansion banks,
                // then library packs the user enabled.
                void Promise.all([
                    this.sampleLoader!.loadMachineKits(),
                    this.sampleLoader!.loadPercussionColors(),
                    this.sampleLoader!.loadInstrumentBanks(),
                    this.sampleLoader!.loadVcslBanks(),
                    this.loadEnabledPacks(),
                ]).then(([machineCount, colorNames, instrumentNames, vcslNames, packSamples]) => {
                    if (!this.isInitialized) return;
                    const extraBanks = [...colorNames, ...instrumentNames, ...vcslNames];
                    const total = drums + machineCount + extraBanks.length + packSamples;
                    this.elements.sampleCount.textContent = `${total}`;
                    if (extraBanks.length && isTauri) {
                        void invoke('register_sound_banks', {names: extraBanks}).catch((e) => {
                            console.warn('[app] register_sound_banks failed; the AI will not know these banks', e);
                        });
                    }
                    document.dispatchEvent(new CustomEvent('sounds:changed'));
                });

                this.elements.sampleCount.textContent = `${drums} drums`;
            }
        } catch (e) {
            if (!this.isInitialized) return;
            this.elements.sampleCount.textContent = 'Failed';
            console.warn('Sample loading failed:', e);
        }

        this.audioManager.discardAllocLog();

        this.setStatus(`Ready! v${wasmModule.version()} @ ${sampleRate!}Hz Worklet`);
        metronome.onAudioReady();

        // Start stats update
        this.startStatsUpdate();
    }

    startStatsUpdate(): void {
        if (this.statsInterval) clearInterval(this.statsInterval);
        this.statsInterval = setInterval(this.updateStats, 100);
    }

    /**
     * Downloaded-sample-set boot: build the bank → source map from the active
     * set's localized manifests (first source wins, mirroring strudio's
     * registration order), eager-load the default drum voices so the first
     * `s("bd sd hh")` isn't silent, and load the user's enabled packs.
     * Everything else loads lazily via [`_loadMissingBanks`]. Returns false
     * when the bundled set is active (or the active set isn't usable) — the
     * caller then loads the bundled banks.
     */
    private async _initActiveSampleSet(): Promise<boolean> {
        if (!isTauri) return false;
        let sources: SampleSourceManifest[] | null;
        try {
            sources = await invoke<SampleSourceManifest[] | null>('get_active_sample_set_manifests');
        } catch (e) {
            console.warn('[App] active sample set unavailable, using bundled set:', e);
            return false;
        }
        if (!sources) return false; // bundled set active
        for (const source of sources) {
            for (const key of Object.keys(source.manifest)) {
                if (key.startsWith('_') || this._bankToSetSource.has(key)) continue;
                this._bankToSetSource.set(key, source);
            }
        }

        const eager = ['bd', 'sd', 'hh', 'cp', 'oh', 'rim', 'lt', 'mt', 'ht', 'cr', 'rd'];
        await Promise.all(eager.map((name) => this._triggerLoadManifestBank(name)));
        await this.loadEnabledPacks();
        if (!this.isInitialized) return true;

        this.elements.sampleCount.textContent = `sample set (${this._bankToSetSource.size} banks)`;
        document.dispatchEvent(new CustomEvent('sounds:changed'));
        return true;
    }

    /**
     * Load one bank from the strudel set, de-duped by name. Local files are
     * read through the Tauri side (`read_audio_file`) — no CSP exemption
     * needed; the rare absolute-URL entry streams like the engine would.
     * On failure the de-dupe key is cleared so a later tick can retry.
     */
    private async _triggerLoadManifestBank(bankName: string): Promise<void> {
        if (this._loadedManifestBanks.has(bankName)) return;
        const retry = this._manifestBankRetries.get(bankName);
        if (retry && Date.now() < retry.retryAfter) return;
        const source = this._bankToSetSource.get(bankName);
        if (!source || !this.sampleLoader) return;
        const value = source.manifest[bankName];
        if (value === undefined) return;
        this._loadedManifestBanks.add(bankName);

        const recordFailure = () => {
            this._loadedManifestBanks.delete(bankName);
            const attempts = (retry?.attempts ?? 0) + 1;
            this._manifestBankRetries.set(bankName, {
                attempts,
                retryAfter: Date.now() + nextRetryDelayMs(attempts - 1),
            });
        };

        const dir = source.dir;
        try {
            const loaded = await this.sampleLoader.loadManifestBank(bankName, value, (path) =>
                path.startsWith('http://') || path.startsWith('https://')
                    ? fetch(path, {mode: 'cors'}).then((r) => {
                        if (!r.ok) throw new Error(`HTTP ${r.status}`);
                        return r.arrayBuffer();
                    })
                    : invoke<ArrayBuffer>('read_audio_file', {path: `${dir}/${path}`}),
            );
            if (loaded > 0) {
                this._manifestBankRetries.delete(bankName);
            } else {
                recordFailure();
            }
        } catch (e) {
            recordFailure();
            console.warn(`[App] manifest bank load failed for '${bankName}':`, e);
        }
    }

    /**
     * Scheduler callback: read the missing-GM-instrument bitsets the engine
     * populated via `queryMissingBanks`, and kick off a soundfont load for each
     * referenced (instrument, variant) that isn't already loaded/in-flight.
     * Also drains the missing-manifest-banks ring (strudel sample-set mode).
     */
    private _loadMissingBanks(): void {
        if (!this.sampleLoader || !this.gmBitsView || !this.gmSampleBitsView) return;
        const instBits = this.gmBitsView;
        const sampleBits = this.gmSampleBitsView;

        for (let i = 0; i < 128; i++) {
            if ((instBits[i >> 5] & (1 << (i & 31))) === 0) continue;
            const needed = sampleBits[i];
            if (needed === 0) continue;
            for (let s = 0; s < 32; s++) {
                if ((needed >> s) & 1) {
                    this._triggerLoadByInstrumentAndSampleIdx(i, s);
                }
            }
        }

        if (this.manifestBuf && this.manifestCountView && this._bankToSetSource.size > 0) {
            const count = this.manifestCountView[0];
            for (let i = 0; i < count; i++) {
                const off = 4 + i * 32;
                const len = this.manifestBuf[off];
                if (len === 0) continue;
                // .slice() copies out of the shared WASM memory — TextDecoder
                // can't read a SharedArrayBuffer-backed view directly.
                const name = MANIFEST_NAME_DECODER.decode(this.manifestBuf.slice(off + 1, off + 1 + len));
                void this._triggerLoadManifestBank(name);
            }
        }
    }

    /**
     * Load one GM instrument variant's WebAudioFont, de-duped so the same font
     * is never fetched twice. On failure the de-dupe key is cleared so a later
     * tick can retry.
     */
    private _triggerLoadByInstrumentAndSampleIdx(index: number, sampleIdx: number): void {
        if (index < 0 || index >= GM_BANK_NAMES.length) return;
        const fonts = GM_FONT_FILES[index];
        if (!fonts || sampleIdx >= fonts.length) return;
        const fontFile = fonts[sampleIdx];
        if (!fontFile) return;

        // Numeric key: instrument index in high bits, variant in low bits.
        const key = (index << 16) | sampleIdx;
        if (this._loadedSoundfonts.has(key)) return;
        const retry = this._soundfontRetries.get(key);
        if (retry && Date.now() < retry.retryAfter) return;
        this._loadedSoundfonts.add(key);

        const recordFailure = () => {
            this._loadedSoundfonts.delete(key);
            const attempts = (retry?.attempts ?? 0) + 1;
            this._soundfontRetries.set(key, {
                attempts,
                retryAfter: Date.now() + nextRetryDelayMs(attempts - 1),
            });
        };

        const bankName = GM_BANK_NAMES[index];
        void this.sampleLoader!.loadWebAudioFont(bankName, fontFile, sampleIdx)
            .then((zones) => {
                if (zones > 0) {
                    this._soundfontRetries.delete(key);
                } else {
                    recordFailure();
                }
            })
            .catch((e: unknown) => {
                console.warn(`[App] soundfont load failed for '${bankName}:${sampleIdx}':`, e);
                recordFailure();
            });
    }

    /**
     * Decode banks returned by pack commands (`enable_pack` / `load_enabled_packs`).
     * Returns total samples loaded across banks.
     */
    async loadPackBanks(
        banks: Array<{name: string; files: string[]}>,
    ): Promise<number> {
        if (!this.sampleLoader || !this.isInitialized || !isTauri) return 0;

        let total = 0;
        const loadedNames: string[] = [];
        for (const bank of banks) {
            const datas = await Promise.all(
                bank.files.map((p) => invoke<ArrayBuffer>('read_audio_file', {path: p})),
            );
            const n = await this.sampleLoader.loadLocalBank(bank.name, datas);
            if (!this.isInitialized) return total;
            if (n > 0) {
                total += n;
                loadedNames.push(bank.name);
            }
        }
        if (loadedNames.length) {
            await invoke('register_sound_banks', {names: loadedNames});
        }
        return total;
    }

    /** Load every pack listed in `Packs/enabled.json`. Returns sample count. */
    async loadEnabledPacks(): Promise<number> {
        if (!this.sampleLoader || !this.isInitialized || !isTauri) return 0;
        try {
            const packs = await invoke<
                Array<{id: string; banks: Array<{name: string; files: string[]}>; skipped: string[]}>
            >('load_enabled_packs');
            let total = 0;
            for (const pack of packs) {
                if (pack.skipped?.length) {
                    console.warn(`[packs] ${pack.id} skipped banks:`, pack.skipped);
                }
                total += await this.loadPackBanks(pack.banks);
                if (!this.isInitialized) return total;
            }
            return total;
        } catch (e) {
            console.warn('[packs] load_enabled_packs failed', e);
            return 0;
        }
    }

    debouncedEvaluate = this.debounce((code: string) => {
        // Safety: don't evaluate if we are currently cleaning up
        if (!this.isInitialized || !this.audioManager) return;

        try {
            const {pattern, bpm} = this.parsePatternWithTempo(code);
            // Hot-swap without resetting the clock so the pattern continues
            // from the current cycle position instead of jumping to 0.
            this._swapPattern(pattern, bpm);
            this.hideError();
            if (this.editor) this.editor.replaced = false;
        } catch (e) {
            const msg = (e as Error).message || String(e);
            this.showError(msg);
        }
    }, 100);

    /**
     * Hand a freshly parsed pattern to the scheduler, applying the side effects
     * that have to move with it.
     *
     * Under launch quantization the scheduler holds the swap until the next
     * boundary and calls {@link _onPatternInstalled} then, so tempo and the
     * visualizer cache never run ahead of what is actually sounding.
     */
    private _swapPattern(pattern: PatternHandle, bpm: number | undefined): void {
        if (!this.scheduler!.setPatternQuantized(pattern, bpm)) {
            this._onPatternInstalled(bpm);
        }
    }

    /**
     * Re-apply the pattern after a mute/solo change. Routed through the same
     * quantized swap as an evaluate, so mutes land on the bar line too. Never
     * arms audio or starts the transport — toggling a mute while stopped
     * should stay stopped. While paused the swap is immediate, so Resume
     * plays the new mix.
     */
    private _reapplyMix = (): void => {
        if (!this.isInitialized || !this.editor) return;
        if (this.playbackState === PlaybackState.Stopped) return;
        try {
            const {pattern, bpm} = this.parsePatternWithTempo(this.editor.getCode());
            this._swapPattern(pattern, bpm);
        } catch {
            // Buffer is mid-edit and doesn't parse; the next evaluate picks it up.
        }
    };

    /** Tell OSC listeners where the transport went. `cps = bpm / 240`. */
    private _announceTransport(state: 'playing' | 'paused' | 'stopped'): void {
        // The scheduler's tempo, not the slider's: the slider rounds to whole BPM.
        const bpm = currentBpm();
        oscOut.transport(state, bpm, bpm / 240);
    }

    private _onPatternInstalled = (bpm: number | undefined): void => {
        this.visualizer?.resetCache();
        // Redraw the sequence grid now rather than waiting for the next frame,
        // matching what the keystroke path did before it shared this code.
        this.visualizer?.render();
        // Every evaluate re-applies the pattern's `setbpm`. In a Link session
        // only an edit to it counts, so an unchanged one doesn't drag the
        // session back after a peer moved it.
        const edited = bpm !== this._patternBpm;
        this._patternBpm = bpm;
        this.applyBpm(bpm !== undefined && (edited || !linkSync.active) ? bpm : currentBpm());
    };

    parsePatternWithTempo(code: string): { pattern: PatternHandle; bpm: number | undefined } {
        // Mute/solo is an override layer over the buffer, not an edit to it.
        // The transform preserves byte offsets, so active-note locations
        // reported against the parsed source still map onto the editor.
        const pattern = this.wasm!.parsePattern(mixer.transform(code));
        const raw = this.bpmView ? this.bpmView[0] : NaN;
        return {pattern, bpm: isNaN(raw) ? undefined : raw};
    }

    async evaluate(code: string): Promise<void> {
        // This evaluate supersedes a pending keystroke one for the same text.
        this.debouncedEvaluate.cancel();
        if (!(await this._engineForTransport())) return;

        let pattern: PatternHandle;
        try {
            const result = this.parsePatternWithTempo(code);
            pattern = result.pattern;
            mixer.refresh(code);

            // Hot-swap without resetting the clock so the pattern continues
            // from the current cycle position instead of jumping to 0.
            this._swapPattern(pattern, result.bpm);
        } catch (e) {
            const msg = (e as Error).message || String(e);
            this.showError(msg); // Normal syntax error
            return;
        }

        // From pause, carry on from where it paused.
        if (this.playbackState === PlaybackState.Paused) {
            this.scheduler!.resume();
            this._enterPlayingState();
        } else if (this.playbackState !== PlaybackState.Playing) {
            this.scheduler!.start();
            this._enterPlayingState();
        }

        this.hideError();
        if (this.editor) this.editor.replaced = false;
        void this.updateInspect(code);
    }

    async ensureAudioInitialized(): Promise<boolean> {
        switch (this.engine) {
            case EngineState.Ready:
                return true;
            case EngineState.Starting:
            case EngineState.Restarting:
                return false;
            case EngineState.Crashed:
                await this._rebuildEngine(false);
                return this.isInitialized;
            case EngineState.Off:
                break;
        }
        this.engine = EngineState.Starting;

        const btn = this.elements.transportBtn;
        btn.disabled = true;
        setTransportLabel(btn, 'Starting…');

        try {
            await this.initAudio();
            await new Promise<void>(resolve => requestAnimationFrame(() => resolve()));
            return this.isInitialized;
        } catch (e) {
            console.error('Audio init failed:', e);
            this.showError('Could not start audio engine.');
            return false;
        } finally {
            // Widened on purpose: the crash handler may have moved the engine
            // during the awaits, which TypeScript's narrowing does not see.
            const engine = this.engine as EngineState;
            // A failed init goes back to Off; a crash during init stays Crashed
            // and keeps the 'Restart audio' label its handler set.
            if (engine === EngineState.Starting) this.engine = EngineState.Off;

            if (this.playbackState !== PlaybackState.Playing && engine !== EngineState.Crashed) {
                setTransportLabel(btn, 'Play', 'play');
                btn.classList.remove('transport--playing');
                btn.disabled = false;
            }
        }
    }

    /**
     * Bring the engine to Ready for a transport press. False means the press
     * was consumed: it started or rebuilt the engine, which then plays the
     * editor code, or one of those is already in flight.
     */
    private async _engineForTransport(): Promise<boolean> {
        if (this.engine === EngineState.Ready) return true;
        if (this.engine === EngineState.Crashed) await this._recoverFromAudioCrash();
        else if (this.engine === EngineState.Off) await this._initAndPlay();
        return false;
    }

    /** Fired when a song started with {@link startSongAt} is first heard. */
    onSongStarted: (() => void) | null = null;

    /** Every scheduling tick with the live cycle, window hidden or not. */
    onTick: ((cycle: number) => void) | null = null;

    /**
     * Parse a whole song, as written: the mixer's mutes belong to the buffer on
     * screen, not to a song that hasn't started.
     */
    parseSong(code: string): {pattern: PatternHandle; bpm: number | undefined} {
        const pattern = this.wasm!.parsePattern(code);
        const raw = this.bpmView ? this.bpmView[0] : NaN;
        return {pattern, bpm: isNaN(raw) ? undefined : raw};
    }

    /** Start loading the sounds a song's opening cycles use, before it plays. */
    preloadSong(pattern: PatternHandle, cycles: number): void {
        pattern.queryMissingBanks(0, cycles);
        this._loadMissingBanks();
    }

    /** Start a song at cycle `boundary` of the playing one; see `PatternScheduler.setPatternAt`. */
    startSongAt(pattern: PatternHandle, boundary: number, bpm: number | undefined): void {
        this.scheduler!.setPatternAt(pattern, boundary, bpm);
    }

    /** True while a song started with {@link startSongAt} hasn't been heard yet. */
    get songPending(): boolean {
        return this.scheduler?.songPending ?? false;
    }

    /** Drop a song armed with {@link startSongAt}; false if none was, or it is already landing. */
    cancelSong(): boolean {
        return this.scheduler?.cancelSong() ?? false;
    }

    /** Show a song's code that is already playing, without evaluating it again. */
    showPlayingCode(code: string): void {
        if (!this.editor) return;
        this.debouncedEvaluate.cancel();
        this._suppressNextCodeChange = true;
        mixer.reset();
        this.editor.setCode(code);
        // The installed pattern is this code: its note spans already match.
        this.editor.replaced = false;
    }

    async replaceCodeAndPlay(code: string): Promise<void> {
        if (!this.editor) return;

        // A keystroke evaluation still pending from before the swap would
        // re-apply the old pattern on top of the new document.
        this.debouncedEvaluate.cancel();
        this._suppressNextCodeChange = true;
        // A different document: mute/solo positions don't carry over.
        mixer.reset();
        this.editor.setCode(code);
        await this.evaluate(code);
    }

    /**
     * Resume the AudioContext if it isn't running. A browser leaves one made
     * before any click on the page suspended (WebKit: interrupted) until
     * resume() is called from a click, so every start passes through here.
     */
    private _wakeAudio(): void {
        const ctx = this.audioManager?.getAudioContext();
        if (ctx && ctx.state !== 'running') void ctx.resume();
    }

    private _enterPlayingState(): void {
        this._wakeAudio();
        this.playbackState = PlaybackState.Playing;
        this._announceTransport('playing');

        this._setTransportPlaying();
        this.elements.stopBtn.disabled = false;
        this.elements.skipBackBtn.disabled = false;
        this.elements.skipFwdBtn.disabled = false;
        this.scope?.startAnimation();
        this.visualizer?.startAnimation();
        // Guard the analyser-fed visualizers against output-device resets
        // (OBS capture, Bluetooth, etc.) that silently stall the AnalyserNode.
        this.audioManager?.startAnalyserWatchdog();

        this.elements.liveIndicator.classList.remove('indicator-paused');
        this.elements.liveIndicator.classList.add('active');
        metronome.onPlaybackStarted();
    }

    /** Store the preferred audio output device ID across initial boot and engine rebuilds. */
    setOutputDevice(deviceId: string | null): void {
        this._outputDeviceId = deviceId || null;
        if (this.audioManager) {
            void this.audioManager.setOutputDevice(this._outputDeviceId);
        }
    }

    async play(): Promise<void> {
        if (this._awaitingLinkBar) return;
        const stops = this._stopPresses;
        if (!(await this._waitForLinkBarStart(stops))) return;
        const code = this.editor!.getCode();
        await this.evaluate(code);
    }

    private async _waitForLinkBarStart(stops: number): Promise<boolean> {
        if (!linkSync.active || linkSync.peers === 0) return true;
        this._awaitingLinkBar = true;
        this.elements.stopBtn.disabled = false;
        try {
            await this._awaitLinkBar();
        } finally {
            this._awaitingLinkBar = false;
        }
        if (this._stopPresses !== stops) {
            if (this.playbackState === PlaybackState.Stopped) {
                this.elements.stopBtn.disabled = true;
            }
            return false;
        }
        return true;
    }

    /**
     * Hold a start until the Link session's bar line so it lands in phase.
     * Returns immediately when Link is off or has no peers.
     *
     * The status line is the feedback here: a bar is up to two seconds at
     * common tempos, and a Play press that does nothing for that long reads as
     * a broken button rather than as quantization.
     */
    private async _awaitLinkBar(): Promise<void> {
        if (!linkSync.active || linkSync.peers === 0) return;
        const previous = this.elements.status.textContent;
        this.setStatus('Waiting for Link bar…');
        const waited = await linkSync.waitForBar();
        if (waited > 0 && this.elements.status.textContent === 'Waiting for Link bar…') {
            this.setStatus(previous ?? '');
        }
    }

    private _linkResyncing = false;

    /**
     * Re-align live playback to the shared Ableton Link bar line on the next
     * downbeat without stopping the transport, preserving the integer bar index
     * so multi-bar section forms stay in place.
     */
    async resyncLinkBar(): Promise<{ok: boolean; reason?: string}> {
        if (!linkSync.active) {
            return {ok: false, reason: 'Ableton Link is off — enable it in Preferences → Ableton Link first.'};
        }
        if (linkSync.peers === 0) {
            return {ok: false, reason: 'No Ableton Link peers on the session yet.'};
        }
        if (this.playbackState !== PlaybackState.Playing || !this.scheduler) {
            return {ok: false, reason: 'Start playback first — Play already aligns to the Link bar.'};
        }
        if (this._linkResyncing) return {ok: true};

        this._linkResyncing = true;
        try {
            await this._awaitLinkBar();
            if (this.playbackState === PlaybackState.Playing && this.scheduler) {
                const targetBar = Math.max(0, Math.round(this.scheduler.cycle));
                this.scheduler.seekTo(targetBar);
                this.setStatus('Synced to Link bar');
            }
            return {ok: true};
        } finally {
            this._linkResyncing = false;
        }
    }

    /**
     * Pause playback. Fades out the GainNode to silence, then stops the
     * scheduler. The AudioContext is intentionally NOT suspended - suspend()
     * causes an OS-level discontinuity click regardless of graph output.
     * The render loop keeps running so the worklet is never starved of samples.
     */
    pause(): void {
        if (this.playbackState !== PlaybackState.Playing) return;
        this.playbackState = PlaybackState.Paused;
        this._announceTransport('paused');

        // Stop scheduling new events. clearEvents() flushes the lookahead
        // queue so those events don't double-fire on resume.
        this.scheduler!.pause();

        const btn = this.elements.transportBtn;
        btn.classList.remove('transport--playing');
        btn.classList.add('transport--paused');
        setTransportLabel(btn, 'Resume', 'play');
        btn.disabled = false;

        this.elements.stopBtn.disabled = false;
        this.scope!.pauseAnimation();
        this.audioManager?.stopAnalyserWatchdog();

        this.elements.liveIndicator.classList.remove('active');
        this.elements.liveIndicator.classList.add('indicator-paused');
    }

    /**
     * Resume from a paused state. Fades the GainNode back in and restarts
     * the scheduler. startTime is reconstructed from pausedCycle since
     * currentTime kept advancing while the context remained running.
     */
    async resume(): Promise<void> {
        if (this.playbackState !== PlaybackState.Paused || this._awaitingLinkBar) return;
        const stops = this._stopPresses;
        if (!(await this._waitForLinkBarStart(stops))) return;
        // The gate yields, so re-check: a Stop during the wait must not be
        // undone by the resume it was racing.
        if (this.playbackState !== PlaybackState.Paused) return;

        this.scheduler!.resume();
        this._enterPlayingState();
    }

    /**
     * Transport button handler: cycles Stopped->Play, Playing->Pause, Paused->Resume.
     * On first press, initializes audio then plays immediately.
     */
    async togglePlayPause(): Promise<void> {
        if (this._awaitingLinkBar) {
            this.stop();
            return;
        }
        if (!(await this._engineForTransport())) return;
        switch (this.playbackState) {
            case PlaybackState.Stopped:
                await this.play();
                break;
            case PlaybackState.Playing:
                this.pause();
                break;
            case PlaybackState.Paused:
                await this.resume();
                break;
        }
    }

    /**
     * Reset state after an AudioWorkletProcessor crash. The worklet stops
     * calling process() permanently once it throws, so no audio is possible
     * until we rebuild the AudioContext + shared memory from scratch. Surfaces
     * the error to the user and arms the next Play press to re-init.
     */
    private _handleAudioCrash(): void {
        // A second throw from the same dead worklet, or one from a graph that
        // is already being torn down.
        if (this.engine === EngineState.Crashed || this.engine === EngineState.Restarting) return;
        // Leaving Ready stops debouncedEvaluate and the rest of the app poking
        // at the dead scheduler/processor.
        this.engine = EngineState.Crashed;

        try { this.scheduler?.stop(); } catch { /* worklet is dead, ignore */ }
        this.playbackState = PlaybackState.Stopped;

        const btn = this.elements.transportBtn;
        btn.classList.remove('transport--playing', 'transport--paused');
        setTransportLabel(btn, 'Restart audio', 'restart');
        btn.disabled = false;

        this.elements.stopBtn.disabled = true;
        this.elements.skipBackBtn.disabled = true;
        this.elements.skipFwdBtn.disabled = true;
        this.elements.liveIndicator.classList.remove('active', 'indicator-paused');

        this.showError('Audio engine crashed — press Play to restart.');
    }

    /**
     * Full teardown + re-init triggered by the next Play press after a crash.
     * Preserves the current editor code; once the new audio engine is ready
     * it evaluates that code so playback resumes from the same pattern.
     */
    private async _recoverFromAudioCrash(): Promise<void> {
        if (this.engine !== EngineState.Crashed) return;
        await this._rebuildEngine(true);
    }

    /**
     * Tear the audio graph down and build it again, then play the editor code
     * when `play`. dispose() holds the engine busy until the old graph is gone,
     * so a transport press in the meantime is dropped, not raced.
     */
    private async _rebuildEngine(play: boolean): Promise<void> {
        const btn = this.elements.transportBtn;
        btn.disabled = true;
        setTransportLabel(btn, 'Restarting…');

        await this.dispose();
        this.hideError();
        if (play) await this._initAndPlay();
        else await this.ensureAudioInitialized();
    }

    /**
     * Tear down and re-init the audio stack so sample loading re-runs against
     * the (possibly changed) active sample set — same machinery as crash
     * recovery. Resumes playback if something was playing; a no-op before
     * first audio init (that init will already use the new set).
     */
    async reloadSampleSet(): Promise<void> {
        if (this.engine !== EngineState.Ready) return;
        await this._rebuildEngine(this.playbackState === PlaybackState.Playing);
    }

    /**
     * Initialize audio on first interaction, then play immediately.
     *
     * A requestAnimationFrame barrier before play() gives the AudioWorklet one
     * full render quantum to settle after init before the scheduler starts
     * dispatching events, preventing the audio overlap that occurs when both
     * happen in the same microtask chain as audioManager.init() resolving.
     */
    private async _initAndPlay(): Promise<void> {
        const ready = await this.ensureAudioInitialized();
        if (!ready) {
            return;
        }

        await this.play();
    }

    /** Update transport button to the "currently playing" appearance. */
    private _setTransportPlaying(): void {
        const btn = this.elements.transportBtn;
        btn.classList.remove('transport--paused');
        btn.classList.add('transport--playing');
        setTransportLabel(btn, 'Pause', 'pause');
        btn.disabled = false;
    }

    /**
     * Jump the transport by `delta` cycles (negative = back). Works while
     * playing or paused; a no-op when stopped. The scheduler re-anchors the
     * clock so audio continues in phase from the new cycle.
     */
    skipCycles(delta: number): void {
        if (this.playbackState === PlaybackState.Stopped) return;
        this.scheduler?.seekBy(delta);
    }

    stop(): void {
        this._stopPresses++;
        midiMonitor.allNotesOff();
        if (this._awaitingLinkBar) {
            this._awaitingLinkBar = false;
            this.setStatus('Stopped');
        }
        if (this.playbackState === PlaybackState.Stopped) {
            this.elements.stopBtn.disabled = true;
            return;
        }

        this.scheduler?.stop();
        this.playbackState = PlaybackState.Stopped;
        this._announceTransport('stopped');

        const btn = this.elements.transportBtn;
        btn.classList.remove('transport--playing', 'transport--paused');
        setTransportLabel(btn, 'Play', 'play');
        btn.disabled = false;

        this.elements.stopBtn.disabled = true;
        this.elements.skipBackBtn.disabled = true;
        this.elements.skipFwdBtn.disabled = true;

        this.elements.liveIndicator.classList.remove('active', 'indicator-paused');

        this.elements.cycleCount.textContent = '0.00';
        this.editor?.clearInspect();
        this.applyActiveNotes(null);
        this.scope!.stopAnimation();
        this.visualizer!.stopAnimation();
        this.audioManager?.stopAnalyserWatchdog();
        // Pattern was freed by scheduler.stop() above, so render() will
        // clearRect and return early - leaving the canvas blank, matching
        // the Play -> Stop behaviour where the rAF loop does this naturally.
        this.visualizer!.render();
    }

    /** The sole tempo writer: every display of the BPM (transport slider,
     *  value box, stats readout, immersive HUD) updates here, so no surface
     *  can go stale regardless of what triggered the change. */
    applyBpm(bpm: number): void {
        bpm = Math.max(30, Math.min(300, bpm));
        if (isNaN(bpm)) return;
        this._exactBpm = bpm;
        // In a Link session every peer follows a local change.
        linkSync.proposeBpm(bpm);
        // The BPM control is a range input with step 1; a fractional string
        // is rejected by the DOM and the slider stays put.
        const value = String(Math.round(bpm));
        // Runs on every evaluate (each live-coding keystroke) — skip the DOM
        // and localStorage churn when the tempo didn't change. The scheduler
        // still gets the call; it no-ops internally on an unchanged BPM.
        if (value !== this._shownBpm) {
            this._shownBpm = value;
            localStorage.setItem('bpm', value);
            this.elements.bpmSlider.value = value;
            this.elements.bpmValue.value = value;
            this.elements.bpmDisplay.textContent = value;
            const fsBpm = document.getElementById('fsBpm');
            if (fsBpm) fsBpm.textContent = value;
        }
        if (this.scheduler) {
            this.scheduler.setBpm(bpm);
        }
    }

    updateVisualization(): void {
        this.visualizer!.render();
    }

    setStatus(text: string): void {
        this.elements.status.textContent = text;
    }

    /**
     * @param message
     * @param decorate  pass false to skip squiggle
     */
    showError(message: string, decorate = true): void {
        this.elements.error.textContent = message;
        this.elements.error.classList.add('error--visible');
        this.editor?.clearInspect();
        this.applyActiveNotes(null);
        if (this.editor) this.editor.replaced = true;

        if (decorate && this.editor) {
            const doc = this.editor.view.state.doc;

            const byRange = /at (\d+)\.\.(\d+)/i.exec(message);
            const byPos = /at position (\d+)/i.exec(message);

            let from: number | null = null;
            let to: number | null = null;

            if (byRange) {
                from = Math.max(0, Math.min(parseInt(byRange[1], 10), doc.length));
                to = Math.max(from, Math.min(parseInt(byRange[2], 10), doc.length));
            } else if (byPos) {
                const pos = Math.max(0, Math.min(parseInt(byPos[1], 10), doc.length));
                const line = doc.lineAt(pos);
                from = pos;
                to = line.to > pos ? line.to : Math.min(pos + 1, doc.length);
            }

            if (from !== null && to !== null && from <= to) {
                this.editor.setErrorDecoration(from, to, message);
            }
        }
    }

    hideError(): void {
        this.elements.error.classList.remove('error--visible');
        this.editor?.clearErrorDecoration();
    }

    /**
     * Refresh the inline readout: ask the Rust `inspect_pattern` command what
     * the current code actually emits and render a one-line summary under the
     * editor. Fire-and-forget; failures just hide the strip.
     */
    async updateInspect(code: string): Promise<void> {
        if (!isTauri || !code.trim()) {
            this.editor?.clearInspect();
            return;
        }

        try {
            const d = await invoke<PatternDigest>('inspect_pattern', {code, cycles: 8});
            this.editor?.setInspect(this.renderInspect(d));
        } catch (e) {
            // Code didn't evaluate (a real error surfaces via showError); keep
            // the panel out of the way rather than showing stale info.
            console.warn('inspect_pattern failed:', e);
            this.editor?.clearInspect();
        }
    }

    private renderInspect(d: PatternDigest): string {
        const esc = (s: string) =>
            s.replace(/[&<>]/g, c => ({'&': '&amp;', '<': '&lt;', '>': '&gt;'}[c] as string));
        const key = (s: string) => `<span class="insp-key">${esc(s)}</span>`;

        const parts: string[] = [];

        if (d.period_cycles !== null) {
            const secs =
                d.seconds_per_cycle !== null
                    ? ` (${(d.period_cycles * d.seconds_per_cycle).toFixed(1)}s)`
                    : '';
            parts.push(`${key(String(d.period_cycles))}-cycle loop${secs}`);
        } else {
            parts.push(`no loop in ${d.cycles_queried} cyc`);
        }

        parts.push(`${key(String(d.total_events))} events`);
        if (d.max_voices > 1) parts.push(`${key(String(d.max_voices))} voices`);
        if (d.sounds.length) parts.push(esc(d.sounds.join(' ')));
        if (d.note_low && d.note_high) {
            const range =
                d.note_low.midi === d.note_high.midi
                    ? d.note_low.name
                    : `${d.note_low.name}–${d.note_high.name}`;
            parts.push(esc(range));
        }
        if (d.uses_pan) parts.push('stereo');
        if (d.silent_cycles.length) {
            parts.push(
                `<span class="insp-warn">⚠ silent ${esc(d.silent_cycles.join(','))}</span>`,
            );
        }

        return parts.join('<span class="insp-sep">·</span>');
    }

    /** Toggle the ambient visualization on/off. Fired from the View menu. */
    toggleImmersiveViz(): void {
        ambientViz.toggle();
    }

    /** Cycle to the next ambient viz mode. Fired from the View menu. */
    cycleImmersiveVizMode(): void {
        ambientViz.next();
    }

    /** Enter/leave the fullscreen performance view. Fired from the View menu. */
    toggleStageMode(): void {
        void stage.toggle();
    }

    /**
     * @param fn - The function to debounce.
     * @param delay - Delay in milliseconds.
     * @returns A debounced function with a `.cancel()` method.
     */
    debounce<T extends unknown[]>(fn: (...args: T) => void, delay: number): ((...args: T) => void) & {
        cancel: () => void
    } {
        let timeout: ReturnType<typeof setTimeout> | undefined;
        const debounced = (...args: T) => {
            clearTimeout(timeout);
            timeout = setTimeout(() => fn.apply(this, args), delay);
        };
        debounced.cancel = () => clearTimeout(timeout);
        return debounced;
    }

    async dispose(): Promise<void> {
        // Busy until the graph is gone: resetUI re-enables Play below, and a
        // press before the manager has released its worklet must not start a
        // second engine over this one.
        this.engine = EngineState.Restarting;
        try {
            await this._teardown();
        } finally {
            this.engine = EngineState.Off;
        }
    }

    private async _teardown(): Promise<void> {
        // The capture tap lives on the graph we are about to tear down. Commit
        // first so a crash, a sample-set reload, or a quit mid-take still leaves
        // the audio on disk rather than an orphaned partial file.
        await audioRecorder.salvage();
        midiMonitor.allNotesOff();
        metronome.onAudioDisposed();

        this.playbackState = PlaybackState.Stopped;
        this.latestCycle = 0;
        this.vizPending = false;

        this.debouncedEvaluate?.cancel();

        this.resetUI();

        if (this.visualizer) {
            this.visualizer.dispose();
            this.visualizer = null;
        }
        if (this.scope) {
            this.scope.dispose();
            this.scope = null;
        }

        if (this.statsInterval) {
            clearInterval(this.statsInterval);
            this.statsInterval = null;
        }

        if (this.scheduler) {
            this.scheduler.dispose();
            this.scheduler = null;
        }

        if (this.audioManager) {
            await this.audioManager.dispose();
            this.audioManager = null;
        }

        this.processor = null;
        this.sampleLoader = null;

        // Views point into WASM memory that's about to be dropped; clear them
        // and the de-dupe sets so a re-init reloads into a fresh arena.
        this.gmBitsView = null;
        this.gmSampleBitsView = null;
        this.manifestBuf = null;
        this.manifestCountView = null;
        this._loadedSoundfonts.clear();
        this._soundfontRetries.clear();
        this._loadedManifestBanks.clear();
        this._manifestBankRetries.clear();
        this._bankToSetSource.clear();

        // Force the ES module to drop the memory
        this.wasm?.__drop_wasm();
        this.wasm = null;
    }
}

// Auto-initialize when DOM is ready
document.addEventListener('DOMContentLoaded', () => {
    const app = new StrudelApp();
    window.strudelApp = app;
    app.init();
    initTooltips();

    // Enable transport button after the first frame
    // Prevents race conditions if user clicks too early
    requestAnimationFrame(() => {
        app.elements.transportBtn.disabled = false;
    });
});
