/**
 * Automated architectural anti-regression gates:
 *   1. Zero runtime circular dependencies across `ui/**\/*.ts`
 *   2. `.oxlintrc.json` allowlist hygiene & single Tauri gateway (`src/tauri.ts`)
 *   3. Rust ↔ TS built-in sound catalog parity (`sounds.rs` vs `sample-tables.ts`)
 *   4. Rust ↔ TS LLM provider preset parity (`settings.rs` vs `providers.ts`)
 *   5. Rust ↔ Web-backend `songForm` (`pickrestart_sections`) behavioral parity
 *   6. Rust domain crate layering DAG (no cycles, no upward app dependencies)
 *   7. End-to-end TS ↔ Rust Tauri IPC command contract (`invoke*` vs `build.rs`)
 *   8. Bounded HTTP client construction across Rust crates and `src-tauri`
 */

import assert from 'node:assert/strict';
import {existsSync, readdirSync, readFileSync} from 'node:fs';
import {dirname, join, relative, resolve} from 'node:path';
import test from 'node:test';

import {
    ESSENTIAL_DRUMS,
    INSTRUMENT_BANKS,
    MACHINE_KITS,
    PERCUSSION_COLORS,
    VCSL_ONESHOTS,
    VCSL_PITCHED,
} from '../sample-tables.ts';
import {PROVIDER_PRESETS} from '../src/providers.ts';
import {songForm} from '../src/web-backend.ts';

const UI_ROOT = resolve(import.meta.dirname, '..');
const REPO_ROOT = resolve(UI_ROOT, '..');

function walkTsFiles(dir, out = []) {
    for (const entry of readdirSync(dir, {withFileTypes: true})) {
        if (['node_modules', 'dist', 'dist-web', 'pkg'].includes(entry.name)) continue;
        const full = join(dir, entry.name);
        if (entry.isDirectory()) {
            walkTsFiles(full, out);
        } else if (entry.isFile() && entry.name.endsWith('.ts') && !entry.name.endsWith('.d.ts')) {
            out.push(resolve(full));
        }
    }
    return out;
}

