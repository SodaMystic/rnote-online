# `crates/rnote-engine/src/store/chrono_comp.rs`

## Описание
Хронологический компонент и слои (`StrokeLayer`, `ChronoComponent`), сортировка ключей штрихов по слою и `t` (`sort_keys_chrono`, параллельная сортировка через `rayon` при `>= 1024` ключах) и обновление `chrono_counter`.

## Что уже реализовано
- Сериализация/десериализация слоёв с алиасами (`user_layer`/`UserLayer`, `document`/`Document` и т.д.).
- **[C1 — ИСПРАВЛЕНО]** В `StrokeStore::update_chrono_to_last` (L104) `self.chrono_counter += 1` заменён на `self.chrono_counter = self.chrono_counter.saturating_add(1)`, исключая панику переполнения `u32` при `chrono_counter == u32::MAX`.

## Выявленные недостатки и проблемы (оставшиеся)
- При насыщении `chrono_counter == u32::MAX` (защищено также санитизацией удалённых `chrono_t > u32::MAX / 2` в `engine/collaboration.rs`) дальнейшие новые штрихи будут получать одинаковый `t` (разрешается тайбрейкером `StrokeKey`). На практике для локальных сессий недостижимо, но при очень долгих сессиях стоит помнить.

## История изменений
- *2026-12-26 (C1):* Заменён `self.chrono_counter += 1` на `saturating_add(1)` в `update_chrono_to_last`.
- *2026-12-27 (Порядок слоёв маркера):* `StrokeLayer::Highlighter` перенесён **под** `StrokeLayer::UserLayer` (`Document -> Image -> Highlighter -> UserLayer`), чтобы маркер всегда рендерился поверх фона/картинок, но под рукописным текстом и фигурами.

## Что осталось исправить
- [ ] Критичных и высоких задач по этому файлу не осталось.
