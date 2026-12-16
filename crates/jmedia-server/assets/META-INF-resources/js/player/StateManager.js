(function(window) {
    'use strict';
    // Logging gate: verbose player tracing is off unless localStorage.jmedia_debug
    // is "1". warn/error stay unconditional so real failures are never hidden.
    const JMEDIA_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const dbg = JMEDIA_DEBUG ? console.log.bind(console) : function () {};

    window.PlayerStateManager = class {
        constructor(player) {
            this.player = player;
        }

        initState() {
            const p = this.player;

            // Same resolution order as the rest of the app (simple-player swap path
            // uses dataset -> global -> localStorage). Using only localStorage here
            // produced a '..._null' key when the profile came from the global, so the
            // saved volume was read/written under two different keys.
            p.profileId = p.container.dataset.profileId || window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            p.deviceToken = sessionStorage.getItem('jmedia_device_token');
            if (!p.deviceToken) {
                p.deviceToken = (crypto.randomUUID && crypto.randomUUID()) || 'xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx'.replace(/[xy]/g, c => {
                    const r = (Math.random() * 16) | 0;
                    const v = c === 'x' ? r : (r & 0x3) | 0x8;
                    return v.toString(16);
                });
                sessionStorage.setItem('jmedia_device_token', p.deviceToken);
            }
            p.volumeKey = 'jmedia_video_volume_' + p.profileId;
            p.muteKey = 'jmedia_video_mute_' + p.profileId;
            p.userActiveTimeout = null;
            p.isIOSNativeFullscreen = false;
            // Quality is a per-profile preference: it used to reset to "Source" on
            // every page load, so a viewer on a metered link re-picked it constantly.
            p._preferredQuality = parseInt(localStorage.getItem('jmedia_video_quality_' + p.profileId) || '0', 10) || 0;
            // Last quality that actually played. A switch only overwrites the stored
            // preference once its stream starts, and reverts here if it never does.
            p._qualityPersisted = p._preferredQuality;
            p._qualitySwitchPending = null;
            p._previousQuality = 0;
            p._qualitySwitching = false;
            p._hasPlayedData = false;
            p._destroyed = false;

            // data-duration is Video.duration, which the entity documents as
            // milliseconds. The old "> 5000" heuristic misread every clip shorter
            // than 5 s (3000 ms became 50 minutes) for no recorded reason; the
            // element's own duration corrects any bad value on loadedmetadata.
            const rawDur = parseFloat(p.container.dataset.duration || 0);
            p.totalDuration = Number.isFinite(rawDur) && rawDur > 0 ? rawDur / 1000 : 0;

            p.state = {
                playing: false,
                volume: parseFloat(localStorage.getItem(p.volumeKey) || '0.7'),
                muted: localStorage.getItem(p.muteKey) === 'true',
                playbackRate: 1
            };

            p.currentAudioTrackIndex = null;

            p.markers = {
                introStart: parseFloat(p.container.dataset.introStart || 0),
                introEnd: parseFloat(p.container.dataset.introEnd || 0),
                outroStart: parseFloat(p.container.dataset.outroStart || 0),
                outroEnd: parseFloat(p.container.dataset.outroEnd || 0),
                recapStart: parseFloat(p.container.dataset.recapStart || 0),
                recapEnd: parseFloat(p.container.dataset.recapEnd || 0)
            };

            p.originalMarkers = { ...p.markers };

            p.markerSources = {
                introStart: 'FILE',
                introEnd: 'FILE',
                outroStart: 'FILE',
                outroEnd: 'FILE',
                recapStart: 'FILE',
                recapEnd: 'FILE'
            };

            p.autoSkipIntro = p.container.dataset.autoSkipIntro === 'true';
            p.autoSkipRecap = p.container.dataset.autoSkipRecap === 'true';
            p.autoSkipOutro = p.container.dataset.autoSkipOutro === 'true';
            p._autoSkipUndoTime = 0;
            p._autoSkipSection = null;
            p._autoSkipTimer = null;
            p._isUndoing = false;
            // Sections already auto-skipped for this playback session. A seek rebuild
            // can park the clock just before the marker end (keyframe origin), which
            // used to re-trigger the same skip on every guard expiry and leave the
            // episode frozen right after the intro.
            p._autoSkippedSections = new Set();

            p.storyboard = { metadata: null, loaded: false };

            const videoTrack = localStorage.getItem('jmedia_last_track_' + p.videoId);
            const globalTrack = sessionStorage.getItem('jmedia_global_subtitle_track');
            p.lastSelectedTrackId = videoTrack || globalTrack;

            p.preferredAudioLanguage = p.container.dataset.preferredAudioLanguage || null;
            p.defaultAudioTrackId = p.container.dataset.defaultAudioTrackId || null;

            p.initialResumeTime = parseFloat(p.container.dataset.startTime || 0);
        }

        applyAudioPreference() {
            const p = this.player;
            const videoId = p.videoId;
            if (!videoId) return;
            // The deferred retry below can fire long after teardown; switching audio
            // on a destroyed player re-inits the stream (audio after close).
            if (p._isAlive && !p._isAlive()) return;

            const savedTrack = localStorage.getItem('jmedia_audio_track_' + videoId);
            let trackId = savedTrack;
            let isDefault = false;

            if (savedTrack === 'default') {
                isDefault = true;
                dbg('[SimplePlayer] Found saved track in localStorage:', savedTrack);
            } else if (!trackId && p.defaultAudioTrackId) {
                trackId = p.defaultAudioTrackId;
                dbg('[SimplePlayer] Using defaultAudioTrackId:', trackId);
            }

            if (!trackId) {
                trackId = this._selectBestAudioTrackId();
                if (!trackId) return;
                dbg('[SimplePlayer] Using auto-selected audio track:', trackId);
            }

            // 'default' needs no track-list resolution — apply immediately.
            if (isDefault) {
                if (p.setAudioTrack) p.setAudioTrack('default');
                p.currentAudioTrackIndex = null;
                dbg('[SimplePlayer] Applied audio preference: default');
                this._syncSelectorUI('default');
                return;
            }

            // The DB track list (window.availableAudioTracks) is the source of
            // truth for ffprobe index resolution. If it hasn't loaded yet,
            // defer and retry after loadTracks completes instead of misusing
            // the raw DB id as a stream index.
            if (!window.availableAudioTracks || window.availableAudioTracks.length === 0) {
                const selector = window.__audioTrackSelectorInstance;
                const stillLoading = selector && selector._tracksLoadingPromise;
                if (stillLoading) {
                    this._audioPrefRetries = (this._audioPrefRetries || 0) + 1;
                    if (this._audioPrefRetries <= 50) {
                        // Pin the video: this retry belongs to the track preference of
                        // the episode that scheduled it, not to whatever plays next.
                        setTimeout(() => {
                            if (p.videoId !== videoId) return;
                            this.applyAudioPreference();
                        }, 100);
                        return;
                    }
                    console.warn('[SimplePlayer] Audio tracks never loaded; skipping audio preference', trackId);
                    return;
                }
                console.warn('[SimplePlayer] No audio tracks available; skipping audio preference', trackId);
                return;
            }
            this._audioPrefRetries = 0;

            // A file with a single audio track needs no explicit selection. Sending
            // ?audioTrack=N makes the server skip its direct-file path: servesRawFile
            // refuses any request with audioTrackIndex >= 0, so every single-audio
            // faststart MP4 was remuxed through FFmpeg instead of being served as a
            // plain range. Recording no index here keeps the raw path available.
            const trackList = window.availableAudioTracks || [];
            const activeTracks = trackList.filter(function (t) { return t.isActive !== false; });
            if (activeTracks.length <= 1) {
                p.currentAudioTrackIndex = null;
                this._syncSelectorUI(trackId);
                dbg('[SimplePlayer] Single audio track: no explicit selection needed');
                return;
            }

            const trackToApply = this._resolveTrackIndex(trackId);
            if (trackToApply !== null && !isNaN(trackToApply)) {
                if (p.switchAudioTrack) {
                    p.switchAudioTrack(trackToApply);
                } else {
                    console.warn('[SimplePlayer] switchAudioTrack unavailable; cannot apply audio track', trackToApply);
                }
                p.currentAudioTrackIndex = trackToApply;
                dbg('[SimplePlayer] Applied audio preference:', trackToApply);
                this._syncSelectorUI(trackId);
            } else {
                console.warn('[SimplePlayer] Could not resolve audio track to ffprobe index:', trackId);
            }
        }

        _syncSelectorUI(trackId) {
            const selector = window.__audioTrackSelectorInstance;
            if (!selector) return;
            selector.currentTrackId = trackId;
            selector.updateSelection();
            selector.updateCurrentDisplay();
        }

        _selectBestAudioTrackId() {
            const tracks = window.availableAudioTracks;
            if (!tracks || tracks.length === 0) return null;
            if (tracks._displayOnly) {
                const audible = tracks.filter(t => t.channels > 0);
                const cands = audible.length ? audible : tracks;
                const def = cands.find(t => t.isDefault);
                return def ? def.id : (cands[0] ? cands[0].id : null);
            }
            const prefLang = (this.player.preferredAudioLanguage && this.player.preferredAudioLanguage.trim()) || 'eng';
            const candidates = (() => {
                const audible = tracks.filter(t => t.channels != null && t.channels > 0);
                return audible.length ? audible : tracks;
            })();
            const isUnknown = (c) => !c || !c.languageCode || c.languageCode.toLowerCase() === 'und' || c.languageCode.trim() === '';
            const isDescriptive = (t) => {
                const hay = ((t.title || '') + ' ' + (t.displayName || '')).toLowerCase();
                return hay.includes('commentary') || hay.includes('descriptive') || hay.includes('audio description') || hay.includes('visually impaired');
            };
            const isPrefLang = (code) => {
                if (!code || !prefLang) return false;
                const tl = code.trim().toLowerCase();
                const pl = prefLang.trim().toLowerCase();
                if (tl === pl) return true;
                const map = { eng: 'en', fre: 'fr', spa: 'es', deu: 'de', ita: 'it', por: 'pt', rus: 'ru', jpn: 'ja', kor: 'ko', chi: 'zh', en: 'en', fr: 'fr', es: 'es', de: 'de', it: 'it', pt: 'pt', ru: 'ru', ja: 'ja', ko: 'ko', zh: 'zh' };
                const tl2 = map[tl];
                const pl2 = map[pl];
                return tl2 && pl2 && tl2 === pl2;
            };
            const sortTier = (a, b) => {
                const aU = isUnknown(a.languageCode), bU = isUnknown(b.languageCode);
                if (aU !== bU) return aU ? 1 : -1;
                const aD = isDescriptive(a), bD = isDescriptive(b);
                if (aD !== bD) return aD ? 1 : -1;
                return 0;
            };
            const prefStereo = candidates.filter(t => isPrefLang(t.languageCode) && t.channels === 2).sort(sortTier);
            if (prefStereo.length) {
                const nonDesc = prefStereo.find(t => !isDescriptive(t));
                return (nonDesc || prefStereo[0]).id;
            }
            const prefAny = candidates.filter(t => isPrefLang(t.languageCode)).sort(sortTier);
            if (prefAny.length) {
                const nonDesc = prefAny.find(t => !isDescriptive(t));
                return (nonDesc || prefAny[0]).id;
            }
            const defaults = candidates.filter(t => t.isDefault).sort(sortTier);
            if (defaults.length) {
                const nonDesc = defaults.find(t => !isDescriptive(t));
                return (nonDesc || defaults[0]).id;
            }
            const sorted = [...candidates].sort(sortTier);
            const nonDesc = sorted.find(t => !isDescriptive(t));
            return (nonDesc || sorted[0]).id;
        }

        // Mirrors AudioTrackSelector._resolveTrackIndex: the DB id is not the
        // ffprobe stream index, so resolve the track object and prefer its
        // trackIndex, falling back to a raw int for legacy ids.
        _resolveTrackIndex(trackId) {
            if (trackId === 'default' || trackId === null || trackId === undefined) return null;
            const list = window.availableAudioTracks || [];
            if (list._displayOnly) return null;
            const track = list.find(t => t.id == trackId);
            if (track && track.trackIndex !== undefined && track.trackIndex !== null) {
                return track.trackIndex;
            }
            const parsed = parseInt(trackId);
            return isNaN(parsed) ? (track ? (track.id ?? 0) : 0) : parsed;
        }

        async refreshMarkers(retries = 3) {
            const p = this.player;
            if (!p._isAlive()) return;
            // Pin the video: the fetch can outlive a switch, and applying episode A's
            // markers to episode B produced wrong intro/outro skips.
            const markerVideoId = p.videoId;
            dbg('[SimplePlayer] Refreshing markers for episode...');
            try {
                const res = await fetch(`/api/video/${markerVideoId}`);
                if (p._destroyed || p.videoId !== markerVideoId) return;
                if (res.ok) {
                    const json = await res.json();
                    const data = json.data || json;

                    if (data.introStart !== undefined) {
                        p.markerSources = {
                            introStart: 'SERVER-REFRESHED',
                            introEnd: 'SERVER-REFRESHED',
                            outroStart: 'SERVER-REFRESHED',
                            outroEnd: 'SERVER-REFRESHED',
                            recapStart: 'SERVER-REFRESHED',
                            recapEnd: 'SERVER-REFRESHED'
                        };

                        p.markers = {
                            introStart: data.introStart || 0,
                            introEnd: data.introEnd || 0,
                            outroStart: data.outroStart || 0,
                            outroEnd: data.outroEnd || 0,
                            recapStart: data.recapStart || 0,
                            recapEnd: data.recapEnd || 0
                        };
                        dbg('[SimplePlayer] Markers refreshed:', p.markers);
                        p.updateMarkers();
                        p.checkMarkers();

                        const allZeroNow = Object.values(p.markers).every(v => v === 0);
                        if (allZeroNow && retries > 0) {
                            dbg(`[SimplePlayer] Markers still zero, retrying in 2s... (${retries} left)`);
                            setTimeout(() => this.refreshMarkers(retries - 1), 2000);
                        }
                    }
                }
            } catch (e) {
                console.error('[SimplePlayer] Failed to refresh markers', e);
            }
        }

        forceRefreshEpisode() {
            const p = this.player;
            this._triggerDebugRefresh('episode', () => {
                p.refreshMarkers(3);
                return fetch(`/api/video/metadata/${p.videoId}/reload`, { method: 'POST' });
            });
        }

        forceRefreshSeason() {
            const p = this.player;
            this._triggerDebugRefresh('season', () =>
                fetch(`/api/video/metadata/series/${encodeURIComponent(p.debugInfo.seriesTitle)}/season/${p.debugInfo.seasonNumber}/reload`, { method: 'POST' })
            );
        }

        forceRefreshShow() {
            const p = this.player;
            this._triggerDebugRefresh('show', () =>
                fetch(`/api/video/metadata/series/${encodeURIComponent(p.debugInfo.seriesTitle)}/reload`, { method: 'POST' })
            );
        }

        _triggerDebugRefresh(type, apiCall) {
            const p = this.player;
            dbg(`[SimplePlayer] Manual ${type} refresh:`,
                p.container.dataset.title,
                `S${p.debugInfo.seasonNumber}E${p.debugInfo.episodeNumber}`,
                `IMDb ID: ${p.debugInfo.seriesImdbId}`
            );

            p.refreshStatus = `Refreshing ${type}...`;
            p.refreshError = null;
            p._updateDebugDialog();

            if (window.Toast) window.Toast.info(`Refreshing ${type} metadata...`);

            apiCall()
                .then(res => {
                    if (res.ok) {
                        dbg(`[SimplePlayer] ${type} refresh initiated`);
                        p.refreshStatus = `${type.charAt(0).toUpperCase() + type.slice(1)} refresh started`;
                        p.refreshError = null;
                        if (window.Toast) window.Toast.success(`${type.charAt(0).toUpperCase() + type.slice(1)} metadata refresh started`);

                        if (type === 'episode') {
                            setTimeout(() => p.refreshMarkers(3), 1500);
                        }
                    } else {
                        throw new Error(`HTTP ${res.status}`);
                    }
                })
                .catch(err => {
                    console.error(`[SimplePlayer] ${type} refresh failed:`, err);
                    p.refreshStatus = `Failed`;
                    p.refreshError = err.message || 'Unknown error';
                    if (window.Toast) window.Toast.error(`Failed to refresh ${type} metadata`);
                })
                .finally(() => {
                    p._updateDebugDialog();
                });
        }

        _postAutoSkipSetting(section, enabled) {
            const p = this.player;
            // Use the profile this player resolved (dataset -> global -> storage)
            // instead of re-reading one source: a stale localStorage value wrote the
            // setting to a different profile than the one playing.
            const profileId = p.profileId || window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            if (!profileId) {
                console.warn('[SimplePlayer] Cannot save auto-skip setting: no active profile');
                return;
            }
            const key = 'autoSkip' + section.charAt(0).toUpperCase() + section.slice(1);
            const body = {};
            body[key] = enabled;
            fetch(`/api/settings/${profileId}/auto-skip`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(body)
            }).catch(err => console.error('[SimplePlayer] Failed to save auto-skip setting:', err));
        }

        saveAndReload() {
            const p = this.player;
            (async () => {
                const seriesTitle = p.dialogSeriesInput?.value?.trim() || '';
                const seasonNumber = p.dialogSeasonInput?.value?.trim() || '';
                const episodeNumber = p.dialogEpisodeInput?.value?.trim() || '';
                const showImdbId = p.dialogImdbInput?.value?.trim() || '';

                const formData = new FormData();
                if (seriesTitle) formData.append('seriesTitle', seriesTitle);
                if (seasonNumber) formData.append('seasonNumber', seasonNumber);
                if (episodeNumber) formData.append('episodeNumber', episodeNumber);
                if (showImdbId) formData.append('showImdbId', showImdbId);

                p.refreshStatus = 'Saving overrides...';
                p._updateDebugDialog();

                try {
                    const saveRes = await fetch(`/api/video/manage/update/${p.videoId}`, {
                        method: 'POST',
                        body: new URLSearchParams(formData)
                    });

                    if (!saveRes.ok) throw new Error(`Save failed: HTTP ${saveRes.status}`);

                    p.refreshStatus = 'Overrides saved, re-enriching...';
                    p._updateDebugDialog();

                    const reloadRes = await fetch(`/api/video/metadata/${p.videoId}/reload`, { method: 'POST' });
                    if (!reloadRes.ok) throw new Error(`Reload failed: HTTP ${reloadRes.status}`);

                    p.refreshStatus = 'Re-enrichment triggered, fetching fresh data...';

                    await new Promise(r => setTimeout(r, 2000));

                    const debugVideoId = p.videoId;
                    const videoRes = await fetch(`/api/video/${debugVideoId}`);
                    if (p._destroyed || p.videoId !== debugVideoId) return;
                    if (videoRes.ok) {
                        const json = await videoRes.json();
                        const data = json.data || json;

                        p.debugInfo.seriesTitle = data.seriesTitle || p.debugInfo.seriesTitle;
                        p.debugInfo.seasonNumber = data.seasonNumber || p.debugInfo.seasonNumber;
                        p.debugInfo.episodeNumber = data.episodeNumber || p.debugInfo.episodeNumber;
                        p.debugInfo.seriesImdbId = data.showImdbId || data.seriesImdbId || p.debugInfo.seriesImdbId;

                        if (data.introStart !== undefined) {
                            p.markers = {
                                introStart: data.introStart || 0,
                                introEnd: data.introEnd || 0,
                                outroStart: data.outroStart || 0,
                                outroEnd: data.outroEnd || 0,
                                recapStart: data.recapStart || 0,
                                recapEnd: data.recapEnd || 0
                            };
                            p.markerSources = {
                                introStart: 'SERVER-REFRESHED',
                                introEnd: 'SERVER-REFRESHED',
                                outroStart: 'SERVER-REFRESHED',
                                outroEnd: 'SERVER-REFRESHED',
                                recapStart: 'SERVER-REFRESHED',
                                recapEnd: 'SERVER-REFRESHED'
                            };
                        }

                        p.refreshStatus = 'Overrides saved and data refreshed';
                        p.refreshError = null;
                    } else {
                        p.refreshStatus = 'Overrides saved, but failed to fetch fresh data';
                    }
                } catch (err) {
                    console.error('[SimplePlayer] Save & reload failed:', err);
                    p.refreshStatus = 'Save failed';
                    p.refreshError = err.message || 'Unknown error';
                }

                p._updateDebugDialog();
            })();
        }
    };
})(window);
