/**
 * player-checks.mjs — headless checks for the video player's pure logic.
 *
 * These are the parts of js/player/* that can be exercised without a DOM or a
 * browser: the recovery decision table, the subtitle style rewriter, the ASS
 * colour conversion and the time formatter. Everything else in the player is
 * DOM/MediaSource bound and needs a real browser, but these four are the
 * functions that a silent regression would be hardest to notice in.
 *
 * Run: node player-checks.mjs   (exit code 1 on any failure)
 * Dev-only; the server itself has no Node dependency.
 */
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const here = dirname(fileURLToPath(import.meta.url));
const JS = join(here, '..', 'com.playdeca.JMedia', 'src', 'main', 'resources',
                'META-INF', 'resources', 'js');

function makeSandbox() {
    const store = new Map();
    const sandbox = {
        console,
        navigator: { userAgent: 'node', language: 'en', platform: 'node', maxTouchPoints: 0 },
        localStorage: {
            getItem: (k) => (store.has(k) ? store.get(k) : null),
            setItem: (k, v) => store.set(k, String(v)),
            removeItem: (k) => store.delete(k),
        },
        document: {},
        setTimeout, clearTimeout, setInterval, clearInterval,
        URL, URLSearchParams, Intl, Math, JSON, Date, performance: { now: () => Date.now() },
    };
    sandbox.window = sandbox;
    vm.createContext(sandbox);
    return sandbox;
}

function load(sandbox, rel) {
    const code = readFileSync(join(JS, rel), 'utf8');
    vm.runInContext(code, sandbox, { filename: rel });
}

let failures = 0;
function check(name, actual, expected) {
    const ok = JSON.stringify(actual) === JSON.stringify(expected);
    if (!ok) {
        failures++;
        console.error(`  FAIL ${name}\n       expected ${JSON.stringify(expected)}\n       actual   ${JSON.stringify(actual)}`);
    } else {
        console.log(`  ok   ${name}`);
    }
}

// ── PlayerRecovery.decide ────────────────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/RecoveryController.js');
    const decide = sandbox.PlayerRecovery.decide;
    const base = { maxAttempts: 2, escalated: false, canEscalate: true, serverTranscoded: false };
    console.log('PlayerRecovery.decide');

    check('copy stream error -> escalate', decide('error', { ...base, attempts: 0 }), 'escalate');
    check('transcoded error -> reconnect first', decide('error', { ...base, attempts: 0, serverTranscoded: true }), 'reconnect');
    check('error after one reconnect -> escalate', decide('error', { ...base, attempts: 1 }), 'escalate');
    check('stall -> reconnect', decide('stall', { ...base, attempts: 0 }), 'reconnect');
    check('stall after reconnect -> escalate', decide('stall', { ...base, attempts: 1 }), 'escalate');
    check('stall without escalation -> keep reconnecting', decide('stall', { ...base, attempts: 1, canEscalate: false }), 'reconnect');
    check('start timeout -> escalate', decide('start-timeout', { ...base, attempts: 0 }), 'escalate');
    check('start timeout without escalation -> fail', decide('start-timeout', { ...base, attempts: 0, canEscalate: false }), 'fail');
    check('hls gave up -> escalate', decide('hls', { ...base, attempts: 0 }), 'escalate');
    check('hls already escalated -> fail', decide('hls', { ...base, attempts: 0, escalated: true }), 'fail');
    check('no decoded frames on a copy -> escalate', decide('no-frames', { ...base, attempts: 0 }), 'escalate');
    check('no frames on a transcode -> reconnect first', decide('no-frames', { ...base, attempts: 0, serverTranscoded: true }), 'reconnect');
    check('no frames after reconnect -> escalate', decide('no-frames', { ...base, attempts: 1 }), 'escalate');
    check('no frames after escalation -> fail', decide('no-frames', { ...base, attempts: 1, escalated: true }), 'fail');
    check('no frames without escalation -> fail', decide('no-frames', { ...base, attempts: 0, canEscalate: false }), 'fail');
    check('budget exhausted -> fail', decide('stall', { ...base, attempts: 2 }), 'fail');
}

