(function (window) {
    'use strict';

    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    /** How long a new source may take to start before it counts as failed. */
    const START_DEADLINE_MS = 15000;
    /** Mid-playback buffering before a reconnect. */
    const STALL_DEADLINE_MS = 15000;
    /** Extra windows granted while data is still arriving (slow, not dead). */
    const MAX_EXTENSIONS = 3;
    /** Recovery actions per playback before giving up. */
    const MAX_ATTEMPTS = 2;
    /** Clean playback after which used attempts are given back. */
    const HEALTHY_MS = 30000;
    /** "Server is preparing your video" after this long without a frame. */
    const PREPARING_TOAST_MS = 10000;
    /**
     * A source that advances the clock but presents no decoded video frame is a
     * black player (the Windows Chromium HEVC false-positive case). Give the
     * decoder this long before escalating to a server transcode.
     */
    const FRAME_DEADLINE_MS = 12000;

    /**
     * One recovery state machine for the video player.
     *
     * Before this, six mechanisms each decided on their own when playback had
     * failed and what to do about it: a start-stall timer, a mid-playback stall
     * timer, per-route playback watchdogs, four `error` handlers, the HLS fatal
     * fallback and the iOS native-HLS watchdog. They shared one counter but not
     * one state, so they could fire on top of each other, double-count or retry
     * at different positions. Now they all report here and this decides.
     *
     * States: idle (no source) -> starting -> playing <-> buffering;
     * any -> recovering (an action is under way, then starting again) -> failed.
     *
     * Every code path that assigns a new source calls begin(); everything that
     * goes wrong calls fail(kind). Kinds:
     *   'start-timeout' - the source did not start in time
     *   'stall'         - playback stopped mid-way and no data is arriving
     *   'error'         - the element raised a media error
     *   'hls'           - hls.js gave up after its own in-place recovery
     *   'no-frames'     - the clock advances but no decoded video frame appears
     *
     * Actions use the player's existing reload paths: reconnect at the current
     * position on the same route (HLS rebuild, ?start= reload, or raw-file reload
     * plus a client seek), or escalate to a forced H.264 transcode
     * (StreamManager.fallbackToDirectStream). Nothing is retried while the
     * viewer has paused.
     */
    window.PlayerRecovery = class {
        constructor(player) {
            this.player = player;
            this.state = 'idle';
            this.attempts = 0;
            this.escalated = false;
            this._timer = null;
            this._toastTimer = null;
            this._healthySince = 0;
            this._label = '';
            this._destroyed = false;
            this._frameGen = 0;
            this._frameTimer = null;
            this._frameCallbackId = null;
            this._frameSeen = false;
            this._history = [];

            const v = player.video;
            this._onPlaying = () => this.onPlaying();
            this._onTime = () => this.onProgress();
            this._onWaiting = () => this.onWaiting();
            this._onError = () => this.onError();
            this._onPlay = () => this.onPlay();
            v.addEventListener('play', this._onPlay);
            v.addEventListener('playing', this._onPlaying);
            v.addEventListener('timeupdate', this._onTime);
            v.addEventListener('waiting', this._onWaiting);
            v.addEventListener('error', this._onError);
            // A hidden tab can advance the clock without presenting frames;
            // resume the first-frame check when it becomes visible again.
            this._onVisibility = () => {
                if (this._destroyed || typeof document === 'undefined') return;
                if (document.visibilityState === 'visible'
                        && !this.player.video.paused && !this._frameSeen) {
                    this._armFrameWatchdog();
                }
            };
            if (typeof document !== 'undefined' && document.addEventListener) {
                document.addEventListener('visibilitychange', this._onVisibility);
            }
        }

        // ── history / diagnostics ───────────────────────────────────────

        /** Bounded recovery timeline included in a failure report. */
        _record(event) {
            const entry = Object.assign({ at: Date.now() }, event || {});
            this._history.push(entry);
            while (this._history.length > 30) this._history.shift();
        }

        /** Immutable-ish state snapshot for PlayerFailureReporter. */
        snapshot() {
            return {
                state: this.state,
                attempts: this.attempts,
                escalated: this.escalated,
                label: this._label,
                frameSeen: this._frameSeen,
                history: this._history.slice()
            };
        }

        // ── inputs ─────────────────────────────────────────────────────

        /**
         * A new source was assigned and should start. Arms the start check.
         * @param {string} label   route, for logs ('direct', 'transcode', 'hls', ...)
         * @param {Object} [opts]  { deadlineMs }
         */
        begin(label, opts) {
            if (this._destroyed) return;
            this._clearTimers();
            this.state = 'starting';
            this._label = label || '';
            const deadline = (opts && opts.deadlineMs) || START_DEADLINE_MS;
            this._armWindow(deadline, () => this._checkStart());
            this._toastTimer = setTimeout(() => {
                this._toastTimer = null;
                if (this.state === 'starting' && !this.player._hasPlayedData && window.Toast) {
                    window.Toast.info('Server is preparing your video, please wait...');
                }
            }, PREPARING_TOAST_MS);
            this._armFrameWatchdog();
            this._record({
                event: 'begin',
                label: this._label,
                videoId: this.player.videoId != null ? String(this.player.videoId) : null,
                needsTranscode: this.player.needsTranscode === true
            });
            dbg('[Recovery] begin', label, 'attempts', this.attempts);
        }

        /** A user-initiated new stream (seek, track switch, new video): fresh budget. */
        reset() {
            this.attempts = 0;
            this.escalated = false;
            this._healthySince = 0;
        }

        /** Stop watching (the caller is tearing the source down itself). */
        cancel() {
            this._clearTimers();
            this._clearFrameWatchdog();
            if (this.state !== 'failed') this.state = 'idle';
        }

        /**
         * The viewer pressed play while nothing was being watched (a check that
         * was skipped during a pause, or a start that waited for a gesture).
         */
        onPlay() {
            if (this._destroyed) return;
            if (this.state !== 'idle') {
                // A viewer who paused during the first-frame window gets the check
                // re-armed when playback resumes.
                if (!this._frameSeen && !this._frameTimer) this._armFrameWatchdog();
                return;
            }
            if (!this.player.video.getAttribute('src') && !this.player._hlsInstance) return;
            this.begin(this._label || 'resume');
        }

        onPlaying() {
            if (this._destroyed) return;
            const was = this.state;
            this._clearTimers();
            this.state = 'playing';
            if (was !== 'playing') {
                this._record({ event: 'playing', t: this.player.video ? this.player.video.currentTime : null });
            }
            if (!this._healthySince) this._healthySince = Date.now();
            // `playing` means the clock runs, not that a frame was decoded. The
            // first-frame check started in begin() still owns the black-player
            // decision; re-arm it only when a pause skipped that window.
            if (!this._frameSeen && !this._frameTimer) this._armFrameWatchdog();
            if (typeof this.player._hideLoading === 'function') this.player._hideLoading();
        }

        onProgress() {
            const p = this.player;
            if (this._destroyed || p.video.paused || !(p.video.currentTime > 0)) return;
            if (this.state === 'buffering' || this.state === 'starting') {
                // Frames are flowing again without a `playing` event (some browsers).
                this.onPlaying();
            }
            if (this.attempts > 0 && this._healthySince && Date.now() - this._healthySince > HEALTHY_MS) {
                dbg('[Recovery] healthy for 30 s - attempts given back');
                this.attempts = 0;
                this._healthySince = Date.now();
            }
        }

        onWaiting() {
            if (this._destroyed || this.state !== 'playing') return;
            // A pause can emit `waiting` before the `pause` event. Do not start a
            // stall clock for a source the viewer just stopped.
            if (this.player._userPaused || this.player.video.paused) return;
            this.state = 'buffering';
            this._healthySince = 0;
            this._armWindow(STALL_DEADLINE_MS, () => {
                if (this.state !== 'buffering') return;
                const p = this.player;
                // The viewer may have paused during the stall window; that is not
                // a freeze and must not trigger the "Playback stalled" reload.
                if (p._userPaused || p.video.paused || p.video.seeking) {
                    this.state = 'idle';
                    return;
                }
                if (!p._hasPlayedData || !(p.lastKnownGoodPosition > 0)) return;
                this.fail('stall');
            });
        }

        onError() {
            const p = this.player;
            if (this._destroyed || p._destroyed) return;
            // hls.js owns the element while attached: it repairs decode/append
            // errors in place (recoverMediaError) and reports what it cannot fix
            // through its ERROR event, which calls fail('hls'). Reacting here too
            // would reload the stream underneath that repair.
            if (p._hlsInstance) return;
            // Teardown (removeAttribute('src') / src="") is not a playback failure.
            const src = p.video.getAttribute('src');
            if (!src) return;
            const err = p.video.error;
            console.error('[Recovery] media error on ' + (this._label || 'stream') + ':', err);
            this.fail('error');
        }

        // ── decision ───────────────────────────────────────────────────

        /** Something went wrong; decide what to do. */
        fail(kind) {
            const p = this.player;
            if (this._destroyed || p._destroyed || this.state === 'failed') return;
            this._clearTimers();
            this._clearFrameWatchdog();
            if (p._userPaused) {
                // The viewer paused: never reload under them. Watch again on play.
                dbg('[Recovery] ' + kind + ' while user-paused - not recovering');
                this.state = 'idle';
                return;
            }
            const action = window.PlayerRecovery.decide(kind, {
                attempts: this.attempts,
                maxAttempts: MAX_ATTEMPTS,
                escalated: this.escalated,
                canEscalate: !p.externalUrl && !p._isLive,
                serverTranscoded: !!p.needsTranscode && !p._canNativeHevc && !p._canNativeAv1
            });
            console.warn('[Recovery] ' + kind + ' on ' + (this._label || 'stream') + ' -> ' + action
                + (action === 'fail' ? '' : ' (attempt ' + (this.attempts + 1) + '/' + MAX_ATTEMPTS + ')'));
            const pos = typeof p._currentAbsolutePosition === 'function' ? p._currentAbsolutePosition() : 0;
            const failure = {
                kind: kind,
                action: action,
                attempts: this.attempts,
                attemptNumber: this.attempts + 1,
                escalated: this.escalated || action === 'escalate',
                label: this._label,
                position: pos,
                at: Date.now()
            };
            this._record({ event: 'fail', kind: kind, action: action, attempts: failure.attempts,
                escalated: failure.escalated, label: failure.label, position: pos });
            p._lastFailure = failure;
            // Report every recovery decision, including a reconnect. A decode
            // error that a reconnect repairs still needs its browser-side dump.
            this._reportFailure(failure);
            if (action === 'fail') {
                this.state = 'failed';
                // A quality the viewer just picked that never played must not become
                // the saved preference for the next open.
                if (p._qualitySwitchPending != null && typeof p._revertQualityPreference === 'function') {
                    p._revertQualityPreference();
                    if (window.Toast) window.Toast.warning('That quality could not play; reverted to the previous one');
                }
                // Only now is the channel really dead: the server hides a "dead"
                // channel from Xtream/guide lists, and a transient error that we
                // just repaired must not take it out of the guide for hours.
                if (p._isLive && typeof p._reportLiveStatus === 'function') {
                    p._reportLiveStatus('dead');
                }
                if (typeof p._showLoading === 'function') {
                    p._showLoading(p.externalUrl ? 'Playback error' : 'Playback failed - please reload');
                }
                return;
            }
            this.attempts++;
            this.state = 'recovering';
            if (action === 'reconnect') {
                if (window.Toast) window.Toast.warning('Playback stalled - reconnecting...');
                this._reconnect(pos);
            } else {
                this.escalated = true;
                if (window.Toast) window.Toast.warning('Playback problem - switching to a compatible stream...');
                this._escalate(pos);
            }
        }

        /**
         * Pure decision table (testable).
         * @returns {'reconnect'|'escalate'|'fail'}
         */
        static decide(kind, s) {
            if (s.attempts >= s.maxAttempts) return 'fail';
            // A source that never started, HLS that gave up after its own
            // in-place recovery, or a clock that advances with no decoded frame
            // is a compatibility problem: retrying the same route only repeats it.
            if (kind === 'start-timeout' || kind === 'hls' || kind === 'no-frames') {
                if (!s.canEscalate) return 'fail';
                // A server transcode that yields no frames gets one reconnect
                // before the H.264 escalation: the writer may simply have failed.
                if (kind === 'no-frames' && s.serverTranscoded && s.attempts === 0) {
                    return 'reconnect';
                }
                return s.escalated ? 'fail' : 'escalate';
            }
            // An error on a copied/remuxed stream usually means this browser cannot
            // decode it; a server transcode is retried once at the same place first.
            if (kind === 'error' && !s.serverTranscoded && !s.escalated) {
                return s.canEscalate ? 'escalate' : 'reconnect';
            }
            // 'stall', or an error on a transcoded stream: reconnect first, then escalate.
            if (s.attempts === 0 || s.escalated || !s.canEscalate) return 'reconnect';
            return 'escalate';
        }

        /** Send one diagnostic dump to the server; must never break recovery. */
        _reportFailure(failure) {
            const p = this.player;
            if (!p || !p.failureReporter || typeof p.failureReporter.report !== 'function') return;
            try {
                p.failureReporter.report(failure.kind, failure.action, failure);
            } catch (e) {
                console.error('[Recovery] Could not hand the failure to the reporter:', e);
            }
        }

        // ── actions ────────────────────────────────────────────────────

        /** Same route, current position. */
        _reconnect(pos) {
            const p = this.player;
            const sm = p.streamMgr;
            if (this.escalated) {
                // Already on the forced transcode: reload that, not the route that failed.
                p._fallbackInProgress = false;
                sm.fallbackToDirectStream(pos, pos);
                return;
            }
            if (p._hlsSessionId || p._hlsSessionPending) {
                sm.recreateLocalHlsSession(pos);
                this.begin('reconnect-hls');
                return;
            }
            if (p._hlsInstance && p.externalUrl) {
                // External/live HLS: let hls.js reload from the playlist.
                try { p._hlsInstance.startLoad(); } catch (e) { dbg('[Recovery] external hls startLoad failed (destroyed):', e); }
                this.begin('reconnect-external');
                return;
            }
            if (sm.isRawDirect && sm.isRawDirect()) {
                // The raw file ignores ?start=: reload it and seek on loadedmetadata.
                p.streamStartOffset = 0;
                p.initialResumeTime = pos;
                p.video.src = p.video.getAttribute('src');
            } else {
                p.streamStartOffset = pos;
                p.initialResumeTime = 0;
                p.video.src = sm.buildStreamUrl(pos > 0 ? pos : null);
            }
            p.lastKnownGoodPosition = 0;
            p._hasPlayedData = false;
            p.video.load();
            p.video.play().catch((e) => dbg('[Recovery] play after reconnect blocked', e));
            this.begin('reconnect');
        }

        /** Forced H.264 transcode at the current position. */
        _escalate(pos) {
            const p = this.player;
            p._fallbackInProgress = false;
            // Chromium cannot start the server's growing fragmented MP4 through a
            // plain <video src>, so every Chromium escalation must use a fresh
            // forced-transcode HLS session - including after a failed/expired HLS
            // session. initLocalHlsStream replaces the old server session and
            // _startHlsEscalation tears down the old hls.js instance first.
            // Firefox keeps the progressive route; it demuxes the same output
            // correctly.
            const isFirefox = /Firefox\//i.test(navigator.userAgent || '');
            const canUseHls = !isFirefox
                && !p.externalUrl && !p._isLive
                && p.streamMgr && typeof p.streamMgr.initLocalHlsStream === 'function';
            if (canUseHls) {
                this._startHlsEscalation(pos);
                return;
            }
            p.streamMgr.fallbackToDirectStream(pos, pos);
            // fallbackToDirectStream assigns the source and calls begin('fallback').
        }

        /** Start the forced transcode on the HLS route, loading hls.js first. */
        _startHlsEscalation(pos) {
            const p = this.player;
            const escalationVideoId = p.videoId;
            const start = Number.isFinite(pos) && pos > 0 ? pos : 0;
            const startHls = () => {
                if (this._destroyed || p._destroyed || p.videoId !== escalationVideoId) return;
                if (typeof Hls === 'undefined' || !Hls.isSupported()) {
                    p.streamMgr.fallbackToDirectStream(start, start);
                    return;
                }
                // Detach the old hls.js instance before creating the new session so
                // its pending requests to the replaced session cannot race the
                // escalation with a second rebuild.
                if (p._hlsInstance) {
                    try { p._hlsInstance.destroy(); } catch (e) {
                        console.warn('[Recovery] old hls.destroy() during escalation failed:', e);
                    }
                    p._hlsInstance = null;
                }
                p.streamMgr.disableClientCodecs();
                p.needsTranscode = true;
                p._canNativeHevc = false;
                p._canNativeAv1 = false;
                p.streamStartOffset = start;
                p.initialResumeTime = 0;
                p.lastKnownGoodPosition = 0;
                p._hasPlayedData = false;
                p.streamMgr.initLocalHlsStream(start);
            };
            if (typeof Hls !== 'undefined' && Hls.isSupported()) {
                startHls();
                return;
            }
            if (typeof window.ensureHlsLoaded === 'function') {
                window.ensureHlsLoaded().then(startHls).catch((e) => {
                    console.error('[Recovery] hls.js unavailable for the escalation; using the progressive route', e);
                    if (!this._destroyed && !p._destroyed && p.videoId === escalationVideoId) {
                        p.streamMgr.fallbackToDirectStream(start, start);
                    }
                });
                return;
            }
            p.streamMgr.fallbackToDirectStream(start, start);
        }

        // ── timers ─────────────────────────────────────────────────────

        /** One window; extended (up to MAX_EXTENSIONS) while buffered data grows. */
        _armWindow(ms, onExpire) {
            const v = this.player.video;
            let extensions = 0;
            const bufferedEnd = () => {
                try {
                    const b = v.buffered;
                    return b && b.length ? b.end(b.length - 1) : 0;
                } catch (e) {
                    return 0;
                }
            };
            const arm = (bufferedAtStart) => {
                this._timer = setTimeout(() => {
                    this._timer = null;
                    if (this._destroyed) return;
                    const now = bufferedEnd();
                    if (now > bufferedAtStart + 0.05 && extensions < MAX_EXTENSIONS) {
                        extensions++;
                        dbg('[Recovery] data still arriving (' + now.toFixed(1) + 's) - waiting another window');
                        arm(now);
                        return;
                    }
                    onExpire();
                }, ms);
            };
            arm(bufferedEnd());
        }

        _checkStart() {
            const p = this.player;
            const v = p.video;
            if (this.state !== 'starting') return;
            if (!v.paused && v.readyState >= 2 && v.currentTime > 0.1) {
                this.onPlaying();
                return;
            }
            if (v.readyState >= 2) {
                // Decoded fine but paused: usually autoplay blocked. Reloading would
                // abort a healthy stream; wait for the viewer to press play.
                dbg('[Recovery] ready but paused - waiting for play');
                this.state = 'idle';
                if (typeof p._hideLoading === 'function') p._hideLoading();
                return;
            }
            this.fail('start-timeout');
        }

        /**
         * Arms a one-shot check that the source presents a decoded video frame.
         * `playing` and an advancing currentTime are not proof of video: a
         * copy the GPU cannot decode (the Windows Chromium HEVC false positive)
         * keeps audio and the clock running over a black picture and raises no
         * media error. requestVideoFrameCallback is the authoritative signal;
         * frame counters cover engines that expose them without the callback.
         */
        _armFrameWatchdog() {
            this._clearFrameWatchdog();
            const p = this.player;
            const v = p && p.video;
            if (!v) return;
            // Live/external sources have their own loaders and may be audio-only.
            // iOS has its own native-HLS first-frame watchdog and no usable MSE.
            if (p.externalUrl || p._isLive) return;
            if (p.utils && typeof p.utils.isIOS === 'function' && p.utils.isIOS()) return;
            const gen = ++this._frameGen;
            this._frameSeen = false;
            // A callback can fire for the frame still displayed from the previous
            // source; only accept one from the source this watchdog owns.
            const srcAtArm = v.src;
            const hasRvfc = typeof v.requestVideoFrameCallback === 'function';
            if (hasRvfc) {
                this._frameCallbackId = v.requestVideoFrameCallback(() => {
                    this._frameCallbackId = null;
                    if (this._destroyed || gen !== this._frameGen) return;
                    if (srcAtArm && v.src !== srcAtArm) return;
                    this._frameSeen = true;
                    this._clearFrameTimer();
                });
            }
            this._frameTimer = setTimeout(() => {
                this._frameTimer = null;
                this._checkFirstFrame(gen, hasRvfc);
            }, FRAME_DEADLINE_MS);
        }

        /** Decide whether the source has actually decoded video by the deadline. */
        _checkFirstFrame(gen, hasRvfc) {
            if (this._destroyed || gen !== this._frameGen || this._frameSeen) return;
            if (this.state === 'failed' || this.state === 'idle') return;
            // Hidden tabs may throttle rendering and never present a frame.
            if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
            const p = this.player;
            const v = p && p.video;
            if (!v || v.paused || v.ended) return;
            // A seek or an unfinished buffer is not a decoder verdict yet; check
            // again once the element has data instead of losing the watchdog.
            if (v.seeking || v.readyState < 2) { this._retryFrameCheck(gen, hasRvfc); return; }
            // Audio-only progress does not count; wait for a real position.
            if (!(v.currentTime > 1)) { this._retryFrameCheck(gen, hasRvfc); return; }
            let frames = null;
            try {
                if (typeof v.getVideoPlaybackQuality === 'function') {
                    const q = v.getVideoPlaybackQuality();
                    frames = q ? q.totalVideoFrames : null;
                }
            } catch (e) {
                console.warn('[Recovery] Could not read the video frame counter:', e);
            }
            if (frames !== null && frames !== undefined && frames > 0) {
                this._frameSeen = true;
                return;
            }
            // Without rVFC or a frame counter, videoWidth is the only signal a
            // browser gives us. Do not guess when it reports a decoded size.
            if (!hasRvfc && (frames === null || frames === undefined) && v.videoWidth > 0) {
                this._frameSeen = true;
                return;
            }
            console.warn('[Recovery] ' + (this._label || 'stream') +
                ' advanced to ' + v.currentTime.toFixed(1) + 's without a decoded video frame' +
                ' (vw=' + v.videoWidth + ', frames=' + frames + ')');
            this.fail('no-frames');
        }

        _retryFrameCheck(gen, hasRvfc) {
            if (this._destroyed || gen !== this._frameGen || this._frameSeen) return;
            this._clearFrameTimer();
            this._frameTimer = setTimeout(() => {
                this._frameTimer = null;
                this._checkFirstFrame(gen, hasRvfc);
            }, 3000);
        }

        _clearFrameTimer() {
            if (this._frameTimer) { clearTimeout(this._frameTimer); this._frameTimer = null; }
        }

        _clearFrameWatchdog() {
            this._clearFrameTimer();
            const v = this.player && this.player.video;
            if (this._frameCallbackId != null && v && typeof v.cancelVideoFrameCallback === 'function') {
                try { v.cancelVideoFrameCallback(this._frameCallbackId); } catch (e) {
                    console.warn('[Recovery] cancelVideoFrameCallback failed (source already detached):', e);
                }
            }
            this._frameCallbackId = null;
            this._frameGen++;
        }

        _clearTimers() {
            if (this._timer) { clearTimeout(this._timer); this._timer = null; }
            if (this._toastTimer) { clearTimeout(this._toastTimer); this._toastTimer = null; }
        }

        destroy() {
            this._destroyed = true;
            this._clearTimers();
            this._clearFrameWatchdog();
            if (typeof document !== 'undefined' && document.removeEventListener && this._onVisibility) {
                document.removeEventListener('visibilitychange', this._onVisibility);
            }
            const v = this.player && this.player.video;
            if (v) {
                v.removeEventListener('play', this._onPlay);
                v.removeEventListener('playing', this._onPlaying);
                v.removeEventListener('timeupdate', this._onTime);
                v.removeEventListener('waiting', this._onWaiting);
                v.removeEventListener('error', this._onError);
            }
        }
    };
})(window);
