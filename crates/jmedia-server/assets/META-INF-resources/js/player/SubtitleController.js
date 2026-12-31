(function(window) {
    'use strict';

    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    // JASSUB.destroy() ends with `await this.ready` and `await renderer[releaseProxy]()`.
    // When the worker never answers (it died, was blocked, or never became ready)
    // both promises stay pending forever. Teardown shares the serialized _assChain
    // with init, so one stuck destroy silently disables every later subtitle
    // selection until the page is reloaded. Bound it and kill the worker ourselves.
    const ASS_DESTROY_TIMEOUT_MS = 800;

    /** JASSUB 2.5.36 as ES modules, see lib/jassub/README.md. */
    const JASSUB_BASE = '/lib/jassub/';

    // Subtitle font size is configured in CSS pixels for a 720p-tall picture
    // (the same reference height mpv/Kodi/libass use for user styles). ASS
    // Fontsize values are in PlayResY script units, so they must be converted
    // accordingly instead of copying the pixel value verbatim.
    const ASS_REFERENCE_HEIGHT = 720;

    function readSubtitleCorrection() {
        try {
            const value = parseFloat(localStorage.getItem('jmedia_subtitle_correction') || '0');
            return Number.isFinite(value) ? value : 0;
        } catch (e) {
            console.warn('[Subtitles] Could not read subtitle correction:', e);
            return 0;
        }
    }

    function warnSubtitleApiOnce() {
        if (!window.__subtitleApiMissingWarned) {
            window.__subtitleApiMissingWarned = true;
            console.warn('[SubtitleApi] window.SubtitleApi not available; falling back to inline fetch');
        }
    }

    window.PlayerSubtitleController = class {
        constructor(player) {
            this.player = player;
        }

        selectSubtitle(trackId, element) {
            const p = this.player;
            dbg('[SimplePlayer] Selecting subtitle track:', trackId);

            p.subtitleMenu.classList.remove('active');

            if (trackId === 'off') {
                if (element) {
                    p.container.querySelectorAll('.subtitle-option').forEach(el => el.classList.remove('active'));
                    element.classList.add('active');
                }
                this.turnOffSubtitles();
                return;
            }

            // Non-off selections are applied through loadSubtitles(), which
            // creates the <track> / JASSUB renderer and selects the matching
            // option. Mark the id as an explicit request so the load pass does
            // not let a server-side auto preference override it.
            p._explicitSubtitleRequest = String(trackId);
            p.lastSelectedTrackId = trackId;
            this.loadSubtitles();
        }

        _saveSubtitleChoice(p, trackId, track) {
            const api = window.SubtitleApi;
            if (!api || !p || p.videoId == null) return;
            const videoId = p.videoId;
            try {
                if (trackId === 'off' || trackId === 0 || trackId === '0') {
                    if (typeof api.savePerVideoPreference === 'function') {
                        Promise.resolve(api.savePerVideoPreference(videoId, 0))
                            .catch(e => console.warn('[SimplePlayer] Could not save subtitle off preference:', e));
                    }
                    return;
                }
                if (typeof api.savePerVideoPreference === 'function') {
                    Promise.resolve(api.savePerVideoPreference(videoId, trackId))
                        .catch(e => console.warn('[SimplePlayer] Could not save per-video subtitle preference:', e));
                }
                const rawLang = track ? (track.languageCode || track.language || '') : '';
                const lang = String(rawLang).trim();
                if (lang && lang.toLowerCase() !== 'und' && typeof api.savePreferredLanguage === 'function') {
                    Promise.resolve(api.savePreferredLanguage(lang))
                        .catch(e => console.warn('[SimplePlayer] Could not save preferred subtitle language:', e));
                }
            } catch (e) {
                console.warn('[SimplePlayer] Could not persist subtitle preference:', e);
            }
        }

        turnOffSubtitles(persist = true) {
            const p = this.player;
            dbg('[SimplePlayer] Turning off subtitles');
            this.destroyAssSubtitle();
            const isAppleSafari = p.utils.isIOS() || (/Safari/i.test(navigator.userAgent) && !/Chrome/i.test(navigator.userAgent));
            if (isAppleSafari) {
                if (p.video.textTracks) {
                    for (let i = 0; i < p.video.textTracks.length; i++) {
                        p.video.textTracks[i].mode = 'hidden';
                    }
                }
            } else {
                p.video.querySelectorAll('track').forEach(el => {
                    if (el.track) el.track.mode = 'hidden';
                    el.remove();
                });
                if (p.video.textTracks) {
                    for (let i = 0; i < p.video.textTracks.length; i++) {
                        p.video.textTracks[i].mode = 'hidden';
                    }
                }
            }
            // Persist/reflect Off here too, not only in the option click handler:
            // remote and sidebar callers go straight through this method, and a
            // stale non-off id made the next loadSubtitles() resurrect the track.
            if (persist) {
                try {
                    localStorage.setItem('jmedia_last_track_' + p.videoId, 'off');
                } catch (e) {
                    console.warn('[SimplePlayer] Could not persist subtitle off state:', e);
                }
                this._saveSubtitleChoice(p, 'off', null);
            }
            p.lastSelectedTrackId = 'off';
            p._activeSubtitleTrack = null;
            this._removePipFallbackTrack();
            p.container.querySelectorAll('.subtitle-option').forEach(el => {
                el.classList.toggle('active', el.id === 'sub-off' || el.dataset.id === 'off');
            });
        }

        /**
         * Serialized ASS teardown. JASSUB.destroy() is asynchronous: it waits for
         * the worker, terminates it and removes the shared canvas. Starting a new
         * renderer before the previous teardown finishes leaves two workers drawing
         * into one canvas (the previously selected language stays visible) and lets
         * the stale teardown remove the canvas out from under the new renderer (no
         * subtitles at all). Every teardown and every init runs through one chain,
         * so a destroy always fully completes before the next renderer is created.
         */
        destroyAssSubtitle() {
            const p = this.player;
            const run = async () => {
                const stale = p.jassubRenderer;
                p.jassubRenderer = null;
                if (!stale) return;
                dbg('[SimplePlayer] Destroying ASS subtitle renderer');
                await this._destroyRenderer(stale, 'teardown');
            };
            p._assChain = (p._assChain || Promise.resolve()).then(run, run).catch(err => console.error('[Subtitles] ASS chain failed', err));
            return p._assChain;
        }

        /** Remove every <track> element and hide all text tracks. */
        _clearSubtitleTracks() {
            const p = this.player;
            p.video.querySelectorAll('track').forEach((el) => {
                if (el.track) el.track.mode = 'hidden';
                el.remove();
            });
            if (p.video.textTracks) {
                for (let i = 0; i < p.video.textTracks.length; i++) {
                    p.video.textTracks[i].mode = 'hidden';
                }
            }
        }

        /**
         * Build the <track> element for a server-converted subtitle track. Apple
         * platforms need this element just as much as the others: their textTracks
         * list is populated from it, which is why the old "toggle modes only"
         * branch had nothing to switch on.
         */
        _buildTrackElement(t) {
            const p = this.player;
            const track = document.createElement('track');
            track.kind = 'subtitles';
            const correction = readSubtitleCorrection();
            const startOffset = p.streamStartOffset || 0;
            let src;
            if (window.SubtitleApi) {
                src = window.SubtitleApi.trackSrc(p.videoId, t, {
                    start: startOffset,
                    exact: !!p._streamOriginAuthoritative,
                    correction: correction !== 0 ? correction : undefined
                });
            } else {
                warnSubtitleApiOnce();
                src = `/api/video/subtitles/track/${t.id}?start=${startOffset}&v=6`;
                // When the offset came from the stream's own X-Stream-Origin it is
                // already where the picture begins (a fragment boundary). Re-snapping
                // it to a keyframe would shift the cues by the gap between the two.
                if (p._streamOriginAuthoritative) src += '&exact=1';
                if (correction !== 0) src += `&correction=${correction}`;
            }
            track.src = src;
            track.srclang = t.language || 'en';
            track.label = t.displayName || 'Subtitle';
            track.default = true;
            track.id = 'subtitle-track-' + t.id;
            return track;
        }

        /**
         * Whether ASS tracks are drawn by JASSUB (positioning, fonts, signs,
         * karaoke) instead of the server's plain WebVTT conversion. On by default
         * now that lib/jassub is a matching JASSUB 2.5.36 build;
         * localStorage.jmedia_ass_renderer = 'false' switches back to WebVTT.
         */
        assCanvasEnabled() {
            try {
                return localStorage.getItem('jmedia_ass_renderer') !== 'false';
            } catch (e) {
                return true;
            }
        }

        /**
         * Tear down one JASSUB instance without ever blocking the chain: waits for
         * destroy() up to ASS_DESTROY_TIMEOUT_MS, then terminates the worker so a
         * dead/blocked worker cannot leak and the next renderer starts clean.
         */
        async _destroyRenderer(renderer, label) {
            if (!renderer) return;
            let timer = null;
            try {
                await Promise.race([
                    Promise.resolve(renderer.destroy()).catch((e) => {
                        console.warn('[SimplePlayer] ASS destroy failed (' + label + '):', e);
                    }),
                    new Promise((resolve) => {
                        timer = setTimeout(() => {
                            console.warn('[SimplePlayer] ASS destroy timed out after', ASS_DESTROY_TIMEOUT_MS,
                                'ms (' + label + ') - terminating worker and continuing');
                            resolve();
                        }, ASS_DESTROY_TIMEOUT_MS);
                    })
                ]);
            } finally {
                if (timer) clearTimeout(timer);
                try {
                    if (renderer._worker) renderer._worker.terminate();
                } catch (e) {
                    console.warn('[SimplePlayer] ASS worker terminate failed (' + label + '):', e);
                }
            }
        }

        async loadJassub() {
            if (window.JASSUB) return;
            // JASSUB 2 ships as ES modules (see lib/jassub/README.md); the module
            // namespace keeps the `JASSUB.default` shape used below.
            window.JASSUB = await import(JASSUB_BASE + 'jassub.js');
        }

        async initAssSubtitle(trackId) {
            const p = this.player;
            // Atomic with teardown: rapid re-selection (EN -> RU -> EN) chains
            // behind any in-flight destroy instead of interleaving with it.
            // The teardown runs inline (not via destroyAssSubtitle, which would
            // wait on this same chain and deadlock).
            const run = () => this._initAssSubtitleInner(trackId);
            p._assChain = (p._assChain || Promise.resolve()).then(run, run).catch(err => console.error('[Subtitles] ASS chain failed', err));
            return p._assChain;
        }

        async _initAssSubtitleInner(trackId) {
            const p = this.player;
            dbg('[SimplePlayer] Initializing ASS subtitle for track:', trackId);
            // Clear any stale Firefox overlay so a previous native-track cue can't linger.
            try { const ov = (p.container ? p.container.querySelector('#firefox-subtitle-overlay') : null); if (ov) { ov.innerHTML = ''; ov.classList.remove('active'); } } catch (e) { console.warn('[SimplePlayer] Firefox overlay clear failed:', e); }
            // Inline teardown: this already runs inside the serialized chain, so
            // awaiting the previous renderer here guarantees it is fully gone
            // (worker terminated, canvas released) before the new one starts.
            const stale = p.jassubRenderer;
            p.jassubRenderer = null;
            if (stale) {
                await this._destroyRenderer(stale, 'reinit');
            }
            // A chained destroyAssSubtitle() queued while this init was fetching
            // may have cleared the slot; the chain order guarantees it already ran.
            try {
                await this.loadJassub();
                const res = await fetch(`/api/video/subtitles/track/${trackId}/raw`);
                if (!res.ok) {
                    console.error('[SimplePlayer] Failed to fetch raw subtitle:', res.status);
                    return;
                }
                let content = await res.text();

                // Apply user's saved style preferences (font, size, color) to ASS content
                let savedStyle = {};
                try {
                    savedStyle = JSON.parse(localStorage.getItem('jmedia_subtitle_style') || '{}');
                } catch (e) {
                    console.warn('[SimplePlayer] Ignoring unreadable subtitle style settings', e);
                }
                // ASS carries its own [V4+ Styles] block, so "the same style" has to be
                // written into the script: the configured family, size and colour are
                // applied to every Style line (the defaults match the WebVTT style).
                content = this.applyStyleToAssContent(content, savedStyle);

                // Drop any stale canvas so a previously rendered language can never linger
                // under the new renderer (Firefox in particular kept the old frame).
                const staleCanvas = (p.container ? p.container.querySelector('#assCanvas') : null);
                if (staleCanvas) {
                    try { const ctx = staleCanvas.getContext('2d'); if (ctx) ctx.clearRect(0, 0, staleCanvas.width, staleCanvas.height); } catch (e) { console.warn('[SimplePlayer] Canvas clear failed:', e); }
                    staleCanvas.remove();
                }
                const wrapper = p.container.querySelector('.video-wrapper');
                const canvas = document.createElement('canvas');
                canvas.id = 'assCanvas';
                canvas.className = 'ass-canvas';
                (wrapper || p.container).appendChild(canvas);

                const userCorrection = readSubtitleCorrection();
                // JASSUB adds timeOffset to mediaTime, while the user-facing
                // correction contract is positive = later. Subtract it so the
                // ASS/SSA direction matches the server-shifted WebVTT tracks.
                const totalOffset = (p.streamStartOffset || 0) - userCorrection;

                // JASSUB matches defaultFont against the *internal* family name of
                // the bundled woff2 (Liberation Sans), not against the key in
                // availableFonts. Pointing it at an alias left libass with no
                // fallback ("failed to find any fallback with glyph 0x0"), so this
                // stays the real name.
                const fontUrl = JASSUB_BASE + 'default.woff2';
                const availableFonts = { 'liberation sans': fontUrl };

                // JASSUB 2 has two worker files: workerUrl is its renderer worker,
                // wasm(Worker)Url the libass WebAssembly and its glue. Passing the glue
                // as workerUrl (as before) left `ready` unresolved forever. defaultFont
                // is a font NAME (the file goes in availableFonts) and timeOffset is
                // in seconds - it is added to the video's mediaTime.
                p.jassubRenderer = new JASSUB.default({
                    video: p.video,
                    canvas: canvas,
                    subContent: content,
                    workerUrl: JASSUB_BASE + 'worker/worker.js',
                    // Static .wasm is served by Vert.x as application/octet-stream
                    // (no MimeMapping entry) and WebAssembly.instantiateStreaming
                    // rejects it. /wasm/ serves the same files with the correct type.
                    wasmUrl: '/wasm/jassub-worker.wasm',
                    wasmWorkerUrl: JASSUB_BASE + 'wasm/jassub-worker.js',
                    modernWasmUrl: '/wasm/jassub-worker-modern.wasm',
                    modernWasmWorkerUrl: JASSUB_BASE + 'wasm/jassub-worker-modern.js',
                    availableFonts: availableFonts,
                    defaultFont: 'liberation sans',
                    // Local fonts only (with permission); never fetch from Google Fonts.
                    queryFonts: 'local',
                    timeOffset: totalOffset,
                    prescaleFactor: 1.0,
                    prescaleHeightLimit: 1080,
                    maxRenderHeight: 2160,
                    debug: false
                });

                dbg('[SimplePlayer] JASSUB renderer initialized');
                // Force an initial render even when the video is paused (autoplay blocked):
                // requestVideoFrameCallback only fires during playback, so without this
                // subtitles stay invisible until the user interacts (seek/play).\
                try {
                    p.jassubRenderer.ready.then(() => {
                        if (p._destroyed || !p.jassubRenderer) return;
                        const data = { mediaTime: p.video.currentTime || 0,
                            width: p.video.videoWidth || 1280,
                            height: p.video.videoHeight || 720 };
                        try { p.jassubRenderer.manualRender(data); } catch (e) {
                            console.warn('[SimplePlayer] initial JASSUB render failed:', e);
                        }
                    });
                } catch (e) {
                    console.warn('[SimplePlayer] JASSUB ready hook failed:', e);
                }
                p.lastSelectedTrackId = trackId;
                // Record what this renderer was built for, so a seek that keeps the
                // same stream origin can skip the rebuild (see rebuildNeededForSeek).
                this._lastSubtitleBuildKey = this._subtitleBuildKey();
            } catch (e) {
                console.error('[SimplePlayer] ASS subtitle init failed:', e);
            }
        }

        hexToAssColor(hex) {
            // Accept only #rgb/#rrggbb; anything else falls back to white instead of
            // writing "&H00NANNANNAN" into every Style line (which libass then
            // rejects, silently losing the whole style block).
            const value = typeof hex === 'string' ? hex.trim() : '';
            const match = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(value);
            if (!match) {
                console.warn('[Subtitles] Ignoring invalid subtitle colour, using white:', hex);
                return '&H00FFFFFF';
            }
            const digits = match[1].length === 3
                ? match[1].split('').map(c => c + c).join('')
                : match[1];
            const r = parseInt(digits.slice(0, 2), 16);
            const g = parseInt(digits.slice(2, 4), 16);
            const b = parseInt(digits.slice(4, 6), 16);
            return '&H00' +
                b.toString(16).padStart(2, '0').toUpperCase() +
                g.toString(16).padStart(2, '0').toUpperCase() +
                r.toString(16).padStart(2, '0').toUpperCase();
        }

        /**
         * The family written into the ASS style. This must NOT equal defaultFont:
         * JASSUB only loads the bundled fallback when libass asks for a different
         * family, so requesting "liberation sans" directly left it with no font at
         * all ("failed to find any fallback with glyph 0x0"). A distinct name
         * triggers the substitution, which then resolves to Liberation Sans.
         */
        assFontName(style) {
            const raw = (style && style.font) || "'Segoe UI'";
            return raw.replace(/['"]/g, '').split(',')[0].trim().toLowerCase();
        }

        /**
         * Resolve the script's PlayResY using libass's fallback rules.
         * ASS Fontsize (and inline \fs tags) are expressed in PlayResY units;
         * libass scales them to the render height. Assuming 720 when PlayResY is
         * missing is wrong for 384x288 scripts (e.g. common SRT conversions).
         */
        assPlayResY(content) {
            const text = String(content || '');
            const resXMatch = /^\s*PlayResX\s*:\s*([0-9]+(?:\.[0-9]+)?)/im.exec(text);
            const resYMatch = /^\s*PlayResY\s*:\s*([0-9]+(?:\.[0-9]+)?)/im.exec(text);
            const resX = resXMatch ? parseFloat(resXMatch[1]) : 0;
            const resY = resYMatch ? parseFloat(resYMatch[1]) : 0;
            if (Number.isFinite(resY) && resY > 0) return resY;
            if (Number.isFinite(resX) && resX > 0) {
                // Match libass: legacy PlayResX=1280 without PlayResY means 1024;
                // otherwise 4:3 height derived from the width.
                if (Math.floor(resX) === 1280) return 1024;
                return Math.max(1, Math.floor(resX * 3 / 4));
            }
            return 288;
        }

        /** Convert a user setting (px at 720p height) to ASS PlayResY units. */
        assFontSizeForStyle(userSize, playResY) {
            const safeUserSize = Number.isFinite(userSize)
                ? Math.max(8, Math.min(200, userSize))
                : 20;
            const resY = Number.isFinite(playResY) && playResY > 0 ? playResY : 288;
            const scaled = safeUserSize * (resY / ASS_REFERENCE_HEIGHT);
            // ASS Fontsize spec limit is 511; keep one decimal for scripts whose
            // PlayResY does not divide evenly (e.g. 1076 -> 29.9).
            return Math.max(1, Math.min(511, Math.round(scaled * 10) / 10));
        }

        applyStyleToAssContent(content, style) {
            // ASS style lines are comma-separated: a stray comma in size/font would
            // shift every following field. Clamp and sanitise both before writing.
            const rawSize = Number(style && style.size);
            const userSize = Number.isFinite(rawSize) ? rawSize : 20;
            const fontSize = this.assFontSizeForStyle(userSize, this.assPlayResY(content));
            const colorHex = style && style.color ? style.color : '#ffffff';
            const assColor = this.hexToAssColor(colorHex);
            const fontName = this.assFontName(style).replace(/[,\r\n]/g, '').trim() || 'arial';

            return content.replace(/^(Style:\s*[^,]*),([^,]*),([^,]*),([^,]*),/gm,
                (match, prefix) => {
                    return `${prefix},${fontName},${fontSize},${assColor},`;
                }
            );
        }

        reapplyAssStyles() {
            const p = this.player;
            if (p && p.jassubRenderer && p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off') {
                dbg('[SimplePlayer] Reapplying ASS subtitle styles');
                this.initAssSubtitle(p.lastSelectedTrackId);
            }
        }

        /**
         * Identity of the subtitle surface currently built for this stream: the
         * <track> src carries ?start=, and the JASSUB renderer fixes its timeOffset
         * at construction, so both are derived from these values. A seek only needs
         * a rebuild when one of them changed.
         */
        _subtitleBuildKey() {
            const p = this.player;
            const correction = readSubtitleCorrection();
            return [
                p.lastSelectedTrackId == null ? '' : String(p.lastSelectedTrackId),
                (Number(p.streamStartOffset) || 0).toFixed(2),
                p._streamOriginAuthoritative ? 'exact' : 'snap',
                String(correction)
            ].join('|');
        }

        /** True when a seek changed the offset/track the active subtitle was built for. */
        rebuildNeededForSeek() {
            const p = this.player;
            if (!p.lastSelectedTrackId || p.lastSelectedTrackId === 'off') return false;
            return this._lastSubtitleBuildKey !== this._subtitleBuildKey();
        }

        async loadSubtitles(keepMenuOpen = false) {
            const p = this.player;
            // Several callers can overlap (metadata, every seek, the restore retry
            // interval, preload). Without a generation guard an older response can
            // rebuild the menu after a newer one - or after a video switch - leaving the
            // previous video's tracks on screen.
            const gen = (p._subtitleLoadGen = (p._subtitleLoadGen || 0) + 1);
            try {
                dbg('[SimplePlayer] Loading subtitles for video:', p.videoId);
                let tracks;
                let preferredTrackId = null;
                let perVideoTrackId = null;
                let preferredTrackOff = false;
                let preferenceResolved = false;
                if (window.SubtitleApi && typeof window.SubtitleApi.getTracksResponse === 'function') {
                    const response = await window.SubtitleApi.getTracksResponse(p.videoId);
                    if (gen !== p._subtitleLoadGen) {
                        dbg('[SimplePlayer] Subtitle payload superseded by a newer load');
                        return;
                    }
                    tracks = (response && response.tracks) || [];
                    preferredTrackId = (response && response.preferredTrackId != null) ? response.preferredTrackId : null;
                    perVideoTrackId = (response && response.perVideoTrackId != null) ? response.perVideoTrackId : null;
                    preferredTrackOff = !!(response && response.preferredTrackOff);
                    preferenceResolved = true;
                } else if (window.SubtitleApi) {
                    tracks = await window.SubtitleApi.getTracks(p.videoId);
                } else {
                    warnSubtitleApiOnce();
                    const tracksRes = await fetch(`/api/video/subtitles/${p.videoId}`, { credentials: 'same-origin' });
                    if (gen !== p._subtitleLoadGen) {
                        dbg('[SimplePlayer] Subtitle response superseded by a newer load');
                        return;
                    }
                    if (!tracksRes.ok) {
                        console.error('[SimplePlayer] Subtitle API error:', tracksRes.status);
                        return;
                    }
                    const tracksData = await tracksRes.json();
                    if (gen !== p._subtitleLoadGen) {
                        dbg('[SimplePlayer] Subtitle payload superseded by a newer load');
                        return;
                    }
                    dbg('[SimplePlayer] Subtitle response:', tracksData);
                    tracks = tracksData.tracks || tracksData.data || [];
                    preferredTrackId = (tracksData && tracksData.preferredTrackId != null) ? tracksData.preferredTrackId : null;
                    perVideoTrackId = (tracksData && tracksData.perVideoTrackId != null) ? tracksData.perVideoTrackId : null;
                    preferredTrackOff = !!(tracksData && tracksData.preferredTrackOff);
                    preferenceResolved = true;
                }
                if (gen !== p._subtitleLoadGen) {
                    dbg('[SimplePlayer] Subtitle payload superseded by a newer load');
                    return;
                }
                dbg('[SimplePlayer] Subtitle response:', tracks);
                dbg('[SimplePlayer] Found tracks:', tracks.length);

                const list = p.container.querySelector('#subtitleList');
                if (!list) {
                    console.error('[SimplePlayer] Subtitle list element not found');
                    return;
                }

                const offOption = list.querySelector('#sub-off');
                if (offOption) {
                    list.querySelectorAll('.subtitle-option:not(#sub-off)').forEach(el => el.remove());
                    offOption.onclick = (e) => {
                        e.stopPropagation();
                        this.turnOffSubtitles(!p._subtitleAutoSelecting);
                        p.container.querySelectorAll('.subtitle-option').forEach(el => el.classList.remove('active'));
                        offOption.classList.add('active');
                        p.subtitleMenu.classList.remove('active');
                    };
                }

                tracks.forEach(t => {
                    const opt = document.createElement('div');
                    opt.className = 'subtitle-option';
                    // Focusable "button" for keyboard/screen-reader users; the
                    // delegated handler in EventBinder turns Enter/Space into click().
                    opt.setAttribute('role', 'button');
                    opt.setAttribute('tabindex', '0');
                    opt.setAttribute('data-id', t.id);
                    opt.innerText = `${t.displayName || t.filename} (${t.isEmbedded ? 'Embedded' : 'External'})`;
                    opt.onclick = (e) => {
                        e.stopPropagation();
                        dbg('[SimplePlayer] Selecting subtitle:', t);

                        this.destroyAssSubtitle();

                        // Apple platforms need the <track> element too: their
                        // textTracks list is populated from it, so the previous
                        // "toggle modes only" branch had no element to enable, and
                        // every subtitle selection there silently did nothing.
                        this._clearSubtitleTracks();

                        if (t.id !== 'off') {
                            const isAss = t.format === 'ass' || t.format === 'ssa';
                            // ASS/SSA are drawn by JASSUB on desktop; iOS keeps the
                            // server's WebVTT conversion (native fullscreen shows text
                            // tracks, never a canvas overlay).
                            const useAssCanvas = isAss && !p.utils.isIOS() && this.assCanvasEnabled() && !p._pipActive;
                            if (useAssCanvas) {
                                this.initAssSubtitle(t.id);
                            } else {
                                const track = this._buildTrackElement(t);
                                p.video.appendChild(track);
                                    // The <track> now carries this stream's ?start=.
                                    this._lastSubtitleBuildKey = this._subtitleBuildKey();

                                    const capturedVideoId = p.videoId;
                                    let setupAttempts = 0;
                                    const MAX_SETUP_ATTEMPTS = 25;
                                    let setupWarned = false;
                                    const scheduleSetup = (delay) => {
                                        if (p._destroyed) return;
                                        if (p.videoId !== capturedVideoId) return;
                                        if (setupAttempts >= MAX_SETUP_ATTEMPTS) {
                                            if (!setupWarned) {
                                                setupWarned = true;
                                                console.warn('[SimplePlayer] Subtitle track setup exceeded max attempts (' + MAX_SETUP_ATTEMPTS + '), stopping');
                                            }
                                            return;
                                        }
                                        setupAttempts++;
                                        p._setupTrackTimer = setTimeout(setupTrack, delay);
                                    };
                                    const setupTrack = () => {
                                        if (p._destroyed) return;
                                        if (p.videoId !== capturedVideoId) return;
                                        const tracksArr = Array.from(p.video.textTracks || []);
                                        dbg('[SimplePlayer] Available textTracks:', tracksArr.map(tr => ({ label: tr.label, mode: tr.mode, kind: tr.kind })));

                                        // Match by the appended <track> element's id (unique per subtitle id) so two
                                        // tracks sharing a displayName (e.g. "Español" vs "Español (LATAM)") resolve to
                                        // the exact track the user clicked. Fall back to label matching if the element's
                                        // textTrack isn't exposed yet.
                                        let textTrack = Array.from(p.video.querySelectorAll('track')).find(el => el.id === 'subtitle-track-' + t.id)?.track;

                                        if (!textTrack) {
                                            textTrack = tracksArr.find(tr => tr.label === (t.displayName || 'Subtitle'));
                                        }

                                        if (!textTrack) {
                                            textTrack = tracksArr.find(tr => tr.kind === 'subtitles' && tr.mode !== 'disabled');
                                        }

                                        if (textTrack) {
                                            dbg('[SimplePlayer] Setting textTrack to showing:', textTrack.label);
                                            textTrack.mode = 'showing';

                                            const updateFF = () => {
                                                if (window.subtitleManager && /Firefox/i.test(navigator.userAgent)) {
                                                    const activeCues = textTrack.activeCues;
                                                    const overlay = (p.container ? p.container.querySelector('#firefox-subtitle-overlay') : null);
                                                    if (overlay) {
                                                        if (activeCues && activeCues.length > 0) {
                                                            // Cue payload is untrusted (downloaded/AI subtitles).
                                                            // textContent + tag stripping: never parse it as HTML.
                                                            overlay.textContent = Array.from(activeCues)
                                                                .map(c => String(c.text || '').replace(/<[^>]*>/g, ''))
                                                                .join('\n');
                                                            overlay.classList.add('active');
                                                        } else {
                                                            overlay.classList.remove('active');
                                                        }
                                                    }
                                                }
                                            };

                                            textTrack.oncuechange = (e) => {
                                                updateFF();
                                                if (textTrack.activeCues && textTrack.activeCues.length > 0) {
                                                    dbg('[SimplePlayer] Active cues:', Array.from(textTrack.activeCues).map(c => c.text));
                                                }
                                            };

                                            updateFF();
                                        } else {
                                            dbg('[SimplePlayer] TextTrack not found yet, retrying... Available:', tracksArr.length);
                                            scheduleSetup(200);
                                        }
                                    };

                                    track.addEventListener('load', () => {
                                        dbg('[SimplePlayer] Track element loaded');
                                        scheduleSetup(100);
                                    });

                                    track.addEventListener('error', (err) => {
                                        console.error('[SimplePlayer] Track load error:', err);
                                    });

                                    scheduleSetup(500);
                                }
                            } else {
                                dbg('[SimplePlayer] Subtitles turned OFF');
                            }

                        p.container.querySelectorAll('.subtitle-option').forEach(el => el.classList.remove('active'));
                        opt.classList.add('active');
                        if (!keepMenuOpen) p.subtitleMenu.classList.remove('active');

                        if (!p._subtitleAutoSelecting) {
                            try {
                                localStorage.setItem('jmedia_last_track_' + p.videoId, t.id);
                            } catch (e) {
                                console.warn('[SimplePlayer] Could not persist selected subtitle track:', e);
                            }
                            this._saveSubtitleChoice(p, t.id, t);
                        }

                        // The canonical "active track" used by loadSubtitles() to
                        // re-select on a rebuild (seek/quality) and by the seek path.
                        // Remember the language as a fallback hint when ids are per-video.
                        try {
                            const lang = (t.languageCode || t.language || '').toLowerCase();
                            if (lang) sessionStorage.setItem('jmedia_global_subtitle_lang', lang);
                        } catch (e) {
                            dbg('[SimplePlayer] Could not record the subtitle language:', e);
                        }
                        p.lastSelectedTrackId = t.id;
                        p._activeSubtitleTrack = t;
                    };
                    list.appendChild(opt);
                });

                const normalizedLang = (value) => String(value || '').trim().toLowerCase().split('-')[0];
                const findTrack = (value) => {
                    if (value == null) return null;
                    return tracks.find(t => String(t.id) === String(value)) || null;
                };
                const explicitRequest = p._explicitSubtitleRequest != null ? String(p._explicitSubtitleRequest) : null;
                p._explicitSubtitleRequest = null;
                let localSaved = null;
                try {
                    localSaved = localStorage.getItem('jmedia_last_track_' + p.videoId);
                } catch (e) {
                    dbg('[SimplePlayer] Could not read local subtitle preference:', e);
                }

                let targetTrack = null;
                let targetOff = false;
                if (explicitRequest === 'off') {
                    targetOff = true;
                } else if (explicitRequest) {
                    targetTrack = findTrack(explicitRequest);
                    if (!targetTrack) targetOff = true;
                } else if (preferredTrackOff) {
                    targetOff = true;
                } else if (perVideoTrackId != null && String(perVideoTrackId) !== '0') {
                    targetTrack = findTrack(perVideoTrackId);
                } else if (localSaved && localSaved !== 'off') {
                    targetTrack = findTrack(localSaved);
                } else if (localSaved === 'off') {
                    targetOff = true;
                } else if (preferredTrackId != null && String(preferredTrackId) !== '0') {
                    targetTrack = findTrack(preferredTrackId);
                } else if (p.lastSelectedTrackId != null && p.lastSelectedTrackId !== 'off') {
                    targetTrack = findTrack(p.lastSelectedTrackId);
                }

                // Compatibility fallback for legacy pages/API failures where only
                // the previous language hint exists.
                if (!targetTrack && !targetOff && !preferenceResolved) {
                    try {
                        const wanted = normalizedLang(sessionStorage.getItem('jmedia_global_subtitle_lang'));
                        if (wanted) {
                            targetTrack = tracks.find(t => normalizedLang(t.languageCode || t.language) === wanted) || null;
                        }
                    } catch (e) {
                        dbg('[SimplePlayer] Could not read the subtitle language hint:', e);
                    }
                }

                // Explicit selectSubtitle() requests behave like user choices;
                // automatic selections must not write preferences back to the server.
                p._subtitleAutoSelecting = !explicitRequest;
                try {
                    if (targetOff || !targetTrack) {
                        if (offOption) offOption.click();
                        else this.turnOffSubtitles(false);
                    } else {
                        const targetOpt = list.querySelector('.subtitle-option[data-id="' + targetTrack.id + '"]');
                        if (targetOpt) targetOpt.click();
                        else if (offOption) offOption.click();
                    }
                } finally {
                    p._subtitleAutoSelecting = false;
                }

                sessionStorage.removeItem('jmedia_global_subtitle_track');
            } catch (e) { console.error('Subtitle load failed', e); }
        }

        _removePipFallbackTrack() {
            const p = this.player;
            if (!p || !p.video) return;
            p.video.querySelectorAll('track[data-pip-fallback="1"]').forEach((el) => {
                try {
                    if (el.track) el.track.mode = 'disabled';
                } catch (e) {
                    console.warn('[SimplePlayer] Could not disable fallback subtitle track:', e);
                }
                el.remove();
            });
        }

        _showPipFallbackTrack(trackEl, attempt) {
            const p = this.player;
            if (!p || !p.video || !trackEl || !trackEl.isConnected) return;
            if (trackEl.track) {
                trackEl.track.mode = 'showing';
                return;
            }
            if ((attempt || 0) < 20) {
                setTimeout(() => this._showPipFallbackTrack(trackEl, (attempt || 0) + 1), 150);
            }
        }

        /**
         * Picture-in-Picture only shows the video element's native text tracks.
         * JASSUB's ASS canvas and the Firefox DOM overlay are invisible there, so
         * for PiP we temporarily switch to a native WebVTT <track> (the server
         * converts ASS/SSA tracks to WebVTT) and hide the Firefox overlay mode.
         */
        syncForPictureInPicture() {
            const p = this.player;
            if (!p || !p.video || p._pipActive) return;
            p._pipActive = true;
            if (/Firefox/i.test(navigator.userAgent) && document.body.classList.contains('firefox-subtitle-mode')) {
                p._pipHadFirefoxMode = true;
                document.body.classList.remove('firefox-subtitle-mode');
                const overlay = p.container ? p.container.querySelector('#firefox-subtitle-overlay') : null;
                if (overlay) overlay.classList.remove('active');
            }
            const active = p._activeSubtitleTrack;
            const isOff = !p.lastSelectedTrackId || p.lastSelectedTrackId === 'off' || !active;
            if (isOff) return;
            const isAss = active.format === 'ass' || active.format === 'ssa';
            if (!isAss) return;
            const canvas = p.container ? p.container.querySelector('#assCanvas') : null;
            if (canvas) canvas.style.display = 'none';
            this._removePipFallbackTrack();
            const track = this._buildTrackElement(active);
            track.setAttribute('data-pip-fallback', '1');
            p.video.appendChild(track);
            track.addEventListener('load', () => setTimeout(() => this._showPipFallbackTrack(track, 0), 60));
            setTimeout(() => this._showPipFallbackTrack(track, 0), 500);
        }

        restoreAfterPictureInPicture() {
            const p = this.player;
            if (!p || !p.video || !p._pipActive) return;
            p._pipActive = false;
            this._removePipFallbackTrack();
            if (p._pipHadFirefoxMode) {
                p._pipHadFirefoxMode = false;
                document.body.classList.add('firefox-subtitle-mode');
                const overlay = p.container ? p.container.querySelector('#firefox-subtitle-overlay') : null;
                if (overlay && p.video.textTracks) {
                    const texts = [];
                    for (let i = 0; i < p.video.textTracks.length; i++) {
                        const tr = p.video.textTracks[i];
                        if (tr.mode === 'showing' && tr.activeCues) {
                            for (let j = 0; j < tr.activeCues.length; j++) {
                                const text = tr.activeCues[j].text;
                                if (text) texts.push(String(text).replace(/<[^>]*>/g, ''));
                            }
                        }
                    }
                    if (texts.length) {
                        overlay.textContent = texts.join('\n');
                        overlay.classList.add('active');
                    } else {
                        overlay.classList.remove('active');
                    }
                }
            }
            const active = p._activeSubtitleTrack;
            const isAss = active && (active.format === 'ass' || active.format === 'ssa');
            const canvas = p.container ? p.container.querySelector('#assCanvas') : null;
            if (isAss && this.assCanvasEnabled() && !p.utils.isIOS()) {
                if (p.jassubRenderer) {
                    if (canvas) canvas.style.display = '';
                    try {
                        if (typeof p.jassubRenderer.resize === 'function') p.jassubRenderer.resize();
                    } catch (e) {
                        console.warn('[SimplePlayer] JASSUB resize after PiP failed:', e);
                    }
                } else {
                    // The ASS track was selected while PiP was active (native
                    // WebVTT fallback); rebuild the JASSUB canvas renderer.
                    this._clearSubtitleTracks();
                    this.initAssSubtitle(active.id);
                }
            } else if (canvas) {
                canvas.style.display = '';
            }
        }

        syncForNativeFullscreen() {
            const p = this.player;
            if (p.jassubRenderer) {
                dbg('[SimplePlayer] Hiding ASS overlay for native fullscreen');
                const canvas = (p.container ? p.container.querySelector('#assCanvas') : null);
                if (canvas) canvas.style.display = 'none';
            }

            // Only show the selected subtitle track during native fullscreen
            if (p.video && p.video.textTracks) {
                for (let i = 0; i < p.video.textTracks.length; i++) {
                    const track = p.video.textTracks[i];
                    if (track.mode === 'hidden') continue;
                    const trackEl = p.video.querySelector(`track[id="subtitle-track-${p.lastSelectedTrackId}"]`);
                    const isSelected = trackEl && (track === trackEl.track || (trackEl.track == null && track.label === trackEl.label));
                    track.mode = isSelected ? 'showing' : 'hidden';
                }
            }
        }

        restoreAfterFullscreen() {
            const p = this.player;
            if (p.jassubRenderer) {
                dbg('[SimplePlayer] Restoring ASS overlay after fullscreen');
                const canvas = (p.container ? p.container.querySelector('#assCanvas') : null);
                if (canvas) {
                    canvas.style.display = '';
                    const parent = canvas.parentNode;
                    const videoWrapper = p.container.querySelector('.video-wrapper');
                    if (videoWrapper && parent !== videoWrapper) {
                        videoWrapper.appendChild(canvas);
                    }
                }
                p.jassubRenderer.resize();
            }

            // Restore subtitle track selection after fullscreen
            if (p.video && p.video.textTracks && p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off') {
                for (let i = 0; i < p.video.textTracks.length; i++) {
                    const track = p.video.textTracks[i];
                    const trackEl = p.video.querySelector(`track[id="subtitle-track-${p.lastSelectedTrackId}"]`);
                    const isSelected = trackEl && (track === trackEl.track || (trackEl.track == null && track.label === trackEl.label));
                    track.mode = isSelected ? 'showing' : 'hidden';
                }
            }

            if (p.lastSelectedTrackId && p.lastSelectedTrackId !== 'off' && window.subtitleManager) {
                setTimeout(() => window.subtitleManager.applyGlobalStyle(window.subtitleManager.getStyle()), 300);
            }
        }
    };

    window.reapplyAssSubtitleStyles = function() {
        const p = window.currentPlayerInstance;
        if (p && p.subtitleController && typeof p.subtitleController.reapplyAssStyles === 'function') {
            p.subtitleController.reapplyAssStyles();
        }
    };
})(window);
