//! Zoom and pan for the stream picture. Only changes what this person sees.
use eframe::egui::{CursorIcon, Pos2, Rect, Response, Sense, Ui, Vec2, pos2};

/// Most screen points one stream pixel may cover, and the least zoom always on offer.
const MAX_PIXEL: f32 = 6.0;
const MIN_LIMIT: f32 = 6.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct View {
    /// 1 = the whole picture fits the window.
    pub zoom: f32,
    /// The spot of the picture in the middle of the window, 0..1. Kept relative, so
    /// resizing the window or a new stream resolution stays on the same spot.
    center: Pos2,
}

impl Default for View { fn default() -> Self { View { zoom: 1.0, center: pos2(0.5, 0.5) } } }

fn fit(stage: Rect, img: Vec2) -> f32 { (stage.width() / img.x).min(stage.height() / img.y) }

impl View {
    pub fn zoomed(&self) -> bool { self.zoom > 1.0 }

    /// Mouse control over the stream: wheel (or Ctrl+wheel, touchpad pinch) zooms, dragging moves.
    pub fn interact(&mut self, ui: &Ui, stage: Rect, img: Vec2) -> Response {
        let resp = ui.interact(stage, ui.scope_id().with("stage"), Sense::click_and_drag());
        if resp.hovered() && let Some(at) = ui.input(|i| i.pointer.hover_pos()) {
            let f = ui.input(|i| (i.smooth_scroll_delta().y / 200.0).exp() * i.zoom_delta());
            if f != 1.0 { self.zoom_at(stage, img, at, f); }
        }
        if self.zoomed() {
            if resp.dragged() { self.pan(stage, img, resp.drag_delta()); }
            if resp.dragged() { ui.ctx().set_cursor_icon(CursorIcon::Grabbing); }
            else if resp.hovered() { ui.ctx().set_cursor_icon(CursorIcon::Grab); }
        }
        resp
    }

    /// Where to draw the whole picture; parts outside `stage` are to be clipped.
    pub fn rect(&self, stage: Rect, img: Vec2) -> Rect {
        let size = img * fit(stage, img) * self.zoom;
        // Centred while smaller than the window, otherwise without gaps at the edges.
        let place = |len: f32, want: f32, room: f32| if len <= room { (room - len) / 2.0 } else { (room / 2.0 - want * len).clamp(room - len, 0.0) };
        let at = Vec2::new(place(size.x, self.center.x, stage.width()), place(size.y, self.center.y, stage.height()));
        Rect::from_min_size(stage.min + at, size)
    }

    /// Zooms by `factor`, keeping what is under `at` in place.
    pub fn zoom_at(&mut self, stage: Rect, img: Vec2, at: Pos2, factor: f32) {
        let before = self.rect(stage, img);
        let spot = (at - before.min) / before.size();
        let max = (MAX_PIXEL / fit(stage, img)).max(MIN_LIMIT);
        self.zoom = (self.zoom * factor).clamp(1.0, max);
        if self.zoom < 1.01 { *self = View::default(); return; }
        let size = img * fit(stage, img) * self.zoom;
        let mid = spot + (stage.center() - at) / size;
        self.center = mid.to_pos2();
        self.settle(stage, img);
    }

    pub fn pan(&mut self, stage: Rect, img: Vec2, by: Vec2) {
        self.center -= by / (img * fit(stage, img) * self.zoom);
        self.settle(stage, img);
    }

