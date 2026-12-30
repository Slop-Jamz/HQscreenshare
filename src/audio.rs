//! Audio capture for the host: one program's audio (Windows process loopback),
//! all system audio except our own and programs the user left out, or an input
//! device (mic / virtual cable).
//! Captured audio is pushed into a libwebrtc NativeAudioSource as 10 ms frames.
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wasapi::*;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub enum AudioChoice {
    None,
    /// Everything you hear, except this app and the programs that are left out.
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

/// Programs to keep out of `AudioChoice::System`, by file name. Can change while capturing.
pub type LeaveOut = Arc<std::sync::Mutex<Vec<String>>>;

/// Running programs and who started them.
struct Processes(Vec<(u32, u32, String)>);

impl Processes {
    fn now() -> Processes {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::*;
        let mut out = Vec::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Processes(out) };
            let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                out.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n])));
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        Processes(out)
    }
    /// The program that started `pid`, if it still runs. Its number may belong to a newer program by now.
    fn parent(&self, pid: u32) -> Option<&(u32, u32, String)> {
        let up = self.0.iter().find(|p| p.0 == pid)?.1;
        let p = self.0.iter().find(|p| p.0 == up && up != pid && up != 0)?;
        match (started(up), started(pid)) { (Some(a), Some(b)) if a > b => None, _ => Some(p) }
    }
    /// Whether `top` is `pid` or started it, directly or not.
    fn within(&self, mut pid: u32, top: u32) -> bool {
        for _ in 0..32 {
            if pid == top { return true; }
            match self.parent(pid) { Some(p) => pid = p.0, None => return false }
        }
        false
    }
    /// The first process of each program with one of these names.
    fn roots(&self, names: &[String]) -> Vec<u32> {
        let named = |n: &str| names.iter().any(|x| x.eq_ignore_ascii_case(n));
        let me = std::process::id();
        let mut v: Vec<u32> = self.0.iter().filter(|p| p.0 != me && named(&p.2) && !self.parent(p.0).is_some_and(|u| named(&u.2))).map(|p| p.0).collect();
        v.sort();
        v
    }
}

