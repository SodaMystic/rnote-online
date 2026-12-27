# `crates/rnote-ui/src/collaboration/ws_proto.rs`

## Описание
Кодек бинарного и JSON-протокола единого WebSocket-канала (Вариант B), побайтово совместимый с `online/ws.py`:
- конвертация `http(s)://.../rooms/<tok>` → `ws(s)://.../rooms/<tok>/ws`;
- JSON-фреймы `hello`, `commit`, `welcome`, `peers`, `ack`, `durable`, `error`, `pong` и бинарные gzip-фреймы `0x10` (C→S) / `0x11` (S→C) с ограниченной распаковкой до `MAX_RESPONSE_BYTES`;
- Little-Endian бинарные live-опкоды `0x01–0x09` (`CURSOR`, `HIDE`, `INK_BEGIN`, `INK_POINTS` по 5 байт/точку, `INK_ABS_POINTS`, `INK_END`, `INK_CANCEL`, `LASER`, `ACTIVITY`), enum `Tool` (`0..=6`) и флаг `FLAG_HIGHLIGHTER = 0x01`;
- `DeltaEncoder` с целочисленным аккумулятором в десятых долях пикселя (`i64`) — глобальная ошибка квантования `<= 0.05` ед. документа без накопления дрейфа даже на 10 000 точек, плюс автоматический fallback на `0x05 INK_ABS_POINTS` при скачках `> i16`.

## Что уже реализовано
- Полная реализация кодирования/декодирования всех фреймов и 6 unit-тестов (roundtrip всех опкодов, gzip `0x10`/`0x11`, zero-drift проверка на 1000 точек, fallback при большом скачке, отклонение битых кадров).

## Выявленные недостатки и проблемы (оставшиеся)
- `Encode` durable-коммита по-прежнему сериализует `Arc<BTreeMap<String, Value>>` (убрать двойной JSON-перегон на `Box<RawValue>` в рамках H3).
- Нет поддержки живого превью фигур (`ShapeStroke` preview opcode) — в будущем можно добавить опкод `0x0A SHAPE_PREVIEW`.

## История изменений
- *2026-12-26 (Вариант B):* Создан модуль `ws_proto.rs` с бинарным 5B-дельта-кодеком, gzip-фреймами `0x10`/`0x11` и 6 unit-тестами.
- *2026-12-27 (Размер инструмента в `OP_CURSOR`):* `LiveFrame::Cursor` расширен полем `width: f32`. Кодирование C→S пишет 22B (`<BBddf`), декодирование обратно-совместимо принимает как 17B legacy (`width = 0.0`), так и 21B payload. Обновлены и расширены unit-тесты.

## Что осталось исправить
- [ ] (Связано с H3) Перевести `CommitMessage.upserts` на `Box<serde_json::value::RawValue>`.
- [ ] (Будущее улучшение) Добавить бинарный опкод живого превью фигур (`Shaper`).
