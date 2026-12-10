# GuildWyd Game SDK — спецификация (сервер Market2 + контракт библиотеки)

> ⚠️ **Статус:** разделы §1 (авторизация/инициализация) и §5 (C ABI) устарели.
> Актуальный контракт auto-init (без `game_id` у игры) описан в
> [game-sdk-auto-init-spec.md](game-sdk-auto-init-spec.md) — он заменяет эти разделы
> начиная с DLL 0.4.0. Разделы про ачивки, DLC, синк и модель данных остаются в силе.

In-game SDK: библиотека, которую разработчик линкует в игру.
Первый этап (MVP): **сессия игрока, проверка DLC, ачивки**. Облачные сейвы и
лидерборды — следующие этапы, заложены в модель, но здесь не расписаны.

Аналог: GOG GALAXY SDK / Steamworks. Ключевые принципы:

1. **Игра работает без платформы.** Нет лаунчера, нет сети, сервер лежит —
   игра всё равно запускается и играется. SDK молча уходит в офлайн-режим.
2. **Офлайн-first.** Все события (ачивки, статистика) при недоступности сети
   пишутся в локальный кэш и досинхронизируются позже. Ничего не теряется.
3. **Никакого DRM.** SDK не проверяет лицензию и не блокирует запуск.
   Единственное исключение — `IsDlcInstalled` отвечает на вопрос игры
   «какой контент открывать», но при недоступности платформы возвращает
   последнее известное состояние из кэша, а не «запретить всё».

---

## 1. Авторизация: launcher ticket → session

Проблема: игра должна знать, КТО играет, не спрашивая логин/пароль.
Решение (как у Steam/GOG): лаунчер передаёт игре короткоживущий ticket.

### 1.1. Выдача ticket (сторона лаунчера guildwyd-desktop)

```
POST /api/v1/client/sdk-ticket
Authorization: Bearer <user token лаунчера>
{ "game_id": 27 }

→ 200 { "ticket": "gw_tk_9f2c...", "expires_in": 120 }
```

- Ticket одноразовый, TTL ≤ 120 сек, привязан к (user_id, game_id).
- Лаунчер запрашивает ticket при запуске игры и передаёт процессу через
  переменную окружения **`GW_SESSION_TICKET`** + `GW_GAME_ID`.
- Запуск не через лаунчер → переменных нет → `GW_Init` = офлайн-режим.

### 1.2. Обмен ticket на сессию (вызывает игра через SDK)

```
POST /api/v1/sdk/session
{ "ticket": "gw_tk_9f2c...", "game_id": 27, "sdk_version": "0.1.0" }

→ 200 {
    "session_token": "gw_st_7ab1...",
    "expires_in": 86400,
    "player": { "id": 1001, "nickname": "Thong" },
    "features": { "achievements": true, "dlc": true }
  }
```

Ошибки: 401 `INVALID_TICKET` (просрочен/уже использован/чужая игра).

- `session_token` — Bearer для всех `/api/v1/sdk/*` вызовов. TTL 24 ч,
  SDK продлевает молча: повторный `POST /api/v1/sdk/session/refresh`
  с тем же токеном → новый токен (rotation).
- Токен привязан к (user, game) — чужую игру с ним не обслужить.

### 1.3. Ветки и «проверь как игрок»

Лаунчер при запуске staging-билда (разработчик тестирует свою игру)
добавляет `GW_BRANCH=staging`. SDK передаёт ветку в `sdk/session`,
сервер логирует сессию как тестовую — статистика ачивок с staging-сессий
**не идёт** в глобальные проценты (см. §3.4).

---

## 2. Проверка DLC

```
GET /api/v1/sdk/dlc
Authorization: Bearer <session_token>

→ 200 { "installed": [ { "dlc_id": 5, "version": "1.1.0" } ] }
```

- «Installed» = DLC куплен И билд DLC физически стоит (по данным лаунчера
  при выдаче ticket — лаунчер передаёт список установленных DLC в ticket).
  Дешёвая альтернатива MVP: сервер возвращает просто купленные DLC
  (`owned`), а SDK отдельно мерджит с локальным манифестом `.game-dlc.json`,
  который пишет лаунчер при установке. **Для MVP берём: owned + манифест.**
- Кэш: SDK сохраняет последний ответ; в офлайне отдаёт его.

---

## 3. Ачивки

### 3.1. Определения (сторона разработчика — дев-токен, из SDK GUI/CLI)

