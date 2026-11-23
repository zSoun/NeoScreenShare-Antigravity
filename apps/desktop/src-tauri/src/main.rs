#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use neo_audio::{
    list_active_audio_programs, list_input_devices, AudioCaptureConfig, AudioInputDevice,
    AudioProgram,
};
use neo_capture::{capture_preview_jpeg, list_all_sources, CaptureSource};
use neo_core::{
    run_upload_probe, HostCommand, HostSessionHandle, HostStartConfig, HostTelemetry,
    UploadBudgetFraction, UploadProbeResult,
};
use neo_encode::{probe_hardware_encoder, EncoderCapabilities};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

struct AppState {
    host: Mutex<Option<HostSessionHandle>>,
}

#[derive(Debug, Serialize)]
struct AudioOptions {
    programs: Vec<AudioProgram>,
    microphones: Vec<AudioInputDevice>,
}

#[tauri::command]
fn list_sources(include_previews: bool) -> Result<Vec<CaptureSource>, String> {
    let mut sources = list_all_sources(Some(std::process::id())).map_err(|e| e.to_string())?;
    if include_previews {
        for src in &mut sources {
            if let Ok(jpeg) = capture_preview_jpeg(src, 320, 62) {
                src.preview_jpeg = Some(jpeg);
            }
        }
    }
    Ok(sources)
}

#[tauri::command]
fn list_audio_options() -> Result<AudioOptions, String> {
    let programs = list_active_audio_programs(std::process::id()).unwrap_or_default();
    let microphones = list_input_devices().unwrap_or_default();
    Ok(AudioOptions {
        programs,
        microphones,
    })
}

#[tauri::command]
fn get_encoder_capabilities() -> Result<EncoderCapabilities, String> {
    probe_hardware_encoder().map_err(|e| e.to_string())
}

#[tauri::command]
async fn run_probe(worker_url: String) -> Result<UploadProbeResult, String> {
    Ok(run_upload_probe(&worker_url).await)
}

#[tauri::command]
fn start_host_stream(
    app: AppHandle,
    state: State<'_, AppState>,
    config: HostStartConfig,
) -> Result<(), String> {
    let mut guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    if let Some(mut existing) = guard.take() {
        existing.stop();
    }

    let app_clone = app.clone();
    let on_telemetry: Arc<dyn Fn(HostTelemetry) + Send + Sync> = Arc::new(move |telemetry| {
        let _ = app_clone.emit("neo://host-state", telemetry);
    });

    let handle = HostSessionHandle::start(config, on_telemetry).map_err(|e| e.to_string())?;
    *guard = Some(handle);
    Ok(())
}

#[tauri::command]
fn switch_host_source(
    state: State<'_, AppState>,
    source: CaptureSource,
    audio: AudioCaptureConfig,
    show_cursor: bool,
) -> Result<(), String> {
    let guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    let Some(host) = guard.as_ref() else {
        return Err("Nenhuma transmissão ativa para trocar fonte.".into());
    };
    host.send_command(HostCommand::SwitchSource {
        source,
        audio,
        show_cursor,
    })
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn update_host_audio(state: State<'_, AppState>, audio: AudioCaptureConfig) -> Result<(), String> {
    let guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    if let Some(host) = guard.as_ref() {
        host.send_command(HostCommand::UpdateAudio(audio))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn set_host_cursor(state: State<'_, AppState>, visible: bool) -> Result<(), String> {
    let guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    if let Some(host) = guard.as_ref() {
        host.send_command(HostCommand::SetCursorVisible(visible))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn update_host_upload_budget(
    state: State<'_, AppState>,
    measured_upload_bps: u32,
    fraction: UploadBudgetFraction,
) -> Result<(), String> {
    let guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    if let Some(host) = guard.as_ref() {
        host.send_command(HostCommand::UpdateUploadBudget {
            measured_upload_bps,
            fraction,
        })
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn stop_host_stream(state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.host.lock().map_err(|_| "erro de lock interno")?;
    if let Some(mut host) = guard.take() {
        host.stop();
    }
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppState {
            host: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            list_sources,
            list_audio_options,
            get_encoder_capabilities,
            run_probe,
            start_host_stream,
            switch_host_source,
            update_host_audio,
            set_host_cursor,
            update_host_upload_budget,
            stop_host_stream,
        ])
        .run(tauri::generate_context!())
        .expect("erro ao iniciar NeoScreenShare");
}
