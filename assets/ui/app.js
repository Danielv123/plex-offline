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

async function api(path, opts = {}) {
  const method = opts.method || 'GET';
  const o = { method, headers: { 'Accept': 'application/json' } };
  if (method !== 'GET') o.headers['X-Requested-With'] = 'plex-offline';
  if (opts.body !== undefined) { o.headers['Content-Type'] = 'application/json'; o.body = JSON.stringify(opts.body); }
  let r;
  try { r = await fetch(path, o); } catch (e) { const err = new Error('Plex Offline is not running'); err.offline = true; throw err; }
  let data = null;
  try { data = await r.json(); } catch (_) { /* empty */ }
  if (!r.ok) {
    const e = new Error((data && data.error) || (r.status + ' ' + r.statusText));
    e.status = r.status; e.offline = !!(data && data.offline);
    throw e;
  }
  return data;
}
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
  if (s < 60) return s + 's';
  if (s < 3600) return Math.round(s / 60) + 'm';
  return Math.floor(s / 3600) + 'h ' + Math.round((s % 3600) / 60) + 'm';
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

function toast(msg, level = 'info', ms = 4500) {
  const t = h('div', { class: 'toast ' + (level === 'error' ? 'error' : level === 'ok' ? 'ok' : '') }, msg);
  $('#toasts').appendChild(t);
  setTimeout(() => t.remove(), ms);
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

function imgUrl(sid, path, w, hgt) {
  if (!path) return null;
  return '/api/img?sid=' + enc(sid) + '&path=' + enc(path) + '&w=' + w + '&h=' + hgt;
}
/** Poster with graceful fallback to a title placeholder. */
function poster(src, title, opts = {}) {
  const box = h('div', { class: 'poster' + (opts.wide ? ' wide' : '') });
  const ph = h('div', { class: 'ph' }, title || '');
  if (src) {
    const img = h('img', { src, alt: '', loading: 'lazy' });
    img.addEventListener('error', () => { img.remove(); box.prepend(ph); });
    box.appendChild(img);
  } else box.appendChild(ph);
  if (opts.badge) box.appendChild(h('span', { class: 'badge' }, opts.badge));
  if (opts.watched) box.appendChild(h('span', { class: 'watched-tick', title: 'Watched' }, '\u2713'));
  if (opts.progress > 0 && opts.progress < 1) box.appendChild(h('div', { class: 'pbar' }, h('i', { style: { width: (opts.progress * 100).toFixed(1) + '%' } })));
  return box;
}

function confirmDialog(title, text, okLabel = 'OK', extra) {
  return new Promise((resolve) => {
    const close = (v) => { bg.remove(); resolve(v); };
    const bg = h('div', { class: 'modal-bg', onclick: (e) => { if (e.target === bg) close(false); } },
      h('div', { class: 'modal', style: { maxWidth: '460px' } },
        h('div', { class: 'head' }, h('h2', null, title)),
        h('p', null, text),
        extra || null,
        h('div', { class: 'row', style: { justifyContent: 'flex-end', marginTop: '14px' } },
          h('button', { class: 'btn', onclick: () => close(false) }, 'Cancel'),
          h('button', { class: 'btn primary', onclick: () => close(true) }, okLabel))));
    $('#modal-root').appendChild(bg);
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
};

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
  S.view = view;
  for (const a of document.querySelectorAll('#tabs a')) a.classList.toggle('active', a.dataset.tab === view);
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
      case 'signin': await viewSignin(target, isCurrent); break;
      default: target.appendChild(h('div', { class: 'empty' }, h('h2', null, 'Not found')));
    }
  } catch (e) {
    target.appendChild(errorBox(e));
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
    await render(true);
    window.scrollTo(0, y);
  }, delay);
}

function errorBox(e) {
  const msg = e && e.message ? e.message : String(e);
  return h('div', { class: 'error-box' }, e && e.offline ? 'Offline: ' + msg : msg);
}
function loading() { return h('div', { class: 'loading' }, 'Loading\u2026'); }

// ---------------- header: account ----------------
function renderAccount() {
  const el = clear($('#account'));
  const a = S.auth;
  if (!a) return;
  if (!a.signed_in) { el.appendChild(h('a', { class: 'btn small primary', href: '#/signin' }, 'Sign in')); return; }
  const acc = a.account;
  if (acc && acc.thumb) {
    const img = h('img', { src: acc.thumb.startsWith('http') ? '' : acc.thumb, alt: '' });
    if (img.getAttribute('src')) el.appendChild(img);
  }
  el.appendChild(h('span', null, acc ? acc.username : (a.offline ? 'Signed in (offline)' : 'Signed in')));
}

async function loadAuth() {
  try { S.auth = await api('/api/auth'); } catch (e) { S.auth = { signed_in: false, error: e.message }; }
  renderAccount();
}

// ---------------- status bar ----------------
async function loadStatus() {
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
  for (const s of st.servers || []) {
    const cls = s.online === true ? 'on' : s.online === false ? 'off' : '';
    const tip = (s.online === true ? 'Online' : s.online === false ? 'Offline' : 'Not checked yet') + (s.last_error ? ': ' + s.last_error : '');
    bar.appendChild(h('span', { class: 'item', title: tip }, h('i', { class: 'dot ' + cls }), s.name));
  }
  if (!(st.servers || []).length) bar.appendChild(h('span', { class: 'item' }, st.signed_in ? 'No servers' : 'Not signed in'));
  const sync = st.sync || {};
  let syncTxt = 'pending';
  if (sync.running) syncTxt = 'syncing…';
  else if (sync.last_sync_at) syncTxt = (sync.last_ok === false ? 'failed ' : '') + fmtAgo(sync.last_sync_at);
  if (sync.pending_pushes) syncTxt += ' · ' + sync.pending_pushes + ' to upload';
  bar.appendChild(h('span', { class: 'item hide-sm' + (sync.last_ok === false ? ' err-text' : ''), title: sync.last_error || sync.last_push_error || '' }, 'Sync: ', syncTxt));
  const d = st.downloads || {};
  const dlTxt = d.downloading ? d.downloading + ' downloading' + (d.speed_bps ? ' \u00b7 ' + fmtBytes(d.speed_bps) + '/s' : '') : (d.queued ? d.queued + ' queued' : 'Idle');
  bar.appendChild(h('span', { class: 'item' }, dlTxt));
  const cnt = (d.downloading || 0) + (d.queued || 0);
  $('#dl-count').textContent = cnt ? String(cnt) : '';
  if (st.disk_free_bytes !== null && st.disk_free_bytes !== undefined) {
    const low = st.disk_free_bytes < st.min_free_bytes;
    bar.appendChild(h('span', { class: 'item hide-sm' + (low ? ' err-text' : '') }, fmtBytes(st.disk_free_bytes) + ' free'));
  }
  bar.appendChild(h('span', { class: 'sep' }));
  const p = st.player;
  if (p && p.playing) {
    bar.appendChild(h('span', { class: 'item playing' }, (p.paused ? '\u23f8 ' : '\u25b6 ') + (p.title || 'Playing') + ' \u00b7 ' + fmtClock(p.position_ms) + (p.duration_ms ? ' / ' + fmtClock(p.duration_ms) : ''),
      h('button', { class: 'btn small', onclick: act(() => post('/api/player/stop')) }, 'Stop')));
  }
  bar.appendChild(h('span', { class: 'item muted hide-sm' }, 'v' + st.version));
}

