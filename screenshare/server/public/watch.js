// Viewer side: connects to the signaling server, makes a receive-only WebRTC
// offer to the streamer's PC, and plays what comes back with the smallest
// jitter buffer the browser allows.
"use strict";

const $ = (id) => document.getElementById(id);
const video = $("video");
const room = decodeURIComponent(location.pathname.split("/")[2] || "");
// The password is in the link: /watch/<room>#<password> (or ?key=<password>).
const key = decodeURIComponent(location.hash.slice(1)) || new URLSearchParams(location.search).get("key") || "";

let ws = null;
let pc = null;
let ice = [];
let wantLive = false;
let stopped = false;
let retryTimer = null;
let statsTimer = null;
let lastStats = null;

function setStatus(text) {
  $("status").textContent = text;
  $("note").textContent = text === "Live" ? "" : text;
}

function showOverlay(text, withButton) {
  setStatus(text);
  $("overlay").classList.remove("hidden");
  $("join").classList.toggle("hidden", !withButton);
  $("name").parentElement.classList.toggle("hidden", !withButton);
}

function hideOverlay() {
  $("overlay").classList.add("hidden");
  $("bar").classList.remove("hidden");
}

function setLive(on) {
  $("live").classList.toggle("on", on);
}

// ---------------------------------------------------------------- signaling

function connect() {
  if (stopped) return;
  const proto = location.protocol === "https:" ? "wss" : "ws";
  ws = new WebSocket(`${proto}://${location.host}/ws`);
  ws.onopen = () => {
    ws.send(JSON.stringify({ t: "view", room, key, name: $("name").value }));
  };
  ws.onmessage = (ev) => {
    const msg = JSON.parse(ev.data);
    switch (msg.t) {
      case "welcome":
        ice = msg.ice || [];
        break;
      case "offline":
        closePeer();
        setLive(false);
        showOverlay("The stream is offline. It will start here as soon as it goes live.", false);
        break;
      case "live":
        hideOverlay();
        setStatus("Connecting…");
        startPeer();
        break;
      case "signal":
        onSignal(msg.data);
        break;
      case "kicked":
        stopped = true;
        closePeer();
        showOverlay("The streamer removed you from this stream.", false);
        break;
      case "error":
        stopped = msg.code === "key" || msg.code === "bad" || msg.code === "full";
        closePeer();
        showOverlay(msg.msg || "Something went wrong.", false);
        break;
    }
  };
  ws.onclose = () => {
    closePeer();
    setLive(false);
    if (!stopped) {
      showOverlay("Lost connection to the server. Reconnecting…", false);
      setTimeout(connect, 2000);
    }
  };
}

function sendSignal(data) {
  if (ws && ws.readyState === 1) ws.send(JSON.stringify({ t: "signal", data }));
}

// ---------------------------------------------------------------- WebRTC

function lowLatency(receiver) {
  // Ask for the smallest jitter buffer. Chrome/Edge: jitterBufferTarget
  // (ms) or the older playoutDelayHint (s). Firefox ignores both.
  try { receiver.jitterBufferTarget = 0; } catch {}
  try { receiver.playoutDelayHint = 0; } catch {}
}

function preferH264(transceiver) {
  if (!window.RTCRtpReceiver || !RTCRtpReceiver.getCapabilities || !transceiver.setCodecPreferences) return;
  const caps = RTCRtpReceiver.getCapabilities("video");
  if (!caps) return;
  const rank = (c) => {
    if (c.mimeType.toLowerCase() !== "video/h264") return 9;
    const f = c.sdpFmtpLine || "";
    if (!f.includes("packetization-mode=1")) return 8;
    if (/profile-level-id=64/.test(f)) return 0; // High
    if (/profile-level-id=4d/.test(f)) return 1; // Main
    return 2; // Constrained baseline
  };
  const codecs = caps.codecs
    .filter((c) => c.mimeType.toLowerCase() === "video/h264" || /rtx|red|ulpfec/i.test(c.mimeType))
    .sort((a, b) => rank(a) - rank(b));
  try { transceiver.setCodecPreferences(codecs); } catch (e) { console.warn("setCodecPreferences", e); }
}