```
POST   /api/v1/developer/games/{game_id}/achievements
GET    /api/v1/developer/games/{game_id}/achievements
PATCH  /api/v1/developer/games/{game_id}/achievements/{ach_id}
DELETE /api/v1/developer/games/{game_id}/achievements/{ach_id}

POST body:
{
  "api_name": "first_blood",        // машинный id, unique per game, [a-z0-9_]{1,64}
  "title": "Первая кровь",
  "description": "Убейте первого врага",
  "icon_achievement_media_id": 7,   // иконка через POST .../achievements/icon
  "hidden": false,                  // скрытая ачивка
  "max_progress": null              // null = бинарная; число = прогрессная (0..N)
}
```

**Загрузка иконки ачивки:**
```
POST /api/v1/developer/games/{game_id}/achievements/icon
Content-Type: multipart/form-data
Поле: icon (один файл: png/jpg/jpeg/gif/webp/avif/ico, ≤ 10 МБ)

→ 201 { "success": true, "icon_achievement_media_id": 7, "icon_url": "..." }
```

- Удаление запрещено, если ачивку уже получил хотя бы один игрок → 409
  `ACHIEVEMENT_IN_USE` (только `hidden=true` или редактирование текстов).
- `api_name` immutable после создания.

### 3.2. Определения (сторона игры — session token)

```
GET /api/v1/sdk/achievements
→ 200 { "achievements": [ {api_name, title, description, icon_url, hidden, max_progress} ] }
```

Игра кэширует определения на диск (для офлайн-тостов: показать иконку/имя
без сети). `hidden`-ачивки в ответе есть, но с `hidden: true` — игра сама
решает, не светить их в своём UI до разблокировки.

### 3.3. Разблокировка / прогресс (игра → сервер)

```
POST /api/v1/sdk/achievements/unlock
{ "api_name": "first_blood", "unlocked_at": "2026-11-29T21:40:00Z" }

POST /api/v1/sdk/achievements/progress
{ "api_name": "kill_100", "progress": 42 }
```

- **Идемпотентно**: повторный unlock той же ачивки → 200 (не ошибка),
  `already_unlocked: true`. Это критично для офлайн-синка с ретраями.
- Прогрессная ачивка разблокируется сервером автоматически при
  `progress >= max_progress`. Клиент шлёт только приросты; сервер хранит max.
- `unlocked_at` клиентский — сервер принимает, но не даёт «задним числом»
  старше первой сессии игрока (анти-чит-lite; полноценный античит не цель).

### 3.4. Прогресс игрока и глобальная статистика

```
GET /api/v1/sdk/achievements/me
→ 200 { "unlocked": [ { "api_name": "first_blood", "unlocked_at": "..." } ],
        "progress":  [ { "api_name": "kill_100", "progress": 42 } ] }

GET /api/v1/sdk/achievements/stats        // публичные проценты
→ 200 { "stats": [ { "api_name": "first_blood", "unlock_pct": 61.3 } ] }
```

- В `unlock_pct` не учитываются staging-сессии (разработчики-тестеры) и
  аккаунты с `is_tester`/модерацией.
- Эти же данные показывает страница игры и кабинет игрока на сайте
  (фронт market2, отдельная задача).

### 3.5. Офлайн-синк (batch)

```
POST /api/v1/sdk/sync
{ "events": [
    { "type": "unlock",   "api_name": "first_blood", "unlocked_at": "..." },
    { "type": "progress", "api_name": "kill_100", "progress": 42, "at": "..." }
  ] }
→ 200 { "applied": 2, "rejected": [] }
```

- SDK вызывает при: появлении сети, `GW_Init` с непустым кэшем, раз в N мин.
- Сервер применяет события в порядке массива, идемпотентно (§3.3).
  Частичный отказ не роняет весь батч — per-event результат в `rejected`.

---

## 4. Модель данных (сервер)

```sql
sdk_tickets(id, user_id, game_id, ticket_hash, expires_at, used_at,
            installed_dlc_ids JSONB, branch TEXT)

sdk_sessions(id, user_id, game_id, token_hash, branch TEXT,
             created_at, expires_at, revoked_at)

achievements(id, game_id, api_name, title, description,
             icon_achievement_media_id NULL REFERENCES achievement_media(id),
             hidden BOOL, max_progress INT NULL,
             created_at, updated_at,
             UNIQUE(game_id, api_name))

achievement_media(id, game_id, url, created_at, updated_at)  -- иконки ачивок

player_achievements(user_id, game_id, achievement_id,
                    progress INT NOT NULL DEFAULT 0,
                    unlocked_at TIMESTAMPTZ NULL,
                    via_branch TEXT NULL,          -- 'staging' не идёт в stats
                    PRIMARY KEY(user_id, achievement_id))
```

