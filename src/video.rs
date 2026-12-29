//! Screen / window capture for the host (Chrome's desktop capturer inside
//! libwebrtc, or src/wgc.rs), feeding a NativeVideoSource. Also produces a small RGBA preview.
use libwebrtc::desktop_capturer::{CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions};
use libwebrtc::native::yuv_helper;
use libwebrtc::prelude::*;
use libwebrtc::video_source::native::NativeVideoSource;
use crate::hwenc::{GpuCodec, HwEncoder};
use crate::hdr;
use crate::wgc::{Grabber, Hdr, Target};
use libwebrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct VideoChoice {
    pub window: bool,
    pub id: u64,
    pub title: String,
}

impl VideoChoice {
    pub fn label(&self) -> String {
        if self.window { format!("Window: {}", self.title) } else { format!("Screen: {}", if self.title.is_empty() { format!("#{}", self.id) } else { self.title.clone() }) }
    }
}

fn kind(window: bool) -> DesktopCaptureSourceType {
    if window { DesktopCaptureSourceType::Window } else { DesktopCaptureSourceType::Screen }
}

pub fn list_sources() -> Vec<VideoChoice> {
    let mut out = Vec::new();
    for window in [false, true] {
        let Some(c) = DesktopCapturer::new(DesktopCapturerOptions::new(kind(window))) else { continue };
        for (i, s) in c.get_source_list().into_iter().enumerate() {
            let title = s.title();
            if window && title.trim().is_empty() { continue; }
            out.push(VideoChoice { window, id: s.id(), title: if !window && title.is_empty() { format!("Display {}", i + 1) } else { title } });
        }
    }
    out
}

/// Latest preview image (RGBA), refreshed a few times per second.
#[derive(Default)]
pub struct Preview {
    /// Full captured size (what the encoder receives).
    pub src_width: u32,
    pub src_height: u32,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub seq: u64,
}

/// Debug counters: time spent converting/encoding, and frames the capturer produced.
static OURS_US: AtomicU32 = AtomicU32::new(0);
static DELIVERED: AtomicU32 = AtomicU32::new(0);
/// Window capture: how many of those were new pictures (the rest repeat the last one).
static FRESH: AtomicU32 = AtomicU32::new(0);
/// GPU path: skipped by a busy encoder, encoded, refused by WebRTC, keyframes, keyframe requests.
static GPU_COUNTS: [AtomicU32; 5] = [const { AtomicU32::new(0) }; 5];
fn count(i: usize) { GPU_COUNTS[i].fetch_add(1, Ordering::Relaxed); }

/// Live capture settings the room can change while sharing.
#[derive(Default)]
pub struct CaptureCfg {
    pub fps: AtomicU32,
    /// 0 = native. Only used by the GPU path (libwebrtc scales the software path).
    pub max_height: AtomicU32,
    /// Upper bound for the GPU encoder's bitrate, in bits per second.
    pub max_bps: AtomicU32,
    /// Turn HDR pictures into SDR: 0 = off, otherwise the brightness in percent.
    pub hdr_to_sdr: AtomicU32,
    /// Set by the capture thread while it is converting HDR.
    pub hdr_active: AtomicBool,
}

/// What produces the pictures. Windows use Windows.Graphics.Capture, with libwebrtc's
/// capturer as the fallback. Screens use libwebrtc's, except in HDR mode.
enum Capturer { Wgc(Grabber), Rtc(DesktopCapturer) }

/// The display's HDR state, if the picture should be converted.
fn hdr_state(choice: &VideoChoice, cfg: &CaptureCfg) -> Option<Hdr> {
    let gain = cfg.hdr_to_sdr.load(Ordering::Relaxed);
    if gain == 0 { return None; }
    let mon = if choice.window { hdr::window_monitor(choice.id as isize) } else { hdr::screen_monitor(choice.id)? };
    Some(Hdr { white: hdr::sdr_white(mon)?, gain: gain as f32 / 100.0 })
}

