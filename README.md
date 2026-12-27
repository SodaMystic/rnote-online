# Vault проекта `rnote-online`

> **Назначение ветки `vault` (`/home/sodamystic/NotSodasFolder/projects/dub_rnote-online`):**
> Живая техническая база знаний по каждому файлу кода мода `rnote-online` (ветка `dev` в `/home/sodamystic/NotSodasFolder/projects/rnote-online`).
>
> **Правило работы перед каждым этапом:**
> 1. Заглянуть в `README.md`, [non-critical-high-H1-H6.md](non-critical-high-H1-H6.md) и карточки затрагиваемых файлов в `files/`.
> 2. Внести изменения и тесты в `rnote-online` (ветка `dev`, ветку `main` не трогать).
> 3. После каждого изменения обновить соответствующие карточки в `files/` — записать, что сделано, и какие недостатки остались.

---

## Сводный статус проблем

### Критические (Critical: C1–C4) — ИСПРАВЛЕНЫ
- [x] **C1** — 3 вектора удалённого краша клиента (`BrushStroke` с `Style::Rough`, `chrono_t = u32::MAX`, переполнение `u32` в `Image::assert_valid`) → исправлено и покрыто тестами.
- [x] **C2** — Риск необратимой потери данных при авто-закрытии/очистке вкладки на сетевой ошибке → исправлено и покрыто тестами.
- [x] **C3** — Поломка комнаты через `NaN`/`Infinity`/`-Infinity`/`1e309` в JSON и не-конечный `wait`/`updated_at` → исправлено и покрыто тестами.
- [x] **C4** — Защита от gzip zip-bomb на HTTP-входе (`auto_decompress=False`, проверка всех заголовков `Content-Encoding`, потоковое ограниченное чтение тела, ограниченный шаг распаковки 256 KiB) → проверено, усилено и покрыто реальными тестами на 48 MiB zip-bomb.

### Реализованные фичи (Этап: Вариант B — Realtime WebSocket)
- [x] **Единый WebSocket-транспорт (`GET /rooms/{room}/ws`)** — бинарные live-фреймы (`0x01–0x09`, 5-байтовые zero-drift дельты `[dx10, dy10, p]`, `peer_id: u16`, чекпоинты для поздно зашедших) + мгновенные durable-события (`commit`/`ack`/`durable`, gzip `0x10`/`0x11`) + полная совместимость с HTTP-клиентами и автоматический HTTP-fallback.
- [x] **Плавный live-рендер и адаптивные курсоры** — локальное сглаживание квадратичными кривыми Безье с переменным нажимом, режим маркера (`Multiply`), кэширование `[f64; 4]` цветов, единый `Instant::now()` на кадр, адаптивная EWMA-интерполяция курсора (`20–120 мс`), подписи инструментов и кольцо ластика.

### Высокие, НЕ критичные (High: H1–H6) — В ОЧЕРЕДИ НА ИСПРАВЛЕНИЕ
Подробный трекер и план исправления вынесены в отдельный файл: **[non-critical-high-H1-H6.md](non-critical-high-H1-H6.md)**.
- [ ] **H1** — `join_with_render` не пропускает битые штрихи (`skip_invalid = false`).
- [ ] **H2** — Гонка фонового рендера `EngineTask::UpdateStrokeWithImages` без generation ID.
- [ ] **H3** — `O(N)`-сканы, двойной JSON-перегон и фризы GTK UI-потока в `CollaborationState`.
- [x] **H4** — `BitmapImage` переведён на content-addressed Blob API (`PUT`/`HEAD`/`GET /rooms/{room}/blobs/{sha256}`), сжатие PNG/JPEG (`<= 2048 px`), pre-flight проверку `24 MiB` и нефатальную обработку `HTTP 413` (Вариант 2, 2026-12-27).
- [ ] **H5** — Серверные узкие места по памяти (журнал в `dict`), GIL на fan-out, отсутствие rate-limit на `POST /rooms`, тяжёлый autosave.
- [~] **H6** — Основная задержка long-poll `350–1500 мс` **устранена** через единый WebSocket (Вариант B); остался чанкинг массовых батчей (`Ctrl+A` + сдвиг).