// ---------------- sign in ----------------
let pinTimer = null;
async function viewSignin(root, isCurrent) {
  if (S.auth && S.auth.signed_in) {
    root.appendChild(h('div', { class: 'empty' }, h('h2', null, 'You are signed in'),
      h('p', null, S.auth.account ? 'Account: ' + S.auth.account.username : ''),
      h('a', { class: 'btn primary', href: '#/browse' }, 'Browse your servers')));
    return;
  }
  const pinBox = h('div', { class: 'stack' },
    h('p', { class: 'muted' }, 'Sign in safely on plex.tv: approve Plex Offline in your browser. Your password never passes through this app.'));
  const startPin = act(async () => {
    clearTimeout(pinTimer);
    const pin = await post('/api/auth/pin');
    clear(pinBox).append(
      h('p', null, 'Approve the sign-in on plex.tv (log in to Plex there if asked), then come back here.'),
      h('div', { class: 'row' },
        h('a', { class: 'btn primary', href: pin.url, target: '_blank', rel: 'noopener noreferrer' }, 'Approve on plex.tv'),
        h('button', { class: 'btn', onclick: startPin }, 'Start over')),
      h('p', { class: 'muted small' }, 'Request code: ', h('b', null, pin.code)),
      h('p', { class: 'muted small', id: 'pin-status' }, 'Waiting for approval…'));
    const started = Date.now();
    const poll = async () => {
      if (!document.body.contains(pinBox)) return;
      if (Date.now() - started > 15 * 60 * 1000) { const s = $('#pin-status'); if (s) s.textContent = 'Code expired. Get a new code.'; return; }
      try {
        const r = await api('/api/auth/pin/' + pin.id);
        if (r.done) { toast('Signed in as ' + (r.account ? r.account.username : 'Plex user'), 'ok'); await afterSignIn(); return; }
      } catch (e) { const s = $('#pin-status'); if (s) s.textContent = 'Error: ' + e.message + ' (retrying)'; }
      pinTimer = setTimeout(poll, 2000);
    };
    pinTimer = setTimeout(poll, 2000);
  });
  pinBox.appendChild(h('button', { class: 'btn primary', onclick: startPin }, 'Sign in with Plex'));

  const login = h('input', { type: 'text', autocomplete: 'username', placeholder: 'Email or username' });
  const pass = h('input', { type: 'password', autocomplete: 'current-password', placeholder: 'Password' });
  const otp = h('input', { type: 'text', inputmode: 'numeric', autocomplete: 'one-time-code', placeholder: '2FA code (if enabled)' });
  const err = h('div');
  const form = h('form', { class: 'stack', onsubmit: async (e) => {
    e.preventDefault();
    clear(err);
    const btn = form.querySelector('button'); btn.disabled = true;
    try {
      const r = await post('/api/auth/signin', { login: login.value, password: pass.value, otp: otp.value || null });
      pass.value = '';
      toast('Signed in as ' + (r.account ? r.account.username : 'Plex user'), 'ok');
      await afterSignIn();
    } catch (ex) { err.appendChild(errorBox(ex)); } finally { btn.disabled = false; }
  } }, login, pass, otp, err, h('button', { class: 'btn primary', type: 'submit' }, 'Sign in'));
  [login, pass, otp].forEach((i) => { i.style.width = '100%'; });

  root.append(h('h1', null, 'Sign in to Plex'),
    h('p', { class: 'muted' }, 'Plex Offline needs your Plex account to find your servers. Your password is sent only to plex.tv.'),
    h('div', { class: 'cards2', style: { marginTop: '18px' } },
      h('div', { class: 'card' }, h('h2', { style: { marginTop: 0 } }, 'Sign in with Plex'), pinBox),
      h('div', { class: 'card' }, h('h2', { style: { marginTop: 0 } }, 'Username and password'), form)));
  if (!isCurrent()) clearTimeout(pinTimer);
}

async function afterSignIn() {
  clearTimeout(pinTimer);
  await loadAuth();
  try { await post('/api/servers/refresh'); } catch (e) { /* shown in status */ }
  await loadStatus();
  location.hash = '#/browse';
}

// ---------------- offline library ----------------
function localThumb(sid, rk) { return '/api/local-thumb/' + enc(sid) + '/' + enc(rk); }

async function viewLibrary(root, parts, isCurrent) {
  const [lib, rules] = await Promise.all([api('/api/library'), api('/api/rules').catch(() => null)]);
  if (!isCurrent()) return;
  if (parts[0] === 'show') return libraryShow(root, lib, parts[1], parts[2]);
  if (parts[0] === 'movie') return libraryMovie(root, lib, parts[1], parts[2]);

  const st = S.status || {};
  const diskTxt = fmtBytes(lib.total_size) + ' used' + (st.disk_free_bytes != null ? ' · ' + fmtBytes(st.disk_free_bytes) + ' free' : '');
  root.appendChild(h('div', { class: 'row spread' },
    h('h1', null, 'Offline library'),
    h('span', { class: 'muted' }, lib.shows.length + ' shows · ' + lib.movies.length + ' movies · ' + diskTxt)));

  const onboarding = onboardingCard(rules);
  if (onboarding) root.appendChild(onboarding);

  if (!lib.shows.length && !lib.movies.length) {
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

  // Filter + sort for the full library.
  const prefs = JSON.parse(localStorage.getItem('libView') || '{}');
  const q = h('input', { type: 'search', placeholder: 'Filter library', value: prefs.q || '' });
  const sort = h('select', null, [['title', 'Title'], ['added', 'Recently added'], ['size', 'Size'], ['unwatched', 'Unwatched first']]
    .map(([v, l]) => h('option', { value: v, selected: (prefs.sort || 'title') === v }, l)));
  sort.value = prefs.sort || 'title';
  const grids = h('div');
  root.appendChild(h('div', { class: 'toolbar', style: { marginTop: '22px' } }, q, h('span', { class: 'muted' }, 'Sort'), sort));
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
        poster(localThumb(s.server_id, s.show_rating_key), s.title, { badge: s.unwatched_count ? String(s.unwatched_count) : null, watched: !s.unwatched_count }),
        h('div', { class: 't', title: s.title }, s.title),
        h('div', { class: 's' }, s.episode_count + ' episode' + (s.episode_count === 1 ? '' : 's') + ' · ' + fmtBytes(s.size_bytes))))));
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

/** Wide tile that starts playback (resume) on click; the caption links to the show/movie page. */
function playTile(i, label) {
  const href = i.kind === 'episode' && i.show_rating_key
    ? '#/library/show/' + enc(i.server_id) + '/' + enc(i.show_rating_key)
    : '#/library/movie/' + enc(i.server_id) + '/' + enc(i.rating_key);
  const title = i.kind === 'episode' ? (i.show_title || i.title) : i.title;
  const sub = i.kind === 'episode' ? epCode(i) + ' · ' + i.title : [i.year, fmtDur(i.duration_ms)].filter(Boolean).join(' · ');
  const pst = poster(localThumb(i.server_id, i.rating_key), title, { wide: true, progress: progressOf(i) });
  pst.appendChild(h('span', { class: 'badge grey left' }, '▶ ' + label));
  pst.title = label;
  pst.addEventListener('click', act(() => post('/api/play', { server_id: i.server_id, rating_key: i.rating_key, from_start: false })));
  return h('div', { class: 'tile' }, pst,
    h('a', { class: 't', href, title }, title),
    h('div', { class: 's' }, sub));
}

