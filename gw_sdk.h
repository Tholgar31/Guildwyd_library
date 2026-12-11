#pragma once

/* Сгенерировано cbindgen — не редактировать вручную */

#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

/**
 * Коды возврата C ABI.
 */
typedef enum GW_Result {
  GW_RESULT_OK = 0,
  /**
   * SDK не инициализирован (GW_Init не вызывался).
   */
  GW_RESULT_NOT_INITIALIZED = 1,
  /**
   * Невалидный аргумент (NULL-указатель, пустая строка).
   */
  GW_RESULT_INVALID_ARGUMENT = 2,
  /**
   * Внутренняя ошибка (паника поймана, диск и т.п.).
   */
  GW_RESULT_INTERNAL_ERROR = 3,
  /**
   * Нет launcher ticket и локально известной идентичности.
   */
  GW_RESULT_NO_LAUNCHER = 4,
} GW_Result;

/**
 * Состояние SDK.
 */
typedef enum GW_State {
  /**
   * GW_Init не вызывался или GW_Shutdown уже завершил SDK.
   */
  GW_STATE_UNINITIALIZED = 0,
  /**
   * Нет активной сессии. Может быть известна только локальная идентичность.
   */
  GW_STATE_NO_LAUNCHER = 1,
  /**
   * Есть ticket или идентичность, но активной серверной сессии нет.
   */
  GW_STATE_OFFLINE = 2,
  /**
   * Сессия активна, события уходят на сервер.
   */
  GW_STATE_ONLINE = 3,
} GW_State;

/**
 * Колбэк разблокировки ачивки. Вызывается только из GW_Tick, на потоке игры.
 * Строки валидны только внутри вызова — скопируйте, если нужны дольше.
 */
typedef void (*GW_AchievementCb)(const char *api_name,
                                 const char *title,
                                 const char *icon_path,
                                 void *user);

/**
 * Инициализация без game_id.
 *
 * Читает `GW_SESSION_TICKET` и `GW_BRANCH` из окружения процесса. Сервер по
 * ticket возвращает `game_id` и `player.id`; SDK сам открывает кэш вида
 * `games/<game_id>/players/<player_id>/`.
 *
 * Если ticket отсутствует, SDK пытается восстановить последнюю идентичность
 * текущего executable из локального `installations.json`.
 *
 * Никогда не блокирует игру надолго: сеть уходит в фоновый поток.
 */
enum GW_Result GW_Init(void);

/**
 * Корректное завершение: остановить worker, короткий best-effort flush.
 */
void GW_Shutdown(void);

/**
 * Тик game loop: доставляет колбэки на поток игры. Зовите раз в кадр/секунду.
 */
void GW_Tick(void);

/**
 * Текущее состояние SDK.
 */
enum GW_State GW_GetState(void);

/**
 * Установлен ли DLC (по данным сервера; в офлайне — кэш известной идентичности).
 */
bool GW_IsDlcInstalled(uint64_t dlc_id);

/**
 * Разблокировать ачивку. Неблокирующе: событие в очередь, отправка — фоном.
 * Колбэк и тост приходят только после подтверждения сервером.
 */
enum GW_Result GW_UnlockAchievement(const char *api_name);

/**
 * Прогресс по прогрессной ачивке (max_progress > 0). Сервер сам разблокирует
 * при достижении цели.
 */
enum GW_Result GW_SetAchievementProgress(const char *api_name,
                                         uint32_t progress);

/**
 * Запросить немедленную синхронизацию сохранений.
 *
 * Неблокирующе: кладёт команду в worker, возвращает сразу. Повторный вызов
 * во время идущего синка — no-op (спека cloud-saves §3).
 *
 * Коды: `Ok` — синк поставлен в очередь (в `KnownLocal`/`Offline` задача
 * запоминается и выполнится при появлении сессии); `NotInitialized` —
 * `GW_Init` не вызывался; `NoLauncher` — нет идентичности, синк невозможен.
 */
enum GW_Result GW_SyncSaves(void);

/**
 * Регистрация колбэка на разблокировку. Можно до GW_Init.
 */
void GW_SetAchievementCallback(GW_AchievementCb cb, void *user);
