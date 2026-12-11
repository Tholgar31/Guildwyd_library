# GuildWyd Game SDK

Нативная библиотека для встраивания в игры на платформе **GuildWyd** — аналог Steamworks DLL, но для GuildWyd.

Одна DLL + один заголовок — и ваша игра умеет в **ачивки, прогресс по прогрессным ачивкам и проверку DLC** с автоматическим показом уведомлений игроку. Игре **не нужно знать `game_id`** — SDK получает идентичность сам (см. [спецификацию auto-init](docs/game-sdk-auto-init-spec.md)).

- Платформа: **Windows x64** (C ABI, подходит для C, C++, Rust, C# и любого движка, умеющего загружать DLL)
- Лицензия: [Apache-2.0](LICENSE)
- Свежая сборка: **[Releases](https://github.com/Tholgar31/Guildwyd_library/releases)**

---

## Что даёт библиотека

| Возможность | Как работает |
|---|---|
| **Достижения** | Игра вызывает `GW_UnlockAchievement("first_blood")` — неблокирующе. Игрок видит уведомление (тост) прямо в игре, ачивка появляется в его кабинете на платформе |
| **Прогрессные ачивки** | `GW_SetAchievementProgress("kill_100", 42)` — сервер сам разблокирует при достижении цели |
| **Облачные сейвы** | SDK сам докачивает сейвы при старте сессии и заливает изменения в фоне (watcher по каталогам из серверного конфига); ручной синк — `GW_SyncSaves()`. Конфликты — last-write-wins, проигравшая копия в бэкап на диске (спека [docs/game-sdk-cloud-saves-spec.md](docs/game-sdk-cloud-saves-spec.md)) |
| **Проверка DLC** | `GW_IsDlcInstalled(5)` — мгновенно, из локального кэша |
| **Офлайн-режим** | Нет лаунчера или интернета — события пишутся в очередь на диск и досылаются при первом удобном случае. Игра не блокируется никогда |
| **Авто-уведомления** | Тосты показывает лаунчер GuildWyd — игре не нужно рисовать UI |
| **Нулевой конфликт** | Не проверяет лицензии, не блокирует запуск, не требует сети. Без лаунчера игра работает как обычно |

## Как это выглядит для игрока

1. Игрок запускает вашу игру из **лаунчера GuildWyd**.
2. Любое игровое событие → тост «Достижение получено» прямо поверх игры.
3. Достижение уже числится в профиле игрока в лаунчере и на сайте.

Запустил exe напрямую, без лаунчера? Ничего страшного: SDK молча уходит в офлайн-режим, игра не чувствует разницы.

---

## Скачать и подключить за 15 минут

Из [последнего релиза](https://github.com/Tholgar31/Guildwyd_library/releases) возьмите zip `guildwyd-game-sdk-<версия>-windows-x64.zip`:

| Файл | Куда положить |
|---|---|
| `guildwyd_game_sdk.dll` | рядом с exe вашей игры |
| `gw_sdk.h` | в исходники, `#include "gw_sdk.h"` |

DLL самодостаточна: статические зависимости, **Visual C++ Redistributable не требуется**.

### Минимальный пример (C, динамическая загрузка)

```c
#include <windows.h>
#include <stdio.h>
#include "gw_sdk.h"

typedef enum GW_Result (__cdecl *pfn_Init)(void);
typedef enum GW_Result (__cdecl *pfn_Unlock)(const char *);
typedef void (__cdecl *pfn_Tick)(void);
typedef void (__cdecl *pfn_Shutdown)(void);

static void on_unlock(const char *api, const char *title,
                      const char *icon, void *user) {
    printf("🏆 %s — %s\n", api, title);   // покажите свой тост/звук
}

int main(void) {
    HMODULE dll = LoadLibraryA("guildwyd_game_sdk.dll");
    if (!dll) { /* платформы нет — игра работает без SDK */ return 0; }

    pfn_Init     GW_Init_p    = (pfn_Init)    GetProcAddress(dll, "GW_Init");
    pfn_Unlock   GW_Unlock_p  = (pfn_Unlock)  GetProcAddress(dll, "GW_UnlockAchievement");
    pfn_Tick     GW_Tick_p    = (pfn_Tick)    GetProcAddress(dll, "GW_Tick");
    pfn_Shutdown GW_Shutdown_p= (pfn_Shutdown)GetProcAddress(dll, "GW_Shutdown");

    GW_SetAchievementCallback_p(on_unlock);   // см. полный пример ниже
    if (GW_Init_p() != GW_RESULT_OK) return 0;  // game_id не нужен — см. ниже

    GW_Unlock_p("start_game");   // «игра запущена» — событие ушло в очередь

    for (int i = 0; i < 5; i++) { Sleep(1000); GW_Tick_p(); }  // game loop

    GW_Shutdown_p();
    return 0;
}
```

Полный рабочий пример со всеми 8 функциями — [`c_import_test.c`](c_import_test.c) (собирается `cl c_import_test.c` на MSVC).
Подробный гайд с вариантами линковки, правилами жизненного цикла и отладкой — **[docs/game-sdk-integration-guide.md](docs/game-sdk-integration-guide.md)**.

### Готовые обёртки для движков

Не хочется возиться с `LoadLibrary` — берите готовую обёртку (в zip релиза, папка `wrappers/`):

| Движок | Что внутри | Инструкция |
|---|---|---|
| **Unity** | C# P/Invoke + `GuildWydManager` (MonoBehaviour с готовым жизненным циклом, UnityEvent для тостов) | [wrappers/unity/README.md](wrappers/unity/README.md) |
| **Unreal Engine** | Плагин `GuildWydSDK`: `GameInstanceSubsystem`, Blueprint-ноды, делегат для тостов | [wrappers/unreal/README.md](wrappers/unreal/README.md) |
| **Godot** | GDExtension: нода `GuildWyd` с готовым жизненным циклом, сигнал для тостов (Godot 4.2+) | [wrappers/godot/README.md](wrappers/godot/README.md) |

Интеграция через обёртку сводится к: положить DLL в `Plugins`, повесить один компонент/подсистему, вызывать `Unlock("first_blood")` по игровым событиям.

### Жизненный цикл (запомнить 4 строки)

```c
GW_Init();                   // старт игры, один раз за процесс — без аргументов
GW_Tick();                   // каждый кадр или раз в секунду — колбэки приходят сюда
GW_UnlockAchievement("..."); // по игровым событиям, откуда угодно — неблокирующе
GW_Shutdown();               // выход из игры
```

### Откуда SDK узнаёт игрока

Ничего настраивать в игре не нужно. При запуске из лаунчера GuildWyd в окружении процесса уже стоят:

| Переменная | Кто выставляет | Зачем |
|---|---|---|
| `GW_SESSION_TICKET` | лаунчер | одноразовый тикет сессии игрока |
| `GW_BRANCH` | лаунчер | ветка сборки (`master` и т.д.) |

SDK обменивает тикет на сервере и получает `game_id` и `player_id` сам — **игра ни при каких условиях не передаёт id вручную**. Без тикета SDK восстанавливает последнюю известную идентичность текущего exe из локального реестра установок; если игру ни разу не запускал лаунчер, вызовы ачивок вернут `GW_RESULT_NO_LAUNCHER` — игра работает как обычно.

---

## Возможности API (всего 9 функций)

```c
enum GW_Result GW_Init(void);                            // инициализация
void            GW_Shutdown(void);                       // финальный flush
void            GW_Tick(void);                           // доставка колбэков на поток игры
enum GW_State   GW_GetState(void);                       // Online / Offline / NoLauncher
bool            GW_IsDlcInstalled(uint64_t dlc_id);      // DLC из кэша
enum GW_Result  GW_UnlockAchievement(const char *api);   // ачивка
enum GW_Result  GW_SetAchievementProgress(const char *api, uint32_t progress);
void            GW_SetAchievementCallback(GW_AchievementCb cb, void *user);
enum GW_Result  GW_SyncSaves(void);                      // ручной синк облачных сейвов
```

Полный C-заголовок с комментариями — [`gw_sdk.h`](gw_sdk.h). Протокол auto-init, очередь, ретраи, состояния — в **[спецификации auto-init](docs/game-sdk-auto-init-spec.md)**.

---

## Сборка из исходников

```bash
# Rust stable (https://rustup.rs), Windows x64
cargo build --release
# → target/release/guildwyd_game_sdk.dll

# Заголовок gw_sdk.h (генерируется cbindgen)
cargo install cbindgen
cbindgen --config cbindgen.toml --crate guildwyd-game-sdk --output gw_sdk.h

# Демо-«игра» без движка: Init → ачивки → Tick → Shutdown
cargo run --example demo_game --release
```

Проверка импорта из чистого C: `cl c_import_test.c` (MSVC) — собирает минимальную обёртку через `LoadLibrary`.

## Структура репозитория

```
src/            Rust-ядро (lib.rs, worker.rs — фоновый синк, cache.rs — офлайн-очередь,
                notify.rs — тосты, saves.rs — облачные сохранения, спека docs/game-sdk-cloud-saves-spec.md)
gw_sdk.h        C-заголовок (cbindgen, коммитим для удобства)
cbindgen.toml   конфиг генерации заголовка
c_import_test.c пример динамической загрузки из чистого C
examples/       demo_game.rs — демо-«игра» на Rust
docs/           спецификация и гайд по интеграции
```

## Версионирование

Библиотека версионируется **независимо** от приложения GuildWyd SDK (GUI для разработчиков) и лаунчера — своё semver, свои теги `v*`, свои релизы. Игра пинает конкретную версию DLL; обновлять её — осознанное решение разработчика игры.

C ABI стабилен: новые функции только добавляются, существующие не меняют сигнатуру. Совместимость DLL ↔ сервер ↔ лаунчер и политика деприкейта — в **[docs/compatibility-matrix.md](docs/compatibility-matrix.md)**.

## Ссылки

- Платформа: [GuildWyd](https://github.com/Tholgar31) (сервер, лаунчер, кабинет разработчика)
- Приложение для разработчиков (загрузка сборок, заведение ачивок): репозиторий `guildwyd-sdk`
- Баги и идеи по библиотеке — в [Issues](https://github.com/Tholgar31/Guildwyd_library/issues)

## Лицензия

[Apache-2.0](LICENSE) — можно встраивать в коммерческие игры, указание авторства приветствуется.
