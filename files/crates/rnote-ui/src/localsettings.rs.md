# `crates/rnote-ui/src/localsettings.rs`

## Описание
Локальное JSON-хранилище пользовательских настроек клиента (`~/.config/rnote-online/settings.json` с учётом `XDG_CONFIG_HOME`). Используется как автоматический fallback, когда скомпилированная схема GSettings (`com.github.flxzt.rnote.Devel`) не установлена (например, при прямом запуске `target/debug/rnote` без `meson`), а также хранит клиентский адрес последнего онлайн-сервера (`online_server_url`, без секретных токенов комнат).

## Что уже реализовано
- Атомарная запись через `settings.json.tmp` → `rename`.
- Полный охват настроек: окно (`window_width`, `window_height`, `is_maximized`, `sidebar_show`, `color_scheme`), общие настройки (`autosave`, `autosave_interval_secs`, `righthanded`, `block_pinch_zoom`, `touch_drawing`, `respect_borders`, `show_scrollbars`, `inertial_scrolling`, курсоры, `lock_pen`, `lock_eraser`), цвета палитры и активные цвета, толщины кисти/фигур/ластика, список рабочих папок (`workspace_list`, `selected_workspace_index`), полный `EngineConfig` (включая бинды кнопок стилуса), `DocumentConfig` preset и `online_server_url`.
- Безопасный fallback на значения по умолчанию при отсутствии или повреждении JSON.
- Unit-тест `roundtrip_and_preserves_stylus_shortcuts_and_server_url`.

## Выявленные недостатки и проблемы (оставшиеся)
- Настройки сохраняются периодически раз в 10 с и при закрытии окна (`close_force`), но не принудительно при `SIGKILL`.
- В `online_server_url` сохраняется только базовый URL сервера (намеренно, чтобы capability-токены комнат не попадали на диск).

## История изменений
- *2026-12-26:* Создан модуль `localsettings.rs`, подключён в `appwindow/mod.rs`, `workspacesbar/mod.rs`, `collaboration.rs`, `main.rs` и `meson.build`.
- *2026-12-27 (Никнеймы и цвет курсора):* Добавлены поля `online_nickname`, `online_cursor_color` и хелперы `load_online_nickname` / `save_online_nickname` / `load_online_cursor_color` / `save_online_cursor_color` для сохранения между запусками (пустое значение / «Авто» очищает поле).
- *2026-12-27 (Настройки миникарты):* Добавлены `minimap_corner` и `minimap_width` (+ `load_minimap_prefs` / `save_minimap_prefs`) с обратной совместимостью через `#[serde(default)]` и unit-тестом.
- *2026-12-27 (История комнат):* Добавлены `ONLINE_ROOM_HISTORY_LIMIT = 15`, `LocalRoomEntry { url, name }`, поле `online_room_history` (`#[serde(default)]`), `LocalSettings::remember_online_room` (дедупликация, перенос наверх, обновление имени без затирания существующего, усечение до лимита), `load_online_room_history` / `remember_online_room` и unit-тест.

## Что осталось исправить
- [ ] (Опционально) Добавить debounce-сохранение через 1 с после изменения параметров в `settingspanel`.
