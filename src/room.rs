//! The room engine. One tokio task per session owns every peer connection and
//! all room state; WebRTC callbacks and UI commands reach it as `Ev`s. The UI
//! reads `Shared::st` (a snapshot it renders every frame) and sends `Cmd`s.
use crate::audio::{AudioCapture, AudioChoice, LeaveOut};
use crate::files::{self, fmt_size, safe_file_name, send_msg, FileJob, Flow, Out, Part, Progress, Rx, Stop, UploadDir};
use crate::playback::Player;
use crate::people::{self, Channel, Fresh, Key, Memory};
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
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    /// The room file being downloaded, None for uploads.
    pub file: Option<String>,
    /// False while it waits for the ones before it.
    pub started: bool,
    pub done: u64,
    pub total: u64,
    /// Bytes per second, 0 until known.
    pub rate: f64,
    mark: Option<(Instant, u64)>,
    pub finished: Option<String>,
    pub finished_at: Option<Instant>,
}

impl Transfer {
    fn finish(&mut self, text: String) {
        if self.finished.is_none() { self.finished = Some(text); self.finished_at = Some(Instant::now()); }
    }
    fn progress(&mut self, done: u64) {
        self.done = done;
        let now = Instant::now();
        let Some((t, before)) = self.mark else { self.mark = Some((now, done)); return };
        let dt = now.duration_since(t).as_secs_f64();
        if dt < 0.7 { return; }
        let r = done.saturating_sub(before) as f64 / dt;
        self.rate = if self.rate > 0.0 { self.rate * 0.6 + r * 0.4 } else { r };
        self.mark = Some((now, done));
    }
    /// "12.0 MB of 80.0 MB, 9.1 MB/s, 8 s left"
    pub fn detail(&self) -> String {
        if !self.started { return "Waiting its turn".into(); }
        let mut t = format!("{} of {}", fmt_size(self.done), fmt_size(self.total));
        if self.rate > 1.0 {
            let s = (self.total.saturating_sub(self.done) as f64 / self.rate).ceil();
            t += &format!(", {}/s, ", fmt_size(self.rate as u64));
            t += &if s < 60.0 { format!("{s:.0} s left") } else if s < 3600.0 { format!("{:.0} min left", (s / 60.0).ceil()) } else { format!("{:.1} h left", s / 3600.0) };
        }
        t
    }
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
    /// Files that can be downloaded from the room, oldest first.
    pub files: Vec<FileEntry>,
    /// Where files saved during this session went, by file id.
    pub saved: HashMap<String, PathBuf>,
    /// Host: space taken by files viewers uploaded, including unfinished ones.
    pub uploads_bytes: u64,
    pub uploads_count: usize,
    /// Host: space left on the drive that holds the uploads.
    pub disk_free: Option<u64>,
    /// Host: downloads by viewers that are running or waiting.
    pub sending: usize,
    pub viewers: usize,
    /// Host: people at the door.
    pub requests: Vec<Request>,
    /// Host: viewers in the room, longest first.
    pub people: Vec<Person>,
    /// Viewer: the host is being asked to let this person in.
    pub waiting: bool,
    /// Viewer: the connection was lost and is being set up again.
    pub reconnecting: bool,
    /// Whose turn it is to stream, when it isn't the host's.
    pub streamer: String,
    /// Host: viewers who asked to stream.
    pub turn_asks: Vec<Person>,
    /// Viewer: may stream now.
    pub my_turn: bool,
    /// Viewer: asked to stream, no answer yet.
    pub asked: bool,
    /// Viewer: the host's version lets others stream.
    pub can_ask: bool,
}

/// Someone who wants to join. `old`: their version can't say who they are.
#[derive(Clone, Debug, PartialEq)]
pub struct Request { pub peer: String, pub name: String, pub old: bool }
/// `can_stream`: their version can.
#[derive(Clone, Debug, PartialEq)]
pub struct Person { pub peer: String, pub name: String, pub can_stream: bool }

impl State {
    /// Whose screen it is.
    pub fn whose(&self) -> &str { if self.streamer.is_empty() { &self.host_name } else { &self.streamer } }
    /// Something would be cut off if the room was left now.
    pub fn busy(&self) -> bool {
        self.phase == Phase::InRoom && (self.sending > 0 || self.transfers.iter().any(|t| t.finished.is_none()))
    }
    fn add_file(&mut self, f: FileEntry) { if !self.files.iter().any(|x| x.id == f.id) { self.files.push(f); } }
    fn drop_files(&mut self, ids: &[String]) {
        self.files.retain(|f| !ids.contains(&f.id));
        for l in &mut self.lines { if l.file.as_ref().is_some_and(|f| ids.contains(&f.id)) { l.file_gone(); } }
    }
}

pub struct Shared {
    pub st: Mutex<State>,
    pub frame: Mutex<RemoteFrame>,
    pub preview: Arc<Mutex<Preview>>,
    pub volume: Arc<AtomicU32>,
    /// Self-test only: when Some, received audio (48 kHz stereo) is copied here.
    pub audio_tap: Mutex<Option<Vec<i16>>>,
    /// The session is over and its temporary files are gone.
    pub closed: AtomicBool,
    /// Called on changes; true when only a new picture of the stream arrived.
    pub repaint: Box<dyn Fn(bool) + Send + Sync>,
}

impl Shared {
    pub fn new(repaint: impl Fn(bool) + Send + Sync + 'static) -> Arc<Shared> {
        Arc::new(Shared {
            st: Mutex::new(State::default()),
            frame: Mutex::new(RemoteFrame::default()),
            preview: Arc::new(Mutex::new(Preview::default())),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            audio_tap: Mutex::new(None),
            closed: AtomicBool::new(false),
            repaint: Box::new(repaint),
        })
    }
    fn edit(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.st.lock().unwrap());
        (self.repaint)(false);
    }
}

#[derive(Clone, Debug)]
pub struct Turn { pub url: String, pub user: String, pub pass: String }

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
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

#[derive(Clone)]
pub enum Mode {
    /// `again`: open the last room again, with its code and chat, instead of a new one.
    Host { name: String, codec: String, turn: Option<Turn>, me: Arc<Memory>, again: bool },
    Join { name: String, code: String, codec: String, turn: Option<Turn>, me: Arc<Memory> },
}

#[derive(Debug)]
pub enum Cmd {
    Say(String),
    StartShare { video: VideoChoice, audio: AudioChoice },
    StopShare,
    SetAudio(AudioChoice),
    /// Programs to keep out of the system audio, by file name.
    LeaveOut(Vec<String>),
    /// Host: let a viewer stream (`Person::peer`), or not.
    GiveTurn(String),
    DenyTurn(String),
    /// Host: end a viewer's turn to stream.
    TakeBack,
    /// Viewer: would like to stream; no longer wants to.
    AskTurn,
    HandBack,
    Quality(Quality),
    ShareFiles(Vec<PathBuf>),
    /// Save a file from the room as `dest`.
    Download { id: String, dest: PathBuf },
    /// Save several files into a folder, without replacing anything there.
    DownloadAll { ids: Vec<String>, dir: PathBuf },
    /// Stop a transfer (`Transfer::id`).
    Cancel(u64),
    /// Host: take files out of the room. Uploaded copies are deleted, the host's own files are not.
    Remove(Vec<String>),
    /// Host: let someone in (`Request::peer`), and from now on without asking.
    Admit(String),
    Refuse(String),
    /// Host: remove a viewer (`Person::peer`), who has to be let in again to come back.
    Kick(String),
    /// Self-test, host: all connections break.
    Cut,
    Leave,
}

/// Start a session; returns the command sender. The session ends on `Cmd::Leave`
/// or when the room goes away; `State::phase` becomes `Ended`.
pub fn start(rt: &tokio::runtime::Handle, shared: Arc<Shared>, mode: Mode) -> UnboundedSender<Cmd> {
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<Cmd>();
    let (ev_tx, mut ev_rx) = unbounded_channel::<Ev>();
    let fwd = ev_tx.clone();
    rt.spawn(async move { while let Some(c) = cmd_rx.recv().await { if fwd.send(Ev::Cmd(c)).is_err() { return; } }
        let _ = fwd.send(Ev::Cmd(Cmd::Leave)); // the UI let go of the room
    });
    let (handle, sh) = (rt.clone(), shared.clone());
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
        drop(eng);
        sh.closed.store(true, Ordering::Release);
    });
    cmd_tx
}

// ============================================================================
// Engine internals
// ============================================================================

enum Ev {
    Cmd(Cmd),
    /// From connection attempt number `.0`
    Sig(u32, SigEvent),
    Ice { peer: String, c: IceCandidate },
    PcState { peer: String, s: PeerConnectionState },
    ChOpen { peer: String, label: String },
    ChClosed { peer: String, label: String },
    Data { peer: String, label: String, binary: bool, data: Vec<u8> },
    ViewerChannel(String, DataChannel),
    /// About connection `n` to someone watching (`Some`) or to whoever streams (`None`).
    Cast { peer: Option<String>, n: u32, what: CastEv },
    Send { xfer: u64, p: Progress },
    Saved { xfer: u64, id: String, name: String, res: Result<PathBuf, String> },
    Tick,
}

enum CastEv { Ice(IceCandidate), State(PeerConnectionState) }

/// Host: an upload being received.
struct Incoming { name: String, part: Part, xfer: u64 }

/// Viewer: a download that was asked for. The host answers them in order.
struct Want {
    id: String,
    name: String,
    size: u64,
    dest: PathBuf,
    xfer: u64,
    part: Option<Part>,
    started: bool,
    /// Cancelled or failed; whatever still arrives is thrown away.
    dropped: bool,
}

/// Host: a file on its way to a viewer.
struct Sending { xfer: u64, peer: String, id: String, stop: Stop }

/// Host: someone who said hello and may not have been let in yet.
struct Hand { eph: Key, script: Vec<u8>, chan: Channel, hi: Value, who: Option<Who>, seen: Instant }
/// Who someone proved to be. `run` stays the same while their app reconnects.
#[derive(Clone)]
struct Who { name: String, key: Key, run: String }
/// Host: waiting for an answer to "let them in?". `who`: None for versions up to 0.5.0.
struct Ask { peer: String, who: Option<Who>, seen: Instant }

/// Viewer: one attempt to get into the room.
struct Attempt {
    began: Instant,
    open: bool,
    fresh: Fresh,
    chan: Option<Channel>,
    host_key: Option<Key>,
    host_eph: Option<Key>,
    /// Last sign of life from the host.
    heard: Option<Instant>,
    /// Someone other than the host met before answered.
    impostor: bool,
    /// When the offer was taken, and the answer to it (repeated until it works).
    answered: Option<(Instant, Value)>,
}
impl Attempt {
    fn new() -> Attempt { Attempt { began: Instant::now(), open: false, fresh: Fresh::new(), chan: None, host_key: None, host_eph: None, heard: None, impostor: false, answered: None } }
}

const NO_CONNECTION: &str = "Couldn't connect to the host. One of your networks is blocking peer-to-peer traffic; try again, or set up a TURN relay (Advanced, on the start screen).";
const RECONNECT_FOR: Duration = Duration::from_secs(5 * 60);
/// How often a viewer repeats itself while waiting for the host, in seconds.
const KNOCK_EVERY: u32 = 3;

/// Host: the viewer whose turn it is to stream. Their picture goes straight to everyone; `live` while it does.
///
/// `gone`: the connection to them broke; they keep their turn for a moment, as the picture doesn't need it.
struct Guest { peer: String, name: String, who: Option<Who>, live: bool, gone: Option<Instant> }
const KEEP_TURN: Duration = Duration::from_secs(30);

