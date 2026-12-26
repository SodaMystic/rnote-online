# `online/test_live.py`

## Описание
Интеграционные тесты live-канала (`LiveRoomTest`): обмен событиями между двумя участниками, идемпотентные ретраи, отклонение устаревшего трафика после `leave`, истечение пиров, изоляция комнат, сброс отстающего читателя, лимит `LIVE_MAX_BODY`, перезапуск сервера, строгий JSON и защита от zip-bomb.

## Что уже реализовано
- 11 базовых тестов live-канала.
- **[C3 — ДОБАВЛЕНО]:** `test_non_finite_json_rejected_without_mutating_live_state` (проверка `live.number` и plain/gzip запросов с `NaN`/`Infinity` на `/live`).
- **[C4 — ДОБАВЛЕНО]:** `test_live_high_ratio_gzip_bomb_rejected_with_bounded_decompression` (2 MiB zip-bomb на `/live` с spy-проверкой `decompress_gzip_limited` и `LIVE_MAX_BODY`).
- Всего 13 тестов в `test_live.py`, все проходят.

## Выявленные недостатки и проблемы
- Критичных проблем не выявлено.

## История изменений
- *2026-12-26 (C3):* Добавлен тест на не-конечные JSON-константы в `/live`.
- *2026-12-26 (C4):* Добавлен тест на high-ratio zip-bomb в `/live`.

## Что осталось исправить
- [ ] Дополнять тестами при переносе live-канала на WebSocket (H6).
