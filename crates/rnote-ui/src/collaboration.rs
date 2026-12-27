//! Online rooms for the native GTK canvas. All network work runs off the UI thread.
mod blobs;
mod compact;
pub(crate) mod live;
mod ws_client;
mod ws_proto;

use crate::{RnAppWindow, RnCanvas};
use adw::prelude::*;
use anyhow::{Context, anyhow, bail};
use flate2::{Compression, write::GzEncoder};
use futures::{FutureExt, select_biased};
use gtk4::{gio, glib, subclass::prelude::*};
use rnote_compose::penevent::PenProgress;
use rnote_engine::engine::collab_undo::{CollabHistory, UndoApplyOutcome};
use rnote_engine::engine::collaboration::{CollaborationState, StrokeChanges};
use rnote_engine::WidgetFlags;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{Read, Write},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_RESPONSE_BYTES: usize = 36 * 1024 * 1024;
const GZIP_MIN_BYTES: usize = 4096;
const MAX_SYNC_RETRIES: usize = 6;
const MAX_CONSECUTIVE_RESYNCS: u32 = 3;
const ACTIVE_POLL_WAIT_SECS: f64 = 0.35;
const IDLE_POLL_WAIT_SECS: f64 = 1.5;
const IDLE_THRESHOLD: Duration = Duration::from_secs(3);
const TYPEWRITER_ACTIVE_WINDOW: Duration = Duration::from_millis(600);
const WS_LIVE_FLUSH_ACTIVE: Duration = Duration::from_millis(20);
const WS_LIVE_FLUSH_IDLE: Duration = Duration::from_millis(250);
const WS_DURABLE_CHECK_FALLBACK: Duration = Duration::from_millis(1000);
const WS_PRUNE_INTERVAL: Duration = Duration::from_secs(1);
const WS_RECONNECT_INITIAL: Duration = Duration::from_millis(200);
const WS_RECONNECT_MAX: Duration = Duration::from_secs(3);
const WS_BLOB_RETRY_MAX: Duration = Duration::from_secs(15);
const MAX_IMAGES_PER_BATCH: usize = 4;
const MAX_ROOM_NAME_LEN: usize = 80;

const TOAST_BLOB_TOO_LARGE: &str = "Не удалось отправить изображение: превышен лимит размера (16 МиБ / квота комнаты). Сеанс продолжается.";
const TOAST_BLOB_UPLOAD_TRANSIENT: &str = "Временная ошибка загрузки изображения — повторю позже. Сеанс продолжается.";
const TOAST_BLOBS_UNSUPPORTED: &str = "На сервере не обновлён API изображений (/blobs) — отправляю напрямую (до 24 МиБ). Обновите online/server.py для сжатия.";
const TOAST_COMMIT_TOO_LARGE: &str = "Изменение слишком большое для комнаты (> 24 MiB) — отправка пропущена, сеанс продолжается.";
const TOAST_SERVER_413: &str = "Объект не отправлен: превышен лимит размера комнаты (413). Сеанс продолжается.";

#[derive(Debug, Clone)]
pub(crate) enum ChatEvent {
    ThreadsSnapshot(Vec<Value>),
    Snapshot(Vec<Value>),
    ThreadCreated(Value),
    ThreadRenamed { thread_id: String, title: String },
    ThreadDeleted { thread_id: String },
    Message { thread_id: String, message: Value },
    Cleared { thread_id: Option<String> },
}

type ChatEventHandler = Rc<dyn Fn(&RnCanvas, ChatEvent)>;

thread_local! {
    static CHAT_EVENT_HANDLER: RefCell<Option<ChatEventHandler>> = const { RefCell::new(None) };
}

pub(crate) fn set_chat_event_handler(handler: impl Fn(&RnCanvas, ChatEvent) + 'static) {
    CHAT_EVENT_HANDLER.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(handler));
    });
}

fn emit_chat_event(canvas: &RnCanvas, event: ChatEvent) {
    let handler = CHAT_EVENT_HANDLER.with(|slot| slot.borrow().clone());
    if let Some(handler) = handler {
        handler(canvas, event);
    }
}

#[derive(Debug)]
pub(crate) struct OnlineSession {
    running: Rc<Cell<bool>>,
    url: String,
    room_name: Option<String>,
    live: live::Live,
    state: Rc<RefCell<CollaborationState>>,
    collab_history: Rc<RefCell<CollabHistory>>,
    ws_handle: Option<ws_client::WsHandle>,
    ws_ready: bool,
    http_fallback: bool,
    nickname: Option<String>,
    cursor_color: Option<String>,
}

pub(crate) fn active_room_url(canvas: &RnCanvas) -> Option<String> {
    canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|session| session.url.clone())
}

fn resolve_chat_thread_owner_key(room_url: &str, thread_id: &str) -> Option<String> {
    let tid = thread_id.trim();
    if let Some(key) = crate::localsettings::load_ai_thread_owner_key(room_url, tid) {
        return Some(key);
    }
    if tid == crate::ai::store::DEFAULT_THREAD_ID {
        return crate::localsettings::load_online_room_owner_key(room_url);
    }
    None
}

pub(crate) fn can_manage_chat_thread(canvas: &RnCanvas, thread_id: &str) -> bool {
    let Some(url) = active_room_url(canvas) else {
        return true;
    };
    resolve_chat_thread_owner_key(&url, thread_id).is_some()
}

pub(crate) fn local_author_info(canvas: &RnCanvas) -> (String, String) {
    let (session_nick, session_color) = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|s| (s.nickname.clone(), s.cursor_color.clone()))
        .unwrap_or((None, None));
    let name = session_nick
        .or_else(crate::localsettings::load_online_nickname)
        .and_then(|s| ws_proto::sanitize_nickname(&s))
        .unwrap_or_else(|| "Участник".to_owned());
    let color = session_color
        .or_else(crate::localsettings::load_online_cursor_color)
        .and_then(|s| ws_proto::sanitize_color(&s))
        .unwrap_or_else(|| "#3584e4".to_owned());
    (name, color)
}

fn clear_session_ws(weak_canvas: &glib::WeakRef<RnCanvas>) {
    if let Some(canvas) = weak_canvas.upgrade()
        && let Some(session) = canvas.imp().online_session.borrow_mut().as_mut()
    {
        session.ws_handle = None;
        session.ws_ready = false;
    }
}

fn extract_chat_snapshot(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::Object(mut map) => {
            if let Some(Value::Array(items)) = map.remove("chat") {
                items
            } else if let Some(Value::Array(items)) = map.remove("messages") {
                items
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn extract_chat_threads(value: &Value) -> Option<Vec<Value>> {
    value
        .as_object()
        .and_then(|map| map.get("threads"))
        .and_then(Value::as_array)
        .cloned()
}

fn normalize_thread_id(thread_id: &str) -> String {
    let trimmed = thread_id.trim();
    if trimmed.is_empty() {
        crate::ai::store::DEFAULT_THREAD_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn encode_path_segment(seg: &str) -> String {
    if seg == "." || seg == ".." {
        return seg.replace('.', "%2E");
    }
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn session_chat_target(
    canvas: &RnCanvas,
) -> Option<(
    String,
    Option<ws_client::WsHandle>,
    bool,
    bool,
    Rc<Cell<bool>>,
)> {
    let target = canvas.imp().online_session.borrow().as_ref().map(|session| {
        (
            session.url.clone(),
            session.ws_handle.clone(),
            session.ws_ready,
            session.http_fallback,
            session.running.clone(),
        )
    })?;
    if !target.4.get() {
        return None;
    }
    Some(target)
}

async fn post_json_status_ok(
    agent: ureq::Agent,
    url: String,
    body: Arc<EncodedBody>,
) -> Result<(), RequestError> {
    blocking::unblock(move || {
        let mut req = agent.post(&url).set("Content-Type", "application/json");
        if body.gzip {
            req = req.set("Content-Encoding", "gzip");
        }
        match req.send_bytes(&body.bytes) {
            Ok(response) => {
                let status = response.status();
                if (200..300).contains(&status) {
                    Ok(())
                } else {
                    Err(RequestError {
                        status: Some(status),
                        retryable: false,
                        message: format!("Сервер вернул HTTP {status}"),
                    })
                }
            }
            Err(ureq::Error::Status(code, _)) => Err(RequestError {
                status: Some(code),
                retryable: matches!(code, 408 | 429 | 500 | 502 | 503 | 504),
                message: format!("Сервер вернул HTTP {code}"),
            }),
            Err(_) => Err(RequestError {
                status: None,
                retryable: true,
                message: "Не удалось связаться с сервером (тайм-аут или ошибка сети)".to_owned(),
            }),
        }
    })
    .await
}

async fn fetch_http_chat_snapshot(
    agent: ureq::Agent,
    url: String,
    weak_canvas: glib::WeakRef<RnCanvas>,
    running: Rc<Cell<bool>>,
) {
    let chats_url = format!("{url}/chats");
    match request::<Value>(agent.clone(), chats_url, None).await {
        Ok(val) => {
            if let Some(threads) = extract_chat_threads(&val) {
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(&canvas, ChatEvent::ThreadsSnapshot(threads));
                }
                return;
            }
        }
        Err(err) => {
            tracing::debug!("HTTP GET /chats snapshot unavailable, falling back to /chat: {err}");
        }
    }

    let chat_url = format!("{url}/chat");
    match request::<Value>(agent, chat_url, None).await {
        Ok(val) => {
            if running.get()
                && let Some(canvas) = weak_canvas.upgrade()
            {
                if let Some(threads) = extract_chat_threads(&val) {
                    emit_chat_event(&canvas, ChatEvent::ThreadsSnapshot(threads));
                } else {
                    emit_chat_event(&canvas, ChatEvent::Snapshot(extract_chat_snapshot(val)));
                }
            }
        }
        Err(err) => {
            tracing::debug!("HTTP GET /chat snapshot skipped: {err}");
        }
    }
}

pub(crate) fn send_chat_message(
    canvas: &RnCanvas,
    thread_id: &str,
    thread_title: Option<&str>,
    owner_hash: Option<&str>,
    message: Value,
) {
    let Some((url, ws_handle, ws_ready, http_fallback, running)) = session_chat_target(canvas) else {
        return;
    };
    let tid = normalize_thread_id(thread_id);
    let title_owned = thread_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let owner_hash_owned = owner_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if ws_ready
        && !http_fallback
        && let Some(handle) = ws_handle
    {
        match ws_proto::encode_client_control(&ws_proto::ClientControl::ChatAppend {
            thread_id: Some(tid.clone()),
            thread_title: title_owned.clone(),
            owner_hash: owner_hash_owned.clone(),
            message: message.clone(),
        }) {
            Ok(json) => {
                if handle.send_control_json(json) {
                    return;
                }
                tracing::debug!("WS control channel closed; falling back to HTTP POST /chat");
            }
            Err(err) => {
                tracing::warn!("Failed to encode WS chat_append frame: {err}");
                return;
            }
        }
    }
    let weak_canvas = canvas.downgrade();
    let chat_url = format!("{url}/chat");
    let mut obj = serde_json::Map::new();
    obj.insert("thread_id".to_owned(), Value::String(tid.clone()));
    if let Some(title) = title_owned {
        obj.insert("thread_title".to_owned(), Value::String(title));
    }
    if let Some(hash) = owner_hash_owned {
        obj.insert("owner_hash".to_owned(), Value::String(hash));
    }
    obj.insert("message".to_owned(), message.clone());
    let payload = Value::Object(obj);
    glib::spawn_future_local(async move {
        let Ok((body, _)) = encode_json_body(payload).await else {
            return;
        };
        let agent = build_http_agent();
        match post_json_status_ok(agent, chat_url, body).await {
            Ok(()) => {
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(
                        &canvas,
                        ChatEvent::Message {
                            thread_id: tid,
                            message,
                        },
                    );
                }
            }
            Err(err) => {
                tracing::debug!("HTTP POST /chat failed: {err}");
            }
        }
    });
}

pub(crate) fn create_room_chat_thread(canvas: &RnCanvas, thread: Value) {
    let Some((url, ws_handle, ws_ready, http_fallback, running)) = session_chat_target(canvas) else {
        return;
    };
    if ws_ready
        && !http_fallback
        && let Some(handle) = ws_handle
    {
        match ws_proto::encode_client_control(&ws_proto::ClientControl::ChatThreadCreate {
            thread: thread.clone(),
        }) {
            Ok(json) => {
                if handle.send_control_json(json) {
                    return;
                }
                tracing::debug!("WS control channel closed; falling back to HTTP POST /chats");
            }
            Err(err) => {
                tracing::warn!("Failed to encode WS chat_thread_create frame: {err}");
                return;
            }
        }
    }
    let weak_canvas = canvas.downgrade();
    let chats_url = format!("{url}/chats");
    let payload = serde_json::json!({ "thread": thread });
    glib::spawn_future_local(async move {
        let Ok((body, _)) = encode_json_body(payload).await else {
            return;
        };
        let agent = build_http_agent();
        match post_json_status_ok(agent, chats_url, body).await {
            Ok(()) => {
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(&canvas, ChatEvent::ThreadCreated(thread));
                }
            }
            Err(err) => {
                tracing::debug!("HTTP POST /chats failed: {err}");
            }
        }
    });
}

pub(crate) fn rename_room_chat_thread(canvas: &RnCanvas, thread_id: &str, title: &str) {
    let Some((url, ws_handle, ws_ready, http_fallback, running)) = session_chat_target(canvas) else {
        return;
    };
    let tid = thread_id.trim();
    if tid.is_empty() {
        return;
    }
    let tid = tid.to_owned();
    let title = title.to_owned();
    if ws_ready
        && !http_fallback
        && let Some(handle) = ws_handle
    {
        match ws_proto::encode_client_control(&ws_proto::ClientControl::ChatThreadRename {
            thread_id: tid.clone(),
            title: title.clone(),
        }) {
            Ok(json) => {
                if handle.send_control_json(json) {
                    return;
                }
                tracing::debug!(
                    "WS control channel closed; falling back to HTTP POST /chats/{{id}}/rename"
                );
            }
            Err(err) => {
                tracing::warn!("Failed to encode WS chat_thread_rename frame: {err}");
                return;
            }
        }
    }
    let weak_canvas = canvas.downgrade();
    let rename_url = format!("{url}/chats/{}/rename", encode_path_segment(&tid));
    let payload = serde_json::json!({ "title": title });
    glib::spawn_future_local(async move {
        let Ok((body, _)) = encode_json_body(payload).await else {
            return;
        };
        let agent = build_http_agent();
        match post_json_status_ok(agent, rename_url, body).await {
            Ok(()) => {
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(
                        &canvas,
                        ChatEvent::ThreadRenamed {
                            thread_id: tid,
                            title,
                        },
                    );
                }
            }
            Err(err) => {
                tracing::debug!("HTTP POST /chats/{{id}}/rename failed: {err}");
            }
        }
    });
}

pub(crate) fn delete_room_chat_thread(canvas: &RnCanvas, thread_id: &str) {
    let Some((url, ws_handle, ws_ready, http_fallback, running)) = session_chat_target(canvas) else {
        return;
    };
    let tid = thread_id.trim();
    if tid.is_empty() {
        return;
    }
    let Some(owner_key) = resolve_chat_thread_owner_key(&url, tid) else {
        tracing::debug!("Skipping room chat thread delete: no local owner key for thread");
        return;
    };
    let tid = tid.to_owned();
    if ws_ready
        && !http_fallback
        && let Some(handle) = ws_handle
    {
        match ws_proto::encode_client_control(&ws_proto::ClientControl::ChatThreadDelete {
            thread_id: tid.clone(),
            owner_key: owner_key.clone(),
        }) {
            Ok(json) => {
                if handle.send_control_json(json) {
                    return;
                }
                tracing::debug!(
                    "WS control channel closed; falling back to HTTP POST /chats/{{id}}/delete"
                );
            }
            Err(err) => {
                tracing::warn!("Failed to encode WS chat_thread_delete frame: {err}");
                return;
            }
        }
    }
    let weak_canvas = canvas.downgrade();
    let delete_url = format!("{url}/chats/{}/delete", encode_path_segment(&tid));
    let payload = serde_json::json!({ "owner_key": owner_key });
    glib::spawn_future_local(async move {
        let Ok((body, _)) = encode_json_body(payload).await else {
            return;
        };
        let agent = build_http_agent();
        match post_json_status_ok(agent, delete_url, body).await {
            Ok(()) => {
                crate::localsettings::remove_ai_thread_owner_key(&url, &tid);
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(&canvas, ChatEvent::ThreadDeleted { thread_id: tid });
                }
            }
            Err(err) => {
                tracing::debug!("HTTP POST /chats/{{id}}/delete failed: {err}");
            }
        }
    });
}

pub(crate) fn clear_room_chat(canvas: &RnCanvas, thread_id: Option<&str>) {
    let Some((url, ws_handle, ws_ready, http_fallback, running)) = session_chat_target(canvas) else {
        return;
    };
    let tid_opt = thread_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let owner_key = match tid_opt.as_deref() {
        Some(tid) => resolve_chat_thread_owner_key(&url, tid),
        None => crate::localsettings::load_online_room_owner_key(&url),
    };
    let Some(owner_key) = owner_key else {
        tracing::debug!("Skipping room chat clear: no local owner key");
        return;
    };
    if ws_ready
        && !http_fallback
        && let Some(handle) = ws_handle
    {
        match ws_proto::encode_client_control(&ws_proto::ClientControl::ChatClear {
            thread_id: tid_opt.clone(),
            owner_key: owner_key.clone(),
        }) {
            Ok(json) => {
                if handle.send_control_json(json) {
                    return;
                }
                tracing::debug!("WS control channel closed; falling back to HTTP POST /chat/clear");
            }
            Err(err) => {
                tracing::warn!("Failed to encode WS chat_clear frame: {err}");
                return;
            }
        }
    }
    let weak_canvas = canvas.downgrade();
    let clear_url = format!("{url}/chat/clear");
    let mut obj = serde_json::Map::new();
    obj.insert("owner_key".to_owned(), Value::String(owner_key));
    if let Some(tid) = &tid_opt {
        obj.insert("thread_id".to_owned(), Value::String(tid.clone()));
    }
    let payload = Value::Object(obj);
    glib::spawn_future_local(async move {
        let Ok((body, _)) = encode_json_body(payload).await else {
            return;
        };
        let agent = build_http_agent();
        match post_json_status_ok(agent, clear_url, body).await {
            Ok(()) => {
                if running.get()
                    && let Some(canvas) = weak_canvas.upgrade()
                {
                    emit_chat_event(&canvas, ChatEvent::Cleared { thread_id: tid_opt });
                }
            }
            Err(err) => {
                tracing::debug!("HTTP POST /chat/clear failed: {err}");
            }
        }
    });
}

pub(crate) fn can_undo(canvas: &RnCanvas) -> bool {
    let history = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|session| session.collab_history.clone());
    history.is_some_and(|h| h.borrow().can_undo())
}

