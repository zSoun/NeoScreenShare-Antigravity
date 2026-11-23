use crate::bwe::ViewerDeliveryMode;
use crate::pacer::PacedPacket;
use anyhow::{anyhow, Context, Result};
use neo_audio::AudioTrackKind;
use neo_encode::EncodedVideoFrame;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpPendingOffer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{AbsCaptureTime, Extension};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tracing::{debug, info};

#[derive(Debug)]
pub enum PeerEvent {
    Connected,
    Disconnected,
    KeyframeRequested,
    BweEstimate(u32),
    Stats { rtt_ms: f64, loss_fraction: f64 },
}

/// Representa uma conexão WebRTC P2P (`str0m`) com um único espectador.
pub struct ViewerPeer {
    pub peer_id: String,
    rtc: Rtc,
    pending_offer: Option<SdpPendingOffer>,
    video_mid: Mid,
    audio_mid: Mid,
    mic_mid: Mid,
    video_pt: Option<Pt>,
    audio_pt: Option<Pt>,
    mic_pt: Option<Pt>,
    connected: bool,
    waiting_keyframe: bool,
    last_keyframe_sent: Option<Instant>,
    pub delivery_mode: ViewerDeliveryMode,
    pub last_weak_notified: bool,
    next_timeout: Instant,
}

