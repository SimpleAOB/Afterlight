// The Afterlight window: Clips, Share (share.js) and Settings.
// Talks to the Rust side (src/ui/*.rs) through Tauri's invoke(). When opened
// in a plain browser (no Tauri), mock.js stands in with sample data.
'use strict';

const TAURI = window.__TAURI__;
const invoke = TAURI ? (cmd, args) => TAURI.core.invoke(cmd, args) : (cmd, args) => window.MockApi.invoke(cmd, args);
// Files are served by the app's own clip:// protocol (range requests + CORS, so
// <video> can seek and thumbnails can be drawn to a canvas).
const fileUrl = p => (!p ? '' : TAURI ? TAURI.core.convertFileSrc(p, 'clip') + clipVersion(p) : window.MockApi.fileUrl(p));
// A clip's address changes with its size, so once the AV1 shrink has swapped
// the file in, WebView2 loads it fresh instead of mixing in cached H.264 bytes.
function clipVersion(p) {
  if (!/\.mp4$/i.test(p)) return '';
  const c = state.lib.clips.find(x => x.path === p);
  return c?.size ? `?v=${c.size}${c.modified ? '-' + c.modified : ''}` : '';
}
// Tells the tray app which clip the player / trim view has open, so the AV1
// shrink waits to replace that file until it's closed.
function trackViewing(slot, v, path) {
  const set = p => TAURI && invoke('set_viewing', { slot, path: p }).catch(() => {});
  v.addEventListener('loadstart', () => set(v.getAttribute('src') ? path() : null));
  v.addEventListener('emptied', () => { if (!v.getAttribute('src')) set(null); });
}

const $ = s => document.querySelector(s);
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

const ICON = {
  play: '<svg viewBox="0 0 24 24"><path d="M8 5.5v13l10.5-6.5z" class="fill"/></svg>',
  crop: '<svg viewBox="0 0 24 24"><path d="M6 2v14a2 2 0 0 0 2 2h14M2 6h14a2 2 0 0 1 2 2v14"/></svg>',
  rename: '<svg viewBox="0 0 24 24"><path d="M4 20h4L19 9l-4-4L4 16z"/><path d="M13.5 6.5l4 4"/></svg>',
  copy: '<svg viewBox="0 0 24 24"><rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2"/></svg>',
  link: '<svg viewBox="0 0 24 24"><path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1"/><path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"/></svg>',
  folder: '<svg viewBox="0 0 24 24"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>',
  trash: '<svg viewBox="0 0 24 24"><path d="M4 7h16M10 11v6M14 11v6M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12M9 7V4h6v3"/></svg>',
  image: '<svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="2"/><circle cx="9" cy="10" r="2"/><path d="M21 16l-5-5-9 9"/></svg>',
  download: '<svg viewBox="0 0 24 24"><path d="M12 4v11M7 10l5 5 5-5M5 20h14"/></svg>',
  reset: '<svg viewBox="0 0 24 24"><path d="M4 12a8 8 0 1 0 2.4-5.7L4 8.5"/><path d="M4 4v4.5h4.5"/></svg>',
  ext: '<svg viewBox="0 0 24 24"><path d="M14 4h6v6M20 4l-9 9M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4"/></svg>',
  scissors: '<svg viewBox="0 0 24 24"><circle cx="6" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M8.1 8.1L20 20M8.1 15.9L20 4"/></svg>',
  check: '<svg viewBox="0 0 24 24"><path d="M5 12.5l4.5 4.5L19 7.5"/></svg>',
  star: '<svg viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.3 5.9.9-4.3 4.1 1 5.8-5.2-2.7-5.2 2.7 1-5.8-4.3-4.1 5.9-.9z"/></svg>',
  starOn: '<svg viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.3 5.9.9-4.3 4.1 1 5.8-5.2-2.7-5.2 2.7 1-5.8-4.3-4.1 5.9-.9z" class="fill"/></svg>',
  fit: '<svg viewBox="0 0 24 24"><path d="M4 4l5 5M9 5v4H5M20 4l-5 5M15 5v4h4M4 20l5-5M9 19v-4H5M20 20l-5-5M15 19v-4h4"/></svg>',
  warn: '<svg viewBox="0 0 24 24"><path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17.5v.01"/></svg>',
};

// ---------------------------------------------------------------- state
const state = {
  lib: { clips: [], games: [], clipsDir: '', recorder: { running: true, hotkey: 'F7', clipSeconds: 30 } },
  view: 'games',       // 'games' | 'clips'
  game: null,          // null = all clips, otherwise the game's raw tag
  session: null,       // set when opened after a game closed: only that session's clips
  sort: 'Date',
  desc: true,
  query: '',
  selected: null,      // clip stem
  visible: [],         // clips in the grid, in order
};

// ---------------------------------------------------------------- pages
const PAGES = ['clips', 'share', 'settings'];
let page = 'clips';
function showPage(p) {
  if (!PAGES.includes(p)) p = 'clips';
  const was = page;
  page = p;
  hideMenu();
  hotkeyPicker.cancel();
  for (const id of PAGES) $('#page-' + id).hidden = id !== p;
  document.querySelectorAll('.rail-btn').forEach(b => b.classList.toggle('on', b.dataset.page === p));
  if (p === 'clips' && was !== 'clips') loadLibrary();
  if (p === 'settings') loadSettings();
  window.Share?.shown(p === 'share', p === 'settings' && settingsTab === 'share');
}
document.querySelectorAll('.rail-btn').forEach(b => b.addEventListener('click', () => showPage(b.dataset.page)));

// Settings sections (one at a time); the last one picked is remembered.
const TABS = ['general', 'clips', 'audio', 'share'];
let settingsTab = 'general';
try { const t = localStorage.getItem('settingsTab'); if (TABS.includes(t)) settingsTab = t; } catch (e) {}
function showSettingsTab(t) {
  if (!TABS.includes(t)) t = 'general';
  settingsTab = t;
  try { localStorage.setItem('settingsTab', t); } catch (e) {}
  document.querySelectorAll('#page-settings .tab').forEach(el => { el.hidden = el.dataset.tab !== t; });
  document.querySelectorAll('#s-tabs button').forEach(b => {
    b.classList.toggle('on', b.dataset.tab === t);
    b.setAttribute('aria-current', b.dataset.tab === t ? 'page' : 'false');
  });
  $('#page-settings .scroll').scrollTop = 0;
  if (page === 'settings') window.Share?.shown(false, t === 'share');
}
$('#s-tabs').addEventListener('click', e => { const b = e.target.closest('button'); if (b) showSettingsTab(b.dataset.tab); });
window.openSettings = tab => { showSettingsTab(tab); showPage('settings'); };
showSettingsTab(settingsTab);

// ---------------------------------------------------------------- formatting
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
function keyDate(key) {
  const m = /^(\d{4})-(\d\d)-(\d\d)_(\d\d)-(\d\d)-(\d\d)/.exec(key || '');
  return m ? new Date(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +m[6]) : null;
}
function clock(d) {
  const h = d.getHours(), ap = h >= 12 ? 'PM' : 'AM';
  return `${h % 12 || 12}:${String(d.getMinutes()).padStart(2, '0')} ${ap}`;
}
function whenLabel(key) {
  const d = keyDate(key);
  if (!d) return key;
  const now = new Date();
  const day = x => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const diff = Math.round((day(now) - day(d)) / 86400000);
  if (diff === 0) return `Today, ${clock(d)}`;
  if (diff === 1) return `Yesterday, ${clock(d)}`;
  const year = d.getFullYear() !== now.getFullYear() ? ` ${d.getFullYear()}` : '';
  return `${MONTHS[d.getMonth()]} ${d.getDate()}${year}, ${clock(d)}`;
}
function ago(key) {
  const d = keyDate(key);
  if (!d) return '';
  const s = (Date.now() - d.getTime()) / 1000;
  if (s < 3600) return `${Math.max(1, Math.round(s / 60))} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  if (s < 86400 * 14) return `${Math.round(s / 86400)} d ago`;
  return `${MONTHS[d.getMonth()]} ${d.getDate()}`;
}
const fmtLen = s => (s == null ? '–:––' : `${Math.floor(Math.round(s) / 60)}:${String(Math.round(s) % 60).padStart(2, '0')}`);
function fmtTime(s) {
  const cs = Math.round(Math.max(0, s) * 100);
  return `${Math.floor(cs / 6000)}:${String(Math.floor(cs / 100) % 60).padStart(2, '0')}.${String(cs % 100).padStart(2, '0')}`;
}
function fmtSize(b) {
  const mb = b / 1048576;
  return mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`;
}
const resLabel = (w, h) => (!h ? '' : h >= 2160 ? '4K' : h >= 1440 ? '1440p' : h >= 1080 ? '1080p' : `${h}p`);
const TINTS = ['#5b2a33', '#5a3a22', '#23384f', '#1f4a45', '#3d2e55', '#2f4526', '#4d2b4a', '#2b3f5a'];
function tint(name) {
  let h = 0;
  for (const c of name) h = (h * 31 + c.codePointAt(0)) >>> 0;
  return TINTS[h % TINTS.length];
}
function initials(name) {
  if (name === 'Untagged') return '?';
  const w = name.replace(/[^\p{L}\p{N} ]/gu, ' ').split(/\s+/).filter(Boolean);
  if (!w.length) return '?';
  return (w.length === 1 ? w[0].slice(0, 2) : w[0][0] + w[1][0]).toUpperCase();
}

