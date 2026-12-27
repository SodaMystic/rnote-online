# `online/server.py`

## Описание
Асинхронный HTTP-сервер комнат совместного рисования `rnote-online` на `aiohttp` (протокол v1). Отвечает за создание комнат (`POST /rooms`), выдачу кэшированных снапшотов (`GET /rooms/{room}`), long-poll обмен durable-событиями (`POST /rooms/{room}/events`), проксирование эфемерного live-канала (`POST /rooms/{room}/live`), валидацию входящих данных, gzip-сжатие/распаковку и периодическое автосохранение комнат на диск (`rooms_data/*.json.gz`).

## Что уже реализовано
- Хранение штрихов комнаты в предсериализованных `bytes` (`Room.stroke_raw`) + кэш plain/gzip снапшотов.
- Идемпотентные ретраи клиентов (`ClientRecord.payload_hash`), защита от рассинхронизации (`seq`, `since`, `409 Conflict`).
- Автосохранение комнат на диск (атомарная запись через `.tmp` + `fsync` + `os.replace`, права `0o600` / `0o700`) и загрузка при старте.
- **[Вариант 2 / H4 — ДОБАВЛЕНО]** Content-Addressed Blob API (`PUT`/`HEAD`/`GET /rooms/{room}/blobs/{sha256}`):
  - отдельные лимиты: `MAX_BLOB_BYTES = 16 MiB`, `MAX_ROOM_BLOBS_BYTES = 128 MiB`, `MAX_ROOM_BLOBS = 512` (независимо от `MAX_STATE_BYTES = 24 MiB`);
  - проверка 64-hex SHA-256, ограниченный потоковый приём, проверка PNG/JPEG magic bytes, дедупликация (`200`, `duplicate: True`), `Content-Type` вычисляется по magic bytes, ответы без gzip;
  - сохранение на диск в `<state_dir>/<token>.blobs/<sha256>` (атомарно, права `0o700`/`0o600`), загрузка при старте, удаление при истечении комнаты под `room.blob_lock`;
  - проверка опционального `bitmapimage.image.blob` в `validate_strokes`.
- **[Вариант B — ДОБАВЛЕНО]** Единый WebSocket-транспорт (`GET /rooms/{room}/ws`, см. `online/ws.py.md`):
  - добавлено поле `Room.ws: WsRoom` и маршрут `/rooms/{room}/ws`;
  - выделен общий `apply_durable_commit(...)` для HTTP `/events` и WS `commit` с одновременной рассылкой `durable`-push по WS и пробуждением HTTP long-poll (`room.notify`);
  - `prune_stale_clients` не выселяет активных WS-участников; `security_headers` проверяет `if not response.prepared:`; `cleanup` корректно закрывает все WS-соединения при истечении комнаты или завершении сервера.
- **[C3 — ИСПРАВЛЕНО]** Строгий парсинг и сериализация JSON:
  - добавлены `_reject_json_constant`, `_parse_finite_float`, `load_json_strict` (запрет `NaN`, `Infinity`, `-Infinity`, а также переполняющихся float-литералов вроде `1e309`/`-1e309`);
  - все вызовы `json.loads` (`_decode_json_body`, `read_json_body`, `_load_rooms_from_dir`) переведены на `load_json_strict`;
  - во все `json.dumps` (`dump_compact`, `stroke_entry_size`, `_build_snapshot_response_body`, `_serialize_room_for_disk`) добавлен `allow_nan=False`;
  - добавлена проверка `math.isfinite` и перехват `OverflowError` для `wait` в `exchange` и для `updated_at` в `_load_rooms_from_dir` и `_serialize_room_for_disk`.
- **[C4 — ИСПРАВЛЕНО]** Надёжная защита от gzip zip-bomb на HTTP-входе:
  - подтверждено в исходниках `aiohttp 3.14.5` и тестами, что `handler_args={'auto_decompress': False}` отключает `DeflateBuffer` как в `web.run_app`, так и в `TestServer`;
  - `read_json_body` проверяет все заголовки через `getall("Content-Encoding", [])` (отклоняет дубликаты и мульти-кодировки вроде `gzip, gzip`, `deflate`, `br` с `HTTP 400`);
  - `request.clone(client_max_size=...).read()` заменён на быструю проверку `request.content_length > max_bytes` и ограниченное потоковое чтение `request.content.iter_chunked(...)` (убрано удвоение watermarks в `StreamReader` и off-by-one);
  - `decompress_gzip_limited` ограничивает размер куска распаковки `256 KiB` (пик памяти на 100 MiB zip-bomb снижен с ~50 MiB до ~25.37 MiB) и проверяет `dec.eof` **до** `dec.flush()`.

