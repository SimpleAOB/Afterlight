// Afterlight Share signaling server.
//
// Does two small jobs and nothing else:
//   1. Serves the viewer web page (public/).
//   2. Relays the WebRTC handshake (SDP offer/answer and ICE candidates)
//      between AfterlightShare.exe (the "host") and each browser ("viewer").
//
// Video and audio never pass through here: they go straight from the host's
// PC to each viewer. There is no TURN relay, so a viewer whose network blocks
// direct connections can't watch unless the host forwards a fixed UDP port.
//
// Anyone can host: no token. A room belongs to whoever opens it first (an
// "owner" secret the host app makes and keeps); only that owner can take it
// over again, e.g. after reconnecting.

"use strict";

const http = require("http");
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const { WebSocketServer } = require("ws");
const jpeg = require("jpeg-js");
const { PNG } = require("pngjs");

const PORT = parseInt(process.env.PORT || "8080", 10);
const MAX_VIEWERS = parseInt(process.env.MAX_VIEWERS || "10", 10);
const MAX_ROOMS = parseInt(process.env.MAX_ROOMS || "20", 10);
const STUN_SERVERS = (process.env.STUN_SERVERS ?? "stun:stun.l.google.com:19302,stun:stun.cloudflare.com:3478")
  .split(",").map((s) => s.trim()).filter(Boolean);
const MAX_MSG_BYTES = 64 * 1024;
// A host's link-preview still (base64 JPEG) is bigger than any other message.
const MAX_HOST_MSG_BYTES = 1024 * 1024;
// Link previews (Discord, etc.) need absolute URLs. Taken from the request
// (the panel's proxy sets the host and x-forwarded-proto) unless set here.
const PUBLIC_URL = (process.env.PUBLIC_URL || "").replace(/\/+$/, "");
const REPO_URL = process.env.REPO_URL || "https://github.com/SimpleAOB/Afterlight";
const DOWNLOAD_URL = process.env.DOWNLOAD_URL || `${REPO_URL}/releases/latest/download/Afterlight-Setup.exe`;
const VERSION = process.env.AFTERLIGHT_VERSION || "dev";

const log = (...a) => console.log(new Date().toISOString(), ...a);

// ---------------------------------------------------------------- ICE servers

function iceServers() {
  return STUN_SERVERS.length ? [{ urls: STUN_SERVERS }] : [];
}

// ---------------------------------------------------------------- HTTP

const PUBLIC = path.join(__dirname, "public");
const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".ico": "image/x-icon",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".webp": "image/webp",
};

const HEADERS = {
  "referrer-policy": "no-referrer",
  "x-content-type-options": "nosniff",
};

function sendFile(res, file) {
  fs.readFile(path.join(PUBLIC, file), (err, data) => {
    if (err) {
      res.writeHead(404, { "content-type": "text/plain" });
      return res.end("Not found");
    }
    res.writeHead(200, {
      "content-type": TYPES[path.extname(file)] || "application/octet-stream",
      "cache-control": "no-cache",
      ...HEADERS,
    });
    res.end(data);
  });
}

const esc = (s) =>
  String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

function origin(req) {
  if (PUBLIC_URL) return PUBLIC_URL;
  const host = String(req.headers["x-forwarded-host"] || req.headers.host || "").split(",")[0].trim();
  if (!/^[A-Za-z0-9.-]+(:\d+)?$/.test(host)) return "";
  const proto = String(req.headers["x-forwarded-proto"] || "").split(",")[0].trim() === "http" ? "http" : "https";
  return `${proto}://${host}`;
}

/** Sends an HTML page from public/ with {{NAME}} filled in (values are escaped). */
function sendPage(res, file, vars) {
  fs.readFile(path.join(PUBLIC, file), "utf8", (err, html) => {
    if (err) {
      res.writeHead(404, { "content-type": "text/plain" });
      return res.end("Not found");
    }
    const out = html.replace(/\{\{([A-Z_]+)\}\}/g, (m, k) => (k in vars ? esc(vars[k]) : m));
    res.writeHead(200, { "content-type": TYPES[".html"], "cache-control": "no-cache", ...HEADERS });
    res.end(out);
  });
}

