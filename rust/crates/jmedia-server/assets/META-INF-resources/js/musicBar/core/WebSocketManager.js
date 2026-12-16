/**
 * WebSocketManager - WebSocket communication with message queuing
 * Handles WebSocket connection, message processing, and server communication
 */
(function(window) {
    'use strict';
    
    window.WebSocketManager = {
        // WebSocket connection
        ws: null,
        
        // Connection state
        connected: false,
        wasConnected: false,

        // Set on every socket open: lets a reconnect be told apart from the
        // first connect (a restart frame only matters on a reconnect).
        _reconnect: false,
        _connectedAt: 0,
        // Boot id of the server that produced the last state frame. A restart
        // changes it, which makes "the server reloaded persisted state and
        // forced playing=false" recognisable without guessing.
        _lastServerBootId: null,
        _restartRecoveredAt: 0,
        
        // Reconnection timer
        reconnectTimer: null,
        
        reconnectAttempts: 0,
        maxReconnectAttempts: 10,
        baseReconnectDelay: 1000,
        maxReconnectDelay: 30000,
        pollTimer: null,
        pollInterval: 5000,
        
        // Profile ID promise
        profileIdPromise: null,
        
        /**
         * Initialize WebSocket manager
         */
        init: function() {
            this.setupEventListeners();
            this.connect();
            setTimeout(() => {
                if (!this.connected) {
                    this.performResync();
                    this.startPolling();
                }
            }, 3000);
            window.Helpers.log('WebSocketManager initialized');
        },
        
        /**
         * Set up event listeners
         */
        setupEventListeners: function() {
            // Listen for profile changes to reconnect. ProfileManager dispatches
            // 'profileSwitched' on document.body; also accept the generic
            // 'profileChanged' on window for other emitters.
            window.addEventListener('profileChanged', () => {
                this.reconnect();
            });
            if (document.body) {
                document.body.addEventListener('profileSwitched', () => {
                    this.reconnect();
                });
            } else {
                window.addEventListener('DOMContentLoaded', () => {
                    if (document.body) {
                        document.body.addEventListener('profileSwitched', () => {
                            this.reconnect();
                        });
                    }
                }, { once: true });
            }
            
            // iOS suspends the socket while the app is backgrounded; the close
            // event may arrive only on return, or never if the backoff already
            // gave up (10 attempts). Reconnect as soon as the page is visible,
            // restored from bfcache, or back online - and reset the attempt
            // counter so a long background cannot exhaust it.
            const resumeConnection = () => {
                if (document.visibilityState === 'hidden') return;
                const state = this.ws ? this.ws.readyState : null;
                if (state === WebSocket.OPEN || state === WebSocket.CONNECTING) return;
                window.Helpers.log('WebSocketManager resuming connection after page resume');
                this.reconnect();
            };
            document.addEventListener('visibilitychange', resumeConnection);
            window.addEventListener('pageshow', resumeConnection);
            window.addEventListener('online', resumeConnection);

            // Listen for manual send requests
            window.addEventListener('sendWebSocketMessage', (e) => {
                this.send(e.detail.type, e.detail.payload);
            });
            
            // Listen for process WebSocket message events from sync manager
            window.addEventListener('processWebSocketMessage', (e) => {
                this.processMessage(e.detail.message);
            });
            
            window.Helpers.log('WebSocketManager event listeners configured');
        },
        
        /**
         * Connect WebSocket for current profile
         */
        /**
         * Presence heartbeat. The server pings every 10s and the browser answers at the
         * protocol level; this message is a second, JS-level signal for clients whose
         * pong is not delivered. Both refresh the same "still listening" timestamp, so
         * auto-pause can tell a closed laptop from an open tab.
         */
        _startHeartbeat: function() {
            this._stopHeartbeat();
            this._heartbeat = setInterval(() => {
                try {
                    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
                        this.ws.send(JSON.stringify({ type: 'ping' }));
                    }
                } catch (e) {
                    console.warn('[WebSocketManager] presence ping failed:', e);
                }
            }, 15000);
        },

        _stopHeartbeat: function() {
            if (this._heartbeat) {
                clearInterval(this._heartbeat);
                this._heartbeat = null;
            }
        },

        connect: async function() {
            try {
                const profileId = await this.waitForProfileId();
                window.Helpers.log(`WebSocketManager connecting WebSocket for profile: ${profileId}`);
                
                const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
                const wsUrl = `${protocol}//${location.host}/api/music/ws/${profileId}`;
                
                this.ws = new WebSocket(wsUrl);
                
                this.ws.onopen = () => {
                    this._startHeartbeat();
                    this.onOpen();
                };
                
                this.ws.onclose = (event) => {
                    this._stopHeartbeat();
                    this.onClose(event);
                };
                
                this.ws.onerror = (error) => {
                    this.onError(error);
                };
                
                this.ws.onmessage = (event) => {
                    this.onMessage(event);
                };
                
            } catch (error) {
                console.error('[WebSocketManager] Failed to connect WebSocket:', error);
                if (error && error.code === 'NO_PROFILE') {
                    // A profile change event calls reconnect(); a timer cannot help here.
                    return;
                }
                this.scheduleReconnect();
            }
        },
        
        /**
         * Wait for profile ID to be available
         * @returns {Promise} Profile ID
         */
        waitForProfileId: function() {
            if (this.profileIdPromise) {
                return this.profileIdPromise;
            }
            
            this.profileIdPromise = new Promise((resolve, reject) => {
                let attempts = 0;
                const checkProfile = () => {
                    // Prefer the canonical resolver: it filters the literal "null"
                    // / "undefined" values a fresh browser can leave behind.
                    const pid = (window.JMedia && window.JMedia.Helpers
                            && typeof window.JMedia.Helpers.getActiveProfileId === 'function')
                        ? window.JMedia.Helpers.getActiveProfileId()
                        : window.globalActiveProfileId;
                    if (pid && pid !== 'undefined' && pid !== 'null' && window.profileInitialized) {
                        resolve(pid);
                        return;
                    }
                    if (++attempts >= 25) {
                        // Clear the cache so a later profile change can retry, and stop
                        // polling: this promise used to stay pending forever, so every
                        // caller after the first awaited it indefinitely.
                        this.profileIdPromise = null;
                        const err = new Error('[WebSocketManager] profile id unavailable after 25 attempts');
                        err.code = 'NO_PROFILE';
                        reject(err);
                        return;
                    }
                    setTimeout(checkProfile, 50);
                };
                checkProfile();
            });
            
            return this.profileIdPromise;
        },
        
        /**
         * Handle WebSocket open
         */
        onOpen: function() {
            this.connected = true;
            // A state frame that arrives right after this comes from a server
            // that has no in-memory state yet (restart), so its forced
            // playing=false must not be mistaken for a user pause. Recorded
            // before wasConnected flips, so the first connect is not masked.
            this._reconnect = this.wasConnected === true;
            this._connectedAt = Date.now();
            this.reconnectAttempts = 0;
            this.stopPolling();
            window.Helpers.log('WebSocketManager connected');
            
            if (this.reconnectTimer) {
                clearTimeout(this.reconnectTimer);
                this.reconnectTimer = null;
            }
            
            // Set offline status to false
            if (window.StateManager) {
                window.StateManager.setOffline(false);
            }
            
            // Show reconnect toast ONLY on reconnection, not first connect
            if (this.wasConnected && window.showToast) {
                window.showToast('🔗 Network connection restored', 'success', 3000);
            }
            this.wasConnected = true;
            
            // Emit connection event
            window.dispatchEvent(new CustomEvent('websocketConnected', {
                detail: { timestamp: Date.now() }
            }));
            
            // Lightweight resync on reconnect
            this.performResync();
        },

        /**
         * True when this frame comes from a server that restarted since we last
         * saw its state. A boot id is definitive once both sides have one; for an
         * older server without it, a reconnect moments ago is the only signal.
         */
        _isServerRestartedFrame: function(state) {
            const bootId = typeof state.serverBootId === 'string' && state.serverBootId
                ? state.serverBootId
                : null;
            let restarted;
            if (bootId && this._lastServerBootId) {
                restarted = bootId !== this._lastServerBootId;
            } else {
                restarted = !!(this._reconnect && this._connectedAt
                    && Date.now() - this._connectedAt <= 15000);
            }
            if (bootId) this._lastServerBootId = bootId;
            return restarted;
        },

        /**
         * The last local intent was "play". AudioEngine._userPaused is set only
         * by a real pause (button, media key, remote pause that reached pause());
         * the element's own paused flag flips when an outage kills its stream and
         * must not be mistaken for intent - StateManager.playing is flipping in
         * that case too, which is why it is not the source here.
         */
        _localIntentWasPlaying: function() {
            const ae = window.AudioEngine;
            if (!ae) return false;
            if (ae._userPaused === true) return false;
            const player = typeof ae.getActivePlayer === 'function' ? ae.getActivePlayer() : null;
            if (!player || player._currentSongId == null) return false;
            const st = window.StateManager && typeof window.StateManager.getState === 'function'
                ? window.StateManager.getState()
                : null;
            // A page that never played anything on this load (song loaded but
            // paused because the persisted state was paused) must not be
            // auto-started: it has no intent to preserve.
            const playedHere = !!(ae._lastLocalPlayAt && ae._lastLocalPlayAt > 0);
            return !!(st && st.playing === true) || playedHere;
        },

        /**
         * Just after a restart recovery, a resync or a second frame from the
         * same boot can still carry the forced playing=false. Do not let it
         * undo a recovery that already resumed the deck.
         */
        _suppressRestartPause: function() {
            return !!(this._restartRecoveredAt && Date.now() - this._restartRecoveredAt <= 5000);
        },

        /** Song id loaded on the audible deck, or null when it has none. */
        _getDeckSongId: function() {
            const ae = window.AudioEngine;
            const player = (ae && typeof ae.getActivePlayer === 'function') ? ae.getActivePlayer() : null;
            if (!player || player._currentSongId == null) return null;
            return String(player._currentSongId);
        },

        _scheduleRestartReassert: function(serverSongId) {
            if (this._restartReassertTimer) return;
            // Run after this state frame has been applied, so the controller sees
            // a consistent state before it re-asserts song/position/play.
            this._restartReassertTimer = setTimeout(() => {
                this._restartReassertTimer = null;
                if (window.PlaybackController && typeof window.PlaybackController.reassertAfterServerRestart === 'function') {
                    window.PlaybackController.reassertAfterServerRestart(serverSongId);
                }
            }, 0);
        },
        
        onClose: function(event) {
            this.connected = false;
            const code = event ? event.code : null;
            const reason = event ? event.reason : '';
            window.Helpers.log(`WebSocketManager disconnected (code: ${code}, reason: ${reason})`);
            
            if (window.StateManager) {
                window.StateManager.setOffline(true);
            }
            
            const authFailureCodes = [1008, 1003, 1012, 1013, 1014];
            if (code && authFailureCodes.includes(code)) {
                console.warn(`[WebSocketManager] Auth/policy failure (code ${code}): ${reason}. Falling back to HTTP polling.`);
                this.startPolling();
                window.dispatchEvent(new CustomEvent('websocketDisconnected', {
                    detail: { timestamp: Date.now(), code, reason, permanent: true }
                }));
                return;
            }
            
            this.scheduleReconnect();

            // Keep a slow HTTP sync (and presence) alive while the socket is
            // down. The music stream is ordinary HTTP, so playback can continue
            // even when WebSocket upgrades are blocked; onOpen stops this again.
            this.startPolling();
            
            window.dispatchEvent(new CustomEvent('websocketDisconnected', {
                detail: { timestamp: Date.now(), code, reason }
            }));
        },
        
        /**
         * Handle WebSocket error
         * @param {Event} error - WebSocket error
         */
        onError: function(error) {
            this.connected = false;
            console.error('[WebSocketManager] WebSocket error:', error);
            
            // Set offline status
            if (window.StateManager) {
                window.StateManager.setOffline(true);
            }
            
            // Emit error event
            window.dispatchEvent(new CustomEvent('websocketError', {
                detail: { error: error, timestamp: Date.now() }
            }));
        },
        
        /**
         * Handle WebSocket message
         * @param {MessageEvent} event - WebSocket message event
         */
        onMessage: function(event) {
            let message;
            try {
                message = JSON.parse(event.data);
            } catch (e) {
                console.error("[WebSocketManager] Error parsing message:", e);
                return;
            }
            
            // Use synchronization manager for message queuing
            if (window.SynchronizationManager) {
                SynchronizationManager.enqueueMessage(message);
            } else {
                // Fallback: process directly
                this.processMessage(message);
            }
        },
        
        /**
         * Process WebSocket message (internal method)
         * @param {Object} message - Parsed message
         */
        processMessage: function(message) {
            window.Helpers.log('WebSocketManager processing message:', message.type);
            
            switch (message.type) {
                case 'state':
                    this.processStateMessage(message);
                    break;
                case 'history-update':
                    this.processHistoryUpdate(message);
                    break;
                default:
                    window.Helpers.log('WebSocketManager unknown message type:', message.type);
            }
            
            // Emit generic message processed event
            window.dispatchEvent(new CustomEvent('websocketMessageProcessed', {
                detail: { message: message, timestamp: Date.now() }
            }));
        },
        
        /**
         * Process state message
         * @param {Object} message - State message
         */
        processStateMessage: function(message) {
            const state = message.payload;
            if (!state) return;

            const boundPid = window.globalActiveProfileId;
            if (state.profileId != null && boundPid != null && String(state.profileId) !== String(boundPid)) {
                window.Helpers.log('WebSocketManager dropping foreign-profile state: ' + state.profileId + ' !== ' + boundPid);
                return;
            }
            
            // Check for play/pause conflicts with local actions
            const currentState = window.StateManager?.getState();
            const playChanged = state.playing !== currentState?.playing;

            // A restarted server reloads the persisted state and forces
            // playing=false on first access. When its boot id changed and our
            // own last intent was still "play", that frame is the restart
            // snapshot, not a user pause. Its song can also be older than the
            // deck: a DJ fade or a track end during the outage could not report
            // itself (/transition-started, /next both got the 502). A frame that
            // raced the recovery (resync, second broadcast of the same boot)
            // still carries the same forced pause and must not undo it either.
            //
            // An HTTP resync while the socket itself is down is also untrusted
            // for pausing: the server may have reloaded a forced-paused snapshot
            // and the client cannot receive the corrected state until the socket
            // is back. Keeping the local deck is the safe direction there.
            const fromResync = message._resync === true;
            const serverRestarted = this._isServerRestartedFrame(state);
            const localPlaying = this._localIntentWasPlaying();
            const restartReset = state.playing !== true && localPlaying
                && (serverRestarted || this._suppressRestartPause()
                    || (fromResync && this.connected !== true));
            const deckSongId = restartReset ? this._getDeckSongId() : null;
            const staleSong = restartReset && deckSongId != null
                && String(state.currentSongId) !== deckSongId;

            if (!restartReset && playChanged && window.ActionTracker) {
                if (window.ActionTracker.shouldSkipWebSocketMessage('playPause', state)) {
                    window.Helpers.log('WebSocketManager skipping WebSocket state update due to recent local play/pause action');
                    
                    // Still update other state fields but don't override play/pause
                    if (state.currentSongId !== currentState?.currentSongId) {
                        window.dispatchEvent(new CustomEvent('requestStateUpdate', {
                            detail: {
                                changes: {
                                    currentSongId: state.currentSongId,
                                    artist: state.artistName || state.artist,
                                    duration: state.duration
                                },
                                source: 'websocket'
                            }
                        }));
                    }
                    return;
                }
            }
            
            // Update all state properties (excluding currentTime - let audio element be the visual source)
            // When video is active, NEVER let WebSocket override the local playing:false
            const stateUpdates = {
                currentSongId: state.currentSongId,
                artist: state.artistName || state.artist,
                songName: state.songName,
                duration: state.duration,
                shuffleMode: state.shuffleMode,
                repeatMode: state.repeatMode,
                cueSize: state.cueSize,
                djModeActive: state.djModeActive === true,
                djNextSongId: state.djNextSongId,
                djEntryTime: state.djEntryTime,
                djExitTime: state.djExitTime,
                djTransitionPlanned: state.djTransitionPlanned,
                djTransitionConfidence: state.djTransitionConfidence,
                // Without these two the planner's fade and tempo nudge never
                // reach the audio engine: this object is the only path state
                // takes from the socket into StateManager.
                djTransitionCrossfade: state.djTransitionCrossfade,
                djTransitionRate: state.djTransitionRate,
                djTransitionReason: state.djTransitionReason,
                crossfadeDuration: state.crossfadeDuration
            };

            // A recent local shuffle/repeat change wins over the server echo.
            // Without this the next state broadcast reverts the category to the
            // server's old value (SMART_SHUFFLE -> OFF, OFF -> SHUFFLE).
            if (window.PlaybackController && window.PlaybackController.modeGuardUntil
                    && Date.now() < window.PlaybackController.modeGuardUntil && currentState) {
                if (stateUpdates.shuffleMode !== currentState.shuffleMode) {
                    window.Helpers.log('WebSocketManager: holding local shuffleMode ' + currentState.shuffleMode +
                        ' over server ' + stateUpdates.shuffleMode);
                }
                if (stateUpdates.repeatMode !== currentState.repeatMode) {
                    window.Helpers.log('WebSocketManager: holding local repeatMode ' + currentState.repeatMode +
                        ' over server ' + stateUpdates.repeatMode);
                }
                stateUpdates.shuffleMode = currentState.shuffleMode;
                stateUpdates.repeatMode = currentState.repeatMode;
            }

            // A recent local DJ toggle wins over a stale server broadcast,
            // mirroring the play/pause guard above.
            if (currentState && state.djModeActive !== currentState.djModeActive
                    && window.ActionTracker?.shouldSkipWebSocketMessage('djMode', state)) {
                window.Helpers.log('WebSocketManager skipping WebSocket djMode override due to recent local DJ toggle');
                stateUpdates.djModeActive = currentState.djModeActive;
            }

            // Gate DJ and song churn while video is active — prevents the 1s flap
            // where server DJ broadcasts interleave with subtitle cue renders and
            // drive UIUpdater + AudioEngine Blocked setSource spam.
            if (window.videoPlaying) {
                window.Helpers.log('WebSocketManager: Video active — blocking DJ/music state churn');
                window.Helpers?.log?.('[WebSocketManager] Video active — blocking DJ/music state churn');
                if (currentState) {
                    stateUpdates.djModeActive = currentState.djModeActive;
                    stateUpdates.djNextSongId = currentState.djNextSongId;
                    stateUpdates.djEntryTime = currentState.djEntryTime;
                    stateUpdates.djExitTime = currentState.djExitTime;
                    stateUpdates.djTransitionPlanned = currentState.djTransitionPlanned;
                    stateUpdates.djTransitionConfidence = currentState.djTransitionConfidence;
                    stateUpdates.djTransitionReason = currentState.djTransitionReason;
                    stateUpdates.crossfadeDuration = currentState.crossfadeDuration;
                    // Block song/image churn that fires [UIUpdater] Updating images for song while video plays
                    if (state.currentSongId !== currentState.currentSongId) {
                        window.Helpers.log('WebSocketManager: Video active — blocking song change ' + currentState.currentSongId + ' -> ' + state.currentSongId);
                        window.Helpers?.log?.('[WebSocketManager] Blocked song change while video active:', currentState.currentSongId, '->', state.currentSongId);
                        stateUpdates.currentSongId = currentState.currentSongId;
                        stateUpdates.artist = currentState.artist;
                        stateUpdates.songName = currentState.songName;
                        stateUpdates.duration = currentState.duration;
                        stateUpdates.currentSongData = currentState.currentSongData;
                    }
                    stateUpdates.cueSize = currentState.cueSize;
                    stateUpdates.shuffleMode = currentState.shuffleMode;
                    stateUpdates.repeatMode = currentState.repeatMode;
                } else {
                    stateUpdates.djModeActive = false;
                    stateUpdates.djTransitionPlanned = false;
                }
            }

            if (!window.videoPlaying) {
                // A restarted server has no in-memory state and reloads the
                // persisted one, forcing playing=false on first access. That frame
                // is not a user pause: while our own intent is still "play",
                // keep playing it and let the server be re-asserted below
                // (play + real song + real position).
                if (restartReset) {
                    stateUpdates.playing = true;
                    if (serverRestarted) {
                        this._restartRecoveredAt = Date.now();
                    }
                    if (staleSong) {
                        window.Helpers?.log?.('[WebSocketManager] Server restart frame still names song ' +
                            state.currentSongId + ' but the deck plays ' + deckSongId +
                            '; keeping the deck and re-asserting it');
                        stateUpdates.currentSongId = deckSongId;
                    }
                    if (serverRestarted) {
                        this._scheduleRestartReassert(state.currentSongId);
                    }
                } else {
                    stateUpdates.playing = state.playing;
                }
            } else {
                // While video is active, never let server override local playing:false
                window.Helpers.log('WebSocketManager: Video active — preserving local playing:' + (currentState ? currentState.playing : false));
            }

            // The element is the source of truth for the position during normal
            // playback, so broadcast currentTime is deliberately not applied on
            // every tick. Two broadcasts do carry an authoritative position: an
            // explicit server-side reposition (seek on another device, restart,
            // transition — signalled by positionVersion) and a song change (the
            // server resets currentTime to that song's start/entry point).
            // Without this a reload or a cross-device seek resumed at 0:00.
            if (!window.videoPlaying) {
                const serverVersion = typeof state.positionVersion === 'number' ? state.positionVersion : null;
                const localVersion = currentState && typeof currentState.positionVersion === 'number'
                    ? currentState.positionVersion
                    : null;
                const songChanged = !restartReset
                    && String(state.currentSongId) !== String(currentState ? currentState.currentSongId : null);

                if (serverVersion !== null) {
                    stateUpdates.positionVersion = serverVersion;
                    // A DECREASE means the server restarted: its counter is
                    // in-memory and starts over at 0. The persisted currentTime is
                    // from before the restart, so applying it would jump the
                    // playhead backwards by the restart duration. Later increases
                    // are real seeks again.
                    const increased = localVersion !== null ? serverVersion > localVersion : true;
                    if (increased || songChanged) {
                        stateUpdates.currentTime = typeof state.currentTime === 'number' ? state.currentTime : 0;
                    }
                } else if (songChanged) {
                    // Server without positionVersion: still start a song change
                    // from its own position instead of the previous song's.
                    stateUpdates.currentTime = 0;
                }
            }

            window.dispatchEvent(new CustomEvent('requestStateUpdate', {
                detail: {
                    changes: stateUpdates,
                    source: 'websocket'
                }
            }));
            
            // Handle queue changes
            const queueChanged = state.cueSize !== currentState?.cueSize;
            const queueLengthChanged = (currentState?.cueSize || 0) !== (state.cueSize || 0);
            
            if (queueChanged || queueLengthChanged) {
                window.dispatchEvent(new CustomEvent('queueChanged', {
                    detail: {
                        queueSize: state.cueSize || 0,
                        queueChanged: queueChanged,
                        queueLengthChanged: queueLengthChanged
                    }
                }));
            }
            
            // Handle song changes. A restart frame can still name the song the
            // server persisted before the outage; the deck may already be on a
            // later one, so that would report a backwards switch.
            if (!restartReset && state.currentSongId !== currentState?.currentSongId) {
                window.dispatchEvent(new CustomEvent('songChanged', {
                    detail: {
                        oldSongId: currentState?.currentSongId,
                        newSongId: state.currentSongId,
                        state: state
                    }
                }));
            }
        },
        
        /**
         * Process history update message
         * @param {Object} message - History update message
         */
        processHistoryUpdate: function(message) {
            window.Helpers.log('WebSocketManager processing history update');
            
            // Trigger history refresh
            if (window.refreshHistory) {
                window.refreshHistory();
            } else {
                // Wait a bit and try again in case history.js hasn't loaded yet
                setTimeout(() => {
                    if (window.refreshHistory) {
                        window.refreshHistory();
                    }
                }, 100);
            }
            
            // Emit history update event
            window.dispatchEvent(new CustomEvent('historyUpdate', {
                detail: { message: message, timestamp: Date.now() }
            }));
        },
        
        /**
         * Check if queue has changed
         * @param {Array} newCue - New queue
         * @param {Array} oldCue - Old queue
         * @returns {boolean} True if changed
         */
        hasQueueChanged: function(newCue, oldCue) {
            if (!newCue && !oldCue) {
                return false;
            }
            if (!newCue || !oldCue) {
                return true;
            }
            if (newCue.length !== oldCue.length) {
                return true;
            }
            
            // Quick check first and last items
            if (newCue[0] !== oldCue[0] || newCue[newCue.length - 1] !== oldCue[oldCue.length - 1]) {
                return true;
            }
            
            // Only do full comparison if quick checks pass
            return JSON.stringify(newCue) !== JSON.stringify(oldCue);
        },
        
        /**
         * Perform lightweight resync on reconnect
         */
        performResync: function() {
            try {
                const pid = window.globalActiveProfileId || null;
                if (pid) {
                    window.Helpers.log('WebSocketManager: performResync fetching state for profile', pid);
                    fetch(`/api/music/playback/state/${pid}`)
                        .then(r => {
                            if (!r.ok) {
                                console.error('WebSocketManager: resync fetch failed with status', r.status);
                                return null;
                            }
                            return r.json();
                        })
                        .then(data => {
                            // Normalize to a state payload if possible. The REST
                            // endpoint wraps PlaybackState in ApiResponse
                            // ({ success, data }); reading only payload/state
                            // meant the wrapper itself was used as the state,
                            // so every field (currentSongId, serverTime, ...)
                            // was undefined.
                            let payload = null;
                            if (data !== null && data !== undefined) {
                                payload = data.data ?? data.payload ?? data.state ?? data;
                            }
                            
                            if (!payload || typeof payload !== 'object') {
                                window.Helpers.log('WebSocketManager: resync got empty/null payload');
                                return;
                            }
                            
                            // Java PlaybackState uses 'serverTime' (not 'timestamp')
                            const serverTimestamp = payload.serverTime || payload.timestamp;
                            window.Helpers.log('WebSocketManager: resync payload received, serverTime:', payload.serverTime, 'songName:', payload.songName, 'currentSongId:', payload.currentSongId);
                            
                            if (serverTimestamp) {
                                // Get localStorage state for age comparison (per-profile key)
                                const savedState = (window.StatePersistence && typeof window.StatePersistence.getSavedState === 'function')
                                    ? (window.StatePersistence.getSavedState() || {})
                                    : {};
                                
                                if (savedState.timestamp) {
                                    const localStorageAge = Date.now() - savedState.timestamp;
                                    const serverAge = Date.now() - serverTimestamp;
                                    
                                    // Only use server state if it's newer than localStorage
                                    if (serverAge < localStorageAge) {
                                        window.Helpers.log('WebSocketManager: server state is newer - overriding localStorage');
                                        this.processStateMessage({ type: 'state', payload: payload, _resync: true });
                                    } else {
                                        window.Helpers.log('WebSocketManager: server state is older - using localStorage state');
                                    }
                                } else {
                                    // No localStorage state - use server state
                                    window.Helpers.log('WebSocketManager: no localStorage state - applying server state');
                                    this.processStateMessage({ type: 'state', payload: payload, _resync: true });
                                }
                            } else {
                                // No timestamp available - apply state anyway (first load / fresh state)
                                window.Helpers.log('WebSocketManager: no timestamp on payload - applying server state directly');
                                this.processStateMessage({ type: 'state', payload: payload, _resync: true });
                            }
                        })
                        .catch((err) => {
                            console.error('WebSocketManager: resync fetch error:', err.message || err);
                        });
                }
            } catch (e) {
                console.error('WebSocketManager: resync error:', e.message || e);
            }
        },
        
        /**
         * Send WebSocket message
         * @param {string} type - Message type
         * @param {Object} payload - Message payload
         */
        send: function(type, payload) {
            if (this.ws && this.ws.readyState === WebSocket.OPEN) {
                const message = JSON.stringify({ type, payload });
                this.ws.send(message);
                window.Helpers.log('WebSocketManager sent message:', type, payload);
                
                // Emit send event
                window.dispatchEvent(new CustomEvent('websocketMessageSent', {
                    detail: { type, payload, timestamp: Date.now() }
                }));
            } else {
                window.Helpers.log('WebSocketManager: Cannot send message - WebSocket not connected:', type);
            }
        },
        
        /**
         * Reconnect WebSocket
         */
        reconnect: function() {
            window.Helpers.log('WebSocketManager reconnecting...');
            this.reconnectAttempts = 0;
            this.profileIdPromise = null;
            
            if (this.reconnectTimer) {
                clearTimeout(this.reconnectTimer);
                this.reconnectTimer = null;
            }
            
            if (this.ws) {
                this.ws.close();
                this.ws = null;
            }
            
            this.connected = false;
            this.connect();
        },
        
        /**
         * Schedule reconnection attempt
         * @param {number} delay - Delay in milliseconds
         */
        scheduleReconnect: function() {
            if (this.reconnectTimer) {
                clearTimeout(this.reconnectTimer);
            }

            // Never give up: a dev-mode restart or a deploy can outlast any
            // fixed budget, and a page that abandoned the socket stayed silent
            // and out of sync until it was reloaded by hand.
            if (this.reconnectAttempts === this.maxReconnectAttempts) {
                console.warn('[WebSocketManager] Reconnect attempts exhausted; continuing at the maximum interval');
            }

            const delay = Math.min(
                this.baseReconnectDelay * Math.pow(2, Math.min(this.reconnectAttempts, 10)),
                this.maxReconnectDelay
            );
            this.reconnectAttempts++;
            
            window.Helpers.log(`WebSocketManager reconnecting in ${delay}ms (attempt ${this.reconnectAttempts})`);
            
            this.reconnectTimer = setTimeout(() => {
                this.connect();
            }, delay);
        },
        
        /**
         * Get connection status
         * @returns {Object} Connection status
         */
        getConnectionStatus: function() {
            return {
                connected: this.connected,
                websocket: this.ws,
                readyState: this.ws ? this.ws.readyState : WebSocket.CLOSED,
                hasReconnectTimer: this.reconnectTimer !== null
            };
        },
        
        /**
         * Disconnect WebSocket
         */
        disconnect: function() {
            if (this.reconnectTimer) {
                clearTimeout(this.reconnectTimer);
                this.reconnectTimer = null;
            }
            
            if (this.ws) {
                this.ws.close();
                this.ws = null;
            }
            
            this.connected = false;
            window.Helpers.log('WebSocketManager disconnected');
        },
        
        startPolling: function() {
            if (this.pollTimer) return;
            window.Helpers.log('WebSocketManager: starting HTTP state polling fallback');
            this.pollTimer = setInterval(() => {
                this.performResync();
            }, this.pollInterval);
        },
        
        stopPolling: function() {
            if (this.pollTimer) {
                clearInterval(this.pollTimer);
                this.pollTimer = null;
                window.Helpers.log('WebSocketManager: stopped HTTP state polling');
            }
        }
    };
    
    // Auto-initialize when dependencies are available
    if (window.Helpers && window.StateManager && window.SynchronizationManager) {
        window.WebSocketManager.init();
    } else {
        // Wait for dependencies
        let attempts = 0;
        const checkDeps = () => {
            attempts++;
            if (window.Helpers && window.StateManager && window.SynchronizationManager) {
                window.WebSocketManager.init();
            } else if (attempts >= 25) {
                const missing = [];
                if (!window.Helpers) missing.push('Helpers');
                if (!window.StateManager) missing.push('StateManager');
                if (!window.SynchronizationManager) missing.push('SynchronizationManager');
                console.error('[WebSocketManager.js] gave up waiting for dependencies: ' + missing.join(', '));
            } else {
                setTimeout(checkDeps, 50);
            }
        };
        setTimeout(checkDeps, 50);
    }
    
})(window);