# Не критичные проблемы высокого приоритета (H1–H6)

> **Статус:** НЕ критичные (не вызывают немедленный краш клиента/сервера или необратимую потерю доски), **но их обязательно нужно исправить** на следующих этапах работы над оптимизацией и надёжностью `rnote-online`.
>
> **Правило работы:** перед каждым следующим этапом разработки сверяться с этим документом и соответствующими карточками файлов в `files/`, постепенно закрывая пункты H1–H6 и перенося записи о проделанных изменениях в карточки файлов.

---

## H1. `join_with_render` не пропускает битые штрихи (`skip_invalid = false`)

- **Затронутые файлы:**
  - `crates/rnote-ui/src/collaboration.rs` (вызов `state.join_with_render(...)`)
  - `crates/rnote-engine/src/engine/collaboration.rs` (`join_with_render` → `apply_with_options` → `apply_internal(..., skip_invalid = false)`)
- **Суть проблемы:**
  - Для live-синка используется `apply_resilient(..., skip_invalid = true)`, для `409`-ресинка `merge_resync` также передаёт `skip_invalid = true`.
  - Однако при входе нового участника (`join_with_render`) используется `skip_invalid = false`.
  - Любой штрих, который прошёл поверхностную серверную валидацию `validate_strokes`, но не десериализуется в `SharedStroke` (или не проходит клиентскую валидацию, добавленную в C1), игнорируется текущими участниками, но **полностью блокирует вход новых участников** в комнату.
- **План исправления:**
  - Перевести `join_with_render` (или добавить `join_resilient`) на `skip_invalid = true`, возвращать счётчик `skipped_invalid` и логировать предупреждение через `tracing::warn!` (и при желании показывать неблокирующий toast).
  - Добавить тест в `rnote-engine` на вход нового клиента в комнату, содержащую невалидный штрих.

---

## H2. Гонка фонового рендера (`EngineTask::UpdateStrokeWithImages`) без счётчика поколений

- **Затронутые файлы:**
  - `crates/rnote-engine/src/engine/mod.rs` (`EngineTask::UpdateStrokeWithImages`, `handle_engine_task`)
  - `crates/rnote-engine/src/store/render_comp.rs` (`RenderComponent`, `regenerate_rendering_for_strokes_threaded`)
- **Суть проблемы:**
  - При изменении штриха, пока его предыдущая версия ещё рендерится в пуле `rayon`, `update_geometry_for_stroke` сбрасывает состояние рендера в `Dirty`, и запускается новая `rayon`-задача (`BusyRenderingInTask`).
  - У `UpdateStrokeWithImages` нет счётчика поколений (`generation: u64`). Если старая `rayon`-задача завершится позже запуска новой и придёт первой в `handle_engine_task`, она увидит `BusyRenderingInTask` с тем же `image_scale`, запишет **устаревшее** изображение и переведёт компонент в `Complete`. Более свежий рендер затем будет отброшен (`Complete => discard`).
  - В результате штрих «залипает» в устаревшем виде до изменения зума или выхода за пределы viewport.
- **План исправления:**
  - Добавить монотонный `generation: u64` в `RenderComponent` (увеличивать при каждом сбросе в `Dirty` / запуске новой задачи) и передавать его в `EngineTask::UpdateStrokeWithImages`.
  - В `handle_engine_task` принимать результат только если `task_generation == comp.generation` (иначе отбрасывать устаревший рендер).
  - Добавить unit-тест на out-of-order доставку `UpdateStrokeWithImages`.

---

## H3. `O(N)`-сканы, двойной JSON-перегон и фризы GTK UI-потока в `CollaborationState`

- **Затронутые файлы:**
  - `crates/rnote-engine/src/engine/collaboration.rs` (`CollaborationState`, `changes()`, `refresh_cache()`, `apply_internal()`, `merge_resync()`)
  - `crates/rnote-ui/src/collaboration.rs` (вызовы на GTK main thread, `encode_json_body`, `purge_trashed_strokes`)
  - `crates/rnote-engine/src/store/trash_comp.rs` (`remove_trashed_strokes`)
- **Суть проблемы:**
  1. **Полный `O(N)` скан на каждом цикле синка и каждом удалённом событии** на GTK main thread:
     - аллокации `Vec`/`HashSet` на `N` элементов;
     - `2N` атомарных операций `Arc::clone`/`drop`;
     - `HashMap::retain` по `cache` и `keys` + `O(N log N)` поиски в `BTreeMap<String, EncodedJson>` по 36-байтным UUID;
     - `purge_trashed_strokes()` на каждом тике снова линейно обходит все `N` штрихов.
  2. **Двойная сериализация/парсинг JSON:**
     - `EncodedJson::to_value()` парсит готовую JSON-строку обратно в `serde_json::Value`, которую `encode_json_body` тут же снова сериализует в байты. Переход на `Box<serde_json::value::RawValue>` уберёт это полностью.
  3. **Тяжёлая синхронная работа при `join` и `409`-ресинке на UI-потоке:**
     - Десериализация всех `N` штрихов, повторная сериализация каждого в JSON-строку (`incoming_encoded`), расчёт хитбоксов (`update_geometry()`) и вставка в R-tree выполняются синхронно на GTK UI-потоке — на 10–20 тыс. штрихов это фриз интерфейса на секунды.
  4. **Постоянное удержание JSON всех штрихов в RAM:**
     - `CollaborationState.cache` держит `Arc<str>` с полным JSON каждого штриха всю сессию, плюс 3 копии UUID-строк на штрих (`keys`/`ids`/`baseline`).
