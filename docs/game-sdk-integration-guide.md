# Game SDK — гайд по импорту в игру

**Для кого:** разработчик игры (или агент, который делает интеграцию).
**Что даёт:** ачивки и проверка DLC внутри игры, через платформу GuildWyd.
**Что НЕ нужно:** SDK не проверяет лицензию, не блокирует запуск и не требует сети —
без лаунчера/интернета игра работает как обычно, события копятся на диске.

---

## 1. Что взять из репозитория

Скачайте zip из [Releases](https://github.com/Tholgar31/Guildwyd_library/releases) — там оба файла.
Или возьмите из репозитория напрямую:

| Файл | Откуда | Куда в проекте игры |
|---|---|---|
| `gw_sdk.h` | корень этого репозитория | рядом с исходниками, подключить как обычный заголовок |
| `guildwyd_game_sdk.dll` | архив в Releases | рядом с exe игры (Windows x64) |

Собрать самому (если нет готовых файлов):

```bash
cargo build --release
# → target/release/guildwyd_game_sdk.dll
```

Требования к игре: Windows x64, MSVC-совместимый тулчейн. DLL самодостаточна
(статические зависимости, кроме системных), C++ Redistributable не нужен.

**Важно про имя:** DLL называется `guildwyd_game_sdk.dll` (не `gw_sdk.dll`, как в
комментарии Cargo.toml). Если переименовываете — правьте путь загрузки, ABI не зависит
от имени файла.

---

## 2. Два способа подключить

### 2.1. Динамическая загрузка (рекомендуется, ничего не надо линковать)

В комплекте нет `.lib`-импорт-библиотеки, поэтому для C/C++ самый простой путь —
`LoadLibrary` + `GetProcAddress`. Готовый пример: `c_import_test.c`
в корне этого репозитория (собирается `cl c_import_test.c`, проверено на MSVC 2022).

```c
#include <windows.h>
#include "gw_sdk.h"

typedef enum GW_Result (__cdecl *pfn_Init)(uint64_t);
typedef void  (__cdecl *pfn_Shutdown)(void);
typedef void  (__cdecl *pfn_Tick)(void);
typedef enum GW_State (__cdecl *pfn_GetState)(void);
typedef bool  (__cdecl *pfn_IsDlc)(uint64_t);
typedef enum GW_Result (__cdecl *pfn_Unlock)(const char*);
typedef enum GW_Result (__cdecl *pfn_Progress)(const char*, uint32_t);
typedef void  (__cdecl *pfn_SetCb)(GW_AchievementCb, void*);
```

Имена экспортов (все 8, `__cdecl`, x64 — соглашение не влияет):

```
GW_Init  GW_Shutdown  GW_Tick  GW_GetState
GW_IsDlcInstalled  GW_UnlockAchievement  GW_SetAchievementProgress  GW_SetAchievementCallback
```

### 2.2. Статическая линковка через импорт-библиотеку

Если хочется вызывать напрямую, сгенерируйте `.lib` из `.def` (MSVC):

```
LIBRARY guildwyd_game_sdk
EXPORTS
    GW_Init
    GW_Shutdown
    GW_Tick
    GW_GetState
    GW_IsDlcInstalled
    GW_UnlockAchievement
    GW_SetAchievementProgress
    GW_SetAchievementCallback
```

```
lib /def:gw_sdk.def /out:gw_sdk.lib /machine:x64
```

и прилинкуйте `gw_sdk.lib`, а DLL положите рядом с exe.

---

## 3. Жизненный цикл (порядок обязателен)

```c
// 1. старт игры, один раз за процесс
GW_SetAchievementCallback(on_unlock, NULL);   // можно до Init
GW_Result r = GW_Init(0);                     // 0 = id игры придёт от лаунчера (GW_GAME_ID)
// r != GW_RESULT_OK → SDK недоступен, игра продолжается как обычно

// 2. каждый кадр или хотя бы раз в секунду, на потоке игры
GW_Tick();

// 3. по игровым событиям — неблокирующе, можно звать откуда угодно
GW_UnlockAchievement("first_blood");
GW_SetAchievementProgress("kill_100", 42);

// 4. проверка DLC — читает кэш, в офлайне отдаёт последнее известное
bool owned = GW_IsDlcInstalled(5);

// 5. выход из игры
GW_Shutdown();
```

Правила:

- `GW_Init` — **один раз за процесс**; после `GW_Shutdown` повторный `Init` в текущей
  версии не поднимает SDK (известное ограничение, не считать переинициализацией).
- `GW_Tick` — только с одного потока (поток игры). Колбэки приходят внутри `GW_Tick`.
- Все остальные функции потокобезопасны, сеть уходит в фоновый поток, игра не блокируется.
- `game_id` обязательно > 0; иначе `GW_RESULT_INVALID_ARGUMENT` (если не задан
  env `GW_GAME_ID`).

### 3.1. Откуда взять game_id (на этапе разработки его обычно ещё нет)

Игру интегрируют задолго до того, как она заведена в каталоге, поэтому **хардкодить id
не нужно**. `GW_Init` берёт его по правилу:

```
game_id = (аргумент != 0) ? аргумент : GW_GAME_ID из окружения
если оба пусты → GW_RESULT_INVALID_ARGUMENT, SDK остаётся выключенным
```

Лаунчер всегда выставляет `GW_GAME_ID` перед запуском игры, поэтому в игре достаточно:

```c
GW_Init(0);   // id придёт от лаунчера — это основной режим для сборки «для игроков»
```

Что это значит на практике:

| Ситуация | Что писать в `GW_Init` |
|---|---|
| Сборка для игроков (запуск из лаунчера) | `0` — id даёт лаунчер |
| Локальная отладка без лаунчера | `0` + `GW_GAME_ID=<id>` в окружении, либо явный `<id>` |
| Игры ещё нет в платформе | `0`; `GW_Init` вернёт `INVALID_ARGUMENT`, SDK выключен, игра работает |
| Отдельный запуск «просто exe» у игрока | `0`; SDK в `NoLauncher`, игра работает |

⚠️ Не вписывайте id «намертво», если игра может запускаться и из лаунчера: сессия
привязана к паре (игрок, игра) из ticket. Если переданный id не совпадёт с тем, для
которого выдан ticket, сервер ответит `401 INVALID_TICKET` и SDK уйдёт в `Offline`.

Где взять id, когда он всё-таки нужен (отладка, сборочные скрипты, CI): игра создаётся
в кабинете разработчика / SDK GUI («Создать игру», `POST /api/v1/developer/games/create`),
id возвращается сразу — статус модерации на это не влияет. Этот же id нужен для загрузки
билдов и для создания ачивок (`api_name` живут внутри игры).

Кэш SDK лежит в `%APPDATA%\GuildWyd\game-sdk\<game_id>\`, поэтому при `Init(0)` без
лаунчера (id неизвестен) кэша нет и создавать его некуда — ещё одна причина, почему
основной режим игры — запуск через лаунчер.

---

## 4. Откуда берётся «кто играет»

Игра не спрашивает логин. Лаунчер платформы перед запуском кладёт в окружение процесса:

| Переменная | Значение |
|---|---|
| `GW_SESSION_TICKET` | одноразовый ticket (живёт 120 с) |
| `GW_GAME_ID` | id игры |
| `GW_BRANCH` | `master` / `staging` / `beta` (необязательно) |
| `GW_API_URL` | origin API, по умолчанию `https://guildwyd.ru` |

Если переменных нет (игру запустили напрямую, без лаунчера) — SDK в состоянии
`GW_STATE_NO_LAUNCHER`, ачивки не отправляются. Это нормальный режим, не ошибка.

Для ручного теста переменные можно выставить самому:

```powershell
$env:GW_SESSION_TICKET="gw_tk_..."
$env:GW_GAME_ID="27"
$env:GW_API_URL="https://guildwyd.ru"
demo_game.exe 27
```

⚠️ `GW_API_URL` — **только origin**, без `/api` и `/api/v1` (SDK сам добавляет путь).

---

## 5. Состояния

| `GW_State` | Значение | Что делать игре |
|---|---|---|
| `GW_STATE_UNINITIALIZED` (0) | `GW_Init` не вызывался | — |
| `GW_STATE_NO_LAUNCHER` (1) | нет ticket, запуск без лаунчера | играть, ачивки не уйдут |
| `GW_STATE_OFFLINE` (2) | сессия не поднялась (сеть/сервер) | играть, события копятся |
| `GW_STATE_ONLINE` (3) | сессия активна, синк идёт | ничего |

Если нужно показать игроку «ачивки недоступны» — смотрите на `GW_GetState()`, но
геймплей от него зависеть не должен.

---

## 6. Колбэк ачивки (тост)

```c
static void __cdecl on_unlock(const char *api_name, const char *title,
                              const char *icon_path, void *user) {
    // строки валидны ТОЛЬКО внутри вызова — скопируйте, если нужны дольше
    printf("achievement: %s (%s)\n", api_name, title);   // UTF-8
}
```

- Вызывается только из `GW_Tick`, на потоке игры — можно сразу трогать UI.
- `title` — UTF-8 (русский текст); `icon_path` в текущей версии всегда пустой —
  иконку для тоста берите из своего UI-ассета по `api_name`.
- Колбэк приходит и для разблокировок, случившихся в офлайне, — после того как
  очередь уедет на сервер (может быть при следующем запуске игры).

---

## 7. Семантика ачивок (важно для баланса)

- `GW_UnlockAchievement(api_name)` — идемпотентно: повторная выдача не ошибка и не
  дублирует счётчики. `api_name` должен **точно** совпадать с созданным в SDK GUI
  (`[a-z0-9_]{1,64}`); иначе сервер ответит `404 UNKNOWN_ACHIEVEMENT`, событие будет
  отброшено (и молча потеряно — очередь чистится по 2xx).
- `GW_SetAchievementProgress(api_name, value)` — **абсолютное значение**, не прирост.
  Сервер хранит максимум: `42`, потом `30` не понизит прогресс. Значение больше
  `max_progress` обрезается; при достижении цели ачивка разблокируется сервером.
- Прогресс для бинарной ачивки (без `max_progress`) сервер отклонит
  (`400 NOT_PROGRESSIVE`) — это ошибка интеграции, а не игрока.
- Время разблокировки: сервер не даёт «задним числом» раньше первой сессии игрока —
  подкрутка системных часов ничего не даёт и не осуждается отдельно.

---

## 8. Офлайн и очередь

- События пишутся в `%APPDATA%\GuildWyd\game-sdk\<game_id>\events.jsonl` с `fsync`
  до возврата из `GW_UnlockAchievement` — краш игры событие не теряет.
- Отправка: при старте, каждые 60 секунд и сразу после `GW_UnlockAchievement`
  (в фоне).
- Сессия кэшируется (`session`), поэтому повторные запуски не требуют ticket, пока
  токен жив (24 ч).
- Кэш общий для всех запусков игры у этого пользователя; чистится удалением папки.

---

## 9. Unity (C#)

```csharp
using System;
using System.Runtime.InteropServices;

public static class GuildWyd {
    const string Dll = "guildwyd_game_sdk";   // файл guildwyd_game_sdk.dll рядом с exe

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate void AchievementCb(IntPtr apiName, IntPtr title, IntPtr iconPath, IntPtr user);

    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern int GW_Init(ulong gameId);
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern void GW_Shutdown();
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern void GW_Tick();
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern int GW_GetState();
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern bool GW_IsDlcInstalled(ulong dlcId);
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern int GW_UnlockAchievement([MarshalAs(UnmanagedType.LPUTF8Str)] string apiName);
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern int GW_SetAchievementProgress([MarshalAs(UnmanagedType.LPUTF8Str)] string apiName, uint progress);
    [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
    static extern void GW_SetAchievementCallback(AchievementCb cb, IntPtr user);

    // делегат обязан жить в статическом поле, иначе GC соберёт его до вызова из native
    static AchievementCb _cb;

    public static void Init(ulong gameId) {
        _cb = (a, t, i, u) => {
            string api = Marshal.PtrToStringUTF8(a);
            string title = Marshal.PtrToStringUTF8(t);
            // показать тост
        };
        GW_SetAchievementCallback(_cb, IntPtr.Zero);
        GW_Init(gameId);
    }

    public static void Update() => GW_Tick();
}
```

- `Update()` — раз в кадр или по таймеру.
- Строки — UTF-8 (`PtrToStringUTF8`), не `PtrToStringAnsi`.
- Unity ищет DLL рядом с exe и в `Assets/Plugins/x86_64` (для редактора — `Assets/Plugins`).

---

## 10. Unreal Engine (C++)

- `GetDllHandle` + `GetProcAddress`, либо статическая линковка через `.lib` (§2.2).
- DLL класть в `Binaries/Win64/`, `gw_sdk.h` — в `Source/<Module>/Public/`.
- `GW_Tick()` вызывать из `Tick`, `GW_Init` — из `GameInstance::Init` (один раз).
- Тосты показывать через `FSlateNotificationManager`/свой HUD-виджет.

---

## 11. Проверка интеграции

| Шаг | Ожидание |
|---|---|
| Игра без лаунчера | `GW_GetState()` = `NoLauncher`, игра играется |
| Ачивка без сети | `GW_UnlockAchievement` вернул `OK`, событие в `events.jsonl` |
| Появилась сеть/перезапуск | лишние события уехали, колбэк сработал |
| С лаунчером | `GW_GetState()` = `Online` в течение пары секунд после старта |
| Повторная выдача той же ачивки | второго тоста нет, в БД одна запись |
| Выключить сеть через 2 минуты | игра не виснет, `state` = `Offline` |

Автотест без игры: `examples/demo_game.rs` (в этом репозитории).

---

## 12. Если что-то не работает

| Симптом | Причина |
|---|---|
| `GW_STATE_NO_LAUNCHER` при запуске из лаунчера | лаунчер не прокинул `GW_SESSION_TICKET`/`GW_GAME_ID` |
| `GW_STATE_OFFLINE` всегда | нет TLS в сборке DLL (нужна 0.2.6+), неверный `GW_API_URL` (с `/api`), сервер недоступен, токен игры не выдан |
| `GW_Init` → `INVALID_ARGUMENT` | `game_id = 0` и нет `GW_GAME_ID` в окружении |
| `GW_Init` → `INTERNAL_ERROR` | нет прав на запись в `%APPDATA%\GuildWyd\game-sdk` |
| ачивка не появляется, ошибок нет | `api_name` не совпадает с созданным в GUI → `404 UNKNOWN_ACHIEVEMENT`, событие отброшено |
| тост без иконки | `icon_path` пока всегда пустой (известное ограничение версии) |
| игра падает при повторном `GW_Init` после `GW_Shutdown` | не поддерживается в текущей версии — инициализируйте один раз |

---

## 13. Чек-лист интеграции

1. [ ] `gw_sdk.h` подключён, `guildwyd_game_sdk.dll` лежит рядом с exe (x64)
2. [ ] `GW_Init` вызван один раз на старте, результат проверен
3. [ ] `GW_Tick` вызывается регулярно на потоке игры
4. [ ] Колбэк зарегистрирован, строки копируются до конца вызова, UTF-8
5. [ ] `GW_UnlockAchievement`/`SetAchievementProgress` вызываются по игровым событиям
6. [ ] Проверено поведение без сети и без лаунчера (игра не ломается)
7. [ ] `GW_Shutdown` вызывается на выходе
8. [ ] Прогнано на реальном аккаунте через лаунчер: `Online` + ачивка доехала
