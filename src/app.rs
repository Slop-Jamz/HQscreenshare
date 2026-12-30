//! egui user interface.
use crate::audio::{self, AudioChoice};
use crate::files::fmt_size;
use crate::people::{self, Memory};
use crate::protocol::{clean_code, ChatLine, FileEntry, LineKind};
use crate::room::{self, Cmd, Mode, Person, Phase, Quality, Request, Shared, Tone, Transfer, Turn};
use crate::screen::{self, PopOut, PopSetup, Screen};
use crate::view::View;
use crate::update::{self, Updater};
use crate::video::{self, VideoChoice};
use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

/// Codec choices for hosting: GPU encoders first when this PC has them.
fn codec_options() -> &'static [(String, String)] {
    static OPTS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    OPTS.get_or_init(|| {
        use crate::hwenc::{available, GpuCodec};
        let mut v = Vec::new();
        if let Some(n) = available(GpuCodec::H264) { v.push((GpuCodec::H264.setting().into(), format!("H.264 on GPU (recommended: smooth, low CPU) – {n}"))); }
        if let Some(n) = available(GpuCodec::Av1) { v.push((GpuCodec::Av1.setting().into(), format!("AV1 on GPU (sharpest per Mbps) – {n}"))); }
        v.extend(CODECS.iter().map(|(a, b)| (a.to_string(), format!("{b} – CPU"))));
        v
    })
}

const CODECS: &[(&str, &str)] = &[
    ("video/VP9", "VP9 (crisp text)"),
    ("video/H264", "H.264 (lowest CPU)"),
    ("video/AV1", "AV1 (best quality per bit, heavy on CPU)"),
    ("video/VP8", "VP8 (most compatible)"),
];
const RES: &[(Option<u32>, &str)] = &[(None, "Native"), (Some(1440), "1440p"), (Some(1080), "1080p"), (Some(720), "720p")];
const FPS: &[u32] = &[60, 30, 15];
const MBPS: &[u32] = &[2, 4, 8, 15, 25, 40];

/// Kept between starts. Values missing from the file get their default.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Settings {
    name: String,
    codec: String,
    turn: String,
    /// Whether this file was written by a version that knows GPU codecs.
    gpu_known: bool,
    quality: Quality,
    volume: f32,
    /// Share without sound at first.
    no_audio: bool,
    /// Programs viewers don't hear with all system audio, by file name.
    leave_out: Vec<String>,
    pop: PopSetup,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { name: String::new(), codec: String::new(), turn: String::new(), gpu_known: false, quality: Quality::default(), volume: 1.0, no_audio: false, leave_out: vec!["Discord.exe".into()], pop: PopSetup::default() }
    }
}

impl Settings {
    /// Makes sure that whatever was in the file is something the app offers.
    fn checked(mut self) -> Settings {
        let d = Settings::default();
        // Settings from before GPU encoding hold the old CPU default: move them to
        // the new default once. A later choice of a CPU codec sticks.
        if !self.gpu_known || !codec_options().iter().any(|c| c.0 == self.codec) { self.codec = codec_options()[0].0.clone(); }
        self.gpu_known = true;
        let q = &mut self.quality;
        if !FPS.contains(&q.fps) { q.fps = d.quality.fps; }
        if !MBPS.contains(&q.mbps) { q.mbps = d.quality.mbps; }
        if !RES.iter().any(|r| r.0 == q.max_height) { q.max_height = d.quality.max_height; }
        q.hdr_brightness = q.hdr_brightness.clamp(50, 200);
        self.volume = if self.volume.is_finite() { self.volume.clamp(0.0, 1.0) } else { d.volume };
        self.leave_out.retain(|n| !n.trim().is_empty());
        self.leave_out.truncate(50);
        self.pop = self.pop.checked();
        self
    }
    /// The settings of a new install, for the same person.
    fn reset(&self) -> Settings { Settings { name: self.name.clone(), ..Settings::default() }.checked() }
}

/// Where the app keeps what it remembers. HQSS_DATA replaces it for tests.
fn data_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("HQSS_DATA") { return Some(d.into()); }
    if std::env::var_os("HQSS_DEMO").is_some() { return None; }
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("HQ ScreenShare"))
}
fn load_settings() -> Settings {
    let text = data_dir().and_then(|d| std::fs::read_to_string(d.join("settings.json")).ok());
    text.and_then(|s| serde_json::from_str::<Settings>(&s).ok()).unwrap_or_default().checked()
}
fn save_settings(s: &Settings) {
    if let Some(d) = data_dir() { people::write(&d.join("settings.json"), &serde_json::to_string_pretty(s).unwrap_or_default()); }
}

/// Windows' own fonts as fallbacks, for icons and other alphabets in names and chat.
fn add_system_fonts(ctx: &egui::Context) {
    let dir = PathBuf::from(std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into())).join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    for f in ["segoeui.ttf", "seguisym.ttf"] {
        let Ok(bytes) = std::fs::read(dir.join(f)) else { continue };
        fonts.font_data.insert(f.into(), Arc::new(egui::FontData::from_owned(bytes)));
        for list in fonts.families.values_mut() { list.push(f.into()); }
    }
    ctx.set_fonts(fonts);
}

#[derive(Clone, Copy, PartialEq)]
enum Tab { Chat, Files }

/// Questions asked before something is cut off or deleted.
#[derive(Clone, Copy, PartialEq)]
enum Confirm { Close, Leave, DeleteUploads, Reset }

