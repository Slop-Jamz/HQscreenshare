//! File transfer plumbing used by room.rs: the sending side of a "files" channel,
//! names and disk space, and the folder that holds the files viewers uploaded.
use crate::protocol::{FileCtl, CHUNK};
use libwebrtc::data_channel::{DataChannel, DataChannelState};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// How far the sender may run ahead of what the receiver has written to disk.
const WINDOW: u64 = 32 << 20;
const MAX_BUFFER: u64 = 8 << 20;
/// The receiver reports its progress this often.
pub const ACK_EVERY: u64 = 1 << 20;
/// Uploads must leave this much free on the host's drive.
pub const KEEP_FREE: u64 = 1 << 30;

// ------------------------------------------------------------------ sending

/// Why a transfer should stop; shared between the engine and the worker.
pub type Stop = Arc<AtomicU8>;
pub const CANCELLED: u8 = 1;
pub const REMOVED: u8 = 2;

/// Receiver feedback for one direction of a channel. Transfers are numbered from 1 by
/// both sides as their headers pass, so late feedback can't touch the next transfer.
#[derive(Default)]
pub struct Flow {
    /// The other side reports progress (0.4.0 and later).
    pub acks: AtomicBool,
    at: Mutex<(u64, u64)>,
    refused: AtomicU64,
}

impl Flow {
    pub fn ack(&self, seq: u64, got: u64) {
        let mut a = self.at.lock().unwrap();
        if a.0 == seq { a.1 = got; }
    }
    pub fn refuse(&self, seq: u64) { self.refused.store(seq, Relaxed); }
    fn next(&self) -> u64 {
        let mut a = self.at.lock().unwrap();
        *a = (a.0 + 1, 0);
        a.0
    }
    fn acked(&self) -> u64 { self.at.lock().unwrap().1 }
}

pub struct FileJob {
    /// Set when the host serves a download, None for a viewer's upload.
    pub id: Option<String>,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub xfer: u64,
    pub stop: Stop,
}
pub enum Out { Msg(FileCtl), File(FileJob) }

pub enum Progress { Started, At(u64), Done(Result<(), String>) }

pub fn send_msg(ch: &DataChannel, m: &FileCtl) {
    if ch.state() == DataChannelState::Open { let _ = ch.send(serde_json::to_string(m).unwrap().as_bytes(), false); }
}

/// One worker per files channel so transfers in one direction never interleave.
/// Every requested download is answered by `FileEnd`, `Err`, or both.
pub fn spawn_sender(ch: DataChannel, flow: Arc<Flow>, report: impl Fn(u64, Progress) + Send + Sync + 'static) -> UnboundedSender<Out> {
    let (tx, mut rx) = unbounded_channel::<Out>();
    tokio::spawn(async move {
        while let Some(o) = rx.recv().await {
            let job = match o { Out::Msg(m) => { send_msg(&ch, &m); continue; } Out::File(j) => j };
            let mut begun = false;
            let res = send_file(&ch, &flow, &job, &mut begun, &|p| report(job.xfer, p)).await;
            if let Err(e) = &res {
                match &job.id {
                    Some(id) => {
                        let cancelled = job.stop.load(Relaxed) == CANCELLED;
                        if !cancelled { send_msg(&ch, &FileCtl::Err { id: Some(id.clone()), text: format!("{}: {e}", job.name) }); }
                        if begun || cancelled { send_msg(&ch, &FileCtl::FileEnd { id: id.clone() }); }
                    }
                    // the host sees that bytes are missing and discards the file
                    None => if begun { send_msg(&ch, &FileCtl::UpEnd); }
                }
            }
            report(job.xfer, Progress::Done(res));
        }
    });
    tx
}

