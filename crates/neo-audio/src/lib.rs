pub mod capture;
pub mod mix;
pub mod opus_enc;
pub mod sessions;

pub use opus_enc::{
    AudioTrackKind, EncodedAudioPacket, OpusDecoderWrapper, OpusEncoderWrapper, OPUS_FRAME_SAMPLES,
    OPUS_SAMPLE_RATE, OPUS_STEREO_FLOATS,
};
pub use sessions::{
    list_active_audio_programs, list_input_devices, select_include_pids, AudioInputDevice,
    AudioProgram,
};

use anyhow::Result;
use capture::{ProcessLoopbackMode, WasapiPcmCapture};
use crossbeam_channel::{Receiver, Sender};
use mix::mix_stereo_buffers;
use serde::{Deserialize, Serialize};
use sessions::{list_active_audio_pids, snapshot_process_tree};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProgramAudioMode {
    None,
    /// Captura apenas a árvore de processos da janela escolhida.
    WindowProcess { pid: u32 },
    /// Captura todo o sistema excluindo sempre o próprio NeoScreenShare e os PIDs extras escolhidos.
    System { excluded_pids: Vec<u32> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioCaptureConfig {
    pub program: ProgramAudioMode,
    /// Microfone como 2ª trilha Opus independente (desligado por padrão).
    pub mic_enabled: bool,
    pub mic_device_id: Option<String>,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            program: ProgramAudioMode::None,
            mic_enabled: false,
            mic_device_id: None,
        }
    }
}

