//! Signaling over free public MQTT brokers.
//!
//! Peers only use this to swap connection details (SDP offers/answers and ICE
//! candidates); video, audio, chat and files never touch it. We connect to
//! several brokers at once and publish to all of them, so the room still works
//! if one broker is down or blocked. Every message is encrypted and
//! authenticated with a key derived from the room code, and topics are hashed,
//! so the broker (or anyone listening on it) can't read or forge them without
//! the code.
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, TlsConfiguration, Transport};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const BROKERS: &[&str] = &["broker.emqx.io", "broker.hivemq.com"];
const PORT: u16 = 8883; // MQTT over TLS

#[derive(Debug)]
pub enum SigEvent {
    /// Subscribed on at least one broker; we can be reached.
    Open,
    /// A message from another peer in this room.
    Message { src: String, kind: String, payload: Value },
    /// No broker could be reached.
    Error(String),
}

#[derive(Clone)]
pub struct Signaling {
    pub id: String,
    base: String,
    key: [u8; 32],
    clients: Arc<Mutex<Vec<AsyncClient>>>,
}

fn sha(data: &str) -> [u8; 32] {
    let d = Sha256::digest(data.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_slice());
    out
}
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

impl Signaling {
    /// Join room `code` as peer `id` ("host" for the host, a random id for viewers).
    pub async fn connect(code: &str, id: String) -> anyhow::Result<(Signaling, mpsc::UnboundedReceiver<SigEvent>)> {
        let base = format!("hqss-native/v1/{}", &hex(&sha(&format!("hqss-topic:{code}")))[..24]);
        let key = sha(&format!("hqss-key:{code}"));
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let sig = Signaling { id: id.clone(), base: base.clone(), key, clients: Arc::new(Mutex::new(Vec::new())) };
        let opened = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(Mutex::new(0usize));
        let seen = Arc::new(Mutex::new((HashSet::<String>::new(), VecDeque::<String>::new())));
        let my_topic = format!("{base}/{id}");

        for broker in BROKERS {
            let client_id = format!("hqss-{}", (0..16).map(|_| (b'a' + fastrand::u8(0..26)) as char).collect::<String>());
            let mut opts = MqttOptions::new(client_id, *broker, PORT);
            opts.set_keep_alive(Duration::from_secs(30));
            opts.set_clean_session(true);
            // The default of 10 KB is too tight for a sealed offer.
            opts.set_max_packet_size(256 * 1024, 256 * 1024);
            opts.set_transport(Transport::tls_with_config(TlsConfiguration::Native));
            let (client, mut ev_loop) = AsyncClient::new(opts, 64);
            sig.clients.lock().unwrap().push(client.clone());
            let (tx, topic, opened, failures, seen, sig2) = (ev_tx.clone(), my_topic.clone(), opened.clone(), failures.clone(), seen.clone(), sig.clone());
            let broker = broker.to_string();
            tokio::spawn(async move {
                let mut ever_connected = false;
                loop {
                    match ev_loop.poll().await {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            ever_connected = true;
                            crate::room::trace(&format!("mqtt connected: {broker}"));
                            let _ = client.subscribe(&topic, QoS::AtLeastOnce).await;
                        }
                        Ok(Event::Incoming(Packet::SubAck(_))) => {
                            if !opened.swap(true, Ordering::SeqCst) { let _ = tx.send(SigEvent::Open); }
                        }
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            let Some(v) = sig2.open_msg(&p.payload) else { continue };
                            let mid = v["mid"].as_str().unwrap_or("").to_string();
                            {
                                let mut s = seen.lock().unwrap();
                                if !s.0.insert(mid.clone()) { continue; } // same message via another broker
                                s.1.push_back(mid);
                                if s.1.len() > 2000 { if let Some(old) = s.1.pop_front() { s.0.remove(&old); } }
                            }
                            let ev = SigEvent::Message {
                                src: v["src"].as_str().unwrap_or("").to_string(),
                                kind: v["kind"].as_str().unwrap_or("").to_string(),
                                payload: v["payload"].clone(),
                            };
                            if tx.send(ev).is_err() { break; }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            crate::room::trace(&format!("mqtt {broker} error: {e}"));
                            if tx.is_closed() { break; }
                            if !ever_connected {
                                let mut f = failures.lock().unwrap();
                                *f += 1;
                                if *f == BROKERS.len() && !opened.load(Ordering::SeqCst) {
                                    let _ = tx.send(SigEvent::Error("couldn't reach any room server".into()));
                                }
                                ever_connected = true; // count each broker once
                            }
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                }
            });
        }
        Ok((sig, ev_rx))
    }

    fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let cipher = ChaCha20Poly1305::new(&self.key.into());
        let nonce_bytes: [u8; 12] = std::array::from_fn(|_| fastrand::u8(..));
        let nonce = Nonce::from(nonce_bytes);
        let mut out = nonce_bytes.to_vec();
        out.extend(cipher.encrypt(&nonce, plain).unwrap_or_default());
        out
    }

    fn open_msg(&self, data: &[u8]) -> Option<Value> {
        if data.len() < 12 + 16 { return None; }
        let cipher = ChaCha20Poly1305::new(&self.key.into());
        let mut nb = [0u8; 12];
        nb.copy_from_slice(&data[..12]);
        let plain = cipher.decrypt(&Nonce::from(nb), &data[12..]).ok()?;
        serde_json::from_slice(&plain).ok()
    }

    /// Send `payload` to peer `dst` ("host" or a viewer id).
    pub fn send(&self, dst: &str, kind: &str, payload: Value) {
        let mid = format!("{:016x}", fastrand::u64(..));
        let body = json!({ "mid": mid, "src": self.id, "kind": kind, "payload": payload }).to_string();
        crate::room::trace(&format!("sig send -> {dst}: {}", body.chars().take(120).collect::<String>()));
        let sealed = self.seal(body.as_bytes());
        let topic = format!("{}/{dst}", self.base);
        for c in self.clients.lock().unwrap().iter() {
            let _ = c.try_publish(&topic, QoS::AtLeastOnce, false, sealed.clone());
        }
    }

    pub fn close(&self) {
        for c in self.clients.lock().unwrap().iter() { let _ = c.try_disconnect(); }
    }
}
