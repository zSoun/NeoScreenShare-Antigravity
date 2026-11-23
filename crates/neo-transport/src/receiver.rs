use anyhow::{anyhow, Context, Result};
use neo_encode::EncodedVideoFrame;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

/// Quadro H.264 entregue pelo lado receptor WebRTC (`str0m`) após DTLS-SRTP + desempacotamento RTP.
#[derive(Debug, Clone)]
pub struct ReceivedVideoFrame {
    pub data: Vec<u8>,
    pub timestamp_90k: u64,
    pub received_at: Instant,
}

/// Par completo WebRTC (Transmissor + Espectador) em memória com DTLS-SRTP e RTP H.264 reais.
/// Usado pelo `neo-bench` para validar o caminho completo `encode → WebRTC RTP → decode`.
pub struct LoopbackRtcPair {
    sender: Rtc,
    receiver: Rtc,
    sender_addr: SocketAddr,
    receiver_addr: SocketAddr,
    video_mid: Mid,
    video_pt: Pt,
    now: Instant,
}

impl LoopbackRtcPair {
    pub fn connect() -> Result<Self> {
        let now = Instant::now();
        let sender_addr: SocketAddr = "10.0.0.1:41001".parse().unwrap();
        let receiver_addr: SocketAddr = "10.0.0.2:41002".parse().unwrap();

        let mut sender = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_extension(8, Extension::AbsoluteCaptureTime)
            .build(now);
        let mut receiver = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_extension(8, Extension::AbsoluteCaptureTime)
            .build(now);

        sender.add_local_candidate(Candidate::host(sender_addr, "udp")?);
        receiver.add_local_candidate(Candidate::host(receiver_addr, "udp")?);

        let mut change = sender.sdp_api();
        let video_mid = change.add_media(
            MediaKind::Video,
            Direction::SendOnly,
            Some("bench".into()),
            Some("video".into()),
            None,
        );
        let (offer, pending) = change
            .apply()
            .ok_or_else(|| anyhow!("falha ao gerar SDP offer no loopback"))?;

        let offer_sdp = offer.to_sdp_string();
        let parsed_offer = SdpOffer::from_sdp_string(&offer_sdp)?;
        let answer = receiver.sdp_api().accept_offer(parsed_offer)?;
        let answer_sdp = answer.to_sdp_string();
        let parsed_answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp)?;
        sender.sdp_api().accept_answer(pending, parsed_answer)?;

        let video_pt = sender
            .writer(video_mid)
            .and_then(|w| {
                w.payload_params()
                    .find(|p| p.spec().codec == Codec::H264)
                    .map(|p| p.pt())
            })
            .context("H.264 PT não negociado no loopback WebRTC")?;

        let mut pair = Self {
            sender,
            receiver,
            sender_addr,
            receiver_addr,
            video_mid,
            video_pt,
            now,
        };

        // Completa ICE + DTLS-SRTP em memória respeitando o invariante de dreno do str0m
        let mut connected_s = false;
        let mut connected_r = false;
        for _ in 0..200 {
            let (s_ev, r_ev) = pair.pump_once(Duration::from_millis(10))?;
            if s_ev.iter().any(|e| matches!(e, Event::Connected)) {
                connected_s = true;
            }
            if r_ev.iter().any(|e| matches!(e, Event::Connected)) {
                connected_r = true;
            }
            if connected_s && connected_r {
                break;
            }
        }
        if !(connected_s && connected_r) {
            anyhow::bail!("handshake ICE/DTLS loopback não concluiu");
        }

