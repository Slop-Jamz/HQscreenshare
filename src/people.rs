//! Who is who: this app's own key, the friends a host has let in, the hosts a viewer
//! has met, and the last room. Also the private channel two apps set up over signaling.
//!
//! Anyone can work out a 6-character room code from the public brokers, so the code only
//! gets you to the host's door. Handshake (all inside the room code's encryption):
//!   viewer -> host  join {"v":1,"eph"}           fresh X25519 key
//!   host -> viewer  hi   {"eph","pk","sig"}      fresh key, signed with the host's own key
//!   either way      sec  {"d"}                   from here on sealed with the shared secret:
//!     viewer: ask {"name","pk","sig","sid"}; host: wait, no, or offer; then answer and ice.
use crate::protocol::{ChatLine, LineKind, clean_name};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub type Key = [u8; 32];

/// Unpredictable bytes from Windows, for keys and room codes.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("random numbers from Windows");
    b
}
pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() { return None; }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}
pub fn key(v: &Value) -> Option<Key> { unhex(v.as_str()?)?.try_into().ok() }

// ------------------------------------------------------------- private channel

/// One side's fresh key for one attempt to connect.
pub struct Fresh { secret: Key, pub eph: Key }
impl Fresh {
    pub fn new() -> Fresh {
        let secret = random();
        Fresh { secret, eph: MontgomeryPoint::mul_base_clamped(secret).to_bytes() }
    }
    /// The channel to whoever holds `their` secret. `host`: whether this side is the host.
    pub fn channel(&self, their: &Key, script: &[u8], host: bool) -> Option<Channel> {
        let shared = MontgomeryPoint(*their).mul_clamped(self.secret).to_bytes();
        if shared == [0; 32] { return None; } // a key made to give a known result
        let k = |who: &str| -> Key { Sha256::new().chain_update(format!("hqss-channel-1:{who}:")).chain_update(shared).chain_update(script).finalize().into() };
        let (h, v) = (k("host"), k("viewer"));
        Some(if host { Channel { send: h, recv: v } } else { Channel { send: v, recv: h } })
    }
}

/// What both sides sign: this room, this viewer, these fresh keys.
pub fn script(code: &str, viewer: &str, eph_viewer: &Key, eph_host: &Key) -> Vec<u8> {
    format!("hqss-hello-1|{code}|{viewer}|{}|{}", hex(eph_viewer), hex(eph_host)).into_bytes()
}
fn signed(role: &str, script: &[u8]) -> Vec<u8> { [role.as_bytes(), b"|", script].concat() }
pub fn verify(pk: &Key, role: &str, script: &[u8], sig: &Value) -> bool {
    let sig = sig.as_str().and_then(unhex).and_then(|b| Signature::from_slice(&b).ok());
    match (VerifyingKey::from_bytes(pk), sig) { (Ok(k), Some(s)) => k.verify_strict(&signed(role, script), &s).is_ok(), _ => false }
}

pub struct Channel { send: Key, recv: Key }
impl Channel {
    pub fn seal(&self, kind: &str, payload: &Value) -> Value {
        let nonce: [u8; 12] = random();
        let text = json!({ "k": kind, "p": payload }).to_string();
        let mut out = nonce.to_vec();
        out.extend(ChaCha20Poly1305::new(&self.send.into()).encrypt(&Nonce::from(nonce), text.as_bytes()).expect("encryption"));
        json!({ "d": BASE64_STANDARD.encode(&out) })
    }
    pub fn open(&self, sealed: &Value) -> Option<(String, Value)> {
        let d = BASE64_STANDARD.decode(sealed["d"].as_str()?).ok()?;
        if d.len() < 12 + 16 { return None; }
        let nonce: [u8; 12] = d[..12].try_into().ok()?;
        let plain = ChaCha20Poly1305::new(&self.recv.into()).decrypt(&Nonce::from(nonce), &d[12..]).ok()?;
        let v: Value = serde_json::from_slice(&plain).ok()?;
        Some((v["k"].as_str()?.to_string(), v["p"].clone()))
    }
}

// --------------------------------------------------------------------- memory

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Friend { pub key: String, pub name: String }
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Host { code: String, key: String, name: String }
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct People { friends: Vec<Friend>, hosts: Vec<Host> }

