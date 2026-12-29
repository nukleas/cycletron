/** Schedule regressions against the committed WASM, without an audio device or canvas. */
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {after, test} from 'node:test';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';
import {getCycleViewBufPtr, initSync, parsePattern} from '../pkg/strudel_audio_wasm.js';

// Use the application's TS resolver; no extra test compiler or dependencies.
const server = await createServer({
    root: fileURLToPath(new URL('..', import.meta.url)),
    configFile: false,
    logLevel: 'error',
    appType: 'custom',
    server: {middlewareMode: true, hmr: false, watch: null},
    optimizeDeps: {noDiscovery: true, include: []},
});
after(() => server.close());
const {TrackModel, MAX_EVENTS_PER_TRACK} = await server.ssrLoadModule('/packages/viz-sdk/src/tracks.ts');
const {defaultTheme} = await server.ssrLoadModule('/src/viz/theme.ts');
const {isoCityDef} = await server.ssrLoadModule('/src/viz/modes/iso-city.ts');
const {neonCircuitDef} = await server.ssrLoadModule('/src/viz/modes/neon-circuit.ts');
const {plasmaDef} = await server.ssrLoadModule('/src/viz/modes/plasma.ts');
const {memory} = initSync({
    module: readFileSync(new URL('../pkg/strudel_audio_wasm_bg.wasm', import.meta.url)),
});
const theme = defaultTheme();

// Only the circuit's tempo accessor needs a browser global.
globalThis.window = {strudelApp: {scheduler: {tempo: {bpm: 120}}}};
after(() => { delete globalThis.window; });

function fixture(t, code) {
    const source = {scheduler: {pattern: null}, memory, cycleViewPtr: getCycleViewBufPtr()};
    function edit(next) {
        const old = source.scheduler.pattern;
        source.scheduler.pattern = next === null ? null : parsePattern(next);
        old?.free();
    }
    edit(code);
    t.after(() => source.scheduler.pattern?.free());
    const services = {
        width: 1280, height: 720, dpr: 1, theme, cycle: 0, bpm: 120,
        low: 0, mid: 0, high: 0, freqData: null, timeData: null,
        sampleRate: 48000, sensitivity: 1, patternSource: source,
    };
    return {source, services, edit};
}

function onsets(model, source, cycle) {
    const result = [];
    model.forEachOnset(model.sync(source, cycle, theme), (track, e) => {
        result.push([track.name, track.begins[e], track.notes[e]]);
    });
    return result;
}

function events(track, bar) {
    const result = [];
    for (let e = 0; e < track.count; e++) {
        if (Math.floor(track.begins[e]) === bar) result.push([track.begins[e] - bar, track.notes[e]]);
    }
    return result;
}

test('start, live edit at zero, stop/restart and bar boundaries fire each downbeat once', (t) => {
    const {source, edit} = fixture(t, 's("bd*4")');
    const model = new TrackModel(2);
    assert.equal(onsets(model, source, 0).length, 1);
    assert.equal(onsets(model, source, 0).length, 0);
    edit('s("bd*4")');
    assert.equal(onsets(model, source, 0).length, 0);
    assert.equal(onsets(model, source, 0.249).length, 0);
    assert.equal(onsets(model, source, 0.251).length, 1);
    onsets(model, source, 0.99);
    assert.equal(onsets(model, source, 1.001).length, 1);
    assert.equal(onsets(model, source, 1.001).length, 0);
    edit(null);
    assert.equal(onsets(model, source, 0).length, 0);
    edit('s("bd*4")');
    assert.equal(onsets(model, source, 0).length, 1);
});

test('mid-bar entry, live edits and long seeks do not replay past onsets', (t) => {
    const {source, edit} = fixture(t, 's("bd*4")');
    const model = new TrackModel();
    assert.equal(onsets(model, source, 0.76).length, 0);
    edit('s("bd*4")');
    assert.equal(onsets(model, source, 0.76).length, 0);
    assert.equal(onsets(model, source, 3.76).length, 0);
    assert.equal(onsets(model, source, 1.76).length, 0);
    assert.equal(onsets(model, source, 2.001).length, 1);
});

test('an edit preserves the onset crossed since the last frame', (t) => {
    const {source, edit} = fixture(t, 's("bd*4")');
    const model = new TrackModel();
    onsets(model, source, 0.24);
    edit('s("bd*4")');
    assert.equal(onsets(model, source, 0.26).length, 1);
});

