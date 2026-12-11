# Server Agent Spec — облачные сохранения (Cloud Saves) для GuildWyd

Статус: **спецификация для агента в репозитории серверной части; код не изменён**.

Версия документа: **0.1.0-draft**.

Дата: **2026-12-11**.

Связанные документы: `game-sdk-cloud-saves-spec.md` (DLL), `launcher-cloud-saves-spec.md` (desktop), `dev-sdk-cloud-saves-spec.md` (SDK разработчика), `server-auto-init.md` (сессии).

## 1. Цель

Игрок запускает игру на любом ПК и получает свои сохранения. Синхронизацию
выполняет in-game SDK (DLL) внутри процесса игры: скачивает новые файлы при
старте сессии и заливает изменённые по ходу игры и при завершении.

Сервер — хранилище манифестов и выдающая сторона presigned URL. Файлы летят
напрямую между клиентом и S3, PHP трафик файлов не проксирует.

Синхронизация работает только в рамках активной SDK-сессии:
`(user_id, game_id)` всегда берутся из session token (`gw.session`),
client-supplied значения игнорируются — как и во всех `/api/v1/sdk/*`.

## 2. Основные принципы

1. Состав синхронизируемых файлов определяет разработчик игры через
   `games.save_config` (корни + паттерны). Нет конфига — фича выключена.
2. Сервер не хранит и не принимает `game_id`/`user_id` из тела запросов.
3. Файлы хранятся в S3 по ключу `saves/{user_id}/{game_id}/{relative_path}`.
   Сервер выдаёт только presigned URL.
4. Манифест — в БД, ревизия атомарно инкрементируется на каждый коммит.
   Коммит — единственная операция, меняющая «истинное» состояние.
5. Оптимистичная конкуренция: коммит с устаревшей ревизией → `409`, клиент
   перечитывает манифест и повторяет.
6. Лимиты: на файл — из `save_config`, суммарно на `(user, game)` — константа
   сервера `CLOUD_SAVES_MAX_TOTAL_BYTES` (по умолчанию 250 МБ).
7. Сервер никогда не доверяет путям из запроса: валидация против паттернов
   конфига + жёсткий deny-list опасных расширений.

## 3. Модель данных

### 3.1. `games.save_config` (JSON, nullable)

```json
{
  "enabled": true,
  "roots": [
    {
      "root": "SAVED_GAMES",
      "path": "MyGame",
      "patterns": ["**/*.sav", "**/*.json"],
      "recursive": true
    }
  ],
  "max_file_bytes": 104857600
}
```

- `root` — макрос из белого списка: `USERPROFILE`, `APPDATA`,
  `LOCALAPPDATA`, `DOCUMENTS`, `SAVED_GAMES`, `PUBLIC`, `INSTALL_DIR`;
- `path` — относительный подкаталог внутри корня, без `..`, ≤ 128 символов;
- `patterns` — glob-паттерны (≤ 32 на корень), пустой массив = `**/*`;
- `max_file_bytes` — ≤ 512 МБ, по умолчанию 100 МБ;
- до 8 корней.

### 3.2. Таблица `cloud_save_files`

```sql
CREATE TABLE public.cloud_save_files (
    id          BIGSERIAL PRIMARY KEY,
    user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    game_id     BIGINT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,             -- относительный путь внутри корня
    sha256      CHAR(64) NOT NULL,
    size_bytes  BIGINT NOT NULL,
    s3_key      TEXT NOT NULL,             -- saves/{user_id}/{game_id}/{path}
    mtime       TIMESTAMPTZ NULL,          -- mtime файла на клиенте
    device_id   TEXT NULL,                 -- для UI «с какого ПК»
    created_at  TIMESTAMPTZ DEFAULT now(),
    updated_at  TIMESTAMPTZ DEFAULT now(),
    UNIQUE (user_id, game_id, path)
);
```

### 3.3. Таблица `cloud_save_revisions`

Одна строка на `(user_id, game_id)` — счётчик коммитов:

