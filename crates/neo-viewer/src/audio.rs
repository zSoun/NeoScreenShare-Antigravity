use anyhow::{Context, Result};
use neo_audio::OpusDecoderWrapper;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Saída de áudio WASAPI (48 kHz Stereo float32) com decodificador Opus integrado para testes em `neo-cli`.
pub struct WasapiAudioPlayer {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    decoder: OpusDecoderWrapper,
    volume: f32,
}

impl WasapiAudioPlayer {
    pub fn open_default() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 2 * 4,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };

            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &wfx, None)
                .context("IAudioClient::Initialize (render WASAPI) falhou")?;

            let buffer_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;

            Ok(Self {
                client,
                render,
                buffer_frames,
                decoder: OpusDecoderWrapper::new()?,
                volume: 1.0,
            })
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    pub fn push_opus_packet(&mut self, packet: &[u8]) -> Result<()> {
        let pcm = self.decoder.decode_stereo_20ms(packet)?;
        let frames = (pcm.len() / 2) as u32;
        if frames == 0 {
            return Ok(());
        }

        unsafe {
            let padding = self.client.GetCurrentPadding()?;
            let available = self.buffer_frames.saturating_sub(padding);
            if available < frames {
                return Ok(());
            }
            let dst_ptr = self.render.GetBuffer(frames)?;
            let dst = std::slice::from_raw_parts_mut(dst_ptr as *mut f32, pcm.len());
            for (d, &s) in dst.iter_mut().zip(pcm.iter()) {
                *d = s * self.volume;
            }
            self.render.ReleaseBuffer(frames, 0)?;
        }
        Ok(())
    }
}

impl Drop for WasapiAudioPlayer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
