# `online/deploy/nginx.example.conf`

## Описание
Обезличенный шаблон конфигурации nginx reverse proxy для проксирования маршрутов `/rooms` (HTTP + WebSocket) к локальному процессу `online/server.py` (`127.0.0.1:8787`).

## Что уже реализовано
- Отключён access/error log для `/rooms`, чтобы capability-токены комнат не утекали в логи nginx.
- Лимит тела запроса `client_max_body_size 25m`.
- **[Вариант B — ДОБАВЛЕНО]:** добавлены заголовки WebSocket-апгрейда `proxy_http_version 1.1;`, `proxy_set_header Upgrade $http_upgrade;`, `proxy_set_header Connection "upgrade";` и `proxy_read_timeout 3600s;`.

## Выявленные недостатки и проблемы
- `proxy_set_header Connection "upgrade";` безусловно выставляет `Connection: upgrade` и для обычных HTTP-запросов (aiohttp обрабатывает это корректно, но для keep-alive HTTP/1.1 к бэкенду оптимальнее использовать `map $http_upgrade $connection_upgrade` на уровне `http {}`).
- Не настроено `proxy_buffering off;` для потенциально мгновенного прохождения long-poll/WS без буферизации.

## История изменений
- *2026-12-26 (Вариант B):* Добавлена поддержка WebSocket upgrade и `proxy_read_timeout 3600s`.
- *2026-12-27 (Обезличивание):* Конфиг переименован в `nginx.example.conf`, личный домен и bridge-IP заменены на `127.0.0.1:8787`; реальные `*.conf`/`*.service` добавлены в `online/.gitignore`.

## Что осталось исправить
- [ ] (Низкий приоритет) При желании добавить `proxy_buffering off;` и условный `map` для `Connection` заголовка.
