use crate::convert::{texture_bgra_to_nv12_cpu, GpuBgraToNv12};
use crate::nal::{infer_temporal_layer, is_idr_access_unit};
use anyhow::{anyhow, Context, Result};
use neo_capture::D3d11Context;
use serde::{Deserialize, Serialize};
use std::sync::Once;
use std::time::Instant;
use tracing::{debug, info};
use windows::core::{GUID, Interface};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFStartup, MFTEnumEx, MFMediaType_Video, MFSampleExtension_CleanPoint, MFSTARTUP_NOSOCKET,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, METransformHaveOutput,
    METransformNeedInput,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VARIANT;

// GUIDs oficiais do CodecAPI (codecapi.h)
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_ENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AV_ENC_VIDEO_TEMPORAL_LAYER_COUNT: GUID =
    GUID::from_u128(0x19caebff_b74d_4cfd_8c27_c2f9d97d5f52);

const RATE_CONTROL_CBR: u32 = 0; // eAVEncCommonRateControlMode_CBR
const H264_PROFILE_MAIN: u32 = 77; // eAVEncH264VProfile_Main

static MF_INIT: Once = Once::new();

pub fn ensure_mf_startup() -> Result<()> {
    let mut err: Option<anyhow::Error> = None;
    MF_INIT.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            err = Some(anyhow!("MFStartup falhou: {e}"));
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderBackend {
    Hardware,
    Software,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderCapabilities {
    pub has_hardware_h264: bool,
    pub hardware_name: Option<String>,
    pub supports_temporal_svc: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub backend: EncoderBackend,
    pub try_temporal_svc: bool,
}

/// Pacote H.264 Annex-B codificado a partir de um único quadro.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    /// 0 = camada base (sempre necessária), 1 = camada temporal descartável (quando SVC ativo).
    pub temporal_layer: u8,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub encode_time_ms: f64,
}

/// Verifica se existe um MFT H.264 de hardware (NVENC / AMF / QSV) disponível neste PC.
pub fn probe_hardware_encoder() -> Result<EncoderCapabilities> {
    ensure_mf_startup()?;
    let activates = enum_h264_hardware_mfts()?;
    if let Some(first) = activates.first() {
        let name = read_friendly_name(first).unwrap_or_else(|| "Encoder H.264 Hardware".into());
        Ok(EncoderCapabilities {
            has_hardware_h264: true,
            hardware_name: Some(name),
            supports_temporal_svc: false, // confirmado na inicialização real com o driver
        })
    } else {
        Ok(EncoderCapabilities {
            has_hardware_h264: false,
            hardware_name: None,
            supports_temporal_svc: false,
        })
    }
}

pub struct H264Encoder {
    d3d: D3d11Context,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    converter: Option<GpuBgraToNv12>,
    config: EncoderConfig,
    backend_name: String,
    is_async: bool,
    provides_samples: bool,
    supports_temporal_svc: bool,
    pending_need_inputs: u32,
    frame_index: u64,
    force_next_idr: bool,
}

impl H264Encoder {
    pub fn new(d3d: D3d11Context, config: EncoderConfig) -> Result<Self> {
        ensure_mf_startup()?;

        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let config = EncoderConfig {
            width,
            height,
            ..config
        };

        let (transform, backend_name, is_hw) = match config.backend {
            EncoderBackend::Hardware => {
                if d3d.is_warp {
                    anyhow::bail!("encoder de hardware requer GPU física (D3D11 não-WARP)");
                }
                let activates = enum_h264_hardware_mfts()?;
                let first = activates
                    .first()
                    .ok_or_else(|| anyhow!("nenhum encoder H.264 de hardware (NVENC/AMF/QSV) encontrado"))?;
                let name = read_friendly_name(first).unwrap_or_else(|| "H.264 Hardware MFT".into());
                let mft: IMFTransform = unsafe {
                    first
                        .ActivateObject()
                        .context("ActivateObject no MFT H.264 de hardware falhou")?
                };
                (mft, name, true)
            }
            EncoderBackend::Software => {
                let mft: IMFTransform = unsafe {
                    CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                        .context("falha ao instanciar CLSID_MSH264EncoderMFT (software)")?
                };
                (mft, "Microsoft H.264 Software MFT".to_string(), false)
            }
        };

        // Destrava MFT assíncrono se necessário
        let mut is_async = false;
        let mut event_gen = None;
        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .context("falha ao destravar MFT assíncrono")?;
                    is_async = true;
                    event_gen = Some(
                        transform
                            .cast::<IMFMediaEventGenerator>()
                            .context("MFT assíncrono não expõe IMFMediaEventGenerator")?,
                    );
                }
            }
        }

        // Vincula o dispositivo D3D11 físico no MFT de hardware (zero-copy GPU)
        let dxgi_manager = if is_hw {
            let mut reset_token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr)
                    .context("MFCreateDXGIDeviceManager falhou")?;
            }
            let mgr = mgr.context("IMFDXGIDeviceManager nulo")?;
            unsafe {
                mgr.ResetDevice(&d3d.device, reset_token)
                    .context("IMFDXGIDeviceManager::ResetDevice falhou")?;
                let raw_ptr = mgr.as_raw() as usize;
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_ptr)
                    .context("MFT_MESSAGE_SET_D3D_MANAGER falhou")?;
            }
            Some(mgr)
        } else {
            None
        };

        let codec_api = transform.cast::<ICodecAPI>().ok();

        // Ativa baixa latência e 0 B-frames ANTES de negociar os tipos (exigido pelo MFT Software)
        if let Some(api) = &codec_api {
            let _ = set_codec_bool(api, &CODECAPI_AV_LOW_LATENCY_MODE, true);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
        }

        // Configura Media Types (saída H.264 primeiro, depois entrada NV12)
        let out_type = build_h264_output_type(config.width, config.height, config.fps, config.bitrate_bps)?;
        unsafe {
            transform
                .SetOutputType(0, &out_type, 0)
                .context("SetOutputType(H.264) falhou")?;
        }

        let in_type = build_nv12_input_type(config.width, config.height, config.fps)?;
        unsafe {
            transform
                .SetInputType(0, &in_type, 0)
                .context("SetInputType(NV12) falhou")?;
        }

        // Configura baixa latência + sem B-frames + GOP longo + sonda Temporal SVC via ICodecAPI
        let mut supports_temporal_svc = false;
        if let Some(api) = &codec_api {
            let _ = set_codec_bool(api, &CODECAPI_AV_LOW_LATENCY_MODE, true);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE, RATE_CONTROL_CBR);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, config.bitrate_bps);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_MPV_GOP_SIZE, config.fps.saturating_mul(10).max(60));
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 35);

            if is_hw && config.try_temporal_svc {
                if set_codec_u32(api, &CODECAPI_AV_ENC_VIDEO_TEMPORAL_LAYER_COUNT, 2).is_ok() {
                    supports_temporal_svc = true;
                    info!(backend = %backend_name, "Temporal SVC (2 camadas) ativado no MFT H.264");
                } else {
                    debug!(backend = %backend_name, "GPU MFT não suporta Temporal SVC; usando fallback de keyframes para espectadores lentos");
                }
            }
        }

        let out_info = unsafe { transform.GetOutputStreamInfo(0)? };
        let provides_samples =
            (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        info!(
            backend = %backend_name,
            width = config.width,
            height = config.height,
            fps = config.fps,
            bitrate_kbps = config.bitrate_bps / 1000,
            is_async,
            supports_temporal_svc,
            "H264Encoder inicializado"
        );

        Ok(Self {
            d3d,
            transform,
            codec_api,
            event_gen,
            _dxgi_manager: dxgi_manager,
            converter: None,
            config,
            backend_name,
            is_async,
            provides_samples,
            supports_temporal_svc,
            pending_need_inputs: 0,
            frame_index: 0,
            force_next_idr: true,
        })
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    pub fn supports_temporal_svc(&self) -> bool {
        self.supports_temporal_svc
    }

    pub fn config(&self) -> EncoderConfig {
        self.config
    }

    /// Solicita um quadro IDR (keyframe) imediato no próximo quadro codificado.
    pub fn force_keyframe(&mut self) {
        self.force_next_idr = true;
    }

    /// Atualiza o bitrate médio do encoder em voo sem derrubar a transmissão.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) {
        let clamped = bitrate_bps.clamp(300_000, 20_000_000);
        if clamped == self.config.bitrate_bps {
            return;
        }
        self.config.bitrate_bps = clamped;
        if let Some(api) = &self.codec_api {
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, clamped);
        }
    }

    /// Codifica uma textura D3D11 BGRA8 (zero-copy na GPU no modo hardware).
    pub fn encode_bgra_texture(
        &mut self,
        bgra_tex: &ID3D11Texture2D,
        timestamp_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>> {
        let started = Instant::now();
        let sample = match self.config.backend {
            EncoderBackend::Hardware => {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { bgra_tex.GetDesc(&mut desc) };

                let need_new_conv = match &self.converter {
                    Some(c) => {
                        let (sw, sh, dw, dh) = c.dimensions();
                        sw != desc.Width
                            || sh != desc.Height
                            || dw != self.config.width
                            || dh != self.config.height
                    }
                    None => true,
                };
                if need_new_conv {
                    self.converter = Some(GpuBgraToNv12::new(
                        &self.d3d,
                        desc.Width,
                        desc.Height,
                        self.config.width,
                        self.config.height,
                    )?);
                }

                let nv12_tex = self.converter.as_mut().unwrap().convert(bgra_tex)?;
                create_dxgi_sample(&nv12_tex, timestamp_us, self.config.fps)?
            }
            EncoderBackend::Software => {
                let nv12_bytes = texture_bgra_to_nv12_cpu(
                    &self.d3d,
                    bgra_tex,
                    self.config.width,
                    self.config.height,
                )?;
                create_memory_sample(&nv12_bytes, timestamp_us, self.config.fps)?
            }
        };

        self.encode_sample(sample, timestamp_us, started)
    }

    /// Codifica diretamente um buffer NV12 já pronto (útil em testes unitários).
    pub fn encode_nv12_bytes(
        &mut self,
        nv12: &[u8],
        timestamp_us: u64,
    ) -> Result<Vec<EncodedVideoFrame>> {
        let started = Instant::now();
        let sample = create_memory_sample(nv12, timestamp_us, self.config.fps)?;
        self.encode_sample(sample, timestamp_us, started)
    }

    fn encode_sample(
        &mut self,
        sample: IMFSample,
        timestamp_us: u64,
        started: Instant,
    ) -> Result<Vec<EncodedVideoFrame>> {
        if self.force_next_idr {
            if let Some(api) = &self.codec_api {
                let _ = set_codec_u32(api, &CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME, 1);
            }
            self.force_next_idr = false;
        }

        let mut outputs = Vec::new();

        if self.is_async {
            let gen = self
                .event_gen
                .clone()
                .ok_or_else(|| anyhow!("event generator ausente em MFT assíncrono"))?;

            // Aguarda METransformNeedInput (coletando quaisquer saídas pendentes no caminho)
            while self.pending_need_inputs == 0 {
                let ev = unsafe { gen.GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
                let ev_type = unsafe { ev.GetType()? };
                if ev_type == METransformNeedInput.0 as u32 {
                    self.pending_need_inputs += 1;
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some(frame) = self.pull_output_sample(timestamp_us, started)? {
                        outputs.push(frame);
                    }
                }
            }

            self.pending_need_inputs -= 1;
            unsafe {
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .context("ProcessInput (async MFT) falhou")?;
            }
            self.frame_index += 1;

            // Drena evento(s) imediatos até receber saída ou próximo NeedInput
            loop {
                let ev = unsafe { gen.GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
                let ev_type = unsafe { ev.GetType()? };
                if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some(frame) = self.pull_output_sample(timestamp_us, started)? {
                        outputs.push(frame);
                    }
                    break;
                } else if ev_type == METransformNeedInput.0 as u32 {
                    self.pending_need_inputs += 1;
                    // Nos primeiros quadros de warm-up o MFT pode pedir outro input antes da primeira saída
                    break;
                }
            }
        } else {
            // MFT síncrono (ex.: Microsoft H.264 Software MFT)
            unsafe {
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .context("ProcessInput (sync MFT) falhou")?;
            }
            self.frame_index += 1;

            loop {
                match self.pull_output_sample(timestamp_us, started) {
                    Ok(Some(frame)) => outputs.push(frame),
                    Ok(None) => break,
                    Err(e) => return Err(e),
                }
            }
        }

        Ok(outputs)
    }

    /// Drena quadros finais do encoder (útil no final do benchmark).
    pub fn flush(&mut self) -> Result<Vec<EncodedVideoFrame>> {
        let started = Instant::now();
        let mut out = Vec::new();
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if !self.is_async {
            while let Ok(Some(frame)) = self.pull_output_sample(0, started) {
                out.push(frame);
            }
        }
        Ok(out)
    }

    fn pull_output_sample(
        &mut self,
        fallback_ts_us: u64,
        started: Instant,
    ) -> Result<Option<EncodedVideoFrame>> {
        let out_sample = if self.provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample()? };
            let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
            let cap = info.cbSize.max(512 * 1024);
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

        let produced_sample = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pEvents) };

        if let Err(e) = res {
            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                if let Ok(new_type) = unsafe { self.transform.GetOutputAvailableType(0, 0) } {
                    let _ = unsafe { self.transform.SetOutputType(0, &new_type, 0) };
                }
                return Ok(None);
            }
            return Err(anyhow!("ProcessOutput falhou: {e}"));
        }

        let Some(sample) = produced_sample else {
            return Ok(None);
        };

        let bytes = read_sample_bytes(&sample)?;
        if bytes.is_empty() {
            return Ok(None);
        }

        let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } != 0;
        let is_keyframe = clean_point || is_idr_access_unit(&bytes);
        let temporal_layer = infer_temporal_layer(&bytes, self.supports_temporal_svc);
        let ts_us = unsafe { sample.GetSampleTime() }
            .map(|t| (t.max(0) as u64) / 10)
            .unwrap_or(fallback_ts_us);

        Ok(Some(EncodedVideoFrame {
            data: bytes,
            is_keyframe,
            temporal_layer,
            width: self.config.width,
            height: self.config.height,
            timestamp_us: ts_us,
            encode_time_ms: started.elapsed().as_secs_f64() * 1000.0,
        }))
    }
}

