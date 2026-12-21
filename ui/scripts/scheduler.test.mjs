/**
 * Song swaps in the scheduler: the outgoing song plays exactly to the
 * boundary, the incoming one starts at its own cycle 0 and tempo there, and
 * the UI reports the switch when the downbeat is heard. A fake audio clock
 * and processor record what was queried; no audio, no WASM.
 */
import assert from 'node:assert/strict';
import {after, afterEach, beforeEach, test} from 'node:test';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';

const server = await createServer({
    root: fileURLToPath(new URL('..', import.meta.url)),
    configFile: false,
    logLevel: 'error',
    appType: 'custom',
    server: {middlewareMode: true, hmr: false, watch: null},
    optimizeDeps: {noDiscovery: true, include: []},
});
after(() => server.close());
const {PatternScheduler} = await server.ssrLoadModule('/scheduler.ts');

// The UI loop is driven by hand.
globalThis.requestAnimationFrame = () => 0;
globalThis.cancelAnimationFrame = () => {};

const pattern = (name) => ({name, freed: false, free() { this.freed = true; }});

let clock;
let processor;
let scheduler;
let ui;
let started;
beforeEach(() => {
    clock = {currentTime: 0};
    processor = {
        pattern: null,
        startTime: 0,
        queries: [],
        setPattern(p) { this.pattern = p; },
        setStartTime(t) { this.startTime = t; },
        clearPattern() { this.pattern = null; },
        queryEventsPacked(from, to, cps) { this.queries.push({song: this.pattern.name, from, to, cps, startTime: this.startTime}); },
    };
    scheduler = new PatternScheduler(processor, clock);
    ui = [];
    started = 0;
    scheduler.onCycleUpdate = (c) => ui.push(c);
    scheduler.onSongStarted = () => started++;
});

// A failed assertion must not leave the tick timer holding the process open.
afterEach(() => scheduler.stop());

/** Advance the audio clock to `t` seconds and run a scheduling tick. */
function at(t) {
    clock.currentTime = t;
    scheduler.scheduleTick();
}

test('the next song starts at its cycle 0 and tempo, exactly on the boundary', () => {
    scheduler.setBpm(120); // 0.5 cycles per second
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    for (let t = 0.1; t < 6; t += 0.1) at(t);
    // At 5.9 s the song is at cycle 2.95: arm the next one for cycle 4 (8 s).
    scheduler.setPatternAt(pattern('two'), 4, 150);
    for (let t = 6; t < 9; t += 0.1) at(t);
    scheduler.stop();

    const one = processor.queries.filter((q) => q.song === 'one');
    const two = processor.queries.filter((q) => q.song === 'two');
    assert.equal(Math.max(...one.map((q) => q.to)), 4, 'song one is queried exactly to the boundary');
    assert.ok(one.every((q) => q.cps === 0.5));
    assert.equal(two[0].from, 0, 'song two starts at its cycle 0');
    assert.ok(two.every((q) => q.cps === 150 / 240 && Math.abs(q.startTime - 8) < 1e-9), 'at its tempo, anchored on the downbeat');
    // Contiguous: no gap and no overlap in either song.
    for (const runs of [one, two]) {
        for (let i = 1; i < runs.length; i++) assert.ok(Math.abs(runs[i].from - runs[i - 1].to) < 1e-9);
    }
    assert.equal(scheduler.tempo.bpm, 150);
});

test('the UI reports the outgoing song until the downbeat is heard', () => {
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    scheduler.setPatternAt(pattern('two'), 4, 120);
    at(7.95); // installs: the lookahead reaches cycle 4
    const frame = (t) => {
        clock.currentTime = t;
        ui.length = 0;
        scheduler.updateUI();
        return ui[0];
    };
    assert.ok(Math.abs(frame(7.96) - 3.98) < 1e-9, 'still song one, near its end');
    assert.equal(started, 0);
    assert.ok(Math.abs(frame(8.2) - 0.1) < 1e-9, 'song two, from its cycle 0');
    assert.equal(started, 1);
    scheduler.stop();
});

