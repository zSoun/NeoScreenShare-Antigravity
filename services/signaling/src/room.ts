import {
  MAX_PEERS,
  MAX_TITLE,
  MEMBER_RE,
  OWNER_KEY_RE,
  sanitizeName,
  type ClientKind,
  type ClientMsg,
  type IceServer,
  type PeerInfo,
  type ServerMsg,
  type StreamInfo,
} from "@neo/protocol";
import { buildIceServers, type IceEnv } from "./ice.ts";
import { PasswordRateLimiter } from "./ratelimit.ts";

export interface SocketAttachment {
  id: string;
  ip: string;
  joined: boolean;
  name: string;
  client: ClientKind;
  member?: string;
  isOwner: boolean;
  streams: StreamInfo[];
}

export interface RoomSocket {
  send(message: string): void;
  close(code?: number, reason?: string): void;
  serializeAttachment(value: SocketAttachment): void;
  deserializeAttachment(): SocketAttachment | null;
}

export interface RoomStorage {
  get<T>(key: string): Promise<T | undefined>;
  put<T>(key: string, value: T): Promise<void>;
  delete(key: string): Promise<boolean>;
}

const KEY_SALT = "room_salt";
const KEY_OWNER_HASH = "owner_hash";
const KEY_PASSWORD_HASH = "password_hash";
const MAX_STREAMS_PER_PEER = 4;

async function sha256Hex(input: string): Promise<string> {
  const bytes = new TextEncoder().encode(input);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

function constantTimeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }
  return diff === 0;
}

function randomHex(byteLen: number): string {
  const buf = new Uint8Array(byteLen);
  crypto.getRandomValues(buf);
  return Array.from(buf, (b) => b.toString(16).padStart(2, "0")).join("");
}

function toPeerInfo(att: SocketAttachment): PeerInfo {
  const peer: PeerInfo = {
    id: att.id,
    name: att.name,
    client: att.client,
    streams: att.streams,
  };
  if (att.member) peer.member = att.member;
  return peer;
}

function sanitizeStreams(raw: StreamInfo[]): StreamInfo[] {
  const out: StreamInfo[] = [];
  for (const s of raw.slice(0, MAX_STREAMS_PER_PEER)) {
    if (!s || typeof s.id !== "string" || !s.id.trim()) continue;
    const kind = s.kind === "window" ? "window" : "screen";
    out.push({
      id: s.id.trim().slice(0, 32),
      title: String(s.title ?? "Tela").trim().slice(0, MAX_TITLE) || "Tela",
      kind,
      audio: Boolean(s.audio),
      mic: Boolean(s.mic),
      codec: "h264",
      width: Math.max(0, Math.min(7680, Math.trunc(Number(s.width) || 0))),
      height: Math.max(0, Math.min(4320, Math.trunc(Number(s.height) || 0))),
      fps: s.fps ? Math.max(1, Math.min(240, Math.trunc(Number(s.fps)))) : undefined,
      paused: Boolean(s.paused),
    });
  }
  return out;
}

function sendMsg(ws: RoomSocket, msg: ServerMsg): void {
  try {
    ws.send(JSON.stringify(msg));
  } catch {
    // Socket já fechado; limpeza ocorre no evento de close.
  }
}

/**
 * Núcleo da sala desacoplado do runtime do Cloudflare para permitir testes unitários completos.
 */
export class RoomEngine {
  private readonly rateLimiter = new PasswordRateLimiter(5, 60_000);

  constructor(
    private readonly storage: RoomStorage,
    private readonly getSockets: () => RoomSocket[],
    private readonly iceServers: () => IceServer[],
  ) {}

  createAttachment(ip: string): SocketAttachment {
    return {
      id: randomHex(8),
      ip,
      joined: false,
      name: "Convidado",
      client: "native",
      isOwner: false,
      streams: [],
    };
  }

  private async getOrCreateSalt(): Promise<string> {
    let salt = await this.storage.get<string>(KEY_SALT);
    if (!salt) {
      salt = randomHex(16);
      await this.storage.put(KEY_SALT, salt);
    }
    return salt;
  }

  private async hashSecret(secret: string): Promise<string> {
    const salt = await this.getOrCreateSalt();
    return sha256Hex(`${salt}:${secret}`);
  }

