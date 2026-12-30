# HQ ScreenShare (native)

Screen-sharing rooms for Windows 10 (build 20348+) / 11. One host streams; everyone
with the 6-letter room code watches, chats and swaps files. Ships as a single exe
(`dist/HQ ScreenShare.exe`) that needs nothing installed.

## How it works
- **Video/audio/chat/files** go directly between computers (WebRTC, Google's libwebrtc
  via LiveKit's `libwebrtc` crate). Each viewer has its own connection to the host.
- **Signaling** (exchanging connection details) goes through free public MQTT brokers
  (broker.emqx.io, broker.hivemq.com, port 8883), encrypted with a key derived from the
  room code. Nothing else touches a server.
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
  except this app, or any input device.
- **Files**: viewers' uploads are kept in `%TEMP%\hq-screenshare-<pid>-<random>` on the host's PC, whose size the
  host always sees, until the room ends. The folder's `in-use` file stays locked while the app runs; at startup
  the app deletes folders without that lock. The host's own files are read from where they are and never deleted.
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
`--filetest` runs only the file checks (about 10 s).
`HQSS_CODEC=gpu/H264` (or `gpu/AV1`, `video/VP9`) picks the codec under test.
`cargo run --release --example hwtest` checks the GPU encoders on their own.
`cargo run --release --example hdrcheck` shows patches of known brightness and prints the converted
colors (needs a display in HDR mode).
`--cpubench` measures the host's CPU use (`HQSS_WINDOW=title` shares a window; `examples/testpattern`
makes a moving one). `HQSS_DEMO=host` or `join:CODE` opens the window straight into a room.
Set `HQSS_DEBUG=1` for a signaling/connection trace on stderr.

## Source map
- `src/app.rs` – egui UI
- `src/room.rs` – session engine (host + viewer), quality, stats, files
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
- `src/view.rs` – zoom and pan of the stream picture
- `src/protocol.rs` – message formats
