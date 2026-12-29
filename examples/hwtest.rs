#[path = "../src/hwenc.rs"]
mod hwenc;
mod room { pub fn trace(m: &str) { eprintln!("{m}"); } }
use hwenc::*;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn main() {
    for codec in [GpuCodec::H264, GpuCodec::Av1] {
        let (w, h, fps) = (3440u32, 1440u32, 60u32);
        println!("{codec:?}: available = {:?}", available(codec));
        let out = Arc::new(Mutex::new((Vec::<u8>::new(), 0u32, 0u32, Vec::<i64>::new())));
        let o2 = out.clone();
        let enc = match HwEncoder::new(codec, w, h, fps, 15_000_000, Box::new(move |e| {
            let mut o = o2.lock().unwrap();
            o.0.extend_from_slice(e.data); o.1 += 1; if e.key { o.2 += 1; } o.3.push(e.timestamp_us);
        })) { Ok(e) => e, Err(e) => { println!("  open failed: {e}"); continue } };
        println!("  using {}", enc.name);
        let mut frame = vec![0u8; (w * h * 3 / 2) as usize];
        let t0 = Instant::now();
        let (mut fed, mut skipped) = (0, 0);
        for n in 0..240u32 {
            for y in 0..h { let row = &mut frame[(y * w) as usize..((y + 1) * w) as usize]; for (x, p) in row.iter_mut().enumerate() { *p = ((x as u32 + y + n * 8) & 255) as u8; } }
            let ts = (n as i64) * 1_000_000 / fps as i64;
            let mut ok = false;
            for _ in 0..50 { if enc.encode(&frame, ts, n == 120) { ok = true; break } std::thread::sleep(std::time::Duration::from_millis(1)); }
            if ok { fed += 1 } else { skipped += 1 }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let el = t0.elapsed();
        let o = out.lock().unwrap();
        println!("  fed {fed} skipped {skipped} -> {} frames out, {} keyframes, {:.1} MB, failed={}, {:.1} s wall", o.1, o.2, o.0.len() as f64 / 1e6, enc.failed(), el.as_secs_f64());
        let ext = if codec == GpuCodec::H264 { "h264" } else { "obu" };
        let path = std::env::temp_dir().join(format!("hwtest.{ext}"));
        std::fs::File::create(&path).unwrap().write_all(&o.0).unwrap();
        println!("  wrote {}", path.display());
        drop(o);
        let t = Instant::now(); drop(enc); println!("  closed in {:?}", t.elapsed());
    }
}
