// The Share page: go live, the link, viewers, picture/sound and advanced settings.
// The share itself runs in the tray process; these commands reach it over a
// pipe (src/ui/commands.rs, share_*). Uses $, esc, invoke, toast, run from app.js.
'use strict';

window.Share = (() => {
  const RES = { 0: 'Native', 1440: '1440p', 1080: '1080p', 900: '900p', 720: '720p', 540: '540p' };
  // Quality presets; anything else shows as Custom.
  const PRESETS = [
    { label: '720p', height: 720, fps: 60, kbps: 4500 },
    { label: '1080p', height: 1080, fps: 60, kbps: 8000 },
    { label: '1440p', height: 1440, fps: 60, kbps: 14000 },
  ];
  let st = null;        // last share_state
  let s = null;         // settings being edited
  let saveTimer = 0;
  let editing = false;
  let pageVisible = false;      // the Share page
  let settingsVisible = false;  // Settings > Share
  let pollTimer = 0;
  let custom = false;   // Custom picked by hand (keeps the details open)
  let thumbs = [];      // monitor previews (data URLs)
  let thumbTimer = 0;

  const mbps = k => (k / 1000).toFixed(k % 1000 ? 1 : 0);
  function uptime(sec) {
    const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), x = sec % 60;
    return h ? `${h}:${String(m).padStart(2, '0')}:${String(x).padStart(2, '0')}` : `${m}:${String(x).padStart(2, '0')}`;
  }
  // A sensible bitrate range for the picture (H.264, game content).
  function suggested(height, fps) {
    const h = height || 2160;
    const base = h >= 2160 ? 25 : h >= 1440 ? 14 : h >= 1080 ? 8 : h >= 900 ? 6 : h >= 720 ? 4.5 : 3;
    const f = fps >= 60 ? 1 : 0.65;
    return [Math.round(base * f * 0.75 * 2) / 2, Math.round(base * f * 1.25 * 2) / 2];
  }
  const paint = el => el.style.setProperty('--p', ((el.value - el.min) / (el.max - el.min)) * 100 + '%');
  const presets = () => PRESETS.filter(p => !st || st.resolutions.includes(p.height));
  const presetOf = () => presets().findIndex(p => p.height === s.height && p.fps === s.fps && p.kbps === s.bitrate_kbps);
  // "Display 1 (3840x2160), main" -> name and details.
  function monParts(label) {
    const m = /^(.*?) \((\d+)x(\d+)\)(, main)?$/.exec(label);
    return m ? { name: m[1], size: `${m[2]}×${m[3]}`, main: !!m[4] } : { name: label, size: '', main: false };
  }

  // ------------------------------------------------------------ monitors
  function renderMonitors() {
    const box = $('#sh-monitors');
    const sel = Math.min(s.monitor, Math.max(0, st.monitors.length - 1));
    box.innerHTML = st.monitors.map((label, i) => {
      const m = monParts(label), t = thumbs[i];
      return `<button class="mon${i === sel ? ' on' : ''}" role="radio" aria-checked="${i === sel}" data-i="${i}">
        <span class="mon-shot">${t ? `<img src="${t.url}" alt="">` : '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4.5" width="18" height="12" rx="2"/><path d="M9 20h6M12 16.5V20"/></svg>'}</span>
        <span class="mon-txt"><b>${esc(m.name)}</b><span>${[m.size, m.main ? 'Main' : ''].filter(Boolean).join(' · ')}</span></span>
      </button>`;
    }).join('');
  }
  // Only swap the pictures, so a click isn't lost to a re-render.
  function paintThumbs() {
    $('#sh-monitors').querySelectorAll('.mon').forEach((b, i) => {
      const t = thumbs[i], shot = b.querySelector('.mon-shot');
      if (!t) return;
      const img = shot.querySelector('img');
      if (img) img.src = t.url; else shot.innerHTML = `<img src="${t.url}" alt="">`;
    });
  }
  async function loadThumbs() {
    clearTimeout(thumbTimer);
    if (!pageVisible) return;
    try {
      thumbs = (await invoke('share_monitor_thumbs')) || [];
      paintThumbs();
    } catch (e) { /* previews are optional */ }
    if (pageVisible) thumbTimer = setTimeout(loadThumbs, 2000);
  }

  // ------------------------------------------------------------ render
  function fillForm() {
    $('#sh-height').innerHTML = st.resolutions.map(h => `<option value="${h}">${h === 0 ? 'Native' : RES[h] || h + 'p'}</option>`).join('');
    $('#sh-height').value = s.height;
    renderMonitors();
    $('#sh-preset').innerHTML = '<button data-i="auto">Auto</button>' + presets().map((p, i) => `<button data-i="${i}">${p.label}</button>`).join('') + '<button data-i="-1">Custom</button>';
    $('#sh-pct').value = [75, 80, 85, 90].includes(s.auto_pct) ? s.auto_pct : 80;
    for (const b of $('#sh-fps').children) b.classList.toggle('on', +b.dataset.v === s.fps);
    $('#sh-rate').value = s.bitrate_kbps;
    $('#sh-quality').value = s.quality >= 75 ? 100 : s.quality >= 25 ? 50 : 0;
    $('#sh-key').value = [0, 1, 2, 4].includes(s.keyframe_secs) ? s.keyframe_secs : 0;
    $('#sh-audio').checked = s.audio;
    $('#sh-akbps').value = s.audio_kbps;
    renderExcl();
    $('#sh-server').value = s.server;
    $('#sh-name').value = s.name;
    $('#sh-room').value = s.room;
    $('#sh-max').value = s.max_viewers;
    $('#sh-port').value = s.udp_port;
    $('#sh-preview').checked = s.link_preview;
    syncLabels();
  }

  function syncLabels() {
    $('#sh-akbps').disabled = !s.audio;
    $('#sh-excl-row').classList.toggle('off', !s.audio);

    const pi = presetOf();
    const isCustom = !s.auto && (custom || pi < 0);
    for (const b of $('#sh-preset').children) {
      const i = b.dataset.i;
      b.classList.toggle('on', s.auto ? i === 'auto' : isCustom ? i === '-1' : i !== 'auto' && +i === pi);
    }
    $('#sh-custom').hidden = !isCustom;
    const up = Math.ceil((s.bitrate_kbps / 1000) * Math.max(1, s.max_viewers) * 1.1);
    const hint = $('#sh-q-hint');
    if (s.auto) {
      const enc = st?.live && st.encoder;
      hint.textContent = enc && enc.height
        ? `Now ${enc.height}p · ${Math.round(enc.fps) >= 45 ? 60 : 30} fps · ${mbps(enc.kbps)} Mbps`
        : 'Up to 1440p60, adjusts to viewers';
      hint.title = 'Picks resolution, frame rate and bitrate from each viewer’s connection';
    } else {
      hint.textContent = `${RES[s.height] || s.height + 'p'} · ${s.fps} fps · ${mbps(s.bitrate_kbps)} Mbps`;
      hint.title = `About ${up} Mbps upload with ${s.max_viewers} viewers`;
    }

    const r = $('#sh-rate');
    paint(r);
    $('#sh-rate-v').textContent = `${mbps(s.bitrate_kbps)} Mbps`;
    const [lo, hi] = suggested(s.height, s.fps);
    $('#sh-rate-hint').textContent = `${lo}–${hi} suggested · ${up} Mbps up at ${s.max_viewers}`;
    renderLink();
  }

  // The link, readable: host/name/room, password hidden.
  function renderLink() {
    const server = (s?.server || '').replace(/\/+$/, '');
    const view = $('#sh-linkview');
    if (!server) { view.textContent = 'Set a server under Advanced'; return; }
    const host = server.replace(/^https?:\/\//, '');
    view.innerHTML = `${esc(host)}/<b>${esc(s.name || '')}</b>/<b>${esc(s.room || '')}</b><i>#••••</i>`;
  }

  // Apps that have played sound, each with a switch (apps.js): off = left out
  // of the stream (Share's own exclude_apps).
  const picker = AppPicker({
    list: $('#sh-excl'), form: $('#sh-excl-form'), input: $('#sh-excl-name'), where: 'on stream',
    get: () => s && (s.exclude_apps || []),
    set: v => { s.exclude_apps = v; save(true); },
    apps: () => st?.audio_apps,
  });
  const renderExcl = () => picker.render();

  function renderLive() {
    const live = st.live, status = st.status;
    let label = 'Offline', cls = '';
    if (live) {
      if (st.error || status?.state === 'error') { label = 'Error'; cls = 'err'; }
      else if (status?.state === 'live') { label = 'Live'; cls = 'live'; }
      else { label = 'Connecting'; cls = 'wait'; }
    }
    $('#sh-pill').textContent = label;
    $('#sh-pill').className = 'pill ' + cls;
    $('#sh-hero').classList.toggle('is-live', cls === 'live');
    $('#sh-hero').classList.toggle('is-wait', cls === 'wait');
    $('#rail-live').hidden = !live;
    $('#rail-live').className = 'live-dot ' + cls;

    const viewers = status?.viewers || [];
    const watching = viewers.filter(v => v.state === 'watching').length;
    const enc = st.encoder;
    if (live) {
      $('#sh-headline').textContent = uptime(st.uptime_secs);
      $('#sh-sub').textContent = [
        `${watching} watching`,
        enc ? `${enc.width}×${enc.height} · ${enc.fps.toFixed(0)} fps · ${mbps(enc.kbps)} Mbps` + (enc.dropped ? ` · ${enc.dropped} skipped` : '') : null,
      ].filter(Boolean).join(' · ');
    } else {
      $('#sh-headline').textContent = 'Not live';
      $('#sh-sub').textContent = 'Friends can open the link once you go live';
    }

    const go = $('#sh-go');
    go.textContent = live ? 'Stop' : 'Go live';
    go.classList.toggle('stop', live);
    go.disabled = false;
    $('#sh-copy').disabled = !st.link;

    const problems = [];
    if (st.error) problems.push(st.error);
    if (status?.message) problems.push(status.message);
    const banner = $('#sh-banner');
    banner.hidden = !problems.length;
    banner.textContent = problems.join(' ');
    banner.classList.toggle('info', !!(status?.state === 'connecting' && !st.error));

    $('#sh-viewers-card').hidden = !live;
    $('#sh-count').textContent = live ? `${watching} / ${s.max_viewers}` : '';
    $('#sh-viewers').innerHTML = viewers.length
      ? viewers.map(v => `<div class="viewer">
          <span class="vdot ${v.state === 'watching' ? 'on' : ''}"></span>
          <div class="vinfo"><b>${esc(v.name)}</b><span>${esc(v.state === 'watching'
            ? [`${mbps(v.kbps)} Mbps`, v.rtt_ms ? `${v.rtt_ms} ms` : null, v.loss_pct > 0.5 ? `${v.loss_pct.toFixed(1)}% loss` : null].filter(Boolean).join(' · ')
            : 'Connecting…')}</span></div>
          <button class="btn ghost small" data-kick="${esc(v.id)}">Remove</button>
        </div>`).join('')
      : `<div class="none">Nobody yet</div>`;

    $('#sh-net').textContent = status ? `UDP ${status.udp_port}` + (status.public_addr ? ` · ${status.public_addr}` : '') : '';
  }

  async function refresh() {
    try {
      st = await invoke('share_state');
    } catch (e) {
      return;
    }
    if (!s) {
      s = { ...st.settings };
      fillForm();
    } else if (!editing) {
      // Keep local edits; adopt changes made elsewhere (a new link from the tray).
      s = { ...st.settings };
      if (!document.activeElement?.closest('[data-share]')) fillForm();
      else syncLabels();
    }
    renderLive();
  }

  function poll() {
    clearTimeout(pollTimer);
    pollTimer = setTimeout(async () => {
      if (document.visibilityState === 'visible') await refresh();
      poll();
    }, pageVisible || settingsVisible ? 1000 : 4000);
  }

  // ------------------------------------------------------------ edits
  function save(now) {
    clearTimeout(saveTimer);
    editing = true;
    const go = async () => {
      try {
        await invoke('share_save', { settings: s });
      } catch (e) {
        toast(String(e), true);
      }
      editing = false;
      refresh();
    };
    if (now) go(); else saveTimer = setTimeout(go, 600);
  }

  function bind(id, key, parse, now) {
    const el = $(id);
    const ev = el.tagName === 'SELECT' || el.type === 'checkbox' ? 'change' : 'input';
    el.addEventListener(ev, () => {
      if (!s) return;
      s[key] = parse(el.type === 'checkbox' ? el.checked : el.value);
      syncLabels();
      save(now);
    });
  }
  bind('#sh-height', 'height', Number, true);
  bind('#sh-pct', 'auto_pct', Number, true);
  bind('#sh-rate', 'bitrate_kbps', Number, false);
  bind('#sh-quality', 'quality', Number, true);
  bind('#sh-key', 'keyframe_secs', Number, true);
  bind('#sh-audio', 'audio', Boolean, true);
  bind('#sh-akbps', 'audio_kbps', Number, true);
  bind('#sh-server', 'server', v => v.trim(), false);
  bind('#sh-name', 'name', v => v.trim(), false);
  bind('#sh-room', 'room', v => v.trim(), false);
  bind('#sh-max', 'max_viewers', v => Math.max(1, Math.min(20, Number(v) || 10)), false);
  bind('#sh-port', 'udp_port', v => Math.max(0, Math.min(65535, Number(v) || 0)), false);
  bind('#sh-preview', 'link_preview', Boolean, true);

  $('#sh-preset').addEventListener('click', e => {
    const b = e.target.closest('button');
    if (!b || !s) return;
    if (b.dataset.i === 'auto') {
      custom = false;
      s.auto = true;
      syncLabels();
      save(true);
      return;
    }
    const i = +b.dataset.i;
    s.auto = false;
    if (i < 0) { custom = true; syncLabels(); save(true); return; }
    const p = presets()[i];
    custom = false;
    Object.assign(s, { height: p.height, fps: p.fps, bitrate_kbps: p.kbps });
    $('#sh-height').value = s.height;
    $('#sh-rate').value = s.bitrate_kbps;
    for (const x of $('#sh-fps').children) x.classList.toggle('on', +x.dataset.v === s.fps);
    syncLabels();
    save(true);
  });

  $('#sh-monitors').addEventListener('click', e => {
    const b = e.target.closest('.mon');
    if (!b || !s) return;
    s.monitor = +b.dataset.i;
    $('#sh-monitors').querySelectorAll('.mon').forEach(x => {
      x.classList.toggle('on', x === b);
      x.setAttribute('aria-checked', String(x === b));
    });
    save(true);
  });

  $('#sh-more-settings').addEventListener('click', () => window.openSettings?.('share'));

  $('#sh-fps').addEventListener('click', e => {
    const b = e.target.closest('button');
    if (!b || !s) return;
    s.fps = +b.dataset.v;
    for (const x of $('#sh-fps').children) x.classList.toggle('on', x === b);
    syncLabels();
    save(true);
  });

  $('#sh-go').addEventListener('click', async () => {
    const btn = $('#sh-go');
    btn.disabled = true;
    try {
      if (st?.live) await invoke('share_stop');
      else {
        clearTimeout(saveTimer);
        await invoke('share_save', { settings: s });
        editing = false;
        btn.textContent = 'Starting…';
        await invoke('share_go_live');
      }
    } catch (e) {
      toast(String(e), true);
    }
    await refresh();
  });

  let copiedTimer = 0;
  $('#sh-copy').addEventListener('click', () => {
    if (!st?.link) return;
    run(invoke('copy_text', { text: st.link }), 'Link copied').then(() => {
      const b = $('#sh-copy');
      b.classList.add('copied');
      clearTimeout(copiedTimer);
      copiedTimer = setTimeout(() => b.classList.remove('copied'), 1500);
    }).catch(() => {});
  });

  $('#sh-edit').addEventListener('click', () => {
    const box = $('#sh-linkedit');
    box.hidden = !box.hidden;
    $('#sh-edit').textContent = box.hidden ? 'Edit link' : 'Done';
    $('#sh-edit').setAttribute('aria-expanded', String(!box.hidden));
    if (!box.hidden) $('#sh-name').focus();
  });

  $('#sh-newlink').addEventListener('click', async () => {
    if (!s) return;
    s.password = await invoke('share_new_password');
    save(true);
    toast(st?.live ? 'New password. Old link stops working.' : 'New password');
  });

  $('#sh-viewers').addEventListener('click', e => {
    const b = e.target.closest('[data-kick]');
    if (b) invoke('share_kick', { id: b.dataset.kick }).then(refresh).catch(err => toast(String(err), true));
  });

  refresh();
  poll();

  return {
    // page: the Share page is showing; settings: Settings > Share is.
    shown(page, settings = false) {
      const was = pageVisible || settingsVisible;
      pageVisible = page;
      settingsVisible = settings;
      if ((page || settings) && !was) refresh();
      poll();
      if (page) loadThumbs(); else clearTimeout(thumbTimer);
    },
  };
})();
