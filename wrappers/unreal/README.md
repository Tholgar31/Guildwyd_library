# Unreal Engine-плагин для GuildWyd Game SDK

Плагин `GuildWydSDK` — `GameInstanceSubsystem` поверх `guildwyd_game_sdk.dll`.
DLL грузится динамически: без неё игра собирается и работает как обычно, SDK просто выключен.

## Установка

1. Скачайте zip из [Releases](https://github.com/Tholgar31/Guildwyd_library/releases) (DLL + эта папка `wrappers/unreal`).
2. Скопируйте папку `GuildWydSDK` в `<проект>/Plugins/`.
3. Положите `guildwyd_game_sdk.dll` в `Plugins/GuildWydSDK/Binaries/Win64/`
   (папку `Binaries/Win64` создайте сами). `Build.cs` сам подцепит её в
   RuntimeDependencies — при упаковке игры DLL окажется рядом с exe.
4. Перегенерируйте project files и соберите проект. В настройках проекта
   включите плагин **GuildWyd SDK**, если он не включился сам.

## Использование (Blueprint)

`Get Game Instance` → `Get Subsystem (GuildWydSubsystem)`, дальше:

- **Unlock Achievement** (`"first_blood"`) — неблокирующе, событие уходит в очередь.
- **Set Achievement Progress** (`"kill_100"`, `42`) — абсолютное значение, не дельта.
- **Is Dlc Installed** (`5`) — из кэша, мгновенно.
- **Get State** — Online / Offline / NoLauncher / Uninitialized.
- Событие **On Achievement Unlocked** — развесьте свой UI тоста. Колбэк приходит
  на game thread, валиден весь кадр.

## Использование (C++)

```cpp
#include "GuildWydSubsystem.h"

auto* GW = GetGameInstance()->GetSubsystem<UGuildWydSubsystem>();

GW->OnAchievementUnlocked.AddDynamic(this, &UMyWidget::ShowToast);

GW->UnlockAchievement(TEXT("first_blood"));
GW->SetAchievementProgress(TEXT("kill_100"), 42);
bool bOwned = GW->IsDlcInstalled(5);
```

## Особенности

- Сабсистема живёт на **GameInstance** — один экземпляр на процесс, ровно как
  требует DLL (`GW_Init` один раз за процесс).
- `GW_Tick` зовётся из `FTicker` каждый кадр, на game thread — колбэки приходят
  туда же, трогать UI из них можно.
- Запуск без лаунчера (PIE, прямой exe) — `GW_Init` вернёт `InvalidArgument`,
  SDK молча выключен, игра работает как обычно. Это норма, не ошибка.
- `game_id` не хардкодится: `GW_Init(0)` берёт его из env `GW_GAME_ID`,
  который выставляет лаунчер GuildWyd перед запуском игры.
- В лаунчере GuildWyd тост уже показывается платформой — `OnAchievementUnlocked`
  нужен для игрового UI (звук, анимация, своя карточка).

## Структура

```
GuildWydSDK.uplugin
Source/GuildWydSDK/
  GuildWydSDK.Build.cs        — RuntimeDependencies для DLL
  Public/GuildWydSDKModule.h  — модуль (пустой)
  Private/GuildWydSDKModule.cpp
  Public/GuildWydSubsystem.h  — API: сабсистема, enum, struct, делегат
  Private/GuildWydSubsystem.cpp — загрузка DLL, Tick, экспорты
```

Проверено на UE 5.x (Windows x64). UE 4.27 должен собраться без правок —
используются только стабильные API (`FPlatformProcess`, `FTSTicker`, сабсистемы).
