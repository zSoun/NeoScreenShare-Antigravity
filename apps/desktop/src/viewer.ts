import type { IceServer, SignalData } from "@neo/protocol";

export interface ViewerCallbacks {
  sendSignal: (toPeerId: string, data: SignalData) => void;
  onStateChange: (state: ViewerSessionState) => void;
}

export interface ViewerSessionState {
  watchingPeerId: string | null;
  streamId: string | null;
  connected: boolean;
  weakConnection: boolean;
  pausedByHost: boolean;
  hasMicTrack: boolean;
  resolutionText: string;
}

/**
 * Espectador WebRTC nativo rodando no WebView2 (`RTCPeerConnection` + `<video>` + 2 `<audio>`).
 * - Assiste apenas 1 transmissão por vez; ao trocar ou sair envia `stop` imediatamente para economizar o upload do transmissor.
 * - Separa a 1ª trilha Opus (som do programa/jogo) da 2ª trilha Opus (microfone) com volumes independentes.
 */
export class WebViewerController {
  private pc: RTCPeerConnection | null = null;
  private iceServers: RTCIceServer[] = [{ urls: ["stun:stun.cloudflare.com:3478"] }];
  private targetPeerId: string | null = null;
  private targetStreamId: string | null = null;
  private audioTrackCount = 0;
  private programVolume = 1.0;
  private micVolume = 1.0;
  private weakConnection = false;
  private pausedByHost = false;
  private statsTimer: number | null = null;
  private resolutionText = "";

  private readonly videoEl: HTMLVideoElement;
  private readonly programAudioEl: HTMLAudioElement;
  private readonly micAudioEl: HTMLAudioElement;

  constructor(
    videoEl: HTMLVideoElement,
    private readonly callbacks: ViewerCallbacks,
  ) {
    this.videoEl = videoEl;
    this.videoEl.muted = true; // Som é reproduzido pelos 2 canais independentes abaixo
    this.videoEl.autoplay = true;
    this.videoEl.playsInline = true;

    this.programAudioEl = document.createElement("audio");
    this.programAudioEl.autoplay = true;

    this.micAudioEl = document.createElement("audio");
    this.micAudioEl.autoplay = true;
  }

  setIceServers(ice?: IceServer[]): void {
    if (ice && ice.length > 0) {
      this.iceServers = ice.map((s) => ({
        urls: s.urls,
        username: s.username,
        credential: s.credential,
      }));
    }
  }

  setProgramVolume(v: number): void {
    this.programVolume = Math.max(0, Math.min(1, v));
    this.programAudioEl.volume = this.programVolume;
  }

  setMicVolume(v: number): void {
    this.micVolume = Math.max(0, Math.min(1, v));
    this.micAudioEl.volume = this.micVolume;
  }

  currentTarget(): { peerId: string; streamId: string } | null {
    if (!this.targetPeerId || !this.targetStreamId) return null;
    return { peerId: this.targetPeerId, streamId: this.targetStreamId };
  }

  /** Inicia visualização de uma transmissão (fecha imediatamente a anterior com `stop`). */
  watch(peerId: string, streamId: string): void {
    if (this.targetPeerId === peerId && this.targetStreamId === streamId && this.pc) {
      return;
    }
    this.stop();
    this.targetPeerId = peerId;
    this.targetStreamId = streamId;
    this.weakConnection = false;
    this.pausedByHost = false;
    this.audioTrackCount = 0;
    this.resolutionText = "";

    this.callbacks.sendSignal(peerId, { type: "watch", stream: streamId });
    this.emitState(false);
  }

  /** Encerra imediatamente a transmissão atual e envia `stop` ao transmissor. */
  stop(): void {
    if (this.statsTimer !== null) {
      window.clearInterval(this.statsTimer);
      this.statsTimer = null;
    }
    if (this.targetPeerId && this.targetStreamId) {
      this.callbacks.sendSignal(this.targetPeerId, {
        type: "stop",
        stream: this.targetStreamId,
      });
    }
    if (this.pc) {
      this.pc.close();
      this.pc = null;
    }
    this.videoEl.srcObject = null;
    this.programAudioEl.srcObject = null;
    this.micAudioEl.srcObject = null;
    this.targetPeerId = null;
    this.targetStreamId = null;
    this.audioTrackCount = 0;
    this.weakConnection = false;
    this.pausedByHost = false;
    this.resolutionText = "";
    this.emitState(false);
  }

