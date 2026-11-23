import type { CachedUploadProbe, UploadBudgetFraction } from "./types.ts";

export const DEFAULT_WORKER_URL = "https://neoscreenshare.vctx64.workers.dev";

const KEY_NAME = "neo:name";
const KEY_MEMBER = "neo:member";
const KEY_OWNERS = "neo:owners";
const KEY_SERVER = "neo:server";
const KEY_UPLOAD_FRACTION = "neo:uploadFraction";
const KEY_MANUAL_UPLOAD_MBPS = "neo:manualUploadMbps";
const KEY_UPLOAD_PROBE = "neo:uploadProbe";

function randomHex(byteLen: number): string {
  const bytes = new Uint8Array(byteLen);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export function getDisplayName(): string {
  return localStorage.getItem(KEY_NAME) ?? "";
}

export function setDisplayName(name: string): void {
  localStorage.setItem(KEY_NAME, name.trim().slice(0, 32));
}

export function getOrCreateMemberKey(): string {
  let key = localStorage.getItem(KEY_MEMBER);
  if (!key || !/^[0-9a-f]{8,32}$/.test(key)) {
    key = randomHex(8);
    localStorage.setItem(KEY_MEMBER, key);
  }
  return key;
}

export function getServerUrl(): string {
  return localStorage.getItem(KEY_SERVER) || DEFAULT_WORKER_URL;
}

export function setServerUrl(url: string): void {
  const clean = url.trim().replace(/\/+$/, "");
  if (clean) localStorage.setItem(KEY_SERVER, clean);
}

export function getRoomOwnerKey(roomCode: string): string | null {
  try {
    const map = JSON.parse(localStorage.getItem(KEY_OWNERS) ?? "{}") as Record<string, string>;
    return map[roomCode.toLowerCase()] ?? null;
  } catch {
    return null;
  }
}

export function createRoomOwnerKey(roomCode: string): string {
  const key = randomHex(16);
  try {
    const map = JSON.parse(localStorage.getItem(KEY_OWNERS) ?? "{}") as Record<string, string>;
    map[roomCode.toLowerCase()] = key;
    localStorage.setItem(KEY_OWNERS, JSON.stringify(map));
  } catch {
    // ignore storage errors
  }
  return key;
}

export function getUploadFraction(): UploadBudgetFraction {
  const raw = localStorage.getItem(KEY_UPLOAD_FRACTION);
  if (raw === "low" || raw === "half" || raw === "high" || raw === "unlimited") {
    return raw;
  }
  return "half";
}

export function setUploadFraction(fraction: UploadBudgetFraction): void {
  localStorage.setItem(KEY_UPLOAD_FRACTION, fraction);
}

export function getManualUploadMbps(): number | null {
  const raw = localStorage.getItem(KEY_MANUAL_UPLOAD_MBPS);
  if (!raw) return null;
  const parsed = Number.parseFloat(raw);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
}

export function setManualUploadMbps(mbps: number | null): void {
  if (mbps === null || !Number.isFinite(mbps) || mbps <= 0) {
    localStorage.removeItem(KEY_MANUAL_UPLOAD_MBPS);
  } else {
    localStorage.setItem(KEY_MANUAL_UPLOAD_MBPS, String(mbps));
  }
}

export function getCachedUploadProbe(): CachedUploadProbe | null {
  try {
    const raw = localStorage.getItem(KEY_UPLOAD_PROBE);
    if (!raw) return null;
    return JSON.parse(raw) as CachedUploadProbe;
  } catch {
    return null;
  }
}

export function setCachedUploadProbe(probe: CachedUploadProbe): void {
  localStorage.setItem(KEY_UPLOAD_PROBE, JSON.stringify(probe));
}
