# Afterlight

Instant replay and live screen share for Windows. It sits in the tray and stays out of your
games' way. Press **F7** and the last 30 seconds are saved.

**[Download for Windows](https://github.com/SimpleAOB/Afterlight/releases/latest/download/Afterlight-Setup.exe)** · [Website](https://afterlight.simpleaob.com) · [All releases](https://github.com/SimpleAOB/Afterlight/releases)

![Clips sorted by game](docs/screenshots/games.jpg)

- **F7 saves the last 30 seconds.** Game sound, mic and voice chat mixed into one track, ready to paste into Discord, and each on its own track too.
- **Safe with anti-cheat.** Uses Windows' own screen capture. Nothing is injected into games.
- **Sorted by game.** Every clip is tagged with the game you were playing, with real cover art.
- **Trim and shrink.** Cut a clip in place without re-encoding, or fit it under Discord's 10 MB.
- **Go live.** Friends watch your screen in their browser over a direct connection. No account needed.
- **Small files.** Clips are re-encoded to AV1 in the background at about half the size.

| | |
| --- | --- |
| ![A game's clips](docs/screenshots/clips.jpg) | ![Trim a clip](docs/screenshots/trim.jpg) |
| Every clip from one game, newest first | Trim without re-encoding |

<p align="center"><img src="docs/screenshots/share.jpg" alt="Live screen share" width="520"></p>

Needs Windows 10 (1903+) or 11. Best with a GPU that has a hardware H.264 encoder (without one, Afterlight
records on the CPU and says so). With several GPUs, the one with the most video memory is used.

**No yellow border.** On Windows 10, where Windows won't hide it, Afterlight captures with Desktop
Duplication instead. If that's unavailable (e.g. the monitor is on a different GPU), the border shows.

## Why it's light

- **Capture:** Windows.Graphics.Capture (the same API Discord uses). Nothing is injected
  into games, so it's safe with anti-cheat.
- **No CPU copies of frames:** the captured frame is a GPU texture. The GPU's video engine
  converts it to NV12, and the GPU's hardware encoder (through Media Foundation) compresses it.
- **Fixed 60 fps pacing, drop instead of block:** if the encoder is busy, a frame is skipped.
  The game never waits on the recorder.
- **Replay buffer of compressed packets in RAM** (about 100 MB for 30 s at 1440p). Saving a
  clip is a remux with no re-encode, so it takes well under a second.
- Audio: WASAPI loopback, mic and voice chat apps (process loopback), kept as 48 kHz PCM on one
  clock and encoded to AAC when a clip is saved.

## Clip history

Double-click the tray icon (or pick **Clip history** in its menu) to browse your clips.
It opens on a "Pick a game" screen of poster tiles. Pick one to see that game's clips,
sortable by date, game, length or size. Right-click a clip to play, trim, fit to size, rename (F2),
copy the file (paste it into Discord or a folder), copy its path, show it in Explorer, or
delete it (it goes to the Recycle Bin).

**Play** opens the clip in the window, with sound (Space plays/pauses, arrows seek 5 s,
Page Up/Down for the previous/next clip); "Open in default player" is still in the menu.
**Trim** shows a timeline of frames: drag the start/end handles (the video follows) or click
the timeline to scrub, and play the selection to check it. It trims without re-encoding, so
it is instant and lossless; the start snaps to a keyframe (every 1 s).

**Rename** (F2) renames the file itself. The clip keeps its game and recording date, and
the card shows the new name.

## One app, two processes

Everything is one `Afterlight.exe`:

- **The tray app** (started normally): the replay buffer, the hotkey and the screen share.
  Its menu has Save, Go live / Stop sharing, Copy share link, Open Afterlight, Clips folder,
  Settings and Exit. The icon turns red while you're live.
- **The window** (`Afterlight.exe --window`, opened from the tray, or by starting
  Afterlight again while it runs): a left rail with **Clips**, **Share** and **Settings**
  (Ctrl+1/2/3). It's Tauri (Rust plus the web UI in `web/`), runs as its own process and
  exits when closed, so it costs nothing while you play and can't stop a recording.

The window drives the share in the tray process over a local named pipe (`src/ipc.rs`).

## Share

Live P2P screen sharing to up to 20 friends, who watch in their browser. Go live from the
Share page or the tray menu; copy the link from either. It captures the chosen monitor with
the same non-injecting capture, encodes once on the GPU (H.264) plus Opus audio, and sends
it to each viewer over a direct WebRTC connection. The relay in `screenshare/server` only
does the handshake and serves the viewer page (see `screenshare/README.md` to deploy it).
Settings live in `%LOCALAPPDATA%\Afterlight\share.json` (copied once from the old
`AfterlightShare` folder, so existing links keep working).

**Smaller clips:** after each save the recorder re-encodes the clip to AV1 on the GPU's own
encoder, at background priority, and keeps the original only if that fails. About half the
size. Turn it off under Settings > Shrink clips with AV1. GPUs without an AV1 encoder have it
off by default; turned on, it encodes on the CPU (rav1e, half the cores, background priority)
and waits while a game is running. Settings shows the encoders in use and the space saved.

**Game tags:** when you press F7 the recorder notes which app is in front (it only asks
Windows for the foreground window's process, nothing is injected) and stores
the game name, length and resolution in `%LOCALAPPDATA%\Afterlight\clips.json`
(one file for all clips; older `.json` files next to clips are moved into it).
Clips saved before this show up as "Untagged". Right-click a game tile to rename it.

**After a game closes:** if you saved clips while a fullscreen app (usually a game) was in
front, the window opens on that session's clips when the app exits. The recorder only waits
on the process handle, nothing is injected. Turn it off in Settings ("Show clips when a game
closes").

**Posters:** taken from Steam's own library art on this PC when the game is from Steam.
For other games, add a free [SteamGridDB](https://www.steamgriddb.com/profile/preferences/api)
API key under Settings and each poster is downloaded once and cached. Or right-click a
tile and choose your own image.

Cached thumbnails, posters and window settings live in `%LOCALAPPDATA%\Afterlight`.

## Coming from Screen Clips Recorder

Afterlight used to be called Screen Clips Recorder. The first time `Afterlight.exe` starts, it renames the old folders so nothing is lost:

| Old | New |
| --- | --- |
| `%LOCALAPPDATA%\ScreenClipsRecorder` | `%LOCALAPPDATA%\Afterlight` (settings, clips.json, thumbnails, log) |
| `%USERPROFILE%\Videos\ScreenClips` | `%USERPROFILE%\Videos\Afterlight` |
| Start with Windows entry `ScreenClipsRecorder` | `Afterlight`, pointing at `Afterlight.exe` |

Exit the old `ScreenClipsRecorder.exe` from the tray first, so none of its files are in use.
If a folder can't be renamed it is left where it is: app data is copied instead, and the clips
folder keeps being used from its old place until a later start can move it.

## Settings

Tray menu > **Settings…** (or Settings in Clip History):

- **System audio / Voice chat / Microphone volume**, 0 to 400%. Over 100% boosts a quiet source.
- **Mic in clips / Voice chat in clips** (on by default): whether the mix has them. Each is
  always on its own track too, and the player's Mic and Voice chat buttons change it per clip
  (the mix is rebuilt from the separate tracks; video is copied).
- **Remove mic noise** (off by default): RNNoise on the mic when a clip is saved, at background
  priority (about 0.15 s of one core per 30 s).
- **Make saved clips the same loudness** (on by default, -14 LUFS). When a clip is saved its
  mixed audio is measured (ITU-R BS.1770 integrated loudness), given one gain for the whole
  clip, and passed through a look-ahead limiter that keeps peaks under about -1 dBTP. It is
  done from PCM kept alongside the replay buffer (~20 MB for 30 s) and encoded once, so it costs a
  few milliseconds per save and nothing while recording.
- **Clip length**, 5 s to 2 min (30 s by default). The replay buffer lives in RAM, so the
  window shows roughly how much a length needs at your screen size (about 120 MB for 30 s
  at 1440p, about 1 GB for 2 min at 4K). A longer setting fills up from the moment it's saved.
- **Save clip hotkey** (F7 by default). Click it and press the new key or combination.
- **Start with Windows** (adds the app to your sign-in startup list).

They are saved in `%LOCALAPPDATA%\Afterlight\settings.json` and the running tray app
picks them up right away.

## Build

Requires Rust (MSVC toolchain) and [NASM](https://www.nasm.us/) (for rav1e's assembly; `winget install NASM.NASM`)
on Windows 10 1903+ / Windows 11.

```
cargo build --release
target\release\Afterlight.exe
```

Self-test without the hotkey (records 35 s, saves one clip, writes stats to the log, exits):

```
target\release\Afterlight.exe --test-clip 35
```

Log: `%LOCALAPPDATA%\Afterlight\log.txt`

## Releases

Push a version tag and GitHub builds everything:

```
git tag v0.2.0
git push origin v0.2.0
```

- `.github/workflows/release.yml` builds `Afterlight-Setup.exe` (an NSIS installer that
  installs for the current user, no admin needed) and the plain `Afterlight.exe`, and
  publishes them as a GitHub Release. The version comes from the tag, so there is no
  need to edit `Cargo.toml` first. A tag with a dash (`v0.2.0-beta.1`) is a pre-release.
- `.github/workflows/afterlight-server.yml` publishes the relay image as
  `ghcr.io/simpleaob/afterlight-signal:0.2.0` (plus `:0.2` and `:stable`).

To build the installer locally: `npx @tauri-apps/cli@2 build` (output in
`target\release\bundle\nsis`). To get an installer from CI without releasing, run
the release workflow by hand from the Actions tab and download it from the run.

The exe isn't code-signed, so Windows SmartScreen shows "Windows protected your PC" the
first time; click **More info > Run anyway**.

### Auto-update

Installed copies check `releases/latest/download/latest.json` a minute after start and
every 6 hours. A newer version shows one notification; clicking it (or **Update to x**
in the tray menu) downloads the installer, checks its signature, closes Afterlight and
installs it, then starts it again. Builds run from `target\` only check from the menu.

One-time setup:

1. `npx @tauri-apps/cli@2 signer generate -w %USERPROFILE%\.tauri\afterlight.key`
   (keep the `.key` file private and backed up; losing it means no more auto-updates).
2. Paste the contents of `afterlight.key.pub` into `updater.pub` and commit it.
3. In the repo's **Settings > Secrets and variables > Actions**, add
   `TAURI_SIGNING_PRIVATE_KEY` (the contents of `afterlight.key`) and, if you set one,
   `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.

Without the secret, releases still build but skip `latest.json`. Pre-releases aren't
offered as updates.

## Other settings

Clip length, FPS and bitrate are still in `src/config.rs`.

## Layout

| File | Role |
| --- | --- |
| `capture.rs` | WGC monitor capture into a GPU texture |
| `dupl.rs` | Windows 10 capture (Desktop Duplication, no border), draws the pointer |
| `video.rs` | 60 fps pacing, GPU BGRA to NV12, feeds the encoder |
| `video_encoder.rs` | H.264 encoder through Media Foundation (hardware, else Windows' CPU encoder) |
| `audio.rs` | System, mic and voice chat capture into PCM; AAC encoder |
| `tracks.rs` | The four audio tracks: voice chat apps, mixing |
| `denoise.rs` | Mic noise removal (RNNoise) on saved clips |
| `mp4meta.rs` | Marks the mix as the track to play and names the audio tracks |
| `replay.rs` | The 30 s ring buffer: video packets and each source's PCM |
| `clip_writer.rs` | Remuxes a buffer snapshot to MP4, encodes its audio tracks |
| `game_tag.rs` | Finds the foreground game when a clip is saved |
| `ui/` | The window's Rust side (Tauri commands): library, posters, crop, settings |
| `share/` | Screen share: capture/encode (`win/`), WebRTC and signaling (`live/`) |
| `ipc.rs` | Named pipe between the window and the tray app |
| `../web/` | The window's web UI: `app.js` (Clips, Settings), `share.js` (Share) |
| `session_watch.rs` | Opens the session's clips when the fullscreen game closes |
| `shrink.rs` | Background AV1 re-encode of saved clips (hardware encoder) |
| `shrink_cpu.rs` | The same on the CPU (rav1e) for GPUs without AV1; pauses for games |
| `encoders.rs` | Encoders in use and space saved, for Settings |
| `sidecar.rs` | clips.json: game, length and resolution of each clip |
| `user_settings.rs` | Volumes, loudness target, hotkey, start with Windows |
| `loudness.rs` | LUFS measurement, normalization and peak limiter for saved clips |
| `brand.rs` | App name, data and clips folders, the one-time move from the old names |
| `main.rs` | Tray icon and menu, hotkey, startup, `--window` |
