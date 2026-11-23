import { describe, expect, it } from "vitest";
import { PasswordRateLimiter } from "../src/ratelimit.ts";

describe("PasswordRateLimiter", () => {
  it("blocks an IP after max attempts within the window and resets after expiry", () => {
    const rl = new PasswordRateLimiter(3, 60_000);
    const t0 = 1_000_000;

    expect(rl.isBlocked("1.2.3.4", t0)).toBe(false);
    expect(rl.recordFailure("1.2.3.4", t0 + 100)).toBe(false);
    expect(rl.recordFailure("1.2.3.4", t0 + 200)).toBe(false);
    expect(rl.recordFailure("1.2.3.4", t0 + 300)).toBe(true);
    expect(rl.isBlocked("1.2.3.4", t0 + 400)).toBe(true);
    expect(rl.isBlocked("5.6.7.8", t0 + 400)).toBe(false);

    // Após 61 segundos a janela expira
    expect(rl.isBlocked("1.2.3.4", t0 + 61_000)).toBe(false);
  });
});
