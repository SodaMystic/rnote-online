//! Online rooms for the native GTK canvas. All HTTP work runs off the UI thread.
pub(crate) mod live;
use crate::{RnAppWindow, RnCanvas};
use adw::prelude::*;
use anyhow::{Context, bail};
use flate2::{Compression, write::GzEncoder};
use gtk4::{gio, glib, subclass::prelude::*};
use rnote_compose::penevent::PenProgress;
use rnote_engine::engine::collaboration::{CollaborationState, StrokeChanges};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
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

#[derive(Debug)]
pub(crate) struct OnlineSession {
    running: Rc<Cell<bool>>,
    url: String,
    live: live::Live,
    state: Rc<RefCell<CollaborationState>>,
}

#[derive(Serialize)]
struct CreateRoomRequest {
    protocol: u32,
    document: rnote_engine::Document,
    strokes: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct CreateRoomResponse {
    room: String,
}

#[derive(Deserialize)]
struct Snapshot {
    protocol: u32,
    document: rnote_engine::Document,
    strokes: BTreeMap<String, Value>,
    revision: u64,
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

#[derive(Deserialize)]
struct ExchangeEvent {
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

    /// Local mutations sent after older buffered remote events supersede them.
    fn supersede_local(&mut self, local: &StrokeChanges) {
        if self.is_empty() {
            return;
        }
        for id in local.upserts.keys() {
            self.upserts.remove(id);
            self.deletes.remove(id);
        }
        for id in &local.deletes {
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
) -> anyhow::Result<Arc<EncodedBody>> {
    blocking::unblock(move || {
        let raw = serde_json::to_vec(&payload)?;
        if raw.len() >= GZIP_MIN_BYTES {
            let mut encoder =
                GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
            encoder.write_all(&raw)?;
            let compressed = encoder.finish()?;
            Ok(Arc::new(EncodedBody {
                bytes: compressed,
                gzip: true,
            }))
        } else {
            Ok(Arc::new(EncodedBody {
                bytes: raw,
                gzip: false,
            }))
        }
    })
    .await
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

pub(crate) fn disconnect(canvas: &RnCanvas) {
    let session = canvas.imp().online_session.borrow_mut().take();
    if let Some(session) = session {
        session.running.set(false);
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
    if let Some(session) = session {
        session.running.set(false);
        let _ = canvas.engine_mut().end_collaboration();
    }
}

fn is_pointer_actively_drawing(canvas: &RnCanvas) -> bool {
    if canvas.engine_ref().active_brush().is_some() {return true;}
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

async fn connect_dialog(window: &RnAppWindow) {
    let Some(canvas) = window.active_tab_canvas() else {
        return;
    };
    let entry = gtk4::Entry::builder()
        .text("http://127.0.0.1:8787")
        .placeholder_text("Адрес сервера или ссылка на комнату")
        .activates_default(true)
        .hexpand(true)
        .build();
    let dialog = adw::AlertDialog::builder()
        .heading("Совместное рисование")
        .body("Создать: поделиться копией текущей заметки в новой вкладке. Войти: открыть комнату в новой вкладке.\n\nСсылка даёт право читать и изменять рисунок. Через Интернет используйте HTTPS. Отмена/повтор во время сеанса отключены.")
        .extra_child(&entry)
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
            let default = if entry.text().contains("/rooms/") {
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
    window.overlays().progressbar_start_pulsing();
    let result = start(window, &canvas, &input, create).await;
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
) -> anyhow::Result<()> {
    let url = validate_url(input, !create)?;
    if create && source_canvas.root().is_none() {
        bail!("Исходная вкладка уже закрыта");
    }
    let agent = build_http_agent();
    let mut state = CollaborationState::default();
    let (canvas, url, revision) = if create {
        // Work from an isolated copy: the source note remains untouched and
        // edits made while the HTTP request is pending cannot be lost.
        let wrapper = window.new_canvas_wrapper();
        let flags = wrapper
            .canvas()
            .engine_mut()
            .load_snapshot(source_canvas.engine_ref().take_snapshot());
        let canvas = wrapper.canvas();
        let strokes = state.seed(&canvas.engine_ref())?;
        let document = canvas.engine_ref().document.clone();
        let body = encode_json_body(CreateRoomRequest {
            protocol: 1,
            document,
            strokes,
        })
        .await?;
        let result: CreateRoomResponse =
            request(agent.clone(), format!("{url}/rooms"), Some(body)).await?;
        if window.application().is_none() {
            return Ok(());
        }
        let token = result.room;
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("Некорректный код комнаты");
        }
        window.append_wrapper_new_tab(&wrapper);
        let scale = canvas.scale_factor() as f64;
        let mut combined_flags = flags;
        if (scale - canvas.engine_ref().camera.scale_factor()).abs() > f64::EPSILON {
            combined_flags |= canvas.engine_mut().set_scale_factor(scale);
        }
        window.handle_widget_flags(combined_flags, &canvas);
        (canvas, format!("{url}/rooms/{token}"), 0)
    } else {
        let snapshot: Snapshot = request(agent.clone(), url.clone(), None).await?;
        if snapshot.protocol != 1 {
            bail!("Несовместимая версия протокола");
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
            state.join_with_render(&mut canvas.engine_mut(), snapshot.strokes, false)?;
        flags.resize = true;
        flags.redraw = true;
        window.append_wrapper_new_tab(&wrapper);
        let scale = canvas.scale_factor() as f64;
        if (scale - canvas.engine_ref().camera.scale_factor()).abs() > f64::EPSILON {
            flags |= canvas.engine_mut().set_scale_factor(scale);
        }
        window.handle_widget_flags(flags, &canvas);
        (canvas, url, snapshot.revision)
    };

    let running = Rc::new(Cell::new(true));
    let state = Rc::new(RefCell::new(state));
    let client = uuid::Uuid::new_v4().to_string();
    let collab_flags = canvas.engine_mut().begin_collaboration();
    window.handle_widget_flags(collab_flags, &canvas);
    canvas.imp().online_session.replace(Some(OnlineSession {
        running: running.clone(),
        url: url.clone(),
        live: live::Live::default(),
        state: state.clone(),
    }));
    live::start(&canvas, &url, client.clone(), running.clone());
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
        let mut revision = revision;
        let mut seq = 0u64;
        let mut client = client;
        let mut last_activity = Instant::now();
        let mut last_local_change: Option<Instant> = None;
        let mut consecutive_resyncs = 0u32;
        let mut pending_remote = PendingRemoteChanges::default();
        let mut has_unacked_local_changes = false;
        let events_url = format!("{url}/events");
        let result: anyhow::Result<()> = async {
            while running.get() {
                // Wait for any active local pen gesture to finish before capturing changes
                // so partial preview-style strokes are not broadcast mid-gesture.
                while running.get() {
                    let Some(canvas) = wait_for_root_attached(&weak_canvas, &running).await else {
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
                let Some(canvas) = wait_for_root_attached(&weak_canvas, &running).await else {
                    break;
                };

                let changes = state.borrow_mut().changes(&canvas.engine_ref())?;
                canvas.engine_mut().purge_trashed_strokes();

                let has_local_changes = !changes.is_empty();
                if has_local_changes {
                    pending_remote.supersede_local(&changes);
                    let now = Instant::now();
                    last_activity = now;
                    last_local_change = Some(now);
                    has_unacked_local_changes = true;
                }

                // Flush previously deferred remote changes once Typewriter is no longer actively typing.
                if !pending_remote.is_empty()
                    && !is_typewriter_actively_editing(
                        &canvas,
                        last_local_change,
                        has_local_changes,
                    )
                {
                    let render_content = canvas.is_mapped();
                    let (flags, skipped) = state.borrow_mut().apply_resilient(
                        &mut canvas.engine_mut(),
                        pending_remote.take(),
                        render_content,
                    )?;
                    if skipped > 0 {
                        tracing::warn!(
                            skipped,
                            "Skipped invalid remote stroke(s) during online sync"
                        );
                    }
                    canvas.emit_handle_widget_flags(flags);
                }
                drop(canvas);

                let sent_upserts = Arc::new(changes.upserts);
                let sent_deletes = Arc::new(changes.deletes);

                let wait = if has_local_changes {
                    0.0
                } else if !pending_remote.is_empty() || last_activity.elapsed() < IDLE_THRESHOLD {
                    ACTIVE_POLL_WAIT_SECS
                } else {
                    IDLE_POLL_WAIT_SECS
                };

                seq += 1;
                let body = encode_json_body(ExchangeRequest {
                    client: client.clone(),
                    seq,
                    since: revision,
                    wait,
                    upserts: sent_upserts.clone(),
                    deletes: sent_deletes.clone(),
                })
                .await?;
                if !running.get() {
                    break;
                }

                let req_started = Instant::now();
                let reply: Exchange =
                    match request_with_retry(&agent, &events_url, Some(body), &running).await {
                        Ok(reply) => {
                            consecutive_resyncs = 0;
                            has_unacked_local_changes = false;
                            reply
                        }
                        Err(err)
                            if err.status == Some(409)
                                && running.get()
                                && consecutive_resyncs < MAX_CONSECUTIVE_RESYNCS =>
                        {
                            consecutive_resyncs += 1;
                            let snapshot: Snapshot =
                                request_with_retry(&agent, &url, None, &running).await?;
                            if snapshot.protocol != 1 {
                                bail!("Несовместимая версия протокола");
                            }
                            while running.get() {
                                let Some(canvas) =
                                    wait_for_root_attached(&weak_canvas, &running).await
                                else {
                                    return Ok(());
                                };
                                if !is_pointer_actively_drawing(&canvas)
                                    && !is_typewriter_actively_editing(
                                        &canvas,
                                        last_local_change,
                                        false,
                                    )
                                {
                                    break;
                                }
                                drop(canvas);
                                glib::timeout_future(Duration::from_millis(50)).await;
                            }
                            if !running.get() {
                                break;
                            }
                            let Some(canvas) = wait_for_root_attached(&weak_canvas, &running).await
                            else {
                                break;
                            };
                            let render_content = canvas.is_mapped();
                            let (mut flags, skipped) = {
                                let mut engine = canvas.engine_mut();
                                engine.document = snapshot.document;
                                let (mut flags, skipped) = state.borrow_mut().merge_resync(
                                    &mut engine,
                                    snapshot.strokes,
                                    sent_upserts.as_ref(),
                                    sent_deletes.as_slice(),
                                    render_content,
                                )?;
                                if render_content {
                                    flags |= engine.background_rendering_regenerate();
                                }
                                (flags, skipped)
                            };
                            if skipped > 0 {
                                tracing::warn!(
                                    skipped,
                                    "Skipped invalid stroke(s) during online room resync"
                                );
                            }
                            flags.resize = true;
                            canvas.emit_handle_widget_flags(flags);

                            has_unacked_local_changes = false;
                            pending_remote.clear();
                            revision = snapshot.revision;
                            client = uuid::Uuid::new_v4().to_string();
                            seq = 0;
                            last_activity = Instant::now();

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
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };

                // Never mutate the store in the middle of a local pen gesture.
                while running.get() {
                    let Some(canvas) = wait_for_root_attached(&weak_canvas, &running).await else {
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
                let Some(canvas) = wait_for_root_attached(&weak_canvas, &running).await else {
                    break;
                };

                let has_foreign = reply
                    .events
                    .iter()
                    .any(|event| event.client.as_deref() != Some(client.as_str()));
                if has_foreign {
                    last_activity = Instant::now();
                    pending_remote.push_events(reply.events);
                }

                if !pending_remote.is_empty()
                    && !is_typewriter_actively_editing(
                        &canvas,
                        last_local_change,
                        has_local_changes,
                    )
                {
                    let render_content = canvas.is_mapped();
                    let (flags, skipped) = state.borrow_mut().apply_resilient(
                        &mut canvas.engine_mut(),
                        pending_remote.take(),
                        render_content,
                    )?;
                    if skipped > 0 {
                        tracing::warn!(
                            skipped,
                            "Skipped invalid remote stroke(s) during online sync"
                        );
                    }
                    canvas.emit_handle_widget_flags(flags);
                }
                revision = reply.revision;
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
        .await;

        if running.get() {
            let canvas = weak_canvas.upgrade();
            let attached_window = canvas
                .as_ref()
                .and_then(|c| c.root().and_downcast::<RnAppWindow>());
            let current_window = attached_window.clone().or_else(|| weak_window.upgrade());
            let mut closed_or_cleared = false;
            let mut kept_for_unsent_changes = false;

            if let Some(canvas) = canvas {
                let has_unsent_local_changes = result.is_err()
                    && (has_unacked_local_changes
                        || canvas.engine_ref().active_brush().is_some()
                        || state
                            .borrow_mut()
                            .changes(&canvas.engine_ref())
                            .map(|c| !c.is_empty())
                            .unwrap_or(true));
                disconnect(&canvas);

                if attached_window.is_none() {
                    // Tab was detached/closed and did not re-attach to any window.
                } else if has_unsent_local_changes {
                    canvas.set_unsaved_changes(true);
                    kept_for_unsent_changes = true;
                } else if canvas.output_file().is_none() {
                    // Do not turn a dropped online room into an unsaved local copy
                    // when all local edits were already synced to the server.
                    canvas.set_unsaved_changes(false);
                    if let Some(window) = &attached_window {
                        if window.n_tabs_open() > 1 {
                            if let Some(page) = window.tabs_snapshot().into_iter().find(|p| {
                                p.child()
                                    .downcast_ref::<crate::RnCanvasWrapper>()
                                    .is_some_and(|w| w.canvas() == canvas)
                            }) {
                                window.close_tab_request(&page);
                                closed_or_cleared = true;
                            }
                        } else {
                            let clear_flags = canvas.engine_mut().clear();
                            window.handle_widget_flags(clear_flags, &canvas);
                            canvas.set_empty(true);
                            canvas.set_unsaved_changes(false);
                            closed_or_cleared = true;
                        }
                    }
                }
            }
            if let Some(window) = current_window {
                window.refresh_ui();
                if let Err(error) = result {
                    window.clipboard().set_text(&url);
                    let message = if kept_for_unsent_changes {
                        format!(
                            "Онлайн-сеанс остановлен: {error}. Вкладка оставлена открытой, чтобы сохранить неотправленные локальные правки."
                        )
                    } else if closed_or_cleared {
                        format!(
                            "Онлайн-сеанс остановлен: {error}. Состояние комнаты автосохранено на сервере; ссылка скопирована для повторного входа."
                        )
                    } else {
                        format!(
                            "Онлайн-сеанс остановлен: {error}. Локальный файл вкладки не затронут; состояние комнаты автосохранено на сервере."
                        )
                    };
                    window.overlays().dispatch_toast_error(&message);
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_url;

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
}
