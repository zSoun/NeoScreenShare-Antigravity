use anyhow::Result;
use neo_audio::{list_active_audio_programs, list_input_devices};
use neo_capture::{list_all_sources, D3d11Context};
use neo_core::run_upload_probe;
use neo_encode::probe_hardware_encoder;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("sources") => {
            println!("=== Monitores e Janelas ===");
            for src in list_all_sources(Some(std::process::id()))? {
                println!(
                    "- [{}] {:?} {} ({}x{}, pid={:?})",
                    src.id, src.kind, src.title, src.width, src.height, src.pid
                );
            }
            println!("\n=== Programas com áudio ativo ===");
            for prog in list_active_audio_programs(std::process::id())? {
                println!("- PID {}: {} ({})", prog.pid, prog.name, prog.exe);
            }
            println!("\n=== Microfones ===");
            for mic in list_input_devices()? {
                println!(
                    "- {}{}",
                    mic.name,
                    if mic.is_default { " (Padrão)" } else { "" }
                );
            }
        }
        Some("caps") => {
            let d3d = D3d11Context::new_hardware()?;
            let caps = probe_hardware_encoder()?;
            println!("GPU D3D11: {}", d3d.adapter_name);
            println!("Encoder H.264 Hardware: {}", caps.has_hardware_h264);
            println!("Nome MFT: {:?}", caps.hardware_name);
        }
        Some("probe") => {
            let url = args
                .get(2)
                .map(|s| s.as_str())
                .unwrap_or("https://neoscreenshare.vctx64.workers.dev");
            println!("Testando upload contra {url}/api/probe ...");
            let res = run_upload_probe(url).await;
            println!(
                "Upload medido: {:.2} Mbps | RTT base: {:.1} ms | RTT pico: {:.1} ms | Parou por bufferbloat: {}",
                res.measured_bps as f64 / 1_000_000.0,
                res.baseline_rtt_ms,
                res.peak_rtt_ms,
                res.stopped_by_bufferbloat
            );
            if let Some(w) = res.warning {
                println!("Aviso: {w}");
            }
        }
        _ => {
            println!("NeoScreenShare CLI (v0.3.0)");
            println!("Uso:");
            println!("  neo-cli sources        Lista monitores, janelas, apps com áudio e microfones");
            println!("  neo-cli caps           Verifica GPU D3D11 e encoder H.264 de hardware");
            println!("  neo-cli probe [url]    Executa teste de velocidade de upload sensível a bufferbloat");
        }
    }
    Ok(())
}
