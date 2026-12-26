import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..', '..', '..');
const sidebarsSource = fs.readFileSync(
    path.join(repoRoot, 'crates/jmedia-server/assets/META-INF-resources/js/cinema/sidebars.js'),
    'utf8'
);

function loadSidebarHelpers() {
    const sandbox = {
        console,
        setInterval,
        clearInterval,
        setTimeout,
        clearTimeout,
        document: {
            addEventListener() {},
            getElementById() { return null; },
            querySelectorAll() { return []; },
            querySelector() { return null; }
        },
        _trackedAddEventListener() {},
        _episodesCache: new Map(),
        escapeHtml(value) {
            return String(value == null ? '' : value);
        }
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox);
    vm.runInContext(sidebarsSource, sandbox, { filename: 'sidebars.js' });
    return sandbox;
}

test('episode progress percent handles watched, ratio, percent, and clamping', () => {
    const { episodeProgressPercent } = loadSidebarHelpers();
    assert.equal(episodeProgressPercent({ watched: true, watchProgressPercent: 10 }), 100);
    assert.equal(episodeProgressPercent({ watched: false, watchProgressPercent: 42 }), 42);
    assert.equal(episodeProgressPercent({ watched: false, watchProgress: 0.255 }), 26);
    assert.equal(episodeProgressPercent({ watched: false, watchProgressPercent: 180 }), 100);
    assert.equal(episodeProgressPercent({ watched: false, watchProgressPercent: -4 }), 0);
    assert.equal(episodeProgressPercent(null), 0);
});

test('episode progress bar renders partial and watched states and hides empty progress', () => {
    const { renderEpisodeProgressBar } = loadSidebarHelpers();
    const partial = renderEpisodeProgressBar({ id: 7, watchProgressPercent: 42 });
    assert.match(partial, /data-progress-video-id="7"/);
    assert.match(partial, /partial/);
    assert.match(partial, /width:42%/);
    assert.match(partial, /aria-valuenow="42"/);

    const watched = renderEpisodeProgressBar({ id: 8, watched: true, watchProgressPercent: 20 });
    assert.match(watched, /watched/);
    assert.match(watched, /width:100%/);
    assert.match(watched, /aria-label="Watched"/);

    const empty = renderEpisodeProgressBar({ id: 9, watchProgressPercent: 0 });
    assert.match(empty, /is-empty/);
    assert.doesNotMatch(empty, /watched|partial/);
});
