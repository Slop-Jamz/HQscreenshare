//! Viewer audio playback: received 48 kHz stereo PCM -> default output device
//! (WASAPI shared mode), with a volume control and a small bounded buffer so
//! latency can't build up.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use wasapi::*;

const RATE: usize = 48_000;
const CH: usize = 2;
const MAX_BUFFER: usize = RATE * CH / 4; // 250 ms

pub struct Player {
    buf: Arc<Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}

impl Player {
    /// `volume` holds f32 bits (0.0..=1.0), shared with the UI.
    pub fn start(volume: Arc<AtomicU32>) -> Player {
        let buf = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_BUFFER * 2)));
        let stop = Arc::new(AtomicBool::new(false));
        let (b2, s2) = (buf.clone(), stop.clone());
        let thread = std::thread::Builder::new().name("audio-playback".into()).spawn(move || {
            if let Err(e) = run(&b2, &s2, &volume) { log::warn!("playback stopped: {e}"); }
        }).ok();
        Player { buf, stop, thread }
    }

    /// Queue interleaved stereo i16 samples.
    pub fn push(&self, pcm: &[i16], channels: u32) {
        let mut b = self.buf.lock().unwrap();
        if channels == 1 {
            for &s in pcm { let f = s as f32 / 32768.0; b.push_back(f); b.push_back(f); }
        } else {
            b.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
        }
        let excess = b.len().saturating_sub(MAX_BUFFER);
        if excess > 0 { b.drain(..excess - excess % CH); }
    }
}

fn run(buf: &Mutex<VecDeque<f32>>, stop: &AtomicBool, volume: &AtomicU32) -> Result<(), Box<dyn std::error::Error>> {
    let _ = initialize_mta();
    let dev = DeviceEnumerator::new()?.get_default_device(Direction::Render)?;
    let mut client = dev.get_iaudioclient()?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CH, None);
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 300_000 };
    client.initialize_client(&format, Direction::Render, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let render = client.get_audiorenderclient()?;
    let mut bytes: VecDeque<u8> = VecDeque::new();
    client.start_stream()?;
    while !stop.load(Ordering::Relaxed) {
        let frames = client.get_available_space_in_frames()? as usize;
        if frames > 0 {
            let vol = f32::from_bits(volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
            let mut b = buf.lock().unwrap();
            bytes.clear();
            for _ in 0..frames * CH {
                let s = b.pop_front().unwrap_or(0.0) * vol;
                bytes.extend(s.to_le_bytes());
            }
            drop(b);
            render.write_to_device_from_deque(frames, &mut bytes, None)?;
        }
        if event.wait_for_event(500).is_err() { continue; }
    }
    let _ = client.stop_stream();
    Ok(())
}
