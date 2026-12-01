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
         * Bind time slider events.
         *
         * Bound by DELEGATION on the document, not on the element. The music
         * bundle is injected from <head> while #musicProgressBar sits near the
         * bottom of <body> (the same trap VolumeController documents), so
         * binding the element directly regularly ran before it existed and left
         * drag-to-seek dead for the whole session. Delegation also survives the
         * view being re-rendered.
         */
        bindTimeSlider: function() {
            if (this._sliderEventsBound) return;
            this._sliderEventsBound = true;

            const sliderFrom = (node) => (node && typeof node.closest === 'function')
                ? node.closest('#musicProgressBar') : null;

            // A drag is in progress while `dragging` is true. The slider's own
            // release event is not enough: releasing while the pointer is
            // outside the handle fires mouseup/touchend on the document only,
            // which used to clear the flag WITHOUT sending the seek. The local
            // element had already moved via input, so playback was fine but the
            // server (and every other device) kept the old position.
            let dragging = false;

            const endDrag = (commit) => {
                if (!dragging) return;
                dragging = false;
                try {
                    SynchronizationManager.setFlag('draggingSeconds', false);
                    if (this._seekDebounceTimer) {
                        clearTimeout(this._seekDebounceTimer);
                        this._seekDebounceTimer = null;
                    }
                } catch (error) {
                    console.error('[TimeController] failed to clear dragging state', error);
                }
                if (!commit) return;

                // Resolve the element live: a re-rendered bar is a new node.
                const slider = document.getElementById('musicProgressBar');
                if (!slider) return;
                const value = parseInt(slider.value, 10);
                if (!isFinite(value)) {
                    console.warn('[TimeController] not committing seek: slider value is not a number', slider.value);
                    return;
                }
                this.handleSeek(value);
                window.Helpers.log('TimeController: Time drag ended at ' + value + 's');
            };

            const startDrag = () => {
                dragging = true;
                SynchronizationManager.setFlag('draggingSeconds', true);
                window.Helpers.log('TimeController: Time drag started');
            };

            // Press on the handle (or anywhere on the track) starts a drag.
            document.addEventListener('mousedown', (e) => {
                if (sliderFrom(e.target)) startDrag();
            }, true);
            document.addEventListener('touchstart', (e) => {
                if (sliderFrom(e.target)) startDrag();
            }, { capture: true, passive: true });

            // Any release commits, including one outside the handle; endDrag is
            // idempotent, so the extra document listener cannot double-seek.
            document.addEventListener('mouseup', () => endDrag(true));
            document.addEventListener('touchend', () => endDrag(true));

            // Gesture abandoned (or page going away): clear the flag, no seek.
            document.addEventListener('pointercancel', () => endDrag(false), true);
            window.addEventListener('blur', () => endDrag(false));
            window.addEventListener('pagehide', () => endDrag(false));

            // Input change - local only (no server spam). Catches the native
            // slider and the synthetic `input` the mobile scrub area dispatches.
            document.addEventListener('input', (e) => {
                const slider = sliderFrom(e.target);
                if (!slider) return;
                const newTime = parseInt(slider.value, 10);
                if (!isFinite(newTime)) return;
                if (window.StateManager) {
                    window.StateManager.updateState({ currentTime: newTime }, 'timeController');
                }
                if (window.AudioEngine) {
                    window.AudioEngine.setTime(newTime);
                }
            }, true);

            window.Helpers.log('TimeController: Time slider bound (delegated)');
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
