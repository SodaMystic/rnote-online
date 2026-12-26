# `crates/rnote-engine/src/engine/rendering.rs`

## Описание
Сборка GTK Snapshot (`draw_to_gtk_snapshot`) и генерация фонового/штрихового рендера для текущего viewport.

## Что уже реализовано
- Пространственный запрос через R-tree (`keys_sorted_chrono_intersecting_bounds`), отрисовка видимых текстур.

## Выявленные недостатки и проблемы
- **Нет тайлового кэша (composited tile cache):** на каждый кадр (L216-248) выполняется R-tree запрос, полная сортировка видимых ключей (`sort_keys_chrono`) и подача `N_visible` `gsk::TransformNode(TextureNode)`. При отдалении камеры на 5–10 тыс. штрихов создаются тысячи отдельных Cairo-поверхностей и GPU-текстур.
- **`Highlighter` включает `push_blend(Multiply)`** через offscreen framebuffer на весь холст на каждый кадр, если в viewport попал хотя бы один штрих маркера.

## История изменений
- *2026-12-26:* Зафиксировано исходное состояние файла в `dev` (`ffe21d80`).

## Что осталось исправить
- [ ] (Архитектурный этап) Внедрить композитный тайловый кэш (composited tile cache) для плавного zoom-out на 10 000+ штрихов.