fn enum_h264_hardware_mfts() -> Result<Vec<IMFActivate>> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };

    let mut pp_activate: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;

    let flags = MFT_ENUM_FLAG_HARDWARE
        | MFT_ENUM_FLAG_ASYNCMFT
        | MFT_ENUM_FLAG_SYNCMFT
        | MFT_ENUM_FLAG_SORTANDFILTER;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&out_info),
            &mut pp_activate,
            &mut count,
        )
        .context("MFTEnumEx(H.264 HW) falhou")?;
    }

    let mut list = Vec::new();
    if !pp_activate.is_null() && count > 0 {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(pp_activate, count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    list.push(act);
                }
            }
            CoTaskMemFree(Some(pp_activate as *const _));
        }
    }
    Ok(list)
}

fn read_friendly_name(act: &IMFActivate) -> Option<String> {
    use windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute;
    unsafe {
        let len = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).ok()?;
        let mut buf = vec![0u16; (len + 1) as usize];
        let mut actual = 0u32;
        act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut actual))
            .ok()?;
        Some(String::from_utf16_lossy(&buf[..actual as usize]))
    }
}

fn build_h264_output_type(w: u32, h: u32, fps: u32, bitrate_bps: u32) -> Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32(w, h))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32(fps, 1))?;
        mt.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_MAIN)?;
        Ok(mt)
    }
}

