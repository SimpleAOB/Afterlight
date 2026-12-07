// Sample data for previewing the UI in a normal browser (no Tauri, no clips).
// Not used inside the app: app.js only calls this when window.__TAURI__ is missing.
'use strict';
(function () {
  if (window.__TAURI__) return;

  function rng(seed) {
    let s = seed >>> 0 || 1;
    return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 4294967296);
  }
  const PALETTES = [
    ['#1b2a4a', '#ff8a3d', '#ffd29a', '#0e1424'],
    ['#14302b', '#5fe0b5', '#d8fff1', '#071512'],
    ['#2a1633', '#ff5c8a', '#ffc2d6', '#12081a'],
    ['#1f2b18', '#c4e65a', '#f1ffc2', '#0b1208'],
    ['#2b1d12', '#ffb347', '#ffe8c2', '#140c06'],
    ['#101c33', '#69a7ff', '#d6e7ff', '#060b16'],
  ];

  // A simple painted landscape: sky gradient, sun, layered ridges.
  function scene(g, w, h, seed, pal) {
    const r = rng(seed);
    const sky = g.createLinearGradient(0, 0, 0, h);
    sky.addColorStop(0, pal[3]);
    sky.addColorStop(0.55, pal[0]);
    sky.addColorStop(1, pal[1]);
    g.fillStyle = sky;
    g.fillRect(0, 0, w, h);
    const sx = w * (0.25 + r() * 0.5), sy = h * (0.35 + r() * 0.2), sr = Math.min(w, h) * (0.08 + r() * 0.08);
    const glow = g.createRadialGradient(sx, sy, 0, sx, sy, sr * 4);
    glow.addColorStop(0, pal[2] + 'cc');
    glow.addColorStop(1, pal[2] + '00');
    g.fillStyle = glow;
    g.fillRect(0, 0, w, h);
    g.fillStyle = pal[2];
    g.beginPath(); g.arc(sx, sy, sr, 0, Math.PI * 2); g.fill();
    for (let layer = 0; layer < 4; layer++) {
      const base = h * (0.55 + layer * 0.12);
      g.fillStyle = `rgba(${8 + layer * 4},${10 + layer * 3},${16 + layer * 2},${0.45 + layer * 0.17})`;
      g.beginPath();
      g.moveTo(0, h);
      let y = base;
      for (let x = 0; x <= w; x += w / 14) {
        y = base - r() * h * (0.18 - layer * 0.03);
        g.lineTo(x, y);
      }
      g.lineTo(w, h);
      g.fill();
    }
  }

  function poster(name, seed, pal) {
    const c = document.createElement('canvas');
    c.width = 300; c.height = 450;
    const g = c.getContext('2d');
    scene(g, 300, 450, seed, pal);
    const shade = g.createLinearGradient(0, 260, 0, 450);
    shade.addColorStop(0, 'rgba(0,0,0,0)');
    shade.addColorStop(1, 'rgba(0,0,0,.75)');
    g.fillStyle = shade;
    g.fillRect(0, 0, 300, 450);
    g.fillStyle = '#fff';
    g.textAlign = 'center';
    g.font = '800 34px "Inter Display", Inter, sans-serif';
    const words = name.toUpperCase().split(' ');
    const lines = words.length > 2 ? [words.slice(0, 2).join(' '), words.slice(2).join(' ')] : words.length === 2 && name.length > 12 ? words : [name.toUpperCase()];
    lines.forEach((l, i) => g.fillText(l, 150, 380 - (lines.length - 1 - i) * 38, 270));
    return c.toDataURL('image/jpeg', 0.85);
  }

  function thumb(seed, pal, hud) {
    const c = document.createElement('canvas');
    c.width = 480; c.height = 270;
    const g = c.getContext('2d');
    scene(g, 480, 270, seed, pal);
    if (hud) {
      g.strokeStyle = 'rgba(255,255,255,.85)';
      g.lineWidth = 2;
      g.beginPath();
      g.moveTo(232, 135); g.lineTo(226, 135); g.moveTo(248, 135); g.lineTo(254, 135);
      g.moveTo(240, 127); g.lineTo(240, 121); g.moveTo(240, 143); g.lineTo(240, 149);
      g.stroke();
      g.fillStyle = 'rgba(0,0,0,.45)';
      g.fillRect(16, 238, 120, 16);
      g.fillStyle = '#7dff9b';
      g.fillRect(18, 240, 30 + (seed % 86), 12);
      g.fillStyle = 'rgba(255,255,255,.9)';
      g.font = '700 18px Inter, sans-serif';
      g.textAlign = 'right';
      g.fillText(`${(seed % 25) + 5} / 30`, 462, 34);
    }
    return c.toDataURL('image/jpeg', 0.85);
  }

  const GAMES = [
    { raw: 'Counter-Strike 2', count: 14, pal: 4, poster: true },
    { raw: 'Apex Legends', count: 9, pal: 2, poster: true },
    { raw: 'Helldivers 2', count: 7, pal: 0, poster: true },
    { raw: 'Rocket League', count: 5, pal: 5, poster: true },
    { raw: 'Deep Rock Galactic', count: 4, pal: 3, poster: true },
    { raw: 'Elden Ring', count: 3, pal: 1, poster: true },
    { raw: "Baldur's Gate 3", count: 2, pal: 1, poster: true },
    { raw: '', count: 2, pal: 5, poster: false },
  ];

  const now = new Date();
  const pad = n => String(n).padStart(2, '0');
  const keyOf = d => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}_${pad(d.getHours())}-${pad(d.getMinutes())}-${pad(d.getSeconds())}`;

  const lib = { clips: [], games: [], clipsDir: 'C:\\Users\\You\\Videos\\Afterlight', recorder: { running: true, hotkey: 'F7', clipSeconds: 30 }, sort: 'Date', desc: true };
  const r = rng(42);
  let minutes = 7;
  const all = [];
  GAMES.forEach((g, gi) => {
    for (let i = 0; i < g.count; i++) all.push(gi);
  });
  // Shuffle so games interleave in time.
  for (let i = all.length - 1; i > 0; i--) { const j = Math.floor(r() * (i + 1)); [all[i], all[j]] = [all[j], all[i]]; }
  all.forEach((gi, n) => {
    const g = GAMES[gi];
    const d = new Date(now.getTime() - minutes * 60000);
    minutes += Math.round(8 + r() * (n < 10 ? 40 : 600));
    const key = keyOf(d);
    const cropped = n === 3 || n === 11;
    const renamed = n === 1;
    const stem = renamed ? 'Ace on Mirage' : `Clip_${key}${cropped ? '_crop' : ''}`;
    const duration = cropped ? 8 + Math.round(r() * 12) : 30;
    const uhd = gi !== 3;
    lib.clips.push({
      path: `C:\\Users\\You\\Videos\\Afterlight\\${stem}.mp4`,
      file: `${stem}.mp4`, stem, key, renamed,
      game: g.raw || 'Untagged', gameRaw: g.raw,
      size: Math.round(duration * (uhd ? 7.4 : 3.3) * (n > 2 ? 0.45 : 1) * 1048576 * (0.85 + r() * 0.3)),
      duration, width: uhd ? 3840 : 1920, height: uhd ? 2160 : 1080, fps: 60,
      croppedFrom: cropped ? 'Clip_x.mp4' : null,
      av1: n > 2,
      audio: n % 4 === 3 ? null : { mic: n % 5 !== 1, voice: true },
      modified: 1700000000000 + n,
      favorite: n === 2 || n === 9,
      title: n === 0 ? 'ahri pentakill' : null,
      thumb: thumb(1000 + n * 7, PALETTES[(g.pal + n) % PALETTES.length], g.raw !== '' && gi !== 3 && gi !== 4),
    });
  });
  // The latest game's newest clips are one session (index.html#session).
  lib.clips.filter(c => c.gameRaw === lib.clips[0].gameRaw).slice(0, 3).forEach(c => { c.session = 'mock-session'; });
  GAMES.forEach(g => {
    const clips = lib.clips.filter(c => c.gameRaw === g.raw);
    lib.games.push({
      raw: g.raw, name: g.raw || 'Untagged', count: clips.length,
      latest: clips.map(c => c.key).sort().pop(),
      poster: g.poster ? poster(g.raw, g.raw.length * 97 + 13, PALETTES[g.pal]) : null,
      posterIsUser: false,
    });
  });
  lib.games.sort((a, b) => (a.raw === '') - (b.raw === '') || b.latest.localeCompare(a.latest));

  // Real game art for screenshots, if web/mock-art/art.json exists (not in git; see
  // docs/screenshots/fetch-art.mjs): { "<game>": { poster: "x.jpg", shots: ["1.jpg", ...] } }.
  let art = {};
  const artReady = fetch('mock-art/art.json').then(r => (r.ok ? r.json() : {})).catch(() => ({})).then(a => {
    art = a || {};
    const url = f => `mock-art/${f}`;
    lib.games.forEach(g => { if (art[g.raw]?.poster) g.poster = url(art[g.raw].poster); });
    const seen = {};
    lib.clips.forEach(c => {
      const shots = art[c.gameRaw]?.shots;
      if (!shots?.length) return;
      const i = (seen[c.gameRaw] = (seen[c.gameRaw] ?? -1) + 1);
      c.thumb = url(shots[i % shots.length]);
    });
  });
  const shotsOf = c => (art[c.gameRaw]?.shots || []).map(f => `mock-art/${f}`);

  const settings = {
    system_volume: 100, mic_volume: 160, voice_volume: 100, mic_in_mix: true, voice_in_mix: true, mic_denoise: false, normalize: true, target_lufs: -14,
    hotkey: { vk: 0x76, mods: 0 }, clip_seconds: 30, shrink_av1: true, shrink_av1_cpu: false, hw_av1: !location.search.includes('noav1'), shrink_saved: 13_200_000_000, encoders: location.search.includes('noav1') ? 'H.264 on GTX 1660 · AV1 shrink on the CPU' : 'H.264 on RTX 4070 · AV1 shrink on RTX 4070', clips_after_game: true, capture_cursor: true, discord: false, discord_clip_count: true, autostart: true, steamgriddb_key: '',
    recorder_running: true, buffer_mb_per_sec: 7.8, storage_limit_gb: 0,
    exclude_apps: [], audio_apps: ['chrome.exe', 'Discord.exe', 'Spotify.exe', 'cs2.exe'],
    storage_used: lib.clips.reduce((s, c) => s + c.size, 0), favorites_used: lib.clips.filter(c => c.favorite).reduce((s, c) => s + c.size, 0),
  };

  const share = {
    live: location.hash === '#live', t0: Date.now() - 754000,
    settings: {
      server: 'https://afterlight.simpleaob.com', owner: '', name: 'simpleaob', room: 'k3m9qz', password: 'k7Qm2xPa9fTe',
      height: 1080, fps: 60, bitrate_kbps: 8000, quality: 0, keyframe_secs: 0, audio: true, audio_kbps: 128, exclude_apps: ['Discord.exe'],
      monitor: 0, max_viewers: 10, udp_port: 0, link_preview: false,
      auto: true, auto_pct: 80,
    },
  };
  function shareState() {
    const f = share, s = f.settings;
    return {
      settings: { ...s }, live: f.live, available: true,
      link: s.server ? `${s.server}/${s.name}/${s.room}#${s.password}` : '',
      status: f.live ? {
        state: 'live', message: '', udp_port: 52811, public_addr: '203.0.113.24:52811',
        viewers: [
          { id: 'v1', name: 'Sam', state: 'watching', route: 'direct', kbps: 17920, rtt_ms: 24, loss_pct: 0 },
          { id: 'v2', name: 'Alex', state: 'watching', route: 'direct', kbps: 7980, rtt_ms: 61, loss_pct: 1.2 },
          { id: 'v3', name: 'Viewer', state: 'connecting', route: '', kbps: 0, rtt_ms: 0, loss_pct: 0 },
        ],
      } : null,
      monitors: ['Display 1 (3840x2160), main', 'Display 2 (2560x1440)', 'Display 3 (1920x1080)'],
      resolutions: [0, 1440, 1080, 900, 720, 540],
      audio_apps: ['chrome.exe', 'Discord.exe', 'Spotify.exe', 'cs2.exe'],
      encoder: f.live ? { width: 2560, height: 1440, fps: 60, dropped: 0, kbps: 17900 } : null,
      error: null,
      uptime_secs: f.live ? Math.floor((Date.now() - f.t0) / 1000) : 0,
    };
  }

  window.MockApi = {
    fileUrl: p => (p.startsWith('data:') || p.startsWith('mock-art/') ? p : ''),
    async invoke(cmd, args) {
      switch (cmd) {
        case 'list_library': await artReady; return JSON.parse(JSON.stringify(lib));
        case 'get_settings': return { ...settings };
        case 'save_settings': Object.assign(settings, args.settings); return { notified: true };
        case 'set_clip_title': { const c = lib.clips.find(x => x.path === args.path); if (c) c.title = args.title.trim() || null; return null; }
        case 'set_clip_audio': { await new Promise(r => setTimeout(r, 500)); const c = lib.clips.find(x => x.path === args.path); if (c) c.audio = { mic: args.mic, voice: args.voice }; return null; }
        case 'set_favorite': { const c = lib.clips.find(x => x.path === args.path); if (c) c.favorite = args.on; return null; }
        case 'keyframes': return [...Array(30)].map((_, i) => i);
        case 'crop_clip': await new Promise(r => setTimeout(r, 400)); return { stem: args.replace ? lib.clips[0].stem : 'Clip_new_trim', path: args.path, duration: args.end - args.start };
        case 'fit_preview': {
          const secs = (args.end ?? 30) - (args.start ?? 0);
          const mbps = (args.targetMb * 8 * 0.94) / secs - 0.19;
          if (mbps < 0.15) return { error: 'Too long for that size. Trim it or pick a bigger size.' };
          const [w, h, fps] = mbps > 12 ? [2560, 1440, 60] : mbps > 6 ? [1920, 1080, 60] : mbps > 2.2 ? [1280, 720, 60] : [960, 540, 30];
          return { width: w, height: h, fps, ready: args.targetMb === 25, fits: false, error: null };
        }
        case 'fit_clip': {
          const p = await this.invoke('fit_preview', args);
          for (let i = 1; i <= 20; i++) { await new Promise(r => setTimeout(r, 60)); window.dispatchEvent(new CustomEvent('mock-fit', { detail: { pct: i / 20, pass: 1 } })); }
          return { path: 'C:\\sized\\x.mp4', bytes: args.targetMb * 1e6 * 0.93, width: p.width, height: p.height, fps: p.fps, instant: false, original: false };
        }
        case 'initial_session': return location.hash === '#session' ? 'mock-session' : null;
        case 'initial_view': return ['#settings', '#share', '#live', '#share-settings'].includes(location.hash) ? (location.hash.includes('settings') ? 'settings' : 'share') : 'clips';
        case 'share_state': return shareState();
        case 'share_save': share.settings = { ...args.settings }; return null;
        case 'share_go_live': share.live = true; share.t0 = Date.now(); return null;
        case 'share_stop': share.live = false; return null;
        case 'share_new_password': return Math.random().toString(36).slice(2, 14);
        case 'share_monitor_thumbs': return [[0, 16 / 9], [3, 16 / 9], [5, 16 / 9]].map(([p, r], i) => ({ url: thumb(9000 + i * 7, PALETTES[p % PALETTES.length], true), w: 320, h: 180 }));
        default: return null;
      }
    },
    filmstrip(c, strip) {
      const g = lib.games.find(x => x.raw === c.gameRaw);
      const shots = shotsOf(c);
      [...strip.children].forEach((el, i) => { el.style.backgroundImage = `url(${shots.length ? shots[Math.floor(i / 4) % shots.length] : thumb(5000 + i * 13 + c.key.length, PALETTES[(i + 1) % PALETTES.length], true)})`; });
    },
    // Puts the page in a state for screenshots: index.html#clips, #menu, #player, #crop, #settings, #share, #live
    autostart(ui) {
      const h = location.hash.slice(1);
      if (h === 'fit' || h === 'fit-busy' || h === 'fit-done') {
        ui.openGame('Counter-Strike 2');
        ui.openFit((ui.state.visible[1] || ui.state.visible[0]).stem);
        if (h === 'fit-busy') { ui.fit.setBusy(true); ui.fit.progress(0.42, 1); }
        if (h === 'fit-done') ui.fit.go();
        return;
      }
      if (h === 'share-settings') { window.openSettings('share'); return; }
      if (!h || ['games', 'settings', 'share', 'live', 'session'].includes(h)) return;
      ui.openGame(h === 'all' ? null : 'Counter-Strike 2');
      const first = ui.state.visible[1] || ui.state.visible[0];
      if (h === 'menu') {
        const c = ui.state.visible[4];
        ui.select(c.stem);
        const el = document.querySelector(`.clip[data-stem="${CSS.escape(c.stem)}"]`).getBoundingClientRect();
        ui.showMenu(el.left + el.width * 0.55, el.top + el.height * 0.45, null, ui.clipMenuItems(c));
      } else if (h === 'player') {
        ui.openPlayer(first.stem);
        const v = document.getElementById('player-video');
        v.poster = first.thumb;
        document.getElementById('scrub-fill').style.width = '41%';
        document.getElementById('scrub-knob').style.left = '41%';
        document.getElementById('t-cur').textContent = '0:12';
        document.getElementById('t-dur').textContent = '0:30';
        document.querySelector('#player .dialog').classList.add('playing');
      } else if (h === 'crop') {
        ui.openCrop(first.stem);
        const v = document.getElementById('crop-video');
        v.poster = first.thumb.startsWith('mock-art/') ? first.thumb : thumb(5000 + 4 * 13 + first.key.length, PALETTES[5 % PALETTES.length], true);
        setTimeout(() => { ui.crop.start = 6; ui.crop.end = 21.4; ui.crop.mockT = 13.2; ui.crop.draw(); }, 50);
      }
    },
  };
})();
