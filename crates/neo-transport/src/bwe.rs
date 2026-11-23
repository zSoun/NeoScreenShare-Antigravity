use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Modo de entrega de vídeo escolhido individualmente para cada espectador no fan-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewerDeliveryMode {
    /// Recebe todos os quadros do encoder (60 ou 30 fps).
    Full,
    /// GPU suporta Temporal SVC: recebe apenas a camada base (metade do fps), sem baixar a qualidade dos demais.
    BaseLayerOnly,
    /// Conexão muito abaixo da mediana: recebe apenas quadros IDR (keyframes) + aviso de conexão fraca.
    KeyframesOnly,
}

#[derive(Debug, Clone)]
pub struct ViewerNetSample {
    pub peer_id: String,
    pub bwe_bps: u32,
    pub rtt_ms: f64,
    pub loss_fraction: f64,
    pub mode: ViewerDeliveryMode,
}

#[derive(Debug, Clone)]
pub struct BandwidthDecision {
    /// Bitrate alvo que deve ser aplicado no único encoder H.264.
    pub encoder_target_bps: u32,
    /// Orçamento de upload por espectador (`total_budget / N`).
    pub per_viewer_budget_bps: u32,
    /// Mediana das estimativas de banda dos espectadores.
    pub median_viewer_bps: u32,
    /// Pior perda entre os espectadores em modo Full/BaseLayer (sinal de congestionamento do host).
    pub congestion_signal: bool,
    /// Modo de entrega atribuído a cada `peer_id`.
    pub viewer_modes: HashMap<String, ViewerDeliveryMode>,
    /// Verdadeiro se algum espectador está em `KeyframesOnly` (exige IDR periódico a cada ~1.5 s).
    pub needs_periodic_keyframes: bool,
}

/// Controlador central de banda para fan-out P2P (1 encoder → N espectadores).
///
/// Regras:
/// 1. O total enviado nunca ultrapassa `total_upload_budget_bps`: teto por espectador = `budget / N`.
/// 2. O encoder segue a **mediana** da banda dos espectadores (nunca o pior), limitado pelo preset e por `budget / N`.
/// 3. Espectadores muito lentos caem para `BaseLayerOnly` (se houver Temporal SVC) ou `KeyframesOnly` + aviso.
pub struct SwarmBandwidthController {
    pub preset_max_bps: u32,
    pub total_upload_budget_bps: u32,
    pub supports_temporal_svc: bool,
    viewers: HashMap<String, ViewerNetSample>,
}

impl SwarmBandwidthController {
    pub fn new(preset_max_bps: u32, total_upload_budget_bps: u32, supports_temporal_svc: bool) -> Self {
        Self {
            preset_max_bps,
            total_upload_budget_bps,
            supports_temporal_svc,
            viewers: HashMap::new(),
        }
    }

    pub fn add_viewer(&mut self, peer_id: String, initial_bps: u32) {
        self.viewers.insert(
            peer_id.clone(),
            ViewerNetSample {
                peer_id,
                bwe_bps: initial_bps,
                rtt_ms: 20.0,
                loss_fraction: 0.0,
                mode: ViewerDeliveryMode::Full,
            },
        );
    }

    pub fn remove_viewer(&mut self, peer_id: &str) {
        self.viewers.remove(peer_id);
    }

    pub fn update_viewer_bwe(&mut self, peer_id: &str, bwe_bps: u32) {
        if let Some(v) = self.viewers.get_mut(peer_id) {
            v.bwe_bps = bwe_bps.clamp(150_000, 30_000_000);
        }
    }

    pub fn update_viewer_stats(&mut self, peer_id: &str, rtt_ms: f64, loss_fraction: f64) {
        if let Some(v) = self.viewers.get_mut(peer_id) {
            v.rtt_ms = rtt_ms;
            v.loss_fraction = loss_fraction.clamp(0.0, 1.0);
        }
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.len()
    }

