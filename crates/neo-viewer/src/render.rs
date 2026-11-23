use anyhow::{Context, Result};
use neo_capture::D3d11Context;
use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

/// Renderizador D3D11 Flip-Discard com Allow-Tearing usado exclusivamente para diagnósticos do `neo-cli`.
/// (No app desktop Tauri, o espectador usa o `<video>`/DirectComposition nativo do WebView2.)
pub struct D3d11SwapChainRenderer {
    swapchain: IDXGISwapChain1,
    allow_tearing: bool,
}

impl D3d11SwapChainRenderer {
    pub fn for_hwnd(d3d: &D3d11Context, hwnd: isize, width: u32, height: u32) -> Result<Self> {
        let dxgi_device: IDXGIDevice = d3d.device.cast()?;
        let adapter = unsafe { dxgi_device.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32,
            ..Default::default()
        };

        let swapchain = unsafe {
            factory
                .CreateSwapChainForHwnd(
                    &d3d.device,
                    HWND(hwnd as *mut _),
                    &desc,
                    None,
                    None,
                )
                .context("CreateSwapChainForHwnd falhou")?
        };

        Ok(Self {
            swapchain,
            allow_tearing: true,
        })
    }

    pub fn present(&self) -> Result<()> {
        let flags = if self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0)
        };
        unsafe {
            self.swapchain.Present(0, flags).ok()?;
        }
        Ok(())
    }
}
