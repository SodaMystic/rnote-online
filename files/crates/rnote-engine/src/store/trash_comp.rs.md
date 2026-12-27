# `crates/rnote-engine/src/store/trash_comp.rs`

## Описание
Компонент `StrokeStore` для удаления и разбиения штрихов, пересекающихся с ластиком (`trash_colliding_strokes`, `split_colliding_strokes`).

## История изменений
- *2026-12-27 (Круглый ластик вместо квадратного):*
  - Добавлены хелперы `circle_intersects_aabb(center, radius, aabb)`, `point_to_line_seg_dist_sq` и `circle_intersects_segment` (точное расстояние до `LineTo`, `kurbo::flatten(..., 0.5, ...)` для `QuadBezTo`/`CubBezTo`).
  - В `trash_colliding_strokes` и `split_colliding_strokes` грубый поиск по `key_tree` сохранён, а точные проверки пересечения переведены с квадратного `eraser_bounds.intersects(...)` на круг `(center, radius)` (для `brushstroke` — с учётом `radius + half_w`).
  - Удалён неиспользуемый импорт `BoundingVolume`, добавлены unit-тесты `eraser_trash_uses_circle_not_square_corners` и `eraser_split_uses_circle_not_square_corners`.
