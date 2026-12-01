// The "Apps" picker used by Share (Sound card) and Settings (Audio card):
// every app that has played sound (Discord always listed), each with a switch,
// on = heard, off = left out; plus a box to type another exe. Each page keeps
// its own exclude_apps list. Uses esc from app.js.
'use strict';

window.AppPicker = (() => {
  const appName = a => a.replace(/\.exe$/i, '');
  const HUES = [210, 265, 330, 20, 45, 150, 185];
  const hue = a => HUES[[...a.toLowerCase()].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7) % HUES.length];

  // opts: list, form, input (elements); get() -> exclude list; set(list) saves it;
  // apps() -> apps that have played sound; where: aria text ("on stream").
  return function create(opts) {
    const added = [];   // typed in this session; stay listed after turning back on
    function render() {
      const ex = opts.get() || [];
      const out = new Set(ex.map(a => a.toLowerCase()));
      const seen = new Set();
      const apps = [...ex, ...added, ...(opts.apps() || []), 'Discord.exe']
        .filter(a => { const k = a.toLowerCase(); if (seen.has(k)) return false; seen.add(k); return true; })
        .sort((a, b) => a.localeCompare(b, undefined, { sensitivity: 'base' }));
      opts.list.innerHTML = apps.map(a => {
        const off = out.has(a.toLowerCase()), n = appName(a);
        return `<label class="app${off ? ' out' : ''}" title="${esc(a)}">
          <span class="app-ico" style="--h:${hue(a)}">${esc(n.charAt(0).toUpperCase())}</span>
          <span class="app-txt"><b>${esc(n)}</b><span>${off ? 'Left out' : 'Heard'}</span></span>
          <span class="switch sm"><input type="checkbox" data-app="${esc(a)}" ${off ? '' : 'checked'} aria-label="${esc(n)} ${opts.where}"><span></span></span>
        </label>`;
      }).join('');
    }
    function setOut(app, leaveOut) {
      const k = app.toLowerCase();
      const rest = (opts.get() || []).filter(a => a.toLowerCase() !== k);
      opts.set(leaveOut ? [...rest, app] : rest);
      render();
    }
    opts.list.addEventListener('change', e => {
      const box = e.target.closest('[data-app]');
      if (box && opts.get()) setOut(box.dataset.app, !box.checked);
    });
    opts.form.addEventListener('submit', e => {
      e.preventDefault();
      let v = opts.input.value.trim().replace(/^.*[\\/]/, '');
      if (!v || !opts.get()) return;
      if (!/\.exe$/i.test(v)) v += '.exe';
      opts.input.value = '';
      added.push(v);
      setOut(v, true);
    });
    return { render };
  };
})();
