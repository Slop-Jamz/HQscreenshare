//! Updates from the GitHub releases page. A release holds the exe and `update.json`,
//! which names the version and the exe's hash and is signed with a key that never
//! leaves the developer's PC (see release.ps1). Anything not signed with it is refused,
//! so control of the GitHub account alone isn't enough to push out an exe.
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const RELEASES: &str = "https://github.com/Slop-Jamz/HQscreenshare/releases";
const EXE: &str = "HQ-ScreenShare.exe";
const PUBLIC_KEY: &str = include_str!("../update-key.pub");
const MAX_SIZE: u64 = 300 * 1024 * 1024;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The contents of `update.json`: `payload` is an `Info` as JSON text, exactly as signed.
#[derive(Serialize, Deserialize)]
pub struct Signed { pub payload: String, pub sig: String }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Info { pub version: String, pub sha256: String, pub size: u64, pub notes: String }

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Checking,
    UpToDate,
    CheckFailed(String),
    Available(Info),
    /// Bytes so far.
    Downloading(Info, u64),
    /// Verified and waiting next to the exe.
    Ready(Info),
    Failed(Info, String),
}

pub struct Updater { state: Arc<Mutex<State>>, repaint: Arc<dyn Fn() + Send + Sync> }

impl Updater {
    pub fn new(repaint: impl Fn() + Send + Sync + 'static) -> Updater {
        Updater { state: Arc::new(Mutex::new(State::UpToDate)), repaint: Arc::new(repaint) }
    }
    pub fn state(&self) -> State { self.state.lock().unwrap().clone() }

    fn run(&self, first: State, f: impl FnOnce(&dyn Fn(State)) -> State + Send + 'static) {
        *self.state.lock().unwrap() = first;
        let (state, repaint) = (self.state.clone(), self.repaint.clone());
        std::thread::spawn(move || {
            let set = |s: State| { *state.lock().unwrap() = s; repaint(); };
            let last = f(&set);
            set(last);
        });
    }

    pub fn check(&self) {
        self.run(State::Checking, |_| match check() {
            Ok(Some(i)) => State::Available(i),
            Ok(None) => State::UpToDate,
            Err(e) => State::CheckFailed(e),
        });
    }

    pub fn download(&self, info: Info) {
        self.run(State::Downloading(info.clone(), 0), move |set| {
            match download(&info, &mut |n| set(State::Downloading(info.clone(), n))) {
                Ok(()) => State::Ready(info),
                Err(e) => State::Failed(info, e),
            }
        });
    }

    /// Swaps the new exe in and starts it. Only returns if that didn't work.
    pub fn install_and_restart(&self, info: &Info) {
        let r = exe_path().and_then(|exe| {
            swap(&exe)?;
            std::process::Command::new(&exe).spawn().map(|_| ()).map_err(|e| {
                // put the working version back
                let _ = std::fs::rename(&exe, beside(&exe, "new"));
                let _ = std::fs::rename(beside(&exe, "old"), &exe);
                format!("the new version didn't start: {e}")
            })
        });
        match r {
            Ok(()) => std::process::exit(0),
            Err(e) => *self.state.lock().unwrap() = State::Failed(info.clone(), e),
        }
    }
}

/// HQSS_UPDATE_URL points a test at another server. The signature is still required.
fn base() -> String { std::env::var("HQSS_UPDATE_URL").unwrap_or_else(|_| RELEASES.into()) }

fn agent(timeout: u64) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::config_builder()
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(timeout)))
        .user_agent("hq-screenshare-updater")
        .build().into()
}

/// The newest release, if it is newer than this program.
pub fn check() -> Result<Option<Info>, String> {
    let text = match agent(30).get(format!("{}/latest/download/update.json", base())).call() {
        Ok(mut r) => r.body_mut().with_config().limit(256 * 1024).read_to_string().map_err(|e| e.to_string())?,
        Err(ureq::Error::StatusCode(404)) => return Ok(None), // nothing released yet
        Err(e) => return Err(e.to_string()),
    };
    let info = verify(&text, PUBLIC_KEY)?;
    Ok((number(&info.version)? > number(VERSION)?).then_some(info))
}

