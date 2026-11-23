use crate::device::D3d11Context;
use crate::sources::SourceKind;
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Quadro capturado inteiramente na GPU (sem cópia para CPU).
#[derive(Clone)]
pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
    pub timestamp_us: u64,
    pub from_dxgi: bool,
}

unsafe impl Send for CapturedFrame {}

pub struct WgcCapturer {
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
    rx: Receiver<CapturedFrame>,
    closed: Arc<AtomicBool>,
}

impl WgcCapturer {
    pub fn start(
        d3d: &D3d11Context,
        kind: SourceKind,
        handle: isize,
        show_cursor: bool,
    ) -> Result<Self> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("falha ao obter IGraphicsCaptureItemInterop (Windows 10 1903+ necessário)")?;

        let item: GraphicsCaptureItem = unsafe {
            match kind {
                SourceKind::Screen => interop
                    .CreateForMonitor(HMONITOR(handle as *mut _))
                    .context("CreateForMonitor falhou")?,
                SourceKind::Window => interop
                    .CreateForWindow(HWND(handle as *mut _))
                    .context("CreateForWindow falhou")?,
            }
        };

        let size: SizeInt32 = item.Size().context("item.Size() falhou")?;
        let winrt_device = d3d.to_winrt_device()?;
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded falhou")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession falhou")?;

        // Remove borda amarela quando o Windows permite (Win11 / Win10 2104+)
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(show_cursor);

        let (tx, rx): (Sender<CapturedFrame>, Receiver<CapturedFrame>) =
            crossbeam_channel::bounded(2);
        let closed = Arc::new(AtomicBool::new(false));
        let started_at = Instant::now();

        let d3d_cb = d3d.clone();
        let closed_cb = closed.clone();
        struct SendWinrtDevice(IDirect3DDevice);
        unsafe impl Send for SendWinrtDevice {}
        impl SendWinrtDevice {
            fn inner(&self) -> &IDirect3DDevice {
                &self.0
            }
        }
        let winrt_dev_cb = SendWinrtDevice(winrt_device.clone());
        let last_size = std::sync::Mutex::new(size);

        frame_pool
            .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(
                move |pool, _| {
                    if closed_cb.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(pool) = pool.as_ref() else {
                        return Ok(());
                    };
                    let Ok(frame) = pool.TryGetNextFrame() else {
                        return Ok(());
                    };
                    let Ok(content_size) = frame.ContentSize() else {
                        return Ok(());
                    };

                    if let Ok(mut prev_size) = last_size.lock() {
                        if content_size.Width != prev_size.Width
                            || content_size.Height != prev_size.Height
                        {
                            if content_size.Width > 0 && content_size.Height > 0 {
                                let _ = pool.Recreate(
                                    winrt_dev_cb.inner(),
                                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                    2,
                                    content_size,
                                );
                                *prev_size = content_size;
                            }
                        }
                    }

                    let Ok(surface) = frame.Surface() else {
                        return Ok(());
                    };
                    let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
                        return Ok(());
                    };
                    let Ok(src_tex) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
                        return Ok(());
                    };

                    let w = content_size.Width.max(1) as u32;
                    let h = content_size.Height.max(1) as u32;
                    if let Ok(owned) = copy_gpu_texture(&d3d_cb, &src_tex, w, h) {
                        let now = Instant::now();
                        let frame_msg = CapturedFrame {
                            texture: owned,
                            width: w,
                            height: h,
                            captured_at: now,
                            timestamp_us: now.duration_since(started_at).as_micros() as u64,
                            from_dxgi: false,
                        };
                        // Nunca bloqueia o callback do WinRT: descarta o quadro antigo se o canal encher
                        let _ = tx.try_send(frame_msg);
                    }
                    Ok(())
                },
            ))
            .context("falha ao registrar FrameArrived no WGC")?;

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture falhou")?;

        Ok(Self {
            frame_pool,
            session,
            _item: item,
            rx,
            closed,
        })
    }

    pub fn receiver(&self) -> &Receiver<CapturedFrame> {
        &self.rx
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        let _ = self.session.SetIsCursorCaptureEnabled(visible);
    }

    pub fn stop(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Copia textura GPU -> GPU sem tocar na CPU.
pub(crate) fn copy_gpu_texture(
    d3d: &D3d11Context,
    src: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src.GetDesc(&mut src_desc) };

    let dst_desc = D3D11_TEXTURE2D_DESC {
        Width: width.min(src_desc.Width),
        Height: height.min(src_desc.Height),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut dst: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&dst_desc, None, Some(&mut dst))
            .context("CreateTexture2D falhou na cópia GPU")?;
    }
    let dst = dst.context("CreateTexture2D retornou None")?;

    unsafe {
        if dst_desc.Width == src_desc.Width && dst_desc.Height == src_desc.Height {
            d3d.context.CopyResource(&dst, src);
        } else {
            let src_box = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: dst_desc.Width,
                bottom: dst_desc.Height,
                back: 1,
            };
            d3d.context
                .CopySubresourceRegion(&dst, 0, 0, 0, 0, src, 0, Some(&src_box));
        }
    }

    Ok(dst)
}