// ── PlayerRecovery first-frame check ────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/RecoveryController.js');

    function recoveryWith(video) {
        const player = {
            video,
            utils: { isIOS: () => false },
            externalUrl: null,
            _isLive: false,
        };
        const recovery = new sandbox.PlayerRecovery(player);
        recovery.state = 'playing';
        recovery._frameGen = 1;
        recovery._label = 'test';
        let failedAs = null;
        recovery.fail = (kind) => { failedAs = kind; };
        return { recovery, failed: () => failedAs };
    }

    const baseVideo = {
        paused: false,
        ended: false,
        seeking: false,
        readyState: 4,
        currentTime: 2,
        videoWidth: 0,
        addEventListener: () => {},
        removeEventListener: () => {},
    };

    console.log('PlayerRecovery first-frame check');
    {
        const { recovery, failed } = recoveryWith({
            ...baseVideo,
            getVideoPlaybackQuality: () => ({ totalVideoFrames: 0 }),
        });
        recovery._checkFirstFrame(1, true);
        check('advancing clock + zero frames -> no-frames', failed(), 'no-frames');
    }
    {
        const { recovery, failed } = recoveryWith({
            ...baseVideo,
            videoWidth: 1280,
            getVideoPlaybackQuality: () => ({ totalVideoFrames: 3 }),
        });
        recovery._checkFirstFrame(1, true);
        check('decoded frames -> no failure', failed(), null);
    }
    {
        const { recovery, failed } = recoveryWith({
            ...baseVideo,
            paused: true,
            videoWidth: 0,
            getVideoPlaybackQuality: () => ({ totalVideoFrames: 0 }),
        });
        recovery._checkFirstFrame(1, true);
        check('paused before first frame -> no failure', failed(), null);
    }
}

// ── PlayerRecovery pause/stall guard ─────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/RecoveryController.js');
    const player = {
        video: {
            paused: true, seeking: false,
            addEventListener: () => {}, removeEventListener: () => {},
        },
        utils: { isIOS: () => false },
        externalUrl: null, _isLive: false, _userPaused: true,
    };
    const recovery = new sandbox.PlayerRecovery(player);
    recovery.state = 'playing';
    let failedAs = null;
    recovery.fail = (kind) => { failedAs = kind; };
    recovery.onWaiting();
    console.log('PlayerRecovery pause guard');
    check('paused waiting does not enter buffering', recovery.state, 'playing');
    check('paused waiting does not fail', failedAs, null);
}

// ── PlayerRecovery HLS escalation ────────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/RecoveryController.js');

    function escalationRecovery(hlsSupported) {
        const calls = [];
        const player = {
            video: {
                src: '',
                paused: false,
                addEventListener: () => {},
                removeEventListener: () => {},
            },
            utils: { isIOS: () => false },
            externalUrl: null,
            _isLive: false,
            videoId: 77,
            needsTranscode: false,
            _canNativeHevc: true,
            _canNativeAv1: true,
            streamStartOffset: 5,
            initialResumeTime: 5,
            lastKnownGoodPosition: 3,
            _hasPlayedData: true,
            streamMgr: {
                disableClientCodecs: () => calls.push('disable'),
                initLocalHlsStream: (t) => calls.push('hls:' + t),
                fallbackToDirectStream: (a, b) => calls.push('progressive:' + a + ':' + b),
            },
        };
        sandbox.Hls = { isSupported: () => hlsSupported };
        const recovery = new sandbox.PlayerRecovery(player);
        recovery._startHlsEscalation(42);
        return { player, calls };
    }

    console.log('PlayerRecovery HLS escalation');
    {
        const { player, calls } = escalationRecovery(true);
        check('escalation disables client codecs', calls.includes('disable'), true);
        check('escalation starts HLS at the absolute position', calls.includes('hls:42'), true);
        check('escalation clears native HEVC', player._canNativeHevc, false);
        check('escalation marks the route as transcoded', player.needsTranscode, true);
    }
    {
        const { calls } = escalationRecovery(false);
        check('unsupported HLS -> progressive fallback', calls.includes('progressive:42:42'), true);
    }
}