/// The last room hosted, to open it again.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Room { pub code: String, #[serde(default)] pub chat: Vec<ChatLine> }

/// What this app knows, kept in `dir`. Without a folder (tests) it is forgotten.
pub struct Memory { dir: Option<PathBuf>, me: SigningKey, people: Mutex<People>, room: Mutex<Option<Room>> }

fn read<T: DeserializeOwned>(p: &Path) -> Option<T> {
    let text = std::fs::read(p).ok()?;
    let v = serde_json::from_slice(&text).ok();
    // Damaged: put it aside instead of writing over it.
    if v.is_none() { let _ = std::fs::rename(p, p.with_extension("damaged")); }
    v
}
/// Never leaves a half-written file, even if the power goes.
pub fn write(p: &Path, text: &str) {
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
    let save = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, p)
    };
    if let Err(e) = save() { log::warn!("couldn't save {}: {e}", p.display()); let _ = std::fs::remove_file(&tmp); }
}

impl Memory {
    pub fn new(dir: Option<PathBuf>) -> Arc<Memory> {
        let at = |f: &str| dir.as_ref().map(|d| d.join(f));
        let saved = at("my-key").and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| unhex(t.trim())).and_then(|b| Key::try_from(b).ok());
        let seed = saved.unwrap_or_else(|| { let k: Key = random(); if let Some(p) = at("my-key") { write(&p, &hex(&k)); } k });
        Arc::new(Memory {
            me: SigningKey::from_bytes(&seed),
            people: Mutex::new(at("people.json").and_then(|p| read(&p)).unwrap_or_default()),
            room: Mutex::new(at("room.json").and_then(|p| read::<Room>(&p)).filter(|r| !r.code.is_empty())),
            dir,
        })
    }
    pub fn key(&self) -> Key { self.me.verifying_key().to_bytes() }
    pub fn sign(&self, role: &str, script: &[u8]) -> String { hex(&self.me.sign(&signed(role, script)).to_bytes()) }

    /// Changes the list and saves it. Another copy of the app may have changed the file meanwhile.
    fn edit(&self, f: impl FnOnce(&mut People)) {
        let mut p = self.people.lock().unwrap();
        let path = self.dir.as_ref().map(|d| d.join("people.json"));
        if let Some(now) = path.as_ref().and_then(|p| read(p)) { *p = now; }
        f(&mut p);
        if let Some(path) = path { write(&path, &serde_json::to_string_pretty(&*p).unwrap_or_default()); }
    }

    pub fn friends(&self) -> Vec<Friend> { self.people.lock().unwrap().friends.clone() }
    pub fn is_friend(&self, k: &Key) -> bool { let k = hex(k); self.people.lock().unwrap().friends.iter().any(|f| f.key == k) }
    pub fn befriend(&self, k: &Key, name: &str) {
        let (key, name) = (hex(k), clean_name(name));
        if self.people.lock().unwrap().friends.iter().any(|f| f.key == key && f.name == name) { return; }
        self.edit(|p| match p.friends.iter_mut().find(|f| f.key == key) { Some(f) => f.name = name, None => p.friends.push(Friend { key, name }) });
    }
    pub fn unfriend(&self, key: &str) { self.edit(|p| p.friends.retain(|f| f.key != key)); }

    /// The key the host of this room had last time.
    pub fn host_of(&self, code: &str) -> Option<Key> {
        let p = self.people.lock().unwrap();
        unhex(&p.hosts.iter().find(|h| h.code == code)?.key)?.try_into().ok()
    }
    pub fn met_host(&self, code: &str, k: &Key, name: &str) {
        let h = Host { code: code.into(), key: hex(k), name: clean_name(name) };
        if self.people.lock().unwrap().hosts.last().is_some_and(|l| l.code == h.code && l.key == h.key) { return; }
        self.edit(|p| { p.hosts.retain(|x| x.code != h.code); p.hosts.push(h); let n = p.hosts.len().saturating_sub(100); p.hosts.drain(..n); });
    }

    pub fn room(&self) -> Option<Room> { self.room.lock().unwrap().clone() }
    /// Keeps the room and what people wrote in it, not the comings and goings.
    pub fn keep_room(&self, code: &str, chat: &[ChatLine]) {
        let chat = chat.iter().filter(|l| l.kind != LineKind::System).cloned().map(|mut l| { l.file_gone(); l }).collect();
        let r = Room { code: code.into(), chat };
        if let Some(d) = &self.dir { write(&d.join("room.json"), &serde_json::to_string(&r).unwrap_or_default()); }
        *self.room.lock().unwrap() = Some(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Channel, Channel, Vec<u8>, Fresh, Fresh) {
        let (v, h) = (Fresh::new(), Fresh::new());
        let s = script("abcdef", "v-1", &v.eph, &h.eph);
        (v.channel(&h.eph, &s, false).unwrap(), h.channel(&v.eph, &s, true).unwrap(), s, v, h)
    }

    #[test]
    fn only_the_two_ends_can_read_the_channel() {
        let (v, h, s, fv, _) = pair();
        let m = v.seal("ask", &json!({"name": "Bob"}));
        assert_eq!(h.open(&m), Some(("ask".into(), json!({"name": "Bob"}))));
        assert!(v.open(&m).is_none(), "sent back to its sender");
        // someone who saw both public keys and knows the code
        let spy = Fresh::new();
        assert!(spy.channel(&fv.eph, &s, true).unwrap().open(&m).is_none());
        let mut d = BASE64_STANDARD.decode(m["d"].as_str().unwrap()).unwrap();
        *d.last_mut().unwrap() ^= 1;
        assert!(h.open(&json!({"d": BASE64_STANDARD.encode(&d)})).is_none());
        for bad in [json!({}), json!({"d": "zz"}), json!({"d": "é1"}), json!({"d": "00"})] { assert!(h.open(&bad).is_none()); }
        assert!(fv.channel(&[0; 32], &s, false).is_none());
    }

    #[test]
    fn signatures_only_count_for_their_own_handshake() {
        let (_, _, s, _, _) = pair();
        let me = Memory::new(None);
        let sig = json!(me.sign("viewer", &s));
        assert!(verify(&me.key(), "viewer", &s, &sig));
        assert!(!verify(&me.key(), "host", &s, &sig));
        assert!(!verify(&me.key(), "viewer", &pair().2, &sig));
        assert!(!verify(&Memory::new(None).key(), "viewer", &s, &sig));
        assert!(!verify(&me.key(), "viewer", &s, &json!("xx")));
    }

    #[test]
    fn remembers_across_restarts() {
        let d = std::env::temp_dir().join(format!("hqss-people-{}", hex(&random::<8>())));
        let m = Memory::new(Some(d.clone()));
        let (bob, ann) = ([1; 32], [2; 32]);
        m.befriend(&bob, "Bob"); m.befriend(&ann, "Ann"); m.befriend(&bob, "Bobby");
        m.met_host("abcdef", &ann, "Ann");
        let file = ChatLine { kind: LineKind::File, from: "Bob".into(), text: String::new(), ts: 1, host: false, file: Some(crate::protocol::FileInfo { id: "1".into(), name: "a.txt".into(), size: 5 }) };
        let chat = ChatLine { kind: LineKind::Chat, text: "hi".into(), file: None, ..file.clone() };
        m.keep_room("abcdef", &[ChatLine::system("Bob joined."), chat, file]);
        let n = Memory::new(Some(d.clone()));
        assert_eq!(n.key(), m.key());
        assert!(n.is_friend(&bob) && n.friends().len() == 2 && n.friends()[0].name == "Bobby");
        assert_eq!((n.host_of("abcdef"), n.host_of("other")), (Some(ann), None));
        let r = n.room().unwrap();
        assert!(r.code == "abcdef" && r.chat.len() == 2 && r.chat[1].file.is_none() && r.chat[1].text == "a.txt");
        // two copies of the app don't undo each other's changes
        n.unfriend(&hex(&bob)); m.befriend(&[3; 32], "Cy");
        assert_eq!(m.friends().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Ann", "Cy"]);
        // a damaged list is put aside
        std::fs::write(d.join("people.json"), "{oops").unwrap();
        assert!(Memory::new(Some(d.clone())).friends().is_empty() && d.join("people.damaged").exists());
        std::fs::remove_dir_all(d).unwrap();
    }
}
