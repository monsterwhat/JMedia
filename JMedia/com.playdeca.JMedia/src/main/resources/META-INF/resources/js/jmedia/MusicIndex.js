(function(window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};

    JMedia.MusicIndex = {};

    let genreView = 'all';
    try {
        if (window.localStorage && localStorage.getItem('musicGenreView') === 'grouped') {
            genreView = 'grouped';
        }
    } catch (err) {
        console.warn('[MusicIndex] Could not read genre view preference', err);
    }

    function _bcMusicHome() { window.loadMobilePlaylistSongs(0); }
    window._musicBreadcrumb = [{ label: 'Music', navigate: _bcMusicHome }];
    window.updateNavBackBtn = function() {
        if (!window.Breadcrumbs) return;
        window.Breadcrumbs.set(window._musicBreadcrumb);
    };
    function musicBreadcrumbReset() {
        window._musicBreadcrumb = [{ label: 'Music', navigate: _bcMusicHome }];
        if (window.Breadcrumbs) window.Breadcrumbs.set(window._musicBreadcrumb);
    }
    function musicBreadcrumbPush(label, navigate) {
        if (!window.Breadcrumbs) return;
        var last = window._musicBreadcrumb[window._musicBreadcrumb.length - 1];
        if (last && last.label === label) return;
        window._musicBreadcrumb.push({
            label: label,
            navigate: typeof navigate === 'function' ? navigate : undefined
        });
        window.Breadcrumbs.set(window._musicBreadcrumb);
    }
    function musicBreadcrumbPop() {
        if (!window.Breadcrumbs) return;
        if (window._musicBreadcrumb.length > 1) window._musicBreadcrumb.pop();
        window.Breadcrumbs.set(window._musicBreadcrumb);
    }

    JMedia.MusicIndex.loadPlaylists = function() {
        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/playlists/${profileId}`)
            .then(r => {
                if (!r.ok) throw new Error(`HTTP error! status: ${r.status}`);
                return r.json();
            })
            .then(data => {
                const list = document.getElementById('sidebarPlaylistList');
                if (!list) return;
                list.innerHTML = (data.data || data).map(p =>
                    `<a href="javascript:void(0)" class="nav-sub-item" id="nav-playlist-${p.id}" onclick="loadMobilePlaylistSongs(${p.id})"><span>${p.name}</span></a>`
                ).join('');
            })
            .catch(error => {
                console.warn('[MusicIndex] Failed to load playlists:', error);
            });
    };

    let _musicSearchTimeout = null;
    let _queueSearchTimeout = null;
    let _historySearchTimeout = null;
    let _albumSearchTimeout = null;
    let _genreSearchTimeout = null;
    let _playlistSearchTimeout = null;

    function showSearchContainer(id) {
        document.getElementById(id)?.classList.remove('is-hidden');
    }
    function hideSearchContainer(id) {
        document.getElementById(id)?.classList.add('is-hidden');
    }
    function hideAllSearchContainers() {
        ['mobileMusicSearchContainer', 'mobileQueueSearchContainer', 'mobileHistorySearchContainer',
         'mobileAlbumSearchContainer', 'mobileGenreSearchContainer', 'mobilePlaylistSearchContainer'
        ].forEach(id => hideSearchContainer(id));
    }

    JMedia.MusicIndex.setupSearch = function() {
        const musicInput = document.getElementById('musicSearchInput');
        const musicClear = document.getElementById('musicSearchClearBtn');
        if (musicInput && !musicInput._searchBound) {
            musicInput._searchBound = true;
            musicInput.addEventListener('input', function() {
                clearTimeout(_musicSearchTimeout);
                _musicSearchTimeout = setTimeout(function() {
                    const query = musicInput.value.trim();
                    const profileId = JMedia.Helpers.getActiveProfileId();
                    window.htmx.ajax('GET', `/api/music/ui/mobile-tbody/${profileId}/0?search=${encodeURIComponent(query)}`, {
                        target: '#mobileSongList', swap: 'innerHTML'
                    });
                }, 500);
            });
        }
        if (musicClear && !musicClear._clearBound) {
            musicClear._clearBound = true;
            musicClear.addEventListener('click', function() {
                if (musicInput) musicInput.value = '';
                const profileId = JMedia.Helpers.getActiveProfileId();
                window.htmx.ajax('GET', `/api/music/ui/mobile-tbody/${profileId}/0`, {
                    target: '#mobileSongList', swap: 'innerHTML'
                });
            });
        }

        const queueInput = document.getElementById('queueSearchInput');
        const queueClear = document.getElementById('queueSearchClearBtn');
        if (queueInput && !queueInput._searchBound) {
            queueInput._searchBound = true;
            queueInput.addEventListener('input', function() {
                clearTimeout(_queueSearchTimeout);
                _queueSearchTimeout = setTimeout(function() {
                    window.loadQueuePage(1, undefined, queueInput.value.trim());
                }, 500);
            });
        }
        if (queueClear && !queueClear._clearBound) {
            queueClear._clearBound = true;
            queueClear.addEventListener('click', function() {
                if (queueInput) queueInput.value = '';
                window.loadQueuePage(1, undefined, '');
            });
        }

        const historyInput = document.getElementById('historySearchInput');
        const historyClear = document.getElementById('historySearchClearBtn');
        if (historyInput && !historyInput._searchBound) {
            historyInput._searchBound = true;
            historyInput.addEventListener('input', function() {
                clearTimeout(_historySearchTimeout);
                _historySearchTimeout = setTimeout(function() {
                    window.loadHistoryPage(1, undefined, historyInput.value.trim());
                }, 500);
            });
        }
        if (historyClear && !historyClear._clearBound) {
            historyClear._clearBound = true;
            historyClear.addEventListener('click', function() {
                if (historyInput) historyInput.value = '';
                window.loadHistoryPage(1, undefined, '');
            });
        }

        const albumInput = document.getElementById('albumSearchInput');
        const albumClear = document.getElementById('albumSearchClearBtn');
        if (albumInput && !albumInput._searchBound) {
            albumInput._searchBound = true;
            albumInput.addEventListener('input', function() {
                clearTimeout(_albumSearchTimeout);
                _albumSearchTimeout = setTimeout(function() {
                    const query = albumInput.value.trim();
                    const profileId = JMedia.Helpers.getActiveProfileId();
                    if (window.htmx) {
                        window.htmx.ajax('GET', `/api/music/ui/mobile-albums/${profileId}?search=${encodeURIComponent(query)}`, {
                            target: '#mobileAlbumContent', swap: 'innerHTML'
                        });
                    }
                }, 500);
            });
        }
        if (albumClear && !albumClear._clearBound) {
            albumClear._clearBound = true;
            albumClear.addEventListener('click', function() {
                if (albumInput) albumInput.value = '';
                const profileId = JMedia.Helpers.getActiveProfileId();
                if (window.htmx) {
                    window.htmx.ajax('GET', `/api/music/ui/mobile-albums/${profileId}`, {
                        target: '#mobileAlbumContent', swap: 'innerHTML'
                    });
                }
            });
        }

        const genreInput = document.getElementById('genreSearchInput');
        const genreClear = document.getElementById('genreSearchClearBtn');
        if (genreInput && !genreInput._searchBound) {
            genreInput._searchBound = true;
            genreInput.addEventListener('input', function() {
                clearTimeout(_genreSearchTimeout);
                _genreSearchTimeout = setTimeout(function() {
                    const query = genreInput.value.trim();
                    const profileId = JMedia.Helpers.getActiveProfileId();
                    if (window.htmx) {
                        window.htmx.ajax('GET', `/api/music/ui/mobile-genres/${profileId}?search=${encodeURIComponent(query)}`, {
                            target: '#mobileGenreContent', swap: 'innerHTML'
                        });
                    }
                }, 500);
            });
        }
        if (genreClear && !genreClear._clearBound) {
            genreClear._clearBound = true;
            genreClear.addEventListener('click', function() {
                if (genreInput) genreInput.value = '';
                const profileId = JMedia.Helpers.getActiveProfileId();
                if (window.htmx) {
                    window.htmx.ajax('GET', `/api/music/ui/mobile-genres/${profileId}`, {
                        target: '#mobileGenreContent', swap: 'innerHTML'
                    });
                }
            });
        }

        const playlistInput = document.getElementById('playlistSearchInput');
        const playlistClear = document.getElementById('playlistSearchClearBtn');
        if (playlistInput && !playlistInput._searchBound) {
            playlistInput._searchBound = true;
            playlistInput.addEventListener('input', function() {
                clearTimeout(_playlistSearchTimeout);
                _playlistSearchTimeout = setTimeout(function() {
                    const query = playlistInput.value.trim();
                    const profileId = JMedia.Helpers.getActiveProfileId();
                    if (window.htmx) {
                        window.htmx.ajax('GET', `/api/music/ui/mobile-playlists/${profileId}?search=${encodeURIComponent(query)}`, {
                            target: '#mobilePlaylistContent', swap: 'innerHTML'
                        });
                    }
                }, 500);
            });
        }
        if (playlistClear && !playlistClear._clearBound) {
            playlistClear._clearBound = true;
            playlistClear.addEventListener('click', function() {
                if (playlistInput) playlistInput.value = '';
                const profileId = JMedia.Helpers.getActiveProfileId();
                if (window.htmx) {
                    window.htmx.ajax('GET', `/api/music/ui/mobile-playlists/${profileId}`, {
                        target: '#mobilePlaylistContent', swap: 'innerHTML'
                    });
                }
            });
        }
    };

    window.loadMobilePlaylists = JMedia.MusicIndex.loadPlaylists;

    // Queue the selected playlist and start it (button next to the search Clear).
    window.playCurrentPlaylist = function() {
        const playlistId = (window.mobileSongListState && window.mobileSongListState.playlistId) || 0;
        const profileId = JMedia.Helpers.getActiveProfileId();
        if (!playlistId) {
            console.warn('[MusicIndex] Play All: no playlist selected');
            return;
        }
        if (!profileId) {
            console.warn('[MusicIndex] Play All: no active profile');
            return;
        }
        fetch(`/api/music/queue-playlist/${profileId}/${playlistId}`, { method: 'POST' })
            .then(response => {
                if (!response.ok) throw new Error(`HTTP error! status: ${response.status}`);
                return response.json().catch(() => ({}));
            })
            .then(() => {
                if (window.showToast) window.showToast('Playing playlist', 'success');
                window.dispatchEvent(new CustomEvent('queueChanged', {
                    detail: {
                        queueSize: (JMedia.PlaybackApi && JMedia.PlaybackApi.getQueueSize ? JMedia.PlaybackApi.getQueueSize() : 0),
                        queueChanged: true,
                        queueLengthChanged: true
                    }
                }));
            })
            .catch(error => {
                console.error('[MusicIndex] Play All failed:', error);
                if (window.showToast) window.showToast('Failed to play playlist', 'error');
            });
    };

    window.loadMobilePlaylistSongs = function(id) {
        JMedia.MusicIndex.setupSearch();
        document.querySelectorAll('.nav-item, .nav-sub-item').forEach(el => el.classList.remove('active'));
        if (id === 0) document.getElementById('nav-music')?.classList.add('active');
        else document.getElementById(`nav-playlist-${id}`)?.classList.add('active');

        document.getElementById('mobileSongList')?.classList.remove('is-hidden');
        ['mobileQueueContent', 'mobileHistoryContent', 'mobileAlbumContent', 'mobileGenreContent',
         'mobileGenreGroupedContent', 'mobileGenreFamilyContent', 'mobilePlaylistContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        document.getElementById('mobileGenreViewToggle')?.classList.add('is-hidden');
        hideAllSearchContainers();
        showSearchContainer('mobileMusicSearchContainer');

        window.mobileSongListState.playlistId = id;
        window.mobileSongListState.view = 'list';

        // Play All is only meaningful for an actual playlist (id > 0).
        const playAllBtn = document.getElementById('musicPlayAllBtn');
        if (playAllBtn) playAllBtn.style.display = id > 0 ? '' : 'none';

        const profileId = JMedia.Helpers.getActiveProfileId();
        if (window.htmx) window.htmx.ajax('GET', `/api/music/ui/mobile-tbody/${profileId}/${id}`, { target: '#mobileSongList', swap: 'innerHTML' });

        if (window.Breadcrumbs) {
            if (id === 0) {
                window._musicBreadcrumb = [{ label: 'Music', navigate: _bcMusicHome }];
                window.Breadcrumbs.set(window._musicBreadcrumb);
            } else {
                (function(pid) {
                    var name = document.getElementById('nav-playlist-' + pid)?.querySelector('span')?.textContent || 'Playlist';
                    window._musicBreadcrumb = [
                        { label: 'Music', navigate: _bcMusicHome },
                        { label: name, navigate: function() { window.loadMobilePlaylistSongs(pid); } }
                    ];
                    window.Breadcrumbs.set(window._musicBreadcrumb);
                })(id);
            }
        }
    };

    window.switchToTab = function(tab) {
        JMedia.MusicIndex.setupSearch();
        document.querySelectorAll('.nav-item, .nav-sub-item').forEach(el => el.classList.remove('active'));
        const navItem = document.getElementById(`nav-music-${tab}`) || document.getElementById(`nav-${tab}`);
        if (navItem) navItem.classList.add('active');

        ['mobileSongList', 'mobileAlbumContent', 'mobileGenreContent', 'mobileGenreGroupedContent', 'mobileGenreFamilyContent', 'mobilePlaylistContent', 'mobileQueueContent', 'mobileHistoryContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        hideAllSearchContainers();
        document.getElementById('mobileGenreViewToggle')?.classList.add('is-hidden');

        if (tab === 'genres') {
            document.getElementById('mobileGenreViewToggle')?.classList.remove('is-hidden');
            window.switchGenreView(genreView);
        } else {
            let targetId, endpoint, searchId;
            if (tab === 'albums') {
                targetId = 'mobileAlbumContent'; endpoint = 'mobile-albums'; searchId = 'mobileAlbumSearchContainer';
            } else if (tab === 'playlists') {
                targetId = 'mobilePlaylistContent'; endpoint = 'mobile-playlists'; searchId = 'mobilePlaylistSearchContainer';
            } else if (tab === 'queue') {
                targetId = 'mobileQueueContent'; endpoint = 'mobile-queue-fragment'; searchId = 'mobileQueueSearchContainer';
            } else {
                targetId = 'mobileHistoryContent'; endpoint = 'mobile-history-fragment'; searchId = 'mobileHistorySearchContainer';
            }

            showSearchContainer(searchId);
            const targetEl = document.getElementById(targetId);
            if (targetEl) {
                targetEl.classList.remove('is-hidden');
                const profileId = JMedia.Helpers.getActiveProfileId();
                if (window.htmx) window.htmx.ajax('GET', `/api/music/ui/${endpoint}/${profileId}`, { target: `#${targetId}`, swap: 'innerHTML' });
            }
        }
        if (window.Breadcrumbs) {
            (function(t) {
                var label = { albums: 'Albums', genres: 'Genres', playlists: 'Playlists', queue: 'Queue' }[t] || 'History';
                window._musicBreadcrumb = [
                    { label: 'Music', navigate: _bcMusicHome },
                    { label: label, navigate: function() { window.switchToTab(t); } }
                ];
                window.Breadcrumbs.set(window._musicBreadcrumb);
            })(tab);
        }
        updateNavBackBtn();
    };

    window.switchGenreView = function(view) {
        genreView = view === 'grouped' ? 'grouped' : 'all';
        try {
            if (window.localStorage) localStorage.setItem('musicGenreView', genreView);
        } catch (err) {
            console.warn('[MusicIndex] Could not save genre view preference', err);
        }

        const toggle = document.getElementById('mobileGenreViewToggle');
        if (toggle) {
            toggle.classList.remove('is-hidden');
            toggle.querySelectorAll('[data-genre-view]').forEach(function(btn) {
                btn.classList.toggle('is-active', btn.dataset.genreView === genreView);
            });
        }

        const all = document.getElementById('mobileGenreContent');
        const grouped = document.getElementById('mobileGenreGroupedContent');
        const family = document.getElementById('mobileGenreFamilyContent');
        const search = document.getElementById('mobileGenreSearchContainer');
        if (family) family.classList.add('is-hidden');

        const profileId = JMedia.Helpers.getActiveProfileId();
        if (genreView === 'grouped') {
            if (all) all.classList.add('is-hidden');
            if (grouped) grouped.classList.remove('is-hidden');
            if (search) search.classList.add('is-hidden');
            if (window.htmx) {
                window.htmx.ajax('GET', `/api/music/ui/genre-groups/${profileId}`, {
                    target: '#mobileGenreGroupedContent', swap: 'innerHTML'
                });
            }
        } else {
            if (grouped) grouped.classList.add('is-hidden');
            if (all) all.classList.remove('is-hidden');
            if (search) search.classList.remove('is-hidden');
            if (window.htmx) {
                window.htmx.ajax('GET', `/api/music/ui/mobile-genres/${profileId}`, {
                    target: '#mobileGenreContent', swap: 'innerHTML'
                });
            }
        }
    };

    window.loadGenreFamily = function(groupKey, groupName) {
        if (!groupKey) return;
        window.__currentGenreFamilyKey = groupKey;
        window.__currentGenreFamilyName = groupName || 'Genre group';
        document.querySelectorAll('.nav-item, .nav-sub-item').forEach(el => el.classList.remove('active'));
        document.getElementById('nav-music-genres')?.classList.add('active');

        ['mobileSongList', 'mobileAlbumContent', 'mobilePlaylistContent', 'mobileQueueContent',
         'mobileHistoryContent', 'mobileGenreContent', 'mobileGenreGroupedContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        hideAllSearchContainers();
        document.getElementById('mobileGenreViewToggle')?.classList.add('is-hidden');

        const family = document.getElementById('mobileGenreFamilyContent');
        if (family) {
            family.classList.remove('is-hidden');
            family.innerHTML = '<div class="skeleton-shell" style="padding:1rem;">' +
                '<div class="skeleton-block" style="height:32px;width:40%;border-radius:8px;"></div>' +
                '<div class="skeleton-block mt-3" style="height:48px;border-radius:24px;"></div></div>';
        }

        const profileId = JMedia.Helpers.getActiveProfileId();
        if (window.htmx) {
            window.htmx.ajax('GET', `/api/music/ui/genre-family/${profileId}?group=${encodeURIComponent(groupKey)}`, {
                target: '#mobileGenreFamilyContent', swap: 'innerHTML'
            });
        }

        musicBreadcrumbPush(groupName || 'Genre group', function() {
            window.loadGenreFamily(groupKey, groupName);
        });
        updateNavBackBtn();
    };

    function runGenreFamilyAction(groupKey, mode) {
        if (!groupKey) return;
        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/queue-genre-family/${profileId}/${encodeURIComponent(groupKey)}?mode=${mode}`, {
            method: 'POST',
            headers: { 'Accept': 'application/json' }
        })
            .then(function(res) {
                if (!res.ok) throw new Error('HTTP error! status: ' + res.status);
                return res.json();
            })
            .then(function() {
                if (window.showToast) {
                    window.showToast(mode === 'queue' ? 'Genre group added to queue' : 'Playing genre group', 'success');
                }
            })
            .catch(function(err) {
                console.error('[MusicIndex] Genre group action failed:', err);
                if (window.showToast) window.showToast('Failed to play genre group', 'error');
            });
    }

    window.playGenreFamily = function(groupKey) { runGenreFamilyAction(groupKey, 'play'); };
    window.queueGenreFamily = function(groupKey) { runGenreFamilyAction(groupKey, 'queue'); };

    // Long press is owned by JMedia.MobileContextMenu (js/jmedia/MobileContextMenu.js).
    // This file used to run a second, independent long-press timer that opened
    // #customContextMenu at the same time as the mobile menu, so a single press
    // showed two menus and dismissed them inconsistently. Only the click-away
    // handler stays here for legacy menu markup.
    document.addEventListener('click', function(e) {
        if (!e.target.closest('#customContextMenu')) { hideCustomContextMenu(); }
    });

    function hideCustomContextMenu() {
        const menu = document.getElementById('customContextMenu');
        if (menu) menu.style.display = 'none';
    }

    window.addToPlaylist = function(playlistId, songId) {
        fetch(`/api/music/playlists/add/${playlistId}/${songId}`, { method: 'POST', credentials: 'same-origin' })
            .then(res => {
                if (res.ok && window.Toast) {
                    window.Toast.success('Added to playlist');
                    hideCustomContextMenu();
                }
            })
            .catch(error => {
                console.error('[MusicIndex] Error adding song to playlist:', error);
                if (window.Toast) window.Toast.error('Failed to add to playlist');
            });
    };

    window.mobileSongListState = {
        playlistId: 0,
        search: '',
        page: 1,
        view: 'list',
        albumName: null
    };

    window.showSongDetail = function(songId) {
        const songList = document.getElementById('mobileSongList');
        if (!songList) return;
        window.mobileSongListState.search = document.getElementById('musicSearchInput')?.value || '';
        window.mobileSongListState.view = 'detail';

        ['mobileAlbumContent', 'mobileGenreContent', 'mobilePlaylistContent', 'mobileQueueContent', 'mobileHistoryContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        hideAllSearchContainers();
        songList.classList.remove('is-hidden');
        songList.innerHTML = '<div class="has-text-centered p-6"><i class="pi pi-spin pi-spinner" style="font-size: 2rem;"></i></div>';

        const profileId = JMedia.Helpers.getActiveProfileId();
        if (window.htmx) {
            window.htmx.ajax('GET', `/api/music/ui/song-detail/${profileId}/${songId}`, {
                target: '#mobileSongList', swap: 'innerHTML'
            });
        }
        musicBreadcrumbPush('Now Playing', function() { window.showMobileSongList(); });
    };

    window.loadGenreSongs = function(genre) {
        document.querySelectorAll('.nav-item, .nav-sub-item').forEach(el => el.classList.remove('active'));
        document.getElementById('nav-music')?.classList.add('active');

        ['mobileQueueContent', 'mobileHistoryContent', 'mobileAlbumContent', 'mobileGenreContent',
         'mobileGenreGroupedContent', 'mobileGenreFamilyContent', 'mobilePlaylistContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        document.getElementById('mobileGenreViewToggle')?.classList.add('is-hidden');
        hideAllSearchContainers();
        showSearchContainer('mobileMusicSearchContainer');

        const songList = document.getElementById('mobileSongList');
        if (songList) {
            songList.classList.remove('is-hidden');
            const profileId = JMedia.Helpers.getActiveProfileId();
            const encodedGenre = encodeURIComponent(genre);
            if (window.htmx) {
                window.htmx.ajax('GET', `/api/music/ui/mobile-genre-songs/${profileId}?genre=${encodedGenre}`, {
                    target: '#mobileSongList', swap: 'innerHTML'
                });
            }
        }
        (function(g) { musicBreadcrumbPush(g || 'Genre', function() { window.loadGenreSongs(g); }); })(genre);
    };

    window.showMobileGenreGrid = function() {
        document.querySelectorAll('.nav-item, .nav-sub-item').forEach(el => el.classList.remove('active'));
        document.getElementById('nav-music-genres')?.classList.add('active');
        window.switchToTab('genres');
    };

    window.showMobileSongList = function() {
        const playlistId = window.mobileSongListState.playlistId || 0;
        const search = window.mobileSongListState.search || '';
        window.mobileSongListState.view = 'list';
        const profileId = JMedia.Helpers.getActiveProfileId();
        let url = `/api/music/ui/mobile-tbody/${profileId}/${playlistId}`;
        if (search) url += `?search=${encodeURIComponent(search)}`;
        if (window.htmx) {
            window.htmx.ajax('GET', url, { target: '#mobileSongList', swap: 'innerHTML' });
        }
        musicBreadcrumbPop();
    };

    window.playSongFromDetail = function(songId) {
        // Select through the server; PlaybackController has no playSong() and
        // window.playSong is never defined, so the old branches were dead.
        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/playback/select/${profileId}/${songId}`, { method: 'POST' })
            .then(res => { if (res.ok && window.Toast) window.Toast.success('Playing song'); });
    };

    window.fetchSongMetadata = function(songId) {
        const btn = document.querySelector('.song-detail-fetch-btn');
        if (btn) { btn.disabled = true; btn.innerHTML = '<i class="pi pi-spin pi-spinner"></i> Fetching...'; }
        fetch(`/api/metadata/enrich/${songId}`, { method: 'POST' })
            .then(res => res.json())
            .then(data => {
                if (window.Toast) {
                    if (data.success || data.status === 'success') window.Toast.success('Metadata updated');
                    else window.Toast.info(data.message || 'No metadata found');
                }
                window.showSongDetail(songId);
            })
            .catch(err => { if (window.Toast) window.Toast.error('Failed to fetch metadata'); })
            .finally(() => { if (btn) { btn.disabled = false; btn.innerHTML = '<i class="pi pi-refresh"></i> Fetch Metadata'; } });
    };

        /* Artist and album pages are addressed by their stable row id. */
    window.showArtistPageById = function(artistId, artistLabel) {
        const songList = document.getElementById('mobileSongList');
        if (!songList || !artistId) return;
        window.mobileSongListState.search = document.getElementById('musicSearchInput')?.value || '';
        window.mobileSongListState.view = 'artist';
        window.mobileSongListState.artistId = String(artistId);
        ['mobileAlbumContent', 'mobileGenreContent', 'mobilePlaylistContent', 'mobileQueueContent', 'mobileHistoryContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        hideAllSearchContainers();
        songList.classList.remove('is-hidden');
        songList.innerHTML = '<div class="has-text-centered p-6"><i class="pi pi-spin pi-spinner" style="font-size: 2rem;"></i></div>';
        const profileId = JMedia.Helpers.getActiveProfileId();
        if (window.htmx) {
            window.htmx.ajax('GET', `/api/music/ui/artist/${profileId}/${encodeURIComponent(artistId)}`, {
                target: '#mobileSongList', swap: 'innerHTML'
            });
        }
        const label = artistLabel || 'Artist';
        musicBreadcrumbPush(label, function() { window.showArtistPageById(artistId, label); });
    };

    window.showAlbumPageById = function(albumId, albumLabel) {
        const songList = document.getElementById('mobileSongList');
        if (!songList || !albumId) return;
        window.mobileSongListState.search = document.getElementById('musicSearchInput')?.value || '';
        window.mobileSongListState.view = 'album';
        window.mobileSongListState.albumId = String(albumId);
        window.mobileSongListState.albumName = albumLabel || '';
        ['mobileAlbumContent', 'mobileGenreContent', 'mobilePlaylistContent', 'mobileQueueContent', 'mobileHistoryContent'].forEach(id => {
            document.getElementById(id)?.classList.add('is-hidden');
        });
        hideAllSearchContainers();
        songList.classList.remove('is-hidden');
        songList.innerHTML = '<div class="has-text-centered p-6"><i class="pi pi-spin pi-spinner" style="font-size: 2rem;"></i></div>';
        const profileId = JMedia.Helpers.getActiveProfileId();
        if (window.htmx) {
            window.htmx.ajax('GET', `/api/music/ui/album/${profileId}/${encodeURIComponent(albumId)}`, {
                target: '#mobileSongList', swap: 'innerHTML'
            });
        }
        const label = albumLabel || 'Album';
        musicBreadcrumbPush(label, function() { window.showAlbumPageById(albumId, label); });
    };

    /* Internal callers (song detail, player, breadcrumbs) only know display
       names; resolve them to the row id first, then navigate by id. */
    window.showArtistPage = function(artistNameOrId) {
        const value = String(artistNameOrId == null ? '' : artistNameOrId).trim();
        if (!value) return;
        if (/^\d+$/.test(value)) return window.showArtistPageById(value, null);

        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/ui/ids/artist?name=${encodeURIComponent(value)}`, { credentials: 'same-origin' })
            .then(r => r.json())
            .then(data => {
                if (data && data.id) {
                    window.showArtistPageById(data.id, value);
                } else {
                    console.warn('[MusicIndex] artist not found in the library:', value);
                    if (window.showToast) window.showToast('Artist not found', 'info');
                }
            })
            .catch(err => console.error('[MusicIndex] artist id lookup failed', err));
    };

    window.showAlbumPage = function(albumNameOrId) {
        const value = String(albumNameOrId == null ? '' : albumNameOrId).trim();
        if (!value) return;
        if (/^\d+$/.test(value)) return window.showAlbumPageById(value, window.mobileSongListState.albumName || null);

        fetch(`/api/music/ui/ids/album?name=${encodeURIComponent(value)}`, { credentials: 'same-origin' })
            .then(r => r.json())
            .then(data => {
                if (data && data.id) {
                    window.showAlbumPageById(data.id, value);
                } else {
                    console.warn('[MusicIndex] album not found in the library:', value);
                    if (window.showToast) window.showToast('Album not found', 'info');
                }
            })
            .catch(err => console.error('[MusicIndex] album id lookup failed', err));
    };

    window.playAlbum = function(firstSongId) {
        if (!firstSongId) return;
        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/playback/select/${profileId}/${firstSongId}`, { method: 'POST' })
            .then(res => { if (res.ok && window.Toast) window.Toast.success('Playing album'); });
    };
    window.shuffleAlbum = window.playAlbum;

    window.goBackFromAlbum = function() {
        const artist = window.albumBackArtist;
        if (artist) window.showArtistPage(artist);
        else window.showMobileSongList();
    };

    let _dragFromIndex = null;

    window.setupQueueDrag = function() {
        document.querySelectorAll('.mobile-queue-item[data-queue-index]').forEach(function(item) {
            item.setAttribute('draggable', 'true');
            item.addEventListener('dragstart', function(e) {
                _dragFromIndex = parseInt(this.dataset.queueIndex);
                this.classList.add('dragging');
                e.dataTransfer.effectAllowed = 'move';
            });
            item.addEventListener('dragend', function(e) {
                this.classList.remove('dragging');
                _dragFromIndex = null;
            });
            item.addEventListener('dragover', function(e) {
                e.preventDefault();
                e.dataTransfer.dropEffect = 'move';
                document.querySelectorAll('.mobile-queue-item.drag-over').forEach(function(el) { el.classList.remove('drag-over'); });
                this.classList.add('drag-over');
            });
            item.addEventListener('dragleave', function() { this.classList.remove('drag-over'); });
            item.addEventListener('drop', function(e) {
                e.preventDefault();
                this.classList.remove('drag-over');
                const toIndex = parseInt(this.dataset.queueIndex);
                if (_dragFromIndex !== null && _dragFromIndex !== toIndex) {
                    const profileId = JMedia.Helpers.getActiveProfileId();
                    fetch(`/api/music/ui/queue/move/${profileId}?from=${_dragFromIndex}&to=${toIndex}`, { method: 'POST' })
                        .then(function(res) { return res.json(); })
                        .then(function(data) { if (data.success && window.Toast) { window.Toast.success('Queue reordered'); window.loadQueuePage(1); } });
                }
            });
        });
    };

    window.moveInQueue = function(fromIndex, toIndex) {
        const profileId = JMedia.Helpers.getActiveProfileId();
        fetch(`/api/music/ui/queue/move/${profileId}?from=${fromIndex}&to=${toIndex}`, { method: 'POST' })
            .then(function(res) { return res.json(); })
            .then(function(data) { if (data.success && window.Toast) { window.Toast.success('Queue reordered'); window.loadQueuePage(1); } });
    };

    (window.__whenDomReady || function (fn) {
        if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', fn, { once: true });
        else fn();
    })(function() {
        document.addEventListener('click', function(e) {
            const target = e.target;
            if (!target || !target.closest) return;

            const viewBtn = target.closest('[data-genre-view]');
            if (viewBtn) {
                e.preventDefault();
                window.switchGenreView(viewBtn.dataset.genreView);
                return;
            }
            const chip = target.closest('.genre-family-chip');
            if (chip) {
                e.preventDefault();
                window.loadGenreSongs(chip.dataset.genreName);
                return;
            }
            const play = target.closest('[data-family-play]');
            if (play) {
                e.preventDefault();
                window.playGenreFamily(play.dataset.familyPlay);
                return;
            }
            const queue = target.closest('[data-family-queue]');
            if (queue) {
                e.preventDefault();
                window.queueGenreFamily(queue.dataset.familyQueue);
            }
        });

        const coverContainer = document.getElementById('songCoverImageContainer');
        if (coverContainer) {
            coverContainer.style.cursor = 'pointer';
            coverContainer.title = 'Click to view song details';
            coverContainer.addEventListener('click', function(e) {
                const songTitleEl = document.getElementById('songTitle');
                if (songTitleEl && songTitleEl.textContent && songTitleEl.textContent !== 'Loading...') {
                    let currentSongId = null;
                    if (window.StateManager && typeof StateManager.getProperty === 'function') {
                        currentSongId = window.StateManager.getProperty('currentSongId');
                    } else if (window.currentSongId) {
                        currentSongId = window.currentSongId;
                    }
                    if (currentSongId) window.showSongDetail(currentSongId);
                }
            });
        }
    });

    window.showArtistFromPlayer = function() {
        const artistEl = document.getElementById('songArtist');
        if (artistEl && artistEl.textContent && artistEl.textContent !== 'Unknown Artist') {
            window.showArtistPage(artistEl.textContent);
        }
    };

    /* ------------------------------------------------------------------
     * Mobile volume availability.
     * iOS ignores HTMLMediaElement.volume entirely (read-only), so exposing a
     * slider there would be a lie; Android/desktop set it fine. Probe once and
     * let CSS decide whether to show the dock volume control.
     * ------------------------------------------------------------------ */
    try {
        const probe = document.createElement('audio');
        probe.volume = 0.42;
        const settable = Math.abs(probe.volume - 0.42) < 0.01;
        document.body.classList.add(settable ? 'volume-controllable' : 'volume-device-only');
    } catch (e) {
        console.warn('[MusicIndex] volume capability probe failed', e);
        document.body.classList.add('volume-device-only');
    }

    /* ------------------------------------------------------------------
     * Mobile scrub: the dock progress slider is only 4px tall, so the native
     * thumb is hard to grab. Treat the whole 16px container as the drag area
     * and drive the same slider TimeController listens to.
     *
     * Delegated on the document: the bundle is injected from <head> before the
     * player markup near the bottom of <body> may exist, and the dock moves
     * .mobile-progress-container into the dock row on phones.
     * ------------------------------------------------------------------ */
    (function installProgressScrub() {
        let scrub = null;   // { pointerId, container, slider, moved }

        const seekTo = (clientX) => {
            if (!scrub) return;
            const el = window.AudioEngine ? window.AudioEngine.getAudioElement() : null;
            const duration = el && isFinite(el.duration) && el.duration > 0 ? el.duration : 0;
            // Before metadata there is no duration: the slider's placeholder
            // max of 100 must not be mistaken for one (a drag would seek into
            // the first 100 seconds of an unknown-length song).
            if (!duration) return;
            const rect = scrub.container.getBoundingClientRect();
            if (!rect.width) return;
            const ratio = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
            scrub.moved = true;
            scrub.slider.value = String(Math.round(ratio * duration));
            // TimeController's delegated input listener updates state + element.
            scrub.slider.dispatchEvent(new Event('input', { bubbles: true }));
        };

        document.addEventListener('pointerdown', (e) => {
            const container = (e.target && e.target.closest)
                ? e.target.closest('.mobile-progress-container') : null;
            if (!container) return;
            const slider = document.getElementById('musicProgressBar');
            if (!slider) return;
            scrub = { pointerId: e.pointerId, container, slider, moved: false };
            if (window.SynchronizationManager) {
                window.SynchronizationManager.setFlag('draggingSeconds', true);
            }
            container.setPointerCapture?.(e.pointerId);
            seekTo(e.clientX);
            e.preventDefault();
        });

        document.addEventListener('pointermove', (e) => {
            if (!scrub || e.pointerId !== scrub.pointerId) return;
            seekTo(e.clientX);
            e.preventDefault();
        });

        const finish = (e) => {
            if (!scrub) return;
            if (e && typeof e.pointerId === 'number' && e.pointerId !== scrub.pointerId) return;
            const slider = scrub.slider;
            const moved = scrub.moved;
            scrub = null;
            if (window.SynchronizationManager) {
                window.SynchronizationManager.setFlag('draggingSeconds', false);
            }
            if (!moved) return;
            const value = parseInt(slider.value, 10);
            if (!isFinite(value)) return;
            // Commit through the controller (state + websocket seek). The old
            // slider.onmouseup() call only worked while the slider had recorded
            // its own mousedown, which a container-level scrub never does - the
            // drag moved the audio locally and the server kept the old position.
            if (window.TimeController && typeof window.TimeController.handleSeek === 'function') {
                window.TimeController.handleSeek(value);
            }
        };

        document.addEventListener('pointerup', finish);
        document.addEventListener('pointercancel', finish);
    })();

})(window);
