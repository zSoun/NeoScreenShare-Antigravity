use crate::ladder::{AdaptationLadder, QualityPreset};
use crate::uplink::{compute_upload_budget_bps, UploadBudgetFraction};
use anyhow::{anyhow, Result};
use crossbeam_channel::{Receiver, Sender};
use neo_audio::{AudioCaptureConfig, AudioSession};
use neo_capture::{CaptureEvent, CaptureSession, CaptureSource, D3d11Context, SourceKind};
use neo_encode::{
    probe_hardware_encoder, EncoderBackend, EncoderConfig, H264Encoder,
};
use neo_transport::{
    ClientMsg, PeerEvent, ServerMsg, SignalConfig, SignalData, SignalingClient, StreamInfo,
    StreamKind, TransportHub, VideoCodec,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStartConfig {
    pub worker_url: String,
    pub room_code: String,
    pub display_name: String,
    pub member_key: String,
    pub owner_key: Option<String>,
    pub password: Option<String>,
    pub source: CaptureSource,
    pub audio: AudioCaptureConfig,
    pub preset: QualityPreset,
    pub measured_upload_bps: u32,
    pub upload_fraction: UploadBudgetFraction,
    pub show_cursor: bool,
    /// Só permite encoder software (720p30) se o usuário aceitar explicitamente após o aviso.
    pub allow_software_fallback: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostTelemetry {
    pub live: bool,
    pub stream_id: String,
    pub source_title: String,
    pub backend_name: String,
    pub is_software: bool,
    pub supports_temporal_svc: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub upload_budget_kbps: u32,
    pub viewer_count: usize,
    pub paused_privacy: bool,
    pub degraded_by_network: bool,
    pub mic_enabled: bool,
    pub audio_enabled: bool,
    pub error: Option<String>,
}

pub enum HostCommand {
    SwitchSource {
        source: CaptureSource,
        audio: AudioCaptureConfig,
        show_cursor: bool,
    },
    SetCursorVisible(bool),
    UpdateAudio(AudioCaptureConfig),
    UpdateUploadBudget {
        measured_upload_bps: u32,
        fraction: UploadBudgetFraction,
    },
    Stop,
}

/// Handle controlável da sessão de host (rodando em thread dedicada com seu próprio WS independente).
pub struct HostSessionHandle {
    cmd_tx: Sender<HostCommand>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl HostSessionHandle {
    pub fn start(
        cfg: HostStartConfig,
        on_telemetry: Arc<dyn Fn(HostTelemetry) + Send + Sync>,
    ) -> Result<Self> {
        // Verifica hardware antes de iniciar: nunca cai silenciosamente para software
        let caps = probe_hardware_encoder()?;
        if !caps.has_hardware_h264 && !cfg.allow_software_fallback {
            return Err(anyhow!(
                "HARDWARE_ENCODER_UNAVAILABLE: Nenhum encoder H.264 de hardware (NVENC/AMF/QSV) encontrado nesta GPU."
            ));
        }

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let join = std::thread::Builder::new()
            .name("neo-host-session".into())
            .spawn(move || {
                if let Err(e) = run_host_session(cfg, cmd_rx, stop_bg, on_telemetry.clone()) {
                    warn!("sessão de host encerrada com erro: {e}");
                    on_telemetry(HostTelemetry {
                        live: false,
                        stream_id: "main".into(),
                        source_title: String::new(),
                        backend_name: String::new(),
                        is_software: false,
                        supports_temporal_svc: false,
                        width: 0,
                        height: 0,
                        fps: 0,
                        bitrate_kbps: 0,
                        upload_budget_kbps: 0,
                        viewer_count: 0,
                        paused_privacy: false,
                        degraded_by_network: false,
                        mic_enabled: false,
                        audio_enabled: false,
                        error: Some(e.to_string()),
                    });
                }
            })?;

        Ok(Self {
            cmd_tx,
            stop,
            join: Some(join),
        })
    }

    pub fn send_command(&self, cmd: HostCommand) -> Result<()> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| anyhow!("sessão de host já encerrada"))
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(HostCommand::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for HostSessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_host_session(
    mut cfg: HostStartConfig,
    cmd_rx: Receiver<HostCommand>,
    stop: Arc<AtomicBool>,
    on_telemetry: Arc<dyn Fn(HostTelemetry) + Send + Sync>,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let caps = probe_hardware_encoder()?;
    let is_software = !caps.has_hardware_h264;
    let backend = if is_software {
        // Modo software explícito limitado a 720p30 para não travar a CPU
        cfg.preset.max_width = cfg.preset.max_width.min(1280);
        cfg.preset.max_height = cfg.preset.max_height.min(720);
        cfg.preset.target_fps = 30;
        EncoderBackend::Software
    } else {
        EncoderBackend::Hardware
    };

    let d3d = if is_software {
        D3d11Context::new_hardware().or_else(|_| D3d11Context::new_warp())?
    } else {
        D3d11Context::new_hardware()?
    };

    // 1. Abre WebSocket independente do host compartilhando a chave `member`
    let mut signal = rt.block_on(SignalingClient::connect(SignalConfig {
        worker_http_url: cfg.worker_url.clone(),
        room_code: cfg.room_code.clone(),
        display_name: cfg.display_name.clone(),
        member_key: cfg.member_key.clone(),
        owner_key: cfg.owner_key.clone(),
        password: cfg.password.clone(),
    }))?;

    // Aguarda `welcome` (recebe servidores STUN da sala)
    let stun_urls = rt.block_on(async {
        let timeout = tokio::time::sleep(Duration::from_secs(6));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                _ = &mut timeout => anyhow::bail!("timeout aguardando welcome do servidor de sinalização"),
                Some(msg) = signal.rx.recv() => match msg {
                    ServerMsg::Welcome { ice, .. } => {
                        let urls: Vec<String> = ice
                            .unwrap_or_default()
                            .into_iter()
                            .flat_map(|s| s.urls.as_vec())
                            .filter(|u| u.starts_with("stun:"))
                            .collect();
                        return Ok(urls);
                    }
                    ServerMsg::Error { message, fatal: Some(true) } => {
                        anyhow::bail!("erro da sala: {message}");
                    }
                    _ => {}
                }
            }
        }
    })?;

    // 2. Inicializa escada, orçamento de upload, captura GPU, áudio WASAPI e encoder H.264 único
    let preset_max_bps = cfg.preset.effective_max_bitrate_bps();
    let mut upload_budget_bps =
        compute_upload_budget_bps(cfg.measured_upload_bps, cfg.upload_fraction, preset_max_bps);
    let mut ladder = AdaptationLadder::new(cfg.preset, Instant::now());
    let init_rung = ladder.current_rung();

    let mut encoder = H264Encoder::new(
        d3d.clone(),
        EncoderConfig {
            width: init_rung.width,
            height: init_rung.height,
            fps: init_rung.fps,
            bitrate_bps: ladder.current_bitrate_bps().min(upload_budget_bps),
            backend,
            try_temporal_svc: !is_software,
        },
    )?;

    let mut hub = TransportHub::bind(
        &stun_urls,
        preset_max_bps,
        upload_budget_bps,
        encoder.supports_temporal_svc(),
    )?;

    let mut capture = CaptureSession::start(d3d.clone(), cfg.source.clone(), cfg.show_cursor)?;
    let mut audio = AudioSession::start(cfg.audio.clone()).ok();

    let stream_id = "main".to_string();
    let mut paused_privacy = false;

    let announce_stream = |sig: &SignalingClient,
                           source: &CaptureSource,
                           audio_cfg: &AudioCaptureConfig,
                           w: u32,
                           h: u32,
                           fps: u32,
                           paused: bool| {
        let info = StreamInfo {
            id: "main".into(),
            title: source.title.clone(),
            kind: match source.kind {
                SourceKind::Screen => StreamKind::Screen,
                SourceKind::Window => StreamKind::Window,
            },
            audio: !matches!(audio_cfg.program, neo_audio::ProgramAudioMode::None),
            mic: Some(audio_cfg.mic_enabled),
            codec: Some(VideoCodec::H264),
            width: w,
            height: h,
            fps: Some(fps),
            paused: Some(paused),
        };
        sig.send(ClientMsg::Streams {
            streams: vec![info],
        });
    };

    announce_stream(
        &signal,
        &cfg.source,
        &cfg.audio,
        init_rung.width,
        init_rung.height,
        init_rung.fps,
        false,
    );

    info!(
        source = %cfg.source.title,
        backend = %encoder.backend_name(),
        "Transmissão ao vivo iniciada"
    );

    let mut last_frame_sent = Instant::now() - Duration::from_secs(1);
    let mut last_bwe_eval = Instant::now();
    let mut last_telemetry = Instant::now() - Duration::from_secs(1);
    let mut last_periodic_idr = Instant::now();
    let mut needs_periodic_idr = false;

    while !stop.load(Ordering::Relaxed) {
        // A. Processa comandos da UI (troca de fonte ao vivo, cursor, áudio, orçamento, stop)
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostCommand::Stop => {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                HostCommand::SetCursorVisible(v) => {
                    cfg.show_cursor = v;
                    capture.set_cursor_visible(v);
                }
                HostCommand::UpdateAudio(new_audio) => {
                    cfg.audio = new_audio;
                    if let Some(mut a) = audio.take() {
                        a.stop();
                    }
                    audio = AudioSession::start(cfg.audio.clone()).ok();
                    let r = ladder.current_rung();
                    announce_stream(&signal, &cfg.source, &cfg.audio, r.width, r.height, r.fps, paused_privacy);
                }
                HostCommand::UpdateUploadBudget {
                    measured_upload_bps,
                    fraction,
                } => {
                    cfg.measured_upload_bps = measured_upload_bps;
                    cfg.upload_fraction = fraction;
                    upload_budget_bps = compute_upload_budget_bps(
                        measured_upload_bps,
                        fraction,
                        preset_max_bps,
                    );
                    hub.set_upload_budget_bps(upload_budget_bps);
                }
                HostCommand::SwitchSource {
                    source,
                    audio: new_audio,
                    show_cursor,
                } => {
                    info!(new_source = %source.title, "Trocando fonte ao vivo sem sair da sala");
                    if let Ok(new_cap) = CaptureSession::start(d3d.clone(), source.clone(), show_cursor) {
                        capture = new_cap;
                        cfg.source = source;
                        cfg.show_cursor = show_cursor;
                        paused_privacy = false;
                        encoder.force_keyframe();
                    }
                    cfg.audio = new_audio;
                    if let Some(mut a) = audio.take() {
                        a.stop();
                    }
                    audio = AudioSession::start(cfg.audio.clone()).ok();
                    let r = ladder.current_rung();
                    announce_stream(&signal, &cfg.source, &cfg.audio, r.width, r.height, r.fps, false);
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // B. Processa mensagens do WebSocket de sinalização (welcome após reconexão, watch, answer, candidate, stop, left)
        while let Ok(msg) = signal.rx.try_recv() {
            match msg {
                ServerMsg::Welcome { .. } => {
                    info!("WebSocket do host reconectado; reanunciando stream na sala");
                    let r = ladder.current_rung();
                    announce_stream(
                        &signal,
                        &cfg.source,
                        &cfg.audio,
                        r.width,
                        r.height,
                        r.fps,
                        paused_privacy,
                    );
                }
                ServerMsg::Signal { from, data } => match data {
                    SignalData::Watch { stream } if stream == stream_id => {
                        match hub.add_viewer(from.clone()) {
                            Ok(sdp) => {
                                signal.send(ClientMsg::Signal {
                                    to: from,
                                    data: SignalData::Offer {
                                        stream: stream_id.clone(),
                                        sdp,
                                    },
                                });
                                encoder.force_keyframe();
                            }
                            Err(e) => warn!("falha ao criar oferta para espectador: {e}"),
                        }
                    }
                    SignalData::Answer { sdp, .. } => {
                        let _ = hub.accept_answer(&from, &sdp);
                        encoder.force_keyframe();
                    }
                    SignalData::Candidate { candidate, .. } => {
                        let _ = hub.add_remote_candidate(&from, &candidate);
                    }
                    SignalData::Stop { .. } => {
                        hub.remove_viewer(&from);
                    }
                    _ => {}
                },
                ServerMsg::Left { id } => {
                    hub.remove_viewer(&id);
                }
                _ => {}
            }
        }

        // C. Envia pacotes de áudio Opus pendentes (programa + microfone)
        if let Some(aud) = &audio {
            while let Ok(pkt) = aud.receiver().try_recv() {
                hub.broadcast_audio(pkt.track, &pkt.data, pkt.timestamp_48k);
            }
        }

        // D. Captura próximo quadro GPU respeitando o FPS atual da escada adaptativa
        let rung = ladder.current_rung();
        let min_frame_interval = Duration::from_micros(1_000_000 / rung.fps.max(1) as u64);

        if let Some(ev) = capture.next_event(Duration::from_millis(4)) {
            match ev {
                CaptureEvent::PausedPrivacy => {
                    paused_privacy = true;
                    announce_stream(&signal, &cfg.source, &cfg.audio, rung.width, rung.height, rung.fps, true);
                }
                CaptureEvent::ResumedFromPrivacy => {
                    paused_privacy = false;
                    encoder.force_keyframe();
                    announce_stream(&signal, &cfg.source, &cfg.audio, rung.width, rung.height, rung.fps, false);
                }
                CaptureEvent::Frame(frame) => {
                    if last_frame_sent.elapsed() >= min_frame_interval {
                        last_frame_sent = Instant::now();
                        if needs_periodic_idr
                            && last_periodic_idr.elapsed() >= Duration::from_millis(1400)
                        {
                            encoder.force_keyframe();
                            last_periodic_idr = Instant::now();
                        }

                        if hub.viewer_count() > 0 {
                            if let Ok(encoded_list) =
                                encoder.encode_bgra_texture(&frame.texture, frame.timestamp_us)
                            {
                                for enc_frame in encoded_list {
                                    let events = hub.broadcast_video(&enc_frame);
                                    for (_peer_id, pe) in events {
                                        if matches!(pe, PeerEvent::KeyframeRequested) {
                                            encoder.force_keyframe();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // E. Poll UDP / RTCP / Pacer do str0m
        for (_peer_id, pe) in hub.poll() {
            if matches!(pe, PeerEvent::KeyframeRequested) {
                encoder.force_keyframe();
            }
        }

        // F. Avalia controle de banda + escada adaptativa a cada 250 ms
        if last_bwe_eval.elapsed() >= Duration::from_millis(250) {
            let now = Instant::now();
            last_bwe_eval = now;
            let decision = hub.bwe.evaluate();
            needs_periodic_idr = decision.needs_periodic_keyframes;

            let weak_changes = hub.apply_bandwidth_decision(&decision);
            for (peer_id, is_weak) in weak_changes {
                signal.send(ClientMsg::Signal {
                    to: peer_id,
                    data: SignalData::Status {
                        stream: stream_id.clone(),
                        weak_connection: Some(is_weak),
                        paused: Some(paused_privacy),
                    },
                });
            }

            let ladder_dec =
                ladder.update(decision.encoder_target_bps, decision.congestion_signal, now);
            if ladder_dec.resolution_changed {
                info!(
                    width = ladder_dec.rung.width,
                    height = ladder_dec.rung.height,
                    fps = ladder_dec.rung.fps,
                    bitrate_kbps = ladder_dec.bitrate_bps / 1000,
                    "Escada adaptativa alterou resolução; reconfigurando encoder + keyframe"
                );
                if let Ok(new_enc) = H264Encoder::new(
                    d3d.clone(),
                    EncoderConfig {
                        width: ladder_dec.rung.width,
                        height: ladder_dec.rung.height,
                        fps: ladder_dec.rung.fps,
                        bitrate_bps: ladder_dec.bitrate_bps,
                        backend,
                        try_temporal_svc: !is_software,
                    },
                ) {
                    encoder = new_enc;
                    encoder.force_keyframe();
                    announce_stream(
                        &signal,
                        &cfg.source,
                        &cfg.audio,
                        ladder_dec.rung.width,
                        ladder_dec.rung.height,
                        ladder_dec.rung.fps,
                        paused_privacy,
                    );
                }
            } else {
                encoder.set_bitrate(ladder_dec.bitrate_bps);
            }
        }

        // G. Emite telemetria enxuta para a UI (~2 Hz)
        if last_telemetry.elapsed() >= Duration::from_millis(500) {
            last_telemetry = Instant::now();
            let cur_rung = ladder.current_rung();
            let degraded = cur_rung.height < cfg.preset.max_height.min(1080)
                || cur_rung.fps < cfg.preset.target_fps
                || ladder.current_bitrate_bps() < (preset_max_bps * 7) / 10;

            on_telemetry(HostTelemetry {
                live: true,
                stream_id: stream_id.clone(),
                source_title: cfg.source.title.clone(),
                backend_name: encoder.backend_name().to_string(),
                is_software,
                supports_temporal_svc: encoder.supports_temporal_svc(),
                width: cur_rung.width,
                height: cur_rung.height,
                fps: cur_rung.fps,
                bitrate_kbps: ladder.current_bitrate_bps() / 1000,
                upload_budget_kbps: upload_budget_bps / 1000,
                viewer_count: hub.viewer_count(),
                paused_privacy,
                degraded_by_network: degraded,
                mic_enabled: cfg.audio.mic_enabled,
                audio_enabled: !matches!(cfg.audio.program, neo_audio::ProgramAudioMode::None),
                error: None,
            });
        }
    }

    // Limpa anúncio da stream ao sair
    signal.send(ClientMsg::Streams { streams: vec![] });
    if let Some(mut a) = audio {
        a.stop();
    }
    signal.close();

    on_telemetry(HostTelemetry {
        live: false,
        stream_id,
        source_title: String::new(),
        backend_name: String::new(),
        is_software: false,
        supports_temporal_svc: false,
        width: 0,
        height: 0,
        fps: 0,
        bitrate_kbps: 0,
        upload_budget_kbps: 0,
        viewer_count: 0,
        paused_privacy: false,
        degraded_by_network: false,
        mic_enabled: false,
        audio_enabled: false,
        error: None,
    });
    Ok(())
}