```sql
CREATE TABLE public.cloud_save_revisions (
    id          BIGSERIAL PRIMARY KEY,
    user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    game_id     BIGINT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    revision    BIGINT NOT NULL DEFAULT 0,
    updated_at  TIMESTAMPTZ DEFAULT now(),
    UNIQUE (user_id, game_id)
);
```

Ревизия не монотонна по времени между устройствами и не используется как
timestamp — только для оптимистичной блокировки.

## 4. Endpoint'ы SDK (session token)

Все под `gw.session` + `throttle:sdk`. Идентичность — только из сессии.

### 4.1. `GET /api/v1/sdk/saves/config`

```json
{
  "enabled": true,
  "roots": [ { "root": "SAVED_GAMES", "path": "MyGame", "patterns": ["**/*.sav"], "recursive": true } ],
  "max_file_bytes": 104857600,
  "max_total_bytes": 262144000
}
```

Нет `save_config` или `enabled: false` → `404 SAVES_DISABLED` (не ошибка
сети — SDK просто не поднимает синк).

### 4.2. `GET /api/v1/sdk/saves/manifest`

```json
{
  "revision": 7,
  "files": [
    { "path": "slot1/save.sav", "sha256": "ab12...", "size_bytes": 48213,
      "mtime": "2026-12-10T21:00:00Z", "device_id": "PC-HOME" }
  ]
}
```

### 4.3. `POST /api/v1/sdk/saves/upload-urls`

Request:

```json
{ "files": [ { "path": "slot1/save.sav", "sha256": "ab12...", "size_bytes": 48213 } ] }
```

Проверки до выдачи URL:

- каждый `path` валиден (§8) и матчится хотя бы одному паттерну конфига;
- `size_bytes` ≤ `max_file_bytes` из конфига → иначе файл в `rejected`;
- суммарный объём (новые + уже хранящиеся) ≤ лимита → `413 QUOTA_EXCEEDED`;
- ≤ 1000 файлов за вызов.

Response:

```json
{
  "uploads": [
    { "path": "slot1/save.sav", "url": "https://s3.../saves/1001/27/slot1/save.sav?X-Amz-...",
      "method": "PUT", "expires_in": 3600 }
  ],
  "rejected": [ { "index": 1, "error": "FILE_TOO_LARGE" } ]
}
```

### 4.4. `POST /api/v1/sdk/saves/commit`

Request:

```json
{
  "expected_revision": 7,
  "device_id": "PC-HOME",
  "files": [
    { "path": "slot1/save.sav", "sha256": "ab12...", "size_bytes": 48213,
      "mtime": "2026-12-11T18:00:00Z" }
  ],
  "deleted": [ "slot2/old.sav" ]
}
```

- В транзакции: проверить `revision == expected_revision` → иначе
  `409 REVISION_CONFLICT` с `{ "current_revision": N }`;
- для каждого файла из `files` — `HEAD` на S3-объект, сверка `sha256`
  с фактическим checksum → расхождение → `422 CHECKSUM_MISMATCH` (файл
  значит недолился; клиент перезапрашивает upload-url);
- upsert в `cloud_save_files`, удалить `deleted`, инкремент ревизии —
  всё в одной транзакции.

Response: `200 { "revision": 8 }`.

### 4.5. `GET /api/v1/sdk/saves/download-urls?paths=...`

- `paths` — необязательный повторяющийся параметр; без него — все файлы
  манифеста;
- возвращает presigned GET по 3600 сек:

```json
{ "downloads": [ { "path": "slot1/save.sav", "url": "https://s3...?X-Amz-...",
                   "sha256": "ab12...", "size_bytes": 48213, "expires_in": 3600 } ] }
```

### 4.6. Ошибки

| HTTP | Код | Значение |
|---|---|---|
| 400 | `INVALID_REQUEST` | Битое тело запроса |
| 401 | `INVALID_SESSION` | Нет/невалидная сессия (middleware) |
| 404 | `SAVES_DISABLED` | У игры нет save_config или он выключен |
| 409 | `REVISION_CONFLICT` | Устаревшая ревизия в commit |
| 413 | `QUOTA_EXCEEDED` | Суммарный лимит на (user, game) |
| 422 | `VALIDATION_FAILED` | Путь не прошёл валидацию/не матчит паттерны |
| 422 | `CHECKSUM_MISMATCH` | Объект в S3 не совпал с заявленным sha256 |
| 500 | `INTERNAL_ERROR` | Внутренняя ошибка |

