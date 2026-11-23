use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;

/// Contexto D3D11 compartilhado entre captura, conversão BGRA->NV12 e codificação Media Foundation.
#[derive(Clone)]
pub struct D3d11Context {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub is_warp: bool,
    pub adapter_name: String,
}

// Seguro enviar entre threads pois `ID3D11Multithread::SetMultithreadProtected(true)` é ativado na criação.
unsafe impl Send for D3d11Context {}
unsafe impl Sync for D3d11Context {}

impl D3d11Context {
    /// Cria dispositivo D3D11 na GPU física com suporte a BGRA, Vídeo e acesso multithread.
    pub fn new_hardware() -> Result<Self> {
        Self::create(false)
    }

    /// Cria dispositivo D3D11 WARP (software) para testes em CI sem GPU física.
    pub fn new_warp() -> Result<Self> {
        Self::create(true)
    }

    fn create(use_warp: bool) -> Result<Self> {
        let driver = if use_warp {
            D3D_DRIVER_TYPE_WARP
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if !use_warp {
            flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }

        let mut device = None;
        let mut context = None;

        unsafe {
            let res = D3D11CreateDevice(
                None,
                driver,
                windows::Win32::Foundation::HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            );
            if res.is_err() && !use_warp {
                // Alguns drivers mais antigos rejeitam D3D11_CREATE_DEVICE_VIDEO_SUPPORT explicitamente
                D3D11CreateDevice(
                    None,
                    driver,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("falha ao criar ID3D11Device de hardware")?;
            } else {
                res.context("falha ao criar ID3D11Device")?;
            }
        }

        let device = device.context("D3D11CreateDevice retornou device nulo")?;
        let context = context.context("D3D11CreateDevice retornou context nulo")?;

        // Proteção multithread obrigatória para compartilhar o device entre WGC, VideoProcessor e MFT
        let mt: ID3D11Multithread = device
            .cast()
            .context("falha ao obter ID3D11Multithread")?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }

        let adapter_name = query_adapter_name(&device).unwrap_or_else(|_| {
            if use_warp {
                "Microsoft Basic Render Driver (WARP)".to_string()
            } else {
                "GPU D3D11".to_string()
            }
        });

        Ok(Self {
            device,
            context,
            is_warp: use_warp,
            adapter_name,
        })
    }

    /// Converte o ID3D11Device para o IDirect3DDevice WinRT exigido pelo Windows.Graphics.Capture.
    pub fn to_winrt_device(&self) -> Result<IDirect3DDevice> {
        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .context("falha ao converter ID3D11Device em IDXGIDevice")?;
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .context("CreateDirect3D11DeviceFromDXGIDevice falhou")?
        };
        inspectable
            .cast::<IDirect3DDevice>()
            .context("falha ao obter IDirect3DDevice WinRT")
    }

    /// Localiza o IDXGIOutput correspondente a um HMONITOR (para fallback DXGI Desktop Duplication).
    pub fn find_output_for_monitor(&self, target_hmonitor: isize) -> Result<IDXGIOutput> {
        let dxgi_device: IDXGIDevice = self.device.cast()?;
        let adapter = unsafe { dxgi_device.GetAdapter()? };
        let mut idx = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(idx) } {
                Ok(o) => o,
                Err(_) => break,
            };
            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor.0 as isize == target_hmonitor {
                return Ok(output);
            }
            idx += 1;
        }
        anyhow::bail!("saída DXGI não encontrada para o monitor {target_hmonitor}");
    }
}

fn query_adapter_name(device: &ID3D11Device) -> Result<String> {
    let dxgi_device: IDXGIDevice = device.cast()?;
    let adapter = unsafe { dxgi_device.GetAdapter()? };
    let desc = unsafe { adapter.GetDesc()? };
    let end = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    Ok(String::from_utf16_lossy(&desc.Description[..end]))
}
