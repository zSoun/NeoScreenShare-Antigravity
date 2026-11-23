import { describe, expect, it } from "vitest";
import { isNewerVersion, pickInstaller } from "../src/update.ts";

describe("update helpers", () => {
  it("compares semantic versions properly", () => {
    expect(isNewerVersion("0.3.0", "0.2.3")).toBe(true);
    expect(isNewerVersion("v0.10.0", "0.9.9")).toBe(true);
    expect(isNewerVersion("0.3.0", "0.3.0")).toBe(false);
    expect(isNewerVersion("0.2.9", "0.3.0")).toBe(false);
    expect(isNewerVersion("1.0.0-beta.1", "0.9.9")).toBe(true);
  });

  it("picks the NSIS setup executable first", () => {
    const picked = pickInstaller([
      { name: "latest.json" },
      { name: "NeoScreenShare_0.3.0_x64-setup.exe.sig" },
      { name: "NeoScreenShare_0.3.0_x64-setup.exe" },
      { name: "NeoScreenShare_0.3.0_x64.msi" },
    ]);
    expect(picked?.name).toBe("NeoScreenShare_0.3.0_x64-setup.exe");
  });
});
