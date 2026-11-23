pub mod device;
pub mod dxgi;
pub mod preview;
pub mod sources;
pub mod wgc;

pub use device::D3d11Context;
pub use dxgi::{DxgiDuplicator, DxgiPoll, FsePrivacyGuard};
pub use preview::capture_preview_jpeg;
pub use sources::{
    foreground_window_info, list_all_sources, list_monitors, list_windows, monitor_for_window,
    CaptureSource, ScreenRect, SourceKind,
};
pub use wgc::{CapturedFrame, WgcCapturer};

use anyhow::Result;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Evento produzido pela sessão unificada de captura (WGC + fallback DXGI FSE com guarda de privacidade).
pub enum CaptureEvent {
    Frame(CapturedFrame),
    /// Modo DXGI pausado por privacidade (Alt-Tab / popup); espectador vê aviso "pausado".
    PausedPrivacy,
    /// Retomou captura após pausa de privacidade (host deve solicitar keyframe IDR).
    ResumedFromPrivacy,
}

pub struct CaptureSession {
    d3d: D3d11Context,
    source: CaptureSource,
    wgc: WgcCapturer,
    dxgi: Option<DxgiDuplicator>,
    last_wgc_frame: Instant,
    paused_privacy: bool,
}

impl CaptureSession {
    pub fn start(d3d: D3d11Context, source: CaptureSource, show_cursor: bool) -> Result<Self> {
        let wgc = WgcCapturer::start(&d3d, source.kind, source.handle, show_cursor)?;
        Ok(Self {
            d3d,
            source,
            wgc,
            dxgi: None,
            last_wgc_frame: Instant::now(),
            paused_privacy: false,
        })
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        self.wgc.set_cursor_visible(visible);
    }

    /// Aguarda o próximo quadro ou mudança de estado (pausa/retomada de privacidade no fallback DXGI).
    pub fn next_event(&mut self, timeout: Duration) -> Option<CaptureEvent> {
        // Se estamos em modo fallback DXGI para janela em Tela Cheia Exclusiva:
        if let Some(dxgi) = &self.dxgi {
            // Se o WGC voltou a produzir quadros (jogo saiu de FSE), retornamos ao WGC
            if let Ok(frame) = self.wgc.receiver().try_recv() {
                info!("WGC voltou a entregar quadros; encerrando fallback DXGI");
                self.dxgi = None;
                self.last_wgc_frame = Instant::now();
                if self.paused_privacy {
                    self.paused_privacy = false;
                    return Some(CaptureEvent::ResumedFromPrivacy);
                }
                return Some(CaptureEvent::Frame(frame));
            }

            match dxgi.poll_frame(timeout.as_millis().min(50) as u32) {
                Ok(DxgiPoll::Frame(frame)) => {
                    if self.paused_privacy {
                        self.paused_privacy = false;
                        return Some(CaptureEvent::ResumedFromPrivacy);
                    }
                    return Some(CaptureEvent::Frame(frame));
                }
                Ok(DxgiPoll::PausedPrivacy) => {
                    if !self.paused_privacy {
                        self.paused_privacy = true;
                        return Some(CaptureEvent::PausedPrivacy);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                    return None;
                }
                Ok(DxgiPoll::Timeout) => return None,
                Err(e) => {
                    warn!("fallback DXGI perdeu contexto ({e}); voltando a aguardar WGC");
                    self.dxgi = None;
                    return None;
                }
            }
        }

        // Caminho principal: WGC
        match self.wgc.receiver().recv_timeout(timeout) {
            Ok(frame) => {
                self.last_wgc_frame = Instant::now();
                Some(CaptureEvent::Frame(frame))
            }
            Err(_) => {
                // Verifica se uma janela capturada entrou em Tela Cheia Exclusiva (FSE) real
                if self.source.kind == SourceKind::Window
                    && self.last_wgc_frame.elapsed() > Duration::from_millis(800)
                {
                    self.try_activate_fse_dxgi_fallback();
                }
                None
            }
        }
    }

    fn try_activate_fse_dxgi_fallback(&mut self) {
        let Some(target_pid) = self.source.pid else {
            return;
        };
        let Some((hmon, mon_rect)) = monitor_for_window(self.source.handle) else {
            return;
        };
        let guard = FsePrivacyGuard::new(target_pid, mon_rect);
        // Só ativa DXGI se a janela do jogo realmente estiver em primeiro plano cobrindo o monitor inteiro
        if !guard.check_now() {
            return;
        }
        match DxgiDuplicator::start(&self.d3d, hmon, Some(guard)) {
            Ok(dupl) => {
                info!(
                    pid = target_pid,
                    "Janela entrou em Tela Cheia Exclusiva; fallback DXGI ativado com guarda de privacidade"
                );
                self.dxgi = Some(dupl);
            }
            Err(e) => {
                warn!("não foi possível ativar fallback DXGI: {e}");
            }
        }
    }
}
