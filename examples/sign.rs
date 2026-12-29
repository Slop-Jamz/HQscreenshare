//! Release signing, used by release.ps1.
//!   sign keygen KEYFILE PUBFILE               makes a key pair (never overwrites one)
//!   sign release KEYFILE VERSION EXE NOTES OUT  writes the signed update.json
#![allow(dead_code)]
#[path = "../src/update.rs"]
mod update;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::io::Write;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    match a[..] {
        ["keygen", key, public] => {
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).expect("random numbers");
            // create_new: losing an existing key would strand everyone's updater
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(key).expect("key file must not exist yet");
            f.write_all(update::hex(&secret).as_bytes()).unwrap();
            std::fs::write(public, update::hex(SigningKey::from_bytes(&secret).verifying_key().as_bytes())).unwrap();
            println!("key pair written");
        }
        ["release", key, version, exe, notes, out] => {
            let secret = update::unhex(std::fs::read_to_string(key).expect("signing key").trim()).and_then(|k| k.try_into().ok()).expect("bad key file");
            let data = std::fs::read(exe).expect("exe");
            let notes = std::fs::read_to_string(notes).expect("notes");
            let info = update::Info { version: version.into(), sha256: update::hex(&Sha256::digest(&data)), size: data.len() as u64, notes: notes.trim_start_matches('\u{feff}').trim().into() };
            let payload = serde_json::to_string(&info).unwrap();
            let sig = update::hex(&SigningKey::from_bytes(&secret).sign(payload.as_bytes()).to_bytes());
            std::fs::write(out, serde_json::to_string(&update::Signed { payload, sig }).unwrap()).unwrap();
            println!("signed {version}, {} bytes", data.len());
        }
        _ => { eprintln!("see the top of examples/sign.rs"); std::process::exit(2); }
    }
}