// ---------------------------------------------------------------- toasts
function toast(text, err = false) {
  const el = document.createElement('div');
  el.className = 'toast' + (err ? ' err' : '');
  el.innerHTML = (err ? ICON.warn : ICON.check) + `<span>${esc(text)}</span>`;
  $('#toasts').append(el);
  setTimeout(() => el.remove(), err ? 5000 : 2600);
}
async function run(promise, okText) {
  try {
    const r = await promise;
    if (okText) toast(okText);
    return r;
  } catch (e) {
    toast(String(e?.message ?? e), true);
    throw e;
  }
}

// ---------------------------------------------------------------- library
async function loadLibrary() {
  try {
    state.lib = await invoke('list_library');
    if (state.lib.sort && !loadLibrary.sortRead) {
      state.sort = state.lib.sort;
      state.desc = state.lib.desc;
      loadLibrary.sortRead = true;
    }
  } catch (e) {
    toast(`Couldn't read the clips folder: ${e}`, true);
  }
  render();
}

const gameName = raw => state.lib.games.find(g => g.raw === raw)?.name ?? (raw || 'Untagged');
// What a clip is called in the app: its title, a custom file name, or when it was recorded.
const clipName = c => c.title || (c.renamed ? c.stem : whenLabel(c.key));
const gameOf = raw => state.lib.games.find(g => g.raw === raw);

function clipsInView() {
  let list = state.session
    ? state.lib.clips.filter(c => c.session === state.session)
    : state.lib.clips.filter(c => state.game === null || c.gameRaw === state.game);
  const q = state.query.trim().toLowerCase();
  if (q) list = list.filter(c => `${c.title ?? ''} ${c.stem} ${c.game} ${whenLabel(c.key)}`.toLowerCase().includes(q));
  const by = {
    Date: (a, b) => a.key.localeCompare(b.key),
    Game: (a, b) => a.game.localeCompare(b.game) || a.key.localeCompare(b.key),
    Length: (a, b) => (a.duration ?? 0) - (b.duration ?? 0) || a.key.localeCompare(b.key),
    Size: (a, b) => a.size - b.size,
  }[state.sort];
  list.sort(by);
  if (state.desc) list.reverse();
  return list;
}

// ---------------------------------------------------------------- rendering
function render() {
  const inClips = state.view === 'clips';
  $('#games-view').hidden = inClips;
  $('#clips-view').hidden = !inClips;
  $('#back').hidden = !inClips;
  $('#sortbox').hidden = !inClips;
  $('#search').placeholder = inClips ? 'Search clips' : 'Search games';
  if (inClips) {
    const first = state.session && state.lib.clips.find(c => c.session === state.session);
    const name = first ? first.game : state.game === null ? 'All clips' : gameName(state.game);
    $('#title').textContent = name;
    renderClips();
  } else {
    $('#title').textContent = 'Clips';
    $('#subtitle').textContent = state.lib.games.length ? `${state.lib.games.length} game${state.lib.games.length === 1 ? '' : 's'}` : '';
    renderGames();
  }
  renderStatus();
}

function posterStyle(g) {
  return g?.poster ? `background-image:url('${fileUrl(g.poster)}')` : `background:${tint(g?.name ?? '')}`;
}

function renderGames() {
  const q = state.query.trim().toLowerCase();
  const games = state.lib.games.filter(g => !q || g.name.toLowerCase().includes(q));
  const total = state.lib.clips.length;
  const mosaic = state.lib.games.filter(g => g.poster).slice(0, 4)
    .map(g => `<div style="background-image:url('${fileUrl(g.poster)}')"></div>`).join('');
  let html = '';
  if (!q) {
    html += `<button class="tile" data-game="*">
      <div class="poster all"><div class="mosaic">${mosaic}</div><span class="count">${total}</span><div class="label">All clips</div></div>
      <div class="name">All clips</div><div class="meta">${fmtSize(state.lib.clips.reduce((s, c) => s + c.size, 0))} total</div>
    </button>`;
  }
  for (const g of games) {
    html += `<button class="tile" data-game="${esc(g.raw)}">
      <div class="poster" style="${posterStyle(g)}">${g.poster ? '' : `<div class="initials">${esc(initials(g.name))}</div>`}<span class="count">${g.count}</span></div>
      <div class="name" title="${esc(g.name)}">${esc(g.name)}</div><div class="meta">${g.count} clip${g.count === 1 ? '' : 's'} · ${ago(g.latest)}</div>
    </button>`;
  }
  $('#games').innerHTML = html || '<div class="empty">No games match.</div>';
}

function renderClips() {
  const list = clipsInView();
  state.visible = list;
  const size = list.reduce((s, c) => s + c.size, 0);
  $('#subtitle').textContent = `${state.session ? 'Last session · ' : ''}${list.length} clip${list.length === 1 ? '' : 's'} · ${fmtSize(size)}`;
  document.querySelectorAll('#sortbox .seg button').forEach(b => b.classList.toggle('on', b.dataset.sort === state.sort));
  $('#dir').classList.toggle('asc', !state.desc);
  $('#dir').title = { Date: ['Oldest first', 'Newest first'], Game: ['A to Z', 'Z to A'], Length: ['Shortest first', 'Longest first'], Size: ['Smallest first', 'Largest first'] }[state.sort][+state.desc];
  const showGame = state.game === null && !state.session;
  $('#clips').innerHTML = list.map(c => {
    const thumb = c.thumb ? `style="background-image:url('${fileUrl(c.thumb)}')"` : '';
    const named = c.title || c.renamed;
    const parts = [named ? whenLabel(c.key) : null, showGame ? esc(c.game) : null, resLabel(c.width, c.height) + (c.fps ? ` ${c.fps}` : ''), c.av1 ? 'AV1' : null].filter(Boolean);
    return `<button class="clip${state.selected === c.stem ? ' sel' : ''}" data-stem="${esc(c.stem)}">
      <div class="thumb${c.thumb ? '' : ' loading'}" ${thumb}>
        ${c.croppedFrom ? `<span class="badge">${ICON.scissors}Trimmed</span>` : ''}
        <span class="fav${c.favorite ? ' on' : ''}" title="${c.favorite ? 'Unfavorite' : 'Favorite'}">${c.favorite ? ICON.starOn : ICON.star}</span>
        <span class="playglyph">${ICON.play}</span><span class="dur">${fmtLen(c.duration)}</span>
      </div>
      <div class="info">
        <div class="line1"><span class="when" title="${esc(c.file)}">${esc(clipName(c))}</span><span class="size">${fmtSize(c.size)}</span></div>
        <div class="line2">${parts.join('<span class="dot">·</span>')}</div>
      </div>
    </button>`;
  }).join('');
  $('#clips-empty').hidden = list.length > 0;
  thumbs.observe();
}

function renderStatus() {
  const r = state.lib.recorder || {};
  const total = state.lib.clips.reduce((s, c) => s + c.size, 0);
  $('#statusbar').innerHTML = `
    <span class="rec${r.running ? '' : ' off'}"><i></i>${r.running ? 'Replay buffer on' : 'Afterlight isn’t running'}</span>
    <span><kbd>${esc(r.hotkey || 'F7')}</kbd> saves the last ${r.clipSeconds || 30} s</span>
    <span class="grow"></span>
    <span>${state.lib.clips.length} clips · ${fmtSize(total)}</span>
    <button class="btn ghost" id="open-folder" style="height:26px;padding:0 8px;font-size:12.5px">${ICON.folder}Open folder</button>`;
}

// ---------------------------------------------------------------- navigation
function openGame(raw) {
  state.session = null;
  state.game = raw;
  state.view = 'clips';
  state.query = '';
  $('#search').value = '';
  state.selected = null;
  render();
  $('#main').scrollTop = 0;
}
// Opened after a game closed: just the clips saved while it ran, newest first.
async function openSession(id) {
  showPage('clips');
  await loadLibrary();
  if (!state.lib.clips.some(c => c.session === id)) return;
  openGame(null);
  state.session = id;
  state.sort = 'Date';
  state.desc = true;
  render();
}
function goHome() {
  state.session = null;
  state.view = 'games';
  state.query = '';
  $('#search').value = '';
  render();
}

$('#games').addEventListener('click', e => {
  const t = e.target.closest('.tile');
  if (t) openGame(t.dataset.game === '*' ? null : t.dataset.game);
});
$('#back').addEventListener('click', goHome);
$('#search').addEventListener('input', e => { state.query = e.target.value; render(); });
document.querySelectorAll('#sortbox .seg button').forEach(b => b.addEventListener('click', () => {
  if (state.sort === b.dataset.sort) state.desc = !state.desc;
  else { state.sort = b.dataset.sort; state.desc = b.dataset.sort !== 'Game'; }
  invoke('set_sort', { sort: state.sort, desc: state.desc }).catch(() => {});
  renderClips();
}));
$('#dir').addEventListener('click', () => {
  state.desc = !state.desc;
  invoke('set_sort', { sort: state.sort, desc: state.desc }).catch(() => {});
  renderClips();
});
$('#statusbar').addEventListener('click', e => {
  if (e.target.closest('#open-folder')) invoke('open_clips_folder').catch(err => toast(String(err), true));
});

