# `crates/rnote-ui/src/collaboration.rs`

## Описание
Клиентская интеграция онлайн-комнат в нативный GTK4 UI (`RnCanvas` / `RnAppWindow`): диалог создания/подключения, валидация URL, единый WebSocket-координатор (`run_ws_session`) для live + durable синхронизации с автоматическим fallback на HTTP long-poll (`/events` + `/live`), `409`/snapshot-ресинк (`perform_snapshot_resync`) и безопасная обработка ошибок/отключений.

## Что уже реализовано
- **[C2 — ИСПРАВЛЕНО]** Устранён риск потери данных при сбое сети/сервера: удалены авто-закрытие вкладки и авто-очистка холста; при ошибке выставляется `unsaved_changes = true` (`should_mark_unsaved_on_stop`), ссылка копируется в буфер и показывается честный toast (`sync_error_toast_message`); добавлены 2 unit-теста.
- **[Вариант 2 / H4 — РЕАЛИЗОВАНО]** Интеграция content-addressed Blob API (`collaboration/blobs.rs`), pre-flight проверка размера и нефатальная обработка `HTTP 413`:
  - при создании комнаты (`create`) отправляется только начальный снапшот без `bitmapimage`, а картинки уходят в `pending_initial_upserts` и загружаются в первом durable-коммите через `/blobs/{sha256}`;
  - исходящие `bitmapimage` сжимаются и дедуплицируются через `blobs::prepare_outgoing_upserts`; `InFlightCommit.upserts` хранит **исходные** (pre-blobified) штрихи для корректного `409`-ресинка и fallback;
  - входящие снапшоты, `ExchangeEvent` и WS durable-пакеты гидрируются через `blobs::hydrate_incoming_upserts` / `hydrate_exchange_events` вне UI-потока;
  - добавлена pre-flight проверка `MAX_STATE_BYTES = 24 MiB` (`ByteCounter` / `ws_commit_json_len` для WS и `raw_len` в `encode_json_body` для HTTP);
  - `HTTP 413` (и от `/blobs`, и от durable-коммита) больше **не убивает сеанс**: `handle_non_fatal_413` сбрасывает `in_flight` и `has_unacked_local_changes`, откатывает `seq.saturating_sub(1)`, добавляет ID в `rejected_ids` (подавляя повторную отправку до удаления штриха) и показывает пользователю предупреждающий toast (`TOAST_BLOB_TOO_LARGE` / `TOAST_COMMIT_TOO_LARGE` / `TOAST_SERVER_413`).
  - 16 мс батчинг live-кадров (курсоры, 5B дельты штрихов, маркер, лазер, активность);
  - мгновенная отправка durable-коммита по сигналу `durable_wake_rx` при завершении жеста пера + быстрая проверка (50 мс в фокусе / 200 мс в простое), 1 in-flight коммит с идемпотентным ретраем при реконнекте (`200ms..3s` backoff);
  - мгновенный приём `WsInbound::Control(Durable | Ack | Welcome)` с защитой активного жеста пера и активного `Typewriter`;
  - обработка `409` и `resync: true` через общий `perform_snapshot_resync` (`GET /rooms/{room}` + `merge_resync`) с переподключением WS;
  - прозрачный fallback на legacy HTTP `/events` + `live::start_http_fallback` при `WsInbound::FallbackToHttp` (старый сервер или прокси без WS).

## Выявленные недостатки и проблемы (оставшиеся)
- **[H1 — High, не критично, но нужно фиксить]:** Вход в комнату вызывает `state.join_with_render(...)` с `skip_invalid = false`.
- **[H3 — High, не критично, но нужно фиксить]:** Двойной перегон JSON (`String → Value → Vec<u8>` вместо `Box<RawValue>`), синхронная обработка `join`/`resync` на UI-потоке.
- ~~**[H4 — РЕШЕНО (2026-12-27)]:**~~ `BitmapImage` сжимается в PNG/JPEG (≤ 2048 px) и пересылается через content-addressed Blob API (`blobs.rs`) с pre-flight проверкой размера и нефатальной обработкой `HTTP 413`.
- **[H6 — ЧАСТИЧНО ЗАКРЫТО в Варианте B]:** Задержка long-poll 350–1500 мс полностью устранена в WS-режиме (осталась только в legacy HTTP fallback и проблема крупных батчей `VerticalSpaceTool`/`Ctrl+A` без чанкинга).
- **[M5 — Medium]:** URL без схемы молча подставляет `http://`; LAN-хосты `my-pc:8787` без точки отклоняются.
- **[M6 — Medium]:** `is_pointer_actively_drawing` полагается на `online_pointer_down` (частично смягчено проверкой `active_brush().is_some()`).
- **[M7 — Medium]:** При `create` `load_snapshot()` вызывается до `append_wrapper_new_tab`.
- **[M8 — Medium]:** Ручной `disconnect()` сразу ставит `running.set(false)` без доотправки последних локальных правок и сбрасывает `unsaved_changes = false`.
- **[Low]:**
  - Нет верхней границы длины токена `> 100` при `create`.
  - Удержание `online_session.borrow()` во время `clipboard().set_text()` и `dispatch_toast_text()`.
  - Диалог входа (`start`, ~L665) всё ещё упоминает «автосохраняется на сервере» даже при `--state-dir none`.

