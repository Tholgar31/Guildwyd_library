# Server Agent Spec — автоматическая идентификация игры для GuildWyd Game SDK

Статус: **спецификация для агента в репозитории серверной части; код не изменён**.

Версия документа: **0.4.0-draft**.

Дата: **2026-12-10**.

Связанный документ: `../game-sdk-auto-init-spec.md`.

## 1. Цель

Сервер должен стать единственным источником платформенной идентификации игры и пользователя.

Игра не передаёт `game_id` при установке SDK-сессии. Сервер получает его из одноразового launcher ticket и возвращает в ответе вместе с идентификатором пользователя.

Целевой результат:

```http
POST /api/v1/sdk/session
```

```json
{
  "ticket": "gw_tk_...",
  "sdk_version": "0.4.0",
  "branch": "master"
}
```

Ответ:

```json
{
  "session_token": "gw_st_...",
  "expires_in": 86400,
  "game_id": 27,
  "player": {
    "id": 1001,
    "nickname": "Thong"
  },
  "features": {
    "achievements": true,
    "dlc": true
  }
}
```

## 2. Основные принципы

1. `game_id`, переданный клиентом в SDK-сессии, не используется и не должен приниматься как источник истины.
2. Ticket содержит серверную привязку к `(user_id, game_id)`.
3. Session token содержит серверную привязку к `(user_id, game_id, branch)`.
4. Все SDK endpoints обязаны определять игру и пользователя по session token.
5. Сервер не должен требовать от игры знания платформенного id.
6. Документ не требует сохранять совместимость со старым поведением SDK как отдельный режим.

## 3. Endpoint выдачи launcher ticket

Endpoint остаётся без изменений:

```http
POST /api/v1/client/sdk-ticket
Authorization: Bearer <user token лаунчера>
Content-Type: application/json
```

```json
{
  "game_id": 27
}
```

Ответ:

```json
{
  "ticket": "gw_tk_9f2c...",
  "expires_in": 120
}
```

Требования:

- ticket одноразовый;
- TTL не больше 120 секунд;
- ticket привязан к `(user_id, game_id)`;
- повторное использование ticket запрещено;
- ticket должен быть сохранён в БД до конца TTL даже после использования, чтобы сервер мог корректно отличать `used` от `expired` в логах;
- ticket не должен раскрывать `user_id` или `game_id` в самой строке токена.

## 4. Новый контракт SDK-сессии

### 4.1. Request

```http
POST /api/v1/sdk/session
Content-Type: application/json
```

```json
{
  "ticket": "gw_tk_9f2c...",
  "sdk_version": "0.4.0",
  "branch": "master"
}
```

Правила:

- `ticket` обязателен;
- `sdk_version` обязателен;
- `branch` необязателен;
- поле `game_id` в request отсутствует;
- если старый клиент всё же передал `game_id`, сервер должен игнорировать значение, а не использовать его для поиска игры.

### 4.2. Успешный response

```json
{
  "session_token": "gw_st_7ab1...",
  "expires_in": 86400,
  "game_id": 27,
  "player": {
    "id": 1001,
    "nickname": "Thong"
  },
  "features": {
    "achievements": true,
    "dlc": true
  }
}
```

Обязательные поля:

- `session_token`;
- `expires_in`;
- `game_id`;
- `player.id`.

`player.nickname` и `features` могут быть добавлены сразу либо позже, если они не требуют отдельных запросов. `player.id` обязателен уже в первом релизе, потому что SDK использует его для разделения локальных очередей.

### 4.3. Ошибки

| HTTP | Код | Значение |
|---|---|---|
| 400 | `INVALID_REQUEST` | Отсутствует ticket или sdk_version |
| 401 | `INVALID_TICKET` | Ticket просрочен, не найден или недействителен |
| 401 | `TICKET_USED` | Ticket уже был использован |
| 409 | `TICKET_CONFLICT` | Есть незавершённая попытка обмена этого ticket |
| 500 | `INTERNAL_ERROR` | Внутренняя ошибка сервера |