// ── PlayerFailureReporter payload ────────────────────────────────────────────
{
    const sandbox = makeSandbox();
    let sent = null;
    sandbox.location = { href: 'http://test/video' };
    sandbox.fetch = (url, opts) => {
        sent = { url, opts };
        return Promise.resolve({ ok: true, json: () => Promise.resolve({ data: { id: 1 } }) });
    };
    sandbox.screen = { width: 1920, height: 1080, availWidth: 1920, availHeight: 1040, colorDepth: 24 };
    sandbox.devicePixelRatio = 1;
    sandbox.MediaSource = { isTypeSupported: () => true };
    sandbox.Hls = { isSupported: () => true, version: '1.6.0' };
    sandbox.PlayerStreamManager = {
        _decodeCaps: { hevcMain10Hw: false },
        hasNativeHevcSupport: () => false,
        hasNativeAv1Support: () => false,
        hasNativeAc3Support: () => false,
        hasNativeEac3Support: () => false
    };
    sandbox.__jmediaVideoDiagLog = [{ type: 'error', t: 2, readyState: 4 }];
    load(sandbox, 'player/PlayerFailureReporter.js');

    const video = {
        currentSrc: '/api/video/stream/7.mp4?start=10&trace=abc&profileId=2',
        src: 'http://test/api/video/stream/7.mp4?start=10&trace=abc&profileId=2',
        getAttribute: () => '/api/video/stream/7.mp4?start=10&trace=abc&profileId=2',
        paused: false, ended: false, seeking: false, readyState: 4, networkState: 2,
        currentTime: 12.5, duration: 3600, videoWidth: 1920, videoHeight: 1080,
        buffered: { length: 0 }, seekable: { length: 0 },
        error: { code: 4, message: 'MEDIA_ERR_SRC_NOT_SUPPORTED' },
        preload: 'auto', crossOrigin: 'anonymous',
        getVideoPlaybackQuality: () => ({ totalVideoFrames: 0, droppedVideoFrames: 0, corruptedVideoFrames: 0, creationTime: 1 })
    };
    const player = {
        video, videoId: 7, profileId: 2, videoType: 'episode',
        container: { dataset: { title: 'Archer', seriesTitle: 'Archer', seasonNumber: '1',
            episodeNumber: '2', videoCodec: 'hevc', audioCodec: 'aac', hlsEnabled: 'false', profileId: '2' } },
        needsTranscode: false, needsConversion: false, _canNativeHevc: true, _canNativeAv1: false,
        _preferredQuality: 0, currentAudioTrackIndex: null, streamStartOffset: 0,
        lastKnownGoodPosition: 12.5, _hasPlayedData: true, _isLive: false, _userPaused: false,
        _swapInProgress: false, _hlsInstance: null, _hlsNative: false, _hlsSessionPending: false,
        externalUrl: null, externalId: null, externalOriginalUrl: null,
        recovery: { snapshot: () => ({ state: 'recovering', attempts: 1, escalated: true, history: [] }) },
        _lastFailure: { kind: 'no-frames', action: 'escalate' }
    };
    const reporter = new sandbox.PlayerFailureReporter(player);
    reporter.report('no-frames', 'escalate', { attempts: 1, escalated: true, position: 12.5 });

    console.log('PlayerFailureReporter payload');
    check('posts to the authenticated failure endpoint', sent && sent.url, '/api/video/playback/failure?profileId=2');
    const body = sent ? JSON.parse(sent.opts.body) : {};
    check('carries kind/action', [body.kind, body.action], ['no-frames', 'escalate']);
    check('carries video/profile identity', [body.videoId, body.profileId], ['7', 2]);
    check('carries trace for server-log correlation', body.trace, 'abc');
    check('carries the media error', body.media.error.code, 4);
    check('does not leak an HLS session id', sent.opts.body.includes('hlsSessionId'), false);
    check('does not leak the profile query in the stream url', body.media.src.includes('profileId='), false);
}

// ── PlayerUtils.formatTime ───────────────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/Utils.js');
    const f = sandbox.PlayerUtils.formatTime;
    console.log('PlayerUtils.formatTime');
    check('0', f(0), '0:00');
    check('59.9 rounds down', f(59.9), '0:59');
    check('NaN', f(NaN), '0:00');
    check('Infinity', f(Infinity), '0:00');
    check('negative', f(-1), '0:00');
    check('1h', f(3600), '1:00:00');
    check('1h1m1s', f(3661), '1:01:01');
}

// ── Subtitle style rewriter ──────────────────────────────────────────────────
{
    const sandbox = makeSandbox();
    load(sandbox, 'player/SubtitleController.js');
    const controller = new sandbox.PlayerSubtitleController({});
    const styleLine = 'Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1';
    console.log('SubtitleController.applyStyleToAssContent');

    const out = controller.applyStyleToAssContent(styleLine, { font: "'Segoe UI', sans-serif", size: 26, color: '#ff0000' });
    check('font replaced', out.split(',')[1], 'segoe ui');
    check('size replaced', out.split(',')[2], '26');
    check('colour replaced (BGR)', out.split(',')[3], '&H000000FF');
    check('field count preserved', out.split(',').length, styleLine.split(',').length);

    // A comma in the size (corrupt stored style) must not shift every field.
    const corrupt = controller.applyStyleToAssContent(styleLine, { font: 'Arial', size: '20,X', color: '#ffffff' });
    check('comma in size does not shift fields', corrupt.split(',').length, styleLine.split(',').length);
    check('comma in size clamped', corrupt.split(',')[2], '20');

    // Invalid colour falls back to white instead of writing NaN into the style.
    check('invalid colour -> white', controller.applyStyleToAssContent(styleLine, { font: 'Arial', size: 20, color: '#nope' }).split(',')[3], '&H00FFFFFF');
    check('hexToAssColor(#fff) expands', controller.hexToAssColor('#fff'), '&H00FFFFFF');
    check('hexToAssColor(#0000ff)', controller.hexToAssColor('#0000ff'), '&H00FF0000');
}

console.log('');
if (failures) {
    console.error(`${failures} player check(s) failed`);
    process.exit(1);
}
console.log('all player checks passed');
