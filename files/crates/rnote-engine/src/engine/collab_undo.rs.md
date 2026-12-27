# `crates/rnote-engine/src/engine/collab_undo.rs`

## Описание
Персональный локальный стек семантических дельт по durable UUID (`CollabHistory`) для «честного» совместного `Ctrl+Z` / `Ctrl+Y`.

## Что реализовано
- `MAX_UNDO_LEN = 100`, `MAX_UNDO_BITMAP_BYTES = 64 MiB` (учитываются только уникальные `Arc<Stroke>`, не входящие в текущий `checkpoint`).
- `UndoEntry` (атомарная группа `StrokeDelta`), `Coalesce` для последовательного ввода `Typewriter`, пропуск пустых диффов (`cancel_selection()`).
- Справедливые правила конфликтов через `StrokeDigest::eq_content` (без учёта `chrono_t`): не удаляет и не перезаписывает штрих, изменённый другим участником (`PartialSkipped` / `AllSkipped`), помечает удалённые извне создания `skipped_on_undo`.
- Интеграция через `PendingCollabRecord` в `StrokeStore`, `sync_checkpoint` после `apply_resilient` / `merge_resync`, `record_local_changes` до `purge_trashed_strokes()`.
- 13 unit-тестов.