test('lookahead keeps both stacked voices and reserves a full budget per bar', (t) => {
    const {source} = fixture(t, 'stack(note("c4*32").s("sine"), note("g4*32").s("sine"))');
    const single = new TrackModel();
    const ahead = new TrackModel(2);
    single.sync(source, 0, theme);
    ahead.sync(source, 0, theme);
    assert.equal(single.tracks[0].count, MAX_EVENTS_PER_TRACK);
    assert.equal(ahead.tracks[0].count, MAX_EVENTS_PER_TRACK * 2);
    assert.deepEqual(events(ahead.tracks[0], 0), events(single.tracks[0], 0));
    assert.deepEqual(events(ahead.tracks[0], 1), events(single.tracks[0], 0));
    assert.equal(onsets(ahead, source, 0.99).length, 62); // two downbeat notes already crossed
});

test('future events cannot consume the current bar of the shared WASM buffer', (t) => {
    // 768 events fit one query; 1536 exceed the engine's 1024-event scratch.
    const code = `stack(${Array.from({length: 12}, (_, i) => `s("budget${i}*64")`).join(',')})`;
    const {source} = fixture(t, code);
    const single = new TrackModel();
    const ahead = new TrackModel(2);
    single.sync(source, 0, theme);
    ahead.sync(source, 0, theme);
    assert.equal(single.tracks.length, 12);
    assert.equal(ahead.tracks.length, 12);
    for (const track of single.tracks) {
        const next = ahead.tracks.find((t) => t.name === track.name);
        assert.deepEqual(events(next, 0), events(track, 0));
        assert.equal(next.count, MAX_EVENTS_PER_TRACK);
    }
});

test('a held note is not duplicated at the start of the lookahead bar', (t) => {
    const {source} = fixture(t, 'note("c4").s("sine").slow(4)');
    const model = new TrackModel(2);
    model.sync(source, 0, theme);
    assert.equal(model.tracks[0].count, 1);
    assert.equal(model.tracks[0].ends[0], 2);
    model.sync(source, 1, theme);
    assert.equal(model.tracks[0].count, 1);
});

test('ISO CITY uses the same onset window and emits no traffic on a same-phase edit', (t) => {
    const {services, edit} = fixture(t, 's("bd*4")');
    const city = isoCityDef.create();
    city.layout(services);
    city.update(0, services);
    assert.equal(city.trafficCount, 4);
    services.cycle = 0.76;
    city.update(0, services);
    const before = city.trafficCount;
    edit('s("bd*4")');
    city.update(0, services);
    assert.equal(city.trafficCount, before);
    services.cycle = 1.001;
    city.update(0, services);
    assert.equal(city.trafficCount, before + 4);
});

test('NEON CIRCUIT reconciles package geometry and metal/epoxy lighting on edits', (t) => {
    const {services, edit} = fixture(t, 'note("c2").s("sawtooth")');
    const circuit = neonCircuitDef.create();
    circuit.layout(services);
    circuit.update(1 / 60, services);
    const part = circuit.parts[0];
    assert.equal(part.kind, 'to220');
    const bassWidth = part.w;
    edit('note("c5").s("sawtooth")');
    circuit.update(0, services);
    assert.equal(circuit.parts[0], part);
    assert.equal(part.kind, 'dip');
    assert.ok(part.w > bassWidth);
    const epoxy = part.faces.top.slice();
    edit('s("sawtooth")');
    circuit.update(0, services);
    assert.equal(part.kind, 'xtal');
    assert.notDeepEqual(part.faces.top, epoxy);
    edit('note("c5").s("sawtooth")');
    circuit.update(0, services);
    assert.equal(part.kind, 'dip');
    assert.deepEqual(part.faces.top, epoxy);
});

test('NEON CIRCUIT keeps a pitched part\'s package through a resting bar', (t) => {
    const {services} = fixture(t, 'note("<c5 ~ ~>").s("sawtooth")');
    const circuit = neonCircuitDef.create();
    circuit.layout(services);
    circuit.update(1 / 60, services);
    const part = circuit.parts[0];
    assert.equal(part.kind, 'dip');
    // Bar 1 and the look-ahead bar 2 are both rests: no notes to judge by.
    services.cycle = 1.5;
    circuit.update(1 / 60, services);
    assert.equal(circuit.parts[0], part);
    assert.equal(part.kind, 'dip');
});

