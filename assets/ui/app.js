// Plex Offline UI: vanilla JS single-page app. No external resources (works offline).
'use strict';

// ---------------- helpers ----------------
const $ = (sel, root = document) => root.querySelector(sel);

/** Create an element. attrs: class, style (object), on<event> handlers, dataset via data-*, other attributes. */
function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v === undefined || v === null || v === false) continue;
      if (k === 'class') el.className = v;
      else if (k === 'style') Object.assign(el.style, v);
      else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (k === 'value') el.value = v;
      else if (k === 'checked') el.checked = !!v;
      else if (v === true) el.setAttribute(k, '');
      else el.setAttribute(k, String(v));
    }
  }
  if (tag === 'input') {
    // Phone keyboards: digits for numbers, a search key for search boxes.
    if (el.type === 'number' && !el.hasAttribute('inputmode')) el.setAttribute('inputmode', 'numeric');
    if (el.type === 'search' && !el.hasAttribute('enterkeyhint')) el.setAttribute('enterkeyhint', 'search');
  }
  append(el, children);
  return el;
}
function append(el, children) {
  for (const c of children.flat(Infinity)) {
    if (c === undefined || c === null || c === false) continue;
    el.appendChild(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}
function clear(el) { while (el.firstChild) el.removeChild(el.firstChild); return el; }

const post = (p, body) => api(p, { method: 'POST', body: body === undefined ? {} : body });
const put = (p, body) => api(p, { method: 'PUT', body });
const del = (p) => api(p, { method: 'DELETE' });
const enc = encodeURIComponent;

function fmtBytes(n) {
  if (n === null || n === undefined) return '?';
  const u = ['B', 'KB', 'MB', 'GB', 'TB']; let i = 0; let v = n;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return (i >= 2 ? v.toFixed(1) : Math.round(v)) + ' ' + u[i];
}
function fmtDur(ms) {
  if (!ms) return '';
  const m = Math.round(ms / 60000);
  return m >= 60 ? Math.floor(m / 60) + 'h ' + (m % 60) + 'm' : m + ' min';
}
function fmtClock(ms) {
  const s = Math.floor((ms || 0) / 1000);
  const hh = Math.floor(s / 3600), mm = Math.floor((s % 3600) / 60), ss = s % 60;
  return (hh ? hh + ':' + String(mm).padStart(2, '0') : mm) + ':' + String(ss).padStart(2, '0');
}
function fmtEta(s) {
  if (!s && s !== 0) return '';
  s = Math.max(0, Math.round(s));
  if (s < 60) return s + 's';
  const m = Math.round(s / 60);
  if (m < 60) return m + 'm';
  return Math.floor(m / 60) + 'h ' + (m % 60) + 'm';
}
function fmtAgo(ms) {
  if (!ms) return 'never';
  const s = Math.round((Date.now() - ms) / 1000);
  if (s < 60) return 'just now';
  if (s < 3600) return Math.round(s / 60) + ' min ago';
  if (s < 86400) return Math.round(s / 3600) + ' h ago';
  return new Date(ms).toLocaleDateString();
}
const pad2 = (n) => String(n ?? 0).padStart(2, '0');
const epCode = (e) => 'S' + pad2(e.season_index) + 'E' + pad2(e.episode_index);

function toast(msg, level = 'info', ms = 4500, action) {
  const t = h('div', { class: 'toast ' + (level === 'error' ? 'error' : level === 'ok' ? 'ok' : ''), role: level === 'error' ? 'alert' : 'status' },
    h('span', null, msg),
    action ? h('button', { class: 'btn small', onclick: async () => { t.remove(); try { await action.fn(); } catch (e) { toastErr(e); } } }, action.label) : null);
  $('#toasts').appendChild(t);
  setTimeout(() => t.remove(), action ? Math.max(ms, 8000) : ms);
}
function toastErr(e) { toast(e && e.message ? e.message : String(e), 'error', 7000); }

/** Run an async action from a button, disabling it meanwhile. */
function act(fn, okMsg) {
  return async (ev) => {
    const b = ev && ev.currentTarget;
    if (b && b.tagName === 'BUTTON') b.disabled = true;
    try { await fn(ev); if (okMsg) toast(okMsg, 'ok'); }
    catch (e) { toastErr(e); }
    finally { if (b && b.tagName === 'BUTTON' && b.isConnected) b.disabled = false; }
  };
}

/**
 * Start playback. A file that is still downloading plays while it downloads; on mobile data with
 * "Wi-Fi only" on, the server asks once whether the rest may come over mobile data (default: no).
 */
async function playItem(sid, rk, fromStart) {
  const body = { server_id: sid, rating_key: rk, from_start: !!fromStart };
  let r = await post('/api/play', body);
  if (r && r.needs_confirm === 'metered') {
    const yes = await askMeteredData(r.message);
    r = await post('/api/play', { ...body, allow_metered: yes });
  }
  return r;
}

/** "Download the rest over mobile data while you watch?" No is the default (focused) answer. */
function askMeteredData(text) {
  return new Promise((resolve) => {
    let m = null;
    const no = h('button', { class: 'btn', onclick: () => m.close(false) }, 'No, wait for Wi-Fi');
    m = openModal('Mobile data', h('div', null,
      h('div', { class: 'confirm-text' }, text || 'This file is still downloading. Download the rest over mobile data while you watch?'),
      h('p', { class: 'muted small' }, 'Without mobile data, playback stops where the download ends and continues on Wi-Fi.'),
      h('div', { class: 'row', style: { justifyContent: 'flex-end', marginTop: '14px' } },
        no, h('button', { class: 'btn primary', onclick: () => m.close(true) }, 'Use mobile data'))),
    { width: '480px', onClose: (v) => resolve(v === true), initialFocus: no, noClose: true });
  });
}

/** Readiness of a file that is still downloading (`download::live::Readiness`), as a hint. */
function readyText(rd) {
  if (!rd) return 'Play now (may pause to buffer)';
  if (rd.ready) return 'Ready to play';
  if (rd.wait_secs !== null && rd.wait_secs !== undefined) return 'Ready to play smoothly in ~' + fmtEta(rd.wait_secs) + ' · Play now may pause to buffer';
  return 'Play now (may pause to buffer)';
}

/** Short form for buttons/tiles. */
function readyShort(rd) {
  if (!rd) return '';
  if (rd.ready) return 'ready';
  if (rd.wait_secs !== null && rd.wait_secs !== undefined) return 'smooth in ~' + fmtEta(rd.wait_secs);
  return '';
}

/** Poster for shows/seasons: server-side fallbacks (art, first episode) when there is no thumb. */
function posterUrl(sid, e, w, hgt) {
  if (e.thumb || !(e.kind === 'show' || e.kind === 'season')) return imgUrl(sid, e.thumb, w, hgt);
  return '/api/poster/' + enc(sid) + '/' + enc(e.rating_key) + '?w=' + w + '&h=' + hgt;
}

function imgUrl(sid, path, w, hgt) {
  if (!path) return null;
  return '/api/img?sid=' + enc(sid) + '&path=' + enc(path) + '&w=' + w + '&h=' + hgt;
}
function poster(src, title, opts = {}) {
  const box = h('div', { class: 'poster' + (opts.wide ? ' wide' : '') });
  const ph = h('div', { class: 'ph' }, title || '');
  if (src) {
    const img = h('img', { src, alt: '', loading: 'lazy', decoding: 'async' });
    const missing = () => { img.remove(); if (!ph.isConnected) box.prepend(ph); };
    img.addEventListener('error', missing);
    // The server answers missing artwork with a 1x1 placeholder.
    img.addEventListener('load', () => { if (img.naturalWidth <= 1) missing(); });
    box.appendChild(img);
  } else box.appendChild(ph);
  if (opts.badge) box.appendChild(h('span', { class: 'badge', title: opts.badgeTitle || '' }, opts.badge));
  if (opts.watched) box.appendChild(h('span', { class: 'watched-tick', title: 'Watched', 'aria-label': 'Watched' }, '✓'));
  if (opts.progress > 0 && opts.progress < 1) box.appendChild(h('div', { class: 'pbar', title: Math.round(opts.progress * 100) + '% watched' }, h('i', { style: { width: (opts.progress * 100).toFixed(1) + '%' } })));
  return box;
}

function confirmDialog(title, text, okLabel = 'OK', extra) {
  return new Promise((resolve) => {
    let m = null;
    const ok = h('button', { class: 'btn primary', onclick: () => m.close(true) }, okLabel);
    m = openModal(title, h('div', null,
      h('div', { class: 'confirm-text' }, text),
      extra || null,
      h('div', { class: 'row', style: { justifyContent: 'flex-end', marginTop: '14px' } },
        h('button', { class: 'btn', onclick: () => m.close(false) }, 'Cancel'), ok)),
    { width: '480px', onClose: (v) => resolve(v === true), initialFocus: ok, noClose: true });
  });
}

// ---------------- state ----------------
const S = {
  auth: null,
  status: null,
  servers: [],
  sid: localStorage.getItem('server') || null,
  entries: {},            // "sid:rk" -> browse entry (for headers)
  downloads: [],
  view: null,
  subsDialog: null,       // {sid, rk, title, refresh}
  langs: null,            // [{code, code1, name}] from /api/languages
  dlById: {},             // download id -> download object shown in browse tags (live updates)
  leaveGuard: null,       // () => bool: false = page has unsaved changes
};
const modalStack = [];   // open dialogs (top = last)
let openMenu = null;     // the open "⋯" menu, if any

function setServer(sid) { S.sid = sid; localStorage.setItem('server', sid); }
function remember(sid, list) { for (const e of list || []) S.entries[sid + ':' + e.rating_key] = e; return list; }

// ---------------- router ----------------
function route() {
  const hash = location.hash.replace(/^#\/?/, '');
  const [pathPart, query] = hash.split('?');
  const parts = pathPart.split('/').filter(Boolean).map(decodeURIComponent);
  const params = new URLSearchParams(query || '');
  return { parts, params };
}

let renderSeq = 0;
async function render(soft = false) {
  const { parts, params } = route();
  const seq = ++renderSeq;
  let view = parts[0];
  if (!view) {
    view = (S.status && S.status.online && S.auth && S.auth.signed_in) ? 'browse' : 'library';
    if (S.auth && !S.auth.signed_in && !(S.servers && S.servers.length)) view = 'signin';
    history.replaceState(null, '', '#/' + view);
  }
  currentHash = location.hash;
  S.view = view;
  renderAccount();
  for (const a of document.querySelectorAll('#tabs a')) {
    const tab = view === 'help' ? 'settings' : view;
    a.classList.toggle('active', a.dataset.tab === tab);
    if (a.dataset.tab === tab) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
  }
  const main = $('#main');
  if (!soft) clear(main).appendChild(loading());
  const target = h('div');
  const isCurrent = () => seq === renderSeq;
  try {
    switch (view) {
      case 'library': await viewLibrary(target, parts.slice(1), isCurrent); break;
      case 'browse': await viewBrowse(target, parts.slice(1), params, isCurrent); break;
      case 'downloads': await viewDownloads(target); break;
      case 'settings': await viewSettings(target); break;
      case 'help': await viewHelp(target); break;
      case 'signin': await viewSignin(target, isCurrent); break;
      default: target.appendChild(h('div', { class: 'empty' }, h('h2', null, 'Not found')));
    }
  } catch (e) {
    target.appendChild(errorBox(e, () => render()));
  }
  if (!isCurrent()) return;
  clear(main).appendChild(target);
}

/** Re-render the current view without losing scroll position (debounced). */
let refreshTimer = null;
function softRefresh(delay = 400) {
  clearTimeout(refreshTimer);
  refreshTimer = setTimeout(async () => {
    const y = window.scrollY;
    // Event-driven refreshes are not the user browsing: tell the server so downloads don't yield.
    S.background = (S.background || 0) + 1;
    try { await render(true); } finally { S.background--; }
    window.scrollTo(0, y);
  }, delay);
}

function errorBox(e, retry) {
  const msg = e && e.message ? e.message : String(e);
  let title = 'Something went wrong';
  if (e && e.offline) title = 'Can’t reach the server';
  else if (e && e.status === 404) title = 'Not found';
  else if (e && e.status === 401) title = 'Plex refused the request';
  else if (e && e.status === 502) title = 'The Plex server reported a problem';
  else if (e && e.status === 400) title = 'That didn’t work';
  return h('div', { class: 'error-box', role: 'alert' },
    h('div', { class: 'err-title' }, title),
    h('div', { class: 'small', title: (e && e.detail) || '' }, msg),
    retry ? h('button', { class: 'btn small', style: { marginTop: '8px' }, onclick: act(async () => { await retry(); }) }, 'Try again') : null);
}
function loading(text) { return h('div', { class: 'loading', role: 'status' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), text || 'Loading…'); }

async function api(path, opts = {}) {
  const method = opts.method || 'GET';
  const o = { method, headers: { 'Accept': 'application/json' } };
  if (method !== 'GET') o.headers['X-Requested-With'] = 'plex-offline';
  if (S.background || opts.background) o.headers['X-Plex-Offline-Background'] = '1';
  if (opts.body !== undefined) { o.headers['Content-Type'] = 'application/json'; o.body = JSON.stringify(opts.body); }
  let r;
  try { r = await fetch(path, o); } catch (e) { const err = new Error('Plex Offline is not running'); err.offline = true; throw err; }
  let data = null;
  try { data = await r.json(); } catch (_) { /* empty */ }
  if (!r.ok) {
    const e = new Error((data && data.error) || (r.status + ' ' + r.statusText));
    e.status = r.status; e.offline = !!(data && data.offline); e.detail = data && data.detail;
    throw e;
  }
  return data;
}

async function loadAuth() {
  try { S.auth = await api('/api/auth'); } catch (e) { S.auth = { signed_in: false, error: e.message }; }
  renderAccount();
}

// ---------------- status bar ----------------
async function loadStatus() {
  statusLoadedAt = Date.now();
  try {
    S.status = await api('/api/status');
    S.servers = S.status.servers || [];
  } catch (e) { S.status = null; }
  renderStatus();
}

function renderStatus() {
  const bar = clear($('#statusbar'));
  const st = S.status;
  if (!st) { bar.appendChild(h('span', { class: 'item err-text' }, 'Not connected to Plex Offline')); return; }
  const d = st.downloads || {};
  if (st.signed_in) {
    const servers = st.servers || [];
    for (const s of servers) {
      const cls = s.online === true ? 'on' : s.online === false ? 'off' : '';
      const state = s.online === true ? 'online' : s.online === false ? 'offline' : 'not checked yet';
      bar.appendChild(h('span', { class: 'item srv', title: s.name + ': ' + state + (s.last_error ? ' — ' + s.last_error : '') },
        h('i', { class: 'dot ' + cls, 'aria-hidden': 'true' }), h('span', { class: 'sr-only' }, state + ': '), s.name));
    }
    if (!servers.length) bar.appendChild(h('span', { class: 'item' }, 'No servers'));
    else {
      // Phones: one summary instead of every server name.
      const on = servers.filter((s) => s.online === true).length;
      const off = servers.filter((s) => s.online === false).length;
      const txt = off ? (on ? off + ' offline' : 'Offline') : on ? 'Online' : 'Checking…';
      bar.appendChild(h('span', { class: 'item srv-sum', title: servers.map((s) => s.name + (s.online === false ? ' (offline)' : '')).join(', ') },
        h('i', { class: 'dot ' + (off && !on ? 'off' : on ? 'on' : ''), 'aria-hidden': 'true' }), txt));
    }
    const sync = st.sync || {};
    let syncTxt = 'never';
    if (sync.running) syncTxt = 'syncing…';
    else if (sync.last_sync_at) syncTxt = (sync.last_ok === false ? 'failed ' : '') + fmtAgo(sync.last_sync_at);
    if (sync.pending_pushes) syncTxt += ' · ' + sync.pending_pushes + ' to upload';
    bar.appendChild(h('span', { class: 'item hide-sm' + (sync.last_ok === false ? ' err-text' : ''), title: sync.last_error || sync.last_push_error || '' }, 'Sync: ', syncTxt));
  } else {
    bar.appendChild(h('a', { class: 'item', href: '#/signin' }, 'Not signed in'));
  }
  const dlTxt = d.downloading ? d.downloading + ' downloading' + (d.speed_bps ? ' · ' + fmtBytes(d.speed_bps) + '/s' : '') : (d.queued ? d.queued + ' queued' + (d.blocked ? ' · ' + d.blocked : '') : 'Idle');
  if (st.signed_in || d.queued || d.downloading) bar.appendChild(h(d.blocked ? 'a' : 'span', { class: 'item dl-sum' + (d.blocked && d.queued ? ' warn-text' : ''), href: d.blocked ? '#/downloads' : null }, dlTxt));
  if (d.failed) bar.appendChild(h('a', { class: 'item err-text', href: '#/downloads' }, d.failed + ' failed'));
  const cnt = (d.downloading || 0) + (d.queued || 0);
  const c = $('#dl-count');
  c.textContent = cnt ? String(cnt) : '';
  c.title = cnt ? cnt + ' in the queue' : '';
  const f = $('#dl-failed');
  f.textContent = d.failed ? String(d.failed) : '';
  f.title = d.failed ? d.failed + ' failed' : '';
  if (st.disk_free_bytes !== null && st.disk_free_bytes !== undefined) {
    const low = st.disk_free_bytes < st.min_free_bytes;
    bar.appendChild(h('span', { class: 'item hide-sm' + (low ? ' err-text' : '') }, fmtBytes(st.disk_free_bytes) + ' free'));
  }
  bar.appendChild(h('span', { class: 'sep' }));
  const p = st.player;
  if (p && p.playing) {
    bar.appendChild(h('span', { class: 'item playing nowplaying' },
      h('span', { class: 'np-title', title: p.title || '' }, (p.paused ? '⏸ ' : '▶ ') + (p.title || 'Playing')),
      h('span', { class: 'np-time' }, fmtClock(p.position_ms) + (p.duration_ms ? ' / ' + fmtClock(p.duration_ms) : '')),
      npDownload(p),
      h('button', { class: 'btn small', 'aria-label': 'Stop playback', onclick: act(() => post('/api/player/stop')) }, 'Stop')));
  }
  bar.appendChild(h('span', { class: 'item muted hide-sm' }, 'v' + st.version));
}

/** Now-playing bar: buffer state of a file that is played while it downloads. */
function npDownload(p) {
  const d = p.download;
  if (!d || d.complete) return null;
  const pct = d.total_bytes ? Math.floor(100 * d.have_bytes / d.total_bytes) : 0;
  const rate = d.total_bytes && p.duration_ms ? d.total_bytes / (p.duration_ms / 1000) : 0;
  const ahead = rate ? d.ahead_bytes / rate : null;
  let txt = p.buffering ? 'Buffering… ' : '';
  txt += '↓ ' + pct + '%';
  if (ahead !== null) txt += ' · ' + fmtClock(ahead * 1000) + ' ready';
  if (d.speed_bps) txt += ' · ' + fmtBytes(d.speed_bps) + '/s';
  return h('span', { class: 'np-dl' + (d.message ? ' warn-text' : ''), title: d.message || 'Downloading while you watch' }, d.message ? d.message + ' · ' + txt : txt);
}

// ---------------- platform ----------------
/** What the host offers (`/api/platform`, also in status). Unknown = desktop behaviour. */
function platform() { return (S.status && S.status.platform) || null; }
function isAndroid() { const p = platform(); return !!p && p.kind === 'android'; }
function feature(k) { const p = platform(); return !p || !p.features || !!p.features[k]; }
/** Android battery restrictions that can stop background downloads (`platform.power`), or null. */
function powerIssue() {
  const p = platform();
  const pw = p && p.power;
  if (!pw || !(p.features && p.features.battery_settings)) return null;
  if (pw.background_restricted) return 'Android restricts Plex Offline in the background, so downloads stop when you leave the app.';
  if (pw.power_save_mode) return 'Battery saver is on: Android may pause downloads while the app is in the background.';
  return null;
}
const openBatterySettings = act(() => post('/api/battery-settings'));

/** "this PC" / "this device" for user-facing text. */
function here() { return isAndroid() ? 'this device' : 'this PC'; }
const narrowMq = window.matchMedia('(max-width: 760px)');

// ---------------- sign in ----------------
let pinTimer = null;
/** Checks the pending plex.tv request right away (set while the sign-in page shows one). */
let pinPollNow = null;
// Returning from the browser: check at once instead of waiting for the next poll.
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible' && pinPollNow) pinPollNow();
});
/** In the Android app the UI runs in a webview: hand external links to the system browser. */
function openExternal(e) {
  const p = S.status && S.status.platform;
  if (!(p && p.features && p.features.open_url_via_api)) return;
  e.preventDefault();
  post('/api/open-url', { url: e.currentTarget.href }).catch(toastErr);
}

async function viewSignin(root, isCurrent) {
  if (S.auth && S.auth.signed_in) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'You are signed in'),
      h('p', null, S.auth.account ? 'Account: ' + S.auth.account.username : ''),
      h('a', { class: 'btn primary', href: '#/browse' }, 'Browse your servers')));
    return;
  }
  const pinBox = h('div', { class: 'stack' },
    h('p', { class: 'muted' }, 'Approve Plex Offline on plex.tv in your browser. Your password never passes through this app.'));
  // Show a plex.tv request (new, or one still pending from before a reload) and poll it.
  // The core also checks it in the background, so sign-in completes even if this page is gone.
  const showPin = (pin) => {
    clearTimeout(pinTimer);
    clear(pinBox).append(
      h('p', null, 'Approve the request on plex.tv (log in there if asked), then come back here.'),
      h('div', { class: 'row' },
        h('a', { class: 'btn primary', href: pin.url, target: '_blank', rel: 'noopener noreferrer', onclick: openExternal }, 'Open plex.tv'),
        h('button', { class: 'btn', onclick: startPin }, 'Start over')),
      h('p', { class: 'muted small' }, 'Request code: ', h('b', null, pin.code)),
      h('p', { class: 'muted small', id: 'pin-status', role: 'status' }, 'Waiting for approval…'));
    const expiresAt = Date.now() + (pin.expires_in_secs != null ? pin.expires_in_secs * 1000 : 15 * 60 * 1000);
    const poll = async () => {
      clearTimeout(pinTimer);
      if (!document.body.contains(pinBox)) return;
      if (Date.now() > expiresAt) { const s = $('#pin-status'); if (s) s.textContent = 'This code expired. Start over to get a new one.'; return; }
      try {
        const r = await api('/api/auth/pin/' + pin.id);
        if (r.done) { toast('Signed in as ' + (r.account ? r.account.username : 'Plex user'), 'ok'); await afterSignIn(); return; }
      } catch (e) { const s = $('#pin-status'); if (s) s.textContent = 'Problem checking: ' + e.message + ' (retrying)'; }
      pinTimer = setTimeout(poll, 2000);
    };
    pinPollNow = poll;
    pinTimer = setTimeout(poll, 2000);
  };
  const startPin = act(async () => { showPin(await post('/api/auth/pin')); });
  pinBox.appendChild(h('button', { class: 'btn primary', onclick: startPin }, 'Sign in with plex.tv'));
  // Coming back from the browser can reload this page: pick up the request that is still pending.
  api('/api/auth/pin/pending').then((r) => { if (r && r.pending && isCurrent()) showPin(r.pending); }).catch(() => {});

  const login = h('input', { type: 'text', autocomplete: 'username', autocapitalize: 'none', spellcheck: 'false', required: true });
  const pass = h('input', { type: 'password', autocomplete: 'current-password', required: true });
  const otp = h('input', { type: 'text', inputmode: 'numeric', autocomplete: 'one-time-code' });
  const err = h('div', { 'aria-live': 'polite' });
  const form = h('form', { class: 'stack', onsubmit: async (e) => {
    e.preventDefault();
    clear(err);
    const btn = form.querySelector('button'); btn.disabled = true;
    try {
      const r = await post('/api/auth/signin', { login: login.value, password: pass.value, otp: otp.value || null });
      pass.value = '';
      toast('Signed in as ' + (r.account ? r.account.username : 'Plex user'), 'ok');
      await afterSignIn();
    } catch (ex) {
      err.appendChild(h('div', { class: 'error-box', role: 'alert', title: ex.detail || '' }, ex.status === 401 ? (ex.message || 'Wrong email/username or password') : ex.message));
    } finally { btn.disabled = false; }
  } },
  field('Email or username', login), field('Password', pass), field('Two-factor code (only if enabled)', otp),
  err, h('button', { class: 'btn primary', type: 'submit' }, 'Sign in with password'));

  root.append(h('h1', { id: 'signin-title' }, 'Sign in to Plex'),
    h('p', { class: 'muted' }, 'Plex Offline uses your Plex account to find your servers.'),
    h('div', { class: 'cards2', style: { marginTop: '18px' } },
      h('div', { class: 'card' }, h('h2', { style: { marginTop: 0 } }, 'Recommended: approve on plex.tv'), pinBox),
      h('div', { class: 'card' }, h('h2', { style: { marginTop: 0 } }, 'Or use your Plex password'),
        h('p', { class: 'muted small' }, 'Your password is sent only to plex.tv and is not stored.'), form)));
  if (!isCurrent()) clearTimeout(pinTimer);
}