pub struct App {
    rt: tokio::runtime::Runtime,
    ctx: egui::Context,
    shared: Option<Arc<Shared>>,
    cmd: Option<UnboundedSender<Cmd>>,
    settings: Settings,
    /// What the file has, and when it was written.
    saved: (Settings, std::time::Instant),
    me: Arc<Memory>,
    /// Requests to join that the taskbar button already flashed for.
    flashed: usize,
    /// Viewer: it was this app's turn to stream in the last frame.
    had_turn: bool,
    code_in: String,
    start_error: Option<String>,
    // host controls
    sources: Vec<VideoChoice>,
    source: Option<VideoChoice>,
    audio_opts: Vec<AudioChoice>,
    audio: AudioChoice,
    // view
    chat_in: String,
    show_chat: bool,
    tab: Tab,
    confirm: Option<Confirm>,
    /// The user agreed to close although files are being transferred.
    may_close: bool,
    /// Rooms that were left and may still be tidying up.
    left: Vec<Arc<Shared>>,
    fullscreen: bool,
    /// Viewer: the stream in this window.
    screen: Screen,
    /// Viewer: the stream in its own window, while that is open.
    pop: Option<Arc<PopOut>>,
    /// Whether new pictures go to the pop-out instead of this window.
    popped: Arc<AtomicBool>,
    preview_tex: Option<TextureHandle>,
    preview_seq: u64,
    updater: Updater,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> App {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(0x18, 0x1b, 0x22);
        visuals.window_fill = Color32::from_rgb(0x18, 0x1b, 0x22);
        visuals.extreme_bg_color = Color32::from_rgb(0x0f, 0x11, 0x15);
        cc.egui_ctx.set_visuals(visuals);
        add_system_fonts(&cc.egui_ctx);
        let settings = load_settings();
        let mut app = App {
            rt: tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio"),
            ctx: cc.egui_ctx.clone(),
            shared: None, cmd: None, saved: (settings.clone(), std::time::Instant::now()), me: Memory::new(data_dir()), flashed: 0, had_turn: false,
            audio: if settings.no_audio { AudioChoice::None } else { AudioChoice::System }, settings, code_in: String::new(), start_error: None,
            sources: Vec::new(), source: None, audio_opts: Vec::new(),
            chat_in: String::new(), show_chat: true, tab: Tab::Chat, confirm: None, may_close: false, left: Vec::new(), fullscreen: false,
            screen: Screen::new("main window"), pop: None, popped: Arc::default(), preview_tex: None, preview_seq: 0,
            updater: { let ctx = cc.egui_ctx.clone(); Updater::new(move || ctx.request_repaint_of(egui::ViewportId::ROOT)) },
        };
        if std::env::var_os("HQSS_DEMO").is_none() { app.updater.check(); }
        app.demo();
        app
    }

    /// Development aid: HQSS_DEMO=host opens a room and shares the screen,
    /// HQSS_DEMO=join:CODE joins one. Leaves saved settings alone.
    fn demo(&mut self) {
        let Ok(d) = std::env::var("HQSS_DEMO") else { return };
        if d == "host" {
            self.start_room(Mode::Host { name: "Demo Host".into(), codec: self.settings.codec.clone(), turn: None, me: self.me.clone(), again: false });
            self.refresh_sources();
            if let Some(v) = self.source.clone() { self.send(Cmd::StartShare { video: v, audio: self.audio.clone() }); }
            self.send(Cmd::Say("Welcome! Dropping the patch notes in a sec.".into()));
        } else if let Some(c) = d.strip_prefix("join:") {
            self.settings.volume = 0.0;
            self.start_room(Mode::Join { name: "Demo Viewer".into(), code: c.into(), codec: self.settings.codec.clone(), turn: None, me: self.me.clone() });
        }
    }

    fn busy(&self) -> bool { self.shared.as_ref().is_some_and(|s| s.st.lock().unwrap().busy()) }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(c) = self.confirm else { return };
        // The transfers may finish while the question is open.
        let still = match c { Confirm::Reset => self.shared.is_none(), Confirm::DeleteUploads => self.shared.is_some(), _ => self.busy() };
        if !still { self.confirm = None; return; }
        let is_host = self.is_host();
        let (title, text, yes, no) = match c {
            Confirm::DeleteUploads => ("Delete all uploaded files?", "Nobody in the room can download them any more. The people who uploaded them keep their own files.", "Delete", "Keep"),
            Confirm::Reset => ("Reset all settings?", "Video quality, codec, volume, programs left out of the sound, relay and the pop-out window go back to how they were at first. Your name, remembered friends and last room stay.", "Reset", "Cancel"),
            _ => ("Files are still transferring", if is_host { "Leaving now stops them and ends the room for everyone." } else { "Leaving now stops them. Unfinished files are deleted." },
                if c == Confirm::Close { "Close anyway" } else if is_host { "End room anyway" } else { "Leave anyway" }, "Keep going"),
        };
        let (mut go, mut stay) = (false, false);
        let r = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_max_width(360.0);
            ui.heading(title);
            ui.add_space(6.0);
            ui.label(text);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                stay = ui.button(no).clicked();
                go = ui.add(egui::Button::new(RichText::new(yes).color(Color32::WHITE)).fill(tone_color(Tone::Bad))).clicked();
            });
        });
        if go {
            match c {
                Confirm::Close => { self.may_close = true; ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
                Confirm::Leave => { self.back_to_start(); }
                Confirm::Reset => { self.settings = self.settings.reset(); self.audio = AudioChoice::System; self.save_settings(); }
                Confirm::DeleteUploads => {
                    let ids = self.shared.as_ref().unwrap().st.lock().unwrap().files.iter().filter(|f| !f.host).map(|f| f.id.clone()).collect();
                    self.send(Cmd::Remove(ids));
                }
            }
        }
        if go || stay || r.should_close() { self.confirm = None; }
    }

    fn send(&self, c: Cmd) { if let Some(tx) = &self.cmd { let _ = tx.send(c); } }

    fn turn(&self) -> Option<Turn> {
        let t = self.settings.turn.trim();
        if t.is_empty() { return None; }
        let mut it = t.split('|');
        Some(Turn { url: it.next()?.to_string(), user: it.next().unwrap_or("").to_string(), pass: it.next().unwrap_or("").to_string() })
    }

    fn begin(&mut self, mode: Mode) {
        self.save_settings();
        self.start_room(mode);
    }

    fn save_settings(&mut self) {
        if let Some(p) = &self.pop { self.settings.pop = p.setup(); }
        match self.audio { AudioChoice::None => self.settings.no_audio = true, AudioChoice::System => self.settings.no_audio = false, _ => {} }
        if self.settings != self.saved.0 { save_settings(&self.settings); }
        self.saved = (self.settings.clone(), std::time::Instant::now());
    }

    fn start_room(&mut self, mode: Mode) {
        let ctx = self.ctx.clone();
        let popped = self.popped.clone();
        let shared = Shared::new(move |picture| {
            let popped = popped.load(Ordering::Relaxed);
            if popped { ctx.request_repaint_of(screen::pop_id()); }
            if !popped || !picture { ctx.request_repaint_of(egui::ViewportId::ROOT); }
        });
        shared.volume.store(self.settings.volume.to_bits(), Ordering::Relaxed);
        self.cmd = Some(room::start(self.rt.handle(), shared.clone(), mode));
        self.shared = Some(shared);
        self.send(Cmd::Quality(self.settings.quality));
        self.send(Cmd::LeaveOut(self.settings.leave_out.clone()));
        self.had_turn = false;
        self.screen = Screen::new("main window"); self.preview_tex = None; self.preview_seq = 0;
        self.start_error = None;
    }

    fn refresh_sources(&mut self) {
        self.sources = video::list_sources();
        if self.source.as_ref().map(|s| !self.sources.contains(s)).unwrap_or(true) { self.source = self.sources.first().cloned(); }
        let mut a = vec![AudioChoice::None, AudioChoice::System];
        a.extend(audio::list_audio_apps().into_iter().map(|(pid, name)| AudioChoice::App { pid, name }));
        a.extend(audio::list_input_devices().into_iter().map(|(id, name)| AudioChoice::Device { id, name }));
        if !a.contains(&self.audio) { self.audio = AudioChoice::System; }
        self.audio_opts = a;
    }

    fn back_to_start(&mut self) {
        if let Some(sh) = &self.shared {
            // One guard for both reads: locking twice in one statement would deadlock.
            let st = sh.st.lock().unwrap();
            self.start_error = if st.code.is_empty() { st.banner.clone() } else { None };
        }
        self.unpop();
        self.left.retain(|s| !s.closed.load(Ordering::Acquire));
        self.left.extend(self.shared.take());
        self.cmd = None; // ends the session
        self.confirm = None; self.tab = Tab::Chat;
        if self.fullscreen { self.fullscreen = false; self.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false)); }
    }
}