/// Whoever streams as a guest: the connection to one of those watching.
struct Cast {
    n: u32,
    pc: PeerConnection,
    vsender: RtpSender,
    asender: RtpSender,
    remote_set: bool,
    pending_ice: Vec<IceCandidate>,
    /// Since when it isn't connected.
    down: Option<Instant>,
    tries: u32,
}

/// The connection to a guest who streams.
struct Watch { n: u32, pc: PeerConnection, _player: Arc<Player> }

struct Viewer {
    name: Option<String>,
    cast: u8,
    who: Option<Who>,
    /// None for versions up to 0.5.0, which talk openly to anyone with the code.
    chan: Option<Channel>,
    since: Instant,
    /// It was here a moment ago and lost the connection.
    back: bool,
    pc: PeerConnection,
    ctl: DataChannel,
    vsender: RtpSender,
    asender: RtpSender,
    incoming: Option<Incoming>,
    fch: DataChannel,
    files_q: UnboundedSender<Out>,
    flow: Arc<Flow>,
    rx: Rx,
    remote_set: bool,
    /// What it was sent to connect, to repeat if it doesn't answer.
    told: Vec<(&'static str, Value)>,
    /// When the connection was lost, unless it came back.
    lost: Option<Instant>,
    pending_ice: Vec<IceCandidate>,
}

/// `stored`: an uploaded copy in the upload folder, which exists only while `_keep` is open.
/// Otherwise it is the host's own file: never delete it.
struct HostFile { name: String, size: u64, path: PathBuf, stored: bool, _keep: Option<std::fs::File> }

struct Engine {
    me: Arc<Memory>,
    ticks: u32,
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
    /// Own uploads (viewer) and saves (host) that can be cancelled, by transfer.
    stops: HashMap<u64, Stop>,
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
    leave_out: LeaveOut,
    guest: Option<Guest>,
    turn_asks: Vec<String>,
    // ---- streaming by viewers ----
    my_turn: bool,
    casts: HashMap<String, Cast>,
    cast_n: u32,
    watch: Option<Watch>,
    /// A guest streams, and no picture has come yet.
    watch_since: Option<Instant>,
    files: HashMap<String, HostFile>,
    history: Vec<ChatLine>,
    upload_dir: Option<UploadDir>,
    sending: Vec<Sending>,
    hands: HashMap<String, Hand>,
    asks: Vec<Ask>,
    /// People turned away a moment ago, by key (or peer id for old versions).
    refused: HashMap<String, Instant>,
    again: bool,
    /// The chat has lines that aren't saved yet.
    unsaved: bool,
    // ---- viewer ----
    want_name: String,
    run: String,
    attempt: Attempt,
    /// Number of the attempt; what earlier connections still report is ignored.
    link: u32,
    links: Arc<std::sync::atomic::AtomicU32>,
    tries: u32,
    lost_at: Option<Instant>,
    unstable: Option<Instant>,
    host_id: String,
    vpc: Option<PeerConnection>,
    ctl: Option<DataChannel>,
    files_q: Option<UnboundedSender<Out>>,
    fch: Option<DataChannel>,
    flow: Arc<Flow>,
    rx: Rx,
    wants: VecDeque<Want>,
    /// Where running downloads will be saved, by transfer, so two never get the same name.
    dests: HashMap<u64, PathBuf>,
    pending_ice: Vec<IceCandidate>,
    joined: bool,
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

impl Engine {
    fn new(sh: Arc<Shared>, rt: tokio::runtime::Handle, tx: UnboundedSender<Ev>, mode: &Mode) -> Engine {
        let factory = PeerConnectionFactory::default();
        let gpu = match mode { Mode::Host { codec, .. } | Mode::Join { codec, .. } => GpuCodec::from_setting(codec) };
        let res = VideoResolution { width: 1920, height: 1080 };
        let video_src = if gpu.is_some() { NativeVideoSource::new_encoded(res) } else { NativeVideoSource::new(res, true) };
        let audio_src = NativeAudioSource::new(AudioSourceOptions::default(), crate::audio::SAMPLE_RATE, crate::audio::CHANNELS, 100);
        let video_track = factory.create_video_track("screen", video_src.clone());
        let audio_track = factory.create_audio_track("audio", audio_src.clone());
        let (turn, is_host, codec, me, again) = match mode {
            Mode::Host { turn, codec, me, again, .. } => (turn.clone(), true, codec.clone(), me.clone(), *again),
            Mode::Join { turn, codec, me, .. } => (turn.clone(), false, codec.clone(), me.clone(), false),
        };
        Engine {
            me, again, ticks: 0, hands: HashMap::new(), asks: Vec::new(), refused: HashMap::new(), unsaved: false,
            want_name: String::new(), run: people::hex(&people::random::<8>()), attempt: Attempt::new(), link: 0, links: Arc::default(), tries: 0, lost_at: None, unstable: None,
            sh, rt, tx, factory, ice: ice_servers(&turn), sig: None, is_host, my_name: String::new(), code: String::new(),
            ended: false, next_xfer: 1, stops: HashMap::new(), stats_prev: HashMap::new(),
            codec, gpu, cap_cfg: Arc::new(CaptureCfg::default()), encoder_name: Arc::new(Mutex::new(String::new())),
            video_src, audio_src, video_track, audio_track, viewers: HashMap::new(), quality: Quality::default(),
            vcap: None, acap: None, audio_choice: AudioChoice::None, leave_out: LeaveOut::default(), guest: None, turn_asks: Vec::new(),
            my_turn: false, casts: HashMap::new(), cast_n: 0, watch: None, watch_since: None, files: HashMap::new(), history: Vec::new(),
            upload_dir: None, sending: Vec::new(),
            host_id: String::new(), vpc: None, ctl: None, files_q: None, fch: None, flow: Arc::default(), rx: Rx::default(), wants: VecDeque::new(), dests: HashMap::new(),
            pending_ice: Vec::new(), joined: false, _player: None,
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

    fn new_xfer(&mut self, label: String, total: u64, file: Option<String>) -> u64 {
        let id = self.next_xfer; self.next_xfer += 1;
        self.sh.edit(|s| s.transfers.push(Transfer { id, label, file, started: false, done: 0, total, rate: 0.0, mark: None, finished: None, finished_at: None }));
        id
    }
    fn xfer_edit(&self, id: u64, f: impl FnOnce(&mut Transfer)) {
        self.sh.edit(|s| if let Some(t) = s.transfers.iter_mut().find(|t| t.id == id) { f(t) });
    }
    fn xfer_started(&self, id: u64) { self.xfer_edit(id, |t| { t.started = true; t.progress(0); }); }
    fn xfer_finish(&self, id: u64, text: String) { self.xfer_edit(id, |t| t.finish(text)); }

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
                self.want_name = self.my_name.clone();
                self.code = clean_code(&code);
                self.host_id = "host".into();
                self.sh.edit(|s| { s.is_host = false; s.status = "Joining…".into(); s.tone = Tone::Warn; });
                self.connect_try().await;
            }
        }
    }

    async fn open_host_signaling(&mut self) {
        match self.me.room().filter(|_| self.again) {
            Some(r) => {
                let mut lines = r.chat;
                for l in &mut lines { l.file_gone(); }
                self.code = r.code;
                self.history = lines.clone();
                self.sh.edit(|s| s.lines = lines);
            }
            None => { self.again = false; self.code = gen_code(); }
        }
        self.connect_signaling("host".into()).await;
    }