test('an edit to the outgoing song applies now and keeps the next song armed', () => {
    scheduler.launchQuantum = 1;
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    const two = pattern('two');
    scheduler.setPatternAt(two, 4, 120);
    assert.equal(scheduler.setPatternQuantized(pattern('one-edited'), 120), false);
    assert.equal(processor.pattern.name, 'one-edited');
    for (let t = 1.1; t < 8.5; t += 0.1) at(t);
    assert.equal(processor.pattern, two, 'song two still lands');
    assert.equal(two.freed, false);
    scheduler.stop();
});

test('pausing or seeking while a song is armed keeps the playing song and disarms the next', () => {
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(3);
    const two = pattern('two');
    scheduler.setPatternAt(two, 4, 90);
    assert.equal(scheduler.songPending, true);
    clock.currentTime = 3.5;
    scheduler.pause();
    assert.equal(processor.pattern.name, 'one');
    assert.equal(two.freed, true);
    assert.equal(scheduler.songPending, false);
    assert.equal(scheduler.tempo.bpm, 120);

    scheduler.resume();
    const three = pattern('three');
    scheduler.setPatternAt(three, 4, 90);
    scheduler.seekTo(0.5);
    assert.equal(processor.pattern.name, 'one');
    assert.equal(three.freed, true);
    assert.equal(started, 0);
});

test('a song can be cancelled while armed, but not once it is landing', () => {
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    scheduler.setPatternAt(pattern('two'), 4, 120);
    assert.equal(scheduler.cancelSong(), true);
    assert.equal(scheduler.songPending, false);
    assert.equal(scheduler.cancelSong(), false, 'nothing armed');

    scheduler.setPatternAt(pattern('three'), 4, 120);
    at(7.95); // installed; heard at 8 s
    assert.equal(scheduler.songPending, true);
    assert.equal(scheduler.cancelSong(), false);
    assert.equal(processor.pattern.name, 'three');
});

test('an edit landing between install and downbeat is dropped, not swapped over the next song', () => {
    scheduler.launchQuantum = 1;
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    scheduler.setPatternAt(pattern('two'), 4, 150);
    at(7.95); // installed; heard at 8 s
    const late = pattern('one-late');
    assert.equal(scheduler.setPatternQuantized(late, 120), true, 'side effects deferred, never applied');
    assert.equal(late.freed, true);
    assert.equal(processor.pattern.name, 'two');
    assert.equal(scheduler.tempo.bpm, 150);
});

test('arming a song lands a quantized edit that is still waiting', () => {
    scheduler.launchQuantum = 8;
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    const edit = pattern('one-edited');
    assert.equal(scheduler.setPatternQuantized(edit, 120), true);
    scheduler.setPatternAt(pattern('two'), 4, 120);
    assert.equal(processor.pattern, edit);
    assert.equal(edit.freed, false);
});

test('pausing between install and downbeat commits to the next song', () => {
    scheduler.setBpm(120);
    scheduler.setPattern(pattern('one'));
    scheduler.start();
    at(1);
    scheduler.setPatternAt(pattern('two'), 4, 120);
    at(7.95);
    scheduler.pause();
    assert.equal(started, 1);
    assert.equal(scheduler.cycle, 0);
    assert.equal(scheduler.songPending, false);
});

