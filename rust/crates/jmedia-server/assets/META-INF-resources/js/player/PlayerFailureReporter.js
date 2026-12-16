(function (window) {
    'use strict';

    const REPORT_URL = '/api/video/playback/failure';
    const COOLDOWN_MS = 15000;
    const MAX_BODY_CHARS = 350000;
    const MAX_DIAGNOSTICS = 40;
    const MAX_RESOURCES = 8;
    const MAX_RECOVERY_HISTORY = 20;

    function num(value) {
        return (typeof value === 'number' && isFinite(value)) ? value : null;
    }

    function text(value, max) {
        if (value === null || value === undefined) return null;
        const s = String(value);
        return s.length <= max ? s : s.slice(0, max) + '…';
    }

    function ranges(list) {
        const out = [];
        if (!list) return out;
        try {
            for (let i = 0; i < list.length; i++) {
                out.push({ start: num(list.start(i)), end: num(list.end(i)) });
            }
        } catch (e) {
            console.warn('[PlayerFailure] Could not read a media time range:', e);
        }
        return out;
    }

    function queryParam(url, key) {
        try {
            return new URL(url, window.location.href).searchParams.get(key);
        } catch (e) {
            console.warn('[PlayerFailure] Could not parse a stream URL for trace:', e);
            return null;
        }
    }

    /** Keep diagnostics useful without shipping HLS session ids or provider tokens. */
    function safeUrl(raw) {
        if (!raw) return '';
        try {
            const url = new URL(raw, window.location.href);
            if (url.protocol === 'blob:' || url.protocol === 'data:') return url.protocol + '[redacted]';
            if (url.pathname.indexOf('/api/hls/') === 0) return url.origin + '/api/hls/[redacted]';
            if (url.pathname.indexOf('/api/video/external/proxy/stream') === 0) {
                return url.origin + url.pathname + '?url=[redacted]';
            }
            const keep = new URLSearchParams();
            ['start', 'quality', 'audioTrack', 'codecs', 'audioCodecs',
                'nativeHevc', 'nativeAv1', 'forceTranscode', 'trace'].forEach(function (key) {
                if (url.searchParams.has(key)) keep.set(key, url.searchParams.get(key));
            });
            const qs = keep.toString();
            return url.origin + url.pathname + (qs ? '?' + qs : '');
        } catch (e) {
            console.warn('[PlayerFailure] Could not parse a resource URL:', e);
            return String(raw).split('?')[0];
        }
    }

    function mediaError(error) {
        if (!error) return null;
        return {
            code: error.code,
            message: text(error.message || '', 500)
        };
    }

    function connectionInfo() {
        const c = navigator.connection;
        if (!c) return null;
        return {
            effectiveType: c.effectiveType || null,
            downlinkMbps: num(c.downlink),
            rttMs: num(c.rtt),
            saveData: c.saveData === true
        };
    }

    function capabilitySnapshot() {
        const caps = {};
        try {
            const S = window.PlayerStreamManager;
            if (S) {
                caps.decodeCaps = S._decodeCaps || null;
                caps.hevcHardware = typeof S.hasNativeHevcSupport === 'function' ? S.hasNativeHevcSupport() : null;
                caps.av1Native = typeof S.hasNativeAv1Support === 'function' ? S.hasNativeAv1Support() : null;
                caps.ac3Native = typeof S.hasNativeAc3Support === 'function' ? S.hasNativeAc3Support() : null;
                caps.eac3Native = typeof S.hasNativeEac3Support === 'function' ? S.hasNativeEac3Support() : null;
            }
        } catch (e) {
            console.warn('[PlayerFailure] Could not read the player codec probes:', e);
        }
        const mse = {};
        try {
            if (typeof MediaSource !== 'undefined' && typeof MediaSource.isTypeSupported === 'function') {
                mse.h264 = MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"');
                mse.hevcMain10 = MediaSource.isTypeSupported('video/mp4; codecs="hvc1.2.4.L123.B0"');
                mse.av1 = MediaSource.isTypeSupported('video/mp4; codecs="av01.0.08M.08"');
                mse.ac3 = MediaSource.isTypeSupported('audio/mp4; codecs="ac-3"');
                mse.eac3 = MediaSource.isTypeSupported('audio/mp4; codecs="ec-3"');
            }
        } catch (e) {
            console.warn('[PlayerFailure] Could not read MSE codec support:', e);
        }
        caps.mse = mse;
        try {
            caps.hls = {
                loaded: typeof Hls !== 'undefined',
                supported: typeof Hls !== 'undefined' && Hls.isSupported(),
                version: (typeof Hls !== 'undefined' && Hls.version) || null
            };
        } catch (e) {
            console.warn('[PlayerFailure] Could not read hls.js support:', e);
            caps.hls = { loaded: false, supported: false, error: String(e && e.message ? e.message : e) };
        }
        return caps;
    }

    function resourceTimings() {
        const out = [];
        try {
            if (typeof performance === 'undefined' || typeof performance.getEntriesByType !== 'function') return out;
            const entries = performance.getEntriesByType('resource').filter(function (entry) {
                return entry && typeof entry.name === 'string' &&
                    (entry.name.indexOf('/api/video/stream') !== -1 || entry.name.indexOf('/api/hls/') !== -1);
            }).slice(-MAX_RESOURCES);
            entries.forEach(function (entry) {
                out.push({
                    url: safeUrl(entry.name),
                    initiatorType: entry.initiatorType || null,
                    startTime: num(entry.startTime),
                    duration: num(entry.duration),
                    transferSize: num(entry.transferSize),
                    encodedBodySize: num(entry.encodedBodySize),
                    decodedBodySize: num(entry.decodedBodySize)
                });
            });
        } catch (e) {
            console.warn('[PlayerFailure] Could not read resource timings:', e);
        }
        return out;
    }

    window.PlayerFailureReporter = class {
        constructor(player) {
            this.player = player;
            this._lastKey = null;
            this._lastAt = 0;
        }

        /**
         * Fire-and-forget report. `kind` and `action` are the recovery decision
         * inputs; `extra` carries attempts, position and escalation state.
         */
        report(kind, action, extra) {
            const p = this.player;
            if (!p || p._destroyed) return;
            const now = Date.now();
            const key = String(p.videoId) + '|' + String(kind) + '|' + String(action);
            if (key === this._lastKey && now - this._lastAt < COOLDOWN_MS) return;
            this._lastKey = key;
            this._lastAt = now;

            let payload;
            try {
                payload = this._snapshot(kind, action, extra || {});
            } catch (e) {
                console.error('[PlayerFailure] Could not build the report:', e);
                return;
            }
            let body;
            try {
                body = JSON.stringify(payload);
                if (body.length > MAX_BODY_CHARS) {
                    payload.diagnostics = [];
                    payload.resources = [];
                    payload.truncated = true;
                    body = JSON.stringify(payload);
                }
            } catch (e) {
                console.error('[PlayerFailure] Could not serialize the report:', e);
                return;
            }

            const profileId = p.profileId ||
                (p.container && p.container.dataset ? p.container.dataset.profileId : null);
            const url = REPORT_URL + (profileId ? '?profileId=' + encodeURIComponent(profileId) : '');
            const controller = (typeof AbortController !== 'undefined') ? new AbortController() : null;
            const timer = controller ? setTimeout(function () { controller.abort(); }, 12000) : null;
            fetch(url, {
                method: 'POST',
                credentials: 'same-origin',
                cache: 'no-store',
                headers: { 'Content-Type': 'application/json' },
                body: body,
                signal: controller ? controller.signal : undefined
            }).then(function (res) {
                if (!res.ok) throw new Error('HTTP ' + res.status);
                return res.json().catch(function (e) {
                    console.warn('[PlayerFailure] Report response was not JSON:', e);
                    return {};
                });
            }).then(function (json) {
                const data = json && json.data ? json.data : {};
                console.warn('[PlayerFailure] Report stored for video ' + p.videoId +
                    ' (' + kind + '/' + action + ')' + (data.id != null ? ' id=' + data.id : ''));
            }).catch(function (e) {
                console.error('[PlayerFailure] Report could not be sent:', e);
            }).finally(function () {
                if (timer) clearTimeout(timer);
            });
        }

        _snapshot(kind, action, extra) {
            const p = this.player;
            const v = p.video;
            const ds = (p.container && p.container.dataset) || {};
            const quality = (v && typeof v.getVideoPlaybackQuality === 'function')
                ? v.getVideoPlaybackQuality() : null;
            const src = v ? (v.currentSrc || v.getAttribute('src') || v.src || '') : '';
            const report = {
                reportId: 'pf-' + Date.now() + '-' + Math.random().toString(36).slice(2, 10),
                clientAt: new Date().toISOString(),
                kind: kind || null,
                action: action || null,
                severity: action === 'fail' ? 'failed' : 'recovered',
                videoId: p.videoId != null ? String(p.videoId) : (ds.videoId || null),
                profileId: p.profileId || ds.profileId || null,
                title: ds.title || null,
                seriesTitle: ds.seriesTitle || null,
                seasonNumber: ds.seasonNumber || null,
                episodeNumber: ds.episodeNumber || null,
                videoType: p.videoType || ds.type || null,
                trace: queryParam(src, 'trace'),
                extra: extra,
                player: {
                    needsTranscode: p.needsTranscode === true,
                    needsConversion: p.needsConversion === true,
                    canNativeHevc: p._canNativeHevc === true,
                    canNativeAv1: p._canNativeAv1 === true,
                    hlsEnabled: ds.hlsEnabled || null,
                    preferredQuality: p._preferredQuality != null ? p._preferredQuality : null,
                    currentAudioTrackIndex: p.currentAudioTrackIndex != null ? p.currentAudioTrackIndex : null,
                    streamStartOffset: num(p.streamStartOffset),
                    lastKnownGoodPosition: num(p.lastKnownGoodPosition),
                    hasPlayedData: p._hasPlayedData === true,
                    isLive: p._isLive === true,
                    userPaused: p._userPaused === true,
                    swapInProgress: p._swapInProgress === true,
                    hls: {
                        active: !!p._hlsInstance,
                        native: p._hlsNative === true,
                        sessionPending: p._hlsSessionPending === true
                    },
                    external: p.externalUrl ? {
                        id: p.externalId || null,
                        url: safeUrl(p.externalOriginalUrl || p.externalUrl)
                    } : null,
                    liveChannelId: ds.liveChannelId || null,
                    lastFailure: p._lastFailure || null
                },
                media: {
                    src: safeUrl(src),
                    currentSrc: v ? safeUrl(v.currentSrc || '') : '',
                    paused: v ? v.paused : null,
                    ended: v ? v.ended : null,
                    seeking: v ? v.seeking : null,
                    readyState: v ? v.readyState : null,
                    networkState: v ? v.networkState : null,
                    currentTime: v ? num(v.currentTime) : null,
                    duration: v ? num(v.duration) : null,
                    startTime: ds.startTime || null,
                    videoWidth: v ? num(v.videoWidth) : null,
                    videoHeight: v ? num(v.videoHeight) : null,
                    buffered: v ? ranges(v.buffered) : [],
                    seekable: v ? ranges(v.seekable) : [],
                    error: v ? mediaError(v.error) : null,
                    playbackQuality: quality ? {
                        totalVideoFrames: num(quality.totalVideoFrames),
                        droppedVideoFrames: num(quality.droppedVideoFrames),
                        corruptedVideoFrames: num(quality.corruptedVideoFrames),
                        creationTime: num(quality.creationTime)
                    } : null,
                    preload: v ? v.preload : null,
                    crossOrigin: v ? v.crossOrigin : null
                },
                recovery: p.recovery && typeof p.recovery.snapshot === 'function'
                    ? p.recovery.snapshot() : null,
                capabilities: capabilitySnapshot(),
                environment: {
                    userAgent: navigator.userAgent,
                    platform: navigator.platform || null,
                    language: navigator.language || null,
                    languages: navigator.languages || null,
                    timezone: (function () {
                        try { return Intl.DateTimeFormat().resolvedOptions().timeZone || null; }
                        catch (e) {
                            console.warn('[PlayerFailure] Could not read the browser timezone:', e);
                            return null;
                        }
                    })(),
                    online: navigator.onLine,
                    connection: connectionInfo(),
                    hardwareConcurrency: navigator.hardwareConcurrency || null,
                    deviceMemoryGb: navigator.deviceMemory || null,
                    visibility: (typeof document !== 'undefined' ? document.visibilityState : null),
                    screen: (typeof screen !== 'undefined') ? {
                        width: screen.width,
                        height: screen.height,
                        availWidth: screen.availWidth,
                        availHeight: screen.availHeight,
                        colorDepth: screen.colorDepth,
                        pixelRatio: window.devicePixelRatio || null
                    } : null
                },
                resources: resourceTimings(),
                diagnostics: Array.isArray(window.__jmediaVideoDiagLog)
                    ? window.__jmediaVideoDiagLog.slice(-MAX_DIAGNOSTICS) : []
            };
            if (report.recovery && Array.isArray(report.recovery.history)) {
                report.recovery.history = report.recovery.history.slice(-MAX_RECOVERY_HISTORY);
            }
            return report;
        }
    };
})(window);