  async handleSignal(fromPeerId: string, data: SignalData): Promise<void> {
    if (fromPeerId !== this.targetPeerId) return;

    if (data.type === "status" && data.stream === this.targetStreamId) {
      if (typeof data.weakConnection === "boolean") {
        this.weakConnection = data.weakConnection;
      }
      if (typeof data.paused === "boolean") {
        this.pausedByHost = data.paused;
      }
      this.emitState(this.pc?.connectionState === "connected");
      return;
    }

    if (data.type === "offer" && data.stream === this.targetStreamId) {
      if (this.pc) {
        this.pc.close();
      }
      this.audioTrackCount = 0;
      const pc = new RTCPeerConnection({ iceServers: this.iceServers });
      this.pc = pc;

      pc.onicecandidate = (ev) => {
        if (ev.candidate && this.targetPeerId && this.targetStreamId) {
          this.callbacks.sendSignal(this.targetPeerId, {
            type: "candidate",
            stream: this.targetStreamId,
            candidate: ev.candidate.candidate,
            sdpMid: ev.candidate.sdpMid,
          });
        }
      };

      pc.onconnectionstatechange = () => {
        this.emitState(pc.connectionState === "connected");
      };

      pc.ontrack = (ev) => {
        const track = ev.track;
        if (track.kind === "video") {
          const ms = new MediaStream([track]);
          this.videoEl.srcObject = ms;
          void this.videoEl.play().catch(() => {});
        } else if (track.kind === "audio") {
          const ms = new MediaStream([track]);
          const audioTransceivers = pc
            .getTransceivers()
            .filter((t) => t.receiver.track?.kind === "audio");
          const isMic =
            track.id === "audio-mic" ||
            (track.id !== "audio-program" &&
              audioTransceivers.length >= 2 &&
              ev.transceiver === audioTransceivers[1]);

          if (isMic) {
            this.micAudioEl.srcObject = ms;
            this.micAudioEl.volume = this.micVolume;
            void this.micAudioEl.play().catch(() => {});
          } else {
            this.programAudioEl.srcObject = ms;
            this.programAudioEl.volume = this.programVolume;
            void this.programAudioEl.play().catch(() => {});
          }
          this.audioTrackCount = Math.max(this.audioTrackCount, isMic ? 2 : 1);
          this.emitState(pc.connectionState === "connected");
        }
      };

      await pc.setRemoteDescription({ type: "offer", sdp: data.sdp });
      const answer = await pc.createAnswer();
      await pc.setLocalDescription(answer);

      if (answer.sdp && this.targetPeerId && this.targetStreamId) {
        this.callbacks.sendSignal(this.targetPeerId, {
          type: "answer",
          stream: this.targetStreamId,
          sdp: answer.sdp,
        });
      }

      this.statsTimer = window.setInterval(() => {
        if (this.videoEl.videoWidth > 0 && this.videoEl.videoHeight > 0) {
          this.resolutionText = `${this.videoEl.videoWidth}×${this.videoEl.videoHeight}`;
          this.emitState(this.pc?.connectionState === "connected");
        }
      }, 1000);
      return;
    }

    if (data.type === "candidate" && this.pc) {
      try {
        await this.pc.addIceCandidate({
          candidate: data.candidate,
          sdpMid: data.sdpMid ?? undefined,
        });
      } catch {
        // ignora candidatos tardios
      }
    }
  }

  private emitState(connected: boolean): void {
    this.callbacks.onStateChange({
      watchingPeerId: this.targetPeerId,
      streamId: this.targetStreamId,
      connected,
      weakConnection: this.weakConnection,
      pausedByHost: this.pausedByHost,
      hasMicTrack: this.audioTrackCount >= 2,
      resolutionText: this.resolutionText,
    });
  }
}
