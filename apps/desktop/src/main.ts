import "./style.css";
import {
  generateRoomCode,
  groupParticipants,
  personOf,
  sanitizeName,
  type PeerInfo,
  type ServerMsg,
} from "@neo/protocol";
import type { Update } from "@tauri-apps/plugin-updater";
import {
  decideInitialAutoWatch,
  detectNewlyStartedStreams,
  effectiveBudgetBps,
  formatMbps,
  fractionLabel,
  isUploadProbeCacheValid,
  listOtherStreams,
  validateRoomInput,
} from "./logic.ts";
import { RoomSignalingClient } from "./signaling.ts";
import {
  createRoomOwnerKey,
  getCachedUploadProbe,
  getDisplayName,
  getManualUploadMbps,
  getOrCreateMemberKey,
  getRoomOwnerKey,
  getServerUrl,
  getUploadFraction,
  setCachedUploadProbe,
  setDisplayName,
  setManualUploadMbps,
  setUploadFraction,
} from "./storage.ts";
import {
  checkForAppUpdate,
  getEncoderCapabilities,
  listAudioOptions,
  listSources,
  onHostState,
  runUploadProbe,
  setHostCursor,
  startHostStream,
  stopHostStream,
  switchHostSource,
  updateHostAudio,
  updateHostUploadBudget,
} from "./tauri.ts";
import type {
  AudioCaptureConfig,
  AudioOptions,
  CaptureSource,
  EncoderCapabilities,
  HostTelemetry,
  RemoteStreamRef,
  UploadBudgetFraction,
} from "./types.ts";
import { WebViewerController, type ViewerSessionState } from "./viewer.ts";

interface ToastItem {
  id: number;
  text: string;
  actionLabel?: string;
  onAction?: () => void;
}

const appRoot = document.getElementById("app")!;

// Estado global enxuto da aplicação
const state = {
  screen: "home" as "home" | "room",
  displayName: getDisplayName(),
  memberKey: getOrCreateMemberKey(),
  serverUrl: getServerUrl(),
  roomInput: "",
  roomInputError: null as string | null,
  joinPassword: "",
  roomCode: "",
  roomHasPassword: false,
  isOwner: false,
  connectionStatus: "closed" as "connecting" | "connected" | "reconnecting" | "closed",
  roomError: null as string | null,
  myPeerId: "",
  peers: [] as PeerInfo[],
  initialWelcomeHandled: false,

  // Upload e orçamento
  uploadFraction: getUploadFraction(),
  manualUploadMbps: getManualUploadMbps(),
  probeRunning: false,
  probeWarning: null as string | null,

  // Atualização do app
  availableUpdate: null as Update | null,
  updatingApp: false,

  // Transmissão local (host Rust)
  host: null as HostTelemetry | null,
  activeHostSource: null as CaptureSource | null,
  encoderCaps: null as EncoderCapabilities | null,
  showCursor: true,

  // Modal de seleção / troca de fonte
  pickerOpen: false,
  pickerMode: "start" as "start" | "switch",
  pickerTab: "window" as "window" | "screen",
  sources: [] as CaptureSource[],
  selectedSourceId: null as string | null,
  audioOptions: { programs: [], microphones: [] } as AudioOptions,
  shareProgramAudio: true,
  excludedPids: new Set<number>(),
  micEnabled: false,
  micDeviceId: "" as string,
  presetBitrateMbps: 8 as 4 | 8 | 15,
  presetFps: 60 as 60 | 30,
  allowSoftwareFallback: false,
  pickerError: null as string | null,

  // Modal de senha (dono da sala)
  passwordModalOpen: false,
  newRoomPassword: "",

  // Espectador no palco
  viewerState: {
    watchingPeerId: null,
    streamId: null,
    connected: false,
    weakConnection: false,
    pausedByHost: false,
    hasMicTrack: false,
    resolutionText: "",
  } as ViewerSessionState,
  programVolume: 1,
  micVolume: 1,

  // Avisos discretos
  toasts: [] as ToastItem[],
  copiedLinkFeedback: null as string | null,
};

let signaling: RoomSignalingClient | null = null;
let viewer: WebViewerController | null = null;
let videoEl: HTMLVideoElement | null = null;
let pickerRefreshTimer: number | null = null;
let toastSeq = 1;

function currentMeasuredUploadBps(): number {
  if (state.manualUploadMbps && state.manualUploadMbps > 0) {
    return Math.round(state.manualUploadMbps * 1_000_000);
  }
  const cached = getCachedUploadProbe();
  if (cached && cached.serverUrl === state.serverUrl) {
    return cached.measuredBps;
  }
  return 16_000_000; // fallback inicial antes do primeiro probe (50% => 8 Mbps)
}

function addToast(text: string, actionLabel?: string, onAction?: () => void): void {
  const id = toastSeq++;
  state.toasts.push({ id, text, actionLabel, onAction });
  render();
  window.setTimeout(() => {
    state.toasts = state.toasts.filter((t) => t.id !== id);
    render();
  }, 8000);
}

function ensureViewerElement(): HTMLVideoElement {
  if (!videoEl) {
    videoEl = document.createElement("video");
    viewer = new WebViewerController(videoEl, {
      sendSignal: (to, data) => {
        signaling?.send({ t: "signal", to, data });
      },
      onStateChange: (vs) => {
        state.viewerState = vs;
        render();
      },
    });
  }
  return videoEl;
}

