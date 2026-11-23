use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Frações configuráveis do upload medido para nunca saturar a internet do transmissor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadBudgetFraction {
    /// 25% do upload medido (ideal para jogos competitivos).
    Low,
    /// 50% do upload medido (padrão recomendado).
    Half,
    /// 75% do upload medido (quase toda, ainda deixando folga para jogo/Discord).
    High,
    /// Sem teto do teste de velocidade (limitado pelo preset e pelo TWCC/RTCP em tempo real).
    Unlimited,
}

impl Default for UploadBudgetFraction {
    fn default() -> Self {
        Self::Half
    }
}

impl UploadBudgetFraction {
    pub fn multiplier(self) -> Option<f64> {
        match self {
            Self::Low => Some(0.25),
            Self::Half => Some(0.50),
            Self::High => Some(0.75),
            Self::Unlimited => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadProbeResult {
    pub measured_bps: u32,
    pub baseline_rtt_ms: f64,
    pub peak_rtt_ms: f64,
    pub stopped_by_bufferbloat: bool,
    pub fallback_used: bool,
    pub warning: Option<String>,
}

/// Calcula o orçamento total de upload em bps a partir da capacidade medida/manual e da fração escolhida.
pub fn compute_upload_budget_bps(
    measured_upload_bps: u32,
    fraction: UploadBudgetFraction,
    preset_max_bps: u32,
) -> u32 {
    match fraction.multiplier() {
        Some(mult) => ((measured_upload_bps as f64) * mult).round().clamp(400_000.0, 100_000_000.0) as u32,
        // Em "Sem limite", o teto por espectador é o do preset; liberamos um orçamento global generoso
        // enquanto o TWCC/RTCP continua regulando em tempo real.
        None => preset_max_bps.saturating_mul(10).max(50_000_000),
    }
}

/// Verifica se o salto de RTT acima do RTT base indica bufferbloat (> 25 ms).
pub fn is_bufferbloat_triggered(baseline_rtt_ms: f64, current_rtt_ms: f64) -> bool {
    (current_rtt_ms - baseline_rtt_ms) > 25.0
}

/// Probe HTTP curto (~2 s) contra `/api/probe` do Worker próprio com parada automática por bufferbloat.
pub async fn run_upload_probe(worker_http_url: &str) -> UploadProbeResult {
    let base = worker_http_url.trim().trim_end_matches('/');
    let probe_url = format!("{base}/api/probe");

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    {
        Ok(c) => c,
        Err(e) => return conservative_fallback(format!("Erro ao inicializar HTTP: {e}")),
    };

    // 1. Mede RTT base com 3 pings leves (GET /api/probe)
    let mut rtts = Vec::with_capacity(3);
    for _ in 0..3 {
        let t0 = Instant::now();
        match client.get(&probe_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                rtts.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            Ok(resp) => {
                return conservative_fallback(format!(
                    "Servidor de teste respondeu HTTP {}; usando limite conservador.",
                    resp.status()
                ));
            }
            Err(e) => {
                return conservative_fallback(format!(
                    "Não foi possível medir o upload ({e}); usando limite conservador."
                ));
            }
        }
    }
    rtts.sort_by(|a, b| a.total_cmp(b));
    let baseline_rtt_ms = rtts[rtts.len() / 2];

    // 2. Envia blocos progressivos por até ~2 segundos parando imediatamente se o RTT subir > 25 ms
    let chunk_sizes = [128 * 1024usize, 256 * 1024, 512 * 1024, 1024 * 1024, 1024 * 1024];
    let probe_deadline = Instant::now() + Duration::from_millis(2100);

    let mut total_bytes = 0usize;
    let mut total_upload_secs = 0.0f64;
    let mut best_clean_bps = 0u32;
    let mut peak_rtt_ms = baseline_rtt_ms;
    let mut stopped_by_bufferbloat = false;

    for &size in &chunk_sizes {
        if Instant::now() >= probe_deadline {
            break;
        }
        let payload = vec![0x5Au8; size];
        let t0 = Instant::now();

        // Executa o upload do bloco em paralelo com um ping GET para detectar bufferbloat sob carga
        let upload_fut = client
            .post(&probe_url)
            .header("Content-Type", "application/octet-stream")
            .body(payload)
            .send();

        let rtt_probe_url = probe_url.clone();
        let rtt_client = client.clone();
        let ping_fut = async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let p0 = Instant::now();
            match rtt_client.get(&rtt_probe_url).send().await {
                Ok(r) if r.status().is_success() => Some(p0.elapsed().as_secs_f64() * 1000.0),
                _ => None,
            }
        };

        let (upload_res, loaded_rtt) = tokio::join!(upload_fut, ping_fut);
        let elapsed = t0.elapsed().as_secs_f64().max(0.01);

        if let Some(rtt) = loaded_rtt {
            if rtt > peak_rtt_ms {
                peak_rtt_ms = rtt;
            }
        }

        match upload_res {
            Ok(resp) if resp.status().is_success() => {
                let chunk_bps = ((size as f64) * 8.0 / elapsed) as u32;
                total_bytes += size;
                total_upload_secs += elapsed;

                if let Some(rtt) = loaded_rtt {
                    if is_bufferbloat_triggered(baseline_rtt_ms, rtt) {
                        stopped_by_bufferbloat = true;
                        // Mantém a taxa sustentável medida antes do salto de latência
                        if best_clean_bps == 0 {
                            best_clean_bps = ((chunk_bps as f64) * 0.85) as u32;
                        }
                        info!(
                            baseline_rtt_ms,
                            loaded_rtt_ms = rtt,
                            best_clean_bps,
                            "Teste de upload interrompido cedo por bufferbloat (+>25 ms)"
                        );
                        break;
                    }
                }
                best_clean_bps = best_clean_bps.max(chunk_bps);
            }
            _ => break,
        }
    }

    if total_bytes == 0 {
        return conservative_fallback(
            "O teste de upload não completou nenhum bloco; usando limite conservador.".into(),
        );
    }

    let avg_bps = ((total_bytes as f64) * 8.0 / total_upload_secs.max(0.05)) as u32;
    let measured_bps = if stopped_by_bufferbloat && best_clean_bps > 0 {
        best_clean_bps.min(avg_bps)
    } else {
        avg_bps.max(best_clean_bps)
    }
    .clamp(1_000_000, 200_000_000);

    info!(
        measured_mbps = format!("{:.2}", measured_bps as f64 / 1_000_000.0),
        baseline_rtt_ms = format!("{baseline_rtt_ms:.1}"),
        peak_rtt_ms = format!("{peak_rtt_ms:.1}"),
        stopped_by_bufferbloat,
        "Teste de velocidade de upload concluído"
    );

    UploadProbeResult {
        measured_bps,
        baseline_rtt_ms,
        peak_rtt_ms,
        stopped_by_bufferbloat,
        fallback_used: false,
        warning: None,
    }
}

fn conservative_fallback(reason: String) -> UploadProbeResult {
    warn!("{reason}");
    UploadProbeResult {
        measured_bps: 8_000_000, // com Metade (50%) gera teto conservador de 4 Mbps
        baseline_rtt_ms: 0.0,
        peak_rtt_ms: 0.0,
        stopped_by_bufferbloat: false,
        fallback_used: true,
        warning: Some(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_fractions_match_spec() {
        // Upload de 20 Mbps
        let u = 20_000_000;
        let preset = 8_000_000;
        assert_eq!(compute_upload_budget_bps(u, UploadBudgetFraction::Low, preset), 5_000_000);
        assert_eq!(compute_upload_budget_bps(u, UploadBudgetFraction::Half, preset), 10_000_000);
        assert_eq!(compute_upload_budget_bps(u, UploadBudgetFraction::High, preset), 15_000_000);
        assert!(compute_upload_budget_bps(u, UploadBudgetFraction::Unlimited, preset) >= preset);
    }

    #[test]
    fn bufferbloat_threshold_is_25ms() {
        assert!(!is_bufferbloat_triggered(15.0, 39.5));
        assert!(is_bufferbloat_triggered(15.0, 40.5));
    }
}