fn tone_color(t: Tone) -> Color32 {
    match t { Tone::Ok => Color32::from_rgb(0x3e, 0xcf, 0x8e), Tone::Warn => Color32::from_rgb(0xf5, 0xa5, 0x24), Tone::Bad => Color32::from_rgb(0xf2, 0x5f, 0x5c), Tone::Neutral => Color32::GRAY }
}
fn name_color(name: &str) -> Color32 {
    let h = name.bytes().fold(0u32, |h, b| (h.wrapping_mul(31).wrapping_add(b as u32)) % 360) as f32 / 360.0;
    egui::ecolor::Hsva::new(h, 0.55, 0.95, 1.0).into()
}
fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).fill(Color32::from_rgb(0x20, 0x24, 0x2d)).corner_radius(8.0).inner_margin(14.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui)
    });
}

impl eframe::App for App {
    /// Ends the room properly when the window is closed: viewers are told, and
    /// uploads and unfinished downloads are deleted.
    fn on_exit(&mut self) {
        self.save_settings();
        self.cmd = None;
        self.left.extend(self.shared.take());
        let t = std::time::Instant::now();
        while t.elapsed().as_secs() < 5 && self.left.iter().any(|s| !s.closed.load(Ordering::Acquire)) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if ui.input(|i| i.viewport().close_requested()) && !self.may_close && self.busy() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Close);
            // The question must be seen when closing from the taskbar with only the pop-out visible.
            if ui.input(|i| i.viewport().minimized == Some(true)) { ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(false)); }
        }
        self.confirm_dialog(ui.ctx());
        // Not with every step of a slider.
        if self.saved.1.elapsed().as_millis() >= 1000 { self.save_settings(); } else if self.settings != self.saved.0 { ui.ctx().request_repaint_after(std::time::Duration::from_secs(1)); }
        let ended_back = self.shared.as_ref().map(|s| {
            let st = s.st.lock().unwrap();
            st.phase == Phase::Ended && (st.code.is_empty() || st.banner.is_none() && !st.is_host && st.code.is_empty())
        }).unwrap_or(false);
        if ended_back { self.back_to_start(); }
        if self.shared.is_none() { self.start_screen(ui); } else { self.room_screen(ui); }
    }
}

impl App {
    /// Shown on the start screen only, so an update never interrupts a room.
    fn update_card(&mut self, ui: &mut egui::Ui) {
        use update::State::*;
        let state = self.updater.state();
        match &state {
            Ready(info) => {
                self.save_settings();
                self.updater.install_and_restart(info);
            }
            Available(info) | Failed(info, _) => {
                card(ui, |ui| {
                    ui.strong(format!("Version {} is available", info.version));
                    ui.label(RichText::new(format!("You have {}. {} download; the app restarts when it's done.", update::VERSION, fmt_size(info.size))).weak());
                    if !info.notes.is_empty() {
                        egui::ScrollArea::vertical().max_height(120.0).id_salt("notes").show(ui, |ui| ui.label(&info.notes));
                    }
                    let failed = if let Failed(_, e) = &state { Some(e) } else { None };
                    if let Some(e) = failed { ui.colored_label(tone_color(Tone::Bad), format!("Update failed: {e}.")); }
                    ui.add_space(4.0);
                    if ui.button(if failed.is_some() { "Try again" } else { "Update now" }).clicked() { self.updater.download(info.clone()); }
                });
                ui.add_space(10.0);
            }
            Downloading(info, n) => {
                card(ui, |ui| {
                    ui.strong(format!("Downloading version {}", info.version));
                    ui.add(egui::ProgressBar::new(*n as f32 / info.size.max(1) as f32).show_percentage());
                });
                ui.add_space(10.0);
            }
            Checking | UpToDate | CheckFailed(_) => {}
        }
    }

