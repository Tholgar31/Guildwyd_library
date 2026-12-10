// Нода GuildWyd: грузит guildwyd_game_sdk.dll, тикает GW_Tick каждый кадр
// и реэкспортирует C ABI в GDScript-friendly API.
//
// Жизненный цикл привязан к ноде: _ready → GW_Init, _process → GW_Tick,
// _exit_tree → GW_Shutdown. Ровно один инстанс на сцену — DLL требует
// один GW_Init на процесс.

#ifndef GUILDWYD_GODOT_GUILDWYD_H
#define GUILDWYD_GODOT_GUILDWYD_H

#include <godot_cpp/classes/node.hpp>

namespace godot {

class GuildWyd : public Node {
	GDCLASS(GuildWyd, Node);

public:
	// Зеркало GW_State из gw_sdk.h.
	enum State {
		STATE_UNINITIALIZED = 0, // GW_Init не вызывался
		STATE_NO_LAUNCHER = 1,   // игру ни разу не запускал лаунчер (или нет известной идентичности)
		STATE_OFFLINE = 2,       // есть ticket/идентичность, но сессия не поднялась — события копятся
		STATE_ONLINE = 3,        // сессия активна, события уходят на сервер
	};

private:
	// Разрешённые экспорты DLL (все 8 из gw_sdk.h). nullptr, если DLL не загрузилась.
	struct FExports {
		typedef int (*InitFn)();
		typedef void (*ShutdownFn)();
		typedef void (*TickFn)();
		typedef int (*GetStateFn)();
		typedef bool (*IsDlcInstalledFn)(uint64_t);
		typedef int (*UnlockAchievementFn)(const char *);
		typedef int (*SetProgressFn)(const char *, uint32_t);
		typedef void (*SetCallbackFn)(void * /* GW_AchievementCb */, void *);

		InitFn init = nullptr;
		ShutdownFn shutdown = nullptr;
		TickFn tick = nullptr;
		GetStateFn get_state = nullptr;
		IsDlcInstalledFn is_dlc_installed = nullptr;
		UnlockAchievementFn unlock_achievement = nullptr;
		SetProgressFn set_achievement_progress = nullptr;
		SetCallbackFn set_callback = nullptr;

		bool is_complete() const {
			return init && shutdown && tick && get_state && is_dlc_installed &&
					unlock_achievement && set_achievement_progress && set_callback;
		}
	} exports;

	void *dll_handle = nullptr;
	bool dll_ok = false;

	void load_dll();
	void unload_dll();

	// Колбэк DLL → нода. Вызывается из GW_Tick, т.е. на main thread.
	static void on_native_achievement(const char *api_name, const char *title, const char *icon_path, void *user);

protected:
	static void _bind_methods();

public:
	GuildWyd();
	~GuildWyd();

	void _ready() override;
	void _process(double delta) override;
	void _exit_tree() override;

	/// Разблокировать ачивку. Неблокирующе: событие в очередь, отправка фоном.
	/// false — SDK выключен, аргумент невалиден или идентичность неизвестна (NoLauncher).
	bool unlock_achievement(const String &api_name) const;

	/// Прогресс прогрессной ачивки (абсолютное значение, не дельта).
	bool set_achievement_progress(const String &api_name, int progress) const;

	/// Установлено ли DLC (из кэша; в офлайне — последнее известное значение).
	bool is_dlc_installed(int64_t dlc_id) const;

	/// Текущее состояние SDK (State).
	int get_sdk_state() const;
};

} // namespace godot

VARIANT_ENUM_CAST(GuildWyd::State);

#endif // GUILDWYD_GODOT_GUILDWYD_H
