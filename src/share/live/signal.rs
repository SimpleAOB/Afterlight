//! WebSocket connection to the signaling site on the droplet. Carries only
//! the WebRTC handshake; media goes straight from this PC to viewers.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::Ev;

/// What the signaling server told us.
#[derive(Debug)]
pub enum SigEvent {
    /// Room is open. ICE servers (STUN) as the server hands them to browsers.
    Ready { ice: Vec<Value> },
    Join { id: String, name: String },
    Leave { id: String },
    Signal { id: String, data: Value },
    /// Lost the server; viewers are gone too (they will come back).
    Disconnected { reason: String, fatal: bool },
}

pub struct SignalConfig {
    pub url: String,
    pub owner: String,
    /// Shown in link previews ("<name> is live").
    pub name: String,
    pub room: String,
    pub key: String,
    pub max_viewers: u32,
}

pub fn run(cfg: SignalConfig, events: Sender<Ev>, out: Receiver<Value>, stop: Arc<AtomicBool>) {
    let mut backoff = 1u64;
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let (reason, fatal) = match session(&cfg, &events, &out, &stop) {
            Ok(()) => break,
            Err(e) => e,
        };
        crate::log!("Signaling: {reason}");
        let _ = events.send(Ev::Sig(SigEvent::Disconnected { reason: reason.clone(), fatal }));
        if fatal {
            break;
        }
        if started.elapsed() > Duration::from_secs(30) {
            backoff = 1;
        }
        // Sleep in small steps so Stop is quick.
        let until = Instant::now() + Duration::from_secs(backoff);
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        backoff = (backoff * 2).min(10);
    }
}

fn set_timeout(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, d: Duration) {
    let tcp: &TcpStream = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::NativeTls(s) => s.get_ref(),
        _ => return,
    };
    let _ = tcp.set_read_timeout(Some(d));
    let _ = tcp.set_nodelay(true);
}

/// One connection. Err((reason, fatal)) when it ends.
fn session(
    cfg: &SignalConfig,
    events: &Sender<Ev>,
    out: &Receiver<Value>,
    stop: &AtomicBool,
) -> Result<(), (String, bool)> {
    let (mut ws, _) = tungstenite::connect(cfg.url.as_str()).map_err(|e| (format!("Can't reach the server: {e}"), false))?;
    set_timeout(&mut ws, Duration::from_millis(20));
    let hello = json!({ "t": "host", "owner": cfg.owner, "name": cfg.name, "room": cfg.room, "key": cfg.key, "maxViewers": cfg.max_viewers });
    ws.send(Message::text(hello.to_string())).map_err(|e| (e.to_string(), false))?;
    // Anything queued for a previous connection is stale.
    while out.try_recv().is_ok() {}

    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            let _ = ws.flush();
            return Ok(());
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                let ev = match v.get("t").and_then(|t| t.as_str()).unwrap_or("") {
                    "ready" => SigEvent::Ready { ice: v.get("ice").and_then(|i| i.as_array()).cloned().unwrap_or_default() },
                    "join" => SigEvent::Join { id: s("id"), name: s("name") },
                    "leave" => SigEvent::Leave { id: s("id") },
                    "signal" => SigEvent::Signal { id: s("id"), data: v.get("data").cloned().unwrap_or(Value::Null) },
                    "error" => {
                        let code = s("code");
                        let fatal = code == "taken" || code == "bad" || code == "replaced";
                        return Err((s("msg"), fatal));
                    }
                    _ => continue,
                };
                if events.send(Ev::Sig(ev)).is_err() {
                    return Ok(());
                }
            }
            Ok(Message::Close(_)) => return Err(("The server closed the connection".into(), false)),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err((format!("Connection to the server dropped: {e}"), false)),
        }
        loop {
            match out.try_recv() {
                Ok(msg) => {
                    if let Err(e) = ws.send(Message::text(msg.to_string())) {
                        return Err((format!("Connection to the server dropped: {e}"), false));
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if last_ping.elapsed() > Duration::from_secs(20) {
            last_ping = Instant::now();
            let _ = ws.send(Message::text(r#"{"t":"ping"}"#));
        }
    }
}