    fn version_line(&mut self, ui: &mut egui::Ui) {
        use update::State::*;
        let note = match self.updater.state() {
            Checking => "checking for updates…".to_string(),
            UpToDate => "up to date".into(),
            CheckFailed(e) => format!("couldn't check for updates: {e}"),
            _ => return,
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("Version {} · {note}", update::VERSION)).weak().small());
            if self.updater.state() != Checking && ui.small_button("Check again").clicked() { self.updater.check(); }
        });
    }

    fn friends_list(&mut self, ui: &mut egui::Ui) {
        let friends = self.me.friends();
        egui::CollapsingHeader::new(format!("Remembered friends ({})", friends.len())).id_salt("friends").show(ui, |ui| {
            ui.label(RichText::new("People you let into a room before. They get into your rooms without asking.").weak());
            egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| for f in &friends {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&f.name).color(name_color(&f.name)));
                    if ui.small_button("Forget").on_hover_text("They have to be let in again next time").clicked() { self.me.unfriend(&f.key); }
                });
            });
        });
    }

    /// Host: people at the door, and viewers who want to stream.
    fn requests(&mut self, ui: &mut egui::Ui, list: &[Request], asks: &[Person]) {
        // Hosts are often in a game: flash the taskbar button once for everyone new.
        let n = list.len() + asks.len();
        if n > self.flashed { ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational)); }
        self.flashed = n;
        if n == 0 { return; }
        let friends = self.me.friends();
        egui::Panel::top("requests").frame(egui::Frame::new().fill(Color32::from_rgb(0x2b, 0x33, 0x46)).inner_margin(8.0)).show(ui, |ui| { for r in list {
            ui.horizontal_wrapped(|ui| {
                if r.old {
                    ui.strong("Someone with an older version wants to join.");
                    ui.label(RichText::new("It can't tell you who they are, and gives up after about 20 seconds.").weak());
                } else {
                    ui.label(RichText::new(&r.name).strong().color(name_color(&r.name)));
                    ui.strong("wants to join.");
                    if friends.iter().any(|f| f.name == r.name) { ui.colored_label(tone_color(Tone::Warn), format!("This isn't the {} you let in before, or they are on another PC.", r.name)); }
                }
                let tip = if r.old { "They will have to ask again next time" } else { "From now on they get in without asking" };
                if ui.add(egui::Button::new(RichText::new("Let in").color(Color32::BLACK)).fill(tone_color(Tone::Ok))).on_hover_text(tip).clicked() { self.send(Cmd::Admit(r.peer.clone())); }
                if ui.button("Don't let in").clicked() { self.send(Cmd::Refuse(r.peer.clone())); }
            });
        }
        for p in asks {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&p.name).strong().color(name_color(&p.name)));
                ui.strong("wants to share their screen.");
                if ui.add(egui::Button::new(RichText::new("Let them").color(Color32::BLACK)).fill(tone_color(Tone::Ok))).on_hover_text("Your own stream goes on until they start").clicked() { self.send(Cmd::GiveTurn(p.peer.clone())); }
                if ui.button("Not now").clicked() { self.send(Cmd::DenyTurn(p.peer.clone())); }
            });
        } });
    }

    // ===================================================================== start
    fn start_screen(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(12.0);
            ui.heading("HQ ScreenShare");
            ui.add_space(8.0);
            if let Some(e) = &self.start_error { ui.colored_label(tone_color(Tone::Warn), e); ui.add_space(6.0); }
            self.update_card(ui);
            card(ui, |ui| {
                ui.strong("Your name");
                ui.label(RichText::new("Shown to everyone in the room chat.").weak());
                ui.add(egui::TextEdit::singleline(&mut self.settings.name).hint_text("e.g. Alex").char_limit(24).desired_width(260.0));
            });
            ui.add_space(10.0);
            ui.columns(2, |cols| {
                card(&mut cols[0], |ui| {
                    ui.strong("Host a room");
                    ui.label(RichText::new("You stream your screen; friends with your room code ask to join, and you let them in.").weak());
                    ui.add_space(6.0);
                    let opts = codec_options();
                    let cur = opts.iter().find(|c| c.0 == self.settings.codec).unwrap_or(&opts[0]).1.clone();
                    egui::ComboBox::from_label("Video codec").selected_text(cur).width(330.0).show_ui(ui, |ui| {
                        for (v, l) in opts { ui.selectable_value(&mut self.settings.codec, v.clone(), l.as_str()); }
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Each viewer gets their own copy of the stream, so your upload is roughly bitrate × viewers.").weak().small());
                    ui.add_space(6.0);
                    let last = self.me.room();
                    let mut open = None;
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Create new room").clicked() { open = Some(false); }
                        if let Some(r) = &last && ui.button(format!("Reopen room {}", r.code)).on_hover_text("Same code and chat as last time. Files from last time are gone.").clicked() { open = Some(true); }
                    });
                    if last.is_some() { ui.label(RichText::new("A new room gets a new code and deletes the old room's chat.").weak().small()); }
                    if let Some(again) = open {
                        let m = Mode::Host { name: self.settings.name.clone(), codec: self.settings.codec.clone(), turn: self.turn(), me: self.me.clone(), again };
                        self.begin(m);
                        self.refresh_sources();
                    }
                });
                card(&mut cols[1], |ui| {
                    ui.strong("Join a room");
                    ui.label(RichText::new("Enter the room code the host gave you.").weak());
                    ui.add_space(6.0);
                    let r = ui.add(egui::TextEdit::singleline(&mut self.code_in).hint_text("room code").char_limit(12).desired_width(160.0)
                        .font(egui::TextStyle::Monospace));
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.add_space(6.0);
                    if ui.button("Join").clicked() || enter {
                        let code = clean_code(&self.code_in);
                        if code.is_empty() { self.start_error = Some("Enter the room code the host gave you.".into()); }
                        else { let m = Mode::Join { name: self.settings.name.clone(), code, codec: self.settings.codec.clone(), turn: self.turn(), me: self.me.clone() }; self.begin(m); }
                    }
                });
            });
            ui.add_space(10.0);
            egui::CollapsingHeader::new("Advanced: custom TURN relay (only if connecting fails)").show(ui, |ui| {
                ui.label(RichText::new("Strict networks can block direct connections. Enter the same TURN server on every computer. Format: turn:host:port|username|password").weak());
                ui.add(egui::TextEdit::singleline(&mut self.settings.turn).hint_text("turn:example.com:3478|user|pass").desired_width(f32::INFINITY));
            });
            ui.add_space(6.0);
            self.friends_list(ui);
            ui.add_space(10.0);
            if ui.button("Reset settings…").on_hover_text("Puts all settings back to how they were at first").clicked() { self.confirm = Some(Confirm::Reset); }
            ui.add_space(6.0);
            self.version_line(ui);
        });
    }

    // ====================================================================== room
    fn room_screen(&mut self, ui: &mut egui::Ui) {
        let sh = self.shared.clone().unwrap();
        // snapshot what we need this frame
        let (phase, is_host, code, status, tone, banner, sharing, remote_sharing, stats, host_name, viewers, hdr_active, uploads, free, requests, lost, streamer, asks, my_turn, asked, can_ask) = {
            let s = sh.st.lock().unwrap();
            (s.phase, s.is_host, s.code.clone(), s.status.clone(), s.tone, s.banner.clone(), s.sharing, s.remote_sharing, s.stats.clone(), s.whose().to_string(), s.viewers, s.hdr_active, s.uploads_bytes, s.disk_free, s.requests.clone(), s.reconnecting, s.streamer.clone(), s.turn_asks.clone(), s.my_turn, s.asked, s.can_ask)
        };

        if my_turn && !self.had_turn {
            self.refresh_sources();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
        }
        self.had_turn = my_turn;
        // Whoever streams sees their own preview, not a stream.
        let watching = !sharing && (remote_sharing || !is_host);
        if self.pop.as_ref().is_some_and(|p| p.closed()) || !watching { self.unpop(); }
        if let Some(p) = &self.pop { p.keep_open(ui.ctx()); }
        self.settings.volume = f32::from_bits(sh.volume.load(Ordering::Relaxed));

        // dropped files -> share
        let dropped: Vec<PathBuf> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        if !dropped.is_empty() && phase == Phase::InRoom { self.send(Cmd::ShareFiles(dropped)); }

        if !self.fullscreen {
            egui::Panel::top("top").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("HQ ScreenShare");
                    ui.label(RichText::new(&status).color(tone_color(tone)));
                    if phase == Phase::InRoom {
                        if is_host {
                            ui.separator();
                            ui.label("Room code");
                            ui.label(RichText::new(&code).monospace().strong().size(16.0));
                            if ui.button("Copy").clicked() { ui.ctx().copy_text(code.clone()); }
                            ui.separator();
                            let low = free.is_some_and(|f| f < LOW_SPACE);
                            let text = RichText::new(format!("Uploads: {}", fmt_size(uploads)));
                            let tip = format!("Space on this PC taken by files viewers uploaded. They are deleted when the room ends.{}\nClick to see the files.",
                                free.map(|f| format!("\n{} free on the drive.", fmt_size(f))).unwrap_or_default());
                            if ui.add(egui::Button::new(if low && uploads > 0 { text.color(tone_color(Tone::Warn)) } else { text })).on_hover_text(tip).clicked() {
                                (self.show_chat, self.tab) = (true, Tab::Files);
                            }
                        } else {
                            ui.separator();
                            let host = sh.st.lock().unwrap().host_name.clone();
                            ui.label(format!("{host}'s room · code {code}"));
                            if my_turn {
                                ui.separator();
                                ui.label(RichText::new("It's your turn to share").color(tone_color(Tone::Ok)));
                                if ui.button("Hand back").on_hover_text(format!("Stop, and let {host} share again")).clicked() { self.send(Cmd::HandBack); }
                            } else if can_ask {
                                ui.separator();
                                if asked { ui.label(RichText::new(format!("Asked {host}…")).weak()); }
                                else if ui.button("Ask to share").on_hover_text(format!("Ask {host} whether you can share your screen with the room")).clicked() { self.send(Cmd::AskTurn); }
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let leave = match phase { Phase::Ended => "Back", _ if is_host => "End room", _ => "Leave" };
                        if ui.add(egui::Button::new(RichText::new(leave).color(Color32::WHITE)).fill(tone_color(Tone::Bad))).clicked() {
                            if phase == Phase::Ended { self.back_to_start(); return; }
                            if self.busy() { self.confirm = Some(Confirm::Leave); return; }
                            self.send(Cmd::Leave);
                            self.back_to_start();
                            return;
                        }
                        if phase == Phase::InRoom && ui.button(if self.show_chat { "Hide side panel" } else { "Chat and files" }).clicked() { self.show_chat = !self.show_chat; }
                    });
                });
                if let Some(b) = &banner { ui.colored_label(tone_color(Tone::Warn), b); }
                if is_host && !streamer.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&streamer).strong().color(name_color(&streamer)));
                        ui.label(if remote_sharing { "is sharing their screen." } else { "can share their screen now." });
                        if ui.button("Take back").on_hover_text("End their turn. Sharing something yourself does the same.").clicked() { self.send(Cmd::TakeBack); }
                    });
                }
                if (is_host || my_turn) && phase == Phase::InRoom { self.host_toolbar(ui, sharing, sharing && hdr_active); }
                ui.add_space(4.0);
            });
        }
        if self.shared.is_none() { return; }
        if is_host { self.requests(ui, &requests, &asks); }

        if self.show_chat && phase != Phase::Connecting && !self.fullscreen {
            egui::Panel::right("chat").resizable(true).default_size(320.0).min_size(240.0).show(ui, |ui| self.side_panel(ui, &sh, phase));
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::BLACK)).show(ui, |ui| {
            let rect = ui.max_rect();
            if phase == Phase::Connecting {
                ui.centered_and_justified(|ui| ui.label(RichText::new(&status).size(18.0).color(Color32::GRAY)));
                return;
            }
            let shown = if !watching {
                if sharing {
                    let p = sh.preview.lock().unwrap();
                    if p.seq != self.preview_seq && p.width > 0 {
                        self.preview_seq = p.seq;
                        let img = egui::ColorImage::from_rgba_unmultiplied([p.width, p.height], &p.rgba);
                        match &mut self.preview_tex { Some(t) => t.set(img, TextureOptions::LINEAR), None => self.preview_tex = Some(ui.ctx().load_texture("preview", img, TextureOptions::LINEAR)) }
                    }
                    self.preview_tex.clone()
                } else { None }
            } else if self.pop.is_some() { None } else { self.screen.picture(ui.ctx(), &sh, remote_sharing) };

            match &shown {
                // The preview of one's own screen is small and just for checking, so it doesn't zoom.
                Some(tex) if !watching => screen::draw(ui, rect, View::default().rect(rect, tex.resolution_vec2()), tex),
                Some(tex) => if self.screen.show(ui, rect, tex).double_clicked() { self.toggle_fullscreen(ui.ctx()); },
                None if self.pop.is_some() => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(rect.height() / 2.0 - 30.0);
                        ui.label(RichText::new("The stream is in its own window.").size(16.0).color(Color32::GRAY));
                        ui.add_space(8.0);
                        if ui.button("Put it back here").clicked() { self.unpop(); }
                    });
                }
                None => {
                    let msg = if (is_host || my_turn) && !remote_sharing && phase != Phase::Ended { "Pick what to share above, then click \"Share\".".to_string() } else { screen::no_picture(phase, lost, remote_sharing, &host_name) };
                    ui.centered_and_justified(|ui| ui.label(RichText::new(msg).size(16.0).color(Color32::GRAY)));
                }
            }

            // overlays
            if !stats.is_empty() && (sharing || remote_sharing) {
                egui::Area::new(ui.scope_id().with("stats")).fixed_pos(rect.min + egui::vec2(8.0, 8.0)).show(ui.ctx(), |ui| {
                    egui::Frame::new().fill(screen::OVERLAY).corner_radius(6.0).inner_margin(6.0).show(ui, |ui| {
                        let label = if sharing { format!("You are sharing ({viewers} watching)\n{stats}") } else { stats.clone() };
                        ui.add(egui::Label::new(RichText::new(label).monospace().size(12.0).color(Color32::LIGHT_GRAY)).extend());
                    });
                });
            }
            if watching && phase == Phase::InRoom {
                egui::Area::new(ui.scope_id().with("ctrls")).pivot(egui::Align2::RIGHT_TOP).fixed_pos(rect.right_top() + egui::vec2(-8.0, 8.0)).show(ui.ctx(), |ui| {
                    egui::Frame::new().fill(screen::OVERLAY).corner_radius(6.0).inner_margin(6.0).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if let Some(tex) = &shown { self.screen.zoom_buttons(ui, rect, tex); ui.separator(); }
                            screen::volume_slider(ui, &sh);
                            if self.pop.is_none() {
                                if shown.is_some() && ui.button("Pop out").on_hover_text("Show the stream in its own window that stays in front of other windows").clicked() {
                                    if self.fullscreen { self.toggle_fullscreen(ui.ctx()); }
                                    self.pop_out(&sh);
                                }
                                if ui.button(if self.fullscreen { "Exit fullscreen" } else { "Fullscreen" }).clicked() { self.toggle_fullscreen(ui.ctx()); }
                            }
                        });
                    });
                });
            }
        });
        if self.fullscreen && ui.input(|i| i.key_pressed(egui::Key::Escape)) { self.toggle_fullscreen(&ui.ctx().clone()); }
    }

    fn pop_out(&mut self, sh: &Arc<Shared>) {
        self.pop = Some(PopOut::open(sh.clone(), self.settings.pop));
        self.popped.store(true, Ordering::Relaxed);
        self.screen = Screen::new("main window"); // frees the picture
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// Closes the pop-out window, if it is open.
    fn unpop(&mut self) {
        let Some(p) = self.pop.take() else { return };
        self.settings.pop = p.setup();
        self.popped.store(false, Ordering::Relaxed);
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn host_toolbar(&mut self, ui: &mut egui::Ui, sharing: bool, hdr_active: bool) {
        ui.horizontal_wrapped(|ui| {
            let src_label = self.source.as_ref().map(|s| s.label()).unwrap_or_else(|| "Nothing to share".into());
            ui.add_enabled_ui(!sharing, |ui| {
                egui::ComboBox::from_id_salt("source").width(260.0).selected_text(truncate(&src_label, 40)).show_ui(ui, |ui| {
                    for s in self.sources.clone() { ui.selectable_value(&mut self.source, Some(s.clone()), truncate(&s.label(), 60)); }
                });
            });
            let before = self.audio.clone();
            egui::ComboBox::from_id_salt("audio").width(230.0).selected_text(truncate(&format!("Audio: {}", self.audio.label()), 36)).show_ui(ui, |ui| {
                for a in self.audio_opts.clone() { ui.selectable_value(&mut self.audio, a.clone(), a.label()); }
            });
            if self.audio == AudioChoice::System { self.leave_out_menu(ui); }
            if self.audio != before { self.send(Cmd::SetAudio(self.audio.clone())); }
            if ui.button("⟳").on_hover_text("Refresh screens, windows and audio sources").clicked() { self.refresh_sources(); }
            if !sharing {
                if ui.add_enabled(self.source.is_some(), egui::Button::new("Share")).clicked() {
                    self.send(Cmd::StartShare { video: self.source.clone().unwrap(), audio: self.audio.clone() });
                }
            } else if ui.add(egui::Button::new(RichText::new("Stop sharing").color(Color32::WHITE)).fill(tone_color(Tone::Bad))).clicked() {
                self.send(Cmd::StopShare);
            }
            ui.separator();
            let q0 = self.settings.quality;
            egui::ComboBox::from_id_salt("res").selected_text(RES.iter().find(|r| r.0 == self.settings.quality.max_height).map(|r| r.1).unwrap_or("Native")).show_ui(ui, |ui| {
                for (v, l) in RES { ui.selectable_value(&mut self.settings.quality.max_height, *v, *l); }
            });
            egui::ComboBox::from_id_salt("fps").selected_text(format!("{} fps", self.settings.quality.fps)).show_ui(ui, |ui| {
                for v in FPS { ui.selectable_value(&mut self.settings.quality.fps, *v, format!("{v} fps")); }
            });
            egui::ComboBox::from_id_salt("mbps").selected_text(format!("{} Mbps", self.settings.quality.mbps)).show_ui(ui, |ui| {
                for v in MBPS { ui.selectable_value(&mut self.settings.quality.mbps, *v, format!("{v} Mbps per viewer")); }
            });
            egui::ComboBox::from_id_salt("mode").selected_text(if self.settings.quality.sharp { "Sharp (text)" } else { "Smooth (games)" }).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.settings.quality.sharp, false, "Smooth (games / video)");
                ui.selectable_value(&mut self.settings.quality.sharp, true, "Sharp (text / code)");
            });
            ui.checkbox(&mut self.settings.quality.hdr_to_sdr, "HDR → SDR").on_hover_text("When your display is in HDR mode, convert the picture so colors and brightness look normal for viewers. Does nothing on a normal display.");
            if self.settings.quality.hdr_to_sdr && hdr_active {
                ui.end_row(); // a slider does not wrap by itself
                ui.label("HDR brightness for viewers");
                ui.add(egui::Slider::new(&mut self.settings.quality.hdr_brightness, 50..=200).suffix("%"))
                    .on_hover_text("How bright the converted picture is for viewers. 100% matches Windows' SDR content brightness; an HDR game may need more or less.");
            }
            if self.settings.quality != q0 { self.send(Cmd::Quality(self.settings.quality)); }
        });
    }

    /// Which programs viewers don't hear.
    fn leave_out_menu(&mut self, ui: &mut egui::Ui) {
        let nice = |n: &str| if n.to_lowercase().ends_with(".exe") { n[..n.len() - 4].to_string() } else { n.to_string() };
        let out = &mut self.settings.leave_out;
        let label = match &out[..] { [] => "nothing".to_string(), [a] => nice(a), [a, rest @ ..] => format!("{} + {}", nice(a), rest.len()) };
        let mut names: Vec<String> = out.clone();
        let playing = self.audio_opts.iter().filter_map(|a| if let AudioChoice::App { name, .. } = a { Some(name.clone()) } else { None });
        for n in playing.chain(["Discord.exe".to_string()]) { if n.to_lowercase().ends_with(".exe") && !names.iter().any(|x| x.eq_ignore_ascii_case(&n)) { names.push(n); } }
        names.sort_by_key(|n| n.to_lowercase());
        let before = out.clone();
        egui::containers::menu::MenuButton::new(truncate(&format!("Left out: {label}"), 32)).config(egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)).ui(ui, |ui| {
            ui.label("Viewers don't hear:");
            for n in &names {
                let mut on = out.iter().any(|x| x.eq_ignore_ascii_case(n));
                if ui.checkbox(&mut on, nice(n)).changed() {
                    if on { out.push(n.clone()); } else { out.retain(|x| !x.eq_ignore_ascii_case(n)); }
                }
            }
            ui.label(RichText::new("Programs show up here once they have played a sound. Use ⟳ to look again.").weak().small());
        }).0.on_hover_text("Programs that are kept out of the stream's sound, so people in a call don't hear themselves");
        if *out != before { self.send(Cmd::LeaveOut(self.settings.leave_out.clone())); }
    }

    fn is_host(&self) -> bool { self.shared.as_ref().is_some_and(|s| s.st.lock().unwrap().is_host) }

    fn save_as(&mut self, id: &str, name: &str) {
        if let Some(dest) = rfd::FileDialog::new().set_title("Save file").set_file_name(crate::files::safe_file_name(name)).save_file() {
            self.send(Cmd::Download { id: id.to_string(), dest });
        }
    }
    fn pick_and_share(&mut self) {
        if let Some(paths) = rfd::FileDialog::new().set_title("Share files with the room").pick_files() { self.send(Cmd::ShareFiles(paths)); }
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, sh: &Arc<Shared>, phase: Phase) {
        let (roster, host, people, streamer, files, transfers, can_files) = {
            let s = sh.st.lock().unwrap();
            (s.roster.clone(), s.host_name.clone(), if s.is_host { s.people.clone() } else { Vec::new() }, s.streamer.clone(), s.files.len(), s.transfers.clone(), phase == Phase::InRoom && (s.is_host || s.files_ready))
        };
        ui.add_space(6.0);
        ui.strong(format!("In room ({})", roster.len()));
        ui.horizontal_wrapped(|ui| {
            for n in &roster {
                let t = if *n == host { format!("{n} ★") } else { n.clone() };
                let t = RichText::new(t).color(name_color(n));
                match people.iter().find(|p| p.name == *n) {
                    Some(p) => { ui.menu_button(t, |ui| {
                        if p.name == streamer { if ui.button("Take the stream back").clicked() { self.send(Cmd::TakeBack); ui.close(); } }
                        else if p.can_stream { if ui.button("Let them share their screen").clicked() { self.send(Cmd::GiveTurn(p.peer.clone())); ui.close(); } }
                        else { ui.label(RichText::new("Can't share with their older version").weak()); }
                        if ui.button("Remove from room").on_hover_text("They have to be let in again to come back").clicked() { self.send(Cmd::Kick(p.peer.clone())); ui.close(); }
                    }).response.on_hover_text("Click for more"); }
                    None => { ui.label(t); }
                }
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Chat, "Chat");
            ui.selectable_value(&mut self.tab, Tab::Files, if files > 0 { format!("Files ({files})") } else { "Files".into() });
        });
        ui.separator();

        egui::Panel::bottom("side_bottom").show_separator_line(false).show(ui, |ui| {
            self.transfer_rows(ui, &transfers);
            ui.add_space(4.0);
            if self.tab == Tab::Chat { self.chat_input(ui, phase, can_files); }
            else if ui.add_enabled(can_files, egui::Button::new("Share files…").min_size(egui::vec2(ui.available_width(), 0.0)))
                .on_hover_text("Or drag files onto the window").clicked() { self.pick_and_share(); }
            ui.add_space(6.0);
        });
        match self.tab {
            Tab::Chat => {
                let lines = sh.st.lock().unwrap().lines.clone();
                egui::ScrollArea::vertical().id_salt("chat").stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    for line in &lines { self.chat_line(ui, line, can_files); }
                });
            }
            Tab::Files => self.files_tab(ui, sh, &transfers, can_files),
        }
    }

    /// Running transfers above the input. In the Files tab downloads show at their file instead.
    fn transfer_rows(&mut self, ui: &mut egui::Ui, transfers: &[Transfer]) {
        let rows: Vec<&Transfer> = transfers.iter().filter(|t| t.finished.is_some() || self.tab == Tab::Chat || t.file.is_none()).collect();
        let waiting = rows.iter().filter(|t| t.finished.is_none() && !t.started).count();
        let ended: Vec<_> = rows.iter().filter(|t| t.finished.is_some()).collect();
        for t in &ended[ended.len().saturating_sub(3)..] {
            let text = t.finished.as_deref().unwrap();
            ui.add(egui::Label::new(RichText::new(text).small().weak()).truncate()).on_hover_text(text);
        }
        for t in rows.iter().filter(|t| t.finished.is_none() && t.started).take(4) {
            self.transfer_row(ui, &t.label, t);
        }
        if waiting > 0 {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{waiting} more waiting")).small().weak());
                if ui.small_button("Cancel them").clicked() {
                    for t in rows.iter().filter(|t| t.finished.is_none() && !t.started) { self.send(Cmd::Cancel(t.id)); }
                }
            });
        }
    }
    fn transfer_row(&mut self, ui: &mut egui::Ui, label: &str, t: &Transfer) {
        self.row(ui, |ui| { ui.add(egui::Label::new(RichText::new(label).small()).truncate()).on_hover_text(label); },
            |app, ui| if ui.small_button("Cancel").clicked() { app.send(Cmd::Cancel(t.id)); });
        ui.label(RichText::new(t.detail()).small().weak());
        ui.add(egui::ProgressBar::new(if t.total > 0 { t.done as f32 / t.total as f32 } else { 0.0 }).desired_height(4.0));
    }
    /// Text that shortens to make room for the buttons on its right.
    fn row(&mut self, ui: &mut egui::Ui, text: impl FnOnce(&mut egui::Ui), buttons: impl FnOnce(&mut App, &mut egui::Ui)) {
        let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y); // one line, not all the height that is left
        ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            buttons(self, ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), text);
        });
    }

    fn chat_input(&mut self, ui: &mut egui::Ui, phase: Phase, can_files: bool) {
        ui.horizontal(|ui| {
            if ui.add_enabled(can_files, egui::Button::new("📎"))
                .on_hover_text("Share files with the room (or drag files onto the window)").clicked() { self.pick_and_share(); }
            let send_w = 56.0;
            let r = ui.add_enabled(phase == Phase::InRoom, egui::TextEdit::singleline(&mut self.chat_in).hint_text("Say something…").char_limit(500)
                .desired_width(ui.available_width() - send_w));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let input_id = r.id;
            drop(r);
            if (ui.add_enabled(phase == Phase::InRoom, egui::Button::new("Send")).clicked() || enter) && !self.chat_in.trim().is_empty() {
                let text = std::mem::take(&mut self.chat_in);
                self.send(Cmd::Say(text));
                ui.memory_mut(|m| m.request_focus(input_id));
            }
        });
    }

    fn files_tab(&mut self, ui: &mut egui::Ui, sh: &Arc<Shared>, transfers: &[Transfer], can_files: bool) {
        let (files, saved, me, is_host, bytes, count, free, sending) = {
            let s = sh.st.lock().unwrap();
            (s.files.clone(), s.saved.clone(), s.my_name.clone(), s.is_host, s.uploads_bytes, s.uploads_count, s.disk_free, s.sending)
        };
        if is_host {
            egui::Frame::group(ui.style()).fill(Color32::from_rgb(0x20, 0x24, 0x2d)).corner_radius(6.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Uploaded files on this PC").small().weak());
                self.row(ui, |ui| { ui.label(RichText::new(fmt_size(bytes)).strong().size(20.0)); },
                    |app, ui| if ui.add_enabled(files.iter().any(|f| !f.host), egui::Button::new("Delete all")).clicked() { app.confirm = Some(Confirm::DeleteUploads); });
                let mut t = format!("{count} file{}", if count == 1 { "" } else { "s" });
                if let Some(f) = free { t += &format!(" · {} free on the drive", fmt_size(f)); }
                let low = free.is_some_and(|f| f < LOW_SPACE);
                ui.label(if low { RichText::new(t).small().color(tone_color(Tone::Warn)) } else { RichText::new(t).small().weak() });
                ui.label(RichText::new("Deleted when the room ends").small().weak());
            });
            if sending > 0 { ui.label(RichText::new(format!("Viewers are downloading {sending} file{}", if sending == 1 { "" } else { "s" })).small()); }
            ui.add_space(4.0);
        }
        let running = |id: &str| transfers.iter().find(|t| t.finished.is_none() && t.file.as_deref() == Some(id));
        let mine = |f: &FileEntry| if is_host { f.host } else { f.from == me };
        let open: Vec<String> = files.iter().filter(|f| !mine(f) && running(&f.id).is_none() && !saved.contains_key(&f.id)).map(|f| f.id.clone()).collect();
        if open.len() > 1 && can_files {
            if ui.button(format!("Download all ({})", open.len())).on_hover_text("Pick a folder to save them in").clicked() {
                if let Some(dir) = rfd::FileDialog::new().set_title("Save all files in this folder").pick_folder() { self.send(Cmd::DownloadAll { ids: open, dir }); }
            }
            ui.add_space(4.0);
        }
        if files.is_empty() {
            ui.label(RichText::new("No files yet. Everyone in the room can share files here.").weak());
            return;
        }
        egui::ScrollArea::vertical().id_salt("files").auto_shrink([false, false]).show(ui, |ui| {
            for f in files.iter().rev() {
                ui.push_id(&f.id, |ui| {
                    let run = running(&f.id);
                    ui.add(egui::Label::new(RichText::new(&f.name).strong()).truncate()).on_hover_text(&f.name);
                    let info = match (run, saved.get(&f.id)) {
                        (Some(t), _) => t.detail(),
                        (None, Some(_)) => format!("{} · saved", fmt_size(f.size)),
                        _ if mine(f) => format!("{} · shared by you", fmt_size(f.size)),
                        _ => format!("{} · from {}", fmt_size(f.size), f.from),
                    };
                    self.row(ui, |ui| { ui.add(egui::Label::new(RichText::new(&info).small().weak()).truncate()).on_hover_text(&info); }, |app, ui| {
                        if is_host {
                            let tip = if f.host { "Stop sharing this file. Your own file stays where it is." } else { "Delete this upload from the room and this PC" };
                            if ui.add_enabled(can_files, egui::Button::new("Remove")).on_hover_text(tip).clicked() { app.send(Cmd::Remove(vec![f.id.clone()])); }
                        }
                        if let Some(t) = run {
                            if ui.button("Cancel").clicked() { app.send(Cmd::Cancel(t.id)); }
                        } else if let Some(p) = saved.get(&f.id) {
                            if ui.button("Show").on_hover_text(p.display().to_string()).clicked() { show_in_folder(p); }
                        } else if !mine(f) && ui.add_enabled(can_files, egui::Button::new("Download")).clicked() { app.save_as(&f.id, &f.name); }
                    });
                    if let Some(t) = run.filter(|t| t.started) {
                        ui.add(egui::ProgressBar::new(if t.total > 0 { t.done as f32 / t.total as f32 } else { 0.0 }).desired_height(4.0));
                    }
                    ui.separator();
                });
            }
        });
    }

    fn chat_line(&mut self, ui: &mut egui::Ui, l: &ChatLine, can: bool) {
        match l.kind {
            LineKind::System => { ui.label(RichText::new(&l.text).italics().weak().small()); }
            _ => {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let secs = (l.ts / 1000) as i64;
                    let t = chrono_local(secs);
                    ui.label(RichText::new(t).weak().small());
                    ui.label(RichText::new(format!("{}{}", l.from, if l.host { " ★" } else { "" })).strong().color(name_color(&l.from)));
                    if l.kind == LineKind::Chat { ui.label(&l.text); }
                    else if l.file.is_some() { ui.label("shared a file"); }
                    else { ui.label("shared a file that was removed:"); ui.label(RichText::new(&l.text).weak()); }
                });
                if let Some(f) = &l.file {
                    egui::Frame::group(ui.style()).corner_radius(6.0).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(format!("📄 {}", truncate(&f.name, 30))).on_hover_text(&f.name);
                            ui.label(RichText::new(fmt_size(f.size)).weak().small());
                            // The host's own files are already on the host's PC.
                            if can && !(l.host && self.is_host()) && ui.button("Download").clicked() { self.save_as(&f.id, &f.name); }
                        });
                    });
                }
            }
        }
    }
}

