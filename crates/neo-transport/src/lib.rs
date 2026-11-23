pub mod bwe;
pub mod pacer;
pub mod peer;
pub mod protocol;
pub mod receiver;
pub mod signal;
pub mod stun;

pub use bwe::{BandwidthDecision, SwarmBandwidthController, ViewerDeliveryMode};
pub use pacer::{PacedPacket, UdpPacer};
pub use peer::{PeerEvent, ViewerPeer};
pub use protocol::{
    ClientKind, ClientMsg, IceServer, IceUrls, PeerInfo, ServerMsg, SignalData, StreamInfo,
    StreamKind, VideoCodec,
};
pub use receiver::{LoopbackRtcPair, ReceivedVideoFrame};
pub use signal::{build_ws_url, SignalConfig, SignalingClient};
pub use stun::{discover_local_ipv4, probe_stun_reflexive};

use anyhow::{Context, Result};
use neo_audio::AudioTrackKind;
use neo_encode::EncodedVideoFrame;
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Hub UDP + Fan-out WebRTC que gerencia todos os espectadores conectados ao transmissor
/// usando um único socket UDP, um `UdpPacer` global e um único encoder.
pub struct TransportHub {
    socket: UdpSocket,
    local_addr: SocketAddr,
    reflexive_addr: Option<SocketAddr>,
    peers: HashMap<String, ViewerPeer>,
    pacer: UdpPacer,
    pub bwe: SwarmBandwidthController,
    recv_buf: Vec<u8>,
}