/// Windows.Graphics.Capture for this choice, or None where libwebrtc should do it.
fn open_wgc(choice: &VideoChoice, hdr: Option<Hdr>) -> Option<Grabber> {
    let target = if choice.window { Target::Window(choice.id as isize) } else { hdr?; Target::Screen(hdr::screen_monitor(choice.id)?) };
    let open = |hdr| Grabber::new(target, hdr).map_err(|e| crate::room::trace(&format!("graphics capture ({hdr:?}) unavailable: {e}"))).ok();
    open(hdr).or_else(|| if choice.window && hdr.is_some() { open(None) } else { None })
}

/// Where captured frames go.
#[derive(Clone)]
pub enum VideoSink {
    /// Raw frames; libwebrtc encodes them in software.
    Raw(NativeVideoSource),
    /// Frames are encoded on the GPU and passed through to a pre-encoded source.
    Gpu { src: NativeVideoSource, codec: GpuCodec, encoder_name: Arc<Mutex<String>> },
}

/// GPU encoding state that lives on the capture thread.
struct GpuState {
    src: NativeVideoSource,
    codec: GpuCodec,
    encoder_name: Arc<Mutex<String>>,
    enc: Option<HwEncoder>,
    nv12: Vec<u8>,
    pending_key: bool,
    webrtc_bps: Option<u32>,
    bps_set: u32,
}

/// The size to encode: `max_h` is the host's choice (0 = native) and `max_side` the
/// encoder's limit (NVIDIA H.264 refuses wider pictures). Very small windows are
/// enlarged, since encoders refuse those too.
fn encode_size(w: u32, h: u32, max_h: u32, max_side: u32) -> (u32, u32) {
    const LEAST: (u32, u32) = (160, 80);
    let (fw, fh) = (w as f64, h as f64);
    let mut s: f64 = if max_h > 0 && max_h < h { max_h as f64 / fh } else { 1.0 };
    s = s.max(LEAST.0 as f64 / fw).max(LEAST.1 as f64 / fh).min(max_side as f64 / fw).min(max_side as f64 / fh);
    let even = |v: f64, least: u32| (v.round() as u32 & !1).clamp(least, max_side);
    (even(fw * s, LEAST.0), even(fh * s, LEAST.1))
}

#[cfg(test)]
#[test]
fn encode_sizes() {
    assert_eq!(encode_size(3440, 1440, 0, 4096), (3440, 1440));
    assert_eq!(encode_size(3440, 1440, 720, 4096), (1720, 720));
    assert_eq!(encode_size(1086, 492, 720, 4096), (1086, 492));
    assert_eq!(encode_size(5120, 1440, 0, 4096), (4096, 1152));
    assert_eq!(encode_size(5120, 1440, 0, 8192), (5120, 1440));
    assert_eq!(encode_size(160, 28, 0, 4096), (456, 80));
    for (w, h) in [(2, 2), (4000, 2), (2, 4000)] {
        let (a, b) = encode_size(w, h, 0, 4096);
        assert!((160..=4096).contains(&a) && (80..=4096).contains(&b) && a % 2 == 0 && b % 2 == 0);
    }
}