### Средние (Medium: M1–M8) и Низкие (Low)
Распределены по карточкам соответствующих файлов кода ниже:
- **M1:** Молчаливые `except OSError: pass` на сервере → `files/online/server.py.md`
- **M2:** Неполный ключ `TextBoundsCacheKey` → `files/crates/rnote-engine/src/strokes/textstroke.rs.md`
- **M3:** Линейный `O(N)` обход `trash_components` в `bounds_for_active_strokes` → `files/crates/rnote-engine/src/store/stroke_comp.rs.md`, `files/crates/rnote-engine/src/store/mod.rs.md`
- **M4:** Лишний `Typewriter::update_state` / `refresh_ui` при чужих правках → `files/crates/rnote-engine/src/engine/collaboration.rs.md`
- **M5:** Тихий fallback на `http://` + токены в именах файлов → `files/crates/rnote-ui/src/collaboration.rs.md`, `files/online/server.py.md`
- **M6:** Неточная детекция активного штриха стилусом (`online_pointer_down`) → `files/crates/rnote-ui/src/canvas/input.rs.md`, `files/crates/rnote-ui/src/collaboration.rs.md`
- **M7:** Нет лимита размера Cairo-поверхности для длинных сегментов/фигур/текста + лишний рендер при `create` → `brushstroke.rs.md`, `content.rs.md`, `ui/collaboration.rs.md`
- **M8:** Ручной `disconnect()` без доотправки последних локальных правок → `files/crates/rnote-ui/src/collaboration.rs.md`

---

## Каталог карточек файлов кода (`files/`)

### Сервер (`online/`)
- [online/server.py](files/online/server.py.md) — HTTP-сервер комнат, autosave, строгий JSON (C3), защита от zip-bomb (C4), общий `apply_durable_commit` и маршрут `/ws` (Вариант B); остались H5, M1, M5, Low.
- [online/ws.py](files/online/ws.py.md) — единый WebSocket-транспорт (`GET /rooms/{room}/ws`), бинарные live-кадры `0x01–0x09`, чекпоинты и durable `0x10`/`0x11` (Вариант B).
- [online/live.py](files/online/live.py.md) — эфемерный HTTP live-канал (используется как fallback); проверен в C3.
- [online/test_server.py](files/online/test_server.py.md) — интеграционные и модульные тесты HTTP-сервера (включая C3 и C4).
- [online/test_live.py](files/online/test_live.py.md) — интеграционные тесты HTTP live-канала (включая C3 и C4).
- [online/test_ws.py](files/online/test_ws.py.md) — 11 интеграционных тестов WebSocket-транспорта (Вариант B, HTTP↔WS, C3/C4).
- [online/test_blobs.py](files/online/test_blobs.py.md) — 10 интеграционных тестов content-addressed Blob API (Вариант 2 / H4).
- [online/deploy/example.invalid.advanced.conf](files/online/deploy/example.invalid.advanced.conf.md) — конфиг nginx с поддержкой WebSocket upgrade.

### Движок (`crates/rnote-engine/`)
- [crates/rnote-engine/src/engine/collaboration.rs](files/crates/rnote-engine/src/engine/collaboration.rs.md) — ядро синхронизации `CollaborationState` (C1 исправлен; остались H1, H3, M4).
- [crates/rnote-engine/src/engine/mod.rs](files/crates/rnote-engine/src/engine/mod.rs.md) — `Engine`, `EngineTask`, `collaboration_active` (остался H2).
- [crates/rnote-engine/src/engine/rendering.rs](files/crates/rnote-engine/src/engine/rendering.rs.md) — отрисовка GTK Snapshot (перспектива: тайловый кэш).
- [crates/rnote-engine/src/image.rs](files/crates/rnote-engine/src/image.rs.md) — растровые изображения `Image` (C1 исправлен; остался H4).
- [crates/rnote-engine/src/strokes/brushstroke.rs](files/crates/rnote-engine/src/strokes/brushstroke.rs.md) — штрих кисти (C1 исправлен; остался M7).
- [crates/rnote-engine/src/strokes/bitmapimage.rs](files/crates/rnote-engine/src/strokes/bitmapimage.rs.md) — штрих `BitmapImage` (C1 исправлен; остался H4).
- [crates/rnote-engine/src/strokes/textstroke.rs](files/crates/rnote-engine/src/strokes/textstroke.rs.md) — текстовый штрих (остался M2).
- [crates/rnote-engine/src/strokes/content.rs](files/crates/rnote-engine/src/strokes/content.rs.md) — общая растеризация штрихов (остался M7).
- [crates/rnote-engine/src/store/mod.rs](files/crates/rnote-engine/src/store/mod.rs.md) — `StrokeStore` (C1 исправлен; остались M3, H3).
- [crates/rnote-engine/src/store/chrono_comp.rs](files/crates/rnote-engine/src/store/chrono_comp.rs.md) — слои и `chrono_counter` (C1 исправлен).
- [crates/rnote-engine/src/store/render_comp.rs](files/crates/rnote-engine/src/store/render_comp.rs.md) — кэш рендера штрихов (остался H2).
- [crates/rnote-engine/src/store/stroke_comp.rs](files/crates/rnote-engine/src/store/stroke_comp.rs.md) — операции со штрихами и границы (остался M3).
- [crates/rnote-engine/src/pens/brush.rs](files/crates/rnote-engine/src/pens/brush.rs.md) — инструмент кисти и доступ к активному штриху.
- [crates/rnote-engine/src/pens/penholder.rs](files/crates/rnote-engine/src/pens/penholder.rs.md) — диспетчер инструментов.

