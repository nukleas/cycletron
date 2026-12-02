/** Offline unit tests for site content helpers, SemVer ordering, and doc anchors. */
import assert from 'node:assert/strict';
import {test} from 'node:test';
import {compareVersions, installers, loadChangelog, read, section} from './lib/content.mjs';
import {loadExamples} from './lib/examples.mjs';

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
});

test('required README, USER_GUIDE, CHANGELOG, and example inputs parse cleanly', () => {
    assert.ok(section(read('README.md'), 'Privacy').length > 50);
    assert.ok(section(read('docs/USER_GUIDE.md'), 'Updates').length > 50);
    const entries = loadChangelog({version: '1.0.0', published: new Set(['v0.1.0-alpha.30'])});
    assert.ok(entries.length >= 10);
    const examples = loadExamples();
    assert.ok(examples.length >= 50);
});
