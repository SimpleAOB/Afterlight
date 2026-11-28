"use strict";

// In the app this is Tauri's IPC. Opened in a plain browser (for design
// work), a small fake backend stands in.
const invoke = window.__TAURI__ ? window.__TAURI__.core.invoke : fakeInvoke;

const $ = (id) => document.getElementById(id);
let state = null;
let settings = null;
let saveTimer = null;
let editing = false;

const RES_NAMES = { 0: "Native", 1440: "1440p", 1080: "1080p", 900: "900p", 720: "720p", 540: "540p" };

function fmtDuration(s) {
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  return h ? `${h}:${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")}` : `${m}:${String(sec).padStart(2, "0")}`;
}

function mbps(kbps) {
  return (kbps / 1000).toFixed(kbps % 1000 ? 1 : 0);
}

/** A sensible bitrate range for the chosen picture (H.264, game content). */
function recommended(height, fps) {
  const h = height || 2160;
  const base = h >= 2160 ? 25 : h >= 1440 ? 14 : h >= 1080 ? 8 : h >= 900 ? 6 : h >= 720 ? 4.5 : 3;
  const f = fps >= 60 ? 1 : 0.65;
  return [Math.round(base * f * 0.75 * 2) / 2, Math.round(base * f * 1.25 * 2) / 2];
}

// ---------------------------------------------------------------- render

function renderSettings() {
  const s = settings;
  const sel = $("height");
  sel.innerHTML = "";
  for (const h of state.resolutions) {
    const o = document.createElement("option");
    o.value = h;
    o.textContent = h === 0 ? "Native (monitor's own)" : RES_NAMES[h] || `${h}p`;
    sel.appendChild(o);
  }
  sel.value = s.height;
  const mon = $("monitor");
  mon.innerHTML = "";
  state.monitors.forEach((label, i) => {
    const o = document.createElement("option");
    o.value = i;
    o.textContent = label;
    mon.appendChild(o);
  });
  mon.value = Math.min(s.monitor, Math.max(0, state.monitors.length - 1));
  for (const b of $("fps").children) b.classList.toggle("on", +b.dataset.v === s.fps);
  $("bitrate").value = s.bitrate_kbps;
  $("quality").value = s.quality >= 75 ? 100 : s.quality >= 25 ? 50 : 0;
  $("keyframe").value = [0, 1, 2, 4].includes(s.keyframe_secs) ? s.keyframe_secs : 0;
  $("audio").checked = s.audio;
  $("audioKbps").value = s.audio_kbps;
  $("audioKbps").disabled = !s.audio;
  $("server").value = s.server;
  $("token").value = s.host_token;
  $("room").value = s.room;
  $("maxViewers").value = s.max_viewers;
  $("udpPort").value = s.udp_port;
  renderBitrate();
  if (!s.server || !s.host_token) $("connection").open = true;
}

function renderBitrate() {
  const s = settings;
  $("bitrateLabel").textContent = `${mbps(s.bitrate_kbps)} Mbps`;
  const [lo, hi] = recommended(s.height, s.fps);
  const viewers = Math.max(1, s.max_viewers);
  const upload = (s.bitrate_kbps / 1000) * viewers;
  $("bitrateHint").textContent =
    `Good range for this resolution and frame rate: ${lo}–${hi} Mbps. ` +
    `${viewers} viewers need about ${Math.ceil(upload * 1.1)} Mbps of upload.`;
}

function renderLive() {
  const st = state.status;
  const live = state.live;
  const pill = $("pill");
  let label = "OFFLINE", cls = "";
  if (live) {
    if (st && st.state === "live") { label = "LIVE"; cls = "live"; }
    else if (st && st.state === "error") { label = "ERROR"; }
    else { label = "CONNECTING"; cls = "connecting"; }
  }
  pill.textContent = label;
  pill.className = `pill ${cls}`;
  $("uptime").textContent = live ? fmtDuration(state.uptime_secs) : "";
  const btn = $("goLive");
  btn.textContent = live ? "Stop" : "Go live";
  btn.classList.toggle("stop", live);
  $("link").value = state.link;

  const problems = [];
  if (state.error) problems.push(state.error);
  if (st && st.message) problems.push(st.message);
  const banner = $("banner");
  banner.classList.toggle("hidden", problems.length === 0);
  banner.textContent = problems.join(" ");
  banner.classList.toggle("info", !!(st && st.state === "connecting" && !state.error));

  const enc = state.encoder;
  $("encoder").classList.toggle("hidden", !enc);
  if (enc) {
    $("encoder").textContent =
      `Sending ${enc.width}×${enc.height} at ${enc.fps.toFixed(0)} fps, ${mbps(enc.kbps)} Mbps` +
      (enc.dropped ? `, ${enc.dropped} frames skipped (GPU busy)` : "");
  }

  const viewers = (st && st.viewers) || [];
  $("viewerCount").textContent = live ? `${viewers.filter((v) => v.state === "watching").length} of ${settings.max_viewers}` : "";
  const box = $("viewers");
  if (!viewers.length) {
    box.innerHTML = `<p class="muted empty">${live ? "Nobody is watching yet." : "Go live to let people watch."}</p>`;
  } else {
    box.innerHTML = "";
    for (const v of viewers) {
      const row = document.createElement("div");
      row.className = "viewer";
      const name = document.createElement("span");
      name.className = "name";
      name.innerHTML = `<span class="dot ${v.state}"></span>`;
      name.appendChild(document.createTextNode(v.name));
      const meta = document.createElement("span");
      meta.className = "meta";
      meta.textContent =
        v.state === "watching"
          ? [`${mbps(v.kbps)} Mbps`, v.rtt_ms ? `${v.rtt_ms} ms ping` : null, v.loss_pct > 0.5 ? `${v.loss_pct.toFixed(1)}% loss` : null, v.route === "relay" ? "via relay" : v.route ? "direct" : null]
              .filter(Boolean)
              .join(" · ")
          : "Connecting…";
      const kick = document.createElement("button");
      kick.className = "small";
      kick.textContent = "Remove";
      kick.onclick = () => invoke("kick", { id: v.id });
      row.append(name, meta, kick);
      box.appendChild(row);
    }
  }
  $("netInfo").textContent = st
    ? `UDP port ${st.udp_port}` + (st.public_addr ? `, public address ${st.public_addr}` : ", public address not known yet")
    : "";
}

