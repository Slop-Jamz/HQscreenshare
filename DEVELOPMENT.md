# HQ ScreenShare (native)

Screen-sharing rooms for Windows 10 (build 20348+) / 11. One person streams, the host or someone they give a turn; people
the host lets in with the 6-letter room code watch, chat and swap files. Ships as a single exe
(`dist/HQ ScreenShare.exe`) that needs nothing installed.

## How it works
- **Video/audio/chat/files** go directly between computers (WebRTC, Google's libwebrtc
  via LiveKit's `libwebrtc` crate). Each viewer has its own connection to the host.
- **Streaming by a viewer**: the host gives them a turn (`Turn`), the room itself stays with the host. When they start
  (`Live`), the host stops its own stream and tells them who watches (`Watchers`, by connection id). They open a second
  connection to each of those ("cast"; the host is one too) that carries only picture and sound. Its details (`Rtc`) are
  passed on by the host, which fills in the sender. So streamer and watchers see each other's IP address. The turn
  outlives a lost connection to the host by 30 seconds. Versions up to 0.6.0 (`cast` 0 in `Hello`) can't stream or
  watch a viewer's stream, and get a chat line about it.
- **Signaling** (exchanging connection details) goes through free public MQTT brokers
  (broker.emqx.io, broker.hivemq.com, port 8883), encrypted with a key derived from the
  room code. Nothing else touches a server.
- **Getting in**: the room code is short enough to be worked out from the public brokers, so it only gets someone to
  the door. Viewer and host swap one-time keys (`join`, `hi`; X25519), and everything after that is sealed for the two
  of them (`sec`). Each app has a lasting key (Ed25519) that it signs this exchange with. The host is asked about
  unknown keys, and connection details (IP addresses) are sent only after a yes. Friends are recognised by key, never by
  name; viewers remember each room's host the same way and refuse anyone else who answers for that code. The first
  time, the host that answers is trusted. Versions up to 0.5.0 have no keys: the host is asked every time, and their
  messages are protected by the room code only.
- **Reconnecting**: a viewer whose connection breaks without the host's goodbye (`End`, `Kicked`) starts over with a new
  connection for up to 5 minutes, with the same `run` id so the host replaces the old one quietly.
- **What is kept** in `%APPDATA%\HQ ScreenShare`: `settings.json`, `my-key`, `people.json` (friends and known hosts)
  and `room.json` (the last room's code and chat, text only). A new room replaces the last one.
- **GPU encoding**: H.264 or AV1 on the graphics card via Windows Media Foundation
  (NVIDIA/AMD/Intel drivers include the encoders). `src/hwenc.rs` encodes; frames go to
  libwebrtc's pass-through ("pre-encoded") source. CPU codecs (VP9/H.264/AV1/VP8) remain.
- **HDR**: when the shared display is in HDR mode, frames are captured in full range and
  converted to SDR on the host's graphics card, so every viewer gets normal colors. Text and
  ordinary windows keep their exact colors; highlights are compressed only while they are on
  screen. The host can turn it off or adjust the brightness in the toolbar.
- **Zoom**: viewers scroll over the stream to zoom in and drag to move around. It happens only in
  their own window; the stream arrives in the resolution the host picked either way.
- **Pop-out**: viewers can put the stream in its own always-on-top window. It is a deferred egui viewport, so it
  repaints by itself: a minimized main window is only repainted about 10 times a second. While it is open, new
  pictures repaint only the pop-out (`Shared.repaint(true)`), other changes both windows.
- **Audio** can be one program only (Windows process-loopback capture), all system audio
  except this app and the programs left out (Discord by default), or any input device. Windows can leave out just one
  program with everything it started. This app is silent while it streams, so that one can be Discord. With more
  running, the app records every other program by itself and mixes them. It looks again every 2 seconds.
- **Files**: viewers' uploads are kept in `%TEMP%\hq-screenshare-<pid>-<random>` on the host's PC, whose size the
  host always sees, until the room ends. The folder's `in-use` file stays locked while the app runs; at startup
  the app deletes folders without that lock. The files themselves are opened delete-on-close, so Windows removes them
  even when the app is killed. The host's own files are read from where they are and never deleted.
  Downloads are named `.part` until complete. The receiver confirms what it has written (`Ack`) so a slow
  disk can't fill the memory. Versions up to 0.3.0 don't confirm; new messages must stay optional.
- **Updates**: at startup the app reads the latest release of Slop-Jamz/HQscreenshare and offers a
  newer version on the start screen. Updates must be signed with the developer's key
  (`update-key.pub` is the public half); the app swaps its own exe and restarts.

## Build
Needs Rust (stable, MSVC) and the VS Build Tools. `cargo build --release`.
The C runtime is linked statically (`.cargo/config.toml`), matching libwebrtc's `/MT`.

## Release
`release.ps1` builds, tests and signs (it needs the private signing key); `-Publish` puts it on GitHub. The source goes up with it (`publish-source.ps1`).
`HQSS_UPDATE_URL` points the updater at a test server.

## Test
`hq-screenshare.exe --selftest` runs a host and a viewer in one process over the real
brokers and checks join, chat, video, file transfer and room end; writes `selftest.txt`.
`--filetest` runs only the file checks (about 10 s), `--peopletest` only getting in, kicking, reconnecting and reopening
(about 90 s), `--swaptest` only streaming by viewers and the programs left out (about 90 s). `--oldtest EXE` checks this version against an older exe, in both roles.
`--windowtest` resizes and minimizes a shared window many times (about 60 s).
`HQSS_CODEC=gpu/H264` (or `gpu/AV1`, `video/VP9`) picks the codec under test.
`cargo run --release --example hwtest` checks the GPU encoders on their own.
`cargo run --release --example hdrcheck` shows patches of known brightness and prints the converted
colors (needs a display in HDR mode).
`--cpubench` measures the host's CPU use (`HQSS_WINDOW=title` shares a window; `examples/testpattern`
makes a moving one). `HQSS_DEMO=host` or `join:CODE` opens the window straight into a room.
`HQSS_DATA=folder` keeps settings, keys and friends there instead, so two copies can be two people. `HQSS_BUTTONS=1`
keeps the pop-out's buttons visible.
Set `HQSS_DEBUG=1` for a signaling/connection trace on stderr.

## Source map
- `src/app.rs` – egui UI
- `src/room.rs` – session engine (host + viewer), quality, stats, files
- `src/people.rs` – keys, sealed messages, remembered friends and hosts, the last room
- `src/files.rs` – sending files, safe names, disk space, the upload folder and its cleanup
- `src/signaling.rs` – encrypted MQTT signaling
- `src/video.rs` – screen/window capture (+ GPU encode feed)
- `src/wgc.rs` – window and HDR screen capture (Windows.Graphics.Capture; libwebrtc is the fallback)
- `src/hdr.rs` – HDR detection and HDR → SDR conversion (GPU shader)
- `src/hwenc.rs` – Media Foundation hardware encoder
- `src/audio.rs` – per-app / system / device audio capture
- `src/playback.rs` – viewer audio output
- `src/update.rs` – signed self-updates from GitHub releases (`examples/sign.rs` signs them)
- `src/screen.rs` – the stream picture for viewers, and the pop-out window
- `src/win.rs` – window place and transparency for the pop-out
- `src/view.rs` – zoom and pan of the stream picture
- `src/protocol.rs` – message formats
