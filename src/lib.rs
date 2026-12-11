//! GuildWyd Game SDK — C ABI поверх Rust-ядра.
//!
//! Целевой контракт версии 0.4.0 (docs/game-sdk-auto-init-spec.md):
//! - `game_id` не передаётся игрой и не читается из `GW_GAME_ID`;
//! - сервер возвращает `(game_id, player_id)` по launcher ticket;
//! - постоянный локальный кэш привязан к игре и пользователю;
//! - все вызовы неблокирующие, сеть выполняется в фоновом потоке;
//! - колбэки приходят только из `GW_Tick` на потоке игры;
//! - игра работает без лаунчера и без сети.

mod cache;
mod notify;
mod saves;
mod worker;

use cache::{Cache, Event};
use std::ffi::{c_char, CStr, CString};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use worker::{Command, Identity, SharedState, WorkerHandle};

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
    /// Нет launcher ticket и локально известной идентичности.
    NoLauncher = 4,
}

/// Состояние SDK.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum GW_State {
    /// GW_Init не вызывался или GW_Shutdown уже завершил SDK.
    Uninitialized = 0,
    /// Нет активной сессии. Может быть известна только локальная идентичность.
    NoLauncher = 1,
    /// Есть ticket или идентичность, но активной серверной сессии нет.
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
    shared: Arc<SharedState>,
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

/// Инициализация без game_id.
///
/// Читает `GW_SESSION_TICKET` и `GW_BRANCH` из окружения процесса. Сервер по
/// ticket возвращает `game_id` и `player.id`; SDK сам открывает кэш вида
/// `games/<game_id>/players/<player_id>/`.
///
/// Если ticket отсутствует, SDK пытается восстановить последнюю идентичность
/// текущего executable из локального `installations.json`.
///
/// Никогда не блокирует игру надолго: сеть уходит в фоновый поток.
#[no_mangle]
pub extern "C" fn GW_Init() -> GW_Result {
    std::panic::catch_unwind(|| {
        if SDK.get().is_some() {
            return GW_Result::Ok; // повторный Init — no-op
        }

        let ticket = std::env::var("GW_SESSION_TICKET")
            .ok()
            .filter(|s| !s.is_empty());
        let branch = std::env::var("GW_BRANCH").ok().filter(|s| !s.is_empty());
        let install_id = Cache::current_install_id();

        let (identity, cache) = if ticket.is_some() {
            (Identity::PendingLauncherSession, None)
        } else if let Some(ref install_id) = install_id {
            if let Some(record) = Cache::lookup_installation(install_id) {
                let cache = match Cache::open_user(record.game_id, record.player_id) {
                    Ok(cache) => Some(Arc::new(cache)),
                    Err(_) => return GW_Result::InternalError,
                };
                (
                    Identity::KnownLocal {
                        game_id: record.game_id,
                        player_id: record.player_id,
                    },
                    cache,
                )
            } else {
                (Identity::Unknown, None)
            }
        } else {
            (Identity::Unknown, None)
        };

        let initial_state = if ticket.is_some() {
            GW_State::Offline
        } else {
            GW_State::NoLauncher
        };

        let worker = worker::spawn(
            identity,
            ticket,
            branch,
            api_base_url(),
            install_id,
            cache,
        );
        let cb = pending_cb().lock().unwrap().take();

        let state = SdkState {
            shared: worker.shared.clone(),
            worker,
            callback: cb,
            state: initial_state,
        };
        let _ = SDK.set(Mutex::new(state));
        GW_Result::Ok
    })
    .unwrap_or(GW_Result::InternalError)
}

/// Корректное завершение: остановить worker, короткий best-effort flush.
#[no_mangle]
pub extern "C" fn GW_Shutdown() {
    let _ = std::panic::catch_unwind(|| {
        if let Some(m) = SDK.get() {
            let mut st = m.lock().unwrap();
            // Флаг прерывает длинные циклы (синк сейвов) между файлами до
            // отправки команды — worker отвечает быстрее.
            st.shared.shutdown.store(true, Ordering::SeqCst);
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

        // Публичное состояние выводится из внутренней identity-модели.
        let identity = st.shared.core.lock().unwrap().identity.clone();
        let online = *st.shared.online.lock().unwrap();
        st.state = match identity {
            Identity::Unknown | Identity::KnownLocal { .. } => GW_State::NoLauncher,
            Identity::PendingLauncherSession => GW_State::Offline,
            Identity::ActiveSession { .. } => {
                if online {
                    GW_State::Online
                } else {
                    GW_State::Offline
                }
            }
        };

        let notifs: Vec<_> = st.shared.notifications.lock().unwrap().drain(..).collect();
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

/// Установлен ли DLC (по данным сервера; в офлайне — кэш известной идентичности).
#[no_mangle]
pub extern "C" fn GW_IsDlcInstalled(dlc_id: u64) -> bool {
    std::panic::catch_unwind(|| {
        SDK.get()
            .map(|m| m.lock().unwrap().shared.dlc.lock().unwrap().contains(&dlc_id))
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

/// Разблокировать ачивку. Неблокирующе: событие в очередь, отправка — фоном.
/// Колбэк и тост приходят только после подтверждения сервером.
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

        let result = {
            let mut core = st.shared.core.lock().unwrap();
            match core.identity {
                Identity::Unknown => GW_Result::NoLauncher,
                Identity::PendingLauncherSession => {
                    // До ответа сервера player_id неизвестен. Поэтому событие
                    // живёт только в памяти процесса и не записывается в общий файл.
                    core.pending_events.push(ev);
                    GW_Result::Ok
                }
                Identity::KnownLocal { .. } | Identity::ActiveSession { .. } => {
                    let Some(cache) = &core.cache else {
                        return GW_Result::InternalError;
                    };
                    if cache.push_event(&ev).is_err() {
                        return GW_Result::InternalError;
                    }
                    GW_Result::Ok
                }
            }
        };

        if result == GW_Result::Ok {
            let _ = st.worker.tx.send(Command::Flush);
        }
        result
    })
    .unwrap_or(GW_Result::InternalError)
}

/// Запросить немедленную синхронизацию сохранений.
///
/// Неблокирующе: кладёт команду в worker, возвращает сразу. Повторный вызов
/// во время идущего синка — no-op (спека cloud-saves §3).
///
/// Коды: `Ok` — синк поставлен в очередь (в `KnownLocal`/`Offline` задача
/// запоминается и выполнится при появлении сессии); `NotInitialized` —
/// `GW_Init` не вызывался; `NoLauncher` — нет идентичности, синк невозможен.
#[no_mangle]
pub extern "C" fn GW_SyncSaves() -> GW_Result {
    std::panic::catch_unwind(|| {
        let Some(m) = SDK.get() else {
            return GW_Result::NotInitialized;
        };
        let st = m.lock().unwrap();
        let identity = st.shared.core.lock().unwrap().identity.clone();
        match identity {
            Identity::Unknown => GW_Result::NoLauncher,
            _ => {
                let _ = st.worker.tx.send(Command::SyncSaves);
                GW_Result::Ok
            }
        }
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