async function runSpeedProbe(force = false): Promise<void> {
  if (state.probeRunning) return;
  const cached = getCachedUploadProbe();
  if (!force && isUploadProbeCacheValid(cached, state.serverUrl)) {
    return;
  }
  state.probeRunning = true;
  state.probeWarning = null;
  render();

  try {
    const res = await runUploadProbe(state.serverUrl);
    state.probeWarning = res.warning ?? null;
    setCachedUploadProbe({
      serverUrl: state.serverUrl,
      measuredBps: res.measured_bps,
      baselineRttMs: res.baseline_rtt_ms,
      stoppedByBufferbloat: res.stopped_by_bufferbloat,
      measuredAt: Date.now(),
    });
    if (state.host?.live) {
      await updateHostUploadBudget(currentMeasuredUploadBps(), state.uploadFraction);
    }
  } finally {
    state.probeRunning = false;
    render();
  }
}

function enterRoom(code: string, isCreator: boolean, password?: string): void {
  leaveRoomInternal(false);

  const cleanName = sanitizeName(state.displayName || "Convidado");
  state.displayName = cleanName;
  setDisplayName(cleanName);

  state.roomCode = code;
  state.joinPassword = password ?? "";
  state.roomError = null;
  state.peers = [];
  state.initialWelcomeHandled = false;
  state.screen = "room";

  let ownerKey = getRoomOwnerKey(code);
  if (isCreator && !ownerKey) {
    ownerKey = createRoomOwnerKey(code);
  }

  ensureViewerElement();

  signaling = new RoomSignalingClient({
    serverUrl: state.serverUrl,
    roomCode: code,
    displayName: cleanName,
    memberKey: state.memberKey,
    ownerKey,
    password: password || undefined,
    onStatusChange: (status) => {
      state.connectionStatus = status;
      render();
    },
    onMessage: handleServerMessage,
  });
  signaling.connect();
  render();
}

function leaveRoomInternal(returnHome: boolean): void {
  stopPickerPolling();
  state.pickerOpen = false;
  state.passwordModalOpen = false;
  viewer?.stop();
  signaling?.close();
  signaling = null;

  if (state.host?.live) {
    void stopHostStream();
    state.host = null;
    state.activeHostSource = null;
  }

  state.peers = [];
  state.roomCode = "";
  state.roomError = null;
  if (returnHome) {
    state.screen = "home";
  }
  render();
}

function handleServerMessage(msg: ServerMsg): void {
  switch (msg.t) {
    case "welcome": {
      state.myPeerId = msg.id;
      state.peers = msg.peers;
      state.roomHasPassword = Boolean(msg.hasPassword);
      state.isOwner = Boolean(msg.isOwner);
      state.roomError = null;
      viewer?.setIceServers(msg.ice);

      if (!state.initialWelcomeHandled) {
        state.initialWelcomeHandled = true;
        // Abre automaticamente apenas ao entrar na sala com EXATAMENTE 1 transmissão ativa
        const autoTarget = decideInitialAutoWatch(msg.peers, state.memberKey);
        if (autoTarget) {
          viewer?.watch(autoTarget.peerId, autoTarget.stream.id);
        }
      }
      render();
      break;
    }
    case "peer": {
      const prevPeers = state.peers;
      const idx = prevPeers.findIndex((p) => p.id === msg.peer.id);
      const nextPeers =
        idx >= 0
          ? prevPeers.map((p, i) => (i === idx ? msg.peer : p))
          : [...prevPeers, msg.peer];
      state.peers = nextPeers;

      // Se a stream que estamos assistindo terminou, fecha o player imediatamente
      const cur = viewer?.currentTarget();
      if (cur && cur.peerId === msg.peer.id) {
        const stillThere = msg.peer.streams.find((s) => s.id === cur.streamId);
        if (!stillThere) {
          viewer?.stop();
        } else if (typeof stillThere.paused === "boolean") {
          state.viewerState.pausedByHost = stillThere.paused;
        }
      }

      // Novas transmissões enquanto já estamos na sala: NUNCA abrem sozinhas, exibem aviso com botão Assistir
      const started = detectNewlyStartedStreams(prevPeers, nextPeers, state.memberKey);
      for (const s of started) {
        addToast(`${s.peerName} está ao vivo: ${s.stream.title}`, "Assistir", () => {
          viewer?.watch(s.peerId, s.stream.id);
        });
      }
      render();
      break;
    }
    case "left": {
      const cur = viewer?.currentTarget();
      if (cur && cur.peerId === msg.id) {
        viewer?.stop();
      }
      state.peers = state.peers.filter((p) => p.id !== msg.id);
      render();
      break;
    }
    case "room_meta": {
      state.roomHasPassword = msg.hasPassword;
      render();
      break;
    }
    case "signal": {
      void viewer?.handleSignal(msg.from, msg.data);
      break;
    }
    case "error": {
      state.roomError = msg.message;
      render();
      break;
    }
    case "pong":
      break;
  }
}

async function openSourcePicker(mode: "start" | "switch"): Promise<void> {
  state.pickerOpen = true;
  state.pickerMode = mode;
  state.pickerError = null;
  state.allowSoftwareFallback = false;
  render();

  const [sources, audioOpts, caps] = await Promise.all([
    listSources(true),
    listAudioOptions(),
    getEncoderCapabilities(),
  ]);
  state.sources = sources;
  state.audioOptions = audioOpts;
  state.encoderCaps = caps;

  if (!state.micDeviceId && audioOpts.microphones.length > 0) {
    state.micDeviceId = audioOpts.microphones[0].id;
  }
  const filtered = sources.filter((s) => s.kind === state.pickerTab);
  if (filtered.length > 0 && !filtered.some((s) => s.id === state.selectedSourceId)) {
    state.selectedSourceId = filtered[0].id;
  }
  render();

  // Atualiza miniaturas JPEG em taxa baixa (a cada 3s) apenas enquanto o modal estiver visível
  stopPickerPolling();
  pickerRefreshTimer = window.setInterval(async () => {
    if (!state.pickerOpen || document.visibilityState !== "visible") return;
    const updated = await listSources(true);
    if (!state.pickerOpen) return;
    state.sources = updated;
    render();
  }, 3000);
}