pub(crate) fn can_redo(canvas: &RnCanvas) -> bool {
    let history = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|session| session.collab_history.clone());
    history.is_some_and(|h| h.borrow().can_redo())
}

pub(crate) fn flush_pending_collab_undo(canvas: &RnCanvas) -> bool {
    let Some(mode) = canvas.engine_mut().store.take_pending_collab_record() else {
        return false;
    };
    let session_handles = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|session| (session.state.clone(), session.collab_history.clone()));
    let Some((state, collab_history)) = session_handles else {
        return false;
    };
    let engine = canvas.engine_ref();
    let mut st = state.borrow_mut();
    let mut history = collab_history.borrow_mut();
    history.record_local_changes(&engine, &mut st, mode)
}

fn emit_undo_redo_flags(canvas: &RnCanvas) {
    let flags = WidgetFlags {
        hide_undo: Some(!can_undo(canvas)),
        hide_redo: Some(!can_redo(canvas)),
        ..WidgetFlags::default()
    };
    canvas.emit_handle_widget_flags(flags);
}

fn apply_collab_history_step(canvas: &RnCanvas, appwindow: &RnAppWindow, is_redo: bool) {
    if is_pointer_actively_drawing(canvas) {
        return;
    }
    let _ = flush_pending_collab_undo(canvas);
    let session_handles = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|session| (session.state.clone(), session.collab_history.clone()));
    let Some((state, collab_history)) = session_handles else {
        return;
    };
    let (mut flags, outcome) = {
        let mut engine = canvas.engine_mut();
        let mut st = state.borrow_mut();
        let mut history = collab_history.borrow_mut();
        if is_redo {
            history.redo(&mut engine, &mut st)
        } else {
            history.undo(&mut engine, &mut st)
        }
    };
    let toast = match outcome {
        UndoApplyOutcome::PartialSkipped(n) => Some(format!(
            "Часть изменений пропущена — {n} объект(ов) уже изменено другим участником"
        )),
        UndoApplyOutcome::AllSkipped => Some(if is_redo {
            "Нельзя повторить — объект уже изменён другим участником".to_owned()
        } else {
            "Нельзя отменить — объект уже изменён другим участником".to_owned()
        }),
        UndoApplyOutcome::Applied | UndoApplyOutcome::Empty => None,
    };
    if let Some(msg) = toast {
        appwindow
            .overlays()
            .dispatch_toast_text(&msg, Some(Duration::from_secs(6)));
    }
    flags.hide_undo = Some(!can_undo(canvas));
    flags.hide_redo = Some(!can_redo(canvas));
    if flags.store_modified {
        live::on_store_modified(canvas);
    }
    appwindow.handle_widget_flags(flags, canvas);
}

pub(crate) fn undo(canvas: &RnCanvas, appwindow: &RnAppWindow) {
    apply_collab_history_step(canvas, appwindow, false);
}

pub(crate) fn redo(canvas: &RnCanvas, appwindow: &RnAppWindow) {
    apply_collab_history_step(canvas, appwindow, true);
}

pub(crate) fn room_name(canvas: &RnCanvas) -> Option<String> {
    canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .and_then(|session| session.room_name.clone())
}

fn sanitize_room_name(raw: &str) -> Option<String> {
    let replaced: String = raw
        .chars()
        .map(|ch| {
            if ch == '/' || ch == '\\' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut trimmed = collapsed.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed
        .get(trimmed.len().saturating_sub(6)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".rnote"))
    {
        trimmed = &trimmed[..trimmed.len() - 6];
    }
    let trimmed = trimmed.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_ROOM_NAME_LEN).collect();
    let final_name = truncated.trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if final_name.is_empty() {
        None
    } else {
        Some(final_name.to_owned())
    }
}

#[derive(Serialize)]
struct CreateRoomRequest {
    protocol: u32,
    document: rnote_engine::Document,
    strokes: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct CreateRoomResponse {
    room: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    chat_owner_key: Option<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    protocol: u32,
    document: rnote_engine::Document,
    strokes: BTreeMap<String, Value>,
    revision: u64,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Serialize)]
struct ExchangeRequest {
    client: String,
    seq: u64,
    since: u64,
    wait: f64,
    upserts: Arc<BTreeMap<String, Value>>,
    deletes: Arc<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(self) struct ExchangeEvent {
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    upserts: BTreeMap<String, Value>,
    #[serde(default)]
    deletes: Vec<String>,
}

#[derive(Deserialize)]
struct Exchange {
    revision: u64,
    events: Vec<ExchangeEvent>,
}

struct EncodedBody {
    bytes: Vec<u8>,
    gzip: bool,
}

struct InFlightCommit {
    seq: u64,
    since: u64,
    /// Lightweight non-image upserts (kept for `409` resync and HTTP fallback).
    non_image_upserts: Arc<BTreeMap<String, Value>>,
    /// IDs of image strokes in this commit (re-exported from `engine.store` only on `409` / fallback).
    image_ids: Arc<Vec<String>>,
    deletes: Arc<Vec<String>>,
    encoded: Arc<ws_proto::EncodedWsCommit>,
}

struct SupersedeKeys {
    non_image_upserts: Arc<BTreeMap<String, Value>>,
    image_ids: Arc<Vec<String>>,
    deletes: Arc<Vec<String>>,
}

impl SupersedeKeys {
    fn from_in_flight(f: &InFlightCommit) -> Self {
        Self {
            non_image_upserts: f.non_image_upserts.clone(),
            image_ids: f.image_ids.clone(),
            deletes: f.deletes.clone(),
        }
    }

    fn apply_to(&self, pending: &mut PendingRemoteChanges) {
        pending.supersede_parts(
            self.non_image_upserts
                .keys()
                .map(String::as_str)
                .chain(self.image_ids.iter().map(String::as_str)),
            self.deletes.as_slice(),
        );
    }
}

/// Only supersede foreign events when `new_rev <= f.since + 1` so a peer's newer edit
/// arriving after our commit (before our delayed `Ack`) is never silently dropped.
fn supersede_for_in_flight(
    in_flight: Option<&InFlightCommit>,
    new_rev: u64,
) -> Option<SupersedeKeys> {
    in_flight
        .filter(|f| new_rev <= f.since.saturating_add(1))
        .map(SupersedeKeys::from_in_flight)
}

struct PreparedBatch {
    non_image_upserts: Arc<BTreeMap<String, Value>>,
    image_ids: Arc<Vec<String>>,
    wire_upserts: Arc<BTreeMap<String, Value>>,
    deletes: Arc<Vec<String>>,
}

enum PrepareBatchOutcome {
    Ready(PreparedBatch),
    Stopped,
    TransientError { message: String },
}

const CURSOR_COLOR_PRESETS: &[&str] = &[
    "#3579dc", "#dc4765", "#269964", "#ac52c4", "#c47416", "#078b96",
];

fn rgba_to_hex(rgba: &gtk4::gdk::RGBA) -> String {
    let r = (rgba.red().clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.green().clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.blue().clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

struct SyncContext {
    revision: u64,
    seq: u64,
    client: String,
    nickname: Option<String>,
    cursor_color: Option<String>,
    last_activity: Instant,
    last_local_change: Option<Instant>,
    consecutive_resyncs: u32,
    pending_remote: PendingRemoteChanges,
    has_unacked_local_changes: bool,
    in_flight: Option<InFlightCommit>,
    blobs: blobs::BlobStore,
    rejected_ids: BTreeSet<String>,
    pending_initial_image_ids: VecDeque<String>,
    pending_non_image_upserts: BTreeMap<String, Value>,
    pending_deletes: VecDeque<String>,
}

impl SyncContext {
    fn has_priority_outgoing(&self) -> bool {
        !self.pending_non_image_upserts.is_empty() || !self.pending_deletes.is_empty()
    }

    fn has_queued_outgoing(&self) -> bool {
        self.has_priority_outgoing() || !self.pending_initial_image_ids.is_empty()
    }

    fn filter_rejected_changes(&mut self, changes: StrokeChanges) -> StrokeChanges {
        if !changes.deletes.is_empty() {
            for id in &changes.deletes {
                self.rejected_ids.remove(id);
                self.pending_non_image_upserts.remove(id);
            }
            if !self.pending_initial_image_ids.is_empty() {
                let deleted: BTreeSet<&str> = changes.deletes.iter().map(String::as_str).collect();
                self.pending_initial_image_ids
                    .retain(|id| !deleted.contains(id.as_str()));
            }
        }
        if self.rejected_ids.is_empty() {
            return changes;
        }
        let upserts = changes
            .upserts
            .into_iter()
            .filter(|(id, _)| !self.rejected_ids.contains(id))
            .collect();
        StrokeChanges {
            upserts,
            deletes: changes.deletes,
        }
    }

    fn queue_pending_image_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        let mut iter = ids.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        let mut existing: BTreeSet<String> =
            self.pending_initial_image_ids.iter().cloned().collect();
        for id in iter {
            if !self.rejected_ids.contains(&id) && existing.insert(id.clone()) {
                self.pending_initial_image_ids.push_back(id);
            }
        }
    }

    fn requeue_front_image_ids(&mut self, ids: &[String]) {
        for id in ids.iter().rev() {
            if !self.rejected_ids.contains(id)
                && !self
                    .pending_initial_image_ids
                    .iter()
                    .any(|existing| existing == id)
            {
                self.pending_initial_image_ids.push_front(id.clone());
            }
        }
    }

    fn queue_pending_deletes(&mut self, ids: impl IntoIterator<Item = String>) {
        let mut existing: BTreeSet<String> = self.pending_deletes.iter().cloned().collect();
        for id in ids {
            if existing.insert(id.clone()) {
                self.pending_deletes.push_back(id);
            }
        }
    }

    fn requeue_front_deletes(&mut self, ids: &[String]) {
        for id in ids.iter().rev() {
            if !self.pending_deletes.iter().any(|existing| existing == id) {
                self.pending_deletes.push_front(id.clone());
            }
        }
    }

    fn mark_rejected_ids(&mut self, rejected_ids: &[String]) {
        if rejected_ids.is_empty() {
            return;
        }
        let rejected_set: BTreeSet<&str> = rejected_ids.iter().map(String::as_str).collect();
        self.pending_initial_image_ids
            .retain(|id| !rejected_set.contains(id.as_str()));
        for id in rejected_ids {
            self.rejected_ids.insert(id.clone());
        }
    }

    fn reject_413_batch(
        &mut self,
        non_image_upserts: &BTreeMap<String, Value>,
        image_ids: &[String],
        deletes: &[String],
    ) {
        let has_images = !image_ids.is_empty();
        let has_non_images = !non_image_upserts.is_empty();
        let has_upserts = has_images || has_non_images;

        // Preserve deletes whenever upserts were present so a 413 never drops deletes.
        if has_upserts && !deletes.is_empty() {
            self.requeue_front_deletes(deletes);
        }

        if has_images {
            // Blame image strokes only; isolate non-image upserts for a separate commit.
            if has_non_images {
                for (id, value) in non_image_upserts {
                    if !self.rejected_ids.contains(id) {
                        self.pending_non_image_upserts
                            .entry(id.clone())
                            .or_insert_with(|| value.clone());
                    }
                }
            }
            self.mark_rejected_ids(image_ids);
        } else if has_non_images {
            let ids: Vec<String> = non_image_upserts.keys().cloned().collect();
            self.mark_rejected_ids(&ids);
        }
    }

    /// Only rewind `self.seq` and clear `self.in_flight` when `in_flight` is `Some(f)` and
    /// `error_seq == Some(f.seq)`. Leaves state untouched for `None` or mismatched `seq`.
    fn handle_non_fatal_413(&mut self, error_seq: Option<u64>) -> bool {
        let Some(error_seq) = error_seq else {
            tracing::warn!("Ignoring WS 413 without seq; keeping in_flight and seq unchanged");
            return false;
        };
        if !self.in_flight.as_ref().is_some_and(|f| f.seq == error_seq) {
            tracing::warn!(
                error_seq,
                in_flight_seq = ?self.in_flight.as_ref().map(|f| f.seq),
                "Ignoring WS 413 with mismatched seq"
            );
            return false;
        }
        let Some(f) = self.in_flight.take() else {
            return false;
        };
        self.has_unacked_local_changes = false;
        if self.seq == f.seq {
            self.seq = self.seq.saturating_sub(1);
        }
        self.reject_413_batch(
            f.non_image_upserts.as_ref(),
            f.image_ids.as_slice(),
            f.deletes.as_slice(),
        );
        true
    }
}

enum WsLoopOutcome {
    Stopped,
    FallbackToHttp,
}

#[derive(Default)]
struct PendingRemoteChanges {
    upserts: BTreeMap<String, Value>,
    deletes: BTreeSet<String>,
}

impl PendingRemoteChanges {
    fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.deletes.is_empty()
    }

    fn clear(&mut self) {
        self.upserts.clear();
        self.deletes.clear();
    }

    fn push_events(&mut self, events: Vec<ExchangeEvent>) {
        for event in events {
            for id in event.deletes {
                self.upserts.remove(&id);
                self.deletes.insert(id);
            }
            for (id, value) in event.upserts {
                self.deletes.remove(&id);
                self.upserts.insert(id, value);
            }
        }
    }

    fn supersede_parts<'a>(
        &mut self,
        upsert_ids: impl IntoIterator<Item = &'a str>,
        deletes: &[String],
    ) {
        if self.is_empty() {
            return;
        }
        for id in upsert_ids {
            self.upserts.remove(id);
            self.deletes.remove(id);
        }
        for id in deletes {
            self.upserts.remove(id);
            self.deletes.remove(id);
        }
    }