/** First-run card: shown while signed in without any rules (dismissable). */
function onboardingCard(rules) {
  if (!rules || rules.length || !(S.auth && S.auth.signed_in) || localStorage.getItem('onboardingDismissed')) return null;
  const card = h('div', { class: 'card onboarding' },
    h('div', { class: 'row spread' }, h('h2', { style: { margin: 0 } }, 'Get started'),
      h('button', { class: 'btn small', onclick: () => { localStorage.setItem('onboardingDismissed', '1'); card.remove(); } }, 'Dismiss')),
    h('p', null, 'Plex Offline can keep your shows downloaded automatically, in episode order, so there is always something to watch offline.'),
    h('ul', null,
      h('li', null, h('b', null, 'Pick shows to keep downloaded: '), 'open a show in ', h('a', { href: '#/browse' }, 'Browse'), ' and choose “Keep next N downloaded”.'),
      h('li', null, h('b', null, 'Continue Watching: '), 'a Continue Watching rule follows your Plex “On Deck” list and keeps the next episodes of everything you are watching downloaded.')),
    h('div', { class: 'row' },
      h('button', { class: 'btn primary', onclick: act(async () => {
        const r = await post('/api/onboarding/ondeck');
        toast(r.created.length ? 'Your Continue Watching will be kept downloaded (next 2 episodes per show)' : 'Continue Watching rule already exists', 'ok');
        softRefresh(200);
      }) }, 'Keep my Continue Watching downloaded (next 2 per show)'),
      h('a', { class: 'btn', href: '#/browse' }, 'Pick shows')));
  return card;
}

function progressOf(i) { return i.duration_ms && i.view_offset_ms && !i.watched ? i.view_offset_ms / i.duration_ms : 0; }

function subTags(i) {
  const tags = (i.subtitles || []).map((l) => h('span', { class: 'tag sub', title: 'Subtitle downloaded' }, 'CC ' + l));
  for (const w of i.subtitle_wants || []) {
    if (w.state === 'done') continue;
    if ((i.subtitles || []).some((l) => l.startsWith(w.language) || w.language.startsWith(l))) continue;
    tags.push(h('span', { class: 'tag ' + (w.state === 'not_found' ? 'err' : 'want'), title: w.state === 'not_found' ? 'Not found yet' : 'Searching when online' }, w.language + (w.state === 'not_found' ? ' \u2717' : ' \u2026')));
  }
  return tags;
}

function localActions(i, refresh) {
  const ref = { server_id: i.server_id, rating_key: i.rating_key };
  const resumable = i.view_offset_ms > 10000 && !i.watched;
  const btns = [];
  if (!i.file_exists) btns.push(h('span', { class: 'tag err' }, 'file missing'));
  btns.push(h('button', { class: 'btn small primary', disabled: !i.file_exists, onclick: act(() => post('/api/play', { ...ref, from_start: false })) },
    resumable ? '\u25b6 Resume ' + fmtClock(i.view_offset_ms) : '\u25b6 Play'));
  if (resumable) btns.push(h('button', { class: 'btn small', onclick: act(() => post('/api/play', { ...ref, from_start: true })) }, 'From start'));
  btns.push(h('button', { class: 'btn small', title: i.watched ? 'Mark unwatched' : 'Mark watched', onclick: act(async () => {
    await post('/api/items/' + enc(i.server_id) + '/' + enc(i.rating_key) + '/watched', { watched: !i.watched });
    refresh();
  }) }, i.watched ? 'Unwatch' : '\u2713 Watched'));
  btns.push(h('button', { class: 'btn small', onclick: () => openSubtitles(i.server_id, i.rating_key, i.display_name) }, 'Subtitles'));
  if (i.download_id) {
    btns.push(h('button', { class: 'btn small danger', onclick: act(async () => {
      if (!await confirmDialog('Delete download', 'Delete "' + i.display_name + '" from this PC? (It stays on your Plex server.)', 'Delete')) return;
      await del('/api/downloads/' + i.download_id + '?delete_files=true');
      toast('Deleted', 'ok');
      refresh();
    }) }, 'Delete'));
  }
  return btns;
}

function libraryShow(root, lib, sid, showRk) {
  const show = lib.shows.find((s) => s.server_id === sid && s.show_rating_key === showRk);
  root.appendChild(h('a', { class: 'back', href: '#/library' }, '\u2190 Library'));
  if (!show) { root.appendChild(h('div', { class: 'empty' }, 'This show has no downloaded episodes.')); return; }
  const rule = show.rule;
  root.appendChild(h('div', { class: 'hero' },
    poster(localThumb(sid, showRk), show.title),
    h('div', { class: 'info' },
      h('h1', null, show.title),
      h('div', { class: 'meta' }, h('span', null, show.episode_count + ' downloaded'), h('span', null, show.unwatched_count + ' unwatched'), h('span', null, fmtBytes(show.size_bytes))),
      rule ? h('p', { class: 'muted' }, (rule.enabled ? 'Keeping the next ' + rule.keep_unwatched + ' unwatched episodes downloaded' : 'Rule disabled') +
        (rule.delete_watched ? '; watched episodes are deleted after ' + rule.delete_after_hours + ' h' : '') + '.') : null,
      h('div', { class: 'row' },
        nextUp(show) ? h('button', { class: 'btn primary', onclick: act(() => post('/api/play', { server_id: sid, rating_key: nextUp(show).rating_key, from_start: false })) },
          '\u25b6 Play next: ' + epCode(nextUp(show))) : null,
        h('a', { class: 'btn', href: '#/browse/' + enc(sid) + '/show/' + enc(showRk) }, 'More episodes on Plex')))));
  for (const season of show.seasons) {
    root.appendChild(h('h2', null, season.index === 0 ? 'Specials' : 'Season ' + season.index));
    root.appendChild(h('div', { class: 'eplist' }, season.episodes.map((e) => episodeRow(e, {
      thumb: localThumb(e.server_id, e.rating_key),
      actions: localActions(e, softRefresh),
      tags: [h('span', { class: 'tag' }, fmtBytes(e.size_bytes)), ...subTags(e)],
    }))));
  }
}

function nextUp(show) {
  for (const s of show.seasons) for (const e of s.episodes) if (!e.watched && e.file_exists) return e;
  return null;
}

