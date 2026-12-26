# `online/test_server.py`

## Описание
Интеграционные и модульные тесты HTTP-сервера комнат (`RoomsTest`): конкурентные правки, ретраи, `409 Conflict`, лимиты участников и журнала, кэш снапшотов, автосохранение на диск, строгий JSON и защита от gzip zip-bomb.

## Что уже реализовано
- Базовые 17 тестов протокола v1, кэширования и autosave.
- **[C3 — ДОБАВЛЕНО]:**
  - `test_non_finite_json_constants_rejected_on_all_endpoints` (`NaN`, `Infinity`, `-Infinity`, `1e309`, `-1e309`, `wait = 10**400` на `/rooms`, `/events`, `/live`, plain и gzip).
  - `test_dump_compact_rejects_non_finite_floats`.
  - `test_load_rooms_from_dir_skips_non_finite_files`.
- **[C4 — ДОБАВЛЕНО]:**
  - `test_auto_decompress_disabled_and_real_zip_bombs_rejected` (реальные 48 MiB zip-bomb без уменьшения `REQUEST_MAX_BYTES`, chunked transfer, `/live` 2 MiB bomb, spy-проверка сырых `\x1f\x8b` байтов).
  - `test_content_encoding_and_gzip_edge_cases` (дубликаты/мульти-заголовки `Content-Encoding`, `deflate`, битый/усечённый/склеенный gzip, точные границы `LIVE_MAX_BODY` и `LIVE_MAX_BODY + 1`).
  - `test_decompress_gzip_limited_unit_boundaries`.

## Выявленные недостатки и проблемы
- Нет нагрузочных/памятевых тестов для H5 (проверка RAM журнала событий и rate-limit на `POST /rooms` — добавить при реализации H5).

## История изменений
- *2026-12-26 (C3):* Добавлены 3 теста строгого JSON (`NaN`/`Infinity`/`1e309`/`updated_at`).
- *2026-12-26 (C4):* Добавлены 3 теста реальных zip-bomb, `auto_decompress=False` и границ `Content-Encoding`/`decompress_gzip_limited`.

## Что осталось исправить
- [ ] Добавить тесты на rate-limit `POST /rooms` и сериализованный журнал событий при реализации H5.
- [ ] Добавить тесты логирования ошибок диска при реализации M1.
