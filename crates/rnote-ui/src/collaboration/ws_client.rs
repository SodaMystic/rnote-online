//! Background full-duplex WebSocket transport using `smol` + `async-tungstenite`.

use super::{
    MAX_RESPONSE_BYTES,
    ws_proto::{
        EncodedWsCommit, LiveFrame, OP_DURABLE_S2C_GZIP, ServerControl, decode_s2c_live,
        decode_server_control_gzip, decode_server_control_text, encode_hello,
    },
};
use async_tungstenite::tungstenite::{self, Message, protocol::WebSocketConfig};
use futures::{FutureExt, StreamExt, future, select_biased};
use std::{
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const LIVE_OUTBOUND_CAPACITY: usize = 64;
const LIVE_INBOUND_SOFT_LIMIT: usize = 256;

#[derive(Debug)]
enum DurableCmd {
    Commit(Arc<EncodedWsCommit>),
    ControlJson(String),
    Close,
}

#[derive(Debug)]
pub(crate) enum WsInbound {
    Connected,
    Control(ServerControl),
    Live(u16, LiveFrame),
    Disconnected(String),
    FallbackToHttp,
    RoomNotFound,
}

#[derive(Debug, Clone)]
pub(crate) struct WsHandle {
    durable_tx: smol::channel::Sender<DurableCmd>,
    live_tx: smol::channel::Sender<Vec<u8>>,
    live_rx_drop: smol::channel::Receiver<Vec<u8>>,
}

impl WsHandle {
    /// Enqueue a binary live frame without ever blocking or stalling durable commits.
    /// If the bounded live queue is full, drops the oldest frame.
    pub(crate) fn send_live(&self, frame: Vec<u8>) {
        match self.live_tx.try_send(frame) {
            Ok(()) => {}
            Err(smol::channel::TrySendError::Full(frame)) => {
                let _ = self.live_rx_drop.try_recv();
                let _ = self.live_tx.try_send(frame);
            }
            Err(smol::channel::TrySendError::Closed(_)) => {}
        }
    }

    /// Send an encoded durable commit with priority over live frames.
    pub(crate) fn send_commit(&self, commit: Arc<EncodedWsCommit>) -> bool {
        self.durable_tx
            .try_send(DurableCmd::Commit(commit))
            .is_ok()
    }

    /// Send a small JSON control frame (such as room chat append/clear) with priority over live frames.
    pub(crate) fn send_control_json(&self, json: String) -> bool {
        self.durable_tx
            .try_send(DurableCmd::ControlJson(json))
            .is_ok()
    }

    /// Request a clean WebSocket close and terminate the background thread.
    pub(crate) fn close(&self) {
        let _ = self.durable_tx.try_send(DurableCmd::Close);
        self.durable_tx.close();
        self.live_tx.close();
    }
}

/// Spawn a background thread connecting to `ws_url` and performing the `hello` handshake.
pub(crate) fn connect(
    ws_url: String,
    client: String,
    since: u64,
    nickname: Option<String>,
    cursor_color: Option<String>,
) -> (WsHandle, smol::channel::Receiver<WsInbound>) {
    let (durable_tx, durable_rx) = smol::channel::unbounded();
    let (live_tx, live_rx) = smol::channel::bounded(LIVE_OUTBOUND_CAPACITY);
    let (inbound_tx, inbound_rx) = smol::channel::unbounded();

    let handle = WsHandle {
        durable_tx,
        live_tx,
        live_rx_drop: live_rx.clone(),
    };

    let spawn_res = std::thread::Builder::new()
        .name("rnote-collab-ws".into())
        .spawn(move || {
            smol::block_on(run_ws_worker(
                ws_url,
                client,
                since,
                nickname,
                cursor_color,
                durable_rx,
                live_rx,
                inbound_tx,
            ));
        });

    if let Err(err) = spawn_res {
        tracing::error!("Failed to spawn WebSocket worker thread: {err}");
        // Drop handle's channels implicitly on worker failure; notify caller on inbound?
        // Actually inbound_tx was moved into the closure, so inbound_rx closes immediately.
    }

    (handle, inbound_rx)
}

async fn run_ws_worker(
    ws_url: String,
    client: String,
    since: u64,
    nickname: Option<String>,
    cursor_color: Option<String>,
    durable_rx: smol::channel::Receiver<DurableCmd>,
    live_rx: smol::channel::Receiver<Vec<u8>>,
    inbound_tx: smol::channel::Sender<WsInbound>,
) {
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(MAX_RESPONSE_BYTES);
    ws_config.max_frame_size = Some(MAX_RESPONSE_BYTES);

    // Connect with timeout and immediate cancellation if the session is closed mid-handshake.
    let connect_result = {
        let mut connect_fut =
            pin!(async_tungstenite::smol::connect_async_with_config(ws_url, Some(ws_config)).fuse());
        let mut timeout_fut = pin!(FutureExt::fuse(smol::Timer::after(CONNECT_TIMEOUT)));
        let mut cancel_fut = pin!(wait_for_close_cmd(&durable_rx).fuse());

        select_biased! {
            _ = cancel_fut => return,
            res = connect_fut => Some(res),
            _ = timeout_fut => None,
        }
    };

    let ws_stream = match connect_result {
        None => {
            let _ = inbound_tx
                .send(WsInbound::Disconnected(
                    "Тайм-аут установки WebSocket-соединения с сервером".to_owned(),
                ))
                .await;
            return;
        }
        Some(Ok((stream, _response))) => stream,
        Some(Err(tungstenite::Error::Http(resp))) => {
            let code = resp.status().as_u16();
            if code == 404 {
                let _ = inbound_tx.send(WsInbound::RoomNotFound).await;
            } else if matches!(code, 400 | 405 | 426 | 501) {
                let _ = inbound_tx.send(WsInbound::FallbackToHttp).await;
            } else {
                let _ = inbound_tx
                    .send(WsInbound::Disconnected(format!(
                        "Сервер вернул HTTP {code}"
                    )))
                    .await;
            }
            return;
        }
        Some(Err(err)) => {
            // Avoid leaking capability URLs in user-facing messages.
            tracing::debug!("WebSocket connect error: {err}");
            let _ = inbound_tx
                .send(WsInbound::Disconnected(
                    "Не удалось связаться с сервером по WebSocket".to_owned(),
                ))
                .await;
            return;
        }
    };

    let (mut ws_write, mut ws_read) = ws_stream.split();

    let hello_json = match encode_hello(&client, since, nickname.as_deref(), cursor_color.as_deref()) {
        Ok(json) => json,
        Err(err) => {
            tracing::error!("Failed to encode WS hello: {err}");
            let _ = inbound_tx
                .send(WsInbound::Disconnected(
                    "Внутренняя ошибка кодирования handshake".to_owned(),
                ))
                .await;
            return;
        }
    };

    if ws_write.send(Message::text(hello_json)).await.is_err() {
        let _ = inbound_tx
            .send(WsInbound::Disconnected(
                "Обрыв соединения при отправке handshake".to_owned(),
            ))
            .await;
        return;
    }

    if inbound_tx.send(WsInbound::Connected).await.is_err() {
        let _ = ws_write.send(Message::Close(None)).await;
        return;
    }

    let closing = AtomicBool::new(false);
    let (pong_tx, pong_rx) = smol::channel::bounded::<Vec<u8>>(4);

    let writer = async {
        let mut keepalive = smol::Timer::after(KEEPALIVE_INTERVAL);
        loop {
            let send_res = select_biased! {
                cmd = durable_rx.recv().fuse() => match cmd {
                    Ok(DurableCmd::Commit(encoded)) => {
                        let msg = match encoded.as_ref() {
                            EncodedWsCommit::Text(text) => Message::text(text.clone()),
                            EncodedWsCommit::BinaryGzip(bytes) => Message::binary(bytes.clone()),
                        };
                        ws_write.send(msg).await
                    }
                    Ok(DurableCmd::ControlJson(text)) => ws_write.send(Message::text(text)).await,
                    Ok(DurableCmd::Close) | Err(_) => {
                        closing.store(true, Ordering::Relaxed);
                        let close_fut = pin!(ws_write.send(Message::Close(None)));
                        let timeout_fut = pin!(smol::Timer::after(CLOSE_TIMEOUT));
                        let _ = future::select(close_fut, timeout_fut).await;
                        return;
                    }
                },
                pong = pong_rx.recv().fuse() => match pong {
                    Ok(payload) => ws_write.send(Message::Pong(payload.into())).await,
                    Err(_) => return,
                },
                frame = live_rx.recv().fuse() => match frame {
                    Ok(bytes) => ws_write.send(Message::binary(bytes)).await,
                    Err(_) => {
                        closing.store(true, Ordering::Relaxed);
                        return;
                    }
                },
                _ = FutureExt::fuse(&mut keepalive) => {
                    keepalive = smol::Timer::after(KEEPALIVE_INTERVAL);
                    ws_write.send(Message::text(r#"{"type":"ping"}"#)).await
                }
            };

            if let Err(err) = send_res {
                if !closing.load(Ordering::Relaxed) {
                    tracing::debug!("WebSocket write error: {err}");
                    let _ = inbound_tx
                        .send(WsInbound::Disconnected(
                            "Обрыв соединения при отправке данных".to_owned(),
                        ))
                        .await;
                }
                return;
            }
        }
    };

    let reader = async {
        while let Some(item) = ws_read.next().await {
            match item {
                Ok(Message::Text(text)) => match decode_server_control_text(text.as_str()) {
                    Ok(ctrl) => {
                        if inbound_tx.send(WsInbound::Control(ctrl)).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        tracing::warn!("Invalid WS text control frame: {err}");
                    }
                },
                Ok(Message::Binary(data)) => {
                    let slice: &[u8] = data.as_ref();
                    if slice.first() == Some(&OP_DURABLE_S2C_GZIP) {
                        match decode_server_control_gzip(slice) {
                            Ok(ctrl) => {
                                if inbound_tx.send(WsInbound::Control(ctrl)).await.is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                tracing::warn!("Invalid WS gzipped control frame: {err}");
                            }
                        }
                    } else if inbound_tx.len() < LIVE_INBOUND_SOFT_LIMIT {
                        match decode_s2c_live(slice) {
                            Ok((peer_id, frame)) => {
                                if inbound_tx.send(WsInbound::Live(peer_id, frame)).await.is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                tracing::debug!("Ignored malformed WS live frame: {err}");
                            }
                        }
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = pong_tx.try_send(payload.to_vec());
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(_)) => {
                    if !closing.load(Ordering::Relaxed) {
                        let _ = inbound_tx
                            .send(WsInbound::Disconnected(
                                "Сервер закрыл WebSocket-соединение".to_owned(),
                            ))
                            .await;
                    }
                    return;
                }
                Err(err) => {
                    if !closing.load(Ordering::Relaxed) {
                        tracing::debug!("WebSocket read error: {err}");
                        let _ = inbound_tx
                            .send(WsInbound::Disconnected(
                                "Обрыв WebSocket-соединения".to_owned(),
                            ))
                            .await;
                    }
                    return;
                }
            }
        }
        if !closing.load(Ordering::Relaxed) {
            let _ = inbound_tx
                .send(WsInbound::Disconnected(
                    "WebSocket-соединение прервано".to_owned(),
                ))
                .await;
        }
    };

    future::select(pin!(writer), pin!(reader)).await;
}

/// Wait until a `Close` command is received or the channel is closed; ignores `Commit`
/// commands if any were queued before connect completes (they won't be dropped silently
/// because we don't call this unless we want to cancel — wait: better not consume `Commit`!).
async fn wait_for_close_cmd(durable_rx: &smol::channel::Receiver<DurableCmd>) {
    // Only returns when `durable_tx` is closed (`Close` calls `durable_tx.close()`).
    // We avoid calling `recv()` here so we never accidentally consume an early `Commit`.
    loop {
        if durable_rx.is_closed() {
            return;
        }
        smol::Timer::after(Duration::from_millis(25)).await;
    }
}
