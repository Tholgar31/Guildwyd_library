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
} GW_Result;

/**
 * Состояние SDK.
 */
typedef enum GW_State {
  /**
   * GW_Init не вызывался.
   */
  GW_STATE_UNINITIALIZED = 0,
  /**
   * Лаунчер не запускал игру (нет ticket) — офлайн навсегда в этой сессии.
   */
  GW_STATE_NO_LAUNCHER = 1,
  /**
   * Ticket был, но сессия не поднялась (сеть/сервер) — кэшируем, синк позже.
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
 * Инициализация. Читает GW_SESSION_TICKET / GW_GAME_ID / GW_BRANCH из окружения
 * (их выставляет лаунчер). game_id из аргумента приоритетнее env.
 * Никогда не блокирует игру надолго: сеть уходит в фоновый поток.
 */
enum GW_Result GW_Init(uint64_t game_id);

/**
 * Корректное завершение: остановить worker, финальный flush очереди.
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
 * Установлен ли DLC (по данным лаунчера/сервера; в офлайне — кэш).
 */
bool GW_IsDlcInstalled(uint64_t dlc_id);

/**
 * Разблокировать ачивку. Неблокирующе: событие в очередь + на диск,
 * отправка — фоновым потоком. Колбэк придёт в GW_Tick после подтверждения.
 */
enum GW_Result GW_UnlockAchievement(const char *api_name);

/**
 * Прогресс по прогрессной ачивке (max_progress > 0). Сервер сам разблокирует
 * при достижении цели.
 */
enum GW_Result GW_SetAchievementProgress(const char *api_name,
                                         uint32_t progress);

/**
 * Регистрация колбэка на разблокировку. Можно до GW_Init.
 */
void GW_SetAchievementCallback(GW_AchievementCb cb, void *user);
