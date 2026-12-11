// Сабсистема GuildWyd: грузит guildwyd_game_sdk.dll, тикает GW_Tick,
// реэкспортирует C ABI в Blueprint-friendly API. Живёт на GameInstance —
// один экземпляр на процесс, ровно как требует DLL (GW_Init один раз за процесс).

#pragma once

#include "CoreMinimal.h"
#include "Subsystems/GameInstanceSubsystem.h"
#include "GuildWydSubsystem.generated.h"

/** Состояние SDK (зеркало GW_State из gw_sdk.h). */
UENUM(BlueprintType)
enum class EGuildWydState : uint8
{
	Uninitialized = 0,	// GW_Init не вызывался
	NoLauncher    = 1,	// игра запущена без лаунчера — офлайн навсегда в этой сессии
	Offline       = 2,	// сессия не поднялась — события копятся на диске, синк позже
	Online        = 3,	// сессия активна, события уходят на сервер
};

/** Данные разблокированной ачивки. */
USTRUCT(BlueprintType)
struct FGuildWydAchievement
{
	GENERATED_BODY()

	/** api_name из кабинета разработчика (например "first_blood"). */
	UPROPERTY(BlueprintReadOnly)
	FString ApiName;

	/** Отображаемое название. */
	UPROPERTY(BlueprintReadOnly)
	FString Title;

	/** Локальный путь к иконке (может быть пустым). */
	UPROPERTY(BlueprintReadOnly)
	FString IconPath;
};

DECLARE_DYNAMIC_MULTICAST_DELEGATE_OneParam(FOnGuildWydAchievementUnlocked, const FGuildWydAchievement&, Achievement);

/**
 * Обёртка над guildwyd_game_sdk.dll. Загружается динамически:
 * без DLL игра работает как обычно, SDK просто выключен.
 *
 * Доступ из Blueprint: Get Game Instance → Get Subsystem (GuildWydSubsystem).
 */
UCLASS()
class GUILDWYSDK_API UGuildWydSubsystem : public UGameInstanceSubsystem
{
	GENERATED_BODY()

public:
	// UGameInstanceSubsystem
	virtual void Initialize(FSubsystemCollectionBase& Collection) override;
	virtual void Deinitialize() override;

	/** Сработает при разблокировке ачивки (после подтверждения сервером), на game thread. */
	UPROPERTY(BlueprintAssignable)
	FOnGuildWydAchievementUnlocked OnAchievementUnlocked;

	/**
	 * Разблокировать ачивку. Неблокирующе: событие в очередь, отправка фоновым потоком DLL.
	 * @return true, если событие принято в очередь (false — SDK выключен или аргумент невалиден).
	 */
	UFUNCTION(BlueprintCallable, Category = "GuildWyd")
	bool UnlockAchievement(const FString& ApiName);

	/**
	 * Прогресс по прогрессной ачивке. Сервер сам разблокирует при достижении цели.
	 * Progress — абсолютное значение, не дельта.
	 */
	UFUNCTION(BlueprintCallable, Category = "GuildWyd")
	bool SetAchievementProgress(const FString& ApiName, int32 Progress);

	/** Установлено ли DLC (из кэша; в офлайне — последнее известное значение). */
	UFUNCTION(BlueprintCallable, BlueprintPure, Category = "GuildWyd")
	bool IsDlcInstalled(int64 DlcId) const;

	/** Текущее состояние SDK. */
	UFUNCTION(BlueprintCallable, BlueprintPure, Category = "GuildWyd")
	EGuildWydState GetState() const;

	/**
	 * Запросить немедленный синк облачных сохранений (спека cloud-saves §10).
	 * Неблокирующе: команда уходит в фоновый поток DLL. Автоматический режим
	 * (докачка при старте сессии + заливка изменений) работает без этого вызова.
	 * @return true, если команда принята (false — SDK выключен или нет идентичности).
	 */
	UFUNCTION(BlueprintCallable, Category = "GuildWyd")
	bool SyncSaves();

private:
	void* DllHandle = nullptr;
	FTSTicker::FDelegateHandle TickerHandle;

	// Разрешённые экспорты DLL (все 9 из gw_sdk.h). nullptr, если DLL не загрузилась.
	struct FExports
	{
		typedef int32  (*InitFn)();
		typedef void   (*ShutdownFn)();
		typedef void   (*TickFn)();
		typedef int32  (*GetStateFn)();
		typedef bool   (*IsDlcInstalledFn)(uint64);
		typedef int32  (*UnlockAchievementFn)(const char*);
		typedef int32  (*SetProgressFn)(const char*, uint32);
		typedef void   (*SetCallbackFn)(void* /* GW_AchievementCb */, void*);
		typedef int32  (*SyncSavesFn)();

		InitFn              Init = nullptr;
		ShutdownFn          Shutdown = nullptr;
		TickFn              Tick = nullptr;
		GetStateFn          GetState = nullptr;
		IsDlcInstalledFn    IsDlcInstalled = nullptr;
		UnlockAchievementFn UnlockAchievement = nullptr;
		SetProgressFn       SetAchievementProgress = nullptr;
		SetCallbackFn       SetCallback = nullptr;
		SyncSavesFn         SyncSaves = nullptr;

		bool IsComplete() const;
	} Exports;

	bool LoadDll();
	void UnloadDll();
	bool Tick(float DeltaTime);

	// Колбэк DLL → subsystem. Вызывается из GW_Tick, т.е. на game thread.
	static void OnNativeAchievement(const char* ApiName, const char* Title, const char* IconPath, void* User);
};
