# Afterlight Share (live P2P screen sharing)

Live screen sharing from your PC to up to 10–20 friends, who watch in their
browser. It is completely separate from the clip recorder: its own program,
its own folder, its own settings. The recorder's code is not touched, and
deleting this `screenshare` folder removes the feature entirely.

```
screenshare/
  host/     AfterlightShare.exe: captures a monitor, encodes on the GPU, sends to viewers
  server/   The relay: viewer page + WebRTC handshake (Docker, env vars only)
```

## How it works

- **AfterlightShare.exe** captures the monitor with Windows.Graphics.Capture (the same
  non-injecting API the recorder uses, safe with anti-cheat), scales it on the GPU
  to the resolution you pick, and encodes it once on the GPU (H.264, low-latency,
  no B-frames). System audio is captured with WASAPI loopback and encoded to Opus.
- Each viewer gets a **direct WebRTC connection** to your PC. The same encoded
  frames go to everyone, so 10 viewers cost one encode and 10× the bitrate in
  upload (8 Mbps × 10 = about 80 Mbps).
- The **relay server** only does the handshake (a few kilobytes per viewer) and serves the
  viewer page. Video never goes through it. There is no TURN fallback, so a viewer whose
  network blocks direct connections can't watch unless you forward a UDP port (see
  Troubleshooting).
- **Anyone can host** on the relay: no token. A room belongs to the PC that opened it
  first (the app keeps a hidden owner secret), and stays reserved for it for 10 minutes
  after it goes offline, so nobody else can take over a friend's link.
- Delay is typically 100–250 ms on a direct connection.

## 1. Deploy the relay

The relay is one container, configured with environment variables only (all
optional). Nothing is built or mounted on the server: both files below pull the
published image, and your hosting panel handles domains, HTTPS and routing.

### The image

`.github/workflows/afterlight-server.yml` (at the repository root) builds
`screenshare/server` and pushes it to GitHub Container Registry whenever a push to
`main` changes that folder, when you push a version tag (the same `v1.2.3` tag that
releases the app, see the main README), or when you run it by hand from the Actions tab:

```
ghcr.io/simpleaob/afterlight-signal:latest       newest build from main
ghcr.io/simpleaob/afterlight-signal:sha-1a2b3c4  one per commit, for rollbacks
ghcr.io/simpleaob/afterlight-signal:1.2.3        a release
ghcr.io/simpleaob/afterlight-signal:1.2          newest 1.2.x release
ghcr.io/simpleaob/afterlight-signal:stable       newest release (not pre-releases)
```

It is amd64 + arm64. New ghcr packages start **private**: either make it public
(GitHub > your profile > Packages > afterlight-signal > Package settings > Change
visibility), or give the panel a registry login for `ghcr.io` with a personal access
token that has `read:packages`.

### Environment variables

| Variable | Default | What it is |
| --- | --- | --- |
| `MAX_VIEWERS` | `10` | Most viewers per stream |
| `MAX_ROOMS` | `20` | Most streams at once |
| `STUN_SERVERS` | Google + Cloudflare STUN | Comma-separated STUN URLs, empty for none |
| `SIGNAL_PORT` | `8080` | Port the relay is published on (Compose only) |
| `IMAGE_TAG` | `latest` | `stable`, a release like `1.2.3`, or a build like `sha-1a2b3c4` |
| `PUBLIC_URL` | from the request | Site address for link previews, e.g. `https://afterlight.simpleaob.com` |
| `DOWNLOAD_URL` | latest GitHub release | Where the landing page's Download button goes |
| `REPO_URL` | `https://github.com/SimpleAOB/Afterlight` | The landing page's GitHub links |

`.env.example` lists the same variables.

### Landing page and link previews

`/` is a short page about Afterlight with a Download button. Watch links
(`/<name>/<room>`, or the older `/watch/<room>`) get a link preview in Discord and
other chats: "<name> is live"
with a LIVE image while the stream is on, or a plain card when it isn't. The
password after `#` never reaches the server, so it is never in a preview.

While live, Afterlight sends the relay a still of the stream 30 seconds in, then
every 5 minutes. The relay crops it to 1200x630, puts the LIVE card on top and
uses it as the preview image (`/live/<room>.jpg`, only while the stream is on).
Anyone who knows the room name can load it, so it can be turned off on the Share
page (**Frame in link previews**).

The preview can't play the stream itself. Discord only plays video files it can
download and cache, or players from sites it allows (YouTube, Twitch and a few
others), so a live WebRTC stream can't run inside the embed. Discord also caches
a preview for a while, so a link posted while you're offline may keep showing
"not live" in that message.

### Docker Compose

Paste `server/docker-compose.yml` into the panel (or copy just that file to the
server), set any variables you want to change, and start it.

### Docker Swarm

Deploy `server/stack.yml` in the panel with the same variables.

### Either way

`signal` listens on port 8080 (published on `SIGNAL_PORT` with Compose). Route your
domain to it with the panel's proxy, with WebSocket upgrades allowed on `/ws`. Keep
it at **1 replica**: rooms are kept in memory.

Check it: `https://live.yourdomain.com/healthz` should say `ok`.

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

1. Open Afterlight Share. Under **Connection**, enter the server (`https://live.yourdomain.com`).
   The room name is random to start with; change it if you like. If someone else is
   already using that name, you'll see "Room name taken".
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
| Encoder | Fastest (lowest delay, default), Balanced, Best quality (the encoder's speed/quality setting). |
| Keyframes | Auto sends a keyframe only when a viewer joins or loses packets (best quality). An interval helps if a viewer's picture smears after packet loss. |
| Monitor | Which display to share. |
| System audio | On/off and Opus bitrate. Your mic is not included. |

Changing resolution, frame rate, encoder, monitor or audio while live restarts the
encoder; viewers stay connected and see a short pause. Changing the server, room,
password, viewer limit or UDP port reconnects everyone.

Viewers can press **S** for stats (resolution, fps, bitrate, ping, buffer)
and **F** for fullscreen.

## Troubleshooting

- **A viewer is stuck on "Connecting…"**: their network and yours could not connect
  directly. Set a fixed **UDP port** under Connection (e.g. 50000) and forward that
  UDP port to your PC on your router.
- **Logs**: `%LOCALAPPDATA%\AfterlightShare\log.txt`. Server: `docker compose logs -f`.
- Chrome and Edge give the lowest delay. Firefox works but buffers a little more.

## Removing it

1. Delete the `screenshare` folder.
2. Delete `%LOCALAPPDATA%\AfterlightShare` (settings and log).
3. On the server: remove the stack (`docker compose down`).

The recorder is unaffected by all three.

Coming from the old ScreenShare build: the first start of AfterlightShare.exe renames
`%LOCALAPPDATA%\ScreenShare` to `%LOCALAPPDATA%\AfterlightShare`, so settings carry over.

## Testing without Windows

On Linux/macOS the host builds as a headless test sender that streams an H.264 file
and a test tone through the same network code:

```bash
cd server && npm install && node server.js
ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -t 6 -c:v libx264 -g 30 -bf 0 \
  -x264-params aud=1 -bsf:v h264_mp4toannexb -f h264 clip.h264
cd host && cargo run -- --server http://127.0.0.1:8080 \
  --room test --key testpass --h264 ../clip.h264
# open http://127.0.0.1:8080/watch/test#testpass
```
