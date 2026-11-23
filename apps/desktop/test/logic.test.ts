import { describe, expect, it } from "vitest";
import type { PeerInfo } from "@neo/protocol";
import {
  decideInitialAutoWatch,
  detectNewlyStartedStreams,
  effectiveBudgetBps,
  isUploadProbeCacheValid,
  PROBE_CACHE_TTL_MS,
  validateRoomInput,
} from "../src/logic.ts";

const makeStream = (id: string, title: string) => ({
  id,
  title,
  kind: "window" as const,
  audio: true,
  mic: false,
  codec: "h264" as const,
  width: 1920,
  height: 1080,
  fps: 60,
});

describe("desktop UI pure logic", () => {
  it("validates room input and always returns clear Portuguese error messages", () => {
    expect(validateRoomInput("").error).toContain("Digite o código");
    expect(validateRoomInput("Sala da Bia").error).toContain("Código inválido");
    expect(validateRoomInput("ab").code).toBeNull();
    expect(validateRoomInput("https://neoscreenshare.vctx64.workers.dev/r/Jogo99")).toEqual({
      code: "jogo99",
      error: null,
    });
  });

  it("auto-watches on join ONLY when there is exactly 1 active stream from another person", () => {
    const myMember = "aaaa1111";

    // Nenhuma stream -> null
    expect(decideInitialAutoWatch([], myMember)).toBeNull();

    // Apenas minha própria stream (mesmo member) -> null
    const onlyMine: PeerInfo[] = [
      { id: "p1", name: "Eu", client: "native", member: myMember, streams: [makeStream("main", "Jogo")] },
    ];
    expect(decideInitialAutoWatch(onlyMine, myMember)).toBeNull();

    // Exatamente 1 stream de outra pessoa -> auto-abre
    const oneOther: PeerInfo[] = [
      ...onlyMine,
      { id: "p2", name: "Bia", client: "native", member: "bbbb2222", streams: [makeStream("main", "Valorant")] },
    ];
    const picked = decideInitialAutoWatch(oneOther, myMember);
    expect(picked?.peerId).toBe("p2");
    expect(picked?.stream.title).toBe("Valorant");

    // 2 streams de outras pessoas -> não escolhe sozinho
    const twoOthers: PeerInfo[] = [
      ...oneOther,
      { id: "p3", name: "Gui", client: "native", member: "cccc3333", streams: [makeStream("main", "CS2")] },
    ];
    expect(decideInitialAutoWatch(twoOthers, myMember)).toBeNull();
  });

  it("detects newly started streams for toast notification without auto-opening", () => {
    const myMember = "aaaa1111";
    const before: PeerInfo[] = [
      { id: "p2", name: "Bia", client: "native", member: "bbbb2222", streams: [] },
    ];
    const after: PeerInfo[] = [
      { id: "p2", name: "Bia", client: "native", member: "bbbb2222", streams: [makeStream("main", "Hollow Knight")] },
    ];

    const started = detectNewlyStartedStreams(before, after, myMember);
    expect(started).toHaveLength(1);
    expect(started[0].peerName).toBe("Bia");
    expect(started[0].stream.title).toBe("Hollow Knight");
  });

  it("validates upload probe cache TTL per server and computes upload budget fractions", () => {
    const now = 10_000_000;
    const valid = {
      serverUrl: "https://neoscreenshare.vctx64.workers.dev",
      measuredBps: 20_000_000,
      baselineRttMs: 12,
      stoppedByBufferbloat: false,
      measuredAt: now - 1000,
    };
    expect(isUploadProbeCacheValid(valid, valid.serverUrl, now)).toBe(true);
    expect(isUploadProbeCacheValid(valid, "https://outro.workers.dev", now)).toBe(false);
    expect(isUploadProbeCacheValid(valid, valid.serverUrl, now + PROBE_CACHE_TTL_MS + 1)).toBe(false);

    expect(effectiveBudgetBps(20_000_000, "low", 8_000_000)).toBe(5_000_000);
    expect(effectiveBudgetBps(20_000_000, "half", 8_000_000)).toBe(10_000_000);
    expect(effectiveBudgetBps(20_000_000, "high", 8_000_000)).toBe(15_000_000);
    expect(effectiveBudgetBps(20_000_000, "unlimited", 8_000_000)).toBe(8_000_000);
  });
});
