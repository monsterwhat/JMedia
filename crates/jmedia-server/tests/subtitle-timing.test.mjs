import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..', '..', '..');
const jsRoot = path.join(repoRoot, 'crates/jmedia-server/assets/META-INF-resources/js');

function makeStorage(initial = {}) {
    const values = new Map(Object.entries(initial));
    return {
        getItem(key) { return values.has(key) ? values.get(key) : null; },
        setItem(key, value) { values.set(key, String(value)); },
        removeItem(key) { values.delete(key); }
    };
}

function loadSubtitleController(storage, extra = {}) {
    const sandbox = {
        console,
        localStorage: storage,
        navigator: { userAgent: 'Chrome' },
        document: {
            createElement() {
                return { id: '', className: '', style: {}, getContext() { return null; }, remove() {} };
            }
        },
        ...extra
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox);
    const source = fs.readFileSync(path.join(jsRoot, 'player/SubtitleController.js'), 'utf8');
    vm.runInContext(source, sandbox, { filename: 'SubtitleController.js' });
    return sandbox;
}

function loadStreamManager(storage, extra = {}) {
    const sandbox = {
        console,
        localStorage: storage,
        document: { body: { contains: () => true } },
        ...extra
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox);
    const source = fs.readFileSync(path.join(jsRoot, 'player/StreamManager.js'), 'utf8');
    vm.runInContext(source, sandbox, { filename: 'StreamManager.js' });
    return sandbox;
}

test('ASS subtitle correction is positive = later (subtracted from JASSUB timeOffset)', async () => {
    const storage = makeStorage({ jmedia_subtitle_correction: '2' });
    let captured = null;
    const sandbox = loadSubtitleController(storage, {
        fetch: async () => ({ ok: true, text: async () => 'Dialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Hello' }),
        JASSUB: {
            default: class {
                constructor(options) {
                    captured = options;
                    this.ready = Promise.resolve();
                }
                manualRender() {}
                destroy() { return Promise.resolve(); }
            }
        }
    });
    const player = {
        container: {
            querySelector() { return null; },
            querySelectorAll() { return []; },
            appendChild() {}
        },
        video: { currentTime: 0, videoWidth: 1280, videoHeight: 720 },
        streamStartOffset: 100,
        _destroyed: false,
        jassubRenderer: null,
        lastSelectedTrackId: '1'
    };
    const controller = new sandbox.PlayerSubtitleController(player);
    await controller._initAssSubtitleInner('1');
    assert.ok(captured, 'JASSUB was constructed');
    assert.equal(captured.timeOffset, 98, 'streamStartOffset(100) - correction(2)');
});

test('turnOffSubtitles persists Off and clears lastSelectedTrackId', () => {
    const storage = makeStorage();
    const sandbox = loadSubtitleController(storage);
    const option = { id: 'sub-off', dataset: { id: 'off' }, classList: { toggle() {} } };
    const player = {
        container: { querySelectorAll: () => [option], querySelector: () => null },
        video: { textTracks: [] },
        subtitleMenu: { classList: { remove() {} } },
        utils: { isIOS: () => true },
        videoId: 42,
        jassubRenderer: null,
        lastSelectedTrackId: '7'
    };
    const controller = new sandbox.PlayerSubtitleController(player);
    controller.turnOffSubtitles();
    assert.equal(player.lastSelectedTrackId, 'off');
    assert.equal(storage.getItem('jmedia_last_track_42'), 'off');
});

test('selectSubtitle non-off delegates to loadSubtitles and stores the id', () => {
    const storage = makeStorage();
    const sandbox = loadSubtitleController(storage);
    const player = {
        container: { querySelectorAll: () => [] },
        subtitleMenu: { classList: { remove() {} } },
        videoId: 42,
        lastSelectedTrackId: null
    };
    const controller = new sandbox.PlayerSubtitleController(player);
    let loads = 0;
    controller.loadSubtitles = () => { loads++; };
    controller.selectSubtitle('7');
    assert.equal(loads, 1);
    assert.equal(player.lastSelectedTrackId, '7');
    assert.equal(storage.getItem('jmedia_last_track_42'), '7');
});

test('resolved stream origin marks exact even when equal and reloads changed subtitle surface', () => {
    const storage = makeStorage();
    const sandbox = loadStreamManager(storage);
    let loads = 0;
    const player = {
        streamStartOffset: 100,
        _streamOriginAuthoritative: false,
        lastSelectedTrackId: '5',
        subtitleController: { rebuildNeededForSeek: () => true },
        loadSubtitles: () => { loads++; }
    };
    const manager = new sandbox.PlayerStreamManager(player);
    manager._applyResolvedStreamOrigin(100);
    assert.equal(player._streamOriginAuthoritative, true);
    assert.equal(player.streamStartOffset, 100);
    assert.equal(loads, 1);
});

test('recreateLocalHlsSession rebuilds active subtitles for the new offset', () => {
    const storage = makeStorage();
    const sandbox = loadStreamManager(storage);
    const loads = [];
    const inits = [];
    const video = {
        paused: false,
        currentTime: 0,
        pause() {},
        removeAttribute() {},
        load() {},
        addEventListener() {}
    };
    const player = {
        _destroyed: false,
        container: {},
        video,
        videoId: 1,
        _swapGen: 0,
        _userPaused: false,
        state: { playing: true },
        streamStartOffset: 100,
        lastSelectedTrackId: '5',
        subtitleController: { rebuildNeededForSeek: () => true },
        loadSubtitles: (keepOpen) => { loads.push(keepOpen); },
        recovery: { reset() {} }
    };
    const manager = new sandbox.PlayerStreamManager(player);
    manager.initLocalHlsStream = (t) => { inits.push(t); };
    manager._teardownSource = () => {};
    manager._beginSwapGuard = () => {};
    manager._resetStreamBookkeeping = () => {};
    manager._confirmSeekPosition = () => {};
    manager.recreateLocalHlsSession(200);
    assert.equal(player.streamStartOffset, 200);
    assert.deepEqual(inits, [200]);
    assert.deepEqual(loads, [true]);
});
