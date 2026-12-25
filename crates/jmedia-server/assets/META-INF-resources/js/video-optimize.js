(function () {
    'use strict';

    var STATUS_URL = '/api/video/manage/optimize/status';
    var INVENTORY_URL = '/api/video/manage/optimize/inventory';
    var CONFIG_URL = '/api/video/manage/optimize/config';
    var ENQUEUE_URL = '/api/video/manage/optimize/enqueue';
    var CANCEL_URL = '/api/video/manage/optimize/cancel';
    var POLL_MS = 5000;

    var state = {
        status: null,
        inventory: { series: [], movies: [] },
        selectedSeries: {},
        selectedMovies: {},
        search: '',
        pollTimer: null,
        searchTimer: null,
        polling: false,
        lastCompleted: null,
        lastActiveVideoId: null,
        presetDescriptions: {}
    };

    function formatBytes(bytes) {
        var n = Number(bytes) || 0;
        if (n <= 0) return '0 B';
        var units = ['B', 'KB', 'MB', 'GB', 'TB'];
        var i = 0;
        var value = n;
        while (value >= 1024 && i < units.length - 1) {
            value /= 1024;
            i += 1;
        }
        var digits = i === 0 ? 0 : (value >= 100 ? 0 : (value >= 10 ? 1 : 2));
        return value.toFixed(digits) + ' ' + units[i];
    }

    function formatNumber(value) {
        var n = Number(value) || 0;
        try {
            return n.toLocaleString();
        } catch (_e) {
            return String(n);
        }
    }

    function esc(value) {
        return String(value == null ? '' : value)
            .replace(/&/g, '&amp;')
            .replace(/</g, '&lt;')
            .replace(/>/g, '&gt;')
            .replace(/"/g, '&quot;')
            .replace(/'/g, '&#39;');
    }

    function byId(id) {
        return document.getElementById(id);
    }

    function setText(id, text) {
        var el = byId(id);
        if (el) el.textContent = text;
    }

    function showError(message) {
        var el = byId('optimizeError');
        if (!el) return;
        if (!message) {
            el.textContent = '';
            el.classList.add('is-hidden');
            return;
        }
        el.textContent = message;
        el.classList.remove('is-hidden');
    }

    function showResult(message, isError) {
        var el = byId('optEnqueueResult');
        if (!el) return;
        if (!message) {
            el.textContent = '';
            el.classList.add('is-hidden');
            el.classList.remove('is-danger', 'is-info');
            return;
        }
        el.textContent = message;
        el.classList.remove('is-hidden', 'is-danger', 'is-info');
        el.classList.add(isError ? 'is-danger' : 'is-info');
    }

    async function requestJson(url, options) {
        var opts = Object.assign({ credentials: 'same-origin' }, options || {});
        var resp = await fetch(url, opts);
        var text = await resp.text();
        var data = null;
        if (text) {
            try {
                data = JSON.parse(text);
            } catch (_e) {
                data = null;
            }
        }
        if (!resp.ok) {
            var message = (data && (data.error || data.message)) || ('Request failed (HTTP ' + resp.status + ')');
            var err = new Error(message);
            err.status = resp.status;
            throw err;
        }
        return data;
    }

    function postJson(url, payload) {
        return requestJson(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(payload || {})
        });
    }

    function selectedTotal() {
        return Object.keys(state.selectedSeries).length + Object.keys(state.selectedMovies).length;
    }

    function updateSelectedCount() {
        var total = selectedTotal();
        setText('optSelectedCount', String(total));
        var btn = byId('optEnqueueSelectedBtn');
        if (btn) btn.disabled = total === 0;
    }

    function syncSelectionFromInventory() {
        var seriesTitles = {};
        var movieIds = {};
        (state.inventory.series || []).forEach(function (row) {
            seriesTitles[row.seriesTitle] = true;
        });
        (state.inventory.movies || []).forEach(function (row) {
            movieIds[String(row.id)] = true;
        });
        Object.keys(state.selectedSeries).forEach(function (title) {
            if (state.search === '' && !seriesTitles[title]) delete state.selectedSeries[title];
        });
        Object.keys(state.selectedMovies).forEach(function (id) {
            if (state.search === '' && !movieIds[id]) delete state.selectedMovies[id];
        });
    }

    function statusBadgeClass(status) {
        if (status === 'completed') return 'is-success';
        if (status === 'failed') return 'is-danger';
        if (status === 'skipped') return 'is-warning';
        if (status === 'running' || status === 'verifying') return 'is-info';
        return 'is-light';
    }

    function renderSummary(data) {
        var summary = data.summary || {};
        setText('optTotalSize', formatBytes(summary.totalBytes));
        setText('optTotalVideos', formatNumber(summary.totalVideos) + ' videos in library');
        setText('optEligibleSize', formatBytes(summary.eligibleBytes));
        setText('optEligibleVideos', formatNumber(summary.eligibleVideos) + ' eligible videos');
        setText('optEstSavings', formatBytes(summary.estimatedSavingsBytes));
        setText(
            'optAlreadyEfficient',
            formatNumber(summary.alreadyEfficientVideos) + ' already efficient (' + formatBytes(summary.alreadyEfficientBytes) + ')'
        );
        setText('optSavedBytes', formatBytes(summary.savedBytes));
    }

    function renderQueue(data) {
        var queue = data.queue || {};
        setText('optQueueQueued', formatNumber(queue.queued));
        setText('optQueueAuto', formatNumber(queue.autoQueued));
        setText('optQueueManual', formatNumber(queue.manualQueued));
        setText('optQueueRunning', formatNumber(queue.running));
        setText('optQueueCompleted', formatNumber(queue.completed));
        setText('optQueueFailed', formatNumber(queue.failed));
        setText('optQueueSkipped', formatNumber(queue.skipped));
        setText(
            'optQueueSavedSub',
            formatNumber(queue.completed) + ' completed, ' + formatNumber(queue.failed) + ' failed'
        );
        var stopBtn = byId('optStopCurrentBtn');
        var cancelBtn = byId('optCancelBtn');
        var hasActive = !!(data.activeJob || (queue.running || 0) > 0 || (queue.verifying || 0) > 0);
        if (stopBtn) stopBtn.disabled = !hasActive;
        if (cancelBtn) cancelBtn.disabled = !hasActive && !((queue.queued || 0) > 0);
    }

    function renderActiveJob(data) {
        var box = byId('optActiveJob');
        var bar = byId('optProgressBar');
        var textEl = byId('optActiveText');
        var job = data.activeJob;
        if (!box || !bar || !textEl) return;
        if (!job) {
            box.innerHTML = '<p class="has-text-grey-light is-size-7 mb-1">No optimization job is currently running.</p>';
            bar.value = 0;
            textEl.textContent = 'Idle';
            return;
        }
        var title = job.title || job.seriesTitle || ('Video ' + job.videoId);
        var progress = Number(job.progressPercent);
        if (!isFinite(progress)) progress = 0;
        progress = Math.max(0, Math.min(100, progress));
        var status = job.status || job.conversionStatus || 'running';
        var message = job.message || job.errorMessage || job.error || '';
        var html = '<div class="is-flex is-justify-content-between is-align-items-start mb-2" style="gap: 0.75rem;">';
        html += '<div style="min-width: 0;">';
        html += '<p class="has-text-white has-text-weight-semibold is-size-7" style="word-break: break-word;">' + esc(title) + '</p>';
        if (job.seriesTitle && job.title) {
            html += '<p class="is-size-7 has-text-grey-light">' + esc(job.seriesTitle) + '</p>';
        }
        html += '<p class="is-size-7 has-text-grey-light">Job #' + esc(job.id) + ' &middot; ' + esc(job.preset || '') + ' &middot; ' + esc(job.triggerSource || '') + '</p>';
        html += '</div>';
        html += '<span class="tag is-small is-rounded ' + statusBadgeClass(status) + '">' + esc(String(status).toUpperCase()) + '</span>';
        html += '</div>';
        html += '<div class="is-size-7 has-text-grey-light">' + esc(formatBytes(job.sourceSize)) + ' source';
        if (job.outputSize) html += ' &rarr; ' + esc(formatBytes(job.outputSize));
        html += '</div>';
        box.innerHTML = html;
        bar.value = progress;
        textEl.textContent = (message ? message + ' — ' : '') + Math.round(progress) + '%';
    }

    function renderRecentJobs(data) {
        var el = byId('optRecentJobs');
        if (!el) return;
        var jobs = data.recentJobs || [];
        if (!jobs.length) {
            el.innerHTML = '<p class="has-text-grey-light is-size-7 p-3">No optimizer jobs yet.</p>';
            return;
        }
        var html = '';
        jobs.slice(0, 15).forEach(function (job) {
            var title = job.title || job.seriesTitle || ('Video ' + job.videoId);
            var detail = formatBytes(job.sourceSize);
            if (job.outputSize) detail += ' → ' + formatBytes(job.outputSize);
            if (job.savedBytes) detail += ' (saved ' + formatBytes(job.savedBytes) + ')';
            html += '<div class="optimize-job-row">';
            html += '<div style="min-width: 0; flex: 1;">';
            html += '<p class="is-size-7 has-text-white has-text-weight-semibold" style="word-break: break-word;">' + esc(title) + '</p>';
            html += '<p class="is-size-7 has-text-grey-light">' + esc(job.seriesTitle && job.title ? job.seriesTitle + ' · ' : '') + esc(job.preset || '') + ' · ' + esc(job.triggerSource || '') + ' · ' + esc(detail) + '</p>';
            if (job.errorMessage) {
                html += '<p class="is-size-7 has-text-warning" style="word-break: break-word;">' + esc(job.errorMessage) + '</p>';
            }
            html += '</div>';
            html += '<span class="tag is-small is-rounded ' + statusBadgeClass(job.status) + '">' + esc(String(job.status || '').toUpperCase()) + '</span>';
            html += '</div>';
        });
        el.innerHTML = html;
    }

    function populatePresets(presets) {
        var select = byId('optPreset');
        if (!select) return;
        state.presetDescriptions = {};
        var current = select.value;
        select.innerHTML = '';
        (presets || []).forEach(function (preset) {
            state.presetDescriptions[preset.id] = preset.description || '';
            var option = document.createElement('option');
            option.value = preset.id;
            option.textContent = preset.label || preset.id;
            select.appendChild(option);
        });
        if (current) select.value = current;
        updatePresetDescription();
    }

    function updatePresetDescription() {
        var select = byId('optPreset');
        var desc = byId('optPresetDescription');
        if (!select || !desc) return;
        desc.textContent = state.presetDescriptions[select.value] || '';
    }

    function renderConfig(config, presets) {
        if (presets && presets.length) populatePresets(presets);
        var enabledEl = byId('optEnabled');
        var presetEl = byId('optPreset');
        var savingsEl = byId('optMinSavings');
        var tagEl = byId('optAutoStateTag');
        if (enabledEl) enabledEl.checked = !!config.enabled;
        if (presetEl && config.preset) presetEl.value = config.preset;
        if (savingsEl && config.minSavingsPercent != null) savingsEl.value = config.minSavingsPercent;
        if (tagEl) {
            tagEl.textContent = 'Auto-optimize: ' + (config.enabled ? 'ON' : 'OFF');
            tagEl.classList.toggle('is-success', !!config.enabled);
            tagEl.classList.toggle('is-light', !config.enabled);
        }
        setText('optConfigUpdatedAt', config.updatedAt ? ('Last updated: ' + config.updatedAt) : '');
        updatePresetDescription();
    }

    function renderStatus(data, syncConfig) {
        state.status = data;
        renderSummary(data);
        renderConfig(data.config || {}, syncConfig ? data.presets : null);
        renderQueue(data);
        renderActiveJob(data);
        renderRecentJobs(data);
        var completed = data.queue ? Number(data.queue.completed) || 0 : 0;
        var activeVideoId = data.activeJob ? data.activeJob.videoId : null;
        if (state.lastCompleted !== null && completed !== state.lastCompleted) {
            loadInventory(state.search);
        } else if (state.lastActiveVideoId !== null && activeVideoId === null) {
            loadInventory(state.search);
        }
        state.lastCompleted = completed;
        state.lastActiveVideoId = activeVideoId;
    }

    function seriesRowHtml(row) {
        var title = row.seriesTitle || 'Unknown';
        var checked = state.selectedSeries[title] ? ' checked' : '';
        var meta = formatNumber(row.episodeCount) + ' episodes · ' + formatBytes(row.totalBytes);
        var eligible = '';
        if (row.eligibleCount > 0) {
            eligible = ' · <span class="has-text-success">' + formatNumber(row.eligibleCount) + ' optimizable (' + formatBytes(row.eligibleBytes) + ', est. save ' + formatBytes(row.estimatedSavingsBytes) + ')</span>';
        } else {
            eligible = ' · <span class="has-text-grey">no recommended savings</span>';
        }
        var html = '<div class="optimize-row">';
        html += '<input type="checkbox" class="opt-series-check" data-series-title="' + esc(title) + '"' + checked + '>';
        html += '<div style="min-width: 0; flex: 1;">';
        html += '<p class="is-size-7 has-text-white has-text-weight-semibold" style="word-break: break-word;">' + esc(title) + '</p>';
        html += '<p class="is-size-7 has-text-grey-light">' + meta + eligible + '</p>';
        html += '</div>';
        html += '<button type="button" class="button is-small is-primary is-light is-rounded opt-series-enqueue" data-series-title="' + esc(title) + '">Optimize</button>';
        html += '</div>';
        return html;
    }

    function movieRowHtml(row) {
        var id = String(row.id);
        var title = row.title || row.filename || ('Video ' + row.id);
        var checked = state.selectedMovies[id] ? ' checked' : '';
        var metaParts = [];
        if (row.releaseYear) metaParts.push(row.releaseYear);
        if (row.videoCodec) metaParts.push(String(row.videoCodec).toUpperCase());
        if (row.resolution) metaParts.push(row.resolution);
        if (row.container) metaParts.push(String(row.container).toUpperCase());
        metaParts.push(formatBytes(row.sizeBytes));
        var meta = metaParts.join(' · ');
        var savings = '';
        if (row.eligible && row.estimatedSavingsBytes > 0) {
            savings = ' · <span class="has-text-success">est. save ' + formatBytes(row.estimatedSavingsBytes) + '</span>';
        } else {
            savings = ' · <span class="has-text-grey">no recommended savings</span>';
        }
        var status = row.jobStatus ? ' <span class="tag is-small is-rounded ' + statusBadgeClass(row.jobStatus) + '">' + esc(String(row.jobStatus).toUpperCase()) + '</span>' : '';
        var html = '<div class="optimize-row">';
        html += '<input type="checkbox" class="opt-movie-check" data-video-id="' + esc(id) + '"' + checked + '>';
        html += '<div style="min-width: 0; flex: 1;">';
        html += '<p class="is-size-7 has-text-white has-text-weight-semibold" style="word-break: break-word;">' + esc(title) + status + '</p>';
        html += '<p class="is-size-7 has-text-grey-light">' + esc(meta) + savings + '</p>';
        html += '</div>';
        html += '<button type="button" class="button is-small is-primary is-light is-rounded opt-movie-enqueue" data-video-id="' + esc(id) + '">Optimize</button>';
        html += '</div>';
        return html;
    }

    function renderInventory() {
        var seriesList = byId('optSeriesList');
        var moviesList = byId('optMoviesList');
        var series = state.inventory.series || [];
        var movies = state.inventory.movies || [];
        if (seriesList) {
            seriesList.innerHTML = series.length
                ? series.map(seriesRowHtml).join('')
                : '<p class="has-text-grey-light is-size-7 p-3">No TV shows found.</p>';
        }
        if (moviesList) {
            moviesList.innerHTML = movies.length
                ? movies.map(movieRowHtml).join('')
                : '<p class="has-text-grey-light is-size-7 p-3">No movies found.</p>';
        }
        setText('optSeriesCount', '(' + formatNumber(series.length) + ')');
        setText('optMovieCount', '(' + formatNumber(movies.length) + ')');
        bindInventoryRows();
        updateSelectedCount();
    }

    function bindInventoryRows() {
        document.querySelectorAll('.opt-series-check').forEach(function (el) {
            el.onchange = function () {
                var title = el.getAttribute('data-series-title') || '';
                if (!title) return;
                if (el.checked) state.selectedSeries[title] = true;
                else delete state.selectedSeries[title];
                updateSelectedCount();
            };
        });
        document.querySelectorAll('.opt-movie-check').forEach(function (el) {
            el.onchange = function () {
                var id = el.getAttribute('data-video-id') || '';
                if (!id) return;
                if (el.checked) state.selectedMovies[id] = true;
                else delete state.selectedMovies[id];
                updateSelectedCount();
            };
        });
        document.querySelectorAll('.opt-series-enqueue').forEach(function (el) {
            el.onclick = function () {
                var title = el.getAttribute('data-series-title') || '';
                if (title) enqueueSelection([], [title]);
            };
        });
        document.querySelectorAll('.opt-movie-enqueue').forEach(function (el) {
            el.onclick = function () {
                var id = parseInt(el.getAttribute('data-video-id') || '', 10);
                if (id > 0) enqueueSelection([id], []);
            };
        });
    }

    async function loadInventory(search) {
        state.search = search || '';
        var url = INVENTORY_URL + '?limit=200';
        if (state.search) url += '&search=' + encodeURIComponent(state.search);
        try {
            var data = await requestJson(url);
            state.inventory = {
                series: (data && data.series) || [],
                movies: (data && data.movies) || []
            };
            syncSelectionFromInventory();
            renderInventory();
        } catch (e) {
            showError('Could not load storage inventory: ' + e.message);
        }
    }

    async function refreshStatus(repair, syncConfig) {
        try {
            var data = await requestJson(STATUS_URL + (repair ? '?repair=true' : ''));
            if (data) {
                renderStatus(data, !!syncConfig);
                showError('');
            }
        } catch (e) {
            showError('Could not load optimizer status: ' + e.message);
        }
    }

    async function refreshAll(repair) {
        await Promise.all([
            refreshStatus(!!repair, true),
            loadInventory(state.search)
        ]);
    }

    function readConfigControls() {
        var enabledEl = byId('optEnabled');
        var presetEl = byId('optPreset');
        var savingsEl = byId('optMinSavings');
        var percent = parseInt(savingsEl ? savingsEl.value : '5', 10);
        if (!isFinite(percent)) percent = 5;
        return {
            enabled: !!(enabledEl && enabledEl.checked),
            preset: presetEl ? presetEl.value : 'balanced',
            minSavingsPercent: percent
        };
    }

    async function saveConfig() {
        var payload = readConfigControls();
        if (payload.minSavingsPercent < 0 || payload.minSavingsPercent > 90) {
            showError('Minimum savings percent must be between 0 and 90.');
            return;
        }
        try {
            var saved = await postJson(CONFIG_URL, payload);
            if (state.status) state.status.config = saved;
            renderConfig(saved || payload, state.status ? state.status.presets : null);
            showError('');
            showResult('Optimizer settings saved.', false);
            refreshStatus(false, false);
            if (payload.enabled) {
                // Give the worker a moment to enqueue/start, then refresh.
                setTimeout(function () {
                    if (byId('optimize-panel')) refreshStatus(false, false);
                }, 1200);
            }
        } catch (e) {
            showError('Could not save optimizer settings: ' + e.message);
        }
    }

    function summarizeEnqueueResult(data) {
        var queued = Number(data && data.queued) || 0;
        var active = Number(data && data.alreadyActive) || 0;
        var skipped = Number(data && data.skipped) || 0;
        var message = 'Queued ' + queued + ' job' + (queued === 1 ? '' : 's') + '.';
        if (active > 0) message += ' ' + active + ' already active.';
        if (skipped > 0) {
            var reasons = (data && data.skippedReasons) || [];
            message += ' ' + skipped + ' skipped';
            if (reasons.length) {
                message += ': ' + reasons.slice(0, 3).join('; ');
                if (reasons.length > 3) message += '…';
            }
            message += '.';
        }
        return message;
    }

    async function enqueueSelection(videoIds, seriesTitles) {
        try {
            var data = await postJson(ENQUEUE_URL, {
                videoIds: videoIds,
                seriesTitles: seriesTitles
            });
            showResult(summarizeEnqueueResult(data), !(data && Number(data.queued) > 0));
            if (data && Number(data.queued) > 0) {
                videoIds.forEach(function (id) { delete state.selectedMovies[String(id)]; });
                seriesTitles.forEach(function (title) { delete state.selectedSeries[title]; });
                updateSelectedCount();
            }
            await Promise.all([refreshStatus(false, false), loadInventory(state.search)]);
        } catch (e) {
            showResult('Could not enqueue optimization: ' + e.message, true);
        }
    }

    async function enqueueSelected() {
        var videoIds = Object.keys(state.selectedMovies)
            .map(function (id) { return parseInt(id, 10); })
            .filter(function (id) { return isFinite(id) && id > 0; });
        var seriesTitles = Object.keys(state.selectedSeries);
        if (!videoIds.length && !seriesTitles.length) {
            showResult('Select at least one show or movie first.', true);
            return;
        }
        await enqueueSelection(videoIds, seriesTitles);
    }

    async function cancelJobs(clearQueued) {
        try {
            var data = await postJson(CANCEL_URL, { clearQueued: !!clearQueued });
            var msg = [];
            if (data && data.cancelledCurrent) msg.push('current job cancellation requested');
            if (data && data.cancelledQueued) msg.push(data.cancelledQueued + ' queued job(s) cancelled');
            showResult(msg.length ? ('Optimizer: ' + msg.join(', ') + '.') : 'Nothing to cancel.', false);
            await Promise.all([refreshStatus(false, false), loadInventory(state.search)]);
        } catch (e) {
            showError('Could not cancel optimizer jobs: ' + e.message);
        }
    }

    function stopPolling() {
        if (state.pollTimer) {
            clearInterval(state.pollTimer);
            state.pollTimer = null;
        }
    }

    function startPolling() {
        stopPolling();
        state.pollTimer = setInterval(async function () {
            if (!byId('optimize-panel')) {
                stopPolling();
                return;
            }
            if (state.polling) return;
            state.polling = true;
            try {
                await refreshStatus(false, false);
            } finally {
                state.polling = false;
            }
        }, POLL_MS);
    }

    function bindStaticControls() {
        var backBtn = byId('optimizeBackToManageBtn');
        if (backBtn) {
            backBtn.onclick = function () {
                if (window.videoSPA && window.videoSPA.switchSection) {
                    window.videoSPA.switchSection('manage', {});
                } else {
                    window.location.href = '/video-classic';
                }
            };
        }
        var refreshBtn = byId('optimizeRefreshBtn');
        if (refreshBtn) {
            refreshBtn.onclick = function () {
                refreshAll(true);
            };
        }
        var saveBtn = byId('optSaveConfigBtn');
        if (saveBtn) saveBtn.onclick = saveConfig;
        var enabledEl = byId('optEnabled');
        if (enabledEl) enabledEl.onchange = saveConfig;
        var presetEl = byId('optPreset');
        if (presetEl) {
            presetEl.onchange = function () {
                updatePresetDescription();
                saveConfig();
            };
        }
        var savingsEl = byId('optMinSavings');
        if (savingsEl) savingsEl.onchange = saveConfig;
        var enqueueBtn = byId('optEnqueueSelectedBtn');
        if (enqueueBtn) enqueueBtn.onclick = enqueueSelected;
        var cancelBtn = byId('optCancelBtn');
        if (cancelBtn) cancelBtn.onclick = function () { cancelJobs(true); };
        var stopBtn = byId('optStopCurrentBtn');
        if (stopBtn) stopBtn.onclick = function () { cancelJobs(false); };
        var searchEl = byId('optSearchInput');
        if (searchEl) {
            searchEl.oninput = function () {
                if (state.searchTimer) clearTimeout(state.searchTimer);
                state.searchTimer = setTimeout(function () {
                    state.searchTimer = null;
                    if (byId('optimize-panel')) loadInventory(searchEl.value.trim());
                }, 400);
            };
        }
    }

    function init() {
        var panel = byId('optimize-panel');
        if (!panel) return;
        bindStaticControls();
        if (panel.dataset.optimizeInit === '1') {
            startPolling();
            return;
        }
        panel.dataset.optimizeInit = '1';
        state.selectedSeries = {};
        state.selectedMovies = {};
        state.search = '';
        state.lastCompleted = null;
        state.lastActiveVideoId = null;
        state.inventory = { series: [], movies: [] };
        var searchEl = byId('optSearchInput');
        if (searchEl) searchEl.value = '';
        showError('');
        showResult('', false);
        refreshAll(true);
        startPolling();
    }

    window.VideoOptimizer = {
        init: init,
        refresh: function () { refreshAll(true); },
        loadInventory: loadInventory,
        saveConfig: saveConfig,
        enqueueSelected: enqueueSelected,
        cancelJobs: cancelJobs,
        formatBytes: formatBytes
    };
})();