test('WASM WorkletProcessor integration: seekTo and quantized boundary rewind preserve ringing voices and do not wipe target downbeat events', async () => {
    const {readFileSync} = await import('node:fs');
    const {
        initSync,
        MainThreadProcessor,
        WorkletProcessor,
        parsePattern,
    } = await import('../pkg/strudel_audio_wasm.js');

    // Shared memory matching StrudelAudioManager (main heap spans 12..48 MB = 768 pages).
    const wasmBytes = readFileSync(new URL('../pkg/strudel_audio_wasm_bg.wasm', import.meta.url));
    const sharedMemory = new WebAssembly.Memory({initial: 65, maximum: 16384, shared: true});
    initSync({module: wasmBytes, memory: sharedMemory});

    const mainProc = new MainThreadProcessor();
    const workletProc = new WorkletProcessor(48_000, 42);
    const argsView = new Float64Array(sharedMemory.buffer, workletProc.getArgsPtr(), 4);

    const wasmClock = {currentTime: 0, sampleRate: 48_000};
    const renderQuantum = () => {
        argsView[0] = wasmClock.currentTime;
        workletProc.renderBlock();
        wasmClock.currentTime += 128 / 48_000;
    };

    const wasmScheduler = new PatternScheduler(mainProc, wasmClock);
    wasmScheduler.audioManager = {
        flushAllocLog() {},
        sendFlushPending() { mainProc.flushPending(); },
        sendHush() { mainProc.hush(); },
        sendPanic() { mainProc.panic(); },
    };

    try {
        // 4 notes per cycle: c4 at 0.0, e4 at 0.25, g4 at 0.5, b4 at 0.75.
        wasmScheduler.setBpm(120); // 0.5 cps (2s per cycle), lookahead = 0.15 cycles (300 ms)
        wasmScheduler.lookahead = 0.6; // wide lookahead so multiple future events sit in pendingEvents()
        wasmScheduler.setPattern(parsePattern('note("c4 e4 g4 b4").s("sine").release(0.5)'));
        wasmScheduler.start();

        // Render first quantum at t = 0: c4 triggers (1 active voice), e4 & g4 remain queued in pendingEvents().
        renderQuantum();
        assert.ok(workletProc.activeVoices() >= 1, 'downbeat c4 should be ringing');
        assert.equal(workletProc.pendingEvents(), 2, 'e4 and g4 should be queued ahead');

        // Seek to cycle 2 while c4 is ringing: must NOT synchronously pack into CHANNEL.event_input
        // before renderBlock() consumes flush_pending, AND must preserve the ringing voice!
        wasmScheduler.seekTo(2);
        renderQuantum(); // consumes flush_pending, clearing stale e4/g4 while c4 keeps ringing
        assert.ok(workletProc.activeVoices() >= 1, 'ringing voice preserved across seekTo (flushPending)');
        assert.equal(workletProc.pendingEvents(), 0, 'stale pre-seek events flushed');

        // Advance one more quantum so audio clock moves past the flush barrier, then tick scheduler.
        renderQuantum();
        wasmScheduler.scheduleTick();
        renderQuantum();

        // Target cycle 2 downbeat + lookahead events (e4, g4) were NOT wiped!
        assert.equal(workletProc.pendingEvents(), 2, 'post-seek lookahead events survived without being wiped');
        assert.ok(workletProc.activeVoices() >= 1, 'target downbeat voice triggered');

        // Quantized boundary rewind when scheduledTo has already passed the next 1-cycle boundary:
        wasmScheduler.launchQuantum = 1;
        // At cycle ~2.004 with lookahead 0.6, advance near cycle 2.8 so scheduledTo (3.4) > boundary (3.0).
        wasmClock.currentTime = (2.8 - 2.0) / 0.5;
        wasmScheduler.scheduleTick();
        renderQuantum();
        assert.ok(wasmScheduler.scheduledTo > 3, 'lookahead already queued past cycle 3');

        const armed = wasmScheduler.setPatternQuantized(
            parsePattern('note("c5*4").s("triangle")'),
            120,
        );
        assert.equal(armed, true);
        // First quantum consumes flush_pending; second passes barrier; scheduleTick refills [2.8, 3.0) + [3.0, 3.4).
        renderQuantum();
        renderQuantum();
        wasmScheduler.scheduleTick();
        renderQuantum();
        assert.ok(workletProc.pendingEvents() >= 2, 'quantized swap boundary events were not wiped by flush race');
    } finally {
        wasmScheduler.stop();
        workletProc.free();
        mainProc.free();
    }
});
