(function(window) {
    'use strict';
    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    window.PlayerNavigationManager = class {
        constructor(player) {
            this.player = player;
        }

        // window.videoSPA is created globally on every page (it is loaded by
        // index.html/music-dock.html), even when the cinema /video view is active.
        // Only the classic /video-classic view renders into #spa-content, so use
        // that DOM contract rather than the mere existence of the global.
        _isClassicVideoSpa() {
            return !!(window.videoSPA && document.getElementById('spa-content'));
        }

        goBack() {
            if (this._isClassicVideoSpa()) {
                window.videoSPA.goBack();
            } else if (typeof window.closePlayerModal === 'function') {
                window.closePlayerModal('view');
            } else {
                window.history.back();
            }
        }

        goToDetails() {
            const p = this.player;
            if (this._isClassicVideoSpa()) {
                window.videoSPA.switchSection('details', { videoId: p.videoId });
                return;
            }
            if (typeof window.closePlayerModal === 'function' && typeof window.openDetails === 'function') {
                window.closePlayerModal();
                window.openDetails(p.videoId);
            }
        }

        _navigateToVideo(videoId) {
            dbg('[NavigationManager] Navigating to video:', videoId);
            if (this._isClassicVideoSpa()) {
                window.videoSPA.playVideo(videoId);
                return;
            }
            // Cinema /video UI: switch through its modal helpers so the new
            // playback fragment replaces the current player and the UI follows.
            if (typeof window.switchPlayerVideo === 'function') {
                window.switchPlayerVideo(videoId);
                return;
            }
            if (typeof window.openPlayerModal === 'function') {
                window.openPlayerModal(videoId);
                return;
            }

            // Self-contained navigation: destroy the current player, command the
            // server to switch to the target video (same-id guard avoids the
            // selectVideo toggle), then reload via the autoplay param. On the
            // cinema page handleAutoplay opens the modal for the target; its
            // same-id guard then skips the redundant play command.
            // window.destroyCurrentPlayer is not a global; only currentPlayerInstance.
            if (window.currentPlayerInstance) {
                try {
                    window.currentPlayerInstance.destroy();
                } catch (e) {
                    console.warn('[NavigationManager] Failed to destroy current player:', e);
                }
                window.currentPlayerInstance = null;
            }

            (async () => {
                try {
                    const cur = await fetch('/api/video/playback/current').then(r => r.json());
                    if (!cur.video || cur.video.id !== videoId) {
                        await fetch('/api/video/playback/play/' + videoId, { method: 'POST' });
                    }
                } catch (err) {
                    console.warn('[NavigationManager] Failed to command playback switch:', err);
                }
                window.location.href = `/video?autoplay=${videoId}`;
            })();
        }

        async playNextEpisode() {
            const p = this.player;
            if (p._isAlive && !p._isAlive()) return;
            const navVideoId = p.videoId;
            const isFullscreen = document.fullscreenElement || document.webkitFullscreenElement ||
                                p.container.classList.contains('is-css-fullscreen') || p.isIOSNativeFullscreen;
            if (isFullscreen) {
                sessionStorage.setItem('jmedia_restore_fullscreen', 'true');
            }
            if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off') {
                sessionStorage.setItem('jmedia_global_subtitle_track', p.lastSelectedTrackId);
            } else {
                sessionStorage.setItem('jmedia_global_subtitle_track', 'off');
            }
            try {
                const res = await fetch(`/api/video/playback/next/${p.videoId}`);
                if (!res.ok) {
                    console.error('Failed to load next episode:', res.status);
                    if (window.Toast) window.Toast.error('Could not load next episode');
                    return;
                }
                const data = await res.json();
                // The viewer may have switched episodes while this was in flight;
                // auto-advancing them away now would fight their choice.
                if (p._destroyed || p.videoId !== navVideoId) return;
                if (data.nextVideoId) {
                    this._navigateToVideo(data.nextVideoId);
                } else if (window.Toast) {
                    window.Toast.info('No next episode');
                }
            } catch (e) {
                console.error('Failed to load next episode', e);
                if (window.Toast) window.Toast.error('Could not load next episode');
            }
        }

        async playPreviousEpisode() {
            const p = this.player;
            if (p._isAlive && !p._isAlive()) return;
            const navVideoId = p.videoId;
            const isFullscreen = document.fullscreenElement || document.webkitFullscreenElement ||
                                p.container.classList.contains('is-css-fullscreen') || p.isIOSNativeFullscreen;
            if (isFullscreen) {
                sessionStorage.setItem('jmedia_restore_fullscreen', 'true');
            }
            if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off') {
                sessionStorage.setItem('jmedia_global_subtitle_track', p.lastSelectedTrackId);
            } else {
                sessionStorage.setItem('jmedia_global_subtitle_track', 'off');
            }
            try {
                const res = await fetch(`/api/video/playback/previous/${p.videoId}`);
                if (!res.ok) {
                    console.error('Failed to load previous episode:', res.status);
                    if (window.Toast) window.Toast.error('Could not load previous episode');
                    return;
                }
                const data = await res.json();
                if (p._destroyed || p.videoId !== navVideoId) return;
                if (data.previousVideoId) {
                    this._navigateToVideo(data.previousVideoId);
                } else if (window.Toast) {
                    window.Toast.info('No previous episode');
                }
            } catch (e) {
                console.error('Failed to load previous episode', e);
                if (window.Toast) window.Toast.error('Could not load previous episode');
            }
        }
    };
})(window);
