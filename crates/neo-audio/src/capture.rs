use crate::mix::convert_to_stereo_48k;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::core::{implement, IUnknown, Interface, HSTRING};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, eCapture, eConsole, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VT_BLOB;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLoopbackMode {
    IncludeTree(u32),
    ExcludeTree(u32),
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationWaiter {
    state: Arc<(Mutex<Option<Result<IAudioClient>>>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationWaiter_Impl {
    fn ActivateCompleted(
        &self,
        op: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let res = (|| -> Result<IAudioClient> {
            let op = op
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ActivateCompleted com op nulo"))?;
            let mut hr = windows::core::HRESULT(0);
            let mut iface: Option<IUnknown> = None;
            unsafe {
                op.GetActivateResult(&mut hr, &mut iface)?;
            }
            hr.ok().context("ActivateAudioInterfaceAsync falhou")?;
            let unknown = iface.context("ActivateAudioInterfaceAsync retornou interface nula")?;
            let client: IAudioClient = unknown.cast()?;
            Ok(client)
        })();

        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap();
        *guard = Some(res);
        cv.notify_all();
        Ok(())
    }
}

/// Captura PCM estéreo 48 kHz float32 de um loopback de processo WASAPI ou microfone.
pub struct WasapiPcmCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    channels: u16,
    sample_rate: u32,
    pending: VecDeque<f32>,
}

impl WasapiPcmCapture {
    /// Abre captura WASAPI Process Loopback (Windows 10 21H2+ / Windows 11).
    pub fn open_process_loopback(mode: ProcessLoopbackMode) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let (target_pid, loopback_mode) = match mode {
                ProcessLoopbackMode::IncludeTree(pid) => {
                    (pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)
                }
                ProcessLoopbackMode::ExcludeTree(pid) => {
                    (pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)
                }
            };

            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: target_pid,
                        ProcessLoopbackMode: loopback_mode,
                    },
                },
            };

            let prop = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                                pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                                    as *mut u8,
                            },
                        },
                    }),
                },
            };

            let state = Arc::new((Mutex::new(None), Condvar::new()));
            let handler: IActivateAudioInterfaceCompletionHandler =
                ActivationWaiter { state: state.clone() }.into();

            let _op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&prop),
                &handler,
            )
            .context("ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK) falhou")?;

            let client = {
                let (lock, cv) = &*state;
                let mut guard = lock.lock().unwrap();
                while guard.is_none() {
                    let (g, timeout) = cv
                        .wait_timeout(guard, Duration::from_secs(3))
                        .unwrap();
                    guard = g;
                    if timeout.timed_out() && guard.is_none() {
                        anyhow::bail!("timeout ao ativar WASAPI process loopback");
                    }
                }
                guard.take().unwrap()?
            };

            // Formato alvo direto: 48 kHz, 2 canais, float32 IEEE
            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 2 * 4,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };

            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            // Buffer de 100 ms em unidades de 100 ns
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &wfx, None)
                .context("IAudioClient::Initialize (process loopback) falhou")?;

            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;

            Ok(Self {
                client,
                capture,
                channels: 2,
                sample_rate: 48_000,
                pending: VecDeque::with_capacity(960 * 8),
            })
        }
    }

    /// Abre captura do microfone (padrão ou por ID de dispositivo).
    pub fn open_microphone(device_id: Option<&str>) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            let device = match device_id {
                Some(id) if !id.is_empty() => enumerator.GetDevice(&HSTRING::from(id))?,
                _ => enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?,
            };

            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_ptr = client.GetMixFormat()?;
            let mix = *mix_ptr;
            let channels = mix.nChannels;
            let sample_rate = mix.nSamplesPerSec;

            // Solicita autoconversão para 48 kHz float32 stereo sempre que possível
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

            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000,
                0,
                &wfx,
                None,
            );

            let (actual_ch, actual_rate) = if init_res.is_ok() {
                (2, 48_000)
            } else {
                client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_ptr, None)
                    .context("IAudioClient::Initialize (microfone) falhou")?;
                (channels, sample_rate)
            };

            CoTaskMemFree(Some(mix_ptr as *const _));

            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;

            Ok(Self {
                client,
                capture,
                channels: actual_ch,
                sample_rate: actual_rate,
                pending: VecDeque::with_capacity(960 * 8),
            })
        }
    }

    /// Drena todos os pacotes WASAPI pendentes para a fila interna em 48 kHz estéreo float32.
    pub fn drain(&mut self) -> Result<()> {
        unsafe {
            let mut converted = Vec::new();
            loop {
                let packet_len = self.capture.GetNextPacketSize()?;
                if packet_len == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )?;

                let frames = num_frames as usize;
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;

                if silent || data_ptr.is_null() {
                    let out_frames = if self.sample_rate == 48_000 {
                        frames
                    } else {
                        ((frames as f64) * 48_000.0 / (self.sample_rate as f64)).round() as usize
                    };
                    self.pending.extend(std::iter::repeat_n(0.0f32, out_frames * 2));
                } else {
                    let total_floats = frames * (self.channels as usize);
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, total_floats);
                    converted.clear();
                    convert_to_stereo_48k(slice, self.channels, self.sample_rate, &mut converted);
                    self.pending.extend(converted.iter().copied());
                }

                self.capture.ReleaseBuffer(num_frames)?;
            }

            // Mantém no máximo 200 ms acumulados para nunca crescer a latência
            let max_floats = 48_000 * 2 / 5;
            if self.pending.len() > max_floats {
                let excess = self.pending.len() - max_floats;
                self.pending.drain(..excess);
            }
            Ok(())
        }
    }

    /// Retira exatamente `count` floats (ex.: 1920 para 20ms stereo) ou preenche com silêncio se não houver.
    pub fn pop_frame_or_silence(&mut self, out: &mut [f32]) -> bool {
        if self.pending.len() < out.len() {
            out.fill(0.0);
            return false;
        }
        for slot in out.iter_mut() {
            *slot = self.pending.pop_front().unwrap_or(0.0);
        }
        true
    }
}

impl Drop for WasapiPcmCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub fn stop_flag_new() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

pub fn should_stop(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}
