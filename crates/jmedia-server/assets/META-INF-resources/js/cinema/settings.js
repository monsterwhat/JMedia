// Cinema view: Settings modal, auto-skip toggles, account panel, profile switching.
// Split out of cinema-mode.js. Loaded by views/video.html in a fixed order;
// these are classic scripts, so they share one global scope.
function openSettingsModal() {
  document.getElementById('settings-modal-backdrop').classList.add('active');
  document.getElementById('settings-modal').classList.add('active');
  // Cinema mode scrolls the document, and on many browsers that scroller is
  // <html> rather than <body>. Lock both so the page behind the dialog cannot
  // move while the settings view is open.
  document.documentElement.classList.add('cinema-settings-open');
  document.body.classList.add('cinema-settings-open');
  // Always open on the first tab (Playback) with its panel visible; the
  // embedded settings fragment only gets an active tab after a click, which
  // left the modal blank on first open.
  switchSettingsTab('playback');
  loadSettings();
  // The full Settings page is loaded on demand, exactly like the music
  // player's settings dialog, so the video dialog exposes every section
  // (library, import, playlists, users, activity, subtitles, sync, system).
  loadEmbeddedSettings().then(buildEmbeddedSettingsTabs);
}

function closeSettingsModal() {
  document.getElementById('settings-modal-backdrop').classList.remove('active');
  document.getElementById('settings-modal').classList.remove('active');
  document.documentElement.classList.remove('cinema-settings-open');
  document.body.classList.remove('cinema-settings-open');
}

/* ============================================================
   Embedded full-settings dialog (parity with the music player)
   ============================================================ */
var _cinemaSettingsLoaded = false;
var _cinemaSettingsLoading = null;

function embeddedSettingsTabItems() {
  var items = document.querySelectorAll('#settingsSideTabs .nav-item[data-tab]');
  var visible = [];
  for (var i = 0; i < items.length; i++) {
    if (window.getComputedStyle(items[i]).display === 'none') continue;
    visible.push(items[i]);
  }
  return visible;
}

function buildEmbeddedSettingsTabs() {
  var nav = document.getElementById('cinemaSettingsNav');
  if (!nav) return;

  var items = embeddedSettingsTabItems();
  var ids = [];
  for (var i = 0; i < items.length; i++) ids.push(items[i].getAttribute('data-tab'));
  var signature = ids.join('|');

  if (nav.dataset.embeddedSignature === signature) {
    syncEmbeddedTabState();
    return;
  }

  nav.querySelectorAll('.cinema-settings-tab[data-generated="1"]').forEach(function(btn) {
    btn.remove();
  });

  items.forEach(function(item) {
    var tab = item.getAttribute('data-tab');
    if (!tab) return;
    var btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'cinema-settings-tab cinema-settings-nav-item';
    btn.setAttribute('data-tab', tab);
    btn.setAttribute('data-generated', '1');
    btn.setAttribute('data-click', 'switchSettingsTab:' + tab);

    var icon = item.querySelector('i');
    if (icon) btn.appendChild(icon.cloneNode(true));

    var label = item.querySelector('span');
    var span = document.createElement('span');
    span.textContent = (label ? label.textContent : item.textContent || '').trim();
    btn.appendChild(span);

    nav.appendChild(btn);
  });

  nav.dataset.embeddedSignature = signature;
  syncEmbeddedTabState();
}

function syncEmbeddedTabState() {
  var embed = document.getElementById('settings-panel-embed');
  var embedActive = !!(embed && embed.classList.contains('active'));
  var active = document.querySelector('#settingsSideTabs .nav-item.active');
  var activeTab = active ? active.getAttribute('data-tab') : null;
  document.querySelectorAll('#cinemaSettingsNav .cinema-settings-tab[data-generated="1"]').forEach(function(btn) {
    btn.classList.toggle('active', embedActive && btn.getAttribute('data-tab') === activeTab);
  });
}

