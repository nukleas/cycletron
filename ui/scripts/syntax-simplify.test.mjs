import assert from 'node:assert/strict';
import {after, before, test} from 'node:test';
import {createServer} from 'vite';

let server;
let mod;

before(async () => {
    server = await createServer({server: {middlewareMode: true}, appType: 'custom', logLevel: 'error'});
    mod = await server.ssrLoadModule('/src/syntax-simplify.ts');
});

after(async () => {
    await server?.close();
});

const ALL_OPTS = {
    repeats: true,
    slowcat: true,
    ranges: true,
    euclid: true,
    chains: true,
    adsr: true,
    liveHints: false,
};

test('repeats compacts uniform *N, slot runs !N, elongations @N, @1, and redundant brackets', () => {
    const {applySimplifications, DEFAULT_SIMPLIFY_OPTIONS} = mod;

    assert.equal(applySimplifications('s("bd bd bd bd")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("bd*4")');
    assert.equal(
        applySimplifications('s("bd [hh hh] sd [hh hh hh hh]")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("bd hh*2 sd hh*4")',
    );
    assert.equal(
        applySimplifications('note("c4 c4 c4 g4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("c4!3 g4").s("sine")',
    );
    assert.equal(
        applySimplifications('s("[bd sd] [bd sd] [bd sd] cp")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[bd sd]!3 cp")',
    );
    assert.equal(applySimplifications('s("~ ~ ~ cp")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("~!3 cp")');
    assert.equal(
        applySimplifications('note("c4 _ _ g4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("c4@3 g4").s("sine")',
    );
    assert.equal(
        applySimplifications('note("c4@1 g4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("c4 g4").s("sine")',
    );
    assert.equal(
        applySimplifications('s("[[bd sd]] <hh> [cp]")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[bd sd] hh cp")',
    );
    // Two-step riff `f2 f2 f3 f2` stays readable as-is (not `f2!2`).
    assert.equal(
        applySimplifications('note("f2 f2 f3 f2")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("f2 f2 f3 f2")',
    );
});

test('slowcat folds exact periods, constant bars, and repeated chord bars while skipping pickRestart', () => {
    const {applySimplifications, DEFAULT_SIMPLIFY_OPTIONS} = mod;

    assert.equal(
        applySimplifications('note("<c2 g2 c2 g2>").s("sawtooth")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("<c2 g2>").s("sawtooth")',
    );
    assert.equal(
        applySimplifications('note("<c3 c3 c3 c3>").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("c3").s("sine")',
    );
    assert.equal(
        applySimplifications(
            'note("<[f3, ab3, c4, eb4] [f3, ab3, c4, eb4] [db3, f3, ab3, c4] [eb3, gb3, bb3, db4]>")',
            DEFAULT_SIMPLIFY_OPTIONS,
        ).code,
        'note("<[f3, ab3, c4, eb4]!2 [db3, f3, ab3, c4] [eb3, gb3, bb3, db4]>")',
    );
    // Non-dividing 3-bar `<c3 e3 c3>` must NOT collapse to `<c3 e3>`!
    assert.equal(
        applySimplifications('note("<c3 e3 c3>")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("<c3 e3 c3>")',
    );
    // `.pickRestart` selector strings must stay untouched.
    const pr = '"<intro drop drop outro>".slow(4).pickRestart({ intro: s("bd"), drop: s("sd"), outro: s("hh") })';
    assert.equal(applySimplifications(pr, DEFAULT_SIMPLIFY_OPTIONS).code, pr);
});

test('numeric ranges use spaced .. and Euclidean folding respects opt-in flag and left rotation', () => {
    const {applySimplifications, DEFAULT_SIMPLIFY_OPTIONS} = mod;

    assert.equal(
        applySimplifications('n("0 1 2 3 4 5 6 7").s("hh")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'n("0 .. 7").s("hh")',
    );
    assert.equal(
        applySimplifications('note("[c3,e3,g3,b3]").arp("3 2 1 0")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("[c3,e3,g3,b3]").arp("3 .. 0")',
    );

    // Off by default:
    assert.equal(
        applySimplifications('s("bd ~ ~ bd ~ ~ bd ~")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("bd ~ ~ bd ~ ~ bd ~")',
    );
    // Enabled with euclid: true:
    assert.equal(applySimplifications('s("bd ~ ~ bd ~ ~ bd ~")', ALL_OPTS).code, 's("bd(3,8)")');
    assert.equal(applySimplifications('s("~ bd ~ ~ bd ~ ~ bd")', ALL_OPTS).code, 's("bd(3,8,7)")');
    assert.equal(applySimplifications('s("sd ~ sd sd ~ sd sd ~")', ALL_OPTS).code, 's("sd(5,8)")');
});

test('chains collapse fastcat/slowcat, strip no-op/overridden controls, factor .bank(), and compact .adsr()', () => {
    const {applySimplifications} = mod;

    assert.equal(
        applySimplifications('fastcat(s("bd"), s("bd"), s("bd"), s("bd"))', ALL_OPTS).code,
        's("bd*4")',
    );
    assert.equal(
        applySimplifications('slowcat(note("c3"), note("e3"), note("g3"), note("b3")).s("sine")', ALL_OPTS).code,
        'note("<c3 e3 g3 b3>").s("sine")',
    );
    assert.equal(
        applySimplifications(
            'note("c3 e3").s("sawtooth").lpf(1200).gain(0.5).lpf(800).fast(1).late(0).dist(0.4).shape(0.3)',
            ALL_OPTS,
        ).code,
        'note("c3 e3").s("sawtooth").gain(0.5).lpf(800).dist(0.4)',
    );
    assert.equal(
        applySimplifications(
            'stack(s("bd*4").gain(0.8).bank("RolandTR909"), s("~ cp ~ cp").gain(0.5).bank("RolandTR909"))',
            ALL_OPTS,
        ).code,
        'stack(s("bd*4").gain(0.8), s("~ cp ~ cp").gain(0.5)).bank("RolandTR909")',
    );
    assert.equal(
        applySimplifications(
            'note("c3").s("sawtooth").attack(0.01).decay(0.2).sustain(0.5).release(0.4)',
            ALL_OPTS,
        ).code,
        'note("c3").s("sawtooth").adsr("0.01:0.2:0.5:0.4")',
    );
});