const clipBy = stem => state.lib.clips.find(c => c.stem === stem);
function select(stem) {
  state.selected = stem;
  document.querySelectorAll('.clip').forEach(el => el.classList.toggle('sel', el.dataset.stem === stem));
}
$('#clips').addEventListener('click', e => {
  const el = e.target.closest('.clip');
  if (!el) return;
  select(el.dataset.stem);
  if (e.target.closest('.fav')) return toggleFavorite(el.dataset.stem);
  openPlayer(el.dataset.stem);
});
$('#clips').addEventListener('focusin', e => {
  const el = e.target.closest('.clip');
  if (el) select(el.dataset.stem);
});

// ---------------------------------------------------------------- context menus
const menu = $('#menu');
function showMenu(x, y, head, items) {
  menu.innerHTML = (head ? `<div class="menu-head">${esc(head)}</div>` : '') + items.map((it, i) => it === '-' ? '<hr>' :
    `<button role="menuitem" data-i="${i}" class="${it.danger ? 'danger' : ''}">${it.icon || ''}<span>${esc(it.label)}</span>${it.key ? `<span class="key">${it.key}</span>` : ''}</button>`).join('');
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  menu.style.left = Math.min(x, innerWidth - r.width - 8) + 'px';
  menu.style.top = Math.min(y, innerHeight - r.height - 8) + 'px';
  menu.onclick = e => {
    const b = e.target.closest('button[data-i]');
    if (!b) return;
    hideMenu();
    items[+b.dataset.i].run();
  };
  menu.querySelector('button')?.focus({ preventScroll: true });
}
function hideMenu() { menu.hidden = true; }
document.addEventListener('mousedown', e => { if (!menu.hidden && !menu.contains(e.target)) hideMenu(); });
window.addEventListener('blur', hideMenu);
window.addEventListener('resize', hideMenu);
$('#main').addEventListener('scroll', hideMenu);

// Favorites are never deleted by the storage limit.
async function toggleFavorite(stem) {
  const c = clipBy(stem);
  if (!c) return;
  c.favorite = !c.favorite;
  renderClips();
  syncPlayerFav();
  try {
    await invoke('set_favorite', { path: c.path, on: c.favorite });
  } catch (e) {
    c.favorite = !c.favorite;
    renderClips();
    syncPlayerFav();
    toast(String(e), true);
  }
}

function clipMenuItems(c) {
  return [
    { label: 'Play', icon: ICON.play, key: 'Enter', run: () => openPlayer(c.stem) },
    { label: c.favorite ? 'Unfavorite' : 'Favorite', icon: c.favorite ? ICON.starOn : ICON.star, key: 'F', run: () => toggleFavorite(c.stem) },
    { label: 'Trim…', icon: ICON.scissors, key: 'T', run: () => openCrop(c.stem) },
    { label: 'Fit to size…', icon: ICON.fit, key: 'S', run: () => openFit(c.stem) },
    { label: 'Title…', icon: ICON.rename, key: 'F2', run: () => titleClip(c.stem) },
    { label: 'Rename file…', icon: ICON.rename, run: () => renameClip(c.stem) },
    '-',
    { label: 'Copy file', icon: ICON.copy, key: 'Ctrl+C', run: () => run(invoke('copy_file', { path: c.path }), 'Copied') },
    { label: 'Copy path', icon: ICON.link, run: () => run(invoke('copy_text', { text: c.path }), 'Path copied') },
    { label: 'Show in folder', icon: ICON.folder, run: () => invoke('show_in_folder', { path: c.path }) },
    { label: 'Open in default player', icon: ICON.ext, run: () => invoke('open_external', { path: c.path }) },
    '-',
    { label: 'Delete', icon: ICON.trash, key: 'Del', danger: true, run: () => deleteClip(c.stem) },
  ];
}

document.addEventListener('contextmenu', e => {
  e.preventDefault(); // no browser menu anywhere
  if (!$('#player').hidden || !$('#crop').hidden || !$('#fit').hidden) return;
  const clip = e.target.closest('.clip');
  if (clip) {
    const c = clipBy(clip.dataset.stem);
    select(c.stem);
    showMenu(e.clientX, e.clientY, null, clipMenuItems(c));
    return;
  }
  const tile = e.target.closest('.tile[data-game]:not([data-game="*"])');
  if (tile) {
    const raw = tile.dataset.game;
    const g = gameOf(raw);
    showMenu(e.clientX, e.clientY, g.name, [
      { label: 'Rename game…', icon: ICON.rename, run: () => renameGame(raw) },
      { label: 'Choose poster…', icon: ICON.image, run: () => run(invoke('pick_poster', { game: raw })).then(p => p && loadLibrary()) },
      { label: 'Find poster online', icon: ICON.download, run: () => findPoster(raw) },
      ...(g.posterIsUser ? [{ label: 'Reset poster', icon: ICON.reset, run: () => run(invoke('clear_poster', { game: raw })).then(loadLibrary) }] : []),
    ]);
  }
});

async function findPoster(raw) {
  try {
    const p = await invoke('fetch_poster', { game: raw, force: true });
    if (p) { toast('Poster downloaded'); loadLibrary(); }
    else toast(`No poster found for ${gameName(raw)}`, true);
  } catch (e) {
    toast(String(e), true);
  }
}

// ---------------------------------------------------------------- dialogs
const dialogs = ['player', 'crop', 'fit', 'rename', 'confirm'];
function openDialog(id) { hideMenu(); $('#' + id).hidden = false; }
function closeDialog(id) {
  $('#' + id).hidden = true;
  if (id === 'player') player.stop();
  if (id === 'crop') crop.stop();
  if (id === 'fit') fit.closed();
  if (id === 'confirm' && confirmCancel) { const f = confirmCancel; confirmCancel = null; f(); }
}
const topDialog = () => [...dialogs].reverse().find(id => !$('#' + id).hidden);
for (const id of dialogs) {
  const o = $('#' + id);
  o.addEventListener('mousedown', e => { if (e.target === o) closeDialog(id); });
  o.querySelectorAll('[data-close]').forEach(b => b.addEventListener('click', () => closeDialog(id)));
}

