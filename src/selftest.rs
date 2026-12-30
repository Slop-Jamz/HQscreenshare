//! `hq-screenshare.exe --selftest`: runs a host and a viewer in this process,
//! connected through the real room server, and checks join, chat, streaming
//! and file transfer end to end. Writes a report to selftest.txt next to the exe.
use crate::audio::AudioChoice;
use crate::people::Memory;
use crate::protocol::LineKind;
use crate::room::{self, Cmd, Mode, Phase, Shared};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(secs: u64, mut ok: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if ok() { return true; }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

type Check<'a> = &'a mut dyn FnMut(&mut String, &str, bool, String);

/// Kills a helper process when dropped.
struct Child(std::process::Child);
impl Drop for Child { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }
fn helper(args: &[&str]) -> std::io::Result<Child> {
    std::process::Command::new(std::env::current_exe()?).args(args).spawn().map(Child)
}

/// `--testtone HZ`: plays a very quiet sine for up to 30 s.
pub fn tone(hz: f64) {
    let p = crate::playback::Player::start(std::sync::Arc::new(1.0f32.to_bits().into()));
    let (t0, mut n) = (Instant::now(), 0u64);
    while t0.elapsed() < Duration::from_secs(30) {
        // stay ~100 ms ahead of real time
        while (n as f64) < (t0.elapsed().as_secs_f64() + 0.1) * 48_000.0 {
            let pcm: Vec<i16> = (0..480).flat_map(|i| {
                let s = ((n + i) as f64 * hz * std::f64::consts::TAU / 48_000.0).sin() * 0.02 * 32767.0;
                [s as i16; 2]
            }).collect();
            p.push(&pcm, 2);
            n += 480;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Amplitude (0..1) of `hz` in the left channel of 48 kHz stereo PCM. Averaged over tenths of a second,
/// so one tiny skip on the way doesn't make a long tone cancel itself out.
fn level(pcm: &[i16], hz: f64) -> f64 {
    let parts: Vec<f64> = pcm.chunks_exact(9600).map(|c| {
        let (mut re, mut im) = (0.0, 0.0);
        for i in 0..4800 {
            let a = i as f64 * hz * std::f64::consts::TAU / 48_000.0;
            let s = c[i * 2] as f64 / 32768.0;
            re += s * a.cos(); im += s * a.sin();
        }
        2.0 * (re * re + im * im).sqrt() / 4800.0
    }).collect();
    parts.iter().sum::<f64>() / parts.len().max(1) as f64
}

/// Two programs play different tones; sharing one must not leak the other.
fn audio_checks(out: &mut String, check: Check, htx: &tokio::sync::mpsc::UnboundedSender<Cmd>, v: &Shared) {
    let (Ok(a), Ok(_b)) = (helper(&["--testtone", "440"]), helper(&["--testtone", "1000"])) else {
        check(out, "test tones start", false, String::new());
        return;
    };
    v.volume.store(0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
    let pid = a.0.id();
    let listed = wait(5, || crate::audio::list_audio_apps().iter().any(|x| x.0 == pid));
    check(out, "program playing sound is listed", listed, String::new());
    let record = || {
        std::thread::sleep(Duration::from_millis(1500));
        *v.audio_tap.lock().unwrap() = Some(Vec::new());
        std::thread::sleep(Duration::from_secs(2));
        let pcm = v.audio_tap.lock().unwrap().take().unwrap_or_default();
        (level(&pcm, 440.0), level(&pcm, 1000.0), pcm.len() / 96)
    };
    htx.send(Cmd::SetAudio(AudioChoice::App { pid, name: "tone".into() })).unwrap();
    let (x, y, ms) = record();
    check(out, "one program's audio reaches viewer, the other's doesn't", x > 0.01 && y < 0.001,
        format!("shared {x:.4}, other {y:.5} (played at 0.02), {ms} ms received"));
    htx.send(Cmd::SetAudio(AudioChoice::None)).unwrap();
    let (x, _, _) = record();
    check(out, "no audio when set to none", x < 0.001, format!("{x:.5}"));
}

/// `--testwindow`: a still, single-colour window that doesn't take focus.
pub fn test_window() -> eframe::Result {
    struct W;
    impl eframe::App for W {
        fn ui(&mut self, ui: &mut eframe::egui::Ui, _: &mut eframe::Frame) {
            ui.painter().rect_filled(ui.max_rect().expand(50.0), 0.0, eframe::egui::Color32::from_rgb(230, 120, 20));
        }
    }
    let title = format!("HQSS Test Window {}", std::process::id());
    let o = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default().with_title(&title).with_inner_size([800.0, 600.0]).with_active(false),
        ..Default::default()
    };
    std::thread::spawn(|| { std::thread::sleep(Duration::from_secs(60)); std::process::exit(0) });
    eframe::run_native(&title, o, Box::new(|_| Ok(Box::new(W))))
}

/// Shares one window and resizes, minimizes, restores and closes it.
fn window_checks(out: &mut String, check: Check, htx: &tokio::sync::mpsc::UnboundedSender<Cmd>, h: &Shared, v: &Shared, rounds: i32) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let Ok(win) = helper(&["--testwindow"]) else { check(out, "test window opens", false, String::new()); return };
    let title = format!("HQSS Test Window {}", win.0.id());
    let mut src = None;
    wait(10, || { src = crate::video::list_sources().into_iter().find(|s| s.window && s.title == title); src.is_some() });
    let Some(src) = src else { check(out, "test window is listed", false, String::new()); return };
    let hwnd = HWND(src.id as usize as _);
    std::thread::sleep(Duration::from_millis(500)); // first paint
    // Size and centre colour of what the viewer sees.
    let seen = || {
        let f = v.frame.lock().unwrap();
        let i = (f.height / 2 * f.width + f.width / 2) * 4;
        (f.width, f.height, f.rgba.get(i..i + 3).map(|p| [p[0], p[1], p[2]]).unwrap_or_default(), f.seq)
    };
    let orange = |c: [u8; 3]| c[0].abs_diff(230) < 25 && c[1].abs_diff(120) < 25 && c[2].abs_diff(20) < 35;
    htx.send(Cmd::StartShare { video: src, audio: AudioChoice::None }).unwrap();
    let ok = wait(10, || v.st.lock().unwrap().remote_sharing && orange(seen().2));
    let before = seen();
    check(out, "still window reaches viewer", ok, format!("{before:?}"));

    if wait(3, || h.st.lock().unwrap().hdr_active) {
        use crate::room::Quality;
        htx.send(Cmd::Quality(Quality { hdr_brightness: 50, ..Default::default() })).unwrap();
        let ok = wait(5, || { let c = seen().2; c[0].abs_diff(169) < 20 && c[1].abs_diff(86) < 20 });
        check(out, "HDR brightness changes a still window", ok, format!("{:?}", seen().2));
        htx.send(Cmd::Quality(Quality { hdr_to_sdr: false, ..Default::default() })).unwrap();
        let ok = wait(5, || !h.st.lock().unwrap().hdr_active);
        std::thread::sleep(Duration::from_secs(1));
        let _ = writeln!(out, "  colour with HDR conversion off: {:?}", seen().2);
        htx.send(Cmd::Quality(Quality::default())).unwrap();
        let ok = ok && wait(5, || h.st.lock().unwrap().hdr_active && orange(seen().2));
        check(out, "HDR conversion off and on again", ok, format!("{:?}", seen().2));
    } else { let _ = writeln!(out, "  display not in HDR mode: HDR checks skipped"); }

    unsafe { let _ = SetWindowPos(hwnd, None, 0, 0, 1100, 500, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE); }
    let ok = wait(10, || { let s = seen(); s.0 > 1050 && s.0 <= 1100 && s.1 > 450 && s.1 <= 500 && orange(s.2) });
    check(out, "resizing the window", ok, format!("{:?}", seen()));

    // Again and again, back to back with minimizing: this once stopped the share.
    let mut stuck = Vec::new();
    for n in 0..rounds {
        let i = n % 8;
        let (w, hh) = if i % 2 == 0 { (600 + i * 20, 400 + i * 10) } else { (1000 + i * 20, 600 + i * 10) };
        unsafe {
            let _ = SetWindowPos(hwnd, None, 0, 0, w, hh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            // The long test minimizes every time, at varying moments after the resize.
            if n >= 8 { std::thread::sleep(Duration::from_millis(n as u64 * 7 % 60)); }
            if i % 4 == 3 || n >= 8 { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); std::thread::sleep(Duration::from_millis(300)); let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
        }
        let (w, hh) = (w as usize, hh as usize);
        if !wait(4, || { let s = seen(); s.0 <= w && s.0 > w - 50 && s.1 <= hh && s.1 > hh - 50 && orange(s.2) }) {
            // Whether the picture is missing at the viewer or already at the host.
            let host = h.preview.lock().unwrap();
            stuck.push((n, w, hh, seen(), (host.src_width, host.src_height)));
        }
    }
    let live = h.st.lock().unwrap().sharing;
    check(out, "resizing and minimizing repeatedly", live && stuck.is_empty(), format!("{stuck:?}"));
    unsafe { let _ = SetWindowPos(hwnd, None, 0, 0, 1100, 500, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE); }
    wait(4, || seen().0 > 1050);

    unsafe { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); }
    std::thread::sleep(Duration::from_secs(1));
    let a = seen();
    std::thread::sleep(Duration::from_secs(1));
    let b = seen();
    let live = h.st.lock().unwrap().sharing;
    check(out, "minimized window keeps the last picture", live && b.3 > a.3 && orange(b.2), format!("{b:?}"));
    unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
    std::thread::sleep(Duration::from_secs(1));
    check(out, "restored window", orange(seen().2) && seen().0 > 1050, format!("{:?}", seen()));

    unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
    let ok = wait(10, || !h.st.lock().unwrap().sharing && !v.st.lock().unwrap().remote_sharing);
    check(out, "closing the window stops sharing", ok, format!("{:?}", h.st.lock().unwrap().banner));
}

/// `--testviewer CODE`: joins and decodes until killed (60 s at most).
pub fn headless_viewer(code: &str) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (v, vm) = (Shared::new(|_| {}), Memory::new(None));
    v.volume.store(0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
    let _tx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Bench".into(), code: code.into(), codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    std::thread::sleep(Duration::from_secs(60));
}

fn cpu_seconds() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut t = [FILETIME::default(); 4];
    let [c, e, k, u] = &mut t;
    unsafe { let _ = GetProcessTimes(GetCurrentProcess(), c, e, k, u); }
    let s = |f: &FILETIME| (((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64) as f64 / 1e7;
    s(k) + s(u)
}

/// `--cpubench`: host CPU use while streaming to one viewer in another process.
/// HQSS_CODEC picks the codec, HQSS_WINDOW a window by title (default: screen).
pub fn cpu_bench() -> String {
    let codec = std::env::var("HQSS_CODEC").unwrap_or_else(|_| "video/VP9".into());
    let want = std::env::var("HQSS_WINDOW").ok();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (h, hm) = (Shared::new(|_| {}), Memory::new(None));
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Bench Host".into(), codec: codec.clone(), turn: None, me: hm.clone(), again: false });
    if !wait(20, || !h.st.lock().unwrap().code.is_empty()) { return "no room\n".into(); }
    let code = h.st.lock().unwrap().code.clone();
    let Some(src) = crate::video::list_sources().into_iter().find(|s| match &want { Some(w) => s.window && s.title.contains(w.as_str()), None => !s.window }) else { return "source not found\n".into() };
    let Ok(_viewer) = helper(&["--testviewer", &code]) else { return "viewer failed\n".into() };
    if !wait(30, || { admit_all(&h, &htx); h.st.lock().unwrap().roster.len() == 2 }) { return "viewer didn't join\n".into(); }
    htx.send(Cmd::StartShare { video: src, audio: AudioChoice::None }).unwrap();
    std::thread::sleep(Duration::from_secs(5));
    let (c0, t0) = (cpu_seconds(), Instant::now());
    std::thread::sleep(Duration::from_secs(5));
    let cores = (cpu_seconds() - c0) / t0.elapsed().as_secs_f64();
    let r = format!("{codec}: host uses {:.2} CPU cores | {}\n", cores, h.st.lock().unwrap().stats.replace('\n', " | "));
    let _ = htx.send(Cmd::Leave);
    std::thread::sleep(Duration::from_millis(500));
    r
}

type Tx = tokio::sync::mpsc::UnboundedSender<Cmd>;

/// This process's upload folders.
fn upload_dirs() -> Vec<std::path::PathBuf> {
    let mine = format!("hq-screenshare-{}-", std::process::id());
    std::fs::read_dir(std::env::temp_dir()).unwrap().flatten().filter(|d| d.file_name().to_string_lossy().starts_with(&mine)).map(|d| d.path()).collect()
}
/// Files in there, apart from the lock.
fn stored() -> usize { upload_dirs().iter().filter_map(|d| std::fs::read_dir(d).ok()).map(|d| d.count() - 1).sum() }
fn parts(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).unwrap().flatten().filter(|d| d.file_name().to_string_lossy().ends_with(".part")).count()
}

fn file_checks(out: &mut String, check: Check, rt: &tokio::runtime::Handle, vm: &Arc<Memory>, htx: &Tx, vtx: &Tx, h: &Shared, v: &Shared) -> std::path::PathBuf {
    const BIG: usize = 200 << 20;
    let dir = std::env::temp_dir().join(format!("hqss-selftest-{}", std::process::id()));
    let (up, own, all) = (dir.join("viewer"), dir.join("host"), dir.join("all"));
    for d in [&up, &own, &all] { let _ = std::fs::create_dir_all(d); }
    let bytes = |n: usize, k: usize| -> Vec<u8> { (0..n).map(|i| (i * 7 % 251 + k) as u8).collect() };
    let small = bytes((6 << 20) + 123, 0);
    let big = bytes(BIG, 1);
    let same = |p: &std::path::Path, d: &[u8]| std::fs::read(p).map(|x| x == d).unwrap_or(false);
    let find = |s: &Shared, n: &str| s.st.lock().unwrap().files.iter().find(|f| f.name == n).cloned();
    // a running transfer that has moved some data
    let moving = |s: &Shared, label: &str| s.st.lock().unwrap().transfers.iter().find(|t| t.finished.is_none() && t.done > 0 && t.label.starts_with(label)).map(|t| t.id);
    let uploads = || { let s = h.st.lock().unwrap(); (s.uploads_count, s.uploads_bytes) };

    let ok = wait(20, || v.st.lock().unwrap().files_ready);
    check(out, "viewer file channel ready", ok, String::new());
    std::fs::write(up.join("upload test.bin"), &small).unwrap();
    std::fs::write(up.join("empty.txt"), b"").unwrap();
    let t0 = Instant::now();
    vtx.send(Cmd::ShareFiles(vec![up.join("upload test.bin"), up.join("empty.txt")])).unwrap();
    let ok = wait(60, || find(v, "upload test.bin").is_some() && find(v, "empty.txt").is_some());
    check(out, "viewer uploads appear in the file list", ok, format!("{:.1}s", t0.elapsed().as_secs_f64()));
    let ok = wait(5, || uploads() == (2, small.len() as u64)) && stored() == 2;
    check(out, "host sees the space uploads take", ok, format!("{:?}", uploads()));
    let Some(f) = find(v, "upload test.bin") else { return dir };
    let dest = dir.join("downloaded.bin");
    let t0 = Instant::now();
    vtx.send(Cmd::Download { id: f.id.clone(), dest: dest.clone() }).unwrap();
    let ok = wait(60, || same(&dest, &small));
    check(out, "download matches the uploaded bytes", ok, format!("{} in {:.1}s", f.size, t0.elapsed().as_secs_f64()));
    let hdest = dir.join("host-saved.bin");
    htx.send(Cmd::Download { id: f.id.clone(), dest: hdest.clone() }).unwrap();
    let ok = wait(10, || same(&hdest, &small)) && wait(5, || h.st.lock().unwrap().saved.contains_key(&f.id));
    check(out, "host can save the file too", ok, String::new());

    // large files, and names that are already there
    std::fs::write(own.join("big.bin"), &big).unwrap();
    std::fs::write(all.join("big.bin"), b"was here before").unwrap();
    htx.send(Cmd::ShareFiles(vec![own.join("big.bin")])).unwrap();
    wait(10, || find(v, "big.bin").is_some());
    let ids: Vec<String> = v.st.lock().unwrap().files.iter().map(|f| f.id.clone()).collect();
    let t0 = Instant::now();
    vtx.send(Cmd::DownloadAll { ids: ids.clone(), dir: all.clone() }).unwrap();
    let ok = ids.len() == 3 && wait(60, || all.join("big (2).bin").exists());
    let secs = t0.elapsed().as_secs_f64();
    let ok = ok && same(&all.join("big (2).bin"), &big) && same(&all.join("upload test.bin"), &small) && same(&all.join("empty.txt"), b"") && same(&all.join("big.bin"), b"was here before");
    check(out, "download all saves everything and replaces nothing", ok, format!("{:.0} MB/s", BIG as f64 / 1e6 / secs));
    let ok = wait(5, || !h.st.lock().unwrap().busy() && !v.st.lock().unwrap().busy());
    check(out, "nothing counts as transferring afterwards", ok, String::new());

    // cancelling
    let id = find(v, "big.bin").map(|f| f.id).unwrap_or_default();
    let gone = dir.join("cancelled.bin");
    vtx.send(Cmd::Download { id: id.clone(), dest: gone.clone() }).unwrap();
    let mut x = None;
    wait(20, || { x = moving(v, "Downloading"); x.is_some() });
    let (part, asks) = (parts(&dir) == 1 && !gone.exists(), v.st.lock().unwrap().busy() && h.st.lock().unwrap().busy());
    vtx.send(Cmd::Cancel(x.unwrap_or(0))).unwrap();
    let ok = x.is_some() && wait(5, || parts(&dir) == 0 && h.st.lock().unwrap().sending == 0) && !gone.exists();
    check(out, "cancelled download leaves nothing behind", ok && part && asks, format!("temporary name: {part}, asks before closing: {asks}"));
    let again = dir.join("again.bin");
    vtx.send(Cmd::Download { id: id.clone(), dest: again.clone() }).unwrap();
    let ok = wait(60, || again.exists()) && same(&again, &big);
    check(out, "the same file downloads fine after that", ok, String::new());

    std::fs::write(up.join("big up.bin"), &big).unwrap();
    for (who, tx, s, label) in [("viewer", vtx, v, "Uploading"), ("host", htx, h, "Receiving")] {
        vtx.send(Cmd::ShareFiles(vec![up.join("big up.bin")])).unwrap();
        let mut x = None;
        wait(20, || { x = moving(s, label); x.is_some() });
        let grew = wait(3, || uploads().0 == 3 && uploads().1 > small.len() as u64);
        tx.send(Cmd::Cancel(x.unwrap_or(0))).unwrap();
        let ok = x.is_some() && grew && wait(10, || uploads() == (2, small.len() as u64) && stored() == 2 && !v.st.lock().unwrap().busy());
        check(out, &format!("upload cancelled by the {who} is deleted"), ok && find(v, "big up.bin").is_none(), format!("counted while arriving: {grew}"));
    }

    // removing: uploaded copies are deleted, the host's own files never
    vtx.send(Cmd::Download { id: id.clone(), dest: gone.clone() }).unwrap();
    wait(20, || moving(v, "Downloading").is_some());
    htx.send(Cmd::Remove(vec![id, f.id])).unwrap();
    let ok = wait(10, || v.st.lock().unwrap().files.len() == 1 && uploads() == (1, 0) && stored() == 1 && parts(&dir) == 0) && !gone.exists();
    check(out, "host removes files, also while they download", ok, format!("{:?}", uploads()));
    check(out, "the host's own file is untouched", same(&own.join("big.bin"), &big) && same(&up.join("upload test.bin"), &small), String::new());

    // someone who joins later gets the current list
    let late = Shared::new(|_| {});
    let code = h.st.lock().unwrap().code.clone();
    let ltx = room::start(rt, late.clone(), Mode::Join { name: "Late".into(), code, codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    wait(30, || late.st.lock().unwrap().phase == Phase::InRoom);
    let ok = wait(5, || late.st.lock().unwrap().files.iter().map(|f| f.name.as_str()).eq(["empty.txt"]));
    check(out, "late joiner sees the files that are left", ok, String::new());
    ltx.send(Cmd::Leave).unwrap();
    wait(10, || h.st.lock().unwrap().roster.len() == 2);

    // leave one download running for the end of the room
    htx.send(Cmd::ShareFiles(vec![own.join("big.bin")])).unwrap();
    dir
}

/// After both sides left: no temporary files anywhere.
fn leftover_checks(out: &mut String, check: Check, dir: &std::path::Path, h: &Shared, v: &Shared) {
    use std::sync::atomic::Ordering;
    let ok = wait(5, || h.closed.load(Ordering::Acquire) && v.closed.load(Ordering::Acquire));
    let (left, half) = (upload_dirs().len(), parts(dir));
    check(out, "leaving deletes uploads and unfinished downloads", ok && left == 0 && half == 0, format!("closed: {ok}, upload folders: {left}, partial files: {half}"));
    let _ = std::fs::remove_dir_all(dir);
}

/// A host who has already let this viewer in.
fn friends() -> (Arc<Memory>, Arc<Memory>) {
    let (h, v) = (Memory::new(None), Memory::new(None));
    h.befriend(&v.key(), "Tester Viewer");
    (h, v)
}
fn admit_all(h: &Shared, htx: &Tx) {
    for r in &h.st.lock().unwrap().requests { let _ = htx.send(Cmd::Admit(r.peer.clone())); }
}

/// `--testcrash DIR`: holds a finished and an unfinished upload until it is killed.
pub fn crash_dummy(dir: &str) {
    let dir = std::path::Path::new(dir);
    let mut a = crate::files::Part::create_temp(&dir.join("done.bin"), 4).unwrap();
    a.write(b"abcd").unwrap();
    let mut b = crate::files::Part::create_temp(&dir.join("half.bin"), 9).unwrap();
    b.write(b"abcd").unwrap();
    let _keep = (a.finish_temp().unwrap(), b);
    std::thread::sleep(Duration::from_secs(30));
}

/// Approval, remembered friends, kicking, reconnecting and opening a room again.
fn people_checks(out: &mut String, check: Check) {
    let rt = || tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let (vrt, hrt) = (rt(), rt());
    let (hm, vm, sm) = (Memory::new(None), Memory::new(None), Memory::new(None));
    let host = |rt: &tokio::runtime::Runtime, me: &Arc<Memory>, again: bool| {
        let s = Shared::new(|_| {});
        let tx = room::start(rt.handle(), s.clone(), Mode::Host { name: "Hanna".into(), codec: "video/VP9".into(), turn: None, me: me.clone(), again });
        wait(20, || !s.st.lock().unwrap().code.is_empty());
        (s, tx)
    };
    let join = |name: &str, code: &str, me: &Arc<Memory>| {
        let s = Shared::new(|_| {});
        let tx = room::start(vrt.handle(), s.clone(), Mode::Join { name: name.into(), code: code.into(), codec: "gpu/H264".into(), turn: None, me: me.clone() });
        (s, tx)
    };
    let asking = |h: &Shared| h.st.lock().unwrap().requests.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
    let phase = |s: &Shared| s.st.lock().unwrap().phase;
    let banner = |s: &Shared| s.st.lock().unwrap().banner.clone().unwrap_or_default();
    let said = |s: &Shared, t: &str| s.st.lock().unwrap().lines.iter().any(|l| l.text == t);
    let (h, htx) = host(&hrt, &hm, false);
    let code = h.st.lock().unwrap().code.clone();

    let (s, _stx) = join("Stranger", &code, &sm);
    let ok = wait(15, || asking(&h) == ["Stranger"] && s.st.lock().unwrap().waiting);
    std::thread::sleep(Duration::from_secs(4));
    let ok = ok && phase(&s) == Phase::Connecting && h.st.lock().unwrap().roster.len() == 1 && asking(&h).len() == 1;
    check(out, "a stranger waits until the host decides", ok, s.st.lock().unwrap().status.clone());
    let peer = h.st.lock().unwrap().requests.first().map(|r| r.peer.clone()).unwrap_or_default();
    htx.send(Cmd::Refuse(peer)).unwrap();
    let ok = wait(10, || phase(&s) == Phase::Ended) && asking(&h).is_empty();
    check(out, "someone turned away is told", ok && banner(&s).contains("didn't let you in"), banner(&s));
    let (s, _stx) = join("Stranger", &code, &sm);
    let ok = wait(15, || phase(&s) == Phase::Ended) && banner(&s).contains("didn't let you in") && asking(&h).is_empty();
    check(out, "asking again right away doesn't bother the host", ok, String::new());

    let (v, vtx) = join("Vera", &code, &vm);
    wait(15, || asking(&h) == ["Vera"]);
    admit_all(&h, &htx);
    let ok = wait(20, || phase(&v) == Phase::InRoom && h.st.lock().unwrap().roster.len() == 2);
    check(out, "someone let in gets into the room", ok && asking(&h).is_empty(), String::new());
    check(out, "both remember each other", hm.is_friend(&vm.key()) && wait(5, || vm.host_of(&code) == Some(hm.key())), String::new());
    vtx.send(Cmd::Leave).unwrap();
    wait(10, || h.st.lock().unwrap().roster.len() == 1);
    let (v, vtx) = join("Vera", &code, &vm);
    let mut asked = false;
    let ok = wait(20, || { asked |= !asking(&h).is_empty(); phase(&v) == Phase::InRoom });
    check(out, "a remembered friend gets in without asking", ok && !asked, String::new());

    htx.send(Cmd::Kick(h.st.lock().unwrap().people.first().map(|p| p.peer.clone()).unwrap_or_default())).unwrap();
    let ok = wait(10, || phase(&v) == Phase::Ended || v.st.lock().unwrap().status == "Room ended") && h.st.lock().unwrap().roster.len() == 1;
    std::thread::sleep(Duration::from_secs(4));
    let ok = ok && !hm.is_friend(&vm.key()) && asking(&h).is_empty() && h.st.lock().unwrap().roster.len() == 1;
    check(out, "someone removed is out, forgotten, and stays out", ok && banner(&v).contains("removed you"), banner(&v));
    drop(vtx);
    let (v, vtx) = join("Vera", &code, &vm);
    let ok = wait(15, || asking(&h) == ["Vera"]) && phase(&v) == Phase::Connecting;
    check(out, "someone removed has to be let in again", ok, String::new());
    admit_all(&h, &htx);
    wait(20, || phase(&v) == Phase::InRoom);

    // reconnecting
    vtx.send(Cmd::Say("before the cut".into())).unwrap();
    wait(5, || said(&v, "before the cut"));
    let t0 = Instant::now();
    htx.send(Cmd::Cut).unwrap();
    let lost = wait(30, || v.st.lock().unwrap().reconnecting);
    let ok = lost && wait(30, || !v.st.lock().unwrap().reconnecting && phase(&v) == Phase::InRoom);
    let took = t0.elapsed().as_secs_f64();
    vtx.send(Cmd::Say("after the cut".into())).unwrap();
    let ok = ok && wait(10, || said(&h, "after the cut") && said(&v, "after the cut")) && said(&v, "before the cut") && v.st.lock().unwrap().roster.len() == 2 && asking(&h).is_empty();
    check(out, "a lost connection comes back by itself", ok, format!("{took:.1}s"));

    // the host's app dies without a goodbye, with a file in the room, and opens the room again
    let f = std::env::temp_dir().join(format!("hqss-people-{}.txt", std::process::id()));
    std::fs::write(&f, "x").unwrap();
    vtx.send(Cmd::ShareFiles(vec![f.clone()])).unwrap();
    wait(10, || h.st.lock().unwrap().files.len() == 1);
    std::thread::sleep(Duration::from_secs(6)); // saved every 5 s
    hrt.shutdown_background();
    let lost = wait(45, || v.st.lock().unwrap().reconnecting);
    let hrt = rt();
    let (h, htx) = host(&hrt, &hm, true);
    let st = |s: &Shared| { let s = s.st.lock().unwrap(); (s.code.clone(), s.files.len(), s.lines.iter().any(|l| l.kind == LineKind::File && l.file.is_none())) };
    let ok = st(&h) == (code.clone(), 0, true) && said(&h, "before the cut") && said(&h, "after the cut");
    check(out, "a reopened room has its code and chat, without the files", ok, format!("{:?}", st(&h)));
    let ok = lost && wait(45, || !v.st.lock().unwrap().reconnecting && h.st.lock().unwrap().roster.len() == 2);
    check(out, "viewers come back when the host opens the room again", ok && asking(&h).is_empty() && said(&v, "before the cut") && st(&v).1 == 0, String::new());
    let _ = std::fs::remove_file(f);

    htx.send(Cmd::Leave).unwrap();
    let ok = wait(10, || v.st.lock().unwrap().status == "Room ended") && !v.st.lock().unwrap().reconnecting;
    check(out, "no reconnecting after the host ends the room", ok, String::new());
    wait(5, || h.closed.load(std::sync::atomic::Ordering::Acquire));
    drop(vtx);

    // someone else opens a room with a code this viewer knows
    let evil = Memory::new(None);
    evil.keep_room(&code, &[]);
    let (e, _etx) = host(&hrt, &evil, true);
    let (v, _vtx) = join("Vera", &code, &vm);
    let ok = wait(25, || phase(&v) == Phase::Ended) && asking(&e).is_empty();
    check(out, "someone posing as a known host is refused", ok && banner(&v).contains("isn't the host"), banner(&v));

    let (n, _ntx) = host(&hrt, &hm, false);
    check(out, "a new room has a new code and no old chat", n.st.lock().unwrap().code != code && !said(&n, "before the cut") && hm.room().is_some_and(|r| r.chat.is_empty()), String::new());

    let dir = std::env::temp_dir().join(format!("hqss-crash-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let left = || std::fs::read_dir(&dir).unwrap().count();
    let there = helper(&["--testcrash", &dir.to_string_lossy()]).is_ok_and(|_p| wait(10, || dir.join("done.bin").exists() && left() == 2)); // killed here
    let ok = there && wait(3, || left() == 0);
    check(out, "uploads are gone when the app is killed", ok, format!("were there: {there}, left: {}", left()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Someone else streams, with the host and another viewer watching; and programs left out of the sound.
fn swap_checks(out: &mut String, check: Check) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let (hm, am, bm) = (Memory::new(None), Memory::new(None), Memory::new(None));
    hm.befriend(&am.key(), "Ann"); hm.befriend(&bm.key(), "Bob");
    let h = Shared::new(|_| {});
    let codec: String = if crate::hwenc::available(crate::hwenc::GpuCodec::H264).is_none() { "video/VP9" } else { "gpu/H264" }.into();
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Hanna".into(), codec: codec.clone(), turn: None, me: hm.clone(), again: false });
    wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    let join = |name: &str, me: &Arc<Memory>| {
        let s = Shared::new(|_| {});
        s.volume.store(0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let tx = room::start(rt.handle(), s.clone(), Mode::Join { name: name.into(), code: code.clone(), codec: codec.clone(), turn: None, me: me.clone() });
        (s, tx)
    };
    h.volume.store(0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
    let (a, atx) = join("Ann", &am);
    let (b, btx) = join("Bob", &bm);
    wait(25, || h.st.lock().unwrap().roster.len() == 3);
    let screen = || crate::video::list_sources().into_iter().find(|s| !s.window).unwrap();
    let peer = |n: &str| h.st.lock().unwrap().people.iter().find(|p| p.name == n).map(|p| p.peer.clone()).unwrap_or_default();
    // new pictures within some seconds, from now on
    let sees = |s: &Shared, secs: u64| { let n = s.frame.lock().unwrap().seq; wait(secs, || { let f = s.frame.lock().unwrap(); f.width > 0 && f.seq > n + 10 }) };
    let still = |s: &Shared| { let n = s.frame.lock().unwrap().seq; std::thread::sleep(Duration::from_millis(1500)); s.frame.lock().unwrap().seq == n };
    let turn = |s: &Shared| { let s = s.st.lock().unwrap(); (s.my_turn, s.sharing, s.remote_sharing, s.whose().to_string()) };

    htx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    let ok = sees(&a, 15) && sees(&b, 15);
    check(out, "both viewers see the host", ok, String::new());

    atx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    check(out, "nobody can stream without being let", !turn(&a).1 && turn(&h).1, String::new());
    atx.send(Cmd::AskTurn).unwrap();
    let asked = wait(5, || h.st.lock().unwrap().turn_asks.iter().any(|p| p.name == "Ann")) && a.st.lock().unwrap().asked;
    htx.send(Cmd::DenyTurn(peer("Ann"))).unwrap();
    let ok = asked && wait(5, || !a.st.lock().unwrap().asked) && h.st.lock().unwrap().turn_asks.is_empty() && !turn(&a).0;
    check(out, "asking to stream, and a no", ok, a.st.lock().unwrap().banner.clone().unwrap_or_default());
    atx.send(Cmd::AskTurn).unwrap();
    wait(5, || !h.st.lock().unwrap().turn_asks.is_empty());
    htx.send(Cmd::GiveTurn(peer("Ann"))).unwrap();
    let ok = wait(5, || turn(&a).0) && turn(&h).1 && sees(&b, 5);
    check(out, "the host's stream goes on until the other one starts", ok, String::new());

    atx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::System }).unwrap();
    let t = Instant::now();
    let ok = wait(10, || turn(&h) == (false, false, true, "Ann".into()) && turn(&b) == (false, false, true, "Ann".into())) && sees(&h, 20) && sees(&b, 20);
    check(out, "host and viewer see the one who took over", ok, format!("{:?} {:?} after {:.1}s", turn(&h), turn(&b), t.elapsed().as_secs_f64()));
    let ok = wait(5, || a.st.lock().unwrap().stats.contains("2 viewers")) && turn(&a).1 && !turn(&a).2;
    check(out, "the one streaming knows who watches", ok, a.st.lock().unwrap().stats.replace('\n', " | "));
    btx.send(Cmd::Say("hello all".into())).unwrap();
    let ok = [&h, &a, &b].iter().all(|s| wait(5, || s.st.lock().unwrap().lines.iter().any(|l| l.text == "hello all")));
    check(out, "chat still reaches everyone", ok, String::new());
    atx.send(Cmd::Quality(room::Quality { max_height: Some(720), ..Default::default() })).unwrap();
    let ok = wait(10, || b.frame.lock().unwrap().height == 720 && h.frame.lock().unwrap().height == 720);
    check(out, "they set their own quality", ok, String::new());

    // sound: programs with different names
    let dir = std::env::temp_dir().join(format!("hqss-tones-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tones = [("hqss-tone-a.exe", 620.0), ("hqss-tone-b.exe", 1310.0), ("hqss-tone-c.exe", 1870.0), ("hqss-tone-d.exe", 2450.0)];
    let mut playing = Vec::new();
    let me = std::env::current_exe().unwrap();
    for (n, hz) in tones {
        let p = dir.join(n);
        let _ = std::fs::copy(&me, &p);
        if n == "hqss-tone-d.exe" {
            // This app never streams what it started itself, so this one is started by another program. It ends by itself.
            let _ = std::process::Command::new("cmd").args(["/c", "start", "", "/b"]).arg(&p).args(["--testtone", &hz.to_string()]).status();
            continue;
        }
        playing.extend(std::process::Command::new(&p).args(["--testtone", &hz.to_string()]).spawn().map(Child));
    }
    let hear = |s: &Shared| {
        std::thread::sleep(Duration::from_millis(3500)); // changes are noticed every 2 s
        *s.audio_tap.lock().unwrap() = Some(Vec::new());
        std::thread::sleep(Duration::from_secs(2));
        let pcm = s.audio_tap.lock().unwrap().take().unwrap_or_default();
        // How loud it is right beside each tone: other programs on this PC may be playing something.
        (tones.map(|t| level(&pcm, t.1)), tones.map(|t| [-70.0, -40.0, 40.0, 70.0].map(|d| level(&pcm, t.1 + d)).into_iter().fold(0.0, f64::max)))
    };
    let on = |l: f64| l > 0.012;
    // The tones play at 0.02. One that is left out doesn't stand out from what else is playing.
    let off = |l: &[f64; 4], near: &[f64; 4], i: usize| l[i] < 0.001 || (l[i] < 0.005 && l[i] < near[i] * 1.5);
    let (l, near) = hear(&b);
    check(out, "other programs are heard", on(l[3]), format!("{l:.4?}, beside them {near:.4?}"));
    atx.send(Cmd::LeaveOut(vec!["HQSS-tone-A.exe".into()])).unwrap();
    let (l, near) = hear(&b);
    check(out, "one program is left out", off(&l, &near, 0) && on(l[1]) && on(l[2]) && on(l[3]), format!("{l:.4?}, beside them {near:.4?}"));
    atx.send(Cmd::LeaveOut(vec!["hqss-tone-a.exe".into(), "hqss-tone-c.exe".into()])).unwrap();
    let ((l, near), (m, mnear)) = (hear(&b), hear(&h));
    check(out, "two programs are left out", off(&l, &near, 0) && on(l[1]) && off(&l, &near, 2) && on(l[3]), format!("{l:.4?}, beside them {near:.4?}"));
    check(out, "the host hears the same", off(&m, &mnear, 0) && on(m[1]) && off(&m, &mnear, 2) && on(m[3]), format!("{m:.4?}, beside them {mnear:.4?}"));
    playing.clear();

    // the one streaming loses the connection to the host
    htx.send(Cmd::Cut).unwrap();
    let lost = wait(30, || a.st.lock().unwrap().reconnecting) ;
    let ok = lost && wait(40, || h.st.lock().unwrap().roster.len() == 3 && [&a, &b].iter().all(|s| !s.st.lock().unwrap().reconnecting));
    let ok = ok && wait(10, || turn(&a).0 && turn(&a).1 && turn(&h).2 && turn(&b).2) && sees(&b, 25) && sees(&h, 15);
    check(out, "the stream survives reconnecting", ok, format!("{:?} {:?} {:?}", turn(&a), turn(&h), turn(&b)));

    // someone new joins meanwhile
    let cm = Memory::new(None);
    hm.befriend(&cm.key(), "Cleo");
    let (c, ctx) = join("Cleo", &cm);
    let ok = wait(20, || turn(&c) == (false, false, true, "Ann".into())) && sees(&c, 20);
    check(out, "someone who joins later sees them too", ok, format!("{:?}", turn(&c)));
    drop(ctx);

    atx.send(Cmd::HandBack).unwrap();
    let ok = wait(5, || !turn(&a).0 && !turn(&a).1 && !turn(&h).2 && !turn(&b).2 && turn(&b).3 == "Hanna") && still(&b) && h.st.lock().unwrap().streamer.is_empty();
    check(out, "handing the stream back", ok, format!("{:?} {:?} {:?}", turn(&a), turn(&h), turn(&b)));
    htx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    let ok = sees(&a, 10) && sees(&b, 10);
    check(out, "the host streams again", ok, String::new());

    // the host takes it back by just sharing
    htx.send(Cmd::GiveTurn(peer("Bob"))).unwrap();
    wait(5, || turn(&b).0);
    btx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    let went = wait(10, || turn(&h).2) && sees(&h, 20) && sees(&a, 20);
    htx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    let ok = went && wait(5, || !turn(&b).0 && !turn(&b).1 && turn(&h).1) && sees(&a, 10) && sees(&b, 10);
    check(out, "the host takes the stream back by sharing", ok, b.st.lock().unwrap().banner.clone().unwrap_or_default());

    // the one streaming leaves
    htx.send(Cmd::GiveTurn(peer("Bob"))).unwrap();
    wait(5, || turn(&b).0);
    btx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    wait(10, || turn(&h).2);
    btx.send(Cmd::Leave).unwrap();
    let ok = wait(15, || !turn(&h).2 && !turn(&a).2 && turn(&a).3 == "Hanna" && h.st.lock().unwrap().streamer.is_empty());
    check(out, "the one streaming leaves the room", ok, format!("{:?} {:?}", turn(&h), turn(&a)));
    // and ends with the room
    htx.send(Cmd::GiveTurn(peer("Ann"))).unwrap();
    wait(5, || turn(&a).0);
    atx.send(Cmd::StartShare { video: screen(), audio: AudioChoice::None }).unwrap();
    wait(10, || turn(&h).2);
    htx.send(Cmd::Leave).unwrap();
    let ok = wait(10, || { let s = a.st.lock().unwrap(); s.phase == Phase::InRoom && s.status == "Room ended" || s.phase == Phase::Ended }) && !turn(&a).0 && !turn(&a).1;
    check(out, "their stream ends with the room", ok, format!("{:?}", turn(&a)));
    wait(20, || std::fs::remove_dir_all(&dir).is_ok() || !dir.exists());
}

fn report(run: impl FnOnce(&mut String, Check)) -> String {
    let (mut out, mut pass) = (String::new(), true);
    run(&mut out, &mut |out: &mut String, name: &str, ok: bool, detail: String| {
        pass &= ok;
        let _ = writeln!(out, "[{}] {name}{}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { String::new() } else { format!(": {detail}") });
    });
    let _ = writeln!(out, "{}", if pass { "ALL PASSED" } else { "SOME CHECKS FAILED" });
    out
}

/// `--windowtest`: only sharing a window, resized and minimized many times.
pub fn run_window() -> String {
    report(|out, check| {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let (h, v) = (Shared::new(|_| {}), Shared::new(|_| {}));
        let (hm, vm) = friends();
        let codec = std::env::var("HQSS_CODEC").unwrap_or_else(|_| "video/VP9".into());
        let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Tester Host".into(), codec: codec.clone(), turn: None, me: hm, again: false });
        wait(20, || !h.st.lock().unwrap().code.is_empty());
        let code = h.st.lock().unwrap().code.clone();
        let _vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Tester Viewer".into(), code, codec: codec.clone(), turn: None, me: vm });
        let ok = wait(30, || v.st.lock().unwrap().phase == Phase::InRoom);
        check(out, "viewer joins the room", ok, String::new());
        if ok { window_checks(out, check, &htx, &h, &v, 80); }
    })
}

/// `--swaptest`: only streaming by others, and the sound.
pub fn run_swap() -> String { report(|out, check| swap_checks(out, check)) }

/// `--peopletest`: only who gets in, and reconnecting.
pub fn run_people() -> String { report(|out, check| people_checks(out, check)) }

/// `--oldtest EXE`: this version against an older one (0.5.0 or before), in both roles.
pub fn run_old(exe: &str) -> String {
    let mut out = String::new();
    let mut check = |name: &str, ok: bool, detail: String| { let _ = writeln!(out, "[{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" }); };
    let old = |args: &[&str]| std::process::Command::new(exe).args(args).spawn().map(Child);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();

    let (h, hm) = (Shared::new(|_| {}), Memory::new(None));
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "New Host".into(), codec: "gpu/H264".into(), turn: None, me: hm.clone(), again: false });
    wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    let Ok(viewer) = old(&["--testviewer", &code]) else { return "older version not found\n".into() };
    let t0 = Instant::now();
    let asked = wait(15, || h.st.lock().unwrap().requests.len() == 1);
    std::thread::sleep(Duration::from_secs(12)); // a host who takes a while
    let still = h.st.lock().unwrap().requests.len() == 1 && h.st.lock().unwrap().roster.len() == 1;
    check("an older viewer has to be let in too", asked && still, format!("asked after {:.1}s at most", t0.elapsed().as_secs_f64() - 12.0));
    admit_all(&h, &htx);
    let ok = wait(15, || h.st.lock().unwrap().roster.len() == 2);
    check("an older viewer gets in", ok, format!("{:?}", h.st.lock().unwrap().roster));
    if let Some(src) = crate::video::list_sources().into_iter().find(|s| !s.window) { htx.send(Cmd::StartShare { video: src, audio: AudioChoice::None }).unwrap(); }
    let ok = wait(15, || { let s = h.st.lock().unwrap().stats.clone(); s.contains(" fps") && !s.contains("0.0 Mbps") });
    check("an older viewer gets the stream", ok, h.st.lock().unwrap().stats.replace('\n', " | "));
    let p = h.st.lock().unwrap().people.first().cloned();
    htx.send(Cmd::GiveTurn(p.as_ref().map(|p| p.peer.clone()).unwrap_or_default())).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let ok = p.is_some_and(|p| !p.can_stream) && h.st.lock().unwrap().streamer.is_empty() && h.st.lock().unwrap().sharing;
    check("an older viewer isn't given the stream", ok, String::new());
    htx.send(Cmd::Kick(h.st.lock().unwrap().people.first().map(|p| p.peer.clone()).unwrap_or_default())).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let n = h.st.lock().unwrap().roster.len();
    check("an older viewer can be removed", n == 1 && h.st.lock().unwrap().requests.is_empty(), format!("{n} left"));
    drop(viewer);
    let _ = htx.send(Cmd::Leave);

    // An older host only shows its code in its window, but its benchmark passes it to a helper.
    let Ok(_host) = old(&["--cpubench"]) else { return "older version not found\n".into() };
    let mut code = String::new();
    wait(30, || {
        let q = "(Get-CimInstance Win32_Process -Filter \"CommandLine like '%--testviewer%' and not Name like 'powershell%'\").CommandLine";
        let Ok(o) = std::process::Command::new("powershell").args(["-NoProfile", "-Command", q]).output() else { return false };
        let t = String::from_utf8_lossy(&o.stdout).to_string();
        code = t.lines().last().and_then(|l| l.split("--testviewer").nth(1)).map(|c| c.trim_matches(|c: char| c == '"' || c.is_whitespace()).to_string()).unwrap_or_default();
        !code.is_empty()
    });
    let (v, vm) = (Shared::new(|_| {}), Memory::new(None));
    let _vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "New Viewer".into(), code: code.clone(), codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    let ok = wait(20, || v.st.lock().unwrap().phase == Phase::InRoom);
    check("joins a room of an older host", ok, format!("code {code}, {}", v.st.lock().unwrap().status));
    let ok = wait(10, || v.frame.lock().unwrap().seq > 30);
    check("gets the stream of an older host", ok, format!("{} frames", v.frame.lock().unwrap().seq));
    check("can't ask an older host to stream", !v.st.lock().unwrap().can_ask, String::new());
    out
}

/// `--filetest`: only the file checks, without streaming.
pub fn run_files() -> String {
    let (mut out, mut pass) = (String::new(), true);
    let mut check = |out: &mut String, name: &str, ok: bool, detail: String| {
        pass &= ok;
        let _ = writeln!(out, "[{}] {name}{}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { String::new() } else { format!(": {detail}") });
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (h, v) = (Shared::new(|_| {}), Shared::new(|_| {}));
    let (hm, vm) = friends();
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Tester Host".into(), codec: "video/VP9".into(), turn: None, me: hm.clone(), again: false });
    wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    let vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Tester Viewer".into(), code, codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    let ok = wait(30, || v.st.lock().unwrap().phase == Phase::InRoom);
    check(&mut out, "viewer joins the room", ok, String::new());
    if !ok { return out; }
    let dir = file_checks(&mut out, &mut check, rt.handle(), &vm, &htx, &vtx, &h, &v);
    wait(10, || v.st.lock().unwrap().files.len() == 2);
    let f = v.st.lock().unwrap().files.last().cloned().unwrap();
    vtx.send(Cmd::Download { id: f.id, dest: dir.join("cut off.bin") }).unwrap();
    let ok = wait(20, || parts(&dir) == 1);
    check(&mut out, "a download is running when the room closes", ok, String::new());
    drop(htx); // as when the window is closed
    let ok = wait(10, || v.st.lock().unwrap().status == "Room ended");
    check(&mut out, "closing the host's window ends the room", ok, String::new());
    drop(vtx);
    leftover_checks(&mut out, &mut check, &dir, &h, &v);
    let _ = writeln!(out, "{}", if pass { "ALL PASSED" } else { "SOME CHECKS FAILED" });
    out
}

pub fn run() -> String {
    let mut out = String::new();
    let mut pass = true;
    let mut check = |out: &mut String, name: &str, ok: bool, detail: String| {
        pass &= ok;
        let _ = writeln!(out, "[{}] {name}{}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { String::new() } else { format!(": {detail}") });
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let h = Shared::new(|_| {});
    let v = Shared::new(|_| {});
    let (hm, vm) = friends();

    let codec = std::env::var("HQSS_CODEC").unwrap_or_else(|_| "video/VP9".into());
    let _ = writeln!(out, "codec under test: {codec}");
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Tester Host".into(), codec, turn: None, me: hm.clone(), again: false });
    let ok = wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    check(&mut out, "host registers a room code", ok, code.clone());
    if !ok { let _ = writeln!(out, "banner: {:?}", h.st.lock().unwrap().banner); return out; }

    let vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Tester Viewer".into(), code: code.clone(), codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    let ok = wait(30, || v.st.lock().unwrap().phase == Phase::InRoom);
    check(&mut out, "viewer joins the room", ok, format!("viewer status: {}", v.st.lock().unwrap().status));
    if !ok { let _ = writeln!(out, "viewer banner: {:?}", v.st.lock().unwrap().banner); return out; }
    let ok = wait(10, || h.st.lock().unwrap().roster.len() == 2 && v.st.lock().unwrap().roster.len() == 2);
    check(&mut out, "roster shows both people", ok, format!("{:?}", v.st.lock().unwrap().roster));

    // nonexistent room
    let bad = Shared::new(|_| {});
    let _btx = room::start(rt.handle(), bad.clone(), Mode::Join { name: "x".into(), code: "zzzzzz".into(), codec: "gpu/H264".into(), turn: None, me: vm.clone() });
    let ok = wait(30, || bad.st.lock().unwrap().phase == Phase::Ended);
    check(&mut out, "joining a missing room fails cleanly", ok, format!("{:?}", bad.st.lock().unwrap().banner));

    // chat both ways
    vtx.send(Cmd::Say("hello from viewer".into())).unwrap();
    htx.send(Cmd::Say("hello from host".into())).unwrap();
    let has = |s: &Shared, t: &str| s.st.lock().unwrap().lines.iter().any(|l| l.kind == LineKind::Chat && l.text == t);
    let ok = wait(10, || has(&h, "hello from viewer") && has(&v, "hello from host") && has(&v, "hello from viewer"));
    check(&mut out, "chat delivered both ways", ok, String::new());

    // streaming
    let sources = crate::video::list_sources();
    let screen = sources.iter().find(|s| !s.window).cloned().or_else(|| sources.first().cloned());
    check(&mut out, "capture sources listed", screen.is_some(), format!("{} sources", sources.len()));
    if let Some(src) = screen {
        htx.send(Cmd::StartShare { video: src, audio: AudioChoice::System }).unwrap();
        let ok = wait(15, || v.st.lock().unwrap().remote_sharing && v.frame.lock().unwrap().seq > 30);
        let (w, hh, seq) = { let f = v.frame.lock().unwrap(); (f.width, f.height, f.seq) };
        check(&mut out, "viewer receives and decodes video", ok, format!("{w}x{hh}, {seq} frames"));
        if !ok { let _ = writeln!(out, "  host banner: {:?}", h.st.lock().unwrap().banner); }
        std::thread::sleep(Duration::from_secs(2));
        let s0 = v.frame.lock().unwrap().seq;
        std::thread::sleep(Duration::from_secs(5));
        let fps = (v.frame.lock().unwrap().seq - s0) as f64 / 5.0;
        let _ = writeln!(out, "  viewer decoded {fps:.1} fps (5 s average; a still screen can send fewer)");
        let _ = writeln!(out, "  host stats: {}", h.st.lock().unwrap().stats.replace('\n', " | "));
        let _ = writeln!(out, "  viewer stats: {}", v.st.lock().unwrap().stats.replace('\n', " | "));
        let _ = writeln!(out, "  host audio: {}", h.st.lock().unwrap().audio_label);
        if h.st.lock().unwrap().hdr_active {
            // off and on again swaps the capture method while streaming
            for on in [false, true] {
                htx.send(Cmd::Quality(crate::room::Quality { hdr_to_sdr: on, ..Default::default() })).unwrap();
                let switched = wait(5, || h.st.lock().unwrap().hdr_active == on);
                let s0 = v.frame.lock().unwrap().seq;
                let ok = switched && wait(5, || v.frame.lock().unwrap().seq > s0 + 60);
                check(&mut out, if on { "HDR conversion on while sharing the screen" } else { "HDR conversion off while sharing the screen" }, ok, String::new());
            }
        }
        audio_checks(&mut out, &mut check, &htx, &v);

        // resolution change mid-stream (GPU path rebuilds its encoder)
        htx.send(Cmd::Quality(crate::room::Quality { fps: 60, max_height: Some(720), mbps: 8, ..Default::default() })).unwrap();
        let ok = wait(10, || v.frame.lock().unwrap().height == 720);
        let (w, hh) = { let f = v.frame.lock().unwrap(); (f.width, f.height) };
        check(&mut out, "quality change to 720p reaches viewer", ok, format!("{w}x{hh}"));
        htx.send(Cmd::Quality(crate::room::Quality::default())).unwrap();
    }

    let dir = file_checks(&mut out, &mut check, rt.handle(), &vm, &htx, &vtx, &h, &v);

    // end of room reaches the viewer
    htx.send(Cmd::StopShare).unwrap();
    let ok = wait(5, || !v.st.lock().unwrap().remote_sharing);
    check(&mut out, "stop sharing reaches viewer", ok, String::new());
    window_checks(&mut out, &mut check, &htx, &h, &v, 8);
    htx.send(Cmd::Leave).unwrap();
    let ok = wait(10, || v.st.lock().unwrap().status == "Room ended");
    check(&mut out, "ending the room reaches viewer", ok, format!("{:?}", v.st.lock().unwrap().banner));
    let _ = vtx.send(Cmd::Leave);
    leftover_checks(&mut out, &mut check, &dir, &h, &v);
    // Rooms of their own, so both at once.
    let (people, swap) = std::thread::scope(|s| {
        let p = s.spawn(run_people);
        let w = run_swap();
        (p.join().unwrap_or_else(|_| "[FAIL] people checks crashed\n".into()), w)
    });
    for part in [people, swap] {
        pass &= part.trim_end().ends_with("ALL PASSED");
        for l in part.lines().filter(|l| l.starts_with('[')) { let _ = writeln!(out, "{l}"); }
    }
    let _ = writeln!(out, "{}", if pass { "ALL PASSED" } else { "SOME CHECKS FAILED" });
    out
}
