//! The room engine. One tokio task per session owns every peer connection and
//! all room state; WebRTC callbacks and UI commands reach it as `Ev`s. The UI
//! reads `Shared::st` (a snapshot it renders every frame) and sends `Cmd`s.
use crate::audio::{AudioCapture, AudioChoice};
use crate::playback::Player;
use crate::protocol::*;
use crate::signaling::{SigEvent, Signaling};
use crate::hwenc::GpuCodec;
use crate::video::{CaptureCfg, Preview, VideoCapture, VideoChoice, VideoSink};
use futures::StreamExt;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::audio_track::RtcAudioTrack;
use libwebrtc::data_channel::{DataChannel, DataChannelInit, DataChannelState};
use libwebrtc::ice_candidate::IceCandidate;
use libwebrtc::peer_connection::{AnswerOptions, OfferOptions, PeerConnection, PeerConnectionState, TrackEvent};
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::peer_connection_factory::{ContinualGatheringPolicy, IceServer, IceTransportsType, PeerConnectionFactory, RtcConfiguration};
use libwebrtc::prelude::*;
use libwebrtc::rtp_parameters::{DegradationPreference, Priority};
use libwebrtc::rtp_sender::{RtpSender, VideoEncoderBackend};
use libwebrtc::rtp_transceiver::{RtpTransceiverDirection, RtpTransceiverInit};
use libwebrtc::session_description::{SdpType, SessionDescription};
use libwebrtc::stats::RtcStats;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use libwebrtc::video_track::RtcVideoTrack;
use libwebrtc::MediaType;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

// ============================================================================
// Shared state (read by the UI) and commands (sent by the UI)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Phase { #[default] Connecting, InRoom, Ended }

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Tone { #[default] Neutral, Ok, Warn, Bad }

#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: u64,
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub finished: Option<String>,
    pub finished_at: Option<Instant>,
}

#[derive(Default)]
pub struct RemoteFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub seq: u64,
}

#[derive(Default)]
pub struct State {
    pub phase: Phase,
    pub is_host: bool,
    pub my_name: String,
    pub code: String,
    pub host_name: String,
    pub status: String,
    pub tone: Tone,
    pub banner: Option<String>,
    pub roster: Vec<String>,
    pub lines: Vec<ChatLine>,
    pub remote_sharing: bool,
    pub sharing: bool,
    /// Host: the captured display is in HDR mode and being converted.
    pub hdr_active: bool,
    pub share_label: String,
    pub audio_label: String,
    pub stats: String,
    pub transfers: Vec<Transfer>,
    pub files_ready: bool,
    pub viewers: usize,
}

pub struct Shared {
    pub st: Mutex<State>,
    pub frame: Mutex<RemoteFrame>,
    pub preview: Arc<Mutex<Preview>>,
    pub volume: Arc<AtomicU32>,
    /// Self-test only: when Some, received audio (48 kHz stereo) is copied here.
    pub audio_tap: Mutex<Option<Vec<i16>>>,
    pub repaint: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    pub fn new(repaint: impl Fn() + Send + Sync + 'static) -> Arc<Shared> {
        Arc::new(Shared {
            st: Mutex::new(State::default()),
            frame: Mutex::new(RemoteFrame::default()),
            preview: Arc::new(Mutex::new(Preview::default())),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            audio_tap: Mutex::new(None),
            repaint: Box::new(repaint),
        })
    }
    fn edit(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.st.lock().unwrap());
        (self.repaint)();
    }
}

#[derive(Clone, Debug)]
pub struct Turn { pub url: String, pub user: String, pub pass: String }

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quality {
    pub fps: u32,
    /// None = native resolution
    pub max_height: Option<u32>,
    pub mbps: u32,
    /// true = keep resolution (text/code), false = keep frame rate (games/video)
    pub sharp: bool,
    /// Turn an HDR display's picture into SDR, so colours look right for viewers.
    pub hdr_to_sdr: bool,
    /// Brightness of that conversion, in percent.
    pub hdr_brightness: u32,
}

impl Default for Quality {
    fn default() -> Self { Quality { fps: 60, max_height: None, mbps: 15, sharp: false, hdr_to_sdr: true, hdr_brightness: 100 } }
}

#[derive(Clone, Debug)]
pub enum Mode {
    Host { name: String, codec: String, turn: Option<Turn> },
    Join { name: String, code: String, turn: Option<Turn> },
}

#[derive(Debug)]
pub enum Cmd {
    Say(String),
    StartShare { video: VideoChoice, audio: AudioChoice },
    StopShare,
    SetAudio(AudioChoice),
    Quality(Quality),
    ShareFiles(Vec<PathBuf>),
    Download { id: String, name: String, size: u64, dest: PathBuf },
    Leave,
}

/// Start a session; returns the command sender. The session ends on `Cmd::Leave`
/// or when the room goes away; `State::phase` becomes `Ended`.
pub fn start(rt: &tokio::runtime::Handle, shared: Arc<Shared>, mode: Mode) -> UnboundedSender<Cmd> {
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<Cmd>();
    let (ev_tx, mut ev_rx) = unbounded_channel::<Ev>();
    let fwd = ev_tx.clone();
    rt.spawn(async move { while let Some(c) = cmd_rx.recv().await { if fwd.send(Ev::Cmd(c)).is_err() { break; } } });
    let handle = rt.clone();
    rt.spawn(async move {
        let mut eng = Engine::new(shared, handle, ev_tx.clone(), &mode);
        eng.begin(mode).await;
        let tick_tx = ev_tx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            loop { iv.tick().await; if tick_tx.send(Ev::Tick).is_err() { break; } }
        });
        while let Some(ev) = ev_rx.recv().await {
            if !eng.handle(ev).await { break; }
        }
        eng.shutdown();
    });
    cmd_tx
}

// ============================================================================
// Engine internals
// ============================================================================

enum Ev {
    Cmd(Cmd),
    Sig(SigEvent),
    Ice { peer: String, c: IceCandidate },
    PcState { peer: String, s: PeerConnectionState },
    ChOpen { peer: String, label: String },
    ChClosed { peer: String, label: String },
    Data { peer: String, label: String, binary: bool, data: Vec<u8> },
    ViewerChannel(DataChannel),
    Xfer { id: u64, done: u64, total: u64 },
    XferDone { id: u64, text: String },
    JoinTimeout,
    JoinRetry,
    NoHost,
    Tick,
}

struct Incoming {
    id: Option<String>,
    name: String,
    size: u64,
    got: u64,
    file: std::fs::File,
    path: PathBuf,
    xfer: u64,
}

struct FileJob { path: PathBuf, head: String, tail: String, xfer: u64, done_text: String }

struct Viewer {
    name: Option<String>,
    pc: PeerConnection,
    ctl: DataChannel,
    vsender: RtpSender,
    asender: RtpSender,
    incoming: Option<Incoming>,
    files_q: UnboundedSender<FileJob>,
    remote_set: bool,
    pending_ice: Vec<IceCandidate>,
}