// rename (clip or game)
let renameDone = null;
function askName(title, label, value, suffix, onOk) {
  $('#rename-title').textContent = title;
  $('#rename-label').textContent = label;
  $('#rename-suffix').textContent = suffix;
  $('#rename-suffix').hidden = !suffix;
  $('#rename-error').textContent = '';
  const input = $('#rename-input');
  input.value = value;
  renameDone = onOk;
  openDialog('rename');
  input.focus();
  input.select();
}
$('#rename-form').addEventListener('submit', async e => {
  e.preventDefault();
  const v = $('#rename-input').value.trim();
  try {
    await renameDone(v);
    closeDialog('rename');
  } catch (err) {
    $('#rename-error').textContent = String(err?.message ?? err);
  }
});
function renameClip(stem) {
  const c = clipBy(stem);
  askName('Rename clip', 'File name', c.stem, '.mp4', async name => {
    if (!name) throw new Error('Enter a name');
    if (/[<>:"/\\|?*\x00-\x1f]/.test(name)) throw new Error('Can’t contain < > : " / \\ | ? *');
    if (name === c.stem) return;
    const r = await invoke('rename_clip', { path: c.path, name });
    if (state.selected === stem) state.selected = r.stem;
    toast('Renamed');
    await loadLibrary();
  });
}
function titleClip(stem) {
  const c = clipBy(stem);
  askName('Clip title', 'Title', c.title ?? '', '', async title => {
    if (title === (c.title ?? '')) return;
    await invoke('set_clip_title', { path: c.path, title });
    toast(title ? 'Title saved' : 'Title removed');
    await loadLibrary();
  });
}
function renameGame(raw) {
  askName('Rename game', 'Name', gameName(raw), '', async name => {
    await invoke('rename_game', { raw, name });
    await loadLibrary();
  });
}

// delete
let confirmOk = null;
let confirmCancel = null; // run when the confirm dialog closes without OK
function deleteClip(stem) {
  const c = clipBy(stem);
  $('#confirm-title').textContent = 'Delete this clip?';
  $('#confirm-ok').textContent = 'Move to Recycle Bin';
  confirmCancel = null;
  $('#confirm-text').textContent = `${clipName(c)} (${fmtSize(c.size)})`;
  confirmOk = async () => {
    const idx = state.visible.findIndex(x => x.stem === stem);
    await run(invoke('delete_clip', { path: c.path }), 'Moved to the Recycle Bin');
    if (!$('#player').hidden && player.stem === stem) {
      const next = state.visible[idx + 1] || state.visible[idx - 1];
      next && next.stem !== stem ? player.load(next.stem) : closeDialog('player');
    }
    await loadLibrary();
  };
  openDialog('confirm');
  $('#confirm-ok').focus();
}
$('#confirm-ok').addEventListener('click', async () => {
  confirmCancel = null;
  closeDialog('confirm');
  try { await confirmOk?.(); } catch { /* toast shown */ }
});

// ---------------------------------------------------------------- player
const player = {
  v: $('#player-video'),
  stem: null,
  load(stem, at = 0, autoplay = true) {
    const c = clipBy(stem);
    if (!c) return;
    this.stem = stem;
    select(stem);
    $('#player-title').textContent = clipName(c);
    syncPlayerFav();
    syncPlayerAudio();
    $('#player-sub').textContent = [c.game, resLabel(c.width, c.height) + (c.fps ? ` ${c.fps} fps` : ''), fmtLen(c.duration), fmtSize(c.size)].filter(Boolean).join(' · ');
    this.v.src = fileUrl(c.path);
    if (at) this.v.addEventListener('loadedmetadata', () => { this.v.currentTime = at; }, { once: true });
    if (autoplay) this.v.play().catch(() => {});
    const i = state.visible.findIndex(x => x.stem === stem);
    $('#player-prev').disabled = i <= 0;
    $('#player-next').disabled = i < 0 || i >= state.visible.length - 1;
  },
  step(d) {
    const i = state.visible.findIndex(x => x.stem === this.stem);
    const n = state.visible[i + d];
    if (n) this.load(n.stem);
  },
  stop() { this.v.pause(); this.v.removeAttribute('src'); this.v.load(); },
};
function syncPlayerFav() {
  const c = clipBy(player.stem), b = $('#player-fav');
  if (!c || !b) return;
  b.classList.toggle('on', !!c.favorite);
  b.innerHTML = c.favorite ? ICON.starOn : ICON.star;
  b.title = c.favorite ? 'Unfavorite (F)' : 'Favorite (F)';
}
$('#player-fav').addEventListener('click', () => toggleFavorite(player.stem));
// Mic / Voice chat: rebuilds the clip's main audio track from its separate tracks.
function syncPlayerAudio() {
  const c = clipBy(player.stem);
  for (const k of ['mic', 'voice']) {
    const b = $(`#player [data-act="${k}"]`);
    b.hidden = !c?.audio;
    if (!c?.audio) continue;
    b.setAttribute('aria-pressed', String(!!c.audio[k]));
    b.classList.toggle('busy', !!player.busy);
  }
}
async function toggleClipAudio(which) {
  const c = clipBy(player.stem);
  if (!c?.audio || player.busy) return;
  const next = { ...c.audio, [which]: !c.audio[which] };
  const at = pv.currentTime, playing = !pv.paused;
  player.busy = true;
  syncPlayerAudio();
  player.stop(); // let go of the file so it can be replaced
  try {
    await invoke('set_clip_audio', { path: c.path, mic: next.mic, voice: next.voice });
    const name = which === 'mic' ? 'Mic' : 'Voice chat';
    toast(next[which] ? `${name} back in` : `${name} removed`);
    await loadLibrary();
  } catch (e) {
    toast(`Couldn't change the sound: ${e}`, true);
  }
  player.busy = false;
  if (!$('#player').hidden && player.stem === c.stem) player.load(c.stem, at, playing);
  else syncPlayerAudio();
}
function openPlayer(stem) {
  openDialog('player');
  player.load(stem);
}
const pv = player.v;
const syncPlay = () => $('#player .dialog').classList.toggle('playing', !pv.paused);
pv.addEventListener('play', syncPlay);
pv.addEventListener('pause', syncPlay);
trackViewing('player', pv, () => clipBy(player.stem)?.path || null);
pv.addEventListener('timeupdate', drawScrub);
pv.addEventListener('loadedmetadata', drawScrub);
pv.addEventListener('click', () => (pv.paused ? pv.play() : pv.pause()));
$('#pp').addEventListener('click', () => (pv.paused ? pv.play() : pv.pause()));
$('#player-prev').addEventListener('click', () => player.step(-1));
$('#player-next').addEventListener('click', () => player.step(1));
function drawScrub() {
  const d = pv.duration || clipBy(player.stem)?.duration || 0;
  const p = d ? (pv.currentTime / d) * 100 : 0;
  $('#scrub-fill').style.width = p + '%';
  $('#scrub-knob').style.left = p + '%';
  $('#t-cur').textContent = fmtLen(Math.floor(pv.currentTime || 0));
  $('#t-dur').textContent = fmtLen(d);
}
dragOn($('#scrub'), frac => { if (pv.duration) { pv.currentTime = frac * pv.duration; drawScrub(); } });
const vol = $('#volume');
function syncVol() {
  vol.style.setProperty('--p', (pv.muted ? 0 : pv.volume) * 100 + '%');
  $('#mute').classList.toggle('muted', pv.muted || pv.volume === 0);
}
vol.addEventListener('input', () => { pv.volume = +vol.value; pv.muted = false; syncVol(); savePrefs(); });
$('#mute').addEventListener('click', () => { pv.muted = !pv.muted; syncVol(); savePrefs(); });
function savePrefs() { try { localStorage.setItem('player', JSON.stringify({ volume: pv.volume, muted: pv.muted })); } catch { } }
try { const p = JSON.parse(localStorage.getItem('player') || '{}'); if (p.volume != null) { pv.volume = p.volume; vol.value = p.volume; pv.muted = !!p.muted; } } catch { }
syncVol();
$('#player .dialog-actions').addEventListener('click', e => {
  const b = e.target.closest('[data-act]');
  if (!b) return;
  const c = clipBy(player.stem);
  if (!c) return;
  ({
    crop: () => { const t = pv.currentTime; closeDialog('player'); openCrop(c.stem, t); },
    fit: () => { pv.pause(); openFit(c.stem); },
    mic: () => toggleClipAudio('mic'),
    voice: () => toggleClipAudio('voice'),
    copy: () => run(invoke('copy_file', { path: c.path }), 'Copied'),
    folder: () => invoke('show_in_folder', { path: c.path }),
    delete: () => deleteClip(c.stem),
  })[b.dataset.act]();
});

// Calls fn(fraction 0..1) while the pointer is held on el.
function dragOn(el, fn, onEnd) {
  el.addEventListener('pointerdown', e => {
    if (e.button !== 0) return;
    el.setPointerCapture(e.pointerId);
    const r = el.getBoundingClientRect();
    const at = ev => fn(Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width)), ev);
    at(e);
    const move = ev => at(ev);
    const up = () => { el.removeEventListener('pointermove', move); el.removeEventListener('pointerup', up); onEnd?.(); };
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', up);
  });
}