const plasmaPart = (i) => `note("${i === 8 ? 'c5*4' : 'c2'}").s("part${i}")`
    + `.color("#${(0x110000 + i * 0x181819).toString(16).padStart(6, '0')}")`;
const nineParts = `stack(${Array.from({length: 9}, (_, i) => plasmaPart(i)).join(',')})`;

test('PLASMA keeps eight distinct owners and stable palettes under overflow', (t) => {
    const {services} = fixture(t, nineParts);
    const plasma = plasmaDef.create();
    plasma.layout(services);
    plasma.update(1 / 60, services);
    const owners = plasma.ballTrack.slice();
    const bassTarget = plasma.pitchTarget[0];
    assert.ok(bassTarget < 0);
    assert.equal(new Set(owners).size, 8);
    assert.deepEqual(owners.map((t) => t.name), Array.from({length: 8}, (_, i) => `part${i}`));
    let paletteWrites = 0;
    plasma.midCss = new Proxy(plasma.midCss, {
        set(target, key, value) { paletteWrites++; target[key] = value; return true; },
    });
    for (let frame = 1; frame <= 60; frame++) {
        services.cycle = frame / 120;
        plasma.update(1 / 60, services);
    }
    assert.deepEqual(plasma.ballTrack, owners);
    assert.equal(paletteWrites, 0);
    // The overflow C5 onsets must not steer the first owner's C2 ball.
    assert.equal(plasma.pitchTarget[0], bassTarget);
});

test('PLASMA reuses faded vacancies after churn without aliasing lifetime slots', (t) => {
    const {services, edit} = fixture(t, nineParts);
    const plasma = plasmaDef.create();
    plasma.layout(services);
    plasma.update(1 / 60, services);
    const first = plasma.ballTrack[0];
    const bassTarget = plasma.pitchTarget[0];
    edit(`stack(${plasmaPart(0)}, ${plasmaPart(8)})`);
    for (let frame = 1; frame <= 480; frame++) {
        services.cycle = frame / 120;
        plasma.update(1 / 60, services);
    }
    const owners = plasma.ballTrack.filter(Boolean);
    assert.equal(owners.length, 2);
    assert.equal(plasma.ballTrack[0], first);
    const other = plasma.ballTrack.findIndex((t) => t?.name === 'part8');
    assert.ok(other > 0);
    assert.equal(plasma.pitchTarget[0], bassTarget);
    assert.ok(plasma.pitchTarget[other] > 0);
});

test('validatePack holds a manifest to what the code exports', async () => {
    const {validatePack} = await server.ssrLoadModule('/packages/viz-sdk/src/pack.ts');
    const mode = (id) => ({id, name: id.toUpperCase(), create: () => ({layout() {}, update() {}, render() {}})});
    const swatch = {bg: '#000', neon: '#fff', secondary: '#f0f', active: '#ff0', violet: '#808', red: '#f00', more: ['#111', '#222', '#333']};
    const manifest = {id: 'a/b', name: 'B', version: '0.0.1', author: 'a', license: 'MIT', sdk: '^1', description: '', modes: ['x'], palettes: ['p']};
    assert.ok(validatePack({manifest, modes: [mode('x')], palettes: {p: swatch}}));
    assert.throws(() => validatePack({manifest, modes: [mode('y')], palettes: {p: swatch}}), /lists mode 'x'/);
    assert.throws(() => validatePack({manifest, modes: [mode('x'), mode('y')], palettes: {p: swatch}}), /exports mode 'y'/);
    assert.throws(() => validatePack({manifest, modes: [mode('x')], palettes: {}}), /lists palette 'p'/);
});

test('sdkSatisfies matches majors and a minimum minor', async () => {
    const {sdkSatisfies} = await server.ssrLoadModule('/packages/viz-sdk/src/pack.ts');
    assert.equal(sdkSatisfies('^1', '1.0.0'), true);
    assert.equal(sdkSatisfies('^1', '1.4.2'), true);
    assert.equal(sdkSatisfies('^1.2', '1.1.0'), false);
    assert.equal(sdkSatisfies('^1.2', '1.2.0'), true);
    assert.equal(sdkSatisfies('1.x', '1.9.0'), true);
    assert.equal(sdkSatisfies('^2', '1.9.0'), false);
    assert.equal(sdkSatisfies('1.0.0', '1.0.3'), true);
    assert.equal(sdkSatisfies('nonsense', '1.0.0'), false);
});

