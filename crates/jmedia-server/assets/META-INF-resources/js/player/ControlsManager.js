(function(window) {
    'use strict';

    window.PlayerControlsManager = class {
        constructor(player) {
            this.player = player;
        }

        showControls() {
            const p = this.player;
            p.container.classList.remove('controls-hidden');
            if (window.subtitleManager) window.subtitleManager.setSubtitleLift(45);

            clearTimeout(p.userActiveTimeout);
            if (!p.video.paused) {
                p.userActiveTimeout = setTimeout(() => {
                    p.container.classList.add('controls-hidden');
                    if (window.subtitleManager) window.subtitleManager.setSubtitleLift(0);
                }, 3000);
            }
        }

        applyInitialState() {
            const p = this.player;
            p.video.volume = Math.pow(p.state.volume, 2);
            p.video.muted = p.state.muted;
            if (p.state.playbackRate && p.state.playbackRate !== 1) p.video.playbackRate = p.state.playbackRate;
            this.updateVolumeUI();
            // Reflect the restored per-profile quality preference in the menu.
            if (p.container) {
                p.container.querySelectorAll('.quality-btn').forEach(function (b) {
                    b.classList.toggle('active', parseInt(b.dataset.quality, 10) === p._preferredQuality);
                });
            }
            if (p.totalDuration > 0) p.timeTotal.innerText = p.utils.formatTime(p.totalDuration);

            const displayOffset = p.streamStartOffset || 0;
            if (displayOffset > 0) {
                p.timeCurrent.innerText = p.utils.formatTime(displayOffset);
                const pct = (displayOffset / p.totalDuration) * 100;
                p.progressBar.style.width = Math.min(100, pct) + '%';
            }
        }

        updateVolumeUI() {
            const p = this.player;
            const icon = p.muteBtn.querySelector('i');
            if (p.video.muted || p.state.volume === 0) icon.className = 'pi pi-volume-off';
            else icon.className = p.state.volume < 0.5 ? 'pi pi-volume-down' : 'pi pi-volume-up';
            p.volSlider.value = p.state.volume;
        }

        updateMarkers() {
            const p = this.player;
            let dur = p.totalDuration;
            if (!dur || dur === Infinity) {
                dur = p.video.duration;
            }
            if (!dur || dur === Infinity) return;
            const showMarker = (m, start, end, allowZeroStart) => {
                const el = p.container.querySelector(m);
                if (!el) return;
                // Recap/intro segments can legitimately start at 0:00 (no lead-in)
                // as long as the band has a positive length; the outro still needs
                // a real start because an unset outroEnd falls back to the media end.
                const validStart = allowZeroStart ? start >= 0 : start > 0;
                if (validStart && end > start) {
                    el.style.left = (start / dur * 100) + '%';
                    el.style.width = ((end - start) / dur * 100) + '%';
                    el.style.display = 'block';
                } else {
                    // Markers survive an in-place video swap; without this the
                    // previous episode's recap/intro/outro bands stay on the bar.
                    el.style.display = 'none';
                }
            };
            showMarker('.progress-recap-marker', p.markers.recapStart, p.markers.recapEnd, true);
            showMarker('.progress-intro-marker', p.markers.introStart, p.markers.introEnd, true);
            const outroBandEnd = p.markers.outroEnd > 0
                ? Math.min(p.markers.outroEnd, dur)
                : dur;
            showMarker('.progress-outro-marker', p.markers.outroStart, outroBandEnd, false);
        }

        checkMarkers() {
            const p = this.player;
            const t = p.video.currentTime + (p.streamStartOffset || 0);
            // Scoped to this player: two playback fragments can be mounted at once
            // (SPA view + cinema modal) and both build the same control ids, so
            // document.getElementById() toggled the *other* player's buttons.
            const show = (id, visible) => {
                const el = p.container ? p.container.querySelector('#' + id) : null;
                if (el) el.style.display = visible ? 'flex' : 'none';
            };
            show('skipIntroBtn', t >= p.markers.introStart && t < p.markers.introEnd);
            show('skipRecapBtn', t >= p.markers.recapStart && t < p.markers.recapEnd);
            const outroStart = p.markers.outroStart || 0;
            const outroEnd = p.markers.outroEnd || 0;
            const inOutroCredits = outroStart > 0 && t >= outroStart && (outroEnd <= 0 || t < outroEnd);
            show('skipOutroBtn', inOutroCredits);
        }

        updatePageTitle() {
            const p = this.player;
            const title = p.container.dataset.title || 'JMedia';
            const videoId = p.container.dataset.videoId;
            if (window.JMedia && window.JMedia.PageChrome) {
                JMedia.PageChrome.setForVideo(title, videoId);
            } else {
                const pageTitleEl = document.getElementById('pageTitle');
                if (pageTitleEl) {
                    pageTitleEl.textContent = title;
                    pageTitleEl.title = title;
                }
                document.title = title;
            }
        }

        updateSubtitle() {
            const p = this.player;
            const subtitleEl = p.container.querySelector('#videoSubtitle');
            if (!subtitleEl) return;
            if (p.videoType === 'episode' || p.videoType === 'Episode') {
                const series = p.container.dataset.seriesTitle || '';
                const season = p.container.dataset.seasonNumber || '';
                const episode = p.container.dataset.episodeNumber || '';
                subtitleEl.textContent = `${series} • S${season}E${episode}`;
            } else {
                // The element is reused across an in-place swap; leaving the old
                // episode line here showed the previous show under a movie.
                subtitleEl.textContent = '';
            }
        }

        /**
         * Re-render the title/logo/subtitle chrome from the container datasets.
         * UIBuilder only runs once, so after an in-place video swap the bar kept
         * the previous episode's title, logo and SxxExx line.
         */
        refreshVideoChrome() {
            const p = this.player;
            const title = p.container.dataset.title || 'Video';
            const titleLink = p.container.querySelector('#videoTitleLink');
            if (titleLink) titleLink.textContent = title;
            const titleFallback = p.container.querySelector('.series-title-fallback');
            if (titleFallback) titleFallback.textContent = title;
            const seriesLogo = p.container.querySelector('.series-logo');
            if (seriesLogo) {
                const logoPath = p.container.dataset.logoPath || '';
                const logoWrap = seriesLogo.parentElement;
                if (logoPath) {
                    // A previous logo's onerror hid the whole overlay; restore it.
                    if (logoWrap) logoWrap.style.display = '';
                    seriesLogo.style.display = '';
                    seriesLogo.setAttribute('src', logoPath);
                    // The old logo's onload hid the text fallback; a new load must
                    // be allowed to take the same path (or be hidden if broken).
                    if (titleFallback) titleFallback.style.display = 'inline';
                    const info = p.container.querySelector('.media-info');
                    if (info) info.style.display = '';
                } else if (logoWrap) {
                    logoWrap.style.display = 'none';
                }
            }
            this.updateSubtitle();
            this.updatePageTitle();
        }

        switchSettingsPage(page) {
            const p = this.player;
            p.subtitleMenu.querySelectorAll('.settings-page').forEach(pg => pg.classList.remove('active'));
            const target = p.subtitleMenu.querySelector(`.settings-page[data-page="${page}"]`);
            if (target) target.classList.add('active');
        }

        toggleDebugDialog() {
            const p = this.player;
            if (p.debugDialog) {
                p._updateDebugDialog();
                const isHidden = p.debugDialog.style.display === 'none' || !p.debugDialog.style.display;
                p.debugDialog.style.display = isHidden ? 'flex' : 'none';
            }
        }

        closeDebugDialog() {
            const p = this.player;
            if (p.debugDialog) {
                p.debugDialog.style.display = 'none';
            }
        }

        _updateDebugDialog() {
            const p = this.player;
            if (p.dialogSeriesInput) p.dialogSeriesInput.value = p.debugInfo.seriesTitle;
            if (p.dialogSeasonInput) p.dialogSeasonInput.value = p.debugInfo.seasonNumber;
            if (p.dialogEpisodeInput) p.dialogEpisodeInput.value = p.debugInfo.episodeNumber;
            if (p.dialogImdbInput) p.dialogImdbInput.value = p.debugInfo.seriesImdbId;

            const updateElement = (id, value) => {
                // Debug fields are built per player; scope the lookup so a second
                // mounted fragment cannot be updated instead of this one.
                const el = p.container ? p.container.querySelector('#' + id) : null;
                if (el) el.textContent = value;
            };

            updateElement('dialog-intro-start', `${p.markers.introStart} (${p.markerSources.introStart || 'UNKNOWN'})`);
            updateElement('dialog-intro-end', `${p.markers.introEnd} (${p.markerSources.introEnd || 'UNKNOWN'})`);
            updateElement('dialog-outro-start', `${p.markers.outroStart} (${p.markerSources.outroStart || 'UNKNOWN'})`);
            updateElement('dialog-outro-end', `${p.markers.outroEnd} (${p.markerSources.outroEnd || 'UNKNOWN'})`);
            updateElement('dialog-recap-start', `${p.markers.recapStart} (${p.markerSources.recapStart || 'UNKNOWN'})`);
            updateElement('dialog-recap-end', `${p.markers.recapEnd} (${p.markerSources.recapEnd || 'UNKNOWN'})`);

            updateElement('dialog-original-intro-start', `${p.originalMarkers?.introStart ?? 0}`);
            updateElement('dialog-original-intro-end', `${p.originalMarkers?.introEnd ?? 0}`);
            updateElement('dialog-original-outro-start', `${p.originalMarkers?.outroStart ?? 0}`);
            updateElement('dialog-original-outro-end', `${p.originalMarkers?.outroEnd ?? 0}`);
            updateElement('dialog-original-recap-start', `${p.originalMarkers?.recapStart ?? 0}`);
            updateElement('dialog-original-recap-end', `${p.originalMarkers?.recapEnd ?? 0}`);

            updateElement('dialog-refresh-status', p.refreshStatus || 'No refresh attempted');
            updateElement('dialog-refresh-error', p.refreshError || 'None');
        }
    };
})(window);