function stopPickerPolling(): void {
  if (pickerRefreshTimer !== null) {
    window.clearInterval(pickerRefreshTimer);
    pickerRefreshTimer = null;
  }
}

function buildAudioConfig(source: CaptureSource): AudioCaptureConfig {
  let program: AudioCaptureConfig["program"] = { mode: "none" };
  if (state.shareProgramAudio) {
    if (source.kind === "window" && source.pid) {
      program = { mode: "window_process", pid: source.pid };
    } else {
      program = { mode: "system", excluded_pids: Array.from(state.excludedPids) };
    }
  }
  return {
    program,
    mic_enabled: state.micEnabled,
    mic_device_id: state.micEnabled && state.micDeviceId ? state.micDeviceId : null,
  };
}

async function confirmStartOrSwitch(): Promise<void> {
  const source = state.sources.find((s) => s.id === state.selectedSourceId);
  if (!source) {
    state.pickerError = "Selecione uma janela ou monitor antes de iniciar.";
    render();
    return;
  }

  if (state.encoderCaps && !state.encoderCaps.has_hardware_h264 && !state.allowSoftwareFallback) {
    state.pickerError =
      "Nenhum encoder H.264 de hardware foi detectado. Marque a confirmação do modo software leve (720p30) se quiser continuar mesmo assim.";
    render();
    return;
  }

  // Garante teste de upload rápido antes da primeira transmissão se ainda não houver cache/manual
  if (!state.manualUploadMbps && !isUploadProbeCacheValid(getCachedUploadProbe(), state.serverUrl)) {
    await runSpeedProbe(false);
  }

  const audio = buildAudioConfig(source);
  state.pickerError = null;

  try {
    if (state.pickerMode === "switch" && state.host?.live) {
      await switchHostSource(source, audio, state.showCursor);
      state.activeHostSource = source;
    } else {
      await startHostStream({
        worker_url: state.serverUrl,
        room_code: state.roomCode,
        display_name: state.displayName,
        member_key: state.memberKey,
        owner_key: getRoomOwnerKey(state.roomCode),
        password: state.joinPassword || null,
        source,
        audio,
        preset: {
          base_bitrate_60fps_bps: state.presetBitrateMbps * 1_000_000,
          target_fps: state.presetFps,
          max_width: 1920,
          max_height: 1080,
        },
        measured_upload_bps: currentMeasuredUploadBps(),
        upload_fraction: state.uploadFraction,
        show_cursor: state.showCursor,
        allow_software_fallback: state.allowSoftwareFallback,
      });
      state.activeHostSource = source;
    }
    stopPickerPolling();
    state.pickerOpen = false;
    render();
  } catch (err) {
    state.pickerError = String(err);
    render();
  }
}

async function copyRoomLink(): Promise<void> {
  const link = `${state.serverUrl}/r/${state.roomCode}`;
  try {
    await navigator.clipboard.writeText(link);
    state.copiedLinkFeedback = "Link copiado!";
  } catch {
    state.copiedLinkFeedback = link;
  }
  render();
  window.setTimeout(() => {
    state.copiedLinkFeedback = null;
    render();
  }, 4000);
}

