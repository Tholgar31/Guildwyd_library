// Модуль плагина GuildWydSDK — пустой, вся логика в UGuildWydSubsystem.

#pragma once

#include "CoreMinimal.h"
#include "Modules/ModuleManager.h"

class FGuildWydSDKModule : public IModuleInterface
{
public:
	virtual void StartupModule() override {}
	virtual void ShutdownModule() override {}
};
