# `crates/rnote-engine/src/image.rs`

## Описание
Структура растрового изображения `Image` (сырые пиксели `glib::Bytes`, `pixel_width`, `pixel_height`, `memory_format`, геометрия `Rectangle`), валидация (`assert_valid`), конвертация из/в Cairo surface, `image::DynamicImage` и `gdk::MemoryTexture` (под feature `ui`), а также отрисовка `Drawable::draw`.

## Что уже реализовано
- **[C1 — ИСПРАВЛЕНО]** Устранено переполнение `u32` и wrap-around в `Image::assert_valid()` и смежных путях:
  - добавлены глобальные безопасные лимиты `Image::MAX_IMAGE_DIM_PX = 16_384` и `Image::MAX_IMAGE_DATA_BYTES = 256 * 1024 * 1024` (256 MiB);
  - `Image::assert_valid()` проверяет конечность/валидность границ, ненулевые размеры `<= MAX_IMAGE_DIM_PX`, вычисляет ожидаемую длину буфера через `u64::checked_mul` + `usize::try_from`, проверяет `expected_len <= MAX_IMAGE_DATA_BYTES` и точное совпадение `self.data.len() == expected_len`;
  - `Image::to_memtexture()` (`#[cfg(feature = "ui")]`) защищён через `i32::try_from` и `checked_mul` для `stride`;
  - в `Image::draw()` добавлена проверка `self.assert_valid()?`;
  - добавлен unit-тест `image::tests::assert_valid_rejects_u32_overflow_and_oversized_dimensions`.

## Выявленные недостатки и проблемы (оставшиеся)
- **[H4 — High, не критично, но нужно фиксить]:** `Image.data` (L69-87) сериализуется в JSON как несжатый сырой RGBA в base64. Один скриншот `1920×1080` занимает ~11.1 MiB JSON, быстро упираясь в серверный лимит `MAX_STATE_BYTES = 24 MiB` (`HTTP 413`) и создавая 4–5 полных копий в памяти при синхронизации.
- Глобальные лимиты `MAX_IMAGE_DIM_PX = 16_384` и `MAX_IMAGE_DATA_BYTES = 256 MiB` применяются и для локальных изображений (например, до 8192×8192 или 16384×4096 RGBA) — учитывать при импорте сверхкрупных картинок.

## История изменений
- *2026-12-26 (C1):* Защищены `assert_valid()`, `to_memtexture()`, `draw()` от переполнения `u32` и запредельных размеров; добавлен unit-тест.
- *2026-12-27 (Фикс RAM):* В `From<image::DynamicImage>` заменено `.into_rgba8().to_vec()` на `.into_rgba8().into_raw()` (убрано лишнее 2× копирование буфера при импорте). **H4** закрыт на уровне сетевого транспорта (`rnote-ui/src/collaboration/blobs.rs`).

## Что осталось исправить
- [ ] **H4:** Перевести сетевую передачу `BitmapImage` на сжатый PNG/WebP (или content-addressed blob API).
