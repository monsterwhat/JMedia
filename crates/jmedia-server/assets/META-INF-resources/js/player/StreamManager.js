(function(window) {
    'use strict';

    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    /** Set when a direct HEVC/AV1 stream failed in this browser: stop advertising it for a while. */
    const HEVC_FAILED_KEY = 'jmedia_hevc_direct_failed_at';
    const AV1_FAILED_KEY = 'jmedia_av1_direct_failed_at';
    const CODEC_FAILED_TTL_MS = 30 * 24 * 60 * 60 * 1000;
    /** Repeated seek requests inside this window collapse into one (key auto-repeat). */
    const SEEK_COALESCE_MS = 250;
    /** A raw-file mode probe must settle within this window; a deferred seek waits for it. */
    const RAW_PROBE_TIMEOUT_MS = 5000;
    /** Touch active local HLS sessions well before the server idle reaper runs. */
    const HLS_KEEPALIVE_MS = 25 * 1000;
    /** Consecutive expired-session rebuilds allowed before falling back to Recovery. */
    const HLS_SESSION_EXPIRED_MAX_RETRIES = 2;

    /** HTTP status carried by an hls.js ERROR payload, or 0 when unavailable. */
    function hlsErrorStatus(data) {
        if (!data) return 0;
        const candidates = [
            data.response && data.response.code,
            data.response && data.response.status,
            data.networkDetails && data.networkDetails.status,
            data.context && data.context.response && data.context.response.code,
            data.context && data.context.response && data.context.response.status
        ];
        for (let i = 0; i < candidates.length; i++) {
            const n = Number(candidates[i]);
            if (Number.isFinite(n) && n > 0) return n;
        }
        return 0;
    }

    window.PlayerStreamManager = class {
        constructor(player) {
            this.player = player;
        }

        /* Fresh per-request query param so Firefox's session media cache can't
         * resume a stale transcode (immutable Cache-Control + deterministic ETag
         * make completed segments resumable) — a fresh trace= forces a real
         * fetch of the server's current stream. */
        _traceId() {
            return `${Date.now()}_${Math.random().toString(36).slice(2,8)}`;
        }

        /**
         * Build a `/api/video/stream/{videoId}.mp4` URL with the full query set:
         * optional server-side ?start= (transcode resume/seek), the currently
         * selected audio track (preserved across every reload path), preferred
         * quality, and a fresh trace= cache-buster. Params are collected into an
         * array so the `?`/`&` separator is always correct regardless of which
         * params are present (fixes the direct-file branch that previously
         * produced `...mp4&trace=` when quality was unset).
         *
         * @param {number|null} start  absolute position for a server-side seek,
         *                             or null/0 when the URL must not carry ?start=
         *                             (direct files use client-side seek instead)
         * @param {Object} [opts]
         * @param {boolean} [opts.includeStart]  set false to force-omit ?start=
         * @param {string[]} [opts.extraParams]   additional query params to append
         * @returns {string} full stream URL
         */
        buildStreamUrl(start, opts) {
            const p = this.player;
            const includeStart = !opts || opts.includeStart !== false;
            const params = [];
            if (includeStart && start > 0) params.push(`start=${start}`);
            if (p.currentAudioTrackIndex !== null && p.currentAudioTrackIndex >= 0) {
                params.push(`audioTrack=${p.currentAudioTrackIndex}`);
            }
            if (p._preferredQuality > 0) params.push(`quality=${p._preferredQuality}`);
            const clientCodecs = this.clientCodecList();
            if (clientCodecs.length) params.push(`codecs=${clientCodecs.join(',')}`);
            // Always declare audio capabilities (even an empty list) so the
            // server transcodes AC-3/E-AC-3 to AAC on machines that lack the
            // OS Dolby codec instead of assuming Chrome-on-Windows can play it.
            // Escalation retries pass an empty override so a false-positive
            // probe cannot keep a bad audio codec on the retry.
            const audioCodecs = opts && opts.audioCodecs != null
                ? opts.audioCodecs
                : this.clientAudioCodecList().join(',');
            params.push(`audioCodecs=${audioCodecs}`);
            if (opts && Array.isArray(opts.extraParams)) {
                opts.extraParams.forEach(ep => params.push(ep));
            }
            params.push(`trace=${this._traceId()}`);
            if (p.profileId) params.push(`profileId=${encodeURIComponent(p.profileId)}`);
            return `/api/video/stream/${p.videoId}.mp4${params.length ? '?' + params.join('&') : ''}`;
        }

        /**
         * Stop advertising client codec support after a failed stream. Every later
         * request then resolves to a server transcode instead of another copy that
         * the browser cannot decode (the HEVC black-player case).
         */
        disableClientCodecs() {
            // A copy this browser said it could decode just failed. Remember the
            // advertised codecs in this browser so the next videos do not sit
            // through the same black screen and watchdog before transcoding.
            const Cls = window.PlayerStreamManager;
            const advertised = this._clientCodecs || [];
            if (advertised.indexOf('hevc') !== -1) {
                try { localStorage.setItem(HEVC_FAILED_KEY, String(Date.now())); } catch (e) { dbg('[SimplePlayer] Could not persist the HEVC failure marker (private mode?):', e); }
                if (Cls && Cls._decodeCaps) Cls._decodeCaps.hevcMain10Hw = false;
                console.warn('[SimplePlayer] HEVC direct play failed here; transcoding HEVC in this browser from now on');
            }
            if (advertised.indexOf('av1') !== -1) {
                try { localStorage.setItem(AV1_FAILED_KEY, String(Date.now())); } catch (e) { dbg('[SimplePlayer] Could not persist the AV1 failure marker (private mode?):', e); }
                if (Cls && Cls._decodeCaps) Cls._decodeCaps.av1 = false;
                console.warn('[SimplePlayer] AV1 direct play failed here; transcoding AV1 in this browser from now on');
            }
            this._clientCodecs = [];
        }

        /**
         * One-time decode probe through mediaCapabilities.decodingInfo(), run
         * before the first stream opens.
         * - HEVC Main 10 4K must be supported AND power-efficient (hardware):
         *   Chromium's canPlayType()/isTypeSupported() say yes to HEVC without a
         *   working decoder, and Chromium decodes HEVC in hardware only.
         * - AV1 10-bit 4K must be supported AND smooth (hardware or a software
         *   decoder fast enough). The older check took canPlayType "maybe" and
         *   tested 8-bit only.
         * A codec whose direct play failed in this browser stays off for 30 days.
         *
         * @returns {Promise<Object>} cached { hevcMain10Hw: boolean, av1: boolean|null }
         *          (av1 null: no mediaCapabilities, use the legacy check)
         */
        static probeDecodeCapabilities() {
            const Cls = window.PlayerStreamManager;
            if (Cls._decodeCapsPromise) return Cls._decodeCapsPromise;
            const caps = { hevcMain10Hw: false, av1: null };
            const recentlyFailed = (key) => {
                let at = 0;
                try { at = parseInt(localStorage.getItem(key) || '0', 10) || 0; } catch (e) { dbg('[SimplePlayer] Could not read the codec failure marker (private mode?):', e); }
                return at > 0 && Date.now() - at < CODEC_FAILED_TTL_MS;
            };
            const probe = (contentType) => navigator.mediaCapabilities.decodingInfo({
                type: 'media-source',
                video: { contentType: contentType, width: 3840, height: 2160, bitrate: 25000000, framerate: 24 }
            });
            Cls._decodeCapsPromise = (async () => {
                const mc = navigator.mediaCapabilities;
                if (mc && typeof mc.decodingInfo === 'function') {
                    try {
                        if (!recentlyFailed(HEVC_FAILED_KEY)) {
                            const r = await probe('video/mp4; codecs="hvc1.2.4.L153.B0"');
                            caps.hevcMain10Hw = !!(r && r.supported && r.powerEfficient);
                        }
                    } catch (e) {
                        console.warn('[SimplePlayer] HEVC decode probe failed:', e);
                    }
                    try {
                        if (recentlyFailed(AV1_FAILED_KEY)) {
                            caps.av1 = false;
                        } else {
                            const r = await probe('video/mp4; codecs="av01.0.12M.10"');
                            caps.av1 = !!(r && r.supported && r.smooth);
                        }
                    } catch (e) {
                        console.warn('[SimplePlayer] AV1 decode probe failed:', e);
                    }
                }
                Cls._decodeCaps = caps;
                return caps;
            })();
            return Cls._decodeCapsPromise;
        }

        /**
         * Capability payload for the server's output-codec selection
         * (`?codecs=hevc,av1`). Probed once per page and cached: the server trusts
         * a non-empty list over its User-Agent heuristics, so a browser that can
         * decode HEVC gets an HEVC stream instead of a wasted H.264 transcode.
         *
         * An empty array is meaningful: it tells the server "no declared
         * capabilities", which is exactly the legacy behaviour.
         *
         * @returns {string[]} supported codec tags, e.g. ['hevc','av1']
         */
        clientCodecList() {
            // Do not freeze the list before the decode probe has answered.
            if (this._clientCodecs && window.PlayerStreamManager._decodeCaps) return this._clientCodecs;
            const codecs = [];
            try {
                const Cls = this.constructor;
                if (Cls.hasNativeHevcSupport()) codecs.push('hevc');
                if (Cls.hasNativeAv1Support()) codecs.push('av1');
            } catch (err) {
                console.warn('[SimplePlayer] codec capability probe failed:', err);
            }
            this._clientCodecs = codecs;
            return codecs;
        }

        /**
         * Probe native AC-3 (Dolby Digital) decode support.
         *
         * Chrome/Edge on Windows only decode AC-3 when the OS Dolby/Media
         * Feature Pack is installed, so a machine that can play H.264 may still
         * reject a copied AC-3 track. Safari/iOS decode it natively. The result
         * is sent to the server as ?audioCodecs= so it only copies AC-3 when
         * this client can actually decode it.
         */
        static hasNativeAc3Support() {
            var ua = (navigator.userAgent || '').toLowerCase();
            if (ua.indexOf('safari') !== -1 && ua.indexOf('chrome') === -1 && ua.indexOf('chromium') === -1) {
                return true;
            }
            try {
                if (typeof MediaSource !== 'undefined' && typeof MediaSource.isTypeSupported === 'function'
                        && MediaSource.isTypeSupported('audio/mp4; codecs="ac-3"')) {
                    return true;
                }
                var v = document.createElement('video');
                return v.canPlayType('audio/mp4; codecs="ac-3"') === 'probably';
            } catch (err) {
                console.warn('[SimplePlayer] AC-3 capability probe failed:', err);
                return false;
            }
        }

        /** Probe native E-AC-3 (Dolby Digital Plus) decode support. */
        static hasNativeEac3Support() {
            var ua = (navigator.userAgent || '').toLowerCase();
            if (ua.indexOf('safari') !== -1 && ua.indexOf('chrome') === -1 && ua.indexOf('chromium') === -1) {
                return true;
            }
            try {
                if (typeof MediaSource !== 'undefined' && typeof MediaSource.isTypeSupported === 'function'
                        && MediaSource.isTypeSupported('audio/mp4; codecs="ec-3"')) {
                    return true;
                }
                var v = document.createElement('video');
                return v.canPlayType('audio/mp4; codecs="ec-3"') === 'probably';
            } catch (err) {
                console.warn('[SimplePlayer] E-AC-3 capability probe failed:', err);
                return false;
            }
        }

        /**
         * Audio codecs this client proved it can decode. The server uses this
         * to decide whether AC-3/E-AC-3 can be copied or must be transcoded to
         * AAC. Always returns an array (possibly empty) so the query parameter
         * is present and authoritative even when nothing is supported.
         *
         * @returns {string[]} e.g. ['ac3'] or []
         */
        clientAudioCodecList() {
            if (this._clientAudioCodecs) return this._clientAudioCodecs;
            const codecs = [];
            try {
                const Cls = this.constructor;
                if (Cls.hasNativeAc3Support()) codecs.push('ac3');
                if (Cls.hasNativeEac3Support()) codecs.push('eac3');
            } catch (err) {
                console.warn('[SimplePlayer] audio codec capability probe failed:', err);
            }
            this._clientAudioCodecs = codecs;
            return codecs;
        }


        /**
         * Check if the browser has native HEVC Main 10 (10-bit) MSE playback.
         *
         * A Main-profile-only probe is NOT sufficient: this library is
         * overwhelmingly Main 10 (yuv420p10le), and a Main-only pass is a
         * false positive that leads the server to serve unplayable copy
         * streams. Probe the Main 10 profiles explicitly (hev1.2.x / hvc1.2.x).
         *
         * Exclude real Gecko (Firefox) via 'firefox', 'fxios', or 'gecko/'
         * WITH the slash: every Chromium/WebKit UA contains the string
         * "like Gecko" (no slash), so a bare indexOf('gecko') check would
         * false-negative everywhere and the probe could never report support.
         * Firefox reports hvc1 as supported but cannot decode HEVC in MSE
         * (NS_ERROR_DOM_MEDIA_FATAL), so the exclusion stays.
         *
         * A "Yes" here means nativeHevc=1 (skip server transcode); anything
         * else means the server must transcode.
         */
        static hasNativeHevcSupport() {
            var ua = (navigator.userAgent || '').toLowerCase();
            if (ua.indexOf('firefox') !== -1 || ua.indexOf('fxios') !== -1 || ua.indexOf('gecko/') !== -1) {
                return false;
            }
            // canPlayType is the only reliable signal for a progressive <video> src.
            // MediaSource.isTypeSupported() was previously OR'd in here and reports
            // HEVC as supported in Chromium builds that cannot actually decode it
            // (no OS codec / no HEVC extension). The server then copied HEVC instead
            // of transcoding and Chrome showed a black player. Require an explicit
            // "probably" (Chrome says that only when the decoder really exists).
            // Chromium's canPlayType is optimistic: it reports "probably" for HEVC
            // even when no decoder is installed (no OS codec / HEVC extension), and
            // the element then renders a black frame. MSE.isTypeSupported lies the
            // same way. So for Chromium only the mediaCapabilities probe (hardware
            // decode of Main 10 4K, see probeDecodeCapabilities) proves HEVC; before
            // it has answered, or when it says no, the server transcodes.
            // Safari/WebKit genuinely decodes HEVC.
            if (ua.indexOf('chrome') !== -1 || ua.indexOf('chromium') !== -1 || ua.indexOf('crios') !== -1) {
                const caps = window.PlayerStreamManager && window.PlayerStreamManager._decodeCaps;
                return !!(caps && caps.hevcMain10Hw);
            }
            try {
                var video = document.createElement('video');
                return video.canPlayType('video/mp4; codecs="hvc1.2.4.L123.B0"') === 'probably'
                    || video.canPlayType('video/mp4; codecs="hev1.2.4.L123.B0"') === 'probably';
            } catch (err) {
                console.warn('[SimplePlayer] HEVC capability probe failed:', err);
                return false;
            }
        }

        /**
         * Check if browser has native AV1 support.
         *
         * Unlike HEVC, AV1 is supported by all major desktop browsers:
         * Chrome 70+, Edge 79+, Firefox 67+, and Brave (Chromium-based).
         * No browser exclusion is needed — a simple probe suffices.
         * iOS Safari does NOT support AV1 (except iPhone 15 Pro+ for hardware decode).
         *
         * Once probeDecodeCapabilities() has answered, its result (10-bit 4K,
         * decoded smoothly) decides. The fallback below is only for browsers
         * without mediaCapabilities.
         */
        static hasNativeAv1Support() {
            var ua = (navigator.userAgent || '').toLowerCase();
            if (ua.indexOf('iphone') !== -1 || ua.indexOf('ipad') !== -1 || ua.indexOf('ipod') !== -1) {
                return false;
            }
            const caps = window.PlayerStreamManager && window.PlayerStreamManager._decodeCaps;
            if (caps && caps.av1 !== null && caps.av1 !== undefined) {
                return caps.av1;
            }
            const video = document.createElement('video');
            return MediaSource.isTypeSupported('video/mp4; codecs="av01.0.08M.08"') ||
                   MediaSource.isTypeSupported('video/mp4; codecs="av01.0.04M.08"') ||
                   video.canPlayType('video/mp4; codecs="av01.0.08M.08"') !== '' ||
                   video.canPlayType('video/mp4; codecs="av01.0.04M.08"') !== '';
        }



        async initExternalStream() {
            const p = this.player;
            const url = p.externalUrl;
            const savedTime = parseFloat(p.container.dataset.startTime || 0);
            const isIOS = p.utils.isIOS();

            dbg('[SimplePlayer] External stream:', url);

            // HLS (m3u8) requires hls.js (MSE) in Chromium/Firefox — only Safari/iOS
            // plays it natively in a <video> element. Fall back to native for those.
            const isHls = /\.m3u8(\?|#|$)/i.test(url) || /\.m3u8(\?|#|$)/i.test(p.externalOriginalUrl || '');

            // MPEG-TS over HTTP is common for IPTV and no desktop browser can decode
            // it in a <video> element. Without this check the element raised an error,
            // the player showed "Playback error" and the channel was reported dead;
            // say what is actually wrong instead.
            const isTransportStream = /\.ts(\?|#|$)/i.test(url)
                || /\.ts(\?|#|$)/i.test(p.externalOriginalUrl || '');
            if (isTransportStream && !isHls) {
                console.warn('[SimplePlayer] Refusing an MPEG-TS stream (no browser decoder):', url);
                p._showLoading('This stream uses MPEG-TS, which this browser cannot play. Ask the provider for an HLS (.m3u8) URL.');
                return;
            }
            if (isHls && !isIOS) {
                if (typeof window.ensureHlsLoaded === 'function' && !window.Hls) {
                    try {
                        await window.ensureHlsLoaded();
                    } catch (e) {
                        // Logged in hls-loader. Fall through to the native path: a
                        // browser without MSE may still handle the URL itself.
                        console.error('[SimplePlayer] hls.js unavailable for external HLS stream', e);
                    }
                }
                if (typeof Hls !== 'undefined' && Hls.isSupported()) {
                    this._initHlsExternalStream(url, savedTime);
                    return;
                }
            }

            p.video.src = url;

            p.video.addEventListener('loadedmetadata', () => {
                if (savedTime > 0) p.video.currentTime = savedTime;
                p.applyInitialState();
            }, { once: true });

            p.video.addEventListener('playing', () => p._hideLoading(), { once: true });
            p.video.addEventListener('error', (e) => {
                console.error('[SimplePlayer] External stream error:', p.video.error);
                p._showLoading('Playback error');
            });

            p.video.play().catch(e => {
                dbg('[SimplePlayer] Play requires user gesture:', e);
            });

            p.setMusicSuspended(true);
            p.startProgressReporting();
        }

        /**
         * Start a server-side HLS session for a local library video (profile
         * hlsStreaming enabled). POSTs /api/hls/session/{videoId} to create the
         * session, then hands the returned master playlist to hls.js. A
         * generation counter serializes concurrent creations (initial load
         * racing the audio-preference switch): only the newest call may attach
         * its session; older in-flight responses are discarded.
         *
         * @param {number} savedTime  absolute resume position (server ?start=)
         */
        async initLocalHlsStream(savedTime) {
            const p = this.player;
            if (p._destroyed) return;
            if (!document.body.contains(p.container)) {
                // Detached during a view transition. Returning here silently left the
                // new video with no stream at all until a page refresh; wait for the
                // container to be attached and continue, then give up to direct play.
                if (!p._hlsAttachRetry) {
                    p._hlsAttachRetry = true;
                    // Pin the video: if the viewer switches episodes during this 250ms
                    // window, retrying with the old savedTime would create a session for
                    // the new video at the previous video's position.
                    const attachVideoId = p.videoId;
                    console.warn('[SimplePlayer] HLS start deferred: container not attached yet');
                    setTimeout(() => {
                        if (p._destroyed || p.videoId !== attachVideoId) return;
                        p._hlsAttachRetry = false;
                        this.initLocalHlsStream(savedTime);
                    }, 250);
                    return;
                }
                console.warn('[SimplePlayer] HLS container still detached - falling back to direct stream');
                p._hlsAttachRetry = false;
                this.fallbackToDirectStream(savedTime);
                return;
            }

            // A new session supersedes any previous one — tear the old one down
            // first (also invalidates any in-flight creation via the gen bump).
            this.destroyLocalHlsSession();

            const gen = (p._hlsSessionGen = (p._hlsSessionGen || 0) + 1);
            p._hlsSessionPending = true;

            const params = [];
            if (savedTime > 0) params.push(`start=${savedTime}`);
            if (p.profileId) params.push(`profileId=${encodeURIComponent(p.profileId)}`);
            if (p.currentAudioTrackIndex !== null && p.currentAudioTrackIndex >= 0) {
                params.push(`audioTrack=${p.currentAudioTrackIndex}`);
            }
            if (p._preferredQuality > 0) params.push(`quality=${p._preferredQuality}`);
            const clientCodecs = this.clientCodecList();
            if (clientCodecs.length) params.push(`codecs=${clientCodecs.join(',')}`);
            params.push(`audioCodecs=${this.clientAudioCodecList().join(',')}`);
            params.push(`device=web-${p.videoId}-${p.profileId || 'default'}`);

            try {
                const resp = await fetch(`/api/hls/session/${p.videoId}${params.length ? '?' + params.join('&') : ''}`, {
                    method: 'POST',
                    credentials: 'include'
                });
                if (p._destroyed || gen !== p._hlsSessionGen) return;
                if (!resp.ok) {
                    console.error('[SimplePlayer] HLS session creation failed:', resp.status);
                    p._hlsSessionPending = false;
                    this.fallbackToDirectStream(savedTime);
                    return;
                }
                const data = await resp.json();
                if (p._destroyed || gen !== p._hlsSessionGen) return;
                if (!data || !data.sessionId || !data.playlistUrl) {
                    console.error('[SimplePlayer] HLS session response missing sessionId/playlistUrl:', data);
                    p._hlsSessionPending = false;
                    this.fallbackToDirectStream(savedTime);
                    return;
                }
                p._hlsSessionId = data.sessionId;
                this._startHlsKeepalive(data.sessionId);
                // Real content origin: copy mode starts on the keyframe at or
                // before the request. Use the server-reported value everywhere
                // the clock/subtitles are derived, or both are off by the GOP
                // distance (~1 s) and it changes on every seek.
                const previousOffset = p.streamStartOffset || 0;
                const hasServerStart = typeof data.startTime === 'number'
                    && Number.isFinite(data.startTime) && data.startTime >= 0;
                const effectiveStart = hasServerStart ? data.startTime : savedTime;
                if (hasServerStart) {
                    if (Math.abs(effectiveStart - previousOffset) > 0.05) {
                        dbg('[SimplePlayer] HLS content starts at ' + effectiveStart +
                            's (requested ' + savedTime + 's); realigning clock and subtitles');
                    }
                    this._applyResolvedStreamOrigin(effectiveStart);
                } else if (Math.abs(effectiveStart - previousOffset) > 0.05) {
                    dbg('[SimplePlayer] HLS content starts at ' + effectiveStart +
                        's (requested ' + savedTime + 's); realigning clock and subtitles');
                    p.streamStartOffset = effectiveStart;
                    if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off' && p.loadSubtitles) {
                        p.loadSubtitles(true);
                    }
                }
                p._hlsSessionPending = false;
                // Seed the fallback position: fallbackToDirectStream ignores its
                // savedTime param and derives absTime from lastKnownGoodPosition. Only
                // seed when there is no content offset, otherwise the offset would be
                // counted twice (lastKnownGoodPosition + streamStartOffset).
                if (p.lastKnownGoodPosition <= 0 && !(p.streamStartOffset > 0)) {
                    p.lastKnownGoodPosition = savedTime;
                }
                // iOS/WebKit has no usable MSE for our fMP4, but the element plays
                // HLS natively (HEVC Main 10 and AC-3 included). Hand the master
                // playlist straight to the element instead of hls.js.
                if (p.utils.isIOS()) {
                    dbg('[SimplePlayer] iOS: native HLS playback (no MSE)', data.playlistUrl);
                    p._hlsNative = true;
                    p.video.src = data.playlistUrl;
                    // Safari advances currentTime on an EVENT playlist even when the
                    // encoder produced no segments (black frame, no audio, ticking
                    // clock). If no decodable video appears, fall back to the
                    // progressive transcode instead of leaving a silent black screen.
                    let nativeHlsOk = false;
                    p._nativeHlsWatchdog = setTimeout(() => {
                        p._nativeHlsWatchdog = null;
                        if (p._destroyed || nativeHlsOk || !p._hlsNative) return;
                        const v = p.video;
                        if (v && v.videoWidth > 0 && v.readyState >= 2) return;
                        console.warn('[SimplePlayer] iOS native HLS produced no decodable video after 15s (rs=' +
                            (v && v.readyState) + ', vw=' + (v && v.videoWidth) + '); falling back to direct');
                        p._hlsNative = false;
                        try { v.pause(); } catch (e) { dbg('[SimplePlayer] pause() on the torn-down element failed:', e); }
                        if (p.recovery) p.recovery.fail('hls');
                        else this.fallbackToDirectStream(savedTime);
                    }, 15000);
                    const markNativeHlsOk = () => {
                        if (p.video && p.video.videoWidth > 0) {
                            nativeHlsOk = true;
                            clearTimeout(p._nativeHlsWatchdog);
                            p._nativeHlsWatchdog = null;
                        }
                    };
                    p.video.addEventListener('loadedmetadata', () => {
                        if (p._destroyed) return;
                        p.streamStartOffset = effectiveStart > 0 ? effectiveStart : 0;
                        p.applyInitialState();
                        p._hideLoading();
                        markNativeHlsOk();
                    }, { once: true });
                    p.video.addEventListener('loadeddata', markNativeHlsOk, { once: true });
                    // Once: the <video> element outlives every HLS session (seek,
                    // audio/quality switch), so a permanent listener accumulated one
                    // closure per rebuild for the life of the player.
                    p.video.addEventListener('playing', markNativeHlsOk, { once: true });
                    p.video.addEventListener('error', () => {
                        // PlayerRecovery handles the error itself (reconnect, then escalate).
                        console.error('[SimplePlayer] Native HLS error:', p.video.error);
                        clearTimeout(p._nativeHlsWatchdog);
                        p._nativeHlsWatchdog = null;
                        p._hlsNative = false;
                    }, { once: true });
                    if (p.recovery) p.recovery.begin('hls-native');
                    p.video.play().catch((e) => {
                        dbg('[SimplePlayer] iOS native HLS play blocked, awaiting gesture:', e);
                    });
                    return;
                }
                this._initHlsExternalStream(data.playlistUrl, savedTime, {
                    fallbackToDirect: true,
                    loadingMessage: 'Loading HLS stream...',
                    // The encoder starts at this seek origin (server `-ss`), so the
                    // element is 0-based relative to it. Copy mode snaps to a
                    // keyframe, so use the origin the server reported.
                    contentOffset: effectiveStart,
                    // Local library sessions are growing VOD, not live TV: without
                    // this hls.js applies liveSyncDurationCount and starts at the
                    // encoder's latest segment instead of 0:00.
                    live: false
                });
            } catch (err) {
                console.error('[SimplePlayer] HLS session creation failed:', err);
                if (p._destroyed || gen !== p._hlsSessionGen) return;
                p._hlsSessionPending = false;
                this.fallbackToDirectStream(savedTime);
            }
        }

        /**
         * Seconds of media buffered at the end of the element's ranges. Used to
         * tell "the stream is dead" apart from "the encoder is still producing
         * in real time": the latter keeps this number growing even while
         * readyState sits below HAVE_CURRENT_DATA.
         */
        _bufferedEnd(video) {
            try {
                const b = video && video.buffered;
                if (!b || !b.length) return 0;
                return b.end(b.length - 1) || 0;
            } catch (e) {
                return 0;
            }
        }

        /**
         * Snapshot of this browser's MSE codec support for the codecs JMedia
         * can declare. Logged with a codec rejection so a
         * `manifestIncompatibleCodecsError` carries the actual reason instead of
         * being a dead end.
         */
        _codecSupportReport() {
            const probes = [
                ['video', 'avc1.64001F'],
                ['video', 'avc1.640020'],
                ['video', 'hvc1.2.4.L150.B0'],
                ['video', 'av01.0.08M.08'],
                ['audio', 'mp4a.40.2'],
                ['audio', 'ec-3']
            ];
            const support = {};
            for (const [type, codec] of probes) {
                try {
                    support[codec] = typeof MediaSource !== 'undefined'
                        ? MediaSource.isTypeSupported(type + '/mp4; codecs="' + codec + '"')
                        : 'no-MediaSource';
                } catch (e) {
                    support[codec] = 'error';
                }
            }
            return {
                ua: navigator.userAgent,
                hlsVersion: (window.Hls && window.Hls.version) || 'unknown',
                mediaSource: typeof MediaSource !== 'undefined',
                managedMediaSource: typeof window.ManagedMediaSource !== 'undefined',
                support: support
            };
        }

        // Instance is stored on the player so destroy() can tear it down.
        // opts.fallbackToDirect: fall back to the direct stream on fatal error
        // (local HLS sessions) instead of the external-stream 'Playback error'
        // dead-end. opts.loadingMessage overrides the toast text.
        _initHlsExternalStream(url, savedTime, opts) {
            const p = this.player;
            // Never start a session for a player that is gone or whose container
            // has been detached (a watchdog or retry can fire after teardown).
            if (p._destroyed || !document.body.contains(p.container)) return;
            const fallbackToDirect = !!(opts && opts.fallbackToDirect);
            const loadingMessage = (opts && opts.loadingMessage) || 'Loading live stream...';
            // Local library sessions can start the encoder at a seek origin. In that
            // case element time 0 = content `contentOffset`, so the absolute clock and
            // subtitle ?start= must use that offset and the element seeks to 0.
            const contentOffset = (opts && opts.contentOffset != null)
                ? Math.max(0, opts.contentOffset) : null;
            if (contentOffset != null) p.streamStartOffset = contentOffset;

            if (p._hlsInstance) {
                p._hlsInstance.destroy();
                p._hlsInstance = null;
            }

            // Live-edge sync is only for live channels. A local library session is
            // a growing VOD EVENT playlist; applying live sync made it start at the
            // latest encoded segment and appear to skip.
            // Chrome/Chromium (134+) and other browsers started exposing
            // `ManagedMediaSource`, and hls.js 1.6.x defaults
            // `preferManagedMediaSource` to true. ManagedMediaSource.isTypeSupported
            // rejects codecs that regular MediaSource accepts (e.g. avc1.640020),
            // so every variant gets filtered out and hls.js emits
            // manifestIncompatibleCodecsError even though the bytes are playable.
            // ManagedMediaSource is really a Safari/AirPlay feature, so only use
            // it there; everywhere else use MediaSource directly.
            const preferManagedMediaSource =
                (typeof window.ManagedMediaSource !== 'undefined') &&
                /Safari/.test(navigator.userAgent || '') &&
                !/Chrome|Chromium|Edg|OPR|Firefox/.test(navigator.userAgent || '');
            // hls.js keeps every played second by default (backBufferLength:
            // Infinity), so a two-hour film grew the tab's memory until the
            // browser evicted on its own. 90 s still makes a short seek back instant.
            const BACK_BUFFER_SECONDS = 90;
            const hlsConfig = (opts && opts.live === false)
                ? { preferManagedMediaSource: preferManagedMediaSource, backBufferLength: BACK_BUFFER_SECONDS }
                : {
                    liveSyncDurationCount: 3,
                    liveMaxLatencyDurationCount: 6,
                    maxLiveSyncPlaybackRate: 1.5,
                    preferManagedMediaSource: preferManagedMediaSource,
                    backBufferLength: BACK_BUFFER_SECONDS
                };
            const hls = new Hls(hlsConfig);
            p._hlsInstance = hls;
            p._hlsNetworkRetries = 0;
            p._hlsMediaRecoveries = 0;

            p._showLoading(loadingMessage);
            hls.on(Hls.Events.MANIFEST_LOADED, (event, data) => {
                if (!data || !Array.isArray(data.levels)) return;
                dbg('[SimplePlayer] HLS manifest levels (raw):', data.levels.map(function(l) {
                    return {
                        codecs: l.attrs && l.attrs.CODECS,
                        videoCodec: l.videoCodec,
                        audioCodec: l.audioCodec,
                        unknownCodecs: l.unknownCodecs,
                        resolution: l.attrs && l.attrs.RESOLUTION
                    };
                }));
            });
            hls.loadSource(url);
            hls.attachMedia(p.video);
            hls.on(Hls.Events.FRAG_LOADED, () => {
                if (p._hlsInstance === hls) p._hlsExpiredRetries = 0;
            });

            if (p.recovery) p.recovery.begin('hls');

            hls.on(Hls.Events.MANIFEST_PARSED, () => {
                if (p._destroyed || p._hlsInstance !== hls) return;
                // A server session that started at a seek origin is already at the
                // requested content time at element 0; otherwise the element starts at
                // 0:00 and the resume position is a client seek.
                const initialSeek = contentOffset != null ? 0 : savedTime;
                if (p._userPaused) {
                    dbg('[SimplePlayer] HLS manifest parsed — user pause active, skipping auto-play');
                    if (initialSeek > 0) p.video.currentTime = initialSeek;
                    p.applyInitialState();
                    return;
                }
                dbg('[SimplePlayer] HLS manifest parsed, starting playback');
                if (initialSeek > 0) p.video.currentTime = initialSeek;
                p.applyInitialState();
                dbg('[SimplePlayer] HLS auto-play()');
                p.video.play().catch(function(e) { console.error('[SimplePlayer] HLS play failed', e); });
            });

            hls.on(Hls.Events.ERROR, (event, data) => {
                if (!data || p._destroyed || p._hlsInstance !== hls) return;
                // A removed server-side HLS session answers 404 (410 if a proxy
                // maps it). Rebuild it at the current position instead of
                // retrying the dead playlist URL and escalating to a fallback.
                const status = hlsErrorStatus(data);
                if (fallbackToDirect && p._hlsSessionId
                        && data.type === Hls.ErrorTypes.NETWORK_ERROR
                        && (status === 404 || status === 410)
                        && (p._hlsExpiredRetries || 0) < HLS_SESSION_EXPIRED_MAX_RETRIES) {
                    p._hlsExpiredRetries = (p._hlsExpiredRetries || 0) + 1;
                    const pos = typeof p._currentAbsolutePosition === 'function'
                        ? p._currentAbsolutePosition()
                        : ((p.video && p.video.currentTime || 0) + (p.streamStartOffset || 0));
                    console.warn('[SimplePlayer] HLS session expired (HTTP ' + status +
                        '); recreating at ' + pos.toFixed(1) + 's (' +
                        p._hlsExpiredRetries + '/' + HLS_SESSION_EXPIRED_MAX_RETRIES + ')');
                    try { hls.destroy(); } catch (e) { dbg('[SimplePlayer] hls.destroy() after session expiry failed:', e); }
                    if (p._hlsInstance === hls) p._hlsInstance = null;
                    this.recreateLocalHlsSession(Math.max(0, pos));
                    return;
                }
                if (!data.fatal) return;
                console.error('[SimplePlayer] Fatal HLS error:', data.type, data.details);
                if (data.details === 'manifestIncompatibleCodecsError') {
                    console.error('[SimplePlayer] HLS rejected the manifest codecs:', data.reason || '(no reason)', JSON.stringify(this._codecSupportReport()));
                }
                if (data.details === 'bufferAppendError') {
                    // Name the underlying cause (MSE exception + fragment) instead
                    // of leaving a bare label that cannot be diagnosed.
                    console.error('[SimplePlayer] HLS append failure detail:',
                        (data.error && data.error.message) || data.reason || '(no detail)',
                        data.frag ? ('frag sn ' + data.frag.sn + ' ' + String(data.frag.url || '').slice(-70)) : '(no frag)');
                }
                if (p._userPaused) {
                    dbg('[SimplePlayer] HLS fatal error suppressed — user pause active, not retrying');
                    return;
                }
                // hls.js could not recover in place: PlayerRecovery escalates local
                // sessions to a forced transcode; external/live streams show an error.
                const giveUp = () => {
                    try { hls.destroy(); } catch (e) { dbg('[SimplePlayer] hls.destroy() after a fatal error failed (already gone):', e); }
                    if (p._hlsInstance === hls) p._hlsInstance = null;
                    if (p.recovery) {
                        p.recovery.fail('hls');
                    } else if (fallbackToDirect) {
                        this.fallbackToDirectStream(savedTime);
                    } else {
                        p._showLoading('Playback error');
                    }
                };
                if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
                    p._hlsNetworkRetries = (p._hlsNetworkRetries || 0) + 1;
                    if (p._hlsNetworkRetries < 3) {
                        dbg('[SimplePlayer] HLS network retry ' + p._hlsNetworkRetries + '/3 — startLoad()');
                        hls.startLoad();
                    } else {
                        giveUp();
                    }
                } else {
                    // Media errors (a failed append or parse, a decoder hiccup) are
                    // usually recoverable in place: recoverMediaError() rebuilds the
                    // MediaSource and continues from the current position. Try that
                    // twice, the second time also swapping the AAC codec signalling,
                    // before paying for a whole new server transcode.
                    if (data.type === Hls.ErrorTypes.MEDIA_ERROR && p._hlsMediaRecoveries < 2) {
                        p._hlsMediaRecoveries++;
                        console.warn('[SimplePlayer] HLS media error - recovering in place ('
                            + p._hlsMediaRecoveries + '/2)');
                        try {
                            if (p._hlsMediaRecoveries === 2 && typeof hls.swapAudioCodec === 'function') {
                                hls.swapAudioCodec();
                            }
                            hls.recoverMediaError();
                            return;
                        } catch (e) {
                            console.error('[SimplePlayer] HLS in-place recovery failed', e);
                        }
                    }
                    giveUp();
                }
            });

            p.setMusicSuspended(true);
            p.startProgressReporting();
        }

        /**
         * Forced H.264 transcode (the escalation step). `position` is the absolute
         * place to resume from when PlayerRecovery knows it; otherwise it is
         * derived from the last played position (savedTime is kept for callers).
         */
        fallbackToDirectStream(savedTime, position) {
            const p = this.player;
            if (p._fallbackInProgress || p._destroyed || !document.body.contains(p.container)) return;
            p._fallbackInProgress = true;
            dbg('[SimplePlayer] Falling back to direct stream');

            this.clearStreamErrorHandlers();
            // Leaving HLS: stop its server encoder and forget the session. Kept, the
            // encoder ran next to the new transcode until the reaper found it, and
            // the live session id sent later seeks and stall recovery straight back
            // into the HLS path that had just failed.
            if (p._hlsInstance) {
                try { p._hlsInstance.destroy(); } catch (e) {
                    console.warn('[SimplePlayer] hls.js destroy during fallback failed (already gone?)', e);
                }
                p._hlsInstance = null;
            }
            // Leaving the native-HLS route too: while this stays set, the player is
            // treated as a growing playlist and the truncated-stream check is skipped.
            p._hlsNative = false;
            this.destroyLocalHlsSession();

            const absTime = (typeof position === 'number' && position >= 0)
                ? position
                : Math.max(0, p.streamStartOffset > 0 ? p.lastKnownGoodPosition + p.streamStartOffset : p.lastKnownGoodPosition);
            p.initialResumeTime = 0;
            p.streamStartOffset = absTime;
            p._streamOriginAuthoritative = false;

            const setupFallback = () => {
                // Escalate, don't repeat: a fallback means the copy/HLS path already
                // failed to play, so force a server transcode instead of re-serving
                // the same unplayable bytes (previously an infinite fail loop).
                this.disableClientCodecs();
                p.video.src = this.buildStreamUrl(absTime, { extraParams: ['forceTranscode=true'], audioCodecs: '' });
                p.video.load();
                // A forced transcode gets longer to start; failing again ends recovery.
                if (p.recovery) p.recovery.begin('fallback', { deadlineMs: 25000 });
                p.video.addEventListener('loadedmetadata', () => {
                    p._fallbackInProgress = false;
                    p.applyInitialState();
                    p.loadSubtitles();
                }, { once: true });
                p.video.addEventListener('playing', () => {
                    p._fallbackInProgress = false;
                }, { once: true });
                p.video.addEventListener('error', () => {
                    p._fallbackInProgress = false;
                }, { once: true });
                p.video.play().catch((e) => {
                    console.warn('[SimplePlayer] play() after fallback-to-direct was blocked:', e);
                });
            };

            // Subtitles are rebuilt by loadSubtitles() on the new stream's
            // loadedmetadata (see setupFallback). There used to be a second,
            // parallel <track> writer here for iOS.
            setupFallback();

            // Resolve the real stream origin for this forced transcode too: the
            // loadedmetadata subtitle surface may have been built with exact=false
            // before the server reported where element time 0 actually begins.
            const fallbackUrl = p.video.src;
            if (fallbackUrl) {
                const probeVideoId = p.videoId;
                const originGen = (p._originGen = (p._originGen || 0) + 1);
                this.resolveStreamOrigin(fallbackUrl).then((origin) => {
                    if (p._destroyed || p.videoId !== probeVideoId || originGen !== p._originGen) return;
                    if (origin === null) return;
                    let stillCurrent = false;
                    try {
                        stillCurrent = p.video.src === new URL(fallbackUrl, window.location.href).href;
                    } catch (e) {
                        window.__jmediaDbg('[SimplePlayer] Could not compare the current stream url:', e);
                    }
                    if (!stillCurrent) return;
                    this._applyResolvedStreamOrigin(origin);
                });
            }
        }

        /**
         * Centralised teardown for a stream source swap. Pauses the element,
         * drops the current src, reloads, clears handlers/watchdog, and (unless
         * keepHlsSession is set) destroys the server-side HLS session.
         *
         * @param {Object} [opts]
         * @param {boolean} [opts.keepHlsSession] keep the HLS session alive
         *   (recreateLocalHlsSession destroys it itself via initLocalHlsStream)
         */
        _teardownSource(opts) {
            const p = this.player;
            opts = opts || {};
            p.video.pause();
            try { p.video.removeAttribute('src'); } catch (e) {
                console.error('[StreamManager] removeAttribute(src) failed during teardown', e);
            }
            try { p.video.load(); } catch (e) {
                console.error('[StreamManager] load() failed during teardown', e);
            }
            this.clearStreamErrorHandlers();
            if (p.recovery) p.recovery.cancel();
            if (!opts.keepHlsSession) this.destroyLocalHlsSession();
        }

        /**
         * Arm the 10s swap-in-progress safety timer. Shared by switchAudioTrack,
         * recreateLocalHlsSession and _doServerSeek.
         */
        _beginSwapGuard() {
            const p = this.player;
            p._swapInProgress = true;
            clearTimeout(p._swapSafetyTimer);
            p._swapSafetyTimer = setTimeout(() => {
                p._swapInProgress = false;
                p._swapSafetyTimer = null;
            }, 10000);
        }

        /**
         * Register the playing/loadeddata/error one-shot listeners that release
         * the swap guard and (on playing) send a single confirmation broadcast.
         * Pass seekGen to preserve the seek-generation guard used by _doServerSeek.
         */
        _confirmSeekPosition(seekGen) {
            const p = this.player;
            const guard = () => (seekGen == null || seekGen === p._seekGen);
            const onSeekPlaying = () => {
                if (!guard()) return;
                p._clearSwapInProgress();
                if (!p._destroyed) p._broadcastState();
            };
            const onSeekReady = () => {
                if (!guard()) return;
                // First frame is decoded (or the load failed): the spinner has
                // nothing left to wait for. Without this, a seek whose resume
                // autoplay is blocked kept the spinner over a playable frame.
                if (p.buffering) p.buffering.style.display = 'none';
                p._clearSwapInProgress();
            };
            p.video.addEventListener('playing', onSeekPlaying, { once: true });
            p.video.addEventListener('loadeddata', onSeekReady, { once: true });
            p.video.addEventListener('error', onSeekReady, { once: true });
        }

        /**
         * Reset per-stream stall/fallback bookkeeping. Shared by switchAudioTrack,
         * recreateLocalHlsSession and _doServerSeek.
         */
        _resetStreamBookkeeping() {
            const p = this.player;
            p._hasPlayedData = false;
            p.lastKnownGoodPosition = 0;
            if (p.recovery) p.recovery.reset();
        }

        switchAudioTrack(trackIndex) {
            const p = this.player;
            dbg('[SimplePlayer] Switching audio track to:', trackIndex);

            // A reload is about to happen: every handler from the previous load
            // (including the initial-open one, which retries at its closure-captured
            // resume time) must be gone or it will fight the new request.
            this.clearStreamErrorHandlers();

            p.currentAudioTrackIndex = trackIndex;

            // Nothing is open yet: the player applies the saved preference before opening
            // the stream. Record the track and let that single request carry it —
            // reloading here would open a second stream and supersede the first one's
            // transcode mid-write. Once open, a switch is a real switch (the HLS path
            // never sets video.src, so an explicit flag is the only reliable test).
            if (!p._streamOpened) {
                dbg('[SimplePlayer] Audio track recorded before the stream opens:', trackIndex);
                return;
            }

            const savedTime = p.video.currentTime + (p.streamStartOffset || 0);

            // Rebuilding the active <track> after the swap is what keeps the cues on
            // the new stream's clock: the element restarts at 0 for a ?start= stream,
            // so a track still carrying the old ?start= is off by the whole position.
            // This must survive the offset being re-derived after the reload, and it
            // must not depend on one loadedmetadata event winning a race, so it is
            // debounced and re-run once playback actually starts.
            let subtitleReloadTimer = null;
            const reloadSubtitlesAfterSwap = () => {
                if (p._destroyed || !p.loadSubtitles) return;
                if (subtitleReloadTimer) clearTimeout(subtitleReloadTimer);
                subtitleReloadTimer = setTimeout(() => {
                    subtitleReloadTimer = null;
                    if (p._destroyed) return;
                    // Only rebuild when the swap changed the offset the subtitle
                    // surface was built for: a direct-stream audio switch keeps
                    // streamStartOffset at 0, so the rebuild was pure churn.
                    const needsRebuild = !p.subtitleController
                        || typeof p.subtitleController.rebuildNeededForSeek !== 'function'
                        || p.subtitleController.rebuildNeededForSeek();
                    if (needsRebuild) p.loadSubtitles();
                }, 300);
            };
            p.video.addEventListener('loadedmetadata', reloadSubtitlesAfterSwap, { once: true });
            p.video.addEventListener('playing', reloadSubtitlesAfterSwap, { once: true });

            // HLS local session: recreate the session at the current position so the
            // server transcodes the newly selected audio track. During the initial
            // audio-preference switch the stream hasn't started yet (currentTime 0),
            // so fall back to the resume time.
            if (p._hlsSessionId || p._hlsSessionPending) {
                const hlsSavedTime = savedTime > 0 ? savedTime : (p.initialResumeTime || 0);
                this.recreateLocalHlsSession(hlsSavedTime);
                // The session restarts at a new position and streamStartOffset changes,
                // so the active <track> must be rebuilt with the matching ?start=.
                // The session origin is reported asynchronously, so reload again from
                // the callback that learns it (see the effectiveStart block below).
                reloadSubtitlesAfterSwap();
                return;
            }

            // Transcode: reload with a server-side seek (?start=) so the new audio track's
            // fresh transcode starts AT the current position. The old approach loaded without
            // ?start= and attempted a client-side seek after metadata - but the new audio
            // track has no segment coverage yet, so the seek lands beyond the growing segment,
            // the server falls back to a fresh transcode from 0:00, and the movie restarts.
            // Direct streams are the opposite: server-side ?start= is unreliable for them
            // (simple-player resume uses client-side seek for the same reason), so load from
            // 0 (absolute timeline) and seek client-side once metadata is ready.
            const wasPlaying = !p.video.paused;
            // Pending listeners from this reload must not act once an in-place
            // swap has moved the element to another episode.
            const swapGen = p._swapGen || 0;
            const swapVideoId = p.videoId;

            this._beginSwapGuard();
            this._teardownSource({ keepHlsSession: false });
            p._streamOriginAuthoritative = false;

            let transcodeUrl = null;
            if (p.needsTranscode) {
                p.streamStartOffset = Math.max(0, savedTime);
                transcodeUrl = this.buildStreamUrl(Math.max(0, savedTime));
                p.video.src = transcodeUrl;
            } else {
                p.streamStartOffset = 0;
                p.video.src = this.buildStreamUrl(null);
                p.video.addEventListener('loadedmetadata', () => {
                    const sameSwap = (p._swapGen || 0) === swapGen && p.videoId === swapVideoId;
                    if (!p._destroyed && sameSwap && savedTime > 0) {
                        const target = Math.min(savedTime, (isFinite(p.video.duration) ? p.video.duration : savedTime) || savedTime);
                        try { p.video.currentTime = target; } catch (e) {
                            console.warn('[SimplePlayer] seek to saved position after audio switch failed', e);
                        }
                    }
                }, { once: true });
            }
            p.video.load();
            if (transcodeUrl) {
                const originGen = (p._originGen = (p._originGen || 0) + 1);
                this.resolveStreamOrigin(transcodeUrl).then((origin) => {
                    if (p._destroyed || p.videoId !== swapVideoId
                            || (p._swapGen || 0) !== swapGen || originGen !== p._originGen) return;
                    if (origin === null) return;
                    let stillCurrent = false;
                    try {
                        stillCurrent = p.video.src === new URL(transcodeUrl, window.location.href).href;
                    } catch (e) {
                        window.__jmediaDbg('[SimplePlayer] Could not compare the current stream url:', e);
                    }
                    if (!stillCurrent) return;
                    this._applyResolvedStreamOrigin(origin);
                });
            }
            if (p.recovery) p.recovery.begin('audio-switch');

            // On playing, clear the swap guard and send ONE confirmation broadcast so
            // the server records the new absolute position.
            this._confirmSeekPosition();

            // F6: re-apply playbackRate after src+load reset
            p.video.addEventListener('loadedmetadata', () => {
                if (p.state.playbackRate && p.state.playbackRate !== 1) p.video.playbackRate = p.state.playbackRate;
                if (wasPlaying) {
                    p.video.play().catch(err => console.error('[StreamManager] resume after audio switch failed', err));
                }
            }, { once: true });

            this._resetStreamBookkeeping();
        }

        setAudioTrack(trackId) {
            const p = this.player;
            dbg('[SimplePlayer] Setting audio track:', trackId);

            if (trackId === 'default') {
                this.switchAudioTrack(-1);
                return;
            }
            let trackIndex = parseInt(trackId);
            if (isNaN(trackIndex)) {
                const track = window.availableAudioTracks?.find(t => t.id == trackId);
                trackIndex = track ? (track.trackIndex ?? 0) : 0;
            }
            this.switchAudioTrack(trackIndex);
        }

        getAudioTracks() {
            const p = this.player;
            // The server's track list (loaded by AudioTrackSelector) is the source of
            // truth: every browser has it, its ids are what selectTrack() takes, and
            // each track carries the ffprobe index the stream URL needs.
            // video.audioTracks only exists in Safari (empty on Chrome/Firefox, so
            // remote selection never found a track) and its positions are not
            // server stream indexes.
            const db = window.availableAudioTracks;
            if (Array.isArray(db) && db.length > 0 && !db._displayOnly) {
                const selector = p.audioTrackSelector;
                const chosen = selector ? selector.currentTrackId : null;
                const hasChoice = chosen !== null && chosen !== undefined && chosen !== 'default';
                return db.map((t) => ({
                    id: String(t.id),
                    trackIndex: t.trackIndex,
                    languageCode: t.languageCode,
                    languageName: t.languageName,
                    displayName: t.displayName || t.languageName || t.languageCode,
                    isDefault: !!t.isDefault,
                    channels: t.channels,
                    title: t.title,
                    isActive: hasChoice ? String(t.id) === String(chosen)
                        : (p.currentAudioTrackIndex != null && p.currentAudioTrackIndex >= 0
                            ? t.trackIndex === p.currentAudioTrackIndex
                            : !!t.isDefault)
                }));
            }
            if (p.video.audioTracks) {
                const tracks = [];
                for (let i = 0; i < p.video.audioTracks.length; i++) {
                    const t = p.video.audioTracks[i];
                    tracks.push({
                        id: i.toString(),
                        languageCode: t.languageCode,
                        languageName: t.displayName || t.languageName || t.languageCode,
                        displayName: t.displayName || t.languageName || t.languageCode,
                        isDefault: t.isDefault,
                        channels: t.channels,
                        title: t.title,
                        // Display-only fallback; `enabled` is the element's own flag
                        // (marking every track active made the active index always 0).
                        isActive: !!t.enabled
                    });
                }
                return tracks;
            }
            return [];
        }

        clearStreamErrorHandlers() {
            const p = this.player;
            [p._seekErrorHandler, p._setupStreamErrorHandler, p._streamErrorHandler].forEach(h => {
                if (h) p.video.removeEventListener('error', h);
            });
            p._seekErrorHandler = p._setupStreamErrorHandler = p._streamErrorHandler = null;
        }

        /**
         * Destroy the active server-side HLS session (DELETE /api/hls/session/{id}).
         * No-op when no session is active. keepalive:true lets the request survive
         * page teardown so the encoder is released even on unload.
         */
        destroyLocalHlsSession() {
            const p = this.player;
            this._stopHlsKeepalive();
            // Invalidate any in-flight session creation (generation bump) so a
            // stale response can never attach after teardown.
            p._hlsSessionGen = (p._hlsSessionGen || 0) + 1;
            p._hlsSessionPending = false;
            const sessionId = p._hlsSessionId;
            if (!sessionId) return;
            p._hlsSessionId = null;
            dbg('[SimplePlayer] Destroying HLS session:', sessionId);
            fetch(`/api/hls/session/${sessionId}`, {
                method: 'DELETE',
                credentials: 'include',
                keepalive: true
            }).catch(err => {
                console.warn('[SimplePlayer] Failed to destroy HLS session:', err);
            });
        }

        /** Touch an active local HLS session so a paused/hidden tab keeps it alive. */
        _startHlsKeepalive(sessionId) {
            this._stopHlsKeepalive();
            const p = this.player;
            if (!p || !sessionId) return;
            p._hlsKeepaliveSessionId = sessionId;
            p._hlsKeepaliveTimer = setInterval(() => {
                if (p._destroyed || p._hlsSessionId !== sessionId) {
                    this._stopHlsKeepalive();
                    return;
                }
                fetch(`/api/hls/session/${encodeURIComponent(sessionId)}/keepalive`, {
                    method: 'POST',
                    credentials: 'include',
                    cache: 'no-store',
                    keepalive: true
                }).then((res) => {
                    if (!res.ok && res.status !== 404) {
                        console.warn('[SimplePlayer] HLS keepalive returned ' + res.status);
                    }
                }).catch((err) => {
                    console.warn('[SimplePlayer] HLS keepalive failed:', err);
                });
            }, HLS_KEEPALIVE_MS);
        }

        _stopHlsKeepalive() {
            const p = this.player;
            if (p && p._hlsKeepaliveTimer) {
                clearInterval(p._hlsKeepaliveTimer);
                p._hlsKeepaliveTimer = null;
            }
            if (p) p._hlsKeepaliveSessionId = null;
        }

        /**
         * Recreate the server-side HLS session at an absolute position (audio
         * track switch, quality switch, or past-buffer seek). Mirrors the
         * _doServerSeek swap-guard: suppress broadcasts while the new session
         * loads, then clear on playing/loadeddata/error.
         *
         * @param {number} time  absolute position for the new session
         */
        recreateLocalHlsSession(time) {
            const p = this.player;
            if (p._destroyed || !document.body.contains(p.container)) return;
            // A rebuild at a non-finite position would re-create the session at NaN
            // and poison every later absolute-time calculation.
            if (typeof time !== 'number' || !Number.isFinite(time) || time < 0) {
                console.warn('[SimplePlayer] Ignoring non-finite HLS session rebuild:', time);
                return;
            }

            // Remember the intent: a rebuild must not silently leave the player
            // paused (auto-skip intro used to do exactly that). The element's own
            // paused flag is authoritative; `state.playing` can still be false from
            // a previous swap guard, which used to suppress the resume entirely.
            const wasPlaying = !p._userPaused
                && (!p.video.paused || (p.state ? p.state.playing !== false : false));

            this._beginSwapGuard();
            this._teardownSource({ keepHlsSession: true });

            // The new session's encoder starts at `time`, so element time 0 is that
            // content position: the absolute clock and subtitle ?start= use it as the
            // offset. Reset the stall/fallback bookkeeping like _doServerSeek.
            p.streamStartOffset = Math.max(0, time);
            this._resetStreamBookkeeping();

            this.initLocalHlsStream(Math.max(0, time));

            // The session restarts at `time`; rebuild the active subtitle surface
            // when the stream offset changed (or its build state is unknown).
            // The response path above also rebuilds when the authoritative origin
            // differs from `time`.
            if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off'
                    && p.subtitleController
                    && typeof p.subtitleController.rebuildNeededForSeek === 'function'
                    && p.subtitleController.rebuildNeededForSeek()
                    && p.loadSubtitles) {
                p.loadSubtitles(true);
            }

            // On playing, clear the swap guard and send ONE confirmation broadcast
            // so the server records the new absolute position.
            this._confirmSeekPosition();

            // The rebuilt session goes through MANIFEST_PARSED -> play(), but a
            // stale `state.playing === false` from the swap guard can pause it
            // again. Resume explicitly once the new media is ready.
            const resumeAfterRebuild = () => {
                if (p._destroyed || p._userPaused || !wasPlaying) return;
                if (!p.video.paused) return;
                p.video.play().catch(function(e) {
                    dbg('[SimplePlayer] Resume after HLS rebuild blocked:', e);
                });
            };
            p.video.addEventListener('canplay', resumeAfterRebuild, { once: true });
            p.video.addEventListener('loadeddata', resumeAfterRebuild, { once: true });
        }

        /**
         * Clears every timer and session this manager owns. Called from the player's
         * destroy() so a watchdog, retry or stall timer can never fire after teardown
         * and start audio on a detached element.
         */
        destroy() {
            const p = this.player;
            this.clearStreamErrorHandlers();
            this._stopHlsKeepalive();
            if (p) {
                ['_seekRetryTimer', '_swapSafetyTimer', '_midStallTimer',
                 '_nativeHlsWatchdog', '_autoSkipTimer', '_waitingTimer', '_toastTimer',
                 '_broadcastTimer', '_qualityResetTimer', '_touchToggleTimer',
                 '_fsBufferTimer', '_fsBufferTimeout', '_fsRestoreTimer',
                 '_storyboardRetryTimer', '_setupTrackTimer', '_seekCoalesceTimer'].forEach((key) => {
                    if (p[key]) {
                        clearTimeout(p[key]);
                        p[key] = null;
                    }
                });
                p._seekCoalesceTarget = null;
                p._seekCoalesceVideoId = null;
                p._lastSeekAt = 0;
                p._swapInProgress = false;
                if (p._hlsInstance) {
                    try { p._hlsInstance.destroy(); } catch (e) { dbg('[SimplePlayer] hls.destroy() during teardown failed (already gone):', e); }
                    p._hlsInstance = null;
                }
            }
            this.destroyLocalHlsSession();
        }

        /** A stream URL without its per-request trace= cache-buster, for comparing sources. */
        static streamKey(url) {
            if (!url) return null;
            try {
                const u = new URL(url, window.location.href);
                u.searchParams.delete('trace');
                return u.pathname + '?' + u.searchParams.toString();
            } catch (e) {
                return null;
            }
        }

        /**
         * Asks the server whether `url` is answered with the raw file
         * (/api/video/stream/{id}/mode). A raw file ignores ?start=, so it must be
         * seeked by the browser; reloading it with ?start= restarted the film at
         * 0:00 while the clock showed the target. The answer belongs to this exact
         * URL (trace= aside): any other source - a remux, a transcode, another
         * audio track, a fallback - is not raw until asked again.
         */
        async probeRawDirect(url) {
            const p = this.player;
            const key = window.PlayerStreamManager.streamKey(url);
            if (!key || !p.videoId) return;
            // Track the in-flight probe: a past-buffer seek decided while it is
            // still running would take the ?start= route, which a raw file ignores
            // (the picture jumps back to 0:00 while the clock keeps the target).
            p._rawProbeKey = key;
            p._rawProbePending = true;
            const probe = (async () => {
                const controller = (typeof AbortController !== 'undefined') ? new AbortController() : null;
                // A hung /mode request would otherwise block every deferred seek
                // forever: promises waiting on this probe must always settle.
                const timer = controller
                    ? setTimeout(function () { controller.abort(); }, RAW_PROBE_TIMEOUT_MS)
                    : null;
                try {
                    const u = new URL(url, window.location.href);
                    u.searchParams.delete('trace');
                    u.searchParams.delete('start');
                    const res = await fetch('/api/video/stream/' + p.videoId + '/mode?' + u.searchParams.toString(),
                            { credentials: 'include', cache: 'no-store', signal: controller ? controller.signal : undefined });
                    if (!res.ok) return;
                    const data = await res.json();
                    if (p._destroyed) return;
                    p._rawDirectKey = data && data.mode === 'direct' ? key : null;
                    dbg('[SimplePlayer] Stream mode for ' + key + ': ' + (data && data.mode));
                } catch (e) {
                    if (e && e.name === 'AbortError') {
                        console.warn('[SimplePlayer] Stream mode probe timed out after ' + RAW_PROBE_TIMEOUT_MS + 'ms');
                    } else {
                        console.warn('[SimplePlayer] Stream mode probe failed:', e);
                    }
                } finally {
                    if (timer) clearTimeout(timer);
                    p._rawProbePending = false;
                }
            })();
            p._rawProbePromise = probe;
            return probe;
        }

        /** True while the element plays a source the server confirmed as the raw file. */
        isRawDirect() {
            const p = this.player;
            if (!p._rawDirectKey || p._hlsInstance || p._hlsSessionId || p._hlsSessionPending || p.externalUrl) {
                return false;
            }
            return window.PlayerStreamManager.streamKey(p.video.currentSrc || p.video.src) === p._rawDirectKey;
        }

        performServerSeek(time) {
            const p = this.player;
            // Every seek route funnels through here (click, keyboard, skip buttons,
            // remote, auto-skip, media keys). A non-finite target used to be stored
            // as streamStartOffset, which poisoned the clock, the subtitle offset,
            // the progress bar and every broadcast for the rest of the session
            // (and, on the element-seek routes, threw inside the click handler).
            if (typeof time !== 'number' || !Number.isFinite(time) || time < 0) {
                console.warn('[SimplePlayer] Ignoring non-finite seek target:', time);
                return;
            }

            // Coalesce rapid repeated seeks. Holding an arrow key auto-repeats at
            // ~30 Hz, and every seek past the buffer tears down the source and
            // starts a new server transcode (the server then has to supersede its
            // own writer). The first seek is immediate so skip buttons and clicks
            // stay responsive; anything inside the window replaces the pending
            // target and runs once, on the trailing edge.
            const now = Date.now();
            if (p._seekCoalesceTimer) {
                p._seekCoalesceTarget = time;
                return;
            }
            if (now - (p._lastSeekAt || 0) < SEEK_COALESCE_MS) {
                p._seekCoalesceTarget = time;
                // Pin the video: a trailing seek must not land on whatever episode
                // the player was re-pointed at while the timer was pending.
                p._seekCoalesceVideoId = p.videoId;
                p._seekCoalesceTimer = setTimeout(() => {
                    p._seekCoalesceTimer = null;
                    const target = p._seekCoalesceTarget;
                    const forVideo = p._seekCoalesceVideoId;
                    p._seekCoalesceTarget = null;
                    p._seekCoalesceVideoId = null;
                    if (p._destroyed || target == null) return;
                    if (forVideo != null && String(forVideo) !== String(p.videoId)) {
                        dbg('[SimplePlayer] Dropping a queued seek from the previous video');
                        return;
                    }
                    p._lastSeekAt = Date.now();
                    this._performServerSeekNow(target);
                }, SEEK_COALESCE_MS);
                return;
            }
            p._lastSeekAt = now;
            this._performServerSeekNow(time);
        }

        /** Applies one seek. Callers go through performServerSeek (which validates and coalesces). */
        _performServerSeekNow(time) {
            const p = this.player;
            if (p._destroyed) return;
            dbg(`[SimplePlayer] Performing server-side seek to ${time}s`);

            // Raw file: the browser seeks it (Range requests), wherever the target is.
            if (this.isRawDirect()) {
                const d = p.video.duration;
                let target = Math.max(0, time - (p.streamStartOffset || 0));
                if (isFinite(d) && d > 0) target = Math.min(target, Math.max(0, d - 0.5));
                dbg(`[SimplePlayer] Raw-file seek to ${target}s`);
                p.video.currentTime = target;
                if (!p._userPaused) {
                    p.video.play().catch((e) => dbg('[SimplePlayer] Play after raw-file seek requires gesture:', e));
                }
                return;
            }

            // Local HLS session: prefer a cheap client-side seek when the target is
            // already in the encoded manifest, so small skips (back/forward a few
            // seconds) do not tear down and rebuild the whole encoder. Only fall
            // back to a full session recreate when the target lies outside what the
            // playlist can serve.
            //
            // `buffered` is the downloaded window, which is much shorter than the
            // playlist: an intro skip of ~90 s was rebuilding the encoder even
            // though the segment existed, and the rebuilt session came back
            // paused (the "skip intro then stuck until I seek" bug). `seekable`
            // reflects what hls.js can fetch.
            if (p._hlsSessionId || p._hlsSessionPending) {
                const seekLen = p.video.seekable ? p.video.seekable.length : 0;
                const seekableEnd = seekLen > 0 ? p.video.seekable.end(seekLen - 1) : 0;
                // `time` is absolute content time; the element timeline is relative to
                // the session's content offset. A target BEFORE the session start has
                // no encoded media in this session, so it must rebuild the encoder at
                // that earlier position (the server now honours start=).
                const relTime = time - (p.streamStartOffset || 0);
                if (p.video.readyState > 0 && relTime >= 0 && relTime <= seekableEnd + 2) {
                    dbg(`[SimplePlayer] HLS in-manifest seek to ${time}s (relative ${relTime}s, seekable to ${seekableEnd}s)`);
                    try { p.video.currentTime = relTime; } catch (e) {
                        console.warn('[SimplePlayer] HLS in-manifest seek failed', e);
                    }
                    // A seek while paused stays paused (keys and skip buttons seek too).
                    if (!p._userPaused) {
                        p.video.play().catch(function (e) {
                            console.warn('[SimplePlayer] play() after HLS in-manifest seek was blocked:', e);
                        });
                    }
                    return;
                }
                this.recreateLocalHlsSession(time);
                return;
            }

            // F5: External/HLS streams - client-side seek only, never replace src with local transcode
            if (p.externalUrl || p._hlsInstance) {
                var relTime = Math.max(0, time - (p.streamStartOffset || 0));
                if (p._hlsInstance) {
                    // startLoad() takes a position on the *element* timeline (the
                    // playlist is session-relative when a session started at an
                    // origin), not absolute content time.
                    p._hlsInstance.startLoad(relTime);
                }
                p.video.currentTime = relTime;
                p.video.play().catch(function (e) {
                    console.warn('[SimplePlayer] play() after external/HLS seek was blocked:', e);
                });
                return;
            }

            if (time >= p.streamStartOffset && p.video.src) {
                const relativeTime = time - p.streamStartOffset;
                const bufLen = p.video.buffered.length;
                const bufferedEnd = bufLen > 0 ? p.video.buffered.end(bufLen - 1) : 0;
                const inBuffer = p.video.readyState > 0 && relativeTime <= bufferedEnd;
                // F1b: Quality-switching needs a real reload (client seek won't change quality)
                if (inBuffer && !p._qualitySwitching) {
                    dbg(`[SimplePlayer] Client-side seek to ${time}s (relative ${relativeTime}s in buffer)`);
                    p.video.currentTime = relativeTime;
                    if (!p._userPaused) {
                        p.video.play().catch(e => dbg('[SimplePlayer] Play after seek requires gesture:', e));
                    }
                    return;
                }
                dbg(`[SimplePlayer] Past buffer (buffered to ${bufferedEnd}s), using server-side seek`);
            }

            // If the raw-file probe for this very source is still in flight, wait for
            // it: the ?start= route it guards is ignored by a raw file, which would
            // restart the picture at 0:00 while the clock kept the seek target.
            if (p._rawProbePending && p._rawProbePromise
                    && p._rawProbeKey === window.PlayerStreamManager.streamKey(p.video.currentSrc || p.video.src)) {
                const pending = p._rawProbePromise;
                dbg('[SimplePlayer] Deferring the server seek until the raw-file probe answers');
                pending.then(() => {
                    if (!p._destroyed) this.performServerSeek(time);
                }).catch(function (e) {
                    console.warn('[SimplePlayer] Raw-file probe failed before a deferred seek:', e);
                });
                return;
            }

            this._doServerSeek(time);

            // Subtitles: _doServerSeek rebuilds the active track once the new stream
            // has loaded (loadSubtitles re-selects lastSelectedTrackId itself). The
            // extra rebuild plus 300 ms click-polling that used to follow here only
            // rebuilt the same track two more times.
        }

        /**
         * Reads X-Stream-Origin from the stream: the content time of element time 0.
         * A seek served from the middle of a segment starts the browser deep into the
         * file, so `requested` is not where the picture begins. Returns null when the
         * header is absent (direct/local playback, older server) so callers keep the
         * requested position.
         */
        async resolveStreamOrigin(url) {
            // Two attempts with a growing budget: the probe is served through the same
            // transcode/segment path as the real stream, so a cold or busy encoder can
            // miss the first window. A missed origin is not harmless — the caller keeps
            // the REQUESTED position while the server actually starts at the keyframe
            // before it, and the subtitle shift is then wrong by that gap (a seek to
            // 225s starts at 221.7s, which showed up as cues ~3s late).
            const attemptsMs = [6000, 12000];
            for (let attempt = 0; attempt < attemptsMs.length; attempt++) {
                const timeoutMs = attemptsMs[attempt];
                const controller = (typeof AbortController !== 'undefined') ? new AbortController() : null;
                const timer = controller ? setTimeout(() => controller.abort(), timeoutMs) : null;
                try {
                    // 4096 bytes, not 0-0: tiny ranges are answered by a special empty-206
                    // branch that carries no headers, so the origin would always be missing.
                    const res = await fetch(url, {
                        headers: { 'Range': 'bytes=0-4095' },
                        cache: 'no-store',
                        credentials: 'include',
                        signal: controller ? controller.signal : undefined
                    });
                    const raw = res.headers.get('X-Stream-Origin');
                    try {
                        if (res.body && res.body.cancel) res.body.cancel();
                    } catch (e) {
                        // Body cancel is best-effort; the range is only 4 KB.
                    }
                    if (raw != null && raw !== '') {
                        const origin = parseFloat(raw);
                        if (!isNaN(origin) && origin >= 0) {
                            return origin;
                        }
                    }
                } catch (e) {
                    if (e && e.name === 'AbortError') {
                        console.warn('[SimplePlayer] Stream origin probe attempt ' + (attempt + 1)
                                + ' timed out after ' + timeoutMs + 'ms');
                    } else {
                        console.warn('[SimplePlayer] Stream origin probe attempt ' + (attempt + 1) + ' failed:', e);
                    }
                } finally {
                    if (timer) clearTimeout(timer);
                }
            }
            console.warn('[SimplePlayer] Stream origin unavailable; using the requested position (subtitles may be off by the keyframe gap)');
            return null;
        }

        /**
         * Apply a server-confirmed content origin to the clock and subtitle
         * surface. Marks the offset authoritative so WebVTT requests use
         * exact=1 instead of being keyframe-snapped a second time.
         */
        _applyResolvedStreamOrigin(origin) {
            const p = this.player;
            const previousOffset = p.streamStartOffset || 0;
            const offsetChanged = Math.abs(origin - previousOffset) >= 0.05;
            p._streamOriginAuthoritative = true;
            if (offsetChanged) {
                p.streamStartOffset = origin;
                dbg(`[SimplePlayer] Stream origin resolved: ${origin}s (was ${previousOffset}s)`);
            }
            const subtitleBuildChanged = p.subtitleController
                && typeof p.subtitleController.rebuildNeededForSeek === 'function'
                && p.subtitleController.rebuildNeededForSeek();
            if ((offsetChanged || subtitleBuildChanged)
                    && p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off'
                    && p.loadSubtitles) {
                p.loadSubtitles(true);
            }
        }

        _doServerSeek(time) {
            const p = this.player;
            if (typeof time !== 'number' || !Number.isFinite(time) || time < 0) {
                console.warn('[SimplePlayer] Ignoring non-finite server-side seek:', time);
                return;
            }
            dbg(`[SimplePlayer] Server-side seek to ${time}s starting new transcode`);

            // Local HLS session: recreate the session at the target position.
            if (p._hlsSessionId || p._hlsSessionPending) {
                this.recreateLocalHlsSession(time);
                return;
            }

            // Invalidate any seek still in flight. A probe or `once` handler from an
            // older seek must never overwrite this seek's origin or reassign src.
            p._seekGen = (p._seekGen || 0) + 1;
            const seekGen = p._seekGen;

            // The handler installed by the initial open retries with its
            // closure-captured resume time (normally 0). The empty-src below fires a
            // media error, and one second later that handler would reload the stream
            // WITHOUT ?start= - restarting the movie from the beginning. Drop every
            // stale handler and the transcode watchdog before reloading, then install
            // a seek-scoped handler that retries at the seek target instead.
            this.clearStreamErrorHandlers();
            if (p._seekRetryTimer) { clearTimeout(p._seekRetryTimer); p._seekRetryTimer = null; }
            // A user seek is a fresh start for recovery. Errors on the new source
            // go to PlayerRecovery, which retries at the current (= seek) position.
            if (p.recovery) p.recovery.reset();

            // A paused viewer stays paused across the reload, so no `playing` event
            // will ever fire to hide the spinner: only show it when we will resume.
            const resumeAfterSeek = !p.video.paused && !p.video.ended;
            if (resumeAfterSeek && p.buffering) p.buffering.style.display = 'block';

            // The new element sits at 0 (relative) while the server timer may still
            // broadcast the OLD absolute position — drift-sync would seek-yank it into
            // a snap-back loop (B11). Suppress broadcasts/drift-sync during the reload
            // window, exactly like the remote-swap path; cleared on playing/loadeddata/error.
            this._beginSwapGuard();

            this._teardownSource({ keepHlsSession: false });

            p.streamStartOffset = Math.max(0, time);
            p._streamOriginAuthoritative = false;
            // F7: Reset stall-detection state (mirror switchAudioTrack)
            this._resetStreamBookkeeping();
            const seekUrl = this.buildStreamUrl(Math.max(0, time));
            // Assign the source immediately and correct the clock when the origin probe
            // answers. Waiting for that probe before setting src left the player black
            // for up to 18s (6s then 12s) on a cold encoder, because the probe is served
            // through the same transcode path as the stream.
            p.video.src = seekUrl;
            p.video.load();
            if (p.recovery) p.recovery.begin('seek');
            // Autoplay attribute alone is unreliable here: the reload happens outside
            // the original user gesture (remote/keyboard/auto seeks), so the browser may
            // block it silently with no pause event — leaving the playing icon over a
            // frozen frame. Resume explicitly instead.
            if (resumeAfterSeek) {
                p.video.play().catch((e) => dbg('[SimplePlayer] Resume after seek blocked, awaiting gesture:', e));
            }

            this.resolveStreamOrigin(seekUrl).then((origin) => {
                if (p._destroyed || seekGen !== p._seekGen) return;
                if (origin === null) return;
                this._applyResolvedStreamOrigin(origin);
            });

            // On playing, clear the swap guard and send ONE confirmation broadcast so
            // the server records the new absolute position (element + offset).
            this._confirmSeekPosition(seekGen);

            // Mid-segment coverage serve lands the element clock at relTarget (segment
            // timeline restarts at its head), not at the requested seek point — re-derive
            // the true content start at load so subtitle ?start= matches the real timeline.
            const onLoadedDataCorrectOffset = () => {
                if (seekGen !== p._seekGen) return;
                const ct = p.video.currentTime || 0;
                const base = Math.max(0, p.streamStartOffset - ct);
                if (Math.abs(base - p.streamStartOffset) > 0.1) {
                    dbg(`[SimplePlayer] Correcting streamStartOffset from ${p.streamStartOffset} to ${base} (keyframe gap: ${ct}s)`);
                    p.streamStartOffset = base;
                    // The corrected start is derived from the actual element
                    // timeline; mark it authoritative so subtitle requests
                    // (exact=1) are not keyframe-snapped yet again.
                    p._streamOriginAuthoritative = true;
                }
                // Rebuild the active subtitle track after EVERY server seek, not only
                // when the keyframe correction is large. The <track> element keeps the
                // ?start= of the previous stream, so its cues stay offset by the seek
                // delta and nothing shows until the user re-toggles the track.
                if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off' && p.loadSubtitles) {
                    // Rebuild only when the stream origin the subtitle surface was
                    // built for actually changed: every server seek used to tear
                    // down and recreate the <track>/JASSUB renderer, twice when the
                    // origin probe agreed with the keyframe correction.
                    const needsRebuild = !p.subtitleController
                        || typeof p.subtitleController.rebuildNeededForSeek !== 'function'
                        || p.subtitleController.rebuildNeededForSeek();
                    if (needsRebuild) {
                        // loadSubtitles() rebuilds the menu and re-clicks the entry for
                        // p.lastSelectedTrackId, which recreates the <track> with the new
                        // streamStartOffset.
                        p.loadSubtitles(true);
                    } else {
                        dbg('[SimplePlayer] Subtitle surface already matches this stream origin');
                    }
                }
            };
            p.video.addEventListener('loadeddata', onLoadedDataCorrectOffset, { once: true });
            // F6: src+load resets playbackRate to 1.0 per HTML spec — re-apply stored value
            p.video.addEventListener('loadedmetadata', function() {
                if (p.state.playbackRate && p.state.playbackRate !== 1) p.video.playbackRate = p.state.playbackRate;
            }, { once: true });
        }

    };
})(window);
