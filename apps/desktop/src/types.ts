import type { StreamInfo } from "@neo/protocol";

export type UploadBudgetFraction = "low" | "half" | "high" | "unlimited";

export interface ScreenRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export interface CaptureSource {
  id: string;
  kind: "screen" | "window";
  title: string;
  handle: number;
  pid?: number | null;
  width: number;
  height: number;
  primary: boolean;
  rect: ScreenRect;
  preview_jpeg?: string;
}

export interface AudioProgram {
  pid: number;
  name: string;
  exe: string;
}

export interface AudioInputDevice {
  id: string;
  name: string;
  is_default: boolean;
}

export interface AudioOptions {
  programs: AudioProgram[];
  microphones: AudioInputDevice[];
}

export type ProgramAudioMode =
  | { mode: "none" }
  | { mode: "window_process"; pid: number }
  | { mode: "system"; excluded_pids: number[] };

export interface AudioCaptureConfig {
  program: ProgramAudioMode;
  mic_enabled: boolean;
  mic_device_id: string | null;
}

export interface QualityPreset {
  base_bitrate_60fps_bps: number;
  target_fps: number;
  max_width: number;
  max_height: number;
}

export interface UploadProbeResult {
  measured_bps: number;
  baseline_rtt_ms: number;
  peak_rtt_ms: number;
  stopped_by_bufferbloat: boolean;
  fallback_used: boolean;
  warning?: string | null;
}

export interface CachedUploadProbe {
  serverUrl: string;
  measuredBps: number;
  baselineRttMs: number;
  stoppedByBufferbloat: boolean;
  measuredAt: number;
}

export interface EncoderCapabilities {
  has_hardware_h264: boolean;
  hardware_name?: string | null;
  supports_temporal_svc: boolean;
}

export interface HostStartConfig {
  worker_url: string;
  room_code: string;
  display_name: string;
  member_key: string;
  owner_key: string | null;
  password: string | null;
  source: CaptureSource;
  audio: AudioCaptureConfig;
  preset: QualityPreset;
  measured_upload_bps: number;
  upload_fraction: UploadBudgetFraction;
  show_cursor: boolean;
  allow_software_fallback: boolean;
}

export interface HostTelemetry {
  live: boolean;
  stream_id: string;
  source_title: string;
  backend_name: string;
  is_software: boolean;
  supports_temporal_svc: boolean;
  width: number;
  height: number;
  fps: number;
  bitrate_kbps: number;
  upload_budget_kbps: number;
  viewer_count: number;
  paused_privacy: boolean;
  degraded_by_network: boolean;
  mic_enabled: boolean;
  audio_enabled: boolean;
  error?: string | null;
}

export interface RemoteStreamRef {
  peerId: string;
  peerName: string;
  personKey: string;
  stream: StreamInfo;
}
