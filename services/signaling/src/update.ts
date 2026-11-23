export interface UpdateEnv {
  /** Repositório GitHub "owner/repo" das Releases (ex.: "zSoun/NeoScreenShare"). */
  GITHUB_REPO?: string;
  /** Alias legado aceito para compatibilidade com deploys anteriores. */
  UPDATE_REPO?: string;
  /** Token somente leitura opcional (se o repositório for privado). */
  GITHUB_TOKEN?: string;
}

interface ReleaseAsset {
  id: number;
  name: string;
  url: string;
  browser_download_url: string;
}

interface UpdateManifest {
  version: string;
  notes?: string;
  pub_date?: string;
  platforms: Record<string, { signature: string; url: string }>;
}

const NO_UPDATE = () =>
  new Response(null, { status: 204, headers: { "Cache-Control": "no-store" } });

const REPO_RE = /^[\w.-]+\/[\w.-]+$/;

/** Compara versões semver ("0.10.2" > "0.3.0"); ignora prefixo "v" e sufixos de pré-release. */
export function isNewerVersion(candidate: string, current: string): boolean {
  const parse = (v: string) =>
    v
      .replace(/^v/i, "")
      .split(/[-+]/)[0]
      .split(".")
      .map((part) => Number.parseInt(part, 10) || 0);

  const a = parse(candidate);
  const b = parse(current);
  const len = Math.max(a.length, b.length);
  for (let i = 0; i < len; i++) {
    const diff = (a[i] ?? 0) - (b[i] ?? 0);
    if (diff !== 0) return diff > 0;
  }
  return false;
}

export function pickInstaller<T extends { name: string }>(assets: readonly T[]): T | undefined {
  return (
    assets.find((a) => /-setup\.exe$/i.test(a.name)) ??
    assets.find((a) => /\.(exe|msi)$/i.test(a.name))
  );
}

function resolveRepo(env: UpdateEnv): string | null {
  const repo = (env.GITHUB_REPO ?? env.UPDATE_REPO ?? "").trim();
  return repo && REPO_RE.test(repo) ? repo : null;
}

function fetchGitHub(
  env: UpdateEnv,
  path: string,
  accept = "application/vnd.github+json",
): Promise<Response> {
  const headers: Record<string, string> = {
    Accept: accept,
    "User-Agent": "neoscreenshare-updater",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (env.GITHUB_TOKEN) {
    headers.Authorization = `Bearer ${env.GITHUB_TOKEN}`;
  }
  return fetch(`https://api.github.com${path}`, { headers, redirect: "follow" });
}

function fileHeaders(res: Response, filename?: string): Headers {
  const headers = new Headers({ "Content-Type": "application/octet-stream" });
  const contentLength = res.headers.get("Content-Length");
  if (contentLength) headers.set("Content-Length", contentLength);
  if (filename) {
    headers.set(
      "Content-Disposition",
      `attachment; filename="${filename.replace(/[^\w.() -]/g, "_")}"`,
    );
  }
  return headers;
}

export async function handleUpdate(
  req: Request,
  env: UpdateEnv,
  path: string,
): Promise<Response> {
  const repo = resolveRepo(env);
  if (!repo) return NO_UPDATE();

  const dlMatch = path.match(/^\/api\/update\/download\/(\d+)$/);
  if (dlMatch) {
    const assetRes = await fetchGitHub(
      env,
      `/repos/${repo}/releases/assets/${dlMatch[1]}`,
      "application/octet-stream",
    );
    if (!assetRes.ok) return new Response("Arquivo não encontrado", { status: 404 });
    return new Response(assetRes.body, { headers: fileHeaders(assetRes) });
  }

  const updateMatch = path.match(/^\/api\/update\/([\w-]+)\/([\w.+-]+)$/);
  if (!updateMatch) return new Response("Rota não encontrada", { status: 404 });
  const [, target, currentVersion] = updateMatch;

  const relRes = await fetchGitHub(env, `/repos/${repo}/releases/latest`);
  if (!relRes.ok) return NO_UPDATE();

  const release = (await relRes.json()) as { assets?: ReleaseAsset[] };
  const assets = release.assets ?? [];
  const manifestAsset = assets.find((a) => a.name === "latest.json");
  if (!manifestAsset) return NO_UPDATE();

  const manifestRes = await fetchGitHub(
    env,
    `/repos/${repo}/releases/assets/${manifestAsset.id}`,
    "application/octet-stream",
  );
  if (!manifestRes.ok) return NO_UPDATE();

  const manifest = (await manifestRes.json()) as UpdateManifest;
  if (!isNewerVersion(manifest.version, currentVersion)) return NO_UPDATE();

  const platform = manifest.platforms?.[target];
  if (!platform) return NO_UPDATE();

  let downloadUrl = platform.url;
  if (env.GITHUB_TOKEN) {
    const fileName = decodeURIComponent(platform.url.split("/").pop() ?? "");
    const asset = assets.find(
      (a) => a.name === fileName || a.name === fileName.replace(/ /g, "."),
    );
    if (asset) {
      downloadUrl = `${new URL(req.url).origin}/api/update/download/${asset.id}`;
    }
  }

  return Response.json(
    {
      version: manifest.version,
      notes: manifest.notes ?? "",
      pub_date: manifest.pub_date,
      url: downloadUrl,
      signature: platform.signature,
    },
    { headers: { "Cache-Control": "no-store" } },
  );
}

const INSTALLER_UNAVAILABLE = () =>
  new Response(
    `<!doctype html>
<html lang="pt-BR">
<meta charset="utf-8">
<title>NeoScreenShare — Instalador</title>
<body style="font:16px/1.5 system-ui,sans-serif;background:#0b0d10;color:#e8ebef;padding:12vh 16px;max-width:560px;margin:auto">
  <h1>Instalador ainda não publicado</h1>
  <p>Nenhuma versão de instalação do NeoScreenShare foi encontrada neste repositório ainda.</p>
</body>
</html>`,
    {
      status: 404,
      headers: { "Content-Type": "text/html; charset=utf-8", "Cache-Control": "no-store" },
    },
  );

export async function handleDownload(env: UpdateEnv): Promise<Response> {
  const repo = resolveRepo(env);
  if (!repo) return INSTALLER_UNAVAILABLE();

  const relRes = await fetchGitHub(env, `/repos/${repo}/releases/latest`);
  if (!relRes.ok) return INSTALLER_UNAVAILABLE();

  const release = (await relRes.json()) as { assets?: ReleaseAsset[] };
  const installer = pickInstaller(release.assets ?? []);
  if (!installer) return INSTALLER_UNAVAILABLE();

  if (!env.GITHUB_TOKEN) {
    return Response.redirect(installer.browser_download_url, 302);
  }

  const assetRes = await fetchGitHub(
    env,
    `/repos/${repo}/releases/assets/${installer.id}`,
    "application/octet-stream",
  );
  if (!assetRes.ok) return INSTALLER_UNAVAILABLE();
  return new Response(assetRes.body, { headers: fileHeaders(assetRes, installer.name) });
}
