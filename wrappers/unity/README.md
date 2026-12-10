# Unity-обёртка для GuildWyd Game SDK

Два файла C# поверх `guildwyd_game_sdk.dll` — P/Invoke + MonoBehaviour с готовым жизненным циклом.

## Установка

1. Скачайте zip из [Releases](https://github.com/Tholgar31/Guildwyd_library/releases) — внутри `guildwyd_game_sdk.dll` и эта папка `wrappers/unity/GuildWyd`.
2. Скопируйте в проект:
   - папку `GuildWyd` (оба `.cs`) → в `Assets/GuildWyd/`;
   - `guildwyd_game_sdk.dll` → в `Assets/Plugins/x86_64/guildwyd_game_sdk.dll`.
3. В инспекторе DLL (Plugin Importer) оставьте платформу **Windows, x86_64** — Unity сама положит её рядом с exe в сборке.
4. Создайте в первой сцене пустой GameObject `GuildWyd`, повесьте компонент **GuildWyd Manager**. Всё.

## Использование

```csharp
using GuildWyd;

// Ачивка — неблокирующе, можно из любого места
GuildWydManager.Unlock("first_blood");

// Прогресс (абсолютное значение, не дельта)
GuildWydManager.SetProgress("kill_100", 42);

// DLC
bool owned = GuildWydManager.IsDlcInstalled(5);
```

Уведомление об ачивке приходит в событие `OnAchievementUnlocked` — его можно связать
с UI в инспекторе (UnityEvent) или подписаться из кода:

```csharp
using GuildWyd;
using UnityEngine;

public class AchievementToastUI : MonoBehaviour
{
    void Start()
    {
        FindFirstObjectByType<GuildWydManager>()
            .OnAchievementUnlocked.AddListener(ShowToast);
    }

    void ShowToast(SDK.Achievement a)
    {
        // своя картинка/звук; в лаунчере GuildWyd тост уже показывается платформой
        Debug.Log($"🏆 {a.ApiName} — {a.Title}");
    }
}
```

## Особенности

- Колбэки приходят на **main thread** (внутри `Update` → `GW_Tick`) — трогать Unity API из них можно.
- `gameId` в игре не задаётся вообще: идентичность приходит из env `GW_SESSION_TICKET`
  (его выставляет лаунчер) или восстанавливается из реестра установок. Никаких полей
  в инспекторе настраивать не нужно.
- Запуск без лаунчера (Editor, прямой exe) — вызовы ачивок могут вернуть
  `Result.NoLauncher`, если этот exe ни разу не запускался из лаунчера. Это норма,
  не ошибка: игра работает как обычно.
- Длина строки `api_name` и кодировка: UTF-8, как в кабинете разработчика GuildWyd.

## Проверено

Обёртка — чистый P/Invoke без зависимостей; собирается любой версией Unity 2019+ (.NET Standard 2.0) и новее, Windows x64.