/// When a process was started.
fn started(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut x) = (FILETIME::default(), FILETIME::default());
        let (mut k, mut u) = (FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then_some((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

/// How to record everything but the programs left out.
#[derive(Clone, PartialEq, Debug)]
enum Plan {
    /// Windows can leave out one program (with the ones it started) by itself.
    Without(u32),
    /// More than one: record the others one by one, and mix them.
    Only(Vec<u32>),
}

fn plan(leave_out: &[String]) -> Plan {
    // This app is silent while it streams, so its place can go to another program.
    let me = std::process::id();
    let procs = Processes::now();
    let out = procs.roots(leave_out);
    match out[..] {
        [] => return Plan::Without(me),
        [one] => return Plan::Without(one),
        _ => {}
    }
    let mut apps: Vec<u32> = list_audio_apps().into_iter().map(|a| a.0)
        // Explorer, for one, has started nearly everything, also what is left out.
        .filter(|p| !out.iter().any(|o| procs.within(*p, *o) || procs.within(*o, *p))).collect();
    let all = apps.clone();
    apps.retain(|p| !all.iter().any(|q| q != p && procs.within(*p, *q)));
    apps.sort();
    Plan::Only(apps)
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
    pub fn start(choice: AudioChoice, leave_out: LeaveOut, sink: NativeAudioSource, rt: tokio::runtime::Handle) -> Option<AudioCapture> {
        if choice == AudioChoice::None { return None; }
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(std::sync::Mutex::new(None));
        let (stop2, error2) = (stop.clone(), error.clone());
        let thread = std::thread::Builder::new().name("audio-capture".into()).spawn(move || {
            if let Err(e) = capture_loop(&choice, &leave_out, &sink, &rt, &stop2) {
                *error2.lock().unwrap() = Some(format!("Audio capture stopped: {e}"));
            }
        }).ok()?;
        Some(AudioCapture { stop, thread: Some(thread), error })
    }
}

const CHUNK_FRAMES: usize = SAMPLE_RATE as usize / 100; // 10 ms
const CHUNK: usize = CHUNK_FRAMES * CHANNELS as usize;

/// One thing being recorded.
struct Source { client: AudioClient, capture: AudioCaptureClient, event: Handle, bytes: VecDeque<u8>, queue: VecDeque<f32> }

impl Source {
    fn open(mut client: AudioClient) -> Result<Source, Box<dyn std::error::Error>> {
        let format = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS as usize, None);
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
        client.initialize_client(&format, Direction::Capture, mode, None)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Source { client, capture, event, bytes: VecDeque::new(), queue: VecDeque::new() })
    }
    fn read(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        while matches!(self.capture.get_next_packet_size()?, Some(n) if n > 0) { self.capture.read_from_device_to_deque(&mut self.bytes)?; }
        while self.bytes.len() >= 4 {
            let b = [0; 4].map(|_: u8| self.bytes.pop_front().unwrap());
            self.queue.push_back(f32::from_le_bytes(b));
        }
        Ok(())
    }
}
impl Drop for Source { fn drop(&mut self) { let _ = self.client.stop_stream(); } }

/// One program in the mix, recorded on a thread of its own: opening one can take a while, and must not
/// interrupt the others.
struct Part {
    pid: u32,
    queue: Arc<std::sync::Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
    flowing: bool,
    /// For the trace: times it ran dry, and samples thrown away.
    dry: u32,
    cut: usize,
}

impl Part {
    fn start(pid: u32) -> Part {
        let (queue, stop) = (Arc::new(std::sync::Mutex::new(VecDeque::new())), Arc::new(AtomicBool::new(false)));
        let (q, st) = (queue.clone(), stop.clone());
        std::thread::spawn(move || {
            let _ = initialize_mta();
            let Ok(mut src) = AudioClient::new_application_loopback_client(pid, true).map_err(Into::into).and_then(Source::open) else { return };
            while !st.load(Ordering::Relaxed) {
                if src.event.wait_for_event(200).is_err() { continue; }
                if src.read().is_err() { return; }
                q.lock().unwrap().extend(src.queue.drain(..));
            }
        });
        Part { pid, queue, stop, flowing: false, dry: 0, cut: 0 }
    }
    /// Adds the next 10 ms to `out`, or nothing while the program is silent.
    fn mix_into(&mut self, out: &mut [f32]) {
        let mut q = self.queue.lock().unwrap();
        // Starts with a little in reserve, and never falls far behind.
        if !self.flowing && q.len() < 3 * CHUNK { return; }
        let extra = q.len().saturating_sub(12 * CHUNK);
        let extra = extra - extra % CHANNELS as usize;
        q.drain(..extra);
        self.cut += extra;
        if self.flowing && q.len() < CHUNK { self.dry += 1; }
        self.flowing = q.len() >= CHUNK;
        for o in out.iter_mut() { *o += q.pop_front().unwrap_or(0.0); }
    }
}
impl Drop for Part {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        crate::room::trace(&format!("sound: {} ran dry {} times, {} samples cut", self.pid, self.dry, self.cut));
    }
}

/// Keeps looking at what runs, away from the recording so that isn't interrupted.
struct Watcher { plan: Arc<std::sync::Mutex<Plan>>, stop: Arc<AtomicBool> }

impl Watcher {
    fn start(leave_out: &LeaveOut) -> Watcher {
        let names = leave_out.lock().unwrap().clone();
        let w = Watcher { plan: Arc::new(std::sync::Mutex::new(plan(&names))), stop: Arc::new(AtomicBool::new(false)) };
        let (p, stop, leave_out) = (w.plan.clone(), w.stop.clone(), leave_out.clone());
        std::thread::spawn(move || {
            let mut names = names;
            let mut at = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                let now = leave_out.lock().unwrap().clone();
                if now == names && at.elapsed() < Duration::from_secs(2) { continue; }
                let new = plan(&now);
                *p.lock().unwrap() = new;
                (names, at) = (now, Instant::now());
            }
        });
        w
    }
    fn plan(&self) -> Plan { self.plan.lock().unwrap().clone() }
}
impl Drop for Watcher { fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); } }

