# `crates/rnote-ui/src/collaboration/blobs.rs`

## Описание
Content-addressed транспорт и сжатие изображений `bitmapimage` для онлайн-комнат (Вариант 2 / **H4**). Формат файлов `.rnote` и структуры `rnote-engine` не изменены: преобразование выполняется только на границе сети в `rnote-ui`.

- **Кодирование для сети (`encode_image_for_network`):**
  - Принимает premultiplied RGBA/BGRA, при необходимости меняет каналы `BGRA → RGBA` и снимает premultiply для `0 < alpha < 255`.
  - Масштабирует изображение фильтром `FilterType::Triangle`, если большая сторона превышает `MAX_IMAGE_WIRE_DIM_PX = 2048`.
  - Непрозрачные изображения кодируются в **JPEG (quality = 85)**, изображения с прозрачностью — в **PNG**.
  - Вычисляется нижнерегистровый SHA-256 (`sha256_hex`).
- **Декодирование (`decode_blob_to_premul_rgba`):**
  - Проверяет валидность SHA-256 (64 символа `[0-9a-f]`), размер `<= MAX_BLOB_BYTES (16 MiB)`, magic-байты PNG/JPEG и совпадение фактического SHA-256.
  - Читает размеры и декодирует с лимитами `image::Limits` (`MAX_DECODE_DIM_PX = 16_384`, `MAX_DECODE_RGBA_BYTES = 256 MiB`) и возвращает premultiplied RGBA (`R8g8b8a8Premultiplied`).
- **Кэш и дедупликация (`BlobStore`):**
  - `uploaded: HashSet<String>` — не загружает повторно уже отправленные SHA-256.
  - `bytes_cache: HashMap<String, Arc<Vec<u8>>>` — ограниченный кэш байтов до `MAX_BYTES_CACHE_BYTES = 128 MiB` (простая полная очистка при переполнении).
  - `raw_to_meta: HashMap<u64, BlobMeta>` — кэш по хэшу исходного base64 (`DefaultHasher`), чтобы перемещение, поворот и масштабирование уже загруженной картинки не вызывали повторного перекодирования и повторной загрузки.
- **HTTP-транспорт:**
  - `upload_blob_sync`: `PUT {room_url}/blobs/{sha256}` с `Content-Type: image/png|image/jpeg`, до 2 ретраев на временные ошибки (`408/429/5xx`/сеть); `201` → `Uploaded`, `200` → `AlreadyPresent`, `413` → `TooLarge` (нефатальный результат), `404` без `"Room not found"` в теле (старый сервер без `/blobs`) → `EndpointUnavailable` (нефатальный откат на inline с проверкой `24 MiB`), `404` с `"Room not found"` → фатальная ошибка истечения комнаты.
  - `download_blob_sync`: `GET {room_url}/blobs/{sha256}` с запретом редиректов `3xx`, чтением не более `MAX_BLOB_BYTES + 1` байт и до 2 ретраев.
- **Интеграция с батчами:**
  - `prepare_outgoing_upserts` (в `blocking::unblock`): переписывает JSON-поля `image.data = ""`, `image.blob = "<sha256>"`, `image.blob_format = "png" | "jpeg"`, `image.pixel_width`/`pixel_height`, `image.memory_format = "R8g8b8a8Premultiplied"`. Изображения сверх `MAX_BLOB_BYTES` или получившие `HTTP 413` попадают в `skipped_too_large` и не рвут сеанс.
  - `hydrate_incoming_upserts` (в `blocking::unblock`): скачивает недостающие блобы, проверяет SHA-256, декодирует обратно в inline premultiplied RGBA base64 и удаляет `blob`/`blob_format`; битый/недоступный блоб пропускает только свой штрих.
  - `preflight_check_commit_size`: проверка сериализованного размера JSON-коммита перед отправкой относительно `MAX_STATE_BYTES = 24 MiB`.

## История изменений
- *2026-12-27 (Вариант 2 / H4):* Создан модуль `blobs.rs` (добавлена зависимость `sha2 = "0.10"`, зарегистрирован в `crates/rnote-ui/src/meson.build`), покрыт 7 unit-тестами (`opaque_encodes_jpeg_and_roundtrips`, `transparent_encodes_png_and_preserves_premultiplied_alpha`, `bgra_input_swaps_to_rgba`, `downscales_larger_than_2048_preserving_aspect_ratio`, `decode_rejects_sha_mismatch_and_non_image_magic`, `moved_image_hits_raw_to_meta_cache_and_produces_tiny_json`, `preflight_size_check_respects_limit`).
- *2026-12-27 (Фикс совместимости со старым сервером):* Добавлен `UploadOutcome::EndpointUnavailable` и флаг `blobs_unsupported`: если `PUT /blobs/{sha256}` возвращает `HTTP 404`, но тело ответа не содержит `"Room not found"` (маршрут отсутствует на старом `online/server.py`), клиент больше не завершает сеанс — запоминает отсутствие эндпоинта на сессию и возвращает исходные inline-изображения (которые затем проходят pre-flight проверку `24 MiB`). Добавлен unit-тест `distinguishes_expired_room_404_from_missing_blob_route`.
- *2026-12-27 (Фикс скачков RAM):* Убран полный `let original = upserts.clone();` в `prepare_outgoing_upserts`; `MAX_BYTES_CACHE_BYTES` снижен до `64 MiB` и `clear()` заменён на LRU-вытеснение (`last_used` + `bytes_cache_clock`); добавлен быстрый путь кодирования непрозрачных RGBA без ресайза (`0.75×` RGB вместо `2.75×` копий); явный `drop(rgb)`/`drop(raw_bytes)`. Добавлены 3 unit-теста (`bytes_cache_evicts_least_recently_used_entries`, `raw_to_meta_is_remembered_even_when_already_uploaded`, `opaque_fast_path_preserves_rgb_channel_order`).

## Выявленные недостатки и проблемы (оставшиеся)
- **[Low — кэш `raw_to_meta`]:** Ключ кэша использует 64-битный `DefaultHasher` по raw base64 строке (теоретически не криптографический, хоть и локальный для процесса). Также при вытеснении `bytes_cache` (> 128 MiB) до успешной первой загрузки происходит корректное повторное перекодирование из исходного JSON.
- **[Low — политика вытеснения]:** `bytes_cache` очищается целиком (`clear()`) при превышении 128 MiB вместо LRU; в длинных сессиях с сотнями картинок это может вызывать лишние повторные скачивания.
- **[Low — `#[allow(dead_code)]`]:** Асинхронные обёртки `upload_blob`/`download_blob` пока не вызываются напрямую (используются sync-функции внутри `blocking::unblock`).
- **[Low — совместимость со старым сервером]:** На старом сервере без `/blobs/{sha256}` клиент автоматически откатывается на inline-передачу (с защитой pre-flight `24 MiB` и однократным toast); для полноценного сжатия PNG/JPEG и дедупликации сервер `online/server.py` необходимо обновить и перезапустить.
