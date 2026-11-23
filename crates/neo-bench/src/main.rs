mod barcode;

use anyhow::{Context, Result};
use barcode::{decode_barcode_from_luma, synthesize_bgra_frame};
use neo_capture::D3d11Context;
use neo_encode::{EncoderBackend, EncoderConfig, H264Encoder};
use neo_transport::LoopbackRtcPair;
use neo_viewer::H264Decoder;
use std::collections::HashSet;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn create_bgra_texture(
    d3d: &D3d11Context,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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

    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr() as *const _,
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };

    let mut tex = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
            .context("CreateTexture2D sintética falhou")?;
    }
    tex.context("CreateTexture2D retornou None")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let ci_mode = args.iter().any(|a| a == "--ci");
    let software_mode = args.iter().any(|a| a == "--software");

    let (width, height, fps, bitrate_bps, total_frames, warmup_frames) = if software_mode {
        // Modo funcional para GitHub Actions sem GPU física (WARP + MFT Software do Windows)
        (1280u32, 720u32, 30u32, 3_000_000u32, 45u16, 5u16)
    } else {
        // Gate de desempenho real em GPU física (1080p60)
        (1920u32, 1080u32, 60u32, 8_000_000u32, 90u16, 10u16)
    };

    println!(
        "=== NeoScreenShare Benchmark ({}) ===",
        if software_mode {
            "SOFTWARE / CI FUNCIONAL"
        } else {
            "HARDWARE GPU / GATE DE DESEMPENHO"
        }
    );

    let d3d = if software_mode {
        D3d11Context::new_warp().context("falha ao inicializar D3D11 WARP")?
    } else {
        D3d11Context::new_hardware().context("GPU D3D11 física obrigatória para neo-bench")?
    };
    println!("Adaptador D3D11: {}", d3d.adapter_name);

    let mut encoder = H264Encoder::new(
        d3d.clone(),
        EncoderConfig {
            width,
            height,
            fps,
            bitrate_bps,
            backend: if software_mode {
                EncoderBackend::Software
            } else {
                EncoderBackend::Hardware
            },
            try_temporal_svc: !software_mode,
        },
    )
    .context("falha ao inicializar H264Encoder")?;

    let mut decoder = H264Decoder::new(d3d.clone(), width, height, !software_mode)
        .context("falha ao inicializar H264Decoder")?;
    let mut rtc_pair = LoopbackRtcPair::connect().context("falha ao conectar loopback WebRTC")?;

    println!(
        "Encoder: {} (Temporal SVC: {}) | Decoder HW: {}",
        encoder.backend_name(),
        encoder.supports_temporal_svc(),
        decoder.is_hardware()
    );

    let mut encode_times = Vec::new();
    let mut decode_times = Vec::new();
    let mut sent_ids: HashSet<u16> = HashSet::new();
    let mut verified_ids: HashSet<u16> = HashSet::new();
    let frame_step_us = 1_000_000u64 / fps as u64;

    for i in 0..(warmup_frames + total_frames) {
        let is_measured = i >= warmup_frames;
        let bgra = synthesize_bgra_frame(width, height, i);
        let tex = create_bgra_texture(&d3d, width, height, &bgra)?;
        let ts_us = (i as u64) * frame_step_us;

        if i == 0 || i == warmup_frames {
            encoder.force_keyframe();
        }
        if is_measured {
            sent_ids.insert(i);
        }

        let encoded_frames = encoder.encode_bgra_texture(&tex, ts_us)?;
        for enc in encoded_frames {
            if is_measured {
                encode_times.push(enc.encode_time_ms);
            }
            let rtp_frames = rtc_pair.send_and_receive(&enc)?;
            for rf in rtp_frames {
                let decoded = decoder.decode(&rf.data, ts_us, true)?;
                for dec in decoded {
                    if let Some(id) = decode_barcode_from_luma(&dec.luma_y, dec.width, dec.height) {
                        if sent_ids.contains(&id) {
                            verified_ids.insert(id);
                            decode_times.push(dec.decode_time_ms);
                        }
                    }
                }
            }
        }
    }

    // Drena últimos quadros no pipeline
    for enc in encoder.flush()? {
        for rf in rtc_pair.send_and_receive(&enc)? {
            for dec in decoder.decode(&rf.data, 0, true)? {
                if let Some(id) = decode_barcode_from_luma(&dec.luma_y, dec.width, dec.height) {
                    if sent_ids.contains(&id) {
                        verified_ids.insert(id);
                        decode_times.push(dec.decode_time_ms);
                    }
                }
            }
        }
    }
    for dec in decoder.drain(true)? {
        if let Some(id) = decode_barcode_from_luma(&dec.luma_y, dec.width, dec.height) {
            if sent_ids.contains(&id) {
                verified_ids.insert(id);
                decode_times.push(dec.decode_time_ms);
            }
        }
    }

    encode_times.sort_by(|a, b| a.total_cmp(b));
    decode_times.sort_by(|a, b| a.total_cmp(b));

    let enc_p50 = percentile(&encode_times, 0.50);
    let enc_p95 = percentile(&encode_times, 0.95);
    let dec_p50 = percentile(&decode_times, 0.50);
    let dec_p95 = percentile(&decode_times, 0.95);
    let verified_ratio = (verified_ids.len() as f64) / (sent_ids.len().max(1) as f64);

    println!("Encode  p50 = {:.2} ms | p95 = {:.2} ms", enc_p50, enc_p95);
    println!("Decode  p50 = {:.2} ms | p95 = {:.2} ms", dec_p50, dec_p95);
    println!(
        "Quadros verificados (encode -> WebRTC RTP -> decode): {}/{} ({:.1}%)",
        verified_ids.len(),
        sent_ids.len(),
        verified_ratio * 100.0
    );

    if ci_mode {
        let mut failures = Vec::new();
        if verified_ratio < 0.95 {
            failures.push(format!(
                "taxa de quadros verificados {:.1}% < 95.0%",
                verified_ratio * 100.0
            ));
        }

        if software_mode {
            // Limites funcionais frouxos para runner de CI em CPU compartilhada
            if enc_p95 > 400.0 {
                failures.push(format!("encode software p95 {:.2} ms > 400.0 ms", enc_p95));
            }
            if dec_p95 > 250.0 {
                failures.push(format!("decode software p95 {:.2} ms > 250.0 ms", dec_p95));
            }
        } else {
            // Gate de desempenho real em GPU física
            if enc_p95 >= 16.0 {
                failures.push(format!("encode GPU p95 {:.2} ms >= 16.0 ms", enc_p95));
            }
            if dec_p95 >= 8.0 {
                failures.push(format!("decode GPU p95 {:.2} ms >= 8.0 ms", dec_p95));
            }
        }

        if !failures.is_empty() {
            anyhow::bail!("GATE FALHOU: {}", failures.join("; "));
        }
        println!("GATE PASSOU COM SUCESSO.");
    }

    Ok(())
}