    fn take(&mut self) -> StrokeChanges {
        StrokeChanges {
            upserts: std::mem::take(&mut self.upserts),
            deletes: std::mem::take(&mut self.deletes).into_iter().collect(),
        }
    }
}

#[derive(Debug)]
struct RequestError {
    status: Option<u16>,
    retryable: bool,
    message: String,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestError {}

fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(25))
        .timeout_write(Duration::from_secs(25))
        .redirects(0)
        .build()
}

fn validate_url(input: &str, room: bool) -> anyhow::Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Введите адрес сервера или ссылку на комнату");
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_owned()
    } else if trimmed.split(['/', '?', '#']).next().is_some_and(|head| {
        !head.contains(':')
            || head.contains('.')
            || head.starts_with('[')
            || head.starts_with("localhost:")
    }) {
        format!("http://{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let url = url::Url::parse(&normalized).context("Некорректный адрес")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("Нужен адрес http(s) без пароля, параметров и фрагмента");
    }
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.iter().any(|s| *s == "." || *s == "..") {
        bail!("Некорректный путь в адресе");
    }
    if room {
        if segments.len() < 2 {
            bail!("Вставьте полную ссылку на комнату: https://сервер/rooms/…");
        }
        let kind = segments[segments.len() - 2];
        let token = segments[segments.len() - 1];
        if kind != "rooms"
            || token.len() < 32
            || token.len() > 100
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("Вставьте полную ссылку на комнату: https://сервер/rooms/…");
        }
    } else if segments.len() >= 2 && segments[segments.len() - 2] == "rooms" {
        bail!("Для создания комнаты укажите адрес сервера без /rooms/…");
    }
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

async fn encode_json_body<B: Serialize + Send + 'static>(
    payload: B,
) -> anyhow::Result<(Arc<EncodedBody>, usize)> {
    blocking::unblock(move || {
        let raw = serde_json::to_vec(&payload)?;
        let raw_len = raw.len();
        if raw_len >= GZIP_MIN_BYTES {
            let mut encoder =
                GzEncoder::new(Vec::with_capacity(raw_len / 2), Compression::fast());
            encoder.write_all(&raw)?;
            let compressed = encoder.finish()?;
            Ok((
                Arc::new(EncodedBody {
                    bytes: compressed,
                    gzip: true,
                }),
                raw_len,
            ))
        } else {
            Ok((
                Arc::new(EncodedBody {
                    bytes: raw,
                    gzip: false,
                }),
                raw_len,
            ))
        }
    })
    .await
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn ws_commit_json_len(
    seq: u64,
    since: u64,
    upserts: &BTreeMap<String, Value>,
    deletes: &[String],
) -> anyhow::Result<usize> {
    #[derive(Serialize)]
    struct CommitMeasure<'a> {
        #[serde(rename = "type")]
        msg_type: &'static str,
        seq: u64,
        since: u64,
        upserts: &'a BTreeMap<String, Value>,
        deletes: &'a [String],
    }
    let mut counter = ByteCounter(0);
    serde_json::to_writer(
        &mut counter,
        &CommitMeasure {
            msg_type: "commit",
            seq,
            since,
            upserts,
            deletes,
        },
    )?;
    Ok(counter.0)
}

async fn encode_ws_commit_async(
    seq: u64,
    since: u64,
    upserts: Arc<BTreeMap<String, Value>>,
    deletes: Arc<Vec<String>>,
) -> anyhow::Result<Option<Arc<ws_proto::EncodedWsCommit>>> {
    blocking::unblock(move || {
        let raw_len = ws_commit_json_len(seq, since, upserts.as_ref(), deletes.as_slice())?;
        if !blobs::preflight_check_commit_size(raw_len, blobs::MAX_STATE_BYTES) {
            return Ok(None);
        }
        let encoded = ws_proto::encode_commit(seq, since, upserts, deletes)?;
        Ok(Some(Arc::new(encoded)))
    })
    .await
}

fn dispatch_warning_toast(
    weak_canvas: &glib::WeakRef<RnCanvas>,
    weak_window: &glib::WeakRef<RnAppWindow>,
    message: &str,
) {
    if let Some(window) = weak_canvas
        .upgrade()
        .and_then(|c| c.root().and_downcast::<RnAppWindow>())
        .or_else(|| weak_window.upgrade())
    {
        window
            .overlays()
            .dispatch_toast_text(message, Some(Duration::from_secs(6)));
    }
}

async fn hydrate_exchange_events(
    agent: &ureq::Agent,
    room_url: &str,
    events: Vec<ExchangeEvent>,
    store: &blobs::BlobStore,
) -> (Vec<ExchangeEvent>, usize) {
    let any_work = events.iter().any(|ev| {
        ev.upserts
            .values()
            .any(|v| blobs::has_blob_ref(v) || compact::has_compact_path(v))
    });
    if !any_work {
        return (events, 0);
    }
    let mut out = Vec::with_capacity(events.len());
    let mut total_skipped = 0usize;
    for mut ev in events {
        if ev.upserts.values().any(blobs::has_blob_ref) {
            let (hydrated, skipped) = blobs::hydrate_incoming_upserts(
                agent.clone(),
                room_url.to_owned(),
                ev.upserts,
                store.clone(),
            )
            .await;
            ev.upserts = hydrated;
            total_skipped += skipped;
        }
        if ev.upserts.values().any(compact::has_compact_path) {
            let (expanded, skipped) = compact::expand_upserts_async(ev.upserts).await;
            ev.upserts = expanded;
            total_skipped += skipped;
        }
        out.push(ev);
    }
    (out, total_skipped)
}

async fn request<T: DeserializeOwned + Send + 'static>(
    agent: ureq::Agent,
    url: String,
    body: Option<Arc<EncodedBody>>,
) -> Result<T, RequestError> {
    request_limited(agent, url, body, MAX_RESPONSE_BYTES).await
}

async fn request_limited<T: DeserializeOwned + Send + 'static>(
    agent: ureq::Agent,
    url: String,
    body: Option<Arc<EncodedBody>>,
    max_bytes: usize,
) -> Result<T, RequestError> {
    blocking::unblock(move || {
        let result = if let Some(body) = body {
            let mut req = agent.post(&url).set("Content-Type", "application/json");
            if body.gzip {
                req = req.set("Content-Encoding", "gzip");
            }
            req.send_bytes(&body.bytes)
        } else {
            agent.get(&url).call()
        };
        // Avoid exposing capability URLs via error messages and logs.
        let response = match result {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) => {
                let message = match code {
                    404 => "Комната не найдена или срок её жизни истёк (HTTP 404)".to_owned(),
                    409 => "Состояние комнаты устарело или конфликт последовательности (HTTP 409)"
                        .to_owned(),
                    413 => "Превышен максимальный размер комнаты на сервере (HTTP 413)".to_owned(),
                    503 => "Сервер перегружен или достигнут лимит комнат/участников (HTTP 503)"
                        .to_owned(),
                    _ => format!("Сервер вернул HTTP {code}"),
                };
                return Err(RequestError {
                    status: Some(code),
                    retryable: matches!(code, 408 | 429 | 500 | 502 | 503 | 504),
                    message,
                });
            }
            Err(_) => {
                return Err(RequestError {
                    status: None,
                    retryable: true,
                    message: "Не удалось связаться с сервером (тайм-аут или ошибка сети)"
                        .to_owned(),
                });
            }
        };
        let status = response.status();
        if (300..400).contains(&status) {
            return Err(RequestError {
                status: Some(status),
                retryable: false,
                message: format!(
                    "Сервер вернул перенаправление HTTP {status}; укажите конечный адрес (например, https://…)"
                ),
            });
        }
        let mut bytes = vec![];
        response
            .into_reader()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| RequestError {
                status: Some(status),
                retryable: true,
                message: "Обрыв соединения при чтении ответа сервера".to_owned(),
            })?;
        if bytes.len() > max_bytes {
            return Err(RequestError {
                status: Some(status),
                retryable: false,
                message: "Ответ сервера слишком большой".to_owned(),
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| RequestError {
            status: Some(status),
            retryable: false,
            message: "Сервер вернул некорректный JSON-ответ".to_owned(),
        })
    })
    .await
}