async function afterSignIn() {
  clearTimeout(pinTimer);
  pinPollNow = null;
  await loadAuth();
  try { await post('/api/servers/refresh'); } catch (e) { /* shown in status */ }
  await loadStatus();
  location.hash = '#/browse';
}

// ---------------- offline library ----------------
function localThumb(sid, rk) { return '/api/local-thumb/' + enc(sid) + '/' + enc(rk); }

/** Wide tile that starts playback (resume) on click; the caption links to the show/movie page. */
function playTile(i, label) {
  const href = i.kind === 'episode' && i.show_rating_key
    ? '#/library/show/' + enc(i.server_id) + '/' + enc(i.show_rating_key)
    : '#/library/movie/' + enc(i.server_id) + '/' + enc(i.rating_key);
  const title = i.kind === 'episode' ? (i.show_title || i.title) : i.title;
  const sub = i.kind === 'episode' ? epCode(i) + ' · ' + i.title : [i.year, fmtDur(i.duration_ms)].filter(Boolean).join(' · ');
  const pst = poster(localThumb(i.server_id, i.rating_key), title, { wide: true, progress: progressOf(i) });
  pst.appendChild(h('span', { class: 'badge grey left', 'aria-hidden': 'true' }, '▶ ' + label));
  if (i.partial) pst.appendChild(h('span', { class: 'badge', title: readyText(i.readiness) }, '↓ ' + Math.floor((i.progress || 0) * 100) + '%'));
  const play = act(() => playItem(i.server_id, i.rating_key, false));
  const btn = h('button', { class: 'poster-btn', type: 'button', 'aria-label': label + ': ' + title + (i.kind === 'episode' ? ' ' + epCode(i) : ''), onclick: play }, pst);
  return h('div', { class: 'tile' }, btn,
    h('a', { class: 't', href, title }, title),
    h('div', { class: 's' }, sub),
    i.partial ? h('div', { class: 's muted' }, 'Downloading · ' + readyText(i.readiness)) : null);
}

/** First-run card: shown while signed in without any rules (dismissable). */
function onboardingCard(rules) {
  if (!rules || rules.length || !(S.auth && S.auth.signed_in) || localStorage.getItem('onboardingDismissed')) return null;
  const card = h('section', { class: 'card onboarding', 'aria-label': 'Get started' },
    h('div', { class: 'row spread' }, h('h2', { style: { margin: 0 } }, 'Get started'),
      h('button', { class: 'btn small', onclick: () => { localStorage.setItem('onboardingDismissed', '1'); card.remove(); } }, 'Dismiss')),
    h('p', null, 'Plex Offline can keep your shows downloaded automatically, in episode order, so there is always something to watch offline.'),
    h('ul', null,
      h('li', null, h('b', null, 'Pick shows to keep downloaded: '), 'open a show in ', h('a', { href: '#/browse' }, 'Browse'), ' and choose “Keep updated”.'),
      h('li', null, h('b', null, 'Continue Watching: '), 'follows your Plex “Continue Watching” (On Deck) list and keeps the next episodes of everything you are watching downloaded.')),
    h('div', { class: 'row' },
      h('button', { class: 'btn primary', onclick: act(previewOnboarding) }, 'Keep my Continue Watching downloaded…'),
      h('a', { class: 'btn', href: '#/browse' }, 'Pick shows')));
  return card;
}

function progressOf(i) { return i.duration_ms && i.view_offset_ms && !i.watched ? i.view_offset_ms / i.duration_ms : 0; }

function localActions(i, refresh) {
  const ref = { server_id: i.server_id, rating_key: i.rating_key };
  const resumable = i.view_offset_ms > 10000 && !i.watched;
  const btns = [];
  if (!i.file_exists) btns.push(h('span', { class: 'tag err' }, 'File missing'));
  btns.push(h('button', { class: 'btn small primary', disabled: !i.file_exists, onclick: act(() => playItem(ref.server_id, ref.rating_key, false)) },
    resumable ? '▶ Resume ' + fmtClock(i.view_offset_ms) : '▶ Play'));
  if (resumable) btns.push(h('button', { class: 'btn small wide-only', onclick: act(() => playItem(ref.server_id, ref.rating_key, true)) }, 'From start'));
  btns.push(h('button', { class: 'btn small', onclick: () => openSubtitles(i.server_id, i.rating_key, i.display_name) }, 'Subtitles'));
  btns.push(moreMenu([
    resumable ? { label: 'Play from the start', cls: 'narrow-only', fn: act(() => playItem(ref.server_id, ref.rating_key, true)) } : null,
    { label: i.watched ? 'Mark unwatched' : 'Mark watched', fn: act(() => setWatched(i.server_id, i.rating_key, !i.watched, i.display_name)) },
    i.show_rating_key ? { label: 'Show on Plex', fn: () => { location.hash = '#/browse/' + enc(i.server_id) + '/item/' + enc(i.rating_key); } } : null,
    i.download_id ? { label: 'Delete from ' + here(), danger: true, fn: act(async () => {
      if (!await confirmDialog('Delete download', 'Delete “' + i.display_name + '” from ' + here() + '? It stays on your Plex server.', 'Delete')) return;
      await del('/api/downloads/' + i.download_id + '?delete_files=true');
      toast('Deleted', 'ok');
      refresh();
    }) } : null,
  ], 'More actions for ' + i.display_name));
  return btns;
}

function libraryShow(root, lib, sid, showRk) {
  const show = lib.shows.find((s) => s.server_id === sid && s.show_rating_key === showRk);
  root.appendChild(h('a', { class: 'back', href: '#/library' }, '← Library'));
  if (!show) { root.appendChild(h('div', { class: 'empty' }, 'This show has no downloaded episodes.')); return; }
  const rule = show.rule;
  const next = nextUp(show);
  root.appendChild(h('div', { class: 'hero' },
    poster(localThumb(sid, showRk), show.title),
    h('div', { class: 'info' },
      h('h1', null, show.title),
      h('div', { class: 'meta' }, h('span', null, show.episode_count + ' downloaded'), h('span', null, show.unwatched_count + ' unwatched'), h('span', null, fmtBytes(show.size_bytes))),
      rule ? h('p', { class: 'muted' }, (rule.enabled ? 'Keeping the next ' + plural(rule.keep_unwatched, 'unwatched episode') + ' downloaded' : 'Rule paused') +
        (rule.delete_watched ? '; watched episodes are deleted after ' + rule.delete_after_hours + ' h' : '') + '.') : null,
      h('div', { class: 'row actionbar dock' },
        next ? h('button', { class: 'btn primary', title: next.partial ? readyText(next.readiness) : '', onclick: act(() => playItem(sid, next.rating_key, false)) },
          '▶ Play next: ' + epCode(next) + (next.partial ? ' (downloading ' + Math.floor((next.progress || 0) * 100) + '%)' : '')) : null,
        h('a', { class: 'btn', href: '#/browse/' + enc(sid) + '/show/' + enc(showRk) }, 'More episodes on Plex')))));
  if (next && next.partial) root.appendChild(h('p', { class: 'muted small' }, epCode(next) + ' is still downloading: ' + readyText(next.readiness) + '.'));
  for (const season of show.seasons) {
    root.appendChild(h('h2', null, season.index === 0 ? 'Specials' : 'Season ' + season.index));
    root.appendChild(h('div', { class: 'eplist' }, season.episodes.map((e) => episodeRow(e, {
      thumb: localThumb(e.server_id, e.rating_key),
      actions: localActions(e, softRefresh),
      tags: [h('span', { class: 'tag' }, fmtBytes(e.size_bytes)), ...subTags(e)],
    }))));
  }
}

/** Next unwatched episode in order: downloaded, or still downloading (plays while it downloads). */
function nextUp(show) {
  const key = (e) => (e.season_index || 0) * 100000 + (e.episode_index || 0);
  let best = null;
  for (const s of show.seasons) for (const e of s.episodes) if (!e.watched && e.file_exists) { best = e; break; }
  for (const e of show.partial || []) if (!e.watched && (!best || key(e) < key(best))) best = e;
  return best;
}

function episodeRow(e, o) {
  const watched = e.watched || (e.view_count > 0);
  const prog = e.duration_ms && e.view_offset_ms ? e.view_offset_ms / e.duration_ms : 0;
  return h('div', { class: 'ep' + (watched && !prog ? ' watched' : '') },
    poster(o.thumb, epCode(e), { wide: true, watched: watched && !prog, progress: prog }),
    h('div', { class: 'body' },
      h('div', { class: 'title' }, h('span', { class: 'num' }, e.episode_index !== null && e.episode_index !== undefined ? 'E' + pad2(e.episode_index) : ''), e.title),
      h('div', { class: 'small muted' }, [fmtDur(e.duration_ms), prog ? Math.round(prog * 100) + '% watched' : (watched ? 'Watched' : null)].filter(Boolean).join(' · ')),
      e.summary ? h('div', { class: 'desc' }, e.summary) : null,
      o.tags && o.tags.filter(Boolean).length ? h('div', { class: 'tags' }, o.tags) : null),
    h('div', { class: 'actions' }, o.actions));
}

function libraryMovie(root, lib, sid, rk) {
  const m = lib.movies.find((x) => x.server_id === sid && x.rating_key === rk);
  root.appendChild(h('a', { class: 'back', href: '#/library' }, '\u2190 Library'));
  if (!m) { root.appendChild(h('div', { class: 'empty' }, 'This movie is not downloaded.')); return; }
  root.appendChild(h('div', { class: 'hero' },
    poster(localThumb(sid, rk), m.title, { watched: m.watched, progress: progressOf(m) }),
    h('div', { class: 'info' },
      h('h1', null, m.title),
      h('div', { class: 'meta' }, [m.year, fmtDur(m.duration_ms), fmtBytes(m.size_bytes), m.watched ? 'Watched' : null].filter(Boolean).map((x) => h('span', null, x))),
      h('p', { class: 'summary clamp' }, m.summary || ''),
      h('div', null, subTags(m)),
      h('div', { class: 'row actionbar dock' }, localActions(m, softRefresh)))));
}

