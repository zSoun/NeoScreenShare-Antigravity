import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { check, type Update } from "@tauri-apps/plugin-updater";
import type {
  AudioCaptureConfig,
  AudioOptions,
  CaptureSource,
  EncoderCapabilities,
  HostStartConfig,
  HostTelemetry,
  UploadBudgetFraction,
  UploadProbeResult,
} from "./types.ts";

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function listSources(includePreviews: boolean): Promise<CaptureSource[]> {
  if (!isTauriRuntime()) return [];
  return invoke<CaptureSource[]>("list_sources", { includePreviews });
}

export async function listAudioOptions(): Promise<AudioOptions> {
  if (!isTauriRuntime()) return { programs: [], microphones: [] };
  return invoke<AudioOptions>("list_audio_options");
}

export async function getEncoderCapabilities(): Promise<EncoderCapabilities> {
  if (!isTauriRuntime()) {
    return { has_hardware_h264: true, hardware_name: "Simulado", supports_temporal_svc: false };
  }
  return invoke<EncoderCapabilities>("get_encoder_capabilities");
}

export async function runUploadProbe(workerUrl: string): Promise<UploadProbeResult> {
  if (!isTauriRuntime()) {
    return {
      measured_bps: 20_000_000,
      baseline_rtt_ms: 14,
      peak_rtt_ms: 21,
      stopped_by_bufferbloat: false,
      fallback_used: false,
      warning: null,
    };
  }
  return invoke<UploadProbeResult>("run_probe", { workerUrl });
}

export async function startHostStream(config: HostStartConfig): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("start_host_stream", { config });
}

export async function switchHostSource(
  source: CaptureSource,
  audio: AudioCaptureConfig,
  showCursor: boolean,
): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("switch_host_source", { source, audio, showCursor });
}

export async function updateHostAudio(audio: AudioCaptureConfig): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("update_host_audio", { audio });
}

export async function setHostCursor(visible: boolean): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("set_host_cursor", { visible });
}

export async function updateHostUploadBudget(
  measuredUploadBps: number,
  fraction: UploadBudgetFraction,
): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("update_host_upload_budget", { measuredUploadBps, fraction });
}

export async function stopHostStream(): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("stop_host_stream");
}

export async function onHostState(
  cb: (telemetry: HostTelemetry) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) return () => {};
  return listen<HostTelemetry>("neo://host-state", (ev) => cb(ev.payload));
}

export async function checkForAppUpdate(): Promise<Update | null> {
  if (!isTauriRuntime()) return null;
  try {
    return await check();
  } catch {
    return null;
  }
}
