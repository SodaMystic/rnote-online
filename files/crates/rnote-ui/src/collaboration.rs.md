# `crates/rnote-ui/src/collaboration.rs`

## Описание
Клиентская интеграция онлайн-комнат в нативный GTK4 UI (`RnCanvas` / `RnAppWindow`): диалог создания/подключения, валидация URL, единый WebSocket-координатор (`run_ws_session`) для live + durable синхронизации с автоматическим fallback на HTTP long-poll (`/events` + `/live`), `409`/snapshot-ресинк (`perform_snapshot_resync`) и безопасная обработка ошибок/отключений.

## Что уже реализовано
- **[C2 — ИСПРАВЛЕНО]** Устранён риск потери данных при сбое сети/сервера: удалены авто-закрытие вкладки и авто-очистка холста; при ошибке выставляется `unsaved_changes = true` (`should_mark_unsaved_on_stop`), ссылка копируется в буфер и показывается честный toast (`sync_error_toast_message`); добавлены 2 unit-теста.
- **[Вариант B — РЕАЛИЗОВАНО]** Единый WebSocket-транспорт (`run_ws_session` поверх `ws_client` + `ws_proto`):
  - 16 мс батчинг live-кадров (курсоры, 5B дельты штрихов, маркер, лазер, активность);
  - мгновенная отправка durable-коммита по сигналу `durable_wake_rx` при завершении жеста пера + быстрая проверка (50 мс в фокусе / 200 мс в простое), 1 in-flight коммит с идемпотентным ретраем при реконнекте (`200ms..3s` backoff);
  - мгновенный приём `WsInbound::Control(Durable | Ack | Welcome)` с защитой активного жеста пера и активного `Typewriter`;
  - обработка `409` и `resync: true` через общий `perform_snapshot_resync` (`GET /rooms/{room}` + `merge_resync`) с переподключением WS;
  - прозрачный fallback на legacy HTTP `/events` + `live::start_http_fallback` при `WsInbound::FallbackToHttp` (старый сервер или прокси без WS).

## Выявленные недостатки и проблемы (оставшиеся)
- **[H1 — High, не критично, но нужно фиксить]:** Вход в комнату вызывает `state.join_with_render(...)` с `skip_invalid = false`.
- **[H3 — High, не критично, но нужно фиксить]:** Двойной перегон JSON (`String → Value → Vec<u8>` вместо `Box<RawValue>`), `purge_trashed_strokes()` на каждом тике, синхронная обработка `join`/`resync` на UI-потоке.
- **[H4 — High, не критично, но нужно фиксить]:** `BitmapImage` пересылается как несжатый RGBA в base64 внутри JSON.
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

## Что осталось исправить
- [ ] **H1:** Переключить `join_with_render` на resilient-режим (`skip_invalid = true`).
- [ ] **H3 / H4:** `Box<RawValue>`, фоновый `join`/`resync`, сжатие `BitmapImage`.
- [ ] **H6 (остаток):** Чанкинг сверхбольших батчей (`Ctrl+A` + сдвиг) для исключения `413` и вымывания журнала.
- [ ] **M5 / M6 / M7 / M8 / Low:** Схема URL, порядок `load_snapshot`, flush при ручном `disconnect()`, верхний лимит токена, ранний drop borrow.