fn capture_loop(choice: &AudioChoice, leave_out: &LeaveOut, sink: &NativeAudioSource, rt: &tokio::runtime::Handle, stop: &AtomicBool)
    -> Result<(), Box<dyn std::error::Error>> {
    let _ = initialize_mta();
    let send = |chunk: &[f32]| {
        let pcm: Vec<i16> = chunk.iter().map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).collect();
        let frame = AudioFrame { data: pcm.as_slice().into(), sample_rate: SAMPLE_RATE, num_channels: CHANNELS, samples_per_channel: CHUNK_FRAMES as u32 };
        let _ = rt.block_on(sink.capture_frame(&frame));
    };
    // Records one thing until `done`.
    let single = |mut src: Source, done: &dyn Fn() -> bool| -> Result<(), Box<dyn std::error::Error>> {
        let mut chunk = [0f32; CHUNK];
        while !stop.load(Ordering::Relaxed) && !done() {
            // Process loopback delivers nothing while the program is silent; that's fine.
            if src.event.wait_for_event(200).is_err() { continue; }
            src.read()?;
            while src.queue.len() >= CHUNK {
                for (c, s) in chunk.iter_mut().zip(src.queue.drain(..CHUNK)) { *c = s; }
                send(&chunk);
            }
        }
        Ok(())
    };
    match choice {
        AudioChoice::None => return Ok(()),
        AudioChoice::App { pid, .. } => return single(Source::open(AudioClient::new_application_loopback_client(*pid, true)?)?, &|| false),
        AudioChoice::Device { id, .. } => return single(Source::open(DeviceEnumerator::new()?.get_device(id)?.get_iaudioclient()?)?, &|| false),
        AudioChoice::System => {}
    }
    // Programs start and end meanwhile, and the list can change.
    let watcher = Watcher::start(leave_out);
    let mut parts: Vec<Part> = Vec::new();
    let mut due = Instant::now();
    let mut failed = 0;
    while !stop.load(Ordering::Relaxed) {
        let now = watcher.plan();
        crate::room::trace(&format!("sound: {now:?}"));
        match &now {
            Plan::Without(pid) => {
                parts.clear();
                match AudioClient::new_application_loopback_client(*pid, false).map_err(Into::into).and_then(Source::open) {
                    Ok(src) => { failed = 0; single(src, &|| watcher.plan() != now)?; }
                    // It may have just ended; the next look will tell.
                    Err(e) => {
                        failed += 1;
                        if failed > 10 { return Err(e); }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
            Plan::Only(pids) => {
                parts.retain(|m| pids.contains(&m.pid));
                for p in pids { if !parts.iter().any(|m| m.pid == *p) { parts.push(Part::start(*p)); } }
                while !stop.load(Ordering::Relaxed) && watcher.plan() == now {
                    if due.elapsed() > Duration::from_millis(200) { due = Instant::now(); } // just started, or the PC was asleep
                    while due <= Instant::now() {
                        let mut chunk = [0f32; CHUNK];
                        for m in &mut parts { m.mix_into(&mut chunk); }
                        send(&chunk);
                        due += Duration::from_millis(10);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_programs_by_name_with_what_they_started() {
        // A program that starts itself again, like Discord does.
        let mut c = std::process::Command::new("cmd").args(["/c", "cmd /c ping -n 4 127.0.0.1 >nul"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let p = Processes::now();
        let ping = p.0.iter().find(|x| x.2.eq_ignore_ascii_case("ping.exe") && p.within(x.0, c.id())).map(|x| x.0);
        let roots = p.roots(&["CMD.exe".into()]);
        let _ = c.kill();
        assert!(ping.is_some_and(|i| !p.within(c.id(), i)));
        let inner = p.parent(ping.unwrap()).unwrap().0;
        assert!(!roots.contains(&inner) || inner == c.id(), "only the first one counts");
        assert!(roots.iter().any(|r| p.within(c.id(), *r)));
        assert!(p.within(std::process::id(), std::process::id()) && !p.within(std::process::id(), c.id()));
        assert!(p.roots(&["no such program.exe".into()]).is_empty());
        assert_eq!(plan(&[]), Plan::Without(std::process::id()));
    }
}