async fn send_file(ch: &DataChannel, flow: &Flow, job: &FileJob, begun: &mut bool, report: &(impl Fn(Progress) + Sync)) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    let stopped = || match job.stop.load(Relaxed) {
        CANCELLED => Err("cancelled".to_string()),
        REMOVED => Err("the host removed this file".to_string()),
        _ => Ok(()),
    };
    let open = || if ch.state() == DataChannelState::Open { Ok(()) } else { Err("connection closed".to_string()) };
    stopped()?;
    open()?;
    let mut f = tokio::fs::File::open(&job.path).await.map_err(|_| "the file can't be read any more. It may have been moved or deleted")?;
    let changed = || "the file was changed after it was shared. Share it again".to_string();
    if f.metadata().await.map_err(|e| e.to_string())?.len() != job.size { return Err(changed()); }

    let send = |data: &[u8], binary| ch.send(data, binary).map_err(|_| "connection problem".to_string());
    let text = |m: &FileCtl| send(serde_json::to_string(m).unwrap().as_bytes(), false);
    let seq = flow.next();
    let refused = || if flow.refused.load(Relaxed) == seq { Err("stopped by the host".to_string()) } else { Ok(()) };
    text(&match &job.id {
        Some(id) => FileCtl::File { id: id.clone(), size: job.size },
        None => FileCtl::Up { name: job.name.clone(), size: job.size },
    })?;
    *begun = true;
    report(Progress::Started);

    let acks = || flow.acks.load(Relaxed);
    let mut done = 0u64;
    let mut last = Instant::now();
    let mut show = |done: u64| if last.elapsed() > Duration::from_millis(150) {
        last = Instant::now();
        report(Progress::At(if acks() { flow.acked() } else { done.saturating_sub(ch.buffered_amount()) }));
    };
    let mut buf = vec![0u8; CHUNK];
    while done < job.size {
        let want = (job.size - done).min(CHUNK as u64) as usize;
        let n = f.read(&mut buf[..want]).await.map_err(|e| format!("couldn't read the file ({e})"))?;
        if n == 0 { return Err(changed()); }
        loop {
            stopped()?;
            open()?;
            refused()?;
            show(done);
            if ch.buffered_amount() <= MAX_BUFFER && (!acks() || done - flow.acked() <= WINDOW) { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        send(&buf[..n], true)?;
        done += n as u64;
    }
    text(&match &job.id { Some(id) => FileCtl::FileEnd { id: id.clone() }, None => FileCtl::UpEnd })?;
    // Sent isn't delivered: stay "in progress" until the other side has it all.
    while if acks() { flow.acked() < done } else { ch.buffered_amount() > 0 } {
        open()?;
        refused()?;
        show(done);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

// ---------------------------------------------------------------- receiving

/// What has arrived of the current transfer, kept or not; the sender paces itself by it.
#[derive(Default)]
pub struct Rx { pub seq: u64, got: u64, told: u64 }

impl Rx {
    pub fn begin(&mut self) { *self = Rx { seq: self.seq + 1, got: 0, told: 0 }; }
    pub fn add(&mut self, n: usize, ch: &DataChannel) {
        self.got += n as u64;
        if self.got - self.told >= ACK_EVERY { self.tell(ch); }
    }
    pub fn tell(&mut self, ch: &DataChannel) {
        self.told = self.got;
        send_msg(ch, &FileCtl::Ack { seq: self.seq, got: self.got });
    }
}

/// A download on its way to `dest`, under a temporary name until it is complete.
pub struct Part { file: Option<File>, path: PathBuf, dest: PathBuf, size: u64, got: u64, shown: Instant, temp: bool }

impl Part {
    pub fn create(dest: &Path, size: u64) -> std::io::Result<Part> { Self::new(dest, size, false) }
    /// A file that Windows deletes when this app stops for whatever reason; see `finish_temp`.
    pub fn create_temp(dest: &Path, size: u64) -> std::io::Result<Part> { Self::new(dest, size, true) }
    fn new(dest: &Path, size: u64, temp: bool) -> std::io::Result<Part> {
        let mut n = 1;
        loop {
            let mut p = dest.as_os_str().to_owned();
            p.push(if n == 1 { ".part".to_string() } else { format!(".{n}.part") });
            let path = PathBuf::from(p);
            match if temp { create_vanishing(&path) } else { File::create_new(&path) } {
                Ok(f) => return Ok(Part { file: Some(f), path, dest: dest.to_path_buf(), size, got: 0, shown: Instant::now(), temp }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
                Err(e) => return Err(e),
            }
        }
    }
    pub fn got(&self) -> u64 { self.got }
    /// The progress, when it is time to show it again. Redrawing for every chunk slows transfers a lot.
    pub fn news(&mut self) -> Option<u64> {
        if self.shown.elapsed() < Duration::from_millis(100) { return None; }
        self.shown = Instant::now();
        Some(self.got)
    }
    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.got += data.len() as u64;
        if self.got > self.size { return Err("more data arrived than expected".into()); }
        self.file.as_mut().unwrap().write_all(data).map_err(|e| format!("couldn't write to disk ({e})"))
    }
    /// Like `finish`, for `create_temp`: the file exists for as long as the returned handle.
    pub fn finish_temp(mut self) -> Result<(PathBuf, File), String> {
        if self.got != self.size || !self.temp { return Err("it arrived incomplete".into()); }
        std::fs::rename(&self.path, &self.dest).map_err(|e| format!("couldn't save it ({e})"))?;
        Ok((self.dest.clone(), self.file.take().unwrap()))
    }
    /// Moves the complete file into place and returns where it ended up.
    pub fn finish(mut self) -> Result<PathBuf, String> {
        if self.got != self.size { return Err("it arrived incomplete".into()); }
        self.file = None;
        if std::fs::rename(&self.path, &self.dest).is_ok() { return Ok(self.dest.clone()); }
        // The old file with that name may be open in another program.
        let name = self.dest.file_name().unwrap_or_default().to_string_lossy().to_string();
        let other = free_name(self.dest.parent().unwrap_or(Path::new("")), &name, |_| false);
        std::fs::rename(&self.path, &other).map_err(|e| format!("couldn't save it ({e})"))?;
        Ok(other)
    }
}
impl Drop for Part {
    /// Anything unfinished is deleted. After `finish` nothing has the temporary name.
    fn drop(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Deleted by Windows once its last handle closes, so also when the app crashes or is ended.
fn create_vanishing(path: &Path) -> std::io::Result<File> {
    use windows::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_GENERIC_WRITE};
    File::options().write(true).create_new(true).access_mode(FILE_GENERIC_WRITE.0 | DELETE.0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0).open(path)
}

/// Host saving a file from the room to a place of its own.
pub fn copy_file(from: &Path, dest: &Path, size: u64, stop: &Stop, report: impl Fn(Progress)) -> Result<PathBuf, String> {
    let mut src = File::open(from).map_err(|e| format!("couldn't read the file ({e})"))?;
    let mut part = Part::create(dest, size).map_err(|e| format!("couldn't save there ({e})"))?;
    report(Progress::Started);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop.load(Relaxed) != 0 { return Err("cancelled".into()); }
        let n = src.read(&mut buf).map_err(|e| format!("couldn't read the file ({e})"))?;
        if n == 0 { return part.finish(); }
        part.write(&buf[..n])?;
        if let Some(got) = part.news() { report(Progress::At(got)); }
    }
}

// ------------------------------------------------------------ names and disk

pub fn fmt_size(n: u64) -> String {
    let u = ["B", "KB", "MB", "GB", "TB"];
    let (mut f, mut i) = (n as f64, 0);
    while f >= 1024.0 && i < 4 { f /= 1024.0; i += 1; }
    if i == 0 { format!("{n} B") } else { format!("{f:.1} {}", u[i]) }
}

/// A name from another computer, made safe to use inside a folder on this one.
pub fn safe_file_name(name: &str) -> String {
    let n: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let n: String = n.trim_start().chars().take(150).collect();
    let n = n.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    // Windows treats these as devices, with any extension.
    let stem = n.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || (stem.chars().count() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_numeric()));
    if n.is_empty() { "file".into() } else if device { format!("_{n}") } else { n.into() }
}

/// `dir\name`, numbered if that exists or `taken` says so.
pub fn free_name(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..).map(|i| dir.join(if i == 1 { name.to_string() } else { format!("{stem} ({i}){ext}") }))
        .find(|p| !p.exists() && !taken(p)).unwrap()
}

/// Bytes this user can still write in `dir`.
pub fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    let wide = windows::core::HSTRING::from(dir.as_os_str());
    unsafe { windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(&wide, Some(&mut free), None, None) }.ok()?;
    Some(free)
}

