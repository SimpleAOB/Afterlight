// The Share page: go live, the link, viewers, stream and connection settings.
// The share itself runs in the tray process; these commands reach it over a
// pipe (src/ui/commands.rs, share_*). Uses $, esc, invoke, toast from app.js.
'use strict';

window.Share = (() => {
  const RES = { 0: 'Native', 1440: '1440p', 1080: '1080p', 900: '900p', 720: '720p', 540: '540p' };
  let st = null;        // last share_state
  let s = null;         // settings being edited
  let saveTimer = 0;
  let editing = false;
  let visible = false;
  let pollTimer = 0;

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

  // ------------------------------------------------------------ render
  function fillForm() {
    $('#sh-height').innerHTML = st.resolutions.map(h => `<option value="${h}">${h === 0 ? 'Native' : RES[h] || h + 'p'}</option>`).join('');
    $('#sh-height').value = s.height;
    $('#sh-monitor').innerHTML = st.monitors.map((m, i) => `<option value="${i}">${esc(m)}</option>`).join('');
    $('#sh-monitor').value = Math.min(s.monitor, Math.max(0, st.monitors.length - 1));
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
    $('#sh-excl').classList.toggle('off', !s.audio);
    const r = $('#sh-rate');
    paint(r);
    $('#sh-rate-v').textContent = `${mbps(s.bitrate_kbps)} Mbps`;
    const [lo, hi] = suggested(s.height, s.fps);
    const up = Math.ceil((s.bitrate_kbps / 1000) * Math.max(1, s.max_viewers) * 1.1);
    $('#sh-rate-hint').textContent = `${lo}–${hi} suggested · ${up} Mbps up at ${s.max_viewers}`;
  }

  // Apps left out of the stream's audio: chips, plus a picker of apps that
  // have played sound (Discord always offered).
  const appName = a => a.replace(/\.exe$/i, '');
  function renderExcl() {
    const ex = s.exclude_apps || [];
    const taken = new Set(ex.map(a => a.toLowerCase()));
    const seen = new Set();
    const pick = [...(st.audio_apps || []), 'Discord.exe']
      .filter(a => { const k = a.toLowerCase(); if (taken.has(k) || seen.has(k)) return false; seen.add(k); return true; })
      .sort((a, b) => a.localeCompare(b, undefined, { sensitivity: 'base' }));
    $('#sh-excl').innerHTML =
      ex.map(a => `<span class="chip">${esc(appName(a))}<button data-rm="${esc(a)}" aria-label="Remove ${esc(appName(a))}">×</button></span>`).join('') +
      (pick.length || !ex.length ? `<select class="select short" id="sh-excl-add" aria-label="Add app">
        <option value="">${ex.length ? 'Add…' : 'None'}</option>
        ${pick.map(a => `<option value="${esc(a)}">${esc(appName(a))}</option>`).join('')}
      </select>` : '');
  }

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
    $('#sh-uptime').textContent = live ? uptime(st.uptime_secs) : '';
    $('#rail-live').hidden = !live;
    $('#rail-live').className = 'live-dot ' + cls;

    const go = $('#sh-go');
    go.textContent = live ? 'Stop' : 'Go live';
    go.classList.toggle('stop', live);
    go.disabled = false;

    $('#sh-link').value = st.link;
    $('#sh-copy').disabled = !st.link;

    const problems = [];
    if (st.error) problems.push(st.error);
    if (status?.message) problems.push(status.message);
    const banner = $('#sh-banner');
    banner.hidden = !problems.length;
    banner.textContent = problems.join(' ');
    banner.classList.toggle('info', !!(status?.state === 'connecting' && !st.error));

    const enc = st.encoder;
    $('#sh-enc').hidden = !enc;
    if (enc) $('#sh-enc').textContent = `Sending ${enc.width}×${enc.height} · ${enc.fps.toFixed(0)} fps · ${mbps(enc.kbps)} Mbps` + (enc.dropped ? ` · ${enc.dropped} skipped` : '');

    const viewers = status?.viewers || [];
    const watching = viewers.filter(v => v.state === 'watching').length;
    $('#sh-count').textContent = live ? `${watching} / ${s.max_viewers}` : '';
    $('#sh-viewers').innerHTML = viewers.length
      ? viewers.map(v => `<div class="viewer">
          <span class="vdot ${v.state === 'watching' ? 'on' : ''}"></span>
          <div class="vinfo"><b>${esc(v.name)}</b><span>${esc(v.state === 'watching'
            ? [`${mbps(v.kbps)} Mbps`, v.rtt_ms ? `${v.rtt_ms} ms` : null, v.loss_pct > 0.5 ? `${v.loss_pct.toFixed(1)}% loss` : null].filter(Boolean).join(' · ')
            : 'Connecting…')}</span></div>
          <button class="btn ghost small" data-kick="${esc(v.id)}">Remove</button>
        </div>`).join('')
      : `<div class="none">${live ? 'Nobody yet' : 'Not live'}</div>`;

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
      if (!$('#page-share').contains(document.activeElement)) fillForm();
    }
    renderLive();
  }

  function poll() {
    clearTimeout(pollTimer);
    pollTimer = setTimeout(async () => {
      if (document.visibilityState === 'visible') await refresh();
      poll();
    }, visible ? 1000 : 4000);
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
  bind('#sh-monitor', 'monitor', Number, true);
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

  $('#sh-fps').addEventListener('click', e => {
    const b = e.target.closest('button');
    if (!b || !s) return;
    s.fps = +b.dataset.v;
    for (const x of $('#sh-fps').children) x.classList.toggle('on', x === b);
    syncLabels();
    save(true);
  });

  $('#sh-excl').addEventListener('click', e => {
    const b = e.target.closest('[data-rm]');
    if (!b || !s) return;
    s.exclude_apps = (s.exclude_apps || []).filter(a => a !== b.dataset.rm);
    renderExcl();
    save(true);
  });
  $('#sh-excl').addEventListener('change', e => {
    if (e.target.id !== 'sh-excl-add' || !s || !e.target.value) return;
    s.exclude_apps = [...(s.exclude_apps || []), e.target.value];
    renderExcl();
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

  $('#sh-copy').addEventListener('click', () => {
    if (st?.link) run(invoke('copy_text', { text: st.link }), 'Link copied').catch(() => {});
  });

  $('#sh-newlink').addEventListener('click', async () => {
    if (!s) return;
    s.password = await invoke('share_new_password');
    save(true);
    toast(st?.live ? 'New link. Old one stops working.' : 'New link');
  });

  $('#sh-viewers').addEventListener('click', e => {
    const b = e.target.closest('[data-kick]');
    if (b) invoke('share_kick', { id: b.dataset.kick }).then(refresh).catch(err => toast(String(err), true));
  });

  refresh();
  poll();

  return {
    shown(on) {
      visible = on;
      if (on) refresh();
      poll();
    },
  };
})();