function common(req) {
  const o = origin(req);
  return { ORIGIN: o, DOWNLOAD_URL, REPO_URL, VERSION };
}

/**
 * The watch page, with a link preview that says whether the room is live.
 * Links are /<name>/<room> (or the older /watch/<room>). The name shown is the
 * one the host sent, so editing the link can't change it.
 */
function watchPage(req, res, room, urlName) {
  const r = rooms.get(room);
  const live = !!(r && r.host);
  const o = origin(req);
  const who = (r && r.name) || urlName || room;
  sendPage(res, "watch.html", {
    ...common(req),
    URL: urlName ? `${o}/${urlName}/${room}` : `${o}/watch/${room}`,
    OG_TITLE: live ? `${who} is live` : who,
    OG_DESC: live ? "Watch in your browser. No sign-up." : "Not live right now. The link works when the stream starts.",
    OG_IMAGE: live && r.thumb ? `${o}/live/${room}.jpg?v=${r.thumb.ver}` : `${o}/${live ? "og-live" : "og"}.png`,
    THEME: live ? "#e5484d" : "#5b8cff",
  });
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  const p = url.pathname;
  if (p === "/healthz") {
    res.writeHead(200, { "content-type": "text/plain" });
    return res.end("ok");
  }
  if (p === "/" || p === "/index.html") return sendPage(res, "index.html", common(req));
  const still = /^\/live\/([A-Za-z0-9_-]{1,40})\.jpg$/.exec(p);
  if (still) {
    // Only while the stream is on.
    const r = rooms.get(still[1]);
    if (!r || !r.host || !r.thumb) {
      res.writeHead(404, { "content-type": "text/plain", "cache-control": "no-store" });
      return res.end("Not found");
    }
    res.writeHead(200, { "content-type": "image/jpeg", "cache-control": "public, max-age=300", ...HEADERS });
    return res.end(r.thumb.jpg);
  }
  const watch = /^\/watch\/([A-Za-z0-9_-]{1,40})\/?$/.exec(p);
  if (watch) return watchPage(req, res, watch[1]);
  const named = /^\/([A-Za-z0-9._-]{1,32})\/([A-Za-z0-9_-]{1,40})\/?$/.exec(p);
  if (named) return watchPage(req, res, named[2], named[1]);
  if (/^\/[a-z0-9_-]+\.(js|css|svg|ico|png|jpg|webp)$/.test(p)) return sendFile(res, p.slice(1));
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("Not found");
});

// ---------------------------------------------------------------- Link-preview stills
//
// While live, the host sends a still of its screen now and then (30 s in,
// then every 5 minutes). It is cropped to 1200x630, darkened on the left so
// the text reads, put behind the LIVE card (assets/live-overlay.png) and kept
// in memory as the watch link's og:image.

const OG_W = 1200;
const OG_H = 630;
const THUMB_MIN_GAP_MS = 10_000;

let OVERLAY = null;
try {
  OVERLAY = PNG.sync.read(fs.readFileSync(path.join(__dirname, "assets", "live-overlay.png")));
  if (OVERLAY.width !== OG_W || OVERLAY.height !== OG_H) OVERLAY = null;
} catch (e) {
  log(`no live overlay: ${e.message}`);
}

// Left-to-right shade behind the text: [x as a fraction of the width, opacity].
const SHADE_STOPS = [[0, 0.94], [0.34, 0.82], [0.62, 0.35], [0.82, 0], [1, 0]];
const SHADE = new Float32Array(OG_W).map((_, x) => {
  const f = x / (OG_W - 1);
  for (let i = 1; i < SHADE_STOPS.length; i++) {
    const [x0, a0] = SHADE_STOPS[i - 1], [x1, a1] = SHADE_STOPS[i];
    if (f <= x1) return a0 + ((a1 - a0) * (f - x0)) / (x1 - x0);
  }
  return 0;
});
const SHADE_RGB = [13, 14, 17];