async function startPeer() {
  closePeer();
  clearTimeout(retryTimer);
  // ?relay in the link forces the TURN relay (for troubleshooting).
  const relayOnly = new URLSearchParams(location.search).has("relay");
  const peer = new RTCPeerConnection({ iceServers: ice, bundlePolicy: "max-bundle", iceTransportPolicy: relayOnly ? "relay" : "all" });
  pc = peer;
  const vt = peer.addTransceiver("video", { direction: "recvonly" });
  const at = peer.addTransceiver("audio", { direction: "recvonly" });
  preferH264(vt);
  lowLatency(vt.receiver);
  lowLatency(at.receiver);

  const stream = new MediaStream();
  peer.ontrack = (ev) => {
    stream.addTrack(ev.track);
    lowLatency(ev.receiver);
    video.srcObject = stream;
    video.volume = parseFloat($("volume").value);
    video.play().catch(() => {});
  };
  peer.onicecandidate = (ev) => {
    if (ev.candidate) sendSignal({ candidate: ev.candidate.toJSON() });
  };
  peer.onconnectionstatechange = () => {
    if (pc !== peer) return;
    const s = peer.connectionState;
    if (s === "connected") {
      setStatus("Live");
      setLive(true);
    } else if (s === "failed" || s === "disconnected") {
      setLive(false);
      setStatus(s === "failed" ? "Connection failed. Retrying…" : "Connection interrupted…");
      clearTimeout(retryTimer);
      retryTimer = setTimeout(() => { if (pc === peer && !stopped) startPeer(); }, s === "failed" ? 1000 : 5000);
    }
  };

  const offer = await peer.createOffer();
  await peer.setLocalDescription(offer);
  sendSignal({ sdp: { type: offer.type, sdp: offer.sdp } });

  if (!statsTimer) statsTimer = setInterval(updateStats, 1000);
}

async function onSignal(data) {
  if (!pc || !data) return;
  try {
    if (data.sdp && data.sdp.type === "answer") {
      await pc.setRemoteDescription(data.sdp);
    } else if (data.candidate) {
      await pc.addIceCandidate(data.candidate);
    } else if (data.restart) {
      // The streamer's PC restarted its side (e.g. settings changed): reconnect.
      startPeer();
    }
  } catch (e) {
    console.warn("signal", e);
  }
}

function closePeer() {
  if (pc) {
    const p = pc;
    pc = null;
    try { p.close(); } catch {}
  }
}

// ---------------------------------------------------------------- stats

async function updateStats() {
  if (!pc || $("stats").classList.contains("hidden")) return;
  const report = await pc.getStats();
  let v = null, a = null, pair = null;
  report.forEach((s) => {
    if (s.type === "inbound-rtp" && s.kind === "video") v = s;
    if (s.type === "inbound-rtp" && s.kind === "audio") a = s;
    if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded") pair = s;
  });
  const now = performance.now();
  const lines = [];
  if (v) {
    const prev = lastStats;
    const kbps = prev ? ((v.bytesReceived - prev.bytes) * 8) / (now - prev.t) : 0;
    const jb = v.jitterBufferEmittedCount ? (v.jitterBufferDelay / v.jitterBufferEmittedCount) * 1000 : 0;
    lines.push(`Video   ${v.frameWidth || "?"}x${v.frameHeight || "?"} @ ${Math.round(v.framesPerSecond || 0)} fps`);
    lines.push(`Bitrate ${(kbps / 1000).toFixed(1)} Mbps`);
    lines.push(`Lost    ${v.packetsLost || 0} packets, ${v.freezeCount || 0} freezes`);
    lines.push(`Buffer  ${jb.toFixed(0)} ms`);
    lastStats = { bytes: v.bytesReceived, t: now };
  }
  if (pair) {
    lines.push(`Ping    ${((pair.currentRoundTripTime || 0) * 1000).toFixed(0)} ms`);
    const local = report.get(pair.localCandidateId);
    if (local) lines.push(`Route   ${local.candidateType === "relay" ? "relayed (TURN)" : "direct"}`);
  }
  if (a) lines.push(`Audio   ${a.codecId ? "Opus" : "?"}`);
  $("stats").textContent = lines.join("\n");
}

// ---------------------------------------------------------------- UI

function toggleStats() {
  $("stats").classList.toggle("hidden");
  updateStats();
}

function toggleFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen();
  else $("stage").requestFullscreen().catch(() => {});
}

try { $("name").value = localStorage.getItem("ss-name") || ""; } catch {}

$("join").onclick = () => {
  try { localStorage.setItem("ss-name", $("name").value); } catch {}
  showOverlay("Connecting…", false);
  connect();
};
$("volume").oninput = (e) => {
  video.volume = parseFloat(e.target.value);
  video.muted = false;
};
$("statsBtn").onclick = toggleStats;
$("fsBtn").onclick = toggleFullscreen;
video.ondblclick = toggleFullscreen;
document.addEventListener("keydown", (e) => {
  if (e.target.tagName === "INPUT") return;
  if (e.key === "s" || e.key === "S") toggleStats();
  if (e.key === "f" || e.key === "F") toggleFullscreen();
});

if (!room || !key) {
  showOverlay("This link is missing the room or password. Ask the streamer for the full link.", false);
}
