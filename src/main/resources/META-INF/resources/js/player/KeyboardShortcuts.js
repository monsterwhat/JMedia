(function(window) {
    'use strict';
    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    window.PlayerKeyboardShortcuts = class {
        constructor(player) {
            this.player = player;
        }

        handleKeydown(e) {
            const p = this.player;
            // The listener is on window: after a teardown (or while another view is
            // on screen) the player must not keep consuming Space/arrow keys.
            if (!p || (typeof p._isAlive === 'function' && !p._isAlive())) return;
            const el = document.activeElement;
            if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT'
                    || el.isContentEditable)) return;
            // Leave browser and OS shortcuts alone: Ctrl+F (find) toggled fullscreen,
            // Ctrl+L / Alt+Arrow (address bar, back/forward) seeked, Ctrl+K/M played
            // and muted. Only Ctrl+Alt+D (debug dialog) uses modifiers here.
            const debugCombo = e.code === 'KeyD' && e.ctrlKey && e.altKey;
            if ((e.ctrlKey || e.metaKey || e.altKey) && !debugCombo) return;
            switch(e.code) {
                case 'Space':
                case 'KeyK': e.preventDefault(); p.bigPlay.click(); break;
                case 'ArrowLeft': case 'KeyJ':
                    {
                        const currentDisplayTime = p.video.currentTime + (p.streamStartOffset || 0);
                        if (!Number.isFinite(currentDisplayTime)) break;
                        const newTime = Math.max(0, currentDisplayTime - 10);
                        // One seek path for every route (raw file, remux/transcode, HLS).
                        p.streamMgr.performServerSeek(newTime);
                        p.controlsManager.showControls();
                    }
                    break;
                case 'ArrowRight': case 'KeyL':
                    {
                        // totalDuration can be 0/NaN before metadata; Math.min with
                        // NaN produced a NaN seek target.
                        const limit = (Number.isFinite(p.totalDuration) && p.totalDuration > 0)
                            ? p.totalDuration
                            : p.video.duration;
                        const currentDisplayTime = p.video.currentTime + (p.streamStartOffset || 0);
                        if (!Number.isFinite(currentDisplayTime)) break;
                        const target = currentDisplayTime + 10;
                        const newTime = Number.isFinite(limit) ? Math.min(limit, target) : target;
                        p.streamMgr.performServerSeek(newTime);
                        p.controlsManager.showControls();
                    }
                    break;
                case 'KeyF': p.fullscreenBtn.click(); break;
                case 'KeyM': p.muteBtn.click(); break;
                case 'KeyD':
                    if (e.ctrlKey && e.altKey) {
                        e.preventDefault();
                        dbg('[SimplePlayer] Ctrl+Alt+D pressed, toggling debug dialog');
                        p.controlsManager.toggleDebugDialog();
                    }
                    break;
                case 'Escape':
                    // Only this player's own debug dialog consumed Escape; the old
                    // version preventDefault()'d every Escape press page-wide.
                    if (p.debugDialog && p.debugDialog.style.display !== 'none') {
                        e.preventDefault();
                        p.controlsManager.closeDebugDialog();
                    }
                    break;
            }
        }
    };
})(window);
