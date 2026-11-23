// Protocolo de sinalização de salas do NeoScreenShare.
// Espelhado em crates/neo-transport/src/protocol.rs — manter ambos sincronizados.

export type ClientKind = "native" | "web" | "sfu";
export type StreamKind = "screen" | "window";
export type VideoCodec = "h264";

export interface StreamInfo {
  id: string;
  title: string;
  kind: StreamKind;
  audio: boolean;
  /** Microfone do transmissor ativo como 2ª trilha Opus independente. */
  mic?: boolean;
  codec?: VideoCodec | null;
  width: number;
  height: number;
  fps?: number;
  /** Verdadeiro quando o fallback DXGI pausou a captura por privacidade (Alt-Tab). */
  paused?: boolean;
}

export interface IceServer {
  urls: string | string[];
  username?: string;
  credential?: string;
}

export interface PeerInfo {
  id: string;
  name: string;
  client: ClientKind;
  streams: StreamInfo[];
  /** Conexões da mesma pessoa (UI/espectador e host Rust) compartilham esta chave. */
  member?: string;
}

export type ClientMsg =
  | {
      t: "hello";
      name: string;
      client: ClientKind;
      password?: string;
      /** Chave secreta do dono da sala (guardada no app instalado). */
      owner?: string;
      /** Chave compartilhada entre conexões da mesma pessoa. */
      member?: string;
    }
  | { t: "streams"; streams: StreamInfo[] }
  | { t: "signal"; to: string; data: SignalData }
  | { t: "set_password"; password: string | null }
  | { t: "ping" };

export type ServerMsg =
  | {
      t: "welcome";
      id: string;
      peers: PeerInfo[];
      ice?: IceServer[];
      hasPassword?: boolean;
      isOwner?: boolean;
    }
  | { t: "peer"; peer: PeerInfo }
  | { t: "left"; id: string }
  | { t: "signal"; from: string; data: SignalData }
  | { t: "room_meta"; hasPassword: boolean }
  | { t: "error"; message: string; fatal?: boolean }
  | { t: "pong" };

export type SignalData =
  | { type: "watch"; stream: string }
  | { type: "offer"; stream: string; sdp: string }
  | { type: "answer"; stream: string; sdp: string }
  | { type: "candidate"; stream: string; candidate: string; sdpMid?: string | null }
  | { type: "stop"; stream: string }
  | { type: "status"; stream: string; weakConnection?: boolean; paused?: boolean };

export interface ParticipantSummary {
  personKey: string;
  name: string;
  client: ClientKind;
  peerIds: string[];
  streams: Array<{ peerId: string; stream: StreamInfo }>;
}

/** Limite de conexões WebSocket por sala (cada pessoa pode usar até 2: sala/viewer + host). */
export const MAX_PEERS = 30;
export const MAX_NAME = 32;
export const MAX_TITLE = 80;
export const ROOM_CODE_RE = /^[a-z0-9]{4,16}$/;
export const MEMBER_RE = /^[0-9a-f]{8,32}$/;
export const OWNER_KEY_RE = /^[0-9a-f]{16,64}$/;

/** Normaliza um código ou link `/r/<código>` para o código canônico em minúsculas. */
export function extractRoomCode(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const urlMatch = trimmed.match(/\/r\/([a-zA-Z0-9]+)(?:[/?#]|$)/);
  const candidate = (urlMatch ? urlMatch[1] : trimmed).toLowerCase();
  return ROOM_CODE_RE.test(candidate) ? candidate : null;
}

export function isValidRoomCode(code: string): boolean {
  return ROOM_CODE_RE.test(code.toLowerCase());
}

export function sanitizeName(raw: string): string {
  const cleaned = raw.replace(/\s+/g, " ").trim().slice(0, MAX_NAME);
  return cleaned || "Convidado";
}

/** Identifica a pessoa dona de uma conexão (`member` ou o próprio `id`). */
export function personOf(p: Pick<PeerInfo, "id" | "member">): string {
  return p.member ?? p.id;
}

/** Agrupa conexões de uma mesma pessoa (ex.: WebView2 + host Rust) em um único participante. */
export function groupParticipants(peers: readonly PeerInfo[]): ParticipantSummary[] {
  const byPerson = new Map<string, ParticipantSummary>();

  for (const peer of peers) {
    const key = personOf(peer);
    let entry = byPerson.get(key);
    if (!entry) {
      entry = {
        personKey: key,
        name: peer.name,
        client: peer.client,
        peerIds: [],
        streams: [],
      };
      byPerson.set(key, entry);
    }
    entry.peerIds.push(peer.id);
    // Prefere o nome mais recente não-genérico e marca como native se qualquer conexão for native
    if (peer.client === "native") entry.client = "native";
    if (peer.name && peer.name !== "Convidado") entry.name = peer.name;
    for (const stream of peer.streams) {
      entry.streams.push({ peerId: peer.id, stream });
    }
  }

  return Array.from(byPerson.values());
}

/** Gera código aleatório legível (sem letras ambíguas como 0/o/1/l). */
export function generateRoomCode(length = 6): string {
  const alphabet = "abcdefghjkmnpqrstuvwxyz23456789";
  const bytes = new Uint8Array(length);
  crypto.getRandomValues(bytes);
  let out = "";
  for (let i = 0; i < length; i++) {
    out += alphabet[bytes[i] % alphabet.length];
  }
  return out;
}