Ответ об ошибке:

```json
{
  "error": "INVALID_TICKET",
  "message": "Ticket expired or already used"
}
```

## 5. Валидация ticket

Алгоритм обмена:

1. Найти ticket по hash в `sdk_tickets`.
2. Проверить, что запись существует.
3. Проверить `expires_at > now`.
4. Атомарно проверить, что `used_at IS NULL`.
5. В той же транзакции:
   - создать `sdk_sessions`;
   - установить `used_at = now` у ticket;
   - сохранить `game_id` из ticket в сессию;
   - сохранить `branch`, если передана.
6. Вернуть response из §4.2.

Атомарность обязательна. Два одновременных запроса с одним ticket не должны создать две сессии.

## 6. Session token

Требования:

- token генерируется криптографически случайно;
- в БД хранится только hash token;
- token привязан к `(user_id, game_id)`;
- token содержит связь с веткой через `sdk_sessions.branch`;
- TTL по умолчанию — 24 часа;
- revocation через `revoked_at` должна немедленно отключать все SDK endpoints.

Сервер не должен требовать от клиента передавать `game_id`, `user_id` или `player_id` в последующих запросах.

## 7. SDK endpoints

### 7.1. Общее правило

Для всех endpoints `/api/v1/sdk/*`:

1. middleware читает Bearer token;
2. загружает session;
3. проверяет `expires_at` и `revoked_at`;
4. кладёт server-side identity в request context:

```text
session.user_id
session.game_id
session.branch
```

5. handler использует только request context.

Параметры пользователя и игры, пришедшие в JSON, query string или headers, должны игнорироваться.

### 7.2. `/api/v1/sdk/achievements`

Возвращает определения только для `session.game_id`.

### 7.3. `/api/v1/sdk/achievements/me`

Возвращает прогресс и unlock только для:

```text
session.user_id
session.game_id
```

### 7.4. `/api/v1/sdk/dlc`

Возвращает DLC только для `session.game_id`.

Если доступны данные лаунчера об установленных DLC, приоритет у `installed`; иначе можно вернуть `owned`. SDK должен уметь работать с обоими форматами.

### 7.5. `/api/v1/sdk/sync`

Request:

```json
{
  "events": [
    {
      "type": "unlock",
      "api_name": "first_blood",
      "unlocked_at": "2026-12-10T21:00:00Z"
    },
    {
      "type": "progress",
      "api_name": "kill_100",
      "progress": 42,
      "at": "2026-12-10T21:00:00Z"
    }
  ]
}
```

Правила:

- события применяются только для `session.user_id` и `session.game_id`;
- `api_name` должен существовать для `session.game_id`;
- неизвестное событие возвращается в `rejected`, а не приводит к отказу всего batch;
- повторный unlock одной ачивки идемпотентен;
- progress является абсолютным значением;
- staging-сессии не участвуют в публичных процентах unlock.

Ответ:

```json
{
  "applied": 2,
  "rejected": []
}
```

Для отклонённых событий:

```json
{
  "applied": 1,
  "rejected": [
    {
      "index": 1,
      "error": "UNKNOWN_ACHIEVEMENT"
    }
  ]
}
```

## 8. Идентификация пользователя

`player.id` в ответе сессии должен быть стабильным внутренним числовым id пользователя, а не nickname и не временным session id.

Требования:

- одно и то же значение `player.id` для одного пользователя;
- значение не меняется между сессиями;
- значение безопасно показывать SDK, но не является секретом;
- nickname может отсутствовать или быть пустым, `player.id` при этом остаётся валидным.

## 9. Ветки

Правила:

- `branch` из request сохраняется в `sdk_sessions.branch`;
- отсутствие `branch` эквивалентно production/master;
- события из staging должны сохранять `via_branch`;
- staging-события не должны попадать в глобальную статистику;
- ветка не заменяет `game_id` и не влияет на право пользователя запустить игру.

## 10. Безопасность

