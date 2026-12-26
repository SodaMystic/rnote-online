# `crates/rnote-ui/src/collaboration/live/tests.rs`

## Описание
Модульные тесты live-клиента в `rnote-ui`: handoff между live-превью и durable-штрихом, очистка оверлеев, независимое затухание лазера и реконструкция бинарных WS live-кадров.

## Что уже реализовано
- `preview_handoff_ignores_late_live_events`
- `cancel_reset_leave_and_stale_presence_clear_overlays`
- `laser_expiry_is_per_point_and_independent_of_http`
- **[Вариант B — ДОБАВЛЕНО]:** `ws_live_binary_frames_reconstruct_ink_highlighter_and_tool` (проверка реконструкции штриха из бинарных дельт, флага маркера и активного инструмента).

## Выявленные недостатки и проблемы (оставшиеся)
- Нет отдельного теста на децимацию `MAX_POINTS` при сверхдлинных штрихах.

## История изменений
- *2026-12-26:* Зафиксировано исходное состояние файла в `dev` (`ffe21d80`).
- *2026-12-26 (Вариант B):* Добавлен тест `ws_live_binary_frames_reconstruct_ink_highlighter_and_tool`.

## Что осталось исправить
- [ ] Добавить тест на децимацию `MAX_POINTS`.