function loadEmbeddedSettings() {
  if (_cinemaSettingsLoaded) return Promise.resolve();
  if (_cinemaSettingsLoading) return _cinemaSettingsLoading;

  var content = document.getElementById('cinemaSettingsContent');
  if (!content) {
    console.warn('[Cinema] embedded settings container is missing');
    return Promise.resolve();
  }

  var loading = document.getElementById('cinemaSettingsLoading');
  if (loading) loading.style.display = '';

  _cinemaSettingsLoading = fetch('/views/settings.html?v=12', { credentials: 'same-origin' })
    .then(function(res) {
      if (!res.ok) throw new Error('HTTP ' + res.status);
      return res.text();
    })
    .then(function(html) {
      content.innerHTML = html;
      if (loading) loading.style.display = 'none';

      var init = (window.JMedia && window.JMedia.Settings && window.JMedia.Settings.initSettingsView)
        || window.initSettingsView;
      var initPromise = typeof init === 'function'
        ? Promise.resolve(init.call(window.JMedia ? window.JMedia.Settings : null))
        : Promise.resolve();

      return initPromise
        .catch(function(e) {
          console.error('[Cinema] initSettingsView failed:', e);
        })
        .then(function() {
          if (typeof window.initVideoSettingsView === 'function') {
            try {
              window.initVideoSettingsView();
            } catch (e) {
              console.error('[Cinema] initVideoSettingsView failed:', e);
            }
          }
          _cinemaSettingsLoaded = true;
          buildEmbeddedSettingsTabs();
        });
    })
    .catch(function(e) {
      console.error('[Cinema] failed to load embedded settings:', e);
      if (loading) loading.style.display = 'none';
      content.innerHTML = '<div class="cinema-settings-error">Failed to load settings.'
        + ' <button type="button" class="cinema-settings-retry" data-click="reloadEmbeddedSettings">Retry</button></div>';
    })
    .then(function() {
      _cinemaSettingsLoading = null;
    });

  return _cinemaSettingsLoading;
}

function reloadEmbeddedSettings() {
  _cinemaSettingsLoaded = false;
  _cinemaSettingsLoading = null;
  var content = document.getElementById('cinemaSettingsContent');
  if (content) content.innerHTML = '';
  loadEmbeddedSettings().then(buildEmbeddedSettingsTabs);
}

function activateEmbeddedTab(tabName) {
  var item = document.querySelector('#settingsSideTabs .nav-item[data-tab="' + tabName + '"]');
  if (!item) {
    console.warn('[Cinema] settings tab is missing:', tabName);
    return;
  }
  item.click(); // Settings.js switches the .tab-pane and runs its loader
  document.querySelectorAll('.cinema-settings-panel').forEach(function(p) { p.classList.remove('active'); });
  var embed = document.getElementById('settings-panel-embed');
  if (embed) embed.classList.add('active');
  syncEmbeddedTabState();
}

function switchSettingsTab(tabName) {
  var sharedItem = document.querySelector('#settingsSideTabs .nav-item[data-tab="' + tabName + '"]');
  document.querySelectorAll('.cinema-settings-tab').forEach(t => t.classList.remove('active'));
  document.querySelectorAll('.cinema-settings-panel').forEach(p => p.classList.remove('active'));

  if (sharedItem) {
    var tabBtn = document.querySelector('#cinemaSettingsNav .cinema-settings-tab[data-tab="' + tabName + '"]');
    var embed = document.getElementById('settings-panel-embed');
    if (tabBtn) tabBtn.classList.add('active');
    if (embed) embed.classList.add('active');
    loadEmbeddedSettings().then(function() { activateEmbeddedTab(tabName); });
    return;
  }

  const tab = document.querySelector(`.cinema-settings-tab[data-tab="${tabName}"]`);
  const panel = document.getElementById(`settings-panel-${tabName}`);
  if (tab) tab.classList.add('active');
  if (panel) panel.classList.add('active');
  if (tabName === 'account') {
    loadAccountPanel();
  }
}


function updateCrossfadeDisplay(value) {
  const display = document.getElementById('crossfade-value');
  if (display) display.textContent = `${value}s`;
  localStorage.setItem('video-crossfade', value);
  saveSettingsDebounced();
}

function toggleAutoSkip(type, el) {
  el.classList.toggle('active');
  saveSettingsDebounced();
}

