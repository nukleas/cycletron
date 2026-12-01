/** Static Strudel-rs dialect lints, repair actions, and numeric scrubbing. */
import assert from 'node:assert/strict';
import {readdirSync, readFileSync, statSync} from 'node:fs';
import {join} from 'node:path';
import {after, test} from 'node:test';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';

const uiRoot = fileURLToPath(new URL('..', import.meta.url));
const server = await createServer({
    root: uiRoot,
    configFile: false,
    logLevel: 'error',
    appType: 'custom',
    server: {middlewareMode: true, hmr: false, watch: null},
    optimizeDeps: {noDiscovery: true, include: []},
});
after(() => server.close());

const {lintDialect, stepNumberAt} = await server.ssrLoadModule('/src/dialect-lint.ts');

function applyRepair(code, warning) {
    assert.ok(warning.repair, `expected repair on ${warning.code}`);
    const {from, to, insert} = warning.repair;
    return code.slice(0, from) + insert + code.slice(to);
}

test('pan-range flags negative literal, >1 literal, mini-notation, and .range() bounds', () => {
    const neg = 's("bd*4").pan(-0.3)';
    const [w1] = lintDialect(neg);
    assert.equal(w1.code, 'pan-range');
    assert.equal(applyRepair(neg, w1), 's("bd*4").pan(0)');

    const hi = 's("bd").pan(1.4)';
    const [w2] = lintDialect(hi);
    assert.equal(w2.code, 'pan-range');
    assert.equal(applyRepair(hi, w2), 's("bd").pan(1)');

    const rng = 's("hh*8").pan(sine.range(-0.3, 0.7))';
    const [w3] = lintDialect(rng);
    assert.equal(w3.code, 'pan-range');
    assert.equal(applyRepair(rng, w3), 's("hh*8").pan(sine.range(0, 0.7))');

    const strPan = 's("hh*4").pan("-0.2 0.8")';
    const [w4] = lintDialect(strPan);
    assert.equal(w4.code, 'pan-range');
    assert.equal(applyRepair(strPan, w4), 's("hh*4").pan("0 0.8")');

    assert.deepEqual(lintDialect('s("hh*8").pan(sine.range(0.2, 0.8))'), []);
    assert.deepEqual(lintDialect('s("hh*8").pan("0.2*4 0.8@2")'), []);
});

test('scale-root flags bare mode names and offers C4: prefix repair', () => {
    const bare = 'note("0 2 4 5").scale("minor")';
    const [w] = lintDialect(bare);
    assert.equal(w.code, 'scale-root');
    assert.equal(applyRepair(bare, w), 'note("0 2 4 5").scale("C4:minor")');

    assert.deepEqual(lintDialect('note("0 2 4").scale("C#4:harmonic minor")'), []);
});

test('vowel-letters converts vowel characters to 0..4 indices', () => {
    const src = 's("sawtooth").vowel("<a e [i o] u>")';
    const [w] = lintDialect(src);
    assert.equal(w.code, 'vowel-letters');
    assert.equal(applyRepair(src, w), 's("sawtooth").vowel("<0 1 [2 3] 4>")');

    assert.deepEqual(lintDialect('s("sawtooth").vowel("0 1 2 3")'), []);
});

test('unvoiced-chord flags chord() chains missing .voicing() and skips voiced chains', () => {
    const unvoiced = '$: chord("<Cm7 Fm7>").s("gm_epiano1")';
    const [w] = lintDialect(unvoiced);
    assert.equal(w.code, 'unvoiced-chord');
    assert.equal(applyRepair(unvoiced, w), '$: chord("<Cm7 Fm7>").voicing().s("gm_epiano1")');

    assert.deepEqual(lintDialect('$: chord("<Cm7 Fm7>").voicing().s("gm_epiano1")'), []);
    assert.deepEqual(lintDialect('const ch = chord("<Cm7 Fm7>"); $: ch.voicing().s("sine")'), []);
});

test('angle-comma flags top-level commas inside < > while allowing [ ] chords and ( ) euclid', () => {
    const bad = 'note("<c2, g2>")';
    const [w] = lintDialect(bad);
    assert.equal(w.code, 'angle-comma');

    assert.deepEqual(lintDialect('note("<[c3,e3,g3] [f3,a3,c4]>")'), []);
    assert.deepEqual(lintDialect('s("<bd(3,8) bd(3,8,1)>")'), []);
    assert.deepEqual(lintDialect('s("bd, sd")'), []);
});

test('comments never trigger dialect warnings', () => {
    const commented = [
        '// chord("Cm7").s("piano").pan(-0.5).scale("minor").vowel("a e")',
        '/* note("<c2, g2>") */',
        's("bd*4").pan(0.5)',
    ].join('\n');
    assert.deepEqual(lintDialect(commented), []);
});

test('all bundled songs pass lintDialect with zero false positives', () => {
    function walkStrudel(dir, acc = []) {
        for (const entry of readdirSync(dir)) {
            const full = join(dir, entry);
            if (statSync(full).isDirectory()) walkStrudel(full, acc);
            else if (entry.endsWith('.strudel')) acc.push(full);
        }
        return acc;
    }
    const songs = walkStrudel(join(uiRoot, 'songs'));
    assert.ok(songs.length > 0, 'expected bundled songs under ui/songs');
    for (const file of songs) {
        const src = readFileSync(file, 'utf8');
        const warnings = lintDialect(src);
        assert.deepEqual(warnings, [], `unexpected dialect warning in ${file}`);
    }
});

test('stepNumberAt scrubs controls with musical step sizes and avoids strings/comments', () => {
    function scrub(marked, delta, fine = false) {
        const pos = marked.indexOf('|');
        const clean = marked.replace('|', '');
        const edit = stepNumberAt(clean, pos, delta, fine);
        if (!edit) return null;
        return clean.slice(0, edit.from) + edit.insert + clean.slice(edit.to);
    }

    assert.equal(scrub('s("bd").gain(0.|3)', 1), 's("bd").gain(0.35)');
    assert.equal(scrub('s("bd").gain(0.|3)', 1, true), 's("bd").gain(0.31)');
    assert.equal(scrub('s("bd").pan(0.9|8)', 1), 's("bd").pan(1)');
    assert.equal(scrub('s("bd").lpf(500|)', 1), 's("bd").lpf(510)');
    assert.equal(scrub('s("bd").lpf(|1200)', -1), 's("bd").lpf(1150)');
    assert.equal(scrub('setbpm(12|8)', 1), 'setbpm(129)');
    assert.equal(scrub('note("c|4")', 1), null);
    assert.equal(scrub('// .gain(0.|5)', 1), null);
});
