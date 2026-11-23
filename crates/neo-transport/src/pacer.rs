use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct PacedPacket {
    pub destination: SocketAddr,
    pub payload: Vec<u8>,
    pub priority: bool,
}

/// Pacer token-bucket que suaviza rajadas UDP para proteger o roteador do transmissor.
/// Pacotes prioritários (STUN/DTLS/RTCP) passam na frente sem esperar fila de mídia.
pub struct UdpPacer {
    rate_bytes_per_sec: f64,
    burst_bytes: f64,
    tokens: f64,
    last_refill: Instant,
    queue: VecDeque<PacedPacket>,
    max_queue_packets: usize,
}

impl UdpPacer {
    pub fn new(total_budget_bps: u32, now: Instant) -> Self {
        let rate_bytes_per_sec = ((total_budget_bps as f64) / 8.0).max(50_000.0);
        // Rajada máxima ~8 ms de dados (nunca acumula dezenas de pacotes de uma vez no roteador)
        let burst_bytes = (rate_bytes_per_sec * 0.008).clamp(2_800.0, 24_000.0);
        Self {
            rate_bytes_per_sec,
            burst_bytes,
            tokens: burst_bytes,
            last_refill: now,
            queue: VecDeque::with_capacity(256),
            max_queue_packets: 400,
        }
    }

    pub fn set_budget_bps(&mut self, total_budget_bps: u32) {
        self.rate_bytes_per_sec = ((total_budget_bps as f64) / 8.0).max(50_000.0);
        self.burst_bytes = (self.rate_bytes_per_sec * 0.008).clamp(2_800.0, 24_000.0);
        if self.tokens > self.burst_bytes {
            self.tokens = self.burst_bytes;
        }
    }

    pub fn enqueue(&mut self, pkt: PacedPacket) {
        if pkt.priority {
            self.queue.push_front(pkt);
            return;
        }
        if self.queue.len() >= self.max_queue_packets {
            // Descarta o pacote de mídia mais antigo em vez de gerar atraso crescente
            self.queue.pop_front();
        }
        self.queue.push_back(pkt);
    }

    pub fn pop_ready(&mut self, now: Instant) -> Option<PacedPacket> {
        self.refill(now);
        let front = self.queue.front()?;
        if front.priority {
            return self.queue.pop_front();
        }
        let cost = front.payload.len() as f64;
        if self.tokens >= cost {
            self.tokens -= cost;
            return self.queue.pop_front();
        }
        None
    }

    pub fn next_send_delay(&mut self, now: Instant) -> Option<Duration> {
        self.refill(now);
        let front = self.queue.front()?;
        if front.priority {
            return Some(Duration::ZERO);
        }
        let cost = front.payload.len() as f64;
        if self.tokens >= cost {
            return Some(Duration::ZERO);
        }
        let deficit = cost - self.tokens;
        let secs = deficit / self.rate_bytes_per_sec;
        Some(Duration::from_secs_f64(secs.max(0.0005)))
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn refill(&mut self, now: Instant) {
        if now > self.last_refill {
            let dt = now.duration_since(self.last_refill).as_secs_f64();
            self.tokens = (self.tokens + dt * self.rate_bytes_per_sec).min(self.burst_bytes);
            self.last_refill = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_smooths_bursts_and_prioritizes_control_packets() {
        let t0 = Instant::now();
        // 8 Mbps = 1 MB/s, burst ~8 KB
        let mut pacer = UdpPacer::new(8_000_000, t0);
        let dst: SocketAddr = "127.0.0.1:9999".parse().unwrap();

        for _ in 0..20 {
            pacer.enqueue(PacedPacket {
                destination: dst,
                payload: vec![0u8; 1200],
                priority: false,
            });
        }

        // Consome o burst inicial (~6 pacotes de 1200 bytes)
        let mut sent_immediately = 0;
        while pacer.pop_ready(t0).is_some() {
            sent_immediately += 1;
        }
        assert!(sent_immediately >= 5 && sent_immediately <= 8);

        // Pacote prioritário (ex.: STUN/DTLS) sai imediatamente mesmo com bucket vazio
        pacer.enqueue(PacedPacket {
            destination: dst,
            payload: vec![1u8; 64],
            priority: true,
        });
        assert!(pacer.pop_ready(t0).unwrap().priority);

        // Após 10 ms, mais ~8 pacotes ficam prontos
        let t1 = t0 + Duration::from_millis(10);
        let mut sent_later = 0;
        while pacer.pop_ready(t1).is_some() {
            sent_later += 1;
        }
        assert!(sent_later >= 6);
    }
}