function episodeRow(e, o) {
  const watched = e.watched || (e.view_count > 0);
  const prog = e.duration_ms && e.view_offset_ms && !watched ? e.view_offset_ms / e.duration_ms : 0;
  return h('div', { class: 'ep' + (watched ? ' watched' : '') },
    poster(o.thumb, epCode(e), { wide: true, watched, progress: prog }),
    h('div', { class: 'body' },
      h('div', { class: 'title' }, h('span', { class: 'num' }, e.episode_index !== null && e.episode_index !== undefined ? 'E' + pad2(e.episode_index) : ''), e.title),
      h('div', { class: 'small muted' }, [fmtDur(e.duration_ms), prog ? Math.round(prog * 100) + '% watched' : null].filter(Boolean).join(' \u00b7 ')),
      e.summary ? h('div', { class: 'desc' }, e.summary) : null,
      o.tags && o.tags.length ? h('div', { style: { marginTop: '4px' } }, o.tags) : null),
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
      h('p', { class: 'summary' }, m.summary || ''),
      h('div', null, subTags(m)),
      h('div', { class: 'row', style: { marginTop: '12px' } }, localActions(m, softRefresh)))));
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
  }
  setServer(sid);
  const sub = parts[1];
  const searchInput = h('input', { type: 'search', placeholder: 'Search movies & shows', value: sub === 'search' ? (params.get('q') || '') : '' });
  const searchForm = h('form', { class: 'row', onsubmit: (e) => { e.preventDefault(); if (searchInput.value.trim()) location.hash = '#/browse/' + enc(sid) + '/search?q=' + enc(searchInput.value.trim()); } }, searchInput);
  const sectionsBar = h('div', { class: 'pills' });
  root.appendChild(h('div', { class: 'toolbar' }, serverPicker(sid), searchForm,
    h('button', { class: 'btn small', title: 'Re-check servers', onclick: act(async () => { const r = await post('/api/servers/refresh'); S.servers = r.servers; await loadStatus(); softRefresh(0); }) }, '\u21bb')));
  root.appendChild(sectionsBar);
  const body = h('div');
  root.appendChild(body);

  // Sections (loaded in parallel with the content).
  const secP = api('/api/servers/' + enc(sid) + '/sections').then((secs) => {
    append(sectionsBar, [
      h('a', { class: 'pill' + (!sub ? ' active' : ''), href: '#/browse/' + enc(sid) }, 'Home'),
      ...secs.map((s) => h('a', { class: 'pill' + (sub === 'section' && parts[2] === s.key ? ' active' : ''), href: '#/browse/' + enc(sid) + '/section/' + enc(s.key) }, s.title)),
    ]);
    return secs;
  }).catch((e) => { sectionsBar.appendChild(errorBox(e)); return []; });

  switch (sub) {
    case undefined: await browseHome(body, sid, secP); break;
    case 'section': await browseSection(body, sid, parts[2], params, secP); break;
    case 'search': await browseSearch(body, sid, params.get('q') || ''); break;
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
  const watched = e.kind === 'show' || e.kind === 'season' ? unwatched === 0 : (e.view_count || 0) > 0;
  const prog = e.duration_ms && e.view_offset_ms ? e.view_offset_ms / e.duration_ms : 0;
  let badge = null;
  if (e.downloaded) badge = '\u2193 offline';
  else if (e.download) badge = e.download.state;
  else if (unwatched) badge = String(unwatched);
  const title = e.kind === 'episode' ? (e.show_title || e.title) : e.title;
  const subtitle = e.kind === 'episode' ? epCode(e) + ' \u00b7 ' + e.title : [e.year, e.kind === 'show' && e.leaf_count ? e.leaf_count + ' episodes' : null].filter(Boolean).join(' \u00b7 ');
  return h('a', { class: 'tile', href: entryHref(sid, e) },
    poster(imgUrl(sid, e.thumb, wide ? 400 : 300, wide ? 225 : 450), title, { wide, badge, watched, progress: prog }),
    h('div', { class: 't', title }, title),
    h('div', { class: 's' }, subtitle || '\u00a0'));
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
  const sortSel = h('select', { onchange: () => go(sortSel.value, unwatched) },
    [['titleSort', 'Title'], ['addedAt:desc', 'Recently added'], ['originallyAvailableAt:desc', 'Release date'], ['lastViewedAt:desc', 'Recently watched'], ['rating:desc', 'Rating']]
      .map(([v, l]) => h('option', { value: v, selected: v === sort }, l)));
  sortSel.value = sort;
  const uw = h('input', { type: 'checkbox', checked: unwatched, onchange: () => go(sort, uw.checked) });
  body.appendChild(h('div', { class: 'toolbar' }, h('span', { class: 'muted' }, 'Sort'), sortSel, h('label', { class: 'check' }, uw, 'Unwatched only'), h('span', { class: 'muted', id: 'sec-total' })));
  const grid = h('div', { class: 'grid' });
  const more = h('button', { class: 'btn' }, 'Load more');
  body.append(grid, h('div', { style: { textAlign: 'center', margin: '18px' } }, more));
  let start = 0;
  const size = 60;
  const loadPage = async () => {
    more.disabled = true;
    const r = await api('/api/servers/' + enc(sid) + '/sections/' + enc(key) + '/items?start=' + start + '&size=' + size + '&sort=' + enc(sort) + (unwatched ? '&unwatched=1' : ''));
    remember(sid, r.items);
    append(grid, r.items.map((e) => entryTile(sid, e)));
    start += r.items.length;
    const t = $('#sec-total'); if (t) t.textContent = r.total + ' items';
    more.classList.toggle('hidden', start >= r.total || !r.items.length);
    more.disabled = false;
  };
  more.addEventListener('click', act(loadPage));
  await loadPage();
  await secP;
}

async function browseSearch(body, sid, q) {
  body.appendChild(h('h2', null, 'Results for \u201c' + q + '\u201d'));
  const list = await api('/api/servers/' + enc(sid) + '/search?q=' + enc(q));
  body.appendChild(tileGrid(sid, list.filter((e) => ['movie', 'show', 'episode', 'season'].includes(e.kind)), false));
}

