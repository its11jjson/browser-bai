import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

const panel = document.body.dataset.panel;
const $ = (id) => document.getElementById(id);

function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
  }[c]));
}

/* search engines must match the Rust `SEARCH_ENGINES` table in tabs.rs */
const SEARCH_ENGINES = {
  google: { label: 'Google', base: 'https://www.google.com/search?q=' },
  duckduckgo: { label: 'DuckDuckGo', base: 'https://duckduckgo.com/?q=' },
  bing: { label: 'Bing', base: 'https://www.bing.com/search?q=' },
  brave: { label: 'Brave', base: 'https://search.brave.com/search?q=' }
};
const DEFAULT_HOMEPAGE = 'https://www.google.com';

function normalizeUrl(input, engine) {
  const t = input.trim();
  if (!t) return null;
  if (/^https?:\/\//i.test(t) || /^about:/i.test(t) || /^file:/i.test(t)) return t;
  if (!t.includes(' ') && (t.includes('.') || t.toLowerCase().startsWith('localhost'))) return 'https://' + t;
  const eng = SEARCH_ENGINES[engine] || SEARCH_ENGINES.google;
  return eng.base + encodeURIComponent(t);
}

function toast(msg, ms = 4000) {
  const bar = $('statusbar');
  if (!bar) return;
  bar.textContent = msg;
  bar.classList.remove('hidden');
  clearTimeout(bar._t);
  bar._t = setTimeout(() => bar.classList.add('hidden'), ms);
}

/* ================= panel: history ================= */
if (panel === 'history') {
  let items = [];
  async function load() {
    items = await invoke('history_list', { limit: 500 });
    render(items);
  }
  function render(list) {
    $('histList').innerHTML = list.map((h) => `
      <div class="hist-item" data-url="${esc(h.url)}">
        <span class="t">${esc(h.title || h.url)}</span>
        <span class="u">${esc(h.url)}</span>
        <span class="d">${esc(new Date(h.visited_at * 1000).toLocaleString())}</span>
      </div>`).join('') || '<div class="hist-item">No history yet</div>';
  }
  $('histSearch').addEventListener('input', (e) => {
    const q = e.target.value.toLowerCase();
    render(items.filter((h) => (h.url + ' ' + (h.title || '')).toLowerCase().includes(q)));
  });
  $('histList').addEventListener('click', (e) => {
    const item = e.target.closest('.hist-item');
    if (item?.dataset.url) invoke('open_in_main', { url: item.dataset.url });
  });
  $('histClearBtn').addEventListener('click', async () => {
    await invoke('history_clear');
    load();
  });
  $('histImportChromeBtn').addEventListener('click', async () => {
    const btn = $('histImportChromeBtn');
    btn.disabled = true;
    btn.textContent = 'Importing…';
    try {
      const r = await invoke('import_chrome_history', { profile: null });
      await load();
      toast(`Imported ${r.imported} Chrome history entries (${r.skipped} already present)`);
    } catch (err) {
      toast('Import failed: ' + err);
    } finally {
      btn.disabled = false;
      btn.textContent = 'Import from Chrome';
    }
  });
  listen('history-updated', () => load());
  load();
}

/* ================= panel: downloads ================= */
if (panel === 'downloads') {
  async function load() {
    const items = await invoke('downloads_list', { limit: 200 });
    render(items);
  }
  function render(list) {
    $('dlList').innerHTML = list.map((d) => {
      const done = d.status === 'completed';
      const failed = d.status === 'failed';
      const cls = failed ? 'failed' : done ? 'completed' : '';
      const date = new Date((d.finished_at || d.started_at) * 1000).toLocaleString();
      const actions = done || failed
        ? `<button data-open="${esc(d.path)}" ${d.path ? '' : 'disabled'}>Open file</button>
           <button data-show="${esc(d.path)}" ${d.path ? '' : 'disabled'}>Show in folder</button>`
        : '<span class="hint">Downloading…</span>';
      return `
      <div class="dl-item">
        <div class="t">
          <span class="n">${esc(d.filename || d.url)}</span>
          <span class="u">${esc(d.url)}</span>
        </div>
        <span class="s ${cls}">${esc(d.status)}</span>
        <span class="d">${esc(date)}</span>
        ${actions}
      </div>`;
    }).join('') || '<div class="dl-item">No downloads recorded</div>';
  }
  $('dlList').addEventListener('click', async (e) => {
    const open = e.target.closest('[data-open]');
    const show = e.target.closest('[data-show]');
    try {
      if (open) await invoke('open_file', { path: open.dataset.open });
      else if (show) await invoke('show_in_folder', { path: show.dataset.show });
    } catch (err) { toast('Failed: ' + err); }
  });
  $('dlClearBtn').addEventListener('click', async () => {
    await invoke('downloads_clear');
    load();
  });
  // live updates while the panel is open
  listen('download-started', () => load());
  listen('download-finished', () => load());
  load();
}

/* ================= panel: suggestions ================= */
if (panel === 'suggestions') {
  const popupLabel = await invoke('window_label');
  const popupTarget = { target: popupLabel };
  let items = [];
  let selected = -1;

  function render() {
    $('sugList').innerHTML = items.map((item, i) => {
      const ico = item.kind === 'bookmark' ? '\u2605' : item.kind === 'search' ? '\u2315' : '\u25cb';
      const urlText = item.kind === 'search' ? '' : `<span class="url">${esc(item.url)}</span>`;
      return `
        <div class="sug-item ${esc(item.kind)} ${i === selected ? 'selected' : ''}" data-idx="${i}" role="option">
          <span class="ico">${ico}</span>
          <span class="title">${esc(item.title || item.url)}</span>
          ${urlText}
        </div>`;
    }).join('');
  }

  $('sugList').addEventListener('mousedown', (e) => {
    e.preventDefault();
    const el = e.target.closest('.sug-item');
    if (!el) return;
    const item = items[Number(el.dataset.idx)];
    if (item?.url) {
      invoke('suggestions_pick', { url: item.url, newTab: e.altKey || e.button === 1 });
    }
  });

  listen('suggestions-data', (e) => {
    items = Array.isArray(e.payload?.items) ? e.payload.items : [];
    selected = typeof e.payload?.selected === 'number' ? e.payload.selected : -1;
    render();
  }, popupTarget);

  listen('suggestions-select', (e) => {
    selected = typeof e.payload?.selected === 'number' ? e.payload.selected : -1;
    $('sugList').querySelectorAll('.sug-item').forEach((el, i) => {
      el.classList.toggle('selected', i === selected);
    });
  }, popupTarget);

  const init = await invoke('suggestions_get');
  if (init && Array.isArray(init.items)) {
    items = init.items;
    selected = typeof init.selected === 'number' ? init.selected : -1;
    render();
  }
}

/* ================= panel: settings ================= */
if (panel === 'settings') {
  async function refreshAccount() {
    const status = await invoke('oauth_status');
    const el = $('accountStatus');
    if (status) {
      el.textContent = `Signed in as ${status.name || status.email}`;
      el.classList.add('signed');
      $('signoutBtn').classList.remove('hidden');
    } else {
      el.textContent = 'Not signed in';
      el.classList.remove('signed');
      $('signoutBtn').classList.add('hidden');
    }
  }
  async function refreshBlocks() {
    const hosts = await invoke('site_block_list');
    $('blockList').innerHTML = hosts.map((h) => `
      <div class="bm-item"><span class="t">${esc(h)}</span>
      <button data-host="${esc(h)}" class="unblock">Unblock</button></div>`).join('')
      || '<div class="bm-item">No blocked sites</div>';
  }

  $('clientId').value = (await invoke('setting_get', { key: 'google_client_id' })) || '';
  $('clientSecret').value = (await invoke('oauth_get_client_secret')) || '';

  // browsing preferences (search engine + homepage)
  const savedEngine = (await invoke('setting_get', { key: 'search_engine' })) || 'google';
  $('searchEngine').value = SEARCH_ENGINES[savedEngine] ? savedEngine : 'google';
  $('homepage').value = (await invoke('setting_get', { key: 'homepage' })) || DEFAULT_HOMEPAGE;
  $('saveBrowsing').addEventListener('click', async () => {
    const engine = SEARCH_ENGINES[$('searchEngine').value] ? $('searchEngine').value : 'google';
    let home = $('homepage').value.trim() || DEFAULT_HOMEPAGE;
    if (!/^https?:\/\//i.test(home)) home = 'https://' + home;
    await invoke('setting_set', { key: 'search_engine', value: engine });
    await invoke('setting_set', { key: 'homepage', value: home });
    toast('Browsing preferences saved');
  });

  $('saveClientId').addEventListener('click', async () => {
    await invoke('setting_set', { key: 'google_client_id', value: $('clientId').value.trim() });
    toast('Client ID saved');
  });
  $('saveClientSecret').addEventListener('click', async () => {
    await invoke('oauth_set_client_secret', { secret: $('clientSecret').value.trim() });
    toast('Client secret saved');
  });
  $('signinBtn').addEventListener('click', async () => {
    const cid = $('clientId').value.trim() || (await invoke('setting_get', { key: 'google_client_id' }));
    if (!cid) { toast('Set your Google OAuth client ID first'); return; }
    await invoke('setting_set', { key: 'google_client_id', value: cid });
    try {
      await invoke('oauth_start', { clientId: cid });
      toast('Sign-in opened in your default browser');
    } catch (e) { toast('Sign-in failed: ' + e); }
  });
  $('signoutBtn').addEventListener('click', async () => {
    try {
      await invoke('oauth_signout');
      refreshAccount();
      toast('Signed out of Google');
    } catch (e) { toast('Sign-out failed: ' + e); }
  });
  listen('google-signed-in', () => { refreshAccount(); toast('Signed in with Google'); });
  listen('google-cancelled', () => toast('Google sign-in cancelled'));
  listen('google-error', (e) => toast('Google sign-in failed: ' + e.payload));
  $('pushBtn').addEventListener('click', async () => {
    $('backupStatus').textContent = 'Backing up...';
    try {
      const r = await invoke('backup_push');
      $('backupStatus').textContent = `Backed up ${r.bookmarks} bookmarks and ${r.history} history entries.`;
    } catch (e) { $('backupStatus').textContent = 'Backup failed: ' + e; }
  });
  $('pullBtn').addEventListener('click', async () => {
    $('backupStatus').textContent = 'Restoring...';
    try {
      const r = await invoke('backup_pull');
      $('backupStatus').textContent = `Restored ${r.bookmarks} bookmarks and ${r.history} history entries.`;
    } catch (e) { $('backupStatus').textContent = 'Restore failed: ' + e; }
  });
  $('blockAdd').addEventListener('click', async () => {
    const h = $('blockHost').value.trim().toLowerCase().replace(/^https?:\/\//, '').replace(/\/.*$/, '');
    if (h) { await invoke('site_block_add', { host: h }); $('blockHost').value = ''; refreshBlocks(); }
  });
  $('blockList').addEventListener('click', async (e) => {
    const btn = e.target.closest('.unblock');
    if (btn) { await invoke('site_block_remove', { host: btn.dataset.host }); refreshBlocks(); }
  });
  async function refreshChromeProfiles() {
    const sel = $('chromeProfile');
    const btn = $('importChromeHistoryBtn');
    try {
      const profiles = await invoke('chrome_profiles');
      if (profiles.length) {
        sel.innerHTML = profiles.map((p) => {
          const label = p.name && p.name !== p.dir ? `${p.name} (${p.dir})` : p.dir;
          return `<option value="${esc(p.dir)}">${esc(label)}</option>`;
        }).join('');
        btn.disabled = false;
      } else {
        sel.innerHTML = '<option value="">No Chrome profiles found</option>';
        btn.disabled = true;
      }
    } catch {
      sel.innerHTML = '<option value="">Could not detect Chrome profiles</option>';
      btn.disabled = true;
    }
  }
  $('importChromeHistoryBtn').addEventListener('click', async () => {
    const btn = $('importChromeHistoryBtn');
    const profile = $('chromeProfile').value || null;
    btn.disabled = true;
    $('importStatus').textContent = 'Importing from Chrome…';
    try {
      const r = await invoke('import_chrome_history', { profile });
      const msg = `Imported ${r.imported} entries from ${r.profile} (${r.skipped} skipped).`;
      $('importStatus').textContent = msg;
      toast(msg);
    } catch (err) {
      $('importStatus').textContent = 'Import failed: ' + err;
      toast('Import failed: ' + err);
    } finally {
      btn.disabled = !$('chromeProfile').value;
    }
  });
  $('clearHistoryBtn').addEventListener('click', async () => {
    await invoke('history_clear');
    toast('History cleared');
  });

  refreshAccount();
  refreshBlocks();
  refreshChromeProfiles();
}

/* ================= browser window ================= */
if (panel === 'browser') {
  const winLabel = await invoke('window_label');
  const winTarget = { target: winLabel };
  const tabs = [];            // {label, title, url}
  const zooms = new Map();    // label -> factor
  const closingTabs = new Set();
  let activeLabel = null;
  let pollTimer = null;
  let bookmarksCache = [];    // cached bookmark_list() rows for the smart star

  // browsing preferences (search engine + homepage), refreshed on startup
  let searchEngine = 'google';
  let homepage = DEFAULT_HOMEPAGE;

  // chrome layout state (Ctrl+Shift+B toggles the bookmark bar; the Find bar
  // temporarily takes its slot). Suggestions render in a floating popup window
  // overlapping the webpage, so child tab webviews never move.
  let bmVisible = true;
  let findOpen = false;
  let suggestItems = [];
  let suggestIdx = -1;
  let suggestSeq = 0;
  let suggestOpen = false;
  let addressSelectAllOnUp = false;
  let suppressSuggestOnFocus = false;

  async function applyChrome() {
    try { await invoke('chrome_set_metrics', { bookmarks: bmVisible, find: findOpen }); }
    catch { /* window may be closing */ }
    // with both the bookmark bar and Find bar hidden the chrome shrinks to
    // 78px; move the toast strip up (styles.css .chrome-compact) so it stays visible
    document.body.classList.toggle('chrome-compact', !bmVisible && !findOpen);
  }

  function focusAddress() {
    $('address').focus();
    $('address').select();
  }

  function looksLikeDirectUrl(text) {
    const t = text.trim();
    if (!t) return false;
    if (/^https?:\/\//i.test(t) || /^about:/i.test(t) || /^file:/i.test(t)) return true;
    return !t.includes(' ') && (t.includes('.') || t.toLowerCase().startsWith('localhost'));
  }

  function closeSuggestions() {
    suggestSeq++;
    suggestItems = [];
    suggestIdx = -1;
    if (suggestOpen) {
      suggestOpen = false;
      invoke('suggestions_hide');
    }
  }

  function showSuggestions() {
    if (!suggestItems.length) {
      closeSuggestions();
      return;
    }
    const r = $('address').getBoundingClientRect();
    suggestOpen = true;
    invoke('suggestions_show', {
      x: r.left,
      y: r.bottom + 4,
      width: r.width,
      items: suggestItems,
      selected: suggestIdx
    });
  }

  async function openSuggestions(query) {
    const seq = ++suggestSeq;
    const raw = (query ?? '').trim();
    let rows = [];
    try {
      rows = await invoke('address_suggestions', { query: raw, limit: 7 });
    } catch {
      return;
    }
    if (seq !== suggestSeq || document.activeElement !== $('address')) return;

    const list = [];
    const seen = new Set();
    if (raw) {
      const targetUrl = normalizeUrl(raw, searchEngine);
      const eng = SEARCH_ENGINES[searchEngine] || SEARCH_ENGINES.google;
      const isDirect = looksLikeDirectUrl(raw);
      if (targetUrl) {
        list.push({
          kind: 'search',
          url: targetUrl,
          fill: raw,
          title: isDirect ? `Go to ${raw}` : `Search ${eng.label} for "${raw}"`
        });
        seen.add(targetUrl);
      }
    }
    const maxTotal = 7;
    for (const r of rows) {
      if (list.length >= maxTotal) break;
      if (seen.has(r.url)) continue;
      seen.add(r.url);
      list.push({
        kind: r.kind,
        url: r.url,
        fill: r.url,
        title: r.title || r.url
      });
    }
    suggestItems = list;
    suggestIdx = -1;
    showSuggestions();
  }

  async function loadPrefs() {
    searchEngine = (await invoke('setting_get', { key: 'search_engine' })) || 'google';
    if (!SEARCH_ENGINES[searchEngine]) searchEngine = 'google';
    homepage = (await invoke('setting_get', { key: 'homepage' })) || DEFAULT_HOMEPAGE;
    const eng = SEARCH_ENGINES[searchEngine];
    $('address').placeholder = `Search with ${eng.label} or enter address`;
  }

  function isInternalUrl(url) {
    if (!url) return true;
    if (/^(about|tauri):/i.test(url)) return true;
    try {
      return new URL(url).hostname.toLowerCase() === 'tauri.localhost';
    } catch {
      return false;
    }
  }

  async function saveSession() {
    // only the main window owns the session record — Ctrl+N windows (win-*)
    // and incognito must never clone or overwrite "main"'s session
    if (winLabel !== 'main') return;
    const urls = tabs.map((t) => t.url).filter((u) => !isInternalUrl(u));
    await invoke('setting_set', { key: 'session_urls', value: JSON.stringify(urls) });
  }

  function renderTabs() {
    $('tabs').innerHTML = tabs.map((t) => `
      <div class="tab ${t.label === activeLabel ? 'active' : ''}" data-label="${esc(t.label)}">
        <span class="title">${esc(t.title || 'New tab')}</span>
        <button class="close" data-close="${esc(t.label)}">&times;</button>
      </div>`).join('');
    $('tabs').querySelector('.tab.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }

  async function renderBookmarks() {
    bookmarksCache = await invoke('bookmark_list');
    $('bookmarks').innerHTML = bookmarksCache.map((b) => `
      <span class="bm" data-url="${esc(b.url)}" title="${esc(b.url)}">${esc(b.title || b.url)}<span class="x" data-del="${b.id}">&times;</span></span>`).join('');
    updateStar();
  }

  /* smart star: filled ★ when the active tab's URL is bookmarked */
  async function updateStar() {
    const btn = $('starBtn');
    let url = '';
    if (activeLabel) {
      const t = tabs.find((t) => t.label === activeLabel);
      if (t?.url && !isInternalUrl(t.url)) url = t.url;
    }
    const marked = !!url && bookmarksCache.some((b) => b.url === url);
    btn.textContent = marked ? '\u2605' : '\u2606'; // ★ / ☆
    btn.title = marked ? 'Remove bookmark (Ctrl+D)' : 'Bookmark this page (Ctrl+D)';
  }

  async function toggleStar() {
    if (!activeLabel) return;
    const s = await invoke('tab_state', { label: activeLabel });
    if (!s.url || isInternalUrl(s.url)) return;
    const added = await invoke('bookmark_toggle', { url: s.url, title: s.title });
    await renderBookmarks();
    toast(added ? 'Bookmarked' : 'Bookmark removed');
  }

  async function newTab(url) {
    let label;
    try {
      label = await invoke('tab_new', { url: url || null });
    } catch (err) {
      toast('Could not open tab: ' + err);
      return null;
    }
    // the tab-added event may already have added it; avoid duplicates
    if (!tabs.some((t) => t.label === label)) {
      tabs.push({ label, title: '', url: url || '' });
    }
    activeLabel = label;
    renderTabs();
    updateAddress(url || '', true);
    if (!url) focusAddress();
    updateZoomUi();
    updateStar();
    saveSession();
    return label;
  }

  async function closeTab(label) {
    if (closingTabs.has(label)) return;
    const idx = tabs.findIndex((t) => t.label === label);
    if (idx < 0) return;
    closingTabs.add(label);
    try {
      await invoke('tab_close', { label });
      const curIdx = tabs.findIndex((t) => t.label === label);
      if (curIdx >= 0) tabs.splice(curIdx, 1);
      zooms.delete(label);
      if (!tabs.length) {
        activeLabel = null;
        await saveSession();
        await invoke('window_close');
        return;
      }
      if (activeLabel === label) {
        const next = tabs[Math.min(curIdx >= 0 ? curIdx : idx, tabs.length - 1)];
        activeLabel = next.label;
        await invoke('tab_activate', { label: next.label });
        updateAddress(next.url, true);
        updateZoomUi();
      }
      renderTabs();
      updateStar();
      saveSession();
    } finally {
      closingTabs.delete(label);
    }
  }

  async function activateTab(label) {
    activeLabel = label;
    await invoke('tab_activate', { label });
    const t = tabs.find((t) => t.label === label);
    updateAddress(t ? t.url : '', true);
    renderTabs();
    updateZoomUi();
    updateStar();
  }

  function updateAddress(url, force = false) {
    if (document.activeElement === $('address') && !force) return;
    $('address').value = url && !isInternalUrl(url) ? url : '';
  }

  function updateZoomUi() {
    const z = zooms.get(activeLabel) || 1;
    $('zoomVal').textContent = Math.round(z * 100) + '%';
  }

  async function currentUrl() {
    if (!activeLabel) return null;
    const s = await invoke('tab_state', { label: activeLabel });
    const t = tabs.find((t) => t.label === activeLabel);
    if (t) { t.url = s.url; t.title = s.title; }
    return s.url;
  }

  /* navigate the active tab, keeping the session record in sync */
  async function navigateActive(url) {
    if (!activeLabel || !url) return;
    await invoke('tab_navigate', { label: activeLabel, url });
    const t = tabs.find((t) => t.label === activeLabel);
    if (t) t.url = url;
    saveSession();
  }

  async function goHome() {
    await navigateActive(homepage);
  }

  /* Ctrl+Shift+B: toggle the bookmark bar and resize that window's child
     tab webviews (Rust moves them to y = 78 when hidden, y = 106 when shown) */
  async function toggleBookmarksBar() {
    bmVisible = !bmVisible;
    $('bookmarks').classList.toggle('hidden', !bmVisible || findOpen);
    applyChrome();
  }

  /* events from Rust */
  listen('tab-title', (e) => {
    const t = tabs.find((t) => t.label === e.payload.label);
    if (t) { t.title = e.payload.title; renderTabs(); }
  });

  // tabs created elsewhere (e.g. history panel opening into main)
  listen('tab-added', (e) => {
    const { label, url } = e.payload || {};
    if (!label || tabs.some((t) => t.label === label)) return;
    tabs.push({ label, title: '', url: url || '' });
    activeLabel = label;
    renderTabs();
    updateAddress(url || '', true);
    if (!url) focusAddress();
    updateZoomUi();
    updateStar();
    saveSession();
  }, winTarget);

  // target="_blank", window.open(), and middle-clicked links from webpages
  listen('open-new-tab', (e) => {
    if (e.payload?.url) newTab(e.payload.url);
  }, winTarget);

  /* keyboard shortcuts forwarded from inside a webpage (the injected
     interceptor navigates to the shortcut scheme; Rust cancels it and
     emits "page-shortcut" here). Same actions as the chrome keydown
     handler below. */
  async function handleShortcut(action) {
    switch (action) {
      case 'tab-new': newTab(null); break;
      case 'tab-close': if (activeLabel) closeTab(activeLabel); break;
      case 'tab-reopen': {
        // Rust pops this window's closed-tab stack; adopt the returned tab
        const r = await invoke('tabs_reopen', { window: winLabel });
        if (r && r.label && !tabs.some((t) => t.label === r.label)) {
          tabs.push({ label: r.label, title: r.title || '', url: r.url || '' });
        }
        if (r && r.label) {
          await activateTab(r.label);
          saveSession();
        }
        break;
      }
      case 'window-new': invoke('open_window'); break;
      case 'window-incognito': invoke('open_incognito'); break;
      case 'addr': focusAddress(); break;
      case 'find': setFind(true); break; // Chrome always opens Find on Ctrl+F
      case 'find-next':
        if ($('findbar').classList.contains('hidden')) setFind(true);
        doFind(false);
        break;
      case 'find-prev':
        if ($('findbar').classList.contains('hidden')) setFind(true);
        doFind(true);
        break;
      case 'bookmark': toggleStar(); break;
      case 'toggle-bookmarks': toggleBookmarksBar(); break;
      case 'zoom-in': setZoom(0.1); break;
      case 'zoom-out': setZoom(-0.1); break;
      case 'zoom-reset': setZoom(1 - (zooms.get(activeLabel) || 1)); break;
      case 'reload': if (activeLabel) invoke('tab_reload', { label: activeLabel }); break;
      case 'reload-hard':
        // cache-busting reload: fetch the document with cache: 'reload' to
        // repopulate the HTTP cache, then hard-reload from it
        if (activeLabel) invoke('tab_eval', { label: activeLabel, js: 'fetch(location.href, { cache: \'reload\' }).finally(() => location.reload());' });
        break;
      case 'back': if (activeLabel) invoke('tab_eval', { label: activeLabel, js: 'history.go(-1);' }); break;
      case 'fwd': if (activeLabel) invoke('tab_eval', { label: activeLabel, js: 'history.go(1);' }); break;
      case 'home': goHome(); break;
      case 'fullscreen': invoke('window_toggle_fullscreen'); break;
      case 'panel-history': invoke('open_panel', { kind: 'history' }); break;
      case 'panel-downloads': invoke('open_panel', { kind: 'downloads' }); break;
      case 'panel-settings': invoke('open_panel', { kind: 'settings' }); break;
      case 'tab-next': case 'tab-prev': {
        if (!tabs.length) break;
        const dir = action === 'tab-next' ? 1 : -1;
        const idx = tabs.findIndex((t) => t.label === activeLabel);
        const next = tabs[(idx + dir + tabs.length) % tabs.length];
        activateTab(next.label);
        break;
      }
      default:
        if (/^tab-[1-9]$/.test(action)) {
          // Rust resolves the digit (9 = last tab) against this window's order
          const r = await invoke('tabs_jump', { window: winLabel, digit: Number(action.slice(4)) });
          if (r && tabs.some((t) => t.label === r)) await activateTab(r);
        }
    }
  }
  listen('page-shortcut', (e) => handleShortcut(e.payload?.action), winTarget);

  // native menu clicks routed here from the Rust menu handler
  listen('menu-action', async (e) => {
    const id = e.payload?.id || '';
    if (id.startsWith('bm|')) {
      const url = e.payload.url;
      if (url) invoke('tab_new', { url });
      return;
    }
    if (!id.startsWith('act|')) return;
    const action = id.split('|')[1];
    switch (action) {
      case 'history': invoke('open_panel', { kind: 'history' }); break;
      case 'downloads-panel': invoke('open_panel', { kind: 'downloads' }); break;
      case 'downloads': invoke('open_downloads_folder'); break;
      case 'signin': invoke('open_panel', { kind: 'settings' }); break;
      case 'signout':
        await invoke('oauth_signout');
        refreshMenuAuth();
        toast('Signed out of Google');
        break;
      case 'backup-push': {
        toast('Backing up to Google Drive…');
        try {
          const r = await invoke('backup_push');
          toast(`Backed up ${r.bookmarks} bookmarks, ${r.history} history entries`);
        } catch (err) { toast('Backup failed: ' + err); }
        break;
      }
      case 'backup-pull': {
        toast('Restoring from Google Drive…');
        try {
          const r = await invoke('backup_pull');
          toast(`Restored ${r.bookmarks} bookmarks, ${r.history} history entries`);
        } catch (err) { toast('Restore failed: ' + err); }
        break;
      }
      case 'block-site': {
        const url = await currentUrl();
        if (url) {
          try {
            const host = new URL(url).hostname;
            await invoke('site_block_add', { host });
            toast('Blocked ' + host);
          } catch { }
        }
        break;
      }
      case 'clear-tab':
        if (activeLabel) {
          await invoke('tab_clear_data', { label: activeLabel });
          toast("Tab's site data cleared");
        }
        break;
      case 'clear-history':
        await invoke('history_clear');
        toast('History cleared');
        break;
    }
  }, winTarget);

  listen('download-started', (e) => toast('Downloading ' + e.payload.url));
  listen('download-finished', (e) => {
    toast(e.payload.success ? 'Downloaded to ' + e.payload.path : 'Download failed: ' + e.payload.url, 6000);
  });
  listen('google-signed-in', () => { toast('Signed in with Google'); refreshMenuAuth(); });
  listen('google-cancelled', () => toast('Google sign-in cancelled'));
  listen('google-error', (e) => toast('Google sign-in failed: ' + e.payload));
  // a restore may have added bookmarks (e.g. from the settings panel)
  listen('restore-done', () => renderBookmarks());
  // live prefs: the settings panel changing search engine / homepage reloads
  // this window's preferences immediately
  listen('prefs-changed', () => loadPrefs());
  // floating suggestions popup picked an entry
  listen('suggestion-picked', async (e) => {
    const { url, newTab: inNewTab } = e.payload || {};
    if (!url) return;
    closeSuggestions();
    $('address').blur();
    if (inNewTab) await newTab(url);
    else await navigateActive(url);
  }, winTarget);

  function computeInsertIndex(localX) {
    const stripRect = $('tabstrip').getBoundingClientRect();
    const tabEls = [...$('tabs').querySelectorAll('.tab')];
    if (!tabEls.length) {
      return { index: 0, indicatorX: 6 };
    }
    const x = stripRect.left + (typeof localX === 'number' ? localX : stripRect.width);
    for (let i = 0; i < tabEls.length; i++) {
      const r = tabEls[i].getBoundingClientRect();
      if (x < r.left + r.width / 2) {
        return { index: i, indicatorX: Math.max(4, r.left - stripRect.left - 1) };
      }
    }
    const last = tabEls[tabEls.length - 1].getBoundingClientRect();
    return {
      index: tabEls.length,
      indicatorX: Math.min(stripRect.width - 6, last.right - stripRect.left + 1)
    };
  }

  function showDropIndicator(localX) {
    const { indicatorX } = computeInsertIndex(localX);
    $('tabstrip').classList.add('drag-over');
    $('tabDropIndicator').style.left = `${indicatorX}px`;
    $('tabDropIndicator').classList.remove('hidden');
  }

  function hideDropIndicator() {
    $('tabstrip').classList.remove('drag-over');
    $('tabDropIndicator').classList.add('hidden');
  }

  listen('tab-drag-indicator', (e) => {
    if (e.payload?.active) showDropIndicator(e.payload.localX);
    else hideDropIndicator();
  }, winTarget);

  listen('tab-attached', async (e) => {
    hideDropIndicator();
    const { label, url, title, zoom, localX } = e.payload || {};
    if (!label || tabs.some((t) => t.label === label)) return;
    const { index } = computeInsertIndex(localX);
    tabs.splice(index, 0, { label, title: title || '', url: url || '' });
    if (typeof zoom === 'number' && Math.abs(zoom - 1) > 0.01) zooms.set(label, zoom);
    activeLabel = label;
    renderTabs();
    updateAddress(url || '', true);
    updateZoomUi();
    updateStar();
    await invoke('tabs_reorder', { order: tabs.map((t) => t.label) });
    saveSession();
  }, winTarget);

  async function refreshMenuAuth() {
    const status = await invoke('oauth_status');
    // keep the account hint in the title of the menu button
    $('menuBtn').title = status ? `Menu — signed in as ${status.email}` : 'Menu';
  }

  /* poll active tab url/title into the address bar */
  function startPolling() {
    if (pollTimer) clearInterval(pollTimer);
    pollTimer = setInterval(async () => {
      if (!activeLabel) return;
      try {
        const s = await invoke('tab_state', { label: activeLabel });
        const t = tabs.find((t) => t.label === activeLabel);
        if (!t) return;
        if (s.url && s.url !== t.url) {
          t.url = s.url;
          if (document.activeElement !== $('address')) {
            $('address').value = isInternalUrl(s.url) ? '' : s.url;
          }
          saveSession();
          updateStar();
        }
        if (s.title && s.title !== t.title) {
          t.title = s.title;
          renderTabs();
        }
      } catch { /* tab may be closing */ }
    }, 1500);
  }

  /* navbar actions */
  $('newTabBtn').addEventListener('click', () => newTab(null));
  $('reloadBtn').addEventListener('click', () => activeLabel && invoke('tab_reload', { label: activeLabel }));
  $('homeBtn').addEventListener('click', goHome);
  $('backBtn').addEventListener('click', () => activeLabel && invoke('tab_eval', { label: activeLabel, js: 'history.go(-1);' }));
  $('fwdBtn').addEventListener('click', () => activeLabel && invoke('tab_eval', { label: activeLabel, js: 'history.go(1);' }));

  $('address').addEventListener('mousedown', () => {
    // Track click-into-unfocused-address-bar so mouseup keeps the full URL selected
    if (document.activeElement !== $('address')) {
      addressSelectAllOnUp = true;
    }
  });
  $('address').addEventListener('focus', () => {
    $('address').select();
    if (!suppressSuggestOnFocus) {
      openSuggestions('');
    }
  });
  $('address').addEventListener('mouseup', (e) => {
    if (addressSelectAllOnUp) {
      e.preventDefault();
      $('address').select();
      addressSelectAllOnUp = false;
    }
  });
  $('address').addEventListener('input', () => {
    openSuggestions($('address').value);
  });
  $('address').addEventListener('blur', () => {
    addressSelectAllOnUp = false;
    closeSuggestions();
  });

  $('address').addEventListener('keydown', async (e) => {
    if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && suggestItems.length && suggestOpen) {
      e.preventDefault();
      const dir = e.key === 'ArrowDown' ? 1 : -1;
      if (suggestIdx < 0) {
        suggestIdx = dir > 0 ? 0 : suggestItems.length - 1;
      } else {
        suggestIdx = (suggestIdx + dir + suggestItems.length) % suggestItems.length;
      }
      invoke('suggestions_select', { selected: suggestIdx });
      $('address').value = suggestItems[suggestIdx].fill || suggestItems[suggestIdx].url;
      return;
    }
    if (e.key === 'Escape' && suggestOpen) {
      e.preventDefault();
      closeSuggestions();
      const cur = tabs.find((t) => t.label === activeLabel);
      updateAddress(cur ? cur.url : '', true);
      $('address').select();
      return;
    }
    if (e.key !== 'Enter') return;
    if (suggestIdx >= 0 && suggestItems[suggestIdx] && suggestOpen) {
      const picked = suggestItems[suggestIdx];
      e.preventDefault();
      closeSuggestions();
      $('address').blur();
      if (e.altKey) await newTab(picked.url);
      else await navigateActive(picked.url);
      return;
    }
    const raw = $('address').value;
    if (e.altKey) {
      // Alt+Enter: open the URL/search in a NEW tab
      const url = normalizeUrl(raw, searchEngine);
      if (url) {
        e.preventDefault();
        closeSuggestions();
        $('address').blur();
        await invoke('tab_new', { url });
      }
      return;
    }
    if (e.ctrlKey) {
      // Ctrl+Enter: bare word "foo" completes to https://www.foo.com (Rust
      // helper is the single source of truth), then navigate in this tab
      const completed = await invoke('address_complete', { input: raw.trim() });
      const url = normalizeUrl(completed, searchEngine);
      if (url) {
        e.preventDefault();
        closeSuggestions();
        $('address').blur();
        await navigateActive(url);
      }
      return;
    }
    const url = normalizeUrl(raw, searchEngine);
    if (url) {
      e.preventDefault();
      closeSuggestions();
      $('address').blur();
      await navigateActive(url);
    }
  });

  $('starBtn').addEventListener('click', toggleStar);

  /* zoom */
  async function setZoom(delta) {
    if (!activeLabel) return;
    let z = (zooms.get(activeLabel) || 1) + delta;
    z = Math.max(0.5, Math.min(2.5, Math.round(z * 10) / 10));
    zooms.set(activeLabel, z);
    await invoke('tab_set_zoom', { label: activeLabel, factor: z });
    updateZoomUi();
  }
  $('zoomInBtn').addEventListener('click', () => setZoom(0.1));
  $('zoomOutBtn').addEventListener('click', () => setZoom(-0.1));
  $('zoomResetBtn').addEventListener('click', () => setZoom(1 - (zooms.get(activeLabel) || 1)));

  /* find strip: inline row in the top bar (takes the bookmark row's slot).
     When the bookmark bar is hidden the chrome expands 78 -> 106 px while
     Find is open so the strip stays visible, then shrinks back on close. */
  function setFind(open) {
    findOpen = open;
    $('findbar').classList.toggle('hidden', !open);
    $('bookmarks').classList.toggle('hidden', open || !bmVisible);
    applyChrome();
    if (open) { $('findInput').focus(); $('findInput').select(); }
    else focusAddress();
  }
  async function doFind(reverse) {
    if (!activeLabel) return;
    const term = $('findInput').value;
    if (!term) return;
    try {
      await invoke('tab_find', { label: activeLabel, term, reverse });
    } catch { /* tab may be closing */ }
  }
  $('findBtn').addEventListener('click', () => setFind($('findbar').classList.contains('hidden')));
  $('findCloseBtn').addEventListener('click', () => setFind(false));
  $('findNextBtn').addEventListener('click', () => doFind(false));
  $('findPrevBtn').addEventListener('click', () => doFind(true));
  $('findInput').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') doFind(e.shiftKey);
    if (e.key === 'Escape') setFind(false);
  });

  /* tab strip drag-and-drop (reorder inside window, detach to new window, dock into another window) & close */
  let dragState = null;

  function cleanupDragUi(d) {
    document.body.classList.remove('tab-dragging');
    $('tabs').querySelectorAll('.tab').forEach((el) => el.classList.remove('dragging', 'dragging-out'));
    if (d) {
      try { $('tabs').releasePointerCapture(d.pointerId); } catch { /* already released */ }
    }
  }

  function cancelTabDrag() {
    if (!dragState) return;
    const d = dragState;
    dragState = null;
    cleanupDragUi(d);
    if (d.out) invoke('tab_drag_clear');
    if (d.started && Array.isArray(d.origOrder)) {
      const byLabel = new Map(tabs.map((t) => [t.label, t]));
      const restored = d.origOrder.map((l) => byLabel.get(l)).filter(Boolean);
      for (const t of tabs) if (!restored.includes(t)) restored.push(t);
      tabs.splice(0, tabs.length, ...restored);
      renderTabs();
    }
  }

  $('tabs').addEventListener('pointerdown', (e) => {
    if (e.button !== 0 || e.target.closest('[data-close]')) return;
    const tabEl = e.target.closest('.tab');
    if (!tabEl) return;
    dragState = {
      pointerId: e.pointerId,
      label: tabEl.dataset.label,
      startX: e.clientX,
      startY: e.clientY,
      started: false,
      out: false,
      lastHoverAt: 0,
      origOrder: tabs.map((t) => t.label)
    };
    try { $('tabs').setPointerCapture(e.pointerId); } catch { /* ignore */ }
  });

  $('tabs').addEventListener('pointermove', (e) => {
    if (!dragState || e.pointerId !== dragState.pointerId) return;
    if (!dragState.started) {
      if (Math.hypot(e.clientX - dragState.startX, e.clientY - dragState.startY) < 6) return;
      dragState.started = true;
      document.body.classList.add('tab-dragging');
    }
    const isOut = e.clientY < -28 || e.clientY > 80 || e.clientX < -20 || e.clientX > window.innerWidth + 20;
    if (!isOut) {
      if (dragState.out) {
        dragState.out = false;
        invoke('tab_drag_clear');
      }
      const curIdx = tabs.findIndex((t) => t.label === dragState.label);
      if (curIdx >= 0) {
        const els = [...$('tabs').querySelectorAll('.tab')];
        let targetIdx = curIdx;
        for (let i = 0; i < els.length; i++) {
          if (els[i].dataset.label === dragState.label) continue;
          const r = els[i].getBoundingClientRect();
          const mid = r.left + r.width / 2;
          if (i < curIdx && e.clientX < mid) { targetIdx = i; break; }
          if (i > curIdx && e.clientX > mid) { targetIdx = i; }
        }
        if (targetIdx !== curIdx) {
          const [moved] = tabs.splice(curIdx, 1);
          tabs.splice(targetIdx, 0, moved);
          renderTabs();
        }
      }
    } else {
      dragState.out = true;
      const now = Date.now();
      if (now - dragState.lastHoverAt >= 35) {
        dragState.lastHoverAt = now;
        invoke('tab_drag_hover', { screenX: e.screenX, screenY: e.screenY });
      }
    }
    const draggedEl = $('tabs').querySelector(`.tab[data-label="${CSS.escape(dragState.label)}"]`);
    if (draggedEl) {
      draggedEl.classList.add('dragging');
      draggedEl.classList.toggle('dragging-out', dragState.out);
    }
  });

  $('tabs').addEventListener('pointerup', async (e) => {
    if (!dragState || e.pointerId !== dragState.pointerId) return;
    const d = dragState;
    dragState = null;
    cleanupDragUi(d);

    if (!d.started) {
      await activateTab(d.label);
      return;
    }
    if (!d.out) {
      await invoke('tabs_reorder', { order: tabs.map((t) => t.label) });
      saveSession();
      await activateTab(d.label);
      return;
    }
    let res;
    try {
      res = await invoke('tab_drag_drop', {
        label: d.label,
        zoom: zooms.get(d.label) || 1,
        soleTab: tabs.length === 1,
        screenX: e.screenX,
        screenY: e.screenY
      });
    } catch (err) {
      toast('Could not move tab: ' + err);
      return;
    }
    if (res?.action === 'attached' || res?.action === 'detached') {
      const idx = tabs.findIndex((t) => t.label === d.label);
      if (idx >= 0) tabs.splice(idx, 1);
      zooms.delete(d.label);
      if (!tabs.length) {
        activeLabel = null;
        await saveSession();
        await invoke('window_close');
        return;
      }
      if (activeLabel === d.label) {
        const next = tabs[Math.min(idx >= 0 ? idx : 0, tabs.length - 1)];
        await activateTab(next.label);
      } else {
        renderTabs();
        updateStar();
      }
      saveSession();
    }
  });

  $('tabs').addEventListener('pointercancel', (e) => {
    if (dragState && e.pointerId === dragState.pointerId) cancelTabDrag();
  });

  $('tabs').addEventListener('click', async (e) => {
    const closeBtn = e.target.closest('[data-close]');
    if (closeBtn) { e.stopPropagation(); await closeTab(closeBtn.dataset.close); }
  });
  $('tabs').addEventListener('auxclick', async (e) => {
    if (e.button !== 1) return; // middle click only
    const tabEl = e.target.closest('.tab');
    if (!tabEl) return;
    e.preventDefault();
    await closeTab(tabEl.dataset.label);
  });

  /* bookmarks bar: opens in the CURRENT window (not hardcoded "main") */
  $('bookmarks').addEventListener('click', async (e) => {
    const del = e.target.closest('[data-del]');
    if (del) { await invoke('bookmark_remove', { id: Number(del.dataset.del) }); renderBookmarks(); return; }
    const bm = e.target.closest('.bm');
    if (bm) invoke('tab_new', { url: bm.dataset.url });
  });

  /* native menu via the ⋮ button */
  $('menuBtn').addEventListener('click', async (e) => {
    const r = e.currentTarget.getBoundingClientRect();
    await invoke('show_menu', { x: r.left, y: r.bottom + 2 });
  });

  /* keyboard shortcuts (chrome focus; in-page focus is handled via
     "page-shortcut" events from the injected interceptor — both paths run
     the same handleShortcut actions, scoped to this window only).
     Page-native editing/scrolling keys (Ctrl+C/V/X/A/Z/Y, Ctrl+P, Space,
     Home/End, bare arrows) are deliberately never intercepted. */
  document.addEventListener('keydown', (e) => {
    const k = e.key.toLowerCase();
    const mod = e.ctrlKey || e.metaKey;
    if (mod) {
      if (k === 't') { e.preventDefault(); handleShortcut(e.shiftKey ? 'tab-reopen' : 'tab-new'); }
      else if (k === 'w' || k === 'f4') { e.preventDefault(); if (activeLabel) closeTab(activeLabel); }
      else if (k === 'n') { e.preventDefault(); handleShortcut(e.shiftKey ? 'window-incognito' : 'window-new'); }
      else if (k === 'l') { e.preventDefault(); focusAddress(); }
      else if (k === 'f') { e.preventDefault(); setFind(true); }
      else if (k === 'd') { e.preventDefault(); toggleStar(); }
      else if (k === 'h') { e.preventDefault(); invoke('open_panel', { kind: 'history' }); }
      else if (k === 'j') { e.preventDefault(); invoke('open_panel', { kind: 'downloads' }); }
      else if (k === ',') { e.preventDefault(); invoke('open_panel', { kind: 'settings' }); }
      else if (k === 'b' && e.shiftKey) { e.preventDefault(); toggleBookmarksBar(); }
      else if (k === 'g') { e.preventDefault(); handleShortcut(e.shiftKey ? 'find-prev' : 'find-next'); }
      else if (k === 'r' || k === 'f5') { e.preventDefault(); handleShortcut(k === 'r' && e.shiftKey ? 'reload-hard' : (k === 'f5' ? 'reload-hard' : 'reload')); }
      else if (k === '=' || k === '+') { e.preventDefault(); setZoom(0.1); }
      else if (k === '-') { e.preventDefault(); setZoom(-0.1); }
      else if (k === '0') { e.preventDefault(); setZoom(1 - (zooms.get(activeLabel) || 1)); }
      else if (k === 'tab') { e.preventDefault(); handleShortcut(e.shiftKey ? 'tab-prev' : 'tab-next'); }
      else if (k === 'pagedown' || k === 'pageup') { e.preventDefault(); handleShortcut(k === 'pagedown' ? 'tab-next' : 'tab-prev'); }
      else if (/^[1-9]$/.test(k)) { e.preventDefault(); handleShortcut('tab-' + k); }
      return;
    }
    if (e.altKey) {
      if (e.key === 'ArrowLeft') { e.preventDefault(); if (activeLabel) invoke('tab_eval', { label: activeLabel, js: 'history.go(-1);' }); }
      else if (e.key === 'ArrowRight') { e.preventDefault(); if (activeLabel) invoke('tab_eval', { label: activeLabel, js: 'history.go(1);' }); }
      else if (e.key === 'Home') { e.preventDefault(); goHome(); }
      else if (k === 'd') { e.preventDefault(); focusAddress(); } // Alt+D
      return;
    }
    if (k === 'f5' && activeLabel) { e.preventDefault(); invoke('tab_reload', { label: activeLabel }); }
    else if (k === 'f6') { e.preventDefault(); focusAddress(); }
    else if (k === 'f11') { e.preventDefault(); invoke('window_toggle_fullscreen'); }
    else if (k === 'f3') { e.preventDefault(); handleShortcut(e.shiftKey ? 'find-prev' : 'find-next'); }
    else if (k === 'escape' && dragState) { e.preventDefault(); cancelTabDrag(); }
    else if (k === 'escape' && !$('findbar').classList.contains('hidden')) { e.preventDefault(); setFind(false); }
  });

  $('incognitoBtn').addEventListener('click', () => invoke('open_incognito'));

  // Clicking back into a child WebView2 webpage blurs the chrome window:
  // close suggestions and unfocus #address so the next click selects all again.
  window.addEventListener('blur', () => {
    addressSelectAllOnUp = false;
    closeSuggestions();
    if (document.activeElement === $('address')) $('address').blur();
  });

  /* startup: restore session or open a first tab */
  await loadPrefs();
  renderBookmarks();
  refreshMenuAuth();
  let restored = false;
  // session restore is exclusive to the main window: Ctrl+N (win-*) windows
  // always open a single fresh tab instead of cloning main's session.
  // First check whether this window was torn off from a dragged tab.
  suppressSuggestOnFocus = true;
  try {
    const initialTab = await invoke('window_take_initial_tab');
    if (initialTab) {
      const label = await newTab(initialTab.url || null);
      if (label) {
        const t = tabs.find((x) => x.label === label);
        if (t && initialTab.title) { t.title = initialTab.title; renderTabs(); }
        if (typeof initialTab.zoom === 'number' && Math.abs(initialTab.zoom - 1) > 0.01) {
          zooms.set(label, initialTab.zoom);
          await invoke('tab_set_zoom', { label, factor: initialTab.zoom });
          updateZoomUi();
        }
      }
      restored = true;
    }
  } catch { }
  if (!restored && winLabel === 'main') {
    try {
      const saved = await invoke('setting_get', { key: 'session_urls' });
      if (saved) {
        const urls = JSON.parse(saved);
        if (Array.isArray(urls) && urls.length) {
          for (const u of urls) await newTab(u);
          restored = true;
        }
      }
    } catch { }
  }
  if (!restored) await newTab(null);
  suppressSuggestOnFocus = false;
  startPolling();
}