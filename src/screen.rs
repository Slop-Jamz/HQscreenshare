//! The stream picture as a viewer sees it, and the pop-out window that can stay on top of other programs.
use crate::room::{self, Phase, Shared};
use crate::view::View;
use crate::win;
use eframe::egui::{self, Color32, Rect, Response, RichText, TextureHandle, TextureOptions, Vec2, ViewportCommand, ViewportId, WindowLevel, pos2, vec2};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const OVERLAY: Color32 = Color32::from_black_alpha(160);

/// One place where the stream is shown, with its own zoom.
pub struct Screen {
    name: &'static str,
    tex: Option<TextureHandle>,
    seq: u64,
    view: View,
    /// Debug counter: frames shown since `drawn_at`.
    drawn: u32,
    drawn_at: Instant,
}

impl Screen {
    pub fn new(name: &'static str) -> Screen { Screen { name, tex: None, seq: 0, view: View::default(), drawn: 0, drawn_at: Instant::now() } }

    /// The newest picture, or None while nobody is sharing.
    pub fn picture(&mut self, ctx: &egui::Context, sh: &Shared, sharing: bool) -> Option<TextureHandle> {
        if !sharing { self.view = View::default(); return None; }
        let f = sh.frame.lock().unwrap();
        if f.width == 0 { self.tex = None; }
        if f.seq != self.seq && f.width > 0 {
            self.seq = f.seq;
            // fully opaque, so the cheaper premultiplied conversion is exact
            let img = egui::ColorImage::from_rgba_premultiplied([f.width, f.height], &f.rgba);
            drop(f);
            self.drawn += 1;
            if self.drawn_at.elapsed().as_secs() >= 1 {
                room::trace(&format!("{}: {} new frames drawn", self.name, self.drawn));
                (self.drawn, self.drawn_at) = (0, Instant::now());
            }
            match &mut self.tex { Some(t) => t.set(img, TextureOptions::LINEAR), None => self.tex = Some(ctx.load_texture(self.name, img, TextureOptions::LINEAR)) }
        }
        self.tex.clone()
    }

    /// Draws the picture and handles zooming and moving with the mouse.
    pub fn show(&mut self, ui: &egui::Ui, stage: Rect, tex: &TextureHandle) -> Response {
        let resp = self.view.interact(ui, stage, size(tex));
        draw(ui, stage, self.view.rect(stage, size(tex)), tex);
        resp
    }

    pub fn zoom_buttons(&mut self, ui: &mut egui::Ui, stage: Rect, tex: &TextureHandle) {
        let tip = "Scroll over the stream to zoom in, drag to move around. Only you see it.";
        let mut step = None;
        ui.label(RichText::new("Zoom").color(Color32::LIGHT_GRAY)).on_hover_text(tip);
        if ui.add_enabled(self.view.zoomed(), egui::Button::new("−")).on_hover_text("Zoom out").clicked() { step = Some(1.0 / 1.5); }
        ui.label(RichText::new(format!("{:.1}×", self.view.zoom)).monospace().color(Color32::LIGHT_GRAY)).on_hover_text(tip);
        if ui.button("+").on_hover_text("Zoom in").clicked() { step = Some(1.5); }
        if ui.add_enabled(self.view.zoomed(), egui::Button::new("Fit")).on_hover_text("Show the whole picture").clicked() { step = Some(0.0); }
        if let Some(f) = step {
            self.view.zoom_at(stage, size(tex), stage.center(), f);
            ui.ctx().request_repaint();
        }
    }
}

fn size(tex: &TextureHandle) -> Vec2 { let [w, h] = tex.resolution(); vec2(w as f32, h as f32) }

pub fn draw(ui: &egui::Ui, stage: Rect, at: Rect, tex: &TextureHandle) {
    ui.painter().with_clip_rect(stage).image(tex.id(), at, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
}

pub fn volume_slider(ui: &mut egui::Ui, sh: &Shared) {
    let mut v = f32::from_bits(sh.volume.load(Relaxed));
    ui.label(RichText::new("Volume").color(Color32::LIGHT_GRAY));
    if ui.add(egui::Slider::new(&mut v, 0.0..=1.0).show_value(false)).changed() { sh.volume.store(v.to_bits(), Relaxed); }
}

/// What to say in place of the picture.
pub fn no_picture(phase: Phase, lost: bool, sharing: bool, who: &str) -> String {
    if phase == Phase::Ended { "This room has ended.".into() } else if lost { "Connection lost. Reconnecting…".into() } else if sharing { format!("Waiting for {who}'s picture…") } else { format!("{who} isn't sharing their screen yet.") }
}

pub fn pop_id() -> ViewportId { ViewportId::from_hash_of("popout") }

/// The least of the pop-out that can be left visible, in percent.
const MIN_OPACITY: u8 = 20;
/// Width of the edges that resize the pop-out.
const EDGE: f32 = 6.0;

/// How the pop-out window was last used, for the next time it is opened.
#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PopSetup {
    pub pin: bool,
    /// Percent; 100 = solid.
    pub opacity: u8,
    /// Left, top, width and height in screen pixels.
    pub place: Option<[i32; 4]>,
}
impl Default for PopSetup { fn default() -> Self { PopSetup { pin: true, opacity: 100, place: None } } }
impl PopSetup {
    pub fn checked(self) -> PopSetup {
        PopSetup { opacity: self.opacity.clamp(MIN_OPACITY, 100), place: self.place.filter(|p| p.iter().all(|v| v.abs() < 50_000) && p[2] >= 100 && p[3] >= 60), ..self }
    }
}

/// The stream in a window of its own. It repaints by itself, so it stays smooth
/// while the main window is minimized (Windows hardly repaints that then).
pub struct PopOut {
    sh: Arc<Shared>,
    screen: Mutex<Screen>,
    setup: Mutex<PopSetup>,
    first_size: Vec2,
    title: String,
    /// The window, once Windows has it, and the opacity it was given.
    window: Mutex<Option<(isize, u8)>>,
    /// Its size in points and since when, to notice when resizing is over.
    sized: Mutex<(Vec2, f64)>,
    fullscreen: AtomicBool,
    closed: AtomicBool,
}

impl PopOut {
    pub fn open(sh: Arc<Shared>, setup: PopSetup) -> Arc<PopOut> {
        let shape = { let f = sh.frame.lock().unwrap(); if f.width > 0 { f.height as f32 / f.width as f32 } else { 9.0 / 16.0 } };
        let first_size = vec2(640.0, (640.0 * shape).clamp(180.0, 700.0));
        let title = format!("{}'s screen", sh.st.lock().unwrap().whose());
        Arc::new(PopOut { sh, title, screen: Mutex::new(Screen::new("pop-out")), setup: Mutex::new(setup), first_size, window: Mutex::new(None), sized: Mutex::new((Vec2::ZERO, 0.0)), fullscreen: false.into(), closed: false.into() })
    }

