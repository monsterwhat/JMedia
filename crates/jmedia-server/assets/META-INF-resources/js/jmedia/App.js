(function(window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};
    let _fetchFragmentFallbackWarned = false;

    class App {
        constructor() {
        this.routes = {
            '/': 'music', '/music': 'music', '/video': 'video',
            '/video-classic': 'video-classic',
            '/settings': 'settings', '/import': 'import'
        };
            this.currentView = null;
        }

        async init() {
            window.addEventListener('popstate', () => this.handleRoute());

            const layout = document.getElementById('standard-layout');
            if (layout && localStorage.getItem('sidebarCollapsed') === 'true') {
                layout.classList.add('collapsed');
            }

            this.applyCachedSidebarPref();
            this.applySidebarPref().catch(e => console.error('[App] Failed to load sidebar preference:', e));

            await this.checkAdmin();
            this.handleRoute();
        }

        applyCachedSidebarPref() {
            const layout = document.getElementById('standard-layout');
            if (!layout) return;
            const cached = localStorage.getItem('sidebarPosition');
            if (cached === 'right') layout.classList.add('sidebar-right');
            else if (cached === 'left') layout.classList.remove('sidebar-right');
        }

        async checkAdmin() {
            try {
                const res = await fetch('/api/auth/is-admin');
                const json = await res.json();
                const isAdmin = json.data && json.data.isAdmin;
                document.querySelectorAll('.admin-only').forEach(el => {
                    el.style.display = isAdmin ? (el.classList.contains('nav-item') ? 'flex' : 'block') : 'none';
                });
            } catch (e) {
                console.error('[App] Failed to check admin status:', e);
                document.querySelectorAll('.admin-only').forEach(el => el.style.display = 'none');
            }
        }

        async applySidebarPref() {
            try {
                const profileId = JMedia.Helpers.getActiveProfileId();
                if (!profileId) { console.debug('[App] sidebar pref skipped: no active profile'); return; }
                const res = await fetch(`/api/settings/${profileId}/sidebar-position`);
                if (!res.ok) return;
                const json = await res.json();
                if (json && json.data) {
                    const layout = document.getElementById('standard-layout');
                    if (layout) {
                        if (json.data === 'right') layout.classList.add('sidebar-right');
                        else layout.classList.remove('sidebar-right');
                    }
                    localStorage.setItem('sidebarPosition', json.data);
                }
            } catch (e) {
                console.error('[App] Failed to load sidebar preference:', e);
            }
        }

        navigate(path) {
            if (window.location.pathname === path && !path.includes('?')) {
                if (path === '/video') {
                    this.handleRoute('/video');
                } else if (path === '/video-classic') {
                    if (window.videoSPA) window.videoSPA.goHome();
                } else if (path === '/' && window.loadMobilePlaylistSongs) {
                    window.loadMobilePlaylistSongs(0);
                    history.pushState(null, null, '/');
                } else {
                    this.handleRoute();
                }
                return;
            }
            history.pushState(null, null, path);
            this.handleRoute();
        }

        handleRoute() {
            const path = window.location.pathname;

            // The default music page is the dock, which is its own document. A
            // music route reached inside the SPA (an old link, a stale
            // pushState) has to become a real page load. The dock itself also
            // runs this router, so it opts out with window.__DOCK_PAGE__.
            if (!window.__DOCK_PAGE__ && (path === '/' || path === '/music')) {
                window.location.replace('/music');
                return;
            }
            // Route-split guard: music-bundle-loader.js skips ~1 MB of music JS on
            // /video* routes. Switching client-side to a music-capable view from
            // there would render the music UI with no engine (no AudioEngine, no
            // MusicBarInit). Force a real document load so the bundle runs.
            if (window.__musicBundleSkipped && path.indexOf('/video') !== 0) {
                console.log('[App] Music bundle was skipped on a video route; reloading for ' + path);
                window.location.reload();
                return;
            }
            let viewName = this.routes[path] || 'music';
            if (path.startsWith('/music-classic')) {
                viewName = 'music';
            } else if (path.startsWith('/video-classic')) {
                viewName = 'video-classic';
            } else if (path.startsWith('/video-test')) {
                // Old bookmark redirect — preserve query params
                const search = window.location.search;
                window.history.replaceState(null, '', '/video' + search);
                viewName = 'video';
            } else if (path.startsWith('/video')) {
                viewName = 'video';
            }
            if (path.startsWith('/settings')) viewName = 'settings';
            if (path.startsWith('/import')) viewName = 'import';
            this.loadView(viewName);
        }

        async loadView(viewName) {
            // A single client-side navigation can reach loadView twice: an
            // in-flight route change plus a second handleRoute()/navigate() for
            // the same path. Both calls pass the currentView check below because
            // currentView is only assigned after the fetch resolves, so both
            // inject the view and run executeScripts(). The second execution of
            // cinema-mode.js then throws "Identifier 'heroItems' has already
            // been declared" and the rest of that script never runs. Coalesce
            // duplicate loads instead of executing the view twice.
            if (this._loadingView === viewName) {
                console.log('[App] loadView(' + viewName + ') already in flight; ignoring duplicate');
                return;
            }
            if (this.currentView === viewName) {
                // Only the classic video view is driven by VideoSPA; the default
                // cinema /video view has no #spa-content and must not be routed
                // through videoSPA.switchSection (it would tear down its player).
                if (viewName === 'video-classic') {
                    const urlParams = new URLSearchParams(window.location.search);
                    const section = urlParams.get('section') || 'home';
                    const params = {};
                    urlParams.forEach((v, k) => { if (k !== 'section') params[k] = v; });
                    if (window.videoSPA) window.videoSPA.switchSection(section, params, true);
                }
                return;
            }

            if (this.currentView === 'video' && viewName !== 'video') {
                sessionStorage.setItem('videoSuppressAutoResume', 'true');
                if (window.videoSPA && typeof window.videoSPA.destroyCurrentPlayer === 'function') {
                    window.videoSPA.destroyCurrentPlayer();
                }
            }

            // Leaving the settings view: stop the video scan poll and release any
            // per-view state. teardownVideoSettingsView existed but was never
            // called, so a scan poll outlived the view it belonged to.
            if (this.currentView === 'settings' && viewName !== 'settings'
                    && typeof window.teardownVideoSettingsView === 'function') {
                try {
                    window.teardownVideoSettingsView();
                } catch (e) {
                    console.warn('[App] video settings teardown failed:', e);
                }
            }

            const container = document.getElementById('app-content');

            const navGen = (this._navGen = (this._navGen || 0) + 1);
            this._loadingView = viewName;
            // Show the global loading overlay while the target view fetches and
            // injects, so client-side navigation feels like a page change.
            if (window.JMediaSplash) {
                var splashEl = document.getElementById('jmedia-splash');
                var targetDark = viewName === 'video' || viewName === 'video-classic'
                    || document.documentElement.getAttribute('data-theme') === 'dark';
                if (splashEl) splashEl.classList.toggle('is-dark', targetDark);
                window.JMediaSplash.show();
            }
            container.innerHTML = this.getViewSkeleton(viewName);

            try {
                const response = await fetch(`/views/${viewName}.html?v=13`);
                if (navGen !== this._navGen) {
                    if (this._loadingView === viewName) this._loadingView = null;
                    return;
                }
                if (!response.ok) throw new Error(`View not found: ${viewName}`);
                const html = await response.text();
                if (navGen !== this._navGen) {
                    if (this._loadingView === viewName) this._loadingView = null;
                    return;
                }

                // Remove only previous page classes (*-page), preserving every other
                // body class other modules may have added (video-active, cinema-mode, ...).
                Array.from(document.body.classList).forEach((cls) => {
                    if (cls.endsWith('-page')) document.body.classList.remove(cls);
                });
                document.body.classList.add(`${viewName}-page`);
                container.innerHTML = html;
                this.currentView = viewName;

                const viewLabels = { music: 'Music', video: 'Video', 'video-classic': 'Video Classic', settings: 'Settings', import: 'Import' };
                const label = window.location.pathname.indexOf('/music-classic') === 0
                    ? 'Music Classic'
                    : (viewLabels[viewName] || viewName);
                if (window.Breadcrumbs) window.Breadcrumbs.set([label]);

                const isVideoPage = viewName === 'video' || viewName === 'video-classic';
                // cinema-mode.js hides the music shell with inline styles and
                // keeps a MutationObserver alive; leaving /video must undo both
                // (otherwise the music sidebar/player stay hidden).
                if (!isVideoPage && typeof window._cleanupCinemaMode === 'function') {
                    try {
                        window._cleanupCinemaMode();
                    } catch (e) {
                        console.error('[App] cinema-mode cleanup failed', e);
                    }
                }
                if (window.VideoModeCoordinator) {
                    window.VideoModeCoordinator.setVideoMode(isVideoPage, 'App.loadView:' + viewName);
                    if (isVideoPage) {
                        var coordPlayers = window.AudioEngine ? [window.AudioEngine.audio, window.AudioEngine.audioNext] : [];
                        for (var _ai = 0; _ai < coordPlayers.length; _ai++) {
                            var _ap = coordPlayers[_ai];
                            if (_ap) {
                                try { _ap.removeAttribute('src'); _ap.load(); } catch (e) { console.error('[App] clear audio src failed', e); }
                            }
                        }
                    }
                } else {
                    var musicPlayer = document.querySelector('.persistent-music-player') ||
                                       document.querySelector('.mobile-player') ||
                                       document.getElementById('musicPlayerContainer');
                    if (isVideoPage) {
                        window.videoPlaying = true;
                        document.body.classList.add('video-active');
                        document.body.setAttribute('data-video-active', 'true');
                        if (musicPlayer) {
                            musicPlayer.style.setProperty('display', 'none', 'important');
                            musicPlayer.classList.add('video-active');
                        }
                        if (window.AudioEngine) {
                            window.AudioEngine.pause();
                            var players = [window.AudioEngine.audio, window.AudioEngine.audioNext];
                            players.forEach(function(a) {
                                if (a) {
                                    a.pause();
                                    a.removeAttribute('src');
                                    a.load();
                                }
                            });
                            if (window.AudioEngine._isCrossfading) {
                                window.AudioEngine._isCrossfading = false;
                            }
                        }
                        document.querySelectorAll('audio').forEach(function(a) {
                            a.pause();
                            a.removeAttribute('src');
                            a.load();
                        });
                        if (window.DjTransitionManager) {
                            window.DjTransitionManager.suspendForVideo();
                        }
                        if (window.StateManager) {
                            window.StateManager.updateState({ playing: false }, 'app.videoPage');
                        }
                    } else {
                        window.videoPlaying = false;
                        document.body.classList.remove('video-active');
                        document.body.setAttribute('data-video-active', 'false');
                        if (musicPlayer) {
                            musicPlayer.style.removeProperty('display');
                            musicPlayer.classList.remove('video-playing', 'video-active');
                        }
                    }
                }

                // Keep the browser tab title/favicon in sync with the current view.
                if (isVideoPage) {
                    JMedia.PageChrome.setVideoHome();
                } else if (viewName === 'music') {
                    if (window.StateManager && window.StateManager.getState().currentSongId && window.UIUpdater) {
                        window.UIUpdater.forceRefresh();
                    } else {
                        JMedia.PageChrome.setMusicHome();
                    }
                } else if (viewName === 'settings') {
                    if (JMedia.PageChrome && typeof JMedia.PageChrome.set === 'function') {
                        JMedia.PageChrome.set('Settings - JMedia');
                    }
                } else if (viewName === 'import') {
                    if (JMedia.PageChrome && typeof JMedia.PageChrome.set === 'function') {
                        JMedia.PageChrome.set('Import - JMedia');
                    }
                }

                this.updateSidebar(viewName);
                this.executeScripts(container);
                if (window.htmx) htmx.process(container);

                if (viewName === 'video-classic' && window.videoSPA) window.videoSPA.init();
                if (viewName === 'import' && window.initImportView) window.initImportView();
                if (viewName === 'music') {
                    const initMusicView = () => {
                        // The user may have navigated away while the bundle or
                        // the profile was still resolving.
                        if (this.currentView !== 'music') return;
                        if (window.loadMobilePlaylists) window.loadMobilePlaylists();
                        if (window.initEventBindings) window.initEventBindings();
                        const urlParams = new URLSearchParams(window.location.search);
                        const tab = urlParams.get('tab');
                        if (tab && window.switchToTab) {
                            window.switchToTab(tab);
                        } else if (window.loadMobilePlaylistSongs) {
                            window.loadMobilePlaylistSongs(0);
                        }
                    };
                    const hasProfile = () => !!(window.JMedia && JMedia.Helpers && JMedia.Helpers.getActiveProfileId());
                    const whenProfileReady = (fn) => {
                        if (hasProfile()) { fn(); return; }
                        let done = false;
                        const run = () => {
                            if (done) return;
                            done = true;
                            document.body.removeEventListener('profileReady', run);
                            fn();
                        };
                        document.body.addEventListener('profileReady', run);
                        // Safety net: never leave the view uninitialised if the
                        // event already fired or no profile exists at all.
                        if (window.profileInitialized) { run(); }
                        setTimeout(run, 6000);
                    };
                    const afterBundle = () => {
                        if (this.currentView !== 'music') return;
                        whenProfileReady(initMusicView);
                    };
                    // The music bundle is injected asynchronously by
                    // music-bundle-loader.js. On a cold load its modules
                    // (MusicIndex.js, MobileApp.js, ...) can finish AFTER this
                    // view has been injected, so an immediate init finds
                    // loadMobilePlaylistSongs/initEventBindings undefined and
                    // the song list stays on its skeleton forever (the race
                    // only shows on Chromium; Firefox happens to win it).
                    // Then wait for the profile: MusicIndex builds
                    // /api/music/ui/mobile-tbody/{profileId}/..., and a null id
                    // renders nothing.
                    const bundle = window.__musicBundleLoaded;
                    if (bundle && typeof bundle.then === 'function') {
                        bundle.then(afterBundle);
                    } else {
                        afterBundle();
                    }
                }
                if (viewName === 'settings' && typeof window.initSettingsView === 'function') window.initSettingsView();
                if (viewName === 'settings' && typeof window.initVideoSettingsView === 'function') window.initVideoSettingsView();

            } catch (error) {
                console.error('Failed to load view:', error);
                if (JMedia.Helpers && typeof JMedia.Helpers.escapeHtml === 'function') {
                    container.innerHTML = `<div class="notification is-danger">Failed to load view: ${JMedia.Helpers.escapeHtml(error && error.message)}</div>`;
                } else {
                    container.textContent = `Failed to load view: ${error && error.message ? error.message : error}`;
                }
            } finally {
                if (this._loadingView === viewName) this._loadingView = null;
                if (window.JMediaSplash) window.JMediaSplash.hide();
            }
        }

        getViewSkeleton(viewName) {
            var skeletons = {
                music: '<div class="skeleton-shell"><div class="field has-addons m-2"><div class="control is-expanded"><div class="skeleton-block is-skeleton" style="height:2em;border-radius:999px;"></div></div><div class="control"><div class="skeleton-block is-skeleton" style="width:60px;height:2em;border-radius:999px;"></div></div></div><div class="is-flex is-flex-wrap-wrap px-3 py-2" style="gap:0.75rem;"><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div><div style="flex:0 0 auto;width:calc(33.33% - 0.5rem);"><div class="card is-skeleton" style="aspect-ratio:1;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div></div></div></div></div>',
                'video-classic': '<div class="skeleton-shell">' +
                    '<div class="mb-5 px-4"><div class="level is-mobile mb-3"><div class="level-left"><div class="level-item"><div class="is-flex is-align-items-center" style="gap:0.75rem;"><div class="card is-skeleton" style="width:28px;height:28px;border-radius:6px;"></div><div class="skeleton-lines" style="width:200px;"><div></div></div></div></div></div><div class="level-right"><div class="level-item"><div class="buttons are-small"><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button></div></div></div></div><div class="is-flex" style="gap:1rem;overflow:hidden;"><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div></div></div>' +
                    '<div class="mb-5 px-4"><div class="level is-mobile mb-3"><div class="level-left"><div class="level-item"><div class="is-flex is-align-items-center" style="gap:0.75rem;"><div class="card is-skeleton" style="width:28px;height:28px;border-radius:6px;"></div><div class="skeleton-lines" style="width:240px;"><div></div></div></div></div></div><div class="level-right"><div class="level-item"><div class="buttons are-small"><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button></div></div></div></div><div class="is-flex" style="gap:1rem;overflow:hidden;"><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div></div></div>' +
                    '<div class="mb-5 px-4"><div class="level is-mobile mb-3"><div class="level-left"><div class="level-item"><div class="is-flex is-align-items-center" style="gap:0.75rem;"><div class="card is-skeleton" style="width:28px;height:28px;border-radius:6px;"></div><div class="skeleton-lines" style="width:180px;"><div></div></div></div></div></div><div class="level-right"><div class="level-item"><div class="buttons are-small"><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button><button class="button is-skeleton is-rounded" style="width:40px;height:40px;border:none;"></button></div></div></div></div><div class="is-flex" style="gap:1rem;overflow:hidden;"><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div><div class="card is-skeleton" style="width:200px;flex-shrink:0;border-radius:12px;"><div class="card-image" style="height:300px;"></div><div class="card-content" style="padding:1rem;"><div class="tags mb-2"><span class="tag is-skeleton" style="width:40px;height:18px;border:none;"></span></div><div class="skeleton-lines"><div></div><div></div></div></div></div></div></div>' +
                    '</div>',
                settings: '<div class="skeleton-shell" style="max-width:600px;margin:2rem auto;padding:1.5rem;"><div class="skeleton-block" style="height:2rem;width:40%;margin-bottom:1.5rem;"></div><div class="skeleton-lines mb-3"><div></div><div></div><div></div></div><div class="skeleton-block" style="height:3rem;width:100%;margin-bottom:1rem;"></div><div class="skeleton-lines mb-3"><div></div><div></div><div></div></div><div class="skeleton-block" style="height:3rem;width:100%;margin-bottom:1rem;"></div><div class="skeleton-lines mb-3"><div></div><div></div></div><div class="skeleton-block" style="height:3rem;width:200px;margin-top:1rem;"></div></div>',
                import: '<div class="skeleton-shell" style="display:grid;grid-template-columns:repeat(auto-fill,minmax(280px,1fr));gap:1rem;padding:1.5rem;"><div><div class="skeleton-block" style="height:180px;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div><div></div></div></div><div><div class="skeleton-block" style="height:180px;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div><div></div></div></div><div><div class="skeleton-block" style="height:180px;border-radius:8px;"></div><div class="skeleton-lines mt-2"><div></div><div></div></div></div></div>'
            };
            return skeletons[viewName] || '<div class="has-text-centered p-6" style="margin-top:100px;"><i class="pi pi-spin pi-spinner" style="font-size:3rem;color:#48c774;"></i></div>';
        }

        executeScripts(container) {
            if (window.FetchFragment && typeof window.FetchFragment.injectScripts === 'function') {
                return window.FetchFragment.injectScripts(container);
            }
            if (!_fetchFragmentFallbackWarned) {
                console.warn('[App] window.FetchFragment unavailable; falling back to inline executeScripts');
                _fetchFragmentFallbackWarned = true;
            }
            const scripts = container.querySelectorAll('script');
            scripts.forEach(script => {
                const newScript = document.createElement('script');
                // Dynamically inserted scripts are async by default, so without this the
                // view's scripts execute in download order instead of document order.
                // Several views depend on it (video-routes before cinema-mode,
                // StreamManager before simple-player), and the deep-link boot silently
                // failed when cinema-mode won the race against video-routes.
                newScript.async = false;
                if (script.src) newScript.src = script.src;
                else newScript.textContent = script.textContent;
                document.head.appendChild(newScript).parentNode.removeChild(newScript);
            });
        }

        updateSidebar(viewName) {
            document.querySelectorAll('.nav-item').forEach(el => el.classList.remove('active'));

            const settingsLibs = document.getElementById('settings-libraries-group');
            const videoGroup = document.getElementById('video-nav-group');
            const videoMusic = document.getElementById('video-music-group');
            const musicGroup = document.getElementById('music-nav-group');
            const personalGroup = document.getElementById('personal-nav-group');
            const musicVideoLink = document.getElementById('music-video-link-group');
            const settingsTabs = document.getElementById('settingsSideTabs');

            const isMusic = (viewName === 'music');
            const isImport = (viewName === 'import');
            const isVideo = (viewName === 'video-classic');
            const isSettings = (viewName === 'settings');

            if (settingsLibs) settingsLibs.style.display = isSettings ? 'block' : 'none';
            if (videoGroup) videoGroup.style.display = isVideo ? 'block' : 'none';
            if (musicGroup) {
                musicGroup.style.display = (isMusic || isImport) ? 'block' : 'none';
                const playlistLabel = musicGroup.querySelector('.nav-label.mt-3');
                const playlistList = document.getElementById('sidebarPlaylistList');
                const createBtn = musicGroup.querySelector('.create-playlist-btn');
                const displayPlaylists = isMusic ? 'block' : 'none';
                if (playlistLabel) playlistLabel.style.display = displayPlaylists;
                if (playlistList) playlistList.style.display = displayPlaylists;
                if (createBtn) createBtn.style.display = displayPlaylists;
            }
            if (personalGroup) {
                personalGroup.style.display = (isMusic || isImport) ? 'block' : 'none';
                const queueItem = document.getElementById('nav-music-queue');
                const historyItem = document.getElementById('nav-music-history');
                const importItem = document.getElementById('nav-import');
                if (queueItem) queueItem.style.display = isImport ? 'none' : 'flex';
                if (historyItem) historyItem.style.display = isImport ? 'none' : 'flex';
                if (importItem) importItem.style.display = 'flex';
            }
            if (musicVideoLink) musicVideoLink.style.display = (isMusic || isImport) ? 'block' : 'none';
            if (videoMusic) videoMusic.style.display = isVideo ? 'block' : 'none';
            if (settingsTabs) settingsTabs.style.display = isSettings ? 'block' : 'none';

            const videoSubNav = document.getElementById('video-sub-nav');
            if (videoSubNav) videoSubNav.style.display = isVideo ? 'block' : 'none';

            if (viewName === 'music') document.getElementById('nav-music')?.classList.add('active');
            if (viewName === 'video-classic') {
                const urlParams = new URLSearchParams(window.location.search);
                const section = urlParams.get('section') || 'home';
                const sidebarItems = ['movies', 'shows', 'history', 'watchlist', 'manage', 'adminHistory'];
                if (sidebarItems.includes(section)) {
                    const id = section === 'history' || section === 'watchlist' ? `nav-video-${section}` : `nav-${section}`;
                    document.getElementById(id)?.classList.add('active');
                } else if (section === 'home') {
                    document.getElementById('nav-home')?.classList.add('active');
                }
            }
            if (viewName === 'import') document.getElementById('nav-import')?.classList.add('active');
            if (viewName === 'settings') document.getElementById('nav-settings')?.classList.add('active');
        }
    }

    JMedia.App = new App();
    window.app = JMedia.App;

    document.addEventListener('DOMContentLoaded', () => {
        JMedia.App.init();
    });

})(window);
