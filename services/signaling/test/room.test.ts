import { describe, expect, it } from "vitest";
import type { ServerMsg } from "@neo/protocol";
import {
  RoomEngine,
  type RoomSocket,
  type RoomStorage,
  type SocketAttachment,
} from "../src/room.ts";

class MemoryStorage implements RoomStorage {
  private readonly map = new Map<string, unknown>();
  async get<T>(key: string): Promise<T | undefined> {
    return this.map.get(key) as T | undefined;
  }
  async put<T>(key: string, value: T): Promise<void> {
    this.map.set(key, value);
  }
  async delete(key: string): Promise<boolean> {
    return this.map.delete(key);
  }
}

class FakeSocket implements RoomSocket {
  public sent: ServerMsg[] = [];
  public closed = false;
  public closeCode?: number;
  private att: SocketAttachment | null = null;

  send(message: string): void {
    this.sent.push(JSON.parse(message) as ServerMsg);
  }
  close(code?: number): void {
    this.closed = true;
    this.closeCode = code;
  }
  serializeAttachment(value: SocketAttachment): void {
    this.att = structuredClone(value);
  }
  deserializeAttachment(): SocketAttachment | null {
    return this.att ? structuredClone(this.att) : null;
  }
}

describe("RoomEngine", () => {
  function setup() {
    const storage = new MemoryStorage();
    const sockets: FakeSocket[] = [];
    const engine = new RoomEngine(
      storage,
      () => sockets.filter((s) => !s.closed),
      () => [{ urls: ["stun:stun.cloudflare.com:3478"] }],
    );

    const connect = (ip = "10.0.0.1") => {
      const ws = new FakeSocket();
      ws.serializeAttachment(engine.createAttachment(ip));
      sockets.push(ws);
      return ws;
    };

    return { engine, connect };
  }

  it("handles owner claim, optional password, member grouping and signal routing", async () => {
    const { engine, connect } = setup();
    const ownerUi = connect("1.1.1.1");
    const ownerHost = connect("1.1.1.1");
    const viewer = connect("2.2.2.2");

    const ownerSecret = "0123456789abcdef0123456789abcdef";
    const memberKey = "aabbccdd11223344";

    // Dono cria a sala com senha
    await engine.onMessage(
      ownerUi,
      JSON.stringify({
        t: "hello",
        name: "Carlos",
        client: "native",
        owner: ownerSecret,
        password: "segredo",
        member: memberKey,
      }),
    );

    const welcomeOwner = ownerUi.sent[0];
    expect(welcomeOwner.t).toBe("welcome");
    if (welcomeOwner.t !== "welcome") throw new Error("expected welcome");
    expect(welcomeOwner.isOwner).toBe(true);
    expect(welcomeOwner.hasPassword).toBe(true);
    expect(welcomeOwner.ice?.[0].urls).toEqual(["stun:stun.cloudflare.com:3478"]);

    // 2ª conexão do mesmo dono (processo host Rust) entra com a mesma chave member e owner
    await engine.onMessage(
      ownerHost,
      JSON.stringify({
        t: "hello",
        name: "Carlos",
        client: "native",
        owner: ownerSecret,
        member: memberKey,
      }),
    );
    const welcomeHost = ownerHost.sent[0];
    expect(welcomeHost.t).toBe("welcome");
    if (welcomeHost.t !== "welcome") throw new Error("expected welcome");
    expect(welcomeHost.isOwner).toBe(true);
    expect(welcomeHost.peers).toHaveLength(1);
    expect(welcomeHost.peers[0].member).toBe(memberKey);

    // Espectador sem senha é barrado
    const badViewer = connect("3.3.3.3");
    await engine.onMessage(
      badViewer,
      JSON.stringify({ t: "hello", name: "Maria", client: "web" }),
    );
    expect(badViewer.closed).toBe(true);
    expect(badViewer.sent[0]).toMatchObject({ t: "error", fatal: true });

    // Espectador web (sem ownerKey) com senha correta entra normalmente
    await engine.onMessage(
      viewer,
      JSON.stringify({ t: "hello", name: "Maria", client: "web", password: "segredo" }),
    );
    const welcomeViewer = viewer.sent[0];
    expect(welcomeViewer.t).toBe("welcome");
    if (welcomeViewer.t !== "welcome") throw new Error("expected welcome");
    expect(welcomeViewer.isOwner).toBe(false);
    expect(welcomeViewer.peers).toHaveLength(2);

    // Host anuncia stream e espectador envia watch -> signal é roteado corretamente
    await engine.onMessage(
      ownerHost,
      JSON.stringify({
        t: "streams",
        streams: [
          {
            id: "main",
            title: "Cyberpunk 2077",
            kind: "window",
            audio: true,
            mic: true,
            codec: "h264",
            width: 1920,
            height: 1080,
            fps: 60,
          },
        ],
      }),
    );

    const peerUpdate = viewer.sent[viewer.sent.length - 1];
    expect(peerUpdate.t).toBe("peer");

    await engine.onMessage(
      viewer,
      JSON.stringify({
        t: "signal",
        to: welcomeHost.id,
        data: { type: "watch", stream: "main" },
      }),
    );

    const signalOnHost = ownerHost.sent[ownerHost.sent.length - 1];
    expect(signalOnHost).toEqual({
      t: "signal",
      from: welcomeViewer.id,
      data: { type: "watch", stream: "main" },
    });

    // Não-dono não pode mudar a senha
    await engine.onMessage(viewer, JSON.stringify({ t: "set_password", password: "hack" }));
    expect(viewer.sent[viewer.sent.length - 1]).toMatchObject({ t: "error" });

    // Dono remove a senha e todos recebem room_meta
    await engine.onMessage(ownerUi, JSON.stringify({ t: "set_password", password: null }));
    expect(viewer.sent[viewer.sent.length - 1]).toEqual({ t: "room_meta", hasPassword: false });

    // Ping/pong e saída
    await engine.onMessage(viewer, JSON.stringify({ t: "ping" }));
    expect(viewer.sent[viewer.sent.length - 1]).toEqual({ t: "pong" });

    engine.onClose(ownerHost);
    expect(viewer.sent[viewer.sent.length - 1]).toEqual({ t: "left", id: welcomeHost.id });
  });

  it("rate limits wrong password attempts per IP", async () => {
    const { engine, connect } = setup();
    const owner = connect("9.9.9.9");
    await engine.onMessage(
      owner,
      JSON.stringify({
        t: "hello",
        name: "Host",
        client: "native",
        owner: "abcdef0123456789abcdef0123456789",
        password: "correta",
      }),
    );

    for (let i = 0; i < 6; i++) {
      const attacker = connect("8.8.8.8");
      await engine.onMessage(
        attacker,
        JSON.stringify({ t: "hello", name: "X", client: "web", password: "errada" }),
      );
      expect(attacker.closed).toBe(true);
      if (i >= 4) {
        expect(attacker.sent[0]).toMatchObject({
          t: "error",
          fatal: true,
        });
        const msg = attacker.sent[0];
        if (msg.t === "error") {
          expect(msg.message).toContain("Muitas tentativas");
        }
      }
    }
  });
});
