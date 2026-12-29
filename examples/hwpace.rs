//! Paced 60 fps GPU encode: how long each frame takes and how many are skipped.
#[path = "../src/hwenc.rs"]
mod hwenc;
mod room { pub fn trace(m: &str) { eprintln!("{m}"); } }
use hwenc::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
fn main() {
    let secs: u32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(9);
    let (w, h) = (3440u32, 1440u32);
    let t0 = Instant::now();
    let lat = Arc::new(Mutex::new(Vec::<f64>::new()));
    let l2 = lat.clone();
    let enc = HwEncoder::new(GpuCodec::H264, w, h, 60, 15_000_000, Box::new(move |e| l2.lock().unwrap().push((t0.elapsed().as_micros() as i64 - e.timestamp_us) as f64 / 1e3))).unwrap();
    let mut f = vec![90u8; (w * h * 3 / 2) as usize];
    let mut line = String::new();
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    for s in 0..secs {
        let mut skip = 0;
        for i in 0..60 {
            f[(i * 5000) as usize] ^= 40;
            if !enc.encode(&f, t0.elapsed().as_micros() as i64, false) { skip += 1; }
            let next = start + Duration::from_micros((s * 60 + i + 1) as u64 * 16_667);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        let mut l = lat.lock().unwrap();
        line += &format!(" {:.0}ms/{skip}", l.iter().sum::<f64>() / l.len().max(1) as f64);
        l.clear();
    }
    println!("per second avg latency/skipped:{line}");
}