async function refresh() {
  try {
    state = await invoke("get_state");
  } catch (e) {
    console.error(e);
    return;
  }
  if (!settings) {
    settings = state.settings;
    renderSettings();
  } else if (!editing) {
    // Keep local edits; adopt a new password made elsewhere.
    settings.password = state.settings.password;
  }
  renderLive();
}

// ---------------------------------------------------------------- edits

function save(now) {
  clearTimeout(saveTimer);
  const go = async () => {
    editing = false;
    try {
      await invoke("save_settings", { settings });
    } catch (e) {
      showError(e);
    }
    refresh();
  };
  editing = true;
  if (now) go();
  else saveTimer = setTimeout(go, 600);
}

function showError(e) {
  const b = $("banner");
  b.textContent = String(e);
  b.classList.remove("hidden", "info");
}

function bind(id, key, parse, immediate) {
  const el = $(id);
  const ev = el.tagName === "SELECT" || el.type === "checkbox" ? "change" : "input";
  el.addEventListener(ev, () => {
    settings[key] = parse(el.type === "checkbox" ? el.checked : el.value);
    if (key === "audio") $("audioKbps").disabled = !settings.audio;
    renderBitrate();
    save(immediate);
  });
}

bind("height", "height", Number, true);
bind("bitrate", "bitrate_kbps", Number, false);
bind("quality", "quality", Number, true);
bind("keyframe", "keyframe_secs", Number, true);
bind("monitor", "monitor", Number, true);
bind("audio", "audio", Boolean, true);
bind("audioKbps", "audio_kbps", Number, true);
bind("server", "server", (v) => v.trim(), false);
bind("token", "host_token", (v) => v.trim(), false);
bind("room", "room", (v) => v.trim(), false);
bind("maxViewers", "max_viewers", (v) => Math.max(1, Math.min(20, Number(v) || 10)), false);
bind("udpPort", "udp_port", (v) => Math.max(0, Math.min(65535, Number(v) || 0)), false);

for (const b of $("fps").children) {
  b.onclick = () => {
    settings.fps = +b.dataset.v;
    for (const x of $("fps").children) x.classList.toggle("on", x === b);
    renderBitrate();
    save(true);
  };
}

$("goLive").onclick = async () => {
  try {
    if (state && state.live) await invoke("stop_live");
    else {
      clearTimeout(saveTimer);
      await invoke("save_settings", { settings });
      await invoke("go_live");
    }
  } catch (e) {
    showError(e);
  }
  refresh();
};

$("copy").onclick = async () => {
  if (!state || !state.link) return;
  try {
    await navigator.clipboard.writeText(state.link);
  } catch {
    $("link").select();
    document.execCommand("copy");
  }
  $("copy").textContent = "Copied";
  setTimeout(() => ($("copy").textContent = "Copy"), 1500);
};

$("newPass").onclick = async (e) => {
  e.preventDefault();
  settings.password = await invoke("new_password");
  save(true);
};

refresh();
setInterval(refresh, 1000);

// ---------------------------------------------------------------- browser preview

function fakeInvoke(cmd, args) {
  const f = (window.__fake = window.__fake || {
    live: false,
    t0: 0,
    settings: {
      server: "https://live.example.com", host_token: "secret", room: "live", password: "k7Qm2xPa9fTe",
      height: 1080, fps: 60, bitrate_kbps: 8000, quality: 0, keyframe_secs: 0, audio: true, audio_kbps: 128,
      monitor: 0, max_viewers: 10, udp_port: 0,
    },
  });
  const link = `${f.settings.server}/watch/${f.settings.room}#${f.settings.password}`;
  switch (cmd) {
    case "get_state":
      return Promise.resolve({
        settings: f.settings, live: f.live, link,
        status: f.live ? {
          state: "live", message: "", udp_port: 52811, public_addr: "203.0.113.24:52811",
          viewers: [
            { id: "v1", name: "Sam", state: "watching", route: "direct", kbps: 8120, rtt_ms: 24, loss_pct: 0 },
            { id: "v2", name: "Alex", state: "watching", route: "relay", kbps: 7980, rtt_ms: 61, loss_pct: 1.2 },
            { id: "v3", name: "Viewer", state: "connecting", route: "", kbps: 0, rtt_ms: 0, loss_pct: 0 },
          ],
        } : null,
        monitors: ["Display 1 (3840x2160), main", "Display 2 (2560x1440)"],
        resolutions: [0, 1440, 1080, 900, 720, 540],
        encoder: f.live ? { width: 1920, height: 1080, fps: 60, dropped: 0, kbps: 8040 } : null,
        error: null,
        uptime_secs: f.live ? Math.floor((Date.now() - f.t0) / 1000) : 0,
      });
    case "go_live": f.live = true; f.t0 = Date.now(); return Promise.resolve();
    case "stop_live": f.live = false; return Promise.resolve();
    case "save_settings": f.settings = { ...args.settings }; return Promise.resolve();
    case "new_password": return Promise.resolve(Math.random().toString(36).slice(2, 14));
    default: return Promise.resolve();
  }
}
