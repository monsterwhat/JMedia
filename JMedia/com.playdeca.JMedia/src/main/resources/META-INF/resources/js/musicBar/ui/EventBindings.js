/**
 * EventBindings - Button and slider event handlers
 * Binds all user interface elements to appropriate functions
 */
(function(window) {
    'use strict';
    
    window.EventBindings = {
        /**
         * Initialize event bindings
         */
        init: function() {
            this.bindPlaybackButtons();
            window.Helpers.log('EventBindings initialized');
        },
        
        /**
         * Bind playback button events
         */
        bindPlaybackButtons: function() {
            // Play/Pause button
            const playPauseBtn = document.getElementById('playPauseBtn');

            // The bundle is injected from <head> while the player bar sits near
            // the bottom of <body>, so this can run before the bar exists. On
            // the music VIEW App.js re-binds after the view loads, but the dock
            // page opts out of the router (window.__DOCK_PAGE__) and had no
            // fallback: the transport buttons were silently left unbound.
            if (!playPauseBtn) {
                this._bindRetries = (this._bindRetries || 0) + 1;
                if (this._bindRetries > 40) {
                    console.warn('[EventBindings] transport buttons never appeared; play/pause/next/prev are unbound');
                    return;
                }
                if (!this._bindTimer) {
                    this._bindTimer = setTimeout(() => {
                        this._bindTimer = null;
                        this.bindPlaybackButtons();
                    }, 250);
                }
                return;
            }
            this._bindRetries = 0;

            if (playPauseBtn) {
                // Remove existing event listeners by cloning and replacing element
                const newPlayPauseBtn = playPauseBtn.cloneNode(true);
                playPauseBtn.parentNode.replaceChild(newPlayPauseBtn, playPauseBtn);
                
                newPlayPauseBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'playPause', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            // Previous button
            const prevBtn = document.getElementById('prevBtn');
            if (prevBtn) {
                const newPrevBtn = prevBtn.cloneNode(true);
                prevBtn.parentNode.replaceChild(newPrevBtn, prevBtn);
                
                newPrevBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'previous', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            // Next button
            const nextBtn = document.getElementById('nextBtn');
            if (nextBtn) {
                const newNextBtn = nextBtn.cloneNode(true);
                nextBtn.parentNode.replaceChild(newNextBtn, nextBtn);
                
                newNextBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'next', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            // Shuffle button
            const shuffleBtn = document.getElementById('shuffleBtn');
            if (shuffleBtn) {
                const newShuffleBtn = shuffleBtn.cloneNode(true);
                shuffleBtn.parentNode.replaceChild(newShuffleBtn, shuffleBtn);
                
                newShuffleBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'shuffle', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            // DJ Mode button
            const djModeBtn = document.getElementById('djModeBtn');
            if (djModeBtn) {
                const newDjModeBtn = djModeBtn.cloneNode(true);
                djModeBtn.parentNode.replaceChild(newDjModeBtn, djModeBtn);
                
                newDjModeBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'dj-mode', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            // Repeat button
            const repeatBtn = document.getElementById('repeatBtn');
            if (repeatBtn) {
                const newRepeatBtn = repeatBtn.cloneNode(true);
                repeatBtn.parentNode.replaceChild(newRepeatBtn, repeatBtn);
                
                newRepeatBtn.onclick = () => {
                    window.dispatchEvent(new CustomEvent('requestPlaybackControl', {
                        detail: { action: 'repeat', profileId: window.globalActiveProfileId }
                    }));
                };
            }
            
            window.Helpers.log('EventBindings: Playback buttons bound');
        },
        
        /**
         * Remove all event bindings
         */
        cleanup: function() {
            const buttons = ['playPauseBtn', 'prevBtn', 'nextBtn', 'shuffleBtn', 'repeatBtn'];
            
            buttons.forEach(btnId => {
                const btn = document.getElementById(btnId);
                if (btn) {
                    btn.onclick = null;
                }
            });
            
            window.Helpers.log('EventBindings: Event bindings cleaned up');
        },
        
        /**
         * Get binding status
         * @returns {Object} Current binding status
         */
        getBindingStatus: function() {
            const buttons = ['playPauseBtn', 'prevBtn', 'nextBtn', 'shuffleBtn', 'repeatBtn'];
            const status = {};
            
            buttons.forEach(btnId => {
                const btn = document.getElementById(btnId);
                status[btnId] = {
                    element: btn,
                    hasOnClick: btn && typeof btn.onclick === 'function'
                };
            });
            
            return status;
        }
    };
    
    // Auto-initialize when dependencies are available
    if (window.Helpers) {
        window.EventBindings.init();
    } else {
        // Wait for dependencies
        let attempts = 0;
        const checkDeps = () => {
            attempts++;
            if (window.Helpers) {
                window.EventBindings.init();
            } else if (attempts >= 25) {
                const missing = [];
                if (!window.Helpers) missing.push('Helpers');
                console.error('[EventBindings.js] gave up waiting for dependencies: ' + missing.join(', '));
            } else {
                setTimeout(checkDeps, 50);
            }
        };
        setTimeout(checkDeps, 50);
    }
    
})(window);