/// The host's storage display turns orange below this much free space.
const LOW_SPACE: u64 = 5 << 30;

/// Opens the folder of a saved file with the file selected.
fn show_in_folder(p: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n - 1).collect::<String>()) }
}

/// HH:MM in local time, via the Win32 API (avoids pulling in a date crate).
fn chrono_local(unix_secs: i64) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ft_val = (unix_secs as u64 + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ft_val as u32, dwHighDateTime: (ft_val >> 32) as u32 };
    unsafe {
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() { return String::new(); }
        format!("{:02}:{:02}", local.wHour, local.wMinute)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_and_repair_themselves() {
        let mut s = Settings { name: "Bob".into(), volume: 0.4, no_audio: true, leave_out: vec!["Spotify.exe".into(), "Discord.exe".into()], turn: "turn:x".into(), ..Default::default() }.checked();
        s.quality.fps = 30; s.quality.max_height = Some(1080); s.quality.hdr_brightness = 120;
        s.pop = PopSetup { pin: false, opacity: 60, place: Some([-1900, 40, 640, 360]) };
        let back = serde_json::from_str::<Settings>(&serde_json::to_string(&s).unwrap()).unwrap().checked();
        assert!(back == s);
        // from 0.5.0
        let old = serde_json::from_str::<Settings>(r#"{"name":"Bob","codec":"video/VP9","turn":"","gpu_known":true}"#).unwrap().checked();
        assert!(old.codec == "video/VP9" && old.volume == 1.0 && old.leave_out == ["Discord.exe"] && old.pop.pin && old.quality == Quality::default());
        // nonsense
        let bad = serde_json::from_str::<Settings>(r#"{"volume":-3,"quality":{"fps":7,"mbps":0,"max_height":3,"hdr_brightness":9999},"pop":{"opacity":0,"place":[0,0,1,1]}}"#).unwrap().checked();
        assert!(bad.volume == 0.0 && bad.quality == Quality { hdr_brightness: 200, ..Default::default() } && bad.pop == PopSetup { opacity: 20, ..Default::default() });
        // a reset keeps only the name
        let r = s.reset();
        assert!(r == Settings { name: "Bob".into(), ..Default::default() }.checked() && r != s);
    }
}
