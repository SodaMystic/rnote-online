# `crates/rnote-engine/src/store/mod.rs`

## Описание
Хранилище штрихов (`StrokeStore`): `SlotMap` штрихов (`stroke_components`), вторичные карты (`trash_components`, `selection_components`, `chrono_components`, `render_components`), пространственный индекс `KeyTree`, история `undo`/`redo` (`history`, `history_disabled`) и счётчик порядка отрисовки `chrono_counter`.

## Что уже реализовано
- Флаг `history_disabled` отключает клонирование всего `SlotMap` в историю во время онлайн-сеанса.
- Метод `clear()` сбрасывает все компоненты, `key_tree`, `rendered_keys` и `chrono_counter`.
- **[C1 — ИСПРАВЛЕНО]** В `StrokeStore::insert_stroke` (L346) `self.chrono_counter += 1` заменён на `self.chrono_counter = self.chrono_counter.saturating_add(1)`, что полностью исключает панику переполнения `u32` в `devel`-сборке и wrap-around в `release`.

## Выявленные недостатки и проблемы (оставшиеся)
- **[M3 — связано]:** Нет поля `trashed_count: usize` для `O(1)` проверки наличия удалённых в корзину штрихов в `bounds_for_active_strokes()`.
- **[H3 — связано]:** Нет встроенного dirty-трекера изменённых/удалённых `StrokeKey`, из-за чего `CollaborationState` вынужден делать `O(N)` скан хранилища.

## История изменений
- *2026-12-26 (C1):* Заменён `self.chrono_counter += 1` на `saturating_add(1)` в `insert_stroke`.

## Что осталось исправить
- [ ] **M3:** Добавить счётчик `trashed_count: usize`, обновляемый при `set_trashed` / `remove_stroke` / `clear`.
- [ ] **H3:** Добавить dirty-трекинг мутаций для инкрементального синка в коллаборации.