impl TransportHub {
    pub fn bind(
        stun_urls: &[String],
        preset_max_bps: u32,
        total_upload_budget_bps: u32,
        supports_temporal_svc: bool,
    ) -> Result<Self> {
        let local_ip = discover_local_ipv4();
        let socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))
            .or_else(|_| UdpSocket::bind("0.0.0.0:0"))
            .context("falha ao abrir socket UDP para WebRTC")?;
        let local_addr = socket.local_addr()?;

        let reflexive_addr = if !stun_urls.is_empty() {
            match probe_stun_reflexive(&socket, stun_urls, Duration::from_millis(1200)) {
                Ok(addr) => {
                    info!(%local_addr, %addr, "candidato STUN reflexivo descoberto");
                    Some(addr)
                }
                Err(e) => {
                    warn!("STUN não respondeu ({e}); usando apenas candidato local");
                    None
                }
            }
        } else {
            None
        };

        socket.set_nonblocking(true)?;

        Ok(Self {
            socket,
            local_addr,
            reflexive_addr,
            peers: HashMap::new(),
            pacer: UdpPacer::new(total_upload_budget_bps, Instant::now()),
            bwe: SwarmBandwidthController::new(
                preset_max_bps,
                total_upload_budget_bps,
                supports_temporal_svc,
            ),
            recv_buf: vec![0u8; 4096],
        })
    }

    pub fn set_upload_budget_bps(&mut self, budget_bps: u32) {
        self.bwe.total_upload_budget_bps = budget_bps;
        self.pacer.set_budget_bps(budget_bps);
    }

    pub fn set_preset_max_bps(&mut self, max_bps: u32) {
        self.bwe.preset_max_bps = max_bps;
    }

    /// Cria um novo espectador e devolve a oferta SDP para enviar via sinalização.
    pub fn add_viewer(&mut self, peer_id: String) -> Result<String> {
        let initial_bps = self.bwe.evaluate().encoder_target_bps;
        let (peer, offer_sdp) = ViewerPeer::new_offer(
            peer_id.clone(),
            self.local_addr,
            self.reflexive_addr,
            initial_bps,
            Instant::now(),
        )?;
        self.peers.insert(peer_id.clone(), peer);
        self.bwe.add_viewer(peer_id, initial_bps);
        Ok(offer_sdp)
    }

    pub fn remove_viewer(&mut self, peer_id: &str) {
        self.peers.remove(peer_id);
        self.bwe.remove_viewer(peer_id);
    }

    pub fn accept_answer(&mut self, peer_id: &str, sdp: &str) -> Result<Vec<(String, PeerEvent)>> {
        let mut pkts = Vec::new();
        let mut evs = Vec::new();
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.accept_answer(sdp, &mut pkts, &mut evs)?;
        }
        for p in pkts {
            self.pacer.enqueue(p);
        }
        Ok(evs.into_iter().map(|e| (peer_id.to_string(), e)).collect())
    }

    pub fn add_remote_candidate(
        &mut self,
        peer_id: &str,
        candidate: &str,
    ) -> Result<Vec<(String, PeerEvent)>> {
        let mut pkts = Vec::new();
        let mut evs = Vec::new();
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.add_remote_candidate(candidate, &mut pkts, &mut evs)?;
        }
        for p in pkts {
            self.pacer.enqueue(p);
        }
        Ok(evs.into_iter().map(|e| (peer_id.to_string(), e)).collect())
    }

    /// Fan-out: entrega o mesmo quadro codificado a todos os espectadores conforme o modo individual.
    pub fn broadcast_video(&mut self, frame: &EncodedVideoFrame) -> Vec<(String, PeerEvent)> {
        let now = Instant::now();
        let mut all_events = Vec::new();
        let mut pkts = Vec::new();

        for (id, peer) in self.peers.iter_mut() {
            let mut evs = Vec::new();
            if peer.send_video_frame(frame, now, &mut pkts, &mut evs).is_ok() {
                for e in evs {
                    all_events.push((id.clone(), e));
                }
            }
        }
        for p in pkts {
            self.pacer.enqueue(p);
        }
        self.flush_pacer(now);
        all_events
    }

    pub fn broadcast_audio(&mut self, track: AudioTrackKind, opus: &[u8], ts_48k: u64) {
        let now = Instant::now();
        let mut pkts = Vec::new();
        let mut evs = Vec::new();
        for peer in self.peers.values_mut() {
            let _ = peer.send_audio_packet(track, opus, ts_48k, now, &mut pkts, &mut evs);
        }
        for p in pkts {
            self.pacer.enqueue(p);
        }
        self.flush_pacer(now);
    }

    /// Aplica os modos de entrega decididos pelo controlador de banda e retorna alterações de aviso `weakConnection`.
    pub fn apply_bandwidth_decision(&mut self, decision: &BandwidthDecision) -> Vec<(String, bool)> {
        let mut weak_changes = Vec::new();
        for (id, &mode) in &decision.viewer_modes {
            if let Some(peer) = self.peers.get_mut(id) {
                peer.delivery_mode = mode;
                peer.set_bwe_bitrate(decision.encoder_target_bps, decision.per_viewer_budget_bps);
                let is_weak = mode == ViewerDeliveryMode::KeyframesOnly;
                if peer.last_weak_notified != is_weak {
                    peer.last_weak_notified = is_weak;
                    weak_changes.push((id.clone(), is_weak));
                }
            }
        }
        weak_changes
    }

    /// Drena pacotes UDP de entrada, dispara timeouts do `str0m` e envia pacotes prontos do `UdpPacer`.
    pub fn poll(&mut self) -> Vec<(String, PeerEvent)> {
        let now = Instant::now();
        let mut all_events = Vec::new();
        let mut pkts = Vec::new();

        // 1. Leitura não-bloqueante de pacotes UDP recebidos
        for _ in 0..128 {
            match self.socket.recv_from(&mut self.recv_buf) {
                Ok((len, src)) => {
                    let data = &self.recv_buf[..len];
                    let target_id = self
                        .peers
                        .iter()
                        .find(|(_, p)| p.accepts_packet(src, self.local_addr, data))
                        .map(|(id, _)| id.clone());
                    if let Some(id) = target_id {
                        if let Some(peer) = self.peers.get_mut(&id) {
                            let mut evs = Vec::new();
                            if peer
                                .handle_udp(now, src, self.local_addr, data, &mut pkts, &mut evs)
                                .is_ok()
                            {
                                for e in evs {
                                    all_events.push((id.clone(), e));
                                }
                            }
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        // 2. Timeouts do str0m
        let mut dead_peers = Vec::new();
        for (id, peer) in self.peers.iter_mut() {
            let mut evs = Vec::new();
            let _ = peer.handle_timeout(now, &mut pkts, &mut evs);
            for e in evs {
                if let PeerEvent::BweEstimate(bps) = e {
                    self.bwe.update_viewer_bwe(id, bps);
                } else if let PeerEvent::Stats {
                    rtt_ms,
                    loss_fraction,
                } = e
                {
                    self.bwe.update_viewer_stats(id, rtt_ms, loss_fraction);
                }
                all_events.push((id.clone(), e));
            }
            if !peer.is_alive() {
                dead_peers.push(id.clone());
            }
        }

        for id in dead_peers {
            self.peers.remove(&id);
            self.bwe.remove_viewer(&id);
        }

        for p in pkts {
            self.pacer.enqueue(p);
        }

        // 3. Envio compassado via pacer
        self.flush_pacer(now);
        all_events
    }

    pub fn viewer_count(&self) -> usize {
        self.peers.len()
    }

    fn flush_pacer(&mut self, now: Instant) {
        while let Some(pkt) = self.pacer.pop_ready(now) {
            let _ = self.socket.send_to(&pkt.payload, pkt.destination);
        }
    }
}