  async onMessage(ws: RoomSocket, raw: string): Promise<void> {
    const att = ws.deserializeAttachment();
    if (!att) return;

    let msg: ClientMsg;
    try {
      msg = JSON.parse(raw) as ClientMsg;
    } catch {
      sendMsg(ws, { t: "error", message: "Mensagem JSON inválida." });
      return;
    }

    if (!msg || typeof msg.t !== "string") {
      sendMsg(ws, { t: "error", message: "Tipo de mensagem ausente." });
      return;
    }

    if (msg.t === "ping") {
      sendMsg(ws, { t: "pong" });
      return;
    }

    if (msg.t === "hello") {
      await this.handleHello(ws, att, msg);
      return;
    }

    if (!att.joined) {
      sendMsg(ws, { t: "error", message: "Envie 'hello' antes de interagir na sala." });
      return;
    }

    switch (msg.t) {
      case "streams": {
        att.streams = sanitizeStreams(Array.isArray(msg.streams) ? msg.streams : []);
        ws.serializeAttachment(att);
        this.broadcast({ t: "peer", peer: toPeerInfo(att) }, att.id);
        break;
      }
      case "signal": {
        if (!msg.to || typeof msg.to !== "string" || !msg.data || typeof msg.data.type !== "string") {
          sendMsg(ws, { t: "error", message: "Sinalização WebRTC inválida." });
          return;
        }
        const target = this.findJoinedSocket(msg.to);
        if (!target) {
          sendMsg(ws, { t: "error", message: "Participante de destino não encontrado na sala." });
          return;
        }
        sendMsg(target, { t: "signal", from: att.id, data: msg.data });
        break;
      }
      case "set_password": {
        if (!att.isOwner) {
          sendMsg(ws, { t: "error", message: "Apenas o dono da sala pode alterar a senha." });
          return;
        }
        const cleanPwd = typeof msg.password === "string" ? msg.password.trim() : "";
        if (cleanPwd.length > 0) {
          const hash = await this.hashSecret(`pwd:${cleanPwd}`);
          await this.storage.put(KEY_PASSWORD_HASH, hash);
          this.broadcast({ t: "room_meta", hasPassword: true });
        } else {
          await this.storage.delete(KEY_PASSWORD_HASH);
          this.broadcast({ t: "room_meta", hasPassword: false });
        }
        break;
      }
      default:
        sendMsg(ws, { t: "error", message: "Comando não suportado." });
    }
  }

  onClose(ws: RoomSocket): void {
    const att = ws.deserializeAttachment();
    if (!att || !att.joined) return;
    att.joined = false;
    ws.serializeAttachment(att);
    this.broadcast({ t: "left", id: att.id }, att.id);
  }

