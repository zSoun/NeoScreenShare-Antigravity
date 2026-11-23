const MAX_PROBE_BYTES = 4 * 1024 * 1024; // 4 MiB por bloco

const PROBE_HEADERS = {
  "Cache-Control": "no-store",
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type",
};

/**
 * Endpoint stateless de teste de upload (`/api/probe`).
 * - GET: mede RTT base rapidamente.
 * - POST: consome o stream de bytes enviados pelo transmissor para estimar banda útil antes do bufferbloat.
 */
export async function handleProbe(req: Request): Promise<Response> {
  if (req.method === "OPTIONS") {
    return new Response(null, { status: 204, headers: PROBE_HEADERS });
  }

  if (req.method === "GET") {
    return Response.json(
      { ok: true, serverTimeMs: Date.now() },
      { headers: PROBE_HEADERS },
    );
  }

  if (req.method === "POST") {
    const startedAt = Date.now();
    let receivedBytes = 0;

    if (req.body) {
      const reader = req.body.getReader();
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        if (value) {
          receivedBytes += value.byteLength;
          if (receivedBytes > MAX_PROBE_BYTES) {
            await reader.cancel();
            return Response.json(
              { ok: false, error: "Bloco de teste excedeu o limite de 4 MiB." },
              { status: 413, headers: PROBE_HEADERS },
            );
          }
        }
      }
    }

    const elapsedMs = Math.max(1, Date.now() - startedAt);
    return Response.json(
      { ok: true, receivedBytes, elapsedMs },
      { headers: PROBE_HEADERS },
    );
  }

  return new Response("Método não permitido", { status: 405, headers: PROBE_HEADERS });
}
