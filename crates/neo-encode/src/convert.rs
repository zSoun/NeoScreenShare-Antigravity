use anyhow::{Context, Result};
use neo_capture::D3d11Context;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

/// Conversor BGRA8 -> NV12 + redimensionamento inteiramente na GPU via `ID3D11VideoProcessor`.
/// Mantém um ring buffer de texturas NV12 na GPU para zero-copy com o MFT Media Foundation.
pub struct GpuBgraToNv12 {
    d3d: D3d11Context,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    ring_textures: Vec<ID3D11Texture2D>,
    ring_views: Vec<ID3D11VideoProcessorOutputView>,
    ring_idx: usize,
}

impl GpuBgraToNv12 {
    pub fn new(
        d3d: &D3d11Context,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = d3d
            .device
            .cast()
            .context("GPU não expõe ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = d3d
            .context
            .cast()
            .context("contexto D3D11 não expõe ID3D11VideoContext")?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator falhou")?
        };
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor falhou")?
        };

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        // Ring buffer de 4 superfícies NV12 na GPU (evita stall enquanto o MFT assíncrono codifica)
        const RING_SIZE: usize = 4;
        let mut ring_textures = Vec::with_capacity(RING_SIZE);
        let mut ring_views = Vec::with_capacity(RING_SIZE);

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        for _ in 0..RING_SIZE {
            let mut tex = None;
            unsafe {
                d3d.device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                    .context("CreateTexture2D(NV12) falhou")?;
            }
            let tex = tex.context("CreateTexture2D(NV12) retornou None")?;
            let mut view = None;
            unsafe {
                video_device
                    .CreateVideoProcessorOutputView(&tex, &enumerator, &out_view_desc, Some(&mut view))
                    .context("CreateVideoProcessorOutputView falhou")?;
            }
            let view = view.context("CreateVideoProcessorOutputView retornou None")?;
            ring_textures.push(tex);
            ring_views.push(view);
        }

        Ok(Self {
            d3d: d3d.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            src_w,
            src_h,
            dst_w,
            dst_h,
            ring_textures,
            ring_views,
            ring_idx: 0,
        })
    }

    pub fn dimensions(&self) -> (u32, u32, u32, u32) {
        (self.src_w, self.src_h, self.dst_w, self.dst_h)
    }

    /// Converte uma textura BGRA8 na GPU para a próxima textura NV12 do ring buffer (zero cópias CPU).
    pub fn convert(&mut self, bgra_src: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };

        let mut in_view = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    bgra_src,
                    &self.enumerator,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .context("CreateVideoProcessorInputView falhou")?;
        }
        let in_view = in_view.context("input view nulo")?;

        let idx = self.ring_idx;
        self.ring_idx = (self.ring_idx + 1) % self.ring_textures.len();

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        let mut streams = [stream];
        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.ring_views[idx], 0, &streams)
        };

        // Libera a referência de input view mantida em ManuallyDrop
        unsafe {
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
        }
        blt_res.context("VideoProcessorBlt BGRA->NV12 falhou")?;

        // Garante submissão do comando GPU antes do MFT consumir a superfície
        unsafe {
            self.d3d.context.Flush();
        }

        Ok(self.ring_textures[idx].clone())
    }
}

/// Conversão BGRA (textura D3D11) -> buffer NV12 em RAM usada EXCLUSIVAMENTE no modo software (`--software` / fallback CPU).
pub fn texture_bgra_to_nv12_cpu(
    d3d: &D3d11Context,
    bgra_tex: &ID3D11Texture2D,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { bgra_tex.GetDesc(&mut desc) };

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
    }
    let staging = staging.context("staging texture nula")?;
    unsafe {
        d3d.context.CopyResource(&staging, bgra_tex);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    }

    let src_w = desc.Width as usize;
    let src_h = desc.Height as usize;
    let pitch = mapped.RowPitch as usize;
    let bytes = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, pitch * src_h) };

    let nv12 = bgra_slice_to_nv12(bytes, src_w, src_h, pitch, dst_w as usize, dst_h as usize);

    unsafe {
        d3d.context.Unmap(&staging, 0);
    }
    Ok(nv12)
}

/// Converte buffer BGRA8 para NV12 (BT.709 limited range) com redimensionamento nearest/box simples.
pub fn bgra_slice_to_nv12(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    src_pitch: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let y_size = dst_w * dst_h;
    let uv_size = dst_w * (dst_h / 2);
    let mut out = vec![0u8; y_size + uv_size];
    let (y_plane, uv_plane) = out.split_at_mut(y_size);

    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        let row = &bgra[sy * src_pitch..];
        let y_row = &mut y_plane[dy * dst_w..(dy + 1) * dst_w];
        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let px = sx * 4;
            let b = row[px] as i32;
            let g = row[px + 1] as i32;
            let r = row[px + 2] as i32;
            // BT.709 limited range (16..235)
            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[dx] = y.clamp(16, 235) as u8;
        }
    }

    for cy in 0..(dst_h / 2) {
        let sy = ((cy * 2) * src_h) / dst_h;
        let row = &bgra[sy * src_pitch..];
        let uv_row = &mut uv_plane[cy * dst_w..(cy + 1) * dst_w];
        for cx in 0..(dst_w / 2) {
            let sx = ((cx * 2) * src_w) / dst_w;
            let px = sx * 4;
            let b = row[px] as i32;
            let g = row[px + 1] as i32;
            let r = row[px + 2] as i32;
            let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            uv_row[cx * 2] = u.clamp(16, 240) as u8;
            uv_row[cx * 2 + 1] = v.clamp(16, 240) as u8;
        }
    }

    out
}
