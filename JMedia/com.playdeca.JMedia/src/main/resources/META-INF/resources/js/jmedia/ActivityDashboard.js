(function (window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};
    const state = { timer: null, inFlight: false, historyInFlight: false };

    function esc(value) {
        if (JMedia.Helpers && typeof JMedia.Helpers.escapeHtml === 'function') {
            return JMedia.Helpers.escapeHtml(value);
        }
        if (value === null || value === undefined) return '';
        const div = document.createElement('div');
        div.textContent = String(value);
        return div.innerHTML;
    }

    function escAttr(value) {
        if (JMedia.Helpers && typeof JMedia.Helpers.escapeAttr === 'function') {
            return JMedia.Helpers.escapeAttr(value);
        }
        if (value === null || value === undefined) return '';
        return String(value).replace(/&/g, '&amp;').replace(/"/g, '&quot;')
            .replace(/'/g, '&#39;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
    }

    function fmtTime(seconds) {
        if (seconds === null || seconds === undefined || !isFinite(seconds) || seconds < 0) return '—';
        const total = Math.floor(seconds);
        const h = Math.floor(total / 3600);
        const m = Math.floor((total % 3600) / 60);
        const s = total % 60;
        return (h ? h + ':' : '') + String(m).padStart(2, '0') + ':' + String(s).padStart(2, '0');
    }

    function fmtAgo(ms) {
        if (!ms) return '—';
        const diff = Date.now() - ms;
        if (diff < 60000) return 'Just now';
        const mins = Math.floor(diff / 60000);
        if (mins < 60) return mins + ' min ago';
        const hours = Math.floor(mins / 60);
        if (hours < 24) return hours + ' h ago';
        return Math.floor(hours / 24) + ' d ago';
    }

    function fmtBytes(bytes) {
        if (!bytes) return '—';
        const units = ['B', 'KB', 'MB', 'GB'];
        let value = bytes, unit = 0;
        while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
        return value.toFixed(unit ? 1 : 0) + ' ' + units[unit];
    }

    /** Tiny User-Agent label ("Chrome · Windows") for the device column. */
    function shortUa(ua) {
        if (!ua) return '';
        const browser = /Edg\//.test(ua) ? 'Edge'
            : /OPR\//.test(ua) ? 'Opera'
            : /Firefox\//.test(ua) ? 'Firefox'
            : /Chrome\//.test(ua) ? 'Chrome'
            : /Safari\//.test(ua) ? 'Safari'
            : /ExoPlayer|ExoPlayerLib/i.test(ua) ? 'ExoPlayer'
            : /VLC/i.test(ua) ? 'VLC'
            : /Kodi/i.test(ua) ? 'Kodi'
            : /TiviMate/i.test(ua) ? 'TiviMate'
            : /okhttp/i.test(ua) ? 'OkHttp'
            : /Dalvik/.test(ua) ? 'Android app'
            : /curl\//.test(ua) ? 'curl'
            : /python-requests|aiohttp/i.test(ua) ? 'Python client'
            : 'Browser';
        const os = /Windows/.test(ua) ? 'Windows'
            : /Android/.test(ua) ? 'Android'
            : /iPhone|iPad|iPod/.test(ua) ? 'iOS'
            : /Mac OS X/.test(ua) ? 'macOS'
            : /Linux/.test(ua) ? 'Linux'
            : '';
        return os ? browser + ' · ' + os : browser;
    }

    function tile(label, value) {
        return '<div class="column is-3"><div class="notification is-light has-text-centered">' +
            '<p class="heading">' + esc(label) + '</p>' +
            '<p class="title is-5 mb-0">' + esc(value) + '</p></div></div>';
    }

    function quality(q) {
        if (!q) return '—';
        const bits = [];
        if (q.decision && q.decision !== 'unknown') bits.push(q.decision === 'direct' ? 'Direct' : q.decision === 'transcode' ? 'Transcode' : q.decision);
        if (q.source && q.source.height) bits.push(q.source.height + 'p');
        if (q.output && q.output.height && q.decision !== 'direct') bits.push('→ ' + q.output.height + 'p');
        if (q.output && q.output.kbps) bits.push(q.output.kbps + ' kbps');
        else if (q.source && q.source.kbps) bits.push(q.source.kbps + ' kbps');
        if (q.format) bits.push(q.format);
        return bits.length ? bits.join(' · ') : '—';
    }

    function stopButton(kind, id) {
        if (!kind || !id) return '—';
        return '<button class="button is-small is-danger is-light" data-stop="' + escAttr(kind) +
            '" data-id="' + escAttr(id) + '">Stop</button>';
    }

    function stopTarget(s) {
        // Only surface a control when the server can actually cut the playback:
        // destroying an HLS session ends it, while an in-flight progressive
        // download of the raw file would keep going.
        if (s.kind === 'xtream') {
            return s.sessionId && s.xtreamSessionId ? { kind: 'xtream', id: s.xtreamSessionId } : null;
        }
        if (s.transport === 'hls' && s.sessionId) return { kind: 'hls', id: s.sessionId };
        return null;
    }

    function sessionRow(s) {
        const kind = s.kind || 'stream';
        const icon = kind === 'music' ? 'pi-volume-up'
            : kind === 'xtream' ? 'pi-globe'
            : kind === 'live' ? 'pi-desktop'
            : kind === 'external' ? 'pi-link'
            : 'pi-video';
        const user = esc(s.profileName || s.username || (s.profileId != null ? '#' + s.profileId : '—'));
        const title = esc(s.title || '—');
        const subtitle = s.subtitle ? '<br><span class="is-size-7 has-text-grey">' + esc(s.subtitle) + '</span>' : '';
        const position = s.positionSeconds != null ? fmtTime(s.positionSeconds) : null;
        const progress = (position && s.durationSeconds)
            ? position + ' / ' + fmtTime(s.durationSeconds)
            : (position || (s.durationSeconds ? fmtTime(s.durationSeconds) : '—'));
        const deviceLabel = shortUa(s.userAgent);
        const device = (s.ip ? '<code>' + esc(s.ip) + '</code>' : '—') +
            (deviceLabel ? '<br><span class="is-size-7 has-text-grey">' + esc(deviceLabel) + '</span>' : '');
        const activity = fmtAgo(s.lastActivity || s.startedAt) +
            (s.transportBytes ? '<br><span class="is-size-7 has-text-grey">' + esc(fmtBytes(s.transportBytes)) +
                (s.transportRequests ? ' · ' + esc(s.transportRequests) + ' req' : '') + '</span>' : '');
        let status = s.playing
            ? '<span class="tag is-success">Playing</span>'
            : '<span class="tag is-light">Paused</span>';
        if (s.stale) status += ' <span class="tag is-warning">stale</span>';
        if (s.transport) status += ' <span class="tag is-light">' + esc(s.transport) + '</span>';
        const target = stopTarget(s);
        return '<tr><td><span class="tag is-light"><i class="pi ' + icon + ' mr-1"></i>' + esc(kind) + '</span></td>' +
            '<td>' + user + '</td><td>' + title + subtitle + '</td><td>' + esc(progress) + '</td>' +
            '<td>' + esc(quality(s.quality)) + '</td><td>' + device + '</td><td>' + activity + '</td>' +
            '<td>' + status + '</td><td>' + (target ? stopButton(target.kind, target.id) : '—') + '</td></tr>';
    }

    function renderSystem(system, transcoding) {
        const el = document.getElementById('activitySystem');
        if (!el) return;
        const s = system || {};
        const stats = (transcoding && transcoding.stats) || {};
        const db = s.dbBytes || {};
        const dbTotal = (db['jmedia-settings'] || 0) + (db['jmedia-music'] || 0) + (db['jmedia-video'] || 0);
        el.innerHTML = [
            tile('Version', s.version || '—'),
            tile('Uptime', fmtTime((s.uptimeMs || 0) / 1000)),
            tile('Heap', (s.heapUsedMb || 0) + ' / ' + (s.heapMaxMb || 0) + ' MB'),
            tile('CPU', s.cpuLoadPct != null ? s.cpuLoadPct + '%' : '—'),
            tile('RAM', s.ramUsedPct != null ? s.ramUsedPct + '%' : '—'),
            tile('Transcodes', stats.activeTranscodes || 0),
            tile('Failures', stats.failureCount || 0),
            tile('Database', fmtBytes(dbTotal))
        ].join('');
    }

    function render(data) {
        const summary = document.getElementById('activitySummary');
        if (summary) {
            const s = data.summary || {};
            summary.innerHTML = tile('Playing', s.playing || 0) + tile('Sessions', s.sessions || 0) +
                tile('Logins', s.clients || 0) + tile('Transcodes', s.transcodes || 0);
        }

        const sessions = data.sessions || [];
        const body = document.getElementById('activitySessionsBody');
        if (body) {
            body.innerHTML = sessions.length
                ? sessions.map(sessionRow).join('')
                : '<tr><td colspan="9" class="has-text-centered has-text-grey">Nothing is playing right now</td></tr>';
        }

        const clients = data.clients || [];
        const clientBody = document.getElementById('activityClientsBody');
        if (clientBody) {
            clientBody.innerHTML = clients.length
                ? clients.map(c => {
                    const label = shortUa(c.device || c.userAgent);
                    const action = c.kind === 'login' && c.sessionId ? stopButton('login', c.sessionId) : '—';
                    return '<tr><td>' + esc(c.username || 'Unknown') + '</td><td><code>' + esc(c.ip || '—') +
                        '</code></td><td>' + (label ? esc(label) : '—') + '</td><td>' +
                        esc(fmtAgo(c.createdAt)) + '</td><td>' + esc(fmtAgo(c.lastActivity)) + '</td><td>' +
                        action + '</td></tr>';
                }).join('')
                : '<tr><td colspan="6" class="has-text-centered has-text-grey">No active logins</td></tr>';
        }

        renderAudit(data.audit);
        renderSystem(data.system, data.transcoding);

        const stamp = document.getElementById('activityUpdated');
        if (stamp) stamp.textContent = 'Updated ' + new Date(data.generatedAt || Date.now()).toLocaleTimeString();
    }

    function renderHistory(rows) {
        const body = document.getElementById('activityHistoryBody');
        if (!body) return;
        const list = rows || [];
        body.innerHTML = list.length
            ? list.map(h => {
                const when = h.at ? new Date(h.at).toLocaleString() : '—';
                const title = esc(h.title || '—') +
                    (h.subtitle ? '<br><span class="is-size-7 has-text-grey">' + esc(h.subtitle) + '</span>' : '');
                const detail = (h.detail || '') + (h.active ? (h.detail ? ' · ' : '') + 'live' : '');
                return '<tr><td>' + esc(when) + '</td><td><span class="tag is-light">' + esc(h.kind || '—') +
                    '</span></td><td>' + esc(h.user || '—') + '</td><td>' + title + '</td><td>' +
                    (detail ? esc(detail) : '—') + '</td></tr>';
            }).join('')
            : '<tr><td colspan="5" class="has-text-centered has-text-grey">No playback history yet</td></tr>';
        const count = document.getElementById('activityHistoryCount');
        if (count) count.textContent = list.length + ' entries';
    }

    function loadHistory() {
        if (state.historyInFlight) return;
        state.historyInFlight = true;
        const error = document.getElementById('activityHistoryError');
        fetch('/api/admin/activity/history?limit=50', { credentials: 'same-origin', cache: 'no-store' })
            .then(res => {
                if (!res.ok) throw new Error('HTTP ' + res.status);
                return res.json();
            })
            .then(json => {
                if (error) error.style.display = 'none';
                renderHistory((json && json.data) || []);
            })
            .catch(err => {
                console.error('[Activity] history load failed:', err);
                if (error) {
                    error.textContent = 'Could not load history: ' + (err && err.message ? err.message : err);
                    error.style.display = 'block';
                }
            })
            .finally(() => { state.historyInFlight = false; });
    }

    function isVisible() {
        const pane = document.getElementById('activity');
        return !!pane && pane.classList.contains('is-active') && pane.offsetParent !== null &&
            document.visibilityState === 'visible';
    }

    function renderAudit(entries) {
        const el = document.getElementById('activityAuditBody');
        if (!el) return;
        const rows = entries || [];
        el.innerHTML = rows.length
            ? rows.map(e => '<tr><td>' + esc(new Date(e.at || Date.now()).toLocaleTimeString()) + '</td><td>' +
                esc(e.admin || '—') + '</td><td><code>' + esc(e.action || '—') + '</code></td><td>' +
                esc(e.target || '—') + '</td><td>' + esc(e.ip || '—') + '</td></tr>').join('')
            : '<tr><td colspan="5" class="has-text-centered has-text-grey">No admin actions this run</td></tr>';
    }

    const STOP_LABEL = { hls: 'HLS playback', xtream: 'Xtream playback', login: 'login session' };

    function stopAction(kind, id) {
        if (!kind || !id) return;
        if (!window.confirm('Stop this ' + (STOP_LABEL[kind] || kind) + '?')) return;
        const error = document.getElementById('activityError');
        fetch('/api/admin/activity/' + encodeURIComponent(kind) + '/' + encodeURIComponent(id) + '/stop', {
            method: 'POST',
            credentials: 'same-origin',
            cache: 'no-store'
        })
            .then(res => {
                if (!res.ok) throw new Error('HTTP ' + res.status);
                return res.json().catch(() => ({}));
            })
            .then(() => tick())
            .catch(err => {
                console.error('[Activity] stop failed:', err);
                if (error) {
                    error.textContent = 'Could not stop that session: ' + (err && err.message ? err.message : err);
                    error.style.display = 'block';
                }
            });
    }

    function bindStopHandlers() {
        ['activitySessionsBody', 'activityClientsBody'].forEach(function (id) {
            const el = document.getElementById(id);
            if (!el || el.dataset.stopBound === '1') return;
            el.dataset.stopBound = '1';
            el.addEventListener('click', function (event) {
                const button = event.target.closest ? event.target.closest('button[data-stop]') : null;
                if (!button) return;
                stopAction(button.getAttribute('data-stop'), button.getAttribute('data-id'));
            });
        });
    }

    function tick() {
        if (!isVisible() || state.inFlight) return;
        state.inFlight = true;
        const error = document.getElementById('activityError');
        fetch('/api/admin/activity', { credentials: 'same-origin', cache: 'no-store' })
            .then(res => {
                if (!res.ok) throw new Error('HTTP ' + res.status);
                return res.json();
            })
            .then(json => {
                if (error) error.style.display = 'none';
                render((json && json.data) || {});
            })
            .catch(err => {
                console.error('[Activity] load failed:', err);
                if (error) {
                    error.textContent = 'Could not load activity: ' + (err && err.message ? err.message : err);
                    error.style.display = 'block';
                }
            })
            .finally(() => { state.inFlight = false; });
    }

    function start() {
        stop();
        bindStopHandlers();
        tick();
        loadHistory();
        state.timer = setInterval(tick, 5000);
    }

    function stop() {
        if (state.timer) {
            clearInterval(state.timer);
            state.timer = null;
        }
    }

    window.ActivityDashboard = { load: start, start: start, stop: stop, stopSession: stopAction, history: loadHistory };
})(window);
