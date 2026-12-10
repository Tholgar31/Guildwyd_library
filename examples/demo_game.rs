//! demo_game — минимальная «игра» для проверки SDK без Unity/UE.
//!
//! Имитирует game loop: Init → пара ачивок → Tick в цикле → Shutdown.
//! Запуск с «лаунчером» (онлайн):
//!   set GW_SESSION_TICKET=... && demo_game.exe
//! Запуск без лаунчера (если лаунчер уже запускал эту игру хотя бы раз,
//! идентичность восстановится по реестру установок):
//!   demo_game.exe

use guildwyd_game_sdk::*;
use std::ffi::c_char;

unsafe extern "C" fn on_unlock(
    api_name: *const c_char,
    title: *const c_char,
    _icon: *const c_char,
    _user: *mut std::ffi::c_void,
) {
    let api = std::ffi::CStr::from_ptr(api_name).to_string_lossy();
    let t = std::ffi::CStr::from_ptr(title).to_string_lossy();
    println!("🏆 Ачивка получена: {api} — «{t}»");
}

fn main() {
    GW_SetAchievementCallback(Some(on_unlock), std::ptr::null_mut());

    // game_id больше не нужен: идентичность приходит из GW_SESSION_TICKET,
    // а без лаунчера — из реестра локальных установок.
    match GW_Init() {
        GW_Result::Ok => println!("GW_Init: OK"),
        e => {
            eprintln!("GW_Init failed: {e:?}");
            std::process::exit(1);
        }
    }

    println!("Состояние: {:?}", GW_GetState());

    // «Игровые события»
    println!("Событие: первый враг убит");
    let _ = GW_UnlockAchievement(c"first_blood".as_ptr());
    let _ = GW_SetAchievementProgress(c"kill_100".as_ptr(), 1);

    println!("DLC #5 установлено: {}", GW_IsDlcInstalled(5));

    // Game loop: 5 тиков по секунде — ждём worker и колбэки
    for i in 1..=5 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        GW_Tick();
        if i == 3 {
            println!("Состояние после синка: {:?}", GW_GetState());
        }
    }

    GW_Shutdown();
    println!("Shutdown: очередь сброшена на диск/на сервер");
}