async fn request_with_retry<T: DeserializeOwned + Send + 'static>(
    agent: &ureq::Agent,
    url: &str,
    body: Option<Arc<EncodedBody>>,
    running: &Rc<Cell<bool>>,
) -> Result<T, RequestError> {
    let mut attempt = 0usize;
    loop {
        match request(agent.clone(), url.to_owned(), body.clone()).await {
            Ok(val) => return Ok(val),
            // A network interruption should not discard the session (or the unacknowledged
            // encoded batch). HTTP errors still follow the bounded retry policy.
            Err(err)
                if err.retryable
                    && (err.status.is_none() || attempt < MAX_SYNC_RETRIES)
                    && running.get() =>
            {
                attempt = (attempt + 1).min(MAX_SYNC_RETRIES);
                let backoff_ms = (400u64 << (attempt - 1)).min(8_000);
                glib::timeout_future(Duration::from_millis(backoff_ms)).await;
                if !running.get() {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn refresh_actions(window: &RnAppWindow) {
    let online = window
        .active_tab_canvas()
        .is_some_and(|canvas| canvas.imp().online_session.borrow().is_some());
    for name in ["online-copy-link", "online-disconnect"] {
        if let Some(action) = window
            .lookup_action(name)
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            action.set_enabled(online);
        }
    }
}

pub(crate) fn setup_actions(window: &RnAppWindow) {
    let connect_busy = Rc::new(Cell::new(false));
    for (name, operation) in [
        ("online-connect", 0),
        ("online-copy-link", 1),
        ("online-disconnect", 2),
    ] {
        let action = gio::SimpleAction::new(name, None);
        if operation != 0 {
            action.set_enabled(false);
        }
        let weak = window.downgrade();
        let connect_busy = connect_busy.clone();
        action.connect_activate(move |_, _| {
            let Some(window) = weak.upgrade() else { return };
            match operation {
                0 => {
                    if connect_busy.get() {
                        return;
                    }
                    connect_busy.set(true);
                    let connect_busy = connect_busy.clone();
                    glib::spawn_future_local(async move {
                        connect_dialog(&window).await;
                        connect_busy.set(false);
                    });
                }
                1 => {
                    if let Some(canvas) = window.active_tab_canvas() {
                        if let Some(session) = canvas.imp().online_session.borrow().as_ref() {
                            window.clipboard().set_text(&session.url);
                            window.overlays().dispatch_toast_text(
                                "Ссылка на комнату скопирована",
                                Some(Duration::from_secs(3)),
                            );
                        }
                    }
                }
                _ => {
                    if let Some(canvas) = window.active_tab_canvas() {
                        disconnect(&canvas);
                        window.refresh_ui();
                    }
                }
            }
        });
        window.add_action(&action);
    }
}

fn should_fallback_on_ws_not_found(ever_welcomed: bool) -> bool {
    !ever_welcomed
}

fn should_mark_unsaved_on_stop(
    is_error: bool,
    has_unsent_local_changes: bool,
    has_canvas_content: bool,
) -> bool {
    is_error && (has_unsent_local_changes || has_canvas_content)
}

fn sync_error_toast_message(
    error: &dyn std::fmt::Display,
    has_unsent_local_changes: bool,
) -> String {
    if has_unsent_local_changes {
        format!(
            "Онлайн-сеанс остановлен: {error}. Вкладка оставлена открытой локально, чтобы вы могли сохранить неотправленные правки; ссылка на комнату скопирована в буфер обмена."
        )
    } else {
        format!(
            "Онлайн-сеанс остановлен: {error}. Вкладка оставлена открытой локально — вы можете сохранить документ или подключиться заново; ссылка на комнату скопирована в буфер обмена."
        )
    }
}

pub(crate) fn disconnect(canvas: &RnCanvas) {
    let session = canvas.imp().online_session.borrow_mut().take();
    if let Some(mut session) = session {
        session.running.set(false);
        session.live.close_ws();
        session.collab_history.borrow_mut().clear();
        canvas.imp().online_pointer_down.set(false);
        canvas.queue_draw();
        let flags = canvas.engine_mut().end_collaboration();
        canvas.emit_handle_widget_flags(flags);
        if canvas.output_file().is_none() {
            canvas.set_unsaved_changes(false);
        }
    }
}

/// Used during widget disposal where emitting GTK signals on the canvas is unsafe.
pub(crate) fn disconnect_on_dispose(canvas: &RnCanvas) {
    let session = canvas.imp().online_session.borrow_mut().take();
    if let Some(mut session) = session {
        session.running.set(false);
        session.live.close_ws();
        session.collab_history.borrow_mut().clear();
        let _ = canvas.engine_mut().end_collaboration();
    }
}

fn is_pointer_actively_drawing(canvas: &RnCanvas) -> bool {
    if canvas.engine_ref().active_brush().is_some() {
        return true;
    }
    if !canvas.imp().online_pointer_down.get() {
        return false;
    }
    if canvas.engine_ref().penholder.current_pen_progress() == PenProgress::InProgress {
        true
    } else {
        // Recover automatically if a ButtonRelease event was lost (e.g. focus loss).
        canvas.imp().online_pointer_down.set(false);
        false
    }
}

fn is_typewriter_actively_editing(
    canvas: &RnCanvas,
    last_local_change: Option<Instant>,
    has_local_changes: bool,
) -> bool {
    let engine = canvas.engine_ref();
    if !engine.penholder.is_handling_text_input() {
        return false;
    }
    has_local_changes
        || last_local_change.is_some_and(|instant| instant.elapsed() < TYPEWRITER_ACTIVE_WINDOW)
}

async fn wait_for_root_attached(
    weak_canvas: &glib::WeakRef<RnCanvas>,
    running: &Rc<Cell<bool>>,
) -> Option<RnCanvas> {
    for attempt in 0..=10 {
        if !running.get() {
            return None;
        }
        let canvas = weak_canvas.upgrade()?;
        if canvas.root().is_some() {
            return Some(canvas);
        }
        drop(canvas);
        if attempt == 10 {
            return None;
        }
        glib::timeout_future(Duration::from_millis(50)).await;
    }
    None
}

async fn get_attached_canvas(
    weak_canvas: &glib::WeakRef<RnCanvas>,
    running: &Rc<Cell<bool>>,
) -> Option<RnCanvas> {
    if !running.get() {
        return None;
    }
    let canvas = weak_canvas.upgrade()?;
    if canvas.root().is_some() {
        return Some(canvas);
    }
    drop(canvas);
    wait_for_root_attached(weak_canvas, running).await
}

fn is_fatal_blob_upload_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RequestError>()
        .is_some_and(|req| req.status == Some(404))
}

fn is_transient_blob_upload_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RequestError>()
        .is_some_and(|req| req.retryable || req.status.is_none())
}

fn split_changes_with_image_limit(
    canvas: &RnCanvas,
    state: &Rc<RefCell<CollaborationState>>,
    ctx: &mut SyncContext,
    changes: StrokeChanges,
) -> anyhow::Result<(BTreeMap<String, Value>, BTreeMap<String, Value>, Vec<String>)> {
    let mut images = BTreeMap::new();

    if !changes.deletes.is_empty() {
        for id in &changes.deletes {
            ctx.pending_non_image_upserts.remove(id);
        }
        ctx.queue_pending_deletes(changes.deletes);
    }

    for (id, value) in changes.upserts {
        ctx.pending_deletes.retain(|d| d != &id);
        if blobs::is_bitmapimage_stroke(&value) {
            images.insert(id, value);
        } else {
            ctx.pending_non_image_upserts.insert(id, value);
        }
    }

    if !images.is_empty() && !ctx.pending_initial_image_ids.is_empty() {
        ctx.pending_initial_image_ids
            .retain(|id| !images.contains_key(id));
    }

    // Never bundle deletes or non-image upserts together with image uploads so a 413 or
    // transient blob failure can never drop deletes or blacklist innocent strokes.
    if ctx.has_priority_outgoing() {
        if !images.is_empty() {
            ctx.queue_pending_image_ids(images.into_keys());
        }
        let non_images = std::mem::take(&mut ctx.pending_non_image_upserts);
        let deletes: Vec<String> = ctx.pending_deletes.drain(..).collect();
        return Ok((non_images, BTreeMap::new(), deletes));
    }

    let mut non_images = BTreeMap::new();
    let max_images = if ctx.blobs.is_blobs_unsupported() {
        1
    } else {
        MAX_IMAGES_PER_BATCH
    };

    if images.len() > max_images {
        let extra_ids: Vec<String> = images.keys().skip(max_images).cloned().collect();
        for id in &extra_ids {
            images.remove(id);
        }
        ctx.queue_pending_image_ids(extra_ids);
    }

    let room = max_images.saturating_sub(images.len());
    if room > 0 && !ctx.pending_initial_image_ids.is_empty() {
        let mut to_export = Vec::with_capacity(room);
        while to_export.len() < room {
            let Some(id) = ctx.pending_initial_image_ids.pop_front() else {
                break;
            };
            if !ctx.rejected_ids.contains(&id) && !images.contains_key(&id) {
                to_export.push(id);
            }
        }
        if !to_export.is_empty() {
            let exported = state
                .borrow()
                .export_strokes_by_ids(&canvas.engine_ref(), &to_export)?;
            for (id, value) in exported {
                if blobs::is_bitmapimage_stroke(&value) {
                    images.insert(id, value);
                } else {
                    non_images.insert(id, value);
                }
            }
        }
    }

    Ok((non_images, images, Vec::new()))
}

#[allow(clippy::too_many_arguments)]
async fn prepare_outgoing_batch(
    agent: &ureq::Agent,
    url: &str,
    weak_canvas: &glib::WeakRef<RnCanvas>,
    weak_window: &glib::WeakRef<RnAppWindow>,
    running: &Rc<Cell<bool>>,
    ctx: &mut SyncContext,
    non_images: BTreeMap<String, Value>,
    images: BTreeMap<String, Value>,
    deletes: Arc<Vec<String>>,
) -> anyhow::Result<PrepareBatchOutcome> {
    let mut image_ids: Vec<String> = images.keys().cloned().collect();

    let (non_image_upserts, wire_upserts, skipped_too_large) =
        if !ctx.blobs.is_blobs_unsupported() && images.values().any(blobs::has_inline_bitmap_data) {
            let prep = match blobs::prepare_outgoing_upserts(
                agent.clone(),
                url.to_owned(),
                images,
                ctx.blobs.clone(),
            )
            .await
            {
                Ok(prep) => prep,
                Err(err) if !is_fatal_blob_upload_error(&err) && is_transient_blob_upload_error(&err) => {
                    ctx.requeue_front_image_ids(&image_ids);
                    ctx.requeue_front_deletes(deletes.as_slice());
                    for (id, value) in non_images {
                        if !ctx.rejected_ids.contains(&id) {
                            ctx.pending_non_image_upserts
                                .entry(id)
                                .or_insert(value);
                        }
                    }
                    return Ok(PrepareBatchOutcome::TransientError {
                        message: err.to_string(),
                    });
                }
                Err(err) => return Err(err),
            };
            if !running.get() {
                return Ok(PrepareBatchOutcome::Stopped);
            }
            if prep.blobs_unsupported {
                dispatch_warning_toast(weak_canvas, weak_window, TOAST_BLOBS_UNSUPPORTED);
                // Legacy server without /blobs: re-queue images so they drain 1-by-1 inline
                // through the 24 MiB pre-flight check without cloning the batch up front.
                ctx.requeue_front_image_ids(&image_ids);
                image_ids.clear();
                let non_image_arc = Arc::new(non_images);
                let wire_arc = if non_image_arc.values().any(compact::has_expandable_segments) {
                    let mut wire = (*non_image_arc).clone();
                    compact::compact_upserts(&mut wire);
                    Arc::new(wire)
                } else {
                    non_image_arc.clone()
                };
                (non_image_arc, wire_arc, Vec::new())
            } else {
                let non_image_arc = Arc::new(non_images);
                let wire_arc = if non_image_arc.is_empty() {
                    Arc::new(prep.upserts)
                } else {
                    let mut combined = (*non_image_arc).clone();
                    compact::compact_upserts(&mut combined);
                    combined.extend(prep.upserts);
                    Arc::new(combined)
                };
                (non_image_arc, wire_arc, prep.skipped_too_large)
            }
        } else {
            let non_image_arc = Arc::new(non_images);
            let needs_compact = non_image_arc.values().any(compact::has_expandable_segments);
            let wire_arc = if images.is_empty() && !needs_compact {
                non_image_arc.clone()
            } else {
                let mut combined = (*non_image_arc).clone();
                if needs_compact {
                    compact::compact_upserts(&mut combined);
                }
                combined.extend(images);
                Arc::new(combined)
            };
            (non_image_arc, wire_arc, Vec::new())
        };

    if !running.get() {
        return Ok(PrepareBatchOutcome::Stopped);
    }
    if !skipped_too_large.is_empty() {
        let skipped_set: BTreeSet<&str> = skipped_too_large.iter().map(String::as_str).collect();
        image_ids.retain(|id| !skipped_set.contains(id.as_str()));
        for id in skipped_too_large {
            ctx.rejected_ids.insert(id);
        }
        dispatch_warning_toast(weak_canvas, weak_window, TOAST_BLOB_TOO_LARGE);
    }

    Ok(PrepareBatchOutcome::Ready(PreparedBatch {
        non_image_upserts,
        image_ids: Arc::new(image_ids),
        wire_upserts,
        deletes,
    }))
}

fn export_resync_upserts(
    weak_canvas: &glib::WeakRef<RnCanvas>,
    state: &Rc<RefCell<CollaborationState>>,
    mut base_non_images: BTreeMap<String, Value>,
    in_flight_image_ids: &[String],
    pending_initial_image_ids: &mut VecDeque<String>,
) -> BTreeMap<String, Value> {
    let mut ids_to_export: Vec<String> = Vec::with_capacity(
        in_flight_image_ids.len() + pending_initial_image_ids.len(),
    );
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for id in in_flight_image_ids {
        if seen.insert(id.clone()) {
            ids_to_export.push(id.clone());
        }
    }
    for id in pending_initial_image_ids.drain(..) {
        if seen.insert(id.clone()) {
            ids_to_export.push(id);
        }
    }
    if !ids_to_export.is_empty() {
        if let Some(canvas) = weak_canvas.upgrade() {
            match state
                .borrow()
                .export_strokes_by_ids(&canvas.engine_ref(), &ids_to_export)
            {
                Ok(exported) => {
                    for (id, value) in exported {
                        base_non_images.entry(id).or_insert(value);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to re-export image stroke(s) during 409 resync"
                    );
                }
            }
        }
    }
    base_non_images
}

fn try_apply_pending_remote(
    canvas: &RnCanvas,
    state: &Rc<RefCell<CollaborationState>>,
    ctx: &mut SyncContext,
    has_local_changes: bool,
) -> anyhow::Result<bool> {
    if ctx.pending_remote.is_empty()
        || is_pointer_actively_drawing(canvas)
        || is_typewriter_actively_editing(canvas, ctx.last_local_change, has_local_changes)
    {
        return Ok(false);
    }
    // Flush any local edit recorded right before applying remote changes,
    // so remote edits are never attributed to the local user's undo entry.
    let recorded = flush_pending_collab_undo(canvas);
    let render_content = canvas.is_mapped();
    let collab_history = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|s| s.collab_history.clone());
    let (mut flags, skipped) = {
        let mut engine = canvas.engine_mut();
        let mut st = state.borrow_mut();
        let (flags, skipped) = st.apply_resilient(
            &mut engine,
            ctx.pending_remote.take(),
            render_content,
        )?;
        if let Some(history) = &collab_history {
            history.borrow_mut().sync_checkpoint(&engine, &mut st);
        }
        (flags, skipped)
    };
    if recorded {
        flags.hide_undo = Some(!can_undo(canvas));
        flags.hide_redo = Some(!can_redo(canvas));
    }
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "Skipped invalid remote stroke(s) during online sync"
        );
    }
    canvas.emit_handle_widget_flags(flags);
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        if session.live.prune_stale_and_durable(&state.borrow()) {
            canvas.queue_draw();
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn perform_snapshot_resync(
    agent: &ureq::Agent,
    url: &str,
    weak_canvas: &glib::WeakRef<RnCanvas>,
    weak_window: &glib::WeakRef<RnAppWindow>,
    running: &Rc<Cell<bool>>,
    state: &Rc<RefCell<CollaborationState>>,
    ctx: &mut SyncContext,
    sent_upserts: &BTreeMap<String, Value>,
    sent_deletes: &[String],
) -> anyhow::Result<bool> {
    let snapshot: Snapshot = request_with_retry(agent, url, None, running).await?;
    if snapshot.protocol != 1 {
        bail!("Несовместимая версия протокола");
    }
    let (hydrated_strokes, skipped_blobs) = blobs::hydrate_incoming_upserts(
        agent.clone(),
        url.to_owned(),
        snapshot.strokes,
        ctx.blobs.clone(),
    )
    .await;
    let (hydrated_strokes, skipped_compact) =
        compact::expand_upserts_async(hydrated_strokes).await;
    if skipped_blobs + skipped_compact > 0 {
        tracing::warn!(
            skipped_blobs,
            skipped_compact,
            "Skipped remote stroke(s) during online room resync"
        );
    }
    if !running.get() {
        return Ok(false);
    }
    while running.get() {
        let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
            return Ok(false);
        };
        if !is_pointer_actively_drawing(&canvas)
            && !is_typewriter_actively_editing(&canvas, ctx.last_local_change, false)
        {
            break;
        }
        drop(canvas);
        glib::timeout_future(Duration::from_millis(50)).await;
    }
    if !running.get() {
        return Ok(false);
    }
    let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
        return Ok(false);
    };
    let render_content = canvas.is_mapped();
    let recorded = flush_pending_collab_undo(&canvas);
    let collab_history = canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .map(|s| s.collab_history.clone());
    let (mut flags, skipped) = {
        let mut engine = canvas.engine_mut();
        engine.document = snapshot.document;
        let mut st = state.borrow_mut();
        let (mut flags, skipped) = st.merge_resync(
            &mut engine,
            hydrated_strokes,
            sent_upserts,
            sent_deletes,
            render_content,
        )?;
        if let Some(history) = &collab_history {
            history.borrow_mut().sync_checkpoint(&engine, &mut st);
        }
        if render_content {
            flags |= engine.background_rendering_regenerate();
        }
        (flags, skipped)
    };
    if recorded {
        flags.hide_undo = Some(!can_undo(&canvas));
        flags.hide_redo = Some(!can_redo(&canvas));
    }
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "Skipped invalid stroke(s) during online room resync"
        );
    }
    flags.resize = true;
    canvas.emit_handle_widget_flags(flags);

    ctx.in_flight = None;
    ctx.has_unacked_local_changes = false;
    ctx.pending_remote.clear();
    ctx.revision = snapshot.revision;
    ctx.client = uuid::Uuid::new_v4().to_string();
    ctx.seq = 0;
    ctx.last_activity = Instant::now();

    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        session.live.set_client(ctx.client.clone());
    }

    if let Some(window) = canvas
        .root()
        .and_downcast::<RnAppWindow>()
        .or_else(|| weak_window.upgrade())
    {
        window.overlays().dispatch_toast_text(
            "Состояние комнаты пересинхронизировано",
            Some(Duration::from_secs(3)),
        );
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_session(
    agent: &ureq::Agent,
    url: &str,
    weak_canvas: &glib::WeakRef<RnCanvas>,
    weak_window: &glib::WeakRef<RnAppWindow>,
    running: &Rc<Cell<bool>>,
    state: &Rc<RefCell<CollaborationState>>,
    ctx: &mut SyncContext,
    durable_wake_rx: smol::channel::Receiver<()>,
    live_wake_rx: smol::channel::Receiver<()>,
) -> anyhow::Result<WsLoopOutcome> {
    let ws_url = ws_proto::room_http_to_ws_url(url)?;
    let mut ws_handle: Option<ws_client::WsHandle> = None;
    let mut ws_rx: Option<smol::channel::Receiver<ws_client::WsInbound>> = None;
    let mut ws_ready = false;
    let mut ever_welcomed = false;
    let mut backoff = WS_RECONNECT_INITIAL;
    let mut reconnect_at: Option<Instant> = Some(Instant::now());
    let mut blob_backoff = WS_RECONNECT_INITIAL;
    let mut blob_retry_at: Option<Instant> = None;
    let mut blob_upload_warned = false;
    let mut next_live_flush = Instant::now();
    let mut next_durable_check = Instant::now();
    let mut next_prune = Instant::now() + WS_PRUNE_INTERVAL;
    let mut force_durable_check = false;

    let close_ws = |ws_handle: &mut Option<ws_client::WsHandle>,
                    ws_rx: &mut Option<smol::channel::Receiver<ws_client::WsInbound>>,
                    ws_ready: &mut bool| {
        if let Some(h) = ws_handle.take() {
            h.close();
        }
        *ws_rx = None;
        *ws_ready = false;
        clear_session_ws(weak_canvas);
    };

    let outcome: anyhow::Result<WsLoopOutcome> = async {
        while running.get() {
            let now = Instant::now();

            // 1. Initiate (re)connect if due.
            if ws_handle.is_none()
                && reconnect_at.is_some_and(|at| now >= at)
            {
                reconnect_at = None;
                let (handle, rx) = ws_client::connect(
                    ws_url.clone(),
                    ctx.client.clone(),
                    ctx.revision,
                    ctx.nickname.clone(),
                    ctx.cursor_color.clone(),
                );
                if let Some(canvas) = weak_canvas.upgrade() {
                    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
                        session.live.attach_ws(handle.clone());
                        session.ws_handle = Some(handle.clone());
                        session.ws_ready = false;
                    }
                }
                ws_handle = Some(handle);
                ws_rx = Some(rx);
            }

            // 2. Periodic 20ms/250ms live frame flush (cursor, tool, ink deltas, laser, activity).
            if ws_ready && now >= next_live_flush {
                let Some(canvas) = get_attached_canvas(weak_canvas, running).await else {
                    return Ok(WsLoopOutcome::Stopped);
                };
                let active = if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut()
                {
                    session.live.flush_ws(&canvas);
                    session.live.has_ws_pending()
                } else {
                    false
                };
                next_live_flush = Instant::now()
                    + if active {
                        WS_LIVE_FLUSH_ACTIVE
                    } else {
                        WS_LIVE_FLUSH_IDLE
                    };
            }

            // 3. Periodic stale overlay & durable-preview pruning.
            if now >= next_prune {
                if let Some(canvas) = weak_canvas.upgrade() {
                    let redraw = canvas
                        .imp()
                        .online_session
                        .borrow_mut()
                        .as_mut()
                        .is_some_and(|s| s.live.prune_stale_and_durable(&state.borrow()));
                    if redraw {
                        canvas.queue_draw();
                    }
                }
                next_prune = Instant::now() + WS_PRUNE_INTERVAL;
            }

            // 4. Check & send local durable changes immediately when dirty (1 commit in-flight)
            //    and flush any deferred remote changes when local pen/typewriter is idle.
            if force_durable_check || now >= next_durable_check {
                let is_fallback_tick = !force_durable_check && now >= next_durable_check;
                force_durable_check = false;
                let Some(canvas) = get_attached_canvas(weak_canvas, running).await else {
                    return Ok(WsLoopOutcome::Stopped);
                };
                let drawing = is_pointer_actively_drawing(&canvas);
                let store_dirty = canvas
                    .imp()
                    .online_session
                    .borrow_mut()
                    .as_mut()
                    .is_some_and(|s| s.live.take_store_dirty());

                let image_backoff_active = blob_retry_at.is_some_and(|at| Instant::now() < at);
                if !drawing
                    && ctx.in_flight.is_none()
                    && (store_dirty
                        || is_fallback_tick
                        || ctx.has_priority_outgoing()
                        || (!image_backoff_active && !ctx.pending_initial_image_ids.is_empty()))
                {
                    let changes = state.borrow_mut().changes(&canvas.engine_ref())?;
                    let changes = ctx.filter_rejected_changes(changes);
                    if !changes.is_empty() || ctx.has_queued_outgoing() {
                        let (non_images, images, deletes) =
                            split_changes_with_image_limit(&canvas, state, ctx, changes)?;
                        if !non_images.is_empty() || !images.is_empty() || !deletes.is_empty() {
                            if flush_pending_collab_undo(&canvas) {
                                emit_undo_redo_flags(&canvas);
                            }
                            canvas.engine_mut().purge_trashed_strokes();
                            if blob_retry_at.is_some_and(|at| Instant::now() < at)
                                && !images.is_empty()
                                && non_images.is_empty()
                                && deletes.is_empty()
                            {
                                let image_ids: Vec<String> = images.into_keys().collect();
                                ctx.requeue_front_image_ids(&image_ids);
                                try_apply_pending_remote(&canvas, state, ctx, false)?;
                                drop(canvas);
                                next_durable_check = Instant::now() + WS_DURABLE_CHECK_FALLBACK;
                                continue;
                            }
                            drop(canvas);

                            let batch = match prepare_outgoing_batch(
                                agent,
                                url,
                                weak_canvas,
                                weak_window,
                                running,
                                ctx,
                                non_images,
                                images,
                                Arc::new(deletes),
                            )
                            .await?
                            {
                                PrepareBatchOutcome::Ready(batch) => {
                                    if !batch.image_ids.is_empty() {
                                        blob_retry_at = None;
                                        blob_backoff = WS_RECONNECT_INITIAL;
                                        blob_upload_warned = false;
                                    }
                                    batch
                                }
                                PrepareBatchOutcome::Stopped => {
                                    return Ok(WsLoopOutcome::Stopped);
                                }
                                PrepareBatchOutcome::TransientError { message } => {
                                    tracing::warn!(
                                        error = %message,
                                        retry_in_ms = blob_backoff.as_millis(),
                                        "Transient blob upload error during WebSocket session; backing off"
                                    );
                                    let retry_at = Instant::now() + blob_backoff;
                                    blob_retry_at = Some(retry_at);
                                    blob_backoff = (blob_backoff * 2).min(WS_BLOB_RETRY_MAX);
                                    if !blob_upload_warned {
                                        blob_upload_warned = true;
                                        dispatch_warning_toast(
                                            weak_canvas,
                                            weak_window,
                                            TOAST_BLOB_UPLOAD_TRANSIENT,
                                        );
                                    }
                                    next_durable_check = Instant::now() + WS_DURABLE_CHECK_FALLBACK;
                                    continue;
                                }
                            };
                            if batch.wire_upserts.is_empty() && batch.deletes.is_empty() {
                                if ctx.has_queued_outgoing() {
                                    force_durable_check = true;
                                } else {
                                    next_durable_check = Instant::now() + WS_DURABLE_CHECK_FALLBACK;
                                }
                                continue;
                            }

                            let next_seq = ctx.seq + 1;
                            let since = ctx.revision;
                            let Some(encoded) = encode_ws_commit_async(
                                next_seq,
                                since,
                                batch.wire_upserts.clone(),
                                batch.deletes.clone(),
                            )
                            .await?
                            else {
                                ctx.has_unacked_local_changes = false;
                                ctx.reject_413_batch(
                                    batch.non_image_upserts.as_ref(),
                                    batch.image_ids.as_slice(),
                                    batch.deletes.as_slice(),
                                );
                                dispatch_warning_toast(
                                    weak_canvas,
                                    weak_window,
                                    TOAST_COMMIT_TOO_LARGE,
                                );
                                if ctx.has_queued_outgoing() {
                                    force_durable_check = true;
                                } else {
                                    next_durable_check = Instant::now() + WS_DURABLE_CHECK_FALLBACK;
                                }
                                continue;
                            };
                            if !running.get() {
                                return Ok(WsLoopOutcome::Stopped);
                            }

                            ctx.seq = next_seq;
                            ctx.pending_remote.supersede_parts(
                                batch
                                    .non_image_upserts
                                    .keys()
                                    .map(String::as_str)
                                    .chain(batch.image_ids.iter().map(String::as_str)),
                                batch.deletes.as_slice(),
                            );
                            let change_now = Instant::now();
                            ctx.last_activity = change_now;
                            ctx.last_local_change = Some(change_now);
                            ctx.has_unacked_local_changes = true;

                            if ws_ready {
                                if let Some(handle) = &ws_handle {
                                    handle.send_commit(encoded.clone());
                                }
                            }
                            ctx.in_flight = Some(InFlightCommit {
                                seq: next_seq,
                                since,
                                non_image_upserts: batch.non_image_upserts,
                                image_ids: batch.image_ids,
                                deletes: batch.deletes,
                                encoded,
                            });

                            if let Some(canvas) = get_attached_canvas(weak_canvas, running).await {
                                try_apply_pending_remote(&canvas, state, ctx, true)?;
                                next_durable_check = Instant::now() + WS_DURABLE_CHECK_FALLBACK;
                            }
                            continue;
                        }
                    }
                } else if store_dirty {
                    // Re-arm dirty flag so changes are picked up as soon as drawing finishes.
                    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
                        session.live.mark_store_dirty(false);
                    }
                }

                try_apply_pending_remote(&canvas, state, ctx, false)?;
                drop(canvas);
                next_durable_check = Instant::now()
                    + if !ctx.pending_remote.is_empty() {
                        WS_LIVE_FLUSH_ACTIVE
                    } else {
                        WS_DURABLE_CHECK_FALLBACK
                    };
            }

            // 5. Compute next timer deadline without starvation.
            let now = Instant::now();
            let mut wake_at = next_durable_check.min(next_prune);
            if ws_ready {
                wake_at = wake_at.min(next_live_flush);
            }
            if let Some(at) = reconnect_at {
                wake_at = wake_at.min(at);
            }
            if let Some(at) = blob_retry_at {
                wake_at = wake_at.min(at);
            }
            let wait = wake_at.saturating_duration_since(now);
            if wait.is_zero() {
                continue;
            }

            // 6. Wait reactively for WS inbound, durable wakeup, live wakeup, or next deadline.
            let first_msg: Option<Result<ws_client::WsInbound, smol::channel::RecvError>> =
                if let Some(rx) = &ws_rx {
                    select_biased! {
                        msg = rx.recv().fuse() => Some(msg),
                        wake = durable_wake_rx.recv().fuse() => {
                            if wake.is_ok() {
                                force_durable_check = true;
                            }
                            None
                        }
                        lwake = live_wake_rx.recv().fuse() => {
                            if lwake.is_ok() {
                                let soon = Instant::now() + WS_LIVE_FLUSH_ACTIVE;
                                if next_live_flush > soon {
                                    next_live_flush = soon;
                                }
                            }
                            None
                        }
                        _ = glib::timeout_future(wait).fuse() => None,
                    }
                } else {
                    select_biased! {
                        wake = durable_wake_rx.recv().fuse() => {
                            if wake.is_ok() {
                                force_durable_check = true;
                            }
                            None
                        }
                        _ = glib::timeout_future(wait).fuse() => None,
                    }
                };

            if !running.get() {
                return Ok(WsLoopOutcome::Stopped);
            }

            let Some(first_msg) = first_msg else {
                continue;
            };

            // Collect a small batch of already-queued inbound messages to coalesce redraws.
            let mut batch = Vec::with_capacity(16);
            match first_msg {
                Ok(m) => batch.push(m),
                Err(_) => batch.push(ws_client::WsInbound::Disconnected(
                    "Канал WebSocket закрыт".to_owned(),
                )),
            }
            if let Some(rx) = &ws_rx {
                while batch.len() < 64 {
                    match rx.try_recv() {
                        Ok(m) => batch.push(m),
                        Err(_) => break,
                    }
                }
            }

            let mut need_title_refresh = false;
            let mut need_redraw = false;
            let mut need_resync = false;
            let mut need_reconnect = false;
            let mut fatal_error: Option<anyhow::Error> = None;
            let mut foreign_batches: Vec<(Vec<ExchangeEvent>, Option<SupersedeKeys>)> = Vec::new();
            let mut chat_events: Vec<ChatEvent> = Vec::new();

            for msg in batch {
                match msg {
                    ws_client::WsInbound::Connected => {}
                    ws_client::WsInbound::RoomNotFound => {
                        if should_fallback_on_ws_not_found(ever_welcomed) {
                            tracing::info!(
                                "WebSocket endpoint returned HTTP 404 before initial welcome; falling back to HTTP sync"
                            );
                            close_ws(&mut ws_handle, &mut ws_rx, &mut ws_ready);
                            return Ok(WsLoopOutcome::FallbackToHttp);
                        }
                        fatal_error = Some(anyhow!(
                            "Комната не найдена или срок её жизни истёк (HTTP 404)"
                        ));
                        break;
                    }
                    ws_client::WsInbound::FallbackToHttp => {
                        close_ws(&mut ws_handle, &mut ws_rx, &mut ws_ready);
                        return Ok(WsLoopOutcome::FallbackToHttp);
                    }
                    ws_client::WsInbound::Disconnected(reason) => {
                        tracing::debug!("WebSocket disconnected: {reason}");
                        need_reconnect = true;
                        break;
                    }
                    ws_client::WsInbound::Live(peer_id, frame) => {
                        if let Some(canvas) = weak_canvas.upgrade() {
                            if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut()
                            {
                                need_redraw |=
                                    session.live.on_ws_live_frame(peer_id, frame, &state.borrow());
                            }
                        }
                    }
                    ws_client::WsInbound::Control(ctrl) => match ctrl {
                        ws_proto::ServerControl::Welcome {
                            revision: welcome_rev,
                            resync,
                            peers,
                            events,
                            chat,
                            chats,
                            ..
                        } => {
                            ever_welcomed = true;
                            if resync {
                                need_resync = true;
                                break;
                            }
                            ws_ready = true;
                            backoff = WS_RECONNECT_INITIAL;
                            ctx.consecutive_resyncs = 0;

                            if let Some(canvas) = weak_canvas.upgrade() {
                                if let Some(session) =
                                    canvas.imp().online_session.borrow_mut().as_mut()
                                {
                                    let (header, redraw) = session.live.on_ws_peers(peers, true);
                                    session.live.on_ws_welcome_ready();
                                    session.ws_ready = true;
                                    need_title_refresh |= header;
                                    need_redraw |= redraw;
                                }
                            }
                            if !chats.is_empty() {
                                chat_events.push(ChatEvent::ThreadsSnapshot(chats));
                            } else if !chat.is_empty() {
                                chat_events.push(ChatEvent::Snapshot(chat));
                            }

                            let has_foreign = events
                                .iter()
                                .any(|ev| ev.client.as_deref() != Some(ctx.client.as_str()));
                            if has_foreign {
                                ctx.last_activity = Instant::now();
                                let supersede =
                                    supersede_for_in_flight(ctx.in_flight.as_ref(), welcome_rev);
                                foreign_batches.push((events, supersede));
                            }
                            ctx.revision = ctx.revision.max(welcome_rev);

                            // Idempotently resend any unacked commit with its original seq/since.
                            if let Some(in_flight) = &ctx.in_flight
                                && let Some(handle) = &ws_handle
                            {
                                handle.send_commit(in_flight.encoded.clone());
                            } else if ctx.has_queued_outgoing() {
                                force_durable_check = true;
                            }
                            next_live_flush = Instant::now();
                        }
                        ws_proto::ServerControl::Peers { peers } => {
                            if let Some(canvas) = weak_canvas.upgrade() {
                                if let Some(session) =
                                    canvas.imp().online_session.borrow_mut().as_mut()
                                {
                                    let (header, redraw) = session.live.on_ws_peers(peers, false);
                                    need_title_refresh |= header;
                                    need_redraw |= redraw;
                                }
                            }
                        }
                        ws_proto::ServerControl::Durable {
                            revision: new_rev,
                            events,
                        } => {
                            let has_foreign = events
                                .iter()
                                .any(|ev| ev.client.as_deref() != Some(ctx.client.as_str()));
                            if has_foreign {
                                ctx.last_activity = Instant::now();
                                let supersede =
                                    supersede_for_in_flight(ctx.in_flight.as_ref(), new_rev);
                                foreign_batches.push((events, supersede));
                            }
                            ctx.revision = ctx.revision.max(new_rev);
                        }
                        ws_proto::ServerControl::Ack {
                            seq: ack_seq,
                            revision: new_rev,
                            events,
                        } => {
                            if ctx.in_flight.as_ref().is_some_and(|f| f.seq == ack_seq) {
                                ctx.in_flight = None;
                                ctx.has_unacked_local_changes = false;
                                ctx.consecutive_resyncs = 0;
                                force_durable_check = true;
                            }
                            if new_rev > ctx.revision {
                                let has_foreign = events
                                    .iter()
                                    .any(|ev| ev.client.as_deref() != Some(ctx.client.as_str()));
                                if has_foreign {
                                    ctx.last_activity = Instant::now();
                                    foreign_batches.push((events, None));
                                }
                                ctx.revision = new_rev;
                            }
                        }
                        ws_proto::ServerControl::Error {
                            seq,
                            status,
                            message,
                        } => {
                            tracing::warn!(
                                ?seq,
                                status,
                                %message,
                                "Online WebSocket server returned error"
                            );
                            match status {
                                404 => {
                                    fatal_error = Some(anyhow!(
                                        "Комната не найдена или срок её жизни истёк (HTTP 404)"
                                    ));
                                    break;
                                }
                                413 => {
                                    if ctx.handle_non_fatal_413(seq) && ctx.has_queued_outgoing() {
                                        force_durable_check = true;
                                    }
                                    dispatch_warning_toast(
                                        weak_canvas,
                                        weak_window,
                                        TOAST_SERVER_413,
                                    );
                                }
                                409 => {
                                    need_resync = true;
                                    break;
                                }
                                403 if seq.is_none() => {
                                    let toast = if message.is_empty() {
                                        "Очистить или удалить этот чат может только его создатель"
                                    } else {
                                        "Недостаточно прав для этого действия с чатом комнаты"
                                    };
                                    dispatch_warning_toast(weak_canvas, weak_window, toast);
                                }
                                400 if seq.is_none() => {
                                    tracing::warn!(
                                        %message,
                                        "Non-fatal WS 400 error (chat/control); keeping session alive"
                                    );
                                }
                                408 | 429 | 500 | 502 | 503 | 504 => {
                                    need_reconnect = true;
                                    break;
                                }
                                _ => {
                                    let detail = if message.is_empty() {
                                        format!("Сервер вернул HTTP {status}")
                                    } else {
                                        format!("Сервер вернул ошибку {status}: {message}")
                                    };
                                    fatal_error = Some(anyhow!(detail));
                                    break;
                                }
                            }
                        }
                        ws_proto::ServerControl::Pong => {}
                        ws_proto::ServerControl::ChatMessage { thread_id, message } => {
                            let tid = thread_id
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| crate::ai::store::DEFAULT_THREAD_ID.to_owned());
                            chat_events.push(ChatEvent::Message {
                                thread_id: tid,
                                message,
                            });
                        }
                        ws_proto::ServerControl::ChatCleared { thread_id } => {
                            let tid = thread_id.filter(|s| !s.trim().is_empty());
                            chat_events.push(ChatEvent::Cleared { thread_id: tid });
                        }
                        ws_proto::ServerControl::ChatThreadCreated { thread } => {
                            chat_events.push(ChatEvent::ThreadCreated(thread));
                        }
                        ws_proto::ServerControl::ChatThreadRenamed { thread_id, title } => {
                            chat_events.push(ChatEvent::ThreadRenamed { thread_id, title });
                        }
                        ws_proto::ServerControl::ChatThreadDeleted { thread_id } => {
                            crate::localsettings::remove_ai_thread_owner_key(url, &thread_id);
                            chat_events.push(ChatEvent::ThreadDeleted { thread_id });
                        }
                    },
                }
            }

            if let Some(err) = fatal_error {
                return Err(err);
            }

            if !chat_events.is_empty()
                && let Some(canvas) = weak_canvas.upgrade()
            {
                for event in chat_events {
                    emit_chat_event(&canvas, event);
                }
            }

            if need_resync {
                close_ws(&mut ws_handle, &mut ws_rx, &mut ws_ready);
                if ctx.consecutive_resyncs >= MAX_CONSECUTIVE_RESYNCS {
                    bail!(
                        "Состояние комнаты устарело или конфликт последовательности (HTTP 409)"
                    );
                }
                ctx.consecutive_resyncs += 1;
                let (mut base_non_images, image_ids, mut sent_deletes) = match &ctx.in_flight {
                    Some(f) => (
                        (*f.non_image_upserts).clone(),
                        f.image_ids.clone(),
                        (*f.deletes).clone(),
                    ),
                    None => (BTreeMap::new(), Arc::new(Vec::new()), Vec::new()),
                };
                for (id, value) in std::mem::take(&mut ctx.pending_non_image_upserts) {
                    base_non_images.entry(id).or_insert(value);
                }
                for id in ctx.pending_deletes.drain(..) {
                    if !sent_deletes.contains(&id) {
                        sent_deletes.push(id);
                    }
                }
                let sent_upserts = export_resync_upserts(
                    weak_canvas,
                    state,
                    base_non_images,
                    image_ids.as_slice(),
                    &mut ctx.pending_initial_image_ids,
                );
                if !perform_snapshot_resync(
                    agent,
                    url,
                    weak_canvas,
                    weak_window,
                    running,
                    state,
                    ctx,
                    &sent_upserts,
                    sent_deletes.as_slice(),
                )
                .await?
                {
                    return Ok(WsLoopOutcome::Stopped);
                }
                reconnect_at = Some(Instant::now());
                continue;
            }

            if need_reconnect {
                close_ws(&mut ws_handle, &mut ws_rx, &mut ws_ready);
                if let Some(canvas) = weak_canvas.upgrade() {
                    let (header, redraw) = canvas
                        .imp()
                        .online_session
                        .borrow_mut()
                        .as_mut()
                        .map_or((false, false), |s| s.live.detach_ws(true));
                    if header {
                        live::refresh_title(&canvas);
                    }
                    if redraw {
                        canvas.queue_draw();
                    }
                }
                reconnect_at = Some(Instant::now() + backoff);
                backoff = (backoff * 2).min(WS_RECONNECT_MAX);
                continue;
            }

            for (events, supersede) in foreign_batches {
                let (hydrated, skipped_blobs) =
                    hydrate_exchange_events(agent, url, events, &ctx.blobs).await;
                if skipped_blobs > 0 {
                    tracing::warn!(
                        skipped = skipped_blobs,
                        "Skipped remote bitmapimage(s) during WebSocket sync"
                    );
                }
                if !running.get() {
                    return Ok(WsLoopOutcome::Stopped);
                }
                ctx.pending_remote.push_events(hydrated);
                if let Some(supersede) = supersede {
                    supersede.apply_to(&mut ctx.pending_remote);
                }
            }

            if let Some(canvas) = weak_canvas.upgrade() {
                if !ctx.pending_remote.is_empty() && canvas.root().is_some() {
                    try_apply_pending_remote(&canvas, state, ctx, false)?;
                }
                if need_title_refresh {
                    live::refresh_title(&canvas);
                }
                if need_redraw {
                    canvas.queue_draw();
                }
            }
        }
        Ok(WsLoopOutcome::Stopped)
    }
    .await;

    close_ws(&mut ws_handle, &mut ws_rx, &mut ws_ready);
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_http_session(
    agent: &ureq::Agent,
    url: &str,
    weak_canvas: &glib::WeakRef<RnCanvas>,
    weak_window: &glib::WeakRef<RnAppWindow>,
    running: &Rc<Cell<bool>>,
    state: &Rc<RefCell<CollaborationState>>,
    ctx: &mut SyncContext,
) -> anyhow::Result<()> {
    let events_url = format!("{url}/events");
    while running.get() {
        // Wait for any active local pen gesture to finish before capturing changes
        // so partial preview-style strokes are not broadcast mid-gesture.
        while running.get() {
            let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
                return Ok(());
            };
            if !is_pointer_actively_drawing(&canvas) {
                break;
            }
            drop(canvas);
            glib::timeout_future(Duration::from_millis(16)).await;
        }
        if !running.get() {
            break;
        }
        let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
            break;
        };

        let (local_non_images, local_images, sent_deletes, handed_off_seq_since) =
            if let Some(in_flight) = ctx.in_flight.take() {
                // Preserve any uncommitted batch handed off from WS fallback, including its
                // original (seq, since) so the HTTP retry stays idempotent without skipping a seq.
                let handed_off = Some((in_flight.seq, in_flight.since));
                let mut non_images = (*in_flight.non_image_upserts).clone();
                let mut only_images = BTreeMap::new();
                if !in_flight.image_ids.is_empty() {
                    match state
                        .borrow()
                        .export_strokes_by_ids(&canvas.engine_ref(), in_flight.image_ids.as_slice())
                    {
                        Ok(exported) => {
                            for (id, value) in exported {
                                if blobs::is_bitmapimage_stroke(&value) {
                                    only_images.insert(id, value);
                                } else {
                                    non_images.insert(id, value);
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "Failed to re-export in-flight image(s) for HTTP fallback"
                            );
                        }
                    }
                }
                (non_images, only_images, in_flight.deletes, handed_off)
            } else {
                let changes = state.borrow_mut().changes(&canvas.engine_ref())?;
                let changes = ctx.filter_rejected_changes(changes);
                if flush_pending_collab_undo(&canvas) {
                    emit_undo_redo_flags(&canvas);
                }
                canvas.engine_mut().purge_trashed_strokes();
                let (non_images, images, deletes) =
                    split_changes_with_image_limit(&canvas, state, ctx, changes)?;
                (non_images, images, Arc::new(deletes), None)
            };
        drop(canvas);

        let batch = match prepare_outgoing_batch(
            agent,
            url,
            weak_canvas,
            weak_window,
            running,
            ctx,
            local_non_images,
            local_images,
            sent_deletes,
        )
        .await?
        {
            PrepareBatchOutcome::Ready(batch) => batch,
            PrepareBatchOutcome::Stopped => break,
            PrepareBatchOutcome::TransientError { message } => {
                if let Some((f_seq, _)) = handed_off_seq_since
                    && ctx.seq == f_seq
                {
                    ctx.seq = ctx.seq.saturating_sub(1);
                }
                tracing::warn!(
                    error = %message,
                    "Transient blob upload error during HTTP sync; retrying"
                );
                glib::timeout_future(Duration::from_millis(500)).await;
                continue;
            }
        };
        if batch.wire_upserts.is_empty() && batch.deletes.is_empty() && ctx.has_queued_outgoing() {
            if let Some((f_seq, _)) = handed_off_seq_since
                && ctx.seq == f_seq
            {
                ctx.seq = ctx.seq.saturating_sub(1);
            }
            continue;
        }

        let has_local_changes = !batch.wire_upserts.is_empty() || !batch.deletes.is_empty();
        if has_local_changes {
            ctx.pending_remote.supersede_parts(
                batch
                    .non_image_upserts
                    .keys()
                    .map(String::as_str)
                    .chain(batch.image_ids.iter().map(String::as_str)),
                batch.deletes.as_slice(),
            );
            let now = Instant::now();
            ctx.last_activity = now;
            ctx.last_local_change = Some(now);
            ctx.has_unacked_local_changes = true;
        } else {
            ctx.has_unacked_local_changes = false;
        }

        if let Some(canvas) = get_attached_canvas(weak_canvas, running).await {
            try_apply_pending_remote(&canvas, state, ctx, has_local_changes)?;
        } else {
            break;
        }

        let wait = if has_local_changes {
            0.0
        } else if !ctx.pending_remote.is_empty() || ctx.last_activity.elapsed() < IDLE_THRESHOLD {
            ACTIVE_POLL_WAIT_SECS
        } else {
            IDLE_POLL_WAIT_SECS
        };

        let (commit_seq, commit_since) = if let Some((f_seq, f_since)) = handed_off_seq_since {
            (f_seq, f_since)
        } else {
            ctx.seq += 1;
            (ctx.seq, ctx.revision)
        };
        let (body, raw_len) = encode_json_body(ExchangeRequest {
            client: ctx.client.clone(),
            seq: commit_seq,
            since: commit_since,
            wait,
            upserts: batch.wire_upserts.clone(),
            deletes: batch.deletes.clone(),
        })
        .await?;
        if !running.get() {
            break;
        }
        if !blobs::preflight_check_commit_size(raw_len, blobs::MAX_STATE_BYTES) {
            if commit_seq == ctx.seq {
                ctx.seq = ctx.seq.saturating_sub(1);
            }
            ctx.has_unacked_local_changes = false;
            ctx.reject_413_batch(
                batch.non_image_upserts.as_ref(),
                batch.image_ids.as_slice(),
                batch.deletes.as_slice(),
            );
            dispatch_warning_toast(weak_canvas, weak_window, TOAST_COMMIT_TOO_LARGE);
            continue;
        }

        let req_started = Instant::now();
        let reply: Exchange =
            match request_with_retry(agent, &events_url, Some(body), running).await {
                Ok(reply) => {
                    ctx.consecutive_resyncs = 0;
                    ctx.has_unacked_local_changes = false;
                    reply
                }
                Err(err) if err.status == Some(413) && running.get() => {
                    if commit_seq == ctx.seq {
                        ctx.seq = ctx.seq.saturating_sub(1);
                    }
                    ctx.has_unacked_local_changes = false;
                    ctx.reject_413_batch(
                        batch.non_image_upserts.as_ref(),
                        batch.image_ids.as_slice(),
                        batch.deletes.as_slice(),
                    );
                    dispatch_warning_toast(weak_canvas, weak_window, TOAST_SERVER_413);
                    glib::timeout_future(Duration::from_millis(100)).await;
                    continue;
                }
                Err(err)
                    if err.status == Some(409)
                        && running.get()
                        && ctx.consecutive_resyncs < MAX_CONSECUTIVE_RESYNCS =>
                {
                    ctx.consecutive_resyncs += 1;
                    let mut base_non_images = (*batch.non_image_upserts).clone();
                    for (id, value) in std::mem::take(&mut ctx.pending_non_image_upserts) {
                        base_non_images.entry(id).or_insert(value);
                    }
                    let mut sent_deletes = (*batch.deletes).clone();
                    for id in ctx.pending_deletes.drain(..) {
                        if !sent_deletes.contains(&id) {
                            sent_deletes.push(id);
                        }
                    }
                    let resync_upserts = export_resync_upserts(
                        weak_canvas,
                        state,
                        base_non_images,
                        batch.image_ids.as_slice(),
                        &mut ctx.pending_initial_image_ids,
                    );
                    if !perform_snapshot_resync(
                        agent,
                        url,
                        weak_canvas,
                        weak_window,
                        running,
                        state,
                        ctx,
                        &resync_upserts,
                        sent_deletes.as_slice(),
                    )
                    .await?
                    {
                        return Ok(());
                    }
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

        let has_foreign = reply
            .events
            .iter()
            .any(|event| event.client.as_deref() != Some(ctx.client.as_str()));
        if has_foreign {
            let (hydrated, skipped_blobs) =
                hydrate_exchange_events(agent, url, reply.events, &ctx.blobs).await;
            if skipped_blobs > 0 {
                tracing::warn!(
                    skipped = skipped_blobs,
                    "Skipped remote bitmapimage(s) during HTTP sync"
                );
            }
            if !running.get() {
                break;
            }
            ctx.last_activity = Instant::now();
            ctx.pending_remote.push_events(hydrated);
        }

        // Never mutate the store in the middle of a local pen gesture.
        while running.get() {
            let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
                return Ok(());
            };
            if !is_pointer_actively_drawing(&canvas) {
                break;
            }
            drop(canvas);
            glib::timeout_future(Duration::from_millis(16)).await;
        }
        if !running.get() {
            break;
        }
        let Some(canvas) = wait_for_root_attached(weak_canvas, running).await else {
            break;
        };

        try_apply_pending_remote(&canvas, state, ctx, has_local_changes)?;
        ctx.revision = reply.revision;
        drop(canvas);

        // Guard against tight-spinning if an older server ignores `wait` and returns
        // empty responses immediately.
        if !has_local_changes
            && !has_foreign
            && req_started.elapsed() < Duration::from_millis(50)
        {
            glib::timeout_future(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}

fn format_room_history_label(entry: &crate::localsettings::LocalRoomEntry) -> String {
    let (host, token) = url::Url::parse(&entry.url)
        .ok()
        .map(|parsed| {
            let host = match (parsed.host_str(), parsed.port()) {
                (Some(h), Some(p)) => format!("{h}:{p}"),
                (Some(h), None) => h.to_owned(),
                _ => entry.url.clone(),
            };
            let token = entry
                .url
                .rsplit_once("/rooms/")
                .map(|(_, tok)| tok)
                .unwrap_or("");
            (host, token)
        })
        .unwrap_or_else(|| {
            let token = entry
                .url
                .rsplit_once("/rooms/")
                .map(|(_, tok)| tok)
                .unwrap_or("");
            (entry.url.clone(), token)
        });
    let raw = if let Some(name) = entry
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("{name} — {host}")
    } else {
        let last8: String = token
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{host}/…/{last8}")
    };
    // GTK menu labels use underscores to mark keyboard mnemonics.
    raw.replace('_', "__")
}

async fn connect_dialog(window: &RnAppWindow) {
    let Some(canvas) = window.active_tab_canvas() else {
        return;
    };
    let server_history = crate::localsettings::load_online_server_history();
    let room_history = crate::localsettings::load_online_room_history();
    let default_nickname = crate::localsettings::load_online_nickname().unwrap_or_default();
    let default_color =
        crate::localsettings::load_online_cursor_color().and_then(|c| ws_proto::sanitize_color(&c));
    let selected_color = Rc::new(RefCell::new(default_color.clone()));

    let entry = gtk4::Entry::builder()
        .text(server_history.first().map_or("", String::as_str))
        .placeholder_text("Адрес сервера или ссылка на комнату")
        .activates_default(true)
        .hexpand(true)
        .build();
    let default_room_name = canvas
        .output_file()
        .and_then(|file| file.basename())
        .and_then(|path| sanitize_room_name(&path.to_string_lossy()))
        .unwrap_or_default();
    let room_name_entry = gtk4::Entry::builder()
        .text(&default_room_name)
        .placeholder_text("Название комнаты / файла (необязательно)")
        .max_length(MAX_ROOM_NAME_LEN as i32)
        .activates_default(true)
        .hexpand(true)
        .build();
    let server_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    server_row.append(&entry);
    if !room_history.is_empty() || !server_history.is_empty() {
        let menu = gio::Menu::new();
        let actions = gio::SimpleActionGroup::new();

        if !room_history.is_empty() {
            let rooms_section = gio::Menu::new();
            for room in &room_history {
                let label = format_room_history_label(room);
                let item = gio::MenuItem::new(Some(&label), None);
                item.set_action_and_target_value(
                    Some("history.select-room"),
                    Some(&room.url.to_variant()),
                );
                rooms_section.append_item(&item);
            }
            menu.append_section(Some("Недавние комнаты"), &rooms_section);

            let room_lookup = Rc::new(room_history);
            let select_room = gio::SimpleAction::new("select-room", Some(glib::VariantTy::STRING));
            select_room.connect_activate(glib::clone!(
                #[weak]
                entry,
                #[weak]
                room_name_entry,
                #[strong]
                room_lookup,
                move |_, target| {
                    if let Some(room_url) = target.and_then(glib::Variant::str) {
                        entry.set_text(room_url);
                        if let Some(name) = room_lookup
                            .iter()
                            .find(|r| r.url == room_url)
                            .and_then(|r| r.name.as_deref())
                            .filter(|n| !n.trim().is_empty())
                        {
                            room_name_entry.set_text(name);
                        }
                        entry.grab_focus();
                    }
                }
            ));
            actions.add_action(&select_room);
        }

        if !server_history.is_empty() {
            let servers_section = gio::Menu::new();
            for server_url in &server_history {
                // GTK menu labels use underscores to mark keyboard mnemonics.
                let label = server_url.replace('_', "__");
                let item = gio::MenuItem::new(Some(&label), None);
                item.set_action_and_target_value(
                    Some("history.select-server"),
                    Some(&server_url.to_variant()),
                );
                servers_section.append_item(&item);
            }
            menu.append_section(Some("Недавние серверы"), &servers_section);

            let select_server =
                gio::SimpleAction::new("select-server", Some(glib::VariantTy::STRING));
            select_server.connect_activate(glib::clone!(
                #[weak]
                entry,
                move |_, target| {
                    if let Some(server_url) = target.and_then(glib::Variant::str) {
                        entry.set_text(server_url);
                        entry.grab_focus();
                    }
                }
            ));
            actions.add_action(&select_server);
        }

        let history_button = gtk4::MenuButton::builder()
            .label("История")
            .always_show_arrow(true)
            .menu_model(&menu)
            .build();
        history_button.insert_action_group("history", Some(&actions));
        server_row.append(&history_button);
    }
    let nickname_entry = gtk4::Entry::builder()
        .text(&default_nickname)
        .placeholder_text("Никнейм (необязательно)")
        .max_length(ws_proto::MAX_NICKNAME_LEN as i32)
        .activates_default(true)
        .hexpand(true)
        .build();

    let color_label = gtk4::Label::builder()
        .label(match &default_color {
            Some(hex) => format!("Цвет: {hex}"),
            None => "Цвет: авто".to_owned(),
        })
        .halign(gtk4::Align::Start)
        .build();
    let color_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .build();
    let color_dialog = gtk4::ColorDialog::builder()
        .title("Цвет курсора")
        .with_alpha(false)
        .build();
    let initial_rgba = default_color
        .as_deref()
        .and_then(|h| gtk4::gdk::RGBA::parse(h).ok())
        .unwrap_or_else(|| gtk4::gdk::RGBA::parse(CURSOR_COLOR_PRESETS[0]).unwrap());
    let color_btn = gtk4::ColorDialogButton::builder()
        .dialog(&color_dialog)
        .rgba(&initial_rgba)
        .tooltip_text("Свой цвет курсора")
        .build();

    for &preset in CURSOR_COLOR_PRESETS {
        let rgba = gtk4::gdk::RGBA::parse(preset).unwrap();
        let dot = gtk4::DrawingArea::builder()
            .content_width(18)
            .content_height(18)
            .build();
        dot.set_draw_func(move |_, cx, w, h| {
            let r = (w.min(h) as f64) * 0.5 - 1.0;
            cx.arc(w as f64 * 0.5, h as f64 * 0.5, r, 0.0, std::f64::consts::TAU);
            cx.set_source_rgba(rgba.red() as f64, rgba.green() as f64, rgba.blue() as f64, 1.0);
            let _ = cx.fill_preserve();
            cx.set_source_rgba(1.0, 1.0, 1.0, 0.65);
            cx.set_line_width(1.0);
            let _ = cx.stroke();
        });
        let swatch = gtk4::Button::builder()
            .child(&dot)
            .css_classes(["flat", "circular"])
            .tooltip_text(preset)
            .build();
        swatch.connect_clicked(glib::clone!(
            #[strong]
            selected_color,
            #[weak]
            color_btn,
            #[weak]
            color_label,
            move |_| {
                if let Ok(parsed) = gtk4::gdk::RGBA::parse(preset) {
                    color_btn.set_rgba(&parsed);
                }
                selected_color.replace(Some(preset.to_owned()));
                color_label.set_label(&format!("Цвет: {preset}"));
            }
        ));
        color_row.append(&swatch);
    }

    let auto_btn = gtk4::Button::builder()
        .label("Авто")
        .css_classes(["flat"])
        .tooltip_text("Назначать цвет автоматически")
        .build();
    auto_btn.connect_clicked(glib::clone!(
        #[strong]
        selected_color,
        #[weak]
        color_label,
        move |_| {
            selected_color.replace(None);
            color_label.set_label("Цвет: авто");
        }
    ));
    color_btn.connect_rgba_notify(glib::clone!(
        #[strong]
        selected_color,
        #[weak]
        color_label,
        move |btn| {
            let hex = rgba_to_hex(&btn.rgba());
            selected_color.replace(Some(hex.clone()));
            color_label.set_label(&format!("Цвет: {hex}"));
        }
    ));
    color_row.append(&color_btn);
    color_row.append(&auto_btn);

    let form = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .build();
    form.append(&server_row);
    form.append(&room_name_entry);
    form.append(&nickname_entry);
    form.append(&color_label);
    form.append(&color_row);
    let dialog = adw::AlertDialog::builder()
        .heading("Совместное рисование")
        .body("Создать: поделиться копией текущей заметки в новой вкладке. Войти: открыть комнату в новой вкладке.\n\nСсылка даёт право читать и изменять рисунок. Через Интернет используйте HTTPS. Отмена/повтор во время сеанса отключены.")
        .extra_child(&form)
        .build();
    dialog.add_responses(&[
        ("cancel", "Отмена"),
        ("create", "Создать"),
        ("join", "Войти"),
    ]);
    dialog.set_default_response(Some("create"));
    dialog.set_close_response("cancel");
    entry.connect_changed(glib::clone!(
        #[weak]
        dialog,
        move |entry| {
            let default = if validate_url(&entry.text(), true).is_ok() {
                "join"
            } else {
                "create"
            };
            dialog.set_default_response(Some(default));
        }
    ));
    let response = dialog.choose_future(Some(window)).await;
    if response == "cancel" {
        return;
    }
    let create = response == "create";
    let input = entry.text().to_string();
    let room_name = sanitize_room_name(&room_name_entry.text());
    let nickname = ws_proto::sanitize_nickname(&nickname_entry.text());
    let cursor_color = selected_color
        .borrow()
        .as_deref()
        .and_then(ws_proto::sanitize_color);
    crate::localsettings::save_online_nickname(nickname.as_deref());
    crate::localsettings::save_online_cursor_color(cursor_color.as_deref());
    window.overlays().progressbar_start_pulsing();
    let result = start(
        window,
        &canvas,
        &input,
        create,
        room_name,
        nickname,
        cursor_color,
    )
    .await;
    match result {
        Ok(()) => window.overlays().progressbar_finish(),
        Err(error) => {
            window.overlays().progressbar_abort();
            window
                .overlays()
                .dispatch_toast_error(&format!("Подключение не удалось: {error}"));
        }
    }
}

async fn start(
    window: &RnAppWindow,
    source_canvas: &RnCanvas,
    input: &str,
    create: bool,
    room_name: Option<String>,
    nickname: Option<String>,
    cursor_color: Option<String>,
) -> anyhow::Result<()> {
    let url = validate_url(input, !create)?;
    if create && source_canvas.root().is_none() {
        bail!("Исходная вкладка уже закрыта");
    }
    let agent = build_http_agent();
    let blob_store = blobs::BlobStore::default();
    let mut state = CollaborationState::default();
    let (canvas, url, room_name, revision, pending_initial_image_ids) = if create {
        // Work from an isolated copy: the source note remains untouched and
        // edits made while the HTTP request is pending cannot be lost.
        let wrapper = window.new_canvas_wrapper();
        let flags = wrapper
            .canvas()
            .engine_mut()
            .load_snapshot(source_canvas.engine_ref().take_snapshot());
        let canvas = wrapper.canvas();
        let all_strokes = state.seed(&canvas.engine_ref())?;
        // Seed non-image strokes first so creating a room from a note full of large
        // images never triggers HTTP 413 on POST /rooms; keep only image UUIDs queued
        // and upload them in small chunks of MAX_IMAGES_PER_BATCH via export_strokes_by_ids.
        let mut initial_non_images = BTreeMap::new();
        let mut initial_image_ids = VecDeque::new();
        for (id, value) in all_strokes {
            if blobs::is_bitmapimage_stroke(&value) {
                initial_image_ids.push_back(id);
            } else {
                initial_non_images.insert(id, value);
            }
        }
        let initial_non_images = blocking::unblock(move || {
            compact::compact_upserts(&mut initial_non_images);
            initial_non_images
        })
        .await;
        let document = canvas.engine_ref().document.clone();
        let (body, raw_len) = encode_json_body(CreateRoomRequest {
            protocol: 1,
            document,
            strokes: initial_non_images,
            name: room_name.clone(),
        })
        .await?;
        if !blobs::preflight_check_commit_size(raw_len, blobs::MAX_STATE_BYTES) {
            bail!("Начальное состояние заметки слишком большое для комнаты (> 24 MiB)");
        }
        let result: CreateRoomResponse =
            request(agent.clone(), format!("{url}/rooms"), Some(body)).await?;
        if window.application().is_none() {
            return Ok(());
        }
        let token = result.room;
        let final_room_name = result
            .name
            .as_deref()
            .and_then(sanitize_room_name)
            .or(room_name);
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("Некорректный код комнаты");
        }
        let room_url = format!("{url}/rooms/{token}");
        if let Some(owner_key) = result.chat_owner_key.as_deref() {
            crate::localsettings::save_online_room_owner_key(&room_url, owner_key);
        }
        window.append_wrapper_new_tab(&wrapper);
        let scale = canvas.scale_factor() as f64;
        let mut combined_flags = flags;
        if (scale - canvas.engine_ref().camera.scale_factor()).abs() > f64::EPSILON {
            combined_flags |= canvas.engine_mut().set_scale_factor(scale);
        }
        window.handle_widget_flags(combined_flags, &canvas);
        (
            canvas,
            room_url,
            final_room_name,
            0,
            initial_image_ids,
        )
    } else {
        let snapshot: Snapshot = request(agent.clone(), url.clone(), None).await?;
        if snapshot.protocol != 1 {
            bail!("Несовместимая версия протокола");
        }
        let (hydrated_strokes, skipped_blobs) = blobs::hydrate_incoming_upserts(
            agent.clone(),
            url.clone(),
            snapshot.strokes,
            blob_store.clone(),
        )
        .await;
        let (hydrated_strokes, skipped_compact) =
            compact::expand_upserts_async(hydrated_strokes).await;
        if skipped_blobs + skipped_compact > 0 {
            tracing::warn!(
                skipped_blobs,
                skipped_compact,
                "Skipped remote stroke(s) while joining online room"
            );
        }
        if window.application().is_none() {
            return Ok(());
        }
        let wrapper = window.new_canvas_wrapper();
        let canvas = wrapper.canvas();
        canvas.engine_mut().document = snapshot.document;
        // Defer rendering until append_wrapper_new_tab -> set_active(true) so strokes
        // are rendered once at the real window scale factor instead of multiple times.
        let mut flags =
            state.join_with_render(&mut canvas.engine_mut(), hydrated_strokes, false)?;
        flags.resize = true;
        flags.redraw = true;
        window.append_wrapper_new_tab(&wrapper);
        let scale = canvas.scale_factor() as f64;
        if (scale - canvas.engine_ref().camera.scale_factor()).abs() > f64::EPSILON {
            flags |= canvas.engine_mut().set_scale_factor(scale);
        }
        window.handle_widget_flags(flags, &canvas);
        let final_room_name = snapshot.name.as_deref().and_then(sanitize_room_name);
        (
            canvas,
            url,
            final_room_name,
            snapshot.revision,
            VecDeque::new(),
        )
    };

    // Keep the server base (including any reverse-proxy prefix) without the room token.
    if let Some((server_url, _)) = url.rsplit_once("/rooms/") {
        crate::localsettings::remember_online_server(server_url.trim_end_matches('/'));
    }
    crate::localsettings::remember_online_room(&url, room_name.as_deref());

    let running = Rc::new(Cell::new(true));
    let mut initial_history = CollabHistory::new();
    initial_history.sync_checkpoint(&canvas.engine_ref(), &mut state);
    let collab_history = Rc::new(RefCell::new(initial_history));
    let state = Rc::new(RefCell::new(state));
    let client = uuid::Uuid::new_v4().to_string();
    let (durable_wake_tx, durable_wake_rx) = smol::channel::bounded(1);
    let (live_wake_tx, live_wake_rx) = smol::channel::bounded(1);
    let collab_flags = canvas.engine_mut().begin_collaboration();
    window.handle_widget_flags(collab_flags, &canvas);
    let mut live_state = live::Live::default();
    live_state.init_ws(client.clone(), durable_wake_tx, live_wake_tx);
    canvas.imp().online_session.replace(Some(OnlineSession {
        running: running.clone(),
        url: url.clone(),
        room_name,
        live: live_state,
        state: state.clone(),
        collab_history,
        ws_handle: None,
        ws_ready: false,
        http_fallback: false,
        nickname: nickname.clone(),
        cursor_color: cursor_color.clone(),
    }));
    canvas.set_empty(false);
    canvas.set_unsaved_changes(false);
    window.clipboard().set_text(&url);
    window.refresh_ui();

    let info = adw::AlertDialog::builder()
        .heading("Комната подключена")
        .body("Ссылка скопирована в буфер обмена. Передайте её другим участникам. Состояние комнаты автосохраняется на сервере; при желании можно также сохранить копию в .rnote.")
        .extra_child(&gtk4::Entry::builder().text(&url).editable(false).build())
        .build();
    info.add_response("ok", "Готово");
    info.set_default_response(Some("ok"));
    info.present(Some(window));

    let weak_canvas = canvas.downgrade();
    let weak_window = window.downgrade();
    glib::spawn_future_local(async move {
        let mut ctx = SyncContext {
            revision,
            seq: 0,
            client,
            nickname,
            cursor_color,
            last_activity: Instant::now(),
            last_local_change: None,
            consecutive_resyncs: 0,
            pending_remote: PendingRemoteChanges::default(),
            has_unacked_local_changes: false,
            in_flight: None,
            blobs: blob_store,
            rejected_ids: BTreeSet::new(),
            pending_initial_image_ids,
            pending_non_image_upserts: BTreeMap::new(),
            pending_deletes: VecDeque::new(),
        };

        let result: anyhow::Result<()> = async {
            match run_ws_session(
                &agent,
                &url,
                &weak_canvas,
                &weak_window,
                &running,
                &state,
                &mut ctx,
                durable_wake_rx,
                live_wake_rx,
            )
            .await?
            {
                WsLoopOutcome::Stopped => Ok(()),
                WsLoopOutcome::FallbackToHttp => {
                    if !running.get() {
                        return Ok(());
                    }
                    if let Some(canvas) = weak_canvas.upgrade() {
                        if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
                            session.http_fallback = true;
                            session.ws_handle = None;
                            session.ws_ready = false;
                        }
                        live::start_http_fallback(
                            &canvas,
                            &url,
                            ctx.client.clone(),
                            ctx.nickname.clone(),
                            ctx.cursor_color.clone(),
                            running.clone(),
                        );
                    }
                    glib::spawn_future_local(fetch_http_chat_snapshot(
                        agent.clone(),
                        url.clone(),
                        weak_canvas.clone(),
                        running.clone(),
                    ));
                    run_http_session(
                        &agent,
                        &url,
                        &weak_canvas,
                        &weak_window,
                        &running,
                        &state,
                        &mut ctx,
                    )
                    .await
                }
            }
        }
        .await;

        if running.get() {
            let canvas = weak_canvas.upgrade();
            let attached_window = canvas
                .as_ref()
                .and_then(|c| c.root().and_downcast::<RnAppWindow>());
            let current_window = attached_window.clone().or_else(|| weak_window.upgrade());
            let mut has_unsent_local_changes = false;

            if let Some(canvas) = canvas {
                has_unsent_local_changes = result.is_err()
                    && (ctx.has_unacked_local_changes
                        || ctx.has_queued_outgoing()
                        || canvas.engine_ref().active_brush().is_some()
                        || state
                            .borrow_mut()
                            .changes(&canvas.engine_ref())
                            .map(|c| !c.is_empty())
                            .unwrap_or(true));
                disconnect(&canvas);

                if attached_window.is_some()
                    && should_mark_unsaved_on_stop(
                        result.is_err(),
                        has_unsent_local_changes,
                        !canvas.empty(),
                    )
                {
                    // Never auto-close or auto-clear the tab on sync error: the server may not
                    // have persisted the latest room state (crash, `--state-dir none`, 404, disk
                    // error). Keep the live canvas open locally and warn before closing.
                    canvas.set_unsaved_changes(true);
                }
            }
            if let Some(window) = current_window {
                window.refresh_ui();
            }
            if let Some(window) = attached_window {
                if let Err(error) = result {
                    window.clipboard().set_text(&url);
                    let message = sync_error_toast_message(&error, has_unsent_local_changes);
                    window.overlays().dispatch_toast_error(&message);
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_ROOM_NAME_LEN, format_room_history_label, sanitize_room_name,
        should_fallback_on_ws_not_found, should_mark_unsaved_on_stop, sync_error_toast_message,
        validate_url,
    };

    #[test]
    fn room_history_labels_format_name_host_token_and_escape_underscores() {
        let named = crate::localsettings::LocalRoomEntry {
            url: "https://draw.example.org/rnote/rooms/abcdefghijklmnopqrstuvwxyz0123456789"
                .to_owned(),
            name: Some("Math_Notes".to_owned()),
        };
        assert_eq!(
            format_room_history_label(&named),
            "Math__Notes — draw.example.org"
        );

        let unnamed = crate::localsettings::LocalRoomEntry {
            url: "http://127.0.0.1:8787/rooms/abcdefghijklmnopqrstuvwxyz_1234567".to_owned(),
            name: None,
        };
        assert_eq!(
            format_room_history_label(&unnamed),
            "127.0.0.1:8787/…/__1234567"
        );
    }

    #[test]
    fn room_names_are_sanitized_consistently() {
        assert_eq!(sanitize_room_name(""), None);
        assert_eq!(sanitize_room_name("   ...  "), None);
        assert_eq!(sanitize_room_name("/\\.\0\n\t."), None);
        assert_eq!(
            sanitize_room_name("  ../Math/Lecture\\1\0\n\t  (Draft).RNOTE  "),
            Some("Math Lecture 1 (Draft)".to_owned())
        );
        assert_eq!(
            sanitize_room_name("Заметка.rnote"),
            Some("Заметка".to_owned())
        );
        assert_eq!(
            sanitize_room_name("notes.v2.rnote."),
            Some("notes.v2".to_owned())
        );
        assert_eq!(
            sanitize_room_name(&"я".repeat(100)).unwrap().chars().count(),
            MAX_ROOM_NAME_LEN
        );
        assert_eq!(sanitize_room_name("Конспект"), Some("Конспект".to_owned()));
    }

    #[test]
    fn server_urls_are_normalized() {
        assert_eq!(
            validate_url(" http://127.0.0.1:8787/ ", false).unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_url("127.0.0.1:8787", false).unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_url("https://example.org/rnote/", false).unwrap(),
            "https://example.org/rnote"
        );
        assert!(validate_url("https://example.org", false).is_ok());
    }

    #[test]
    fn unsafe_or_ambiguous_urls_are_rejected() {
        for input in [
            "",
            "file:///etc/passwd",
            "ftp://example.org",
            "https://user:password@example.org",
            "https://example.org?secret=token",
            "https://example.org#token",
            "https://example.org/rooms/abcdefghijklmnopqrstuvwxyz0123456789",
        ] {
            assert!(validate_url(input, false).is_err(), "{input}");
        }
    }

    #[test]
    fn joining_requires_a_room_link() {
        assert!(validate_url("https://example.org", true).is_err());
        assert!(validate_url("https://example.org/rooms/short", true).is_err());
        assert!(
            validate_url(
                "https://example.org/rooms/abcdefghijklmnopqrstuvwxyz0123456789",
                true
            )
            .is_ok()
        );
        assert_eq!(
            validate_url(
                "https://example.org/rnote/rooms/abcdefghijklmnopqrstuvwxyz0123456789/",
                true
            )
            .unwrap(),
            "https://example.org/rnote/rooms/abcdefghijklmnopqrstuvwxyz0123456789"
        );
    }

    #[test]
    fn unsaved_flag_on_sync_stop_protects_live_canvas() {
        // Sync error with synced strokes (no unsent edits) must still mark unsaved so closing
        // the tab warns the user instead of discarding the live RAM copy.
        assert!(should_mark_unsaved_on_stop(true, false, true));
        // Sync error with unsent local edits must always mark unsaved.
        assert!(should_mark_unsaved_on_stop(true, true, false));
        assert!(should_mark_unsaved_on_stop(true, true, true));
        // Empty canvas with no unsent edits on error does not need an unsaved warning.
        assert!(!should_mark_unsaved_on_stop(true, false, false));
        // Clean / non-error stop never marks unsaved.
        assert!(!should_mark_unsaved_on_stop(false, false, true));
        assert!(!should_mark_unsaved_on_stop(false, true, true));
    }

    #[test]
    fn sync_error_toast_is_honest_and_distinguishes_unsent_edits() {
        let err = "HTTP 404";
        let unsent_msg = sync_error_toast_message(&err, true);
        let synced_msg = sync_error_toast_message(&err, false);

        assert_ne!(unsent_msg, synced_msg);
        for msg in [&unsent_msg, &synced_msg] {
            assert!(msg.contains(err), "{msg}");
            assert!(msg.contains("Вкладка оставлена открытой"), "{msg}");
            assert!(msg.contains("скопирована"), "{msg}");
            assert!(
                !msg.contains("автосохранено на сервере"),
                "must not claim server persisted state: {msg}"
            );
        }
        assert!(unsent_msg.contains("неотправленные"), "{unsent_msg}");
        assert!(!synced_msg.contains("неотправленные"), "{synced_msg}");
    }

    #[test]
    fn initial_ws_404_falls_back_to_http_but_post_welcome_404_is_fatal() {
        assert!(should_fallback_on_ws_not_found(false));
        assert!(!should_fallback_on_ws_not_found(true));
    }

    #[test]
    fn non_fatal_413_rewinds_seq_and_tracks_rejected_ids_until_deleted() {
        use super::{
            InFlightCommit, PendingRemoteChanges, StrokeChanges, SyncContext, blobs, ws_proto,
        };
        use serde_json::json;
        use std::collections::{BTreeMap, BTreeSet, VecDeque};
        use std::sync::Arc;
        use std::time::Instant;

        let encoded = Arc::new(
            ws_proto::encode_commit(5, 3, Arc::new(BTreeMap::new()), Arc::new(Vec::new())).unwrap(),
        );
        let mut ctx = SyncContext {
            revision: 3,
            seq: 5,
            client: "client-a".to_owned(),
            nickname: None,
            cursor_color: None,
            last_activity: Instant::now(),
            last_local_change: None,
            consecutive_resyncs: 0,
            pending_remote: PendingRemoteChanges::default(),
            has_unacked_local_changes: true,
            in_flight: Some(InFlightCommit {
                seq: 5,
                since: 3,
                non_image_upserts: Arc::new(BTreeMap::from([(
                    "pen-1".to_owned(),
                    json!({"stroke": {}}),
                )])),
                image_ids: Arc::new(vec!["img-1".to_owned()]),
                deletes: Arc::new(vec!["del-1".to_owned()]),
                encoded,
            }),
            blobs: blobs::BlobStore::default(),
            rejected_ids: BTreeSet::new(),
            pending_initial_image_ids: VecDeque::from(["img-1".to_owned(), "img-2".to_owned()]),
            pending_non_image_upserts: BTreeMap::new(),
            pending_deletes: VecDeque::new(),
        };

        // Missing or mismatched seq must NOT rewind ctx.seq or clear in_flight.
        assert!(!ctx.handle_non_fatal_413(None));
        assert!(!ctx.handle_non_fatal_413(Some(4)));
        assert_eq!(ctx.seq, 5);
        assert!(ctx.in_flight.is_some());
        assert!(ctx.has_unacked_local_changes);

        // Matching seq rewinds ctx.seq, isolates image rejection, and preserves pen strokes & deletes.
        assert!(ctx.handle_non_fatal_413(Some(5)));
        assert_eq!(ctx.seq, 4);
        assert!(!ctx.has_unacked_local_changes);
        assert!(ctx.in_flight.is_none());
        assert!(ctx.rejected_ids.contains("img-1"));
        assert!(!ctx.rejected_ids.contains("pen-1"));
        assert!(ctx.pending_non_image_upserts.contains_key("pen-1"));
        assert_eq!(ctx.pending_deletes, VecDeque::from(["del-1".to_owned()]));
        assert_eq!(
            ctx.pending_initial_image_ids,
            VecDeque::from(["img-2".to_owned()])
        );

        // Subsequent edit to rejected ID is suppressed while another stroke still syncs.
        let filtered = ctx.filter_rejected_changes(StrokeChanges {
            upserts: BTreeMap::from([
                ("img-1".to_owned(), json!({"stroke": {}})),
                ("pen-1".to_owned(), json!({"stroke": {}})),
            ]),
            deletes: vec![],
        });
        assert!(!filtered.upserts.contains_key("img-1"));
        assert!(filtered.upserts.contains_key("pen-1"));

        // Deleting the rejected stroke removes it from rejected_ids.
        let after_delete = ctx.filter_rejected_changes(StrokeChanges {
            upserts: BTreeMap::new(),
            deletes: vec!["img-1".to_owned()],
        });
        assert_eq!(after_delete.deletes, vec!["img-1".to_owned()]);
        assert!(!ctx.rejected_ids.contains("img-1"));
    }

    #[test]
    fn supersede_only_applies_when_revision_within_in_flight_since_plus_one() {
        use super::{InFlightCommit, supersede_for_in_flight, ws_proto};
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let encoded = Arc::new(
            ws_proto::encode_commit(2, 5, Arc::new(BTreeMap::new()), Arc::new(Vec::new())).unwrap(),
        );
        let in_flight = InFlightCommit {
            seq: 2,
            since: 5,
            non_image_upserts: Arc::new(BTreeMap::new()),
            image_ids: Arc::new(vec!["img-1".to_owned()]),
            deletes: Arc::new(Vec::new()),
            encoded,
        };

        assert!(supersede_for_in_flight(None, 6).is_none());
        assert!(supersede_for_in_flight(Some(&in_flight), 5).is_some());
        assert!(supersede_for_in_flight(Some(&in_flight), 6).is_some());
        assert!(supersede_for_in_flight(Some(&in_flight), 7).is_none());
    }
}
