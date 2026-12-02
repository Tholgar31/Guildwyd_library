// Build-конфиг модуля GuildWydSDK. DLL грузится динамически в рантайме,
// поэтому импорт-библиотека не нужна — только RuntimeDependencies для упаковки.

using UnrealBuildTool;
using System.IO;

public class GuildWydSDK : ModuleRules
{
	public GuildWydSDK(ReadOnlyTargetRules Target) : base(Target)
	{
		PCHUsage = PCHUsageMode.UseExplicitOrSharedPCHs;

		PublicDependencyModuleNames.AddRange(new string[]
		{
			"Core",
		});

		// DLL кладётся в <проект>/Plugins/GuildWydSDK/Binaries/Win64/guildwyd_game_sdk.dll.
		// При упаковке игры копируется рядом с exe ($(TargetOutputDir)) — оттуда и грузим.
		string DllPath = Path.Combine(PluginDirectory, "Binaries", "Win64", "guildwyd_game_sdk.dll");
		if (File.Exists(DllPath))
		{
			RuntimeDependencies.Add("$(TargetOutputDir)/guildwyd_game_sdk.dll", DllPath);
		}
		else
		{
			// Предупреждение, а не ошибка: плагин можно собирать и без DLL (например, на CI),
			// тогда SDK просто останется выключенным в рантайме.
			System.Console.WriteLine("GuildWydSDK: DLL не найдена в " + DllPath + " — SDK будет выключен в рантайме.");
		}
	}
}