pub fn download(info: &Info, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
    if info.size > MAX_SIZE { return Err("the update is implausibly large".into()); }
    let mut r = agent(1800).get(format!("{}/download/v{}/{EXE}", base(), info.version)).call().map_err(|e| e.to_string())?;
    let mut body = r.body_mut().with_config().limit(info.size + 1).reader();
    let (mut data, mut buf, mut told) = (Vec::with_capacity(info.size as usize), vec![0u8; 64 * 1024], 0);
    loop {
        let n = body.read(&mut buf).map_err(|e| format!("download interrupted: {e}"))?;
        if n == 0 { break; }
        data.extend_from_slice(&buf[..n]);
        if data.len() - told >= 512 * 1024 { told = data.len(); progress(told as u64); }
    }
    if data.len() as u64 != info.size || hex(&Sha256::digest(&data)) != info.sha256 { return Err("the downloaded file is damaged or not genuine".into()); }
    let new = beside(&exe_path()?, "new");
    std::fs::write(&new, &data).map_err(|e| format!("can't write to the app's folder ({e}). Move the app somewhere like Documents and try again"))
}

/// Checks the signature and returns what was signed.
fn verify(text: &str, key: &str) -> Result<Info, String> {
    let bad = || "the update isn't signed by the developer".to_string();
    let s: Signed = serde_json::from_str(text).map_err(|_| "unreadable update information".to_string())?;
    let key: [u8; 32] = unhex(key.trim()).and_then(|k| k.try_into().ok()).ok_or_else(bad)?;
    let sig: [u8; 64] = unhex(&s.sig).and_then(|k| k.try_into().ok()).ok_or_else(bad)?;
    VerifyingKey::from_bytes(&key).map_err(|_| bad())?.verify_strict(s.payload.as_bytes(), &Signature::from_bytes(&sig)).map_err(|_| bad())?;
    let info: Info = serde_json::from_str(&s.payload).map_err(|_| "unreadable update information".to_string())?;
    number(&info.version)?;
    Ok(info)
}

fn number(v: &str) -> Result<[u32; 3], String> {
    let p: Option<Vec<u32>> = v.split('.').map(|x| x.parse().ok()).collect();
    p.and_then(|p| p.try_into().ok()).ok_or_else(|| format!("bad version number {v:?}"))
}

fn exe_path() -> Result<PathBuf, String> { std::env::current_exe().map_err(|e| e.to_string()) }

/// `App.exe` -> `App.exe.new`
fn beside(exe: &Path, ext: &str) -> PathBuf {
    let mut n = exe.file_name().unwrap_or_default().to_os_string();
    n.push(format!(".{ext}"));
    exe.with_file_name(n)
}

/// Windows lets a running exe be renamed, but not overwritten.
fn swap(exe: &Path) -> Result<(), String> {
    let (new, old) = (beside(exe, "new"), beside(exe, "old"));
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).map_err(|e| format!("can't replace the app: {e}"))?;
    std::fs::rename(&new, exe).map_err(|e| {
        let _ = std::fs::rename(&old, exe);
        format!("can't replace the app: {e}")
    })
}

/// Removes what an update left behind. The previous version may still be closing.
pub fn clean_up() {
    let Ok(exe) = exe_path() else { return };
    let old = beside(&exe, "old");
    if !old.exists() { return; }
    std::thread::spawn(move || for _ in 0..20 {
        if std::fs::remove_file(&old).is_ok() { return; }
        std::thread::sleep(Duration::from_millis(500));
    });
}

pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() { return None; }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn signed(k: &SigningKey) -> Signed {
        let payload = serde_json::to_string(&Info { version: "9.0.0".into(), sha256: "ab".into(), size: 5, notes: "n".into() }).unwrap();
        Signed { sig: hex(&k.sign(payload.as_bytes()).to_bytes()), payload }
    }

    #[test]
    fn only_the_right_key_and_untouched_text_pass() {
        let (k, other) = (SigningKey::from_bytes(&[7; 32]), SigningKey::from_bytes(&[8; 32]));
        let key = hex(k.verifying_key().as_bytes());
        let check = |s: &Signed| verify(&serde_json::to_string(s).unwrap(), &key);
        assert_eq!(check(&signed(&k)).unwrap().version, "9.0.0");
        assert!(check(&signed(&other)).is_err());
        let mut s = signed(&k);
        s.payload = s.payload.replace("9.0.0", "9.0.1");
        assert!(check(&s).is_err());
        assert!(verify("{}", &key).is_err());
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(number("0.10.0").unwrap() > number("0.9.9").unwrap());
        assert!(number("1.0").is_err() && number("1.0.x").is_err());
    }
}
