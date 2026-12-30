//! `hq-screenshare.exe --selftest`: runs a host and a viewer in this process,
//! connected through the real room server, and checks join, chat, streaming
//! and file transfer end to end. Writes a report to selftest.txt next to the exe.
use crate::audio::AudioChoice;
use crate::protocol::LineKind;
use crate::room::{self, Cmd, Mode, Phase, Shared};
use std::fmt::Write as _;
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

/// Amplitude (0..1) of `hz` in the left channel of 48 kHz stereo PCM.
fn level(pcm: &[i16], hz: f64) -> f64 {
    let n = (pcm.len() / 2).max(1);
    let (mut re, mut im) = (0.0, 0.0);
    for i in 0..pcm.len() / 2 {
        let a = i as f64 * hz * std::f64::consts::TAU / 48_000.0;
        let s = pcm[i * 2] as f64 / 32768.0;
        re += s * a.cos(); im += s * a.sin();
    }
    2.0 * (re * re + im * im).sqrt() / n as f64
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
fn window_checks(out: &mut String, check: Check, htx: &tokio::sync::mpsc::UnboundedSender<Cmd>, h: &Shared, v: &Shared) {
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
    for i in 0..8i32 {
        let (w, hh) = if i % 2 == 0 { (600 + i * 20, 400 + i * 10) } else { (1000 + i * 20, 600 + i * 10) };
        unsafe {
            let _ = SetWindowPos(hwnd, None, 0, 0, w, hh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            if i % 4 == 3 { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); std::thread::sleep(Duration::from_millis(300)); let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
        }
        let (w, hh) = (w as usize, hh as usize);
        if !wait(4, || { let s = seen(); s.0 <= w && s.0 > w - 50 && s.1 <= hh && s.1 > hh - 50 && orange(s.2) }) { stuck.push((w, hh, seen())); }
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
    let v = Shared::new(|_| {});
    v.volume.store(0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
    let _tx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Bench".into(), code: code.into(), turn: None });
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
    let h = Shared::new(|_| {});
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Bench Host".into(), codec: codec.clone(), turn: None });
    if !wait(20, || !h.st.lock().unwrap().code.is_empty()) { return "no room\n".into(); }
    let code = h.st.lock().unwrap().code.clone();
    let Some(src) = crate::video::list_sources().into_iter().find(|s| match &want { Some(w) => s.window && s.title.contains(w.as_str()), None => !s.window }) else { return "source not found\n".into() };
    let Ok(_viewer) = helper(&["--testviewer", &code]) else { return "viewer failed\n".into() };
    if !wait(30, || h.st.lock().unwrap().roster.len() == 2) { return "viewer didn't join\n".into(); }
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

fn file_checks(out: &mut String, check: Check, rt: &tokio::runtime::Handle, htx: &Tx, vtx: &Tx, h: &Shared, v: &Shared) -> std::path::PathBuf {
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
    let ltx = room::start(rt, late.clone(), Mode::Join { name: "Late".into(), code, turn: None });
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

/// `--filetest`: only the file checks, without streaming.
pub fn run_files() -> String {
    let (mut out, mut pass) = (String::new(), true);
    let mut check = |out: &mut String, name: &str, ok: bool, detail: String| {
        pass &= ok;
        let _ = writeln!(out, "[{}] {name}{}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { String::new() } else { format!(": {detail}") });
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (h, v) = (Shared::new(|_| {}), Shared::new(|_| {}));
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Tester Host".into(), codec: "video/VP9".into(), turn: None });
    wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    let vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Tester Viewer".into(), code, turn: None });
    let ok = wait(30, || v.st.lock().unwrap().phase == Phase::InRoom);
    check(&mut out, "viewer joins the room", ok, String::new());
    if !ok { return out; }
    let dir = file_checks(&mut out, &mut check, rt.handle(), &htx, &vtx, &h, &v);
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

    let codec = std::env::var("HQSS_CODEC").unwrap_or_else(|_| "video/VP9".into());
    let _ = writeln!(out, "codec under test: {codec}");
    let htx = room::start(rt.handle(), h.clone(), Mode::Host { name: "Tester Host".into(), codec, turn: None });
    let ok = wait(20, || !h.st.lock().unwrap().code.is_empty());
    let code = h.st.lock().unwrap().code.clone();
    check(&mut out, "host registers a room code", ok, code.clone());
    if !ok { let _ = writeln!(out, "banner: {:?}", h.st.lock().unwrap().banner); return out; }

    let vtx = room::start(rt.handle(), v.clone(), Mode::Join { name: "Tester Viewer".into(), code: code.clone(), turn: None });
    let ok = wait(30, || v.st.lock().unwrap().phase == Phase::InRoom);
    check(&mut out, "viewer joins the room", ok, format!("viewer status: {}", v.st.lock().unwrap().status));
    if !ok { let _ = writeln!(out, "viewer banner: {:?}", v.st.lock().unwrap().banner); return out; }
    let ok = wait(10, || h.st.lock().unwrap().roster.len() == 2 && v.st.lock().unwrap().roster.len() == 2);
    check(&mut out, "roster shows both people", ok, format!("{:?}", v.st.lock().unwrap().roster));

    // nonexistent room
    let bad = Shared::new(|_| {});
    let _btx = room::start(rt.handle(), bad.clone(), Mode::Join { name: "x".into(), code: "zzzzzz".into(), turn: None });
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

    let dir = file_checks(&mut out, &mut check, rt.handle(), &htx, &vtx, &h, &v);

    // end of room reaches the viewer
    htx.send(Cmd::StopShare).unwrap();
    let ok = wait(5, || !v.st.lock().unwrap().remote_sharing);
    check(&mut out, "stop sharing reaches viewer", ok, String::new());
    window_checks(&mut out, &mut check, &htx, &h, &v);
    htx.send(Cmd::Leave).unwrap();
    let ok = wait(10, || v.st.lock().unwrap().status == "Room ended");
    check(&mut out, "ending the room reaches viewer", ok, format!("{:?}", v.st.lock().unwrap().banner));
    let _ = vtx.send(Cmd::Leave);
    leftover_checks(&mut out, &mut check, &dir, &h, &v);
    let _ = writeln!(out, "{}", if pass { "ALL PASSED" } else { "SOME CHECKS FAILED" });
    out
}
