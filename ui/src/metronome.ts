/**
 * Simple metronome — scheduled via Web Audio, independent of the Strudel
 * cycle scheduler so it keeps perfect time even if the pattern stutters.
 *
 * Reads the BPM live from the slider every loop, so changing tempo is
 * reflected on the next click.
 */

import {currentBpm} from './bpm.js';

const LOOK_AHEAD_MS = 25;       // scheduler tick rate
const SCHEDULE_AHEAD = 0.1;     // seconds of look-ahead

/**
 * The click is a personal cue, not part of the performance, so it joins the
 * master bus *after* the capture tap — audible, and never in a recording.
 * Falls back to the destination if the bus isn't up yet.
 */
function cueOutput(ctx: AudioContext): AudioNode {
    return window.strudelApp?.audioManager?.getCueBus?.() ?? ctx.destination;
}

class Metronome {
    private enabled = false;
    private volume = 0.4;
    private timerId: ReturnType<typeof setTimeout> | null = null;
    private nextBeatTime = 0;
    private beatNumber = 0;
    private btn: HTMLButtonElement | null = null;
    private scheduledCtx: AudioContext | null = null;
    private inited = false;

    init(): void {
        if (this.inited) return;
        this.btn = document.getElementById('metronomeBtn') as HTMLButtonElement | null;
        if (!this.btn) return;
        this.inited = true;
        this.btn.addEventListener('click', () => this.toggle());
        this.updateUi();
    }

    setVolume(v: number): void {
        this.volume = Math.max(0, Math.min(1, v));
    }

    /** Restore persisted state. Called by boot once user settings load. */
    applyFromSettings(opts: {enabled: boolean; volume: number}): void {
        this.volume = Math.max(0, Math.min(1, opts.volume));
        if (opts.enabled !== this.enabled) {
            this.toggle();
        } else {
            this.updateUi();
        }
    }

    toggle(): void {
        this.enabled = !this.enabled;
        if (this.enabled) this.start();
        else this.stop();
        this.updateUi();
    }

    isEnabled(): boolean {
        return this.enabled;
    }

    /**
     * Called when playback starts/resumes or a rebuilt AudioContext becomes ready.
     * Ensures pre-Play arming begins clicking immediately and re-locks beat phase
     * to the scheduler's cycle boundaries.
     */
    onPlaybackStarted(): void {
        if (!this.enabled) return;
        this.stop();
        this.start();
    }

    /** Called when `_rebuildEngine` finishes creating a fresh AudioContext without playing yet. */
    onAudioReady(): void {
        if (!this.enabled) return;
        const ctx = window.strudelApp?.audioManager?.getAudioContext?.() ?? null;
        if (!ctx) return;
        if (this.timerId == null || this.scheduledCtx !== ctx) {
            this.stop();
            this.start();
        }
    }

    /** Called when the audio engine tears down its AudioContext (e.g. sample-set reload). */
    onAudioDisposed(): void {
        this.stop();
        this.scheduledCtx = null;
    }

    private start(): void {
        const ctx = window.strudelApp?.audioManager?.getAudioContext?.();
        if (!ctx) {
            // Audio isn't initialised yet — `this.enabled` stays true so
            // `onPlaybackStarted()` / `onAudioReady()` starts clicking on Play.
            return;
        }
        if (ctx.state !== 'running') {
            void ctx.resume().catch(() => {});
        }
        this.scheduledCtx = ctx;
        this.alignNextBeat(ctx, true);
        this.scheduleLoop();
    }

    private stop(): void {
        if (this.timerId != null) {
            clearTimeout(this.timerId);
            this.timerId = null;
        }
    }

    /**
     * Align `nextBeatTime` and `beatNumber` (0..3, 4 beats per cycle) to the
     * scheduler's live cycle when playing, or advance forward to the next
     * upcoming beat when free-running.
     */
    private alignNextBeat(ctx: AudioContext, initial: boolean): void {
        const beatDuration = 60 / currentBpm();
        const scheduler = window.strudelApp?.scheduler;
        if (scheduler?.isPlaying()) {
            const totalBeats = Math.max(0, scheduler.cycle) * 4;
            const beatIndex = Math.ceil(totalBeats - 1e-6);
            this.beatNumber = ((beatIndex % 4) + 4) % 4;
            this.nextBeatTime = ctx.currentTime + (beatIndex - totalBeats) * beatDuration;
            return;
        }
        if (initial || this.nextBeatTime <= 0) {
            this.beatNumber = 0;
            this.nextBeatTime = ctx.currentTime + 0.02;
            return;
        }
        if (this.nextBeatTime < ctx.currentTime) {
            const missedBeats = Math.ceil((ctx.currentTime - this.nextBeatTime) / beatDuration);
            this.nextBeatTime += missedBeats * beatDuration;
            this.beatNumber = (this.beatNumber + missedBeats) % 4;
        }
    }

    private scheduleLoop = (): void => {
        const ctx = window.strudelApp?.audioManager?.getAudioContext?.();
        if (!ctx || !this.enabled) {
            this.stop();
            return;
        }
        if (this.scheduledCtx !== ctx) {
            this.scheduledCtx = ctx;
            this.alignNextBeat(ctx, true);
        } else if (this.nextBeatTime < ctx.currentTime) {
            // Background timer throttling can delay a tick past one or more beats;
            // jump forward to the next upcoming beat instead of firing past-due clicks.
            this.alignNextBeat(ctx, false);
        }
        const beatDuration = 60 / currentBpm();
        while (this.nextBeatTime < ctx.currentTime + SCHEDULE_AHEAD) {
            this.scheduleClick(ctx, this.nextBeatTime, this.beatNumber);
            this.nextBeatTime += beatDuration;
            this.beatNumber = (this.beatNumber + 1) % 4;
        }
        this.timerId = setTimeout(this.scheduleLoop, LOOK_AHEAD_MS);
    };

    private scheduleClick(ctx: AudioContext, when: number, beat: number): void {
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        // Beat-one downbeat gets a higher pitch so the pulse is audible.
        osc.frequency.value = beat === 0 ? 1500 : 1000;
        osc.type = 'square';
        gain.gain.setValueAtTime(0, when);
        gain.gain.linearRampToValueAtTime(this.volume, when + 0.001);
        gain.gain.exponentialRampToValueAtTime(0.0001, when + 0.05);
        osc.connect(gain);
        gain.connect(cueOutput(ctx));
        osc.onended = () => {
            try { osc.disconnect(); } catch { /* already disconnected */ }
            try { gain.disconnect(); } catch { /* already disconnected */ }
        };
        osc.start(when);
        osc.stop(when + 0.06);
    }

    private updateUi(): void {
        if (!this.btn) return;
        this.btn.classList.toggle('is-on', this.enabled);
        this.btn.setAttribute('data-tooltip', this.enabled ? 'Metronome on' : 'Metronome off');
    }
}

export const metronome = new Metronome();
window.metronome = metronome;