// ---------------- browse (online) ----------------
async function ensureServers() {
  if (!S.servers.length) {
    try { S.servers = await api('/api/servers'); } catch (e) { S.servers = []; }
  }
  return S.servers;
}

function serverPicker(sid) {
  const sel = h('select', { onchange: () => { setServer(sel.value); location.hash = '#/browse/' + enc(sel.value); } },
    S.servers.map((s) => h('option', { value: s.id, selected: s.id === sid }, s.name + (s.online === false ? ' (offline)' : ''))));
  sel.value = sid;
  return sel;
}

async function viewBrowse(root, parts, params, isCurrent) {
  if (S.auth && !S.auth.signed_in) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'Sign in to browse'), h('a', { class: 'btn primary', href: '#/signin' }, 'Sign in')));
    return;
  }
  await ensureServers();
  if (!S.servers.length) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'No servers found'),
      h('p', null, 'Refresh the server list from plex.tv.'),
      h('button', { class: 'btn primary', onclick: act(async () => { await post('/api/servers/refresh'); S.servers = []; await loadStatus(); softRefresh(0); }) }, 'Refresh servers')));
    return;
  }
  let sid = parts[0];
  if (!sid) {
    sid = S.servers.some((s) => s.id === S.sid) ? S.sid : (S.servers.find((s) => s.online !== false) || S.servers[0]).id;
    history.replaceState(null, '', '#/browse/' + enc(sid));
    currentHash = location.hash;
  }
  setServer(sid);
  const sub = parts[1];
  const searchInput = h('input', { type: 'search', placeholder: 'Search movies & shows', 'aria-label': 'Search movies and shows', value: sub === 'search' ? (params.get('q') || '') : '' });
  const searchForm = h('form', { class: 'row grow', role: 'search', onsubmit: (e) => { e.preventDefault(); if (searchInput.value.trim()) location.hash = '#/browse/' + enc(sid) + '/search?q=' + enc(searchInput.value.trim()); } }, searchInput);
  const sectionsBar = h('div', { class: 'pills' });
  const picker = serverPicker(sid);
  picker.setAttribute('aria-label', 'Server');
  // Phones: detail pages keep only the search box (server + sections are one tap back).
  if (sub === 'show' || sub === 'season' || sub === 'item') root.classList.add('browse-detail');
  root.appendChild(h('div', { class: 'toolbar' }, picker, searchForm,
    h('button', { class: 'btn small icon', title: 'Re-check servers', 'aria-label': 'Re-check servers', onclick: act(async () => { const r = await post('/api/servers/refresh'); S.servers = r.servers; await loadStatus(); softRefresh(0); }) }, '↻')));
  root.appendChild(sectionsBar);
  const body = h('div');
  root.appendChild(body);

  // Sections (loaded in parallel with the content).
  const loadSections = () => api('/api/servers/' + enc(sid) + '/sections').then((secs) => {
    clear(sectionsBar);
    append(sectionsBar, [
      h('a', { class: 'pill' + (!sub ? ' active' : ''), href: '#/browse/' + enc(sid) }, 'Home'),
      ...secs.map((s) => h('a', { class: 'pill' + (sub === 'section' && parts[2] === s.key ? ' active' : ''), href: '#/browse/' + enc(sid) + '/section/' + enc(s.key) }, s.title)),
    ]);
    return secs;
  }).catch((e) => { clear(sectionsBar).appendChild(errorBox(e, loadSections)); return []; });
  const secP = loadSections();

  switch (sub) {
    case undefined: await browseHome(body, sid, secP); break;
    case 'section': await browseSection(body, sid, parts[2], params, secP); break;
    case 'search': browseSearch(body, sid, params.get('q') || ''); break;
    case 'show': await browseShow(body, sid, parts[2]); break;
    case 'season': await browseShow(body, sid, params.get('show') || parts[2], parts[2]); break;
    case 'item': await browseItem(body, sid, parts[2]); break;
    default: body.appendChild(h('div', { class: 'empty' }, 'Unknown page'));
  }
}

function entryHref(sid, e) {
  if (e.kind === 'show') return '#/browse/' + enc(sid) + '/show/' + enc(e.rating_key);
  if (e.kind === 'season') return '#/browse/' + enc(sid) + '/season/' + enc(e.rating_key) + (e.show_rating_key ? '?show=' + enc(e.show_rating_key) : '');
  return '#/browse/' + enc(sid) + '/item/' + enc(e.rating_key);
}

function entryTile(sid, e) {
  const wide = e.kind === 'episode';
  const unwatched = e.leaf_count !== null && e.leaf_count !== undefined ? e.leaf_count - (e.viewed_leaf_count || 0) : null;
  const prog = e.duration_ms && e.view_offset_ms ? e.view_offset_ms / e.duration_ms : 0;
  const watched = e.kind === 'show' || e.kind === 'season' ? unwatched === 0 : (e.view_count || 0) > 0 && !prog;
  let badge = null, badgeTitle = null;
  if (e.downloaded) { badge = '↓ offline'; badgeTitle = 'Downloaded to ' + here(); }
  else if (e.download) { badge = dlLabel(e.download); badgeTitle = e.download.error || badge; }
  else if (unwatched) { badge = unwatched + ' unwatched'; badgeTitle = plural(unwatched, 'unwatched episode'); }
  const title = e.kind === 'episode' ? (e.show_title || e.title) : e.title;
  const subtitle = e.kind === 'episode' ? epCode(e) + ' · ' + e.title : [e.year, e.kind === 'show' && e.leaf_count ? plural(e.leaf_count, 'episode') : null].filter(Boolean).join(' · ');
  const pst = poster(posterUrl(sid, e, wide ? 400 : 300, wide ? 225 : 450), title, { wide, badge, badgeTitle, watched, progress: prog });
  if (e.download) pst.querySelector('.badge').setAttribute('data-dl-tag', e.download.id);
  const link = h('a', { class: 'tile-link', href: entryHref(sid, e) }, pst,
    h('div', { class: 't', title }, title),
    h('div', { class: 's' }, subtitle || ' '));
  const quick = (e.kind === 'movie' || e.kind === 'episode') && pendingDl(e)
    ? h('button', { class: 'quick', type: 'button', title: 'Download' + (e.size_bytes ? ' (' + fmtBytes(e.size_bytes) + ')' : ''), 'aria-label': 'Download ' + title + (wide ? ' ' + epCode(e) : ''),
      onclick: act(async (ev) => {
        ev.preventDefault(); ev.stopPropagation();
        if (!(await confirmSize(e.size_bytes || 0, '“' + title + '”'))) return;
        await enqueue({ server_id: sid, rating_key: e.rating_key });
      }) }, '↓')
    : null;
  return h('div', { class: 'tile' }, link, quick);
}

function tileGrid(sid, list, wide) {
  remember(sid, list);
  if (!list.length) return h('div', { class: 'muted' }, 'Nothing here.');
  return h('div', { class: 'grid' + (wide ? ' wide' : '') }, list.map((e) => entryTile(sid, e)));
}

async function browseHome(body, sid, secP) {
  const ondeck = h('div', null, loading());
  const watchlist = h('div', null, loading());
  body.append(h('h2', null, 'Continue watching'), ondeck, h('h2', null, 'Watchlist'), watchlist);
  const load = async (el, path, wide) => {
    try { const list = await api(path); clear(el).appendChild(tileGrid(sid, list, wide)); }
    catch (e) { clear(el).appendChild(errorBox(e)); }
  };
  // Filled in asynchronously so the page appears immediately (watchlist goes via plex.tv).
  load(ondeck, '/api/servers/' + enc(sid) + '/ondeck', true);
  load(watchlist, '/api/servers/' + enc(sid) + '/watchlist', false);
  void secP;
}

async function browseSection(body, sid, key, params, secP) {
  const sort = params.get('sort') || 'titleSort';
  const unwatched = params.get('unwatched') === '1';
  const go = (s, u) => { location.hash = '#/browse/' + enc(sid) + '/section/' + enc(key) + '?sort=' + enc(s) + (u ? '&unwatched=1' : ''); };
  const sortSel = h('select', { 'aria-label': 'Sort', onchange: () => go(sortSel.value, unwatched) },
    [['titleSort', 'Title'], ['addedAt:desc', 'Recently added'], ['originallyAvailableAt:desc', 'Release date'], ['lastViewedAt:desc', 'Recently watched'], ['rating:desc', 'Rating']]
      .map(([v, l]) => h('option', { value: v }, l)));
  sortSel.value = sort;
  const uw = h('input', { type: 'checkbox', checked: unwatched, onchange: () => go(sort, uw.checked) });
  const total = h('span', { class: 'muted' });
  body.appendChild(h('div', { class: 'toolbar' }, h('span', { class: 'muted', 'aria-hidden': 'true' }, 'Sort'), sortSel, h('label', { class: 'check' }, uw, 'Unwatched only'), total));
  const grid = h('div', { class: 'grid' });
  const more = h('button', { class: 'btn' }, 'Load more');
  const status = h('div');
  body.append(grid, status, h('div', { style: { textAlign: 'center', margin: '18px' } }, more));
  let start = 0;
  const size = 60;
  const loadPage = async () => {
    more.disabled = true;
    clear(status);
    let r;
    try {
      r = await api('/api/servers/' + enc(sid) + '/sections/' + enc(key) + '/items?start=' + start + '&size=' + size + '&sort=' + enc(sort) + (unwatched ? '&unwatched=1' : ''));
    } catch (e) {
      more.classList.add('hidden');
      status.appendChild(errorBox(e, loadPage));
      return;
    }
    remember(sid, r.items);
    append(grid, r.items.map((e) => entryTile(sid, e)));
    start += r.items.length;
    total.textContent = plural(r.total, 'item');
    if (!r.total) grid.replaceWith(h('div', { class: 'muted' }, unwatched ? 'Nothing unwatched here.' : 'This library is empty.'));
    more.classList.toggle('hidden', start >= r.total || !r.items.length);
    more.disabled = false;
  };
  more.addEventListener('click', loadPage);
  await loadPage();
  await secP;
}

/** Search runs in the background so the toolbar shows at once (with a spinner). */
function browseSearch(body, sid, q) {
  const head = h('h2', null, 'Results for “' + q + '”');
  const out = h('div', null, loading('Searching…'));
  body.append(head, out);
  const run = async () => {
    clear(out).appendChild(loading('Searching…'));
    let list;
    try { list = await api('/api/servers/' + enc(sid) + '/search?q=' + enc(q)); } catch (e) { clear(out).appendChild(errorBox(e, run)); return; }
    list = list.filter((e) => ['movie', 'show', 'episode', 'season'].includes(e.kind));
    clear(out);
    if (!list.length) { out.appendChild(h('div', { class: 'muted' }, 'No results. Check the spelling or try fewer words.')); return; }
    const terms = q.toLowerCase().split(/\s+/).filter(Boolean);
    const isExact = (e) => { const t = ((e.title || '') + ' ' + (e.show_title || '') + ' ' + (e.year || '')).toLowerCase(); return terms.every((w) => t.includes(w)); };
    const exact = list.filter(isExact);
    const similar = list.filter((e) => !isExact(e));
    if (exact.length) out.appendChild(tileGrid(sid, exact, false));
    if (similar.length) {
      out.appendChild(h('h3', null, exact.length ? 'Similar titles' : 'No exact matches — similar titles:'));
      out.appendChild(tileGrid(sid, similar, false));
    }
  };
  run();
}

function downloadState(e) {
  if (e.downloaded) return h('span', { class: 'tag ok' }, 'Downloaded');
  if (e.download) {
    const d = e.download;
    S.dlById[d.id] = d;
    return h('span', { class: 'tag state-' + d.state + (d.state === 'failed' ? ' err' : ''), 'data-dl-tag': d.id, title: d.error || '' }, dlLabel(d));
  }
  return null;
}

async function enqueue(body, msg) {
  const r = await post('/api/downloads', body);
  const n = (r.ids || []).length;
  toast(msg ? msg(n) : (n === 1 ? 'Added to downloads' : n + ' episodes added to downloads'), 'ok');
  if (r.errors && r.errors.length) toast(r.errors.length + ' could not be added: ' + r.errors[0].error, 'error', 8000);
  softRefresh();
  return r;
}

async function browseShow(body, sid, showRk, focusSeasonRk) {
  const base = '/api/servers/' + enc(sid) + '/items/' + enc(showRk);
  // Always fetch the header (incl. the show's rule) so changes show up immediately.
  const [head, seasons, episodes] = await Promise.all([
    api(base + '/meta').catch(() => S.entries[sid + ':' + showRk] || {}),
    api(base + '/children'),
    api(base + '/episodes'),
  ]);
  if (head.rating_key) remember(sid, [head]);
  remember(sid, seasons); remember(sid, episodes);
  const title = head.title || (episodes[0] && episodes[0].show_title) || 'Show';
  const isWatched = (e) => (e.view_count || 0) > 0;
  const unwatched = episodes.filter((e) => !isWatched(e));
  const rule = head.rule || (seasons.find((x) => x.rule) || {}).rule;
  const nInput = h('input', { type: 'number', min: 1, max: 100, value: rule ? rule.keep_unwatched : 3 });
  const n = () => Math.min(100, Math.max(1, parseInt(nInput.value, 10) || 3));
  const nextNew = () => unwatched.slice(0, n()).filter(pendingDl);
  const showPoster = head.thumb ? imgUrl(sid, head.thumb, 300, 450) : '/api/poster/' + enc(sid) + '/' + enc(showRk) + '?w=300&h=450';

  const dlOnce = h('button', { class: 'btn primary', onclick: act(async () => {
    const list = nextNew();
    if (!(await confirmSize(sumSize(list), plural(list.length, 'episode')))) return;
    await enqueue({ server_id: sid, show_rating_key: showRk, unwatched_only: true, limit: n() });
  }) });
  const keep = h('button', { class: 'btn', title: 'Adds a rule that always keeps the next N unwatched episodes downloaded, in order', onclick: act(async () => {
    const list = nextNew();
    if (!(await confirmSize(sumSize(list), plural(list.length, 'episode')))) return;
    await post('/api/rules', { server_id: sid, kind: 'show', target_rating_key: showRk, title, keep_unwatched: n(), enabled: true });
    toast('Will keep the next ' + plural(n(), 'unwatched episode') + ' of ' + title + ' downloaded', 'ok');
    softRefresh(100);
  }) });
  const pendingAll = episodes.filter(pendingDl);
  const dlAll = h('button', { class: 'btn', onclick: act(async () => {
    if (!(await confirmDialog('Download whole show', 'Download ' + countSize(pendingAll) + ' of ' + title + '?', 'Download all'))) return;
    if (!(await confirmSize(sumSize(pendingAll), 'The whole show'))) return;
    await enqueue({ server_id: sid, show_rating_key: showRk });
  }) }, 'Download all ' + countSize(pendingAll));
  const update = () => {
    const list = nextNew();
    dlOnce.textContent = list.length ? 'Download ' + countSize(list) : 'Next ' + n() + ' already downloaded';
    dlOnce.disabled = !list.length;
    keep.textContent = rule ? (rule.keep_unwatched === n() && rule.enabled ? 'Keeping ' + n() + ' updated ✓' : 'Keep ' + n() + ' updated (change rule)') : 'Keep updated';
  };
  nInput.addEventListener('input', update);
  update();
  const totalSize = sumSize(episodes);

  body.appendChild(h('div', { class: 'hero' },
    poster(showPoster, title),
    h('div', { class: 'info' },
      h('h1', null, title),
      h('div', { class: 'meta' }, [head.year, plural(seasons.length, 'season'), plural(episodes.length, 'episode'), unwatched.length + ' unwatched', totalSize ? fmtBytes(totalSize) + ' in total' : null]
        .filter(Boolean).map((x) => h('span', null, x))),
      head.summary ? h('p', { class: 'summary clamp' }, head.summary) : null,
      unwatched.length ? h('div', { class: 'row show-actions' }, h('label', { for: nInput.id = uid('n') }, 'Next unwatched episodes:'), nInput, dlOnce, keep) : h('p', { class: 'muted' }, 'You have watched every episode.'),
      unwatched.length ? h('p', { class: 'small muted' }, '“Download” fetches them once. “Keep updated” keeps the next N unwatched episodes downloaded as you watch.') : null,
      pendingAll.length ? h('div', { class: 'row' }, dlAll) : null,
      rule ? h('p', { class: 'small' }, h('span', { class: 'tag ok' }, 'Rule'), ' Keeping the next ' + plural(rule.keep_unwatched, 'unwatched episode') + ' downloaded' + (rule.enabled ? '' : ' (paused)') + '. ',
        h('a', { href: '#/downloads', class: 'link' }, 'Edit rules')) : null)));

  const bySeason = new Map();
  for (const e of episodes) { const k = e.season_index ?? 0; if (!bySeason.has(k)) bySeason.set(k, []); bySeason.get(k).push(e); }
  const seasonByIndex = new Map();
  seasons.forEach((s, i) => { seasonByIndex.set(s.season_index ?? (s.title && /\d+/.test(s.title) ? parseInt(s.title.match(/\d+/)[0], 10) : i + 1), s); });
  let focusEl = null;
  for (const [idx, eps] of [...bySeason.entries()].sort((a, b) => a[0] - b[0])) {
    const season = seasonByIndex.get(idx);
    const uwP = eps.filter((e) => !isWatched(e) && pendingDl(e));
    const allP = eps.filter(pendingDl);
    const header = h('div', { class: 'row spread season-head' },
      h('h2', null, season ? season.title : (idx === 0 ? 'Specials' : 'Season ' + idx)),
      season ? h('div', { class: 'row' },
        uwP.length && uwP.length !== allP.length ? h('button', { class: 'btn small', onclick: act(async () => {
          if (!(await confirmSize(sumSize(uwP), plural(uwP.length, 'episode')))) return;
          await enqueue({ server_id: sid, season_rating_key: season.rating_key, unwatched_only: true });
        }) }, 'Download unwatched: ' + countSize(uwP)) : null,
        allP.length ? h('button', { class: 'btn small', onclick: act(async () => {
          if (!(await confirmSize(sumSize(allP), plural(allP.length, 'episode')))) return;
          await enqueue({ server_id: sid, season_rating_key: season.rating_key });
        }) }, 'Download season: ' + countSize(allP)) : h('span', { class: 'tag ok' }, 'All downloaded or queued')) : null);
    if (season && season.rating_key === focusSeasonRk) focusEl = header;
    body.appendChild(header);
    body.appendChild(h('div', { class: 'eplist' }, eps.map((e) => episodeRow(e, {
      thumb: imgUrl(sid, e.thumb, 400, 225),
      tags: [e.size_bytes ? h('span', { class: 'tag', title: 'File size' }, fmtBytes(e.size_bytes)) : null, downloadState(e)],
      actions: onlineItemActions(sid, e),
    }))));
  }
  if (focusEl) setTimeout(() => focusEl.scrollIntoView({ block: 'start' }), 50);
}

