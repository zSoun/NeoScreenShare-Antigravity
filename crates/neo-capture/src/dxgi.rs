use crate::device::D3d11Context;
use crate::sources::{foreground_window_info, ScreenRect};
use crate::wgc::{copy_gpu_texture, CapturedFrame};
use anyhow::{Context, Result};
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

/// Guarda de privacidade para fallback DXGI Desktop Duplication de janela em Tela Cheia Exclusiva.
/// Só libera o quadro se a janela em primeiro plano pertencer ao mesmo processo do jogo E cobrir o monitor inteiro.
#[derive(Debug, Clone, Copy)]
pub struct FsePrivacyGuard {
    pub target_pid: u32,
    pub monitor_rect: ScreenRect,
}

impl FsePrivacyGuard {
    pub fn new(target_pid: u32, monitor_rect: ScreenRect) -> Self {
        Self {
            target_pid,
            monitor_rect,
        }
    }

    /// Avalia a regra rígida de privacidade a partir das informações da janela em primeiro plano.
    pub fn allows_emit(&self, foreground: Option<(isize, u32, ScreenRect)>) -> bool {
        let Some((_hwnd, fg_pid, fg_rect)) = foreground else {
            return false;
        };
        fg_pid == self.target_pid && fg_rect.covers(&self.monitor_rect)
    }

    /// Consulta o Windows e verifica se é seguro emitir o quadro agora.
    pub fn check_now(&self) -> bool {
        self.allows_emit(foreground_window_info())
    }
}

pub enum DxgiPoll {
    Frame(CapturedFrame),
    Timeout,
    PausedPrivacy,
}

/// Fallback DXGI Desktop Duplication na GPU para jogos em Tela Cheia Exclusiva (FSE).
pub struct DxgiDuplicator {
    d3d: D3d11Context,
    dupl: IDXGIOutputDuplication,
    started_at: Instant,
    privacy_guard: Option<FsePrivacyGuard>,
}

impl DxgiDuplicator {
    pub fn start(
        d3d: &D3d11Context,
        hmonitor: isize,
        privacy_guard: Option<FsePrivacyGuard>,
    ) -> Result<Self> {
        let output = d3d.find_output_for_monitor(hmonitor)?;
        let output1: IDXGIOutput1 = output
            .cast()
            .context("falha ao obter IDXGIOutput1 para Desktop Duplication")?;
        let dupl = unsafe {
            output1
                .DuplicateOutput(&d3d.device)
                .context("IDXGIOutput1::DuplicateOutput falhou")?
        };

        Ok(Self {
            d3d: d3d.clone(),
            dupl,
            started_at: Instant::now(),
            privacy_guard,
        })
    }

    pub fn poll_frame(&self, timeout_ms: u32) -> Result<DxgiPoll> {
        if let Some(guard) = self.privacy_guard {
            if !guard.check_now() {
                return Ok(DxgiPoll::PausedPrivacy);
            }
        }

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let hr = unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };

        if let Err(e) = hr {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(DxgiPoll::Timeout);
            }
            return Err(e.into());
        }

        let result = (|| -> Result<DxgiPoll> {
            // Revalida privacidade logo após adquirir o quadro para evitar corrida durante Alt-Tab
            if let Some(guard) = self.privacy_guard {
                if !guard.check_now() {
                    return Ok(DxgiPoll::PausedPrivacy);
                }
            }

            let res = resource.context("AcquireNextFrame retornou recurso vazio")?;
            let src_tex: ID3D11Texture2D = res.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut desc) };

            let owned = copy_gpu_texture(&self.d3d, &src_tex, desc.Width, desc.Height)?;
            let now = Instant::now();
            Ok(DxgiPoll::Frame(CapturedFrame {
                texture: owned,
                width: desc.Width,
                height: desc.Height,
                captured_at: now,
                timestamp_us: now.duration_since(self.started_at).as_micros() as u64,
                from_dxgi: true,
            }))
        })();

        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_guard_allows_only_same_pid_covering_full_monitor() {
        let monitor = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let guard = FsePrivacyGuard::new(4242, monitor);

        // Jogo em tela cheia no monitor -> permitido
        assert!(guard.allows_emit(Some((1, 4242, monitor))));

        // Alt-Tab para outro programa (ex: Discord ou Explorer) -> bloqueado
        assert!(!guard.allows_emit(Some((2, 9999, monitor))));

        // Popup/notificação do mesmo processo que não cobre o monitor inteiro -> bloqueado
        let popup = ScreenRect {
            left: 400,
            top: 300,
            right: 1200,
            bottom: 700,
        };
        assert!(!guard.allows_emit(Some((3, 4242, popup))));

        // Sem janela em primeiro plano -> bloqueado
        assert!(!guard.allows_emit(None));
    }
}
