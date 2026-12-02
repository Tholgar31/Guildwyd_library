//! Уведомление лаунчера о разблокировке ачивки.
//!
//! Лаунчер поднимает слушатель на loopback-адресе и передаёт в окружение процесса
//! игры два значения:
//!
//! * `GW_EVENT_PORT`  — порт слушателя (127.0.0.1);
//! * `GW_EVENT_TOKEN` — случайный токен запуска.
//!
//! SDK отправляет по одной JSON-строке на событие. Токен обязателен: слушатель
//! отвечает только на сообщения со своим токеном, поэтому посторонний процесс не
//! сможет нарисовать игроку фальшивый тост. Ни сети, ни опроса сервера не нужно —
//! тост показывается мгновенно, в том числе в офлайне.
//!
//! Отправка fire-and-forget: если лаунчера нет (игру запустили напрямую) или
//! слушатель не поднялся, событие просто игнорируется. Игровой поток не блокируется —
//! соединение и запись идут в отдельном потоке с короткими таймаутами.
//! Повторный тост на ту же ачивку в пределах процесса не отправляется: сервер
//! идемпотентен, а пользователю дубликат не нужен (например, когда после
//! офлайн-синка приходит подтверждение от сервера).

use std::collections::HashSet;
use std::net::TcpStream;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Таймауты на loopback: недоступный слушатель не должен задерживать событие.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const WRITE_TIMEOUT: Duration = Duration::from_millis(300);

fn emitted() -> &'static Mutex<HashSet<String>> {
    static EMITTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    EMITTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Занести api_name в блок-лист без отправки события.
///
/// Вызывается при старте сессии: SDK скачивает `/achievements/me` и помечает
/// уже полученные ачивки — тост на них не покажется повторно даже после
/// перезапуска игры (набор `emitted` живёт только в пределах процесса).
pub fn prefill_emitted(names: impl IntoIterator<Item = String>) {
    if let Ok(mut set) = emitted().lock() {
        set.extend(names);
    }
}

/// Параметры слушателя из окружения процесса (`None` — лаунчера нет).
fn listener() -> Option<(u16, String)> {
    let port = std::env::var("GW_EVENT_PORT").ok()?.trim().parse::<u16>().ok()?;
    let token = std::env::var("GW_EVENT_TOKEN").ok()?.trim().to_string();

    if port == 0 || token.is_empty() {
        return None;
    }

    Some((port, token))
}

/// Отправить событие «ачивка разблокирована» в лаунчер (если он слушает).
pub fn unlock_event(api_name: &str, title: &str, icon_url: Option<&str>) {
    let Some((port, token)) = listener() else {
        return;
    };

    {
        let mut set = match emitted().lock() {
            Ok(set) => set,
            Err(_) => return,
        };
        if !set.insert(api_name.to_string()) {
            return;
        }
    }

    let payload = serde_json::json!({
        "token": token,
        "type": "unlock",
        "api_name": api_name,
        "title": title,
        "icon_url": icon_url,
        "at": crate::cache::now_iso8601(),
    })
    .to_string();

    std::thread::spawn(move || {
        use std::io::Write;

        let Ok(addr) = format!("127.0.0.1:{port}").parse() else {
            return;
        };
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
            return;
        };

        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let _ = stream.write_all(payload.as_bytes());
        let _ = stream.write_all(b"\n");
    });
}
