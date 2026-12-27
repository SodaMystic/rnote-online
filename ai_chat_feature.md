# ИИ-чат с кастомными провайдерами (2026-12-28)

## Возможности
- Боковая панель **Adwaita** справа (`AdwOverlaySplitView`, кнопка в шапке или `Ctrl+Alt+A`, т.к. `Ctrl+Shift+A` уже занят `win.add-page-to-doc`).
- Провайдеры: **OpenAI-compatible** и **Gemini** (несколько профилей, автофетч моделей с `GET .../models`, локальные серверы Ollama / LM Studio без ключа).
- **Ризонинг:** `Авто` / `Выкл` / `Низкий` / `Средний` / `Высокий` (`reasoning_effort` для OpenAI-compatible; `thinkingConfig.thinkingBudget` для Gemini) + сворачиваемый блок «Рассуждения» + авто-ретрай без параметра при `HTTP 400`.
- **Веб-поиск:** нативный `google_search` grounding для Gemini и `web_search_options` для OpenAI-compatible (+ ссылки-источники и авто-ретрай при `HTTP 400`).
- **Контекст всегда в PNG** (встроенный экспорт `rnote-engine`):
  - **Отдельная акцентная кнопка «Область»** в чате (полупрозрачная заливка + пунктирная акцентная граница, **не** связана с инструментом `Selector` Rnote). Захват рисует точный WYSIWYG-рендер `engine.draw_to_gtk_snapshot` → `renderer.render_texture` (бумага, сетка, цвета, маркеры, картинки, тёмная тема — модель видит ровно то же, что и пользователь на экране!), показывает мини-превью и размер над полем ввода (`Esc` / ПКМ — отмена).
  - Также доступен режим `Без` / `Документ` (до 6 страниц, PNG `≤ 1600 px` + извлечение `TextStroke`).
- **Рендер LaTeX как в Obsidian** (`ai/latex.rs` + `ai/markdown.rs`, без внешних зависимостей):
  - Inline `$...$` / `\(...\)` → Unicode + Pango `<span size='x-small' rise='...'>` / `<i>` (без обрезки верхних индексов `C_{12}^9`; цены `\$100` и `$5 and $10` не трогаются, формулы внутри backticks игнорируются).
  - Блочный `$$...$$` / `\[...\]` → 2D HiDPI Cairo-рендер (`DejaVu Serif` + `DejaVu Math TeX Gyre`, дроби, корни, `∑`/`∏`/`∫` с пределами, матрицы, `cases`, `\left`/`\right`, `\vec`/`\hat`/`\overline`, `\boxed`), авто-перекраска при смене светлой/тёмной темы Adwaita, кнопка «Копировать LaTeX».
  - **Полный Markdown (`.md`):** GFM-таблицы (`gtk4::Grid` с выравниванием, формулами и ссылками внутри ячеек), цитаты (`>`), разделители (`---`), зачёркивание (`~~...~~`), заголовки `#`–`####`, нумерованные списки.
  - **Размеры и системный промпт:** отдельные настройки `Размер текста (px)` (`11..=20`, default `13`) и `Размер формул LaTeX (px)` (`10..=26`, default `13`) + системный промпт по умолчанию, требующий всегда писать формулы в LaTeX вместо юникода (кнопка «Сбросить»).
- **Многодиалоговая история чатов (сервер + локалка `0o600`):**
  - До `50` диалогов на комнату/документ, автозаголовок из первого сообщения, переименование.
  - Очищать и удалять диалог может **только создатель этого конкретного чата** (per-thread `owner_hash` SHA-256 на сервере + локальный `ai_thread_owner_keys` `0o600`; даже создатель комнаты получает `403` на чужом чате). Legacy-диалоги без `owner_hash` остаются у создателя комнаты.
  - При входе в комнату, где тебя не было, сервер отдаёт **все** диалоги (`welcome.chats` / `GET /rooms/{room}/chats`), они автоматически сливаются и сохраняются локально (`ChatStoreFile` v2 с авто-миграцией старого плоского формата).
  - Adwaita-дизайн сообщений (`adw::Avatar`, метаданные над пузырём, мягкие пузыри без рамок, `adw::StatusPage` для пустого состояния, переключатель диалогов в шапке через `Popover`).
- **Общий чат комнаты + локальный кэш (`0o600`):**
  - API-ключи и `chat_owner_key` хранятся **только локально** в `settings.json` (`0o600`).
  - Сообщения синхронизируются через WS (`welcome.chat`, `chat_append`, `chat_message`, `chat_clear`, `chat_cleared`) и REST fallback (`GET/POST /rooms/{room}/chat`, `POST /rooms/{room}/chat/clear`).
  - Очистить чат может **только создатель комнаты** (проверка `hmac.compare_digest` по SHA-256 `chat_owner_key` в `{token}.chat.json`).

## Файлы
- Сервер: `online/server.py`, `online/ws.py`, `online/test_chat.py`
- Клиент: `crates/rnote-ui/src/ai/{mod,panel,provider,context,store,markdown}.rs`, `localsettings.rs`, `collaboration{,/ws_proto,/ws_client}.rs`, `appwindow/{imp,mod,actions}.rs`, `mainheader.rs`, `main.rs`, `meson.build`, `data/ui/{appwindow,mainheader}.ui`, `data/style.css`

## Проверки (206/206 OK, 0 warnings)
- Python: `87/87 OK`
- `rnote-engine`: `39/39 OK`, `0 warnings`
- `rnote`: `80/80 OK`, `0 warnings`
- `cargo build -p rnote`: успешно, `0 warnings`