    pub fn evaluate(&mut self) -> BandwidthDecision {
        let count = self.viewers.len();
        let audio_reserve_bps: u32 = 160_000; // reserva para Opus programa + mic + overhead RTP

        if count == 0 {
            let cap = self
                .preset_max_bps
                .min(self.total_upload_budget_bps.saturating_sub(audio_reserve_bps))
                .max(350_000);
            return BandwidthDecision {
                encoder_target_bps: cap,
                per_viewer_budget_bps: self.total_upload_budget_bps,
                median_viewer_bps: cap,
                congestion_signal: false,
                viewer_modes: HashMap::new(),
                needs_periodic_keyframes: false,
            };
        }

        let per_viewer_budget = (self.total_upload_budget_bps / (count as u32))
            .saturating_sub(audio_reserve_bps)
            .max(300_000);

        let mut bwe_list: Vec<u32> = self.viewers.values().map(|v| v.bwe_bps).collect();
        bwe_list.sort_unstable();
        let median_bwe = bwe_list[bwe_list.len() / 2];

        let encoder_target = self
            .preset_max_bps
            .min(per_viewer_budget)
            .min(median_bwe)
            .max(350_000);

        let mut viewer_modes = HashMap::with_capacity(count);
        let mut needs_periodic_keyframes = false;
        let mut congested_majority = 0usize;

        for (id, sample) in self.viewers.iter_mut() {
            let ratio = sample.bwe_bps as f64 / (encoder_target as f64);
            let mode = if self.supports_temporal_svc {
                if ratio < 0.32 {
                    ViewerDeliveryMode::KeyframesOnly
                } else if ratio < 0.62 {
                    ViewerDeliveryMode::BaseLayerOnly
                } else {
                    ViewerDeliveryMode::Full
                }
            } else if ratio < 0.42 {
                ViewerDeliveryMode::KeyframesOnly
            } else {
                ViewerDeliveryMode::Full
            };

            if mode == ViewerDeliveryMode::KeyframesOnly {
                needs_periodic_keyframes = true;
            }
            if sample.loss_fraction > 0.04 || sample.bwe_bps < encoder_target {
                congested_majority += 1;
            }
            sample.mode = mode;
            viewer_modes.insert(id.clone(), mode);
        }

        // Sinaliza congestionamento geral quando pelo menos metade dos espectadores está sofrendo
        let congestion_signal = congested_majority * 2 >= count;

        BandwidthDecision {
            encoder_target_bps: encoder_target,
            per_viewer_budget_bps: per_viewer_budget,
            median_viewer_bps: median_bwe,
            congestion_signal,
            viewer_modes,
            needs_periodic_keyframes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_follows_median_and_never_exceeds_upload_budget_per_viewer() {
        // Upload orçamento = 12 Mbps, preset = 8 Mbps, com SVC
        let mut ctrl = SwarmBandwidthController::new(8_000_000, 12_000_000, true);
        ctrl.add_viewer("v1".into(), 9_000_000);
        ctrl.add_viewer("v2".into(), 8_500_000);
        ctrl.add_viewer("v3".into(), 1_800_000); // espectador lento

        // 3 espectadores => 12 Mbps / 3 = 4 Mbps - 160 kbps = 3.84 Mbps por espectador
        // Mediana = 8.5 Mbps => encoder = min(8M, 3.84M, 8.5M) = 3.84 Mbps
        let dec = ctrl.evaluate();
        assert_eq!(dec.encoder_target_bps, 3_840_000);
        assert_eq!(dec.viewer_modes["v1"], ViewerDeliveryMode::Full);
        assert_eq!(dec.viewer_modes["v2"], ViewerDeliveryMode::Full);
        // 1.8M / 3.84M = 0.468 -> BaseLayerOnly (SVC) sem afetar v1/v2
        assert_eq!(dec.viewer_modes["v3"], ViewerDeliveryMode::BaseLayerOnly);
        assert!(!dec.needs_periodic_keyframes);
    }

    #[test]
    fn slow_viewer_gets_keyframes_only_without_svc() {
        let mut ctrl = SwarmBandwidthController::new(8_000_000, 30_000_000, false);
        ctrl.add_viewer("v1".into(), 8_000_000);
        ctrl.add_viewer("v2".into(), 7_500_000);
        ctrl.add_viewer("v3".into(), 1_200_000);

        let dec = ctrl.evaluate();
        assert_eq!(dec.encoder_target_bps, 7_500_000);
        assert_eq!(dec.viewer_modes["v1"], ViewerDeliveryMode::Full);
        assert_eq!(dec.viewer_modes["v2"], ViewerDeliveryMode::Full);
        assert_eq!(dec.viewer_modes["v3"], ViewerDeliveryMode::KeyframesOnly);
        assert!(dec.needs_periodic_keyframes);
    }
}
