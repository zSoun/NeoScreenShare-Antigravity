import type { IceServer } from "@neo/protocol";

export interface IceEnv {
  STUN_URLS?: string;
}

const DEFAULT_STUN: readonly string[] = [
  "stun:stun.cloudflare.com:3478",
  "stun:stun.l.google.com:19302",
];

/** Retorna apenas servidores STUN (P2P direto, sem TURN nem servidor de mídia). */
export function buildIceServers(env: IceEnv): IceServer[] {
  const custom = (env.STUN_URLS ?? "")
    .split(",")
    .map((u) => u.trim())
    .filter((u) => u.startsWith("stun:"));
  const urls = custom.length > 0 ? custom : [...DEFAULT_STUN];
  return [{ urls }];
}