impl GpuState {
    fn push(&mut self, data: &[u8], stride: u32, w: u32, h: u32, ts_us: i64, cfg: &CaptureCfg) -> Result<(), String> {
        let max_h = cfg.max_height.load(Ordering::Relaxed);
        let (tw, th) = encode_size(w, h, max_h, match self.codec { GpuCodec::H264 => 4096, GpuCodec::Av1 => 8192 });
        let fps = cfg.fps.load(Ordering::Relaxed).clamp(1, 240);
        let cap = cfg.max_bps.load(Ordering::Relaxed).max(500_000);
        let want = self.webrtc_bps.map(|b| b.min(cap)).unwrap_or(cap);
        let rebuild = match &self.enc { Some(e) => e.width() != tw || e.height() != th || e.fps() != fps || e.failed(), None => true };
        if rebuild {
            if self.enc.as_ref().is_some_and(|e| e.failed()) { crate::room::trace("gpu encoder failed; reopening"); }
            self.enc = None;
            let (src, codec) = (self.src.clone(), self.codec);
            let enc_codec = match codec { GpuCodec::H264 => EncodedVideoCodec::H264, GpuCodec::Av1 => EncodedVideoCodec::AV1 };
            let enc = HwEncoder::new(codec, tw, th, fps, want, Box::new(move |e| {
                let f = EncodedVideoFrame {
                    codec: enc_codec, payload: e.data, timestamp_us: e.timestamp_us,
                    frame_type: if e.key { EncodedFrameType::Key } else { EncodedFrameType::Delta },
                    resolution: VideoResolution { width: e.width, height: e.height }, frame_metadata: None,
                };
                count(1);
                if e.key { count(3); }
                if !src.capture_encoded_frame(&f) { count(2); }
            })).map_err(|e| e.to_string())?;
            *self.encoder_name.lock().unwrap() = enc.name.clone();
            self.enc = Some(enc);
            self.bps_set = want;
            self.pending_key = true;
            self.nv12 = vec![0u8; (tw * th + tw * th / 2) as usize];
        }
        let enc = self.enc.as_ref().unwrap();
        if let Some(rc) = self.src.take_rate_control_request() {
            if rc.target_bitrate_bps > 0 { self.webrtc_bps = Some(rc.target_bitrate_bps.min(u32::MAX as u64) as u32); }
        }
        let want = self.webrtc_bps.map(|b| b.min(cap)).unwrap_or(cap).max(300_000);
        if want.abs_diff(self.bps_set) > self.bps_set / 20 { enc.set_bitrate(want); self.bps_set = want; }
        if self.src.take_keyframe_request() { count(4); self.pending_key = true; }

        let ylen = (tw * th) as usize;
        let (y, uv) = self.nv12.split_at_mut(ylen);
        if (tw, th) == (w, h) {
            yuv_helper::argb_to_nv12(data, stride, y, tw, uv, tw, tw as i32, th as i32);
        } else {
            let mut full = I420Buffer::new(w, h);
            let (sy, su, sv) = full.strides();
            let (fy, fu, fv) = full.data_mut();
            yuv_helper::argb_to_i420(data, stride, fy, sy, fu, su, fv, sv, w as i32, h as i32);
            let small = full.scale(tw as i32, th as i32);
            let (sy, su, sv) = small.strides();
            let (py, pu, pv) = small.data();
            yuv_helper::i420_to_nv12(py, sy, pu, su, pv, sv, y, tw, uv, tw, tw as i32, th as i32);
        }
        if enc.encode(&self.nv12, ts_us, self.pending_key) { self.pending_key = false; } else { count(0); }
        Ok(())
    }
}

pub struct VideoCapture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Set when the captured window was closed or capture failed permanently.
    pub ended: Arc<AtomicBool>,
    /// Why capture/encoding stopped, when it wasn't the window closing.
    pub error: Arc<Mutex<Option<String>>>,
}

impl Drop for VideoCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}