        Ok(pair)
    }

    /// Envia um quadro H.264 via WebRTC (DTLS-SRTP + RTP FU-A) e coleta quadros recebidos do outro lado.
    pub fn send_and_receive(
        &mut self,
        frame: &EncodedVideoFrame,
    ) -> Result<Vec<ReceivedVideoFrame>> {
        self.now += Duration::from_millis(16);
        let rtp_ts = (frame.timestamp_us * 90) / 1000;
        if let Some(writer) = self.sender.writer(self.video_mid) {
            writer.write(
                self.video_pt,
                self.now,
                MediaTime::from_90khz(rtp_ts),
                frame.data.as_slice(),
            )?;
        }

        let mut received = Vec::new();
        for _ in 0..8 {
            let (_s_ev, r_ev) = self.pump_once(Duration::from_millis(2))?;
            for ev in r_ev {
                if let Event::MediaData(md) = ev {
                    if !md.data.is_empty() {
                        received.push(ReceivedVideoFrame {
                            data: md.data.to_vec(),
                            timestamp_90k: md.time.numer(),
                            received_at: Instant::now(),
                        });
                    }
                }
            }
            if !received.is_empty() {
                break;
            }
        }
        Ok(received)
    }

    fn drain(rtc: &mut Rtc, packets: &mut Vec<Vec<u8>>, events: &mut Vec<Event>) -> Result<()> {
        loop {
            match rtc.poll_output()? {
                Output::Timeout(_) => break,
                Output::Transmit(tx) => packets.push(tx.contents.to_vec()),
                Output::Event(ev) => events.push(ev),
            }
        }
        Ok(())
    }

    fn pump_once(&mut self, step: Duration) -> Result<(Vec<Event>, Vec<Event>)> {
        self.now += step;
        let mut s_packets = Vec::new();
        let mut r_packets = Vec::new();
        let mut s_events = Vec::new();
        let mut r_events = Vec::new();

        // Drena qualquer saída pendente e dispara timeouts iniciais
        Self::drain(&mut self.sender, &mut s_packets, &mut s_events)?;
        Self::drain(&mut self.receiver, &mut r_packets, &mut r_events)?;
        self.sender.handle_input(Input::Timeout(self.now))?;
        Self::drain(&mut self.sender, &mut s_packets, &mut s_events)?;
        self.receiver.handle_input(Input::Timeout(self.now))?;
        Self::drain(&mut self.receiver, &mut r_packets, &mut r_events)?;

        // Entrega todos os pacotes trocados (STUN / DTLS / RTP / RTCP) até estabilizar
        for _ in 0..16 {
            if s_packets.is_empty() && r_packets.is_empty() {
                break;
            }
            let to_r = std::mem::take(&mut s_packets);
            for pkt in to_r {
                let recv = Receive::new(Protocol::Udp, self.sender_addr, self.receiver_addr, &pkt)
                    .map_err(|e| anyhow!("{e}"))?;
                self.receiver.handle_input(Input::Receive(self.now, recv))?;
                Self::drain(&mut self.receiver, &mut r_packets, &mut r_events)?;
            }
            let to_s = std::mem::take(&mut r_packets);
            for pkt in to_s {
                let recv = Receive::new(Protocol::Udp, self.receiver_addr, self.sender_addr, &pkt)
                    .map_err(|e| anyhow!("{e}"))?;
                self.sender.handle_input(Input::Receive(self.now, recv))?;
                Self::drain(&mut self.sender, &mut s_packets, &mut s_events)?;
            }
        }

        Ok((s_events, r_events))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_webrtc_transfers_h264_annex_b_frame() {
        let mut pair = LoopbackRtcPair::connect().unwrap();
        // SPS + PPS + IDR sintético válido para empacotamento RTP H.264
        let sample = EncodedVideoFrame {
            data: vec![
                0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x00, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xa0, 0x01, 0x02, 0x03,
            ],
            is_keyframe: true,
            temporal_layer: 0,
            width: 640,
            height: 360,
            timestamp_us: 16_666,
            encode_time_ms: 1.0,
        };

        let received = pair.send_and_receive(&sample).unwrap();
        assert!(!received.is_empty(), "nenhum quadro H.264 entregue no loopback WebRTC");
        assert!(received[0].data.len() >= 10);
    }
}
