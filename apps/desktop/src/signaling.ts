import type { ClientMsg, ServerMsg } from "@neo/protocol";

export interface RoomConnectionOptions {
  serverUrl: string;
  roomCode: string;
  displayName: string;
  memberKey: string;
  ownerKey?: string | null;
  password?: string | null;
  onMessage: (msg: ServerMsg) => void;
  onStatusChange: (status: "connecting" | "connected" | "reconnecting" | "closed") => void;
}

function toWsUrl(httpUrl: string, roomCode: string): string {
  const clean = httpUrl.trim().replace(/\/+$/, "");
  const wsBase = clean.startsWith("https://")
    ? `wss://${clean.slice("https://".length)}`
    : clean.startsWith("http://")
      ? `ws://${clean.slice("http://".length)}`
      : clean;
  return `${wsBase}/ws/${roomCode.toLowerCase()}`;
}

/**
 * WebSocket #1 (WebView2): mantém presença na sala e troca sinais WebRTC do espectador.
 * Reconecta sozinho em quedas temporárias; o processo Rust (`neo-core`) usa seu próprio WS #2.
 */
export class RoomSignalingClient {
  private ws: WebSocket | null = null;
  private pingTimer: number | null = null;
  private reconnectTimer: number | null = null;
  private closedByUser = false;
  private fatalError = false;
  private attempt = 0;

  constructor(private readonly opts: RoomConnectionOptions) {}

  connect(): void {
    this.closedByUser = false;
    this.fatalError = false;
    this.openSocket();
  }

  send(msg: ClientMsg): void {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify(msg));
    }
  }

  close(): void {
    this.closedByUser = true;
    this.clearTimers();
    if (this.ws) {
      this.ws.close(1000, "Saindo da sala");
      this.ws = null;
    }
    this.opts.onStatusChange("closed");
  }

  private openSocket(): void {
    this.clearTimers();
    this.opts.onStatusChange(this.attempt === 0 ? "connecting" : "reconnecting");

    const url = toWsUrl(this.opts.serverUrl, this.opts.roomCode);
    const ws = new WebSocket(url);
    this.ws = ws;

    ws.addEventListener("open", () => {
      this.attempt = 0;
      const hello: ClientMsg = {
        t: "hello",
        name: this.opts.displayName,
        client: "native",
        member: this.opts.memberKey,
      };
      if (this.opts.ownerKey) hello.owner = this.opts.ownerKey;
      if (this.opts.password) hello.password = this.opts.password;
      ws.send(JSON.stringify(hello));

      this.pingTimer = window.setInterval(() => {
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ t: "ping" }));
        }
      }, 20_000);
    });

    ws.addEventListener("message", (ev) => {
      try {
        const msg = JSON.parse(String(ev.data)) as ServerMsg;
        if (msg.t === "welcome") {
          this.opts.onStatusChange("connected");
        } else if (msg.t === "error" && msg.fatal) {
          this.fatalError = true;
        }
        this.opts.onMessage(msg);
      } catch {
        // ignora payload malformado
      }
    });

    ws.addEventListener("close", () => {
      this.clearTimers();
      this.ws = null;
      if (this.closedByUser || this.fatalError) {
        this.opts.onStatusChange("closed");
        return;
      }
      this.attempt += 1;
      const delayMs = Math.min(10_000, 1000 * Math.pow(1.6, this.attempt - 1));
      this.opts.onStatusChange("reconnecting");
      this.reconnectTimer = window.setTimeout(() => this.openSocket(), delayMs);
    });
  }

  private clearTimers(): void {
    if (this.pingTimer !== null) {
      window.clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    if (this.reconnectTimer !== null) {
      window.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }
}