test('isDirectorFadeStart and computeWarmPaintStart handle 90 BPM / 69 BPM @ 30 fps and trailFade chunk boundaries', async () => {
    const {parseShow, cue} = await server.ssrLoadModule('/src/show/show.ts');
    const {Director} = await server.ssrLoadModule('/src/show/director.ts');
    const {computeWarmPaintStart, isDirectorFadeStart} = await server.ssrLoadModule('/src/viz-render.ts');

    const ctx = {dir: '/shows', home: '/home/me', modes: ['tunnel', 'plasma', 'matrix-rain']};
    const form = [
        {label: 'intro', startCycle: 0, cycles: 4},
        {label: 'drop', startCycle: 4, cycles: 4},
    ];
    const show = parseShow(
        '[[song]]\nsource = "a.strudel"\nshots = ["matrix-rain", "tunnel", "plasma"]\nevery = 1\ntransition = { kind = "fade", bars = 1 }\n',
        ctx,
    );
    const song = show.songs[0];
    const cues = cue(song, form);

    for (const bpm of [90, 69]) {
        const cps = bpm / 240;
        const fps = 30;
        const director = new Director(cues, cps, {kick: [], snare: []}, song);
        const totalFrames = Math.ceil((8 / cps) * fps);
        const detectedCuts = [];
        for (let f = 1; f < totalFrames; f++) {
            if (isDirectorFadeStart(director, f, fps, cps)) {
                detectedCuts.push(f);
            }
        }
        // 8 bars with `every = 1` has 7 internal 1-bar fade cuts (bars 1..7; bar 0 is opening 'black').
        assert.equal(detectedCuts.length, 7, `expected all 7 fade cuts at ${bpm} BPM @ 30 fps, got ${detectedCuts}`);
    }

    // Multi-bar fade whose outgoing mode uses trailFade: chunk starting mid-fade must warm
    // 3s (90 frames at 30 fps) BEFORE `fadeStart - 1` so Transitions.kept captures warm trails.
    const multiFadeSong = parseShow(
        '[[song]]\nsource = "a.strudel"\nmode = "matrix-rain"\n[song.sections]\ndrop = { mode = "tunnel", transition = { kind = "fade", bars = 2 } }\n',
        ctx,
    ).songs[0];
    const fps = 30;
    const cps = 120 / 240; // 0.5 cps -> drop at cycle 4 starts at frame 240, 2-bar fade spans frames 240..359
    const multiDirector = new Director(cue(multiFadeSong, form), cps, {kick: [], snare: []}, multiFadeSong);
    assert.equal(isDirectorFadeStart(multiDirector, 240, fps, cps), true);
    // Chunk starts at frame 340 (100 frames into the fade, where naive `340 - 90 = 250` would miss warming frame 239!).
    const paintStart = computeWarmPaintStart(
        multiDirector,
        (id) => id === 'matrix-rain',
        340,
        true,
        fps,
        cps,
    );
    assert.equal(paintStart, 239 - 90);
});

