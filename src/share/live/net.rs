//! The network thread: one str0m `Rtc` per viewer, all sharing a single UDP
//! socket. Every encoded frame is written to every connected viewer, so the
//! PC encodes once no matter how many people watch.

use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::bwe::{Bitrate, BweKind};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use super::signal::SigEvent;
use super::{stun, Ev, Status, ViewerInfo};
use crate::share::media::{Controls, Media};

pub struct NetConfig {
    pub socket: UdpSocket,
    /// The LAN address the socket answers on (host candidate).
    pub lan: SocketAddr,
    pub max_viewers: usize,
    /// Estimate each viewer's bandwidth (TWCC) for Auto quality.
    pub bwe: bool,
}

struct Viewer {
    name: String,
    rtc: Option<Rtc>,
    video: Option<(Mid, Pt)>,
    audio: Option<(Mid, Pt)>,
    connected: bool,
    /// Don't send video until a keyframe, or the picture is garbage until the next one.
    waiting_keyframe: bool,
    last_kf_request: Option<Instant>,
    relay_addrs: HashSet<SocketAddr>,
    route: &'static str,
    kbps: u32,
    rtt_ms: u32,
    loss_pct: f32,
    last_bytes: Option<(u64, Instant)>,
    /// Bandwidth estimate to this viewer (0 = none yet).
    bwe_kbps: u32,
    /// The desired rate last handed to this viewer's estimator.
    bwe_desired: u32,
}

impl Viewer {
    fn new(name: String) -> Viewer {
        Viewer {
            name,
            rtc: None,
            video: None,
            audio: None,
            connected: false,
            waiting_keyframe: true,
            last_kf_request: None,
            relay_addrs: HashSet::new(),
            route: "",
            kbps: 0,
            rtt_ms: 0,
            loss_pct: 0.0,
            last_bytes: None,
            bwe_kbps: 0,
            bwe_desired: 0,
        }
    }
}

struct Net {
    cfg: NetConfig,
    signal_out: Sender<Value>,
    controls: Arc<Controls>,
    status: Arc<Mutex<Status>>,
    viewers: HashMap<String, Viewer>,
    srflx: Option<SocketAddr>,
    stun_servers: Vec<SocketAddr>,
    stun_tx: Option<([u8; 12], Instant)>,
    next_stun: Instant,
    start: Instant,
    last_status: Instant,
}

