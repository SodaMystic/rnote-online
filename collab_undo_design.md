# Проект «честного» совместного Undo / Redo (`Ctrl+Z` / `Ctrl+Y`)

> Статус: **реализовано** (Вариант A, 2026-12-27; 13 unit-тестов в `collab_undo.rs`, интеграция в `collaboration.rs` / `canvas/mod.rs` / `appwindow/`).

## 1. Почему штатный Undo ломается онлайн
`StrokeStore` хранит полные снимки `SlotMap` (`HistoryEntry`). В онлайн-режиме `begin_collaboration()` ставит `history_disabled = true`, а `Engine::undo()` / `redo()` заблокированы, чтобы `CollaborationState::changes()` не затёр чужие штрихи как локальные `deletes`/`upserts`. Кроме того, `purge_trashed_strokes()` физически удаляет штрихи после синхронизации — их снимок нужно фиксировать *до* purge.

## 2. Рекомендуемый подход — Вариант A (+ задел под CAS из Варианта B)
Персональный локальный стек семантических дельт по **durable UUID** штриха (как в Figma / Excalidraw / Miro):
- `Ctrl+Z` отменяет **только собственные** действия участника, не трогая чужие.
- `Ctrl+Y` повторяет только собственные отменённые действия.
- Новая локальная правка очищает **только свой** `redo_stack`; входящие события его не сбрасывают.
- Применение Undo/Redo идёт как обычная локальная мутация с тем же UUID → отправляется штатным циклом `changes()` → WS/HTTP commit.

## 3. Модель операций
- `UndoEntry { ops: Vec<StrokeDelta>, coalesce_key: Option<CoalesceKey>, created_at: Instant }`
- `StrokeDelta { id: String, before: Option<StrokeSnap>, after: Option<StrokeSnap> }`
- `StrokeSnap { payload: StrokePayload, layer: StrokeLayer, chrono_t: Option<u32>, digest: StrokeDigest }`
- **Create** → Undo: delete, Redo: upsert.
- **Delete** → Undo: restore snapshot, Redo: delete.
- **Eraser Split** → **одна** атомарная группа (оригинал + новые куски).
- **Move / Resize / Rotate / Recolor / Text** → Undo: `before`, Redo: `after`.
- **Multi-select / `VerticalSpaceTool`** → одна группа.
- **`Typewriter`** → склейка по `coalesce_key` (слово целиком).
- **`Selector::cancel_selection()`** → пустая дельта игнорируется.
- **Картинки (`BitmapImage`)** → `Arc<Stroke>` с лимитом `64 MiB`; `BlobStore` не перезагружает уже загруженный `sha256`. Позже старые снимки можно понижать до `BlobRef`.

## 4. Правила конфликтов (сравнение `StrokeDigest` без `chrono_t`)
- **A создал `X`, B изменил `X`, A жмёт `Ctrl+Z`:** не удалять `X`, пропустить с toast-уведомлением.
- **A изменил `X` (`v0→v1`), B изменил `X` (`v1→v2`), A жмёт `Ctrl+Z`:** не перезаписывать `v2`, пропустить с toast.
- **Групповая операция с частичным конфликтом:** откатить только неконфликтующие штрихи, остальные пропустить с одним уведомлением (`PartialSkipped`).
- **A создал `X`, B уже удалил `X`:** no-op на Undo, пометить `skipped_on_undo`, чтобы `Redo` не воскресил чужое удаление.
- **`409` resync / `rejected_ids` / `413`:** стек хранит UUID (не `StrokeKey`), поэтому переживает `merge_resync`.

## 5. План файлов при реализации
1. `crates/rnote-engine/src/engine/collaboration.rs`: `StrokeDigest::eq_content`, `apply_local_upsert_with_id` / `apply_local_delete_with_id`.
2. `crates/rnote-engine/src/engine/collab_undo.rs` (новый): `CollabHistory`, лимиты (`MAX_UNDO_LEN = 100`, `MAX_UNDO_BITMAP_BYTES = 64 MiB`), конфликты, unit-тесты.
3. `crates/rnote-engine/src/store/mod.rs`, `engine/mod.rs`: лёгкий флаг `pending_collab_record` при `history_disabled`.
4. `crates/rnote-ui/src/collaboration.rs`: фиксация чекпоинта до `purge_trashed_strokes()` и до `apply_resilient()`, интеграция toast.
5. `crates/rnote-ui/src/appwindow/mod.rs`, `appwindow/actions.rs`: маршрутизация `Ctrl+Z` / `Ctrl+Y` в `collaboration::undo` / `redo`.

*(Вариант B — опциональный CAS `stroke_rev: dict[str, int]` на сервере для закрытия редкой гонки в окне 1 RTT — можно добавить вторым шагом без ломки совместимости.)*