function onlineItemActions(sid, e, opts = {}) {
  const out = [];
  const name = e.kind === 'episode' ? epCode(e) + ' ' + e.title : e.title;
  const watchedNow = (e.view_count || 0) > 0;
  const resumable = (e.view_offset_ms || 0) > 10000;
  const playIt = (fromStart) => act(() => playItem(sid, e.rating_key, fromStart));
  const downloading = !e.downloaded && e.download && e.download.state !== 'completed' && e.download.state !== 'failed';
  out.push(h('button', { class: 'btn small primary', title: e.downloaded ? 'Play the downloaded file' : downloading ? 'Play while it downloads: ' + readyText(e.download.readiness) : 'Stream from the server', onclick: playIt(false) },
    resumable ? '▶ Resume ' + fmtClock(e.view_offset_ms) : '▶ Play'));
  if (downloading && readyShort(e.download.readiness)) out.push(h('span', { class: 'small muted ready-hint' }, readyShort(e.download.readiness)));
  if (resumable) out.push(h('button', { class: 'btn small wide-only', onclick: playIt(true) }, 'From start'));
  if (e.download && e.download.state === 'failed') {
    out.push(h('button', { class: 'btn small', title: e.download.error || '', onclick: act(async () => { await post('/api/downloads/' + e.download.id + '/retry'); softRefresh(200); }, 'Retrying') }, 'Retry download'));
  } else if (pendingDl(e)) {
    out.push(h('button', { class: 'btn small', title: e.size_bytes ? fmtBytes(e.size_bytes) : '', onclick: act(async () => {
      if (!(await confirmSize(e.size_bytes || 0, '“' + name + '”'))) return;
      await enqueue({ server_id: sid, rating_key: e.rating_key });
    }) }, '↓ Download'));
  }
  out.push(moreMenu([
    resumable ? { label: 'Play from the start', cls: 'narrow-only', fn: playIt(true) } : null,
    { label: watchedNow ? 'Mark unwatched' : 'Mark watched', fn: act(() => setWatched(sid, e.rating_key, !watchedNow, name)) },
    { label: e.downloaded ? 'Subtitles…' : 'Subtitles (fetch after download)…', fn: () => openSubtitles(sid, e.rating_key, name) },
    opts.noDetails ? null : { label: 'Details', fn: () => { location.hash = '#/browse/' + enc(sid) + '/item/' + enc(e.rating_key); } },
  ], 'More actions for ' + name));
  return out;
}

async function browseItem(body, sid, rk) {
  const d = await api('/api/servers/' + enc(sid) + '/items/' + enc(rk));
  const it = d.item;
  const isEp = it.kind === 'episode';
  const watch = d.remote_watch || {};
  const e = { ...it, view_count: watch.view_count, view_offset_ms: watch.view_offset_ms, downloaded: !!d.local, download: d.download, size_bytes: it.part_size || it.size_bytes };
  if (isEp && it.show_rating_key) body.appendChild(h('a', { class: 'back', href: '#/browse/' + enc(sid) + '/show/' + enc(it.show_rating_key) }, '← ' + (it.show_title || 'Show')));
  const streams = d.streams || [];
  const audio = streams.filter((s) => s.stream_type === 2);
  const subs = streams.filter((s) => s.stream_type === 3);
  const prog = it.duration_ms && watch.view_offset_ms ? watch.view_offset_ms / it.duration_ms : 0;
  body.appendChild(h('div', { class: 'hero' },
    poster(imgUrl(sid, it.thumb, isEp ? 640 : 300, isEp ? 360 : 450), it.title, { wide: isEp, watched: (watch.view_count || 0) > 0 && !prog, progress: prog }),
    h('div', { class: 'info' },
      h('h1', null, isEp ? epCode(it) + ' · ' + it.title : it.title),
      isEp ? h('div', { class: 'muted' }, it.show_title) : null,
      h('div', { class: 'meta' }, [it.year, fmtDur(it.duration_ms), e.size_bytes ? fmtBytes(e.size_bytes) : null, it.container, (watch.view_count || 0) > 0 ? 'Watched' : null].filter(Boolean).map((x) => h('span', null, x))),
      h('p', { class: 'summary clamp' }, it.summary || ''),
      audio.length ? h('div', { class: 'small' }, h('span', { class: 'muted' }, 'Audio: '), audio.map((s) => s.display_title || langName(s.language_code) || s.codec).join(', ')) : null,
      h('div', { class: 'small' }, h('span', { class: 'muted' }, 'Subtitles on the server: '), subs.length ? subs.map((s) => (s.display_title || langName(s.language_code) || '?') + (s.key ? '' : ' (in the video)')).join(', ') : 'none'),
      h('div', { class: 'row actionbar dock' }, downloadState(e), onlineItemActions(sid, e, { noDetails: true }),
        h('button', { class: 'btn small wide-only', title: e.downloaded ? '' : 'Choose subtitle languages now; they are fetched after the download', onclick: () => openSubtitles(sid, rk, isEp ? epCode(it) + ' ' + it.title : it.title) }, 'Subtitles…')))));
}

// ---------------- downloads + rules ----------------
async function viewDownloads(root) {
  const [dls, rules] = await Promise.all([api('/api/downloads'), api('/api/rules')]);
  S.downloads = dls;
  const signedIn = !!(S.auth && S.auth.signed_in);
  const active = dls.filter((d) => d.state !== 'completed');
  const done = dls.filter((d) => d.state === 'completed').sort((a, b) => (b.completed_at || 0) - (a.completed_at || 0));
  const has = (f) => active.some(f);
  root.appendChild(h('div', { class: 'row spread' }, h('h1', null, 'Downloads'),
    h('div', { class: 'row' },
      has((d) => d.state === 'downloading' || d.state === 'queued') ? h('button', { class: 'btn', onclick: act(async () => { await post('/api/downloads/pause-all'); softRefresh(200); }) }, '⏸ Pause all') : null,
      has((d) => d.state === 'paused') ? h('button', { class: 'btn', onclick: act(async () => { await post('/api/downloads/resume-all'); softRefresh(200); }) }, '▶ Resume all') : null,
      signedIn && has((d) => d.state === 'failed' || d.error) ? h('button', { class: 'btn', title: 'Retry failed and waiting downloads immediately', onclick: act(async () => { await post('/api/downloads/retry-now'); softRefresh(300); }, 'Retrying') }, 'Retry failed') : null,
      signedIn ? h('button', { class: 'btn', title: 'Check rules and watch state now', onclick: act(() => post('/api/sync'), 'Sync started') }, '↻ Sync now') : null)));
  const blocked = blockedReason();
  if (blocked && active.some((d) => d.state === 'queued' || d.state === 'downloading')) {
    root.appendChild(h('div', { class: 'banner', role: 'status' },
      h('div', { class: 'grow' }, h('b', null, blocked), h('div', { class: 'small' }, /wi-?fi/i.test(blocked)
        ? 'Downloads continue by themselves when you are on Wi-Fi.'
        : 'Downloads continue by themselves when the connection is back.')),
      /wi-?fi/i.test(blocked) && feature('wifi_only') ? h('a', { class: 'btn small', href: '#/settings' }, 'Settings') : null));
  }
  const power = powerIssue();
  if (power && active.some((d) => d.state === 'queued' || d.state === 'downloading')) {
    root.appendChild(h('div', { class: 'banner', role: 'status' },
      h('div', { class: 'grow' }, h('b', null, 'Background downloads may stop'), h('div', { class: 'small' }, power + ' Set battery usage to “Unrestricted” to keep them running.')),
      h('button', { class: 'btn small', onclick: openBatterySettings }, 'Battery settings')));
  }
  root.appendChild(h('h2', null, 'Queue (' + active.length + ')'));
  if (active.length) root.appendChild(h('p', { class: 'muted small' }, 'Downloads run top to bottom. Episodes of a show stay in episode order; moving one moves its show.'));
  if (!active.length) root.appendChild(h('div', { class: 'muted' }, signedIn ? 'The queue is empty. Pick something to download under Browse.' : 'The queue is empty.'));
  else root.appendChild(h('div', null, active.map(downloadRow)));

  root.appendChild(h('h2', null, 'Rules'));
  root.appendChild(h('p', { class: 'muted small' }, 'Rules keep the next unwatched episodes downloaded, strictly in order, and can clean up watched ones.'));
  root.appendChild(rulesTable(rules));

  if (done.length) {
    const list = h('div', { class: 'hidden', id: uid('done') }, done.map(downloadRow));
    root.appendChild(h('div', { class: 'row spread' }, h('h2', null, 'Completed (' + done.length + ')'),
      h('button', { class: 'btn small', 'aria-expanded': 'false', 'aria-controls': list.id, onclick: (ev) => {
        list.classList.toggle('hidden');
        const shown = !list.classList.contains('hidden');
        ev.currentTarget.textContent = shown ? 'Hide' : 'Show';
        ev.currentTarget.setAttribute('aria-expanded', String(shown));
      } }, 'Show')));
    root.appendChild(list);
  }
}

function dlSubText(d) {
  const parts = [];
  parts.push(fmtBytes(dlBytes(d)) + (d.bytes_total ? ' of ' + fmtBytes(d.bytes_total) : ''));
  if (d.state === 'downloading' && d.speed_bps) parts.push(fmtBytes(d.speed_bps) + '/s');
  if (d.state === 'downloading' && d.eta_secs !== null && d.eta_secs !== undefined) parts.push(fmtEta(d.eta_secs) + ' left');
  if (d.attempts > 1 && d.state !== 'completed') parts.push('attempt ' + d.attempts);
  return parts.join(' · ');
}

function downloadRow(d) {
  const pct = d.bytes_total ? Math.min(100, 100 * dlBytes(d) / d.bytes_total) : (d.state === 'completed' ? 100 : 0);
  const actions = [];
  const icon = (label, glyph, fn, cls) => h('button', { class: 'btn small icon' + (cls ? ' ' + cls : ''), title: label, 'aria-label': label + ': ' + d.name, onclick: act(fn) }, glyph);
  if (d.state === 'failed') {
    actions.push(h('button', { class: 'btn small', onclick: act(async () => { await post('/api/downloads/' + d.id + '/retry'); softRefresh(200); }) }, 'Retry'));
  } else if (d.state === 'paused') {
    actions.push(icon('Resume', '▶', async () => { await post('/api/downloads/' + d.id + '/resume'); softRefresh(200); }));
  } else if (d.state === 'downloading' || d.state === 'queued') {
    actions.push(icon('Pause', '⏸', async () => { await post('/api/downloads/' + d.id + '/pause'); softRefresh(200); }));
    if (d.state === 'queued' && d.error) actions.push(h('button', { class: 'btn small', onclick: act(async () => { await post('/api/downloads/' + d.id + '/retry'); softRefresh(200); }) }, 'Retry now'));
  }
  const movable = d.state === 'queued' || d.state === 'downloading' || d.state === 'paused';
  const move = async (action) => { await post('/api/downloads/' + d.id + '/' + action); softRefresh(150); };
  if (movable) {
    const mv = (action, title, glyph) => icon(title, glyph, () => move(action), 'wide-only');
    actions.push(mv('top', 'Move to top (whole show)', '⤒'), mv('up', 'Move up', '↑'), mv('down', 'Move down', '↓'), mv('bottom', 'Move to bottom', '⤓'));
  }
  if (d.state === 'completed') actions.push(h('button', { class: 'btn small', onclick: act(() => playItem(d.server_id, d.rating_key, false)) }, '▶ Play'));
  else if (d.state !== 'failed' && d.bytes_total) {
    // Play while it downloads: the download follows the player.
    actions.unshift(h('button', { class: 'btn small primary', title: readyText(d.readiness), 'aria-label': 'Play while downloading: ' + d.name, onclick: act(() => playItem(d.server_id, d.rating_key, false)) }, d.playing ? '▶ Playing' : '▶ Play'));
  }
  const remove = async () => {
    const cb = h('input', { type: 'checkbox', checked: true });
    const ok = await confirmDialog('Remove download', 'Remove “' + d.name + '” from the list?', 'Remove', h('label', { class: 'check' }, cb, 'Also delete downloaded files'));
    if (!ok) return;
    await del('/api/downloads/' + d.id + '?delete_files=' + (cb.checked ? 'true' : 'false'));
    softRefresh(100);
  };
  actions.push(icon('Remove', '✕', remove, 'danger wide-only'));
  // Phones: queue order and removal live in the "⋯" sheet instead of five small buttons.
  const sheet = moreMenu([
    movable ? { label: '⤒ Move to top (whole show)', fn: act(() => move('top')) } : null,
    movable ? { label: '↑ Move up', fn: act(() => move('up')) } : null,
    movable ? { label: '↓ Move down', fn: act(() => move('down')) } : null,
    movable ? { label: '⤓ Move to bottom', fn: act(() => move('bottom')) } : null,
    { label: '✕ Remove…', danger: true, fn: act(remove) },
  ], 'More actions for ' + d.name);
  sheet.classList.add('narrow-only');
  actions.push(sheet);
  return h('div', { class: 'dl ' + d.state, 'data-dl': d.id },
    h('div', { class: 'name', title: d.name }, d.name),
    h('div', { class: 'actions' }, actions),
    h('div', { class: 'progress' },
      h('div', { class: 'bar', role: 'progressbar', 'aria-label': 'Progress', 'aria-valuemin': '0', 'aria-valuemax': '100', 'aria-valuenow': String(Math.round(pct)) }, h('i', { style: { width: pct.toFixed(1) + '%' } })),
      h('div', { class: 'sub' }, h('span', { class: 'state ' + d.state }, d.state), ' ', h('span', { class: 'dl-text' }, dlSubText(d)),
        d.state !== 'completed' && d.state !== 'failed' && d.bytes_total ? h('div', { class: 'small muted ready-hint' }, d.playing ? 'Playing while it downloads' : readyText(d.readiness)) : null,
        d.state === 'queued' && blockedReason() ? h('div', { class: 'warn-text' }, blockedReason()) : null,
        d.error && d.state !== 'completed' ? h('div', { class: (d.state === 'failed' ? 'err-text' : 'muted') + ' wrap' }, d.state === 'failed' ? d.error : 'Waiting: ' + d.error) : null)));
}

