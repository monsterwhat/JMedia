(function() {
    'use strict';
    const VSC_DEBUG = (function () {
        try { return localStorage.getItem('jmedia_debug') === '1'; } catch (e) { return false; }
    })();
    const LOG = VSC_DEBUG ? (...a) => console.log('[VSC]', ...a) : function () {};
    let _fetchFragmentFallbackWarned = false;

    const VideoSidebarController = class {
        constructor() {
            this.state = null;
            this.pollInterval = null;
            this.subtitleTracks = [];
            this.audioTracks = [];
            this._subSig = null;
            this._audSig = null;
            this._carouselVideoId = null;

            this.startPolling();
            LOG('constructed; poll started');

            window.__npIsRemoteController = true;
            window.npRemoteSwitchVideo = function(videoId) {
                if (!videoId) return;
                LOG('remoteSwitch videoId=' + videoId);
                fetch('/api/video/playback/play/' + encodeURIComponent(videoId), { method: 'POST' })
                    .then(function(r) { return r.ok; })
                    .then(function(ok) { if (ok) { LOG('remoteSwitch sent ok'); } })
                    .catch(function(e) { LOG('remoteSwitch failed', e); });
            };
        }

        startPolling() {
            this.fetchState();
            this.pollInterval = setInterval(() => this.fetchState(), 2000);
        }

        isPlayerModalActive() {
            try {
                var modal = document.getElementById('player-modal');
                var cinemaModal = document.getElementById('cinema-modal');
                // If no modal elements exist in this document, don't gate polling
                // (preserves original behaviour in non-modal / test environments).
                if (!modal && !cinemaModal) return true;
                if (modal && modal.classList.contains('active')) return true;
                var backdrop = document.getElementById('player-modal-backdrop');
                if (backdrop && backdrop.classList.contains('active')) return true;
                if (cinemaModal && cinemaModal.classList.contains('active')) return true;
                if (window.currentPlayerInstance) return true;
                var npView = document.getElementById('section-dynamic');
                if (npView && npView.classList.contains('np-view-active')) return true;
            } catch (e) { return true; }
            return false;
        }

        async fetchState() {
            if (document.hidden) return;
            if (!this.isPlayerModalActive()) return;
            function structuralKey(st) {
                if (!st) return '';
                // `playing` is deliberately absent: play/pause is handled by
                // renderTimeOnly(), and including it here re-rendered the whole
                // panel and re-fetched the track lists on every play/pause.
                return [st.id, st.seriesTitle, st.episodeTitle, st.title,
                        st.selectedSubtitleId, st.selectedSubtitleIndex, st.selectedAudioIndex,
                        st.duration].join('|');
            }
            try {
                const profileId = window.globalActiveProfileId || localStorage.getItem('activeProfileId');
                const res = await fetch('/api/video/playback/current?profileId=' + encodeURIComponent(profileId));
                const data = await res.json();
                if (data.success) {
                    const newState = data.video;
                    this.state = newState;
                    this.renderTimeOnly();
                    const prevStructKey = this._lastStructKey || '';
                    const newStructKey = structuralKey(newState);
                    LOG('stateKeyChanged=' + (prevStructKey !== newStructKey) + ' id=' + (newState && newState.id) + ' seriesTitle=' + (newState && newState.seriesTitle));
                    if (prevStructKey !== newStructKey) {
                        this._lastStructKey = newStructKey;
                        this.render();
                        if (newState && newState.id) {
                            this.fetchTracks(newState.id);
                            if (newState.seriesTitle) {
                                this.fetchCarousel(newState.id);
                            } else {
                                var npc = document.getElementById('np-carousel');
                                if (npc) npc.innerHTML = '';
                                this._carouselVideoId = null;
                            }
                        }
                    }
                }
            } catch (e) {
                console.error('[VideoSidebarController] Poll error:', e);
            }
        }

        async fetchTracks(videoId) {
            const capturedId = videoId;
            try {
                const [subRes, audioRes] = await Promise.all([
                    fetch('/api/video/playback/subtitle-tracks?videoId=' + videoId),
                    fetch('/api/video/playback/audio-tracks?videoId=' + videoId)
                ]);
                if (!this.state || this.state.id !== capturedId) return;
                const subData = await subRes.json();
                const audioData = await audioRes.json();
                if (!this.state || this.state.id !== capturedId) return;
                this.subtitleTracks = subData.tracks || [];
                this.audioTracks = audioData.tracks || [];
                this.renderTracks();
            } catch (e) {
                console.error('[VideoSidebarController] Track fetch error:', e);
            }
        }

        async fetchCarousel(videoId) {
            const capturedId = videoId;
            try {
                if (this._carouselVideoId === videoId) {
                    var existing = document.getElementById('np-carousel');
                    if (existing && existing.children.length > 0) {
                        LOG('carousel skip (already loaded for ' + videoId + ')');
                        return;
                    }
                }
                this._carouselVideoId = videoId;
                var url = '/api/video/ui/now-playing-carousel?videoId=' + videoId;
                var el = document.getElementById('np-carousel');
                if (window.FetchFragment && typeof window.FetchFragment.loadInto === 'function') {
                    await window.FetchFragment.loadInto(el, url, { runScripts: false, htmx: true });
                    if (!this.state || this.state.id !== capturedId) return;
                    LOG('carousel loaded via FetchFragment #np-carousel exists=' + (!!el));
                    this.centerNpCarousel();
                    return;
                }
                if (!_fetchFragmentFallbackWarned) {
                    console.warn('[VideoSidebarController] window.FetchFragment unavailable; falling back to inline fetchCarousel');
                    _fetchFragmentFallbackWarned = true;
                }
                var res = await fetch(url);
                var html = await res.text();
                if (!this.state || this.state.id !== capturedId) return;
                LOG('carousel bytes=' + html.length + ' #np-carousel exists=' + (!!el));
                if (el) el.innerHTML = html;
                this.centerNpCarousel();
            } catch (e) {
                LOG('Carousel fetch error:', e);
            }
        }

        centerNpCarousel() {
            var carousel = document.getElementById('npCarousel');
            var current = carousel && carousel.querySelector('.carousel-card-current');
            if (!carousel || !current) return;
            var prevSnap = carousel.style.scrollSnapType;
            carousel.style.scrollSnapType = 'none';
            var scrollTarget = current.offsetLeft - (carousel.clientWidth / 2) + (current.offsetWidth / 2);
            carousel.scrollLeft = Math.max(0, scrollTarget);
            carousel.style.scrollSnapType = prevSnap;
        }

        render() {
            if (this.state && this._carouselVideoId && this.state.id !== this._carouselVideoId) {
                this._carouselVideoId = null;
            }
            // Hero backdrop: (re)populate when the video id changes or a fresh fragment was injected
            var backdropEl = document.getElementById('np-hero-backdrop');
            if (!this.state || !this.state.id) {
                this._lastBackdropVideoId = null;
                if (backdropEl) backdropEl.style.display = 'none';
            } else if (this.state.id !== this._lastBackdropVideoId || !backdropEl || !backdropEl.src) {
                this._lastBackdropVideoId = this.state.id;
                if (backdropEl) {
                    var heroUrl = window.getHeroUrl ? window.getHeroUrl(this.state.id) : '/api/video/hero/' + this.state.id;
                    backdropEl.onload = function() { backdropEl.style.display = 'block'; };
                    backdropEl.onerror = function() { backdropEl.style.display = 'none'; };
                    backdropEl.src = heroUrl;
                }
            }
            var titleEl = document.getElementById('np-title');
            var subtitleEl = document.getElementById('np-subtitle');
            var controlsEl = document.getElementById('np-controls');
            var playPauseEl = document.getElementById('np-play-pause');
            var timeEl = document.getElementById('np-time');

            if (!this.state) {
                if (titleEl) titleEl.textContent = '';
                if (subtitleEl) subtitleEl.textContent = '';
                if (controlsEl) controlsEl.style.display = 'none';
                return;
            }

            var s = this.state;

            // Title and subtitle
            if (titleEl) {
                titleEl.textContent = s.seriesTitle || s.title || 'Unknown';
            }
            if (subtitleEl) {
                if (s.seriesTitle && s.episodeTitle) {
                    subtitleEl.textContent = s.episodeTitle;
                } else {
                    subtitleEl.textContent = '';
                }
            }

            // Controls: show/hide + play/pause icon
            if (controlsEl) {
                controlsEl.style.display = 'block';
            }
            if (playPauseEl) {
                playPauseEl.innerHTML = this.svgIcon(s.playing ? 'pause' : 'play');
            }

            // Seek button SVG icons (override PrimeIcons from HTML)
            var seekIconMap = {
                'np-rewind-30': 'rewind30',
                'np-rewind-15': 'rewind15',
                'np-forward-15': 'forward15',
                'np-forward-30': 'forward30'
            };
            Object.keys(seekIconMap).forEach(function(btnId) {
                var b = document.getElementById(btnId);
                if (b) b.innerHTML = this.svgIcon(seekIconMap[btnId]);
            }.bind(this));

            // Time display
            if (timeEl) {
                timeEl.textContent = this.formatTime(s.currentTime || 0) + ' / ' + this.formatTime(s.duration || 0);
            }

            LOG('render controls.display=' + (controlsEl ? controlsEl.style.display : 'null') + ' playPauseEl=' + (!!playPauseEl));
            this.bindEvents();
            this.renderTracks();
        }

        renderTimeOnly() {
            var s = this.state;
            if (!s) return;
            var timeEl = document.getElementById('np-time');
            if (timeEl) {
                timeEl.textContent = this.formatTime(s.currentTime || 0) + ' / ' + this.formatTime(s.duration || 0);
            }
            var playPauseEl = document.getElementById('np-play-pause');
            if (playPauseEl) {
                playPauseEl.innerHTML = this.svgIcon(s.playing ? 'pause' : 'play');
            }
        }

        renderTracks() {
            var subtitleSectionEl = document.getElementById('np-subtitle-section');
            var subtitleListEl = document.getElementById('np-subtitle-list');
            var audioSectionEl = document.getElementById('np-audio-section');
            var audioListEl = document.getElementById('np-audio-list');

            // Compute signatures — only track list identity matters, not currentTime
            var subSig = this.subtitleTracks.map(function(t) {
                return (t.trackIndex != null ? t.trackIndex : '') + ':' + (t.languageName || t.displayName || '');
            }).join('|');
            var audSig = this.audioTracks.map(function(t) {
                return (t.trackIndex != null ? t.trackIndex : '') + ':' + (t.languageName || t.displayName || '');
            }).join('|');

            LOG('renderTracks sub=' + this.subtitleTracks.length + ' aud=' + this.audioTracks.length + ' subSigChanged=' + (subSig !== this._subSig) + ' audSigChanged=' + (audSig !== this._audSig));

            // Subtitles
            if (subtitleSectionEl && subtitleListEl) {
                if (this.subtitleTracks.length > 0) {
                    subtitleSectionEl.style.display = 'block';
                    if (subSig !== this._subSig) {
                        var prevSelect = subtitleListEl.querySelector('.vsp-subtitle-select');
                        var prevVal = prevSelect ? prevSelect.value : null;
                        var html = '<select class="vsp-select vsp-subtitle-select">';
                        html += '<option value="-1">Off</option>';
                        this.subtitleTracks.forEach(function(t, i) {
                            var name = t.displayName || t.languageName || 'Track ' + (i + 1);
                            // Carry the track id: this list comes from a different
                            // endpoint than the player's menu, whose order is
                            // preference-sorted, so the index alone can select the
                            // wrong track on the other side.
                            html += '<option value="' + i + '" data-track-id="' + escHtmlStatic(String(t.id || '')) + '">' + escHtmlStatic(name) + '</option>';
                        });
                        html += '</select>';
                        subtitleListEl.innerHTML = html;
                        if (prevVal !== null) {
                            var newSelect = subtitleListEl.querySelector('.vsp-subtitle-select');
                            if (newSelect) {
                                var optExists = false;
                                for (var o = 0; o < newSelect.options.length; o++) {
                                    if (newSelect.options[o].value === prevVal) { optExists = true; break; }
                                }
                                if (optExists) newSelect.value = prevVal;
                            }
                        }
                        // Pre-select the ACTIVE subtitle (from state, else localStorage)
                        var activeIdx = -1;
                        if (this.state) {
                            if (typeof this.state.selectedSubtitleIndex === 'number') {
                                activeIdx = this.state.selectedSubtitleIndex;
                            } else if (this.state.selectedSubtitleId != null) {
                                for (var k = 0; k < this.subtitleTracks.length; k++) {
                                    if (this.subtitleTracks[k].id === this.state.selectedSubtitleId) { activeIdx = k; break; }
                                }
                            }
                        }
                        if (activeIdx === -1) {
                            try {
                                var stored = localStorage.getItem('jmedia_test_subtitle_track');
                                if (stored && stored !== 'off') {
                                    for (var k2 = 0; k2 < this.subtitleTracks.length; k2++) {
                                        if (String(this.subtitleTracks[k2].id) === String(stored)) { activeIdx = k2; break; }
                                    }
                                }
                            } catch (e) { console.warn('[VSC] failed to read stored subtitle track', e); }
                        }
                        if (activeIdx >= 0) {
                            var actSel = subtitleListEl.querySelector('.vsp-subtitle-select');
                            if (actSel) actSel.value = String(activeIdx);
                        }
                        this._subSig = subSig;
                    }
                } else {
                    subtitleSectionEl.style.display = 'none';
                    subtitleListEl.innerHTML = '';
                }
            }

            // Audio
            if (audioSectionEl && audioListEl) {
                if (this.audioTracks.length > 1) {
                    audioSectionEl.style.display = 'block';
                    if (audSig !== this._audSig) {
                        var prevSelect = audioListEl.querySelector('.vsp-audio-select');
                        var prevVal = prevSelect ? prevSelect.value : null;
                        var html = '<select class="vsp-select vsp-audio-select">';
                        var counts = {};
                        var rawLabels = this.audioTracks.map(function(t) {
                            var lang = t.languageName && t.languageName.toLowerCase() !== 'und' && t.languageName.toLowerCase() !== 'unknown' ? t.languageName : null;
                            var layout = t.channels === 2 ? ' Stereo' : t.channels === 6 ? ' 5.1' : t.channels === 8 ? ' 7.1' : t.channels === 1 ? ' Mono' : (t.channels ? ' ' + t.channels + 'ch' : '');
                            var base;
                            if (lang) base = lang + (layout || '');
                            else if (layout) base = layout.trim();
                            else if (t.title) base = t.title;
                            else if (t.isDefault) base = 'Default';
                            else base = 'Audio';
                            if (t.title && base.indexOf(t.title) === -1 && t.title !== lang) base += ' (' + t.title + ')';
                            if (t.displayName && t.displayName.toUpperCase() !== 'UND' && t.displayName.toLowerCase() !== 'unknown' && t.displayName !== base) {
                                if (t.displayName.toLowerCase().indexOf((lang||'').toLowerCase()) !== -1 || (layout && t.displayName.indexOf(layout.trim()) !== -1)) base = t.displayName;
                            }
                            return base;
                        });
                        rawLabels.forEach(function(l){ counts[l] = (counts[l]||0)+1; });
                        var seen = {};
                        this.audioTracks.forEach(function(t, i) {
                            var name = rawLabels[i];
                            if (counts[name] > 1) { seen[name] = (seen[name]||0)+1; if (seen[name] > 1) name += ' (' + seen[name] + ')'; }
                            html += '<option value="' + i + '">' + escHtmlStatic(name) + '</option>';
                        });
                        html += '</select>';
                        audioListEl.innerHTML = html;
                        if (prevVal !== null) {
                            var newSelect = audioListEl.querySelector('.vsp-audio-select');
                            if (newSelect) {
                                var optExists = false;
                                for (var o = 0; o < newSelect.options.length; o++) {
                                    if (newSelect.options[o].value === prevVal) { optExists = true; break; }
                                }
                                if (optExists) newSelect.value = prevVal;
                            }
                        }
                        // Pre-select the ACTIVE audio track (from state only)
                        var activeAudioIdx = -1;
                        if (this.state && typeof this.state.selectedAudioIndex === 'number') {
                            activeAudioIdx = this.state.selectedAudioIndex;
                        }
                        if (activeAudioIdx >= 0) {
                            var actAud = audioListEl.querySelector('.vsp-audio-select');
                            if (actAud) actAud.value = String(activeAudioIdx);
                        }
                        this._audSig = audSig;
                    }
                } else {
                    audioSectionEl.style.display = 'none';
                    audioListEl.innerHTML = '';
                }
            }

            var tracksWrapper = document.getElementById('np-tracks');
            if (tracksWrapper) {
                tracksWrapper.style.display = (this.subtitleTracks.length > 0 || this.audioTracks.length > 1) ? 'block' : 'none';
            }

            this.bindTrackEvents();
        }

        bindEvents() {
            var self = this;
            var playBtn = document.getElementById('np-play-pause');
            if (playBtn) {
                playBtn.onclick = function() {
                    self.sendCommand('/api/video/playback/toggle', 'POST');
                };
            }

            var seekBtns = [
                { id: 'np-rewind-30', offset: -30 },
                { id: 'np-rewind-15', offset: -15 },
                { id: 'np-forward-15', offset: 15 },
                { id: 'np-forward-30', offset: 30 }
            ];
            seekBtns.forEach(function(cfg) {
                var btn = document.getElementById(cfg.id);
                if (btn) {
                    btn.onclick = function() {
                        if (self.state && self.state.id) {
                            var newTime = Math.max(0, (self.state.currentTime || 0) + cfg.offset);
                            // Advance the local clock optimistically: the poll only
                            // refreshes every 2 s, so two quick taps used to compute
                            // the same target and the second one was lost.
                            self.state.currentTime = newTime;
                            self.sendCommand('/api/video/playback/seek/' + newTime, 'POST');
                        }
                    };
                }
            });
            LOG('bindEvents playBtn=' + (!!playBtn) + ' seekBtns=' + seekBtns.length);
        }

        bindTrackEvents() {
            var self = this;
            var subSelect = document.querySelector('.vsp-subtitle-select');
            if (subSelect && this.state) {
                subSelect.onchange = function() {
                    var idx = parseInt(subSelect.value);
                    var chosen = subSelect.options[subSelect.selectedIndex];
                    var trackId = chosen ? chosen.getAttribute('data-track-id') : null;
                    var payload = { index: idx };
                    if (trackId) payload.id = trackId;
                    self.sendCommand('/api/video/playback/select-subtitle?videoId=' + self.state.id, 'POST', payload);
                };
            }

            var audioSelect = document.querySelector('.vsp-audio-select');
            if (audioSelect && this.state) {
                audioSelect.onchange = function() {
                    var idx = parseInt(audioSelect.value);
                    self.sendCommand('/api/video/playback/select-audio?videoId=' + self.state.id, 'POST', { index: idx });
                };
            }
        }

        async sendCommand(url, method, body) {
            try {
                var opts = { method: method };
                if (body) {
                    opts.headers = { 'Content-Type': 'application/json' };
                    opts.body = JSON.stringify(body);
                }
                LOG('sendCommand ' + method + ' ' + url);
                const resp = await fetch(url, opts);
                LOG('sendCommand response ' + (resp.ok ? 'ok' : ('HTTP ' + resp.status)));
            } catch (e) {
                LOG('Command error:', e);
            }
        }

        formatTime(seconds) {
            if (!seconds || seconds < 0) return '0:00';
            var h = Math.floor(seconds / 3600);
            var m = Math.floor((seconds % 3600) / 60);
            var s = Math.floor(seconds % 60);
            if (h > 0) return h + ':' + String(m).padStart(2, '0') + ':' + String(s).padStart(2, '0');
            return m + ':' + String(s).padStart(2, '0');
        }

        svgIcon(type) {
            var icons = {
                play: '<svg width="24" height="24" viewBox="0 0 24 24" fill="currentColor"><polygon points="8,4 20,12 8,20"/></svg>',
                pause: '<svg width="24" height="24" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="4" width="4" height="16" rx="1"/><rect x="14" y="4" width="4" height="16" rx="1"/></svg>',
                rewind30: '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M11 18V6l-8.5 6 8.5 6zm.5-6l8.5 6V6l-8.5 6z"/></svg>',
                rewind15: '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M12.5 8V4l-7 7 7 7v-4.1c5 0 8.5 1.6 11 5.1-1-5-4-10-11-11z"/></svg>',
                forward15: '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M11.5 8V4l7 7-7 7v-4.1c-5 0-8.5 1.6-11 5.1 1-5 4-10 11-11z"/></svg>',
                forward30: '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M4 18l8.5-6L4 6v12zm9-12v12l8.5-6L13 6z"/></svg>'
            };
            return icons[type] || '';
        }

        destroy() {
            if (this.pollInterval) {
                clearInterval(this.pollInterval);
                this.pollInterval = null;
            }
            this._lastStructKey = null;
            this._carouselVideoId = null;
            var ids = ['np-title', 'np-subtitle', 'np-controls', 'np-play-pause', 'np-time', 'np-carousel', 'np-subtitle-section', 'np-subtitle-list', 'np-audio-section', 'np-audio-list', 'np-hero-backdrop'];
            ids.forEach(function(id) {
                var el = document.getElementById(id);
                if (el) {
                    el.innerHTML = '';
                    el.style.display = '';
                }
            });
        }
    };

    // Static HTML-escape helper for use inside forEach callbacks
    function escHtmlStatic(str) {
        if (!str) return '';
        return str.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
    }

    window.VideoSidebarController = VideoSidebarController;

    window.scrollNpCarousel = function(direction) {
        var c = document.getElementById('npCarousel');
        if (c) c.scrollBy({ left: direction === 'left' ? -400 : 400, behavior: 'smooth' });
    };


})();