// ---------------------------------------------------------------- crop
const crop = {
  v: $('#crop-video'),
  stem: null, dur: 0, start: 0, end: 0, keys: [], playing: false, raf: 0,
  async load(stem, at) {
    const c = clipBy(stem);
    this.stem = stem;
    this.dur = c.duration || 0;
    this.start = 0;
    this.end = this.dur;
    this.keys = [];
    $('#crop-sub').textContent = `${clipName(c)} · ${c.game} · ${fmtLen(c.duration)}`;
    $('#strip').innerHTML = '';
    $('#keys').innerHTML = '';
    this.v.src = fileUrl(c.path);
    this.v.addEventListener('loadedmetadata', () => {
      this.dur = this.v.duration || this.dur;
      if (this.end === 0 || this.end > this.dur) this.end = this.dur;
      if (at) this.v.currentTime = at;
      this.draw();
      filmstrip(c, this.dur);
    }, { once: true });
    this.draw();
    if (!TAURI) filmstrip(c, this.dur);
    try {
      this.keys = await invoke('keyframes', { path: c.path });
      $('#keys').innerHTML = this.keys.map(k => `<i style="left:${(k / (this.dur || 1)) * 100}%"></i>`).join('');
    } catch { this.keys = []; }
  },
  snap(t) {
    if (!this.keys.length) return t;
    let best = this.keys[0];
    for (const k of this.keys) if (Math.abs(k - t) < Math.abs(best - t)) best = k;
    return best;
  },
  draw() {
    const d = this.dur || 1, pct = x => (x / d) * 100 + '%';
    $('#h-start').style.left = pct(this.start);
    $('#h-end').style.left = pct(this.end);
    $('#range').style.left = pct(this.start);
    $('#range').style.width = ((this.end - this.start) / d) * 100 + '%';
    $('#dim-l').style.width = pct(this.start);
    $('#dim-r').style.width = ((d - this.end) / d) * 100 + '%';
    $('#playhead').style.left = pct((TAURI ? this.v.currentTime : this.mockT) || 0);
    $('#c-start').textContent = fmtTime(this.start);
    $('#c-end').textContent = fmtTime(this.end);
    $('#c-len').textContent = fmtTime(this.end - this.start);
    const same = this.end - this.start < 0.5 || (this.start < 0.05 && this.end > this.dur - 0.05);
    if (!this.saving) $('#crop-save').disabled = $('#crop-replace').disabled = same;
  },
  seek(t) {
    // fastSeek jumps to the nearest keyframe while dragging, which is what makes scrubbing feel instant.
    if (this.v.fastSeek && this.dragging) this.v.fastSeek(t); else this.v.currentTime = t;
  },
  play() {
    if (this.v.currentTime < this.start || this.v.currentTime >= this.end - 0.05) this.v.currentTime = this.start;
    this.v.play().catch(() => {});
  },
  tick() {
    if (!this.v.paused && this.v.currentTime >= this.end) { this.v.pause(); this.v.currentTime = this.end; }
    this.draw();
    this.raf = requestAnimationFrame(() => this.tick());
  },
  stop() { cancelAnimationFrame(this.raf); this.v.pause(); this.v.removeAttribute('src'); this.v.load(); },
};
function openCrop(stem, at) {
  openDialog('crop');
  crop.load(stem, at);
  cancelAnimationFrame(crop.raf);
  crop.tick();
}
const cv = crop.v;
const syncCropPlay = () => $('#crop-pp').classList.toggle('playing', !cv.paused);
cv.addEventListener('play', syncCropPlay);
cv.addEventListener('pause', syncCropPlay);
trackViewing('crop', cv, () => clipBy(crop.stem)?.path || null);
cv.addEventListener('click', () => (cv.paused ? crop.play() : cv.pause()));
$('#crop-pp').addEventListener('click', () => (cv.paused ? crop.play() : cv.pause()));
function handleDrag(el, which) {
  const tl = $('#timeline');
  el.addEventListener('pointerdown', e => {
    e.stopPropagation();
    el.setPointerCapture(e.pointerId);
    cv.pause();
    crop.dragging = true;
    const r = tl.getBoundingClientRect();
    const move = ev => {
      let t = Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width)) * crop.dur;
      if (which === 'start') { t = Math.min(crop.snap(t), crop.end - 0.5); crop.start = Math.max(0, t); crop.seek(crop.start); }
      else { crop.end = Math.max(t, crop.start + 0.5); crop.seek(crop.end); }
      crop.draw();
    };
    move(e);
    const up = () => { crop.dragging = false; crop.seek(which === 'start' ? crop.start : crop.end); el.removeEventListener('pointermove', move); el.removeEventListener('pointerup', up); };
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', up);
  });
  el.addEventListener('keydown', e => {
    const d = e.key === 'ArrowLeft' ? -1 : e.key === 'ArrowRight' ? 1 : 0;
    if (!d) return;
    e.preventDefault();
    if (which === 'start') {
      const ks = crop.keys.length ? crop.keys : [...Array(Math.ceil(crop.dur))].map((_, i) => i);
      const i = ks.findIndex(k => k >= crop.start - 0.01);
      const n = ks[Math.min(ks.length - 1, Math.max(0, i + d))];
      if (n < crop.end - 0.5) crop.start = n;
      crop.seek(crop.start);
    } else {
      crop.end = Math.min(crop.dur, Math.max(crop.start + 0.5, crop.end + d * (e.shiftKey ? 1 : 1 / 30)));
      crop.seek(crop.end);
    }
    crop.draw();
  });
}
handleDrag($('#h-start'), 'start');
handleDrag($('#h-end'), 'end');
// Click or drag on the strip scrubs the playhead.
$('#timeline').addEventListener('pointerdown', e => {
  if (e.target.closest('.handle')) return;
  const tl = $('#timeline');
  tl.setPointerCapture(e.pointerId);
  cv.pause();
  crop.dragging = true;
  const r = tl.getBoundingClientRect();
  const move = ev => { crop.seek(Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width)) * crop.dur); crop.draw(); };
  move(e);
  const up = () => { crop.dragging = false; tl.removeEventListener('pointermove', move); tl.removeEventListener('pointerup', up); };
  tl.addEventListener('pointermove', move);
  tl.addEventListener('pointerup', up);
});
async function saveTrim(replace) {
  const c = clipBy(crop.stem);
  const btn = $(replace ? '#crop-replace' : '#crop-save');
  const label = btn.textContent;
  crop.saving = true;
  $('#crop-save').disabled = $('#crop-replace').disabled = true;
  btn.textContent = 'Saving…';
  const { start, end } = crop;
  // Let go of the file so it can be replaced.
  if (replace) crop.stop();
  try {
    const r = await invoke('crop_clip', { path: c.path, start, end, replace });
    closeDialog('crop');
    toast(replace ? `Trimmed to ${fmtLen(r.duration)}` : `Saved a ${fmtLen(r.duration)} clip`);
    await loadLibrary();
    select(r.stem);
    document.querySelector(`.clip[data-stem="${CSS.escape(r.stem)}"]`)?.scrollIntoView({ block: 'nearest' });
  } catch (e) {
    toast(`Couldn't trim: ${e}`, true);
    if (replace && !$('#crop').hidden) { crop.load(c.stem, start); crop.start = start; crop.end = end; cancelAnimationFrame(crop.raf); crop.tick(); }
  } finally {
    btn.textContent = label;
    crop.saving = false;
    crop.draw();
  }
}
$('#crop-save').addEventListener('click', () => saveTrim(false));
$('#crop-fit').addEventListener('click', () => { cv.pause(); openFit(crop.stem, { start: crop.start, end: crop.end }); });
$('#crop-replace').addEventListener('click', () => saveTrim(true));
// I / O: set start / end at the playhead (start snaps to a keyframe).
function markAt(which) {
  const t = cv.currentTime || crop.mockT || 0;
  if (which === 'start') crop.start = Math.max(0, Math.min(crop.snap(t), crop.end - 0.5));
  else crop.end = Math.min(crop.dur, Math.max(t, crop.start + 0.5));
  crop.draw();
}

