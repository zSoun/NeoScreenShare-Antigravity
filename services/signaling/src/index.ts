import { ROOM_CODE_RE } from "@neo/protocol";
import { handleProbe } from "./probe.ts";
import { Room, type SignalingEnv } from "./room.ts";
import { handleDownload, handleUpdate } from "./update.ts";

export { Room };

function roomLandingPage(code: string): Response {
  const html = `<!doctype html>
<html lang="pt-BR">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>NeoScreenShare — Sala ${code}</title>
<body style="font:16px/1.6 system-ui,sans-serif;background:#0f1013;color:#edf0f5;margin:0;padding:12vh 20px">
  <main style="max-width:520px;margin:auto;background:#171a21;border:1px solid #282d38;border-radius:14px;padding:28px">
    <h1 style="margin:0 0 8px;font-size:22px">NeoScreenShare</h1>
    <p style="margin:0 0 18px;color:#a5b0c2">
      Sala <strong style="color:#fff;font-family:monospace;font-size:18px">${code}</strong>
    </p>
    <p style="margin:0 0 22px;color:#c7d0df">
      Para assistir ou transmitir nesta sala, abra o aplicativo <strong>NeoScreenShare</strong> no Windows e digite o código acima.
    </p>
    <a href="/api/download" style="display:inline-block;background:#00c896;color:#081410;text-decoration:none;font-weight:600;padding:11px 18px;border-radius:9px">
      Baixar aplicativo para Windows
    </a>
  </main>
</body>
</html>`;
  return new Response(html, {
    headers: { "Content-Type": "text/html; charset=utf-8", "Cache-Control": "no-store" },
  });
}

export default {
  async fetch(req: Request, env: SignalingEnv): Promise<Response> {
    const url = new URL(req.url);
    const path = url.pathname;

    if (path === "/api/health") {
      return Response.json({ ok: true, service: "neoscreenshare-signaling", version: "0.3.0" });
    }

    if (path === "/api/probe") {
      return handleProbe(req);
    }

    if (path === "/api/download") {
      return handleDownload(env);
    }

    if (path.startsWith("/api/update/")) {
      return handleUpdate(req, env, path);
    }

    // Sinalização WebSocket em /ws/<code> ou /r/<code>
    const roomMatch = path.match(/^\/(?:ws|r)\/([a-zA-Z0-9]+)\/?$/);
    if (roomMatch) {
      const code = roomMatch[1].toLowerCase();
      if (!ROOM_CODE_RE.test(code)) {
        return new Response("Código de sala inválido (use 4 a 16 letras ou números).", {
          status: 400,
        });
      }

      if (req.headers.get("Upgrade")?.toLowerCase() === "websocket") {
        const id = env.ROOMS.idFromName(code);
        const stub = env.ROOMS.get(id);
        return stub.fetch(req);
      }

      if (path.startsWith("/r/")) {
        return roomLandingPage(code);
      }

      return new Response("Esperada conexão WebSocket.", { status: 426 });
    }

    return new Response("NeoScreenShare Signaling Worker", { status: 200 });
  },
};