impl ViewerPeer {
    /// Cria o peer do espectador e gera a oferta SDP padrão (H.264 + 2 trilhas Opus + abs-capture-time).
    pub fn new_offer(
        peer_id: String,
        local_addr: SocketAddr,
        reflexive_addr: Option<SocketAddr>,
        initial_bitrate_bps: u32,
        now: Instant,
    ) -> Result<(Self, String)> {
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_extension(8, Extension::AbsoluteCaptureTime)
            .enable_bwe(Some(Bitrate::bps(initial_bitrate_bps as u64)))
            .set_bwe_smoothing(false)
            .set_stats_interval(Some(Duration::from_millis(500)))
            .build(now);

        if let Ok(cand) = Candidate::host(local_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
        if let Some(srflx) = reflexive_addr {
            if let Ok(cand) = Candidate::server_reflexive(srflx, local_addr, "udp") {
                rtc.add_local_candidate(cand);
            }
        }

        let mut sdp = rtc.sdp_api();
        let video_mid = sdp.add_media(
            MediaKind::Video,
            Direction::SendOnly,
            Some("neo-stream".into()),
            Some("video-0".into()),
            None,
        );
        let audio_mid = sdp.add_media(
            MediaKind::Audio,
            Direction::SendOnly,
            Some("neo-stream".into()),
            Some("audio-program".into()),
            None,
        );
        let mic_mid = sdp.add_media(
            MediaKind::Audio,
            Direction::SendOnly,
            Some("neo-stream".into()),
            Some("audio-mic".into()),
            None,
        );

        let (offer, pending) = sdp
            .apply()
            .ok_or_else(|| anyhow!("SdpApi::apply não produziu oferta SDP"))?;
        let sdp_text = offer.to_sdp_string();

        let mut peer = Self {
            peer_id,
            rtc,
            pending_offer: Some(pending),
            video_mid,
            audio_mid,
            mic_mid,
            video_pt: None,
            audio_pt: None,
            mic_pt: None,
            connected: false,
            waiting_keyframe: true,
            last_keyframe_sent: None,
            delivery_mode: ViewerDeliveryMode::Full,
            last_weak_notified: false,
            next_timeout: now + Duration::from_millis(50),
        };
        let mut dummy_tx = Vec::new();
        let mut dummy_ev = Vec::new();
        peer.drain_outputs(&mut dummy_tx, &mut dummy_ev)?;

        Ok((peer, sdp_text))
    }

    pub fn accept_answer(
        &mut self,
        answer_sdp: &str,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        let pending = self
            .pending_offer
            .take()
            .ok_or_else(|| anyhow!("sem oferta pendente para aceitar answer"))?;
        let answer = str0m::change::SdpAnswer::from_sdp_string(answer_sdp)
            .context("SDP answer inválida")?;
        self.rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .context("str0m::accept_answer falhou")?;
        self.resolve_payload_types();
        self.drain_outputs(out_packets, out_events)
    }

    pub fn add_remote_candidate(
        &mut self,
        candidate_str: &str,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        let trimmed = candidate_str.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if let Ok(cand) = Candidate::from_sdp_string(trimmed) {
            self.rtc.add_remote_candidate(cand);
            self.drain_outputs(out_packets, out_events)?;
        }
        Ok(())
    }

    pub fn accepts_packet(&self, src: SocketAddr, dst: SocketAddr, data: &[u8]) -> bool {
        if let Ok(recv) = Receive::new(Protocol::Udp, src, dst, data) {
            self.rtc.accepts(&Input::Receive(Instant::now(), recv))
        } else {
            false
        }
    }

    pub fn handle_udp(
        &mut self,
        now: Instant,
        src: SocketAddr,
        dst: SocketAddr,
        data: &[u8],
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        let recv = Receive::new(Protocol::Udp, src, dst, data)
            .map_err(|e| anyhow!("pacote UDP inválido: {e}"))?;
        self.rtc.handle_input(Input::Receive(now, recv))?;
        self.drain_outputs(out_packets, out_events)
    }

    pub fn handle_timeout(
        &mut self,
        now: Instant,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        if now >= self.next_timeout {
            self.rtc.handle_input(Input::Timeout(now))?;
            self.drain_outputs(out_packets, out_events)?;
        }
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_alive(&self) -> bool {
        self.rtc.is_alive()
    }

    pub fn next_timeout(&self) -> Instant {
        self.next_timeout
    }

    pub fn set_bwe_bitrate(&mut self, current_bps: u32, desired_bps: u32) {
        self.rtc.bwe().set_bitrate(
            Bitrate::bps(current_bps as u64),
            Bitrate::bps(desired_bps as u64),
        );
    }

    /// Envia um quadro H.264 já codificado (do único encoder) aplicando a política individual de entrega.
    /// Como o `str0m::Writer` de cada peer mantém sua própria sequência RTP, pular quadros da camada
    /// temporal 1 ou não-IDR nunca gera buracos no `SequenceNumber` do espectador.
    pub fn send_video_frame(
        &mut self,
        frame: &EncodedVideoFrame,
        now: Instant,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        if !self.connected {
            return Ok(());
        }
        let Some(pt) = self.video_pt else {
            return Ok(());
        };

        if self.waiting_keyframe {
            if !frame.is_keyframe {
                return Ok(());
            }
            self.waiting_keyframe = false;
        }

        match self.delivery_mode {
            ViewerDeliveryMode::Full => {}
            ViewerDeliveryMode::BaseLayerOnly => {
                // Descarta apenas camada temporal 1 (non-reference), mantendo 30 fps limpos
                if frame.temporal_layer > 0 && !frame.is_keyframe {
                    return Ok(());
                }
            }
            ViewerDeliveryMode::KeyframesOnly => {
                if !frame.is_keyframe {
                    return Ok(());
                }
                if let Some(last) = self.last_keyframe_sent {
                    if now.duration_since(last) < Duration::from_millis(900) {
                        return Ok(());
                    }
                }
                self.last_keyframe_sent = Some(now);
            }
        }

        // Timestamp RTP de vídeo em clock 90 kHz
        let rtp_ts = (frame.timestamp_us * 90) / 1000;
        let media_time = MediaTime::from_90khz(rtp_ts);
        let capture_time = AbsCaptureTime {
            capture_time: SystemTime::now(),
            clock_offset: None,
        };

        if let Some(writer) = self.rtc.writer(self.video_mid) {
            if let Err(e) = writer
                .abs_capture_time(capture_time)
                .write(pt, now, media_time, frame.data.as_slice())
            {
                debug!(peer = %self.peer_id, "Writer::write(video) ignorado: {e}");
            }
        }

        self.drain_outputs(out_packets, out_events)
    }

    pub fn send_audio_packet(
        &mut self,
        track: AudioTrackKind,
        opus_bytes: &[u8],
        ts_48k: u64,
        now: Instant,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        if !self.connected {
            return Ok(());
        }
        let (mid, pt) = match track {
            AudioTrackKind::Program => (self.audio_mid, self.audio_pt),
            AudioTrackKind::Microphone => (self.mic_mid, self.mic_pt),
        };
        let Some(pt) = pt else {
            return Ok(());
        };
        let media_time = MediaTime::new(ts_48k, str0m::media::Frequency::FORTY_EIGHT_KHZ);
        if let Some(writer) = self.rtc.writer(mid) {
            let _ = writer.write(pt, now, media_time, opus_bytes);
        }
        self.drain_outputs(out_packets, out_events)
    }

    fn resolve_payload_types(&mut self) {
        if let Some(w) = self.rtc.writer(self.video_mid) {
            self.video_pt = w
                .payload_params()
                .find(|p| p.spec().codec == Codec::H264)
                .map(|p| p.pt());
        }
        if let Some(w) = self.rtc.writer(self.audio_mid) {
            self.audio_pt = w
                .payload_params()
                .find(|p| p.spec().codec == Codec::Opus)
                .map(|p| p.pt());
        }
        if let Some(w) = self.rtc.writer(self.mic_mid) {
            self.mic_pt = w
                .payload_params()
                .find(|p| p.spec().codec == Codec::Opus)
                .map(|p| p.pt());
        }
        debug!(
            peer = %self.peer_id,
            video_pt = ?self.video_pt,
            audio_pt = ?self.audio_pt,
            mic_pt = ?self.mic_pt,
            "Payload types negociados com espectador"
        );
    }

    /// Cumpre o invariante estrito do str0m: drena `poll_output()` até `Output::Timeout`.
    fn drain_outputs(
        &mut self,
        out_packets: &mut Vec<PacedPacket>,
        out_events: &mut Vec<PeerEvent>,
    ) -> Result<()> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(t) => {
                    self.next_timeout = t;
                    break;
                }
                Output::Transmit(tx) => {
                    // STUN (0..3) e DTLS (20..63) e RTCP (200..209) têm prioridade no pacer
                    let priority = tx.contents.first().map(|&b| {
                        b < 64 || (tx.contents.len() >= 2 && (200..=210).contains(&tx.contents[1]))
                    }).unwrap_or(true);
                    out_packets.push(PacedPacket {
                        destination: tx.destination,
                        payload: tx.contents.to_vec(),
                        priority,
                    });
                }
                Output::Event(ev) => match ev {
                    Event::Connected => {
                        self.connected = true;
                        self.waiting_keyframe = true;
                        self.resolve_payload_types();
                        info!(peer = %self.peer_id, "Espectador WebRTC conectado (DTLS-SRTP)");
                        out_events.push(PeerEvent::Connected);
                        out_events.push(PeerEvent::KeyframeRequested);
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected)
                    | Event::Closed => {
                        self.connected = false;
                        out_events.push(PeerEvent::Disconnected);
                    }
                    Event::KeyframeRequest(_) => {
                        out_events.push(PeerEvent::KeyframeRequested);
                    }
                    Event::EgressBitrateEstimate(kind) => {
                        let bps = match kind {
                            BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. } => {
                                estimate.as_u64() as u32
                            }
                            _ => 0,
                        };
                        if bps > 0 {
                            out_events.push(PeerEvent::BweEstimate(bps));
                        }
                    }
                    Event::MediaEgressStats(st) => {
                        let rtt_ms = st.rtt.map(|r| r.as_secs_f64() * 1000.0).unwrap_or(20.0);
                        let loss_fraction = st.loss.map(|l| l as f64).unwrap_or(0.0);
                        out_events.push(PeerEvent::Stats {
                            rtt_ms,
                            loss_fraction,
                        });
                    }
                    _ => {}
                },
            }
        }
        Ok(())
    }
}