## 5. Endpoint для разработчика (настройка)

Для SDK GUI разработчика (dev token):

```
GET /api/v1/developer/games/{game_id}/save-config
PUT /api/v1/developer/games/{game_id}/save-config
```

PUT принимает JSON §3.1 целиком, валидирует по §3.1 (белый список макросов,
лимиты, glob-синтаксис), ошибки → `422` с перечнем полей. Изменение конфига
не трогает уже загруженные файлы.

## 6. S3

- Ключ: `saves/{user_id}/{game_id}/{path}` (path — валидированный относительный).
- PUT — presigned с `checksumSha256B64` (метод уже есть в
  `S3StorageService::presignedUploadUrl`): S3 сам отвергнет битую заливку.
- Сироты (залито, но не закоммичено) не вредны: janitor-команда
  `saves:purge-orphans` (периодическая, по списку S3 минус манифест) —
  опционально, может быть отдельной задачей.
- История версий в v1 не хранится: overwrite по месту. Восстановление —
  фаза 2 (не входит).

## 7. Безопасность

1. Идентичность только из session token.
2. Валидация `path`: нормализация слешей; запрет `..`, дисков (`C:`),
   UNC (`\\`), ведущего `/`, NUL; длина ≤ 256; расширения deny-list:
   `exe, dll, bat, cmd, ps1, com, msi, scr, js, vbs, lnk`.
3. `path` обязан матчиться хотя бы одному паттерну из `save_config`
   (matters glob в обе стороны — файлы вне паттернов не принимаются).
4. Quota проверяется на upload-urls и повторно на commit.
5. Логи: только path и sha256-prefix, без содержимого и без presigned URL.

## 8. Логирование и observability

Логировать: количество файлов и суммарный объём на commit, rejected-файлы
upload-urls, `REVISION_CONFLICT` (с device_id), `QUOTA_EXCEEDED`.
Не логировать: presigned URL, содержимое файлов.

## 9. Критерии приёмки

1. `GET /sdk/saves/config` без конфига → `404 SAVES_DISABLED`.
2. Полный цикл upload-urls → PUT → commit создаёт строки
   `cloud_save_files` и поднимает ревизию.
3. Commit с устаревшей ревизией → `409` с `current_revision`.
4. Путь с `..`, `.exe` или вне паттернов → `422`.
5. Файл больше `max_file_bytes` → rejected, остальные выдаются.
6. Суммарный объём сверх лимита → `413`.
7. Checksum при коммите сверяется с S3.
8. Все endpoint'ы игнорируют client-supplied `game_id`/`user_id`.
9. Staging-сессии синхронизируют сейвы в тот же namespace (это допустимо:
   сейвы — личные данные игрока, не статистика).
10. Все новые контрактные тесты проходят.

## 10. Тестовый план

### Contract tests

- config: есть/нет/disabled;
- manifest пуст для нового игрока (`revision: 0, files: []`);
- upload-urls: валидация путей, лимиты, rejected per-file;
- commit: успех, REVISION_CONFLICT, CHECKSUM_MISMATCH (мок S3),
  удаления через `deleted`;
- download-urls: только свои файлы;
- идентичность из сессии: чужой game_id в теле игнорируется.

### Integration tests

- два «устройства» (два клиента, один user): второй коммитит → первый
  получает 409 → перечитывает манифест → докачивает;
- файлы одного пользователя недоступны другому (presigned выдаются только
  под своим user_id).

## 11. Не входит в задачу

- история версий и откат сохранений (фаза 2);
- периодический janitor сирот S3;
- UI на сайте для просмотра сейвов;
- изменения DLL/лаунчера/SDK GUI (смежные спеки);
- shared saves (общие сейвы между пользователями).