// ------------------------------------------------------------- upload folder

const PREFIX: &str = "hq-screenshare-";
const LOCK: &str = "in-use";

/// Temporary folder with the files viewers uploaded, deleted with the room.
/// The lock file stays open, so another copy of the app can tell it is in use.
pub struct UploadDir { pub path: PathBuf, lock: Option<File> }

impl UploadDir {
    pub fn create() -> std::io::Result<UploadDir> { Self::create_in(&std::env::temp_dir()) }
    fn create_in(temp: &Path) -> std::io::Result<UploadDir> {
        let path = temp.join(format!("{PREFIX}{}-{:08x}", std::process::id(), fastrand::u32(..)));
        std::fs::create_dir(&path)?;
        let lock = File::options().write(true).create_new(true).share_mode(0).open(path.join(LOCK))?;
        Ok(UploadDir { path, lock: Some(lock) })
    }
}
impl Drop for UploadDir {
    fn drop(&mut self) {
        self.lock = None;
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Deletes upload folders left by copies of the app that crashed or lost power.
pub fn clean_up() { clean_up_in(&std::env::temp_dir()); }

fn clean_up_in(temp: &Path) {
    let Ok(dirs) = std::fs::read_dir(temp) else { return };
    for d in dirs.flatten() {
        // `file_type` doesn't follow links, so a link is never taken for a folder.
        if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) { continue; }
        let name = d.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix(PREFIX) else { continue };
        let Ok(pid) = rest.split('-').next().unwrap_or("").parse::<u32>() else { continue };
        let in_use = match File::options().write(true).share_mode(0).open(d.path().join(LOCK)) {
            Ok(_) => false,
            // 0.3.0 and older have no lock file
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => process_exists(pid),
            Err(_) => true,
        };
        if !in_use { let _ = std::fs::remove_dir_all(d.path()); }
    }
}

fn process_exists(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let mut code = 0;
                let known = GetExitCodeProcess(h, &mut code).is_ok();
                let _ = CloseHandle(h);
                !known || code == 259 // still active
            }
            Err(e) => e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("hqss-test-{:016x}", fastrand::u64(..)));
        std::fs::create_dir(&d).unwrap();
        d
    }

    #[test]
    fn names_stay_inside_the_folder() {
        for (from, to) in [("..\\..\\a.txt", ".._.._a.txt"), ("C:/x", "C__x"), ("..", "file"), ("a. . ", "a"), ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"), ("  b.mp4", "b.mp4"), ("", "file"), ("console.log", "console.log")] {
            assert_eq!(safe_file_name(from), to, "{from:?}");
        }
    }

    #[test]
    fn part_is_renamed_only_when_complete() {
        let d = temp();
        let dest = d.join("a.bin");
        let mut p = Part::create(&dest, 4).unwrap();
        p.write(b"ab").unwrap();
        assert!(!dest.exists() && d.join("a.bin.part").exists());
        assert!(p.finish().is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "a partial file was left behind");
        std::fs::write(d.join("a.bin.part"), "someone else's").unwrap();
        let mut p = Part::create(&dest, 4).unwrap();
        p.write(b"abcd").unwrap();
        assert_eq!(p.finish().unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"abcd");
        assert_eq!(std::fs::read(d.join("a.bin.part")).unwrap(), b"someone else's");
        assert_eq!(free_name(&d, "a.bin", |_| false), d.join("a (2).bin"));
        assert_eq!(free_name(&d, "a.bin", |p| p.ends_with("a (2).bin")), d.join("a (3).bin"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn clean_up_only_takes_leftovers() {
        let d = temp();
        let used = UploadDir::create_in(&d).unwrap();
        let mine = d.join(format!("{PREFIX}{}", std::process::id())); // like 0.3.0, still running
        let crashed = d.join(format!("{PREFIX}{}-0badcafe", std::process::id()));
        let old = d.join(format!("{PREFIX}4294967292"));
        let other = d.join(format!("{PREFIX}notes"));
        for p in [&mine, &crashed, &old, &other] { std::fs::create_dir(p).unwrap(); std::fs::write(p.join("x"), "x").unwrap(); }
        std::fs::write(crashed.join(LOCK), "").unwrap();
        clean_up_in(&d);
        assert!(used.path.exists() && mine.exists() && other.exists());
        assert!(!crashed.exists() && !old.exists());
        let path = used.path.clone();
        drop(used);
        assert!(!path.exists());
        std::fs::remove_dir_all(d).unwrap();
    }
}