function downloadState(e) {
  if (e.downloaded) return h('span', { class: 'tag ok' }, 'Downloaded');
  if (e.download) {
    const d = e.download;
    const pct = d.bytes_total ? ' ' + Math.round(100 * d.bytes_done / d.bytes_total) + '%' : '';
    return h('span', { class: 'tag state-' + d.state + (d.state === 'failed' ? ' err' : ''), title: d.error || '' }, d.state + pct);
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
  let head = S.entries[sid + ':' + showRk];
  if (!head || head.summary === undefined) {
    try { head = await api('/api/servers/' + enc(sid) + '/items/' + enc(showRk) + '/meta'); remember(sid, [head]); } catch (e) { head = head || {}; }
  }
  const [seasons, episodes] = await Promise.all([
    api('/api/servers/' + enc(sid) + '/items/' + enc(showRk) + '/children'),
    api('/api/servers/' + enc(sid) + '/items/' + enc(showRk) + '/episodes'),
  ]);
  remember(sid, seasons); remember(sid, episodes);
  const title = head.title || (episodes[0] && episodes[0].show_title) || 'Show';
  const unwatched = episodes.filter((e) => !(e.view_count > 0));
  const rule = (seasons.concat([head]).find((x) => x.rule) || {}).rule;
  const nInput = h('input', { type: 'number', min: 1, max: 100, value: rule ? rule.keep_unwatched : 3 });
  const n = () => Math.max(1, parseInt(nInput.value, 10) || 3);
  const showThumb = head.thumb || '/library/metadata/' + showRk + '/thumb';
  body.appendChild(h('div', { class: 'hero' },
    poster(imgUrl(sid, showThumb, 300, 450), title),
    h('div', { class: 'info' },
      h('h1', null, title),
      h('div', { class: 'meta' }, [head.year, seasons.length + ' seasons', episodes.length + ' episodes', unwatched.length + ' unwatched'].filter(Boolean).map((x) => h('span', null, x))),
      head.summary ? h('p', { class: 'summary' }, head.summary) : null,
      h('div', { class: 'row' },
        h('span', null, 'Next'), nInput, h('span', null, 'unwatched:'),
        h('button', { class: 'btn primary', onclick: act(() => enqueue({ server_id: sid, show_rating_key: showRk, unwatched_only: true, limit: n() })) }, 'Download'),
        h('button', { class: 'btn', title: 'Creates a rule that keeps this many unwatched episodes downloaded, in order', onclick: act(async () => {
          await post('/api/rules', { server_id: sid, kind: 'show', target_rating_key: showRk, title, keep_unwatched: n(), enabled: true });
          toast('Will keep the next ' + n() + ' unwatched episodes of ' + title + ' downloaded', 'ok');
          softRefresh();
        }) }, rule ? 'Update rule (keep ' + rule.keep_unwatched + ')' : 'Keep next N downloaded'),
        h('button', { class: 'btn', onclick: act(async () => {
          if (!await confirmDialog('Download whole show', 'Download all ' + episodes.length + ' episodes of ' + title + '?', 'Download all')) return;
          await enqueue({ server_id: sid, show_rating_key: showRk });
        }) }, 'Download all')),
      rule ? h('p', { class: 'small muted' }, 'Rule active: keeping ' + rule.keep_unwatched + ' unwatched episodes' + (rule.enabled ? '' : ' (disabled)') + '. Edit it under Downloads.') : null)));

  const bySeason = new Map();
  for (const e of episodes) { const k = e.season_index ?? 0; if (!bySeason.has(k)) bySeason.set(k, []); bySeason.get(k).push(e); }
  const seasonByIndex = new Map();
  seasons.forEach((s, i) => { seasonByIndex.set(s.season_index ?? (s.title && /\d+/.test(s.title) ? parseInt(s.title.match(/\d+/)[0], 10) : i + 1), s); });
  let focusEl = null;
  for (const [idx, eps] of [...bySeason.entries()].sort((a, b) => a[0] - b[0])) {
    const season = seasonByIndex.get(idx);
    const header = h('div', { class: 'row spread' },
      h('h2', null, season ? season.title : (idx === 0 ? 'Specials' : 'Season ' + idx)),
      season ? h('div', { class: 'row' },
        h('button', { class: 'btn small', onclick: act(() => enqueue({ server_id: sid, season_rating_key: season.rating_key, unwatched_only: true })) }, 'Download unwatched'),
        h('button', { class: 'btn small', onclick: act(() => enqueue({ server_id: sid, season_rating_key: season.rating_key })) }, 'Download season')) : null);
    if (season && season.rating_key === focusSeasonRk) focusEl = header;
    body.appendChild(header);
    body.appendChild(h('div', { class: 'eplist' }, eps.map((e) => episodeRow(e, {
      thumb: imgUrl(sid, e.thumb, 400, 225),
      tags: [downloadState(e)].filter(Boolean),
      actions: onlineItemActions(sid, e),
    }))));
  }
  if (focusEl) setTimeout(() => focusEl.scrollIntoView({ block: 'start' }), 50);
}

function onlineItemActions(sid, e) {
  const out = [];
  const watchedNow = (e.view_count || 0) > 0;
  const resumable = (e.view_offset_ms || 0) > 10000 && !watchedNow;
  const playIt = (fromStart) => act(() => post('/api/play', { server_id: sid, rating_key: e.rating_key, from_start: fromStart }));
  out.push(h('button', { class: 'btn small primary', title: e.downloaded ? 'Play the downloaded file' : 'Stream from the server', onclick: playIt(false) },
    resumable ? '▶ Resume ' + fmtClock(e.view_offset_ms) : '▶ Play'));
  if (resumable) out.push(h('button', { class: 'btn small', onclick: playIt(true) }, 'From start'));
  if (e.downloaded) {
    out.push(h('span', { class: 'tag ok' }, 'Downloaded'));
  } else if (e.download && e.download.state !== 'failed') {
    out.push(h('a', { class: 'btn small', href: '#/downloads' }, 'In queue'));
  } else {
    out.push(h('button', { class: 'btn small', onclick: act(() => enqueue({ server_id: sid, rating_key: e.rating_key })) }, '↓ Download'));
  }
  const watched = (e.view_count || 0) > 0;
  out.push(h('button', { class: 'btn small', onclick: act(async () => {
    await post('/api/items/' + enc(sid) + '/' + enc(e.rating_key) + '/watched', { watched: !watched });
    softRefresh();
  }) }, watched ? 'Unwatch' : '\u2713 Watched'));
  out.push(h('a', { class: 'btn small', href: '#/browse/' + enc(sid) + '/item/' + enc(e.rating_key) }, 'Details'));
  return out;
}

async function browseItem(body, sid, rk) {
  const d = await api('/api/servers/' + enc(sid) + '/items/' + enc(rk));
  const it = d.item;
  const isEp = it.kind === 'episode';
  const watch = d.remote_watch || {};
  const e = { ...it, view_count: watch.view_count, view_offset_ms: watch.view_offset_ms, downloaded: !!d.local, download: d.download };
  if (isEp && it.show_rating_key) body.appendChild(h('a', { class: 'back', href: '#/browse/' + enc(sid) + '/show/' + enc(it.show_rating_key) }, '\u2190 ' + (it.show_title || 'Show')));
  const streams = d.streams || [];
  const audio = streams.filter((s) => s.stream_type === 2);
  const subs = streams.filter((s) => s.stream_type === 3);
  body.appendChild(h('div', { class: 'hero' },
    poster(imgUrl(sid, it.thumb, isEp ? 640 : 300, isEp ? 360 : 450), it.title, { wide: isEp, watched: (watch.view_count || 0) > 0 }),
    h('div', { class: 'info' },
      h('h1', null, isEp ? epCode(it) + ' \u00b7 ' + it.title : it.title),
      isEp ? h('div', { class: 'muted' }, it.show_title) : null,
      h('div', { class: 'meta' }, [it.year, fmtDur(it.duration_ms), it.part_size ? fmtBytes(it.part_size) : null, it.container].filter(Boolean).map((x) => h('span', null, x))),
      h('p', { class: 'summary' }, it.summary || ''),
      audio.length ? h('div', { class: 'small' }, h('span', { class: 'muted' }, 'Audio: '), audio.map((s) => s.display_title || s.language_code || s.codec).join(', ')) : null,
      h('div', { class: 'small' }, h('span', { class: 'muted' }, 'Subtitles on server: '), subs.length ? subs.map((s) => (s.display_title || s.language_code || '?') + (s.key ? '' : ' (embedded)')).join(', ') : 'none'),
      h('div', { class: 'row', style: { marginTop: '12px' } }, downloadState(e), onlineItemActions(sid, e).filter((b) => b.textContent !== 'Details'),
        d.local ? h('button', { class: 'btn small', onclick: () => openSubtitles(sid, rk, it.title) }, 'Subtitles') : null))));
}

// ---------------- downloads + rules ----------------
async function viewDownloads(root) {
  const [dls, rules] = await Promise.all([api('/api/downloads'), api('/api/rules')]);
  S.downloads = dls;
  const active = dls.filter((d) => d.state !== 'completed');
  const done = dls.filter((d) => d.state === 'completed').sort((a, b) => (b.completed_at || 0) - (a.completed_at || 0));
  root.appendChild(h('div', { class: 'row spread' }, h('h1', null, 'Downloads'),
    h('div', { class: 'row' },
      h('button', { class: 'btn', onclick: act(async () => { await post('/api/downloads/pause-all'); softRefresh(200); }) }, '\u23f8 Pause all'),
      h('button', { class: 'btn', onclick: act(async () => { await post('/api/downloads/resume-all'); softRefresh(200); }) }, '▶ Resume all'),
      h('button', { class: 'btn', title: 'Retry failed and waiting downloads immediately', onclick: act(async () => { await post('/api/downloads/retry-now'); softRefresh(300); }, 'Retrying') }, 'Retry now'),
      h('button', { class: 'btn', onclick: act(() => post('/api/sync'), 'Sync started') }, '\u21bb Sync now'))));
  root.appendChild(h('h2', null, 'Queue (' + active.length + ')'));
  if (active.length) root.appendChild(h('p', { class: 'muted small' }, 'Downloads run top to bottom. Episodes of a show stay in episode order; moving one moves its show.'));
  if (!active.length) root.appendChild(h('div', { class: 'muted' }, 'The queue is empty.'));
  else root.appendChild(h('div', null, active.map(downloadRow)));

  root.appendChild(h('h2', null, 'Rules'));
  root.appendChild(h('p', { class: 'muted small' }, 'Rules keep the next unwatched episodes downloaded, strictly in order, and can clean up watched ones.'));
  root.appendChild(rulesTable(rules));

  if (done.length) {
    const list = h('div', { class: 'hidden' }, done.map(downloadRow));
    root.appendChild(h('div', { class: 'row spread' }, h('h2', null, 'Completed (' + done.length + ')'),
      h('button', { class: 'btn small', onclick: (ev) => { list.classList.toggle('hidden'); ev.currentTarget.textContent = list.classList.contains('hidden') ? 'Show' : 'Hide'; } }, 'Show')));
    root.appendChild(list);
  }
}

function dlSubText(d) {
  const parts = [];
  parts.push(fmtBytes(d.bytes_done) + (d.bytes_total ? ' of ' + fmtBytes(d.bytes_total) : ''));
  if (d.state === 'downloading' && d.speed_bps) parts.push(fmtBytes(d.speed_bps) + '/s');
  if (d.state === 'downloading' && d.eta_secs !== null && d.eta_secs !== undefined) parts.push(fmtEta(d.eta_secs) + ' left');
  if (d.attempts > 1 && d.state !== 'completed') parts.push('attempt ' + d.attempts);
  return parts.join(' \u00b7 ');
}

function downloadRow(d) {
  const pct = d.bytes_total ? Math.min(100, 100 * d.bytes_done / d.bytes_total) : (d.state === 'completed' ? 100 : 0);
  const actions = [];
  if (d.state === 'downloading' || d.state === 'queued') actions.push(h('button', { class: 'btn small icon', title: 'Pause', onclick: act(async () => { await post('/api/downloads/' + d.id + '/pause'); softRefresh(200); }) }, '\u23f8'));
  if (d.state === 'paused' || d.state === 'failed') actions.push(h('button', { class: 'btn small icon', title: d.state === 'failed' ? 'Retry' : 'Resume', onclick: act(async () => { await post('/api/downloads/' + d.id + '/resume'); softRefresh(200); }) }, d.state === 'failed' ? '\u21bb' : '\u25b6'));
  if (d.state === 'failed' || (d.state === 'queued' && d.error)) actions.push(h('button', { class: 'btn small', title: 'Retry now', onclick: act(async () => { await post('/api/downloads/' + d.id + '/retry'); softRefresh(200); }) }, 'Retry now'));
  if (d.state !== 'completed') {
    const mv = (action, title, icon) => h('button', { class: 'btn small icon', title, onclick: act(async () => { await post('/api/downloads/' + d.id + '/' + action); softRefresh(150); }) }, icon);
    actions.push(mv('top', 'Move to top (whole show)', '⤒'), mv('up', 'Move up', '↑'), mv('down', 'Move down', '↓'), mv('bottom', 'Move to bottom', '⤓'));
  }
  if (d.state === 'completed') actions.push(h('button', { class: 'btn small', onclick: act(() => post('/api/play', { server_id: d.server_id, rating_key: d.rating_key, from_start: false })) }, '\u25b6 Play'));
  actions.push(h('button', { class: 'btn small icon danger', title: 'Remove', onclick: act(async () => {
    const cb = h('input', { type: 'checkbox', checked: true });
    const ok = await confirmDialog('Remove download', 'Remove "' + d.name + '" from the list?', 'Remove', h('label', { class: 'check' }, cb, 'Also delete downloaded files'));
    if (!ok) return;
    await del('/api/downloads/' + d.id + '?delete_files=' + (cb.checked ? 'true' : 'false'));
    softRefresh(100);
  }) }, '\u2715'));
  return h('div', { class: 'dl ' + d.state, 'data-dl': d.id },
    h('div', { class: 'name', title: d.name }, d.name),
    h('div', { class: 'actions' }, actions),
    h('div', null,
      h('div', { class: 'bar' }, h('i', { style: { width: pct.toFixed(1) + '%' } })),
      h('div', { class: 'sub' }, h('span', { class: 'state ' + d.state }, d.state), ' ', h('span', { class: 'dl-text' }, dlSubText(d)),
        d.error && d.state !== 'completed' ? h('div', { class: 'err-text' }, d.error) : null)));
}

function rulesTable(rules) {
  const serverName = (id) => (S.servers.find((s) => s.id === id) || {}).name || id;
  const table = h('table', { class: 'rules' },
    h('thead', null, h('tr', null, ['Rule', 'Keep unwatched', 'Delete watched', 'After (h)', 'Specials', 'Enabled', 'Downloads', ''].map((t) => h('th', null, t)))));
  const tbody = h('tbody');
  for (const r of rules) {
    const keep = h('input', { type: 'number', min: 0, max: 500, value: r.keep_unwatched });
    const delW = h('input', { type: 'checkbox', checked: r.delete_watched });
    const hours = h('input', { type: 'number', min: 0, value: r.delete_after_hours });
    const spec = h('input', { type: 'checkbox', checked: r.include_specials });
    const en = h('input', { type: 'checkbox', checked: r.enabled });
    const kindLabel = r.kind === 'show' ? 'Show' : r.kind === 'on_deck' ? 'Continue Watching' : 'Watchlist';
    tbody.appendChild(h('tr', null,
      h('td', null, h('div', null, r.kind === 'show' && r.target_rating_key ? h('a', { href: '#/browse/' + enc(r.server_id) + '/show/' + enc(r.target_rating_key) }, r.title) : r.title),
        h('div', { class: 'small muted' }, kindLabel + ' \u00b7 ' + serverName(r.server_id))),
      h('td', null, keep), h('td', null, delW), h('td', null, hours), h('td', null, spec), h('td', null, en),
      h('td', { class: 'muted' }, (r.downloads_completed || 0) + ' / ' + (r.downloads_total || 0)),
      h('td', null, h('div', { class: 'row' },
        h('button', { class: 'btn small', onclick: act(async () => {
          await put('/api/rules/' + r.id, { keep_unwatched: parseInt(keep.value, 10) || 0, delete_watched: delW.checked, delete_after_hours: parseInt(hours.value, 10) || 0, include_specials: spec.checked, enabled: en.checked });
        }, 'Rule saved') }, 'Save'),
        h('button', { class: 'btn small danger', onclick: act(async () => {
          if (!await confirmDialog('Delete rule', 'Delete the rule "' + r.title + '"? Downloaded files are kept.', 'Delete')) return;
          await del('/api/rules/' + r.id); softRefresh(100);
        }) }, 'Delete')))));
  }
  if (!rules.length) tbody.appendChild(h('tr', null, h('td', { colspan: 8, class: 'muted' }, 'No rules yet. Open a show under Browse and use \u201cKeep next N downloaded\u201d.')));
  table.appendChild(tbody);

  // Add Continue Watching / Watchlist rules.
  const srv = h('select', null, S.servers.map((s) => h('option', { value: s.id }, s.name)));
  const kind = h('select', null, h('option', { value: 'on_deck' }, 'Continue Watching'), h('option', { value: 'watchlist' }, 'Watchlist'));
  const n = h('input', { type: 'number', min: 1, max: 100, value: 2 });
  const add = h('div', { class: 'row', style: { marginTop: '12px' } }, h('span', { class: 'muted' }, 'Add rule:'), kind, h('span', { class: 'muted' }, 'on'), srv, h('span', { class: 'muted' }, 'keep'), n,
    h('button', { class: 'btn small', disabled: !S.servers.length, onclick: act(async () => {
      await post('/api/rules', { server_id: srv.value, kind: kind.value, title: kind.value === 'on_deck' ? 'Continue Watching' : 'Watchlist', keep_unwatched: parseInt(n.value, 10) || 1 });
      softRefresh(100);
    }, 'Rule added') }, 'Add'));
  return h('div', { class: 'card' }, table, add);
}

/** Update a download row in place from a progress event (no re-render). */
function onProgress(ev) {
  const row = document.querySelector('.dl[data-dl="' + ev.id + '"]');
  const d = S.downloads.find((x) => x.id === ev.id);
  if (d) {
    d.bytes_done = ev.bytes_done; d.bytes_total = ev.bytes_total ?? d.bytes_total; d.speed_bps = ev.speed_bps;
    d.eta_secs = d.bytes_total && ev.speed_bps ? Math.round((d.bytes_total - d.bytes_done) / ev.speed_bps) : null;
    if (d.state !== 'downloading') d.state = 'downloading';
  }
  if (!row || !d) return;
  const pct = d.bytes_total ? Math.min(100, 100 * d.bytes_done / d.bytes_total) : 0;
  row.querySelector('.bar > i').style.width = pct.toFixed(1) + '%';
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
  const close = () => { bg.remove(); S.subsDialog = null; };
  const body = h('div', null, loading());
  const bg = h('div', { class: 'modal-bg', onclick: (e) => { if (e.target === bg) close(); } },
    h('div', { class: 'modal' },
      h('div', { class: 'head' }, h('h2', null, 'Subtitles'), h('button', { class: 'btn small', onclick: close }, 'Close')),
      h('div', { class: 'muted', style: { marginBottom: '8px' } }, title || ''),
      body));
  $('#modal-root').appendChild(bg);
  const base = '/api/items/' + enc(sid) + '/' + enc(rk) + '/subtitles';
  let lastLang = null;
  let lastResults = null; // keep search results across refreshes
  const results = h('div');
  const refresh = async () => {
    let d;
    try { d = await api(base); } catch (e) { clear(body).appendChild(errorBox(e)); return; }
    clear(body);
    lastLang = lastLang || (d.preferred && d.preferred[0]) || 'eng';
    if (d.busy) body.appendChild(h('div', { class: 'tag want', style: { marginBottom: '8px' } }, 'Fetching subtitles…'));

    body.appendChild(h('h3', null, 'Subtitle files on this PC'));
    body.appendChild(d.local.length ? h('div', { class: 'list' }, d.local.map((s) => h('div', null,
      h('span', { class: 'tag sub' }, s.language || 'und'),
      h('span', { class: 'grow', title: s.local_path }, (s.language_name ? s.language_name + ' · ' : '') + (s.title || s.local_path.split(/[\\/]/).pop())),
      s.exists === false ? h('span', { class: 'tag err' }, 'file missing') : null,
      h('span', { class: 'small muted' }, s.source + (s.forced ? ' · forced' : '') + (s.hearing_impaired ? ' · SDH' : '')),
      h('button', { class: 'btn small danger', onclick: act(async () => { await del('/api/subtitles/' + s.id); refresh(); }) }, 'Delete')))) : h('div', { class: 'muted' }, 'No subtitle files downloaded.'));

    body.appendChild(h('h3', null, 'Inside the video file'));
    if (!d.embedded_known) body.appendChild(h('div', { class: 'muted small' }, 'Not known yet (checked when the server is reachable).'));
    else body.appendChild(d.embedded.length ? h('div', { class: 'list' }, d.embedded.map((t) => h('div', null,
      h('span', { class: 'tag' }, t.language || 'und'),
      h('span', { class: 'grow' }, [t.language_name, t.title].filter(Boolean).join(' · ') || 'Track'),
      h('span', { class: 'small muted' }, [t.codec, t.forced ? 'forced' : null, t.hearing_impaired ? 'SDH' : null].filter(Boolean).join(' · '))))) : h('div', { class: 'muted' }, 'No embedded subtitle tracks.'));

    body.appendChild(h('h3', null, 'Wanted languages'));
    body.appendChild(h('p', { class: 'small muted' }, 'Wanted subtitles are fetched automatically whenever a connection is available, even on weak networks.'));
    if (d.wants.length) {
      body.appendChild(h('div', { class: 'list' }, d.wants.map((w) => h('div', null,
        h('span', { class: 'tag ' + (w.state === 'done' ? 'ok' : w.state === 'not_found' ? 'err' : 'want') }, w.language),
        h('span', { class: 'grow' }, langLabel(w.language, w.language_name) + ': ' +
          (w.state === 'done' ? 'downloaded' : w.state === 'not_found' ? 'not found' : 'pending' + (w.next_try ? ', next try ' + fmtWhen(w.next_try) : '')) +
          (w.attempts ? ' · ' + w.attempts + ' attempt' + (w.attempts === 1 ? '' : 's') : '')),
        w.last_error ? h('span', { class: 'small err-text', title: w.last_error }, w.last_error.length > 60 ? w.last_error.slice(0, 60) + '…' : w.last_error) : null))));
      if (d.wants.some((w) => w.state !== 'done')) {
        body.appendChild(h('div', { class: 'row', style: { marginTop: '8px' } },
          h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/retry'); refresh(); }, 'Retrying') }, 'Retry now')));
      }
    } else body.appendChild(h('div', { class: 'muted' }, 'None.'));
    if (d.missing && d.missing.length) {
      body.appendChild(h('div', { class: 'row', style: { marginTop: '8px' } },
        h('span', { class: 'muted small' }, 'Missing preferred languages:'),
        d.missing.filter((m) => !d.wants.some((w) => w.language === m && w.state === 'pending')).map((m) =>
          h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/want', { language: m }); refresh(); }, 'Queued') }, 'Want ' + m))));
    }
    const wantLang = h('input', { type: 'text', placeholder: 'language, e.g. en', value: lastLang, style: { width: '140px' } });
    body.appendChild(h('div', { class: 'row', style: { marginTop: '8px' } }, wantLang,
      h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/want', { language: wantLang.value }); refresh(); }, 'Queued') }, 'Want this language')));

    body.appendChild(h('h3', null, 'Search now'));
    const lang = h('input', { type: 'text', value: lastLang, style: { width: '140px' } });
    body.appendChild(h('form', { class: 'row', onsubmit: (e) => { e.preventDefault(); doSearch(lang.value); } }, lang, h('button', { class: 'btn small primary', type: 'submit' }, 'Search')));
    body.appendChild(results);
    if (lastResults) renderResults(lastResults);

    body.appendChild(h('h3', null, 'Import a file'));
    const path = h('input', { type: 'text', placeholder: 'C:\\path\\to\\subtitle.srt', style: { flex: '1' } });
    const ilang = h('input', { type: 'text', placeholder: 'language', value: lastLang, style: { width: '110px' } });
    body.appendChild(h('div', { class: 'row' }, path, ilang,
      h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/import', { path: path.value, language: ilang.value || null }); refresh(); }, 'Imported') }, 'Import')));
  };
  const renderResults = (res) => {
    clear(results);
    for (const err of res.errors || []) results.appendChild(h('div', { class: 'small err-text', style: { marginTop: '6px' } }, err));
    if (!res.candidates.length) { results.appendChild(h('div', { class: 'muted', style: { marginTop: '8px' } }, 'No results.')); return; }
    results.appendChild(h('div', { class: 'list', style: { marginTop: '8px' } }, res.candidates.map((c) => h('div', null,
      h('span', { class: 'tag' }, c.language || c.raw_language || '?'),
      h('span', { class: 'grow', title: c.file_name || c.title || '' }, c.title || c.file_name || '(untitled)'),
      h('span', { class: 'small muted' }, [c.provider || c.source, c.score !== null && c.score !== undefined ? 'score ' + c.score : null,
        c.downloads ? c.downloads + ' downloads' : null, c.perfect_match ? 'exact match' : null, c.hearing_impaired ? 'SDH' : null,
        c.forced ? 'forced' : null, c.ai_translated ? 'AI translated' : null].filter(Boolean).join(' · ')),
      h('button', { class: 'btn small', onclick: act(async () => { await post(base + '/fetch', { candidate: c }); refresh(); }, 'Subtitle downloaded') }, 'Get')))));
  };
  const doSearch = async (l) => {
    lastLang = l;
    clear(results).appendChild(loading());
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

/** Copy the diagnostics report; falls back to a dialog for manual copying. */
async function copyDiagnostics() {
  const { text } = await api('/api/diagnostics');
  try {
    await navigator.clipboard.writeText(text);
    toast('Diagnostics copied to the clipboard', 'ok');
    return;
  } catch (_) { /* show it instead */ }
  const ta = h('textarea', { class: 'diag', readonly: true }, text);
  const bg = h('div', { class: 'modal-bg', onclick: (e) => { if (e.target === bg) bg.remove(); } },
    h('div', { class: 'modal' },
      h('div', { class: 'head' }, h('h2', null, 'Diagnostics'), h('button', { class: 'btn small', onclick: () => bg.remove() }, 'Close')),
      h('p', { class: 'muted small' }, 'Select all and copy. Passwords and tokens are not included.'), ta));
  $('#modal-root').appendChild(bg);
  ta.select();
}

async function viewSettings(root) {
  const [s, st, pl] = await Promise.all([api('/api/settings'), api('/api/status').catch(() => null), api('/api/player').catch(() => null)]);
  const f = {};
  const text = (k, ph) => (f[k] = h('input', { type: 'text', value: s[k] ?? '', placeholder: ph || '' }));
  const pw = (k) => (f[k] = h('input', { type: 'password', value: s[k] ?? '', autocomplete: 'new-password' }));
  const num = (k, min, max, step) => (f[k] = h('input', { type: 'number', value: s[k], min, max, step: step || 1 }));
  const chk = (k) => (f[k] = h('input', { type: 'checkbox', checked: s[k] }));
  const list = (k, ph) => (f[k] = h('input', { type: 'text', value: (s[k] || []).join(', '), placeholder: ph }));
  const row = (label, input, help) => [h('label', null, label), input, help ? h('div', { class: 'help' }, help) : null];
  const playerBox = playerComponent(pl && pl.libmpv);

  const form = h('form', { class: 'form', onsubmit: async (e) => {
    e.preventDefault();
    const out = { ...s };
    for (const [k, el] of Object.entries(f)) {
      if (el.type === 'checkbox') out[k] = el.checked;
      else if (el.type === 'number') out[k] = Number(el.value);
      else if (Array.isArray(s[k])) out[k] = el.value.split(/[,\s]+/).map((x) => x.trim()).filter(Boolean);
      else out[k] = el.value === '' && (s[k] === null || k.startsWith('opensubtitles')) ? null : el.value;
    }
    out.watched_threshold = Number(f.watched_threshold.value) / 100;
    try { await put('/api/settings', out); toast('Settings saved', 'ok'); softRefresh(100); } catch (ex) { toastErr(ex); }
  } },
    h('h2', { class: 'full' }, 'Downloads'),
    row('Media folder', text('media_dir'), 'Where downloaded movies and episodes are stored.'),
    row('Simultaneous downloads', num('max_concurrent_downloads', 1, 10)),
    row('Connections per download', num('download_connections_per_file', 1, 8), 'Parallel connections per file (faster on slow links). Total = simultaneous downloads x this.'),
    row('Bandwidth limit (KiB/s)', num('bandwidth_limit_kbps', 0, 1000000), '0 = unlimited'),
    row('Minimum free space (MiB)', num('min_free_space_mb', 0, 10000000), 'Downloads pause when the disk gets this full.' + (st && st.disk_free_bytes != null ? ' Currently free: ' + fmtBytes(st.disk_free_bytes) + '.' : '')),
    row('Sync interval (seconds)', num('sync_interval_secs', 30, 86400)),
    h('h2', { class: 'full' }, 'Playback'),
    row('Audio languages', list('audio_languages', 'e.g. en, ja')),
    row('Watched threshold (%)', (f.watched_threshold = h('input', { type: 'number', min: 50, max: 100, value: Math.round((s.watched_threshold || 0.9) * 100) }))),
    row('Autoplay next episode', chk('autoplay_next')),
    row('Player component', playerBox),
    h('h2', { class: 'full' }, 'Subtitles'),
    row('Subtitle languages', list('subtitle_languages', 'e.g. en, no'), 'In order of preference (ISO codes).'),
    row('Fetch subtitles automatically', chk('auto_subtitles')),
    row('OpenSubtitles API key', text('opensubtitles_api_key'), 'Optional fallback when your Plex server finds nothing.'),
    row('OpenSubtitles username', text('opensubtitles_username')),
    row('OpenSubtitles password', pw('opensubtitles_password')),
    h('h2', { class: 'full' }, 'App'),
    row('Start with Windows', chk('start_with_windows')),
    row('Open this page on start', chk('open_ui_on_start')),
    row('Keep PC awake while downloading', chk('prevent_sleep_while_downloading'), 'Prevents sleep only while a download is running.'),
    row('Desktop notifications', chk('notifications'), 'Downloads finished or failed, subtitles ready (needs the tray icon).'),
    row('Web UI port', num('web_port', 1024, 65535), 'Takes effect after restart.'),
    h('div', { class: 'full row', style: { marginTop: '10px' } },
      h('button', { class: 'btn primary', type: 'submit' }, 'Save settings'),
      h('button', { class: 'btn', type: 'button', onclick: act(() => post('/api/open-media-folder')) }, 'Open media folder'),
      h('button', { class: 'btn', type: 'button', onclick: act(() => post('/api/open-log-folder')) }, 'Open log folder'),
      h('button', { class: 'btn', type: 'button', title: 'Version, settings without passwords, server status and recent errors', onclick: act(copyDiagnostics) }, 'Copy diagnostics')));
  root.appendChild(h('h1', null, 'Settings'));
  root.appendChild(h('div', { class: 'card' }, form));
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
      case 'download_progress': onProgress(ev); statusSoon(); break;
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
      case 'player_state_changed':
        if (S.status) { S.status.player = { ...(S.status.player || {}), active: !!ev.playing, playing: ev.playing, position_ms: ev.position_ms, paused: ev.paused }; renderStatus(); }
        if (!ev.playing) statusSoon(300);
        else if (!S.status || !S.status.player || !S.status.player.title) statusSoon(300);
        break;
      case 'notice': toast(ev.message, ev.level === 'error' || ev.level === 'warn' ? 'error' : 'info'); break;
      case 'auth_changed': loadAuth(); statusSoon(300); break;
      case 'resync': statusSoon(); softRefresh(); break;
    }
  };
  es.onerror = () => { /* EventSource reconnects by itself */ };
  es.onopen = () => statusSoon(50);
}
let statusTimer = null;
function statusSoon(delay = 1500) {
  if (statusTimer) return;
  statusTimer = setTimeout(async () => { statusTimer = null; await loadStatus(); }, delay);
}

// ---------------- boot ----------------
window.addEventListener('hashchange', () => { clearTimeout(pinTimer); render(); window.scrollTo(0, 0); });
(async function boot() {
  await Promise.all([loadAuth(), loadStatus()]);
  await render();
  connectEvents();
  setInterval(loadStatus, 30000);
})();