    pub fn setup(&self) -> PopSetup { *self.setup.lock().unwrap() }
    pub fn closed(&self) -> bool { self.closed.load(Relaxed) }

    /// To be called in every pass of the main window for as long as the pop-out is open.
    pub fn keep_open(self: &Arc<Self>, ctx: &egui::Context) {
        let level = if self.setup().pin { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
        let b = egui::ViewportBuilder::default().with_title(&self.title).with_decorations(false).with_active(std::env::var_os("HQSS_DEMO").is_none())
            .with_inner_size(self.first_size).with_min_inner_size([320.0, 180.0]).with_window_level(level);
        let me = self.clone();
        ctx.show_viewport_deferred(pop_id(), b, move |ui, _| me.ui(ui));
    }

    fn close(&self, ctx: &egui::Context) {
        self.closed.store(true, Relaxed);
        ctx.request_repaint_of(ViewportId::ROOT);
    }

    fn set_fullscreen(&self, ctx: &egui::Context, on: bool) {
        self.fullscreen.store(on, Relaxed);
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    /// Restores where the window was, keeps note of where it is, and makes it see-through.
    fn window(&self, plain: bool) {
        let mut w = self.window.lock().unwrap();
        let mut setup = self.setup.lock().unwrap();
        let Some((h, opacity)) = w.as_mut() else {
            let Some(h) = win::find(&self.title) else { return };
            // Twice, because moving to a screen with another scale changes the size.
            if let Some(p) = setup.place { win::set_place(h, p); win::set_place(h, p); }
            *w = Some((h, 100));
            return;
        };
        if *opacity != setup.opacity { *opacity = setup.opacity; win::set_opacity(*h, setup.opacity); }
        if plain && let Some(p) = win::place(*h) { setup.place = Some(p); }
    }

    /// Dragging the edges resizes the window, as it has no frame.
    fn edges(&self, ui: &egui::Ui, r: Rect) {
        use egui::{CursorIcon as C, ResizeDirection as D};
        let (a, b, e) = (r.min, r.max, EDGE);
        let c = 2.0 * e; // corners are easier to hit
        for (d, icon, min, max) in [
            (D::North, C::ResizeVertical, a, pos2(b.x, a.y + e)), (D::South, C::ResizeVertical, pos2(a.x, b.y - e), b),
            (D::West, C::ResizeHorizontal, a, pos2(a.x + e, b.y)), (D::East, C::ResizeHorizontal, pos2(b.x - e, a.y), b),
            (D::NorthWest, C::ResizeNwSe, a, a + vec2(c, c)), (D::SouthEast, C::ResizeNwSe, b - vec2(c, c), b),
            (D::NorthEast, C::ResizeNeSw, pos2(b.x - c, a.y), pos2(b.x, a.y + c)), (D::SouthWest, C::ResizeNeSw, pos2(a.x, b.y - c), pos2(a.x + c, b.y)),
        ] {
            let resp = ui.interact(Rect::from_min_max(min, max), ui.scope_id().with(("edge", icon as u32, min.x as i32, min.y as i32)), egui::Sense::drag());
            if resp.hovered() { ui.ctx().set_cursor_icon(icon); }
            if resp.drag_started() { ui.ctx().send_viewport_cmd(ViewportCommand::BeginResize(d)); }
        }
    }

    /// Once resizing is over, takes off what would be black bars.
    fn hug(&self, ctx: &egui::Context, now: Vec2, picture: Vec2, time: f64) {
        let mut s = self.sized.lock().unwrap();
        if (s.0 - now).length() > 0.5 { *s = (now, time); ctx.request_repaint_after(std::time::Duration::from_millis(600)); return; }
        if time - s.1 < 0.5 || s.1 < 0.0 { return; }
        s.1 = -1.0; // once per size
        let want = vec2(now.x, (now.x * picture.y / picture.x).max(180.0));
        if (want.y - now.y).abs() > 2.0 { ctx.send_viewport_cmd(ViewportCommand::InnerSize(want)); }
    }

    fn ui(&self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let full = self.fullscreen.load(Relaxed);
        let (phase, sharing, lost, host) = { let s = self.sh.st.lock().unwrap(); (s.phase, s.remote_sharing, s.reconnecting, s.whose().to_string()) };
        let (close, plain, inside, held, esc, time) = ui.input(|i| {
            let v = i.viewport();
            let plain = !full && v.maximized != Some(true) && v.minimized != Some(true);
            (v.close_requested(), plain, i.pointer.has_pointer(), i.pointer.any_down(), i.key_pressed(egui::Key::Escape), i.time)
        });
        if close { self.close(&ctx); return; }
        self.window(plain);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::BLACK)).show(ui, |ui| {
            let rect = ui.max_rect();
            let mut screen = self.screen.lock().unwrap();
            let pic = screen.picture(&ctx, &self.sh, sharing);
            match &pic {
                Some(tex) => {
                    let resp = screen.show(ui, rect, tex);
                    if resp.double_clicked() { self.set_fullscreen(&ctx, !full); }
                    if plain && !screen.view.zoomed() {
                        if resp.drag_started() { ctx.send_viewport_cmd(ViewportCommand::StartDrag); }
                        self.hug(&ctx, rect.size(), size(tex), time);
                    }
                }
                None => {
                    if plain && ui.interact(rect, ui.scope_id().with("move"), egui::Sense::drag()).drag_started() { ctx.send_viewport_cmd(ViewportCommand::StartDrag); }
                    ui.centered_and_justified(|ui| ui.add(egui::Label::new(RichText::new(no_picture(phase, lost, sharing, &host)).size(16.0).color(Color32::GRAY)).selectable(false)));
                }
            }
            if plain { self.edges(ui, rect); }
            // The buttons would cover much of a small window, so only while the mouse is here.
            if !inside && !held && std::env::var_os("HQSS_BUTTONS").is_none() { return; }
            egui::Area::new(ui.scope_id().with("ctrls")).fixed_pos(rect.min + vec2(8.0, 8.0)).show(&ctx, |ui| {
                egui::Frame::new().fill(OVERLAY).corner_radius(6.0).inner_margin(6.0).show(ui, |ui| {
                    ui.set_max_width(rect.width() - 28.0);
                    ui.spacing_mut().slider_width = 70.0;
                    ui.horizontal_wrapped(|ui| {
                        let mut pin = self.setup().pin;
                        if ui.checkbox(&mut pin, "Keep on top").on_hover_text("Keep this window in front of all other windows").changed() {
                            self.setup.lock().unwrap().pin = pin;
                            ctx.request_repaint_of(ViewportId::ROOT); // applies it
                        }
                        if ui.button("Put back").on_hover_text("Close this window and show the stream in the main window again").clicked() {
                            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Minimized(false));
                            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Focus);
                            self.close(&ctx);
                        }
                        if ui.button(if full { "Exit fullscreen" } else { "Fullscreen" }).clicked() { self.set_fullscreen(&ctx, !full); }
                        let mut clear = 100 - self.setup().opacity;
                        ui.label(RichText::new("See-through").color(Color32::LIGHT_GRAY));
                        if ui.add(egui::Slider::new(&mut clear, 0..=100 - MIN_OPACITY).show_value(false)).on_hover_text("See what is behind this window").changed() { self.setup.lock().unwrap().opacity = 100 - clear; ctx.request_repaint(); }
                        volume_slider(ui, &self.sh);
                        // Dragging a zoomed picture moves around in it instead.
                        if screen.view.zoomed() && plain && ui.add(egui::Button::new("Move").sense(egui::Sense::drag())).on_hover_text("Drag this to move the window").drag_started() { ctx.send_viewport_cmd(ViewportCommand::StartDrag); }
                        if let Some(tex) = &pic { screen.zoom_buttons(ui, rect, tex); }
                    });
                });
            });
        });
        if full && esc { self.set_fullscreen(&ctx, false); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Shape};
    use std::collections::HashMap;

