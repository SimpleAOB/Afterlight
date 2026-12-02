//! Going live: the signaling connection, the UDP socket and the WebRTC
//! sessions. Capture/encode is started separately and feeds `sink()`.

pub mod net;
pub mod signal;
pub mod stun;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::share::media::{Controls, Media, MediaSink};
use crate::share::settings::Settings;

/// Everything the network thread reacts to, in one queue.
pub enum Ev {
    Udp { data: Vec<u8>, src: SocketAddr, at: Instant },
    Media(Media),
    Sig(signal::SigEvent),
    Kick(String),
    /// A JPEG still for link previews (None: remove it).
    Snapshot(Option<Vec<u8>>),
    Stop,
}

#[derive(Clone, Debug, Default, Serialize, serde::Deserialize)]
pub struct ViewerInfo {
    pub id: String,
    pub name: String,
    pub state: String,
    pub route: String,
    pub kbps: u32,
    pub rtt_ms: u32,
    pub loss_pct: f32,
    /// Estimated bandwidth to this viewer (Auto quality only; 0 = unknown).
    #[serde(default)]
    pub bwe_kbps: u32,
}

#[derive(Clone, Debug, Default, Serialize, serde::Deserialize)]
pub struct Status {
    /// "connecting", "live", "error"
    pub state: String,
    pub message: String,
    pub viewers: Vec<ViewerInfo>,
    pub public_addr: Option<String>,
    pub udp_port: u16,
}

pub struct Live {
    stop: Arc<AtomicBool>,
    tx: Sender<Ev>,
    threads: Vec<JoinHandle<()>>,
    pub status: Arc<Mutex<Status>>,
}

impl Live {
    pub fn start(s: &Settings, controls: Arc<Controls>) -> Result<Live, String> {
        let url = s.ws_url().ok_or("Set a server under Connection")?;
        let socket = UdpSocket::bind(("0.0.0.0", s.udp_port)).map_err(|e| format!("Can't open UDP port {}: {e}", s.udp_port))?;
        let port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
        let lan = SocketAddr::new(lan_ip(), port);
        crate::log!("Going live: room {}, UDP {lan}", s.room);

        let status = Arc::new(Mutex::new(Status { state: "connecting".into(), udp_port: port, ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel::<Ev>();
        let (sig_tx, sig_rx) = channel();
        let mut threads = Vec::new();

        // UDP receive thread: blocks on the socket so packets reach the
        // network thread the moment they arrive.
        {
            let sock = socket.try_clone().map_err(|e| e.to_string())?;
            let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
            let (tx, stop) = (tx.clone(), stop.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("udp-recv".into())
                    .spawn(move || {
                        let mut buf = vec![0u8; 2048];
                        while !stop.load(Ordering::Relaxed) {
                            match sock.recv_from(&mut buf) {
                                Ok((n, src)) => {
                                    if tx.send(Ev::Udp { data: buf[..n].to_vec(), src, at: Instant::now() }).is_err() {
                                        break;
                                    }
                                }
                                // Timeouts, and Windows' WSAECONNRESET after
                                // sending to a closed port: keep going.
                                Err(_) => {}
                            }
                        }
                    })
                    .unwrap(),
            );
        }

        {
            let cfg = signal::SignalConfig {
                url,
                owner: s.owner.clone(),
                name: s.name.clone(),
                room: s.room.clone(),
                key: s.password.clone(),
                max_viewers: s.max_viewers,
            };
            let (tx, stop) = (tx.clone(), stop.clone());
            threads.push(
                std::thread::Builder::new().name("signal".into()).spawn(move || signal::run(cfg, tx, sig_rx, stop)).unwrap(),
            );
        }

        {
            let cfg = net::NetConfig { socket, lan, max_viewers: s.max_viewers as usize, bwe: s.auto };
            let st = status.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("net".into())
                    .spawn(move || net::run(cfg, rx, sig_tx, controls, st))
                    .unwrap(),
            );
        }

        Ok(Live { stop, tx, threads, status })
    }

    pub fn sink(&self) -> MediaSink {
        MediaSink { tx: self.tx.clone() }
    }

    pub fn kick(&self, id: &str) {
        let _ = self.tx.send(Ev::Kick(id.to_string()));
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Ev::Stop);
        for t in self.threads {
            let _ = t.join();
        }
        crate::log!("Stopped");
    }
}

/// The address other machines on the LAN reach this PC on: the source
/// address the OS would use for an outside destination. Nothing is sent.
fn lan_ip() -> IpAddr {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}