fn build_nv12_input_type(w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32(w, h))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32(fps, 1))?;
        Ok(mt)
    }
}

fn create_dxgi_sample(nv12_tex: &ID3D11Texture2D, ts_us: u64, fps: u32) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        let buf: IMFMediaBuffer =
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                .context("MFCreateDXGISurfaceBuffer falhou")?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime((ts_us * 10) as i64)?;
        sample.SetSampleDuration((10_000_000 / fps.max(1)) as i64)?;
        Ok(sample)
    }
}

fn create_memory_sample(nv12: &[u8], ts_us: u64, fps: u32) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        let buf = MFCreateMemoryBuffer(nv12.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
        buf.Unlock()?;
        buf.SetCurrentLength(nv12.len() as u32)?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime((ts_us * 10) as i64)?;
        sample.SetSampleDuration((10_000_000 / fps.max(1)) as i64)?;
        Ok(sample)
    }
}

fn read_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
        let out = slice.to_vec();
        buf.Unlock()?;
        Ok(out)
    }
}

fn set_codec_u32(api: &ICodecAPI, guid: &GUID, val: u32) -> Result<()> {
    let v = VARIANT::from(val);
    unsafe { api.SetValue(guid, &v)? };
    Ok(())
}

fn set_codec_bool(api: &ICodecAPI, guid: &GUID, val: bool) -> Result<()> {
    let v = VARIANT::from(val);
    unsafe { api.SetValue(guid, &v)? };
    Ok(())
}

#[inline]
fn pack_u32(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}
