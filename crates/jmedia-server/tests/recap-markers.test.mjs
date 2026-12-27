import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..', '..', '..');
const playerDir = path.join(repoRoot, 'crates/jmedia-server/assets/META-INF-resources/js/player');

function loadScript(name) {
    const source = fs.readFileSync(path.join(playerDir, name), 'utf8');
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
    vm.runInContext(source, sandbox, { filename: name });
    return sandbox;
}

function makeControlsPlayer(markers) {
    const elements = {
        '.progress-recap-marker': { style: {} },
        '.progress-intro-marker': { style: {} },
        '.progress-outro-marker': { style: {} }
    };
    return {
        elements,
        player: {
            totalDuration: 1400,
            markers,
            container: { querySelector: (selector) => elements[selector] || null }
        }
    };
}

test('recap band is drawn when the recap starts at 0:00', () => {
    const { PlayerControlsManager } = loadScript('ControlsManager.js');
    const { elements, player } = makeControlsPlayer({
        recapStart: 0,
        recapEnd: 55,
        introStart: 0,
        introEnd: 0,
        outroStart: 0,
        outroEnd: 0
    });
    new PlayerControlsManager(player).updateMarkers();
    const marker = elements['.progress-recap-marker'];
    assert.equal(marker.style.display, 'block');
    assert.equal(marker.style.left, '0%');
    assert.equal(marker.style.width, `${(55 / 1400) * 100}%`);
    assert.equal(elements['.progress-intro-marker'].style.display, 'none');
    assert.equal(elements['.progress-outro-marker'].style.display, 'none');
});

test('recap band is hidden when the marker is unset or empty', () => {
    const { PlayerControlsManager } = loadScript('ControlsManager.js');
    const { elements, player } = makeControlsPlayer({
        recapStart: 0,
        recapEnd: 0,
        introStart: 0,
        introEnd: 0,
        outroStart: 1322,
        outroEnd: 1410
    });
    new PlayerControlsManager(player).updateMarkers();
    assert.equal(elements['.progress-recap-marker'].style.display, 'none');
    assert.equal(elements['.progress-outro-marker'].style.display, 'block');

    player.markers.recapStart = 55;
    player.markers.recapEnd = 20;
    new PlayerControlsManager(player).updateMarkers();
    assert.equal(elements['.progress-recap-marker'].style.display, 'none');
});

test('auto-skip recap starting at 0:00 fires after grace delay', async () => {
    const { PlayerSkipController } = loadScript('SkipController.js');
    const seeks = [];
    const player = {
        markers: {
            introStart: 0,
            introEnd: 0,
            recapStart: 0,
            recapEnd: 55,
            outroStart: 0,
            outroEnd: 0
        },
        autoSkipIntro: false,
        autoSkipRecap: true,
        autoSkipOutro: false,
        _outroSkipDisabled: false,
        _autoSkippedSections: new Set(),
        _autoSkipGuard: null,
        video: { currentTime: 0, duration: 1400 },
        totalDuration: 1400,
        streamStartOffset: 0,
        streamMgr: {
            performServerSeek(target) {
                seeks.push(target);
            }
        },
        playNextEpisode() {
            throw new Error('recap skip must not advance to the next episode');
        },
        container: { querySelector: () => null }
    };
    const controller = new PlayerSkipController(player);
    controller.checkAutoSkip(0);
    assert.deepEqual(seeks, []);
    await new Promise((resolve) => setTimeout(resolve, 1100));
    assert.deepEqual(seeks, [56]);
});