/// Sessão de captura de áudio com até 2 trilhas Opus independentes (Programa/Sistema + Microfone).
pub struct AudioSession {
    rx: Receiver<EncodedAudioPacket>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioSession {
    pub fn start(config: AudioCaptureConfig) -> Result<Self> {
        let (tx, rx) = crossbeam_channel::bounded(64);
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let self_pid = std::process::id();

        if !matches!(config.program, ProgramAudioMode::None) {
            let tx_p = tx.clone();
            let stop_p = stop.clone();
            let mode = config.program.clone();
            threads.push(std::thread::Builder::new().name("neo-audio-prog".into()).spawn(
                move || {
                    if let Err(e) = run_program_loop(mode, self_pid, tx_p, stop_p) {
                        warn!("thread de áudio do programa encerrada: {e}");
                    }
                },
            )?);
        }

        if config.mic_enabled {
            let tx_m = tx.clone();
            let stop_m = stop.clone();
            let mic_id = config.mic_device_id.clone();
            threads.push(std::thread::Builder::new().name("neo-audio-mic".into()).spawn(
                move || {
                    if let Err(e) = run_mic_loop(mic_id, tx_m, stop_m) {
                        warn!("thread de microfone encerrada: {e}");
                    }
                },
            )?);
        }

        Ok(Self { rx, stop, threads })
    }

    pub fn receiver(&self) -> &Receiver<EncodedAudioPacket> {
        &self.rx
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_program_loop(
    mode: ProgramAudioMode,
    self_pid: u32,
    tx: Sender<EncodedAudioPacket>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut encoder = OpusEncoderWrapper::new(AudioTrackKind::Program)?;
    let mut ts_48k: u64 = 0;

    match mode {
        ProgramAudioMode::None => Ok(()),
        ProgramAudioMode::WindowProcess { pid } => {
            let mut cap =
                WasapiPcmCapture::open_process_loopback(ProcessLoopbackMode::IncludeTree(pid))?;
            info!(pid, "captura de áudio WASAPI process loopback iniciada");
            let mut frame = vec![0.0f32; OPUS_STEREO_FLOATS];
            while !stop.load(Ordering::Relaxed) {
                let _ = cap.drain();
                while cap.pop_frame_or_silence(&mut frame) {
                    if let Ok(encoded) = encoder.encode_stereo_20ms(&frame) {
                        let _ = tx.try_send(EncodedAudioPacket {
                            track: AudioTrackKind::Program,
                            data: encoded,
                            timestamp_48k: ts_48k,
                            duration_samples: OPUS_FRAME_SAMPLES as u32,
                        });
                        ts_48k += OPUS_FRAME_SAMPLES as u64;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
        ProgramAudioMode::System { excluded_pids } if excluded_pids.is_empty() => {
            // 0 exclusões extras: apenas auto-exclusão do próprio NeoScreenShare (e filhos WebView2)
            let mut cap = WasapiPcmCapture::open_process_loopback(
                ProcessLoopbackMode::ExcludeTree(self_pid),
            )?;
            info!(
                self_pid,
                "captura de áudio do sistema iniciada com auto-exclusão do NeoScreenShare"
            );
            let mut frame = vec![0.0f32; OPUS_STEREO_FLOATS];
            while !stop.load(Ordering::Relaxed) {
                let _ = cap.drain();
                while cap.pop_frame_or_silence(&mut frame) {
                    if let Ok(encoded) = encoder.encode_stereo_20ms(&frame) {
                        let _ = tx.try_send(EncodedAudioPacket {
                            track: AudioTrackKind::Program,
                            data: encoded,
                            timestamp_48k: ts_48k,
                            duration_samples: OPUS_FRAME_SAMPLES as u32,
                        });
                        ts_48k += OPUS_FRAME_SAMPLES as u64;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
        ProgramAudioMode::System { excluded_pids } => {
            // 1+ exclusões extras (+ auto-exclusão): lógica inversa com INCLUDE_TARGET_PROCESS_TREE
            let mut excluded_roots = excluded_pids;
            excluded_roots.push(self_pid);

            let mut captures: HashMap<u32, WasapiPcmCapture> = HashMap::new();
            let mut last_refresh = Instant::now() - Duration::from_secs(10);
            let mut mixed = vec![0.0f32; OPUS_STEREO_FLOATS];
            let mut next_tick = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                // Atualiza a lista de processos com sessão de áudio a cada 2 segundos
                if last_refresh.elapsed() >= Duration::from_secs(2) {
                    last_refresh = Instant::now();
                    if let Ok(active_pids) = list_active_audio_pids() {
                        let tree = snapshot_process_tree();
                        let parents: HashMap<u32, u32> =
                            tree.iter().map(|(&p, &(pp, _))| (p, pp)).collect();
                        let desired: HashSet<u32> =
                            select_include_pids(&active_pids, &parents, &excluded_roots)
                                .into_iter()
                                .collect();

                        captures.retain(|pid, _| desired.contains(pid));
                        for pid in desired {
                            if !captures.contains_key(&pid) {
                                if let Ok(cap) = WasapiPcmCapture::open_process_loopback(
                                    ProcessLoopbackMode::IncludeTree(pid),
                                ) {
                                    captures.insert(pid, cap);
                                }
                            }
                        }
                    }
                }

                let now = Instant::now();
                if now < next_tick {
                    std::thread::sleep(next_tick - now);
                }
                next_tick += Duration::from_millis(20);
                if next_tick + Duration::from_millis(100) < Instant::now() {
                    next_tick = Instant::now();
                }

                let mut buffers: Vec<Vec<f32>> = Vec::with_capacity(captures.len());
                for cap in captures.values_mut() {
                    let _ = cap.drain();
                    let mut buf = vec![0.0f32; OPUS_STEREO_FLOATS];
                    if cap.pop_frame_or_silence(&mut buf) {
                        buffers.push(buf);
                    }
                }

                let slices: Vec<&[f32]> = buffers.iter().map(|b| b.as_slice()).collect();
                mix_stereo_buffers(&slices, &mut mixed);

                if let Ok(encoded) = encoder.encode_stereo_20ms(&mixed) {
                    let _ = tx.try_send(EncodedAudioPacket {
                        track: AudioTrackKind::Program,
                        data: encoded,
                        timestamp_48k: ts_48k,
                        duration_samples: OPUS_FRAME_SAMPLES as u32,
                    });
                    ts_48k += OPUS_FRAME_SAMPLES as u64;
                }
            }
            Ok(())
        }
    }
}

fn run_mic_loop(
    device_id: Option<String>,
    tx: Sender<EncodedAudioPacket>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut cap = WasapiPcmCapture::open_microphone(device_id.as_deref())?;
    let mut encoder = OpusEncoderWrapper::new(AudioTrackKind::Microphone)?;
    let mut frame = vec![0.0f32; OPUS_STEREO_FLOATS];
    let mut ts_48k: u64 = 0;

    info!("captura de microfone (2ª trilha Opus) iniciada");
    while !stop.load(Ordering::Relaxed) {
        let _ = cap.drain();
        while cap.pop_frame_or_silence(&mut frame) {
            if let Ok(encoded) = encoder.encode_stereo_20ms(&frame) {
                let _ = tx.try_send(EncodedAudioPacket {
                    track: AudioTrackKind::Microphone,
                    data: encoded,
                    timestamp_48k: ts_48k,
                    duration_samples: OPUS_FRAME_SAMPLES as u32,
                });
                ts_48k += OPUS_FRAME_SAMPLES as u64;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
