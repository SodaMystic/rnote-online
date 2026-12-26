# `crates/rnote-engine/src/strokes/textstroke.rs`

## Описание
Модель текстового штриха (`TextStroke`): хранение текста, `TextStyle`, Pango-layout, вычисление границ с кэшем `TextBoundsCacheKey` и отрисовка.

## Что уже реализовано
- Кэширование границ текста через `OnceLock` с ключом `TextBoundsCacheKey`.

## Выявленные недостатки и проблемы
- **[M2 — Medium]:** `TextBoundsCacheKey` (L433-442, L492-503, L575-590) хранит только длины (`text_len`, `font_family_len`, `ranged_attrs_len`) и не включает `font_style` и `alignment`. При прямой мутации `pub text`/`pub text_style` без `invalidate_bounds_cache()`:
  - изменение текста/шрифта той же длины или смена `font_style`/`alignment` вернёт устаревшие границы;
  - изменение с другим ключом навсегда «пробьёт» `OnceLock`, и `bounds()` будет пересчитывать Pango-layout на каждый вызов до `update_geometry()`.

## История изменений
- *2026-12-26:* Зафиксировано исходное состояние файла в `dev` (`ffe21d80`).

## Что осталось исправить
- [ ] **M2:** Заменить `TextBoundsCacheKey` на полноценный хэш содержимого (включая `text`, `font_family`, `font_style`, `alignment`, `ranged_attrs`) или использовать `RwLock`/`Mutex` для обновления кэша вместо одноразового `OnceLock`.
