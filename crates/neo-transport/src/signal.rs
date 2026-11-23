use crate::protocol::{ClientKind, ClientMsg, ServerMsg};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct SignalConfig {
    pub worker_http_url: String,
    pub room_code: String,
    pub display_name: String,
    pub member_key: String,
    pub owner_key: Option<String>,
    pub password: Option<String>,
}

/// Converte URL HTTP/HTTPS do Worker na URL WebSocket `/ws/<code>`.
pub fn build_ws_url(worker_http_url: &str, room_code: &str) -> String {
    let base = worker_http_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws_base}/ws/{}", room_code.to_lowercase())
}

pub struct SignalingClient {
    pub tx: mpsc::UnboundedSender<ClientMsg>,
    pub rx: mpsc::UnboundedReceiver<ServerMsg>,
    task: tokio::task::JoinHandle<()>,
}

impl SignalingClient {
    /// Abre o WebSocket independente do transmissor (`neo-core`) compartilhando a chave `member`,
    /// com reconexão automática em quedas temporárias (sem derrubar o P2P já conectado).
    pub async fn connect(cfg: SignalConfig) -> Result<Self> {
        let ws_url = build_ws_url(&cfg.worker_http_url, &cfg.room_code);
        let (initial_ws, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .with_context(|| format!("falha ao conectar WebSocket de sinalização em {ws_url}"))?;

        info!(url = %ws_url, "WebSocket do host conectado ao Worker");

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<ServerMsg>();

        let task = tokio::spawn(async move {
            let mut current_ws = Some(initial_ws);
            let mut attempt: u32 = 0;

            loop {
                let ws_stream = match current_ws.take() {
                    Some(ws) => ws,
                    None => {
                        attempt = attempt.saturating_add(1);
                        let delay_ms = (1000.0 * 1.6f64.powi((attempt - 1).min(6) as i32))
                            .min(10_000.0) as u64;
                        warn!(
                            attempt,
                            delay_ms, "WebSocket do host desconectado; reconectando..."
                        );
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        match tokio_tungstenite::connect_async(&ws_url).await {
                            Ok((ws, _)) => {
                                info!(url = %ws_url, "WebSocket do host reconectado");
                                ws
                            }
                            Err(e) => {
                                warn!("tentativa de reconexão do WS do host falhou: {e}");
                                continue;
                            }
                        }
                    }
                };

                let (mut write, mut read) = ws_stream.split();

                let hello = ClientMsg::Hello {
                    name: cfg.display_name.clone(),
                    client: ClientKind::Native,
                    password: cfg.password.clone(),
                    owner: cfg.owner_key.clone(),
                    member: Some(cfg.member_key.clone()),
                };
                if let Ok(hello_text) = serde_json::to_string(&hello) {
                    if write.send(Message::Text(hello_text.into())).await.is_err() {
                        continue;
                    }
                }

                let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
                ping_interval.tick().await;
                let mut fatal_error = false;
                let mut client_closed = false;

                loop {
                    tokio::select! {
                        _ = ping_interval.tick() => {
                            if let Ok(txt) = serde_json::to_string(&ClientMsg::Ping) {
                                if write.send(Message::Text(txt.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        maybe_msg = out_rx.recv() => {
                            match maybe_msg {
                                Some(msg) => {
                                    if let Ok(txt) = serde_json::to_string(&msg) {
                                        if write.send(Message::Text(txt.into())).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                None => {
                                    client_closed = true;
                                    break;
                                }
                            }
                        }
                        incoming = read.next() => {
                            match incoming {
                                Some(Ok(Message::Text(txt))) => {
                                    match serde_json::from_str::<ServerMsg>(txt.as_str()) {
                                        Ok(parsed) => {
                                            if matches!(parsed, ServerMsg::Welcome { .. }) {
                                                attempt = 0;
                                            }
                                            if matches!(parsed, ServerMsg::Error { fatal: Some(true), .. }) {
                                                fatal_error = true;
                                            }
                                            if in_tx.send(parsed).is_err() {
                                                client_closed = true;
                                                break;
                                            }
                                            if fatal_error {
                                                break;
                                            }
                                        }
                                        Err(e) => warn!("mensagem de sinalização ignorada: {e}"),
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => break,
                                Some(Err(e)) => {
                                    warn!("erro no WebSocket do host: {e}");
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }

                if fatal_error || client_closed {
                    break;
                }
            }
        });

        Ok(Self {
            tx: out_tx,
            rx: in_rx,
            task,
        })
    }

    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    pub fn close(self) {
        self.task.abort();
    }
}
