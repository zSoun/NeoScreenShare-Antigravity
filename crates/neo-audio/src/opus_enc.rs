use anyhow::{anyhow, Result};
use opus::{Application, Bitrate, Channels, Decoder, Encoder};

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// 20 ms a 48 kHz = 960 amostras por canal.
pub const OPUS_FRAME_SAMPLES: usize = 960;
pub const OPUS_STEREO_FLOATS: usize = OPUS_FRAME_SAMPLES * 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrackKind {
    /// Áudio do programa/sistema (1ª trilha Opus).
    Program,
    /// Microfone do transmissor (2ª trilha Opus independente).
    Microphone,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub track: AudioTrackKind,
    pub data: Vec<u8>,
    pub timestamp_48k: u64,
    pub duration_samples: u32,
}

pub struct OpusEncoderWrapper {
    encoder: Encoder,
    scratch: Vec<u8>,
}

impl OpusEncoderWrapper {
    pub fn new(track: AudioTrackKind) -> Result<Self> {
        let (app, bitrate) = match track {
            AudioTrackKind::Program => (Application::Audio, 96_000),
            AudioTrackKind::Microphone => (Application::Voip, 48_000),
        };

        let mut encoder = Encoder::new(OPUS_SAMPLE_RATE, Channels::Stereo, app)
            .map_err(|e| anyhow!("falha ao iniciar encoder Opus: {e:?}"))?;
        let _ = encoder.set_bitrate(Bitrate::Bits(bitrate));
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(5);

        Ok(Self {
            encoder,
            scratch: vec![0u8; 4000],
        })
    }

    pub fn encode_stereo_20ms(&mut self, pcm_interleaved: &[f32]) -> Result<Vec<u8>> {
        if pcm_interleaved.len() != OPUS_STEREO_FLOATS {
            anyhow::bail!(
                "quadro PCM inválido: esperado {} floats (20ms stereo 48kHz), recebido {}",
                OPUS_STEREO_FLOATS,
                pcm_interleaved.len()
            );
        }
        let len = self
            .encoder
            .encode_float(pcm_interleaved, &mut self.scratch)
            .map_err(|e| anyhow!("falha ao codificar quadro Opus: {e:?}"))?;
        Ok(self.scratch[..len].to_vec())
    }
}

pub struct OpusDecoderWrapper {
    decoder: Decoder,
}

impl OpusDecoderWrapper {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo)
            .map_err(|e| anyhow!("falha ao iniciar decoder Opus: {e:?}"))?;
        Ok(Self { decoder })
    }

    pub fn decode_stereo_20ms(&mut self, packet: &[u8]) -> Result<Vec<f32>> {
        let mut pcm = vec![0.0f32; OPUS_STEREO_FLOATS];
        let samples_per_ch = self
            .decoder
            .decode_float(packet, &mut pcm, false)
            .map_err(|e| anyhow!("falha ao decodificar quadro Opus: {e:?}"))?;
        pcm.truncate(samples_per_ch * 2);
        Ok(pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_roundtrip_48khz_stereo_20ms() {
        let mut enc = OpusEncoderWrapper::new(AudioTrackKind::Program).unwrap();
        let mut dec = OpusDecoderWrapper::new().unwrap();

        let mut pcm = vec![0.0f32; OPUS_STEREO_FLOATS];
        for i in 0..OPUS_FRAME_SAMPLES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 0.4;
            pcm[i * 2] = s;
            pcm[i * 2 + 1] = s;
        }

        let encoded = enc.encode_stereo_20ms(&pcm).unwrap();
        assert!(!encoded.is_empty());
        let decoded = dec.decode_stereo_20ms(&encoded).unwrap();
        assert_eq!(decoded.len(), OPUS_STEREO_FLOATS);
    }
}
