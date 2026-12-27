# `crates/rnote-ui/src/canvas/mod.rs`

## Описание
Виджет холста `RnCanvas`: хранит `engine`, состояние онлайн-сеанса (`online_session`, `online_pointer_down`), выполняет `snapshot` (включая вызов `collaboration::live::draw`), батчинг задач движка (`MAX_ENGINE_TASK_BATCH = 64`), тик анимации live-оверлеев (`live::tick`) и публикацию `WidgetFlags` (`emit_handle_widget_flags`).

## Что уже реализовано
- Батчинг `EngineTask` на UI-потоке (`MAX_ENGINE_TASK_BATCH = 64`).
- Интеграция live-оверлеев поверх `draw_to_gtk_snapshot` и покадровый тик `live::tick`.
- Методы `is_online()` и `emit_handle_widget_flags()`.

## Выявленные недостатки и проблемы
- Критичных проблем в самом `canvas/mod.rs` не выявлено.
- При большом количестве видимых штрихов на кадр отрисовка упирается в архитектуру рендера без тайлового кэша (см. `engine/rendering.rs.md`).

## История изменений
- *2026-12-26:* Зафиксировано исходное состояние файла в `dev` (`ffe21d80`).
- *2026-12-26 (Фикс лагов локального рисования):* В `emit_handle_widget_flags` добавлен вызов `live::on_store_modified(self)` при `widget_flags.store_modified`, чтобы WS-цикл проверял `state.changes()` событийно вместо `O(N)`-сканов каждые 50 мс.
- *2026-12-27 (Кольцо размера инструмента и название комнаты):* Добавлены `cursor_surface_pos`, `EventControllerMotion` и отрисовка контрастного двойного кольца (`draw_cursor_ring`) с реальным диаметром `width * zoom` для кисти, маркера (с полупрозрачной заливкой), ластика (пунктир) и фигур (+ компактная подпись размера при радиусе `>= 8 px`). В `doc_title_display` добавлен fallback на `collaboration::room_name(self)` перед `OUTPUT_FILE_NEW_TITLE`.
- *2026-12-27 (Убран текст размера под кольцом):* Из `draw_cursor_ring` удалены `show_label`, `label_text` и рендер плашки с размером инструмента; clip-прямоугольник snapshot приведён к симметричным отступам `pad` со всех сторон.

## Что осталось исправить
- [ ] Отслеживать нагрузку UI-потока при интеграции `live::tick` и `EngineTask` в нагруженных комнатах (5–10 участников).