// ---------------------------------------------------------------- fit to size
// A re-encoded copy under a file size (src/fit.rs). The clip itself is untouched;
// copies are kept, so asking again is instant.
const fit = {
  stem: null, range: null, mb: 10, busy: false, result: null, seq: 0,
  get clip() { return clipBy(this.stem); },
  args() {
    const a = { path: this.clip.path, targetMb: this.mb };
    if (this.range) { a.start = this.range.start; a.end = this.range.end; }
    return a;
  },
  note(html, cls = '') { const n = $('#fit-note'); n.className = 'fit-note ' + cls; n.innerHTML = html; },
  pick(mb, fromInput = false) {
    if (this.busy || !(mb >= 1)) return;
    this.mb = mb;
    this.result = null;
    try { localStorage.setItem('fitMb', String(mb)); } catch { }
    let preset = false;
    for (const b of $('#fit-sizes').querySelectorAll('button')) {
      const on = +b.dataset.mb === mb && !fromInput;
      b.classList.toggle('on', on);
      b.setAttribute('aria-checked', on);
      preset ||= on;
    }
    $('.fit-custom').classList.toggle('on', !preset);
    if (preset) $('#fit-mb').value = '';
    else if (!fromInput) $('#fit-mb').value = String(mb);
    this.preview();
  },
  async preview() {
    const seq = ++this.seq;
    $('#fit-folder').hidden = true;
    $('#fit-go').textContent = 'Make copy';
    $('#fit-go').disabled = true;
    this.instant = false;
    this.note('');
    try {
      const p = await invoke('fit_preview', this.args());
      if (seq !== this.seq) return;
      if (p.error) { this.note(esc(p.error), 'err'); return; }
      $('#fit-go').disabled = false;
      this.instant = p.fits || p.ready;
      if (p.fits) { this.note(`Already under ${this.mb} MB`); $('#fit-go').textContent = 'Copy file'; }
      else if (p.ready) { this.note(`${p.width}×${p.height} · ${p.fps} fps · ready`); $('#fit-go').textContent = 'Copy file'; }
      else this.note(`${p.width}×${p.height} · ${p.fps} fps`);
    } catch (e) {
      if (seq === this.seq) this.note(esc(String(e)), 'err');
    }
  },
  // The bar only shows once an encode is really running, so a copy that's
  // already made (or a clip that already fits) doesn't flash it.
  setBusy(on) {
    this.busy = on;
    clearTimeout(this.barTimer);
    $('#fit-go').disabled = on;
    if (on) return; // the rest waits for showBusy()
    $('#fit .fit-dialog').classList.remove('busy');
    $('#fit-progress').hidden = true;
    $('#fit-cancel').textContent = this.result ? 'Done' : 'Cancel';
  },
  showBusy() {
    if (!this.busy) return;
    $('#fit .fit-dialog').classList.add('busy');
    $('#fit-cancel').textContent = 'Stop';
    $('#fit-progress').hidden = false;
  },
  async go() {
    if (this.busy) return;
    if (this.result) return this.copy();
    const c = this.clip;
    if (!c) return;
    this.seq++; // a preview still loading must not overwrite this
    this.setBusy(true);
    if (!this.instant) this.barTimer = setTimeout(() => { if (this.busy) this.progress(0, 1); }, 250);
    // Keeps the AV1 shrink from swapping the file while it's being read.
    if (TAURI) invoke('set_viewing', { slot: 'fit', path: c.path }).catch(() => {});
    try {
      const r = await invoke('fit_clip', this.args());
      this.result = r;
      const info = r.original ? `Already under ${this.mb} MB` : `${(r.bytes / 1e6).toFixed(1)} MB · ${r.width}×${r.height} · ${r.fps} fps`;
      try {
        await invoke('fit_copy_file', { path: r.path });
        this.note(`${ICON.check}<span>${esc(info)} · copied</span>`, 'done');
      } catch {
        this.note(`${ICON.check}<span>${esc(info)}</span>`, 'done');
      }
      $('#fit-go').textContent = 'Copy file';
      $('#fit-folder').hidden = false;
    } catch (e) {
      const msg = String(e);
      if (msg === 'Cancelled') this.preview();
      else this.note(esc(msg), 'err');
    } finally {
      if (TAURI) invoke('set_viewing', { slot: 'fit', path: null }).catch(() => {});
      this.setBusy(false);
      if (this.result) $('#fit-go').disabled = false;
    }
  },
  copy() { return run(invoke('fit_copy_file', { path: this.result.path }), 'Copied'); },
  progress(pct, pass) {
    this.showBusy();
    $('#fit-bar').style.width = Math.round(pct * 100) + '%';
    $('#fit-pct').textContent = Math.round(pct * 100) + '%';
    this.note(pass > 1 ? 'Adjusting size…' : 'Encoding…');
  },
  closed() { if (this.busy) invoke('fit_cancel').catch(() => {}); this.seq++; },
};
function openFit(stem, range = null) {
  const c = clipBy(stem);
  if (!c) return;
  fit.stem = stem;
  fit.range = range && (range.start > 0.05 || range.end < (c.duration || 0) - 0.05) ? range : null;
  fit.result = null;
  const name = clipName(c);
  $('#fit-sub').textContent = fit.range
    ? `${name} · ${fmtTime(fit.range.start)}–${fmtTime(fit.range.end)}`
    : `${name} · ${fmtLen(c.duration)} · ${fmtSize(c.size)}`;
  openDialog('fit');
  fit.setBusy(false);
  let mb = 10;
  try { mb = +localStorage.getItem('fitMb') || 10; } catch { }
  fit.pick(mb);
  $('#fit-sizes').querySelector('button.on')?.focus({ preventScroll: true });
}
$('#fit-sizes').addEventListener('click', e => { const b = e.target.closest('button[data-mb]'); if (b) fit.pick(+b.dataset.mb); });
$('#fit-mb').addEventListener('input', e => {
  const v = parseFloat(e.target.value.replace(',', '.'));
  if (v >= 1) fit.pick(Math.min(10000, Math.round(v * 10) / 10), true);
});
$('#fit-mb').addEventListener('focus', () => $('.fit-custom').classList.add('on'));
$('#fit-mb').addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); fit.go(); } });
$('#fit-go').addEventListener('click', () => fit.go());
$('#fit-folder').addEventListener('click', () => fit.result && invoke('fit_show', { path: fit.result.path }));
$('#fit-cancel').addEventListener('click', () => { if (fit.busy) invoke('fit_cancel').catch(() => {}); else closeDialog('fit'); });
if (TAURI) TAURI.event.listen('fit-progress', ev => { if (fit.busy) fit.progress(ev.payload.pct, ev.payload.pass); });
else window.addEventListener('mock-fit', ev => { if (fit.busy) fit.progress(ev.detail.pct, ev.detail.pass); });

// Frames along the crop timeline, decoded by a second hidden <video>.
async function filmstrip(c, dur) {
  const strip = $('#strip');
  const n = Math.max(6, Math.min(14, Math.round(strip.clientWidth / 90)));
  strip.innerHTML = '<div></div>'.repeat(n);
  if (!TAURI) { window.MockApi.filmstrip(c, strip); return; }
  const v = document.createElement('video');
  v.muted = true;
  v.preload = 'auto';
  v.crossOrigin = 'anonymous';
  v.src = fileUrl(c.path);
  const canvas = document.createElement('canvas');
  canvas.width = 160; canvas.height = 90;
  const g = canvas.getContext('2d');
  const stem = crop.stem;
  for (let i = 0; i < n; i++) {
    if (crop.stem !== stem || $('#crop').hidden) break;
    await seekTo(v, ((i + 0.5) / n) * dur);
    g.drawImage(v, 0, 0, 160, 90);
    strip.children[i].style.backgroundImage = `url(${canvas.toDataURL('image/jpeg', 0.7)})`;
  }
  v.removeAttribute('src');
  v.load();
}
function seekTo(v, t) {
  return new Promise(res => {
    const done = () => { v.removeEventListener('seeked', done); clearTimeout(to); res(); };
    const to = setTimeout(done, 3000);
    const go = () => { v.addEventListener('seeked', done); v.currentTime = typeof t === 'function' ? t() : t; };
    v.readyState >= 1 ? go() : v.addEventListener('loadedmetadata', go, { once: true });
  });
}

// ---------------------------------------------------------------- thumbnails
// Clips without a cached thumbnail get one made here (WebView2 decodes the
// H.264 on the GPU), then the Rust side saves it for next time.
const thumbs = {
  queue: [], busy: false, io: null,
  observe() {
    this.io?.disconnect();
    this.io = new IntersectionObserver(entries => {
      for (const en of entries) {
        if (!en.isIntersecting) continue;
        const c = clipBy(en.target.dataset.stem);
        if (c && !c.thumb && !this.queue.includes(c.stem)) this.queue.push(c.stem);
        this.io.unobserve(en.target);
      }
      this.pump();
    }, { root: $('#main'), rootMargin: '300px' });
    document.querySelectorAll('.clip').forEach(el => { if (!clipBy(el.dataset.stem)?.thumb) this.io.observe(el); });
  },
  async pump() {
    if (this.busy || !TAURI) return;
    this.busy = true;
    const v = document.createElement('video');
    v.muted = true;
    v.preload = 'auto';
    v.crossOrigin = 'anonymous';
    const canvas = document.createElement('canvas');
    canvas.width = 480; canvas.height = 270;
    const g = canvas.getContext('2d');
    while (this.queue.length) {
      const c = clipBy(this.queue.shift());
      if (!c || c.thumb) continue;
      try {
        v.src = fileUrl(c.path);
        // ~4 s before the end, where the highlight usually is (clips are saved right after it).
        await seekTo(v, () => {
          const d = c.duration || v.duration || 2;
          return Math.max(d / 2, d - 4);
        });
        if (!v.videoWidth) continue;
        g.drawImage(v, 0, 0, 480, 270);
        const data = canvas.toDataURL('image/jpeg', 0.82).split(',')[1];
        c.thumb = await invoke('save_thumb', { stem: c.stem, jpegBase64: data });
        const el = document.querySelector(`.clip[data-stem="${CSS.escape(c.stem)}"] .thumb`);
        if (el) { el.classList.remove('loading'); el.style.backgroundImage = `url('${fileUrl(c.thumb)}')`; }
      } catch { /* leave the placeholder */ }
    }
    v.removeAttribute('src');
    v.load();
    this.busy = false;
  },
};

// ---------------------------------------------------------------- settings
const LENGTHS = [5, 10, 15, 20, 30, 45, 60, 75, 90, 120];
let settings = null;
let saveTimer = 0;
const lenLabel = s => (s < 60 ? `${s} s` : s % 60 ? `${Math.floor(s / 60)} min ${s % 60} s` : `${s / 60} min`);

