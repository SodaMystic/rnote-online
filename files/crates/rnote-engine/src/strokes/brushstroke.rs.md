# `crates/rnote-engine/src/strokes/brushstroke.rs`

## Описание
Реализация штриха кисти (`BrushStroke`): хранение пути (`PenPath`), стиля (`Style::Smooth`, `Style::Textured`, `Style::Rough`), кэшированных границ пути (`path_bounds`), кэша seed для текстурной кисти (`textured_seed_cache`), чанкованной генерации изображений (`gen_images`, `gen_image_for_last_segments`) и хитбоксов.

## Что уже реализовано
- Кэшируются `path_bounds` и `textured_seed_cache`, реализовано чанкование длинных штрихов для предотвращения огромных текстур.
- **[C1 — ИСПРАВЛЕНО]** Убраны паники `unimplemented!()` для `Style::Rough`:
  - в `Drawable::draw()` ветка `Style::Rough(_)` заменена на безопасный no-op перед `cx.restore()` (аналогично `gen_images()` и `gen_image_for_last_segments()`);
  - в `Shapeable::bounds()` ветка `Style::Rough(options)` возвращает безопасные fallback-границы `path_bounds.loosened(options.stroke_width * 0.5)`.

## Выявленные недостатки и проблемы (оставшиеся)
- **[M7 — Medium]:** Ветка чанкования для одиночного очень длинного сегмента при большом зуме (L155-162, L243-250) не ограничивает максимальный размер Cairo-поверхности, в отличие от `SINGLE_IMAGE_MAX_DIM_PX = 2048` и `VectorImage` (`4096`).
- При рисовании длинного штриха дописывание сегментов (`append_rendering_last_segments`) синхронно плодит новую `MemoryTexture` на каждый пакет сегментов.

## История изменений
- *2026-12-26 (C1):* Убраны `unimplemented!()` для `Style::Rough` в `draw()` и `bounds()`.

## Что осталось исправить
- [ ] **M7:** Ограничить максимальный размер Cairo-поверхности для одиночного длинного сегмента при большом зуме.
- [ ] (Оптимизация рендера) Снизить количество отдельных `MemoryTexture` при дописывании длинных штрихов.
