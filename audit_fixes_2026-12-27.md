# Закрытые находки независимого аудита (2026-12-27)

Все 27 находок независимого аудита исправлены и проверены:
- Python-сервер (`online/.venv`): **74/74 OK**
- `rnote-engine`: **25/25 OK**, **0 warnings**
- `rnote`: **51/51 OK**, **0 warnings**
- `cargo build -p rnote`: успешно, **0 warnings**

## HIGH
- **#1** `online/ws.py`: `WsRoom.durable_lock` сериализует `broadcast_durable` строго по возрастанию `revision`.
- **#2** `online/server.py`, `online/ws.py`, `collaboration.rs`: `Ack(rev)` ставится в очередь до `Durable(rev)` и до освобождения `durable_lock`; клиент делает `supersede` только при `new_rev <= f.since + 1`.
- **#3** `online/ws.py`: неблокирующие per-peer очереди (`_durable_queue` 128/32 MiB, `_live_queue` 256) + `_writer_loop` на каждого участника; зависший сокет не тормозит комнату.
- **#4** `collaboration.rs`: `handle_non_fatal_413` откатывает `seq` только при точном совпадении `error_seq == Some(f.seq)`; `deletes` и `non_image_upserts` изолированы от картинок и сохраняются в `pending_deletes` / `pending_non_image_upserts`.
- **#5** `online/server.py`, `blobs.rs`: сервер валидирует размеры PNG `IHDR` / JPEG `SOF` (`<= 8192 px`, `<= 16 MP`); клиент ограничивает декод до `8192 px` / `64 MiB` RGBA.
- **#6** `online/server.py`: disk-backed блобы с глобальным LRU-кэшем (`32 MiB`), `room.events` хранит предсериализованные JSON-байты, добавлен `BODY_SEMAPHORE = asyncio.Semaphore(4)`.
- **#7** `localsettings.rs`: на Unix папка настроек создаётся/поджимается до `0o700`, `settings.json` / `settings.json.tmp` / `settings.lock` — `0o600` + `sync_all()` перед `rename`.
- **#8** `online/server.py`, `online/ws.py`: `admit_peer` с `HTTP_ACTIVE_TTL = 30s` — старые отвалившиеся HTTP-клиенты вытесняются при `MAX_PEERS`.

## MEDIUM
- **#9** `live.rs`: `parse_hex_rgba` проверяет `hex.is_ascii()` перед байтовым срезом.
- **#10** `collaboration.rs`: временные ошибки загрузки блобов (не `404`) ставятся на backoff-ретрай без остановки WS-сессии.
- **#11** `collaboration.rs`: fallback WS → HTTP сохраняет `(f.seq, f.since)` у переданного `in_flight`-коммита.
- **#12** `online/ws.py`: проверка `room.ws.peers_by_id.get(peer.peer_id) is not peer` в receive loop и `_handle_json_message`.
- **#13** `online/ws.py`, `online/server.py`: невалидные live-кадры и `404` на блобах не продлевают TTL комнаты (`touch=False`).
- **#14** `online/server.py`: проверка `len(rooms) >= MAX_ROOMS` выполняется *до* чтения тела `POST /rooms`.
- **#15** `blobs.rs`: `RawMetaKey` включает SHA-256 `raw_b64`, `pixel_width`, `pixel_height`, `is_bgra`; добавлен LRU-лимит для `raw_to_meta` (512) и `uploaded` (2048); ошибки ре-энкода после вытеснения пропускают только проблемный штрих.
- **#16** `brushconfig.rs`, `brushpage.rs`: `MARKER_OPACITY_MAX = 0.98` (ниже порога `0.99` для старых непрозрачных маркеров).
- **#17** `live/render.rs`, `canvas/mod.rs`: `snapshot.restore()` и `snapshot.pop()` вызываются безусловно после замыкания.
- **#18** `localsettings.rs`: битый `settings.json` сохраняется в `settings.json.bak` (`0o600` на Unix) перед fallback на дефолты.
- **#19** `trash_comp.rs`: `circle_intersects_segment` проверяет `is_finite()`, использует адаптивную толерантность и лимит `MAX_FLATTEN_STEPS = 1024`.
- **#20** `minimap.rs`: запись ширины при скролле дебаунсится на `400 мс`.

## LOW
- **#21** `online/ws.py`: проверка `_valid_coord` для накопленных `last_x`/`last_y` в `OP_INK_POINTS`.
- **#22** `live/render.rs`: динамический правый dirty-pad бейджа курсора по длине строки.
- **#23** `live/input.rs`: `FLAG_HIGHLIGHTER` ставится только для `BrushStyle::Marker`.
- **#24** `minimap.rs`: `cursor_timer` работает только при `is_mapped() && !collapsed && is_online()`; свёрнутая полоска сжимается до ширины хедера.
- **#25** `eraser.rs`: убран двойной красный контур ластика (оставлено единое пунктирное кольцо из `canvas/mod.rs` + лёгкая красная заливка только при `Down`).
- **#26** `minimap.rs`: определение маркера учитывает `layered.layer == StrokeLayer::Highlighter`.
- **#27** `online/server.py`: `validate_strokes` проверяет, что `stroke_body` — `dict`, а `brushstroke.path.segments` — `list`.