/** JPEG bytes from the host -> 1200x630 JPEG with the LIVE card on top. */
function composeThumb(buf) {
  if (buf.length < 4 || buf[0] !== 0xff || buf[1] !== 0xd8) throw new Error("not a JPEG");
  const src = jpeg.decode(buf, { useTArray: true, formatAsRGBA: true, maxResolutionInMP: 20, maxMemoryUsageInMB: 128 });
  const { width: sw, height: sh, data: s } = src;
  if (!sw || !sh) throw new Error("empty image");
  // Cover: scale so the still fills 1200x630, crop the overflow evenly.
  const scale = Math.max(OG_W / sw, OG_H / sh);
  const ox = (sw * scale - OG_W) / 2;
  const oy = (sh * scale - OG_H) / 2;
  const out = Buffer.alloc(OG_W * OG_H * 4);
  const ov = OVERLAY && OVERLAY.data;
  for (let y = 0; y < OG_H; y++) {
    const fy = Math.min(sh - 1, Math.max(0, (y + oy + 0.5) / scale - 0.5));
    const y0 = Math.floor(fy), y1 = Math.min(sh - 1, y0 + 1), wy = fy - y0;
    for (let x = 0; x < OG_W; x++) {
      const fx = Math.min(sw - 1, Math.max(0, (x + ox + 0.5) / scale - 0.5));
      const x0 = Math.floor(fx), x1 = Math.min(sw - 1, x0 + 1), wx = fx - x0;
      const a = (y0 * sw + x0) * 4, b = (y0 * sw + x1) * 4, c = (y1 * sw + x0) * 4, d = (y1 * sw + x1) * 4;
      const o = (y * OG_W + x) * 4;
      for (let k = 0; k < 3; k++) {
        let v = (s[a + k] * (1 - wx) + s[b + k] * wx) * (1 - wy) + (s[c + k] * (1 - wx) + s[d + k] * wx) * wy;
        v = v * (1 - SHADE[x]) + SHADE_RGB[k] * SHADE[x];
        if (ov) {
          const al = ov[o + 3] / 255;
          v = v * (1 - al) + ov[o + k] * al;
        }
        out[o + k] = v;
      }
      out[o + 3] = 255;
    }
  }
  return jpeg.encode({ data: out, width: OG_W, height: OG_H }, 82).data;
}

/** The host sent a still (or null to take it down). */
function onThumb(room, jpg) {
  if (jpg === null) {
    room.thumb = null;
    return;
  }
  if (typeof jpg !== "string" || jpg.length > MAX_HOST_MSG_BYTES) return;
  const now = Date.now();
  if (now - room.thumbAt < THUMB_MIN_GAP_MS) return;
  room.thumbAt = now;
  try {
    room.thumb = { jpg: composeThumb(Buffer.from(jpg, "base64")), ver: now.toString(36) };
  } catch (e) {
    log(`bad still: ${e.message}`);
  }
}

// ---------------------------------------------------------------- Rooms

/** room name -> { host, owner, key, maxViewers, viewers: Map<id, ws> } */
const rooms = new Map();
let nextId = 1;

function getRoom(name) {
  let r = rooms.get(name);
  if (!r) {
    r = { host: null, owner: null, key: null, maxViewers: MAX_VIEWERS, viewers: new Map(), hostLeftAt: 0, thumb: null, thumbAt: 0, name: null };
    rooms.set(name, r);
  }
  return r;
}

// After its host disconnects, a room stays reserved for its owner this long,
// so a host that drops and reconnects gets its room (and link) back.
const OWNER_HOLD_MS = 10 * 60 * 1000;