var _saveSettingsTimer;
function saveSettingsDebounced() {
  clearTimeout(_saveSettingsTimer);
  _saveSettingsTimer = setTimeout(saveSettings, 500);
}

function saveSettings() {
  const skipIntro = document.getElementById('skip-intro-toggle')?.classList.contains('active') || false;
  const skipRecap = document.getElementById('skip-recap-toggle')?.classList.contains('active') || false;
  const skipOutro = document.getElementById('skip-outro-toggle')?.classList.contains('active') || false;
  const profileId = localStorage.getItem('activeProfileId');

  fetch(`/api/settings/${profileId}/auto-skip`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      autoSkipIntro: skipIntro,
      autoSkipRecap: skipRecap,
      autoSkipOutro: skipOutro
    })
  }).catch((e) => console.warn('[cinema] auto-skip preference save failed', e));
}

async function loadSettings() {
  try {
    const profileId = localStorage.getItem('activeProfileId');
    const playbackData = await fetchJSON(`/api/settings/${profileId}`);
    if (playbackData) {
      const toggles = { autoSkipIntro: 'skip-intro-toggle', autoSkipRecap: 'skip-recap-toggle', autoSkipOutro: 'skip-outro-toggle' };
      for (const [key, id] of Object.entries(toggles)) {
        const toggle = document.getElementById(id);
        if (toggle && playbackData[key] !== undefined) {
          toggle.classList.toggle('active', !!playbackData[key]);
        }
      }
    }
  } catch (e) {
    console.warn('[cinema] failed to load playback settings; keeping UI defaults', e);
  }

  const savedCrossfade = localStorage.getItem('video-crossfade');
  if (savedCrossfade !== null) {
    const slider = document.getElementById('crossfade-slider');
    if (slider) {
      slider.value = savedCrossfade;
      updateCrossfadeDisplay(parseInt(savedCrossfade, 10));
    }
  }

  try {
    // /api/update/version always reports the built version; /api/update/latest
    // depends on the GitHub release lookup and can return currentVersion: null
    // when offline or when no stable release is found.
    const verData = (await fetchJSON('/api/update/version'))
      || (await fetchJSON('/api/update/latest'));
    const version = verData && (verData.currentVersion || verData.version);
    const verEl = document.getElementById('cinema-version');
    if (verEl) verEl.textContent = version ? ('v' + version) : 'unknown';
  } catch (e) {
    const verEl = document.getElementById('cinema-version');
    if (verEl) verEl.textContent = 'unknown';
  }
}

// ============================================================
// Profile Management
// ============================================================
async function loadAccountPanel() {
  const list = document.getElementById('profile-list');
  if (!list) return;
  try {
    const res = await fetch('/api/profiles');
    const profiles = await res.json();
    const curRes = await fetch('/api/profiles/current');
    const cur = await curRes.json();
    list.innerHTML = profiles.map(p => `
      <div class="account-profile-item${cur.id === p.id ? ' active' : ''}" onclick="switchProfile(${p.id})">
        <span class="profile-name">${p.name}</span>
        ${p.isMainProfile ? '<span class="profile-badge main">Main</span>' : ''}
        ${cur.id === p.id ? '<span class="profile-badge current">Current</span>' : ''}
      </div>
    `).join('');
  } catch (e) {
    list.innerHTML = '<span style="color:var(--cinema-text-dim);font-size:0.75rem;">Failed to load profiles</span>';
  }
}

function switchProfile(profileId) {
  localStorage.setItem('activeProfileId', profileId);
  window.globalActiveProfileId = profileId;
  fetch(`/api/profiles/switch/${profileId}`, { method: 'POST' })
    .then(() => {
      document.body.dispatchEvent(new Event('profileSwitched'));
      window.location.reload();
    })
    .catch(e => console.error('Error switching profile:', e));
}

function createProfile() {
  const input = document.getElementById('create-profile-input');
  if (!input) return;
  const name = input.value.trim();
  if (!name) return;
  fetch('/api/profiles', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: name })
  })
  .then(response => {
    if (response.ok) {
      input.value = '';
      loadAccountPanel();
    }
  })
  .catch(e => console.error('Error creating profile:', e));
}