function rulesTable(rules) {
  const serverName = (id) => (S.servers.find((s) => s.id === id) || {}).name || id;
  const cols = ['Rule', 'Keep unwatched', 'Delete watched', 'After (hours)', 'Specials', 'Enabled', 'Downloaded', ''];
  const table = h('table', { class: 'rules' },
    h('thead', null, h('tr', null, cols.map((t) => h('th', { scope: 'col' }, t)))));
  const tbody = h('tbody');
  for (const r of rules) {
    const keep = h('input', { type: 'number', min: 0, max: 500, value: r.keep_unwatched, 'aria-label': 'Keep unwatched for ' + r.title });
    const delW = h('input', { type: 'checkbox', checked: r.delete_watched, 'aria-label': 'Delete watched for ' + r.title });
    const hours = h('input', { type: 'number', min: 0, value: r.delete_after_hours, 'aria-label': 'Delete after hours for ' + r.title });
    const spec = h('input', { type: 'checkbox', checked: r.include_specials, 'aria-label': 'Include specials for ' + r.title });
    const en = h('input', { type: 'checkbox', checked: r.enabled, 'aria-label': 'Rule enabled for ' + r.title });
    const kindLabel = r.kind === 'show' ? 'Show' : r.kind === 'on_deck' ? 'Continue Watching' : 'Watchlist';
    const td = (i, ...c) => h('td', { 'data-label': cols[i] }, ...c);
    tbody.appendChild(h('tr', null,
      td(0, h('div', null, r.kind === 'show' && r.target_rating_key ? h('a', { class: 'link', href: '#/browse/' + enc(r.server_id) + '/show/' + enc(r.target_rating_key) }, r.title) : r.title),
        h('div', { class: 'small muted' }, kindLabel + ' · ' + serverName(r.server_id))),
      td(1, keep), td(2, h('label', { class: 'check' }, delW)), td(3, hours), td(4, h('label', { class: 'check' }, spec)), td(5, h('label', { class: 'check' }, en)),
      td(6, h('span', { class: 'muted' }, (r.downloads_completed || 0) + ' of ' + (r.downloads_total || 0) + ' downloaded')),
      h('td', { class: 'actions-cell' }, h('div', { class: 'row' },
        h('button', { class: 'btn small', onclick: act(async () => {
          await put('/api/rules/' + r.id, { keep_unwatched: parseInt(keep.value, 10) || 0, delete_watched: delW.checked, delete_after_hours: parseInt(hours.value, 10) || 0, include_specials: spec.checked, enabled: en.checked });
          softRefresh(300);
        }, 'Rule saved') }, 'Save'),
        h('button', { class: 'btn small danger', onclick: act(async () => {
          if (!await confirmDialog('Delete rule', 'Delete the rule “' + r.title + '”? Downloaded files are kept; episodes still waiting in the queue for this rule are removed.', 'Delete')) return;
          const res = await del('/api/rules/' + r.id);
          toast('Rule deleted' + (res && res.removed_downloads ? '; removed ' + plural(res.removed_downloads, 'queued episode') : ''), 'ok');
          softRefresh(100);
        }) }, 'Delete')))));
  }
  if (!rules.length) tbody.appendChild(h('tr', null, h('td', { colspan: 8, class: 'muted' }, 'No rules yet. Open a show under Browse and choose “Keep updated”.')));
  table.appendChild(tbody);

  // Add Continue Watching / Watchlist rules (with a preview of what would be downloaded).
  if (!(S.auth && S.auth.signed_in) || !S.servers.length) return h('div', { class: 'card' }, table);
  const srv = h('select', { 'aria-label': 'Server' }, S.servers.map((s) => h('option', { value: s.id }, s.name)));
  const kind = h('select', { 'aria-label': 'Rule type' }, h('option', { value: 'on_deck' }, 'Continue Watching'), h('option', { value: 'watchlist' }, 'Watchlist'));
  const n = h('input', { type: 'number', min: 1, max: 100, value: 2, 'aria-label': 'Episodes to keep per show' });
  const add = h('div', { class: 'row add-rule', style: { marginTop: '12px' } }, h('span', { class: 'muted' }, 'Add rule:'), kind, h('span', { class: 'muted' }, 'on'), srv, h('span', { class: 'muted' }, 'keep'), n,
    h('button', { class: 'btn small', onclick: act(async () => {
      const body = { server_id: srv.value, kind: kind.value, title: kind.value === 'on_deck' ? 'Continue Watching' : 'Watchlist', keep_unwatched: parseInt(n.value, 10) || 1 };
      let p = null;
      try { p = await post('/api/rules/preview', body); } catch (e) { /* preview is optional */ }
      if (p) {
        const list = h('div', { class: 'list scroll' }, p.items.map((i) => h('div', null, h('span', { class: 'grow' }, i.title), h('span', { class: 'small muted' }, i.size_bytes ? fmtBytes(i.size_bytes) : '?'))));
        const ok = await confirmDialog('Add ' + body.title + ' rule', p.items.length ? 'This will download ' + countSize(p.items, 'item') + ' now:' : 'Nothing new to download right now.', 'Add rule', p.items.length ? list : null);
        if (!ok) return;
        if (p.total_bytes && !(await confirmSize(p.total_bytes, 'This rule'))) return;
      }
      await post('/api/rules', body);
      toast('Rule added', 'ok');
      softRefresh(100);
    }) }, 'Add…'));
  return h('div', { class: 'card' }, table, add);
}

/** Update download rows and state tags in place from a progress event (no re-render). */
function onProgress(ev) {
  const apply = (d) => {
    d.bytes_done = ev.bytes_done;
    if (ev.bytes_received !== undefined) d.bytes_received = ev.bytes_received;
    d.bytes_total = ev.bytes_total ?? d.bytes_total;
    d.speed_bps = ev.speed_bps;
    d.eta_secs = d.bytes_total && ev.speed_bps ? Math.round((d.bytes_total - dlBytes(d)) / ev.speed_bps) : null;
    d.state = 'downloading';
  };
  const d = S.downloads.find((x) => x.id === ev.id);
  if (d) apply(d);
  const tagged = S.dlById[ev.id];
  if (tagged && tagged !== d) apply(tagged);
  for (const el of document.querySelectorAll('[data-dl-tag="' + ev.id + '"]')) {
    el.textContent = dlLabel(tagged || d || { state: 'downloading', bytes_done: ev.bytes_done, bytes_received: ev.bytes_received, bytes_total: ev.bytes_total });
    if (el.classList.contains('tag')) el.className = 'tag state-downloading';
  }
  const row = document.querySelector('.dl[data-dl="' + ev.id + '"]');
  if (!row || !d) return;
  const pct = d.bytes_total ? Math.min(100, 100 * dlBytes(d) / d.bytes_total) : 0;
  row.querySelector('.bar > i').style.width = pct.toFixed(1) + '%';
  row.querySelector('.bar').setAttribute('aria-valuenow', String(Math.round(pct)));
  row.querySelector('.dl-text').textContent = dlSubText(d);
}

// ---------------- subtitles dialog ----------------
function langLabel(code, name) { return name ? name + ' (' + code + ')' : (code || 'und'); }
function fmtWhen(ms) {
  if (!ms) return '';
  const s = Math.round((ms - Date.now()) / 1000);
  if (s <= 0) return 'soon';
  return 'in ' + fmtEta(s);
}