## Выявленные недостатки и проблемы (оставшиеся)
- **[H5 — High, не критично, но нужно фиксить]:**
  1. `room.events` хранит распарсенные Python-словари (`"upserts": upserts`) вместо предсериализованных байтов → 8–15× раздутие RAM относительно `MAX_LOG_BYTES = 32 MiB`.
  2. `json_response` повторно сериализует и сжимает события под GIL для каждого проснувшегося из long-poll клиента.
  3. Нет rate-limit на `POST /rooms` (возможен DoS заполнением `MAX_ROOMS = 100` на 24 часа).
  4. `_flush_room` каждые 10 с собирает и сжимает целиком до 24 MiB JSON + `os.fsync()`.
- **[M1 — Medium]:** Молчаливое проглатывание ошибок диска (`except OSError: pass`, `except Exception: continue`) в `_load_rooms_from_dir`, `create`, `autosave`, shutdown без логирования.
- **[M5 — Medium]:** Токены комнат используются напрямую в именах файлов `{token}.json.gz` (безопаснее хэшировать имя файла, сохраняя токен внутри или в индексе).
- **[Low]:**
  - `MAX_PEERS` не перепроверяется после `await asyncio.to_thread(_serialize_upserts, ...)` перед записью в `room.clients`.
  - `room.active_waiters` — `set`, а не счётчик: при двух одновременных long-poll от одного `client` выход первого снимает флаг для второго.
  - `event["deletes"]` хранит сырой список без дедупликации.
  - `validate_strokes` проверяет внешнюю структуру штриха, но не содержимое (клиент теперь защищён фиксом C1; опционально можно добавить серверную фильтрацию `chrono_t == 0xFFFFFFFF` / `Style::Rough` как defense-in-depth).
  - При обновлении `aiohttp` на мажорную версию проверять, что `handler_args={'auto_decompress': False}` не переименован (покрыто spy-тестом в `test_server.py`).

## История изменений
- *2026-12-26 (C3):* Внедрён `load_json_strict` (`parse_constant` + `parse_float`), `allow_nan=False` во всех `json.dumps`, валидация `math.isfinite` для `wait` и `updated_at`.
- *2026-12-26 (C4):* Усилена защита от zip-bomb: `getall("Content-Encoding")`, потоковое чтение тела в `read_json_body`, шаг распаковки 256 KiB и проверка `dec.eof` до `dec.flush()` в `decompress_gzip_limited`.
- *2026-12-26 (Вариант B):* Подключён `GET /rooms/{room}/ws`, выделен общий `apply_durable_commit(...)` с взаимной доставкой HTTP ↔ WS и предсжатым fan-out, закрытие WS-сокетов в `cleanup`.
- *2026-12-27 (Вариант 2 / H4):* Реализован Content-Addressed Blob API (`PUT`/`HEAD`/`GET /rooms/{room}/blobs/{sha256}`) с лимитами 16/128 MiB, дедупликацией, сохранением на диск в `{token}.blobs/` и очисткой при истечении комнаты; 10 тестов в `online/test_blobs.py`.
- *2026-12-27 (Компактные `brushstroke` — Вариант 2):* В `validate_strokes` добавлена строгая валидация `brushstroke.path.lineto_d1000` (запрет сосуществования с `segments`, `3 <= len <= 300_000`, кратность 3, только `int` без `bool`, диапазон `±2e12`). Добавлен тест `test_validate_strokes_compact_brushstroke_lineto_d1000`.
- *2026-12-27 (Название комнаты):* Добавлены `MAX_ROOM_NAME_LEN = 80`, `sanitize_room_name` и поле `Room.name` (сохраняется на диск и возвращается в `POST /rooms` и `GET /rooms/{room}`). Добавлен тест `test_room_name_sanitization_snapshot_and_persistence`.

## Что осталось исправить
- [ ] **H5:** Перевести `room.events` на предсериализованные байты + кэширование fan-out ответов; добавить rate-limit на `POST /rooms`; оптимизировать autosave.
- [ ] **M1:** Добавить `logging` для ошибок чтения/записи диска вместо молчаливого `pass`/`continue`.
- [ ] **M5:** Перевести имена файлов комнат на хэш токена.
- [ ] **Low:** Перепроверка `MAX_PEERS` после `to_thread`, счётчик для `active_waiters`, дедупликация `event["deletes"]`.