struct HostFile { name: String, size: u64, path: PathBuf }
struct PendingDl { name: String, dest: PathBuf, xfer: u64 }

struct Engine {
    sh: Arc<Shared>,
    rt: tokio::runtime::Handle,
    tx: UnboundedSender<Ev>,
    factory: PeerConnectionFactory,
    ice: Vec<IceServer>,
    sig: Option<Signaling>,
    is_host: bool,
    my_name: String,
    code: String,
    ended: bool,
    next_xfer: u64,
    stats_prev: HashMap<String, (u64, Instant)>,
    // ---- host ----
    codec: String,
    gpu: Option<GpuCodec>,
    cap_cfg: Arc<CaptureCfg>,
    encoder_name: Arc<Mutex<String>>,
    video_src: NativeVideoSource,
    audio_src: NativeAudioSource,
    video_track: RtcVideoTrack,
    audio_track: RtcAudioTrack,
    viewers: HashMap<String, Viewer>,
    quality: Quality,
    vcap: Option<VideoCapture>,
    acap: Option<AudioCapture>,
    audio_choice: AudioChoice,
    files: HashMap<String, HostFile>,
    history: Vec<ChatLine>,
    upload_dir: PathBuf,
    // ---- viewer ----
    host_id: String,
    vpc: Option<PeerConnection>,
    ctl: Option<DataChannel>,
    files_q: Option<UnboundedSender<FileJob>>,
    fch: Option<DataChannel>,
    incoming: Option<Incoming>,
    downloads: HashMap<String, PendingDl>,
    pending_ice: Vec<IceCandidate>,
    joined: bool,
    host_seen: bool,
    _player: Option<Arc<Player>>,
}