async function openSubtitles(sid, rk, title) {
  const body = h('div', null, loading());
  const m = openModal('Subtitles', h('div', null, h('div', { class: 'muted', style: { marginBottom: '8px' } }, title || ''), body),
    { onClose: () => { if (S.subsDialog && S.subsDialog.rk === rk) S.subsDialog = null; } });
  void m;
  await loadLangs();
  const base = '/api/items/' + enc(sid) + '/' + enc(rk) + '/subtitles';
  let lastLang = null;
  let lastResults = null; // keep search results across refreshes
  const results = h('div', { 'aria-live': 'polite' });
  const refresh = async () => {
    let d;
    try { d = await api(base); } catch (e) { clear(body).appendChild(errorBox(e, refresh)); return; }
    clear(body);
    const downloaded = d.downloaded !== false;
    lastLang = lastLang || (d.preferred && d.preferred[0]) || 'eng';
    if (d.busy) body.appendChild(h('div', { class: 'tag want', style: { marginBottom: '8px' } }, 'Fetching subtitles…'));
    if (!downloaded) body.appendChild(h('p', { class: 'note' }, 'This video is not downloaded yet. Choose the languages you want: the subtitles are fetched automatically right after the download finishes.'));
    if (d.online_error) body.appendChild(h('p', { class: 'small muted' }, 'Could not ask the server right now (' + d.online_error + '); showing what is known.'));

    if (downloaded) {
      body.appendChild(h('h3', null, 'Subtitle files on ' + here()));
      body.appendChild(d.local.length ? h('div', { class: 'list' }, d.local.map((s) => h('div', null,
        h('span', { class: 'tag sub', title: s.language || '' }, langName(s.language || 'und')),
        h('span', { class: 'grow', title: s.local_path }, s.title || s.local_path.split(/[\\/]/).pop()),
        s.exists === false ? h('span', { class: 'tag err' }, 'file missing') : null,
        h('span', { class: 'small muted' }, s.source + (s.forced ? ' · forced' : '') + (s.hearing_impaired ? ' · SDH' : '')),
        h('button', { class: 'btn small danger', onclick: act(async () => { await del('/api/subtitles/' + s.id); refresh(); }) }, 'Delete')))) : h('div', { class: 'muted' }, 'No subtitle files downloaded.'));
    }

    body.appendChild(h('h3', null, 'Inside the video file'));
    if (!d.embedded_known) body.appendChild(h('div', { class: 'muted small' }, 'Not known yet (checked when the server is reachable).'));
    else body.appendChild(d.embedded.length ? h('div', { class: 'list' }, d.embedded.map((t) => h('div', null,
      h('span', { class: 'tag', title: t.language || '' }, langName(t.language || 'und')),
      h('span', { class: 'grow' }, t.title || 'Track'),
      h('span', { class: 'small muted' }, [t.codec, t.forced ? 'forced' : null, t.hearing_impaired ? 'SDH' : null].filter(Boolean).join(' · '))))) : h('div', { class: 'muted' }, 'No embedded subtitle tracks.'));
    if ((d.server_external || []).length) {
      body.appendChild(h('h3', null, 'Subtitle files on the Plex server'));
      body.appendChild(h('div', { class: 'list' }, d.server_external.map((t) => h('div', null,
        h('span', { class: 'tag' }, langName(t.language || 'und')),
        h('span', { class: 'grow' }, t.title && t.title !== langName(t.language) ? t.title : (t.codec ? t.codec.toUpperCase() + ' file' : 'Subtitle file'))))));
    }

    body.appendChild(h('h3', null, 'Wanted languages'));
    body.appendChild(h('p', { class: 'small muted' }, 'Wanted subtitles are fetched automatically whenever a connection is available, even on weak networks.'));
    if (d.wants.length) {
      body.appendChild(h('div', { class: 'list' }, d.wants.map((w) => h('div', { class: 'wrap-row' },
        h('span', { class: 'tag ' + (w.state === 'done' ? 'ok' : w.state === 'not_found' ? 'err' : 'want') }, w.language_name || langName(w.language)),
        h('span', { class: 'grow' },
          (w.state === 'done' ? 'Downloaded' : w.state === 'not_found' ? 'Not found yet' : 'Waiting' + (w.next_try ? ', next try ' + fmtWhen(w.next_try) : '')) +
          (w.attempts ? ' · ' + plural(w.attempts, 'attempt') : ''),
          w.last_error && w.state !== 'done' ? h('div', { class: 'small err-text wrap' }, w.last_error + (downloaded ? ' — you can also pick one yourself under “Search now”.' : '')) : null)))));
      if (d.wants.some((w) => w.state !== 'done')) {
        body.appendChild(h('div', { class: 'row', style: { marginTop: '8px' } },
          h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/retry'); refresh(); }, 'Retrying') }, 'Retry now')));
      }
    } else body.appendChild(h('div', { class: 'muted' }, 'None.'));
    const missing = (d.missing_langs || (d.missing || []).map((c) => ({ language: c, language_name: langName(c) })))
      .filter((m2) => !d.wants.some((w) => w.language === m2.language && w.state !== 'not_found'));
    if (missing.length) {
      body.appendChild(h('div', { class: 'row', style: { marginTop: '10px' } },
        h('span', { class: 'muted small' }, 'Missing in your languages:'),
        missing.map((m2) => h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/want', { language: m2.language }); refresh(); }, 'Added') }, 'Want ' + (m2.language_name || m2.language)))));
    }
    const wantLang = langSelect(lastLang, d.preferred, 'Language to want');
    body.appendChild(h('div', { class: 'row', style: { marginTop: '8px' } }, wantLang,
      h('button', { class: 'btn small', onclick: act(async () => { lastLang = wantLang.value; await post(base + '/want', { language: wantLang.value }); refresh(); }, 'Added') }, 'Want this language')));

    if (downloaded) {
      body.appendChild(h('h3', null, 'Search now'));
      const lang = langSelect(lastLang, d.preferred, 'Search language');
      body.appendChild(h('form', { class: 'row', onsubmit: (e) => { e.preventDefault(); doSearch(lang.value); } }, lang, h('button', { class: 'btn small primary', type: 'submit' }, 'Search')));
      body.appendChild(results);
      if (lastResults) renderResults(lastResults);

      if (!isAndroid()) body.appendChild(h('h3', null, 'Import a file'));
      const path = h('input', { type: 'text', placeholder: 'C:\\path\\to\\subtitle.srt', 'aria-label': 'Subtitle file path', style: { flex: '1' } });
      const ilang = langSelect(lastLang, d.preferred, 'Subtitle language');
      if (!isAndroid()) body.appendChild(h('div', { class: 'row' }, path, ilang,
        h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/import', { path: path.value, language: ilang.value || null }); refresh(); }, 'Imported') }, 'Import')));
    }
  };
  const CONF = {
    confirmed: { rank: 0, label: 'Exact match', cls: 'ok' },
    uncertain: { rank: 1, label: 'Likely', cls: 'want' },
    mismatch: { rank: 2, label: 'Different title?', cls: 'err' },
  };
  const conf = (c) => CONF[c.confidence] || CONF.uncertain;
  const candRow = (c) => {
    const cf = conf(c);
    const scoreTip = c.score !== null && c.score !== undefined ? 'Score ' + c.score : '';
    return h('div', { class: 'wrap-row' },
      h('span', { class: 'tag', title: c.language || '' }, langName(c.language || c.raw_language || '?')),
      h('span', { class: 'grow', title: c.file_name || c.title || '' }, c.title || c.file_name || '(untitled)',
        h('div', { class: 'small muted' }, [c.provider || c.source, c.downloads ? c.downloads + ' downloads' : null, c.hearing_impaired ? 'SDH' : null,
          c.forced ? 'forced' : null, c.ai_translated ? 'AI translated' : null].filter(Boolean).join(' · '))),
      h('span', { class: 'tag ' + cf.cls, title: scoreTip }, cf.label),
      h('button', { class: 'btn small', onclick: act(async () => {
        if (c.confidence !== 'confirmed') {
          const ok = await confirmDialog('Use this subtitle?', c.confidence === 'mismatch'
            ? '“' + (c.title || c.file_name) + '” looks like it belongs to a different title. Timing may not match. Use it anyway?'
            : 'This subtitle probably fits, but the release name could not be confirmed. Use it?', 'Use it');
          if (!ok) return;
        }
        await post(base + '/fetch', { candidate: c });
        refresh();
      }, 'Subtitle downloaded') }, 'Get'));
  };
  const renderResults = (res) => {
    clear(results);
    for (const err of res.errors || []) results.appendChild(h('div', { class: 'small err-text', style: { marginTop: '6px' } }, err));
    if (!res.candidates.length) { results.appendChild(h('div', { class: 'muted', style: { marginTop: '8px' } }, 'No results.')); return; }
    const sorted = res.candidates.map((c, i) => ({ c, i })).sort((a, b) => (conf(a.c).rank - conf(b.c).rank) || (a.i - b.i)).map((x) => x.c);
    const good = sorted.filter((c) => c.confidence !== 'mismatch');
    const bad = sorted.filter((c) => c.confidence === 'mismatch');
    if (good.length) results.appendChild(h('div', { class: 'list', style: { marginTop: '8px' } }, good.map(candRow)));
    else results.appendChild(h('div', { class: 'muted', style: { marginTop: '8px' } }, 'No results that match this title.'));
    if (bad.length) {
      const more = h('div', { class: 'list hidden', style: { marginTop: '8px' } }, bad.map(candRow));
      results.appendChild(h('button', { class: 'btn small link-btn', style: { marginTop: '8px' }, 'aria-expanded': 'false', onclick: (ev) => {
        more.classList.toggle('hidden');
        const shown = !more.classList.contains('hidden');
        ev.currentTarget.setAttribute('aria-expanded', String(shown));
        ev.currentTarget.textContent = (shown ? 'Hide ' : 'Show ') + plural(bad.length, 'result') + ' for other titles';
      } }, 'Show ' + plural(bad.length, 'result') + ' for other titles'));
      results.appendChild(more);
    }
  };
  const doSearch = async (l) => {
    lastLang = l;
    clear(results).appendChild(loading('Searching…'));
    try { lastResults = await post(base + '/search', { language: l }); renderResults(lastResults); }
    catch (e) { clear(results).appendChild(errorBox(e)); }
  };
  S.subsDialog = { sid, rk, refresh };
  await refresh();
}

// ---------------- settings ----------------
/** libmpv status with install button and live progress (polls while installing). */
function playerComponent(lib) {
  const box = h('div', { class: 'stack' });
  let timer = null;
  const render = (lib) => {
    clear(box);
    if (!lib) { box.appendChild(h('span', { class: 'muted' }, 'unknown')); return; }
    const inst = lib.install || {};
    const busy = inst.state === 'downloading' || inst.state === 'extracting';
    if (lib.available) {
      box.appendChild(h('div', null, 'Built-in player ready', h('div', { class: 'small muted' }, lib.path || '')));
    } else {
      box.appendChild(h('div', { class: 'err-text' }, 'Built-in player not installed: videos open in your default player (no resume tracking).'));
      if (lib.error) box.appendChild(h('div', { class: 'small muted' }, lib.error));
    }
    if (busy) {
      const pct = inst.bytes_total ? Math.min(100, 100 * inst.bytes_done / inst.bytes_total) : 0;
      box.appendChild(h('div', null,
        h('div', { class: 'small' }, (inst.state === 'extracting' ? 'Extracting ' : 'Downloading ') + (inst.asset || 'libmpv') + (inst.bytes_total ? ' · ' + fmtBytes(inst.bytes_done) + ' of ' + fmtBytes(inst.bytes_total) : '')),
        h('div', { class: 'bar', style: { maxWidth: '420px', marginTop: '4px' } }, h('i', { style: { width: pct.toFixed(1) + '%' } }))));
    } else if (inst.state === 'failed') {
      box.appendChild(h('div', { class: 'small err-text' }, 'Install failed: ' + (inst.error || 'unknown error')));
    } else if (inst.state === 'done') {
      box.appendChild(h('div', { class: 'small', style: { color: 'var(--ok)' } }, 'Installed' + (inst.path ? ': ' + inst.path : '')));
    }
    if (!lib.available && !busy) {
      box.appendChild(h('div', null, h('button', { class: 'btn small', type: 'button', onclick: act(async () => { await post('/api/player/install'); poll(); }) },
        inst.state === 'failed' ? 'Retry install' : 'Install player component')));
      box.appendChild(h('div', { class: 'small muted' }, 'Downloads libmpv (about 30 MB) into ' + (lib.install_dir || 'the app folder') + '.'));
    }
    if (busy) poll();
  };
  const poll = () => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      if (!box.isConnected) return;
      try { const p = await api('/api/player'); render(p.libmpv); } catch (e) { /* retry on next poll */ timer = setTimeout(poll, 2000); }
    }, 1000);
  };
  render(lib);
  return box;
}

/** Fixed media location (Android app storage): where it is and how much room is left. */
function storageRow(s, st, f) {
  delete f.media_dir;
  const free = st && st.disk_free_bytes !== null && st.disk_free_bytes !== undefined ? fmtBytes(st.disk_free_bytes) + ' free' : null;
  return [h('span', { class: 'label' }, 'Storage'),
    h('div', null, h('div', null, isAndroid() ? 'App storage on this device' : 'Media folder', free ? h('b', null, ' · ' + free) : null),
      h('div', { class: 'small muted wrap' }, s.media_dir)),
    isAndroid() ? h('div', { class: 'help' }, 'Downloads are kept in the app’s own storage. Uninstalling the app deletes them.') : null];
}

/** Settings → App updates. Preview can install the regular app alongside its own library. */
function updateCard() {
  const box = h('div', { class: 'stack' });
  let timer = null;
  let lost = 0;
  let restarting = false;
  const poll = (ms) => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      if (!box.isConnected) return;
      try { render(await api('/api/update')); lost = 0; }
      catch (e) {
        clear(box);
        box.appendChild(h('div', { class: 'small muted' }, restarting
          ? 'Restarting Plex Offline. You can close this tab when the new one opens.'
          : 'Waiting for Plex Offline…'));
        if (++lost < 60) poll(2000);
        else box.appendChild(h('button', { type: 'button', class: 'btn small', onclick: () => poll(0) }, 'Retry'));
      }
    }, ms);
  };
  const check = act(async () => {
    const result = post('/api/update/check');
    poll(300);
    try { render(await result); } finally { if (box.isConnected) poll(300); }
  });
  const install = (u) => act(async () => {
    const separate = u.target === 'android_preview';
    if (separate && !await confirmDialog(
      u.regular_version ? 'Update the regular app?' : 'Install the regular app?',
      'Plex Offline and Preview have separate libraries. Your Preview downloads and settings stay in Preview.',
      u.regular_version ? 'Update regular app' : 'Install regular app')) return;
    await post(separate ? '/api/update/install-regular' : '/api/update/install');
    poll(100);
  });
  const prerelease = (u) => act(async () => {
    render({ ...u, state: 'checking', channel: 'prerelease' });
    let result;
    try { result = await post('/api/update/check-prerelease'); }
    catch (e) { render(u); throw e; }
    if (!box.isConnected) return;
    render(result);
    const offer = result.prerelease;
    if (result.channel !== 'prerelease' || result.state !== 'idle' || !offer) return;
    const separate = result.target === 'android_preview';
    const label = separate ? (result.regular_version ? 'Update regular app' : 'Install regular app') : 'Install prerelease';
    const note = separate ? ' The regular app installs separately. Your Preview library stays here.'
      : isAndroid() ? ' Android will ask before installing.' : ' Plex Offline will restart.';
    if (!await confirmDialog('Install prerelease ' + offer.tag + '?',
      fmtBytes(offer.size) + ' · Prereleases may be unstable.' + note, label,
      h('a', { href: offer.url, target: '_blank', rel: 'noopener noreferrer', onclick: openExternal }, 'What’s new'))) return;
    await post('/api/update/install-prerelease', { tag: offer.tag, separate });
    poll(100);
  });
  const cancel = act(async () => { await post('/api/update/cancel'); poll(100); });
  const render = (u) => {
    clearTimeout(timer);
    clear(box);
    restarting = u.state === 'restarting';
    const busy = u.state === 'downloading' || u.state === 'checking' || restarting;
    const preview = u.target === 'android_preview';
    const rel = u.latest;
    const testing = u.channel === 'prerelease';
    const active = testing ? u.prerelease : rel;
    const version = active && (testing ? active.tag : active.version);
    box.appendChild(h('div', null, (preview ? 'Preview ' : 'This version: ') + (u.current || '?'),
      u.regular_version ? ' · Regular app ' + u.regular_version : '',
      u.checked_at ? h('span', { class: 'small muted' }, ' · checked ' + fmtAgo(u.checked_at * 1000)) : null));
    if (u.state === 'checking') box.appendChild(h('div', { class: 'small muted', role: 'status' },
      testing ? 'Checking for prereleases…' : 'Checking GitHub…'));
    if (u.state === 'downloading') {
      const pct = u.bytes_total ? Math.min(100, 100 * u.bytes_done / u.bytes_total) : 0;
      box.appendChild(h('div', null,
        h('div', { class: 'small' }, 'Downloading ' + (version || 'update') + (u.bytes_total ? ' · ' + fmtBytes(u.bytes_done) + ' of ' + fmtBytes(u.bytes_total) : '')),
        h('div', { class: 'bar', style: { maxWidth: '420px', marginTop: '4px' } }, h('i', { style: { width: pct.toFixed(1) + '%' } })),
        h('button', { class: 'btn small', type: 'button', onclick: cancel }, 'Cancel download')));
    } else if (restarting) {
      box.appendChild(h('div', null, 'Installed. Restarting into ' + (version || 'the new version') + '…'));
    } else if (u.state === 'installer_opened' && (testing ? active : u.available)) {
      box.appendChild(h('div', null, 'Follow the Android installer. If asked, allow installs from this app and try again.'));
    } else if (u.state === 'failed' && u.error) {
      box.appendChild(h('div', { class: 'small err-text' }, u.error));
    } else if (testing && u.state === 'idle' && !active) {
      box.appendChild(h('div', { class: 'small muted', role: 'status' }, 'No newer prerelease for this device.'));
    }
    if (rel && !busy) {
      const link = h('a', { href: rel.url, target: '_blank', rel: 'noopener noreferrer', onclick: openExternal }, 'What’s new');
      let label = 'Latest stable release ' + rel.version;
      if (!rel.asset && (u.supported || preview)) label += ' · No package for this device';
      else if (u.available) label = (preview ? 'Regular app ' : 'Stable version ') + rel.version + ' available';
      else if (u.supported) label += ' · Up to date';
      box.appendChild(h('div', { class: 'small muted' }, label, ' · ', link));
    }
    if (preview) {
      box.appendChild(h('div', { class: 'small muted' }, 'GitHub releases install separately. Your Preview library stays here.'));
    } else if (!u.supported) {
      box.appendChild(h('div', { class: 'small muted' }, 'This build cannot update itself. See ',
        h('a', { href: 'https://github.com/Danielv123/plex-offline/releases', target: '_blank', rel: 'noopener noreferrer', onclick: openExternal }, 'GitHub releases'), '.'));
    }
    if (!busy) {
      const label = preview ? (u.regular_version ? 'Update regular app' : 'Install regular app')
        : !testing && (u.state === 'failed' || u.state === 'installer_opened') ? 'Update again' : 'Update now';
      box.appendChild(h('div', { class: 'row' },
        u.available && (u.supported || preview) ? h('button', { class: 'btn primary small', type: 'button', onclick: install(u) },
          label + (rel && rel.size ? ' (' + fmtBytes(rel.size) + ')' : '')) : null,
        h('button', { class: 'btn small', type: 'button', onclick: check }, 'Check for updates'),
        u.supported || preview ? h('button', { class: 'btn small', type: 'button', onclick: prerelease(u) }, 'Update to prerelease') : null));
      if (u.available && u.supported) {
        box.appendChild(h('div', { class: 'small muted' }, isAndroid()
          ? 'Android will ask before installing. Your library and settings are kept.'
          : 'Plex Offline will restart and open in a new tab. Your library and settings are kept.'));
      }
    } else poll(restarting ? 1500 : 700);
  };
  (async () => {
    try {
      const u = await api('/api/update');
      if (u.state === 'idle' && (!u.checked_at || Date.now() / 1000 - u.checked_at > 3600)) {
        render({ ...u, state: 'checking' });
        await check();
      } else render(u);
    } catch (e) { clear(box); box.appendChild(h('div', { class: 'small err-text' }, 'Could not load the update status: ' + e.message)); }
  })();
  return box;
}

async function copyDiagnostics() {
  const { text } = await api('/api/diagnostics');
  try {
    await navigator.clipboard.writeText(text);
    toast('Diagnostics copied to the clipboard', 'ok');
    return;
  } catch (_) { /* show it instead */ }
  const ta = h('textarea', { class: 'diag', readonly: true, 'aria-label': 'Diagnostics text' }, text);
  openModal('Diagnostics', h('div', null, h('p', { class: 'muted small' }, 'Select all and copy. Passwords and tokens are not included.'), ta), { initialFocus: ta });
  ta.select();
}

async function viewSettings(root) {
  const [s, st, pl] = await Promise.all([api('/api/settings'), api('/api/status').catch(() => null), api('/api/player').catch(() => null)]);
  const f = {};
  const text = (k, ph) => (f[k] = h('input', { type: 'text', value: s[k] ?? '', placeholder: ph || '', autocapitalize: 'none', spellcheck: 'false' }));
  const pw = (k) => (f[k] = h('input', { type: 'password', value: s[k] ?? '', autocomplete: 'new-password' }));
  const num = (k, min, max, step) => (f[k] = h('input', { type: 'number', value: s[k], min, max, step: step || 1 }));
  const chk = (k) => (f[k] = h('input', { type: 'checkbox', checked: s[k] }));
  const list = (k, ph) => (f[k] = h('input', { type: 'text', value: (s[k] || []).join(', '), placeholder: ph, autocapitalize: 'none', spellcheck: 'false' }));
  const row = (label, input, help) => {
    const control = input.matches && input.matches('input, select, textarea') ? input : input.querySelector && input.querySelector('input, select, textarea');
    if (control && !control.id) control.id = uid('set');
    return [control ? h('label', { for: control.id }, label) : h('span', { class: 'label' }, label), input, help ? h('div', { class: 'help' }, help) : null];
  };
  // Platform features (desktop-only settings are hidden elsewhere). Unknown = show everything.
  const feat = (st && st.platform && st.platform.features) || null;
  const has = (k) => !feat || !!feat[k];
  const playerBox = playerComponent(pl && pl.libmpv);

  // Media folder: native picker + live validation.
  const media = text('media_dir');
  const mediaMsg = h('div', { class: 'help', 'aria-live': 'polite' }, 'Where downloaded movies and episodes are stored.');
  let mediaOk = true;
  const checkMedia = async () => {
    const v = media.value.trim();
    try {
      const r = await post('/api/check-dir', { path: v });
      mediaOk = r.ok;
      mediaMsg.className = 'help' + (r.ok ? '' : ' err-text');
      mediaMsg.textContent = r.ok ? 'OK' + (r.free_bytes !== null && r.free_bytes !== undefined ? ' · ' + fmtBytes(r.free_bytes) + ' free' : '') : r.error;
    } catch (e) { mediaOk = true; mediaMsg.textContent = 'Could not check the folder: ' + e.message; }
  };
  media.addEventListener('change', checkMedia);
  if (!has('choose_media_dir')) media.readOnly = true;
  const choose = h('button', { class: 'btn small', type: 'button', onclick: act(async () => {
    toast('A folder picker opened on your desktop (it may be behind this window).', 'info', 5000);
    const r = await post('/api/pick-folder');
    if (r.path) { media.value = r.path; markDirty(); await checkMedia(); }
  }) }, 'Choose…');

  const port = num('web_port', 1024, 65535);
  let portHelp = 'Takes effect after restart.';
  if (st && st.port && st.configured_port && st.port !== st.configured_port) portHelp = 'Using ' + st.port + ' because ' + st.configured_port + ' was busy. ' + portHelp;
  else if (st && st.port) portHelp = 'Currently ' + st.port + '. ' + portHelp;

  // Unsaved-changes tracking with a sticky save bar.
  let dirty = false;
  const saveBar = h('div', { class: 'savebar hidden', role: 'region', 'aria-label': 'Unsaved changes' },
    h('span', null, 'You have unsaved changes'),
    h('button', { class: 'btn', type: 'button', onclick: () => { dirty = false; S.leaveGuard = null; softRefresh(0); } }, 'Discard'),
    h('button', { class: 'btn primary', type: 'button', onclick: () => form.requestSubmit() }, 'Save settings'));
  const markDirty = () => { dirty = true; saveBar.classList.remove('hidden'); };
  S.leaveGuard = () => !dirty;

  const form = h('form', { class: 'form', onsubmit: async (e) => {
    e.preventDefault();
    if (!mediaOk) { media.focus(); toast('Fix the media folder first: ' + mediaMsg.textContent, 'error'); return; }
    const out = { ...s };
    for (const [k, el] of Object.entries(f)) {
      if (el.type === 'checkbox') out[k] = el.checked;
      else if (el.type === 'number') out[k] = Number(el.value);
      else if (Array.isArray(s[k])) out[k] = el.value.split(/[,\s]+/).map((x) => x.trim()).filter(Boolean);
      else out[k] = el.value === '' && (s[k] === null || k.startsWith('opensubtitles')) ? null : el.value;
    }
    out.watched_threshold = Number(f.watched_threshold.value) / 100;
    try {
      await put('/api/settings', out);
      dirty = false; S.leaveGuard = null;
      toast('Settings saved', 'ok');
      softRefresh(100);
    } catch (ex) { toastErr(ex); }
  } },
  h('h2', { class: 'full' }, 'Downloads'),
  has('choose_media_dir')
    ? [row('Media folder', h('div', { class: 'row nowrap' }, media, has('folder_picker') ? choose : null)), h('div', { class: 'help' }, mediaMsg)]
    : storageRow(s, st, f),
  feat && feat.wifi_only ? row('Download on Wi-Fi only', chk('wifi_only'), 'Downloads wait while the network is metered (mobile data) and continue on Wi-Fi.') : null,
  has('background_jobs') && feat ? row('Background check (hours)', num('background_sync_hours', 1, 24), 'While the app is closed, Android checks rules and downloads new episodes about this often.') : null,
  has('background_jobs') && feat ? row('Background check only while charging', chk('background_charging_only')) : null,
  has('battery_settings') && feat ? [h('span', { class: 'label' }, 'Battery'), h('div', null, h('button', { class: 'btn small', type: 'button', onclick: openBatterySettings }, 'Battery settings…'),
    h('div', { class: 'small muted', style: { marginTop: '4px' } }, powerIssue() || 'If downloads stop in the background, allow Plex Offline to run without battery restrictions.'))] : null,
  row('Simultaneous downloads', num('max_concurrent_downloads', 1, 10)),
  row('Pause for browsing', chk('yield_to_browsing'), 'Downloads slow down briefly while you use this page, so browsing stays fast.'),
  row('Connections per download', num('download_connections_per_file', 1, 8), 'Parallel connections per file (faster on slow links). Total = simultaneous downloads × this.'),
  row('Bandwidth limit (KiB/s)', num('bandwidth_limit_kbps', 0, 1000000), '0 = unlimited'),
  row('Minimum free space (MiB)', num('min_free_space_mb', 0, 10000000), 'Downloads pause when the disk gets this full.' + (st && st.disk_free_bytes !== null && st.disk_free_bytes !== undefined ? ' Currently free: ' + fmtBytes(st.disk_free_bytes) + '.' : '')),
  row('Sync interval (seconds)', num('sync_interval_secs', 30, 86400)),
  h('h2', { class: 'full' }, 'Playback'),
  row('Audio languages', list('audio_languages', 'e.g. en, ja'), 'Preferred audio, in order (2- or 3-letter codes or names).'),
  row('Watched threshold (%)', (f.watched_threshold = h('input', { type: 'number', min: 50, max: 100, value: Math.round((s.watched_threshold || 0.9) * 100) }))),
  row('Autoplay next episode', chk('autoplay_next')),
  has('libmpv_install') ? [h('span', { class: 'label' }, 'Player component'), playerBox] : null,
  h('h2', { class: 'full' }, 'Subtitles'),
  row('Subtitle languages', list('subtitle_languages', 'e.g. en, no'), 'In order of preference. 2- or 3-letter codes (en / eng) or names.'),
  row('Fetch subtitles automatically', chk('auto_subtitles')),
  row('OpenSubtitles API key', pw('opensubtitles_api_key'), 'Optional fallback when your Plex server finds nothing.'),
  row('OpenSubtitles username', text('opensubtitles_username')),
  row('OpenSubtitles password', pw('opensubtitles_password')),
  h('h2', { class: 'full' }, 'App'),
  has('autostart') ? row('Start with Windows', chk('start_with_windows')) : null,
  has('open_ui_on_start') ? row('Open this page on start', chk('open_ui_on_start')) : null,
  has('keep_awake') ? row('Keep PC awake while downloading', chk('prevent_sleep_while_downloading'), 'Prevents sleep only while a download is running.') : null,
  has('tray') ? row('Desktop notifications', chk('notifications'), 'Downloads finished or failed, subtitles ready (needs the tray icon).') : row('Notifications', chk('notifications'), 'Downloads finished or failed, subtitles ready.'),
  has('web_port') ? row('Web UI port', port, portHelp) : null,
  h('div', { class: 'full row', style: { marginTop: '10px' } },
    h('button', { class: 'btn primary', type: 'submit' }, 'Save settings'),
    has('open_folders') ? h('button', { class: 'btn', type: 'button', onclick: act(() => post('/api/open-media-folder')) }, 'Open media folder') : null,
    has('open_folders') ? h('button', { class: 'btn', type: 'button', onclick: act(() => post('/api/open-log-folder')) }, 'Open log folder') : null,
    h('button', { class: 'btn', type: 'button', title: 'Version, settings without passwords, server status and recent errors', onclick: act(copyDiagnostics) }, 'Copy diagnostics')));
  form.addEventListener('input', (e) => { if (!playerBox.contains(e.target)) markDirty(); });
  form.addEventListener('change', (e) => { if (!playerBox.contains(e.target)) markDirty(); });
  root.appendChild(h('h1', null, 'Settings'));
  root.appendChild(h('div', { class: 'card' }, form));
  root.appendChild(saveBar);
  root.appendChild(h('h2', null, 'App updates'));
  root.appendChild(h('div', { class: 'card' }, updateCard()));
  root.appendChild(h('h2', null, 'Help'));
  root.appendChild(h('div', { class: 'card row spread' },
    h('div', null, 'How rules, resume and the player work, keyboard shortcuts, and where files are stored.'),
    h('a', { class: 'btn', href: '#/help' }, 'Help & about')));
  root.appendChild(h('h2', null, 'Account'));
  root.appendChild(h('div', { class: 'card row spread' },
    h('div', null, S.auth && S.auth.signed_in ? 'Signed in' + (S.auth.account ? ' as ' + S.auth.account.username : '') : 'Not signed in',
      st ? h('div', { class: 'small muted' }, 'Data folder: ' + st.data_dir) : null),
    S.auth && S.auth.signed_in
      ? h('button', { class: 'btn danger', onclick: act(async () => {
        if (!await confirmDialog('Sign out', 'Sign out of Plex? Downloaded media stays available offline.', 'Sign out')) return;
        await post('/api/auth/signout'); await loadAuth(); location.hash = '#/signin';
      }) }, 'Sign out')
      : h('a', { class: 'btn primary', href: '#/signin' }, 'Sign in')));
}

// ---------------- live events ----------------
let es = null;
function connectEvents() {
  if (es) es.close();
  es = new EventSource('/api/events');
  es.onmessage = (m) => {
    let ev; try { ev = JSON.parse(m.data); } catch (_) { return; }
    switch (ev.type) {
      case 'hello': break;
      case 'download_progress': onProgress(ev); liveStatus(ev); break;
      case 'download_state_changed':
        if (ev.state === 'failed' && ev.error === 'removed') {
          S.downloads = S.downloads.filter((d) => d.id !== ev.id);
          const row = document.querySelector('.dl[data-dl="' + ev.id + '"]');
          if (row) row.remove();
          statusSoon();
          if (S.view === 'library') softRefresh(800);
          break;
        }
        if (ev.state === 'failed' && ev.error) toast('Download failed: ' + ev.error, 'error');
        statusSoon();
        if (S.view === 'downloads' || S.view === 'library' || S.view === 'browse') softRefresh(800);
        break;
      case 'watch_state_changed':
        if (S.view === 'library') softRefresh(600);
        break;
      case 'subtitles_changed':
        if (S.subsDialog && S.subsDialog.sid === ev.server_id && S.subsDialog.rk === ev.rating_key) S.subsDialog.refresh();
        if (S.view === 'library') softRefresh(800);
        break;
      case 'connectivity_changed': case 'sync_finished': statusSoon(100); break;
      // Downloads may be held back now ("Waiting for Wi-Fi"): re-read status, then redraw.
      case 'network_changed': loadStatus().then(() => softRefresh()); break;
      case 'player_state_changed':
        if (S.status) { S.status.player = { ...(S.status.player || {}), active: !!ev.playing, playing: ev.playing, position_ms: ev.position_ms, paused: ev.paused }; renderStatus(); }
        if (!ev.playing) statusSoon(300);
        else if (!S.status || !S.status.player || !S.status.player.title) statusSoon(300);
        break;
      case 'notice': toast(ev.message, ev.level === 'error' || ev.level === 'warn' ? 'error' : 'info'); break;
      case 'auth_changed':
        // A plex.tv sign-in finished in the background: leave the sign-in page.
        loadAuth().then(() => { if (S.auth && S.auth.signed_in && $('#signin-title')) afterSignIn(); });
        statusSoon(300); break;
      case 'resync': statusSoon(); softRefresh(); break;
    }
  };
  es.onerror = () => { /* EventSource reconnects by itself */ };
  es.onopen = () => statusSoon(50);
}
let statusTimer = null;
let statusLoadedAt = 0;
function statusSoon(delay = 1500) {
  if (statusTimer) return;
  statusTimer = setTimeout(async () => { statusTimer = null; await loadStatus(); }, delay);
}

/** Progress events update the status bar's speed/count locally; /api/status is re-read at most every 5 s. */
const liveSpeeds = new Map();
let liveRenderAt = 0;
function liveStatus(ev) {
  const now = Date.now();
  liveSpeeds.set(ev.id, { bps: ev.speed_bps || 0, t: now });
  for (const [id, v] of liveSpeeds) if (now - v.t > 5000) liveSpeeds.delete(id);
  if (S.status) {
    const d = S.status.downloads || (S.status.downloads = {});
    d.speed_bps = [...liveSpeeds.values()].reduce((a, v) => a + v.bps, 0);
    d.downloading = Math.max(d.downloading || 0, liveSpeeds.size);
    if (now - liveRenderAt >= 1000) { liveRenderAt = now; renderStatus(); }
  }
  if (!statusTimer) statusSoon(Math.max(0, statusLoadedAt + 5000 - now));
}

/** "1 season" / "3 seasons". */
function plural(n, one, many) { return n + ' ' + (n === 1 ? one : (many || one + 's')); }

/** Unique element id (for label/for pairs). */
function uid(prefix) { uid.n = (uid.n || 0) + 1; return (prefix || 'id') + '-' + uid.n; }

/** Label + control pair with a proper for/id link. */
function field(label, input, help) {
  if (!input.id) input.id = uid('f');
  return h('div', { class: 'field' }, h('label', { for: input.id }, label), input, help ? h('div', { class: 'help' }, help) : null);
}

function focusables(root) {
  return [...root.querySelectorAll('a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])')]
    .filter((el) => el.getClientRects().length > 0);
}

/** Open a modal dialog. Returns {close(value), box}. opts: width, onClose(value), initialFocus, noClose. */
function openModal(title, content, opts = {}) {
  const prev = document.activeElement;
  const titleId = uid('dlg');
  let closed = false;
  const entry = {};
  const close = (v) => {
    if (closed) return;
    closed = true;
    bg.remove();
    const i = modalStack.indexOf(entry);
    if (i >= 0) modalStack.splice(i, 1);
    if (opts.onClose) opts.onClose(v);
    if (prev && prev.isConnected && prev.focus) prev.focus();
  };
  const box = h('div', { class: 'modal', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': titleId, tabindex: '-1', style: opts.width ? { maxWidth: opts.width } : null },
    h('div', { class: 'head' }, h('h2', { id: titleId }, title),
      opts.noClose ? null : h('button', { class: 'btn small', 'aria-label': 'Close dialog', onclick: () => close(undefined) }, 'Close')),
    content);
  const bg = h('div', { class: 'modal-bg', onclick: (e) => { if (e.target === bg) close(undefined); } }, box);
  entry.close = close; entry.box = box;
  modalStack.push(entry);
  $('#modal-root').appendChild(bg);
  setTimeout(() => {
    if (closed) return;
    const target = opts.initialFocus || focusables(box).find((el) => !el.closest('.head')) || box;
    target.focus();
  }, 0);
  return entry;
}

function closeAllModals() {
  while (modalStack.length) modalStack[modalStack.length - 1].close(undefined);
  clear($('#modal-root'));
  S.subsDialog = null;
}

/** Keyboard handling for dialogs and menus (Esc, focus trap). */
function onGlobalKey(e) {
  if (e.key === 'Escape') {
    if (openMenu) { const b = openMenu.btn; openMenu.close(); b.focus(); e.preventDefault(); return; }
    if (modalStack.length) { modalStack[modalStack.length - 1].close(undefined); e.preventDefault(); }
    return;
  }
  if (e.key === 'Tab' && modalStack.length) {
    const box = modalStack[modalStack.length - 1].box;
    const f = focusables(box);
    if (!f.length) { e.preventDefault(); box.focus(); return; }
    const first = f[0], last = f[f.length - 1];
    if (!box.contains(document.activeElement)) { e.preventDefault(); first.focus(); }
    else if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
    else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
  }
}

/** items: [{label, fn, danger}] (falsy entries skipped). */
function moreMenu(items, label = 'More actions') {
  const wrap = h('div', { class: 'menu-wrap' });
  const btn = h('button', { class: 'btn small icon', type: 'button', 'aria-label': label, title: label, 'aria-haspopup': 'menu', 'aria-expanded': 'false' }, '⋯');
  const close = () => {
    if (openMenu && openMenu.wrap === wrap) { openMenu.pop.remove(); if (openMenu.shade) openMenu.shade.remove(); openMenu = null; btn.setAttribute('aria-expanded', 'false'); }
  };
  btn.addEventListener('click', (ev) => {
    ev.preventDefault(); ev.stopPropagation();
    if (openMenu && openMenu.wrap === wrap) { close(); return; }
    if (openMenu) openMenu.close();
    // Phones show the menu as an action sheet over a shade (tapping the shade closes it).
    const shade = h('div', { class: 'menu-shade', 'aria-hidden': 'true', onclick: (e) => { e.preventDefault(); e.stopPropagation(); close(); } });
    const pop = h('div', { class: 'menu', role: 'menu', 'aria-label': label }, h('div', { class: 'menu-title', 'aria-hidden': 'true' }, label.replace(/^More actions for /, '')), items.filter(Boolean).map((it) => h('button', {
      class: 'menu-item' + (it.danger ? ' danger' : '') + (it.cls ? ' ' + it.cls : ''), role: 'menuitem', type: 'button',
      onclick: (e) => { e.preventDefault(); e.stopPropagation(); close(); btn.focus(); it.fn(e); },
    }, it.label)));
    pop.addEventListener('keydown', (e) => {
      const list = [...pop.querySelectorAll('button')].filter((b) => b.getClientRects().length);
      const i = list.indexOf(document.activeElement);
      if (e.key === 'ArrowDown') { e.preventDefault(); list[(i + 1) % list.length].focus(); }
      if (e.key === 'ArrowUp') { e.preventDefault(); list[(i - 1 + list.length) % list.length].focus(); }
    });
    // As a sheet it must escape the row's stacking context (docked bars), so it goes to <body>.
    (narrowMq.matches ? document.body : wrap).append(shade, pop);
    // Open towards the side with room (never off-screen).
    if (!narrowMq.matches && pop.getBoundingClientRect().left < 4) { pop.style.right = 'auto'; pop.style.left = '0'; }
    openMenu = { wrap, pop, shade, btn, close };
    btn.setAttribute('aria-expanded', 'true');
    const first = [...pop.querySelectorAll('button')].find((b) => b.getClientRects().length);
    if (first) first.focus();
  });
  wrap.appendChild(btn);
  return wrap;
}

/** Mark (un)watched with an Undo toast. */
async function setWatched(sid, rk, watched, name) {
  const path = '/api/items/' + enc(sid) + '/' + enc(rk) + '/watched';
  await post(path, { watched });
  softRefresh(150);
  toast((name ? '“' + name + '” ' : '') + (watched ? 'marked as watched' : 'marked as unwatched'), 'ok', 8000,
    { label: 'Undo', fn: async () => { await post(path, { watched: !watched }); softRefresh(150); } });
}

async function loadLangs() {
  if (!S.langs) {
    try { S.langs = await api('/api/languages'); } catch (_) { S.langs = null; return []; }
  }
  return S.langs;
}

function langName(code) {
  if (!code) return 'Unknown';
  const c = String(code).toLowerCase();
  const l = (S.langs || []).find((x) => x.code === c || x.code1 === c);
  return l ? l.name : code;
}

/** Language picker (common + preferred first); falls back to a text box if the list is unavailable. */
function langSelect(value, preferred, label) {
  const langs = S.langs || [];
  if (!langs.length) return h('input', { type: 'text', value: value || '', placeholder: 'e.g. en or eng', 'aria-label': label || 'Language', style: { width: '140px' } });
  const pref = (preferred || []).map((p) => String(p).toLowerCase());
  const isPref = (l) => pref.includes(l.code) || pref.includes(l.code1);
  const opt = (l) => h('option', { value: l.code }, l.name + ' (' + l.code1 + ')');
  const sel = h('select', { 'aria-label': label || 'Language' });
  const mine = langs.filter(isPref);
  if (mine.length) sel.appendChild(h('optgroup', { label: 'Your languages' }, mine.map(opt)));
  sel.appendChild(h('optgroup', { label: 'All languages' }, langs.filter((l) => !isPref(l)).map(opt)));
  const v = String(value || pref[0] || 'eng').toLowerCase();
  const m = langs.find((l) => l.code === v || l.code1 === v);
  if (m) sel.value = m.code;
  return sel;
}

/** "Waiting for Wi-Fi" / "Waiting for a network connection" while downloads are held back. */
function blockedReason() { return (S.status && S.status.downloads && S.status.downloads.blocked) || null; }

function dlBytes(d) { return d.bytes_received ?? d.bytes_done ?? 0; }
function dlPct(d) { return d.bytes_total ? Math.min(100, Math.floor(100 * dlBytes(d) / d.bytes_total)) : null; }

/** "Downloading 23%" / "Queued #3" / "Failed — reason" ... */
function dlLabel(d) {
  const pct = dlPct(d);
  switch (d.state) {
    case 'downloading': return 'Downloading' + (pct !== null ? ' ' + pct + '%' : '');
    case 'queued': {
      const blocked = S.status && S.status.downloads && S.status.downloads.blocked;
      return 'Queued' + (d.queue_pos ? ' #' + d.queue_pos : '') + (blocked ? ' — ' + blocked : d.error ? ' (waiting to retry)' : '');
    }
    case 'paused': return 'Paused' + (pct ? ' at ' + pct + '%' : '');
    case 'failed': return 'Failed' + (d.error ? ' — ' + d.error : '');
    case 'completed': return 'Downloaded';
    default: return d.state;
  }
}

/** Not downloaded and not in the queue (failed ones can be added again). */
function pendingDl(e) { return !e.downloaded && !(e.download && e.download.state !== 'failed'); }
function sumSize(list) { return list.reduce((a, e) => a + (e.size_bytes || 0), 0); }
function countSize(list, one = 'episode') {
  const total = sumSize(list);
  const unknown = list.some((e) => !e.size_bytes);
  return plural(list.length, one) + (total ? ' (' + (unknown ? 'at least ' : '') + fmtBytes(total) + ')' : '');
}

/** Ask before big downloads (over 4 GB, or more than the free space allows). */
async function confirmSize(bytes, what) {
  const st = S.status || {};
  const room = st.disk_free_bytes !== null && st.disk_free_bytes !== undefined ? st.disk_free_bytes - (st.min_free_bytes || 0) : null;
  if (room !== null && bytes > room) {
    return confirmDialog('Not enough free space',
      what + ' needs about ' + fmtBytes(bytes) + ', but only ' + fmtBytes(Math.max(0, room)) + ' can be used (' + fmtBytes(st.min_free_bytes || 0) +
      ' is kept free). Downloads pause when the disk is full.', 'Download anyway');
  }
  if (bytes > 4 * 1024 ** 3) return confirmDialog('Large download', what + ' is about ' + fmtBytes(bytes) + '. Download it?', 'Download');
  return true;
}

function renderAccount() {
  const el = clear($('#account'));
  if (isAndroid()) el.appendChild(h('button', { class: 'btn small', onclick: act(() => post('/api/videos/open')) }, 'YouTube'));
  const a = S.auth;
  if (!a) return;
  if (!a.signed_in) {
    if (S.view !== 'signin') el.appendChild(h('a', { class: 'btn small primary', href: '#/signin' }, 'Sign in'));
    return;
  }
  const acc = a.account;
  if (acc && acc.thumb && !acc.thumb.startsWith('http')) el.appendChild(h('img', { src: acc.thumb, alt: '' }));
  const name = acc ? acc.username : (a.offline ? 'Signed in (offline)' : 'Signed in');
  el.appendChild(h('span', { class: 'acct-name', title: name }, name));
}

async function viewLibrary(root, parts, isCurrent) {
  const [lib, rules] = await Promise.all([api('/api/library'), api('/api/rules').catch(() => null), loadLangs()]);
  if (!isCurrent()) return;
  if (parts[0] === 'show') return libraryShow(root, lib, parts[1], parts[2]);
  if (parts[0] === 'movie') return libraryMovie(root, lib, parts[1], parts[2]);

  const signedOut = S.auth && !S.auth.signed_in;
  const empty = !lib.shows.length && !lib.movies.length;
  if (signedOut && empty) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'Sign in to get started'),
      h('p', null, 'Sign in with your Plex account to pick shows and movies to keep on ' + here() + '.'),
      h('a', { class: 'btn primary', href: '#/signin' }, 'Sign in')));
    return;
  }

  const st = S.status || {};
  const diskTxt = fmtBytes(lib.total_size) + ' used' + (st.disk_free_bytes !== null && st.disk_free_bytes !== undefined ? ' · ' + fmtBytes(st.disk_free_bytes) + ' free' : '');
  root.appendChild(h('div', { class: 'row spread' },
    h('h1', null, 'Offline library'),
    h('span', { class: 'muted' }, plural(lib.shows.length, 'show') + ' · ' + plural(lib.movies.length, 'movie') + ' · ' + diskTxt)));

  const onboarding = onboardingCard(rules);
  if (onboarding) root.appendChild(onboarding);

  if (empty) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'Nothing downloaded yet'),
      h('p', null, 'Browse your Plex servers and download episodes or movies to watch them offline.'),
      h('a', { class: 'btn primary', href: '#/browse' }, 'Browse Plex')));
    return;
  }

  // Continue watching: in-progress local items, most recently watched first.
  const all = lib.movies.concat(...lib.shows.map((s) => s.seasons.flatMap((se) => se.episodes)));
  const inProgress = all.filter((i) => i.file_exists && !i.watched && i.view_offset_ms > 10000)
    .sort((a, b) => (b.last_viewed_at || 0) - (a.last_viewed_at || 0));
  if (inProgress.length) {
    root.appendChild(h('h2', null, 'Continue watching'));
    root.appendChild(h('div', { class: 'grid wide' }, inProgress.slice(0, 12).map((i) => playTile(i, 'Resume ' + fmtClock(i.view_offset_ms)))));
  }
  // Up next: the next unwatched local episode per show (not already in progress).
  const busyShows = new Set(inProgress.filter((i) => i.show_rating_key).map((i) => i.server_id + ':' + i.show_rating_key));
  const upNext = lib.shows.filter((s) => !busyShows.has(s.server_id + ':' + s.show_rating_key)).map(nextUp).filter(Boolean)
    .sort((a, b) => (b.added_at || 0) - (a.added_at || 0));
  if (upNext.length) {
    root.appendChild(h('h2', null, 'Up next'));
    root.appendChild(h('div', { class: 'grid wide' }, upNext.slice(0, 12).map((i) => playTile(i, 'Play'))));
  }

  // Recently downloaded (not already shown above).
  const shown = new Set(inProgress.slice(0, 12).concat(upNext.slice(0, 12)).map((i) => i.server_id + ':' + i.rating_key));
  const recent = all.filter((i) => i.file_exists && !shown.has(i.server_id + ':' + i.rating_key))
    .sort((a, b) => (b.added_at || 0) - (a.added_at || 0)).slice(0, 12);
  if (recent.length) {
    root.appendChild(h('h2', null, 'Recently downloaded'));
    root.appendChild(h('div', { class: 'grid wide' }, recent.map((i) => playTile(i, i.view_offset_ms > 10000 && !i.watched ? 'Resume ' + fmtClock(i.view_offset_ms) : (i.watched ? 'Play again' : 'Play')))));
  }

  // Filter + sort for the full library.
  const prefs = JSON.parse(localStorage.getItem('libView') || '{}');
  const q = h('input', { type: 'search', placeholder: 'Filter library', 'aria-label': 'Filter library', value: prefs.q || '' });
  const sort = h('select', { 'aria-label': 'Sort library' }, [['title', 'Title'], ['added', 'Recently added'], ['size', 'Size'], ['unwatched', 'Unwatched first']]
    .map(([v, l]) => h('option', { value: v }, l)));
  sort.value = prefs.sort || 'title';
  const grids = h('div');
  root.appendChild(h('div', { class: 'toolbar', style: { marginTop: '22px' } }, q, h('span', { class: 'muted', 'aria-hidden': 'true' }, 'Sort'), sort));
  root.appendChild(grids);
  const draw = () => {
    localStorage.setItem('libView', JSON.stringify({ q: q.value, sort: sort.value }));
    const needle = q.value.trim().toLowerCase();
    const match = (title, extra) => !needle || title.toLowerCase().includes(needle) || (extra || []).some((x) => (x || '').toLowerCase().includes(needle));
    const cmp = {
      title: (a, b) => a.title.localeCompare(b.title),
      added: (a, b) => (b.added || 0) - (a.added || 0),
      size: (a, b) => (b.size || 0) - (a.size || 0),
      unwatched: (a, b) => (b.unwatched - a.unwatched) || a.title.localeCompare(b.title),
    }[sort.value];
    const shows = lib.shows.filter((s) => match(s.title, s.seasons.flatMap((se) => se.episodes.map((e) => e.title))))
      .map((s) => ({ s, title: s.title, added: s.last_added, size: s.size_bytes, unwatched: s.unwatched_count })).sort(cmp);
    const movies = lib.movies.filter((m) => match(m.title, [String(m.year || '')]))
      .map((m) => ({ m, title: m.title, added: m.added_at, size: m.size_bytes, unwatched: m.watched ? 0 : 1 })).sort(cmp);
    clear(grids);
    if (shows.length) {
      grids.appendChild(h('h2', null, 'TV shows'));
      grids.appendChild(h('div', { class: 'grid' }, shows.map(({ s }) => h('a', { class: 'tile', href: '#/library/show/' + enc(s.server_id) + '/' + enc(s.show_rating_key) },
        poster(localThumb(s.server_id, s.show_rating_key), s.title, { badge: s.unwatched_count ? s.unwatched_count + ' unwatched' : null, badgeTitle: plural(s.unwatched_count, 'unwatched episode') + ' on ' + here(), watched: !s.unwatched_count }),
        h('div', { class: 't', title: s.title }, s.title),
        h('div', { class: 's' }, plural(s.episode_count, 'episode') + ' · ' + fmtBytes(s.size_bytes))))));
    }
    if (movies.length) {
      grids.appendChild(h('h2', null, 'Movies'));
      grids.appendChild(h('div', { class: 'grid' }, movies.map(({ m }) => h('a', { class: 'tile', href: '#/library/movie/' + enc(m.server_id) + '/' + enc(m.rating_key) },
        poster(localThumb(m.server_id, m.rating_key), m.title, { watched: m.watched, progress: progressOf(m) }),
        h('div', { class: 't', title: m.title }, m.title),
        h('div', { class: 's' }, [m.year, fmtDur(m.duration_ms), fmtBytes(m.size_bytes)].filter(Boolean).join(' · '))))));
    }
    if (!shows.length && !movies.length) grids.appendChild(h('div', { class: 'muted' }, 'Nothing matches “' + q.value + '”.'));
  };
  q.addEventListener('input', draw);
  sort.addEventListener('change', draw);
  draw();
}

