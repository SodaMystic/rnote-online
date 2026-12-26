# `crates/rnote-engine/src/engine/collaboration.rs`

## Описание
Ядро синхронизации штрихов (`CollaborationState`, `SharedStroke`, `StrokeChanges`): маппинг между локальными `StrokeKey` и сетевыми UUID, детекция локальных изменений через CoW + `Arc::ptr_eq`, применение удалённых событий (`apply`, `apply_with_options`, `apply_resilient`), вход в комнату (`join_with_render`), слияние при `409`-ресинке (`merge_resync`) и отключение native undo-истории (`begin_collaboration` / `end_collaboration` / `purge_trashed_strokes`).

## Что уже реализовано
- CoW + `Arc::ptr_eq` кэш (`CachedStroke`) вместо глубокого сравнения структур.
- Отключение `history` на время коллаборации (`history_disabled = true`).
- `contains_durable_id` и `stroke_id` для бесшовного handoff с live-превью.
- **[C1 — ИСПРАВЛЕНО]** Валидация и санитизация входящих `SharedStroke`:
  - добавлены `validate_and_sanitize_shared_stroke` и `decode_and_validate_shared_stroke`, подключённые в `apply_internal` и `merge_resync` (`unsent_upserts` + `server_strokes`);
  - отклоняется `Stroke::BrushStroke` со стилем `Style::Rough(_)` (`ShapeStroke` с `Style::Rough` по-прежнему разрешён);
  - проверяется `bi.image.assert_valid()?` для `Stroke::BitmapImage`;
  - проверяются конечность и валидность `stroke.bounds()` для всех штрихов;
  - входящие `chrono_t > u32::MAX / 2` (`MAX_REMOTE_CHRONO_T`) санитизируются в `None` (с `tracing::warn!`), чтобы удалённый клиент не мог насытить `chrono_counter` и сломать локальный порядок отрисовки;
  - добавлены 3 интеграционных теста: `c1_brushstroke_rough_style_does_not_panic_and_is_rejected`, `c1_chrono_t_u32_max_does_not_overflow_or_break_ordering`, `c1_bitmap_image_overflow_dimensions_rejected_and_skipped`.

## Выявленные недостатки и проблемы (оставшиеся)
- **[H1 — High, не критично, но нужно фиксить]:** `join_with_render` по-прежнему вызывает `apply_with_options` → `apply_internal(..., skip_invalid = false)`. Битый/невалидный штрих (включая теперь отсеиваемые C1-штрихи!) пропускается в live-синке и `merge_resync`, но **блокирует вход новых участников** при `join_with_render`.
- **[H3 — High, не критично, но нужно фиксить]:**
  - `changes()` и `apply_internal()` выполняют полный `O(N)` проход по всем штрихам на GTK UI-потоке (аллокации `Vec`/`HashSet`, `2N` `Arc::clone/drop`, `HashMap::retain`, поиски в `BTreeMap` по UUID).
  - `EncodedJson::to_value()` парсит JSON-строку в `serde_json::Value` вместо `Box<serde_json::value::RawValue>` (двойной перегон JSON).
  - `join` и `merge_resync` синхронно на UI-потоке десериализуют, повторно сериализуют (`incoming_encoded`) и считают хитбоксы (`update_geometry()`) всех `N` штрихов.
  - `cache` постоянно удерживает полный JSON всех штрихов в RAM + 3 копии UUID на штрих.
- **[M4 — Medium]:** Изменение/удаление любого существующего штриха выставляет `existing_mutated = true` → вызывает `engine.current_pen_update_state()`, что при активном `Typewriter` сбрасывает `text_style` и дёргает `refresh_ui = true`.

## История изменений
- *2026-12-26 (C1):* Добавлены `validate_and_sanitize_shared_stroke` и `decode_and_validate_shared_stroke` (отклонение `BrushStroke` с `Style::Rough`, невалидных `BitmapImage` и невалидных границ; санитизация `chrono_t > u32::MAX / 2`) + 3 теста C1.
- *2026-12-27 (Фикс скачков RAM / утечек кэша):* Заменён `EncodedJson` на `StrokeDigest`: `BitmapImage` больше **не хранит** полный base64 JSON в `cache` и `baseline` (лёгкий `BitmapDigest`: размеры, формат, длина, 2 независимых хэша пикселей, `dp3`-геометрия, `layer`, `chrono_t`), сериализуется в `Value` только по требованию при отправке. Для не-картинок используется `Arc<String>` и `SharedStrokeNoChronoRef` (без двойного кодирования при санитизации `chrono_t`). Добавлен `export_strokes_by_ids` и 3 новых unit-теста (`bitmap_digest_tracks_edits_avoids_resends_and_preserves_echo_identity`, `merge_resync_preserves_unsent_bitmap_edits_and_remote_changes`, `bitmap_chrono_t_u32_max_is_sanitized_without_resend`).

## Что осталось исправить
- [ ] **H1:** Перевести `join_with_render` на `skip_invalid = true` с возвратом/логированием счётчика пропущенных штрихов.
- [ ] **H3:** Перейти на dirty-трекинг из `StrokeStore`, `Box<RawValue>`, фоновую обработку `join`/`resync` и более компактное кэширование.
- [ ] **M4:** Вызывать `current_pen_update_state()` только если затронут штрих, с которым взаимодействует текущий инструмент (например, выделенный или редактируемый в `Typewriter`).
