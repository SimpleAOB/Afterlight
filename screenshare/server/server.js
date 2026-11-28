// Afterlight Share signaling server.
//
// Does three small jobs and nothing else:
//   1. Serves the viewer web page (public/).
//   2. Relays the WebRTC handshake (SDP offer/answer and ICE candidates)
//      between AfterlightShare.exe (the "host") and each browser ("viewer").
//   3. Hands out short-lived TURN credentials for the coturn relay that runs
//      next to it, for viewers whose network blocks a direct connection.
//
// Video and audio never pass through here: they go straight from the host's
// PC to each viewer (or, rarely, through coturn).

"use strict";

const http = require("http");
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const { WebSocketServer } = require("ws");

const PORT = parseInt(process.env.PORT || "8080", 10);
const HOST_TOKEN = process.env.HOST_TOKEN || "";
const TURN_SECRET = process.env.TURN_SECRET || "";
const TURN_HOST = process.env.TURN_HOST || "";
const TURN_PORT = parseInt(process.env.TURN_PORT || "3478", 10);
const MAX_VIEWERS = parseInt(process.env.MAX_VIEWERS || "10", 10);
const EXTRA_STUN = (process.env.EXTRA_STUN ?? "stun:stun.l.google.com:19302")
  .split(",").map((s) => s.trim()).filter(Boolean);
const MAX_ROOMS = 20;
const MAX_MSG_BYTES = 64 * 1024;

if (HOST_TOKEN.length < 16) {
  console.error("HOST_TOKEN must be set to a random string of at least 16 characters (see .env.example).");
  process.exit(1);
}

const log = (...a) => console.log(new Date().toISOString(), ...a);

// ---------------------------------------------------------------- ICE servers

function iceServers(who) {
  const list = [];
  const stun = [];
  if (TURN_HOST) stun.push(`stun:${TURN_HOST}:${TURN_PORT}`);
  stun.push(...EXTRA_STUN);
  if (stun.length) list.push({ urls: stun });
  if (TURN_HOST && TURN_SECRET) {
    // coturn "use-auth-secret" (TURN REST API): username = expiry:label,
    // credential = base64(HMAC-SHA1(secret, username)). Valid for 12 hours.
    const username = `${Math.floor(Date.now() / 1000) + 12 * 3600}:${who}`;
    const credential = crypto.createHmac("sha1", TURN_SECRET).update(username).digest("base64");
    list.push({
      urls: [`turn:${TURN_HOST}:${TURN_PORT}?transport=udp`, `turn:${TURN_HOST}:${TURN_PORT}?transport=tcp`],
      username,
      credential,
    });
  }
  return list;
}

// ---------------------------------------------------------------- HTTP

const PUBLIC = path.join(__dirname, "public");
const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".ico": "image/x-icon",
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
      "referrer-policy": "no-referrer",
      "x-content-type-options": "nosniff",
    });
    res.end(data);
  });
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  const p = url.pathname;
  if (p === "/healthz") {
    res.writeHead(200, { "content-type": "text/plain" });
    return res.end("ok");
  }
  if (p === "/" || p === "/index.html") return sendFile(res, "index.html");
  if (/^\/watch\/[A-Za-z0-9_-]{1,40}\/?$/.test(p)) return sendFile(res, "watch.html");
  if (/^\/[a-z0-9_-]+\.(js|css|svg|ico)$/.test(p)) return sendFile(res, p.slice(1));
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("Not found");
});

// ---------------------------------------------------------------- Rooms

/** room name -> { host, key, maxViewers, viewers: Map<id, ws> } */
const rooms = new Map();
let nextId = 1;

function getRoom(name) {
  let r = rooms.get(name);
  if (!r) {
    r = { host: null, key: null, maxViewers: MAX_VIEWERS, viewers: new Map() };
    rooms.set(name, r);
  }
  return r;
}

function dropRoomIfEmpty(name) {
  const r = rooms.get(name);
  if (r && !r.host && r.viewers.size === 0) rooms.delete(name);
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
    if (!safeEqual(msg.token, HOST_TOKEN)) {
      send(ws, { t: "error", code: "auth", msg: "Wrong host token." });
      return ws.close(4001, "auth");
    }
    if (!validRoom(msg.room) || typeof msg.key !== "string" || msg.key.length < 4 || msg.key.length > 64) {
      send(ws, { t: "error", code: "bad", msg: "Room name or password is invalid." });
      return ws.close(4000, "bad");
    }
    if (!rooms.has(msg.room) && rooms.size >= MAX_ROOMS) {
      send(ws, { t: "error", code: "rooms", msg: "Too many rooms on this server." });
      return ws.close(4000, "rooms");
    }
    const room = getRoom(msg.room);
    if (room.host && room.host !== ws) {
      send(room.host, { t: "error", code: "replaced", msg: "Another Afterlight Share took over this room." });
      room.host.close(4002, "replaced");
    }
    ws.role = "host";
    ws.room = msg.room;
    room.host = ws;
    room.maxViewers = Math.max(1, Math.min(MAX_VIEWERS, parseInt(msg.maxViewers, 10) || MAX_VIEWERS));
    const keyChanged = room.key !== null && room.key !== msg.key;
    room.key = msg.key;
    send(ws, { t: "ready", ice: iceServers("host") });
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
    send(ws, { t: "welcome", id: ws.id, ice: iceServers(ws.id) });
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

const wss = new WebSocketServer({ server, path: "/ws", maxPayload: MAX_MSG_BYTES });

wss.on("connection", (ws, req) => {
  ws.role = null;
  ws.alive = true;
  ws.on("pong", () => (ws.alive = true));
  ws.on("message", (raw) => {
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
}, 25_000);

server.listen(PORT, () => log(`signaling server on :${PORT} (TURN ${TURN_HOST && TURN_SECRET ? "on" : "off"})`));
