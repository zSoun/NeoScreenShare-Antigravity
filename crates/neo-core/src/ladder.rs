use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityPreset {
    /// Bitrate máximo do preset a 60 fps (4_000_000 / 8_000_000 / 15_000_000).
    pub base_bitrate_60fps_bps: u32,
    /// FPS escolhido pelo usuário (60 ou 30). Modo 30 fps usa ~60% do bitrate.
    pub target_fps: u32,
    pub max_width: u32,
    pub max_height: u32,
}

impl Default for QualityPreset {
    fn default() -> Self {
        Self {
            base_bitrate_60fps_bps: 8_000_000,
            target_fps: 60,
            max_width: 1920,
            max_height: 1080,
        }
    }
}

impl QualityPreset {
    pub fn effective_max_bitrate_bps(&self) -> u32 {
        if self.target_fps <= 30 {
            ((self.base_bitrate_60fps_bps as f64) * 0.60).round() as u32
        } else {
            self.base_bitrate_60fps_bps
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityRung {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Piso útil de bitrate (abaixo disto o degrau vira borrão e devemos descer de degrau).
    pub floor_bps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LadderDecision {
    pub rung: QualityRung,
    pub bitrate_bps: u32,
    pub resolution_changed: bool,
    pub fps_changed: bool,
}

/// Escada adaptativa de qualidade (Bitrate → 60→30 fps → Resolução no D3D11 VideoProcessor).
///
/// - Descida rápida (~1 s abaixo do piso útil ou sob congestionamento).
/// - Subida lenta (1 degrau por vez após ~10 s estável com folga de 25%).
/// - Backoff exponencial (10 s → 20 s → 40 s → 60 s) se congestionar logo após subir.
pub struct AdaptationLadder {
    rungs: Vec<QualityRung>,
    current_idx: usize,
    current_bitrate_bps: u32,
    max_bitrate_bps: u32,
    below_floor_since: Option<Instant>,
    stable_since: Instant,
    last_step_up: Option<Instant>,
    climb_wait: Duration,
}

impl AdaptationLadder {
    pub fn new(preset: QualityPreset, now: Instant) -> Self {
        let mut rungs = Vec::new();
        let cap_w = (preset.max_width & !1).clamp(960, 1920);
        let cap_h = (preset.max_height & !1).clamp(540, 1080);

        if preset.target_fps >= 60 {
            rungs.push(QualityRung {
                width: cap_w,
                height: cap_h,
                fps: 60,
                floor_bps: 2_500_000,
            });
        }
        rungs.push(QualityRung {
            width: cap_w,
            height: cap_h,
            fps: 30,
            floor_bps: 1_600_000,
        });
        if cap_h > 720 {
            rungs.push(QualityRung {
                width: 1280,
                height: 720,
                fps: 30,
                floor_bps: 950_000,
            });
        }
        if cap_h > 540 {
            rungs.push(QualityRung {
                width: 960,
                height: 540,
                fps: 30,
                floor_bps: 450_000,
            });
        }

        let max_bps = preset.effective_max_bitrate_bps();
        Self {
            rungs,
            current_idx: 0,
            current_bitrate_bps: max_bps,
            max_bitrate_bps: max_bps,
            below_floor_since: None,
            stable_since: now,
            last_step_up: None,
            climb_wait: Duration::from_secs(10),
        }
    }

    pub fn current_rung(&self) -> QualityRung {
        self.rungs[self.current_idx]
    }

    pub fn current_bitrate_bps(&self) -> u32 {
        self.current_bitrate_bps
    }

    pub fn climb_wait(&self) -> Duration {
        self.climb_wait
    }

    /// Atualiza a escada com o `target_bps` vindo do controlador de banda + sinal de congestionamento.
    pub fn update(
        &mut self,
        target_bps: u32,
        congested: bool,
        now: Instant,
    ) -> LadderDecision {
        let clamped_target = target_bps.clamp(350_000, self.max_bitrate_bps);
        let prev_rung = self.rungs[self.current_idx];

        // Ajuste de bitrate: desce imediatamente, sobe suavemente (máx +10% por atualização)
        if clamped_target < self.current_bitrate_bps {
            self.current_bitrate_bps = clamped_target;
        } else if !congested {
            let max_step = ((self.current_bitrate_bps as f64) * 1.10) as u32;
            self.current_bitrate_bps = clamped_target.min(max_step);
        }

        // Verifica necessidade de DESCER de degrau (rápido: ~1 s abaixo do piso útil)
        let current_floor = self.rungs[self.current_idx].floor_bps;
        let can_step_down = self.current_idx + 1 < self.rungs.len();

        if can_step_down && (self.current_bitrate_bps < current_floor || (congested && self.current_bitrate_bps <= current_floor + 150_000)) {
            let since = *self.below_floor_since.get_or_insert(now);
            self.stable_since = now;

            if now.duration_since(since) >= Duration::from_secs(1) {
                // Se congestionou menos de 15 s após uma subida, aplica backoff exponencial na espera de subida
                if let Some(up_at) = self.last_step_up {
                    if now.duration_since(up_at) < Duration::from_secs(15) {
                        self.climb_wait = (self.climb_wait * 2).min(Duration::from_secs(60));
                    }
                }

                // Desce para o primeiro degrau cujo piso comporte o bitrate atual (ou o último degrau)
                let mut new_idx = self.current_idx + 1;
                while new_idx + 1 < self.rungs.len()
                    && self.current_bitrate_bps < self.rungs[new_idx].floor_bps
                {
                    new_idx += 1;
                }
                self.current_idx = new_idx;
                self.below_floor_since = None;
                self.stable_since = now;
            }
        } else {
            self.below_floor_since = None;
            if congested {
                self.stable_since = now;
            }
        }

        // Verifica possibilidade de SUBIR 1 degrau (devagar: após `climb_wait` estável e folga de +25%)
        if !congested && self.current_idx > 0 {
            let next_rung = self.rungs[self.current_idx - 1];
            let required_bps = ((next_rung.floor_bps as f64) * 1.25) as u32;
            if clamped_target >= required_bps {
                if now.duration_since(self.stable_since) >= self.climb_wait {
                    self.current_idx -= 1;
                    self.last_step_up = Some(now);
                    self.stable_since = now;
                }
            } else {
                self.stable_since = now;
            }
        }

        let next = self.rungs[self.current_idx];
        LadderDecision {
            rung: next,
            bitrate_bps: self.current_bitrate_bps,
            resolution_changed: next.width != prev_rung.width || next.height != prev_rung.height,
            fps_changed: next.fps != prev_rung.fps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_30fps_uses_60_percent_bitrate() {
        let p = QualityPreset {
            base_bitrate_60fps_bps: 8_000_000,
            target_fps: 30,
            max_width: 1920,
            max_height: 1080,
        };
        assert_eq!(p.effective_max_bitrate_bps(), 4_800_000);
    }

    #[test]
    fn ladder_drops_fast_climbs_slow_and_applies_backoff() {
        let t0 = Instant::now();
        let mut ladder = AdaptationLadder::new(QualityPreset::default(), t0);
        assert_eq!(ladder.current_rung().fps, 60);
        assert_eq!(ladder.current_rung().height, 1080);

        // Queda brusca para 1.2 Mbps: começa contagem em t0 + 100ms, desce em t0 + 1.2s para 720p30
        let d1 = ladder.update(1_200_000, true, t0 + Duration::from_millis(100));
        assert_eq!(d1.rung.height, 1080);
        let d2 = ladder.update(1_200_000, true, t0 + Duration::from_millis(1200));
        assert_eq!(d2.rung.height, 720);
        assert_eq!(d2.rung.fps, 30);
        assert!(d2.resolution_changed);

        // Banda recupera para 6 Mbps: após 5 s ainda não sobe
        let t_rec = t0 + Duration::from_secs(2);
        let _ = ladder.update(6_000_000, false, t_rec);
        let d3 = ladder.update(6_000_000, false, t_rec + Duration::from_secs(5));
        assert_eq!(d3.rung.height, 720);

        // Após 10.5 s estáveis sobe APENAS 1 degrau (720p30 -> 1080p30)
        let t_up = t_rec + Duration::from_millis(10_500);
        let d4 = ladder.update(6_000_000, false, t_up);
        assert_eq!(d4.rung.height, 1080);
        assert_eq!(d4.rung.fps, 30);
        assert!(d4.resolution_changed);

        // Congestiona logo 2 s depois de subir -> cai de novo e dobra o backoff de 10 s para 20 s
        let _ = ladder.update(1_100_000, true, t_up + Duration::from_secs(2));
        let d5 = ladder.update(1_100_000, true, t_up + Duration::from_millis(3200));
        assert_eq!(d5.rung.height, 720);
        assert_eq!(ladder.climb_wait(), Duration::from_secs(20));
    }
}
