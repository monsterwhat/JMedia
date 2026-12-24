(function (window) {
    'use strict';

    const JMedia = window.JMedia = window.JMedia || {};

    let pollTimer = null;
    const DAY_NAMES = ['', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday'];

    function el(tag, className, text) {
        const node = document.createElement(tag);
        if (className) node.className = className;
        if (text !== undefined && text !== null) node.textContent = String(text);
        return node;
    }

    function fmtLocal(raw) {
        if (!raw) return '—';
        return String(raw).replace('T', ' ').replace(/\.\d+$/, '').slice(0, 19);
    }

    function setMessage(text, isError) {
        const span = document.getElementById('wiSaveStatus');
        if (!span) return;
        span.textContent = text || '';
        span.style.display = text ? '' : 'none';
        span.className = 'ml-3 help ' + (isError ? 'has-text-danger' : 'has-text-success');
    }

    async function readEnvelope(res) {
        let body = null;
        try {
            body = await res.json();
        } catch (e) {
            console.warn('[WeeklyImport] response was not JSON', res.status);
        }
        if (!res.ok || !body || body.success === false) {
            const message = (body && (body.error || body.message)) || ('Request failed (' + res.status + ')');
            throw new Error(message);
        }
        return body.data !== undefined ? body.data : body;
    }

    function renderItems(container, items) {
        if (!items || !items.length) {
            container.appendChild(el('div', 'has-text-grey is-size-7', 'No candidate results recorded for this run.'));
            return;
        }
        const list = el('div', 'mt-2');
        const shown = items.slice(0, 60);
        shown.forEach(function (item) {
            const row = el('div', 'is-size-7 py-1');
            row.style.borderTop = '1px solid rgba(255,255,255,0.08)';
            const label = (item.artist && item.title) ? (item.artist + ' — ' + item.title) : (item.query || '');
            row.appendChild(el('span', '', label));
            const tagClass = item.status === 'imported'
                ? 'tag is-success is-light is-small ml-2'
                : (item.status === 'failed' ? 'tag is-danger is-light is-small ml-2' : 'tag is-light is-small ml-2');
            row.appendChild(el('span', tagClass, item.status || 'unknown'));
            if (item.error) {
                row.appendChild(el('div', 'has-text-danger', item.error));
            }
            list.appendChild(row);
        });
        if (items.length > shown.length) {
            list.appendChild(el('div', 'has-text-grey is-size-7 pt-1', '… and ' + (items.length - shown.length) + ' more'));
        }
        container.appendChild(list);
    }

    function renderLastRun(run, currentWeekKey) {
        const container = document.getElementById('wiLastRun');
        if (!container) return;
        container.replaceChildren();
        if (!run) {
            container.appendChild(el('div', 'has-text-grey is-size-7', 'No weekly import has run yet.'));
            return;
        }

        const card = el('div', 'card');
        card.style.background = 'rgba(255,255,255,0.05)';
        const body = el('div', 'card-content p-3');
        const header = el('div', 'is-flex is-align-items-center is-flex-wrap-wrap');
        header.style.gap = '0.5rem';
        header.appendChild(el('span', 'has-text-weight-semibold', 'Last run: ' + run.weekKey));

        const badgeClass = run.status === 'completed'
            ? 'tag is-success is-light is-small'
            : (run.status === 'partial' || run.status === 'deferred' ? 'tag is-warning is-light is-small' : (run.status === 'failed' ? 'tag is-danger is-light is-small' : 'tag is-info is-light is-small'));
        header.appendChild(el('span', badgeClass, run.status));
        header.appendChild(el('span', 'has-text-grey is-size-7', run.trigger || ''));
        body.appendChild(header);

        const summary = 'Imported ' + run.importedCount + ' of ' + run.targetCount
            + ' · Failed ' + (run.failedCount || 0)
            + ' · Attempts ' + (run.attempts || 0)
            + ' · Started ' + fmtLocal(run.startedAt || run.createdAt);
        body.appendChild(el('div', 'is-size-7 mt-2', summary));
        if (run.message) {
            body.appendChild(el('div', 'is-size-7 mt-1', run.message));
        }
        if (run.nextRetryAt) {
            body.appendChild(el('div', 'is-size-7 has-text-warning mt-1', 'Next retry: ' + fmtLocal(run.nextRetryAt)));
        }
        if (run.weekKey === currentWeekKey) {
            const tags = ['completed', 'partial', 'deferred', 'failed', 'running'];
            if (tags.indexOf(run.status) !== -1) {
                body.appendChild(el('div', 'is-size-7 has-text-grey mt-1', 'Current week status: ' + run.status));
            }
        }

        renderItems(body, run.items || []);
        card.appendChild(body);
        container.appendChild(card);
    }

    function apply(data, fillForm) {
        if (!data) return;
        const cfg = data.config || {};
        if (fillForm) {
            const setChecked = function (id, value) {
                const node = document.getElementById(id);
                if (node) node.checked = !!value;
            };
            const setValue = function (id, value) {
                const node = document.getElementById(id);
                if (node) node.value = (value === null || value === undefined) ? '' : String(value);
            };
            setChecked('wiEnabled', cfg.enabled);
            setValue('wiCount', cfg.weeklyCount);
            setChecked('wiRandomize', cfg.randomizeCount);
            setValue('wiDay', cfg.scheduleDay || 1);
            setValue('wiHour', cfg.scheduleHour);
            setValue('wiMinute', cfg.scheduleMinute);
            setChecked('wiCatchUp', cfg.catchUp);
        }

        const summary = document.getElementById('wiStatusSummary');
        if (summary) {
            summary.replaceChildren();
            const line1 = el('div', 'is-size-7');
            const day = DAY_NAMES[cfg.scheduleDay] || ('Day ' + cfg.scheduleDay);
            const hh = String(cfg.scheduleHour || 0).padStart(2, '0');
            const mm = String(cfg.scheduleMinute || 0).padStart(2, '0');
            line1.textContent = (cfg.enabled ? 'Enabled' : 'Disabled')
                + ' · ' + (cfg.randomizeCount ? 'Random 5–15' : (cfg.weeklyCount + ' songs/week'))
                + ' · ' + day + ' ' + hh + ':' + mm + ' (server local time)';
            summary.appendChild(line1);

            const line2 = el('div', 'is-size-7 mt-1');
            line2.textContent = 'Current ISO week: ' + (data.weekKey || '—')
                + ' · Next scheduled: ' + fmtLocal(data.nextScheduledAt);
            summary.appendChild(line2);

            if (data.running) {
                summary.appendChild(el('div', 'is-size-7 has-text-info mt-1', 'A weekly import is running now…'));
            }
        }

        renderLastRun(data.lastRun, data.weekKey);

        const runBtn = document.getElementById('wiRunBtn');
        if (runBtn) {
            const finishedThisWeek = data.lastRun
                && data.lastRun.weekKey === data.weekKey
                && (data.lastRun.status === 'completed' || data.lastRun.status === 'partial');
            runBtn.disabled = !!data.running || !!finishedThisWeek;
            runBtn.title = data.running ? 'A weekly import is already running' : (finishedThisWeek ? 'This week already finished' : 'Run this week\'s import now');
        }

        if (data.running) {
            if (!pollTimer) {
                pollTimer = window.setInterval(function () { refresh(false); }, 4000);
            }
        } else if (pollTimer) {
            window.clearInterval(pollTimer);
            pollTimer = null;
        }
    }

    async function refresh(fillForm) {
        try {
            const res = await fetch('/api/music/weekly-import');
            const data = await readEnvelope(res);
            apply(data, fillForm);
        } catch (e) {
            const summary = document.getElementById('wiStatusSummary');
            if (summary) {
                summary.replaceChildren(el('div', 'has-text-danger is-size-7', e.message || 'Could not load weekly import status'));
            }
            console.warn('[WeeklyImport] load failed', e);
        }
    }

    async function load() {
        setMessage('', false);
        await refresh(true);
    }

    async function save() {
        const enabled = !!document.getElementById('wiEnabled').checked;
        const randomizeCount = !!document.getElementById('wiRandomize').checked;
        const catchUp = !!document.getElementById('wiCatchUp').checked;
        const weeklyCount = Number(document.getElementById('wiCount').value);
        const scheduleDay = Number(document.getElementById('wiDay').value);
        const scheduleHour = Number(document.getElementById('wiHour').value);
        const scheduleMinute = Number(document.getElementById('wiMinute').value);

        if (!Number.isInteger(weeklyCount) || weeklyCount < 5 || weeklyCount > 15) {
            setMessage('Songs per week must be a whole number between 5 and 15.', true);
            return;
        }
        if (!Number.isInteger(scheduleDay) || scheduleDay < 1 || scheduleDay > 7) {
            setMessage('Choose a valid day of the week.', true);
            return;
        }
        if (!Number.isInteger(scheduleHour) || scheduleHour < 0 || scheduleHour > 23) {
            setMessage('Hour must be between 0 and 23.', true);
            return;
        }
        if (!Number.isInteger(scheduleMinute) || scheduleMinute < 0 || scheduleMinute > 59) {
            setMessage('Minute must be between 0 and 59.', true);
            return;
        }

        const saveBtn = document.getElementById('wiSaveBtn');
        if (saveBtn) saveBtn.disabled = true;
        try {
            const res = await fetch('/api/music/weekly-import', {
                method: 'PUT',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    enabled: enabled,
                    weeklyCount: weeklyCount,
                    randomizeCount: randomizeCount,
                    scheduleDay: scheduleDay,
                    scheduleHour: scheduleHour,
                    scheduleMinute: scheduleMinute,
                    catchUp: catchUp
                })
            });
            const data = await readEnvelope(res);
            apply(data, true);
            setMessage('Settings saved.', false);
        } catch (e) {
            setMessage(e.message || 'Could not save settings.', true);
            console.warn('[WeeklyImport] save failed', e);
        } finally {
            if (saveBtn) saveBtn.disabled = false;
        }
    }

    async function runNow() {
        const runBtn = document.getElementById('wiRunBtn');
        if (runBtn) runBtn.disabled = true;
        try {
            const res = await fetch('/api/music/weekly-import/run', { method: 'POST' });
            await readEnvelope(res);
            setMessage('Weekly import started.', false);
            await refresh(false);
        } catch (e) {
            setMessage(e.message || 'Could not start weekly import.', true);
            console.warn('[WeeklyImport] run failed', e);
            await refresh(false);
        }
    }

    const api = {
        load: load,
        save: save,
        runNow: runNow,
        refresh: refresh
    };

    JMedia.WeeklyImport = api;
    window.WeeklyImportUI = api;
})(window);
