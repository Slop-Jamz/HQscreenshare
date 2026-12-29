//! Wire formats.
//!
//! Signaling (encrypted, via public MQTT brokers; see signaling.rs). Peer ids:
//! "host" for the host, "v-<random>" for viewers. Message kinds:
//!   viewer -> host   join   {}                  ask to join (repeated until answered)
//!   host   -> viewer offer  {"sdp":"..."}       host's offer (host always offers)
//!   viewer -> host   answer {"sdp":"..."}
//!   either           ice    {"c":"...","mid":"0","idx":0}
//!
//! Peer-to-peer, "ctl" data channel: one JSON `Ctl` per message.
//! Peer-to-peer, "files" data channel: text = JSON `FileCtl`, binary = chunk
//! of the transfer currently in progress in that direction (never interleaved).
use serde::{Deserialize, Serialize};

pub const CODE_CHARS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
pub const MAX_NAME: usize = 24;
pub const MAX_CHAT: usize = 500;
pub const MAX_FILE: u64 = 4 * 1024 * 1024 * 1024; // 4 GB: native app streams files to disk
pub const CHUNK: usize = 64 * 1024;

pub fn gen_code() -> String {
    (0..6).map(|_| CODE_CHARS[fastrand::usize(..CODE_CHARS.len())] as char).collect()
}
pub fn clean_code(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}
pub fn clean_name(s: &str) -> String {
    let n: String = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_NAME).collect();
    if n.is_empty() { "Guest".into() } else { n }
}
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LineKind { Chat, System, File }

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatLine {
    pub kind: LineKind,
    #[serde(default)] pub from: String,
    #[serde(default)] pub text: String,
    pub ts: u64,
    #[serde(default)] pub host: bool,
    #[serde(default)] pub file: Option<FileInfo>,
}

impl ChatLine {
    pub fn system(text: impl Into<String>) -> Self {
        ChatLine { kind: LineKind::System, from: String::new(), text: text.into(), ts: now_ms(), host: false, file: None }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Ctl {
    // viewer -> host
    Hello { name: String },
    Say { text: String },
    // host -> viewer
    Welcome { name: String, host: String, sharing: bool, history: Vec<ChatLine> },
    Line { line: ChatLine },
    Roster { names: Vec<String>, host: String },
    Share { on: bool },
    End,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum FileCtl {
    /// viewer -> host: an upload follows
    Up { name: String, size: u64 },
    /// viewer -> host: upload finished
    UpEnd,
    /// viewer -> host: please send file `id`
    Get { id: String },
    /// host -> viewer: file `id` follows
    File { id: String, size: u64 },
    /// host -> viewer: file finished
    FileEnd { id: String },
    Err { #[serde(default)] id: Option<String>, text: String },
}