- **План исправления:**
  - Ввести dirty-трекинг мутаций/удалений в `StrokeStore` вместо полного `O(N)` скана.
  - Перейти на `Box<serde_json::value::RawValue>` (убрать промежуточный `serde_json::Value`).
  - Вынести парсинг снапшота и расчёт хитбоксов при `join`/`merge_resync` в фоновый поток (`rayon` / `blocking::unblock`).
  - Оптимизировать хранение кэша (например, хэши/версии вместо постоянного хранения полного JSON всех штрихов в RAM).

---

## H4. `BitmapImage` передаётся как несжатый сырой RGBA в base64 JSON *(РЕШЕНО, 2026-12-27)*

- **Статус:** **РЕШЕНО (2026-12-27)** — реализован Вариант 2 (Content-Addressed Blob API поверх HTTP + сжатие PNG/JPEG + pre-flight проверка размера и нефатальный `HTTP 413`).
- **Затронутые файлы:**
  - `online/server.py` (`PUT`/`HEAD`/`GET /rooms/{room}/blobs/{blob}`, лимиты `16 MiB` на блоб / `128 MiB` и `512` блобов на комнату, атомарное сохранение на диск `<state_dir>/<token>.blobs/<sha256>`, очистка в `expire()` под `blob_lock`)
  - `online/test_blobs.py` (10 интеграционных тестов загрузки, дедупликации, валидации, лимитов, изоляции комнат, персистентности и очистки)
  - `crates/rnote-ui/src/collaboration/blobs.rs` (ресайз `> 2048 px`, JPEG q=85 для непрозрачных / PNG для прозрачных, SHA-256 проверка, `BlobStore` с `raw_to_meta` и 128 MiB кэшем, 7 unit-тестов)
  - `crates/rnote-ui/src/collaboration.rs` (non-image seed при `create`, гидратация на `join`/`resync`/входящих событиях, pre-flight `MAX_STATE_BYTES`, нефатальный `HTTP 413` с `seq.saturating_sub(1)`, `rejected_ids` и warning toast)
- **Примечание:** Формат `.rnote` и структуры `rnote-engine` не затронуты. Для работы на удалённом сервере необходимо обновить и перезапустить `online/server.py`.

---

## H5. Серверные узкие места по памяти, GIL и DoS (`online/server.py`)

- **Затронутые файлы:**
  - `online/server.py` (`Room.events`, `json_response`, `create`, `_flush_room`)
- **Суть проблемы:**
  1. **~8–15× раздувание RAM в журнале событий:** `room.events` хранит распарсенные Python-словари (`"upserts": upserts`), хотя `upsert_raw: dict[str, bytes]` уже сериализованы. Лимит `MAX_LOG_BYTES = 32 MiB` считается по байтам JSON, но в CPython словари сегментов `PenPath` занимают сотни МБ на комнату.
  2. **Повторная сериализация под GIL на каждого участника:** `json_response` каждый раз заново вызывает `json.dumps` + `gzip.compress` для каждого проснувшегося из long-poll клиента, удерживая GIL в `_json`.
  3. **Нет rate-limit на `POST /rooms`:** любой клиент с доступом к порту может создать `MAX_ROOMS = 100` пустых комнат и заблокировать создание новых (`503 Room limit reached`) на 24 часа (`TTL`).
  4. **Тяжёлый полный autosave каждые 10 секунд:** `_flush_room` собирает целиком до 24 МБ JSON, сжимает gzip(level=5) и вызывает `os.fsync()`.
- **План исправления:**
  - Хранить события в `room.events` в виде предсериализованных JSON-байтов (собирать ответ из готовых байтов по аналогии со снапшотом + кэшировать сжатые куски при fan-out).
  - Добавить rate-limit (per-IP / token bucket) на `POST /rooms` и более короткий TTL для пустых комнат без активности.
  - Снизить накладные расходы autosave (более адаптивный интервал/дебаунс или инкрементальный WAL/compaction).

---

## H6. Задержки и хрупкость последовательного long-poll протокола *(ЧАСТИЧНО РЕШЕНО в Варианте B)*

- **Затронутые файлы:**
  - `crates/rnote-ui/src/collaboration.rs` (единый WS-координатор `run_ws_session` + legacy HTTP fallback)
  - `crates/rnote-ui/src/collaboration/ws_client.rs`, `ws_proto.rs`
  - `online/ws.py`, `online/server.py`
- **Что уже закрыто (Вариант B, 2026-12-26):**
  - В основном режиме транспорт переведён на единый полнодуплексный WebSocket (`GET /rooms/{room}/ws`) с мгновенной отправкой коммитов при завершении штриха (`durable_wake_rx`) и мгновенным push `durable`-событий всем участникам — задержка long-poll `350–1500 мс` и зависание `ureq`-потока устранены. Legacy HTTP `/events` + `/live` сохранён только как автоматический fallback.
- **Что осталось в H6:**
  - Массовые операции (`VerticalSpaceTool`, `Ctrl+A` + перенос/перекраска) по-прежнему отправляют тысячи полных штрихов одним коммитом, что грозит `HTTP 413` / `error status 413` или вымыванием журнала (`MAX_LOG_BYTES` / 512 событий) → каскадный `409` ресинк у остальных участников.
- **План завершения:**
  - Разбивать крупные батчи изменений на чанки (например, по 200–500 штрихов или `<= 4 MiB`) и/или добавить компактные дельта-операции (сдвиг/перекраска по списку ID).