async function loadSettings() {
  try { settings = await invoke('get_settings'); } catch (e) { toast(String(e), true); return; }
  const s = settings;
  setRange('#s-sys', s.system_volume);
  setRange('#s-mic', s.mic_volume);
  setRange('#s-voice', s.voice_volume ?? 100);
  $('#s-mic-mix').checked = s.mic_in_mix !== false;
  $('#s-voice-mix').checked = s.voice_in_mix !== false;
  $('#s-denoise').checked = s.mic_denoise === true;
  $('#s-norm').checked = s.normalize;
  // Without a hardware AV1 encoder, shrinking runs on the CPU: its own switch, off by default.
  const hwAv1 = s.hw_av1 !== false;
  $('#s-shrink').checked = hwAv1 ? s.shrink_av1 !== false : s.shrink_av1_cpu === true;
  $('#s-shrink-hint').textContent = (hwAv1
    ? 'Often about half the size, with little visible loss'
    : 'Your GPU can’t encode AV1, so this runs on the CPU and is much slower')
    + (s.shrink_saved > 0 ? ` · ${fmtSize(s.shrink_saved)} saved` : '');
  $('#s-enc').textContent = s.encoders || '';
  $('#s-after').checked = s.clips_after_game !== false;
  $('#s-discord').checked = s.discord === true;
  $('#s-dcount').checked = s.discord_clip_count !== false;
  syncDiscordRow();
  renderExcl();
  setRange('#s-len', Math.max(0, LENGTHS.indexOf(nearest(LENGTHS, s.clip_seconds))));
  $('#s-hotkey').textContent = hotkeyLabel(s.hotkey);
  $('#s-auto').checked = s.autostart;
  $('#s-cursor').checked = s.capture_cursor !== false;
  $('#s-sgdb').value = s.steamgriddb_key || '';
  setLimitSelect(s.storage_limit_gb || 0);
  syncStorageHint();
  syncSettingsLabels();
  footNote(s.recorder_running ? '' : 'Afterlight isn’t running', !s.recorder_running);
}
const nearest = (arr, v) => arr.reduce((a, b) => (Math.abs(b - v) < Math.abs(a - v) ? b : a));
function setRange(sel, v) { const el = $(sel); el.value = v; paintRange(el); }
function paintRange(el) { el.style.setProperty('--p', ((el.value - el.min) / (el.max - el.min)) * 100 + '%'); }
function syncSettingsLabels() {
  const sys = +$('#s-sys').value, mic = +$('#s-mic').value, voice = +$('#s-voice').value, len = LENGTHS[+$('#s-len').value];
  $('#s-sys-v').textContent = sys + '%';
  $('#s-mic-v').textContent = mic + '%';
  $('#s-voice-v').textContent = voice + '%';
  $('#s-sys-v').classList.toggle('boost', sys > 100);
  $('#s-mic-v').classList.toggle('boost', mic > 100);
  $('#s-voice-v').classList.toggle('boost', voice > 100);
  $('#s-excl-row').classList.toggle('off', sys === 0);
  $('#s-len-v').textContent = lenLabel(len);
  const mb = settings?.buffer_mb_per_sec ? Math.round(len * settings.buffer_mb_per_sec) : null;
  $('#s-len-hint').textContent = mb ? `About ${mb >= 1000 ? (mb / 1024).toFixed(1) + ' GB' : mb + ' MB'} of RAM` : '';
}
for (const id of ['#s-sys', '#s-mic', '#s-voice', '#s-len']) {
  $(id).addEventListener('input', e => { paintRange(e.target); syncSettingsLabels(); queueSave(); });
}
$('#s-norm').addEventListener('change', queueSave);
for (const id of ['#s-mic-mix', '#s-voice-mix', '#s-denoise']) $(id).addEventListener('change', queueSave);
$('#s-shrink').addEventListener('change', queueSave);
$('#s-after').addEventListener('change', queueSave);
$('#s-cursor').addEventListener('change', queueSave);
$('#s-discord').addEventListener('change', () => { syncDiscordRow(); queueSave(); });
$('#s-dcount').addEventListener('change', queueSave);
// Apps: kept out of clips' system audio (apps.js; own list, not Share's).
const clipApps = AppPicker({
  list: $('#s-excl'), form: $('#s-excl-form'), input: $('#s-excl-name'), where: 'in clips',
  get: () => settings && (settings.exclude_apps || []),
  set: v => { settings.exclude_apps = v; saveSettings(); },
  apps: () => settings?.audio_apps,
});
const renderExcl = () => clipApps.render();
function syncDiscordRow() { $('#s-dcount-row').classList.toggle('off', !$('#s-discord').checked); }
$('#s-sgdb').addEventListener('input', queueSave);
$('#s-auto').addEventListener('change', async e => {
  try {
    await invoke('set_autostart', { on: e.target.checked });
    footNote(e.target.checked ? 'Starts with Windows' : 'Won’t start with Windows');
  } catch (err) {
    e.target.checked = !e.target.checked;
    toast(`Couldn't change start with Windows: ${err}`, true);
  }
});
// Storage limit: oldest clips go first, favorites never.
const LIMITS = [0, 10, 25, 50, 100, 250, 500, 1000];
const gbLabel = gb => (gb ? (gb >= 1000 && gb % 1000 === 0 ? `${gb / 1000} TB` : `${gb} GB`) : 'Off');
function setLimitSelect(gb) {
  const vals = LIMITS.includes(gb) ? LIMITS : [...LIMITS, gb].sort((a, b) => a - b);
  $('#s-limit').innerHTML = vals.map(v => `<option value="${v}">${gbLabel(v)}</option>`).join('');
  $('#s-limit').value = String(gb);
}
function syncStorageHint() {
  if (!settings) return;
  const fav = settings.favorites_used ? ` · ${fmtSize(settings.favorites_used)} favorites` : '';
  $('#s-limit-hint').textContent = `Using ${fmtSize(settings.storage_used || 0)}${fav}`;
}
// Same rule as the Rust side (storage.rs): oldest first, skip favorites and the newest clip.
function clipsOverLimit(gb) {
  if (!gb) return [];
  const limit = gb * 1024 ** 3;
  const all = [...state.lib.clips].sort((a, b) => a.key.localeCompare(b.key));
  let total = all.reduce((s, c) => s + c.size, 0);
  const out = [];
  for (let i = 0; i < all.length - 1 && total > limit; i++) {
    if (all[i].favorite) continue;
    total -= all[i].size;
    out.push(all[i]);
  }
  return out;
}
$('#s-limit').addEventListener('change', e => {
  const gb = +e.target.value, prev = settings?.storage_limit_gb || 0;
  const gone = clipsOverLimit(gb);
  if (!gone.length) return saveSettings();
  e.target.value = String(prev);
  $('#confirm-title').textContent = `Delete ${gone.length} old clip${gone.length === 1 ? '' : 's'}?`;
  $('#confirm-text').textContent = `Frees ${fmtSize(gone.reduce((s, c) => s + c.size, 0))}. Favorites are kept.`;
  $('#confirm-ok').textContent = 'Delete';
  confirmOk = async () => {
    $('#s-limit').value = String(gb);
    await saveSettings();
    setTimeout(async () => { await loadLibrary(); loadSettings(); }, 1500);
  };
  confirmCancel = null;
  openDialog('confirm');
  $('#confirm-ok').focus();
});
function queueSave() { clearTimeout(saveTimer); saveTimer = setTimeout(saveSettings, 250); }
async function saveSettings() {
  if (!settings) return;
  settings.system_volume = +$('#s-sys').value;
  settings.mic_volume = +$('#s-mic').value;
  settings.voice_volume = +$('#s-voice').value;
  settings.mic_in_mix = $('#s-mic-mix').checked;
  settings.voice_in_mix = $('#s-voice-mix').checked;
  settings.mic_denoise = $('#s-denoise').checked;
  settings.normalize = $('#s-norm').checked;
  if (settings.hw_av1 !== false) settings.shrink_av1 = $('#s-shrink').checked;
  else settings.shrink_av1_cpu = $('#s-shrink').checked;
  settings.clips_after_game = $('#s-after').checked;
  settings.capture_cursor = $('#s-cursor').checked;
  settings.discord = $('#s-discord').checked;
  settings.discord_clip_count = $('#s-dcount').checked;
  settings.clip_seconds = LENGTHS[+$('#s-len').value];
  settings.steamgriddb_key = $('#s-sgdb').value.trim();
  settings.storage_limit_gb = +$('#s-limit').value;
  try {
    const r = await invoke('save_settings', { settings });
    footNote(r.notified ? 'Saved' : 'Saved · Afterlight isn’t running', !r.notified);
    state.lib.recorder = { ...state.lib.recorder, hotkey: hotkeyLabel(settings.hotkey), clipSeconds: settings.clip_seconds };
    renderStatus();
  } catch (e) {
    footNote(`Couldn't save: ${e}`, true);
  }
}
let noteTimer = 0;
function footNote(text, warn = false) {
  const f = $('#settings-note');
  f.className = 'saved' + (text ? (warn ? ' warn' : ' ok') : '');
  f.textContent = text;
  clearTimeout(noteTimer);
  if (text && !warn) noteTimer = setTimeout(() => { f.textContent = ''; f.className = 'saved'; }, 2000);
}