  private async handleHello(
    ws: RoomSocket,
    att: SocketAttachment,
    msg: Extract<ClientMsg, { t: "hello" }>,
  ): Promise<void> {
    if (att.joined) return;

    const activeSockets = this.getSockets().filter((s) => s.deserializeAttachment()?.joined);
    if (activeSockets.length >= MAX_PEERS) {
      sendMsg(ws, {
        t: "error",
        message: "A sala atingiu o limite de conexões simultâneas.",
        fatal: true,
      });
      ws.close(1008, "Sala cheia");
      return;
    }

    const client: ClientKind =
      msg.client === "web" || msg.client === "sfu" ? msg.client : "native";

    // Verifica prova de dono (apenas clientes com chave owner válida; espectadores web nunca precisam)
    let storedOwnerHash = await this.storage.get<string>(KEY_OWNER_HASH);
    let isOwner = false;
    const ownerCandidate = typeof msg.owner === "string" ? msg.owner.trim() : "";

    if (ownerCandidate && OWNER_KEY_RE.test(ownerCandidate)) {
      const providedHash = await this.hashSecret(`owner:${ownerCandidate}`);
      if (!storedOwnerHash) {
        // Primeiro app com chave de dono reivindica a sala
        storedOwnerHash = providedHash;
        await this.storage.put(KEY_OWNER_HASH, providedHash);
        isOwner = true;
      } else if (constantTimeEqual(storedOwnerHash, providedHash)) {
        isOwner = true;
      }
    }

    // Se o dono enviou uma senha inicial no hello, grava/atualiza a senha da sala
    let storedPwdHash = await this.storage.get<string>(KEY_PASSWORD_HASH);
    const providedPwd = typeof msg.password === "string" ? msg.password.trim() : "";

    if (isOwner && typeof msg.password === "string") {
      if (providedPwd.length > 0) {
        storedPwdHash = await this.hashSecret(`pwd:${providedPwd}`);
        await this.storage.put(KEY_PASSWORD_HASH, storedPwdHash);
      } else {
        storedPwdHash = undefined;
        await this.storage.delete(KEY_PASSWORD_HASH);
      }
    } else if (storedPwdHash && !isOwner) {
      // Verifica rate limit por IP antes de checar a senha
      if (this.rateLimiter.isBlocked(att.ip)) {
        sendMsg(ws, {
          t: "error",
          message: "Muitas tentativas de senha incorreta. Aguarde um minuto.",
          fatal: true,
        });
        ws.close(1008, "Limite de tentativas");
        return;
      }

      const providedPwdHash = providedPwd ? await this.hashSecret(`pwd:${providedPwd}`) : "";
      if (!providedPwd || !constantTimeEqual(storedPwdHash, providedPwdHash)) {
        const blocked = this.rateLimiter.recordFailure(att.ip);
        sendMsg(ws, {
          t: "error",
          message: blocked
            ? "Muitas tentativas de senha incorreta. Aguarde um minuto."
            : providedPwd
              ? "Senha da sala incorreta."
              : "Esta sala exige senha.",
          fatal: true,
        });
        ws.close(1008, "Senha inválida");
        return;
      }
      this.rateLimiter.clear(att.ip);
    }

    const memberCandidate = typeof msg.member === "string" ? msg.member.trim() : "";
    att.joined = true;
    att.name = sanitizeName(msg.name ?? "");
    att.client = client;
    att.isOwner = isOwner;
    att.member = MEMBER_RE.test(memberCandidate) ? memberCandidate : undefined;
    att.streams = [];
    ws.serializeAttachment(att);

    const peers = activeSockets
      .map((s) => s.deserializeAttachment())
      .filter((a): a is SocketAttachment => Boolean(a && a.joined && a.id !== att.id))
      .map(toPeerInfo);

    sendMsg(ws, {
      t: "welcome",
      id: att.id,
      peers,
      ice: this.iceServers(),
      hasPassword: Boolean(storedPwdHash),
      isOwner,
    });

    this.broadcast({ t: "peer", peer: toPeerInfo(att) }, att.id);
  }

  private findJoinedSocket(peerId: string): RoomSocket | undefined {
    return this.getSockets().find((s) => {
      const a = s.deserializeAttachment();
      return Boolean(a && a.joined && a.id === peerId);
    });
  }

  private broadcast(msg: ServerMsg, excludePeerId?: string): void {
    const serialized = JSON.stringify(msg);
    for (const socket of this.getSockets()) {
      const a = socket.deserializeAttachment();
      if (!a || !a.joined) continue;
      if (excludePeerId && a.id === excludePeerId) continue;
      try {
        socket.send(serialized);
      } catch {
        // Ignora socket fechado
      }
    }
  }
}

export interface SignalingEnv extends IceEnv {
  ROOMS: DurableObjectNamespace;
  GITHUB_REPO?: string;
  UPDATE_REPO?: string;
  GITHUB_TOKEN?: string;
}

/**
 * Durable Object com WebSocket Hibernation API (uma instância por código de sala).
 */
export class Room implements DurableObject {
  private readonly engine: RoomEngine;

  constructor(
    private readonly ctx: DurableObjectState,
    private readonly env: SignalingEnv,
  ) {
    this.engine = new RoomEngine(
      {
        get: <T>(k: string) => this.ctx.storage.get<T>(k),
        put: <T>(k: string, v: T) => this.ctx.storage.put<T>(k, v),
        delete: (k: string) => this.ctx.storage.delete(k),
      },
      () => this.ctx.getWebSockets() as unknown as RoomSocket[],
      () => buildIceServers(this.env),
    );
  }

  async fetch(req: Request): Promise<Response> {
    if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Esperada conexão WebSocket.", { status: 426 });
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    const ip = req.headers.get("CF-Connecting-IP") ?? "unknown";

    this.ctx.acceptWebSocket(server);
    server.serializeAttachment(this.engine.createAttachment(ip));

    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const text = typeof message === "string" ? message : new TextDecoder().decode(message);
    await this.engine.onMessage(ws as unknown as RoomSocket, text);
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    this.engine.onClose(ws as unknown as RoomSocket);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.engine.onClose(ws as unknown as RoomSocket);
  }
}