    struct Bench { ctx: Context, pop: Arc<PopOut>, size: Vec2, time: f64, texts: HashMap<String, Rect>, cmds: Vec<ViewportCommand> }

    impl Bench {
        fn new(size: Vec2) -> Bench {
            let sh = Shared::new(|_| {});
            { let mut s = sh.st.lock().unwrap(); s.phase = Phase::InRoom; s.remote_sharing = true; s.host_name = "Host".into(); }
            { let mut f = sh.frame.lock().unwrap(); (f.width, f.height, f.seq) = (64, 36, 1); f.rgba = vec![255; 64 * 36 * 4]; }
            Bench { ctx: Context::default(), pop: PopOut::open(sh, PopSetup::default()), size, time: 0.0, texts: HashMap::new(), cmds: Vec::new() }
        }
        fn frame(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)), time: Some(self.time), events, ..Default::default() };
            let pop = self.pop.clone();
            let out = self.ctx.run_ui(input, |ui| pop.ui(ui));
            fn texts(s: &Shape, to: &mut HashMap<String, Rect>) {
                match s {
                    Shape::Text(t) => { to.insert(t.galley.text().into(), t.visual_bounding_rect()); }
                    Shape::Vec(v) => v.iter().for_each(|s| texts(s, to)),
                    _ => {}
                }
            }
            self.texts.clear();
            for s in &out.shapes { texts(&s.shape, &mut self.texts); }
            for v in out.viewport_output.values() { self.cmds.extend(v.commands.iter().cloned()); }
        }
        fn point(&mut self, at: Pos2) { for _ in 0..4 { self.frame(vec![Event::PointerMoved(at)]); } }
        fn press(&mut self, at: Pos2) {
            for pressed in [true, false] { self.frame(vec![Event::PointerButton { pos: at, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]); }
        }
        fn click(&mut self, text: &str) {
            let at = self.texts.get(text).unwrap_or_else(|| panic!("no {text:?} in {:?}", self.texts.keys())).center();
            self.point(at); self.press(at); self.frame(vec![]);
        }
    }

    #[test]
    fn buttons_show_under_the_mouse_and_fit() {
        for size in [vec2(320.0, 180.0), vec2(640.0, 268.0), vec2(1600.0, 900.0)] {
            let mut b = Bench::new(size);
            b.frame(vec![]); b.frame(vec![]);
            assert!(b.texts.is_empty(), "covers the picture without the mouse: {:?}", b.texts);
            b.point((size * 0.8).to_pos2());
            for t in ["Keep on top", "Put back", "Fullscreen", "See-through", "Volume", "+", "Fit"] {
                let r = b.texts.get(t).unwrap_or_else(|| panic!("{t} missing at {size:?}"));
                assert!(Rect::from_min_size(Pos2::ZERO, size).contains_rect(*r), "{t} outside at {size:?}: {r:?}");
            }
            println!("{size:?}: buttons reach down to {}", b.texts.values().map(|r| r.max.y).fold(0.0, f32::max));
            b.frame(vec![Event::PointerGone]); b.frame(vec![]);
            assert!(b.texts.is_empty());
        }
    }

    #[test]
    fn buttons_work() {
        let mut b = Bench::new(vec2(640.0, 360.0));
        b.point(pos2(400.0, 300.0));
        b.click("Keep on top"); assert!(!b.pop.setup().pin);
        b.click("Keep on top"); assert!(b.pop.setup().pin);
        b.click("+"); assert!(b.pop.screen.lock().unwrap().view.zoomed());
        b.click("Fit"); assert!(!b.pop.screen.lock().unwrap().view.zoomed());

        let full = |b: &mut Bench| b.cmds.drain(..).filter_map(|c| if let ViewportCommand::Fullscreen(f) = c { Some(f) } else { None }).next_back();
        b.click("Fullscreen"); assert_eq!(full(&mut b), Some(true));
        b.frame(vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }]);
        assert_eq!(full(&mut b), Some(false));
        for _ in 0..60 { b.frame(vec![]); } // so earlier clicks don't count
        let at = pos2(400.0, 300.0);
        b.point(at); b.press(at); b.press(at); assert_eq!(full(&mut b), Some(true));

        assert!(!b.pop.closed());
        b.click("Put back"); assert!(b.pop.closed());
    }

    #[test]
    fn moves_resizes_and_fits_the_picture() {
        let mut b = Bench::new(vec2(640.0, 400.0)); // the picture is 16:9, so too tall
        let drag = |b: &mut Bench, from: Pos2| {
            b.point(from);
            b.frame(vec![Event::PointerButton { pos: from, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
            for i in 1..5 { b.frame(vec![Event::PointerMoved(from + vec2(5.0 * i as f32, 5.0 * i as f32))]); }
            b.frame(vec![Event::PointerButton { pos: from, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
            b.cmds.drain(..).filter(|c| matches!(c, ViewportCommand::StartDrag | ViewportCommand::BeginResize(_))).collect::<Vec<_>>()
        };
        use egui::ResizeDirection as D;
        assert_eq!(drag(&mut b, pos2(300.0, 300.0)), [ViewportCommand::StartDrag]);
        for (at, d) in [((638.0, 200.0), D::East), ((638.0, 398.0), D::SouthEast), ((2.0, 398.0), D::SouthWest), ((300.0, 2.0), D::North), ((2.0, 2.0), D::NorthWest)] {
            assert_eq!(drag(&mut b, at.into()), [ViewportCommand::BeginResize(d)], "at {at:?}");
        }
        // zoomed in, dragging looks around instead
        b.point(pos2(300.0, 300.0));
        b.click("+");
        assert_eq!(drag(&mut b, pos2(300.0, 300.0)), []);
        b.point(pos2(300.0, 300.0));
        let at = b.texts["Move"].center();
        assert_eq!(drag(&mut b, at), [ViewportCommand::StartDrag]);
        b.point(pos2(300.0, 300.0));
        b.click("Fit");
        b.size = vec2(700.0, 500.0);
        for _ in 0..60 { b.frame(vec![]); }
        let fits: Vec<_> = b.cmds.iter().filter(|c| matches!(c, ViewportCommand::InnerSize(_))).collect();
        assert_eq!(fits, [&ViewportCommand::InnerSize(vec2(700.0, 393.75))]);
    }

    #[test]
    fn says_when_nothing_is_shared() {
        let mut b = Bench::new(vec2(640.0, 360.0));
        b.pop.sh.st.lock().unwrap().remote_sharing = false;
        b.frame(vec![]); b.frame(vec![]);
        assert!(b.texts.keys().any(|t| t.contains("isn't sharing")));
        b.pop.sh.st.lock().unwrap().phase = Phase::Ended;
        b.frame(vec![]);
        assert!(b.texts.keys().any(|t| t.contains("has ended")));
    }
}
