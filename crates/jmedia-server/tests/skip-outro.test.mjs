import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..', '..', '..');
const source = fs.readFileSync(
    path.join(repoRoot, 'crates/jmedia-server/assets/META-INF-resources/js/player/SkipController.js'),
    'utf8'
);

function loadSkipController() {
    const sandbox = {
        console,
        Date,
        Math,
        Number,
        isFinite,
        setTimeout,
        clearTimeout,
        localStorage: { getItem: () => null }
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox);
    vm.runInContext(source, sandbox, { filename: 'SkipController.js' });
    return sandbox.PlayerSkipController;
}

function makePlayer(duration) {
    const calls = { seeks: [], next: 0 };
    const player = {
        markers: {
            introStart: 0,
            introEnd: 0,
            recapStart: 0,
            recapEnd: 0,
            outroStart: 1322,
            outroEnd: 1410
        },
        autoSkipOutro: true,
        autoSkipIntro: false,
        autoSkipRecap: false,
        _outroSkipDisabled: false,
        _autoSkippedSections: new Set(),
        _autoSkipGuard: null,
        video: { currentTime: 0, duration },
        totalDuration: duration,
        streamStartOffset: 0,
        streamMgr: {
            performServerSeek(target) {
                calls.seeks.push(target);
            }
        },
        playNextEpisode() {
            calls.next += 1;
        },
        container: { querySelector: () => null }
    };
    return { player, calls };
}

const wait = (ms) => new Promise(resolve => setTimeout(resolve, ms));

test('auto-skip outro skips credits but preserves post-credits tail after grace delay', async () => {
    const SkipController = loadSkipController();
    const { player, calls } = makePlayer(1467);
    const ctrl = new SkipController(player);
    ctrl.checkAutoSkip(1330);
    assert.deepEqual(calls.seeks, []);
    await wait(1100);
    assert.deepEqual(calls.seeks, [1411]);
    assert.equal(calls.next, 0);
});

test('auto-skip outro does not trigger in the after-outro tail', async () => {
    const SkipController = loadSkipController();
    const { player, calls } = makePlayer(1467);
    player.video.currentTime = 1425;
    const ctrl = new SkipController(player);
    ctrl.checkAutoSkip(1425);
    await wait(1100);
    assert.deepEqual(calls.seeks, []);
    assert.equal(calls.next, 0);
});

test('manual outro skip in the tail does not rewind or skip the episode', () => {
    const SkipController = loadSkipController();
    const { player, calls } = makePlayer(1467);
    player.video.currentTime = 1425;
    const ctrl = new SkipController(player);
    ctrl._skipOutro(1410);
    assert.deepEqual(calls.seeks, []);
    assert.equal(calls.next, 0);
});

test('short outro tail advances to the next episode after grace delay', async () => {
    const SkipController = loadSkipController();
    const { player, calls } = makePlayer(1420);
    player.video.currentTime = 1330;
    const ctrl = new SkipController(player);
    ctrl.checkAutoSkip(1330);
    await wait(1100);
    assert.deepEqual(calls.seeks, []);
    assert.equal(calls.next, 1);
});