    /// Takes on the position actually shown, so dragging past an edge doesn't build up.
    fn settle(&mut self, stage: Rect, img: Vec2) {
        let r = self.rect(stage, img);
        self.center = ((stage.center() - r.min) / r.size()).to_pos2();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::vec2;

    const IMG: Vec2 = vec2(3440.0, 1440.0);
    fn stage() -> Rect { Rect::from_min_size(pos2(10.0, 50.0), vec2(1280.0, 800.0)) }
    fn near(a: Pos2, b: Pos2) -> bool { (a - b).length() < 0.05 }
    fn spot(v: &View, at: Pos2) -> Pos2 { let r = v.rect(stage(), IMG); ((at - r.min) / r.size()).to_pos2() }

    #[test]
    fn unzoomed_shows_everything_centred() {
        let r = View::default().rect(stage(), IMG);
        assert!(near(r.center(), stage().center()) && (r.width() - 1280.0).abs() < 0.01 && r.height() < 800.0);
    }

    #[test]
    fn point_under_the_mouse_stays_put() {
        let (mut v, at) = (View::default(), pos2(700.0, 460.0));
        v.zoom_at(stage(), IMG, at, 3.0); // now taller than the window
        let s = spot(&v, at);
        for f in [1.2, 1.2, 1.5, 0.9] { v.zoom_at(stage(), IMG, at, f); assert!((spot(&v, at) - s).length() < 1e-4); }
    }

    #[test]
    fn never_leaves_gaps_and_stops_at_the_edge() {
        let mut v = View::default();
        v.zoom_at(stage(), IMG, stage().center(), 4.0);
        for by in [vec2(9999.0, 9999.0), vec2(-9999.0, -9999.0)] {
            v.pan(stage(), IMG, by);
            assert!(v.rect(stage(), IMG).expand(0.1).contains_rect(stage()));
        }
        // dragging back moves at once, however far past the edge it was dragged
        let r = v.rect(stage(), IMG);
        v.pan(stage(), IMG, vec2(10.0, 0.0));
        assert!((v.rect(stage(), IMG).min.x - r.min.x - 10.0).abs() < 0.05);
    }

    #[test]
    fn mouse_wheel_and_drag() {
        use eframe::egui::{CentralPanel, Context, Event, Modifiers, MouseWheelUnit, PointerButton, RawInput, TouchPhase};
        let (ctx, mut v, mut time) = (Context::default(), View::default(), 0.0);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let mut frame = |v: &mut View, events: Vec<Event>| {
            time += 1.0 / 60.0;
            let _ = ctx.run_ui(RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() }, |ui| {
                CentralPanel::default().show(ui, |ui| { v.interact(ui, screen, IMG); });
            });
        };
        let at = pos2(300.0, 500.0);
        frame(&mut v, vec![Event::PointerMoved(at)]);
        frame(&mut v, vec![]);
        let wheel = |y: f32| Event::MouseWheel { unit: MouseWheelUnit::Line, delta: vec2(0.0, y), phase: TouchPhase::Move, source: eframe::egui::MouseWheelSource::Wheel, modifiers: Modifiers::NONE };
        for _ in 0..8 { frame(&mut v, vec![wheel(1.0)]); for _ in 0..20 { frame(&mut v, vec![]); } }
        println!("8 wheel notches: {:.2}x", v.zoom);
        assert!(v.zoom > 2.0 && v.zoom < 6.0);

        let before = v.rect(screen, IMG);
        frame(&mut v, vec![Event::PointerButton { pos: at, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
        for i in 1..=10 { frame(&mut v, vec![Event::PointerMoved(at - vec2(8.0 * i as f32, 0.0))]); }
        frame(&mut v, vec![Event::PointerButton { pos: at - vec2(80.0, 0.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
        let moved = v.rect(screen, IMG).min - before.min;
        println!("dragged by {moved:?}");
        assert!((moved.x + 80.0).abs() < 1.0 && moved.y.abs() < 0.1);

        for _ in 0..12 { frame(&mut v, vec![wheel(-1.0)]); for _ in 0..20 { frame(&mut v, vec![]); } }
        assert_eq!(v, View::default());
    }

    #[test]
    fn limits_and_reset() {
        let mut v = View::default();
        v.zoom_at(stage(), IMG, stage().center(), 1e6);
        assert!((v.rect(stage(), IMG).width() / IMG.x - MAX_PIXEL).abs() < 0.01);
        v.zoom_at(stage(), IMG, pos2(20.0, 60.0), 1e-6);
        assert_eq!(v, View::default());
    }
}