## История изменений
- *2026-12-26 (C2):* Убраны авто-закрытие вкладки и авто-очистка холста при ошибке синка; добавлены `should_mark_unsaved_on_stop`, `sync_error_toast_message` и 2 unit-теста.
- *2026-12-26 (Вариант B):* Внедрён единый WS-координатор (`run_ws_session`) с 16 мс live-батчингом, мгновенным durable wakeup, реконнектом с ретраем, общим `perform_snapshot_resync` и автоматическим fallback на HTTP `/events` + `/live`.
- *2026-12-26 (Фикс совместимости со старым сервером):* Добавлен флаг `ever_welcomed` (`should_fallback_on_ws_not_found`): если `HTTP 404` приходит на самый первый `GET /rooms/{room}/ws` (старый сервер без `/ws`), клиент автоматически откатывается на HTTP `/events` + `/live` вместо остановки сеанса; после успешного `Welcome` `404` по-прежнему считается истечением комнаты. Добавлен unit-тест `initial_ws_404_falls_back_to_http_but_post_welcome_404_is_fatal`.
- *2026-12-26 (Фикс лагов локального рисования):* Убраны холостые пробуждения GTK-потока каждые 16 мс по `has_focus()` (теперь 20 мс только при наличии live-данных + мгновенный `live_wake_rx`, 250 мс в простое) и холостые `O(N)` сканы `state.changes()`/`purge_trashed_strokes()` каждые 50 мс — теперь `changes()` вызывается событийно по `store_dirty` (из `emit_handle_widget_flags` и окончания штриха) с редкой 1с страховкой.
- *2026-12-27 (Вариант 2 / H4):* Подключён `blobs::BlobStore`, `rejected_ids: BTreeSet<String>`, `pending_initial_upserts: BTreeMap<String, Value>`, non-image seed при `create`, гидратация на `join`/`resync`/входящих событиях, pre-flight проверка `MAX_STATE_BYTES` (`ByteCounter`), нефатальная обработка `HTTP 413` (`seq.saturating_sub(1)`, предупреждающие toast без остановки сессии). Добавлен unit-тест `non_fatal_413_rewinds_seq_and_tracks_rejected_ids_until_deleted`.
- *2026-12-27 (Фикс `HTTP 404` при вставке картинки на старом сервере):* При `prep.blobs_unsupported` показывается однократный предупреждающий toast `TOAST_BLOBS_UNSUPPORTED`, а исходное изображение отправляется inline через существующую pre-flight проверку `24 MiB` вместо остановки сеанса.
- *2026-12-27 (Никнеймы и цвет курсора):* В `connect_dialog` добавлены поле никнейма (`max_length = 32`) и выбор цвета курсора (6 готовых кружков палитры + `gtk4::ColorDialogButton` для произвольного цвета + кнопка «Авто»). Очищенные значения сохраняются через `localsettings` и передаются в `SyncContext`, `ws_client::connect` (`hello.name`/`hello.color`) и `live::start_http_fallback` (`Poll.name`/`Poll.color`).
- *2026-12-27 (Фикс скачков RAM при большом числе картинок):* Убраны полные клоны `raw_upserts` и хранение всех base64-картинок в `InFlightCommit.upserts` и `pending_initial_upserts`. Введены лёгкий `InFlightCommit` (`non_image_upserts` + `image_ids`), очередь `pending_initial_image_ids: VecDeque<String>`, чанкинг `MAX_IMAGES_PER_BATCH = 4` (1 при `blobs_unsupported`), `SupersedeKeys` по ключам и ленивый реэкспорт `export_resync_upserts` через `state.export_strokes_by_ids` только при `409`-ресинке или HTTP-fallback.
- *2026-12-27 (Компактные `brushstroke` на сети — Вариант 2):* Подключён `compact.rs`: исходящие `create` и `prepare_outgoing_batch` сжимают `lineto`-сегменты в `lineto_d1000` (без потерь, в ~6.3× меньше), не мутируя `non_image_upserts` в `InFlightCommit`; входящие `join`, `resync` и `hydrate_exchange_events` разворачивают `lineto_d1000` вне UI-потока.
- *2026-12-27 (Название комнаты = имя файла):* В `connect_dialog` добавлено поле «Название комнаты / файла (необязательно)» (`max_length = 80`, предзаполняется именем файла вкладки без `.rnote`). Значение санитизируется, сохраняется в `OnlineSession.room_name`, передаётся в `POST /rooms`, возвращается в `Snapshot`, отображается в заголовке вкладки (`live::roster`) и подставляется в диалог сохранения через `canvas.doc_title_display()`.
- *2026-12-27 (Сохранение истории комнат при создании и входе):* В общем пути успешного `start()` вызывается `localsettings::remember_online_room(&url, room_name.as_deref())`. В `connect_dialog` меню «История» показывает две секции: «Недавние комнаты» (`history.select-room` через `format_room_history_label`, подставляет полный URL и сохранившееся имя, переключая default response на `"join"`) и «Недавние серверы» (`history.select-server`). Добавлен unit-тест форматирования меток.

## Что осталось исправить
- [ ] **H1:** Переключить `join_with_render` на resilient-режим (`skip_invalid = true`).
- [ ] **H3:** `Box<RawValue>`, фоновый `join`/`resync`.
- [x] **H4:** Реализовано (content-addressed Blob API + PNG/JPEG + pre-flight + нефатальный `413`).
- [ ] **H6 (остаток):** Чанкинг сверхбольших батчей (`Ctrl+A` + сдвиг) для исключения `413` и вымывания журнала.
- [ ] **M5 / M6 / M7 / M8 / Low:** Схема URL, порядок `load_snapshot`, flush при ручном `disconnect()`, верхний лимит токена, ранний drop borrow.