/** Show what the Continue Watching rule would download before creating it. */
async function previewOnboarding() {
  const body = h('div', null, loading('Checking your Continue Watching…'));
  let m = null;
  m = openModal('Keep Continue Watching downloaded', body, { width: '560px' });
  let p;
  try { p = await api('/api/onboarding/ondeck/preview'); } catch (e) { clear(body).appendChild(errorBox(e, previewOnboarding)); return; }
  clear(body);
  body.appendChild(h('p', null, 'For every show in your Continue Watching, the next 2 unwatched episodes are kept downloaded (movies: the movie itself). New episodes are added as you watch.'));
  for (const err of p.errors || []) body.appendChild(h('div', { class: 'small err-text' }, err));
  if (p.items.length) {
    body.appendChild(h('p', null, h('b', null, 'Now: ' + countSize(p.items, 'item'))));
    body.appendChild(h('div', { class: 'list scroll' }, p.items.map((i) => h('div', null,
      h('span', { class: 'grow' }, i.title), h('span', { class: 'small muted' }, i.size_bytes ? fmtBytes(i.size_bytes) : '?')))));
  } else body.appendChild(h('p', { class: 'muted' }, 'Nothing new to download right now.'));
  const ok = h('button', { class: 'btn primary', onclick: act(async () => {
    if (p.total_bytes && !(await confirmSize(p.total_bytes, 'This'))) return;
    const r = await post('/api/onboarding/ondeck');
    m.close();
    toast(r.created.length ? 'Continue Watching will be kept downloaded (next 2 per show)' : 'A Continue Watching rule already exists', 'ok');
    softRefresh(200);
  }) }, p.items.length ? 'Create rule and download ' + plural(p.items.length, 'item') : 'Create rule');
  body.appendChild(h('div', { class: 'row', style: { justifyContent: 'flex-end', marginTop: '14px' } }, h('button', { class: 'btn', onclick: () => m.close() }, 'Cancel'), ok));
  ok.focus();
}

