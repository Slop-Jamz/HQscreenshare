//! A window of constantly moving detail to stream while benchmarking.
//! Opens without taking keyboard focus and closes itself after 120 s.
use eframe::egui::{self, Color32, Rect, pos2, vec2};
struct P(std::time::Instant);
impl eframe::App for P {
    fn ui(&mut self, ui: &mut egui::Ui, _f: &mut eframe::Frame) {
        let t = self.0.elapsed().as_secs_f32();
        if t > 120.0 { std::process::exit(0); }
        let (r, p) = (ui.max_rect(), ui.painter().clone());
        for i in 0..3000u32 {
            let h = i.wrapping_mul(2654435761);
            let (a, b, c) = ((h & 1023) as f32 / 1023.0, (h >> 10 & 1023) as f32 / 1023.0, (h >> 20 & 255) as f32 / 255.0);
            let x = (a + t * (0.1 + c * 0.4)).fract() * r.width();
            let y = (b + t * (0.05 + a * 0.3)).fract() * r.height();
            p.rect_filled(Rect::from_min_size(r.min + vec2(x, y), vec2(10.0 + c * 50.0, 8.0 + a * 40.0)), 0.0, Color32::from_rgb(h as u8, (h >> 8) as u8, (h >> 16) as u8));
        }
        let _ = pos2(0.0, 0.0);
        ui.ctx().request_repaint();
    }
}
fn main() -> eframe::Result {
    let o = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_title("HQSS Test Pattern").with_inner_size([1920.0, 1080.0]).with_active(false), ..Default::default() };
    eframe::run_native("HQSS Test Pattern", o, Box::new(|_| Ok(Box::new(P(std::time::Instant::now())))))
}
