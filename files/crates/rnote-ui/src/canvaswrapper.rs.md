# `crates/rnote-ui/src/canvaswrapper.rs`

## Описание
Обёртка виджета холста (`RnCanvasWrapper`): `ScrolledWindow`, контроллеры масштабирования и панорамирования (`canvas_drag_gesture`, `canvas_mouse_drag_middle_gesture`, `canvas_alt_drag_gesture`, `canvas_zoom_gesture`, контекстное меню, длительные тач-жесты).

## Что уже реализовано
- Панорамирование холста средней кнопкой мыши / верхней кнопкой стилуса (`canvas_mouse_drag_middle_gesture`) и `Alt + drag`.
- **[Фикс поведения стилуса]:** убрана проверка `pressure <= 0.0` (`EventSequenceState::Denied`) в `canvas_mouse_drag_middle_gesture.connect_drag_begin`, пришедшая из базы `rnote 0.15.0`. Теперь, как и в оригинальном `rnote 0.14.2`, верхняя кнопка стилуса (`stylus_secondary_button = disabled`) плавно перемещает холст и при наведении (hover), без обязательного касания экрана.

## Выявленные недостатки и проблемы (оставшиеся)
- Критичных проблем не выявлено.

## История изменений
- *2026-12-26:* Убрана блокировка панорамирования стилусом при `pressure <= 0.0` в `canvas_mouse_drag_middle_gesture.connect_drag_begin` (восстановлено поведение `rnote 0.14.2`).

## Что осталось исправить
- [ ] Критичных и высоких задач по этому файлу не осталось.
