import {
  extractRoomCode,
  personOf,
  type PeerInfo,
} from "@neo/protocol";
import type {
  CachedUploadProbe,
  RemoteStreamRef,
  UploadBudgetFraction,
} from "./types.ts";

export const PROBE_CACHE_TTL_MS = 3 * 24 * 60 * 60 * 1000; // 3 dias

export function validateRoomInput(raw: string): { code: string | null; error: string | null } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return {
      code: null,
      error: "Digite o código ou cole o link da sala (4 a 16 letras/números), ou clique em Criar sala.",
    };
  }
  const code = extractRoomCode(trimmed);
  if (!code) {
    return {
      code: null,
      error: "Código inválido. Use de 4 a 16 letras ou números, sem espaços (ex.: sala42).",
    };
  }
  return { code, error: null };
}

/** Lista todas as transmissões ativas de outras pessoas na sala (exclui as do próprio usuário). */
export function listOtherStreams(
  peers: readonly PeerInfo[],
  myMemberKey: string,
): RemoteStreamRef[] {
  const out: RemoteStreamRef[] = [];
  for (const peer of peers) {
    const pk = personOf(peer);
    if (pk === myMemberKey) continue;
    for (const stream of peer.streams) {
      out.push({
        peerId: peer.id,
        peerName: peer.name,
        personKey: pk,
        stream,
      });
    }
  }
  return out;
}

/**
 * Regra de abertura automática:
 * Só abre automaticamente ao entrar na sala quando houver EXATAMENTE 1 transmissão ativa de outra pessoa.
 */
export function decideInitialAutoWatch(
  peers: readonly PeerInfo[],
  myMemberKey: string,
): RemoteStreamRef | null {
  const others = listOtherStreams(peers, myMemberKey);
  return others.length === 1 ? others[0] : null;
}

/**
 * Detecta transmissões recém-iniciadas enquanto o usuário já está na sala.
 * Essas transmissões nunca abrem sozinhas: geram aviso "Fulano está ao vivo" com botão Assistir.
 */
export function detectNewlyStartedStreams(
  prevPeers: readonly PeerInfo[],
  nextPeers: readonly PeerInfo[],
  myMemberKey: string,
): RemoteStreamRef[] {
  const prevKeys = new Set(
    listOtherStreams(prevPeers, myMemberKey).map((s) => `${s.peerId}:${s.stream.id}`),
  );
  return listOtherStreams(nextPeers, myMemberKey).filter(
    (s) => !prevKeys.has(`${s.peerId}:${s.stream.id}`),
  );
}

export function isUploadProbeCacheValid(
  cache: CachedUploadProbe | null,
  serverUrl: string,
  now = Date.now(),
): boolean {
  if (!cache) return false;
  if (cache.serverUrl !== serverUrl) return false;
  return now - cache.measuredAt < PROBE_CACHE_TTL_MS;
}

export function fractionMultiplier(fraction: UploadBudgetFraction): number | null {
  switch (fraction) {
    case "low":
      return 0.25;
    case "half":
      return 0.5;
    case "high":
      return 0.75;
    case "unlimited":
      return null;
  }
}

export function fractionLabel(fraction: UploadBudgetFraction): string {
  switch (fraction) {
    case "low":
      return "Pouco (25%)";
    case "half":
      return "Metade (50% — Padrão)";
    case "high":
      return "Quase toda (75%)";
    case "unlimited":
      return "Sem limite (só preset + TWCC)";
  }
}

export function formatMbps(bps: number): string {
  return `${(bps / 1_000_000).toFixed(1).replace(".", ",")} Mbps`;
}

export function effectiveBudgetBps(
  measuredBps: number,
  fraction: UploadBudgetFraction,
  presetMaxBps: number,
): number {
  const mult = fractionMultiplier(fraction);
  if (mult === null) return presetMaxBps;
  return Math.max(400_000, Math.round(measuredBps * mult));
}