// Hotkey picker: Windows virtual-key codes from KeyboardEvent.code.
const MOD = { alt: 1, ctrl: 2, shift: 4, win: 8 };
const VK_BY_CODE = {
  Backspace: 0x08, Tab: 0x09, Enter: 0x0d, Pause: 0x13, Space: 0x20, PageUp: 0x21, PageDown: 0x22, End: 0x23, Home: 0x24,
  ArrowLeft: 0x25, ArrowUp: 0x26, ArrowRight: 0x27, ArrowDown: 0x28, PrintScreen: 0x2c, Insert: 0x2d, Delete: 0x2e,
  ScrollLock: 0x91, Backquote: 0xc0, Minus: 0xbd, Equal: 0xbb, NumpadMultiply: 0x6a, NumpadAdd: 0x6b, NumpadSubtract: 0x6d,
  NumpadDecimal: 0x6e, NumpadDivide: 0x6f, BracketLeft: 0xdb, BracketRight: 0xdd, Backslash: 0xdc, Semicolon: 0xba,
  Quote: 0xde, Comma: 0xbc, Period: 0xbe, Slash: 0xbf,
};
function vkFromCode(code) {
  let m;
  if ((m = /^Key([A-Z])$/.exec(code))) return m[1].charCodeAt(0);
  if ((m = /^Digit(\d)$/.exec(code))) return 0x30 + +m[1];
  if ((m = /^F(\d+)$/.exec(code)) && +m[1] >= 1 && +m[1] <= 24) return 0x6f + +m[1];
  if ((m = /^Numpad(\d)$/.exec(code))) return 0x60 + +m[1];
  return VK_BY_CODE[code] ?? 0;
}
const VK_NAMES = { 0x08: 'Backspace', 0x09: 'Tab', 0x0d: 'Enter', 0x13: 'Pause', 0x20: 'Space', 0x21: 'Page Up', 0x22: 'Page Down', 0x23: 'End', 0x24: 'Home', 0x25: 'Left', 0x26: 'Up', 0x27: 'Right', 0x28: 'Down', 0x2c: 'Print Screen', 0x2d: 'Insert', 0x2e: 'Delete', 0x91: 'Scroll Lock', 0xc0: '`', 0xbd: '-', 0xbb: '=', 0x6a: 'Num *', 0x6b: 'Num +', 0x6d: 'Num -', 0x6e: 'Num .', 0x6f: 'Num /', 0xdb: '[', 0xdd: ']', 0xdc: '\\', 0xba: ';', 0xde: "'", 0xbc: ',', 0xbe: '.', 0xbf: '/' };
function vkName(vk) {
  if (vk >= 0x70 && vk <= 0x87) return 'F' + (vk - 0x6f);
  if ((vk >= 0x30 && vk <= 0x39) || (vk >= 0x41 && vk <= 0x5a)) return String.fromCharCode(vk);
  if (vk >= 0x60 && vk <= 0x69) return 'Num ' + (vk - 0x60);
  return VK_NAMES[vk] ?? `Key 0x${vk.toString(16).toUpperCase()}`;
}
function hotkeyLabel(hk) {
  if (!hk) return 'F7';
  let s = '';
  if (hk.mods & MOD.ctrl) s += 'Ctrl+';
  if (hk.mods & MOD.alt) s += 'Alt+';
  if (hk.mods & MOD.shift) s += 'Shift+';
  if (hk.mods & MOD.win) s += 'Win+';
  return s + vkName(hk.vk);
}
const hotkeyPicker = {
  on: false,
  start() { this.on = true; const b = $('#s-hotkey'); b.classList.add('listening'); b.textContent = 'Press a key…'; },
  cancel() { if (!this.on) return; this.on = false; const b = $('#s-hotkey'); b.classList.remove('listening'); b.textContent = hotkeyLabel(settings?.hotkey); },
  key(e) {
    e.preventDefault();
    e.stopPropagation();
    if (e.key === 'Escape') return this.cancel();
    if (['Control', 'Alt', 'Shift', 'Meta', 'OS'].includes(e.key)) {
      const mods = [e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.metaKey && 'Win'].filter(Boolean);
      $('#s-hotkey').textContent = mods.join('+') + '+…';
      return;
    }
    const vk = vkFromCode(e.code);
    if (!vk) return;
    const mods = (e.ctrlKey ? MOD.ctrl : 0) | (e.altKey ? MOD.alt : 0) | (e.shiftKey ? MOD.shift : 0) | (e.metaKey ? MOD.win : 0);
    settings.hotkey = { vk, mods };
    this.on = false;
    const b = $('#s-hotkey');
    b.classList.remove('listening');
    b.textContent = hotkeyLabel(settings.hotkey);
    saveSettings();
  },
};
$('#s-hotkey').addEventListener('click', () => (hotkeyPicker.on ? hotkeyPicker.cancel() : hotkeyPicker.start()));
$('#s-hotkey').addEventListener('blur', () => hotkeyPicker.cancel());

// ---------------------------------------------------------------- keyboard
document.addEventListener('keydown', e => {
  if (hotkeyPicker.on) return hotkeyPicker.key(e);
  // Keep browser-ish keys from reloading or zooming the window.
  if (e.key === 'F5' || (e.ctrlKey && ['r', 'R', 'p', 'P', 'f', 'F', 'u', 'U'].includes(e.key))) {
    e.preventDefault();
    if (e.ctrlKey && (e.key === 'f' || e.key === 'F') && topDialog() === undefined && page === 'clips') $('#search').focus();
    return;
  }
  // Ctrl+1/2/3: Clips, Share, Settings
  if (e.ctrlKey && ['1', '2', '3'].includes(e.key) && !topDialog()) { e.preventDefault(); showPage(PAGES[+e.key - 1]); return; }
  if (!menu.hidden && e.key === 'Escape') return hideMenu();
  const top = topDialog();
  if (top) {
    if (e.key === 'Escape') { e.preventDefault(); closeDialog(top); return; }
    const typing = e.target.matches('input[type=text], input[type=search], input[type=password], input[type=number]');
    if (top === 'player' && !typing) {
      if (e.key === ' ' || e.key === 'k') { e.preventDefault(); pv.paused ? pv.play() : pv.pause(); }
      else if (e.key === 'ArrowLeft') { e.preventDefault(); pv.currentTime = Math.max(0, pv.currentTime - 5); }
      else if (e.key === 'ArrowRight') { e.preventDefault(); pv.currentTime = Math.min(pv.duration || 0, pv.currentTime + 5); }
      else if (e.key === 'PageUp' || e.key === ',') player.step(-1);
      else if (e.key === 'PageDown' || e.key === '.') player.step(1);
      else if (e.key === 'F2') { e.preventDefault(); titleClip(player.stem); }
      else if (e.key === 't' && !e.ctrlKey) { e.preventDefault(); const t = pv.currentTime; closeDialog('player'); openCrop(player.stem, t); }
      else if ((e.key === 's' || e.key === 'S') && !e.ctrlKey && !e.altKey) { e.preventDefault(); pv.pause(); openFit(player.stem); }
      else if ((e.key === 'f' || e.key === 'F') && !e.ctrlKey && !e.altKey) toggleFavorite(player.stem);
      else if (e.key === 'Delete') deleteClip(player.stem);
    } else if (top === 'crop' && !typing && e.key === ' ' && !e.target.closest('.handle')) {
      e.preventDefault(); cv.paused ? crop.play() : cv.pause();
    } else if (top === 'crop' && !typing && !e.ctrlKey && !e.altKey && (e.key === 'i' || e.key === 'o')) {
      e.preventDefault(); markAt(e.key === 'i' ? 'start' : 'end');
    } else if (top === 'crop' && !typing && !e.ctrlKey && !e.altKey && (e.key === 's' || e.key === 'S')) {
      e.preventDefault(); cv.pause(); openFit(crop.stem, { start: crop.start, end: crop.end });
    }
    return;
  }
  if (e.target.matches('input, select')) {
    if (e.key === 'Escape' && e.target.id === 'search') { e.target.value = ''; state.query = ''; render(); e.target.blur(); }
    return;
  }
  if (page === 'clips' && state.view === 'clips') {
    const c = clipBy(state.selected);
    if (e.key === 'Backspace' || (e.altKey && e.key === 'ArrowLeft')) { e.preventDefault(); return goHome(); }
    if (!c) return;
    if (e.key === 'F2') { e.preventDefault(); titleClip(c.stem); }
    else if (e.key === 'Delete') deleteClip(c.stem);
    else if ((e.key === 'f' || e.key === 'F') && !e.ctrlKey && !e.altKey) toggleFavorite(c.stem);
    else if (e.key === 'Enter') { e.preventDefault(); openPlayer(c.stem); }
    else if ((e.key === 't' || e.key === 'T') && !e.ctrlKey && !e.altKey) { e.preventDefault(); openCrop(c.stem); }
    else if ((e.key === 's' || e.key === 'S') && !e.ctrlKey && !e.altKey) { e.preventDefault(); openFit(c.stem); }
    else if (e.ctrlKey && (e.key === 'c' || e.key === 'C')) run(invoke('copy_file', { path: c.path }), 'Copied');
  }
});

// Re-read the folder when the window comes back to the front (new clips saved meanwhile).
window.addEventListener('focus', () => { if (page === 'clips' && !topDialog()) loadLibrary(); });
setInterval(() => { if (page === 'clips' && document.visibilityState === 'visible' && !topDialog()) loadLibrary(); }, 8000);

// ---------------------------------------------------------------- start
// After share.js has loaded too.
window.addEventListener('DOMContentLoaded', async () => {
  const view = await invoke('initial_view').catch(() => 'clips');
  showPage(view);
  await loadLibrary();
  const session = await invoke('initial_session').catch(() => null);
  if (session) await openSession(session);
  if (TAURI) TAURI.event.listen('library-changed', () => { if (page === 'clips' && !topDialog()) loadLibrary(); });
  if (TAURI) TAURI.event.listen('show-view', ev => { for (const d of dialogs) if (!$('#' + d).hidden) closeDialog(d); showPage(ev.payload); });
  if (TAURI) TAURI.event.listen('show-session', ev => { for (const d of dialogs) if (!$('#' + d).hidden) closeDialog(d); openSession(ev.payload); });
  if (window.MockApi?.autostart) window.MockApi.autostart({ crop, fit, openFit, openGame, openPlayer, openCrop, showMenu, clipMenuItems, clipBy, select, state, render });
});
