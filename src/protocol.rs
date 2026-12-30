//! Wire formats.
//!
//! Signaling (encrypted, via public MQTT brokers; see signaling.rs). Peer ids:
//! "host" for the host, "v-<random>" for viewers. Message kinds:
//!   viewer -> host   join   {}                  ask to join (repeated until answered)
//!   host   -> viewer offer  {"sdp":"..."}       host's offer (host always offers)
//!   viewer -> host   answer {"sdp":"..."}
//!   either           ice    {"c":"...","mid":"0","idx":0}
//! From 0.6.0 on the host approves people first and all of this is sealed; see people.rs.
//! With an older version on the other side it is as above.
//!
//! Peer-to-peer, "ctl" data channel: one JSON `Ctl` per message.
//! Peer-to-peer, "files" data channel: text = JSON `FileCtl`, binary = chunk
//! of the transfer currently in progress in that direction (never interleaved).
//! Unknown messages and fields are ignored, so new ones must be optional.
use serde::{Deserialize, Serialize};

pub const CODE_CHARS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
pub const MAX_NAME: usize = 24;
pub const MAX_CHAT: usize = 500;
/// What this version can do with files, told in `Hello` and `Welcome`. 0 = up to 0.3.0;
/// 1 = reports progress (`Ack`), any file size, `UpStop`, `Files` and `Gone`.
pub const FILES_LEVEL: u8 = 1;
/// Hosts up to 0.3.0 refuse larger uploads.
pub const OLD_MAX_FILE: u64 = 4 * 1024 * 1024 * 1024;
/// Told in `Hello` and `Welcome`. 1 = can watch others in the room than the host, and stream (0.7.0).
pub const CAST_LEVEL: u8 = 1;
pub const CHUNK: usize = 64 * 1024;

pub fn gen_code() -> String {
    // 31 characters: taking bytes below 248 (31 * 8) keeps them equally likely
    std::iter::repeat_with(crate::people::random::<1>).filter(|b| b[0] < 248).take(6).map(|b| CODE_CHARS[b[0] as usize % CODE_CHARS.len()] as char).collect()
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

/// A file that can be downloaded from the room.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileEntry {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub from: String,
    /// Shared by the host from their own disk; otherwise the host keeps a copy.
    #[serde(default)] pub host: bool,
}

impl ChatLine {
    pub fn entry(&self) -> Option<FileEntry> {
        self.file.as_ref().map(|f| FileEntry { id: f.id.clone(), name: f.name.clone(), size: f.size, from: self.from.clone(), host: self.host })
    }
    /// The file was removed: keep the line, but nothing to download.
    pub fn file_gone(&mut self) {
        if let Some(f) = self.file.take() { self.text = f.name; }
    }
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
    Hello { name: String, #[serde(default)] files: u8, #[serde(default)] cast: u8 },
    Say { text: String },
    /// Would like to stream (0.7.0, like all about streaming by others)
    AskTurn,
    /// The one whose turn it is has started or stopped streaming
    Live { on: bool },
    /// No longer wants to stream
    HandBack,
    // both ways
    /// Connection details between whoever streams and someone watching, passed on by the host. `peer` is the
    /// one watching ("host" is the host), and empty when this goes to them. `n` tells connections apart.
    Rtc { peer: String, n: u32, kind: String, data: serde_json::Value },
    // host -> viewer
    Welcome { name: String, host: String, sharing: bool, history: Vec<ChatLine>, #[serde(default)] files: u8, #[serde(default)] cast: u8,
        /// It is this viewer's turn to stream
        #[serde(default)] turn: bool, #[serde(default)] streamer: String },
    /// Files shared before this viewer joined, in one or more messages
    Files { list: Vec<FileEntry> },
    /// Files the host removed
    Gone { ids: Vec<String> },
    Line { line: ChatLine },
    Roster { names: Vec<String>, host: String },
    Share { on: bool },
    /// This viewer may stream now, or no longer
    Turn { on: bool },
    /// Who streams or is about to; empty = the host
    Streamer { name: String },
    /// To the one streaming: everyone to stream to
    Watchers { ids: Vec<String> },
    /// The host removed this viewer (0.6.0)
    Kicked,
    End,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum FileCtl {
    /// viewer -> host: an upload follows
    Up { name: String, size: u64 },
    /// viewer -> host: upload finished
    UpEnd,
    /// host -> viewer: stop sending upload number `seq`
    UpStop { seq: u64, text: String },
    /// viewer -> host: no longer wants file `id`; answered by its `FileEnd`
    Cancel { id: String },
    /// receiver -> sender: `got` bytes of transfer number `seq` are on disk (or discarded)
    Ack { seq: u64, got: u64 },
    /// viewer -> host: please send file `id`
    Get { id: String },
    /// host -> viewer: file `id` follows
    File { id: String, size: u64 },
    /// host -> viewer: file finished
    FileEnd { id: String },
    Err { #[serde(default)] id: Option<String>, text: String },
}
