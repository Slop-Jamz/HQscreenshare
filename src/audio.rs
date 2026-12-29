//! Audio capture for the host: one program's audio (Windows process loopback),
//! all system audio except our own, or an input device (mic / virtual cable).
//! Captured audio is pushed into a libwebrtc NativeAudioSource as 10 ms frames.
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wasapi::*;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub enum AudioChoice {
    None,
    /// Everything you hear, except this app.
    System,
    /// One program (and the processes it started).
    App { pid: u32, name: String },
    /// An input device such as a microphone or a virtual cable output.
    Device { id: String, name: String },
}

impl AudioChoice {
    pub fn label(&self) -> String {
        match self {
            AudioChoice::None => "No audio".into(),
            AudioChoice::System => "All system audio".into(),
            AudioChoice::App { name, pid } => format!("App: {name} ({pid})"),
            AudioChoice::Device { name, .. } => format!("Device: {name}"),
        }
    }
}

/// Programs that currently have an audio session on any playback device.
pub fn list_audio_apps() -> Vec<(u32, String)> {
    let _ = initialize_mta();
    let mut out: Vec<(u32, String)> = Vec::new();
    let me = std::process::id();
    let Ok(en) = DeviceEnumerator::new() else { return out };
    let Ok(coll) = en.get_device_collection(Direction::Render) else { return out };
    for dev in &coll {
        let Ok(dev) = dev else { continue };
        let Ok(mgr) = dev.get_iaudiosessionmanager() else { continue };
        let Ok(sessions) = mgr.get_audiosessionenumerator() else { continue };
        for s in &sessions {
            let Ok(s) = s else { continue };
            let Ok(pid) = s.get_process_id() else { continue };
            if pid == 0 || pid == me || out.iter().any(|(p, _)| *p == pid) { continue; }
            out.push((pid, process_name(pid)));
        }
    }
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    out
}

/// Audio input devices (microphones, virtual cables, Stereo Mix…).
pub fn list_input_devices() -> Vec<(String, String)> {
    let _ = initialize_mta();
    let mut out = Vec::new();
    let Ok(en) = DeviceEnumerator::new() else { return out };
    let Ok(coll) = en.get_device_collection(Direction::Capture) else { return out };
    for dev in &coll {
        let Ok(dev) = dev else { continue };
        if let (Ok(id), Ok(name)) = (dev.get_id(), dev.get_friendlyname()) { out.push((id, name)); }
    }
    out
}

fn process_name(pid: u32) -> String {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return format!("pid {pid}") };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok { return format!("pid {pid}"); }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().unwrap_or(&path).to_string()
    }
}

/// A running capture; dropping it stops the capture thread.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub error: Arc<std::sync::Mutex<Option<String>>>,
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}

impl AudioCapture {
    pub fn start(choice: AudioChoice, sink: NativeAudioSource, rt: tokio::runtime::Handle) -> Option<AudioCapture> {
        if choice == AudioChoice::None { return None; }
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(std::sync::Mutex::new(None));
        let (stop2, error2) = (stop.clone(), error.clone());
        let thread = std::thread::Builder::new().name("audio-capture".into()).spawn(move || {
            if let Err(e) = capture_loop(&choice, &sink, &rt, &stop2) {
                *error2.lock().unwrap() = Some(format!("Audio capture stopped: {e}"));
            }
        }).ok()?;
        Some(AudioCapture { stop, thread: Some(thread), error })
    }
}

fn capture_loop(choice: &AudioChoice, sink: &NativeAudioSource, rt: &tokio::runtime::Handle, stop: &AtomicBool)
    -> Result<(), Box<dyn std::error::Error>> {
    let _ = initialize_mta();
    let format = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS as usize, None);
    let mut client = match choice {
        AudioChoice::System => AudioClient::new_application_loopback_client(std::process::id(), false)?, // exclude our own tree
        AudioChoice::App { pid, .. } => AudioClient::new_application_loopback_client(*pid, true)?,
        AudioChoice::Device { id, .. } => DeviceEnumerator::new()?.get_device(id)?.get_iaudioclient()?,
        AudioChoice::None => return Ok(()),
    };
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
    client.initialize_client(&format, Direction::Capture, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;

    let block = format.get_blockalign() as usize;               // bytes per frame (all channels)
    let chunk_frames = (SAMPLE_RATE / 100) as usize;            // 10 ms
    let chunk_bytes = chunk_frames * block;
    let mut queue: VecDeque<u8> = VecDeque::with_capacity(chunk_bytes * 20);
    let mut pcm = vec![0i16; chunk_frames * CHANNELS as usize];

    while !stop.load(Ordering::Relaxed) {
        // Process loopback delivers nothing while the program is silent; that's fine.
        if event.wait_for_event(200).is_err() { continue; }
        loop {
            match capture.get_next_packet_size()? {
                Some(n) if n > 0 => { capture.read_from_device_to_deque(&mut queue)?; }
                _ => break,
            }
        }
        while queue.len() >= chunk_bytes {
            for s in pcm.iter_mut() {
                let b = [queue.pop_front().unwrap(), queue.pop_front().unwrap(), queue.pop_front().unwrap(), queue.pop_front().unwrap()];
                *s = (f32::from_le_bytes(b).clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            }
            let frame = AudioFrame { data: pcm.as_slice().into(), sample_rate: SAMPLE_RATE, num_channels: CHANNELS, samples_per_channel: chunk_frames as u32 };
            let _ = rt.block_on(sink.capture_frame(&frame));
        }
    }
    let _ = client.stop_stream();
    Ok(())
}