function dropRoomIfEmpty(name) {
  const r = rooms.get(name);
  if (r && !r.host && r.viewers.size === 0 && Date.now() - r.hostLeftAt > OWNER_HOLD_MS) rooms.delete(name);
}

function send(ws, msg) {
  if (ws && ws.readyState === 1) ws.send(JSON.stringify(msg));
}

function safeEqual(a, b) {
  const x = Buffer.from(String(a));
  const y = Buffer.from(String(b));
  return x.length === y.length && crypto.timingSafeEqual(x, y);
}

const validRoom = (s) => typeof s === "string" && /^[A-Za-z0-9_-]{1,40}$/.test(s);
/** The host's name for previews: same rules as the app (it's part of the link). */
const hostName = (s) =>
  (typeof s === "string" ? s : "").replace(/[^A-Za-z0-9._-]/g, "").slice(0, 32) || null;
const cleanName = (s) =>
  (typeof s === "string" ? s : "").replace(/[\u0000-\u001f<>]/g, "").trim().slice(0, 32) || "Viewer";

/** A viewer was admitted: count it against the limit and tell the host. */
function admit(room, ws) {
  if (room.viewers.size >= room.maxViewers) {
    send(ws, { t: "error", code: "full", msg: "This stream is full." });
    ws.close(4003, "full");
    return false;
  }
  room.viewers.set(ws.id, ws);
  ws.admitted = true;
  send(room.host, { t: "join", id: ws.id, name: ws.name });
  send(ws, { t: "live" });
  return true;
}

function onHostMessage(ws, msg) {
  const room = rooms.get(ws.room);
  if (!room || room.host !== ws) return;
  if (msg.t === "signal" && room.viewers.has(msg.id)) {
    send(room.viewers.get(msg.id), { t: "signal", data: msg.data });
  } else if (msg.t === "thumb") {
    onThumb(room, msg.jpg);
  } else if (msg.t === "kick" && room.viewers.has(msg.id)) {
    const v = room.viewers.get(msg.id);
    send(v, { t: "kicked" });
    v.close(4004, "kicked");
  }
}

function onViewerMessage(ws, msg) {
  const room = rooms.get(ws.room);
  if (!room || !ws.admitted || !room.host) return;
  if (msg.t === "signal") send(room.host, { t: "signal", id: ws.id, data: msg.data });
}

