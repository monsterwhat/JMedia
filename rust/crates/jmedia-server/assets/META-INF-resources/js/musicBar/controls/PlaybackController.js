/**
 * PlaybackController - Main playback control logic
 * Handles play/pause, previous/next, and shuffle/repeat
 */
(function(window) {
    'use strict';
    
    window.PlaybackController = {
        // Pause start time for buffer management
        pauseStartTime: null,

        // While this timestamp is in the future, server state broadcasts must
        // not overwrite shuffleMode/repeatMode (a click made locally wins).
        modeGuardUntil: 0,

        // Songs this page actually played, oldest first. previous() uses it when
        // the server queue has no earlier entry (list-select + shuffle pick).
        _songHistory: [],
        _navigatingBack: false,
        _navigatingBackTimer: null,
        _playPauseSeq: 0,
        _djModeSeq: 0,
        
        // Buffer warm duration
        BUFFER_WARM_DURATION: 5000,
        
        /**
         * Initialize playback controller
         */
        init: function() {
            this.setupEventListeners();
            window.Helpers.log('PlaybackController initialized');
        },
        
        /**
         * Set up event listeners
         */
        setupEventListeners: function() {
            // Listen for playback control requests
            window.addEventListener('requestPlaybackControl', (e) => {
                this.handleControlRequest(e.detail);
            });
            
            window.Helpers.log('PlaybackController event listeners configured');
        },
        
        /**
         * Handle playback control requests
         * @param {Object} request - Control request
         */
        handleControlRequest: function(request) {
            const { action, profileId } = request;
            
            switch (action) {
                case 'playPause':
                    this.togglePlayPause(profileId);
                    break;
                case 'play':
                    // Media Session / OS "play" is an explicit resume, not a
                    // toggle: it must resume a parked element even when our state
                    // still says playing.
                    this.setPlaying(true, profileId, 'media-session');
                    break;
                case 'pause':
                    // Media Session "pause"/"stop": idempotent, never plays.
                    this.setPlaying(false, profileId, 'media-session');
                    break;
                case 'previous':
                    this.previousSong(profileId);
                    break;
                case 'next':
                    this.nextSong(profileId);
                    break;
                case 'shuffle':
                    this.cycleShuffleMode(profileId);
                    break;
                case 'dj-mode':
                    this.toggleDjMode(profileId);
                    break;
                case 'repeat':
                    this.cycleRepeatMode(profileId);
                    break;
                default:
                    window.Helpers.log('PlaybackController: Unknown control request:', action);
            }
        },
        
        /**
         * Apply an explicit playback target.
         *
         * The old API only toggled. That is wrong for the OS/lock-screen
         * buttons: when the element is parked (a call, an interruption, src
         * cleared after video) our state can still say "playing", so a media-hub
         * "play" toggled into "pause". Callers now state what they want.
         *
         * @param {boolean} target - true to play, false to pause
         * @param {string} profileId - Profile ID
         * @param {string} reason - Log label for the caller
         */
        setPlaying: function(target, profileId, reason) {
            if (window.VideoModeCoordinator && window.VideoModeCoordinator.isVideoActive && window.VideoModeCoordinator.isVideoActive()) {
                window.Helpers?.log?.('[PlaybackController] Blocked setPlaying(' + target + ') - video is active (coordinator)');
                window.Helpers.log('PlaybackController: Blocked setPlaying - video is active (coordinator)');
                return false;
            }
            if (window.videoPlaying) {
                window.Helpers?.log?.('[PlaybackController] Blocked setPlaying(' + target + ') - video is active');
                window.Helpers.log('PlaybackController: Blocked setPlaying - video is active');
                return false;
            }
            if (!window.ActionTracker || !window.StateManager || !window.AudioEngine) {
                console.warn('PlaybackController: Dependencies not available');
                return false;
            }
            
            target = target === true;

            // Race condition mitigation: store previous state for rollback
            const previousPlayingState = window.StateManager.getProperty('playing') === true;

            // "Already playing/paused" must be judged from the element too: the
            // OS can pause the element without touching our state, and a state
            // that is ahead of the element is exactly the case this call fixes.
            const currentEl = window.AudioEngine.getAudioElement();
            const elementAudible = !!(currentEl && !currentEl.paused);
            if (target === previousPlayingState && target === elementAudible) {
                window.Helpers?.log?.('[PlaybackController] setPlaying(' + target + ') already applied (' + (reason || 'unknown') + ')');
                return true;
            }

            // Record local action BEFORE optimistic update
            window.ActionTracker.recordAction('playPause');
            
            // Monotonic per-action sequence for safe rollback
            this._playPauseSeq = (this._playPauseSeq || 0) + 1;
            const playPauseSeq = this._playPauseSeq;

            // Optimistic UI update
            window.StateManager.updateState({ playing: target }, 'playbackController');
            
            // Immediate local audio control for instant user feedback
            if (!target) {
                // User asked to pause - pause audio immediately
                window.AudioEngine.pause();
                this.pauseStartTime = Date.now();
            } else {
                // User asked to play - load source if missing, then play
                if (!currentEl || !currentEl.src) {
                    // No audio source set - load from current state
                    const state = window.StateManager.getState();
                    if (state.currentSongId) {
                        window.Helpers.log('PlaybackController: No audio source, loading from state');
                        const currentSong = {
                            id: state.currentSongId,
                            title: state.songName,
                            artist: state.artist,
                            duration: state.duration
                        };
                        window.AudioEngine.setSource(currentSong, null, null, true, state.currentTime || 0);
                    } else {
                        window.Helpers.log('PlaybackController: No current song to play');
                        if (window.showToast) {
                            window.showToast('No song selected', 'error');
                        }
                    }
                } else {
                    const _songId = (window.StateManager && window.StateManager.getState) ? window.StateManager.getState().currentSongId : null;
                    window.AudioEngine.play().catch((error) => console.error('[PlaybackController] AudioEngine.play() failed', { operation: 'setPlaying', songId: _songId }, error));
                }
            }
            
            // Send to backend for synchronization. The explicit play/pause
            // endpoint is used instead of `toggle`: toggle flips the server's
            // own value, so a client/server disagreement (or another device
            // changing playback while this request is in flight) ended with the
            // two sides inverted. play/pause are idempotent and converge.
            this.apiCall(target ? 'play' : 'pause', profileId)
                .then(response => {
                    if (!response.ok) {
                        throw new Error('Play/pause request failed');
                    }
                    if (window.showToast) {
                        window.showToast(target ? 'Playing' : 'Paused', 'success', 2000);
                    }
                })
                .catch(error => {
                    // Race condition mitigation: rollback optimistic update on failure
                    if (this._playPauseSeq !== playPauseSeq) {
                        console.warn('[PlaybackController] play/pause rollback skipped: superseded by newer action', { playPauseSeq, latest: this._playPauseSeq });
                        return;
                    }
                    console.error('PlaybackController: Play/pause change failed, rolling back:', error);

                    window.StateManager.updateState({ playing: previousPlayingState }, 'playbackController');

                    if (window.showToast) {
                        window.showToast('Failed to change playback', 'error');
                    }
                });
        },
        
        /**
         * Toggle play/pause. Used by the on-screen button, the keyboard and the
         * generic play/pause control request. Media keys call setPlaying()
         * directly because they know which direction they want.
         */
        togglePlayPause: function(profileId) {
            const playing = !!(window.StateManager && window.StateManager.getProperty('playing'));
            return this.setPlaying(!playing, profileId, 'toggle');
        },

        /**
         * Play previous song
         * @param {string} profileId - Profile ID
         */
        previousSong: function(profileId) {
            const ae = window.AudioEngine;
            const ct = ae && typeof ae.getCurrentTime === 'function' ? ae.getCurrentTime() : 0;

            // The websocket state handler deliberately does not apply currentTime
            // (the element is the source of truth for the position), so the
            // server's "restarted the current track" answer never reached the
            // element and previous looked like a no-op. Restart locally.
            if (ct > 3 && ae && typeof ae.getActivePlayer === 'function') {
                const player = ae.getActivePlayer();
                if (player) {
                    player.currentTime = 0;
                    window.Helpers?.log?.('[PlaybackController] previous: restarted current track at 0');
                }
                if (window.StateManager) {
                    window.StateManager.updateState({ currentTime: 0 }, 'playbackController');
                }
                if (window.showToast) window.showToast('Previous song!', 'success', 2000);
                this.apiCall('previous', profileId).catch((error) => {
                    console.error('PlaybackController: previous failed', error);
                });
                return;
            }

            // Under 3s: go back to the track that was actually playing before.
            // The server queue after a list-select + shuffle pick often has no
            // earlier entry, so rely on the local history when we have one.
            const prevId = this._songHistory.pop();
            if (prevId) {
                this._navigatingBack = true;
                if (this._navigatingBackTimer) {
                    clearTimeout(this._navigatingBackTimer);
                }
                this._navigatingBackTimer = setTimeout(() => {
                    this._navigatingBack = false;
                    this._navigatingBackTimer = null;
                    console.warn('[PlaybackController] previous-navigation flag timed out; clearing');
                }, 5000);
                const id = profileId || window.globalActiveProfileId || localStorage.getItem('activeProfileId');
                if (window.showToast) window.showToast('Previous song!', 'success', 2000);
                fetch('/api/music/playback/select/' + id + '/' + prevId, {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' }
                }).then((res) => {
                    if (!res.ok) {
                        console.error('PlaybackController: previous select failed with status ' + res.status);
                        this._navigatingBack = false;
                        if (this._navigatingBackTimer) {
                            clearTimeout(this._navigatingBackTimer);
                            this._navigatingBackTimer = null;
                        }
                    }
                }).catch((err) => {
                    console.error('PlaybackController: previous select failed', err);
                    this._navigatingBack = false;
                    if (this._navigatingBackTimer) {
                        clearTimeout(this._navigatingBackTimer);
                        this._navigatingBackTimer = null;
                    }
                });
                return;
            }

            // No local history: let the server decide (queue history or restart).
            if (window.showToast) window.showToast('Previous song!', 'success', 2000);
            this.apiCall('previous', profileId).catch((error) => {
                console.error('PlaybackController: previous failed', error);
            });
        },
        
        /**
         * Play next song
         * @param {string} profileId - Profile ID
         */
        nextSong: function(profileId) {
            // Immediate optimistic feedback
            if (window.showToast) {
                window.showToast('Next song!', 'success', 2000);
            }
            
            // Background API call with error handling
            this.apiCall('next', profileId)
                .catch(error => {
                    if (window.showToast) {
                        window.showToast('Failed to go to next song', 'error');
                    }
                });
        },
        
        /**
         * Cycle shuffle mode
         * @param {string} profileId - Profile ID
         */
        /**
         * Remember the song that was playing before a change, so previous can
         * return to it even when the server queue has no earlier entry.
         */
        recordSongHistory: function(oldValue, newValue) {
            if (!oldValue || !newValue || String(oldValue) === String(newValue)) return;
            if (this._navigatingBack) {
                this._navigatingBack = false;
                if (this._navigatingBackTimer) {
                    clearTimeout(this._navigatingBackTimer);
                    this._navigatingBackTimer = null;
                }
                return;
            }
            this._songHistory.push(String(oldValue));
            if (this._songHistory.length > 25) this._songHistory.shift();
        },

        /**
         * Explicitly set shuffle/repeat on the server.
         *
         * The old endpoints *cycled* the server's own value, so a client and
         * server that disagreed by one step ended in different modes, and the
         * next state broadcast silently reverted the click. Sending the target
         * mode makes both sides converge.
         */
        setModeOnServer: function(kind, mode, profileId) {
            const id = profileId || window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            if (!id || id === 'undefined') {
                window.Helpers.log('PlaybackController: cannot set ' + kind + ' - no profileId');
                return;
            }
            const url = '/api/music/playback/' + kind + '-set/' + id + '/' + encodeURIComponent(mode);
            this.modeGuardUntil = Date.now() + 4000;
            fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' } })
                .then((res) => {
                    if (!res.ok) {
                        console.error('PlaybackController: ' + kind + '-set failed with status ' + res.status);
                    }
                })
                .catch((err) => {
                    console.error('PlaybackController: ' + kind + '-set request failed', err);
                });
        },

        /**
         * Set DJ Mode explicitly on the server.
         *
         * Same reasoning as setModeOnServer: `/dj-mode` toggles the server's own
         * value, so a client/server disagreement (or a concurrent change from
         * another device) flipped both sides apart. `/dj-mode-set` sends the
         * target state and converges.
         */
        setDjModeOnServer: function(active, profileId) {
            const send = (id) => fetch('/api/music/playback/dj-mode-set/' + id + '/' + (active ? 'true' : 'false'), {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' }
            }).then((res) => {
                // Callers roll the optimistic toggle back on rejection, so a
                // non-2xx must reject rather than resolve.
                if (!res.ok) throw new Error('dj-mode-set failed with status ' + res.status);
                return res;
            });

            const id = profileId || window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            if (id && id !== 'undefined' && id !== 'null') {
                return send(id);
            }

            // Same bounded profile bootstrap apiCall uses.
            return new Promise((resolve, reject) => {
                let attempts = 0;
                const check = () => {
                    const pid = window.globalActiveProfileId || localStorage.getItem('activeProfileId');
                    if (pid && pid !== 'undefined' && pid !== 'null') {
                        resolve(send(pid));
                        return;
                    }
                    if (++attempts >= 25) {
                        reject(new Error('PlaybackController: profile id never became available for dj-mode-set'));
                        return;
                    }
                    setTimeout(check, 50);
                };
                check();
            });
        },

        cycleShuffleMode: function(profileId) {
            const currentState = window.StateManager.getState();
            let newMode;
            
            switch (currentState.shuffleMode) {
                case 'OFF':
                    newMode = 'SHUFFLE';
                    break;
                case 'SHUFFLE':
                    newMode = 'SMART_SHUFFLE';
                    break;
                case 'SMART_SHUFFLE':
                    newMode = 'OFF';
                    break;
                default:
                    newMode = 'OFF';
            }
            
            window.StateManager.updateState({ shuffleMode: newMode }, 'playbackController');
            
            if (window.showToast) {
                window.showToast('Shuffle: ' + newMode, 'success', 2000);
            }
            
            // Send the explicit target mode instead of asking the server to
            // cycle its own value (see setModeOnServer).
            this.setModeOnServer('shuffle', newMode, profileId);
        },
        
        /**
          * Toggle DJ Mode
          * @param {string} profileId - Profile ID
          */
        toggleDjMode: function(profileId) {
            if (window.VideoModeCoordinator && window.VideoModeCoordinator.isDjLocked && window.VideoModeCoordinator.isDjLocked()) {
                window.Helpers?.log?.('[DJ] Blocked toggleDjMode â€” DJ locked by VideoModeCoordinator');
                window.Helpers.log('PlaybackController: Blocked DJ Mode toggle â€” DJ locked (video active)');
                return;
            }
            if (window.VideoModeCoordinator && window.VideoModeCoordinator.isVideoActive && window.VideoModeCoordinator.isVideoActive()) {
                window.Helpers?.log?.('[DJ] Blocked toggleDjMode â€” video is active (coordinator)');
                window.Helpers.log('PlaybackController: Blocked DJ Mode toggle â€” video is active (coordinator)');
                return;
            }
            if (window.videoPlaying) {
                window.Helpers?.log?.('[DJ] Blocked toggleDjMode â€” video is active');
                window.Helpers.log('PlaybackController: Blocked DJ Mode toggle â€” video is active');
                return;
            }
            const currentState = window.StateManager.getState();
            const newMode = !currentState.djModeActive;

            if (window.ActionTracker) {
                window.ActionTracker.recordAction('djMode');
            }

            // Monotonic per-action sequence for safe rollback
            this._djModeSeq = (this._djModeSeq || 0) + 1;
            const djModeSeq = this._djModeSeq;

            window.Helpers?.log?.('[DJ] toggleDjMode called, changing:', currentState.djModeActive, '->', newMode);
            window.StateManager.updateState({ djModeActive: newMode }, 'playbackController');
            
            if (window.showToast) {
                window.showToast('Smart Shuffle: ' + (newMode ? 'ON' : 'OFF'), 'success', 2000);
            }
            
            // Send to backend. Explicit target state, not a toggle (see
            // setDjModeOnServer): the echoed broadcast can then never invert it.
            this.setDjModeOnServer(newMode, profileId)
                .then(result => {
                    window.Helpers.log('PlaybackController: DJ Mode toggle result:', result);
                })
                .catch(error => {
                    if (this._djModeSeq !== djModeSeq) {
                        console.warn('[PlaybackController] DJ mode rollback skipped: superseded by newer action', { djModeSeq, latest: this._djModeSeq });
                        return;
                    }
                    console.error('PlaybackController: Failed to toggle DJ Mode:', error);
                    // Revert on failure
                    window.StateManager.updateState({ djModeActive: !newMode }, 'playbackController');
                    if (window.showToast) {
                        window.showToast('DJ Mode toggle failed: ' + (error.message || 'Unknown error'), 'error', 5000);
                    }
                });
        },
        
        /**
         * Cycle repeat mode
         * @param {string} profileId - Profile ID
         */
        cycleRepeatMode: function(profileId) {
            const currentState = window.StateManager.getState();
            let newMode;
            
            switch (currentState.repeatMode) {
                case 'OFF':
                    newMode = 'ONE';
                    break;
                case 'ONE':
                    newMode = 'ALL';
                    break;
                case 'ALL':
                    newMode = 'OFF';
                    break;
                default:
                    newMode = 'OFF';
            }
            
            window.StateManager.updateState({ repeatMode: newMode }, 'playbackController');
            
            if (window.showToast) {
                window.showToast('Repeat: ' + newMode, 'success', 2000);
            }
            
            // Send the explicit target mode instead of asking the server to
            // cycle its own value (see setModeOnServer).
            this.setModeOnServer('repeat', newMode, profileId);
        },
        
        /**
         * Handle audio state changes for buffer management
         * @param {Object} oldState - Previous state
         * @param {Object} newState - Current state
         */
        handleAudioStateChange: function(oldState, newState, source) {
            const playingChanged = newState.playing !== oldState.playing;

            if (playingChanged) {
                if (newState.playing && window.AudioEngine.isPaused()) {
                    if (window.videoPlaying) return;
                    if (window.AudioEngine.isPaused()) {
                        const _songId = (window.StateManager && window.StateManager.getState) ? window.StateManager.getState().currentSongId : null;
                        window.AudioEngine.play().catch((error) => console.error('[PlaybackController] AudioEngine.play() failed', { operation: 'handleAudioStateChange', songId: _songId }, error));
                    }
                    this.pauseStartTime = null;
                } else if (!newState.playing && !window.AudioEngine.isPaused()) {
                    // A websocket "paused" frame can be a stale echo from before
                    // this page started playing. Acting on it pauses the element
                    // that just started ("play() ... interrupted by pause()").
                    if (source === 'websocket' && window.AudioEngine.isRecentLocalPlay(5000)) {
                        window.Helpers?.log?.('PlaybackController: ignoring stale websocket pause right after local play');
                        return;
                    }
                    this.pauseStartTime = Date.now();
                    window.AudioEngine.pause();
                }
            }
        },
        
        /**
         * The server restarted while this page kept playing. Its persisted state
         * comes back as playing=false and its clock restarted from the last saved
         * position, so tell it to resume and hand it the element's real song and
         * position. The element is the source of truth; the position POST bumps
         * positionVersion, so other devices follow without a rewind here.
         *
         * serverSongId is the song in the restart frame. It can be older than the
         * deck: a DJ fade or a track end during the outage could not report itself
         * because the server was down, so its persisted song is one behind.
         */
        reassertAfterServerRestart: function(serverSongId) {
            const ae = window.AudioEngine;
            const player = (ae && typeof ae.getActivePlayer === 'function') ? ae.getActivePlayer() : null;
            if (!player) {
                console.warn('[PlaybackController] cannot re-assert playback after a server restart: no active deck');
                return;
            }
            if (this._restartReassertAt && Date.now() - this._restartReassertAt < 20000) return;

            const profileId = window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            if (!profileId || profileId === 'undefined') {
                console.warn('[PlaybackController] cannot re-assert playback after a server restart without a profile id');
                return;
            }
            this._restartReassertAt = Date.now();

            const deckSongId = player._currentSongId != null ? String(player._currentSongId) : null;
            const position = isFinite(player.currentTime) ? Math.max(0, player.currentTime) : 0;
            const duration = isFinite(player.duration) ? player.duration : 0;
            const songDiffers = deckSongId != null
                && (serverSongId == null || String(serverSongId) !== deckSongId);

            if (player.paused) {
                if (duration > 0 && position >= duration - 1.5) {
                    // The track ran out while the server was down and the
                    // natural end could not be reported. Ask for the next one.
                    window.Helpers?.log?.('[PlaybackController] Server restarted after the track ended; requesting the next song');
                    this.requestNextAfterRestart(deckSongId);
                    return;
                }
                // The outage stopped the deck itself (its stream died with the
                // server, or a DJ fade began into a deck that had errored).
                window.Helpers?.log?.('[PlaybackController] Server restarted while the deck was stopped; resuming song ' +
                    deckSongId + ' at ' + position.toFixed(1) + 's');
                if (ae && typeof ae.resumeAfterServerRestart === 'function') {
                    ae.resumeAfterServerRestart(deckSongId, position);
                }
            }

            window.Helpers?.log?.('[PlaybackController] Server restarted while audio was playing; re-asserting ' +
                (songDiffers ? 'song ' + deckSongId + ' at ' : 'play at ') + position.toFixed(1) + 's');

            if (window.StateManager) {
                window.StateManager.updateState({ playing: true }, 'playbackController');
            }

            // Selecting first restores the cue index and the DJ plan on the
            // server, and its broadcast carries the metadata of the song the
            // deck is already playing. It runs before the position POST so the
            // server's currentTime=0 from the selection is never the last word,
            // and if it fails nothing else is sent: a position for a song the
            // server still considers old would move the wrong playhead.
            const ensureSong = songDiffers
                ? this.apiCall('select', profileId + '/' + encodeURIComponent(deckSongId))
                    .then((res) => {
                        if (!res.ok) throw new Error('HTTP ' + res.status);
                    })
                : Promise.resolve();

            ensureSong
                .then(() => {
                    if (position <= 0) return null;
                    const sendPosition = (attempt) => fetch(
                        '/api/music/playback/position/' + profileId + '/' + position.toFixed(2),
                        { method: 'POST' }
                    ).then((res) => {
                        // A position the server never receives leaves its clock at
                        // the start of the restored song, so its timer advances
                        // early. One retry covers a server still finishing boot.
                        if (!res.ok) throw new Error('HTTP ' + res.status);
                    }).catch((err) => {
                        if (attempt < 2) {
                            return new Promise((resolve) => setTimeout(resolve, 1000))
                                .then(() => sendPosition(attempt + 1));
                        }
                        console.warn('[PlaybackController] Position resync after a server restart failed', err);
                    });
                    return sendPosition(1);
                })
                .then(() => this.apiCall('play', profileId))
                .catch((err) => {
                    console.warn('[PlaybackController] Re-assert after a server restart failed; retrying once', err);
                    this._restartReassertAt = 0;
                    if (this._restartRetryTimer) return;
                    this._restartRetryTimer = setTimeout(() => {
                        this._restartRetryTimer = null;
                        if (window.AudioEngine && window.AudioEngine._userPaused === true) return;
                        this.reassertAfterServerRestart(serverSongId);
                    }, 3000);
                });
        },

        /**
         * The track finished while the server was down, so its end never reached
         * /next. The ended song id lets the server run its natural-end path
         * (Repeat ONE, DJ planning) without the risk of a double advance.
         */
        requestNextAfterRestart: function(endedSongId) {
            const profileId = window.globalActiveProfileId || localStorage.getItem('activeProfileId');
            if (!profileId || profileId === 'undefined') {
                console.warn('[PlaybackController] cannot request the next song after a restart without a profile id');
                return;
            }
            fetch('/api/music/playback/next/' + profileId, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ endedSongId: endedSongId || null }),
                credentials: 'include'
            }).catch((err) => {
                console.warn('[PlaybackController] Next-song request after a server restart failed', err);
            });
        },

        /**
         * Make API call with profile validation
         * @param {string} path - API path
         * @param {string} profileId - Profile ID
         * @param {Object} payload - Request payload
         * @returns {Promise} API response
         */
        apiCall: function(path, profileId, payload = {}) {
            let profileIdValue = profileId;
            
            if (!profileIdValue) {
                // Use async profile resolution like original
                return new Promise((resolve, reject) => {
                    let attempts = 0;
                    const maxAttempts = 25;
                    const checkProfile = () => {
                        if (window.globalActiveProfileId && window.globalActiveProfileId !== 'undefined') {
                            profileIdValue = window.globalActiveProfileId;
                            resolve(fetch(`/api/music/playback/${path}/${profileIdValue}`, {
                                method: 'POST',
                                headers: { 'Content-Type': 'application/json' },
                                body: JSON.stringify(payload)
                            }));
                        } else {
                            attempts += 1;
                            if (attempts >= maxAttempts) {
                                console.error('[PlaybackController] profile id unavailable; aborting API call', { operation: path });
                                reject(new Error('PlaybackController: profile id never became available'));
                                return;
                            }
                            setTimeout(checkProfile, 50);
                        }
                    };
                    checkProfile();
                });
            } else {
                return fetch(`/api/music/playback/${path}/${profileIdValue}`, {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify(payload)
                });
            }
        },
        
        /**
         * Fast resume for same song (no source change needed)
         * @param {string} profileId - Profile ID
         */
        fastResume: function(profileId) {
            if (window.AudioEngine.isPaused()) {
                const _songId = (window.StateManager && window.StateManager.getState) ? window.StateManager.getState().currentSongId : null;
                window.AudioEngine.play().catch((error) => console.error('[PlaybackController] AudioEngine.play() failed', { operation: 'fastResume', songId: _songId }, error));
            }
        },
        
        /**
         * Get pause start time
         * @returns {number|null} Pause start time
         */
        getPauseStartTime: function() {
            return this.pauseStartTime;
        },
        
        /**
         * Get buffer warm duration
         * @returns {number} Buffer warm duration in milliseconds
         */
        getBufferWarmDuration: function() {
            return this.BUFFER_WARM_DURATION;
        }
    };
    
    // Auto-initialize when dependencies are available
    if (window.Helpers && window.StateManager && window.AudioEngine && window.ActionTracker) {
        window.PlaybackController.init();
        
        // Listen for audio state changes
        window.addEventListener('statePropertyChanged', (e) => {
            if (e.detail && e.detail.property === 'currentSongId') {
                window.PlaybackController.recordSongHistory(e.detail.oldValue, e.detail.newValue);
            }
        });

        window.addEventListener('statePropertyChanged', (e) => {
            if (e.detail.property === 'playing') {
                if (window.videoPlaying && e.detail.newValue) return;
                window.PlaybackController.handleAudioStateChange(
                    { playing: !e.detail.newValue },
                    { playing: e.detail.newValue },
                    e.detail.source
                );
            }
        });
    } else {
        // Wait for dependencies
        let attempts = 0;
        const checkDeps = () => {
            attempts++;
            if (window.Helpers && window.StateManager && window.AudioEngine && window.ActionTracker) {
                window.PlaybackController.init();
            } else if (attempts >= 25) {
                const missing = [];
                if (!window.Helpers) missing.push('Helpers');
                if (!window.StateManager) missing.push('StateManager');
                if (!window.AudioEngine) missing.push('AudioEngine');
                if (!window.ActionTracker) missing.push('ActionTracker');
                console.error('[PlaybackController.js] gave up waiting for dependencies: ' + missing.join(', '));
            } else {
                setTimeout(checkDeps, 50);
            }
        };
        setTimeout(checkDeps, 50);
    }
    
})(window);