test('ui runtime module graph has zero circular dependencies', () => {
    const files = walkTsFiles(UI_ROOT);
    const fileSet = new Set(files);
    const adj = new Map(files.map((f) => [f, new Set()]));

    const importRe = /(?:^|\n)\s*(import|export)\s+(type\s+)?(?:[^'"]*?\s+from\s+)?['"](\.[^'"]+)['"]/g;
    for (const file of files) {
        const src = readFileSync(file, 'utf8');
        for (const m of src.matchAll(importRe)) {
            if (m[2]) continue; // type-only import/re-export erased at runtime
            const spec = m[3].replace(/\.js$/, '');
            const base = resolve(dirname(file), spec);
            for (const ext of ['', '.ts', '/index.ts']) {
                const candidate = resolve(base + ext);
                if (fileSet.has(candidate)) {
                    assert.notEqual(candidate, file, `self-import in ${relative(REPO_ROOT, file)}`);
                    adj.get(file).add(candidate);
                    break;
                }
            }
        }
    }

    let indexCounter = 0;
    const stack = [];
    const onStack = new Set();
    const index = new Map();
    const lowlink = new Map();
    const cycles = [];

    function strongConnect(v) {
        index.set(v, indexCounter);
        lowlink.set(v, indexCounter);
        indexCounter++;
        stack.push(v);
        onStack.add(v);

        for (const w of adj.get(v) ?? []) {
            if (!index.has(w)) {
                strongConnect(w);
                lowlink.set(v, Math.min(lowlink.get(v), lowlink.get(w)));
            } else if (onStack.has(w)) {
                lowlink.set(v, Math.min(lowlink.get(v), index.get(w)));
            }
        }

        if (lowlink.get(v) === index.get(v)) {
            const scc = [];
            while (true) {
                const w = stack.pop();
                onStack.delete(w);
                scc.push(w);
                if (w === v) break;
            }
            if (scc.length > 1) {
                cycles.push(scc.map((p) => relative(REPO_ROOT, p)).sort());
            }
        }
    }

    for (const f of files) {
        if (!index.has(f)) strongConnect(f);
    }

    assert.deepStrictEqual(cycles, [], `runtime import cycles found: ${JSON.stringify(cycles)}`);
});

test('oxlint HTML-sink allowlist has no stale files and Tauri gateway is isolated', () => {
    const ox = JSON.parse(readFileSync(join(UI_ROOT, '.oxlintrc.json'), 'utf8'));
    const htmlExemptOverride = ox.overrides.find(
        (ov) => Array.isArray(ov.files) && ov.files.includes('src/markdown.ts'),
    );
    assert.ok(htmlExemptOverride, 'expected HTML-sink override block in .oxlintrc.json');

    const sinkRe = /\.(innerHTML|outerHTML|insertAdjacentHTML)\b/;
    for (const relFile of htmlExemptOverride.files) {
        const abs = join(UI_ROOT, relFile);
        assert.ok(existsSync(abs), `missing file in .oxlintrc.json override: ${relFile}`);
        const src = readFileSync(abs, 'utf8');
        assert.match(
            src,
            sinkRe,
            `${relFile} no longer uses innerHTML/outerHTML/insertAdjacentHTML — remove it from .oxlintrc.json`,
        );
    }

    for (const file of walkTsFiles(UI_ROOT)) {
        const rel = relative(UI_ROOT, file).replaceAll('\\', '/');
        if (rel === 'src/tauri.ts') continue;
        const src = readFileSync(file, 'utf8');
        assert.ok(
            !src.includes('window.__TAURI__'),
            `${rel} accesses window.__TAURI__ directly instead of importing from src/tauri.ts`,
        );
    }
});

function parseRustStrSlice(rustSrc, constName) {
    const re = new RegExp(`pub const ${constName}:\\s*&\\[&str\\]\\s*=\\s*&\\[([\\s\\S]*?)\\];`);
    const m = rustSrc.match(re);
    assert.ok(m, `missing pub const ${constName} in sounds.rs`);
    return [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
}

test('Rust sounds.rs and UI sample-tables.ts stay in exact sync', () => {
    const soundsRs = readFileSync(
        join(REPO_ROOT, 'crates/cycletron-analysis/src/sounds.rs'),
        'utf8',
    );

    assert.deepStrictEqual(
        ESSENTIAL_DRUMS.map((d) => d.name),
        parseRustStrSlice(soundsRs, 'DEFAULT_DRUMS'),
    );
    assert.deepStrictEqual(
        PERCUSSION_COLORS.map(([name]) => name),
        parseRustStrSlice(soundsRs, 'PERCUSSION'),
    );
    assert.deepStrictEqual(
        INSTRUMENT_BANKS.map(([name]) => name),
        parseRustStrSlice(soundsRs, 'INSTRUMENTS'),
    );
    assert.deepStrictEqual(
        VCSL_PITCHED.map(([name]) => name),
        parseRustStrSlice(soundsRs, 'VCSL_PITCHED'),
    );
    assert.deepStrictEqual(
        VCSL_ONESHOTS.map(([name]) => name),
        parseRustStrSlice(soundsRs, 'VCSL_ONESHOTS'),
    );

    // Parse MACHINE_KITS tuples from sounds.rs: ("Machine", "Display", &["bd", ...])
    const kitsMatch = soundsRs.match(
        /pub const MACHINE_KITS:\s*&\[\(&str,\s*&str,\s*&\[&str\]\)\]\s*=\s*&\[([\s\S]*?)\n\];/,
    );
    assert.ok(kitsMatch, 'missing MACHINE_KITS in sounds.rs');
    const rustKits = new Map();
    const tupleRe = /\(\s*"([^"]+)",\s*"([^"]+)",\s*&\[([\s\S]*?)\],?\s*\)/g;
    for (const m of kitsMatch[1].matchAll(tupleRe)) {
        const voices = [...m[3].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
        rustKits.set(m[1], {display: m[2], voices});
    }

    const tsKits = new Map();
    for (const [machine, display, takes] of MACHINE_KITS) {
        const uniqueVoices = [...new Set(takes.map(([v]) => v))];
        tsKits.set(machine, {display, voices: uniqueVoices});
    }

    assert.deepStrictEqual(
        [...tsKits.keys()].sort(),
        [...rustKits.keys()].sort(),
        'drum machine ids drifted between sample-tables.ts and sounds.rs',
    );
    for (const [machine, tsKit] of tsKits) {
        assert.deepStrictEqual(
            tsKit,
            rustKits.get(machine),
            `drum machine ${machine} drifted between sample-tables.ts and sounds.rs`,
        );
    }
});

test('Rust settings.rs builtin_profile and UI providers.ts presets stay in exact sync', () => {
    const settingsRs = readFileSync(join(REPO_ROOT, 'src-tauri/src/settings.rs'), 'utf8');
    const fnMatch = settingsRs.match(/pub fn builtin_profile[\s\S]*?\n\}/);
    assert.ok(fnMatch, 'missing builtin_profile in settings.rs');

    const rustPresets = new Map();
    const armRe =
        /"([^"]+)"\s*=>\s*p\(\s*"([^"]+)",\s*(None|Some\("([^"]*)"\)),\s*"([^"]*)",\s*(\d+),?\s*\)/g;
    for (const m of fnMatch[0].matchAll(armRe)) {
        rustPresets.set(m[1], {
            codec: m[2],
            baseUrl: m[3] === 'None' ? null : m[4],
            model: m[5],
            maxTokens: Number(m[6]),
        });
    }

    const tsPresets = new Map(
        PROVIDER_PRESETS.map((p) => [
            p.id,
            {
                codec: p.codec,
                baseUrl: p.baseUrl || null,
                model: p.model,
                maxTokens: p.maxTokens,
            },
        ]),
    );

    assert.deepStrictEqual(tsPresets, rustPresets);
});

test('web-backend songForm matches Rust pickrestart_sections semantics', () => {
    assert.deepStrictEqual(
        songForm('"<intro verse drop outro>".slow(8).pickRestart({intro: s("bd")})'),
        [
            {label: 'intro', start_cycle: 0, cycles: 8},
            {label: 'verse', start_cycle: 8, cycles: 8},
            {label: 'drop', start_cycle: 16, cycles: 8},
            {label: 'outro', start_cycle: 24, cycles: 8},
        ],
    );

    // Weighted labels without .slow(n) default to 1 cycle per weight unit.
    assert.deepStrictEqual(
        songForm('"<intro@4 drop@8 outro@4>".pickRestart({intro: s("bd")})'),
        [
            {label: 'intro', start_cycle: 0, cycles: 4},
            {label: 'drop', start_cycle: 4, cycles: 8},
            {label: 'outro', start_cycle: 12, cycles: 4},
        ],
    );

    // Replicate (!N and bare !) plus consecutive repeat merging.
    assert.deepStrictEqual(
        songForm('"<intro!2 drop drop! outro@2>".slow(4).pickRestart({intro: s("bd")})'),
        [
            {label: 'intro', start_cycle: 0, cycles: 8},
            {label: 'drop', start_cycle: 8, cycles: 12},
            {label: 'outro', start_cycle: 20, cycles: 8},
        ],
    );

    // Numeric selectors are note patterns, not song forms.
    assert.equal(songForm('"<0 2 4 7>".slow(4).pickRestart([])'), null);

    // P0-6: MAX_FORM_SLOTS (4096) cap prevents billion-element OOM in O(1) memory.
    assert.equal(
        songForm('"<intro@9999999999 drop@4>".pickRestart({intro: s("bd")})'),
        null,
    );
    assert.equal(
        songForm('"<intro!3000 drop!2000>".pickRestart({intro: s("bd")})'),
        null,
    );
    assert.deepStrictEqual(
        songForm('"<intro@2048 drop@2048>".pickRestart({intro: s("bd")})'),
        [
            {label: 'intro', start_cycle: 0, cycles: 2048},
            {label: 'drop', start_cycle: 2048, cycles: 2048},
        ],
    );
});

test('Rust domain crates form a strict layered DAG without app dependencies', () => {
    const cratesDir = join(REPO_ROOT, 'crates');
    const leafCrates = new Set([
        'cycletron-core',
        'cycletron-doc',
        'cycletron-midi',
        'cycletron-analysis',
    ]);
    const deps = new Map();

    for (const entry of readdirSync(cratesDir, {withFileTypes: true})) {
        if (!entry.isDirectory()) continue;
        const cargoToml = readFileSync(join(cratesDir, entry.name, 'Cargo.toml'), 'utf8');
        const normalSection = cargoToml.split('[dev-dependencies]')[0];
        const internalDeps = [...normalSection.matchAll(/^(cycletron-[a-z-]+)\s*=/gm)].map(
            (m) => m[1],
        );
        assert.ok(
            !internalDeps.includes('cycletron-app'),
            `${entry.name} must never depend upward on cycletron-app`,
        );
        if (leafCrates.has(entry.name)) {
            assert.deepStrictEqual(
                internalDeps,
                [],
                `leaf crate ${entry.name} gained internal dependencies: ${internalDeps.join(', ')}`,
            );
        }
        deps.set(entry.name, internalDeps);
    }

    // Verify DAG acyclicity across crates/*
    const visiting = new Set();
    const visited = new Set();
    function visit(node) {
        if (visited.has(node)) return;
        assert.ok(!visiting.has(node), `cycle detected in Rust crates involving ${node}`);
        visiting.add(node);
        for (const next of deps.get(node) ?? []) visit(next);
        visiting.delete(node);
        visited.add(node);
    }
    for (const crateName of deps.keys()) visit(crateName);
});

test('UI Tauri invoke calls match registered Rust IPC commands', () => {
    const buildRs = readFileSync(join(REPO_ROOT, 'src-tauri/build.rs'), 'utf8');
    const block = buildRs.split('COMMANDS')[1]?.split('];')[0] ?? '';
    const rustCommands = new Set([...block.matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1]));
    assert.ok(rustCommands.size >= 100, 'expected COMMANDS list in src-tauri/build.rs');

    const invokeRe = /\b(?:invoke|invokeSilent|invokeRaw)\s*(?:<[\s\S]*?>)?\s*\(\s*['"]([a-z0-9_]+)['"]/g;
    const uiCommands = new Set();
    for (const file of walkTsFiles(UI_ROOT)) {
        const src = readFileSync(file, 'utf8');
        for (const m of src.matchAll(invokeRe)) {
            const cmd = m[1];
            assert.ok(
                rustCommands.has(cmd),
                `${relative(REPO_ROOT, file)} invokes unregistered Tauri command '${cmd}'`,
            );
            uiCommands.add(cmd);
        }
    }

    const uncalled = [...rustCommands].filter((cmd) => !uiCommands.has(cmd));
    assert.deepStrictEqual(
        uncalled.sort(),
        [],
        `Rust IPC commands registered without UI callers: ${uncalled.join(', ')}`,
    );
});

function walkRsFiles(dir, out = []) {
    for (const entry of readdirSync(dir, {withFileTypes: true})) {
        if (entry.name === 'target') continue;
        const full = join(dir, entry.name);
        if (entry.isDirectory()) {
            walkRsFiles(full, out);
        } else if (entry.isFile() && entry.name.endsWith('.rs')) {
            out.push(full);
        }
    }
    return out;
}

test('Rust production code never constructs unbounded reqwest::Client::new()', () => {
    const rsFiles = [
        ...walkRsFiles(join(REPO_ROOT, 'crates')),
        ...walkRsFiles(join(REPO_ROOT, 'src-tauri/src')),
    ];
    for (const file of rsFiles) {
        const prodSrc = readFileSync(file, 'utf8').split('#[cfg(test)]')[0];
        assert.ok(
            !prodSrc.includes('reqwest::Client::new()'),
            `${relative(REPO_ROOT, file)} uses unbounded reqwest::Client::new() instead of a timeout-configured builder`,
        );
    }
});

test('macOS minimumSystemVersion, browserslist, compat lint, and Vite target agree', () => {
    const tauriConf = JSON.parse(readFileSync(join(REPO_ROOT, 'src-tauri/tauri.conf.json'), 'utf8'));
    const minMacOs = tauriConf.bundle?.macOS?.minimumSystemVersion;
    assert.equal(minMacOs, '13.3', 'expected macOS 13.3 (Safari 16.4 WKWebView floor)');

    const pkg = JSON.parse(readFileSync(join(UI_ROOT, 'package.json'), 'utf8'));
    assert.ok(
        Array.isArray(pkg.browserslist) && pkg.browserslist.includes('safari >= 16.4'),
        'ui/package.json browserslist must declare safari >= 16.4 to match macOS 13.3',
    );

    const ox = JSON.parse(readFileSync(join(UI_ROOT, '.oxlintrc.json'), 'utf8'));
    assert.ok(
        Array.isArray(ox.jsPlugins) && ox.jsPlugins.includes('eslint-plugin-compat'),
        '.oxlintrc.json must enable eslint-plugin-compat',
    );
    assert.equal(ox.rules?.['compat/compat'], 'error', '.oxlintrc.json must enforce compat/compat');

    const viteCfg = readFileSync(join(UI_ROOT, 'vite.config.ts'), 'utf8');
    assert.ok(
        viteCfg.includes('browserslistToEsbuild()'),
        'vite.config.ts must derive build.target from browserslistToEsbuild()',
    );
});
