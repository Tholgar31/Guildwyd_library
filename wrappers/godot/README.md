# Godot-обёртка для GuildWyd Game SDK

GDExtension `GuildWyd` поверх `guildwyd_game_sdk.dll` — нода с готовым жизненным циклом.
DLL грузится динамически: без неё игра работает как обычно, SDK просто выключен.

Поддерживается Godot 4.2+ (Windows x64).

## Установка (сборка из zip релиза)

1. Скачайте zip из [Releases](https://github.com/Tholgar31/Guildwyd_library/releases) — внутри `guildwyd_game_sdk.dll` и эта папка `wrappers/godot`.
2. Соберите расширение (нужен SCons и MSVC):

```bash
cd wrappers/godot
git clone https://github.com/godotengine/godot-cpp -b 4.2
scons platform=windows target=template_release
```

3. Положите в проект:
   - `bin/libguildwyd.windows.template_release.x86_64.dll` (и debug-вариант) → `<проект>/addons/guildwyd/bin/`;
   - `guildwyd.gdextension` → `<проект>/addons/guildwyd/guildwyd.gdextension`;
   - `guildwyd_game_sdk.dll` — рядом с exe игры (в экспорт добавьте её через Export → Filters: `guildwyd_game_sdk.dll`).
4. Godot сам подхватит `.gdextension`. Добавьте ноду **GuildWyd** в автозагрузку (Autoload) или в первую сцену.

## Использование (GDScript)

```gdscript
extends Node

func _ready() -> void:
    GuildWyd.achievement_unlocked.connect(_on_achievement_unlocked)
    GuildWyd.unlock_achievement("on_launch")

func _on_achievement_unlocked(api_name: String, title: String, icon_path: String) -> void:
    # свой тост/звук; в лаунчере GuildWyd тост уже показывается платформой
    print("🏆 ", api_name, " — ", title)

func show_dlc() -> void:
    if GuildWyd.is_dlc_installed(5):
        pass # открыть контент DLC

func grind() -> void:
    GuildWyd.set_achievement_progress("kill_100", 42)  # абсолютное значение, не дельта
```

Состояние SDK — `GuildWyd.get_sdk_state()`:

| Значение | Константа | Смысл |
|---|---|---|
| 0 | `GuildWyd.STATE_UNINITIALIZED` | `GW_Init` не вызывался / DLL нет |
| 1 | `GuildWyd.STATE_NO_LAUNCHER` | игру ни разу не запускал лаунчер |
| 2 | `GuildWyd.STATE_OFFLINE` | события копятся на диске, синк позже |
| 3 | `GuildWyd.STATE_ONLINE` | сессия активна |

## Особенности

- Жизненный цикл автоматический: `GW_Init` в `_ready`, `GW_Tick` каждый кадр в `_process`, `GW_Shutdown` в `_exit_tree`. Один инстанс на процесс — DLL требует один `GW_Init`.
- Колбэки приходят на **main thread** (внутри `_process` → `GW_Tick`) — трогать UI из них можно.
- `game_id` не задаётся нигде: идентичность приходит из env `GW_SESSION_TICKET` (его выставляет лаунчер GuildWyd перед запуском игры) или восстанавливается из реестра установок. Настроек в инспекторе нет.
- Запуск без лаунчера (из редактора Godot, прямой exe) — вызовы ачивок могут вернуть `false` (`GW_RESULT_NO_LAUNCHER`), если этот exe ни разу не запускался из лаунчера. Это норма, не ошибка: игра работает как обычно.
- `achievement_unlocked` срабатывает только после подтверждения сервером (в том числе для ачивок, полученных в офлайне и доехавших позже).

## Структура

```
guildwyd.gdextension     — конфиг GDExtension (entry point, пути к бинарям)
SConstruct               — сборка через godot-cpp
src/guildwyd.h/.cpp      — нода: загрузка DLL, Tick, экспорты, сигнал
src/register_types.h/.cpp — регистрация модуля
```

Проверено на Godot 4.2 (Windows x64). Для 4.3/4.4 поменяйте `compatibility_minimum`
и ветку godot-cpp.