async function installAvailableUpdate(): Promise<void> {
  if (!state.availableUpdate || state.host?.live || state.updatingApp) return;
  state.updatingApp = true;
  render();
  try {
    await state.availableUpdate.downloadAndInstall();
  } catch (err) {
    addToast(`Não foi possível atualizar agora: ${String(err)}`);
    state.updatingApp = false;
    render();
  }
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function renderTopbar(): string {
  const inRoom = state.screen === "room";
  const hostLive = Boolean(state.host?.live);

  return `
    <header class="topbar">
      <button class="brand-btn" id="btn-logo" title="Voltar ao início">
        <span class="brand-dot"></span>
        <span>NeoScreenShare</span>
      </button>
      <div class="topbar-actions">
        ${
          inRoom
            ? `
          <span class="pill">Sala <strong>${escapeHtml(state.roomCode)}</strong>${state.roomHasPassword ? " 🔒" : ""}</span>
          <button id="btn-copy-link">${escapeHtml(state.copiedLinkFeedback ?? "Copiar link")}</button>
          ${state.isOwner ? `<button id="btn-room-password">${state.roomHasPassword ? "Alterar senha" : "Definir senha"}</button>` : ""}
          ${
            hostLive
              ? `
            <button id="btn-switch-source">Trocar fonte</button>
            <button class="danger" id="btn-stop-host">Encerrar transmissão</button>
          `
              : `<button class="primary" id="btn-start-host">Transmitir minha tela</button>`
          }
          <button id="btn-leave-room">Sair da sala</button>
        `
            : `<span class="pill">v0.3.0 • Windows GPU P2P</span>`
        }
      </div>
    </header>
  `;
}

function renderUpdateBanner(): string {
  if (!state.availableUpdate) return "";
  const blocked = Boolean(state.host?.live);
  return `
    <div class="update-banner">
      <span>Nova versão <strong>v${escapeHtml(state.availableUpdate.version)}</strong> disponível para o NeoScreenShare.</span>
      <button class="primary" id="btn-install-update" ${blocked || state.updatingApp ? "disabled" : ""}>
        ${
          state.updatingApp
            ? "Baixando e instalando..."
            : blocked
              ? "Disponível após encerrar a transmissão"
              : "Atualizar com 1 clique"
        }
      </button>
    </div>
  `;
}

function renderHome(): string {
  const measured = currentMeasuredUploadBps();
  const cached = getCachedUploadProbe();
  const budget = effectiveBudgetBps(measured, state.uploadFraction, 8_000_000);

  return `
    <main class="home-wrap">
      <div class="home-grid">
        <section class="card">
          <h2>Entrar ou criar uma sala</h2>
          <p class="sub">Compartilhe uma janela ou monitor sem conta e sem travar seu jogo ou chamada.</p>

          <div class="field">
            <label for="inp-name">Seu nome na sala</label>
            <input id="inp-name" type="text" maxlength="32" placeholder="Ex.: Lucas" value="${escapeHtml(state.displayName)}" />
          </div>

          <div class="field">
            <label for="inp-room">Código da sala ou link (/r/código)</label>
            <div class="row">
              <input id="inp-room" type="text" placeholder="Ex.: sala42 ou link completo" value="${escapeHtml(state.roomInput)}" />
              <button class="primary" id="btn-join">Entrar</button>
            </div>
            ${state.roomInputError ? `<div class="error-text">${escapeHtml(state.roomInputError)}</div>` : ""}
          </div>

          <div class="field">
            <label for="inp-pass">Senha da sala (opcional)</label>
            <input id="inp-pass" type="password" placeholder="Preencha apenas se a sala tiver senha" value="${escapeHtml(state.joinPassword)}" />
          </div>

          <div class="row" style="margin-top:16px">
            <button class="primary" id="btn-create-room" style="flex:1">Criar sala nova</button>
          </div>
          <p class="sub" style="margin:10px 0 0">Ao criar uma sala pelo app, você se torna o dono e pode definir ou remover uma senha lá dentro.</p>
        </section>

        <section class="card">
          <h2>Proteção da sua internet</h2>
          <p class="sub">O NeoScreenShare usa só uma parte do seu upload e reduz a qualidade antes de causar lag.</p>

          <div class="field">
            <label>Upload disponível ${state.manualUploadMbps ? "(manual)" : cached ? "(medido)" : "(estimado)"}</label>
            <div class="row" style="justify-content:space-between">
              <strong style="font-size:18px">${formatMbps(measured)}</strong>
              <button id="btn-run-probe" ${state.probeRunning ? "disabled" : ""}>
                ${state.probeRunning ? "Testando (~2 s)..." : "Testar velocidade"}
              </button>
            </div>
            ${
              cached && !state.manualUploadMbps
                ? `<div style="font-size:12px;color:var(--muted);margin-top:4px">RTT base: ${cached.baselineRttMs.toFixed(0)} ms${cached.stoppedByBufferbloat ? " • parou no limite sem lag" : ""}</div>`
                : ""
            }
            ${state.probeWarning ? `<div class="warn-box" style="margin-top:8px">${escapeHtml(state.probeWarning)}</div>` : ""}
          </div>

          <div class="field">
            <label for="sel-fraction">Quanto do seu upload o app pode usar</label>
            <select id="sel-fraction">
              ${(["low", "half", "high", "unlimited"] as UploadBudgetFraction[])
                .map(
                  (f) =>
                    `<option value="${f}" ${state.uploadFraction === f ? "selected" : ""}>${escapeHtml(fractionLabel(f))}</option>`,
                )
                .join("")}
            </select>
            <div style="font-size:12px;color:var(--muted);margin-top:5px">
              Orçamento atual da transmissão: <strong>${state.uploadFraction === "unlimited" ? "controlado pelo preset e TWCC" : formatMbps(budget)}</strong>
            </div>
          </div>

          <div class="field" style="margin-bottom:0">
            <label for="inp-manual-up">Informar upload manualmente em Mbps (opcional)</label>
            <input id="inp-manual-up" type="number" min="1" max="1000" step="1" placeholder="Deixe vazio para usar o teste automático" value="${state.manualUploadMbps ?? ""}" />
          </div>
        </section>
      </div>
    </main>
  `;
}

function renderRoom(): string {
  const allPeersWithMe: PeerInfo[] = [
    {
      id: state.myPeerId || "local",
      name: state.displayName || "Você",
      client: "native",
      member: state.memberKey,
      streams: [],
    },
    ...state.peers,
  ];
  const participants = groupParticipants(allPeersWithMe);
  const remoteStreams: RemoteStreamRef[] = listOtherStreams(state.peers, state.memberKey);
  const watching = viewer?.currentTarget();
  const watchingStream = watching
    ? remoteStreams.find((s) => s.peerId === watching.peerId && s.stream.id === watching.streamId)
    : null;

  const host = state.host;

  return `
    <div class="room-layout">
      <div class="stage-col">
        ${
          host?.live
            ? `
          <div class="host-strip">
            <div class="row">
              <span class="pill live">AO VIVO</span>
              <strong>${escapeHtml(host.source_title)}</strong>
              <span class="pill">${host.width}×${host.height} • ${host.fps} fps</span>
              <span class="pill">${(host.bitrate_kbps / 1000).toFixed(1).replace(".", ",")} Mbps / teto ${(host.upload_budget_kbps / 1000).toFixed(1).replace(".", ",")} Mbps</span>
              <span class="pill">${host.viewer_count} assistindo</span>
              ${host.is_software ? `<span class="pill" style="color:var(--warn)">Software CPU</span>` : ""}
              ${host.paused_privacy ? `<span class="pill" style="color:var(--warn)">Pausado (Alt-Tab)</span>` : ""}
              ${host.degraded_by_network ? `<span class="pill" style="color:var(--warn)">Qualidade adaptada à rede</span>` : ""}
            </div>
            <div class="row" style="gap:10px">
              <label class="check-row" style="margin:0;font-size:12px">
                <input type="checkbox" id="chk-live-mic" ${state.micEnabled ? "checked" : ""} />
                Mic
              </label>
              <label class="check-row" style="margin:0;font-size:12px">
                <input type="checkbox" id="chk-live-cursor" ${state.showCursor ? "checked" : ""} />
                Cursor
              </label>
              <select id="sel-live-fraction" title="Limite de upload" style="width:auto;padding:4px 8px;font-size:12px">
                <option value="low" ${state.uploadFraction === "low" ? "selected" : ""}>Upload: 25%</option>
                <option value="half" ${state.uploadFraction === "half" ? "selected" : ""}>Upload: 50%</option>
                <option value="high" ${state.uploadFraction === "high" ? "selected" : ""}>Upload: 75%</option>
                <option value="unlimited" ${state.uploadFraction === "unlimited" ? "selected" : ""}>Upload: Livre</option>
              </select>
            </div>
          </div>
        `
            : ""
        }

        ${state.roomError ? `<div class="warn-box" style="margin:12px">${escapeHtml(state.roomError)}</div>` : ""}

        <div class="video-stage" id="video-stage">
          ${
            watchingStream
              ? `
            <div id="video-mount" style="width:100%;height:100%"></div>
            <div class="stage-badges">
              <span class="pill ok">${escapeHtml(watchingStream.peerName)} — ${escapeHtml(watchingStream.stream.title)} ${state.viewerState.resolutionText ? `(${state.viewerState.resolutionText})` : ""}</span>
              ${state.viewerState.weakConnection ? `<span class="pill" style="background:rgba(245,165,36,0.22);border-color:var(--warn);color:#ffe0a3">Conexão fraca — recebendo quadros reduzidos</span>` : ""}
              ${state.viewerState.pausedByHost ? `<span class="pill" style="background:rgba(245,165,36,0.22);border-color:var(--warn);color:#ffe0a3">Transmissão pausada pelo transmissor</span>` : ""}
            </div>
          `
              : `
            <div class="stage-empty">
              <h2 style="color:var(--text);margin:0 0 8px">
                ${remoteStreams.length > 0 ? "Escolha uma transmissão ao lado para assistir" : "Aguardando alguém transmitir…"}
              </h2>
              <p style="margin:0">
                ${
                  state.connectionStatus === "connecting"
                    ? "Conectando à sala..."
                    : state.connectionStatus === "reconnecting"
                      ? "Reconectando à sala..."
                      : "Você pode assistir uma tela por vez ou clicar em Transmitir minha tela no topo."
                }
              </p>
            </div>
          `
          }
        </div>

        ${
          watchingStream
            ? `
          <div class="viewer-controls">
            <div class="volume-group">
              <label class="volume-item">
                <span>Som da transmissão</span>
                <input id="rng-vol-prog" type="range" min="0" max="1" step="0.05" value="${state.programVolume}" />
              </label>
              ${
                watchingStream.stream.mic || state.viewerState.hasMicTrack
                  ? `
                <label class="volume-item">
                  <span>Microfone</span>
                  <input id="rng-vol-mic" type="range" min="0" max="1" step="0.05" value="${state.micVolume}" />
                </label>
              `
                  : ""
              }
            </div>
            <div class="row">
              <button id="btn-fullscreen">Tela cheia</button>
              <button class="danger" id="btn-stop-watch">Parar de assistir</button>
            </div>
          </div>
        `
            : ""
        }
      </div>

      <aside class="sidebar">
        <div>
          <h3>Transmissões na sala (${remoteStreams.length})</h3>
          ${
            remoteStreams.length === 0
              ? `<p style="margin:0;color:var(--muted);font-size:12.5px">Nenhuma outra pessoa transmitindo agora.</p>`
              : remoteStreams
                  .map((item) => {
                    const isActive =
                      watching?.peerId === item.peerId && watching?.streamId === item.stream.id;
                    return `
                      <div class="stream-card ${isActive ? "active" : ""}">
                        <div class="stream-card-title">${escapeHtml(item.stream.title)}</div>
                        <div class="stream-card-meta">
                          <span>${escapeHtml(item.peerName)}</span>
                          <span class="pill live" style="padding:1px 7px;font-size:11px">AO VIVO</span>
                        </div>
                        <div class="stream-card-meta" style="margin-bottom:8px">
                          <span>${item.stream.width}×${item.stream.height}${item.stream.fps ? ` • ${item.stream.fps} fps` : ""}</span>
                          <span>${item.stream.audio ? "🔊" : "🔇"}${item.stream.mic ? " 🎙️" : ""}</span>
                        </div>
                        <button
                          class="${isActive ? "" : "primary"} btn-watch-card"
                          style="width:100%"
                          data-peer="${escapeHtml(item.peerId)}"
                          data-stream="${escapeHtml(item.stream.id)}"
                        >
                          ${isActive ? "Assistindo agora" : "Assistir"}
                        </button>
                      </div>
                    `;
                  })
                  .join("")
          }
        </div>

        <div>
          <h3>Pessoas na sala (${participants.length})</h3>
          ${participants
            .map((p) => {
              const isMe = p.personKey === state.memberKey;
              return `
                <div class="participant-row">
                  <span>${escapeHtml(p.name)}${isMe ? " <strong>(você)</strong>" : ""}</span>
                  <span style="font-size:11.5px;color:var(--muted)">${p.client === "web" ? "navegador" : "app"}</span>
                </div>
              `;
            })
            .join("")}
        </div>
      </aside>
    </div>
  `;
}

function renderPickerModal(): string {
  if (!state.pickerOpen) return "";
  const filtered = state.sources.filter((s) => s.kind === state.pickerTab);
  const selected = state.sources.find((s) => s.id === state.selectedSourceId);
  const noHw = state.encoderCaps && !state.encoderCaps.has_hardware_h264;

  return `
    <div class="modal-backdrop" id="picker-backdrop">
      <div class="modal">
        <div class="modal-header">
          <strong>${state.pickerMode === "switch" ? "Trocar fonte ao vivo" : "Configurar transmissão"}</strong>
          <button class="ghost" id="btn-close-picker">✕</button>
        </div>

        <div class="modal-body">
          ${
            noHw
              ? `
            <div class="warn-box">
              <strong>Encoder de hardware H.264 não encontrado nesta GPU.</strong><br/>
              O NeoScreenShare nunca muda para software sem avisar porque isso pesa na CPU.
              <label class="check-row" style="margin-top:8px">
                <input type="checkbox" id="chk-allow-sw" ${state.allowSoftwareFallback ? "checked" : ""} />
                Entendo que usa mais CPU e quero transmitir em modo software leve (720p30)
              </label>
            </div>
          `
              : ""
          }

          <div class="tabs">
            <button class="${state.pickerTab === "window" ? "primary" : ""}" id="tab-window">Janelas</button>
            <button class="${state.pickerTab === "screen" ? "primary" : ""}" id="tab-screen">Monitores</button>
          </div>

          <div class="source-grid">
            ${
              filtered.length === 0
                ? `<p style="color:var(--muted)">Nenhuma fonte disponível nesta aba.</p>`
                : filtered
                    .map(
                      (src) => `
                  <button class="source-tile ${src.id === state.selectedSourceId ? "selected" : ""}" data-source-id="${escapeHtml(src.id)}">
                    ${
                      src.preview_jpeg
                        ? `<img class="source-thumb" src="${src.preview_jpeg}" alt="" />`
                        : `<div class="source-thumb"></div>`
                    }
                    <div class="source-label" title="${escapeHtml(src.title)}">${escapeHtml(src.title)}</div>
                    <div style="font-size:11.5px;color:var(--muted)">${src.width}×${src.height}</div>
                  </button>
                `,
                    )
                    .join("")
            }
          </div>

          ${
            state.pickerMode === "start"
              ? `
            <div class="options-grid">
              <div class="field">
                <label for="sel-bitrate">Qualidade (bitrate máximo a 60 fps)</label>
                <select id="sel-bitrate">
                  <option value="4" ${state.presetBitrateMbps === 4 ? "selected" : ""}>4 Mbps (leve)</option>
                  <option value="8" ${state.presetBitrateMbps === 8 ? "selected" : ""}>8 Mbps (equilibrado — padrão)</option>
                  <option value="15" ${state.presetBitrateMbps === 15 ? "selected" : ""}>15 Mbps (alta nitidez)</option>
                </select>
              </div>
              <div class="field">
                <label for="sel-fps">Taxa de quadros</label>
                <select id="sel-fps">
                  <option value="60" ${state.presetFps === 60 ? "selected" : ""}>60 FPS</option>
                  <option value="30" ${state.presetFps === 30 ? "selected" : ""}>30 FPS (~60% do bitrate)</option>
                </select>
              </div>
            </div>
          `
              : ""
          }

          <div class="field" style="margin-top:8px">
            <label class="check-row">
              <input type="checkbox" id="chk-prog-audio" ${state.shareProgramAudio ? "checked" : ""} />
              ${
                selected?.kind === "window"
                  ? "Compartilhar som apenas desta janela (e seus processos filhos)"
                  : "Compartilhar som do computador (NeoScreenShare sempre excluído para evitar eco)"
              }
            </label>

            ${
              state.shareProgramAudio && selected?.kind === "screen" && state.audioOptions.programs.length > 0
                ? `
              <div style="font-size:12px;color:var(--muted);margin-top:6px">
                Marque os programas que você quer <strong>silenciar</strong> na transmissão:
              </div>
              <div class="exclude-list">
                ${state.audioOptions.programs
                  .map(
                    (prog) => `
                  <label class="exclude-chip">
                    <input type="checkbox" class="chk-exclude-pid" data-pid="${prog.pid}" ${state.excludedPids.has(prog.pid) ? "checked" : ""} />
                    <span>${escapeHtml(prog.name)}</span>
                  </label>
                `,
                  )
                  .join("")}
              </div>
            `
                : ""
            }
          </div>

          <div class="options-grid">
            <div>
              <label class="check-row">
                <input type="checkbox" id="chk-mic" ${state.micEnabled ? "checked" : ""} />
                Incluir microfone em canal separado
              </label>
              ${
                state.micEnabled
                  ? `
                <select id="sel-mic" style="margin-top:4px">
                  ${state.audioOptions.microphones
                    .map(
                      (m) =>
                        `<option value="${escapeHtml(m.id)}" ${state.micDeviceId === m.id ? "selected" : ""}>${escapeHtml(m.name)}</option>`,
                    )
                    .join("")}
                </select>
              `
                  : ""
              }
            </div>
            <div>
              <label class="check-row">
                <input type="checkbox" id="chk-cursor" ${state.showCursor ? "checked" : ""} />
                Mostrar cursor do mouse
              </label>
            </div>
          </div>

          ${state.pickerError ? `<div class="error-text">${escapeHtml(state.pickerError)}</div>` : ""}
        </div>

        <div class="modal-footer">
          <button id="btn-cancel-picker">Cancelar</button>
          <button class="primary" id="btn-confirm-picker">
            ${state.pickerMode === "switch" ? "Trocar fonte agora" : "Iniciar transmissão"}
          </button>
        </div>
      </div>
    </div>
  `;
}

function renderPasswordModal(): string {
  if (!state.passwordModalOpen) return "";
  return `
    <div class="modal-backdrop">
      <div class="modal" style="max-width:420px">
        <div class="modal-header">
          <strong>Senha da sala ${escapeHtml(state.roomCode)}</strong>
          <button class="ghost" id="btn-close-pwd">✕</button>
        </div>
        <div class="modal-body">
          <p class="sub">Só quem tem a chave de dono deste app pode definir ou remover a senha. Deixe em branco para deixar a sala aberta.</p>
          <input id="inp-new-pwd" type="password" placeholder="Nova senha (ou vazio para remover)" value="${escapeHtml(state.newRoomPassword)}" />
        </div>
        <div class="modal-footer">
          <button id="btn-cancel-pwd">Cancelar</button>
          <button class="primary" id="btn-save-pwd">Salvar senha</button>
        </div>
      </div>
    </div>
  `;
}

function renderToasts(): string {
  if (state.toasts.length === 0) return "";
  return `
    <div class="toast-stack">
      ${state.toasts
        .map(
          (t) => `
        <div class="toast">
          <span>${escapeHtml(t.text)}</span>
          ${t.actionLabel ? `<button class="primary btn-toast-action" data-toast-id="${t.id}">${escapeHtml(t.actionLabel)}</button>` : ""}
        </div>
      `,
        )
        .join("")}
    </div>
  `;
}

function render(): void {
  // Preserva o elemento <video> vivo fora do innerHTML para nunca interromper decodificação/reprodução
  if (videoEl && videoEl.parentElement) {
    videoEl.parentElement.removeChild(videoEl);
  }

  appRoot.innerHTML = `
    <div class="app-shell">
      ${renderTopbar()}
      ${renderUpdateBanner()}
      ${state.screen === "home" ? renderHome() : renderRoom()}
      ${renderPickerModal()}
      ${renderPasswordModal()}
      ${renderToasts()}
    </div>
  `;

  // Remonta o <video> no palco sem perder a stream WebRTC ativa
  const mount = document.getElementById("video-mount");
  if (mount && videoEl) {
    mount.appendChild(videoEl);
  }

  bindEvents();
}

function bindEvents(): void {
  document.getElementById("btn-logo")?.addEventListener("click", () => {
    if (state.screen === "room") {
      leaveRoomInternal(true);
    } else {
      state.roomInputError = null;
      render();
    }
  });

  document.getElementById("btn-install-update")?.addEventListener("click", () => {
    void installAvailableUpdate();
  });

  // Home events
  const inpName = document.getElementById("inp-name") as HTMLInputElement | null;
  inpName?.addEventListener("input", () => {
    state.displayName = inpName.value;
    setDisplayName(inpName.value);
  });

  const inpRoom = document.getElementById("inp-room") as HTMLInputElement | null;
  inpRoom?.addEventListener("input", () => {
    state.roomInput = inpRoom.value;
    if (state.roomInputError) {
      state.roomInputError = null;
      render();
    }
  });
  inpRoom?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      document.getElementById("btn-join")?.click();
    }
  });

  const inpPass = document.getElementById("inp-pass") as HTMLInputElement | null;
  inpPass?.addEventListener("input", () => {
    state.joinPassword = inpPass.value;
  });

  document.getElementById("btn-join")?.addEventListener("click", () => {
    const { code, error } = validateRoomInput(state.roomInput);
    if (!code) {
      state.roomInputError = error;
      render();
      return;
    }
    state.roomInputError = null;
    enterRoom(code, false, state.joinPassword);
  });

  document.getElementById("btn-create-room")?.addEventListener("click", () => {
    const code = generateRoomCode(6);
    state.roomInput = code;
    state.roomInputError = null;
    enterRoom(code, true, state.joinPassword);
  });

  document.getElementById("btn-run-probe")?.addEventListener("click", () => {
    void runSpeedProbe(true);
  });

  const selFraction = document.getElementById("sel-fraction") as HTMLSelectElement | null;
  selFraction?.addEventListener("change", () => {
    state.uploadFraction = selFraction.value as UploadBudgetFraction;
    setUploadFraction(state.uploadFraction);
    render();
  });

  const inpManual = document.getElementById("inp-manual-up") as HTMLInputElement | null;
  inpManual?.addEventListener("change", () => {
    const parsed = Number.parseFloat(inpManual.value);
    state.manualUploadMbps = Number.isFinite(parsed) && parsed > 0 ? parsed : null;
    setManualUploadMbps(state.manualUploadMbps);
    render();
  });

  // Room events
  document.getElementById("btn-copy-link")?.addEventListener("click", () => void copyRoomLink());
  document.getElementById("btn-leave-room")?.addEventListener("click", () => leaveRoomInternal(true));
  document.getElementById("btn-start-host")?.addEventListener("click", () => void openSourcePicker("start"));
  document.getElementById("btn-switch-source")?.addEventListener("click", () => void openSourcePicker("switch"));
  document.getElementById("btn-stop-host")?.addEventListener("click", async () => {
    await stopHostStream();
    state.host = null;
    render();
  });

  const chkLiveMic = document.getElementById("chk-live-mic") as HTMLInputElement | null;
  chkLiveMic?.addEventListener("change", () => {
    state.micEnabled = chkLiveMic.checked;
    if (state.activeHostSource) {
      void updateHostAudio(buildAudioConfig(state.activeHostSource));
    }
  });

  const chkLiveCursor = document.getElementById("chk-live-cursor") as HTMLInputElement | null;
  chkLiveCursor?.addEventListener("change", () => {
    state.showCursor = chkLiveCursor.checked;
    void setHostCursor(state.showCursor);
  });

  const selLiveFraction = document.getElementById("sel-live-fraction") as HTMLSelectElement | null;
  selLiveFraction?.addEventListener("change", () => {
    state.uploadFraction = selLiveFraction.value as UploadBudgetFraction;
    setUploadFraction(state.uploadFraction);
    void updateHostUploadBudget(currentMeasuredUploadBps(), state.uploadFraction);
    render();
  });

  const rngProg = document.getElementById("rng-vol-prog") as HTMLInputElement | null;
  rngProg?.addEventListener("input", () => {
    state.programVolume = Number.parseFloat(rngProg.value);
    viewer?.setProgramVolume(state.programVolume);
  });

  const rngMic = document.getElementById("rng-vol-mic") as HTMLInputElement | null;
  rngMic?.addEventListener("input", () => {
    state.micVolume = Number.parseFloat(rngMic.value);
    viewer?.setMicVolume(state.micVolume);
  });

  document.getElementById("btn-stop-watch")?.addEventListener("click", () => {
    viewer?.stop();
  });

  document.getElementById("btn-fullscreen")?.addEventListener("click", () => {
    const stage = document.getElementById("video-stage");
    if (!document.fullscreenElement && stage) {
      void stage.requestFullscreen().catch(() => {});
    } else if (document.fullscreenElement) {
      void document.exitFullscreen().catch(() => {});
    }
  });

  document.querySelectorAll<HTMLButtonElement>(".btn-watch-card").forEach((btn) => {
    btn.addEventListener("click", () => {
      const peerId = btn.dataset.peer;
      const streamId = btn.dataset.stream;
      if (peerId && streamId) {
        viewer?.watch(peerId, streamId);
      }
    });
  });

  // Password modal
  document.getElementById("btn-room-password")?.addEventListener("click", () => {
    state.passwordModalOpen = true;
    state.newRoomPassword = "";
    render();
  });
  document.getElementById("btn-close-pwd")?.addEventListener("click", () => {
    state.passwordModalOpen = false;
    render();
  });
  document.getElementById("btn-cancel-pwd")?.addEventListener("click", () => {
    state.passwordModalOpen = false;
    render();
  });
  const inpNewPwd = document.getElementById("inp-new-pwd") as HTMLInputElement | null;
  inpNewPwd?.addEventListener("input", () => {
    state.newRoomPassword = inpNewPwd.value;
  });
  document.getElementById("btn-save-pwd")?.addEventListener("click", () => {
    const clean = state.newRoomPassword.trim();
    signaling?.send({ t: "set_password", password: clean.length > 0 ? clean : null });
    state.joinPassword = clean;
    state.passwordModalOpen = false;
    render();
  });

  // Picker modal
  const closePicker = () => {
    stopPickerPolling();
    state.pickerOpen = false;
    render();
  };
  document.getElementById("btn-close-picker")?.addEventListener("click", closePicker);
  document.getElementById("btn-cancel-picker")?.addEventListener("click", closePicker);
  document.getElementById("btn-confirm-picker")?.addEventListener("click", () => {
    void confirmStartOrSwitch();
  });

  document.getElementById("tab-window")?.addEventListener("click", () => {
    state.pickerTab = "window";
    const first = state.sources.find((s) => s.kind === "window");
    if (first) state.selectedSourceId = first.id;
    render();
  });
  document.getElementById("tab-screen")?.addEventListener("click", () => {
    state.pickerTab = "screen";
    const first = state.sources.find((s) => s.kind === "screen");
    if (first) state.selectedSourceId = first.id;
    render();
  });

  document.querySelectorAll<HTMLButtonElement>(".source-tile").forEach((tile) => {
    tile.addEventListener("click", () => {
      state.selectedSourceId = tile.dataset.sourceId ?? null;
      render();
    });
  });

  const selBitrate = document.getElementById("sel-bitrate") as HTMLSelectElement | null;
  selBitrate?.addEventListener("change", () => {
    state.presetBitrateMbps = Number.parseInt(selBitrate.value, 10) as 4 | 8 | 15;
  });
  const selFps = document.getElementById("sel-fps") as HTMLSelectElement | null;
  selFps?.addEventListener("change", () => {
    state.presetFps = Number.parseInt(selFps.value, 10) as 60 | 30;
  });

  const chkProgAudio = document.getElementById("chk-prog-audio") as HTMLInputElement | null;
  chkProgAudio?.addEventListener("change", () => {
    state.shareProgramAudio = chkProgAudio.checked;
    render();
  });

  document.querySelectorAll<HTMLInputElement>(".chk-exclude-pid").forEach((chk) => {
    chk.addEventListener("change", () => {
      const pid = Number.parseInt(chk.dataset.pid ?? "0", 10);
      if (pid > 0) {
        if (chk.checked) state.excludedPids.add(pid);
        else state.excludedPids.delete(pid);
      }
    });
  });

  const chkMic = document.getElementById("chk-mic") as HTMLInputElement | null;
  chkMic?.addEventListener("change", () => {
    state.micEnabled = chkMic.checked;
    render();
  });

  const selMic = document.getElementById("sel-mic") as HTMLSelectElement | null;
  selMic?.addEventListener("change", () => {
    state.micDeviceId = selMic.value;
  });

  const chkCursor = document.getElementById("chk-cursor") as HTMLInputElement | null;
  chkCursor?.addEventListener("change", () => {
    state.showCursor = chkCursor.checked;
  });

  const chkAllowSw = document.getElementById("chk-allow-sw") as HTMLInputElement | null;
  chkAllowSw?.addEventListener("change", () => {
    state.allowSoftwareFallback = chkAllowSw.checked;
  });

  // Toast actions
  document.querySelectorAll<HTMLButtonElement>(".btn-toast-action").forEach((btn) => {
    btn.addEventListener("click", () => {
      const id = Number.parseInt(btn.dataset.toastId ?? "0", 10);
      const toast = state.toasts.find((t) => t.id === id);
      toast?.onAction?.();
      state.toasts = state.toasts.filter((t) => t.id !== id);
      render();
    });
  });
}

async function bootstrap(): Promise<void> {
  render();

  // Escuta telemetria da transmissão Rust
  await onHostState((telemetry) => {
    state.host = telemetry;
    if (telemetry.error) {
      addToast(`Transmissão interrompida: ${telemetry.error}`);
    }
    render();
  });

  // Consulta atualização assinada ao abrir (nunca instala durante transmissão)
  const update = await checkForAppUpdate();
  if (update) {
    state.availableUpdate = update;
    render();
  }
}

void bootstrap();
