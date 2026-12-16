(function(window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};

    if (!('mediaSession' in navigator)) {
        console.log("[MediaSession.js] Media Session API not supported in this browser.");
        return;
    }

    console.log("[MediaSession.js] Media Session API supported.");

    JMedia.MediaSession = {};

    JMedia.MediaSession.updateMetadata = (songName, artist, artworkUrl) => {
        const metadata = {
            title: songName || 'Unknown Title',
            artist: artist || 'Unknown Artist',
            album: 'JMedia'
        };

        const getAbsoluteUrl = (url) => {
            if (!url) return null;
            if (url.startsWith('data:') || url.startsWith('http')) return url;
            return window.location.origin + (url.startsWith('/') ? '' : '/') + url;
        };

        const defaultLogo = getAbsoluteUrl('/logo.png');
        const finalArtwork = (artworkUrl && artworkUrl.trim() !== '' && artworkUrl !== 'logo.png')
            ? artworkUrl
            : defaultLogo;

        metadata.artwork = [
            {src: finalArtwork, sizes: '96x96', type: 'image/png'},
            {src: finalArtwork, sizes: '128x128', type: 'image/png'},
            {src: finalArtwork, sizes: '192x192', type: 'image/png'},
            {src: finalArtwork, sizes: '256x256', type: 'image/png'},
            {src: finalArtwork, sizes: '384x384', type: 'image/png'},
            {src: finalArtwork, sizes: '512x512', type: 'image/png'}
        ];

        try {
            navigator.mediaSession.metadata = new MediaMetadata(metadata);
            JMedia.MediaSession.updatePositionState(true);
        } catch (error) {
            console.warn('[MediaSession.js] Failed to set MediaMetadata:', error);
            try {
                navigator.mediaSession.metadata = new MediaMetadata({
                    title: songName || 'Unknown Title',
                    artist: artist || 'Unknown Artist',
                    album: 'JMedia'
                });
            } catch (fallbackError) {
                console.warn('[MediaSession.js] Fallback MediaMetadata also failed:', fallbackError);
            }
        }
    };

    JMedia.MediaSession.updatePlaybackState = (isPlaying) => {
        navigator.mediaSession.playbackState = isPlaying ? 'playing' : 'paused';
        JMedia.MediaSession.updatePositionState(true);
    };

    JMedia.MediaSession._lastPositionAt = 0;

    JMedia.MediaSession.updatePositionState = (force) => {
        const audioEl = JMedia.PlaybackApi.getAudioElement();
        if (!navigator.mediaSession.setPositionState || !audioEl) return;

        // timeupdate fires ~4x/s; the hub only needs about one update per
        // second (same throttle as the video session). Forced calls (metadata
        // change, play/pause) always go through.
        const now = Date.now();
        if (!force && now - JMedia.MediaSession._lastPositionAt < 1000) return;

        try {
            const duration = audioEl.duration;
            if (!isFinite(duration) || duration <= 0) return;
            const position = Math.min(duration, Math.max(0, audioEl.currentTime || 0));
            navigator.mediaSession.setPositionState({
                duration: duration,
                playbackRate: audioEl.playbackRate || 1,
                position: position
            });
            JMedia.MediaSession._lastPositionAt = now;
        } catch (error) {
            console.debug('[MediaSession] setPositionState skipped', error && error.message);
        }
    };

    const isIOSDevice = () => {
        return /iPhone|iPad|iPod|iPadOS/i.test(navigator.userAgent) ||
            (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1) ||
            /iPhone|iPad/i.test(navigator.platform || '');
    };

    const setMediaHandler = (action, handler) => {
        try {
            navigator.mediaSession.setActionHandler(action, handler);
        } catch (e) {
            console.warn('[MediaSession.js] Action not supported:', action, e && e.message);
        }
    };

    JMedia.MediaSession.setupHandlers = (apiPost, setPlaybackTime, audio) => {
        var _isVideoBlocked = function() {
            if (window.VideoModeCoordinator && window.VideoModeCoordinator.isVideoActive()) return true;
            if (window.videoPlaying) return true;
            return false;
        };
        const handlePlay = () => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked play — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'play' action.");
            // Explicit direction, never a toggle: the OS can park the element
            // (call, interruption, src cleared after video) while our state
            // still says "playing", and a toggle then paused instead of
            // resuming. PlaybackController.setPlaying() reconciles both.
            window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                detail: { action: 'play', profileId: window.globalActiveProfileId }
            }));
        };
        const handlePause = () => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked pause — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'pause' action.");
            window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                detail: { action: 'pause', profileId: window.globalActiveProfileId }
            }));
        };
        const handlePrevious = () => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked previoustrack — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'previoustrack' action.");
            window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                detail: { action: 'previous', profileId: window.globalActiveProfileId }
            }));
        };
        const handleNext = () => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked nexttrack — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'nexttrack' action.");
            window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                detail: { action: 'next', profileId: window.globalActiveProfileId }
            }));
        };
        /**
         * Seek through TimeController so the element, the shared state and the
         * server seek (which bumps positionVersion for other devices) move
         * together. requestAudioControl moved only the active element: the
         * server and every other device kept the old position, and the seek was
         * silently dropped during a crossfade.
         */
        const seekTo = (time) => {
            if (typeof time !== 'number' || !isFinite(time)) {
                console.warn('[MediaSession.js] Ignoring invalid seek target', time);
                return;
            }
            const el = JMedia.PlaybackApi.getAudioElement();
            const duration = el && isFinite(el.duration) && el.duration > 0 ? el.duration : null;
            // Never land exactly on the end: the server treats that as the song
            // ending and would advance on a scrub that stopped a pixel short.
            const target = duration !== null
                ? Math.max(0, Math.min(time, Math.max(0, duration - 0.25)))
                : Math.max(0, time);

            if (window.TimeController && typeof window.TimeController.handleSeek === 'function') {
                window.TimeController.handleSeek(target);
                return;
            }
            window.dispatchEvent(new CustomEvent('requestAudioControl', {
                detail: { action: 'setTime', value: target, source: 'mediaSession' }
            }));
        };
        const handleSeekTo = (details) => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked seekto — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'seekto' action to", details && details.seekTime);
            seekTo(details && details.seekTime);
        };
        const handleSeekBackward = (details) => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked seekbackward — video is active"); return; }
            const skipTime = (details && typeof details.seekOffset === 'number' && isFinite(details.seekOffset))
                ? details.seekOffset : 10;
            console.log("[MediaSession.js] Media Session: 'seekbackward' action by", skipTime, "seconds.");
            const audioEl = JMedia.PlaybackApi.getAudioElement();
            const now = audioEl && isFinite(audioEl.currentTime) ? audioEl.currentTime : 0;
            seekTo(now - skipTime);
        };
        const handleSeekForward = (details) => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked seekforward — video is active"); return; }
            const skipTime = (details && typeof details.seekOffset === 'number' && isFinite(details.seekOffset))
                ? details.seekOffset : 10;
            console.log("[MediaSession.js] Media Session: 'seekforward' action by", skipTime, "seconds.");
            const audioEl = JMedia.PlaybackApi.getAudioElement();
            const now = audioEl && isFinite(audioEl.currentTime) ? audioEl.currentTime : 0;
            seekTo(now + skipTime);
        };
        const handleStop = () => {
            if (_isVideoBlocked()) { console.log("[MediaSession.js] Blocked stop — video is active"); return; }
            console.log("[MediaSession.js] Media Session: 'stop' action.");
            window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                detail: { action: 'pause', profileId: window.globalActiveProfileId }
            }));
        };

        if (isIOSDevice()) {
            // iOS only shows previous/next when those handlers are present AND
            // the page is already "Now Playing". Registering at load is too early,
            // so register again on every playing event. Do NOT register
            // play/pause/stop here: native element handling is what keeps
            // background audio alive, and seekbackward/seekforward would make iOS
            // swap previous/next for ±10s buttons.
            const registerIOSTrackHandlers = () => {
                setMediaHandler('previoustrack', handlePrevious);
                setMediaHandler('nexttrack', handleNext);
                setMediaHandler('seekbackward', null);
                setMediaHandler('seekforward', null);
            };
            registerIOSTrackHandlers();
            if (!window.__jmediaIOSTrackHandlersHooked) {
                window.__jmediaIOSTrackHandlersHooked = true;
                // Media events do not bubble, but capture on the document does
                // see them from either audio deck. Ignore <video> so the video
                // player's own now-playing session is not overwritten.
                document.addEventListener('playing', (e) => {
                    if (e.target && e.target.tagName === 'AUDIO') {
                        registerIOSTrackHandlers();
                    }
                }, true);
            }
            console.log("[MediaSession.js] iOS previous/next handlers registered.");
            return;
        }

        setMediaHandler('play', handlePlay);
        setMediaHandler('pause', handlePause);
        setMediaHandler('previoustrack', handlePrevious);
        setMediaHandler('nexttrack', handleNext);
        setMediaHandler('seekto', handleSeekTo);
        setMediaHandler('seekbackward', handleSeekBackward);
        setMediaHandler('seekforward', handleSeekForward);
        setMediaHandler('stop', handleStop);

        console.log("[MediaSession.js] Media Session handlers initialized.");
    };

    // AudioEngine owns two <audio> decks and replaces an idle one every few
    // tracks (Firefox media-cache growth), so binding the element that happened
    // to exist at load froze the hub's scrubber as soon as playback moved to the
    // other deck - or never bound at all if the deck was not created yet.
    // timeupdate does not bubble, but the capture phase delivers it from any
    // deck; the active one is re-resolved on every event.
    document.addEventListener('timeupdate', (e) => {
        const target = e.target;
        if (!target || target.tagName !== 'AUDIO') return;
        if (target !== JMedia.PlaybackApi.getAudioElement()) return;
        JMedia.MediaSession.updatePositionState();
    }, true);

    window.updateMediaSessionMetadata = JMedia.MediaSession.updateMetadata;
    window.updateMediaSessionPlaybackState = JMedia.MediaSession.updatePlaybackState;
    window.updateMediaSessionPositionState = JMedia.MediaSession.updatePositionState;
    window.setupMediaSessionHandlers = JMedia.MediaSession.setupHandlers;

    // music-bundle-loader.js loads MusicBarInit.js BEFORE this file, so its
    // guarded setupMediaSessionHandlers() call can run while this function is
    // still undefined and no action handlers get registered (metadata still
    // updated, so the OS shows the song but media keys do nothing). Register
    // here as well; setActionHandler simply replaces an existing handler.
    // On iOS, setupHandlers registers prev/next and re-registers them on every
    // playing event (iOS ignores handlers set before the page is Now Playing).
    JMedia.MediaSession.setupHandlers(null, null, null);

})(window);
