import assert from 'node:assert/strict';
import {after, before, test} from 'node:test';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';

let server;
let mod;

before(async () => {
    server = await createServer({
        root: fileURLToPath(new URL('..', import.meta.url)),
        configFile: false,
        logLevel: 'error',
        appType: 'custom',
        server: {middlewareMode: true, hmr: false, watch: null},
    });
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
    scales: false,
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
        'stack(s("bd*4").gain(0.8), s("[~ cp]*2").gain(0.5)).bank("RolandTR909")',
    );
    assert.equal(
        applySimplifications(
            'note("c3").s("sawtooth").attack(0.01).decay(0.2).sustain(0.5).release(0.4)',
            ALL_OPTS,
        ).code,
        'note("c3").s("sawtooth").adsr("0.01:0.2:0.5:0.4")',
    );
});

test('inline periodic repeats, weight GCD, weighted runs, templates, and style preservation', () => {
    const {applySimplifications, findSimplifications, DEFAULT_SIMPLIFY_OPTIONS} = mod;

    // Periodic multi-token sequences (checked before RLE so boundary rests keep symmetry)
    assert.equal(applySimplifications('s("~ hh ~ hh ~ hh ~ hh")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("[~ hh]*4")');
    assert.equal(
        applySimplifications('s("bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[bd ~!3]*4")',
    );
    assert.equal(
        applySimplifications('s("~ ~ ~ ~ sd ~ ~ ~ ~ ~ ~ ~ sd ~ ~ ~")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[~!4 sd ~!3]*2")',
    );
    assert.equal(
        applySimplifications('note("c4").struct("1 ~ ~ 1 ~ ~ 1 ~ 1 ~ ~ 1 ~ ~ 1 ~").s("sine")', ALL_OPTS).code,
        'note("c4").struct("1(3,8)*2").s("sine")',
    );

    // Whole-sequence uniform repeat on non-atoms
    assert.equal(applySimplifications('s("[bd sd] [bd sd]")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("[bd sd]*2")');
    assert.equal(
        applySimplifications('note("[d3,f3,a3] [d3,f3,a3]").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("[d3,f3,a3]*2").s("sine")',
    );
    assert.equal(applySimplifications('s("sd*4 sd*4")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("sd*8")');
    assert.equal(applySimplifications('s("bd*2 bd*2 bd*2 bd*2")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("bd*8")');
    assert.equal(applySimplifications('s("bd(3,8) bd(3,8)")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("bd(3,8)*2")');
    assert.equal(applySimplifications('note("e4@4 e4@4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code, 'note("e4*2").s("sine")');

    // Cycle-variant `<a b> <a b>` uses `!2`, never `*2`
    assert.equal(
        applySimplifications('note("<c4 e4> <c4 e4>").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("<c4 e4>!2").s("sine")',
    );

    // Complex run-of-2 & weighted runs (`x!r@w`)
    assert.equal(
        applySimplifications('note("[a3,c4,e4] [a3,c4,e4] [f3,a3,c4] [g3,b3,d4]").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("[a3,c4,e4]!2 [f3,a3,c4] [g3,b3,d4]").s("sine")',
    );
    assert.equal(applySimplifications('s("sd*4 sd*4 sd*8 sd*8")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("sd*4!2 sd*8!2")');
    assert.equal(
        applySimplifications('note("e4@4 e4@4 e4@3 ~").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("e4!2@4 e4@3 ~").s("sine")',
    );
    assert.equal(
        applySimplifications('note("<e1@4 e1@4 c2>").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("<e1!2@4 c2>").s("sine")',
    );

    // Weight GCD & single-child weighted brackets (`[~@32]` -> `~@32`)
    assert.equal(applySimplifications('s("[~@8 sd:14@8 ~@8 sd:14@8]")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("[~ sd:14]*2")');
    assert.equal(
        applySimplifications('note("[a4@4 a4@4 a4@4 g4@4 g4@4 e4@4 d4@4 [d4,e4]@4]").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("a4!3 g4 g4 e4 d4 [d4,e4]").s("sine")',
    );
    assert.equal(
        applySimplifications('note("<[~@32] [~@32] [~@32] [g2@6 ~@26]>").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("<~@96 [g2@3 ~@13]>").s("sine")',
    );

    // Adjacent rest, rep, and elongation consolidation
    assert.equal(applySimplifications('note("~@4 ~ c4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code, 'note("~@5 c4").s("sine")');
    assert.equal(applySimplifications('note("c4!2 c4 g4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code, 'note("c4!3 g4").s("sine")');
    assert.equal(applySimplifications('note("c4@2 _ d4").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code, 'note("c4@3 d4").s("sine")');

    // Compact comma preservation & no false positive on `-` rest style
    assert.equal(
        applySimplifications(
            'note("<[a3,c#4,e4,g#4] [a3,c#4,e4,g#4] [a3,d4,f#4,a4] [a3,c#4,f#4,a4]>").s("sine")',
            DEFAULT_SIMPLIFY_OPTIONS,
        ).code,
        'note("<[a3,c#4,e4,g#4]!2 [a3,d4,f#4,a4] [a3,c#4,f#4,a4]>").s("sine")',
    );
    assert.equal(findSimplifications('s("bd - sd -")', DEFAULT_SIMPLIFY_OPTIONS).length, 0);

    // Multiline backtick template strings, multiline `"..."`, YAML frontmatter, and `const` declarations
    assert.equal(
        applySimplifications(
            'note(`<\n  [- a2 - a2 - a2 - a2] [- f2 - f2 - f2 - f2]\n  [- a2 - a2 - a2 - a2] [- f2 - f2 - f2 - f2]\n>`).s("sine")',
            DEFAULT_SIMPLIFY_OPTIONS,
        ).code,
        'note(`<[- a2]*4 [- f2]*4>`).s("sine")',
    );
    assert.equal(
        applySimplifications(
            '---\nname: "a a a a"\n---\nconst hat = "~ hh ~ hh ~ hh ~ hh";\ns(hat)',
            DEFAULT_SIMPLIFY_OPTIONS,
        ).code,
        '---\nname: "a a a a"\n---\nconst hat = "[~ hh]*4";\ns(hat)',
    );
    assert.equal(
        applySimplifications('s("<\n  [~@8 sd:14@8 ~@8 sd:14@8]\n  [~@8 sd:14@8 ~@8 sd:14@8]\n>")', DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[~ sd:14]*2")',
    );

    // Scoped bailout: `?` stays opaque without blocking neighboring repeats, and `bd? bd?` stays untouched
    assert.equal(applySimplifications('s("bd? hh hh hh hh")', DEFAULT_SIMPLIFY_OPTIONS).code, 's("bd? hh!4")');
    assert.equal(findSimplifications('s("bd? bd? bd? bd?")', DEFAULT_SIMPLIFY_OPTIONS).length, 0);
});

test('multiline <...> and stacked patterns emit pinpoint sub-span edits and focused diff previews', () => {
    const {applySimplifications, findSimplifications, focusedDiffPreview, DEFAULT_SIMPLIFY_OPTIONS} = mod;

    // Multiline <...> where outer period does not fold: emits pinpoint sub-span edits and preserves line layout
    const multiline = [
        'note(`<',
        '  [C#6 - C#6] [G#6 G6 F#6 E6]',
        '  - - - -',
        '  [-@2 G#6@2 G#6@2 G#6@2 G#6@2 F#6@2 E6]@2',
        '>`)',
    ].join('\n');
    const edits = findSimplifications(multiline, DEFAULT_SIMPLIFY_OPTIONS);
    assert.equal(edits.length, 2);
    assert.equal(edits[0].before, '- - - -');
    assert.equal(edits[0].after, '-!4');
    assert.equal(edits[1].before, 'G#6@2 G#6@2 G#6@2 G#6@2');
    assert.equal(edits[1].after, 'G#6!4@2');
    assert.equal(
        applySimplifications(multiline, DEFAULT_SIMPLIFY_OPTIONS).code,
        [
            'note(`<',
            '  [C#6 - C#6] [G#6 G6 F#6 E6]',
            '  -!4',
            '  [-@2 G#6!4@2 F#6@2 E6]@2',
            '>`)',
        ].join('\n'),
    );

    // Long multi-voice `,` stack emits one pinpoint edit per voice
    const acid = 's("bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~ bd ~ ~ ~, ~ ~ ~ ~ cp ~ ~ ~ ~ ~ ~ ~ cp ~ ~ ~, ~ hh ~ hh ~ hh ~ hh ~ hh ~ hh ~ hh ~ hh")';
    const acidEdits = findSimplifications(acid, DEFAULT_SIMPLIFY_OPTIONS);
    assert.equal(acidEdits.length, 3);
    assert.equal(acidEdits[0].after, '[bd ~!3]*4');
    assert.equal(acidEdits[1].after, '[~!4 cp ~!3]*2');
    assert.equal(acidEdits[2].after, '[~ hh]*8');
    assert.equal(
        applySimplifications(acid, DEFAULT_SIMPLIFY_OPTIONS).code,
        's("[bd ~!3]*4, [~!4 cp ~!3]*2, [~ hh]*8")',
    );

    // Focused diff preview trims long identical prefixes so tooltips never show `"same…" → "same…"`
    const longPrefix = 'c4 d4 e4 f4 g4 a4 b4 c5 d5 e5 f5 g5 a5 b5 c6 d6 e6 f6';
    const prev = focusedDiffPreview(`${longPrefix} g6 g6 g6 g6`, `${longPrefix} g6!4`, 40);
    assert.ok(prev.before.includes('g6 g6 g6 g6'), `expected changed tokens in before: ${prev.before}`);
    assert.ok(prev.after.includes('g6!4'), `expected changed tokens in after: ${prev.after}`);
    assert.notEqual(prev.before, prev.after);
});

test('opt-in scale inference converts concrete note patterns to scale degrees and composes with ranges', () => {
    const {applySimplifications, DEFAULT_SIMPLIFY_OPTIONS} = mod;
    const scalesOpts = {...DEFAULT_SIMPLIFY_OPTIONS, scales: true};

    // Off by default
    assert.equal(
        applySimplifications('note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")', DEFAULT_SIMPLIFY_OPTIONS).code,
        'note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")',
    );

    // C major -> degrees -> pass 2 folds `0 .. 7`
    assert.equal(
        applySimplifications('note("c4 d4 e4 f4 g4 a4 b4 c5").s("sine")', scalesOpts).code,
        'note("0 .. 7").scale("C4:major").s("sine")',
    );

    // A minor pentatonic -> `0 .. 5`
    assert.equal(
        applySimplifications('note("a3 c4 d4 e4 g4 a4").s("sine")', scalesOpts).code,
        'note("0 .. 5").scale("A3:minor:pentatonic").s("sine")',
    );

    // D dorian recognized via tonic evidence
    assert.equal(
        applySimplifications('note("d4 e4 f4 g4 a4 b4 c5 d5").s("sine")', scalesOpts).code,
        'note("0 .. 7").scale("D4:dorian").s("sine")',
    );

    // Eb major with flat spelling + negative leading-tone degree
    assert.equal(
        applySimplifications('note("eb4 f4 g4 ab4 bb4 d4 eb4").s("sine")', scalesOpts).code,
        'note("0 1 2 3 4 -1 0").scale("Eb4:major").s("sine")',
    );

    // Chords & multiline `<...>` preserve structure & weights
    assert.equal(
        applySimplifications(
            'note(`<\n  [a3,c4,e4]@2 [f3,a3,c4]@2\n  [g3,b3,d4]@2 [a3,c4,e4]@2\n>`).s("piano")',
            scalesOpts,
        ).code,
        'note(`<\n  [0,2,4]@2 [-2,0,2]@2\n  [-1,1,3]@2 [0,2,4]@2\n>`).scale("A3:minor").s("piano")',
    );

    // Chromatic melody stays untouched (no lossy quantization)
    assert.equal(
        applySimplifications('note("c4 c#4 d4 d#4 e4 f4").s("sine")', scalesOpts).code,
        'note("c4 c#4 d4 d#4 e4 f4").s("sine")',
    );

    // Existing `.scale()` chain is skipped
    assert.equal(
        applySimplifications('note("c4 d4 e4 f4").scale("C4:major").s("sine")', scalesOpts).code,
        'note("c4 d4 e4 f4").scale("C4:major").s("sine")',
    );
});
