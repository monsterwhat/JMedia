/**
 * StateManager - Centralized state management with CustomEvent coordination
 * Maintains the musicBar state and coordinates updates across modules
 */
(function(window) {
    'use strict';
    
    window.StateManager = {
        // Core state object (mirrors original musicState)
        state: {
            currentSongId: null,
            songName: "Loading...",
            artist: "Unknown Artist",
            playing: false,
            currentTime: 0,
            duration: 0,
            volume: 0.8,
            shuffleMode: "OFF",
            repeatMode: "OFF",
            cue: [],
            cueSize: 0,
            hasLyrics: false,
            currentSongData: null,

            // Bumped by the server on an explicit reposition (seek from another
            // device, restart, transition). updateState only accepts keys that
            // exist here, so a missing declaration silently dropped remote seeks.
            positionVersion: 0,
            
            // Responsive/UI state properties
            playerExpanded: false,
            playerVisible: true,
            sidePanelOpen: false,
            activeTab: 'playlists',
            searchQuery: '',
            currentSort: 'dateAdded',
            sortDirection: 'desc',
            filteredGenres: [],
            activeModal: null,
            contextMenuVisible: false,
            filterMenuVisible: false,
            profileModalVisible: false,
            volumeSliderVisible: false,
            
            // DJ Mode transition fields (from server)
            djNextSongId: null,
            djEntryTime: 0,
            djExitTime: 0,
            djTransitionPlanned: false,
            djTransitionConfidence: 0,
            // These two are copied only because they are listed here:
            // updateState() ignores keys the default object does not declare.
            // Missing them silently dropped the planner's fade (the client fell
            // back to 8 s) and its tempo nudge.
            djTransitionCrossfade: 0,
            djTransitionRate: 1.0,
            djTransitionReason: '',
            djModeActive: false,
            crossfadeDuration: 0,
            djGenrePool: [],
            djSongsPerGenre: 3,
            djCrossfadeOverride: -1,
            djStrictness: 'MEDIUM',
            djBpmMin: 0,
            djBpmMax: 0,
            djMaxConsecutiveByArtist: 0,
            djSkipsBeforeGenreChange: 1,
            djYearMin: 0,
            djYearMax: 0
        },
        
        // Offline flag management
        isOffline: false,
        
        // Last state save time for periodic saves
        lastStateSave: null,
        
        // State change tracking
        changeListeners: [],
        
        /**
         * Initialize state manager
         */
        init: function() {
            // Set up event listeners for state coordination
            this.setupEventListeners();
            
            // Set initial volume from device manager if available
            // Use updateState to ensure listeners (like AudioEngine) are notified
            if (window.DeviceManager && window.DeviceManager.hasDeviceVolume()) {
                const vol = window.DeviceManager.getDeviceVolume();
                this.updateState({ volume: vol }, 'deviceManager');
            }
            
            // Handle late device manager initialization
            window.addEventListener('deviceVolumeLoaded', (e) => {
                this.updateState({ volume: e.detail.volume }, 'deviceManager');
            });
            
            window.Helpers.log('StateManager initialized');
        },
        
        /**
         * Set up event listeners for CustomEvent coordination
         */
        setupEventListeners: function() {
            // Listen for state update requests from other modules
            window.addEventListener('requestStateUpdate', (e) => {
                this.updateState(e.detail.changes, e.detail.source);
            });
            
            // Listen for state get requests
            window.addEventListener('requestState', (e) => {
                if (e.detail.callback && typeof e.detail.callback === 'function') {
                    e.detail.callback(this.getState());
                }
            });
            
            // Listen for complete state replacement
            window.addEventListener('replaceState', (e) => {
                this.replaceState(e.detail.newState, e.detail.source);
            });
            
            // Listen for audio time updates
            window.addEventListener('audioTimeUpdate', (e) => {
                this.updateState({
                    currentTime: e.detail.currentTime
                }, 'audioEngine');
            });
            
            window.Helpers.log('StateManager event listeners configured');
        },
        
        /**
         * Get current state
         * @returns {Object} Current state (deep clone)
         */
        getState: function() {
            return window.Helpers.deepClone(this.state);
        },
        
        /**
         * Get specific state property
         * @param {string} property - Property name
         * @returns {*} Property value
         */
        getProperty: function(property) {
            return this.state[property];
        },
        
        /**
         * Update state with changes
         * @param {Object} changes - Changes to apply
         * @param {string} source - Source of changes (for logging)
         */
        updateState: function(changes, source = 'unknown') {
            if (!changes || typeof changes !== 'object') {
                console.error('StateManager: Invalid changes object', changes);
                return;
            }
            
            const oldState = window.Helpers.deepClone(this.state);
            let hasChanges = false;
            
            // Apply changes and detect what actually changed
            for (const key in changes) {
                if (changes.hasOwnProperty(key) && this.state.hasOwnProperty(key)) {
                    if (this.state[key] !== changes[key]) {
                        this.state[key] = changes[key];
                        hasChanges = true;
                        window.Helpers.log(`StateManager updated ${key} (${source})`);
                    }
                }
            }
            
            if (hasChanges) {
                this.notifyStateChange(oldState, window.Helpers.deepClone(this.state), changes, source);
            }
        },
        
        /**
         * Replace entire state
         * @param {Object} newState - New state object
         * @param {string} source - Source of change
         */
        replaceState: function(newState, source = 'unknown') {
            if (!newState || typeof newState !== 'object') {
                console.error('StateManager: Invalid new state object', newState);
                return;
            }
            
            const oldState = window.Helpers.deepClone(this.state);
            const hasChanges = !window.Helpers.deepEqual(oldState, newState);
            
            if (hasChanges) {
                // Preserve important properties if not in new state
                const preservedState = {};
                const importantProps = ['volume']; // Properties to preserve from current state
                
                for (const prop of importantProps) {
                    if (this.state.hasOwnProperty(prop) && !newState.hasOwnProperty(prop)) {
                        preservedState[prop] = this.state[prop];
                    }
                }
                
                this.state = {...newState, ...preservedState};
                this.notifyStateChange(oldState, this.state, newState, source);
                
                window.Helpers.log('StateManager replaced entire state from', source);
            }
        },
        
        /**
         * Notify listeners of state change
         * @param {Object} oldState - Previous state
         * @param {Object} newState - Current state
         * @param {Object} changes - Applied changes
         * @param {string} source - Source of changes
         */
        notifyStateChange: function(oldState, newState, changes, source) {
            // Emit main state change event
            window.dispatchEvent(new CustomEvent('musicStateChanged', {
                detail: {
                    oldState: oldState,
                    newState: newState,
                    changes: changes,
                    source: source,
                    timestamp: Date.now()
                }
            }));
            
            // Emit specific change events for easier listening
            for (const key in changes) {
                if (changes.hasOwnProperty(key)) {
                    window.dispatchEvent(new CustomEvent('statePropertyChanged', {
                        detail: {
                            property: key,
                            oldValue: oldState[key],
                            newValue: newState[key],
                            source: source
                        }
                    }));
                }
            }
            
            // Notify manual listeners
            this.changeListeners.forEach(listener => {
                try {
                    listener(oldState, newState, changes, source);
                } catch (error) {
                    console.error('[StateManager] change listener threw', error);
                }
            });
            
            // Trigger periodic save
            this.triggerPeriodicSave();
        },
        
        /**
         * Set offline flag
         * @param {boolean} isOffline - Offline status
         */
        setOffline: function(isOffline) {
            const wasOffline = this.isOffline;
            this.isOffline = !!isOffline;
            
            if (!wasOffline && this.isOffline) {
                // Going offline - trigger state save with current time
                window.dispatchEvent(new CustomEvent('requestStateSave', {
                    detail: { includeCurrentTime: true }
                }));
            }
            
            window.Helpers.log('StateManager offline status changed to', this.isOffline);
            
            // Emit offline status change event
            window.dispatchEvent(new CustomEvent('offlineStatusChanged', {
                detail: {
                    isOffline: this.isOffline,
                    wasOffline: wasOffline
                }
            }));
        },
        
        /**
         * Get offline status
         * @returns {boolean} Current offline status
         */
        isCurrentlyOffline: function() {
            return this.isOffline;
        },
        
        /**
         * Trigger periodic state save (every 5 seconds)
         */
        triggerPeriodicSave: function() {
            const now = Date.now();
            if (!this.lastStateSave || (now - this.lastStateSave) > 5000) {
                this.lastStateSave = now;
                
                window.dispatchEvent(new CustomEvent('requestStateSave', {
                    detail: { includeCurrentTime: true }
                }));
                
                window.Helpers.log('StateManager triggered periodic state save');
            }
        },
        
        /**
         * Add state change listener
         * @param {Function} listener - Listener function
         */
        addChangeListener: function(listener) {
            if (typeof listener === 'function') {
                this.changeListeners.push(listener);
                window.Helpers.log('StateManager added change listener');
            }
        },
        
        /**
         * Remove state change listener
         * @param {Function} listener - Listener function to remove
         */
        removeChangeListener: function(listener) {
            const index = this.changeListeners.indexOf(listener);
            if (index > -1) {
                this.changeListeners.splice(index, 1);
                window.Helpers.log('StateManager removed change listener');
            }
        },
        
        /**
         * Reset state to initial values
         */
        reset: function() {
            const oldState = window.Helpers.deepClone(this.state);
            
            this.state = {
                currentSongId: null,
                songName: "Loading...",
                artist: "Unknown Artist",
                playing: false,
                currentTime: 0,
                duration: 0,
                volume: 0.8,
                shuffleMode: "OFF",
                repeatMode: "OFF",
                cue: [],
                cueSize: 0,
                hasLyrics: false,
                currentSongData: null,
                positionVersion: 0,
                
                // Responsive/UI state properties
                playerExpanded: false,
                playerVisible: true,
                sidePanelOpen: false,
                activeTab: 'playlists',
                searchQuery: '',
                currentSort: 'dateAdded',
                sortDirection: 'desc',
                filteredGenres: [],
                activeModal: null,
                contextMenuVisible: false,
                filterMenuVisible: false,
                profileModalVisible: false,
                volumeSliderVisible: false,
                djGenrePool: [],
                djSongsPerGenre: 3,
                djCrossfadeOverride: -1,
                djStrictness: 'MEDIUM',
                djBpmMin: 0,
                djBpmMax: 0,
                djMaxConsecutiveByArtist: 0,
                djSkipsBeforeGenreChange: 1,
                djYearMin: 0,
                djYearMax: 0,
                djModeActive: false,
                djNextSongId: null,
                djEntryTime: 0,
                djExitTime: 0,
                djTransitionPlanned: false,
                djTransitionConfidence: 0,
                djTransitionCrossfade: 0,
                djTransitionRate: 1.0,
                djTransitionReason: '',
                crossfadeDuration: 0
            };
            
            this.notifyStateChange(oldState, this.state, this.state, 'reset');
            window.Helpers.log('StateManager reset to initial state');
        },
        
        /**
         * Get state summary for debugging
         * @returns {Object} State summary
         */
        getStateSummary: function() {
            return {
                currentSongId: this.state.currentSongId,
                songName: this.state.songName,
                artist: this.state.artist,
                playing: this.state.playing,
                currentTime: this.state.currentTime,
                duration: this.state.duration,
                volume: this.state.volume,
                shuffleMode: this.state.shuffleMode,
                repeatMode: this.state.repeatMode,
                queueLength: this.state.cueSize || 0,
                hasLyrics: this.state.hasLyrics,
                isOffline: this.isOffline,
                listenerCount: this.changeListeners.length,
                
                // Responsive/UI state
                playerExpanded: this.state.playerExpanded,
                playerVisible: this.state.playerVisible,
                sidePanelOpen: this.state.sidePanelOpen,
                activeTab: this.state.activeTab,
                searchQuery: this.state.searchQuery,
                currentSort: this.state.currentSort,
                sortDirection: this.state.sortDirection,
                filteredGenresCount: this.state.filteredGenres.length,
                activeModal: this.state.activeModal,
                contextMenuVisible: this.state.contextMenuVisible,
                filterMenuVisible: this.state.filterMenuVisible,
                profileModalVisible: this.state.profileModalVisible,
                volumeSliderVisible: this.state.volumeSliderVisible
            };
        },
        
        /**
         * Initialize state with restored data (from persistence)
         * @param {Object} restoredState - Previously saved state
         */
        initializeFromRestored: function(restoredState) {
            if (restoredState && typeof restoredState === 'object') {
                // Merge restored state with defaults to handle new properties
                const mergedState = {
                    currentSongId: null,
                    songName: "Loading...",
                    artist: "Unknown Artist",
                    playing: false,
                    currentTime: 0,
                    duration: 0,
                    volume: 0.8,
                    shuffleMode: "OFF",
                    repeatMode: "OFF",
                    djModeActive: false,
                    djGenrePool: [],
                    djSongsPerGenre: 3,
                    djCrossfadeOverride: -1,
                    djStrictness: 'MEDIUM',
                    djBpmMin: 0,
                    djBpmMax: 0,
                    djMaxConsecutiveByArtist: 0,
                    djSkipsBeforeGenreChange: 1,
                    djYearMin: 0,
                    djYearMax: 0,
                    djNextSongId: null,
                    djEntryTime: 0,
                    djExitTime: 0,
                    djTransitionPlanned: false,
                    djTransitionConfidence: 0,
                    djTransitionCrossfade: 0,
                    djTransitionRate: 1.0,
                    djTransitionReason: '',
                    cue: [],
                    cueSize: 0,
                    hasLyrics: false,
                    currentSongData: null,
                    positionVersion: 0,
                    
                    // Responsive/UI state defaults
                    playerExpanded: false,
                    playerVisible: true,
                    sidePanelOpen: false,
                    activeTab: 'playlists',
                    searchQuery: '',
                    currentSort: 'dateAdded',
                    sortDirection: 'desc',
                    filteredGenres: [],
                    activeModal: null,
                    contextMenuVisible: false,
                    filterMenuVisible: false,
                    profileModalVisible: false,
                    volumeSliderVisible: false,
                    
                    // Override with restored values
                    ...restoredState
                };
                
                this.replaceState(mergedState, 'restored');
                window.Helpers.log('StateManager initialized from restored state:', mergedState);
                
                // Sync restored state to server — order matters to eliminate race conditions:
                // dj-mode-set MUST complete BEFORE shuffle-set so the server already has
                // djModeActive=true when setShuffle() reorganises the queue and plans the
                // DJ transition. If shuffle-set fires first, its broadcast overwrites the
                // client's locally-restored djModeActive=true with the server's stale false.
                const needDjSync = restoredState.djModeActive === true;
                const needShuffleSync = restoredState.shuffleMode === 'SMART_SHUFFLE';
                const pid = window.globalActiveProfileId || localStorage.getItem('activeProfileId');
                
                if (pid && (needDjSync || needShuffleSync)) {
                    let syncChain = Promise.resolve();
                    
                    if (needDjSync) {
                        window.Helpers.log('StateManager: Restored DJ Mode - setting on server');
                        syncChain = syncChain.then(() =>
                            fetch(`/api/music/playback/dj-mode-set/${pid}/true`, {
                                method: 'POST',
                                credentials: 'include'
                            })
                        ).then((res) => {
                            if (!res.ok) {
                                console.warn('[StateManager] POST /api/music/playback/dj-mode-set failed with status', res.status);
                                return;
                            }
                            window.Helpers.log('StateManager: DJ Mode set to active on server');
                        });
                    }
                    
                    if (needShuffleSync) {
                        window.Helpers.log('StateManager: Restored Smart Shuffle - activating on server');
                        syncChain = syncChain.then(() =>
                            fetch(`/api/music/playback/shuffle-set/${pid}/SMART_SHUFFLE`, {
                                method: 'POST',
                                credentials: 'include'
                            })
                        ).then((res) => {
                            if (!res.ok) {
                                console.warn('[StateManager] POST /api/music/playback/shuffle-set failed with status', res.status);
                                return;
                            }
                            window.Helpers.log('StateManager: Smart Shuffle activated on server');
                        });
                    }
                    
                    syncChain.catch(e => {
                        console.warn('StateManager: Failed to sync restored state:', e);
                    });
                }
            } else {
                console.debug('StateManager no restored state available');
            }
        },
        
        /**
         * Update responsive UI state
         * @param {Object} uiState - UI state properties to update
         * @param {string} source - Source of changes
         */
        updateUIState: function(uiState, source = 'unknown') {
            if (!uiState || typeof uiState !== 'object') {
                console.error('StateManager: Invalid UI state object', uiState);
                return;
            }
            
            // Filter to only UI-related properties
            const uiProperties = [
                'playerExpanded', 'playerVisible', 'sidePanelOpen', 'activeTab',
                'searchQuery', 'currentSort', 'sortDirection', 'filteredGenres',
                'activeModal', 'contextMenuVisible', 'filterMenuVisible',
                'profileModalVisible', 'volumeSliderVisible'
            ];
            
            const filteredChanges = {};
            uiProperties.forEach(prop => {
                if (uiState.hasOwnProperty(prop)) {
                    filteredChanges[prop] = uiState[prop];
                }
            });
            
            this.updateState(filteredChanges, source);
        },
        
        /**
         * Get current UI state
         * @returns {Object} Current UI state
         */
        getUIState: function() {
            return {
                playerExpanded: this.state.playerExpanded,
                playerVisible: this.state.playerVisible,
                sidePanelOpen: this.state.sidePanelOpen,
                activeTab: this.state.activeTab,
                searchQuery: this.state.searchQuery,
                currentSort: this.state.currentSort,
                sortDirection: this.state.sortDirection,
                filteredGenres: [...this.state.filteredGenres],
                activeModal: this.state.activeModal,
                contextMenuVisible: this.state.contextMenuVisible,
                filterMenuVisible: this.state.filterMenuVisible,
                profileModalVisible: this.state.profileModalVisible,
                volumeSliderVisible: this.state.volumeSliderVisible
            };
        }
    };
    
    // Auto-initialize when dependencies are available
    if (window.Helpers && window.DeviceManager) {
        window.StateManager.init();
    } else {
        // Wait for dependencies
        let attempts = 0;
        const checkDeps = () => {
            attempts++;
            if (window.Helpers && window.DeviceManager) {
                window.StateManager.init();
            } else if (attempts >= 25) {
                const missing = [];
                if (!window.Helpers) missing.push('Helpers');
                if (!window.DeviceManager) missing.push('DeviceManager');
                console.error('[StateManager.js] gave up waiting for dependencies: ' + missing.join(', '));
            } else {
                setTimeout(checkDeps, 50);
            }
        };
        setTimeout(checkDeps, 50);
    }
    
})(window);