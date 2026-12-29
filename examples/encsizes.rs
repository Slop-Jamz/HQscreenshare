//! Which picture sizes the GPU encoders accept, and whether quick reopening works.
#![allow(dead_code)]
#[path = "../src/hwenc.rs"]
mod hwenc;
mod room { pub fn trace(m: &str) { eprintln!("{m}"); } }
use hwenc::*;

fn open(c: GpuCodec, w: u32, h: u32) -> Result<HwEncoder, String> { HwEncoder::new(c, w, h, 60, 15_000_000, Box::new(|_| {})).map_err(|e| e.to_string()) }

fn main() {
    for c in [GpuCodec::H264, GpuCodec::Av1] {
        let min = |f: &dyn Fn(u32) -> (u32, u32)| (1..=160).map(|i| i * 2).find(|&v| { let (w, h) = f(v); open(c, w, h).is_ok_and(|e| e.name.contains("NVIDIA")) });
        println!("{c:?}: least width {:?}, least height {:?}", min(&|v| (v, 600)), min(&|v| (800, v)));
        for (w, h) in [(160, 28), (802, 492), (1086, 492), (1086, 632), (4096, 2160), (4098, 2160), (5120, 1440), (7680, 2160)] {
            println!("  {w}x{h}: {}", match open(c, w, h) { Ok(e) => format!("ok, {}", e.name), Err(e) => e });
        }
        let mut bad = 0;
        let mut held = None; // reopening replaces the old one, like a resize does
        for i in 0..40u32 {
            drop(held.take());
            match open(c, 800 + i * 6, 500 + i * 4) {
                Ok(e) => { e.encode(&vec![128u8; (e.width() * e.height() * 3 / 2) as usize], 0, true); held = Some(e); }
                Err(_) => bad += 1,
            }
        }
        println!("  40 quick reopenings: {bad} failed");
    }
}