1. Сервер не доверяет client-supplied `game_id`.
2. Сервер не доверяет client-supplied `player_id`.
3. Sync невозможен без активного session token.
4. Невалидный token возвращает `401`.
5. Повторное использование ticket запрещено.
6. Все токены хранятся в БД только в виде hash.
7. В логах запрещено писать полный ticket и полный session token. Допустимы только prefix не длиннее 8 символов.
8. Endpoint не должен раскрывать, существует ли game_id чужой игры: единый ответ `INVALID_TICKET` для невалидных ticket.

## 11. Логирование и observability

Для каждой сессии логировать:

- создание session;
- `sdk_version`;
- `branch`;
- результат ticket validation без полного token;
- количество применённых и отклонённых sync-событий.

Не логировать:

- полный ticket;
- полный session token;
- полный Bearer token лаунчера.

## 12. Миграция БД

Если текущая схема уже содержит `sdk_tickets.game_id`, `sdk_tickets.user_id`, `sdk_sessions.game_id`, `sdk_sessions.user_id`, `sdk_sessions.branch`, отдельная миграция не требуется.

Если каких-то полей нет, добавить:

```sql
ALTER TABLE sdk_tickets ADD COLUMN game_id BIGINT NOT NULL;
ALTER TABLE sdk_tickets ADD COLUMN user_id BIGINT NOT NULL;
ALTER TABLE sdk_sessions ADD COLUMN game_id BIGINT NOT NULL;
ALTER TABLE sdk_sessions ADD COLUMN user_id BIGINT NOT NULL;
ALTER TABLE sdk_sessions ADD COLUMN branch TEXT NULL;
```

Точные типы должны соответствовать текущей схеме проекта.

Отдельное поле `player_id` в таблице не требуется: оно берётся из `sdk_sessions.user_id`.

## 13. Обратная совместимость

Спецификация сознательно не описывает legacy-режим.

Допустимая техническая совместимость без отдельного режима:

- новый response добавляет `game_id` и `player`, которые старый JSON-клиент может игнорировать;
- request старого клиента с `game_id` может обрабатываться тем же endpoint, но сервер должен игнорировать это поле.

Отдельных старых endpoints, fallback-маршрутов или особой логики для старой DLL не создавать.

## 14. Критерии приёмки

1. `/api/v1/sdk/session` успешно работает без `game_id` в request.
2. Ответ сессии содержит корректные `game_id` и `player.id`.
3. Попытка передать другой `game_id` в request не меняет игру сессии.
4. Два параллельных запроса с одним ticket создают не более одной сессии.
5. Session token привязан к правильным пользователю и игре.
6. `/sdk/sync` применяет события только в рамках session identity.
7. Событие для неизвестной ачивки возвращается в `rejected`, а весь batch не отклоняется.
8. Staging-события не попадают в глобальную статистику.
9. В логах отсутствуют полные ticket и token.
10. Все новые контрактные тесты проходят.

## 15. Тестовый план

### Contract tests

- valid ticket возвращает `game_id` и `player.id`;
- expired ticket возвращает `401 INVALID_TICKET`;
- used ticket возвращает `401 TICKET_USED`;
- отсутствующий ticket возвращает `400 INVALID_REQUEST`;
- request с чужим `game_id` не меняет server-side identity;
- две параллельные попытки использования одного ticket дают одну успешную сессию;
- revoked session отклоняет sync;
- staging branch сохраняется в session и событиях.

### Integration tests

- launcher создаёт ticket;
- SDK обменивает его на session без `game_id`;
- SDK вызывает `/achievements`, `/dlc`, `/sync`;
- sync двух разных пользователей одной игры создаёт независимые записи;
- sync одного пользователя для двух игр не смешивает ачивки.

## 16. Не входит в задачу серверного агента

- изменения DLL;
- изменения лаунчера;
- изменения SDK-приложения;
- импорт локальных кэшей SDK;
- новые endpoints для общей статистики или лидербордов;
- механизм античита для достижений.