pub fn trace(msg: &str) {
    if std::env::var_os("HQSS_DEBUG").is_some() { eprintln!("[{:?}] {msg}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100000); }
}

fn ice_servers(turn: &Option<Turn>) -> Vec<IceServer> {
    let mut v = vec![
        IceServer { urls: vec!["stun:stun.l.google.com:19302".into(), "stun:stun1.l.google.com:19302".into()], username: String::new(), password: String::new() },
        IceServer { urls: vec!["stun:stun.cloudflare.com:3478".into()], username: String::new(), password: String::new() },
    ];
    if let Some(t) = turn { v.push(IceServer { urls: vec![t.url.clone()], username: t.user.clone(), password: t.pass.clone() }); }
    v
}

fn fmt_size(n: u64) -> String {
    let u = ["B", "KB", "MB", "GB"];
    let (mut f, mut i) = (n as f64, 0);
    while f >= 1024.0 && i < 3 { f /= 1024.0; i += 1; }
    if i == 0 { format!("{n} B") } else { format!("{f:.1} {}", u[i]) }
}

fn safe_file_name(name: &str) -> String {
    let n: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let n = n.trim().trim_matches('.').to_string();
    if n.is_empty() { "file".into() } else { n.chars().take(150).collect() }
}

impl Engine {
    fn new(sh: Arc<Shared>, rt: tokio::runtime::Handle, tx: UnboundedSender<Ev>, mode: &Mode) -> Engine {
        let factory = PeerConnectionFactory::default();
        let gpu = match mode { Mode::Host { codec, .. } => GpuCodec::from_setting(codec), _ => None };
        let res = VideoResolution { width: 1920, height: 1080 };
        let video_src = if gpu.is_some() { NativeVideoSource::new_encoded(res) } else { NativeVideoSource::new(res, true) };
        let audio_src = NativeAudioSource::new(AudioSourceOptions::default(), crate::audio::SAMPLE_RATE, crate::audio::CHANNELS, 100);
        let video_track = factory.create_video_track("screen", video_src.clone());
        let audio_track = factory.create_audio_track("audio", audio_src.clone());
        let (turn, is_host, codec) = match mode {
            Mode::Host { turn, codec, .. } => (turn.clone(), true, codec.clone()),
            Mode::Join { turn, .. } => (turn.clone(), false, String::new()),
        };
        Engine {
            sh, rt, tx, factory, ice: ice_servers(&turn), sig: None, is_host, my_name: String::new(), code: String::new(),
            ended: false, next_xfer: 1, stats_prev: HashMap::new(),
            codec, gpu, cap_cfg: Arc::new(CaptureCfg::default()), encoder_name: Arc::new(Mutex::new(String::new())),
            video_src, audio_src, video_track, audio_track, viewers: HashMap::new(), quality: Quality::default(),
            vcap: None, acap: None, audio_choice: AudioChoice::None, files: HashMap::new(), history: Vec::new(),
            upload_dir: std::env::temp_dir().join(format!("hq-screenshare-{}", std::process::id())),
            host_id: String::new(), vpc: None, ctl: None, files_q: None, fch: None, incoming: None, downloads: HashMap::new(),
            pending_ice: Vec::new(), joined: false, host_seen: false, _player: None,
        }
    }

    fn rtc_config(&self) -> RtcConfiguration {
        let mut c = RtcConfiguration::default();
        c.ice_servers = self.ice.clone();
        c.continual_gathering_policy = ContinualGatheringPolicy::GatherContinually;
        c.ice_transport_type = IceTransportsType::All;
        c
    }

    fn status(&self, text: &str, tone: Tone) {
        let t = text.to_string();
        self.sh.edit(|s| { s.status = t; s.tone = tone; });
    }
    fn banner(&self, text: Option<String>) { self.sh.edit(|s| s.banner = text); }

    fn new_xfer(&mut self, label: String, total: u64) -> u64 {
        let id = self.next_xfer; self.next_xfer += 1;
        self.sh.edit(|s| s.transfers.push(Transfer { id, label, done: 0, total, finished: None, finished_at: None }));
        id
    }
    fn xfer_progress(&self, id: u64, done: u64) {
        let mut st = self.sh.st.lock().unwrap();
        if let Some(t) = st.transfers.iter_mut().find(|t| t.id == id) { t.done = done; }
        drop(st);
        (self.sh.repaint)();
    }
    fn xfer_finish(&self, id: u64, text: String) {
        self.sh.edit(|s| if let Some(t) = s.transfers.iter_mut().find(|t| t.id == id) {
            t.finished = Some(text); t.finished_at = Some(Instant::now()); t.done = t.total;
        });
    }

    // ------------------------------------------------------------------ start
    async fn begin(&mut self, mode: Mode) {
        match mode {
            Mode::Host { name, .. } => {
                self.my_name = clean_name(&name);
                self.sh.edit(|s| { s.is_host = true; s.status = "Creating room…".into(); s.tone = Tone::Warn; });
                self.open_host_signaling().await;
            }
            Mode::Join { name, code, .. } => {
                self.my_name = clean_name(&name);
                self.code = clean_code(&code);
                self.host_id = "host".into();
                self.sh.edit(|s| { s.is_host = false; s.status = "Joining…".into(); s.tone = Tone::Warn; });
                let id = format!("v-{}", (0..12).map(|_| CODE_CHARS[fastrand::usize(..CODE_CHARS.len())] as char).collect::<String>());
                self.connect_signaling(id).await;
                let tx = self.tx.clone();
                tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(25)).await; let _ = tx.send(Ev::JoinTimeout); });
            }
        }
    }

    async fn open_host_signaling(&mut self) {
        self.code = gen_code();
        self.connect_signaling("host".into()).await;
    }

    async fn connect_signaling(&mut self, id: String) {
        match Signaling::connect(&self.code, id).await {
            Ok((sig, mut rx)) => {
                self.sig = Some(sig);
                let tx = self.tx.clone();
                tokio::spawn(async move { while let Some(e) = rx.recv().await { if tx.send(Ev::Sig(e)).is_err() { break; } } });
            }
            Err(e) => self.fail(format!("Couldn't reach the room server: {e}. Check your internet connection.")),
        }
    }

    fn fail(&mut self, text: String) {
        self.ended = true;
        self.sh.edit(|s| { s.phase = Phase::Ended; s.banner = Some(text); s.status = "Not connected".into(); s.tone = Tone::Bad; });
    }

    fn shutdown(&mut self) {
        self.vcap = None;
        self.acap = None;
        for v in self.viewers.values() { v.pc.close(); }
        self.viewers.clear();
        if let Some(pc) = &self.vpc { pc.close(); }
        self.vpc = None;
        self._player = None;
        if let Some(sig) = &self.sig { sig.close(); }
        let _ = std::fs::remove_dir_all(&self.upload_dir);
    }

    /// Returns false when the session is over.
    async fn handle(&mut self, ev: Ev) -> bool {
        match ev {
            Ev::Cmd(Cmd::Leave) => {
                if self.is_host { self.broadcast(&Ctl::End); }
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.sh.edit(|s| { s.phase = Phase::Ended; s.banner = None; });
                return false;
            }
            Ev::Cmd(c) => self.on_cmd(c).await,
            Ev::Sig(e) => self.on_sig(e).await,
            Ev::Ice { peer, c } => {
                let payload = json!({ "c": c.candidate(), "mid": c.sdp_mid(), "idx": c.sdp_mline_index() });
                if let Some(sig) = &self.sig { sig.send(&peer, "ice", payload); }
            }
            Ev::PcState { peer, s } => { trace(&format!("{} pc {:?}", self.is_host, s)); self.on_pc_state(peer, s) }
            Ev::ChOpen { peer, label } => { trace(&format!("{} open {label}", self.is_host)); self.on_ch_open(peer, label) }
            Ev::ChClosed { peer, label } => self.on_ch_closed(peer, label),
            Ev::Data { peer, label, binary, data } => self.on_data(peer, label, binary, data),
            Ev::ViewerChannel(ch) => { trace(&format!("viewer got channel {} state {:?}", ch.label(), ch.state())); self.attach_viewer_channel(ch) }
            Ev::Xfer { id, done, .. } => self.xfer_progress(id, done),
            Ev::XferDone { id, text } => self.xfer_finish(id, text),
            Ev::JoinRetry => if !self.is_host && !self.ended && self.vpc.is_none() {
                if let Some(sig) = &self.sig { sig.send(&self.host_id, "join", json!({})); }
                let tx = self.tx.clone();
                tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(3)).await; let _ = tx.send(Ev::JoinRetry); });
            },
            Ev::NoHost => if !self.is_host && !self.host_seen && !self.ended {
                self.fail(format!("No room found with code \"{}\". Check the code with the host, and make sure their room is still open.", self.code));
            },
            Ev::JoinTimeout => if !self.is_host && !self.joined && !self.ended {
                self.fail("Timed out reaching the room. Check the code, and make sure the host still has the room open.".into());
            },
            Ev::Tick => self.on_tick().await,
        }
        true
    }

    // --------------------------------------------------------------- commands
    async fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Say(text) => {
                let text: String = text.trim().chars().take(MAX_CHAT).collect();
                if text.is_empty() || self.ended { return; }
                if self.is_host {
                    self.post(ChatLine { kind: LineKind::Chat, from: self.my_name.clone(), text, ts: now_ms(), host: true, file: None });
                } else if let Some(ctl) = &self.ctl {
                    send_ctl(ctl, &Ctl::Say { text });
                }
            }
            Cmd::StartShare { video, audio } => self.start_share(video, audio),
            Cmd::StopShare => self.stop_share(),
            Cmd::SetAudio(a) => { if self.vcap.is_some() { self.set_audio(a); } else { self.audio_choice = a; } }
            Cmd::Quality(q) => { self.quality = q; self.update_cap_cfg(); self.apply_quality_all(); }
            Cmd::ShareFiles(paths) => self.share_files(paths),
            Cmd::Download { id, name, size, dest } => self.download(id, name, size, dest),
            Cmd::Leave => {}
        }
    }

    // -------------------------------------------------------------- signaling
    async fn on_sig(&mut self, e: SigEvent) {
        trace(&format!("{} sig: {:?}", if self.is_host {"HOST"} else {"VIEW"}, e).chars().take(160).collect::<String>());
        match e {
            SigEvent::Open => {
                if self.is_host {
                    let code = self.code.clone();
                    self.sh.edit(|s| { s.code = code.clone(); s.my_name = String::new(); s.phase = Phase::InRoom; });
                    let me = self.my_name.clone();
                    self.sh.edit(|s| s.my_name = me);
                    self.roster();
                    self.sys(format!("Room created. Give your friends the code \"{code}\" so they can join."));
                } else {
                    let _ = self.tx.send(Ev::JoinRetry);
                    let tx = self.tx.clone();
                    tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(15)).await; let _ = tx.send(Ev::NoHost); });
                }
            }
            SigEvent::Error(msg) => if self.sh.st.lock().unwrap().phase == Phase::Connecting {
                self.fail(format!("Couldn't reach the room servers ({msg}). Check your internet connection; some networks block port 8883."));
            },
            SigEvent::Message { src, kind, payload } => self.on_sig_msg(src, kind, payload).await,
        }
    }

    async fn on_sig_msg(&mut self, src: String, kind: String, p: Value) {
        if self.is_host {
            match kind.as_str() {
                "join" => if !self.viewers.contains_key(&src) && src.starts_with("v-") { self.host_add_viewer(src).await },
                "answer" => {
                    let Some(v) = self.viewers.get_mut(&src) else { return };
                    let Ok(desc) = SessionDescription::parse(p["sdp"].as_str().unwrap_or(""), SdpType::Answer) else { return };
                    if v.pc.set_remote_description(desc).await.is_ok() {
                        v.remote_set = true;
                        for c in v.pending_ice.drain(..) { let _ = v.pc.add_ice_candidate(c).await; }
                    }
                    self.apply_quality(&src);
                }
                "ice" => {
                    let Some(v) = self.viewers.get_mut(&src) else { return };
                    let Some(c) = parse_ice(&p) else { return };
                    if v.remote_set { let _ = v.pc.add_ice_candidate(c).await; } else { v.pending_ice.push(c); }
                }
                _ => {}
            }
        } else {
            if src != self.host_id { return; }
            self.host_seen = true;
            match kind.as_str() {
                "offer" => if self.vpc.is_none() { self.viewer_accept_offer(p["sdp"].as_str().unwrap_or("").to_string()).await },
                "ice" => {
                    let Some(c) = parse_ice(&p) else { return };
                    match &self.vpc {
                        Some(pc) if pc.current_remote_description().is_some() => { let _ = pc.add_ice_candidate(c).await; }
                        _ => self.pending_ice.push(c),
                    }
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------------- host
    async fn host_add_viewer(&mut self, peer: String) {
        if let Some(old) = self.viewers.remove(&peer) { old.pc.close(); }
        let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
        self.wire_pc(&pc, &peer);
        let ctl = match pc.create_data_channel("ctl", DataChannelInit::default()) { Ok(c) => c, Err(_) => return };
        let files = match pc.create_data_channel("files", DataChannelInit::default()) { Ok(c) => c, Err(_) => return };
        self.wire_channel(&ctl, &peer);
        self.wire_channel(&files, &peer);
        let init = || RtpTransceiverInit { direction: RtpTransceiverDirection::SendOnly, stream_ids: vec!["s".into()], send_encodings: vec![] };
        let Ok(vt) = pc.add_transceiver(MediaStreamTrack::Video(self.video_track.clone()), init()) else { return };
        let Ok(at) = pc.add_transceiver(MediaStreamTrack::Audio(self.audio_track.clone()), init()) else { return };
        if self.gpu.is_some() { vt.sender().set_video_encoder_backend(VideoEncoderBackend::PreEncoded); }
        self.prefer_codec(&vt);
        let files_q = spawn_file_sender(files.clone(), self.tx.clone());
        let viewer = Viewer {
            name: None, pc: pc.clone(), ctl, vsender: vt.sender(), asender: at.sender(), incoming: None, files_q,
            remote_set: false, pending_ice: Vec::new(),
        };
        self.viewers.insert(peer.clone(), viewer);
        match pc.create_offer(OfferOptions::default()).await {
            Ok(offer) => {
                let sdp = tune_sdp(&offer.to_string());
                if pc.set_local_description(offer).await.is_ok() {
                    if let Some(sig) = &self.sig { sig.send(&peer, "offer", json!({ "sdp": sdp })); }
                }
            }
            Err(e) => log::warn!("offer failed: {e:?}"),
        }
    }

    fn prefer_codec(&self, t: &libwebrtc::rtp_transceiver::RtpTransceiver) {
        let caps = self.factory.get_rtp_sender_capabilities(MediaType::Video).codecs;
        let want = self.gpu.map(|g| g.mime().to_string()).unwrap_or_else(|| self.codec.clone()).to_lowercase();
        let (mut pref, rest): (Vec<_>, Vec<_>) = caps.into_iter().partition(|c| c.mime_type.to_lowercase() == want);
        if pref.is_empty() { return; }
        // H.264 from the GPU is sent as-is: put non-interleaved packetization and
        // the highest profile first.
        pref.sort_by_key(|c| {
            let f = c.sdp_fmtp_line.clone().unwrap_or_default();
            (!f.contains("packetization-mode=1"), !f.contains("profile-level-id=64"), !f.contains("profile-level-id=4d"))
        });
        pref.extend(rest);
        let _ = t.set_codec_preferences(pref);
    }

    fn wire_pc(&self, pc: &PeerConnection, peer: &str) {
        let (tx, p) = (self.tx.clone(), peer.to_string());
        pc.on_ice_candidate(Some(Box::new(move |c| { let _ = tx.send(Ev::Ice { peer: p.clone(), c }); })));
        let (tx, p) = (self.tx.clone(), peer.to_string());
        pc.on_connection_state_change(Some(Box::new(move |s| { let _ = tx.send(Ev::PcState { peer: p.clone(), s }); })));
    }

    fn wire_channel(&self, ch: &DataChannel, peer: &str) {
        let label = ch.label();
        let (tx, p, l) = (self.tx.clone(), peer.to_string(), label.clone());
        ch.on_state_change(Some(Box::new(move |s| {
            let ev = match s {
                DataChannelState::Open => Ev::ChOpen { peer: p.clone(), label: l.clone() },
                DataChannelState::Closed => Ev::ChClosed { peer: p.clone(), label: l.clone() },
                _ => return,
            };
            let _ = tx.send(ev);
        })));
        let (tx, p, l) = (self.tx.clone(), peer.to_string(), label);
        ch.on_message(Some(Box::new(move |m| {
            let _ = tx.send(Ev::Data { peer: p.clone(), label: l.clone(), binary: m.binary, data: m.data.to_vec() });
        })));
    }

    fn on_pc_state(&mut self, peer: String, s: PeerConnectionState) {
        if self.is_host {
            match s {
                PeerConnectionState::Failed => {
                    let name = self.viewers.get(&peer).and_then(|v| v.name.clone());
                    if let Some(n) = name { self.sys(format!("Video couldn't reach {n} (their network may be blocking it; a TURN relay can fix this).")); }
                }
                PeerConnectionState::Closed => self.drop_viewer(&peer),
                _ => {}
            }
        } else {
            match s {
                PeerConnectionState::Connected => { self.status("Connected", Tone::Ok); }
                PeerConnectionState::Disconnected => self.status("Connection unstable…", Tone::Warn),
                PeerConnectionState::Failed => {
                    self.status("Connection failed", Tone::Bad);
                    self.banner(Some("Couldn't connect to the host. One of your networks is blocking peer-to-peer traffic; try again, or set up a TURN relay (Advanced, on the start screen).".into()));
                }
                _ => {}
            }
        }
    }

    fn on_ch_open(&mut self, _peer: String, label: String) {
        if self.is_host { return; }
        match label.as_str() {
            "ctl" => if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Hello { name: self.my_name.clone() }); },
            "files" => self.sh.edit(|s| s.files_ready = true),
            _ => {}
        }
    }

    fn on_ch_closed(&mut self, peer: String, label: String) {
        if self.is_host {
            if label == "ctl" { self.drop_viewer(&peer); }
            if label == "files" {
                if let Some(inc) = self.viewers.get_mut(&peer).and_then(|v| v.incoming.take()) {
                    self.xfer_finish(inc.xfer, format!("{}: transfer interrupted", inc.name));
                    let _ = std::fs::remove_file(&inc.path);
                }
            }
        } else if label == "ctl" {
            self.room_ended("The host ended the room or lost connection.");
        } else if label == "files" {
            self.sh.edit(|s| s.files_ready = false);
            if let Some(inc) = self.incoming.take() { self.xfer_finish(inc.xfer, format!("{}: download interrupted", inc.name)); }
        }
    }

    fn drop_viewer(&mut self, peer: &str) {
        let Some(v) = self.viewers.remove(peer) else { return };
        v.pc.close();
        if let Some(inc) = v.incoming { let _ = std::fs::remove_file(&inc.path); self.xfer_finish(inc.xfer, format!("{}: upload interrupted", inc.name)); }
        if let Some(n) = v.name { if !self.ended { self.sys(format!("{n} left.")); self.roster(); } }
    }

    fn unique_name(&self, name: String) -> String {
        let taken: Vec<String> = self.roster_names();
        if !taken.contains(&name) { return name; }
        (2..).map(|i| format!("{name} ({i})")).find(|n| !taken.contains(n)).unwrap()
    }
    fn roster_names(&self) -> Vec<String> {
        let mut v = vec![self.my_name.clone()];
        v.extend(self.viewers.values().filter_map(|x| x.name.clone()));
        v
    }
    fn roster(&self) {
        let names = self.roster_names();
        self.broadcast(&Ctl::Roster { names: names.clone(), host: self.my_name.clone() });
        let n = names.len() - 1;
        let live = self.vcap.is_some();
        let me = self.my_name.clone();
        self.sh.edit(|s| {
            s.roster = names; s.host_name = me; s.viewers = n;
            s.status = format!("{} · {n} viewer{}", if live { "Live" } else { "Room open" }, if n == 1 { "" } else { "s" });
            s.tone = if live { Tone::Ok } else { Tone::Warn };
        });
    }
    fn broadcast(&self, m: &Ctl) {
        for v in self.viewers.values() { if v.name.is_some() { send_ctl(&v.ctl, m); } }
    }
    fn post(&mut self, line: ChatLine) {
        self.history.push(line.clone());
        if self.history.len() > 200 { self.history.remove(0); }
        self.broadcast(&Ctl::Line { line: line.clone() });
        self.sh.edit(|s| { s.lines.push(line); if s.lines.len() > 1000 { s.lines.remove(0); } });
    }
    fn sys(&mut self, text: String) { self.post(ChatLine::system(text)); }

    fn host_ctl(&mut self, peer: String, m: Ctl) {
        match m {
            Ctl::Hello { name } => {
                if self.viewers.get(&peer).map(|v| v.name.is_some()).unwrap_or(true) { return; }
                let name = self.unique_name(clean_name(&name));
                let welcome = Ctl::Welcome { name: name.clone(), host: self.my_name.clone(), sharing: self.vcap.is_some(), history: self.history.clone() };
                if let Some(v) = self.viewers.get_mut(&peer) { v.name = Some(name.clone()); send_ctl(&v.ctl, &welcome); }
                self.sys(format!("{name} joined."));
                self.roster();
                self.apply_quality(&peer);
            }
            Ctl::Say { text } => {
                let Some(name) = self.viewers.get(&peer).and_then(|v| v.name.clone()) else { return };
                let text: String = text.trim().chars().take(MAX_CHAT).collect();
                if !text.is_empty() { self.post(ChatLine { kind: LineKind::Chat, from: name, text, ts: now_ms(), host: false, file: None }); }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ host: share
    fn start_share(&mut self, video: VideoChoice, audio: AudioChoice) {
        if !self.is_host { return; }
        self.vcap = None;
        self.update_cap_cfg();
        let sh = self.sh.clone();
        let sink = match self.gpu {
            Some(codec) => VideoSink::Gpu { src: self.video_src.clone(), codec, encoder_name: self.encoder_name.clone() },
            None => VideoSink::Raw(self.video_src.clone()),
        };
        match VideoCapture::start(video.clone(), sink, self.cap_cfg.clone(), self.sh.preview.clone(), move || (sh.repaint)()) {
            Ok(c) => self.vcap = Some(c),
            Err(e) => { self.banner(Some(format!("Couldn't start capturing: {e}"))); return; }
        }
        self.set_audio(audio);
        let label = video.label();
        self.sh.edit(|s| { s.sharing = true; s.share_label = label; s.banner = None; });
        self.broadcast(&Ctl::Share { on: true });
        self.sys(format!("{} started sharing.", self.my_name));
        self.roster();
        self.apply_quality_all();
    }

    fn stop_share(&mut self) {
        if self.vcap.is_none() { return; }
        self.vcap = None;
        self.acap = None;
        self.sh.edit(|s| { s.sharing = false; s.share_label.clear(); });
        self.broadcast(&Ctl::Share { on: false });
        if !self.ended { self.sys(format!("{} stopped sharing.", self.my_name)); self.roster(); }
    }

    fn set_audio(&mut self, a: AudioChoice) {
        self.acap = None;
        self.audio_src.clear_buffer();
        self.audio_choice = a.clone();
        self.acap = AudioCapture::start(a.clone(), self.audio_src.clone(), self.rt.clone());
        let label = a.label();
        self.sh.edit(|s| s.audio_label = label);
    }

    fn update_cap_cfg(&self) {
        let q = self.quality;
        self.cap_cfg.fps.store(q.fps, Ordering::Relaxed);
        self.cap_cfg.max_height.store(q.max_height.unwrap_or(0), Ordering::Relaxed);
        self.cap_cfg.max_bps.store(q.mbps.saturating_mul(1_000_000), Ordering::Relaxed);
        self.cap_cfg.hdr_to_sdr.store(if q.hdr_to_sdr { q.hdr_brightness.max(1) } else { 0 }, Ordering::Relaxed);
    }

    fn apply_quality_all(&self) {
        let ids: Vec<String> = self.viewers.keys().cloned().collect();
        for id in ids { self.apply_quality(&id); }
    }

    fn apply_quality(&self, peer: &str) {
        let Some(v) = self.viewers.get(peer) else { return };
        let q = self.quality;
        let src_h = self.sh.preview.lock().unwrap().src_height.max(1) as f64;
        let mut p = v.vsender.parameters();
        if p.encodings.is_empty() { return; }
        let e = &mut p.encodings[0];
        e.max_bitrate = Some(q.mbps as u64 * 1_000_000);
        e.max_framerate = Some(q.fps as f64);
        // The GPU encoder scales before encoding; a pass-through sender can't.
        e.scale_resolution_down_by = Some(match q.max_height { Some(h) if self.gpu.is_none() => (src_h / h as f64).max(1.0), _ => 1.0 });
        e.priority = Priority::High;
        p.set_degradation_preference(if q.sharp { DegradationPreference::MaintainResolution } else { DegradationPreference::MaintainFramerate });
        if let Err(e) = v.vsender.set_parameters(p) { log::warn!("set_parameters: {e:?}"); }
        let mut ap = v.asender.parameters();
        if let Some(e) = ap.encodings.first_mut() { e.max_bitrate = Some(256_000); let _ = v.asender.set_parameters(ap); }
    }

    // ----------------------------------------------------------------- viewer
    async fn viewer_accept_offer(&mut self, sdp: String) {
        if let Some(old) = self.vpc.take() { old.close(); }
        let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
        let host = self.host_id.clone();
        self.wire_pc(&pc, &host);
        let tx = self.tx.clone();
        pc.on_data_channel(Some(Box::new(move |ch| { let _ = tx.send(Ev::ViewerChannel(ch)); })));
        let (sh, rt) = (self.sh.clone(), self.rt.clone());
        let player = Arc::new(Player::start(self.sh.volume.clone()));
        self._player = Some(player.clone());
        pc.on_track(Some(Box::new(move |ev: TrackEvent| {
            match ev.track {
                MediaStreamTrack::Video(t) => { let sh = sh.clone(); rt.spawn(render_video(t, sh)); }
                MediaStreamTrack::Audio(t) => { let (p, sh) = (player.clone(), sh.clone()); rt.spawn(play_audio(t, p, sh)); }
            }
        })));
        let Ok(offer) = SessionDescription::parse(&sdp, SdpType::Offer) else { return };
        if pc.set_remote_description(offer).await.is_err() { return; }
        for c in self.pending_ice.drain(..) { let _ = pc.add_ice_candidate(c).await; }
        let Ok(answer) = pc.create_answer(AnswerOptions::default()).await else { return };
        let tuned = tune_sdp(&answer.to_string());
        if pc.set_local_description(answer).await.is_err() { return; }
        if let Some(sig) = &self.sig { sig.send(&host, "answer", json!({ "sdp": tuned })); }
        self.vpc = Some(pc);
        self.status("Connecting…", Tone::Warn);
    }

    fn attach_viewer_channel(&mut self, ch: DataChannel) {
        let host = self.host_id.clone();
        self.wire_channel(&ch, &host);
        let open = ch.state() == DataChannelState::Open;
        match ch.label().as_str() {
            "ctl" => { self.ctl = Some(ch.clone()); if open { send_ctl(&ch, &Ctl::Hello { name: self.my_name.clone() }); } }
            "files" => {
                self.files_q = Some(spawn_file_sender(ch.clone(), self.tx.clone()));
                self.fch = Some(ch);
                if open { self.sh.edit(|s| s.files_ready = true); }
            }
            _ => {}
        }
    }

    fn viewer_ctl(&mut self, m: Ctl) {
        match m {
            Ctl::Welcome { name, host, sharing, history } => {
                self.joined = true;
                self.my_name = name.clone();
                let code = self.code.clone();
                self.sh.edit(|s| {
                    s.my_name = name; s.host_name = host; s.code = code; s.phase = Phase::InRoom;
                    s.remote_sharing = sharing; s.lines = history; s.status = "Connected".into(); s.tone = Tone::Ok;
                });
            }
            Ctl::Line { line } => self.sh.edit(|s| { s.lines.push(line); if s.lines.len() > 1000 { s.lines.remove(0); } }),
            Ctl::Roster { names, host } => self.sh.edit(|s| { s.viewers = names.len().saturating_sub(1); s.roster = names; s.host_name = host; }),
            Ctl::Share { on } => self.sh.edit(|s| s.remote_sharing = on),
            Ctl::End => self.room_ended("The host ended the room."),
            _ => {}
        }
    }

    fn room_ended(&mut self, text: &str) {
        if self.ended || self.is_host { return; }
        self.ended = true;
        let t = text.to_string();
        self.sh.edit(|s| {
            s.remote_sharing = false; s.status = "Room ended".into(); s.tone = Tone::Bad; s.banner = Some(t.clone());
            s.lines.push(ChatLine::system(t)); s.files_ready = false;
        });
        if let Some(pc) = &self.vpc { pc.close(); }
        self._player = None;
    }

    // ------------------------------------------------------------------- data
    fn on_data(&mut self, peer: String, label: String, binary: bool, data: Vec<u8>) {
        if label == "ctl" {
            let Ok(m) = serde_json::from_slice::<Ctl>(&data) else { return };
            if self.is_host { self.host_ctl(peer, m) } else { self.viewer_ctl(m) }
            return;
        }
        if label != "files" { return; }
        if binary { self.on_chunk(&peer, &data); return; }
        let Ok(m) = serde_json::from_slice::<FileCtl>(&data) else { return };
        if self.is_host { self.host_file_ctl(peer, m) } else { self.viewer_file_ctl(m) }
    }

    fn on_chunk(&mut self, peer: &str, data: &[u8]) {
        let tx = self.tx.clone();
        let inc = if self.is_host { self.viewers.get_mut(peer).and_then(|v| v.incoming.as_mut()) } else { self.incoming.as_mut() };
        let Some(inc) = inc else { return };
        inc.got += data.len() as u64;
        if inc.got > inc.size || inc.file.write_all(data).is_err() {
            let (x, n) = (inc.xfer, inc.name.clone());
            if self.is_host { if let Some(v) = self.viewers.get_mut(peer) { v.incoming = None; } } else { self.incoming = None; }
            let _ = tx.send(Ev::XferDone { id: x, text: format!("{n}: transfer failed") });
            return;
        }
        let _ = tx.send(Ev::Xfer { id: inc.xfer, done: inc.got, total: inc.size });
    }

    fn host_file_ctl(&mut self, peer: String, m: FileCtl) {
        match m {
            FileCtl::Up { name, size } => {
                let Some(vname) = self.viewers.get(&peer).and_then(|v| v.name.clone()) else { return };
                let name: String = safe_file_name(&name);
                if size > MAX_FILE {
                    if let Some(v) = self.viewers.get(&peer) { let _ = v.files_q.send(FileJob::err(None, format!("{name} is too big (max {}).", fmt_size(MAX_FILE)))); }
                    return;
                }
                let _ = std::fs::create_dir_all(&self.upload_dir);
                let path = self.upload_dir.join(format!("{}-{}", fastrand::u64(..), name));
                let Ok(file) = std::fs::File::create(&path) else { return };
                let xfer = self.new_xfer(format!("Receiving {name} from {vname}"), size);
                if let Some(v) = self.viewers.get_mut(&peer) { v.incoming = Some(Incoming { id: None, name, size, got: 0, file, path, xfer }); }
            }
            FileCtl::UpEnd => {
                let Some(v) = self.viewers.get_mut(&peer) else { return };
                let Some(inc) = v.incoming.take() else { return };
                let from = v.name.clone().unwrap_or_default();
                drop(inc.file);
                if inc.got != inc.size {
                    let _ = std::fs::remove_file(&inc.path);
                    self.xfer_finish(inc.xfer, format!("{}: incomplete, discarded", inc.name));
                    return;
                }
                self.xfer_finish(inc.xfer, format!("Received {}", inc.name));
                self.add_host_file(inc.name, inc.size, inc.path, from, false);
            }
            FileCtl::Get { id } => {
                let Some(v) = self.viewers.get(&peer) else { return };
                match self.files.get(&id) {
                    Some(f) => { let _ = v.files_q.send(FileJob {
                        path: f.path.clone(),
                        head: serde_json::to_string(&FileCtl::File { id: id.clone(), size: f.size }).unwrap(),
                        tail: serde_json::to_string(&FileCtl::FileEnd { id }).unwrap(),
                        xfer: 0, done_text: String::new(),
                    }); }
                    None => { let _ = v.files_q.send(FileJob::err(Some(id), "That file is no longer available.".into())); }
                }
            }
            _ => {}
        }
    }

    fn add_host_file(&mut self, name: String, size: u64, path: PathBuf, from: String, host: bool) {
        let id = format!("{:x}{}", now_ms(), gen_code());
        self.files.insert(id.clone(), HostFile { name: name.clone(), size, path });
        self.post(ChatLine { kind: LineKind::File, from, text: String::new(), ts: now_ms(), host, file: Some(FileInfo { id, name, size }) });
    }

    fn viewer_file_ctl(&mut self, m: FileCtl) {
        match m {
            FileCtl::File { id, size } => {
                let Some(dl) = self.downloads.get(&id) else { return };
                match std::fs::File::create(&dl.dest) {
                    Ok(file) => self.incoming = Some(Incoming { id: Some(id), name: dl.name.clone(), size, got: 0, file, path: dl.dest.clone(), xfer: dl.xfer }),
                    Err(e) => { let x = dl.xfer; self.xfer_finish(x, format!("Couldn't save: {e}")); }
                }
            }
            FileCtl::FileEnd { id } => {
                let Some(inc) = self.incoming.take() else { return };
                self.downloads.remove(&id);
                drop(inc.file);
                if inc.got != inc.size { self.xfer_finish(inc.xfer, format!("{}: incomplete download", inc.name)); let _ = std::fs::remove_file(&inc.path); }
                else { self.xfer_finish(inc.xfer, format!("Saved {} to {}", inc.name, inc.path.display())); }
            }
            FileCtl::Err { id, text } => {
                if let Some(dl) = id.and_then(|i| self.downloads.remove(&i)) { self.xfer_finish(dl.xfer, "Download failed".into()); }
                self.banner(Some(text));
            }
            _ => {}
        }
    }

    fn share_files(&mut self, paths: Vec<PathBuf>) {
        if self.ended { return; }
        for path in paths {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if !meta.is_file() { continue; }
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            let size = meta.len();
            if size > MAX_FILE { self.banner(Some(format!("{name} is too big (max {}).", fmt_size(MAX_FILE)))); continue; }
            if self.is_host {
                let me = self.my_name.clone();
                self.add_host_file(name, size, path, me, true);
                continue;
            }
            let Some(q) = self.files_q.clone().filter(|_| self.sh.st.lock().unwrap().files_ready) else {
                self.banner(Some("File transfer isn't connected yet (it connects together with the video). Try again in a moment.".into()));
                return;
            };
            let xfer = self.new_xfer(format!("Uploading {name} ({})", fmt_size(size)), size);
            let _ = q.send(FileJob {
                path,
                head: serde_json::to_string(&FileCtl::Up { name: name.clone(), size }).unwrap(),
                tail: serde_json::to_string(&FileCtl::UpEnd).unwrap(),
                xfer, done_text: format!("Sent {name} to the room"),
            });
        }
    }

    fn download(&mut self, id: String, name: String, size: u64, dest: PathBuf) {
        if self.is_host {
            if let Some(f) = self.files.get(&id) {
                let res = std::fs::copy(&f.path, &dest);
                let xfer = self.new_xfer(format!("Saving {name}"), size);
                self.xfer_finish(xfer, match res { Ok(_) => format!("Saved {name} to {}", dest.display()), Err(e) => format!("Couldn't save: {e}") });
            }
            return;
        }
        if self.downloads.contains_key(&id) { return; }
        let Some(fch) = self.fch.clone().filter(|_| self.sh.st.lock().unwrap().files_ready) else {
            self.banner(Some("File transfer isn't connected yet. Try again in a moment.".into()));
            return;
        };
        let xfer = self.new_xfer(format!("Downloading {name} ({})", fmt_size(size)), size);
        self.downloads.insert(id.clone(), PendingDl { name, dest, xfer });
        let _ = fch.send(serde_json::to_string(&FileCtl::Get { id }).unwrap().as_bytes(), false);
    }

    // ------------------------------------------------------------------ stats
    async fn on_tick(&mut self) {
        // expire finished transfer rows
        self.sh.edit(|s| s.transfers.retain(|t| t.finished_at.map(|f| f.elapsed() < Duration::from_secs(6)).unwrap_or(true)));
        if self.is_host {
            if let Some(c) = &self.vcap {
                if c.ended.load(Ordering::Relaxed) {
                    let err = c.error.lock().unwrap().clone();
                    self.stop_share();
                    self.banner(Some(match err { Some(e) => format!("Sharing stopped: {e}"), None => "The window you were sharing was closed.".into() }));
                    return;
                }
            }
            if let Some(e) = self.acap.as_ref().and_then(|a| a.error.lock().unwrap().take()) { self.banner(Some(e)); }
            if self.vcap.is_none() { self.sh.edit(|s| s.stats.clear()); return; }
            let (mut total, mut live, mut head, mut lims, mut enc) = (0.0f64, 0, String::new(), Vec::<String>::new(), String::new());
            let pcs: Vec<(String, PeerConnection)> = self.viewers.iter().filter(|(_, v)| v.name.is_some()).map(|(k, v)| (k.clone(), v.pc.clone())).collect();
            for (id, pc) in pcs {
                if pc.connection_state() != PeerConnectionState::Connected { continue; }
                let Ok(stats) = pc.get_stats().await else { continue };
                for s in stats {
                    if let RtcStats::OutboundRtp(o) = s {
                        if o.stream.kind != "video" { continue; }
                        live += 1;
                        if let Some(r) = self.rate(&id, o.sent.bytes_sent, o.rtc.timestamp) { total += r; }
                        if head.is_empty() { head = format!("{}x{} @ {:.0} fps", o.outbound.frame_width, o.outbound.frame_height, o.outbound.frames_per_second); enc = o.outbound.encoder_implementation.clone(); }
                        let l = format!("{:?}", o.outbound.quality_limitation_reason);
                        if l != "None" && !lims.contains(&l) { lims.push(l); }
                    }
                }
            }
            if self.gpu.is_some() { let n = self.encoder_name.lock().unwrap().clone(); if !n.is_empty() { enc = format!("GPU: {n}"); } }
            let mut text = if head.is_empty() { "Waiting for viewers".to_string() } else { format!("{head} · {enc}") };
            text += &format!("\n{total:.1} Mbps upload → {live} viewer{}", if live == 1 { "" } else { "s" });
            if !lims.is_empty() { text += &format!("\nlimited by: {}", lims.join(", ")); }
            let hdr = self.cap_cfg.hdr_active.load(Ordering::Relaxed);
            if hdr { text += "\nHDR → SDR"; }
            self.sh.edit(|s| { s.stats = text; s.hdr_active = hdr; });
        } else if let Some(pc) = self.vpc.clone() {
            if pc.connection_state() != PeerConnectionState::Connected { return; }
            let Ok(stats) = pc.get_stats().await else { return };
            let (mut line, mut rtt) = (String::new(), None);
            let mut codecs = HashMap::new();
            for s in &stats { if let RtcStats::Codec(c) = s { codecs.insert(c.rtc.id.clone(), c.codec.mime_type.split('/').nth(1).unwrap_or("").to_string()); } }
            for s in stats {
                match s {
                    RtcStats::InboundRtp(i) if i.stream.kind == "video" => {
                        let r = self.rate("in", i.inbound.bytes_received, i.rtc.timestamp).map(|r| format!("{r:.1}")).unwrap_or("…".into());
                        line = format!("{}x{} @ {:.0} fps · {r} Mbps · {}", i.inbound.frame_width, i.inbound.frame_height, i.inbound.frames_per_second,
                            codecs.get(&i.stream.codec_id).cloned().unwrap_or_default());
                    }
                    RtcStats::CandidatePair(c) if c.candidate_pair.nominated => { rtt = Some(c.candidate_pair.current_round_trip_time); }
                    _ => {}
                }
            }
            if let Some(r) = rtt { line += &format!("\n{:.0} ms ping", r * 1000.0); }
            self.sh.edit(|s| s.stats = line);
        }
    }

    /// Mbps since the previous sample for `key` (wall-clock based).
    fn rate(&mut self, key: &str, bytes: u64, _ts: i64) -> Option<f64> {
        let now = Instant::now();
        match self.stats_prev.insert(key.to_string(), (bytes, now)) {
            Some((pb, pt)) => {
                let dt = now.duration_since(pt).as_secs_f64();
                (dt > 0.0 && bytes >= pb).then(|| (bytes - pb) as f64 * 8.0 / dt / 1e6)
            }
            None => None,
        }
    }
}

impl FileJob {
    fn err(id: Option<String>, text: String) -> FileJob {
        FileJob { path: PathBuf::new(), head: serde_json::to_string(&FileCtl::Err { id, text }).unwrap(), tail: String::new(), xfer: 0, done_text: String::new() }
    }
}

fn send_ctl(ch: &DataChannel, m: &Ctl) {
    if ch.state() == DataChannelState::Open {
        if let Ok(s) = serde_json::to_string(m) { let _ = ch.send(s.as_bytes(), false); }
    }
}

fn parse_ice(p: &Value) -> Option<IceCandidate> {
    IceCandidate::parse(p["mid"].as_str().unwrap_or("0"), p["idx"].as_i64().unwrap_or(0) as i32, p["c"].as_str()?).ok()
}

/// One worker per files channel so transfers in one direction never interleave.
fn spawn_file_sender(ch: DataChannel, tx: UnboundedSender<Ev>) -> UnboundedSender<FileJob> {
    let (q_tx, mut q_rx) = unbounded_channel::<FileJob>();
    tokio::spawn(async move {
        while let Some(job) = q_rx.recv().await {
            if job.path.as_os_str().is_empty() { let _ = ch.send(job.head.as_bytes(), false); continue; }
            let res = send_file(&ch, &job, &tx).await;
            if job.xfer != 0 {
                let text = match res { Ok(()) => job.done_text.clone(), Err(e) => format!("Upload failed: {e}") };
                let _ = tx.send(Ev::XferDone { id: job.xfer, text });
            }
        }
    });
    q_tx
}

async fn send_file(ch: &DataChannel, job: &FileJob, tx: &UnboundedSender<Ev>) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(&job.path).await?;
    let total = f.metadata().await?.len();
    let open = |ch: &DataChannel| ch.state() == DataChannelState::Open;
    if !open(ch) { anyhow::bail!("connection closed"); }
    ch.send(job.head.as_bytes(), false).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut buf = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut last_report = Instant::now();
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 { break; }
        while open(ch) && ch.buffered_amount() > 8 * 1024 * 1024 { tokio::time::sleep(Duration::from_millis(5)).await; }
        if !open(ch) { anyhow::bail!("connection closed"); }
        ch.send(&buf[..n], true).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        done += n as u64;
        if job.xfer != 0 && last_report.elapsed() > Duration::from_millis(150) {
            last_report = Instant::now();
            let _ = tx.send(Ev::Xfer { id: job.xfer, done, total });
        }
    }
    ch.send(job.tail.as_bytes(), false).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(())
}

/// Viewer: decode loop -> RGBA frame for the UI.
async fn render_video(track: RtcVideoTrack, sh: Arc<Shared>) {
    let mut stream = NativeVideoStream::new(track);
    let mut seq = 0u64;
    // Decode into a spare buffer and swap whole frames in, so the UI never sees a
    // frame whose pixels don't match its size.
    let mut rgba = Vec::new();
    while let Some(f) = stream.next().await {
        let (w, h) = (f.buffer.width() as usize, f.buffer.height() as usize);
        if w == 0 || h == 0 { continue; }
        rgba.resize(w * h * 4, 0);
        f.buffer.to_argb(VideoFormatType::ABGR, &mut rgba, (w * 4) as u32, w as i32, h as i32);
        seq += 1;
        {
            let mut fr = sh.frame.lock().unwrap();
            std::mem::swap(&mut fr.rgba, &mut rgba);
            (fr.width, fr.height, fr.seq) = (w, h, seq);
        }
        (sh.repaint)();
    }
}

/// Viewer: audio track -> speakers.
async fn play_audio(track: RtcAudioTrack, player: Arc<Player>, sh: Arc<Shared>) {
    let mut stream = NativeAudioStream::new(track, 48_000, 2);
    while let Some(frame) = stream.next().await {
        if let Some(t) = sh.audio_tap.lock().unwrap().as_mut() { t.extend_from_slice(&frame.data); }
        player.push(&frame.data, frame.num_channels);
    }
}

/// Raise bitrate ceilings and enable stereo Opus in the SDP we send.
fn tune_sdp(sdp: &str) -> String {
    let lines: Vec<&str> = sdp.split("\r\n").collect();
    let mut codec_of = HashMap::new();
    for l in &lines {
        if let Some(rest) = l.strip_prefix("a=rtpmap:") {
            if let Some((pt, c)) = rest.split_once(' ') { codec_of.insert(pt.to_string(), c.split('/').next().unwrap_or("").to_uppercase()); }
        }
    }
    let video = "x-google-start-bitrate=6000;x-google-max-bitrate=60000";
    lines.iter().map(|l| {
        if let Some(rest) = l.strip_prefix("a=fmtp:") {
            if let Some((pt, _)) = rest.split_once(' ') {
                match codec_of.get(pt).map(|s| s.as_str()) {
                    Some("OPUS") => return format!("{l};stereo=1;sprop-stereo=1;maxaveragebitrate=256000"),
                    Some("VP8" | "VP9" | "AV1" | "H264") => return format!("{l};{video}"),
                    _ => {}
                }
            }
        }
        l.to_string()
    }).collect::<Vec<_>>().join("\r\n")
}
