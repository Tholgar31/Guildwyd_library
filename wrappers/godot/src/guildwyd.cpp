#include "guildwyd.h"

#include <godot_cpp/core/class_db.hpp>
#include <godot_cpp/variant/utility_functions.hpp>

// DLL только Windows x64 — грузим её динамически WinAPI, как и UE-обёртка.
// Без DLL игра работает как обычно: SDK просто выключен.
#include <windows.h>

using namespace godot;

// Коды возврата C ABI (зеркало GW_Result из gw_sdk.h).
namespace GWResult {
	static constexpr int OK = 0;
	static constexpr int NOT_INITIALIZED = 1;
	static constexpr int INVALID_ARGUMENT = 2;
	static constexpr int INTERNAL_ERROR = 3;
	static constexpr int NO_LAUNCHER = 4;
}

GuildWyd::GuildWyd() {
}

GuildWyd::~GuildWyd() {
	unload_dll();
}

void GuildWyd::_bind_methods() {
	ClassDB::bind_method(D_METHOD("unlock_achievement", "api_name"), &GuildWyd::unlock_achievement);
	ClassDB::bind_method(D_METHOD("set_achievement_progress", "api_name", "progress"), &GuildWyd::set_achievement_progress);
	ClassDB::bind_method(D_METHOD("is_dlc_installed", "dlc_id"), &GuildWyd::is_dlc_installed);
	ClassDB::bind_method(D_METHOD("get_sdk_state"), &GuildWyd::get_sdk_state);

	// Сработает при разблокировке ачивки (после подтверждения сервером), на main thread.
	ADD_SIGNAL(MethodInfo("achievement_unlocked",
			PropertyInfo(Variant::STRING, "api_name"),
			PropertyInfo(Variant::STRING, "title"),
			PropertyInfo(Variant::STRING, "icon_path")));

	BIND_ENUM_CONSTANT(STATE_UNINITIALIZED);
	BIND_ENUM_CONSTANT(STATE_NO_LAUNCHER);
	BIND_ENUM_CONSTANT(STATE_OFFLINE);
	BIND_ENUM_CONSTANT(STATE_ONLINE);
}

void GuildWyd::load_dll() {
	if (dll_handle) {
		return;
	}

	// Сначала — рядом с exe игры (куда экспортируется DLL по README),
	// потом обычный поиск Windows (папка редактора Godot для отладки в редакторе).
	char exe_path[MAX_PATH] = {};
	if (GetModuleFileNameA(nullptr, exe_path, MAX_PATH) != 0) {
		char *last_slash = exe_path;
		for (char *p = exe_path; *p; ++p) {
			if (*p == '\\' || *p == '/') {
				last_slash = p;
			}
		}
		*last_slash = '\0';
		String dll_path = String(exe_path) + "\\guildwyd_game_sdk.dll";
		CharString path_utf8 = dll_path.utf8();
		dll_handle = (void *)LoadLibraryA(path_utf8.get_data());
	}
	if (!dll_handle) {
		dll_handle = (void *)LoadLibraryA("guildwyd_game_sdk.dll");
	}
	if (!dll_handle) {
		return;
	}

	HMODULE h = (HMODULE)dll_handle;
	exports.init = (FExports::InitFn)GetProcAddress(h, "GW_Init");
	exports.shutdown = (FExports::ShutdownFn)GetProcAddress(h, "GW_Shutdown");
	exports.tick = (FExports::TickFn)GetProcAddress(h, "GW_Tick");
	exports.get_state = (FExports::GetStateFn)GetProcAddress(h, "GW_GetState");
	exports.is_dlc_installed = (FExports::IsDlcInstalledFn)GetProcAddress(h, "GW_IsDlcInstalled");
	exports.unlock_achievement = (FExports::UnlockAchievementFn)GetProcAddress(h, "GW_UnlockAchievement");
	exports.set_achievement_progress = (FExports::SetProgressFn)GetProcAddress(h, "GW_SetAchievementProgress");
	exports.set_callback = (FExports::SetCallbackFn)GetProcAddress(h, "GW_SetAchievementCallback");

	if (!exports.is_complete()) {
		// DLL есть, но ABI не совпал (чужеродная/битая DLL) — выключаемся,
		// игра продолжает работать.
		UtilityFunctions::push_error("guildwyd_game_sdk.dll загружена, но не все 8 экспортов найдены — SDK выключен");
		unload_dll();
		return;
	}

	dll_ok = true;
}

void GuildWyd::unload_dll() {
	if (dll_handle) {
		FreeLibrary((HMODULE)dll_handle);
		dll_handle = nullptr;
	}
	exports = FExports();
	dll_ok = false;
}

void GuildWyd::on_native_achievement(const char *api_name, const char *title, const char *icon_path, void *user) {
	GuildWyd *self = static_cast<GuildWyd *>(user);
	if (!self) {
		return;
	}
	// Строки валидны только внутри вызова — копируем сразу в String.
	self->emit_signal("achievement_unlocked",
			String::utf8(api_name ? api_name : ""),
			String::utf8(title ? title : ""),
			String::utf8(icon_path ? icon_path : ""));
}

void GuildWyd::_ready() {
	load_dll();
	if (!dll_ok) {
		// Нет DLL рядом с exe — норма для сборок без SDK: игра работает без платформы.
		return;
	}

	exports.set_callback(reinterpret_cast<void *>(&GuildWyd::on_native_achievement), this);

	// game_id не задаётся: идентичность приходит из env GW_SESSION_TICKET
	// (его выставляет лаунчер GuildWyd) или восстанавливается по реестру установок.
	const int result = exports.init();
	if (result != GWResult::OK) {
		UtilityFunctions::push_warning("GW_Init: код " + String::num_int64(result));
	}
}

void GuildWyd::_process(double delta) {
	if (dll_ok && exports.tick) {
		exports.tick();
	}
}

void GuildWyd::_exit_tree() {
	if (dll_ok && exports.shutdown) {
		exports.shutdown();
	}
}

bool GuildWyd::unlock_achievement(const String &api_name) const {
	if (!dll_ok || !exports.unlock_achievement || api_name.is_empty()) {
		return false;
	}
	const CharString utf8 = api_name.utf8();
	return exports.unlock_achievement(utf8.get_data()) == GWResult::OK;
}

bool GuildWyd::set_achievement_progress(const String &api_name, int progress) const {
	if (!dll_ok || !exports.set_achievement_progress || api_name.is_empty() || progress < 0) {
		return false;
	}
	const CharString utf8 = api_name.utf8();
	return exports.set_achievement_progress(utf8.get_data(), (uint32_t)progress) == GWResult::OK;
}

bool GuildWyd::is_dlc_installed(int64_t dlc_id) const {
	if (!dll_ok || !exports.is_dlc_installed || dlc_id < 0) {
		return false;
	}
	return exports.is_dlc_installed((uint64_t)dlc_id);
}

int GuildWyd::get_sdk_state() const {
	if (!dll_ok || !exports.get_state) {
		return STATE_UNINITIALIZED;
	}
	return exports.get_state();
}
