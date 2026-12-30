//! The stream picture as a viewer sees it, and the pop-out window that can stay on top of other programs.
use crate::room::{self, Phase, Shared};
use crate::view::View;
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

    /// The newest picture, or None while the host isn't sharing.
    pub fn picture(&mut self, ctx: &egui::Context, sh: &Shared, sharing: bool) -> Option<TextureHandle> {
        if !sharing { self.view = View::default(); return None; }
        let f = sh.frame.lock().unwrap();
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
pub fn no_picture(phase: Phase, host: &str) -> String {
    if phase == Phase::Ended { "This room has ended.".into() } else { format!("{host} isn't sharing their screen yet.") }
}

pub fn pop_id() -> ViewportId { ViewportId::from_hash_of("popout") }

/// How the pop-out window was last used, for the next time it is opened.
#[derive(Clone, Copy)]
pub struct PopSetup { pub pin: bool, pub size: Option<Vec2> }

/// The stream in a window of its own. It repaints by itself, so it stays smooth
/// while the main window is minimized (Windows hardly repaints that then).
pub struct PopOut {
    sh: Arc<Shared>,
    screen: Mutex<Screen>,
    setup: Mutex<PopSetup>,
    first_size: Vec2,
    fullscreen: AtomicBool,
    closed: AtomicBool,
}

impl PopOut {
    pub fn open(sh: Arc<Shared>, setup: PopSetup) -> Arc<PopOut> {
        let shape = { let f = sh.frame.lock().unwrap(); if f.width > 0 { f.height as f32 / f.width as f32 } else { 9.0 / 16.0 } };
        let first_size = setup.size.unwrap_or_else(|| vec2(640.0, (640.0 * shape).clamp(180.0, 700.0)));
        Arc::new(PopOut { sh, screen: Mutex::new(Screen::new("pop-out")), setup: Mutex::new(setup), first_size, fullscreen: false.into(), closed: false.into() })
    }

    pub fn setup(&self) -> PopSetup { *self.setup.lock().unwrap() }
    pub fn closed(&self) -> bool { self.closed.load(Relaxed) }

    /// To be called in every pass of the main window for as long as the pop-out is open.
    pub fn keep_open(self: &Arc<Self>, ctx: &egui::Context) {
        let host = self.sh.st.lock().unwrap().host_name.clone();
        let level = if self.setup().pin { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
        let b = egui::ViewportBuilder::default().with_title(format!("{host}'s screen"))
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

    fn ui(&self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let full = self.fullscreen.load(Relaxed);
        let (phase, sharing, host) = { let s = self.sh.st.lock().unwrap(); (s.phase, s.remote_sharing, s.host_name.clone()) };
        let (close, plain, inside, held, esc) = ui.input(|i| {
            let v = i.viewport();
            let plain = !full && v.maximized != Some(true) && v.minimized != Some(true);
            (v.close_requested(), plain, i.pointer.has_pointer(), i.pointer.any_down(), i.key_pressed(egui::Key::Escape))
        });
        if close { self.close(&ctx); return; }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::BLACK)).show(ui, |ui| {
            let rect = ui.max_rect();
            if plain { self.setup.lock().unwrap().size = Some(rect.size()); }
            let mut screen = self.screen.lock().unwrap();
            let pic = screen.picture(&ctx, &self.sh, sharing);
            match &pic {
                Some(tex) => if screen.show(ui, rect, tex).double_clicked() { self.set_fullscreen(&ctx, !full); },
                None => { ui.centered_and_justified(|ui| ui.label(RichText::new(no_picture(phase, &host)).size(16.0).color(Color32::GRAY))); }
            }
            // The buttons would cover much of a small window, so only while the mouse is here.
            if !inside && !held { return; }
            egui::Area::new(ui.scope_id().with("ctrls")).fixed_pos(rect.min + vec2(6.0, 6.0)).show(&ctx, |ui| {
                egui::Frame::new().fill(OVERLAY).corner_radius(6.0).inner_margin(6.0).show(ui, |ui| {
                    ui.set_max_width(rect.width() - 24.0);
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
                        volume_slider(ui, &self.sh);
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
            Bench { ctx: Context::default(), pop: PopOut::open(sh, PopSetup { pin: true, size: Some(size) }), size, time: 0.0, texts: HashMap::new(), cmds: Vec::new() }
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
            for t in ["Keep on top", "Put back", "Fullscreen", "Volume", "+", "Fit"] {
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
