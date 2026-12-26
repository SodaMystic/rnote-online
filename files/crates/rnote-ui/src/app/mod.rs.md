# `crates/rnote-ui/src/app/mod.rs`

## Описание
Корневой класс GTK/Adwaita-приложения `RnApp`: регистрация buildable-типов, actions, горячих клавиш и поиск совместимой схемы GSettings (`com.github.flxzt.rnote`).

## Что сделано
- *2026-12-27 (Фикс краша `SIGABRT` при запуске со старой системной схемой Rnote `0.14.2`):*
  - При запуске `target/debug/rnote` системная схема `com.github.flxzt.rnote` от установленного Rnote `0.14.2` находилась через `SettingsSchemaSource::default().lookup(...)`, из-за чего `settings_schema_found()` возвращал `true`. Затем `app_settings.bind("lock-pen", ...)` ронял приложение с `GLib-GIO-ERROR: Settings schema 'com.github.flxzt.rnote' does not contain a key named 'lock-pen' (SIGABRT)`.
  - Добавлены список `REQUIRED_SETTINGS_KEYS` и функция `lookup_compatible_settings()`: перед созданием `gio::Settings` проверяется наличие каждого используемого ключа через `schema.has_key(key)`. При отсутствии хотя бы одного ключа пишется `tracing::warn!` и возвращается `None`, чтобы приложение автоматически переключилось на локальное JSON-хранилище (`~/.config/rnote-online/settings.json`), не затрагивая системный GSettings.

## Выявленные недостатки и проблемы (оставшиеся)
- **[Low]:** Проверка совместимости схемы проверяет только наличие ключей (`has_key`), но не их GVariant-типы/значения `choices` (если в будущей версии изменится тип существующего ключа).
- **[Low]:** Список `REQUIRED_SETTINGS_KEYS` поддерживается вручную и должен обновляться при добавлении новых ключей в `app.gschema.xml.in` / `appsettings.rs`.