function subTags(i) {
  const tags = (i.subtitles || []).map((l) => h('span', { class: 'tag sub', title: 'Subtitle file on ' + here() + ': ' + langName(l) + ' (' + l + ')' }, 'CC ' + langName(l)));
  for (const w of i.subtitle_wants || []) {
    if (w.state === 'done') continue;
    if ((i.subtitles || []).some((l) => l.startsWith(w.language) || w.language.startsWith(l))) continue;
    const nf = w.state === 'not_found';
    tags.push(h('span', { class: 'tag ' + (nf ? 'err' : 'want'), title: (nf ? 'No ' : 'Looking for ') + langName(w.language) + ' subtitles' + (nf ? ' found yet (will try again)' : ' (when online)') },
      'CC ' + langName(w.language) + (nf ? ' ✗' : ' …')));
  }
  return tags;
}

/** Leaving a page with unsaved changes asks first; dialogs close on navigation. */
async function onHashChange() {
  if (skipHash) { skipHash = false; return; }
  if (S.leaveGuard && !S.leaveGuard()) {
    const target = location.hash;
    skipHash = true;
    location.hash = currentHash;
    if (await confirmDialog('Discard changes?', 'You have unsaved settings. Leave this page without saving?', 'Discard changes')) {
      S.leaveGuard = null;
      location.hash = target;
    }
    return;
  }
  S.leaveGuard = null;
  closeAllModals();
  if (openMenu) openMenu.close();
  clearTimeout(pinTimer);
  render();
  window.scrollTo(0, 0);
}

/** Help & about (Settings → Help). Text follows the platform (desktop or Android app). */
async function viewHelp(root) {
  const st = S.status || await api('/api/status').catch(() => ({}));
  const android = isAndroid();
  const sep = (st.data_dir || '').includes('/') ? '/' : '\\';
  const code = (t) => h('code', null, t);
  const keys = [
    ['Space', 'Pause / play'], ['← / →', 'Seek 5 seconds back / forward'], ['↓ / ↑', 'Seek 1 minute back / forward'],
    ['j', 'Next subtitle track'], ['#', 'Next audio track'], ['f', 'Fullscreen on/off'], ['m', 'Mute'],
    ['9 / 0', 'Volume down / up'], ['q', 'Quit and remember the position'],
  ];
  const openBtn = (path) => feature('open_folders') ? [' ', h('button', { class: 'btn small', onclick: act(() => post(path)) }, 'Open')] : null;
  const section = (title, ...body) => h('section', { class: 'card help-card' }, h('h2', null, title), ...body);
  append(root, [
    h('a', { class: 'back', href: '#/settings' }, '← Settings'),
    h('h1', null, 'Help & about'),
    h('p', { class: 'muted' }, 'Plex Offline ' + (st.version ? 'v' + st.version : '') + ' keeps movies and episodes from your Plex servers on ' + here() + ' so you can watch them without a connection.'),
    section('Downloading',
      h('ul', null,
        h('li', null, h('b', null, 'Download once: '), 'pick a movie, an episode, a season or the next N episodes of a show under Browse.'),
        h('li', null, h('b', null, 'Rules (“Keep updated”): '), 'a show rule always keeps the next N unwatched episodes downloaded, strictly in episode order. When you watch one, the next is fetched. A Continue Watching rule does this for every show in your Plex Continue Watching list; a Watchlist rule for your Plex watchlist.'),
        h('li', null, h('b', null, 'Cleanup: '), 'a rule can also delete the episodes it downloaded once they are watched, after a number of hours (off by default; set it per rule on the Downloads page).'),
        h('li', null, h('b', null, 'Interrupted downloads '), 'resume where they stopped, also after a restart or a lost connection. Downloads pause when the storage gets too full (see Settings).'),
        android ? h('li', null, h('b', null, 'Wi-Fi only: '), 'by default downloads run only on Wi-Fi. On mobile data the queue shows “Waiting for Wi-Fi” and continues by itself on Wi-Fi. You can change this in Settings.') : null,
        android ? h('li', null, h('b', null, 'In the background: '), 'downloads keep running when you leave the app or turn the screen off; a notification shows the progress.') : null)),
    android ? section('If downloads stop in the background',
      h('p', null, 'Some phones stop apps in the background to save battery. If downloads only continue while the app is open, open Android ',
        h('b', null, 'Settings → Apps → Plex Offline → App battery usage'), ' (on some phones: ', h('b', null, 'Battery'), ') and choose ', h('b', null, '“Unrestricted”'), '.'),
      feature('battery_settings') && platform() ? h('p', null, h('button', { class: 'btn', onclick: openBatterySettings }, 'Open battery settings')) : null,
      h('p', { class: 'muted small' }, 'Allow notifications for Plex Offline too: Android shows background downloads as a notification.')) : null,
    section('Watching and resume',
      h('ul', null,
        android
          ? h('li', null, 'Press ▶ Play or Resume in the Library. The player remembers where you stopped.')
          : h('li', null, 'Press ▶ Play or Resume in the Library. The built-in player remembers where you stopped; quitting with ', code('q'), ' saves the position.'),
        h('li', null, 'Watch progress and “watched” marks sync both ways with Plex. Offline changes are uploaded when the server is reachable again.'),
        h('li', null, 'An item counts as watched when you pass the watched threshold (Settings, default 90%).'),
        h('li', null, 'Items that are not downloaded can be streamed from Browse while the server is online.'))),
    android ? null : section('Player keyboard shortcuts',
      h('table', { class: 'keys' }, h('tbody', null, keys.map(([k, d]) => h('tr', null, h('td', null, h('kbd', null, k)), h('td', null, d)))))),
    section('Subtitles',
      h('p', null, 'Subtitles in your preferred languages are fetched automatically (from your Plex server, optionally OpenSubtitles) when a download finishes. Use “Subtitles…” on any item to choose languages ahead of time' + (android ? ' or search manually.' : ', search manually or import a file. In the player, '), android ? null : code('j'), android ? null : ' switches subtitle tracks.')),
    section('Files and folders',
      h('ul', null,
        h('li', null, h('b', null, android ? 'Downloads (app storage): ' : 'Media: '), code(st.media_dir || '?'), openBtn('/api/open-media-folder'),
          android ? h('div', { class: 'small muted' }, (st.disk_free_bytes !== null && st.disk_free_bytes !== undefined ? fmtBytes(st.disk_free_bytes) + ' free. ' : '') + 'Uninstalling the app deletes the downloads.') : null),
        h('li', null, h('b', null, 'App data (database, settings, artwork cache): '), code(st.data_dir || '?')),
        h('li', null, h('b', null, 'Logs: '), code((st.data_dir || '?') + sep + 'logs'), openBtn('/api/open-log-folder'), ' (kept for 7 days)'),
        android ? null : h('li', null, h('b', null, 'Portable mode: '), 'put a folder named ', code('data'), ' (or an empty file ', code('portable.txt'), ') next to plex-offline.exe and everything is stored there, so the app runs from a USB drive. Otherwise data lives in ', code('%LOCALAPPDATA%\\PlexOffline'), '.'))),
    section('Troubleshooting',
      h('ul', null,
        h('li', null, 'The status bar at the bottom shows server connectivity, sync and downloads. Failed downloads retry automatically; use Retry on the Downloads page to try immediately.'),
        h('li', null, 'For bug reports use Settings → Copy diagnostics (no passwords or tokens are included).'),
        android ? null : h('li', null, 'This page is served only to this PC (127.0.0.1). The tray icon has the same main actions.')))]);
}

/** Phones: keep the focused field above the on-screen keyboard and hide the bottom bars meanwhile. */
function keyboardAware() {
  const vv = window.visualViewport;
  if (!vv) return;
  let full = vv.height, width = vv.width;
  const typing = () => { const a = document.activeElement; return !!a && a.matches('input:not([type=checkbox]):not([type=radio]), textarea'); };
  const check = () => {
    if (Math.abs(vv.width - width) > 40) { width = vv.width; full = vv.height; } // rotated
    full = Math.max(full, vv.height);
    document.body.classList.toggle('kb-open', typing() && vv.height < full * 0.78);
  };
  vv.addEventListener('resize', check);
  document.addEventListener('focusout', () => setTimeout(check, 60));
  document.addEventListener('focusin', (e) => {
    if (!typing() || !window.matchMedia('(pointer: coarse)').matches) return;
    setTimeout(() => { if (document.activeElement === e.target) e.target.scrollIntoView({ block: 'center' }); }, 350);
  });
}

// ---------------- boot ----------------
let currentHash = location.hash;
let skipHash = false;
window.addEventListener('hashchange', onHashChange);
window.addEventListener('beforeunload', (e) => { if (S.leaveGuard && !S.leaveGuard()) { e.preventDefault(); e.returnValue = ''; } });
document.addEventListener('keydown', onGlobalKey);
document.addEventListener('click', (e) => { if (openMenu && !openMenu.wrap.contains(e.target) && !openMenu.pop.contains(e.target)) openMenu.close(); });
// Long summaries are clamped on phones; tap to expand.
document.addEventListener('click', (e) => { const p = e.target.closest && e.target.closest('.summary.clamp'); if (p && narrowMq.matches) p.classList.toggle('open'); });
// The status bar can wrap (phones, now playing): the page reserves exactly its height.
if (window.ResizeObserver) new ResizeObserver(() => document.documentElement.style.setProperty('--sbh', $('#statusbar').offsetHeight + 'px')).observe($('#statusbar'));
keyboardAware();
(async function boot() {
  await Promise.all([loadAuth(), loadStatus()]);
  await render();
  connectEvents();
  setInterval(loadStatus, 30000);
})();