    async fn connect_signaling(&mut self, id: String) {
        match Signaling::connect(&self.code, id).await {
            Ok((sig, mut rx)) => {
                self.sig = Some(sig);
                let tx = self.tx.clone();
                let n = self.link;
                let now = self.links.clone();
                tokio::spawn(async move { while let Some(e) = rx.recv().await { if now.load(Ordering::Relaxed) != n || tx.send(Ev::Sig(n, e)).is_err() { break; } } });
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
        for s in self.stops.values() { s.store(files::CANCELLED, Ordering::Relaxed); }
        for v in self.viewers.values() { v.pc.close(); }
        self.viewers.clear();
        self.close_casts();
        self.wants.clear();
        if let Some(pc) = &self.vpc { pc.close(); }
        self.vpc = None;
        self._player = None;
        if let Some(sig) = &self.sig { sig.close(); }
        if self.is_host { self.save_room(); }
        self.files.clear();
        self.upload_dir = None; // deletes it
    }

    /// Returns false when the session is over.
    async fn handle(&mut self, ev: Ev) -> bool {
        match ev {
            Ev::Cmd(Cmd::Leave) => {
                if self.is_host { self.broadcast(&Ctl::End); }
                if let Some(ctl) = self.ctl.as_ref().filter(|_| self.my_turn) { send_ctl(ctl, &Ctl::HandBack); }
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.sh.edit(|s| { s.phase = Phase::Ended; s.banner = None; });
                return false;
            }
            Ev::Cmd(c) => self.on_cmd(c).await,
            Ev::Sig(n, e) => if n == self.link { self.on_sig(e).await },
            Ev::Ice { peer, c } => {
                let payload = json!({ "c": c.candidate(), "mid": c.sdp_mid(), "idx": c.sdp_mline_index() });
                if !self.is_host { if peer == self.link_name() { self.tell_host("ice", &payload); } return true; }
                self.tell(&peer, "ice", &payload);
                if let Some(v) = self.viewers.get_mut(&peer).filter(|v| !v.remote_set) { v.told.push(("ice", payload)); }
            }
            // A viewer only listens to its current connection.
            Ev::PcState { ref peer, .. } | Ev::ChOpen { ref peer, .. } | Ev::ChClosed { ref peer, .. } | Ev::Data { ref peer, .. } | Ev::ViewerChannel(ref peer, _)
                if !self.is_host && *peer != self.link_name() => {}
            Ev::PcState { peer, s } => { trace(&format!("{} pc {:?}", self.is_host, s)); self.on_pc_state(peer, s).await }
            Ev::ChOpen { peer, label } => { trace(&format!("{} open {label}", self.is_host)); self.on_ch_open(peer, label) }
            Ev::ChClosed { peer, label } => self.on_ch_closed(peer, label).await,
            Ev::Data { peer, label, binary, data } => self.on_data(peer, label, binary, data).await,
            Ev::ViewerChannel(_, ch) => { trace(&format!("viewer got channel {} state {:?}", ch.label(), ch.state())); self.attach_viewer_channel(ch) }
            Ev::Cast { peer, n, what } => self.on_cast(peer, n, what).await,
            Ev::Send { xfer, p } => self.on_send(xfer, p),
            Ev::Saved { xfer, id, name, res } => { self.stops.remove(&xfer); self.saved(xfer, id, &name, res); }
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
            Cmd::LeaveOut(names) => *self.leave_out.lock().unwrap() = names,
            Cmd::GiveTurn(peer) => if self.is_host { self.give_turn(peer) },
            Cmd::DenyTurn(peer) => if self.is_host {
                self.turn_asks.retain(|p| *p != peer);
                if let Some(v) = self.viewers.get(&peer) { send_ctl(&v.ctl, &Ctl::Turn { on: false }); }
                self.roster();
            },
            Cmd::TakeBack => if self.is_host { self.end_guest("The host took the stream back."); },
            Cmd::AskTurn => if let Some(ctl) = self.ctl.as_ref().filter(|_| !self.is_host && !self.my_turn) {
                send_ctl(ctl, &Ctl::AskTurn);
                self.sh.edit(|s| s.asked = true);
            },
            Cmd::HandBack => if self.my_turn {
                self.lose_turn();
                if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::HandBack); }
            },
            Cmd::Quality(q) => { self.quality = q; self.update_cap_cfg(); self.apply_quality_all(); }
            Cmd::ShareFiles(paths) => self.share_files(paths),
            Cmd::Download { id, dest } => self.download(id, dest),
            Cmd::DownloadAll { ids, dir } => {
                {
                    let st = self.sh.st.lock().unwrap();
                    self.dests.retain(|x, _| st.transfers.iter().any(|t| t.id == *x && t.finished.is_none()));
                }
                for id in ids {
                    let Some(name) = self.sh.st.lock().unwrap().files.iter().find(|f| f.id == id).map(|f| safe_file_name(&f.name)) else { continue };
                    let dest = files::free_name(&dir, &name, |p| self.dests.values().any(|d| d.as_os_str().eq_ignore_ascii_case(p.as_os_str())));
                    self.download(id, dest);
                }
            }
            Cmd::Cancel(xfer) => self.cancel(xfer),
            Cmd::Remove(ids) => if self.is_host { self.remove_files(ids) },
            Cmd::Admit(peer) => if let Some(i) = self.asks.iter().position(|a| a.peer == peer) {
                if let Some(w) = self.asks.remove(i).who { self.me.befriend(&w.key, &w.name); }
                self.show_requests();
                self.let_in(peer).await;
            },
            Cmd::Refuse(peer) => if let Some(i) = self.asks.iter().position(|a| a.peer == peer) {
                let a = self.asks.remove(i);
                self.refused.insert(a.who.map(|w| people::hex(&w.key)).unwrap_or(a.peer), Instant::now());
                self.tell(&peer, "no", &json!({}));
                self.show_requests();
            },
            Cmd::Cut => for v in self.viewers.values() { v.pc.close(); },
            Cmd::Kick(peer) => if self.is_host { self.kick(&peer) },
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
                    self.sys(format!("{} Give your friends the code \"{code}\" so they can join.", if self.again { "Room opened again." } else { "Room created." }));
                    self.save_room();
                } else {
                    self.attempt.open = true;
                    self.knock();
                }
            }
            SigEvent::Error(msg) => if self.sh.st.lock().unwrap().phase == Phase::Connecting {
                self.fail(format!("Couldn't reach the room servers ({msg}). Check your internet connection; some networks block port 8883."));
            },
            SigEvent::Message { src, kind, payload } => self.on_sig_msg(src, kind, payload).await,
        }
    }

    async fn on_sig_msg(&mut self, src: String, kind: String, p: Value) {
        if self.is_host { self.host_sig(src, kind, p).await } else if src == self.host_id { self.viewer_sig(kind, p).await }
    }

    /// Messages to a viewer are sealed, unless it has an older version.
    fn tell(&self, peer: &str, kind: &str, payload: &Value) {
        let Some(sig) = &self.sig else { return };
        match self.viewers.get(peer).map(|v| v.chan.as_ref()).unwrap_or_else(|| self.hands.get(peer).map(|h| &h.chan)) {
            Some(c) => sig.send(peer, "sec", c.seal(kind, payload)),
            None => sig.send(peer, kind, payload.clone()),
        }
    }
    fn tell_host(&self, kind: &str, payload: &Value) {
        let Some(sig) = &self.sig else { return };
        match &self.attempt.chan {
            Some(c) => sig.send(&self.host_id, "sec", c.seal(kind, payload)),
            None => sig.send(&self.host_id, kind, payload.clone()),
        }
    }

    // -------------------------------------------------------- host: the door
    async fn host_sig(&mut self, src: String, kind: String, p: Value) {
        if !src.starts_with("v-") || src.len() > 40 { return; }
        match kind.as_str() {
            "join" if p["v"].as_u64().unwrap_or(0) >= 1 => {
                let Some(eph) = people::key(&p["eph"]) else { return };
                if self.viewers.contains_key(&src) { return; }
                if self.hands.get(&src).is_none_or(|h| h.eph != eph) {
                    if self.hands.len() >= 200 { return; }
                    let fresh = Fresh::new();
                    let script = people::script(&self.code, &src, &eph, &fresh.eph);
                    let Some(chan) = fresh.channel(&eph, &script, true) else { return };
                    let hi = json!({ "eph": people::hex(&fresh.eph), "pk": people::hex(&self.me.key()), "sig": self.me.sign("host", &script) });
                    self.hands.insert(src.clone(), Hand { eph, script, chan, hi, who: None, seen: Instant::now() });
                }
                if let (Some(sig), Some(h)) = (&self.sig, self.hands.get(&src)) { sig.send(&src, "hi", h.hi.clone()); }
            }
            "join" => match self.viewers.get(&src) {
                Some(v) if v.chan.is_none() => self.repeat_offer(&src),
                Some(_) => {}
                None => if !self.hands.contains_key(&src) { self.ask(src, None) },
            },
            "sec" => {
                let chan = self.viewers.get(&src).map(|v| v.chan.as_ref()).unwrap_or_else(|| self.hands.get(&src).map(|h| &h.chan));
                let Some((kind, p)) = chan.and_then(|c| c.open(&p)) else { return };
                if kind != "ask" { self.host_answer(&src, &kind, p).await; return; }
                if self.viewers.contains_key(&src) { self.repeat_offer(&src); return; }
                let (Some(h), Some(key)) = (self.hands.get_mut(&src), people::key(&p["pk"])) else { return };
                if !people::verify(&key, "viewer", &h.script, &p["sig"]) { return; }
                let who = Who { name: clean_name(p["name"].as_str().unwrap_or("")), key, run: p["run"].as_str().unwrap_or("").chars().take(40).collect() };
                (h.who, h.seen) = (Some(who.clone()), Instant::now());
                if self.me.is_friend(&key) {
                    self.me.befriend(&key, &who.name); // may have a new name
                    self.asks.retain(|a| a.peer != src);
                    self.show_requests();
                    self.let_in(src).await;
                } else { self.ask(src, Some(who)); }
            }
            _ => if self.viewers.get(&src).is_some_and(|v| v.chan.is_none()) { self.host_answer(&src, &kind, p).await },
        }
    }

    async fn host_answer(&mut self, src: &str, kind: &str, p: Value) {
        let Some(v) = self.viewers.get_mut(src) else { return };
        match kind {
            "answer" if !v.remote_set => {
                let Ok(desc) = SessionDescription::parse(p["sdp"].as_str().unwrap_or(""), SdpType::Answer) else { return };
                if v.pc.set_remote_description(desc).await.is_ok() {
                    v.remote_set = true;
                    for c in v.pending_ice.drain(..) { let _ = v.pc.add_ice_candidate(c).await; }
                }
                self.apply_quality(src);
            }
            "ice" => {
                let Some(c) = parse_ice(&p) else { return };
                if v.remote_set { let _ = v.pc.add_ice_candidate(c).await; } else { v.pending_ice.push(c); }
            }
            _ => {}
        }
    }

    /// Still asking: the brokers can lose messages, so answer again.
    fn repeat_offer(&self, peer: &str) {
        let Some(v) = self.viewers.get(peer).filter(|v| !v.remote_set) else { return };
        for (kind, payload) in &v.told { self.tell(peer, kind, payload); }
    }

    /// Someone waits at the door until the host decides.
    fn ask(&mut self, peer: String, who: Option<Who>) {
        let id = who.as_ref().map(|w| people::hex(&w.key)).unwrap_or_else(|| peer.clone());
        if self.refused.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) { self.tell(&peer, "no", &json!({})); return; }
        self.tell(&peer, "wait", &json!({}));
        let same = |a: &Ask| a.peer == peer || a.who.as_ref().zip(who.as_ref()).is_some_and(|(a, b)| a.key == b.key);
        match self.asks.iter().position(same) {
            Some(i) => self.asks[i] = Ask { peer, who, seen: Instant::now() },
            None if self.asks.len() < 10 => self.asks.push(Ask { peer, who, seen: Instant::now() }),
            None => return,
        }
        self.show_requests();
    }
    fn show_requests(&self) {
        let list: Vec<Request> = self.asks.iter().map(|a| Request { peer: a.peer.clone(), name: a.who.as_ref().map(|w| w.name.clone()).unwrap_or_default(), old: a.who.is_none() }).collect();
        if self.sh.st.lock().unwrap().requests != list { self.sh.edit(|s| s.requests = list); }
    }

    async fn let_in(&mut self, peer: String) {
        let hand = self.hands.remove(&peer);
        let (who, chan) = match hand { Some(h) => (h.who, Some(h.chan)), None => (None, None) };
        // The same person's lost connection, if they are coming back.
        let old = who.as_ref().and_then(|w| self.viewers.iter().find(|(_, v)| v.who.as_ref().is_some_and(|o| o.key == w.key && o.run == w.run)).map(|(p, _)| p.clone()));
        let back = old.and_then(|p| self.forget_viewer(&p)).is_some_and(|v| { v.pc.close(); v.name.is_some() });
        // Their turn to stream survives that.
        if let (Some(g), Some(w)) = (&mut self.guest, &who) && g.who.as_ref().is_some_and(|o| o.key == w.key && o.run == w.run) { g.peer = peer.clone(); }
        self.host_add_viewer(peer, who, chan, back).await;
    }

    fn kick(&mut self, peer: &str) {
        if self.guest.as_ref().is_some_and(|g| g.peer == peer) { self.end_guest(""); }
        let Some(v) = self.forget_viewer(peer) else { return };
        if let Some(w) = &v.who { self.me.unfriend(&people::hex(&w.key)); }
        send_ctl(&v.ctl, &Ctl::Kicked);
        let n = v.name.clone().unwrap_or_default();
        tokio::spawn(async move { tokio::time::sleep(Duration::from_millis(300)).await; v.pc.close(); });
        self.sys(format!("{n} was removed by the host."));
        self.roster();
    }

    fn save_room(&mut self) {
        // Until the room is open, the last one is kept.
        if self.sh.st.lock().unwrap().code.is_empty() { return; }
        self.unsaved = false;
        self.me.keep_room(&self.code, &self.history);
    }

    // ------------------------------------------------- viewer: getting in
    fn link_name(&self) -> String { format!("host/{}", self.link) }

    /// Starts over with a new connection to the brokers.
    async fn connect_try(&mut self) {
        self.link += 1;
        self.links.store(self.link, Ordering::Relaxed);
        if let Some(sig) = self.sig.take() { sig.close(); }
        if let Some(pc) = self.vpc.take() { pc.close(); }
        (self.ctl, self.fch, self.files_q, self._player, self.unstable) = (None, None, None, None, None);
        (self.flow, self.rx) = (Arc::default(), Rx::default());
        if let Some(w) = self.watch.take() { w.pc.close(); }
        self.watch_since = None;
        self.clear_picture();
        self.pending_ice.clear();
        self.attempt = Attempt::new();
        let id: String = people::random::<12>().iter().map(|b| CODE_CHARS[*b as usize % CODE_CHARS.len()] as char).collect();
        self.connect_signaling(format!("v-{id}")).await;
    }

    /// Says hello, or asks to be let in once there is a private channel.
    fn knock(&self) {
        let (Some(sig), None) = (&self.sig, &self.vpc) else { return };
        let a = &self.attempt;
        match (&a.chan, a.host_eph) {
            (Some(_), Some(eph)) => {
                let script = people::script(&self.code, &sig.id, &a.fresh.eph, &eph);
                self.tell_host("ask", &json!({ "name": self.want_name, "pk": people::hex(&self.me.key()), "sig": self.me.sign("viewer", &script), "run": self.run }));
            }
            _ => sig.send(&self.host_id, "join", json!({ "v": 1, "eph": people::hex(&a.fresh.eph) })),
        }
    }

    async fn viewer_sig(&mut self, kind: String, p: Value) {
        let known = self.me.host_of(&self.code);
        match kind.as_str() {
            "hi" => {
                let Some(sig) = &self.sig else { return };
                let (None, Some(eph), Some(pk)) = (&self.attempt.chan, people::key(&p["eph"]), people::key(&p["pk"])) else { return };
                let script = people::script(&self.code, &sig.id, &self.attempt.fresh.eph, &eph);
                if !people::verify(&pk, "host", &script, &p["sig"]) { return; }
                if known.is_some_and(|k| k != pk) { self.attempt.impostor = true; return; }
                let Some(chan) = self.attempt.fresh.channel(&eph, &script, false) else { return };
                let a = &mut self.attempt;
                (a.chan, a.host_key, a.host_eph, a.heard) = (Some(chan), Some(pk), Some(eph), Some(Instant::now()));
                self.knock();
            }
            "sec" => {
                let Some((kind, p)) = self.attempt.chan.as_ref().and_then(|c| c.open(&p)) else { return };
                self.attempt.heard = Some(Instant::now());
                match kind.as_str() {
                    "wait" => if self.vpc.is_none() && !self.sh.st.lock().unwrap().waiting {
                        self.sh.edit(|s| { s.waiting = true; s.status = "Waiting for the host to let you in…".into(); });
                    },
                    "no" => self.turned_away("The host didn't let you in."),
                    _ => self.viewer_offer(&kind, p).await,
                }
            }
            // A host up to 0.5.0. One met before is newer, so then it is someone else.
            _ if self.attempt.chan.is_none() && known.is_none() => {
                self.attempt.heard = Some(Instant::now());
                self.viewer_offer(&kind, p).await;
            }
            _ => {}
        }
    }

    async fn viewer_offer(&mut self, kind: &str, p: Value) {
        match kind {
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

    fn turned_away(&mut self, text: &str) {
        if self.lost_at.is_some() { self.room_ended(text) } else { self.fail(text.into()) }
    }

    /// The connection to the host is gone although the room didn't end.
    async fn lost_connection(&mut self) {
        if self.ended || !self.joined { return; }
        self.joined = false;
        self.lost_at = Some(Instant::now());
        self.tries = 0;
        for s in self.stops.values() { s.store(files::CANCELLED, Ordering::Relaxed); }
        self.wants.clear();
        self.sh.edit(|s| {
            s.reconnecting = true; s.remote_sharing = false; s.files_ready = false; s.stats.clear();
            s.status = "Reconnecting…".into(); s.tone = Tone::Warn;
            s.lines.push(ChatLine::system("Connection lost. Reconnecting…"));
            for x in &mut s.transfers { x.finish("Transfer interrupted: the connection was lost".into()); }
        });
        self.connect_try().await;
    }

    /// Every second: repeats what may have got lost, and notices when it is time to give up.
    async fn watch_connection(&mut self) {
        if self.ended { return; }
        if self.joined {
            if self.unstable.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) { self.lost_connection().await; }
            return;
        }
        if self.lost_at.is_some_and(|t| t.elapsed() > RECONNECT_FOR) { self.room_ended("The connection was lost, and the host couldn't be reached for 5 minutes."); return; }
        let repeat = self.ticks % KNOCK_EVERY == 0;
        let a = &self.attempt;
        if let Some((t, answer)) = &a.answered {
            if t.elapsed() < Duration::from_secs(20) { if repeat { let m = answer.clone(); self.tell_host("answer", &m); } return; }
            self.tries += 1;
            if self.lost_at.is_some() || self.tries < 2 { self.connect_try().await } else { self.fail(NO_CONNECTION.into()) }
            return;
        }
        if repeat && a.open { self.knock(); }
        if self.lost_at.is_some() { return; }
        let waited = a.began.elapsed().as_secs();
        if let Some(h) = a.heard {
            if h.elapsed() > Duration::from_secs(25) { self.fail("The host stopped answering. They may have closed the room.".into()); }
        } else if a.impostor && waited > 8 {
            self.fail(format!("Someone answered for room \"{}\", but it isn't the host you met there before, so you weren't connected. If your friend has a new PC or reinstalled Windows, ask them to create a new room.", self.code));
        } else if waited > if a.open { 15 } else { 25 } {
            self.fail(format!("No room found with code \"{}\". Check the code with the host, and make sure their room is still open.", self.code));
        }
    }

    // ------------------------------------------------------------------- host
    async fn host_add_viewer(&mut self, peer: String, who: Option<Who>, chan: Option<Channel>, back: bool) {
        if let Some(v) = self.forget_viewer(&peer) { v.pc.close(); }
        let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
        self.wire_pc(&pc, &peer);
        let ctl = match pc.create_data_channel("ctl", DataChannelInit::default()) { Ok(c) => c, Err(_) => return };
        let files = match pc.create_data_channel("files", DataChannelInit::default()) { Ok(c) => c, Err(_) => return };
        self.wire_channel(&ctl, &peer);
        self.wire_channel(&files, &peer);
        let Some((vsender, asender)) = self.add_media(&pc) else { return };
        let flow = Arc::new(Flow::default());
        let files_q = self.spawn_sender(files.clone(), flow.clone());
        let viewer = Viewer {
            name: None, cast: 0, who, chan, back, since: Instant::now(), pc: pc.clone(), ctl, vsender, asender, incoming: None, fch: files, files_q, flow, rx: Rx::default(),
            remote_set: false, told: Vec::new(), lost: None, pending_ice: Vec::new(),
        };
        self.viewers.insert(peer.clone(), viewer);
        match pc.create_offer(OfferOptions::default()).await {
            Ok(offer) => {
                let sdp = tune_sdp(&offer.to_string());
                if pc.set_local_description(offer).await.is_ok() {
                    let offer = json!({ "sdp": sdp });
                    self.tell(&peer, "offer", &offer);
                    if let Some(v) = self.viewers.get_mut(&peer) { v.told.insert(0, ("offer", offer)); }
                }
            }
            Err(e) => log::warn!("offer failed: {e:?}"),
        }
    }

    fn add_media(&self, pc: &PeerConnection) -> Option<(RtpSender, RtpSender)> {
        let init = || RtpTransceiverInit { direction: RtpTransceiverDirection::SendOnly, stream_ids: vec!["s".into()], send_encodings: vec![] };
        let vt = pc.add_transceiver(MediaStreamTrack::Video(self.video_track.clone()), init()).ok()?;
        let at = pc.add_transceiver(MediaStreamTrack::Audio(self.audio_track.clone()), init()).ok()?;
        if self.gpu.is_some() { vt.sender().set_video_encoder_backend(VideoEncoderBackend::PreEncoded); }
        self.prefer_codec(&vt);
        Some((vt.sender(), at.sender()))
    }

    // ------------------------------------------- streaming by someone else
    /// Host: `peer` may stream. Until they start, whoever streams now goes on.
    fn give_turn(&mut self, peer: String) {
        self.turn_asks.retain(|p| *p != peer);
        let Some(v) = self.viewers.get(&peer).filter(|v| v.cast > 0) else { self.roster(); return };
        let Some(name) = v.name.clone() else { return };
        if self.guest.as_ref().is_some_and(|g| g.peer == peer) { self.roster(); return; }
        self.end_guest("");
        send_ctl(&self.viewers[&peer].ctl, &Ctl::Turn { on: true });
        let who = self.viewers[&peer].who.clone();
        self.guest = Some(Guest { peer, name: name.clone(), who, live: false, gone: None });
        self.sys(format!("It's {name}'s turn to share."));
        self.roster();
    }

    /// Host: the guest's turn is over.
    fn end_guest(&mut self, text: &str) {
        let Some(g) = self.guest.take() else { return };
        if let Some(v) = self.viewers.get(&g.peer) { send_ctl(&v.ctl, &Ctl::Turn { on: false }); }
        if g.live { self.guest_off(); }
        self.broadcast(&Ctl::Streamer { name: String::new() });
        self.sh.edit(|s| s.streamer.clear());
        if self.ended { return; }
        if !text.is_empty() { self.sys(text.into()); }
        self.roster();
    }
    fn guest_off(&mut self) {
        self.broadcast(&Ctl::Share { on: false });
        self.stop_watching();
    }

    /// Host: the guest started or stopped.
    fn guest_live(&mut self, on: bool) {
        let Some(g) = &mut self.guest else { return };
        let (was, peer, name) = (std::mem::replace(&mut g.live, on), g.peer.clone(), g.name.clone());
        if on == was { self.tell_watchers(); return; }
        if !on {
            self.guest_off();
            self.sys(format!("{name} stopped sharing."));
            self.roster();
            return;
        }
        (self.vcap, self.acap) = (None, None);
        self.sh.edit(|s| { s.sharing = false; s.share_label.clear(); });
        self.broadcast(&Ctl::Share { on: false });
        self.sys(format!("{name} started sharing."));
        for (p, v) in self.viewers.iter().filter(|(p, v)| v.name.is_some() && **p != peer) {
            trace(&format!("tell {p} about the guest"));
            if v.cast > 0 { send_ctl(&v.ctl, &Ctl::Streamer { name: name.clone() }); send_ctl(&v.ctl, &Ctl::Share { on: true }); }
            else { send_ctl(&v.ctl, &Ctl::Line { line: ChatLine::system(format!("Update HQ ScreenShare to see {name}'s screen.")) }); }
        }
        self.start_watching();
        self.sh.edit(|s| s.streamer = name);
        self.tell_watchers();
        self.roster();
    }

    /// Host: tells the guest who to stream to.
    fn tell_watchers(&self) {
        let Some(g) = self.guest.as_ref().filter(|g| g.live) else { return };
        let Some(to) = self.viewers.get(&g.peer) else { return };
        let mut ids = vec!["host".to_string()];
        ids.extend(self.viewers.iter().filter(|(p, v)| **p != g.peer && v.name.is_some() && v.cast > 0).map(|(p, _)| p.clone()));
        send_ctl(&to.ctl, &Ctl::Watchers { ids });
    }

    /// Host: passes connection details between the guest and those watching.
    async fn pass_on(&mut self, from: String, peer: String, n: u32, kind: String, data: Value) {
        let Some(g) = self.guest.as_ref().filter(|g| g.live) else { return };
        if from != g.peer {
            if let Some(v) = self.viewers.get(&g.peer) { send_ctl(&v.ctl, &Ctl::Rtc { peer: from, n, kind, data }); }
        } else if peer == "host" {
            self.watch_rtc(n, &kind, data).await;
        } else if let Some(v) = self.viewers.get(&peer).filter(|v| v.name.is_some() && v.cast > 0) {
            send_ctl(&v.ctl, &Ctl::Rtc { peer: String::new(), n, kind, data });
        }
    }

    /// Viewer: no longer streams, and may not.
    fn lose_turn(&mut self) {
        self.stop_share();
        self.my_turn = false;
        self.sh.edit(|s| (s.my_turn, s.asked) = (false, false));
    }

    /// Guest: connects to everyone who should see the stream, and drops the others.
    async fn cast_to(&mut self, ids: Vec<String>) {
        if self.vcap.is_none() { return; }
        self.casts.retain(|p, c| { let keep = ids.contains(p); if !keep { c.pc.close(); } keep });
        for p in ids.into_iter().take(100) { if !self.casts.contains_key(&p) { self.cast_one(p, 0).await; } }
    }

    async fn cast_one(&mut self, peer: String, tries: u32) {
        if let Some(old) = self.casts.remove(&peer) { old.pc.close(); }
        let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
        self.cast_n += 1;
        let n = self.cast_n;
        self.wire_cast(&pc, Some(peer.clone()), n);
        let Some((vsender, asender)) = self.add_media(&pc) else { return };
        self.casts.insert(peer.clone(), Cast { n, pc: pc.clone(), vsender, asender, remote_set: false, pending_ice: Vec::new(), down: Some(Instant::now()), tries });
        let Ok(offer) = pc.create_offer(OfferOptions::default()).await else { return };
        let sdp = tune_sdp(&offer.to_string());
        if pc.set_local_description(offer).await.is_ok() { self.send_rtc(Some(&peer), n, "offer", json!({ "sdp": sdp })); }
    }

    fn wire_cast(&self, pc: &PeerConnection, peer: Option<String>, n: u32) {
        let (tx, p) = (self.tx.clone(), peer.clone());
        pc.on_ice_candidate(Some(Box::new(move |c| { let _ = tx.send(Ev::Cast { peer: p.clone(), n, what: CastEv::Ice(c) }); })));
        let tx = self.tx.clone();
        pc.on_connection_state_change(Some(Box::new(move |s| { let _ = tx.send(Ev::Cast { peer: peer.clone(), n, what: CastEv::State(s) }); })));
    }

    /// To someone watching (`Some`), or to the guest who streams. The host passes it on.
    fn send_rtc(&self, peer: Option<&str>, n: u32, kind: &str, data: Value) {
        let kind = kind.to_string();
        if self.is_host {
            let Some(v) = self.guest.as_ref().and_then(|g| self.viewers.get(&g.peer)) else { return };
            send_ctl(&v.ctl, &Ctl::Rtc { peer: "host".into(), n, kind, data });
        } else if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Rtc { peer: peer.unwrap_or_default().into(), n, kind, data }); }
    }

    async fn on_cast(&mut self, peer: Option<String>, n: u32, what: CastEv) {
        match what {
            CastEv::Ice(c) => {
                let current = match &peer { Some(p) => self.casts.get(p).is_some_and(|c| c.n == n), None => self.watch.as_ref().is_some_and(|w| w.n == n) };
                if current { self.send_rtc(peer.as_deref(), n, "ice", json!({ "c": c.candidate(), "mid": c.sdp_mid(), "idx": c.sdp_mline_index() })); }
            }
            CastEv::State(s) => {
                trace(&format!("cast {peer:?} {n} {s:?}"));
                let Some(c) = peer.and_then(|p| self.casts.get_mut(&p)).filter(|c| c.n == n) else { return };
                match s {
                    PeerConnectionState::Connected => (c.down, c.tries) = (None, 0),
                    PeerConnectionState::Disconnected | PeerConnectionState::Failed => { c.down.get_or_insert_with(Instant::now); }
                    _ => {}
                }
            }
        }
    }

    /// Guest: an answer from someone watching.
    async fn cast_rtc(&mut self, peer: String, n: u32, kind: &str, p: Value) {
        let Some(c) = self.casts.get_mut(&peer).filter(|c| c.n == n) else { return };
        match kind {
            "answer" if !c.remote_set => {
                let Ok(desc) = SessionDescription::parse(p["sdp"].as_str().unwrap_or(""), SdpType::Answer) else { return };
                if c.pc.set_remote_description(desc).await.is_ok() {
                    c.remote_set = true;
                    for i in c.pending_ice.drain(..) { let _ = c.pc.add_ice_candidate(i).await; }
                }
                self.apply_quality(&peer);
            }
            "ice" => {
                let Some(i) = parse_ice(&p) else { return };
                if c.remote_set { let _ = c.pc.add_ice_candidate(i).await; } else { c.pending_ice.push(i); }
            }
            _ => {}
        }
    }

    /// Watching a guest: they sent connection details.
    async fn watch_rtc(&mut self, n: u32, kind: &str, p: Value) {
        match kind {
            "offer" => {
                if let Some(w) = self.watch.take() { w.pc.close(); }
                let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
                self.wire_cast(&pc, None, n);
                let _player = self.play_tracks(&pc);
                self.watch = Some(Watch { n, pc: pc.clone(), _player });
                let Ok(offer) = SessionDescription::parse(p["sdp"].as_str().unwrap_or(""), SdpType::Offer) else { return };
                if pc.set_remote_description(offer).await.is_err() { return; }
                let Ok(answer) = pc.create_answer(AnswerOptions::default()).await else { return };
                let sdp = tune_sdp(&answer.to_string());
                if pc.set_local_description(answer).await.is_ok() { self.send_rtc(None, n, "answer", json!({ "sdp": sdp })); }
            }
            "ice" => if let (Some(w), Some(c)) = (self.watch.as_ref().filter(|w| w.n == n), parse_ice(&p)) { let _ = w.pc.add_ice_candidate(c).await; },
            _ => {}
        }
    }

    /// Shows and plays what comes over `pc`.
    fn play_tracks(&self, pc: &PeerConnection) -> Arc<Player> {
        let (sh, rt) = (self.sh.clone(), self.rt.clone());
        let player = Arc::new(Player::start(self.sh.volume.clone()));
        let p = player.clone();
        pc.on_track(Some(Box::new(move |ev: TrackEvent| {
            match ev.track {
                MediaStreamTrack::Video(t) => { let sh = sh.clone(); rt.spawn(render_video(t, sh)); }
                MediaStreamTrack::Audio(t) => { let (p, sh) = (p.clone(), sh.clone()); rt.spawn(play_audio(t, p, sh)); }
            }
        })));
        player
    }

    fn start_watching(&mut self) {
        self.stop_watching();
        self.watch_since = Some(Instant::now());
        self.sh.edit(|s| s.remote_sharing = true);
    }
    fn stop_watching(&mut self) {
        if let Some(w) = self.watch.take() { w.pc.close(); }
        self.watch_since = None;
        self.clear_picture();
        self.sh.edit(|s| { s.remote_sharing = false; s.stats.clear(); });
    }
    /// The next picture is from someone else.
    fn clear_picture(&self) { let mut f = self.sh.frame.lock().unwrap(); (f.width, f.height) = (0, 0); }

    fn close_casts(&mut self) {
        for (_, c) in self.casts.drain() { c.pc.close(); }
        if let Some(w) = self.watch.take() { w.pc.close(); }
    }

    /// Every second: replaces connections that broke or never worked.
    async fn mend_casts(&mut self) {
        let bad: Vec<(String, u32)> = self.casts.iter()
            .filter(|(_, c)| c.tries < 5 && c.down.is_some_and(|t| t.elapsed() > Duration::from_secs(if c.pc.connection_state() == PeerConnectionState::Failed { 2 } else { 15 })))
            .map(|(p, c)| (p.clone(), c.tries)).collect();
        for (p, tries) in bad { trace(&format!("cast {p} again")); self.cast_one(p, tries + 1).await; }
        if self.watch_since.is_some() && self.sh.frame.lock().unwrap().width > 0 { self.watch_since = None; }
        if self.watch_since.is_some_and(|t| t.elapsed() > Duration::from_secs(40)) {
            self.watch_since = None;
            let who = self.sh.st.lock().unwrap().whose().to_string();
            self.banner(Some(format!("Couldn't connect to {who} directly to get their stream. One of your networks may be blocking it.")));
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

    async fn on_pc_state(&mut self, peer: String, s: PeerConnectionState) {
        if self.is_host {
            match s {
                PeerConnectionState::Failed => if let Some(v) = self.viewers.get_mut(&peer) { v.lost.get_or_insert_with(Instant::now); },
                PeerConnectionState::Connected => if let Some(v) = self.viewers.get_mut(&peer) { v.lost = None; },
                PeerConnectionState::Closed => self.drop_viewer(&peer),
                _ => {}
            }
        } else {
            match s {
                PeerConnectionState::Connected => { self.unstable = None; if self.joined { self.status("Connected", Tone::Ok); } }
                PeerConnectionState::Disconnected => { self.unstable.get_or_insert_with(Instant::now); if self.joined { self.status("Connection unstable…", Tone::Warn); } }
                PeerConnectionState::Failed => if self.joined { self.lost_connection().await } else if self.lost_at.is_none() { self.fail(NO_CONNECTION.into()) },
                _ => {}
            }
        }
    }

    fn on_ch_open(&mut self, _peer: String, label: String) {
        if self.is_host { return; }
        match label.as_str() {
            "ctl" => if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Hello { name: self.want_name.clone(), files: FILES_LEVEL, cast: CAST_LEVEL }); },
            "files" => self.sh.edit(|s| s.files_ready = true),
            _ => {}
        }
    }

    async fn on_ch_closed(&mut self, peer: String, label: String) {
        if self.is_host {
            if label == "ctl" { self.drop_viewer(&peer); }
            if label == "files" {
                let inc = self.viewers.get_mut(&peer).and_then(|v| v.incoming.take());
                self.end_incoming(inc, "interrupted");
            }
        } else if label == "ctl" {
            // A room that ends says so first.
            self.lost_connection().await;
        } else if label == "files" {
            self.sh.edit(|s| s.files_ready = false);
            for w in std::mem::take(&mut self.wants) { if !w.dropped { self.xfer_finish(w.xfer, format!("{}: download interrupted", w.name)); } }
        }
    }

    fn drop_viewer(&mut self, peer: &str) {
        let Some(v) = self.forget_viewer(peer) else { return };
        v.pc.close();
        if let Some(n) = v.name { if !self.ended { self.sys(format!("{n} left.")); self.roster(); } }
    }

    /// Takes a viewer out of the room without a word, and stops their transfers.
    fn forget_viewer(&mut self, peer: &str) -> Option<Viewer> {
        let mut v = self.viewers.remove(peer)?;
        for s in self.sending.iter().filter(|s| s.peer == peer) { s.stop.store(files::CANCELLED, Ordering::Relaxed); }
        self.end_incoming(v.incoming.take(), "interrupted");
        self.turn_asks.retain(|p| p != peer);
        if let Some(g) = self.guest.as_mut().filter(|g| g.peer == peer) {
            if g.who.is_some() { g.gone = Some(Instant::now()); } else { self.end_guest(""); }
        }
        self.tell_watchers();
        Some(v)
    }

    fn unique_name(&self, name: String) -> String {
        let taken: Vec<String> = self.roster_names();
        if !taken.contains(&name) { return name; }
        (2..).map(|i| format!("{name} ({i})")).find(|n| !taken.contains(n)).unwrap()
    }
    fn roster_names(&self) -> Vec<String> {
        let mut v = vec![self.my_name.clone()];
        v.extend(self.people().into_iter().map(|p| p.name));
        v
    }
    fn people(&self) -> Vec<Person> {
        let mut v: Vec<_> = self.viewers.iter().filter_map(|(p, x)| Some((x.since, Person { peer: p.clone(), name: x.name.clone()?, can_stream: x.cast > 0 }))).collect();
        v.sort_by_key(|x| x.0);
        v.into_iter().map(|x| x.1).collect()
    }
    fn roster(&self) {
        let names = self.roster_names();
        self.broadcast(&Ctl::Roster { names: names.clone(), host: self.my_name.clone() });
        let n = names.len() - 1;
        let people = self.people();
        let live = self.vcap.is_some() || self.guest.as_ref().is_some_and(|g| g.live);
        let asks: Vec<Person> = people.iter().filter(|p| self.turn_asks.contains(&p.peer)).cloned().collect();
        let streamer = self.guest.as_ref().map(|g| g.name.clone()).unwrap_or_default();
        let me = self.my_name.clone();
        self.sh.edit(|s| {
            s.roster = names; s.host_name = me; s.viewers = n; s.people = people; s.turn_asks = asks; s.streamer = streamer;
            s.status = format!("{} · {n} viewer{}", if live { "Live" } else { "Room open" }, if n == 1 { "" } else { "s" });
            s.tone = if live { Tone::Ok } else { Tone::Warn };
        });
    }
    fn broadcast(&self, m: &Ctl) {
        for v in self.viewers.values() { if v.name.is_some() { send_ctl(&v.ctl, m); } }
    }
    fn post(&mut self, line: ChatLine) {
        self.history.push(line.clone());
        self.unsaved = true;
        if self.history.len() > 200 { self.history.remove(0); }
        self.broadcast(&Ctl::Line { line: line.clone() });
        self.sh.edit(|s| { s.lines.push(line); if s.lines.len() > 1000 { s.lines.remove(0); } });
    }
    fn sys(&mut self, text: String) { self.post(ChatLine::system(text)); }

    async fn host_ctl(&mut self, peer: String, m: Ctl) {
        match m {
            Ctl::Hello { name, files, cast } => {
                if self.viewers.get(&peer).map(|v| v.name.is_some()).unwrap_or(true) { return; }
                let name = self.unique_name(clean_name(&name));
                let welcome = Ctl::Welcome { name: name.clone(), host: self.my_name.clone(), history: self.history.clone(), files: FILES_LEVEL, cast: CAST_LEVEL,
                    sharing: match &self.guest { Some(g) if g.live => cast > 0 && g.peer != peer, _ => self.vcap.is_some() },
                    turn: self.guest.as_ref().is_some_and(|g| g.peer == peer),
                    streamer: match &self.guest { Some(g) if g.live => g.name.clone(), _ => String::new() } };
                if let Some(v) = self.viewers.get_mut(&peer) { 
                    v.name = Some(name.clone());
                    v.cast = cast;
                    if let Some(g) = self.guest.as_mut().filter(|g| g.peer == peer) { (g.name, g.gone) = (name.clone(), None); }
                    v.flow.acks.store(files > 0, Ordering::Relaxed);
                    send_ctl(&v.ctl, &welcome);
                    // The chat history is limited, so older files are only in this list.
                    let st = self.sh.st.lock().unwrap();
                    for list in st.files.chunks(100) { send_ctl(&v.ctl, &Ctl::Files { list: list.to_vec() }); }
                }
                let back = self.viewers.get(&peer).is_some_and(|v| v.back);
                self.sys(format!("{name} {}.", if back { "is back" } else { "joined" }));
                self.roster();
                self.apply_quality(&peer);
                self.tell_watchers();
            }
            Ctl::AskTurn => if self.viewers.get(&peer).is_some_and(|v| v.name.is_some()) && !self.turn_asks.contains(&peer) {
                self.turn_asks.push(peer);
                self.roster();
            },
            Ctl::Live { on } => if self.guest.as_ref().is_some_and(|g| g.peer == peer) { self.guest_live(on); },
            Ctl::HandBack => if self.guest.as_ref().is_some_and(|g| g.peer == peer) {
                let n = self.viewers.get(&peer).and_then(|v| v.name.clone()).unwrap_or_default();
                self.end_guest(&format!("{n} handed the stream back."));
            },
            Ctl::Rtc { peer: to, n, kind, data } => self.pass_on(peer, to, n, kind, data).await,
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
        if !self.is_host && !self.my_turn { return; }
        // The host takes the stream back by starting their own.
        if self.is_host { self.end_guest(""); }
        self.vcap = None;
        self.update_cap_cfg();
        let sh = self.sh.clone();
        let sink = match self.gpu {
            Some(codec) => VideoSink::Gpu { src: self.video_src.clone(), codec, encoder_name: self.encoder_name.clone() },
            None => VideoSink::Raw(self.video_src.clone()),
        };
        match VideoCapture::start(video.clone(), sink, self.cap_cfg.clone(), self.sh.preview.clone(), move || (sh.repaint)(false)) {
            Ok(c) => self.vcap = Some(c),
            Err(e) => { self.banner(Some(format!("Couldn't start capturing: {e}"))); return; }
        }
        self.set_audio(audio);
        let label = video.label();
        self.sh.edit(|s| { s.sharing = true; s.share_label = label; s.banner = None; });
        if !self.is_host {
            self.stop_watching();
            if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Live { on: true }); }
            self.apply_quality_all();
            return;
        }
        self.broadcast(&Ctl::Share { on: true });
        self.sys(format!("{} started sharing.", self.my_name));
        self.roster();
        self.apply_quality_all();
    }

    fn stop_share(&mut self) {
        if self.vcap.is_none() { return; }
        self.vcap = None;
        self.acap = None;
        self.sh.edit(|s| { s.sharing = false; s.share_label.clear(); s.stats.clear(); });
        if !self.is_host {
            self.close_casts();
            if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Live { on: false }); }
            return;
        }
        self.broadcast(&Ctl::Share { on: false });
        if !self.ended { self.sys(format!("{} stopped sharing.", self.my_name)); self.roster(); }
    }

    fn set_audio(&mut self, a: AudioChoice) {
        self.acap = None;
        self.audio_src.clear_buffer();
        self.audio_choice = a.clone();
        self.acap = AudioCapture::start(a.clone(), self.leave_out.clone(), self.audio_src.clone(), self.rt.clone());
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
        let ids: Vec<String> = self.viewers.keys().chain(self.casts.keys()).cloned().collect();
        for id in ids { self.apply_quality(&id); }
    }

    fn apply_quality(&self, peer: &str) {
        let Some((vs, au)) = self.viewers.get(peer).map(|v| (&v.vsender, &v.asender)).or_else(|| self.casts.get(peer).map(|c| (&c.vsender, &c.asender))) else { return };
        let q = self.quality;
        let src_h = self.sh.preview.lock().unwrap().src_height.max(1) as f64;
        let mut p = vs.parameters();
        if p.encodings.is_empty() { return; }
        let e = &mut p.encodings[0];
        e.max_bitrate = Some(q.mbps as u64 * 1_000_000);
        e.max_framerate = Some(q.fps as f64);
        // The GPU encoder scales before encoding; a pass-through sender can't.
        e.scale_resolution_down_by = Some(match q.max_height { Some(h) if self.gpu.is_none() => (src_h / h as f64).max(1.0), _ => 1.0 });
        e.priority = Priority::High;
        p.set_degradation_preference(if q.sharp { DegradationPreference::MaintainResolution } else { DegradationPreference::MaintainFramerate });
        if let Err(e) = vs.set_parameters(p) { log::warn!("set_parameters: {e:?}"); }
        let mut ap = au.parameters();
        if let Some(e) = ap.encodings.first_mut() { e.max_bitrate = Some(256_000); let _ = au.set_parameters(ap); }
    }

    // ----------------------------------------------------------------- viewer
    async fn viewer_accept_offer(&mut self, sdp: String) {
        if let Some(old) = self.vpc.take() { old.close(); }
        let Ok(pc) = self.factory.create_peer_connection(self.rtc_config()) else { return };
        let link = self.link_name();
        self.wire_pc(&pc, &link);
        let tx = self.tx.clone();
        pc.on_data_channel(Some(Box::new(move |ch| { let _ = tx.send(Ev::ViewerChannel(link.clone(), ch)); })));
        self._player = Some(self.play_tracks(&pc));
        let Ok(offer) = SessionDescription::parse(&sdp, SdpType::Offer) else { return };
        if pc.set_remote_description(offer).await.is_err() { return; }
        for c in self.pending_ice.drain(..) { let _ = pc.add_ice_candidate(c).await; }
        let Ok(answer) = pc.create_answer(AnswerOptions::default()).await else { return };
        let tuned = tune_sdp(&answer.to_string());
        if pc.set_local_description(answer).await.is_err() { return; }
        let answer = json!({ "sdp": tuned });
        self.tell_host("answer", &answer);
        self.attempt.answered = Some((Instant::now(), answer));
        self.vpc = Some(pc);
        self.sh.edit(|s| s.waiting = false);
        if self.lost_at.is_none() { self.status("Connecting…", Tone::Warn); }
    }

    fn attach_viewer_channel(&mut self, ch: DataChannel) {
        self.wire_channel(&ch, &self.link_name());
        let open = ch.state() == DataChannelState::Open;
        match ch.label().as_str() {
            "ctl" => { self.ctl = Some(ch.clone()); if open { send_ctl(&ch, &Ctl::Hello { name: self.want_name.clone(), files: FILES_LEVEL, cast: CAST_LEVEL }); } }
            "files" => {
                self.files_q = Some(self.spawn_sender(ch.clone(), self.flow.clone()));
                self.fch = Some(ch);
                if open { self.sh.edit(|s| s.files_ready = true); }
            }
            _ => {}
        }
    }

    async fn viewer_ctl(&mut self, m: Ctl) {
        match m {
            Ctl::Welcome { name, host, sharing, history, files, cast, turn, streamer } => {
                self.flow.acks.store(files > 0, Ordering::Relaxed);
                self.joined = true;
                let back = self.lost_at.take().is_some();
                if let Some(k) = self.attempt.host_key { self.me.met_host(&self.code, &k, &host); }
                self.my_name = name.clone();
                let code = self.code.clone();
                self.sh.edit(|s| {
                    s.my_name = name; s.host_name = host; s.code = code; s.phase = Phase::InRoom;
                    (s.waiting, s.reconnecting) = (false, false);
                    s.files.clear(); // some may have been removed meanwhile
                    s.remote_sharing = sharing;
                    for f in history.iter().filter_map(ChatLine::entry) { s.add_file(f); }
                    s.lines = history; s.status = "Connected".into(); s.tone = Tone::Ok;
                    if back { s.lines.push(ChatLine::system("Connected again.")); }
                    (s.can_ask, s.asked) = (cast > 0, false);
                    s.streamer = streamer.clone();
                });
                if sharing && !streamer.is_empty() { self.start_watching(); }
                // After a reconnect: still my turn, unless the host's app was restarted.
                if self.my_turn && !turn { self.lose_turn(); }
                else if turn {
                    self.my_turn = true;
                    self.sh.edit(|s| s.my_turn = true);
                    if let Some(ctl) = &self.ctl { send_ctl(ctl, &Ctl::Live { on: self.vcap.is_some() }); }
                }
            }
            Ctl::Files { list } => self.sh.edit(|s| {
                let newer = std::mem::take(&mut s.files);
                let known: Vec<String> = list.iter().map(|f| f.id.clone()).collect();
                let at = newer.iter().position(|f| known.contains(&f.id)).unwrap_or(newer.len());
                let (before, after) = newer.split_at(at);
                for f in before.iter().cloned().chain(list).chain(after.iter().cloned()) { s.add_file(f); }
            }),
            Ctl::Gone { ids } => {
                for w in self.wants.iter_mut().filter(|w| !w.dropped && ids.contains(&w.id)) {
                    (w.dropped, w.part) = (true, None);
                    let (x, t) = (w.xfer, format!("{}: the host removed this file", w.name));
                    self.sh.edit(|s| if let Some(r) = s.transfers.iter_mut().find(|r| r.id == x) { r.finish(t) });
                }
                self.sh.edit(|s| s.drop_files(&ids));
            }
            Ctl::Line { line } => self.sh.edit(|s| { if let Some(f) = line.entry() { s.add_file(f); } s.lines.push(line); if s.lines.len() > 1000 { s.lines.remove(0); } }),
            Ctl::Roster { names, host } => self.sh.edit(|s| { s.viewers = names.len().saturating_sub(1); s.roster = names; s.host_name = host; }),
            Ctl::Share { on } => {
                let guest = !self.sh.st.lock().unwrap().streamer.is_empty();
                if !on { self.stop_watching(); } else if guest { self.start_watching(); } else { self.sh.edit(|s| s.remote_sharing = true); }
            }
            Ctl::Streamer { name } => self.sh.edit(|s| s.streamer = name),
            Ctl::Turn { on: true } => { self.my_turn = true; self.sh.edit(|s| { (s.my_turn, s.asked, s.banner) = (true, false, None); }); }
            Ctl::Turn { on: false } => {
                let (had, asked, host) = { let s = self.sh.st.lock().unwrap(); (self.my_turn, s.asked, s.host_name.clone()) };
                self.lose_turn();
                if had { self.banner(Some(format!("{host} took the stream back."))); } else if asked { self.banner(Some(format!("{host} didn't want to swap right now."))); }
            }
            Ctl::Watchers { ids } => if self.my_turn { self.cast_to(ids).await },
            Ctl::Rtc { peer, n, kind, data } => if peer.is_empty() { if self.vcap.is_none() { self.watch_rtc(n, &kind, data).await } } else if self.my_turn { self.cast_rtc(peer, n, &kind, data).await },
            Ctl::End => self.room_ended("The host ended the room."),
            Ctl::Kicked => self.room_ended("The host removed you from the room."),
            _ => {}
        }
    }

    fn room_ended(&mut self, text: &str) {
        if self.ended || self.is_host { return; }
        self.ended = true;
        (self.vcap, self.acap, self.my_turn) = (None, None, false);
        self.close_casts();
        let t = text.to_string();
        self.sh.edit(|s| {
            (s.waiting, s.reconnecting, s.my_turn, s.asked, s.sharing) = (false, false, false, false, false);
            s.remote_sharing = false; s.status = "Room ended".into(); s.tone = Tone::Bad; s.banner = Some(t.clone());
            s.lines.push(ChatLine::system(t)); s.files_ready = false;
            for x in &mut s.transfers { x.finish("Transfer interrupted: the room ended".into()); }
        });
        self.wants.clear();
        if let Some(pc) = &self.vpc { pc.close(); }
        if let Some(sig) = &self.sig { sig.close(); }
        self._player = None;
    }

    // ------------------------------------------------------------------- data
    async fn on_data(&mut self, peer: String, label: String, binary: bool, data: Vec<u8>) {
        if label == "ctl" {
            let Ok(m) = serde_json::from_slice::<Ctl>(&data) else { return };
            if self.is_host { self.host_ctl(peer, m).await } else { self.viewer_ctl(m).await }
            return;
        }
        if label != "files" { return; }
        if binary { self.on_chunk(&peer, &data); return; }
        let Ok(m) = serde_json::from_slice::<FileCtl>(&data) else { return };
        if self.is_host { self.host_file_ctl(peer, m) } else { self.viewer_file_ctl(m) }
    }

    fn on_chunk(&mut self, peer: &str, data: &[u8]) {
        if self.is_host {
            let Some(v) = self.viewers.get_mut(peer) else { return };
            v.rx.add(data.len(), &v.fch);
            let Some(inc) = v.incoming.as_mut() else { return };
            match inc.part.write(data) {
                Ok(()) => if let Some(got) = inc.part.news() { let x = inc.xfer; self.xfer_edit(x, |t| t.progress(got)); },
                Err(e) => self.stop_upload(peer, &e),
            }
            return;
        }
        let Some(fch) = &self.fch else { return };
        self.rx.add(data.len(), fch);
        let Some(w) = self.wants.front_mut() else { return };
        let Some(part) = w.part.as_mut() else { return };
        match part.write(data) {
            Ok(()) => if let Some(got) = part.news() { let x = w.xfer; self.xfer_edit(x, |t| t.progress(got)); },
            Err(e) => { let x = w.xfer; self.drop_want(x, &e); }
        }
    }

    fn spawn_sender(&self, ch: DataChannel, flow: Arc<Flow>) -> UnboundedSender<Out> {
        let tx = self.tx.clone();
        files::spawn_sender(ch, flow, move |xfer, p| { let _ = tx.send(Ev::Send { xfer, p }); })
    }

    /// Progress of something this side sends: a viewer's upload, or a download the host serves.
    fn on_send(&mut self, xfer: u64, p: Progress) {
        match p {
            Progress::Started => self.xfer_started(xfer),
            Progress::At(done) => self.xfer_edit(xfer, |t| t.progress(done)),
            Progress::Done(res) => {
                self.sending.retain(|s| s.xfer != xfer);
                let n = self.sending.len();
                self.sh.edit(|s| s.sending = n);
                if self.stops.remove(&xfer).is_some() {
                    self.xfer_finish(xfer, match res { Ok(()) => "Upload finished".into(), Err(e) => format!("Upload stopped: {e}") });
                }
            }
        }
    }

    // ------------------------------------------------------------ files, host
    fn host_file_ctl(&mut self, peer: String, m: FileCtl) {
        match m {
            FileCtl::Up { name, size } => {
                let Some(v) = self.viewers.get_mut(&peer) else { return };
                v.rx.begin();
                let vname = v.name.clone().unwrap_or_default();
                let old = v.incoming.take();
                self.end_incoming(old, "interrupted");
                let name = safe_file_name(&name);
                match self.accept_upload(&name, size) {
                    Ok(part) => {
                        let xfer = self.new_xfer(format!("Receiving {name} from {vname}"), size, None);
                        self.xfer_started(xfer);
                        if let Some(v) = self.viewers.get_mut(&peer) { v.incoming = Some(Incoming { name, part, xfer }); }
                        self.storage();
                    }
                    Err(e) => self.refuse_upload(&peer, format!("{name} wasn't uploaded: {e}")),
                }
            }
            FileCtl::UpEnd => {
                let Some(v) = self.viewers.get_mut(&peer) else { return };
                v.rx.tell(&v.fch);
                let Some(inc) = v.incoming.take() else { return };
                let from = v.name.clone().unwrap_or_default();
                let size = inc.part.got();
                match inc.part.finish_temp() {
                    Ok((path, keep)) => {
                        self.xfer_finish(inc.xfer, format!("Received {}", inc.name));
                        self.add_host_file(HostFile { name: inc.name, size, path, stored: true, _keep: Some(keep) }, from);
                    }
                    Err(_) => self.xfer_finish(inc.xfer, format!("{}: upload stopped, deleted", inc.name)),
                }
                self.storage();
            }
            FileCtl::Get { id } => {
                let Some(v) = self.viewers.get(&peer) else { return };
                let Some(f) = self.files.get(&id) else {
                    let _ = v.files_q.send(Out::Msg(FileCtl::Err { id: Some(id), text: "That file is no longer available.".into() }));
                    return;
                };
                let (xfer, stop) = (self.next_xfer, Stop::default());
                self.next_xfer += 1;
                let _ = v.files_q.send(Out::File(FileJob { id: Some(id.clone()), name: f.name.clone(), path: f.path.clone(), size: f.size, xfer, stop: stop.clone() }));
                self.sending.push(Sending { xfer, peer, id, stop });
                let n = self.sending.len();
                self.sh.edit(|s| s.sending = n);
            }
            FileCtl::Cancel { id } => for s in self.sending.iter().filter(|s| s.peer == peer && s.id == id) { s.stop.store(files::CANCELLED, Ordering::Relaxed); },
            FileCtl::Ack { seq, got } => if let Some(v) = self.viewers.get(&peer) { v.flow.ack(seq, got); },
            _ => {}
        }
    }

    fn accept_upload(&mut self, name: &str, size: u64) -> Result<Part, String> {
        if self.upload_dir.is_none() { self.upload_dir = Some(UploadDir::create().map_err(|_| "the host's PC couldn't store it")?); }
        let dir = &self.upload_dir.as_ref().unwrap().path;
        // Room for the uploads already on their way counts as taken.
        let coming: u64 = self.sh.st.lock().unwrap().transfers.iter()
            .filter(|t| t.finished.is_none() && self.viewers.values().any(|v| v.incoming.as_ref().is_some_and(|i| i.xfer == t.id)))
            .map(|t| t.total.saturating_sub(t.done)).sum();
        if files::free_space(dir).is_some_and(|f| f < size.saturating_add(coming).saturating_add(files::KEEP_FREE)) {
            return Err("the host's drive is too full".into());
        }
        Part::create_temp(&dir.join(format!("{:016x}-{name}", fastrand::u64(..))), size).map_err(|_| "the host's PC couldn't store it".into())
    }

    /// Tells a viewer to stop the upload it is sending now.
    fn refuse_upload(&self, peer: &str, text: String) {
        let Some(v) = self.viewers.get(peer) else { return };
        send_msg(&v.fch, &if v.flow.acks.load(Ordering::Relaxed) { FileCtl::UpStop { seq: v.rx.seq, text } } else { FileCtl::Err { id: None, text } });
    }
    fn stop_upload(&mut self, peer: &str, why: &str) {
        let Some(inc) = self.viewers.get_mut(peer).and_then(|v| v.incoming.take()) else { return };
        self.refuse_upload(peer, format!("Upload of {} stopped: {why}", inc.name));
        self.end_incoming(Some(inc), &format!("stopped, {why}"));
    }
    fn end_incoming(&mut self, inc: Option<Incoming>, why: &str) {
        let Some(inc) = inc else { return };
        self.xfer_finish(inc.xfer, format!("{}: upload {why}", inc.name));
        drop(inc);
        self.storage();
    }

    /// Updates what the host sees about the space uploads take.
    fn storage(&self) {
        let stored = self.files.values().filter(|f| f.stored).map(|f| f.size);
        let coming = self.viewers.values().filter_map(|v| v.incoming.as_ref()).map(|i| i.part.got());
        let (bytes, count) = stored.chain(coming).fold((0, 0), |(b, n), x| (b + x, n + 1));
        let free = files::free_space(&std::env::temp_dir());
        self.sh.edit(|s| (s.uploads_bytes, s.uploads_count, s.disk_free) = (bytes, count, free));
    }

    fn add_host_file(&mut self, f: HostFile, from: String) {
        let id = format!("{:x}{}", now_ms(), gen_code());
        let (name, size, host) = (f.name.clone(), f.size, !f.stored);
        self.files.insert(id.clone(), f);
        let line = ChatLine { kind: LineKind::File, from, text: String::new(), ts: now_ms(), host, file: Some(FileInfo { id, name, size }) };
        let entry = line.entry();
        self.sh.edit(|s| if let Some(e) = entry { s.add_file(e) });
        self.post(line);
    }

    fn remove_files(&mut self, ids: Vec<String>) {
        for id in &ids {
            let Some(f) = self.files.remove(id) else { continue };
            for s in self.sending.iter().filter(|s| s.id == *id) { s.stop.store(files::REMOVED, Ordering::Relaxed); }
            if f.stored {
                if let Err(e) = std::fs::remove_file(&f.path) { self.banner(Some(format!("Couldn't delete {}: {e}. It is deleted when the room ends.", f.name))); }
            }
        }
        for l in &mut self.history { if l.file.as_ref().is_some_and(|f| ids.contains(&f.id)) { l.file_gone(); } }
        self.sh.edit(|s| s.drop_files(&ids));
        for part in ids.chunks(500) { self.broadcast(&Ctl::Gone { ids: part.to_vec() }); }
        self.storage();
    }

    // ---------------------------------------------------------- files, viewer
    fn viewer_file_ctl(&mut self, m: FileCtl) {
        match m {
            FileCtl::File { id, size } => {
                self.rx.begin();
                // 0.3.0 hosts don't answer when they can't read a file, so skip to this one.
                let Some(n) = self.wants.iter().position(|w| w.id == id && !w.started) else { return };
                for w in self.wants.drain(..n) { if !w.dropped { self.sh.edit(|s| if let Some(t) = s.transfers.iter_mut().find(|t| t.id == w.xfer) { t.finish(format!("{}: download failed", w.name)) }); } }
                let w = &mut self.wants[0];
                w.started = true;
                if w.dropped { return; }
                let xfer = w.xfer;
                match Part::create(&w.dest, size) {
                    Ok(p) => { w.part = Some(p); self.xfer_started(xfer); }
                    Err(e) => self.drop_want(xfer, &format!("couldn't save there ({e})")),
                }
            }
            FileCtl::FileEnd { id } => {
                if let Some(fch) = &self.fch { self.rx.tell(fch); }
                if !self.wants.front().is_some_and(|w| w.id == id && (w.started || w.dropped)) { return; }
                let w = self.wants.pop_front().unwrap();
                if let Some(p) = w.part { let r = p.finish(); self.saved(w.xfer, w.id, &w.name, r); }
            }
            FileCtl::Err { id: Some(id), text } => {
                if !self.wants.front().is_some_and(|w| w.id == id) { return; }
                let w = self.wants.pop_front().unwrap();
                if w.dropped { return; }
                self.xfer_finish(w.xfer, format!("{}: download failed", w.name));
                self.banner(Some(text));
            }
            FileCtl::Err { id: None, text } => self.banner(Some(text)),
            FileCtl::UpStop { seq, text } => { self.flow.refuse(seq); self.banner(Some(text)); }
            FileCtl::Ack { seq, got } => self.flow.ack(seq, got),
            _ => {}
        }
    }

    /// Gives up on a download. Its place in line stays until the host answers it.
    fn drop_want(&mut self, xfer: u64, why: &str) {
        let Some(w) = self.wants.iter_mut().find(|w| w.xfer == xfer && !w.dropped) else { return };
        (w.dropped, w.part) = (true, None);
        let (id, text) = (w.id.clone(), format!("{}: download {why}", w.name));
        if let Some(fch) = &self.fch { send_msg(fch, &FileCtl::Cancel { id }); }
        self.xfer_finish(xfer, text);
    }

    // ------------------------------------------------------------- files, both
    fn share_files(&mut self, paths: Vec<PathBuf>) {
        if self.ended { return; }
        for path in paths {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            if meta.is_dir() { self.banner(Some(format!("{name} is a folder. Zip it first, then share the zip."))); continue; }
            let size = meta.len();
            if self.is_host {
                let me = self.my_name.clone();
                self.add_host_file(HostFile { name, size, path, stored: false, _keep: None }, me);
                continue;
            }
            let Some(q) = self.files_q.clone().filter(|_| self.sh.st.lock().unwrap().files_ready) else {
                self.banner(Some("File transfer isn't connected yet (it connects together with the video). Try again in a moment.".into()));
                return;
            };
            if size > OLD_MAX_FILE && !self.flow.acks.load(Ordering::Relaxed) {
                self.banner(Some(format!("{name} is over {}. The host needs to update HQ ScreenShare to receive it.", fmt_size(OLD_MAX_FILE))));
                continue;
            }
            let xfer = self.new_xfer(format!("Uploading {name}"), size, None);
            let stop = Stop::default();
            self.stops.insert(xfer, stop.clone());
            let _ = q.send(Out::File(FileJob { id: None, name, path, size, xfer, stop }));
        }
    }

    fn download(&mut self, id: String, dest: PathBuf) {
        let (entry, running) = {
            let s = self.sh.st.lock().unwrap();
            (s.files.iter().find(|f| f.id == id).cloned(), s.transfers.iter().any(|t| t.finished.is_none() && t.file.as_ref() == Some(&id)))
        };
        let Some(FileEntry { name, size, .. }) = entry else { self.banner(Some("That file is no longer available.".into())); return };
        if running { return; }
        let waiting: u64 = self.wants.iter().filter(|w| !w.dropped && w.dest.components().next() == dest.components().next())
            .map(|w| w.size - w.part.as_ref().map(|p| p.got()).unwrap_or(0).min(w.size)).sum();
        if dest.parent().and_then(files::free_space).is_some_and(|f| f < size.saturating_add(waiting)) {
            self.banner(Some(format!("Not enough free space there for {name} ({}).", fmt_size(size))));
            return;
        }
        if self.is_host {
            let Some(from) = self.files.get(&id).map(|f| f.path.clone()) else { return };
            if from == dest { return; }
            let xfer = self.new_xfer(format!("Saving {name}"), size, Some(id.clone()));
            let (tx, stop) = (self.tx.clone(), Stop::default());
            self.stops.insert(xfer, stop.clone());
            self.dests.insert(xfer, dest.clone());
            self.rt.spawn_blocking(move || {
                let res = files::copy_file(&from, &dest, size, &stop, |p| { let _ = tx.send(Ev::Send { xfer, p }); });
                let _ = tx.send(Ev::Saved { xfer, id, name, res });
            });
            return;
        }
        let Some(fch) = self.fch.clone().filter(|_| self.sh.st.lock().unwrap().files_ready) else {
            self.banner(Some("File transfer isn't connected yet. Try again in a moment.".into()));
            return;
        };
        let xfer = self.new_xfer(format!("Downloading {name}"), size, Some(id.clone()));
        self.dests.insert(xfer, dest.clone());
        send_msg(&fch, &FileCtl::Get { id: id.clone() });
        self.wants.push_back(Want { id, name, size, dest, xfer, part: None, started: false, dropped: false });
    }

    fn saved(&mut self, xfer: u64, id: String, name: &str, res: Result<PathBuf, String>) {
        match res {
            Ok(p) => {
                self.xfer_finish(xfer, format!("Saved {}", p.display()));
                self.sh.edit(|s| { s.saved.insert(id, p); });
            }
            Err(e) => self.xfer_finish(xfer, format!("{name}: not saved, {e}")),
        }
    }

    fn cancel(&mut self, xfer: u64) {
        if let Some(s) = self.stops.get(&xfer) { s.store(files::CANCELLED, Ordering::Relaxed); return; }
        self.drop_want(xfer, "cancelled");
        let peer = self.viewers.iter().find(|(_, v)| v.incoming.as_ref().is_some_and(|i| i.xfer == xfer)).map(|(p, _)| p.clone());
        if let Some(p) = peer { self.stop_upload(&p, "the host cancelled it"); }
    }

    // ------------------------------------------------------------------ stats
    async fn on_tick(&mut self) {
        // expire finished transfer rows
        self.sh.edit(|s| s.transfers.retain(|t| t.finished_at.map(|f| f.elapsed() < Duration::from_secs(6)).unwrap_or(true)));
        self.ticks = self.ticks.wrapping_add(1);
        if self.is_host {
            if self.unsaved && self.ticks % 5 == 0 { self.save_room(); }
            // People who stopped asking, never connected, or were turned away a while ago.
            self.hands.retain(|_, h| h.seen.elapsed() < Duration::from_secs(60));
            self.asks.retain(|a| a.seen.elapsed() < Duration::from_secs(12));
            self.show_requests();
            self.refused.retain(|_, t| t.elapsed() < Duration::from_secs(60));
            let never: Vec<String> = self.viewers.iter().filter(|(_, v)| v.name.is_none() && v.since.elapsed() > Duration::from_secs(40)).map(|(p, _)| p.clone()).collect();
            for p in never { if let Some(v) = self.forget_viewer(&p) { v.pc.close(); } }
            if self.guest.as_ref().is_some_and(|g| g.gone.is_some_and(|t| t.elapsed() > KEEP_TURN)) { self.end_guest(""); }
            self.storage();
            // Gone without a goodbye (crash, network): don't keep them in the room or their upload half done.
            let gone: Vec<String> = self.viewers.iter().filter(|(_, v)| v.lost.is_some_and(|t| t.elapsed() > Duration::from_secs(20))).map(|(p, _)| p.clone()).collect();
            for p in gone {
                if let Some(n) = self.viewers.get(&p).and_then(|v| v.name.clone()) { self.sys(format!("{n} lost the connection.")); }
                self.drop_viewer(&p);
            }
            if self.guest.as_ref().is_some_and(|g| g.live) {
                self.mend_casts().await;
                if let Some(pc) = self.watch.as_ref().map(|w| w.pc.clone()) { self.watch_stats(pc).await; }
                return;
            }
            if self.vcap.is_none() { self.sh.edit(|s| s.stats.clear()); return; }
            self.share_tick().await;
            return;
        }
        self.watch_connection().await;
        self.mend_casts().await;
        if self.vcap.is_some() { self.share_tick().await; return; }
        if let Some(pc) = self.watch.as_ref().map(|w| w.pc.clone()).or(self.vpc.clone()).filter(|_| self.joined) { self.watch_stats(pc).await; }
    }

    /// Whoever streams: notices when the shared window is gone, and shows how it goes.
    async fn share_tick(&mut self) {
            if let Some(c) = &self.vcap {
                if c.ended.load(Ordering::Relaxed) {
                    let err = c.error.lock().unwrap().clone();
                    self.stop_share();
                    self.banner(Some(match err { Some(e) => format!("Sharing stopped: {e}"), None => "The window you were sharing was closed.".into() }));
                    return;
                }
            }
            if let Some(e) = self.acap.as_ref().and_then(|a| a.error.lock().unwrap().take()) { self.banner(Some(e)); }
            let (mut total, mut live, mut head, mut lims, mut enc) = (0.0f64, 0, String::new(), Vec::<String>::new(), String::new());
            let pcs: Vec<(String, PeerConnection)> = self.viewers.iter().filter(|(_, v)| v.name.is_some()).map(|(k, v)| (k.clone(), v.pc.clone()))
                .chain(self.casts.iter().map(|(k, c)| (k.clone(), c.pc.clone()))).collect();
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
    }

    /// Whoever watches: shows how the stream arrives.
    async fn watch_stats(&mut self, pc: PeerConnection) {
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

fn send_ctl(ch: &DataChannel, m: &Ctl) {
    if ch.state() == DataChannelState::Open {
        if let Ok(s) = serde_json::to_string(m) { let _ = ch.send(s.as_bytes(), false); }
    }
}

fn parse_ice(p: &Value) -> Option<IceCandidate> {
    IceCandidate::parse(p["mid"].as_str().unwrap_or("0"), p["idx"].as_i64().unwrap_or(0) as i32, p["c"].as_str()?).ok()
}

/// Viewer: decode loop -> RGBA frame for the UI.
async fn render_video(track: RtcVideoTrack, sh: Arc<Shared>) {
    let mut stream = NativeVideoStream::new(track);
    // Decode into a spare buffer and swap whole frames in, so the UI never sees a
    // frame whose pixels don't match its size.
    let mut rgba = Vec::new();
    while let Some(f) = stream.next().await {
        let (w, h) = (f.buffer.width() as usize, f.buffer.height() as usize);
        if w == 0 || h == 0 { continue; }
        rgba.resize(w * h * 4, 0);
        f.buffer.to_argb(VideoFormatType::ABGR, &mut rgba, (w * 4) as u32, w as i32, h as i32);
        {
            let mut fr = sh.frame.lock().unwrap();
            std::mem::swap(&mut fr.rgba, &mut rgba);
            (fr.width, fr.height) = (w, h);
            fr.seq += 1;
        }
        (sh.repaint)(true);
    }
}

/// Viewer: audio track -> speakers.
async fn play_audio(track: RtcAudioTrack, player: Arc<Player>, sh: Arc<Shared>) {
    let mut stream = NativeAudioStream::new(track, 48_000, 2);
    while let Some(frame) = stream.next().await {
        // While someone else streams, the host's own track goes on in silence.
        let idle = frame.data.iter().all(|s| *s == 0) && !sh.st.lock().unwrap().streamer.is_empty();
        if let Some(t) = sh.audio_tap.lock().unwrap().as_mut().filter(|_| !idle) { t.extend_from_slice(&frame.data); }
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