Денормализованный счётчик для stats: `achievement_unlock_stats(achievement_id,
unlock_count)` — инкремент при первом unlock, или периодический пересчёт.

---

## 5. Контракт клиентской библиотеки (C ABI, crate `game-sdk`)

Минимальный набор MVP:

```c
// Жизненный цикл
GW_Result  GW_Init(uint64_t game_id);            // читает GW_SESSION_TICKET/GW_GAME_ID
void       GW_Shutdown(void);                    // flush кэша, остановка фон-потока
void       GW_Tick(void);                        // вызывать раз в кадр/сек: колбэки, синк
GW_State   GW_GetState(void);                    // Offline | Online | NoLauncher

// DLC
bool       GW_IsDlcInstalled(uint64_t dlc_id);

// Ачивки
GW_Result  GW_UnlockAchievement(const char* api_name);
GW_Result  GW_SetAchievementProgress(const char* api_name, uint32_t progress);

// Колбэк для тостов игры (регистрируется до GW_Init)
void       GW_SetAchievementCallback(GW_AchievementCb cb, void* user);
// void cb(const char* api_name, const char* title, const char* icon_path, void* user)
```

- Все вызовы неблокирующие: кладут событие во внутреннюю очередь,
  сеть — в фоновом потоке. Колбэки — только из `GW_Tick` (поток игры).
- Кэш: `%APPDATA%/GuildWyd/game-sdk/<game_id>/` (Windows) —
  определения ачивок, очередь событий, последний ответ DLC.
- Обёртка Unity (C#): `GuildWyd.Init(appId)`, `GuildWyd.Achievements.Unlock(id)` —
  P/Invoke поверх этого же ABI. Пишется после стабилизации C API.

---

## 6. Что НЕ входит в MVP (следующие этапы)

- Облачные сейвы (S3 уже есть; `POST /sdk/saves`, конфликты по mtime).
- Лидерборды (`/sdk/leaderboards`: submit-score, get-top-N, around-me).
- Оверлей/платформенные тосты (инжекция в процесс — отдельный большой проект).
- Друзья, чат, мультиплеер-лобби.
- Античит/серверная валидация ачивок (server-authoritative unlock) — для
  соревновательных игр, по запросу.

## 7. Зависимости от других частей

- **Лаунчер (guildwyd-desktop):** запрос ticket (§1.1), передача
  `GW_SESSION_TICKET`/`GW_GAME_ID`/`GW_BRANCH` в процесс игры, запись
  `.game-dlc.json` при установке DLC.
- **SDK GUI (репозиторий guildwyd-sdk):** экран «Ачивки» — CRUD определений (§3.1),
  загрузка иконок. CLI: `guildwyd-cli achievements list|create`.
- **Сайт:** страница ачивок игры (определения + % получивших), вкладка
  в кабинете игрока.

## 8. Версионирование и деприкейт (совместимость)

Библиотека версионируется независимо от приложения SDK, лаунчера и сервера —
своё semver, свои теги `v*`, свои релизы. Единственный контракт совместимости —
серверное API `/api/v1/sdk/`. Полная матрица: [compatibility-matrix.md](compatibility-matrix.md).

Правила:

- **API версионируется в URL.** Ломающие изменения протокола — только в новой
  версии `/api/v2/`; `v1` продолжает обслуживаться, пока в `sdk_sessions.sdk_version`
  есть живые версии DLL.
- **DLL сообщает версию** в `POST /api/v1/sdk/session` полем `sdk_version`
  (значение `CARGO_PKG_VERSION` на этапе сборки). Сервер использует его для
  статистики парка и деприкейта, не для отказа в обслуживании.
- **Мягкий деприкейт:** `sdk_version` старше минимально рекомендуемой → только
  метрика/лог, без отказа.
- **Жёсткий деприкейт** (только за критические проблемы): ответ
  `426 UPGRADE_REQUIRED`, SDK уходит в `Offline`, игра работает без платформенных
  функций. Объявляется заранее в changelog сервера.
- **C ABI стабилен:** функции только добавляются; сигнатуры существующих не
  меняются. Игра на DLL 0.2.x работает с любыми будущими версиями сервера и
  лаунчера.
