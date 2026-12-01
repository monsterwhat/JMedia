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
        URL, Math, JSON, Date, performance: { now: () => Date.now() },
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
    check('budget exhausted -> fail', decide('stall', { ...base, attempts: 2 }), 'fail');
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
