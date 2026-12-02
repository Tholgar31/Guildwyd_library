//! GuildWyd Game SDK — C ABI поверх Rust-ядра.
//!
//! Контракт (docs/game-sdk-spec.md §5):
//! - все вызовы неблокирующие, сеть — в фоновом потоке;
//! - колбэки приходят только из GW_Tick (поток игры);
//! - игра работает без лаунчера и без сети (офлайн-режим, кэш на диске);
//! - ни одна функция не даст панике уйти через FFI (catch_unwind).

mod cache;
mod notify;
mod worker;

use cache::{Cache, Event};
use std::ffi::{c_char, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};
use worker::{Command, WorkerHandle};

/// Коды возврата C ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum GW_Result {
    Ok = 0,
    /// SDK не инициализирован (GW_Init не вызывался).
    NotInitialized = 1,
    /// Невалидный аргумент (NULL-указатель, пустая строка).
    InvalidArgument = 2,
    /// Внутренняя ошибка (паника поймана, диск и т.п.).
    InternalError = 3,
}

/// Состояние SDK.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum GW_State {
    /// GW_Init не вызывался.
    Uninitialized = 0,
    /// Лаунчер не запускал игру (нет ticket) — офлайн навсегда в этой сессии.
    NoLauncher = 1,
    /// Ticket был, но сессия не поднялась (сеть/сервер) — кэшируем, синк позже.
    Offline = 2,
    /// Сессия активна, события уходят на сервер.
    Online = 3,
}

/// Колбэк разблокировки ачивки. Вызывается только из GW_Tick, на потоке игры.
/// Строки валидны только внутри вызова — скопируйте, если нужны дольше.
#[allow(non_camel_case_types)]
pub type GW_AchievementCb =
    Option<unsafe extern "C" fn(api_name: *const c_char, title: *const c_char, icon_path: *const c_char, user: *mut std::ffi::c_void)>;

/// Колбэк + user-pointer из игры. Send осознанно: зовём только из GW_Tick
/// на потоке игры.
struct CbEntry(GW_AchievementCb, *mut std::ffi::c_void);
unsafe impl Send for CbEntry {}

struct SdkState {
    #[allow(dead_code)] // пригодится для per-game статистики/логов
    game_id: u64,
    cache: Arc<Cache>,
    worker: WorkerHandle,
    callback: Option<CbEntry>,
    state: GW_State,
}

// Колбэк и user-pointer приходят из игры; мы их только храним и зовём из GW_Tick
// на том же потоке, что игра. Send-обёртка осознанна.
unsafe impl Send for SdkState {}
unsafe impl Sync for SdkState {}

static SDK: OnceLock<Mutex<SdkState>> = OnceLock::new();
/// Колбэк регистрируется ДО GW_Init — храним отдельно.
static PENDING_CALLBACK: OnceLock<Mutex<Option<CbEntry>>> = OnceLock::new();

fn pending_cb() -> &'static Mutex<Option<CbEntry>> {
    PENDING_CALLBACK.get_or_init(|| Mutex::new(None))
}

fn api_base_url() -> String {
    std::env::var("GW_API_URL").unwrap_or_else(|_| "https://guildwyd.ru".to_string())
}

/// Инициализация. Читает GW_SESSION_TICKET / GW_GAME_ID / GW_BRANCH из окружения
/// (их выставляет лаунчер). game_id из аргумента приоритетнее env.
/// Никогда не блокирует игру надолго: сеть уходит в фоновый поток.
#[no_mangle]
pub extern "C" fn GW_Init(game_id: u64) -> GW_Result {
    std::panic::catch_unwind(|| {
        if SDK.get().is_some() {
            return GW_Result::Ok; // повторный Init — no-op
        }
        let env_game_id = std::env::var("GW_GAME_ID")
            .ok()
            .and_then(|s| s.parse::<u64>().ok());
        let game_id = if game_id != 0 { game_id } else { env_game_id.unwrap_or(0) };
        if game_id == 0 {
            return GW_Result::InvalidArgument;
        }

        let ticket = std::env::var("GW_SESSION_TICKET")
            .ok()
            .filter(|s| !s.is_empty());
        let branch = std::env::var("GW_BRANCH").ok().filter(|s| !s.is_empty());

        let cache = match Cache::open(game_id) {
            Ok(c) => Arc::new(c),
            Err(_) => return GW_Result::InternalError,
        };

        let initial_state = if ticket.is_some() {
            GW_State::Offline // сессия поднимется в worker — станет Online
        } else {
            GW_State::NoLauncher
        };

        let worker = worker::spawn(game_id, ticket, branch, api_base_url(), cache.clone());
        let cb = pending_cb().lock().unwrap().take();

        let state = SdkState {
            game_id,
            cache,
            worker,
            callback: cb,
            state: initial_state,
        };
        let _ = SDK.set(Mutex::new(state));
        GW_Result::Ok
    })
    .unwrap_or(GW_Result::InternalError)
}

/// Корректное завершение: остановить worker, финальный flush очереди.
#[no_mangle]
pub extern "C" fn GW_Shutdown() {
    let _ = std::panic::catch_unwind(|| {
        if let Some(m) = SDK.get() {
            let mut st = m.lock().unwrap();
            let _ = st.worker.tx.send(Command::Shutdown);
            if let Some(j) = st.worker.join.take() {
                let _ = j.join();
            }
            st.state = GW_State::Uninitialized;
        }
    });
}

