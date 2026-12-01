/**
 * TimeController - Time slider control and seek functionality
 * Handles time slider events and seek operations
 */
(function(window) {
    'use strict';
    
    window.TimeController = {
        _seekDebounceTimer: null,
        /**
         * Initialize time controller
         */
init: function() {
            // Bind to a function that returns the currently active player
            // This ensures we always track the correct player (swaps after crossfade)
            this.bindToActivePlayer();
            
            // Also bind slider events
            this.bindTimeSlider();
            
            window.Helpers.log('TimeController: Initialized');
        },
        
        /**
         * Bind timeupdate to whichever deck is active, at the document level.
         *
         * AudioEngine replaces an idle <audio> node every few tracks (Firefox
         * keeps per-element decoder/media-cache state, so the element itself is
         * thrown away). A handler attached with `element.ontimeupdate` is lost
         * with that element: the clock, the progress slider and the saved
         * position then freeze until reload. `timeupdate` does not bubble, but
         * the capture phase still delivers it from either deck to a single
         * document listener, which holds no reference to the replaced nodes and
         * therefore cannot keep them alive (or break the recycling).
         */
        bindToActivePlayer: function() {
            if (this._timeUpdateBound) return;
            this._timeUpdateBound = true;
            const self = this;

            document.addEventListener('timeupdate', function(e) {
                const target = e.target;
                if (!target || target.tagName !== 'AUDIO') return;

                // The outgoing deck also fires timeupdate during a crossfade;
                // only the active deck owns the clock.
                const active = window.AudioEngine ? window.AudioEngine.getActivePlayer() : null;
                if (!active || target !== active) return;

                if (SynchronizationManager.getFlag('draggingSeconds')) return;

                const currentTime = target.currentTime;
                const duration = target.duration || 0;

                // Update state
                if (window.StateManager) {
                    window.StateManager.updateState({ currentTime: currentTime }, 'audioTimeUpdate');
                }

                // Update slider
                self.updateSliderFromState(currentTime, duration);
            }, true);

            window.Helpers.log('TimeController: Timeupdate bound to the active deck (delegated)');
        },
        
        /**
         * Bind time slider events
         */
        bindTimeSlider: function() {
            const slider = document.getElementById('musicProgressBar');
            if (!slider) {
                window.Helpers.log('TimeController: Time slider not found');
                return;
            }
            
            // Mouse down/touch start
            slider.onmousedown = slider.ontouchstart = () => {
                SynchronizationManager.setFlag('draggingSeconds', true);
                window.Helpers.log('TimeController: Time drag started');
            };

            const clearDraggingState = () => {
                try {
                    SynchronizationManager.setFlag('draggingSeconds', false);
                    if (this._seekDebounceTimer) {
                        clearTimeout(this._seekDebounceTimer);
                        this._seekDebounceTimer = null;
                    }
                } catch (error) {
                    console.error('[TimeController] failed to clear dragging state', error);
                }
            };

            // Mouse up/touch end
            slider.onmouseup = slider.ontouchend = () => {
                SynchronizationManager.setFlag('draggingSeconds', false);
                if (this._seekDebounceTimer) {
                    clearTimeout(this._seekDebounceTimer);
                    this._seekDebounceTimer = null;
                }
                this.handleSeek(parseInt(slider.value, 10));
                window.Helpers.log('TimeController: Time drag ended');
            };

            // Additional release/cancel paths
            slider.onpointercancel = () => {
                clearDraggingState();
            };
            window.addEventListener('blur', clearDraggingState.bind(this));
            window.addEventListener('pagehide', clearDraggingState.bind(this));
            document.addEventListener('mouseup', clearDraggingState.bind(this));
            document.addEventListener('touchend', clearDraggingState.bind(this));
            
            // Input change - local only (no server spam)
            slider.oninput = (e) => {
                const newTime = parseInt(e.target.value);
                if (window.StateManager) {
                    window.StateManager.updateState({ currentTime: newTime }, 'timeController');
                }
                if (window.AudioEngine) {
                    window.AudioEngine.setTime(newTime);
                }
                window.dispatchEvent(new CustomEvent('requestUIUpdate', { detail: { source: 'timeController' } }));
            };
            
            window.Helpers.log('TimeController: Time slider bound');
        },
        
        /**
         * Handle time change
         * @param {number} newTime - New time in seconds
         * @param {number} timeout - Timeout for server sync (0 for immediate)
         */
        handleTimeChange: function(newTime, timeout = 0) {
            // Update state immediately for UI responsiveness
            if (window.StateManager) {
                window.StateManager.updateState({ currentTime: newTime }, 'timeController');
            }
            
            // Request audio time update
            if (window.AudioEngine) {
                window.AudioEngine.setTime(newTime);
            }
            
            // Request UI update
            window.dispatchEvent(new CustomEvent('requestUIUpdate', { detail: { source: 'timeController' } }));
            
            // Send to server with debounce
            if (timeout > 0) {
                if (this._seekDebounceTimer) {
                    clearTimeout(this._seekDebounceTimer);
                }
                this._seekDebounceTimer = setTimeout(() => {
                    this._seekDebounceTimer = null;
                    try {
                        this.sendSeekToServer(newTime);
                    } catch (error) {
                        console.error('[TimeController] debounced seek failed', error);
                    }
                }, timeout);
            } else {
                if (this._seekDebounceTimer) {
                    clearTimeout(this._seekDebounceTimer);
                    this._seekDebounceTimer = null;
                }
                this.sendSeekToServer(newTime);
            }
            
            window.Helpers.log('TimeController: Time changed to', newTime, 'seconds');
        },
        
        /**
         * Handle seek operation (delegates to handleTimeChange)
         * @param {number} newTime - New time in seconds
         * @param {number} timeout - Timeout for server sync
         */
        handleSeek: function(newTime, timeout = 0) {
            this.handleTimeChange(newTime, timeout);
            window.Helpers.log('TimeController: Seeked to', newTime, 'seconds');
        },
        
        /**
         * Send seek to server
         * @param {number} time - Time in seconds
         */
        sendSeekToServer: function(time) {
            // Send WebSocket message
            window.dispatchEvent(new CustomEvent('sendWebSocketMessage', {
                detail: {
                    type: 'seek',
                    payload: { value: time }
                }
            }));
            
            window.Helpers.log('TimeController: Seek sent to server:', time, 'seconds');
        },
        
        /**
         * Update slider from state
         * @param {number} currentTime - Current time in seconds
         * @param {number} duration - Total duration in seconds
         */
        updateSliderFromState: function(currentTime, duration) {
            if (SynchronizationManager.getFlag('draggingSeconds')) {
                // Don't update slider while user is dragging
                return;
            }
            
            // Don't update slider during DJ crossfade - causes jumping
            if (SynchronizationManager.getFlag('isCrossfading')) {
                return;
            }
            
            const slider = document.getElementById('musicProgressBar');
            if (slider) {
                // Update slider value
                slider.value = currentTime;
                
                // Update max and progress
                slider.max = duration || 0;
                const progress = duration > 0 ? (currentTime / duration) * 100 : 0;
                slider.style.setProperty('--slider-progress', `${progress}%`);
            }
            
            // Update time text display
            const timeEl = document.getElementById('musicCurrentTime');
            if (timeEl) {
                timeEl.innerText = this.formatTime(Math.floor(currentTime));
            }
        },
        
        /**
         * Format time for display
         * @param {number} seconds - Time in seconds
         * @returns {string} Formatted time string
         */
        formatTime: function(seconds) {
            return window.Helpers.formatTime(seconds);
        },
        
        /**
         * Get current time from audio
         * @returns {number} Current time in seconds
         */
        getCurrentTime: function() {
            return window.AudioEngine ? window.AudioEngine.getCurrentTime() : 0;
        },
        
        /**
         * Get duration from audio
         * @returns {number} Duration in seconds
         */
        getDuration: function() {
            return window.AudioEngine ? window.AudioEngine.getDuration() : 0;
        }
    };
    
    // Auto-initialize when dependencies are available
    if (window.Helpers && window.SynchronizationManager && window.StateManager && window.AudioEngine) {
        window.TimeController.init();
        
        // Listen for state changes to update slider
        window.addEventListener('statePropertyChanged', (e) => {
            if (e.detail.property === 'currentTime' || e.detail.property === 'duration') {
                const state = window.StateManager.getState();
                window.TimeController.updateSliderFromState(state.currentTime, state.duration);
            }
        });
    } else {
        // Wait for dependencies
        let attempts = 0;
        const checkDeps = () => {
            attempts++;
            if (window.Helpers && window.SynchronizationManager && window.StateManager && window.AudioEngine) {
                window.TimeController.init();
            } else if (attempts >= 25) {
                const missing = [];
                if (!window.Helpers) missing.push('Helpers');
                if (!window.SynchronizationManager) missing.push('SynchronizationManager');
                if (!window.StateManager) missing.push('StateManager');
                if (!window.AudioEngine) missing.push('AudioEngine');
                console.error('[TimeController.js] gave up waiting for dependencies: ' + missing.join(', '));
            } else {
                setTimeout(checkDeps, 50);
            }
        };
        setTimeout(checkDeps, 50);
    }
    
})(window);
