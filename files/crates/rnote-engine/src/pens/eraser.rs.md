# `crates/rnote-engine/src/pens/eraser.rs`

## Описание
Инструмент ластика (`Eraser`): обработка ввода и отрисовка индикатора ластика на холсте (`Eraser::draw_on_doc`).

## История изменений
- *2026-12-27 (Круглый индикатор ластика):* В `Eraser::draw_on_doc` отрисовка `fill_rect`/`outline_rect` заменена на `kurbo::Circle` (для `EraserState::Proximity` и `EraserState::Down`), чтобы визуальная область ластика соответствовала круглой геометрии удаления в `trash_comp.rs`. Удалены неиспользуемые импорты `BoundingVolume` и `AabbExt`.
