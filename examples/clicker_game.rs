//! clicker_game — GUI-игра «кликер» для проверки SDK в лаунчере.
//!
//! Окно с большой кнопкой «КЛИК!». Три ачивки:
//!   - on_launch    — разблокируется сразу при запуске;
//!   - five_clicks  — после 5 кликов по кнопке;
//!   - one_minute   — через минуту после запуска.
//!
//! Чистый WinAPI: окно + кнопка + таймер, без внешних фреймворков.
//! stdout (консоль рядом с окном) пишет лог разблокировок.

use guildwyd_game_sdk::*;
use std::ffi::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Instant;
use winapi::shared::minwindef::{LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::windef::{HBRUSH, HFONT, HMENU, HWND};
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::wingdi::{GetStockObject, DEFAULT_GUI_FONT};
use winapi::um::winuser::*;

const BTN_CLICK: u16 = 1;
const TIMER_TICK: usize = 1;

static STARTED: OnceLock<Instant> = OnceLock::new();
static CLICKS: Mutex<u32> = Mutex::new(0);
static MINUTE_UNLOCKED: Mutex<bool> = Mutex::new(false);
/// true, если GW_Init прошёл — окно открывается в любом случае.
static SDK_OK: AtomicBool = AtomicBool::new(false);
// HWND не Send — храним как usize
static LBL_COUNT: Mutex<usize> = Mutex::new(0);
static LBL_INFO: Mutex<usize> = Mutex::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_text(hwnd: HWND, text: &str) {
    unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
}

fn state_name() -> &'static str {
    if !SDK_OK.load(Ordering::Relaxed) {
        return "не инициализирован";
    }
    match GW_GetState() {
        GW_State::Online => "онлайн",
        GW_State::Offline => "офлайн (синк позже)",
        GW_State::NoLauncher => "без лаунчера",
        GW_State::Uninitialized => "не инициализирован",
    }
}

fn refresh_labels() {
    let clicks = *CLICKS.lock().unwrap();
    let elapsed = STARTED.get().map(|t| t.elapsed().as_secs()).unwrap_or(0);

    let lbl = *LBL_COUNT.lock().unwrap();
    if lbl != 0 {
        set_text(lbl as HWND, &format!("Кликов: {clicks}"));
    }

    let lbl = *LBL_INFO.lock().unwrap();
    if lbl != 0 {
        set_text(
            lbl as HWND,
            &format!(
                "SDK: {} | {elapsed}с | ачивка «Минута» через {}с",
                state_name(),
                60_u64.saturating_sub(elapsed)
            ),
        );
    }
}

fn do_click() {
    let n = {
        let mut clicks = CLICKS.lock().unwrap();
        *clicks += 1;
        *clicks
    };
    let elapsed = STARTED.get().map(|t| t.elapsed().as_secs()).unwrap_or(0);
    println!("Клик #{n} (t+{elapsed}с)");
    if n == 5 && SDK_OK.load(Ordering::Relaxed) {
        println!("Событие: 5 кликов");
        let _ = GW_UnlockAchievement(c"five_clicks".as_ptr());
    }
    refresh_labels();
}

fn do_timer() {
    if !SDK_OK.load(Ordering::Relaxed) {
        refresh_labels();
        return;
    }
    GW_Tick();
    let elapsed = STARTED.get().map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let mut done = MINUTE_UNLOCKED.lock().unwrap();
    if !*done && elapsed >= 60 {
        println!("Событие: прошла минута с запуска");
        let _ = GW_UnlockAchievement(c"one_minute".as_ptr());
        *done = true;
    }
    drop(done);
    refresh_labels();
}

unsafe extern "C" fn on_unlock(api_name: *const c_char, title: *const c_char, _icon: *const c_char, _user: *mut std::ffi::c_void) {
    let api = std::ffi::CStr::from_ptr(api_name).to_string_lossy();
    let t = std::ffi::CStr::from_ptr(title).to_string_lossy();
    println!("🏆 Ачивка получена: {api} — «{t}»");
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (w & 0xFFFF) as u16;
            let event = ((w >> 16) & 0xFFFF) as u16;
            if id == BTN_CLICK && event == BN_CLICKED {
                do_click();
            }
            0
        }
        WM_TIMER => {
            if w == TIMER_TICK {
                do_timer();
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

fn main() {
    GW_SetAchievementCallback(Some(on_unlock), std::ptr::null_mut());

    // game_id больше не нужен: идентичность приходит из GW_SESSION_TICKET
    // (его выставляет лаунчер) или восстанавливается по реестру установок.
    match GW_Init() {
        GW_Result::Ok => {
            SDK_OK.store(true, Ordering::Relaxed);
            println!("GW_Init: OK");
            println!("Состояние SDK: {:?}", GW_GetState());

            // Ачивка за запуск
            println!("Событие: запуск игры");
            let _ = GW_UnlockAchievement(c"on_launch".as_ptr());
        }
        e => eprintln!("GW_Init failed: {e:?} — окно откроется без SDK"),
    }

    let started = STARTED.set(Instant::now());
    assert!(started.is_ok());

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("GwdClickerWnd");
        let font = GetStockObject(DEFAULT_GUI_FONT as i32) as HFONT;

        let wnd_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wnd_class) == 0 {
            eprintln!("RegisterClassExW failed");
            std::process::exit(1);
        }

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("Кликер — GuildWyd SDK тест").as_ptr(),
            WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            420,
            300,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            eprintln!("CreateWindowExW failed");
            std::process::exit(1);
        }

        let lbl_count = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide("Кликов: 0").as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_CENTER,
            0,
            20,
            420,
            30,
            hwnd,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null_mut(),
        );
        *LBL_COUNT.lock().unwrap() = lbl_count as usize;
        SendMessageW(lbl_count, WM_SETFONT, font as usize, 1);

        let btn = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide("КЛИК!").as_ptr(),
            (WS_CHILD | WS_VISIBLE | WS_TABSTOP) as u32 | BS_PUSHBUTTON as u32,
            110,
            70,
            200,
            80,
            hwnd,
            BTN_CLICK as usize as HMENU,
            hinstance,
            std::ptr::null_mut(),
        );
        SendMessageW(btn, WM_SETFONT, font as usize, 1);

        let lbl_info = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide("SDK: ...").as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_CENTER,
            0,
            180,
            420,
            40,
            hwnd,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null_mut(),
        );
        *LBL_INFO.lock().unwrap() = lbl_info as usize;
        SendMessageW(lbl_info, WM_SETFONT, font as usize, 1);

        refresh_labels();
        SetTimer(hwnd, TIMER_TICK, 1000, None);
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        KillTimer(hwnd, TIMER_TICK);
    }

    GW_Tick();
    GW_Shutdown();
    println!("Выход. Кликов: {}", *CLICKS.lock().unwrap());
}