### Интерфейс (`crates/rnote-ui/`)
- [crates/rnote-ui/src/collaboration.rs](files/crates/rnote-ui/src/collaboration.rs.md) — онлайн-клиент GTK, единый WS-координатор с HTTP-fallback (Вариант B), безопасная обработка обрывов (C2), интеграция Blob API и нефатального `413` (H4); остались H1, H3, чанкинг H6, M5–M8, Low.
- [crates/rnote-ui/src/collaboration/blobs.rs](files/crates/rnote-ui/src/collaboration/blobs.rs.md) — content-addressed Blob API: сжатие PNG/JPEG (`<= 2048 px`), SHA-256 проверка, кэш `BlobStore` и pre-flight проверка размера (Вариант 2 / H4).
- [crates/rnote-ui/src/collaboration/compact.rs](files/crates/rnote-ui/src/collaboration/compact.rs.md) — компактное без потерь кодирование `brushstroke` (`lineto_d1000`, ~6.3× меньше на сети).
- [crates/rnote-ui/src/collaboration/ws_proto.rs](files/crates/rnote-ui/src/collaboration/ws_proto.rs.md) — бинарный 5B-дельта-кодек `0x01–0x09`, zero-drift `DeltaEncoder`, gzip `0x10`/`0x11` (Вариант B).
- [crates/rnote-ui/src/collaboration/ws_client.rs](files/crates/rnote-ui/src/collaboration/ws_client.rs.md) — полнодуплексный async WS-воркер на `async-tungstenite` + `smol` + `rustls` (Вариант B).
- [crates/rnote-ui/src/collaboration/live.rs](files/crates/rnote-ui/src/collaboration/live.rs.md) — клиентский live-модуль (16 мс WS-батчинг + HTTP-fallback) и список участников.
- [crates/rnote-ui/src/collaboration/live/checkpoint.rs](files/crates/rnote-ui/src/collaboration/live/checkpoint.rs.md) — буфер активного штриха с `DeltaEncoder`, фильтром `< 0.5 px`, `rgba` и флагом маркера.
- [crates/rnote-ui/src/collaboration/live/cursor.rs](files/crates/rnote-ui/src/collaboration/live/cursor.rs.md) — адаптивная EWMA-интерполяция (`20–120 мс`), ease-out и трекинг инструмента.
- [crates/rnote-ui/src/collaboration/live/input.rs](files/crates/rnote-ui/src/collaboration/live/input.rs.md) — локальный ввод, детекция инструмента/маркера, мгновенный wakeup durable-синка.
- [crates/rnote-ui/src/collaboration/live/render.rs](files/crates/rnote-ui/src/collaboration/live/render.rs.md) — локальное сглаживание квадратичными кривыми Безье, маркер (`Multiply`), кэш RGBA и кольцо ластика.
- [crates/rnote-ui/src/collaboration/live/tests.rs](files/crates/rnote-ui/src/collaboration/live/tests.rs.md) — тесты live-клиента и бинарных WS-кадров.
- [crates/rnote-ui/src/canvas/input.rs](files/crates/rnote-ui/src/canvas/input.rs.md) — обработка ввода на холсте (остался M6).
- [crates/rnote-ui/src/canvas/mod.rs](files/crates/rnote-ui/src/canvas/mod.rs.md) — виджет `RnCanvas`, тик и снапшот.
- [crates/rnote-ui/src/canvaswrapper.rs](files/crates/rnote-ui/src/canvaswrapper.rs.md) — панорамирование, зум и жесты (восстановлен hover-pan верхней кнопкой стилуса).
- [crates/rnote-ui/src/localsettings.rs](files/crates/rnote-ui/src/localsettings.rs.md) — локальное JSON-хранилище настроек (`~/.config/rnote-online/settings.json`, fallback без GSettings + запоминание адреса сервера, никнейма, цвета курсора и миникарты).
- [crates/rnote-ui/src/minimap.rs](files/crates/rnote-ui/src/minimap.rs.md) — интерактивная миникарта: растровые кляксы, курсоры участников, масштабирование и перемещение с привязкой к углам.
- [crates/rnote-ui/src/app/mod.rs](files/crates/rnote-ui/src/app/mod.rs.md) — `RnApp` и проверка совместимости системной схемы GSettings (`has_key` fallback на локальные JSON-настройки).
- [crates/rnote-ui/src/appwindow/mod.rs](files/crates/rnote-ui/src/appwindow/mod.rs.md) — главное окно, вкладки и заголовок онлайн-комнаты.

### Документация проекта
- [ONLINE.md](files/ONLINE.md.md) — документация мода (осталось актуализировать тайминги, поведение при обрыве и число тестов).
