#include "GuildWydSubsystem.h"

#include "GenericPlatform/GenericPlatformProcess.h"
#include "HAL/PlatformFileManager.h"
#include "Logging/LogMacros.h"
#include "Misc/Paths.h"
#include "Containers/Ticker.h"

DEFINE_LOG_CATEGORY_STATIC(LogGuildWyd, Log, All);

// Коды возврата C ABI (зеркало GW_Result из gw_sdk.h).
namespace GWResult
{
	static constexpr int32 Ok = 0;
	static constexpr int32 NotInitialized = 1;
	static constexpr int32 InvalidArgument = 2;
	static constexpr int32 InternalError = 3;
	static constexpr int32 NoLauncher = 4;
}

// Колбэк DLL вызывает с raw-указателями на временные строки — копируем сразу.
void UGuildWydSubsystem::OnNativeAchievement(const char* ApiName, const char* Title, const char* IconPath, void* User)
{
	UGuildWydSubsystem* Self = static_cast<UGuildWydSubsystem*>(User);
	if (!Self)
	{
		return;
	}

	FGuildWydAchievement A;
	A.ApiName  = ApiName  ? UTF8_TO_TCHAR(ApiName)  : TEXT("");
	A.Title    = Title    ? UTF8_TO_TCHAR(Title)    : TEXT("");
	A.IconPath = IconPath ? UTF8_TO_TCHAR(IconPath) : TEXT("");
	Self->OnAchievementUnlocked.Broadcast(A);
}

bool UGuildWydSubsystem::FExports::IsComplete() const
{
	return Init && Shutdown && Tick && GetState && IsDlcInstalled
		&& UnlockAchievement && SetAchievementProgress && SetCallback && SyncSaves;
}

void UGuildWydSubsystem::Initialize(FSubsystemCollectionBase& Collection)
{
	Super::Initialize(Collection);

	if (!LoadDll())
	{
		// Нет DLL рядом с exe — норма для сборок без SDK: игра работает без платформы.
		UE_LOG(LogGuildWyd, Verbose, TEXT("guildwyd_game_sdk.dll не найдена — SDK выключен"));
		return;
	}

	Exports.SetCallback(reinterpret_cast<void*>(&UGuildWydSubsystem::OnNativeAchievement), this);

	// game_id не задаётся: идентичность приходит из env GW_SESSION_TICKET
	// (его выставляет лаунчер GuildWyd) или восстанавливается по реестру установок.
	const int32 R = Exports.Init();
	if (R != GWResult::Ok)
	{
		UE_LOG(LogGuildWyd, Warning, TEXT("GW_Init: код %d"), R);
	}

	// GW_Tick зовём из Ticker — на game thread, каждый кадр.
	TickerHandle = FTSTicker::GetCoreTicker().AddTicker(
		FTickerDelegate::CreateUObject(this, &UGuildWydSubsystem::Tick));
}

void UGuildWydSubsystem::Deinitialize()
{
	if (TickerHandle.IsValid())
	{
		FTSTicker::GetCoreTicker().RemoveTicker(TickerHandle);
		TickerHandle.Reset();
	}

	if (Exports.Shutdown)
	{
		Exports.Shutdown();
	}

	UnloadDll();
	Super::Deinitialize();
}

bool UGuildWydSubsystem::LoadDll()
{
	// DLL лежит рядом с exe (RuntimeDependencies копирует её в $(TargetOutputDir)).
	const FString DllPath = FPaths::Combine(
		FPaths::GetPath(FPlatformProcess::GetModules()[0].Filename),
		TEXT("guildwyd_game_sdk.dll"));

	DllHandle = FPlatformProcess::GetDllHandle(*DllPath);
	if (!DllHandle)
	{
		return false;
	}

	Exports.Init               = reinterpret_cast<FExports::InitFn>             (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_Init")));
	Exports.Shutdown           = reinterpret_cast<FExports::ShutdownFn>         (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_Shutdown")));
	Exports.Tick               = reinterpret_cast<FExports::TickFn>             (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_Tick")));
	Exports.GetState           = reinterpret_cast<FExports::GetStateFn>         (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_GetState")));
	Exports.IsDlcInstalled     = reinterpret_cast<FExports::IsDlcInstalledFn>   (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_IsDlcInstalled")));
	Exports.UnlockAchievement  = reinterpret_cast<FExports::UnlockAchievementFn>(FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_UnlockAchievement")));
	Exports.SetAchievementProgress = reinterpret_cast<FExports::SetProgressFn>  (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_SetAchievementProgress")));
	Exports.SetCallback        = reinterpret_cast<FExports::SetCallbackFn>      (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_SetAchievementCallback")));
	Exports.SyncSaves          = reinterpret_cast<FExports::SyncSavesFn>        (FPlatformProcess::GetDllExport(DllHandle, TEXT("GW_SyncSaves")));

	if (!Exports.IsComplete())
	{
		// DLL есть, но ABI не совпал (чужеродная/битая DLL) — выключаемся, игра продолжает работать.
		UE_LOG(LogGuildWyd, Error, TEXT("guildwyd_game_sdk.dll загружена, но не все 9 экспортов найдены — SDK выключен"));
		UnloadDll();
		return false;
	}

	return true;
}

void UGuildWydSubsystem::UnloadDll()
{
	if (DllHandle)
	{
		FPlatformProcess::FreeDllHandle(DllHandle);
		DllHandle = nullptr;
	}
	Exports = FExports();
}

bool UGuildWydSubsystem::Tick(float DeltaTime)
{
	if (Exports.Tick)
	{
		Exports.Tick();
	}
	return true;
}

bool UGuildWydSubsystem::UnlockAchievement(const FString& ApiName)
{
	if (!Exports.UnlockAchievement || ApiName.IsEmpty())
	{
		return false;
	}
	const FTCHARToUTF8 Utf8(*ApiName);
	return Exports.UnlockAchievement(Utf8.Get()) == GWResult::Ok;
}

bool UGuildWydSubsystem::SetAchievementProgress(const FString& ApiName, int32 Progress)
{
	if (!Exports.SetAchievementProgress || ApiName.IsEmpty() || Progress < 0)
	{
		return false;
	}
	const FTCHARToUTF8 Utf8(*ApiName);
	return Exports.SetAchievementProgress(Utf8.Get(), static_cast<uint32>(Progress)) == GWResult::Ok;
}

bool UGuildWydSubsystem::IsDlcInstalled(int64 DlcId) const
{
	if (!Exports.IsDlcInstalled || DlcId < 0)
	{
		return false;
	}
	return Exports.IsDlcInstalled(static_cast<uint64>(DlcId));
}

EGuildWydState UGuildWydSubsystem::GetState() const
{
	if (!Exports.GetState)
	{
		return EGuildWydState::Uninitialized;
	}
	return static_cast<EGuildWydState>(Exports.GetState());
}

bool UGuildWydSubsystem::SyncSaves()
{
	if (!Exports.SyncSaves)
	{
		return false;
	}
	return Exports.SyncSaves() == GWResult::Ok;
}