pub fn run(cfg: NetConfig, rx: Receiver<Ev>, signal_out: Sender<Value>, controls: Arc<Controls>, status: Arc<Mutex<Status>>) {
    let now = Instant::now();
    let mut net = Net {
        cfg,
        signal_out,
        controls,
        status,
        viewers: HashMap::new(),
        srflx: None,
        stun_servers: vec![],
        stun_tx: None,
        next_stun: now,
        start: now,
        last_status: now,
    };
    loop {
        let timeout = net.drive(Instant::now());
        let wait = timeout.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(1), Duration::from_millis(100));
        match rx.recv_timeout(wait) {
            Ok(Ev::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(ev) => {
                net.handle(ev);
                // Drain whatever else is queued before polling again.
                while let Ok(ev) = rx.try_recv() {
                    if matches!(ev, Ev::Stop) {
                        net.shutdown();
                        return;
                    }
                    net.handle(ev);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    net.shutdown();
}

impl Net {
    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Udp { data, src, at } => self.on_udp(data, src, at),
            Ev::Media(m) => self.on_media(m),
            Ev::Sig(s) => self.on_signal(s),
            Ev::Kick(id) => {
                let _ = self.signal_out.send(json!({ "t": "kick", "id": id }));
                if let Some(mut v) = self.viewers.remove(&id) {
                    if let Some(rtc) = v.rtc.as_mut() {
                        rtc.disconnect();
                    }
                }
                crate::log!("Kicked viewer {id}");
            }
            Ev::Snapshot(jpeg) => {
                use base64::Engine as _;
                let jpg = jpeg.map(|j| base64::engine::general_purpose::STANDARD.encode(j));
                let _ = self.signal_out.send(json!({ "t": "thumb", "jpg": jpg }));
            }
            Ev::Stop => {}
        }
    }

    fn shutdown(&mut self) {
        for v in self.viewers.values_mut() {
            if let Some(rtc) = v.rtc.as_mut() {
                rtc.disconnect();
            }
        }
        self.viewers.clear();
        self.publish_status();
    }

    // ------------------------------------------------------------ signaling

    fn on_signal(&mut self, ev: SigEvent) {
        match ev {
            SigEvent::Ready { ice } => {
                crate::log!("Signaling: room is open");
                self.stun_servers = ice
                    .iter()
                    .filter_map(|s| s.get("urls"))
                    .flat_map(|u| match u {
                        Value::String(s) => vec![s.clone()],
                        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                        _ => vec![],
                    })
                    .filter(|u| u.starts_with("stun:"))
                    .flat_map(|u| stun::resolve(&u))
                    .collect();
                self.next_stun = Instant::now();
                let mut st = self.status.lock().unwrap();
                st.state = "live".into();
                st.message.clear();
            }
            SigEvent::Disconnected { reason, fatal } => {
                for v in self.viewers.values_mut() {
                    if let Some(rtc) = v.rtc.as_mut() {
                        rtc.disconnect();
                    }
                }
                self.viewers.clear();
                let mut st = self.status.lock().unwrap();
                st.state = if fatal { "error".into() } else { "connecting".into() };
                st.message = if fatal { reason } else { format!("{reason}. Reconnecting…") };
            }
            SigEvent::Join { id, name } => {
                if self.viewers.len() >= self.cfg.max_viewers {
                    let _ = self.signal_out.send(json!({ "t": "kick", "id": id }));
                    return;
                }
                crate::log!("Viewer {id} ({name}) joined");
                self.viewers.insert(id, Viewer::new(name));
            }
            SigEvent::Leave { id } => {
                if let Some(mut v) = self.viewers.remove(&id) {
                    crate::log!("Viewer {id} ({}) left", v.name);
                    if let Some(rtc) = v.rtc.as_mut() {
                        rtc.disconnect();
                    }
                }
            }
            SigEvent::Signal { id, data } => self.on_viewer_signal(&id, data),
        }
        self.publish_status();
    }

    fn on_viewer_signal(&mut self, id: &str, data: Value) {
        if let Some(sdp) = data.get("sdp") {
            if sdp.get("type").and_then(|t| t.as_str()) == Some("offer") {
                self.on_offer(id, sdp.clone());
            }
        } else if let Some(c) = data.get("candidate") {
            let Some(line) = c.get("candidate").and_then(|x| x.as_str()) else { return };
            if line.is_empty() || line.contains(".local ") {
                return; // end-of-candidates, or an mDNS-hidden LAN address we can't resolve
            }
            let Some(v) = self.viewers.get_mut(id) else { return };
            match Candidate::from_sdp_string(line) {
                Ok(cand) => {
                    if cand.proto() != Protocol::Udp {
                        return;
                    }
                    if line.contains(" typ relay") {
                        v.relay_addrs.insert(cand.addr());
                    }
                    if let Some(rtc) = v.rtc.as_mut() {
                        rtc.add_remote_candidate(cand);
                    }
                }
                Err(e) => crate::log!("Viewer {id}: bad candidate {line}: {e:?}"),
            }
        }
    }

    fn new_rtc(&self, now: Instant) -> Rtc {
        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            // Room for a big keyframe at high bitrates, plus resends.
            .set_send_buffer_video(4000)
            .set_stats_interval(Some(Duration::from_secs(1)));
        if self.cfg.bwe {
            // Start from what we send now; it then follows the viewer's link.
            let start = self.controls.bitrate_kbps.load(Ordering::Relaxed).max(1000) as u64;
            rtc = rtc.enable_bwe(Some(Bitrate::kbps(start)));
        }
        let mut rtc = rtc.build(now);
        if let Ok(c) = Candidate::host(self.cfg.lan, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(pub_addr) = self.srflx {
            if let Ok(c) = Candidate::server_reflexive(pub_addr, self.cfg.lan, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        rtc
    }

    fn on_offer(&mut self, id: &str, sdp: Value) {
        let now = Instant::now();
        let offer: SdpOffer = match serde_json::from_value(sdp) {
            Ok(o) => o,
            Err(e) => {
                crate::log!("Viewer {id}: bad offer: {e}");
                return;
            }
        };
        let mut rtc = self.new_rtc(now);
        let answer: SdpAnswer = match rtc.sdp_api().accept_offer(offer) {
            Ok(a) => a,
            Err(e) => {
                crate::log!("Viewer {id}: can't accept offer: {e:?}");
                return;
            }
        };
        let Some(v) = self.viewers.get_mut(id) else { return };
        if let Some(old) = v.rtc.as_mut() {
            old.disconnect();
        }
        // A new offer means a fresh connection (first join or a browser retry).
        let name = std::mem::take(&mut v.name);
        *v = Viewer::new(name);
        v.rtc = Some(rtc);
        let _ = self.signal_out.send(json!({ "t": "signal", "id": id, "data": { "sdp": answer } }));
        crate::log!("Viewer {id}: answered offer");
    }

    // ------------------------------------------------------------ network

    fn on_udp(&mut self, data: Vec<u8>, src: SocketAddr, at: Instant) {
        if let Some((tx, _)) = self.stun_tx {
            if let Some(mapped) = stun::parse_response(&data, &tx) {
                self.stun_tx = None;
                self.on_public_address(mapped);
                return;
            }
        }
        let Ok(contents) = data.as_slice().try_into() else { return };
        let input = Input::Receive(at, Receive { proto: Protocol::Udp, source: src, destination: self.cfg.lan, contents });
        for (id, v) in self.viewers.iter_mut() {
            let Some(rtc) = v.rtc.as_mut() else { continue };
            if rtc.accepts(&input) {
                if let Err(e) = rtc.handle_input(input) {
                    crate::log!("Viewer {id}: {e:?}");
                    rtc.disconnect();
                }
                return;
            }
        }
    }

    fn on_public_address(&mut self, addr: SocketAddr) {
        if self.srflx == Some(addr) {
            return;
        }
        crate::log!("Public address: {addr}");
        self.srflx = Some(addr);
        self.status.lock().unwrap().public_addr = Some(addr.to_string());
        // Tell viewers that are already connecting (trickle ICE).
        let Ok(c) = Candidate::server_reflexive(addr, self.cfg.lan, "udp") else { return };
        for (id, v) in self.viewers.iter_mut() {
            if let Some(rtc) = v.rtc.as_mut() {
                if let Some(added) = rtc.add_local_candidate(c.clone()) {
                    let line = added.to_sdp_string();
                    let _ = self.signal_out.send(json!({
                        "t": "signal", "id": id,
                        "data": { "candidate": { "candidate": line, "sdpMid": "0", "sdpMLineIndex": 0 } }
                    }));
                }
            }
        }
    }

    fn send_stun(&mut self, now: Instant) {
        if now < self.next_stun || self.stun_servers.is_empty() {
            return;
        }
        // Refresh every 20 s: keeps the router's port mapping open and notices if it changes.
        self.next_stun = now + Duration::from_secs(20);
        let tx = stun::new_txid();
        let req = stun::binding_request(&tx);
        for s in &self.stun_servers {
            let _ = self.cfg.socket.send_to(&req, s);
        }
        self.stun_tx = Some((tx, now));
    }

    // ------------------------------------------------------------ media

    fn on_media(&mut self, m: Media) {
        let now = Instant::now();
        match m {
            Media::Video { data, captured, keyframe } => {
                let ticks = (captured.saturating_duration_since(self.start).as_micros() as u64) * 9 / 100;
                let t = MediaTime::new(ticks, Frequency::NINETY_KHZ);
                for (id, v) in self.viewers.iter_mut() {
                    if !v.connected {
                        continue;
                    }
                    if v.waiting_keyframe {
                        if !keyframe {
                            continue;
                        }
                        v.waiting_keyframe = false;
                    }
                    let (Some(rtc), Some((mid, pt))) = (v.rtc.as_mut(), v.video) else { continue };
                    let Some(w) = rtc.writer(mid) else { continue };
                    if let Err(e) = w.write(pt, captured, t, data.clone()) {
                        crate::log!("Viewer {id}: video write failed: {e:?}");
                        rtc.disconnect();
                    }
                }
            }
            Media::Audio { data, captured, samples } => {
                let t = MediaTime::new(samples, Frequency::FORTY_EIGHT_KHZ);
                for v in self.viewers.values_mut() {
                    if !v.connected {
                        continue;
                    }
                    let (Some(rtc), Some((mid, pt))) = (v.rtc.as_mut(), v.audio) else { continue };
                    let Some(w) = rtc.writer(mid) else { continue };
                    let _ = w.write(pt, captured, t, data.clone());
                }
            }
        }
        let _ = now;
    }

    // ------------------------------------------------------------ str0m polling

    /// Feed time into every Rtc, send what they want sent, handle their
    /// events. Returns when the next timer is due.
    fn drive(&mut self, now: Instant) -> Instant {
        self.send_stun(now);
        let mut next = now + Duration::from_millis(100);
        let mut want_keyframe = false;
        let mut changed = false;
        for (id, v) in self.viewers.iter_mut() {
            let Some(rtc) = v.rtc.as_mut() else { continue };
            if !rtc.is_alive() {
                if v.connected {
                    crate::log!("Viewer {id}: connection closed");
                }
                v.rtc = None;
                v.connected = false;
                changed = true;
                continue;
            }
            if self.cfg.bwe && v.connected {
                // How far the estimator should probe: Auto's ceiling.
                let desired = self.controls.bwe_desired_kbps.load(Ordering::Relaxed);
                if desired > 0 && desired != v.bwe_desired {
                    v.bwe_desired = desired;
                    rtc.bwe().set_bitrate(Bitrate::kbps(0), Bitrate::kbps(desired as u64));
                }
            }
            if let Err(e) = rtc.handle_input(Input::Timeout(now)) {
                crate::log!("Viewer {id}: {e:?}");
                rtc.disconnect();
                continue;
            }
            loop {
                let out = match rtc.poll_output() {
                    Ok(o) => o,
                    Err(e) => {
                        crate::log!("Viewer {id}: {e:?}");
                        rtc.disconnect();
                        break;
                    }
                };
                match out {
                    Output::Timeout(t) => {
                        next = next.min(t);
                        break;
                    }
                    Output::Transmit(t) => {
                        let _ = self.cfg.socket.send_to(&t.contents, t.destination);
                    }
                    Output::Event(e) => match e {
                        Event::Connected => {
                            crate::log!("Viewer {id}: connected");
                            v.connected = true;
                            v.waiting_keyframe = true;
                            want_keyframe = true;
                            changed = true;
                        }
                        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                            // The browser retries with a new offer if it can.
                            rtc.disconnect();
                        }
                        Event::MediaAdded(m) => {
                            let Some(w) = rtc.writer(m.mid) else { continue };
                            match m.kind {
                                MediaKind::Video => v.video = pick_h264(w.payload_params()).map(|pt| (m.mid, pt)),
                                MediaKind::Audio => {
                                    v.audio = w
                                        .payload_params()
                                        .find(|p| p.spec().codec == Codec::Opus)
                                        .map(|p| (m.mid, p.pt()))
                                }
                            }
                        }
                        Event::KeyframeRequest(_) => {
                            let recent = v.last_kf_request.map(|t| now.duration_since(t) < Duration::from_millis(300)).unwrap_or(false);
                            if !recent {
                                v.last_kf_request = Some(now);
                                want_keyframe = true;
                            }
                        }
                        Event::EgressBitrateEstimate(kind) => match kind {
                            BweKind::Twcc { estimate, can_probe } => {
                                v.bwe_kbps = if can_probe { (estimate.as_u64() / 1000) as u32 } else { 0 };
                            }
                            BweKind::Remb { estimate, .. } if v.bwe_kbps == 0 => {
                                v.bwe_kbps = (estimate.as_u64() / 1000) as u32;
                            }
                            _ => {}
                        },
                        Event::PeerStats(s) => {
                            if let Some((b, t)) = v.last_bytes {
                                let dt = s.timestamp.saturating_duration_since(t).as_secs_f64();
                                if dt > 0.1 {
                                    v.kbps = ((s.bytes_tx.saturating_sub(b)) as f64 * 8.0 / dt / 1000.0) as u32;
                                }
                            }
                            v.last_bytes = Some((s.bytes_tx, s.timestamp));
                            if let Some(rtt) = s.rtt {
                                v.rtt_ms = rtt.as_millis() as u32;
                            }
                            if let Some(l) = s.egress_loss_fraction {
                                v.loss_pct = l * 100.0;
                            }
                            if let Some(pair) = &s.selected_candidate_pair {
                                v.route = if v.relay_addrs.contains(&pair.remote.addr) { "relay" } else { "direct" };
                                if let Some(r) = pair.current_round_trip_time {
                                    v.rtt_ms = r.as_millis() as u32;
                                }
                            }
                        }
                        _ => {}
                    },
                }
            }
        }
        if want_keyframe {
            self.controls.request_keyframe();
        }
        if changed || now.duration_since(self.last_status) > Duration::from_millis(500) {
            self.publish_status();
        }
        // Give up on a STUN server that never answered; try again on the next refresh.
        if let Some((_, sent)) = self.stun_tx {
            if now.duration_since(sent) > Duration::from_secs(3) {
                self.stun_tx = None;
            }
        }
        next
    }

    fn publish_status(&mut self) {
        self.last_status = Instant::now();
        let mut list: Vec<ViewerInfo> = self
            .viewers
            .iter()
            .map(|(id, v)| ViewerInfo {
                id: id.clone(),
                name: v.name.clone(),
                state: if v.connected { "watching" } else if v.rtc.is_some() { "connecting" } else { "waiting" }.into(),
                route: v.route.into(),
                kbps: v.kbps,
                rtt_ms: v.rtt_ms,
                loss_pct: v.loss_pct,
                bwe_kbps: if v.connected { v.bwe_kbps } else { 0 },
            })
            .collect();
        list.sort_by(|a, b| a.id.len().cmp(&b.id.len()).then(a.id.cmp(&b.id)));
        self.status.lock().unwrap().viewers = list;
        let _ = Ordering::Relaxed;
    }
}

/// Prefer H.264 High (what NVENC makes best), then any packetization-mode=1 H.264.
fn pick_h264<'a>(params: impl Iterator<Item = &'a str0m::format::PayloadParams>) -> Option<Pt> {
    let mut best: Option<(u8, Pt)> = None;
    for p in params {
        let spec = p.spec();
        if spec.codec != Codec::H264 || spec.format.packetization_mode != Some(1) {
            continue;
        }
        let rank = match spec.format.profile_level_id.map(|x| x >> 16) {
            Some(0x64) => 0,
            Some(0x4d) => 1,
            _ => 2,
        };
        if best.map(|(r, _)| rank < r).unwrap_or(true) {
            best = Some((rank, p.pt()));
        }
    }
    best.map(|(_, pt)| pt)
}
