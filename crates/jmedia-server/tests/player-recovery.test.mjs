import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..', '..', '..');
const recoverySource = fs.readFileSync(
    path.join(repoRoot, 'crates/jmedia-server/assets/META-INF-resources/js/player/RecoveryController.js'),
    'utf8'
);

function loadRecovery(userAgent) {
    const sandbox = {
        console,
        setTimeout,
        clearTimeout,
        Date,
        Math,
        Number,
        String,
        Object,
        isFinite,
        navigator: { userAgent },
        localStorage: { getItem: () => null },
        Hls: { isSupported: () => true, version: '1.6.15' },
        document: {
            visibilityState: 'visible',
            addEventListener() {},
            removeEventListener() {}
        }
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox);
    vm.runInContext(recoverySource, sandbox, { filename: 'RecoveryController.js' });
    return sandbox;
}

function makePlayer() {
    const calls = {
        disableClientCodecs: 0,
        initLocalHlsStream: [],
        fallbackToDirectStream: [],
        oldHlsDestroyed: 0
    };
    const player = {
        video: {
            paused: false,
            addEventListener() {},
            removeEventListener() {},
            getAttribute() { return null; }
        },
        externalUrl: null,
        _isLive: false,
        _destroyed: false,
        _hlsSessionId: 'old-session',
        _hlsSessionPending: false,
        _hlsInstance: {
            destroy() { calls.oldHlsDestroyed++; }
        },
        streamStartOffset: 0,
        needsTranscode: true,
        _canNativeHevc: true,
        _canNativeAv1: false,
        lastKnownGoodPosition: 0,
        _hasPlayedData: false,
        streamMgr: {
            disableClientCodecs() { calls.disableClientCodecs++; },
            initLocalHlsStream(time) { calls.initLocalHlsStream.push(time); },
            fallbackToDirectStream(saved, position) {
                calls.fallbackToDirectStream.push([saved, position]);
            }
        }
    };
    return { player, calls };
}

test('Chrome escalation uses a fresh HLS session, never the fragmented-MP4 fallback', () => {
    const sandbox = loadRecovery(
        'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36'
    );
    const { player, calls } = makePlayer();
    const recovery = new sandbox.PlayerRecovery(player);

    recovery._escalate(1646.52);

    assert.deepEqual(calls.initLocalHlsStream, [1646.52]);
    assert.deepEqual(calls.fallbackToDirectStream, []);
    assert.equal(calls.disableClientCodecs, 1);
    assert.equal(calls.oldHlsDestroyed, 1);
    assert.equal(player._hlsInstance, null);
    assert.equal(player.needsTranscode, true);
    assert.equal(player._canNativeHevc, false);
    assert.equal(player.streamStartOffset, 1646.52);
});

test('Firefox escalation keeps the progressive transcode route', () => {
    const sandbox = loadRecovery(
        'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:162.0) Gecko/20100101 Firefox/162.0'
    );
    const { player, calls } = makePlayer();
    const recovery = new sandbox.PlayerRecovery(player);

    recovery._escalate(42);

    assert.deepEqual(calls.initLocalHlsStream, []);
    assert.deepEqual(calls.fallbackToDirectStream, [[42, 42]]);
});
