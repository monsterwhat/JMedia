(function (window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};
    const PAGE_SIZE = 10;
    const state = {
        timer: null,
        inFlight: false,
        historyInFlight: false,
        failuresInFlight: false,
        failuresTimer: null,
        snapshot: null,
        clients: [],
        history: [],
        failures: [],
        page: { sessions: 1, clients: 1, history: 1 }
    };

    function esc(value) {
        if (value === null || value === undefined) return '';
        const text = String(value);
        if (JMedia.Helpers && typeof JMedia.Helpers.escapeHtml === 'function') {
            return JMedia.Helpers.escapeHtml(text);
        }
        const div = document.createElement('div');
        div.textContent = text;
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
        if (diff < 0) return 'just now';
        if (diff < 60000) return 'just now';
        const mins = Math.floor(diff / 60000);
        if (mins < 60) return mins + ' min ago';
        const hours = Math.floor(mins / 60);
        if (hours < 24) return hours + ' h ago';
        return Math.floor(hours / 24) + ' d ago';
    }

    function fmtWhen(ms) {
        if (!ms) return '—';
        const d = new Date(ms);
        const now = new Date();
        const sameDay = d.toDateString() === now.toDateString();
        return sameDay
            ? d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
            : d.toLocaleDateString([], { month: 'short', day: 'numeric' });
    }

    function fmtBytes(bytes) {
        if (!bytes) return '0 B';
        const units = ['B', 'KB', 'MB', 'GB', 'TB'];
        let value = bytes, unit = 0;
        while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
        return (value >= 100 || unit === 0 ? Math.round(value) : value.toFixed(1)) + ' ' + units[unit];
    }

    function fmtRate(bps) {
        if (bps === null || bps === undefined) return '\u2014';
        const n = Number(bps);
        if (!isFinite(n)) return '\u2014';
        if (n >= 1e9) return (n / 1e9).toFixed(1) + ' Gbps';
        if (n >= 1e6) return (n / 1e6).toFixed(1) + ' Mbps';
        if (n >= 1e3) return Math.round(n / 1e3) + ' kbps';
        return Math.round(n) + ' bps';
    }

    function fmtGb(mb) {
        if (mb === null || mb === undefined) return '—';
        return (mb / 1024).toFixed(1);
    }

    function fmtSpeed(value) {
        if (!value) return '';
        const text = String(value).trim();
        return text.replace(/x$/i, '\u00d7');
    }

    function fmtFps(value) {
        if (value === null || value === undefined || value === '') return '';
        const n = parseFloat(value);
        return isFinite(n) ? String(Math.round(n)) : String(value);
    }

    function fmtBitrate(value) {
        if (value === null || value === undefined || value === '') return '';
        if (typeof value === 'number') return (value / 1000).toFixed(1) + ' Mbps';
        const text = String(value);
        const n = parseFloat(text);
        if (!isFinite(n)) return text;
        if (/kbit/i.test(text)) return (n / 1000).toFixed(1) + ' Mbps';
        if (/mbit/i.test(text)) return n.toFixed(1) + ' Mbps';
        return text;
    }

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
        return os ? browser + ' \u00b7 ' + os : browser;
    }

    const KIND_ICON = {
        music: 'pi-volume-up', video: 'pi-video', xtream: 'pi-globe',
        live: 'pi-desktop', external: 'pi-link', login: 'pi-sign-in'
    };

    function kindPill(kind) {
        const k = kind || 'stream';
        const cls = KIND_ICON[k] ? 'kind-' + k : 'kind-login';
        return '<span class="act-pill ' + cls + '"><i class="pi ' + (KIND_ICON[k] || 'pi-circle') +
            '"></i>' + esc(k) + '</span>';
    }

    function statePill(s) {
        let cls = 'state-paused', label = 'Paused';
        if (s.stale) { cls = 'state-stale'; label = 'Stale'; }
        else if (s.playing) { cls = 'state-playing'; label = 'Playing'; }
        return '<span class="act-pill ' + cls + '"><span class="act-dot"></span>' + label + '</span>' +
            (s.transport ? '<div class="act-dim">' + esc(s.transport) + '</div>' : '');
    }

    function fmtKbps(kbps) {
        if (!kbps) return '';
        const n = Number(kbps);
        if (!isFinite(n) || n <= 0) return '';
        return n >= 1000 ? (n / 1000).toFixed(1) + ' Mbps' : Math.round(n) + ' kbps';
    }

    function qualityText(q, row) {
        if (!q) q = {};
        const bits = [];
        if (q.decision === 'direct') bits.push('Direct');
        else if (q.decision === 'transcode') bits.push('Transcode');
        const sourceHeight = q.source && q.source.height;
        const outputHeight = q.output && q.output.height;
        if (sourceHeight) bits.push(sourceHeight + 'p');
        if (q.decision === 'transcode' && outputHeight && outputHeight !== sourceHeight) {
            bits.push('\u2192 ' + outputHeight + 'p');
        }
        if (q.output && q.output.kbps) {
            bits.push((q.output.estimated ? '\u2248 ' : '') + fmtKbps(q.output.kbps));
        } else if (q.kbps) {
            bits.push((q.measured === false ? '\u2248 ' : '') + fmtKbps(q.kbps));
        } else if (q.source && q.source.kbps) {
            bits.push((q.source.estimated ? '\u2248 ' : '') + fmtKbps(q.source.kbps));
        }
        if (q.format) bits.push(q.format);
        if (row && row.encodingBitrate) bits.push('enc ' + fmtBitrate(row.encodingBitrate));
        if (row && row.transcodeSpeed) bits.push(fmtSpeed(row.transcodeSpeed));
        if (row && row.transcodeFps) bits.push(fmtFps(row.transcodeFps) + ' fps');
        return bits.length ? bits.join(' \u00b7 ') : '\u2014';
    }

    function stopTarget(s) {
        if (s.kind === 'xtream') {
            return s.sessionId && s.xtreamSessionId ? { kind: 'xtream', id: s.xtreamSessionId } : null;
        }
        if (s.transport === 'hls' && s.sessionId) return { kind: 'hls', id: s.sessionId };
        return null;
    }

    function stopButton(kind, id) {
        if (!kind || !id) return '';
        return '<button class="button is-small is-danger is-light" data-stop="' + escAttr(kind) +
            '" data-id="' + escAttr(id) + '">Stop</button>';
    }

    function thumbHtml(kind, id, title) {
        const music = kind === 'music';
        const known = id != null && (music || kind === 'video' || kind === 'xtream');
        const src = !known ? null
            : music ? '/api/music/stream/artwork/' + id
            : '/api/video/thumbnail/' + id + '?w=144';
        return '<div class="act-thumb' + (music ? ' is-audio' : '') + '" title="' + escAttr(title || '') + '">' +
            '<i class="pi ' + (music ? 'pi-volume-up' : 'pi-video') + '"></i>' +
            (src ? '<img src="' + escAttr(src) + '" alt="" loading="lazy" onerror="this.remove()">' : '') +
            '</div>';
    }

    function mediaBlock(kind, id, title, subtitle) {
        return '<div class="act-media">' + thumbHtml(kind, id, title) +
            '<div class="act-media-text"><div class="act-strong" title="' + escAttr(title || '') + '">' +
            esc(title || '\u2014') + '</div>' +
            (subtitle ? '<div class="act-dim">' + esc(subtitle) + '</div>' : '') + '</div></div>';
    }

    function sessionRow(s) {
        const title = s.title || '\u2014';
        const subtitle = s.subtitle || '';
        const thumbId = s.kind === 'music' ? s.songId : s.videoId;
        const name = esc(s.profileName || s.username || (s.profileId != null ? '#' + s.profileId : '\u2014'));
        const ua = shortUa(s.userAgent);
        const user = '<div class="act-strong">' + name + '</div>' +
            (s.ip ? '<span class="act-ip" title="' + escAttr(s.ip) + '">' + esc(s.ip) + '</span>' : '') +
            (ua ? '<div class="act-dim">' + esc(ua) + '</div>' : (s.ip ? '' : '<div class="act-dim">no address</div>'));
        const position = s.positionSeconds != null ? fmtTime(s.positionSeconds) : null;
        const progress = (position && s.durationSeconds)
            ? position + '<div class="act-dim">' + fmtTime(s.durationSeconds) + '</div>'
            : (position || (s.durationSeconds ? fmtTime(s.durationSeconds) : '\u2014'));
        const when = '<div class="act-dim">' + esc(fmtAgo(s.lastActivity || s.startedAt)) + '</div>' +
            (s.transportBytes ? '<div class="act-dim">' + esc(fmtBytes(s.transportBytes)) +
                (s.transportRequests ? ' \u00b7 ' + esc(s.transportRequests) + ' req' : '') + '</div>' : '');
        const target = stopTarget(s);
        return '<tr class="' + (s.stale ? 'is-stale' : '') + '">' +
            '<td>' + kindPill(s.kind) + '</td>' +
            '<td>' + mediaBlock(s.kind, thumbId, title, subtitle) + '</td>' +
            '<td>' + user + '</td>' +
            '<td class="act-nowrap">' + progress + '</td>' +
            '<td class="act-nowrap">' + esc(qualityText(s.quality, s)) + '</td>' +
            '<td class="act-nowrap">' + statePill(s) + when + '</td>' +
            '<td>' + (target ? stopButton(target.kind, target.id) : '') + '</td></tr>';
    }

    function clientRow(c) {
        const type = c.kind === 'login' ? 'login'
            : c.kind === 'ws-music' ? 'music ws'
            : c.kind === 'ws-video' ? 'video ws'
            : (c.kind || 'login');
        const ua = shortUa(c.device || c.userAgent);
        const action = c.kind === 'login' && c.sessionId ? stopButton('login', c.sessionId) : '';
        return '<tr>' +
            '<td class="act-nowrap">' + esc(c.username || 'Unknown') + '</td>' +
            '<td>' + kindPill(type === 'login' ? 'login' : 'video') + '<div class="act-dim">' + esc(type) + '</div></td>' +
            '<td><span class="act-ip" title="' + escAttr(c.ip || '') + '">' + esc(c.ip || '\u2014') + '</span></td>' +
            '<td>' + (ua ? '<div class="act-dim">' + esc(ua) + '</div>' : '<span class="act-dim">\u2014</span>') + '</td>' +
            '<td class="act-nowrap">' + esc(fmtWhen(c.createdAt)) + '</td>' +
            '<td class="act-nowrap">' + esc(fmtAgo(c.lastActivity)) + '</td>' +
            '<td>' + action + '</td></tr>';
    }

    function mediaCell(media, kind) {
        if (!media || !media.title) return '<span class="act-dim">\u2014</span>';
        const id = kind === 'music' ? media.songId : media.videoId;
        const subtitle = (media.subtitle || '') +
            (media.at ? (media.subtitle ? ' \u00b7 ' : '') + fmtAgo(media.at) : '');
        return mediaBlock(kind, id, media.title, subtitle);
    }

    function historyRow(h) {
        return '<tr>' +
            '<td class="act-nowrap">' + esc(h.user || (h.profileId != null ? '#' + h.profileId : 'Unknown')) + '</td>' +
            '<td>' + mediaCell(h.lastMusic, 'music') + '</td>' +
            '<td>' + mediaCell(h.lastVideo, 'video') + '</td></tr>';
    }

    function stat(label, value, note) {
        return '<div class="act-stat"><span class="act-stat-label">' + esc(label) + '</span>' +
            '<span class="act-stat-value" title="' + escAttr(value) + '">' + esc(value) + '</span>' +
            (note ? '<span class="act-stat-note">' + esc(note) + '</span>' : '') + '</div>';
    }

    function renderSystem(system, transcoding, network) {
        const el = document.getElementById('activitySystem');
        if (!el) return;
        const s = system || {};
        const stats = (transcoding && transcoding.stats) || {};
        const net = network || {};
        const ramNote = s.ramTotalMb
            ? (s.ramAvailableMb != null ? fmtGb(s.ramAvailableMb) + ' GB available \u00b7 ' : '') +
              (s.ramUsedPct != null ? s.ramUsedPct + '% used' : '')
            : '';
        const heapPct = s.heapMaxMb ? Math.round((s.heapUsedMb / s.heapMaxMb) * 100) : null;
        const appNote = [
            s.processRssMb ? fmtGb(s.processRssMb) + ' GB RSS' : null,
            heapPct != null ? heapPct + '% of heap' : null
        ].filter(Boolean).join(' \u00b7 ');
        const db = s.dbBytes || {};
        const dbTotal = Object.values(db).reduce((sum, n) => sum + (Number(n) || 0), 0);
        const dbCount = Object.keys(db).length;

        el.innerHTML = [
            stat('Version', s.version || '\u2014', 'JMedia'),
            stat('Uptime', fmtTime((s.uptimeMs || 0) / 1000), 'since boot'),
            stat('CPU', s.cpuLoadPct != null ? s.cpuLoadPct + '%' : '\u2014',
                (s.availableProcessors || '?') + ' cores'),
            stat('Host RAM', s.ramUsedMb != null && s.ramTotalMb
                ? fmtGb(s.ramUsedMb) + ' / ' + fmtGb(s.ramTotalMb) + ' GB' : '\u2014', ramNote),
            stat('App RAM', s.heapMaxMb ? fmtGb(s.heapUsedMb) + ' / ' + fmtGb(s.heapMaxMb) + ' GB' : '\u2014', appNote),
            stat('Transcodes', stats.activeTranscodes != null ? stats.activeTranscodes : 0,
                (stats.activeProcesses || 0) + ' processes \u00b7 ' + (stats.failureCount || 0) + ' failures'),
            stat('Bandwidth',
                net.uploadBps != null
                    ? '\u2191 ' + fmtRate(net.uploadBps) + ' \u00b7 \u2193 ' + fmtRate(net.downloadBps)
                    : '\u2014',
                net.uploadTotalBytes != null
                    ? fmtBytes(net.uploadTotalBytes) + ' up \u00b7 ' + fmtBytes(net.downloadTotalBytes) + ' down'
                    : ''),
            stat('Databases', fmtBytes(dbTotal), dbCount + ' H2 file' + (dbCount === 1 ? '' : 's'))
        ].join('');

        const dbEl = document.getElementById('activityDbBreakdown');
        if (dbEl) {
            dbEl.innerHTML = Object.entries(db)
                .map(([name, bytes]) => '<span>' + esc(name.replace(/^jmedia-/, '')) + ' \u00b7 ' +
                    esc(fmtBytes(bytes)) + '</span>')
                .join('');
        }
    }

    function pageCount(total) {
        return Math.max(1, Math.ceil(total / PAGE_SIZE));
    }

    function slicePage(rows, kind) {
        const count = pageCount(rows.length);
        if (state.page[kind] > count) state.page[kind] = count;
        const start = (state.page[kind] - 1) * PAGE_SIZE;
        return rows.slice(start, start + PAGE_SIZE);
    }

    function renderPager(id, kind, total) {
        const el = document.getElementById(id);
        if (!el) return;
        if (!total) { el.innerHTML = ''; return; }
        const pages = pageCount(total);
        const page = state.page[kind];
        el.innerHTML = '<span>' + total + ' total</span>' +
            '<button ' + (page <= 1 ? 'disabled' : '') +
            ' onclick="window.ActivityDashboard.page(\'' + kind + '\',' + (page - 1) + ')">Prev</button>' +
            '<span>Page <strong>' + page + '</strong> / ' + pages + '</span>' +
            '<button ' + (page >= pages ? 'disabled' : '') +
            ' onclick="window.ActivityDashboard.page(\'' + kind + '\',' + (page + 1) + ')">Next</button>';
    }

    function renderSessions() {
        const sessions = (state.snapshot && state.snapshot.sessions) || [];
        const body = document.getElementById('activitySessionsBody');
        if (body) {
            const rows = slicePage(sessions, 'sessions');
            body.innerHTML = rows.length
                ? rows.map(sessionRow).join('')
                : '<tr><td colspan="7" class="act-empty">Nothing is playing right now</td></tr>';
        }
        renderPager('activitySessionsPager', 'sessions', sessions.length);

        const summary = document.getElementById('activityLiveSummary');
        if (summary) {
            const playing = sessions.filter(s => s.playing).length;
            const kbps = (state.snapshot && state.snapshot.summary && state.snapshot.summary.streamingKbps) || 0;
            summary.textContent = sessions.length + ' session' + (sessions.length === 1 ? '' : 's') +
                ' \u00b7 ' + playing + ' playing \u00b7 ' +
                (kbps ? '\u2248 ' + fmtRate(kbps * 1000) : 'idle');
        }
    }

    function renderClients() {
        const body = document.getElementById('activityClientsBody');
        if (!body) return;
        state.clients = ((state.snapshot && state.snapshot.clients) || []).slice().sort((a, b) =>
            (b.lastActivity || b.createdAt || 0) - (a.lastActivity || a.createdAt || 0));
        const rows = slicePage(state.clients, 'clients');
        body.innerHTML = rows.length
            ? rows.map(clientRow).join('')
            : '<tr><td colspan="7" class="act-empty">No active logins</td></tr>';
        renderPager('activityClientsPager', 'clients', state.clients.length);

        const summary = document.getElementById('activityClientsSummary');
        if (summary) {
            summary.textContent = state.clients.length + ' connection' +
                (state.clients.length === 1 ? '' : 's') + ' \u00b7 newest activity first';
        }
    }

    function renderHistory() {
        const body = document.getElementById('activityHistoryBody');
        if (!body) return;
        const rows = slicePage(state.history, 'history');
        body.innerHTML = rows.length
            ? rows.map(historyRow).join('')
            : '<tr><td colspan="3" class="act-empty">No playback history yet</td></tr>';
        renderPager('activityHistoryPager', 'history', state.history.length);
    }

    function failureRow(entry) {
        const report = entry.report || {};
        const media = report.media || {};
        const error = entry.errorMessage ||
            (media.error && media.error.message) || '';
        const failure = (entry.kind || report.kind || 'failure') +
            (entry.action ? ' \u00b7 ' + entry.action : '');
        const title = entry.title || report.title ||
            (entry.videoId ? 'Video ' + entry.videoId : '\u2014');
        const dump = JSON.stringify(Object.keys(report).length ? report : entry, null, 2);
        const when = entry.receivedAt ? new Date(entry.receivedAt).toLocaleString() : '\u2014';
        return '<tr class="act-failure"><td class="act-nowrap">' + esc(when) + '</td><td>' +
            esc(entry.username || '\u2014') +
            (entry.profileId != null ? '<div class="act-dim">profile ' + esc(entry.profileId) + '</div>' : '') +
            '</td><td class="act-item"><div class="act-strong" title="' + escAttr(title) + '">' +
            esc(title) + '</div><div class="act-dim">video ' + esc(entry.videoId || '\u2014') + '</div></td>' +
            '<td><div class="act-strong">' + esc(failure) + '</div><div class="act-failure-error" title="' +
            escAttr(error) + '">' + esc(error || '\u2014') + '</div>' +
            '<details><summary>Dump</summary><pre class="act-dump">' + esc(dump) + '</pre></details></td>' +
            '<td class="act-item"><div class="act-strong">' + esc(shortUa(entry.userAgent)) + '</div>' +
            '<div class="act-dim">' + esc(entry.clientIp || '\u2014') + '</div></td></tr>';
    }

    function renderFailures() {
        const body = document.getElementById('activityFailuresBody');
        if (!body) return;
        const rows = state.failures || [];
        body.innerHTML = rows.length
            ? rows.slice(0, 20).map(failureRow).join('')
            : '<tr><td colspan="5" class="act-empty">No player failure reports yet</td></tr>';
        const summary = document.getElementById('activityFailuresSummary');
        if (summary) {
            summary.textContent = rows.length + ' report' + (rows.length === 1 ? '' : 's') +
                ' \u00b7 stored on the server \u00b7 newest first';
        }
    }

    function loadFailures() {
        if (state.failuresInFlight) return;
        state.failuresInFlight = true;
        const error = document.getElementById('activityFailuresError');
        fetch('/api/admin/activity/player-failures?limit=20', {
            credentials: 'same-origin',
            cache: 'no-store'
        }).then(function (res) {
            if (!res.ok) throw new Error('HTTP ' + res.status);
            return res.json();
        }).then(function (json) {
            if (error) error.style.display = 'none';
            state.failures = (json && json.data) || [];
            renderFailures();
        }).catch(function (err) {
            console.error('[Activity] player failure load failed:', err);
            if (error) {
                error.textContent = 'Could not load player failures: ' +
                    (err && err.message ? err.message : err);
                error.style.display = 'block';
            }
        }).finally(function () {
            state.failuresInFlight = false;
        });
    }

    function renderAudit(entries) {
        const el = document.getElementById('activityAuditBody');
        if (!el) return;
        const rows = entries || [];
        el.innerHTML = rows.length
            ? rows.slice(0, 10).map(e => '<tr><td class="act-nowrap">' +
                esc(new Date(e.at || Date.now()).toLocaleString()) + '</td><td>' + esc(e.admin || '\u2014') +
                '</td><td><code>' + esc(e.action || '\u2014') + '</code></td><td>' + esc(e.target || '\u2014') +
                '</td><td>' + esc(e.ip || '\u2014') + '</td></tr>').join('')
            : '<tr><td colspan="5" class="act-empty">No dashboard actions yet</td></tr>';
    }

    function render(data) {
        state.snapshot = data || {};
        renderSystem(data.system, data.transcoding, data.network);
        renderSessions();
        renderClients();
        renderAudit(data.audit || []);
        const stamp = document.getElementById('activityUpdated');
        if (stamp) stamp.textContent = 'Updated ' + new Date(data.generatedAt || Date.now()).toLocaleTimeString();
    }

    function page(kind, value) {
        state.page[kind] = Math.max(1, Number(value) || 1);
        if (kind === 'sessions') renderSessions();
        else if (kind === 'clients') renderClients();
        else if (kind === 'history') renderHistory();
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

    function isVisible() {
        const pane = document.getElementById('activity');
        return !!pane && pane.classList.contains('is-active') && pane.offsetParent !== null &&
            document.visibilityState === 'visible';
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

    function loadHistory() {
        if (state.historyInFlight) return;
        state.historyInFlight = true;
        const error = document.getElementById('activityHistoryError');
        fetch('/api/admin/activity/history?limit=100', { credentials: 'same-origin', cache: 'no-store' })
            .then(res => {
                if (!res.ok) throw new Error('HTTP ' + res.status);
                return res.json();
            })
            .then(json => {
                if (error) error.style.display = 'none';
                state.history = (json && json.data) || [];
                renderHistory();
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

    function start() {
        stop();
        bindStopHandlers();
        tick();
        loadHistory();
        loadFailures();
        state.timer = setInterval(tick, 5000);
        state.failuresTimer = setInterval(function () {
            if (isVisible()) loadFailures();
        }, 30000);
    }

    function stop() {
        if (state.timer) {
            clearInterval(state.timer);
            state.timer = null;
        }
        if (state.failuresTimer) {
            clearInterval(state.failuresTimer);
            state.failuresTimer = null;
        }
    }

    window.ActivityDashboard = {
        load: start,
        start: start,
        stop: stop,
        stopSession: stopAction,
        page: page,
        history: loadHistory,
        refreshFailures: loadFailures
    };
})(window);
