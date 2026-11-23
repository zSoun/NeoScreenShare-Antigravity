import { describe, expect, it } from "vitest";
import {
  extractRoomCode,
  generateRoomCode,
  groupParticipants,
  isValidRoomCode,
  personOf,
  sanitizeName,
  type PeerInfo,
} from "../src/index.ts";

describe("@neo/protocol", () => {
  it("normalizes room codes and /r/ links", () => {
    expect(extractRoomCode("ABCD12")).toBe("abcd12");
    expect(extractRoomCode("https://neoscreenshare.vctx64.workers.dev/r/Sala01")).toBe("sala01");
    expect(extractRoomCode("/r/game99?foo=1")).toBe("game99");
    expect(extractRoomCode("")).toBeNull();
    expect(extractRoomCode("ab")).toBeNull();
    expect(extractRoomCode("Sala da Bia")).toBeNull();
    expect(extractRoomCode("12345678901234567")).toBeNull();
    expect(isValidRoomCode(generateRoomCode(6))).toBe(true);
  });

  it("sanitizes participant names", () => {
    expect(sanitizeName("   João   Silva  ")).toBe("João Silva");
    expect(sanitizeName("   ")).toBe("Convidado");
    expect(sanitizeName("a".repeat(50)).length).toBe(32);
  });

  it("groups multiple connections sharing a member key into one participant", () => {
    const peers: PeerInfo[] = [
      { id: "p1", name: "Ana", client: "native", member: "a1b2c3d4", streams: [] },
      {
        id: "p2",
        name: "Ana",
        client: "native",
        member: "a1b2c3d4",
        streams: [
          {
            id: "s1",
            title: "Elden Ring",
            kind: "window",
            audio: true,
            mic: false,
            codec: "h264",
            width: 1920,
            height: 1080,
            fps: 60,
          },
        ],
      },
      { id: "p3", name: "Bruno", client: "web", streams: [] },
    ];

    expect(personOf(peers[0])).toBe("a1b2c3d4");
    expect(personOf(peers[2])).toBe("p3");

    const grouped = groupParticipants(peers);
    expect(grouped).toHaveLength(2);
    expect(grouped[0].name).toBe("Ana");
    expect(grouped[0].peerIds).toEqual(["p1", "p2"]);
    expect(grouped[0].streams).toHaveLength(1);
    expect(grouped[0].streams[0].peerId).toBe("p2");
    expect(grouped[1].name).toBe("Bruno");
  });
});
