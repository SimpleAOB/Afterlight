# Afterlight Share (live P2P screen sharing)

Live screen sharing from your PC to up to 10–20 friends, who watch in their
browser. It is completely separate from the clip recorder: its own program,
its own folder, its own settings. The recorder's code is not touched, and
deleting this `screenshare` folder removes the feature entirely.

```
screenshare/
  host/     AfterlightShare.exe: captures a monitor, encodes with NVENC, sends to viewers
  server/   Small Docker site for a droplet: viewer page + WebRTC handshake + TURN relay
```

## How it works

- **AfterlightShare.exe** captures the monitor with Windows.Graphics.Capture (the same
  non-injecting API the recorder uses, safe with anti-cheat), scales it on the GPU
  to the resolution you pick, and encodes it once with NVENC (H.264, low-latency,
  no B-frames). System audio is captured with WASAPI loopback and encoded to Opus.
- Each viewer gets a **direct WebRTC connection** to your PC. The same encoded
  frames go to everyone, so 10 viewers cost one encode and 10× the bitrate in
  upload (8 Mbps × 10 = about 80 Mbps).
- The **droplet** only does the handshake (a few kilobytes per viewer) and serves the
  viewer page. Video never goes through it, except for the rare viewer whose network
  blocks direct connections: they go through the TURN relay (coturn) on the droplet.
- Delay is typically 100–250 ms on a direct connection.

## 1. Set up the droplet

Any small droplet works (1 GB RAM is plenty). Ubuntu 24.04 with Docker:

```bash
# on the droplet
curl -fsSL https://get.docker.com | sh
```

Copy the `server` folder to the droplet (from your PC, in PowerShell):

```powershell
scp -r C:\Users\SimpleAOB\Coding\ScreenClipsRecorder\screenshare\server root@YOUR_DROPLET_IP:~/afterlight
```

Then on the droplet:

```bash
cd ~/afterlight
cp .env.example .env
openssl rand -hex 24   # run twice: one for HOST_TOKEN, one for TURN_SECRET
nano .env              # fill in PUBLIC_IP, TURN_HOST, HOST_TOKEN, TURN_SECRET (and SITE_ADDRESS)
docker compose up -d --build
```

**Domain (recommended):** point a domain or a free DuckDNS name at the droplet and
set `SITE_ADDRESS=live.yourdomain.com` and `TURN_HOST=live.yourdomain.com`. Caddy
then gets an HTTPS certificate by itself. Without a domain, leave
`SITE_ADDRESS=:80` and set `TURN_HOST` to the droplet's IP; it works over plain HTTP.

**Firewall** (DigitalOcean cloud firewall or `ufw`), inbound:

| Port | Protocol | For |
| --- | --- | --- |
| 80, 443 | TCP | Viewer page and handshake |
| 443 | UDP | HTTP/3 (optional) |
| 3478 | TCP + UDP | STUN/TURN |
| 49160–49260 | UDP | TURN relay |

Check it: `https://live.yourdomain.com/healthz` (or `http://IP/healthz`) should say `ok`.

## 1b. Or deploy from GitHub to a Docker Swarm panel

`.github/workflows/afterlight-server.yml` (at the repository root) builds
`screenshare/server` and pushes it to GitHub Container Registry whenever a push to
`main` changes that folder (or when you run it by hand from the Actions tab):

```
ghcr.io/simpleaob/afterlight-signal:latest      newest build from main
ghcr.io/simpleaob/afterlight-signal:sha-1a2b3c4  one per commit, for rollbacks
```

The image is amd64 + arm64 and needs no setup beyond pushing: the workflow logs in
with the repository's built-in `GITHUB_TOKEN`. New ghcr packages start **private**:
either make it public (GitHub > your profile > Packages > afterlight-signal >
Package settings > Change visibility), or give the Swarm panel a registry login for
`ghcr.io` with a personal access token that has `read:packages`.

Then deploy `server/stack.yml` in the panel and set `HOST_TOKEN`, `TURN_SECRET`,
`TURN_HOST` and `PUBLIC_IP` as environment variables. It runs:

