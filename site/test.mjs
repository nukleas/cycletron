/** Offline unit tests for site content helpers, SemVer ordering, and doc anchors. */
import assert from 'node:assert/strict';
import {mkdtempSync, readFileSync, readdirSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {ROOT, compareVersions, installers, loadChangelog, read, section} from './lib/content.mjs';
import {loadExamples} from './lib/examples.mjs';
import {writePlayLicenses} from './lib/library.mjs';

test('compareVersions orders alpha < beta < rc < stable across versions', () => {
    const ordered = [
        '0.1.0-alpha.6',
        '0.1.0-alpha.30',
        '0.1.0-beta.1',
        '0.1.0-rc.1',
        '0.1.0-rc.2',
        '0.1.0',
        '1.0.0-rc.1',
        '1.0.0',
        '1.0.1',
    ];
    for (let i = 0; i < ordered.length - 1; i++) {
        assert.ok(
            compareVersions(ordered[i], ordered[i + 1]) < 0,
            `expected ${ordered[i]} < ${ordered[i + 1]}`,
        );
        assert.ok(compareVersions(ordered[i + 1], ordered[i]) > 0);
        assert.equal(compareVersions(ordered[i], ordered[i]), 0);
    }
});

test('installers switches Windows note on signed releases and includes .rpm when present', () => {
    const alpha = installers({
        version: '0.1.0-alpha.30',
        assets: [
            {name: 'Cycletron_0.1.0-alpha.30_universal.dmg', url: 'https://x/dmg', size: 10},
            {name: 'Cycletron_0.1.0-alpha.30_x64-setup.exe', url: 'https://x/exe', size: 10},
        ],
    });
    assert.match(alpha.find((i) => i.os === 'windows').note, /SmartScreen/);
    assert.equal(alpha.filter((i) => i.label === '.rpm').length, 0);

    const v1 = installers({
        version: '1.0.0',
        assets: [
            {name: 'Cycletron_1.0.0_universal.dmg', url: 'https://x/dmg', size: 10},
            {name: 'Cycletron_1.0.0_x64-setup.exe', url: 'https://x/exe', size: 10},
            {name: 'Cycletron_1.0.0_amd64.AppImage', url: 'https://x/appimage', size: 10},
            {name: 'Cycletron_1.0.0_amd64.deb', url: 'https://x/deb', size: 10},
            {name: 'Cycletron-1.0.0-1.x86_64.rpm', url: 'https://x/rpm', size: 10},
        ],
    });
    assert.match(v1.find((i) => i.os === 'windows').note, /Authenticode-signed/);
    assert.equal(v1.filter((i) => i.label === '.rpm').length, 1);
    assert.match(v1.find((i) => i.os === 'mac').note, /macOS 13\.3 or newer/);
    const debNote = v1.find((i) => i.label === '.deb').note;
    for (const pkg of [
        'libwebkit2gtk-4.1-0',
        'libgtk-3-0',
        'libayatana-appindicator3-1',
        'libasound2',
        'gstreamer1.0-plugins-base',
        'gstreamer1.0-plugins-good',
    ]) {
        assert.ok(debNote.includes(pkg), `expected .deb note to mention ${pkg}`);
    }
});

test('required README, USER_GUIDE, CHANGELOG, and example inputs parse cleanly', () => {
    assert.ok(section(read('README.md'), 'Privacy').length > 50);
    assert.ok(section(read('docs/USER_GUIDE.md'), 'Updates').length > 50);
    const entries = loadChangelog({version: '1.0.0', published: new Set(['v0.1.0-alpha.30'])});
    assert.ok(entries.length >= 10);
    const examples = loadExamples();
    assert.ok(examples.length >= 50);
});

test('writePlayLicenses bundles AGPLv3, NOTICE, ATTRIBUTION, and third-party audio licenses for /play', () => {
    const out = mkdtempSync(join(tmpdir(), 'cycletron-play-licenses-'));
    try {
        writePlayLicenses(out);
        const emitted = new Set(readdirSync(out));
        for (const required of [
            'LICENSE.txt',
            'NOTICE.txt',
            'ATTRIBUTION.md',
            'FluidR3_GM.txt',
            'webaudiofontdata-LICENSE.txt',
            'uzu-drumkit-LICENSE.txt',
        ]) {
            assert.ok(emitted.has(required), `missing /play/licenses/${required}`);
        }
        for (const upstream of readdirSync(join(ROOT, 'licenses'))) {
            assert.equal(
                readFileSync(join(out, upstream), 'utf8'),
                readFileSync(join(ROOT, 'licenses', upstream), 'utf8'),
            );
        }
        assert.match(readFileSync(join(out, 'LICENSE.txt'), 'utf8'), /GNU AFFERO GENERAL PUBLIC LICENSE/);
        assert.match(readFileSync(join(out, 'NOTICE.txt'), 'utf8'), /strudel-rs/);
        assert.match(readFileSync(join(out, 'ATTRIBUTION.md'), 'utf8'), /Mot4i/);
    } finally {
        rmSync(out, {recursive: true, force: true});
    }
    assert.match(read('site/build.mjs'), /writePlayLicenses\(join\(DIST,\s*'play',\s*'licenses'\)\)/);
});

test('workflows isolate self-hosted runners, pin action SHAs, and verify binary digests', () => {
    const workflows = ['ci.yml', 'release.yml', 'site.yml', 'aur.yml', 'verify-codesign.yml'];
    for (const file of workflows) {
        const text = read(`.github/workflows/${file}`);
        assert.match(text, /^permissions:\n {2}contents: (?:read|write)$/m, `${file} missing top-level permissions`);
        const uses = [...text.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)].map((m) => m[1]);
        assert.ok(uses.length > 0, `${file} expected at least one action`);
        for (const ref of uses) {
            assert.match(ref, /^[^@]+@[0-9a-f]{40}$/, `${file} has unpinned action ${ref}`);
        }
    }

    const ci = read('.github/workflows/ci.yml');
    assert.match(ci, /^permissions:\n {2}contents: read$/m);
    const runnerLines = [...ci.matchAll(/^\s*runs-on:\s*(.+)$/gm)].map((m) => m[1]);
    const selfHostedLines = runnerLines.filter((line) => line.includes('vars.CI_RUNNER'));
    assert.equal(selfHostedLines.length, 3);
    for (const line of selfHostedLines) {
        assert.ok(
            line.includes(
                "(github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && vars.CI_RUNNER || 'ubuntu-latest'",
            ),
            `untrusted PRs not isolated from self-hosted runner: ${line}`,
        );
    }

    const release = read('.github/workflows/release.yml');
    assert.ok(!release.includes('/continuous/appimagetool'), 'appimagetool must not use mutable continuous tag');
    assert.match(release, /sha256sum -c -/);
    assert.match(release, /@tauri-apps\/cli@\d+\.\d+\.\d+/);
    assert.equal([...release.matchAll(/Get-FileHash -Algorithm SHA256/g)].length, 3);

    const codesign = read('.github/workflows/verify-codesign.yml');
    assert.match(codesign, /Get-FileHash -Algorithm SHA256/);

    const siteWf = read('.github/workflows/site.yml');
    assert.match(siteWf, /^permissions:\n {2}contents: read$/m);
    assert.ok(!siteWf.includes('vercel@latest'), 'site.yml must pin vercel CLI version');
    assert.match(siteWf, /npx --yes vercel@\d+\.\d+\.\d+/);

    const aurWf = read('.github/workflows/aur.yml');
    assert.match(aurWf, /^permissions:\n {2}contents: read$/m);
});

test('AUR PKGBUILD declares audio dependencies and installs bundled licenses', () => {
    const pkgbuild = read('packaging/aur/PKGBUILD');
    for (const dep of ['alsa-lib', 'gst-plugins-base', 'gst-plugins-good']) {
        assert.ok(pkgbuild.includes(`'${dep}'`), `PKGBUILD missing dependency ${dep}`);
    }
    assert.match(pkgbuild, /\/usr\/lib\/Cycletron/);
    assert.match(pkgbuild, /\/usr\/share\/licenses\/\$pkgname/);
    assert.match(pkgbuild, /if \[ -f "\$_f" \]/);
});
