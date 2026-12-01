(function(window) {
    'use strict';
    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    window.PlayerFullscreenManager = class {
        constructor(player) {
            this.player = player;
        }

        toggleCssFullscreen() {
            const p = this.player;
            const isCssFullscreen = p.container.classList.contains('is-css-fullscreen');

            if (isCssFullscreen) {
                p.container.classList.remove('is-css-fullscreen');
                document.body.style.overflow = '';
                p.isCssFullscreen = false;

                if (screen.orientation && screen.orientation.unlock) {
                    // unlock() returns void (only lock() returns a Promise), so
                    // chaining .catch() threw TypeError right here on every exit.
                    try { screen.orientation.unlock(); } catch (e) {
                        console.warn('[FullscreenManager] orientation unlock failed:', e);
                    }
                }

                dbg('[SimplePlayer] CSS fullscreen exited');
            } else {
                p.container.classList.add('is-css-fullscreen');
                document.body.style.overflow = 'hidden';
                p.isCssFullscreen = true;

                window.scrollTo(0, 0);

                if (screen.orientation && screen.orientation.lock) {
                    screen.orientation.lock('landscape').catch((e) => { console.warn('[FullscreenManager] orientation lock failed:', e); });
                }

                dbg('[SimplePlayer] CSS fullscreen entered');
            }

            this.updateFullscreenButtonState(p.isCssFullscreen);
        }

        /**
         * Idempotent teardown of the player's fullscreen state. Called from
         * destroy(): closing the player while it was in CSS fullscreen left
         * body.overflow='hidden', so the library behind it could not scroll.
         */
        teardown() {
            const p = this.player;
            if (p.container) {
                p.container.classList.remove('is-css-fullscreen');
                p.container.classList.remove('is-fullscreen');
            }
            p.isCssFullscreen = false;
            p.isIOSNativeFullscreen = false;
            document.body.style.overflow = '';
            if (screen.orientation && screen.orientation.unlock) {
                try { screen.orientation.unlock(); } catch (e) {
                    console.warn('[FullscreenManager] orientation unlock during teardown failed:', e);
                }
            }
        }

        updateFullscreenButtonState(isFullscreen) {            const p = this.player;
            const fsIcon = p.fullscreenBtn.querySelector('i');
            if (fsIcon) {
                fsIcon.className = isFullscreen ? 'pi pi-compress' : 'pi pi-expand';
            }

            p.container.classList.toggle('is-fullscreen', isFullscreen);

            if (p.controlsVisible) p.controlsManager.showControls();
        }

        requestFullscreen(e) {
            const p = this.player;
            e.stopPropagation();
            e.preventDefault();

            const isIOS = p.utils.isIOS();

            const isNativeFullscreen = !!(document.fullscreenElement || document.webkitFullscreenElement || p.isIOSNativeFullscreen);
            const isCssFullscreen = p.container.classList.contains('is-css-fullscreen');

            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] requestFullscreen: isIOS=' + isIOS + ' isNative=' + isNativeFullscreen + ' isCss=' + isCssFullscreen);

            if (isNativeFullscreen || isCssFullscreen) {
                if (isNativeFullscreen) {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Exiting native fullscreen');
                    if (document.exitFullscreen) {
                        document.exitFullscreen().catch((e) => { console.warn('[FullscreenManager] exitFullscreen failed:', e); });
                    } else if (document.webkitExitFullscreen) {
                        document.webkitExitFullscreen();
                    }
                }
                if (isCssFullscreen) {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Exiting CSS fullscreen');
                    this.toggleCssFullscreen();
                }
                return;
            }

            if (isIOS) {
                if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Taking iOS fullscreen path');
                p.video.preload = "auto";
                p._preFullscreenTime = p.video.currentTime;

                const doEnterFullscreen = () => {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] doEnterFullscreen: trying requestFullscreen');
                    let nativeFullscreenAttempted = false;

                    if (!p.video.hasAttribute('playsinline')) {
                        p.video.setAttribute('playsinline', 'true');
                        p.video.setAttribute('webkit-playsinline', 'true');
                    }

                    if (p.video.requestFullscreen) {
                        try {
                            p.video.requestFullscreen();
                            nativeFullscreenAttempted = true;
                            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] requestFullscreen succeeded');
                        } catch (err) {
                            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] requestFullscreen failed:', err.message);
                            dbg('[SimplePlayer] requestFullscreen failed:', err);
                        }
                    }

                    if (!nativeFullscreenAttempted && p.video.webkitEnterFullscreen) {
                        if (p.utils.isIOS()) console.debug('[iOS-DEBUG] trying webkitEnterFullscreen');
                        try {
                            p.video.webkitEnterFullscreen();
                            nativeFullscreenAttempted = true;
                            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] webkitEnterFullscreen succeeded');
                        } catch (err) {
                            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] webkitEnterFullscreen failed:', err.message);
                            dbg('[SimplePlayer] webkitEnterFullscreen failed:', err);
                        }
                    }

                    if (!nativeFullscreenAttempted) {
                        if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Using CSS fullscreen fallback for iOS');
                        dbg('[SimplePlayer] Using CSS fullscreen fallback for iOS');
                        this.toggleCssFullscreen();
                    }
                };

                const bufferedEnd = p.video.buffered.length > 0 ? p.video.buffered.end(p.video.buffered.length - 1) : 0;
                if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Buffer check: bufferedEnd=' + bufferedEnd + ' currentTime=' + p.video.currentTime + ' diff=' + (bufferedEnd - p.video.currentTime));
                if (bufferedEnd - p.video.currentTime < 30) {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Less than 30s buffered, waiting for buffer...');
                    if (p._fsBufferTimer) { clearInterval(p._fsBufferTimer); p._fsBufferTimer = null; }
                    if (p._fsBufferTimeout) { clearTimeout(p._fsBufferTimeout); p._fsBufferTimeout = null; }
                    p._fsBufferTimer = setInterval(() => {
                        try {
                            const end = p.video.buffered.length > 0 ? p.video.buffered.end(p.video.buffered.length - 1) : 0;
                            if (end - p.video.currentTime >= 30 || p.video.paused || p.video.ended) {
                                clearInterval(p._fsBufferTimer);
                                p._fsBufferTimer = null;
                                doEnterFullscreen();
                            }
                        } catch (err) {
                            if (p._fsBufferTimer) { clearInterval(p._fsBufferTimer); p._fsBufferTimer = null; }
                            doEnterFullscreen();
                        }
                    }, 200);
                    p._fsBufferTimeout = setTimeout(() => { if (p._fsBufferTimer) { clearInterval(p._fsBufferTimer); p._fsBufferTimer = null; } p._fsBufferTimeout = null; doEnterFullscreen(); }, 10000);
                } else {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Sufficient buffer, entering fullscreen immediately');
                    doEnterFullscreen();
                }
            } else {
                if (p.container.requestFullscreen) {
                    p.container.requestFullscreen().catch(err => {
                        dbg('[SimplePlayer] Fullscreen error, using CSS fallback:', err);
                        this.toggleCssFullscreen();
                    });
                } else if (p.container.webkitRequestFullscreen) {
                    p.container.webkitRequestFullscreen();
                } else {
                    this.toggleCssFullscreen();
                }
            }
        }

        onFullscreenChange() {
            const p = this.player;
            const isNativeFullscreen = !!(document.fullscreenElement || document.webkitFullscreenElement);

            if (!p.container.classList.contains('is-css-fullscreen')) {
                p.container.classList.toggle('is-fullscreen', isNativeFullscreen);
                this.updateFullscreenButtonState(isNativeFullscreen);
                dbg('[SimplePlayer] Native fullscreen changed:', isNativeFullscreen);
            } else {
                dbg('[SimplePlayer] Native fullscreen changed, but CSS fullscreen is active');
            }

            if (isNativeFullscreen && p._preFullscreenTime != null && p._preFullscreenTime > 0) {
                const restoreTime = p._preFullscreenTime;

                let restored = false;
                const doRestore = () => {
                    if (restored) return;
                    const ct = p.video.currentTime;
                    if (ct === 0 || Math.abs(ct - restoreTime) > 0.5) {
                        p.video.currentTime = restoreTime;
                        restored = true;
                    }
                };

                let canplayFired = false;
                let loadeddataFired = false;
                const onReady = () => {
                    if (!canplayFired || !loadeddataFired) return;
                    doRestore();
                };
                p.video.addEventListener('canplay', () => { canplayFired = true; onReady(); }, { once: true });
                p.video.addEventListener('loadeddata', () => { loadeddataFired = true; onReady(); }, { once: true });
                if (p._fsRestoreTimer) { clearTimeout(p._fsRestoreTimer); p._fsRestoreTimer = null; }
                p._fsRestoreTimer = setTimeout(() => {
                    if (!restored) doRestore();
                    p._preFullscreenTime = null;
                    p._fsRestoreTimer = null;
                }, 5000);
            }

            if (p.controlsVisible) p.controlsManager.showControls();
        }

        onIOSVideoFullscreenStart() {
            const p = this.player;
            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] onIOSVideoFullscreenStart fired');
            dbg('[SimplePlayer] iOS video fullscreen started (legacy event)');
            p.isIOSNativeFullscreen = true;
            p._wasPlayingBeforeFullscreen = !p.video.paused;
            p.container.classList.add('is-fullscreen');
            this.updateFullscreenButtonState(true);
            if (p.subtitleController) p.subtitleController.syncForNativeFullscreen();
        }

        onIOSVideoFullscreenEnd() {
            const p = this.player;
            if (p.utils.isIOS()) console.debug('[iOS-DEBUG] onIOSVideoFullscreenEnd fired, _wasPlayingBeforeFullscreen=' + p._wasPlayingBeforeFullscreen);
            dbg('[SimplePlayer] iOS video fullscreen ended');
            p.isIOSNativeFullscreen = false;
            p.container.classList.remove('is-fullscreen');
            this.updateFullscreenButtonState(false);
            if (p.subtitleController) p.subtitleController.restoreAfterFullscreen();

            // iOS natively pauses on fullscreen exit; resume if it was playing
            if (p._wasPlayingBeforeFullscreen) {
                if (p._userPaused) {
                    dbg('[SimplePlayer] Blocked fullscreen-exit auto-play — user pause active');
                } else {
                    if (p.utils.isIOS()) console.debug('[iOS-DEBUG] Resuming playback after fullscreen exit');
                    dbg('[SimplePlayer] Resuming playback after fullscreen exit');
                    setTimeout(function() {
                        if (p._userPaused) {
                            dbg('[SimplePlayer] Blocked deferred fullscreen-exit play — user pause active');
                            return;
                        }
                        p.video.play().catch(function(e) { console.error('[SimplePlayer] Fullscreen-exit play failed', e); });
                    }, 300);
                }
            }
            p._wasPlayingBeforeFullscreen = false;
        }
    };
})(window);