- `signal` (the image above) on port 8080. Route your domain to it with the panel's
  reverse proxy, with WebSocket upgrades allowed on `/ws`. Keep it at **1 replica**:
  rooms are kept in memory.
- `coturn` on the node's host network, because Swarm's routing mesh would break the
  UDP relay. Open 3478 TCP+UDP and 49160–49260 UDP on that node.

Caddy is not part of the stack; the panel's proxy does HTTPS.

## 2. Build AfterlightShare.exe

```powershell
cd C:\Users\SimpleAOB\Coding\ScreenClipsRecorder\screenshare\host
cargo build --release
target\release\AfterlightShare.exe
```

No extra tools are needed beyond the Rust MSVC toolchain you already use for the
recorder. Nothing in C is compiled: WebRTC encryption uses Windows' own crypto and
the Opus encoder is pure Rust.

## 3. Go live

1. Open Afterlight Share. Under **Connection**, enter the server (`https://live.yourdomain.com`
   or `http://IP`) and the **host token** (`HOST_TOKEN` from `.env`).
2. Pick quality, then **Go live**.
3. **Copy** the share link and send it to your friends. The password is part of the
   link (after `#`), so only people with the link can watch. **Make a new link**
   changes the password and removes everyone who has the old one.

Closing the window keeps the stream running in the tray (the tray icon turns red
while live). Right-click the tray icon to stop or quit.

### Quality settings

| Setting | What it does |
| --- | --- |
| Resolution | Native, 1440p, 1080p, 900p, 720p, 540p. Scaled on the GPU, keeps aspect ratio. |
| Frame rate | 30 or 60 fps. |
| Bitrate | 1–30 Mbps. Changes apply instantly while live. The hint under it shows a good range and the upload you need. |
| Encoder | Fastest (lowest delay, default), Balanced, Best quality (NVENC's speed/quality setting). |
| Keyframes | Auto sends a keyframe only when a viewer joins or loses packets (best quality). An interval helps if a viewer's picture smears after packet loss. |
| Monitor | Which display to share. |
| System audio | On/off and Opus bitrate. Your mic is not included. |

Changing resolution, frame rate, encoder, monitor or audio while live restarts the
encoder; viewers stay connected and see a short pause. Changing the server, room,
password, viewer limit or UDP port reconnects everyone.

Viewers can press **S** for stats (resolution, fps, bitrate, ping, buffer, direct or relayed)
and **F** for fullscreen.

## Troubleshooting

- **A viewer is stuck on "Connecting…"**: their network and yours could not connect
  directly and the TURN relay didn't help either. Set a fixed **UDP port** under
  Connection (e.g. 50000) and forward that UDP port to your PC on your router.
- **Force the relay** to test it: add `?relay` before the `#` in the link,
  e.g. `https://live.example.com/watch/live?relay#password`.
- **Logs**: `%LOCALAPPDATA%\AfterlightShare\log.txt`. Droplet: `docker compose logs -f`.
- Chrome and Edge give the lowest delay. Firefox works but buffers a little more.

## Removing it

1. Delete the `screenshare` folder.
2. Delete `%LOCALAPPDATA%\AfterlightShare` (settings and log).

Coming from the old ScreenShare build: the first start of AfterlightShare.exe renames
`%LOCALAPPDATA%\ScreenShare` to `%LOCALAPPDATA%\AfterlightShare`, so settings carry over.
3. On the droplet: `docker compose down -v` (or destroy the droplet).

The recorder is unaffected by all three.

## Testing without Windows

On Linux/macOS the host builds as a headless test sender that streams an H.264 file
and a test tone through the same network code:

```bash
cd server && npm install && HOST_TOKEN=testtoken1234567890 node server.js
ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -t 6 -c:v libx264 -g 30 -bf 0 \
  -x264-params aud=1 -bsf:v h264_mp4toannexb -f h264 clip.h264
cd host && cargo run -- --server http://127.0.0.1:8080 --token testtoken1234567890 \
  --room test --key testpass --h264 ../clip.h264
# open http://127.0.0.1:8080/watch/test#testpass
```