impl VideoCapture {
    pub fn start(choice: VideoChoice, sink: VideoSink, cfg: Arc<CaptureCfg>, preview: Arc<Mutex<Preview>>,
                 repaint: impl Fn() + Send + 'static) -> anyhow::Result<VideoCapture> {
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (stop2, ended2, error2) = (stop.clone(), ended.clone(), error.clone());
        let (fps, cfg2) = (cfg.clone(), cfg.clone());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new().name("video-capture".into()).spawn(move || {
            let start = Instant::now();
            let ended3 = ended2.clone();
            let (raw, mut gpu) = match sink {
                VideoSink::Raw(s) => (Some(s), None),
                VideoSink::Gpu { src, codec, encoder_name } => (None, Some(GpuState {
                    src, codec, encoder_name, enc: None, nv12: Vec::new(), pending_key: true, webrtc_bps: None, bps_set: 0,
                })),
            };
            let mut last_preview = Instant::now() - Duration::from_secs(1);
            let mut seq = 0u64;
            // Handles one captured BGRA picture: send it on and refresh the preview.
            let on_frame = move |data: &[u8], stride: u32, w: u32, h: u32| {
                let (w, h) = (w.max(2) & !1, h.max(2) & !1);
                let ts_us = start.elapsed().as_micros() as i64;
                let t_ours = Instant::now();
                if let Some(sink) = &raw {
                    let mut buf = I420Buffer::new(w, h);
                    let (sy, su, sv) = buf.strides();
                    let (y, u, v) = buf.data_mut();
                    yuv_helper::argb_to_i420(data, stride, y, sy, u, su, v, sv, w as i32, h as i32);
                    let vf = VideoFrame { rotation: VideoRotation::VideoRotation0, timestamp_us: ts_us, frame_metadata: None, buffer: buf };
                    sink.capture_frame(&vf);
                } else if let Some(g) = &mut gpu {
                    if let Err(e) = g.push(data, stride, w, h, ts_us, &cfg) {
                        *error2.lock().unwrap() = Some(e);
                        ended3.store(true, Ordering::Relaxed);
                        return;
                    }
                }

                OURS_US.fetch_add(t_ours.elapsed().as_micros() as u32, Ordering::Relaxed);
                DELIVERED.fetch_add(1, Ordering::Relaxed);

                if last_preview.elapsed() >= Duration::from_millis(250) {
                    last_preview = Instant::now();
                    let step = ((w as usize) / 960).max(1);
                    let (pw, ph) = (w as usize / step, h as usize / step);
                    let stride = stride as usize;
                    let mut rgba = vec![0u8; pw * ph * 4];
                    for py in 0..ph {
                        // average two rows x two columns per preview pixel
                        let row = &data[py * step * stride..];
                        let row2 = &data[(py * step + step / 2) * stride..];
                        for px in 0..pw {
                            let s = px * step * 4;
                            let s2 = s + step / 2 * 4;
                            let avg = |c: usize| ((row[s + c] as u32 + row[s2 + c] as u32 + row2[s + c] as u32 + row2[s2 + c] as u32) / 4) as u8;
                            let d = (py * pw + px) * 4;
                            rgba[d] = avg(2); rgba[d + 1] = avg(1); rgba[d + 2] = avg(0); rgba[d + 3] = 255;
                        }
                    }
                    seq += 1;
                    *preview.lock().unwrap() = Preview { src_width: w, src_height: h, width: pw, height: ph, rgba, seq };
                    repaint();
                }
            };

            let on_frame = Arc::new(Mutex::new(on_frame));
            let open_rtc = || -> Result<Capturer, String> {
                let mut opts = DesktopCapturerOptions::new(kind(choice.window));
                opts.set_include_cursor(true);
                let mut cap = DesktopCapturer::new(opts).ok_or("capturer unavailable")?;
                let src = cap.get_source_list().into_iter().find(|s| s.id() == choice.id).ok_or("that screen or window is no longer available")?;
                let (ended, on_frame) = (ended2.clone(), on_frame.clone());
                cap.start_capture(Some(src), move |res| match res {
                    Ok(f) => (on_frame.lock().unwrap())(f.data(), f.stride(), f.width().max(0) as u32, f.height().max(0) as u32),
                    Err(CaptureError::Permanent) => ended.store(true, Ordering::Relaxed),
                    Err(_) => {}
                });
                Ok(Capturer::Rtc(cap))
            };
            let mut hdr_now = hdr_state(&choice, &cfg2);
            let mut cap = match open_wgc(&choice, hdr_now).map(Capturer::Wgc).map_or_else(&open_rtc, Ok) {
                Ok(c) => c,
                Err(e) => { let _ = ready_tx.send(Err(e)); return }
            };
            // The display can enter or leave HDR, a window can move to another display and
            // the host can change the setting: look once a second, or on a new setting.
            let mut hdr_seen = (cfg2.hdr_to_sdr.load(Ordering::Relaxed), Instant::now());
            let mut step = || {
                let set = cfg2.hdr_to_sdr.load(Ordering::Relaxed);
                if set != hdr_seen.0 || hdr_seen.1.elapsed() >= Duration::from_secs(1) {
                    hdr_seen = (set, Instant::now());
                    let new = hdr_state(&choice, &cfg2);
                    if new != hdr_now {
                        crate::room::trace(&format!("hdr to sdr: {hdr_now:?} -> {new:?}"));
                        let toggled = new.is_some() != hdr_now.is_some();
                        hdr_now = new;
                        if toggled {
                            if let Some(c) = open_wgc(&choice, new).map(Capturer::Wgc).or_else(|| open_rtc().ok()) { cap = c; }
                        } else if let (Capturer::Wgc(g), Some(h)) = (&mut cap, new) { g.set_hdr(h); }
                    }
                }
                cfg2.hdr_active.store(hdr_now.is_some() && matches!(cap, Capturer::Wgc(_)), Ordering::Relaxed);
                let next = match &mut cap {
                    Capturer::Rtc(c) => { c.capture_frame(); None }
                    Capturer::Wgc(g) if g.closed() => {
                        if choice.window { ended2.store(true, Ordering::Relaxed); None } else {
                            // the display went away or was reset; libwebrtc's capturer knows whether it's back
                            open_rtc().inspect_err(|_| ended2.store(true, Ordering::Relaxed)).ok()
                        }
                    }
                    Capturer::Wgc(g) => match g.grab(|d, s, w, h| (on_frame.lock().unwrap())(d, s, w, h)) {
                        Ok(fresh) => { if fresh { FRESH.fetch_add(1, Ordering::Relaxed); } None }
                        Err(e) => {
                            // e.g. the graphics driver restarted: start over on a new device
                            crate::room::trace(&format!("graphics capture error, reopening: {e}"));
                            let n = open_wgc(&choice, hdr_now);
                            if n.is_none() { std::thread::sleep(Duration::from_millis(200)); }
                            n.map(Capturer::Wgc)
                        }
                    },
                };
                if let Some(n) = next { cap = n; }
            };
            let _ = ready_tx.send(Ok(()));
            let mut next = Instant::now();
            // HQSS_DEBUG: where each second of the capture loop goes
            let (mut t_mark, mut n_loop, mut t_busy, mut t_max) = (Instant::now(), 0u32, Duration::ZERO, Duration::ZERO);
            while !stop2.load(Ordering::Relaxed) && !ended2.load(Ordering::Relaxed) {
                let t = Instant::now();
                step();
                let d = t.elapsed();
                n_loop += 1; t_busy += d; t_max = t_max.max(d);
                if t_mark.elapsed() >= Duration::from_secs(1) {
                    crate::room::trace(&format!("capture: {n_loop} loops, avg {:.1} ms, max {:.1} ms, ours {:.1} ms, delivered {}, new {}", t_busy.as_secs_f64() * 1e3 / n_loop as f64, t_max.as_secs_f64() * 1e3,
                        OURS_US.swap(0, Ordering::Relaxed) as f64 / 1e3 / n_loop as f64, DELIVERED.swap(0, Ordering::Relaxed), FRESH.swap(0, Ordering::Relaxed)));
                    let c: Vec<u32> = GPU_COUNTS.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
                    crate::room::trace(&format!("gpu: skipped {}, encoded {}, refused {}, keyframes {}, key requests {}", c[0], c[1], c[2], c[3], c[4]));
                    (t_mark, n_loop, t_busy, t_max) = (Instant::now(), 0, Duration::ZERO, Duration::ZERO);
                }
                let interval = Duration::from_secs_f64(1.0 / fps.fps.load(Ordering::Relaxed).clamp(1, 240) as f64);
                next += interval;
                let now = Instant::now();
                if next > now { std::thread::sleep(next - now); } else { next = now; }
            }
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(VideoCapture { stop, thread: Some(thread), ended, error }),
            Ok(Err(e)) => anyhow::bail!(e),
            Err(_) => anyhow::bail!("capture thread failed to start"),
        }
    }
}