function hello(ws, msg) {
  if (msg.t === "host") {
    if (!validRoom(msg.room) || typeof msg.key !== "string" || msg.key.length < 4 || msg.key.length > 64 ||
        typeof msg.owner !== "string" || msg.owner.length < 16 || msg.owner.length > 64) {
      send(ws, { t: "error", code: "bad", msg: "Room name or password is invalid." });
      return ws.close(4000, "bad");
    }
    if (!rooms.has(msg.room) && rooms.size >= MAX_ROOMS) {
      send(ws, { t: "error", code: "rooms", msg: "Too many rooms on this server." });
      return ws.close(4000, "rooms");
    }
    const existing = rooms.get(msg.room);
    if (existing && existing.owner !== null && !safeEqual(existing.owner, msg.owner)) {
      send(ws, { t: "error", code: "taken", msg: "Room name taken. Pick another under Connection." });
      return ws.close(4001, "taken");
    }
    const room = getRoom(msg.room);
    room.owner = msg.owner;
    room.name = hostName(msg.name);
    if (room.host && room.host !== ws) {
      send(room.host, { t: "error", code: "replaced", msg: "Room opened again elsewhere." });
      room.host.close(4002, "replaced");
    }
    ws.role = "host";
    ws.room = msg.room;
    room.host = ws;
    room.maxViewers = Math.max(1, Math.min(MAX_VIEWERS, parseInt(msg.maxViewers, 10) || MAX_VIEWERS));
    const keyChanged = room.key !== null && room.key !== msg.key;
    room.key = msg.key;
    send(ws, { t: "ready", ice: iceServers() });
    log(`host online room=${msg.room} max=${room.maxViewers}`);

    // Re-check everybody against the (possibly new) password, then admit
    // the ones that were waiting for the host to come online.
    for (const v of [...room.viewers.values()]) {
      if (keyChanged && !safeEqual(v.key, room.key)) {
        send(v, { t: "error", code: "key", msg: "The stream password changed. Ask for the new link." });
        v.close(4001, "key");
      }
    }
    room.viewers.clear();
    for (const v of wss.clients) {
      if (v.role === "viewer" && v.room === msg.room && v.readyState === 1) {
        if (!safeEqual(v.key, room.key)) {
          send(v, { t: "error", code: "key", msg: "Wrong stream password. Check the link." });
          v.close(4001, "key");
        } else {
          admit(room, v);
        }
      }
    }
    return;
  }

  if (msg.t === "view") {
    if (!validRoom(msg.room) || typeof msg.key !== "string") {
      send(ws, { t: "error", code: "bad", msg: "This link is not valid." });
      return ws.close(4000, "bad");
    }
    ws.role = "viewer";
    ws.room = msg.room;
    ws.key = msg.key.slice(0, 64);
    ws.name = cleanName(msg.name);
    ws.id = `v${nextId++}`;
    send(ws, { t: "welcome", id: ws.id, ice: iceServers() });
    const room = rooms.get(msg.room);
    if (room && room.host) {
      if (!safeEqual(ws.key, room.key)) {
        send(ws, { t: "error", code: "key", msg: "Wrong stream password. Check the link." });
        return ws.close(4001, "key");
      }
      admit(room, ws);
    } else {
      // Wait for the host. The password is checked once it comes online.
      send(ws, { t: "offline" });
    }
    return;
  }

  ws.close(4000, "bad");
}

// ---------------------------------------------------------------- WebSocket

const wss = new WebSocketServer({ server, path: "/ws", maxPayload: MAX_HOST_MSG_BYTES });

wss.on("connection", (ws, req) => {
  ws.role = null;
  ws.alive = true;
  ws.on("pong", () => (ws.alive = true));
  ws.on("message", (raw) => {
    // Only a host (after its hello) may send big messages: its stills.
    if (ws.role !== "host" && raw.length > MAX_MSG_BYTES) return ws.close(1009, "too big");
    let msg;
    try {
      msg = JSON.parse(raw.toString());
    } catch {
      return ws.close(4000, "bad json");
    }
    if (!msg || typeof msg !== "object") return;
    if (msg.t === "ping") return send(ws, { t: "pong" });
    if (ws.role === null) return hello(ws, msg);
    if (ws.role === "host") return onHostMessage(ws, msg);
    return onViewerMessage(ws, msg);
  });
  ws.on("close", () => {
    const room = rooms.get(ws.room);
    if (!room) return;
    if (ws.role === "host" && room.host === ws) {
      room.host = null;
      room.hostLeftAt = Date.now();
      log(`host offline room=${ws.room}`);
      for (const v of room.viewers.values()) {
        v.admitted = false;
        send(v, { t: "offline" });
      }
      room.viewers.clear();
    } else if (ws.role === "viewer" && room.viewers.get(ws.id) === ws) {
      room.viewers.delete(ws.id);
      send(room.host, { t: "leave", id: ws.id });
    }
    dropRoomIfEmpty(ws.room);
  });
});

// Ping every 25 s so idle connections survive proxies, and drop dead ones.
setInterval(() => {
  for (const ws of wss.clients) {
    if (!ws.alive) {
      ws.terminate();
      continue;
    }
    ws.alive = false;
    ws.ping();
  }
  for (const name of [...rooms.keys()]) dropRoomIfEmpty(name);
}, 25_000);

server.listen(PORT, () => log(`signaling server on :${PORT}`));
