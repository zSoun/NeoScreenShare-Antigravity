use anyhow::{anyhow, Context, Result};
use neo_capture::D3d11Context;
use neo_encode::ensure_mf_startup;
use std::time::Instant;
use tracing::{debug, info};
use windows::core::{GUID, Interface};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType,
    IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;

const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

#[derive(Debug, Clone)]
pub struct DecodedVideoFrame {
    pub width: u32,
    pub height: u32,
    /// Plano de luminância Y (width * height bytes) quando `readback_luma == true`.
    pub luma_y: Vec<u8>,
    pub decode_time_ms: f64,
}

/// Decodificador H.264 via Media Foundation (DXVA em GPU ou software para CI).
pub struct H264Decoder {
    d3d: D3d11Context,
    transform: IMFTransform,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    width: u32,
    height: u32,
    provides_samples: bool,
    hardware_active: bool,
    staging: Option<ID3D11Texture2D>,
}

impl H264Decoder {
    pub fn new(d3d: D3d11Context, width: u32, height: u32, prefer_hardware: bool) -> Result<Self> {
        ensure_mf_startup()?;

        let transform: IMFTransform = unsafe {
            CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .context("falha ao instanciar CLSID_MSH264DecoderMFT")?
        };

        // Ativa modo de baixa latência para não acumular quadros no DPB
        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let v = VARIANT::from(true);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v);
            }
        }

        let mut dxgi_manager = None;
        let mut hardware_active = false;

        if prefer_hardware && !d3d.is_warp {
            let d3d11_aware = unsafe {
                transform
                    .GetAttributes()
                    .ok()
                    .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
                    .unwrap_or(0)
                    != 0
            };

            if d3d11_aware {
                let mut reset_token = 0u32;
                let mut mgr: Option<IMFDXGIDeviceManager> = None;
                if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr) }.is_ok() {
                    if let Some(mgr) = mgr {
                        if unsafe { mgr.ResetDevice(&d3d.device, reset_token) }.is_ok()
                            && unsafe {
                                transform
                                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                            }
                            .is_ok()
                        {
                            hardware_active = true;
                            dxgi_manager = Some(mgr);
                        }
                    }
                }
            }
        }

        // Define tipo de entrada H.264
        let in_type = unsafe {
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32(width, height))?;
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32(60, 1))?;
            mt
        };
        unsafe {
            transform
                .SetInputType(0, &in_type, 0)
                .context("SetInputType(H.264) no decoder falhou")?;
        }

        select_nv12_output_type(&transform)?;

        let out_info = unsafe { transform.GetOutputStreamInfo(0)? };
        let provides_samples =
            (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        info!(
            width,
            height,
            hardware_active,
            provides_samples,
            "H264Decoder inicializado"
        );

        Ok(Self {
            d3d,
            transform,
            _dxgi_manager: dxgi_manager,
            width,
            height,
            provides_samples,
            hardware_active,
            staging: None,
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware_active
    }

    /// Decodifica um access unit H.264 Annex-B. Se `readback_luma` for true, devolve o plano Y para verificação de barcode.
    pub fn decode(
        &mut self,
        annex_b: &[u8],
        ts_us: u64,
        readback_luma: bool,
    ) -> Result<Vec<DecodedVideoFrame>> {
        let started = Instant::now();

        let sample = unsafe {
            let s = MFCreateSample()?;
            let buf = MFCreateMemoryBuffer(annex_b.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            buf.Unlock()?;
            buf.SetCurrentLength(annex_b.len() as u32)?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime((ts_us * 10) as i64)?;
            s
        };

        unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("decoder ProcessInput falhou")?;
        }

        self.drain_outputs(started, readback_luma)
    }

    /// Drena quadros finais armazenados no decoder ao encerrar uma sequência de teste.
    pub fn drain(&mut self, readback_luma: bool) -> Result<Vec<DecodedVideoFrame>> {
        let started = Instant::now();
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain_outputs(started, readback_luma)
    }

    fn drain_outputs(
        &mut self,
        started: Instant,
        readback_luma: bool,
    ) -> Result<Vec<DecodedVideoFrame>> {
        let mut frames = Vec::new();
        loop {
            let out_sample = if self.provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample()? };
                let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
                let cap = info.cbSize.max(self.width * self.height * 3 / 2);
                let buf = unsafe { MFCreateMemoryBuffer(cap)? };
                unsafe { s.AddBuffer(&buf)? };
                Some(s)
            };

            let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let res = unsafe { self.transform.ProcessOutput(0, &mut out_bufs, &mut status) };
            let produced = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pSample) };
            let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pEvents) };

            if let Err(e) = res {
                if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    break;
                }
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    select_nv12_output_type(&self.transform)?;
                    let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
                    self.provides_samples =
                        (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                    if let Ok(cur_mt) = unsafe { self.transform.GetOutputCurrentType(0) } {
                        if let Ok(packed) = unsafe { cur_mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
                            let w = (packed >> 32) as u32;
                            let h = (packed & 0xFFFF_FFFF) as u32;
                            if w > 0 && h > 0 {
                                self.width = w;
                                self.height = h;
                            }
                        }
                    }
                    debug!(w = self.width, h = self.height, "decoder stream change negociado");
                    continue;
                }
                return Err(anyhow!("decoder ProcessOutput falhou: {e}"));
            }

            let decode_time_ms = started.elapsed().as_secs_f64() * 1000.0;
            let Some(sample) = produced else {
                continue;
            };

            let luma_y = if readback_luma {
                self.extract_luma(&sample)?
            } else {
                Vec::new()
            };

            frames.push(DecodedVideoFrame {
                width: self.width,
                height: self.height,
                luma_y,
                decode_time_ms,
            });
        }
        Ok(frames)
    }

    fn extract_luma(&mut self, sample: &IMFSample) -> Result<Vec<u8>> {
        let buf = unsafe { sample.GetBufferByIndex(0)? };

        // Caminho GPU (DXVA): lê o plano Y da textura NV12 via staging texture
        if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
            let mut raw_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            unsafe {
                dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_ptr)?;
            }
            if raw_ptr.is_null() {
                anyhow::bail!("IMFDXGIBuffer::GetResource retornou ponteiro nulo");
            }
            let tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_ptr) };
            let subresource = unsafe { dxgi_buf.GetSubresourceIndex()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };

            let need_staging = match &self.staging {
                Some(st) => {
                    let mut sd = D3D11_TEXTURE2D_DESC::default();
                    unsafe { st.GetDesc(&mut sd) };
                    sd.Width != desc.Width || sd.Height != desc.Height || sd.Format != desc.Format
                }
                None => true,
            };
            if need_staging {
                let mut sd = desc;
                sd.ArraySize = 1;
                sd.MipLevels = 1;
                sd.BindFlags = 0;
                sd.MiscFlags = 0;
                sd.Usage = D3D11_USAGE_STAGING;
                sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut st = None;
                unsafe {
                    self.d3d.device.CreateTexture2D(&sd, None, Some(&mut st))?;
                }
                self.staging = st;
            }

            let staging = self.staging.as_ref().unwrap();
            unsafe {
                self.d3d
                    .context
                    .CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, subresource, None);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.d3d
                    .context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            }
            let pitch = mapped.RowPitch as usize;
            let w = self.width as usize;
            let h = self.height as usize;
            let mut luma = vec![0u8; w * h];
            unsafe {
                let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h);
                for y in 0..h {
                    luma[y * w..(y + 1) * w].copy_from_slice(&src[y * pitch..y * pitch + w]);
                }
                self.d3d.context.Unmap(staging, 0);
            }
            return Ok(luma);
        }

        // Caminho CPU (software MFT): buffer NV12 contíguo em RAM
        let contig = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        unsafe { contig.Lock(&mut ptr, None, Some(&mut cur_len))? };
        let w = self.width as usize;
        let h = self.height as usize;
        let needed = (w * h).min(cur_len as usize);
        let luma = unsafe { std::slice::from_raw_parts(ptr, needed).to_vec() };
        unsafe { contig.Unlock()? };
        Ok(luma)
    }
}

fn select_nv12_output_type(transform: &IMFTransform) -> Result<()> {
    let mut idx = 0u32;
    loop {
        let mt: IMFMediaType = match unsafe { transform.GetOutputAvailableType(0, idx) } {
            Ok(t) => t,
            Err(_) => break,
        };
        if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
            if sub == MFVideoFormat_NV12 {
                unsafe { transform.SetOutputType(0, &mt, 0)? };
                return Ok(());
            }
        }
        idx += 1;
    }
    anyhow::bail!("decoder H.264 não ofereceu saída NV12")
}

#[inline]
fn pack_u32(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}