/// Тик game loop: доставляет колбэки на поток игры. Зовите раз в кадр/секунду.
#[no_mangle]
pub extern "C" fn GW_Tick() {
    let _ = std::panic::catch_unwind(|| {
        let Some(m) = SDK.get() else { return };
        let mut st = m.lock().unwrap();

        // Обновляем состояние из worker
        if st.state != GW_State::NoLauncher {
            let online = *st.worker.online.lock().unwrap();
            st.state = if online { GW_State::Online } else { GW_State::Offline };
        }

        let notifs: Vec<_> = st.worker.notifications.lock().unwrap().drain(..).collect();
        if let Some(CbEntry(cb, user)) = &st.callback {
            if let Some(f) = cb {
                for n in notifs {
                    let api = CString::new(n.api_name).unwrap_or_default();
                    let title = CString::new(n.title).unwrap_or_default();
                    let icon = CString::new(n.icon_path.unwrap_or_default()).unwrap_or_default();
                    unsafe { f(api.as_ptr(), title.as_ptr(), icon.as_ptr(), *user) };
                }
            }
        }
    });
}

/// Текущее состояние SDK.
#[no_mangle]
pub extern "C" fn GW_GetState() -> GW_State {
    std::panic::catch_unwind(|| {
        SDK.get()
            .map(|m| m.lock().unwrap().state)
            .unwrap_or(GW_State::Uninitialized)
    })
    .unwrap_or(GW_State::Uninitialized)
}

/// Установлен ли DLC (по данным лаунчера/сервера; в офлайне — кэш).
#[no_mangle]
pub extern "C" fn GW_IsDlcInstalled(dlc_id: u64) -> bool {
    std::panic::catch_unwind(|| {
        SDK.get()
            .map(|m| m.lock().unwrap().worker.dlc.lock().unwrap().contains(&dlc_id))
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

/// Разблокировать ачивку. Неблокирующе: событие в очередь + на диск,
/// отправка — фоновым потоком. Колбэк придёт в GW_Tick после подтверждения.
#[no_mangle]
pub extern "C" fn GW_UnlockAchievement(api_name: *const c_char) -> GW_Result {
    enqueue_achievement(api_name, None)
}

/// Прогресс по прогрессной ачивке (max_progress > 0). Сервер сам разблокирует
/// при достижении цели.
#[no_mangle]
pub extern "C" fn GW_SetAchievementProgress(api_name: *const c_char, progress: u32) -> GW_Result {
    enqueue_achievement(api_name, Some(progress))
}

fn enqueue_achievement(api_name: *const c_char, progress: Option<u32>) -> GW_Result {
    std::panic::catch_unwind(|| {
        if api_name.is_null() {
            return GW_Result::InvalidArgument;
        }
        let name = unsafe { CStr::from_ptr(api_name) }
            .to_str()
            .map(str::to_owned);
        let Ok(name) = name else { return GW_Result::InvalidArgument };
        if name.is_empty() {
            return GW_Result::InvalidArgument;
        }

        let Some(m) = SDK.get() else { return GW_Result::NotInitialized };
        let st = m.lock().unwrap();

        // Тост платформы: сообщаем лаунчеру о разблокировке сразу, не дожидаясь
        // ответа сервера. Для прогрессной ачивки — когда локально достигнут
        // max_progress из закэшированных определений.
        let def = st
            .cache
            .load_achievements()
            .into_iter()
            .find(|d| d.api_name == name);
        let unlocked_now = match progress {
            None => true,
            Some(p) => def
                .as_ref()
                .and_then(|d| d.max_progress)
                .map(|max| p >= max)
                .unwrap_or(false),
        };
        if unlocked_now {
            let title = def
                .as_ref()
                .map(|d| d.title.clone())
                .unwrap_or_else(|| name.clone());
            let icon = def.as_ref().and_then(|d| d.icon_url.clone());
            notify::unlock_event(&name, &title, icon.as_deref());
        }

        let ev = match progress {
            None => Event::Unlock {
                api_name: name,
                unlocked_at: cache::now_iso8601(),
            },
            Some(p) => Event::Progress {
                api_name: name,
                progress: p,
                at: cache::now_iso8601(),
            },
        };
        // Сначала на диск (пережить краш), потом просим worker слить.
        if st.cache.push_event(&ev).is_err() {
            return GW_Result::InternalError;
        }
        let _ = st.worker.tx.send(Command::Flush);
        GW_Result::Ok
    })
    .unwrap_or(GW_Result::InternalError)
}

/// Регистрация колбэка на разблокировку. Можно до GW_Init.
#[no_mangle]
pub extern "C" fn GW_SetAchievementCallback(cb: GW_AchievementCb, user: *mut std::ffi::c_void) {
    let _ = std::panic::catch_unwind(|| {
        if let Some(m) = SDK.get() {
            m.lock().unwrap().callback = cb.map(|f| CbEntry(Some(f), user));
        } else {
            *pending_cb().lock().unwrap() = cb.map(|f| CbEntry(Some(f), user));
        }
    });
}