test('Transitions snapshots outgoing composite frames across back-to-back 1-bar fades in offline and live modes', async () => {
    const {Transitions} = await server.ssrLoadModule('/src/viz/transitions.ts');

    function makeMockCanvas(initialValue = 0) {
        const canvas = {
            width: 16,
            height: 16,
            pixel: initialValue,
            getContext() {
                return ctx;
            },
        };
        const ctx = {
            canvas,
            globalAlpha: 1,
            fillStyle: '',
            globalCompositeOperation: 'source-over',
            save() {},
            restore() { this.globalAlpha = 1; },
            setTransform() {},
            fillRect() {},
            drawImage(src) {
                canvas.pixel = canvas.pixel * (1 - this.globalAlpha) + src.pixel * this.globalAlpha;
            },
        };
        return {canvas, ctx};
    }

    const services = {width: 16, height: 16, theme: {bgRgb: [0, 0, 0]}};

    // 1. Offline mode (edge-triggered `keep`):
    // Shot A paints pixel=100, keeps at end of Shot A.
    // Shot B paints pixel=200 across a 1-bar fade (`p = 0.5`, then `p = 0.98` on final frame with `keep = true`).
    // Shot C starts immediately at `p = 0` with pixel=50: at `p = 0`, `alpha = 1`, so Shot C must dissolve
    // from Shot B's final composite (~200), NOT jump back to Shot A (100)!
    const offline = new Transitions(() => makeMockCanvas().canvas);
    const screen = makeMockCanvas(100);
    offline.apply(screen.ctx, services, null, true); // end of Shot A -> kept = 100

    screen.canvas.pixel = 200;
    offline.apply(screen.ctx, services, {kind: 'fade', p: 0.5, since: 0.5}, false);
    assert.ok(Math.abs(screen.canvas.pixel - 150) < 1e-6, 'mid-fade blends Shot A (100) and Shot B (200)');

    screen.canvas.pixel = 200;
    offline.apply(screen.ctx, services, {kind: 'fade', p: 0.98, since: 0.98}, true); // final frame of Shot B -> keeps composite!
    const shotBFinal = screen.canvas.pixel;
    assert.ok(shotBFinal > 199, `expected Shot B near 200, got ${shotBFinal}`);

    screen.canvas.pixel = 50;
    offline.apply(screen.ctx, services, {kind: 'fade', p: 0, since: 0}, false); // first frame of Shot C!
    assert.ok(Math.abs(screen.canvas.pixel - shotBFinal) < 1e-6, `Shot C must dissolve from Shot B (${shotBFinal}), got ${screen.canvas.pixel}`);

    // 2. Live mode (`take` identity, `keep = true` every frame):
    const live = new Transitions(() => makeMockCanvas().canvas);
    const liveScreen = makeMockCanvas(100);
    const takeA = {};
    const takeB = {};
    const takeC = {};

    liveScreen.canvas.pixel = 100;
    live.apply(liveScreen.ctx, services, null, true, takeA);

    // Take B mid-fade frames must NOT overwrite `kept` (100) with blended frames.
    liveScreen.canvas.pixel = 200;
    live.apply(liveScreen.ctx, services, {kind: 'fade', p: 0.5, since: 0.5}, true, takeB);
    assert.ok(Math.abs(liveScreen.canvas.pixel - 150) < 1e-6);
    liveScreen.canvas.pixel = 200;
    live.apply(liveScreen.ctx, services, {kind: 'fade', p: 0.5, since: 0.5}, true, takeB);
    assert.ok(Math.abs(liveScreen.canvas.pixel - 150) < 1e-6, 'kept must stay frozen at 100 mid-fade');

    liveScreen.canvas.pixel = 200;
    live.apply(liveScreen.ctx, services, {kind: 'fade', p: 0.98, since: 0.98}, true, takeB);
    const liveShotBFinal = liveScreen.canvas.pixel;

    // Back-to-back cut to Take C promotes Take B's final composite into `kept`.
    liveScreen.canvas.pixel = 50;
    live.apply(liveScreen.ctx, services, {kind: 'fade', p: 0, since: 0}, true, takeC);
    assert.ok(Math.abs(liveScreen.canvas.pixel - liveShotBFinal) < 1e-6);
});

test('readbackCanvasOptions disables willReadFrequently on macOS WebKit only', async () => {
    const {preferCpuCanvas2d, readbackCanvasOptions} = await server.ssrLoadModule('/src/viz/canvas.ts');

    const macWkWebView = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)';
    const macSafari = `${macWkWebView} Version/18.4 Safari/605.1.15`;
    const macChrome = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36';
    const winWebView2 = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36 Edg/135.0.0.0';
    const linuxWebKitGtk = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko)';
    const macFirefox = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:136.0) Gecko/20100101 Firefox/136.0';

    assert.equal(preferCpuCanvas2d(macWkWebView), false);
    assert.equal(preferCpuCanvas2d(macSafari), false);
    assert.equal(preferCpuCanvas2d(macChrome), true);
    assert.equal(preferCpuCanvas2d(winWebView2), true);
    assert.equal(preferCpuCanvas2d(linuxWebKitGtk), true);
    assert.equal(preferCpuCanvas2d(macFirefox), true);

    assert.deepEqual(readbackCanvasOptions({alpha: false}, macWkWebView), {alpha: false, willReadFrequently: false});
    assert.deepEqual(readbackCanvasOptions({alpha: false}, macChrome), {alpha: false, willReadFrequently: true});
    assert.deepEqual(readbackCanvasOptions({}, winWebView2), {willReadFrequently: true});
});
