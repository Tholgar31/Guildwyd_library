//! demo_game — минимальная «игра» для проверки SDK без Unity/UE.
//!
//! Имитирует game loop: Init → пара ачивок → Tick в цикле → Shutdown.
//! Запуск с «лаунчером» (онлайн):
//!   set GW_SESSION_TICKET=... && set GW_GAME_ID=27 && demo_game.exe
//! Запуск без лаунчера (офлайн, ачивки в кэш):
//!   demo_game.exe 27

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
    let game_id: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    GW_SetAchievementCallback(Some(on_unlock), std::ptr::null_mut());

    match GW_Init(game_id) {
        GW_Result::Ok => println!("GW_Init: OK (game_id={game_id})"),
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
