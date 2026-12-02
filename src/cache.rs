//! Дисковый кэш SDK: офлайн-очередь событий, определения ачивок, список DLC.
//!
//! Каталог: `%APPDATA%/GuildWyd/game-sdk/<game_id>/` (Windows),
//! `~/.local/share/GuildWyd/game-sdk/<game_id>/` (прочие).
//!
//! Формат очереди — JSONL (events.jsonl): append-only, переживает краш игры.
//! Запись атомарна: сначала flush+sync, потом событие считается поставленным.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

/// Событие офлайн-очереди. Порядок важен — сервер применяет в порядке массива.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "unlock")]
    Unlock { api_name: String, unlocked_at: String },
    #[serde(rename = "progress")]
    Progress { api_name: String, progress: u32, at: String },
}

/// Определение ачивки (зеркало ответа GET /sdk/achievements).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AchievementDef {
    pub api_name: String,
    pub title: String,
    pub description: String,
    pub icon_url: Option<String>,
    pub hidden: bool,
    pub max_progress: Option<u32>,
}

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// Создаёт каталог кэша (если нет) и возвращает handle.
    pub fn open(game_id: u64) -> std::io::Result<Self> {
        let dir = cache_root().join(game_id.to_string());
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// Добавить событие в очередь (append-only JSONL).
    pub fn push_event(&self, ev: &Event) -> std::io::Result<()> {
        let mut line = serde_json::to_string(ev).map_err(std::io::Error::other)?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("events.jsonl"))?;
        f.write_all(line.as_bytes())?;
        f.sync_all() // пережить краш игры сразу после записи
    }

    /// Очистить очередь после успешного синка.
    pub fn clear_events(&self) -> std::io::Result<()> {
        match fs::remove_file(self.dir.join("events.jsonl")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Снимок очереди: события + длина файла на момент чтения.
    ///
    /// Длина нужна, чтобы при очистке не потерять события, которые игра
    /// дописала, пока запрос к серверу был в полёте: они лежат за снимком.
    pub fn read_events_snapshot(&self) -> (Vec<Event>, usize) {
        let Ok(bytes) = fs::read(self.dir.join("events.jsonl")) else {
            return (Vec::new(), 0);
        };
        let text = String::from_utf8_lossy(&bytes);
        let events = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        (events, bytes.len())
    }

    /// Оставить в очереди обработанные-но-отклонённые события плюс всё, что
    /// дописали во время синка (хвост файла после снимка). Пусто → файл удаляем.
    pub fn rewrite_after_sync(&self, kept: &[Event], snapshot_len: usize) -> std::io::Result<()> {
        let path = self.dir.join("events.jsonl");
        let current = fs::read(&path).unwrap_or_default();
        let tail = if current.len() > snapshot_len {
            &current[snapshot_len..]
        } else {
            &[]
        };

        let mut out: Vec<u8> = Vec::new();
        for ev in kept {
            let line = serde_json::to_string(ev).map_err(std::io::Error::other)?;
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(tail);

        if out.is_empty() {
            return self.clear_events();
        }
        let tmp = self.dir.join("events.jsonl.tmp");
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, &path)
    }

    /// Отложить событие в аудит-файл `dropped.jsonl`, когда ретраи исчерпаны.
    /// Ничего не пропадает молча — причину видно в кэше игры.
    pub fn push_dropped(&self, ev: &Event, reason: &str) -> std::io::Result<()> {
        let mut line = serde_json::json!({
            "event": ev,
            "reason": reason,
            "dropped_at": now_iso8601(),
        })
        .to_string();
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("dropped.jsonl"))?;
        f.write_all(line.as_bytes())
    }

    /// Строка диагностики синка в `sync.log` рядом с кэшем.
    ///
    /// stderr игры мы не видим, поэтому всё, что важно для разбора («сколько
    /// событий ушло, что ответил сервер»), дублируем в файл.
    pub fn append_sync_log(&self, line: &str) {
        let mut entry = String::new();
        entry.push('[');
        entry.push_str(&now_iso8601());
        entry.push_str("] ");
        entry.push_str(line);
        entry.push('\n');
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("sync.log"))
        {
            let _ = f.write_all(entry.as_bytes());
        }
    }

    /// Счётчик неудачных попыток по ключу события (чтобы не ретраить вечно).
    pub fn load_attempts(&self) -> std::collections::HashMap<String, u32> {
        fs::read(self.dir.join("events-attempts.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_attempts(&self, attempts: &std::collections::HashMap<String, u32>) -> std::io::Result<()> {
        let json = serde_json::to_vec(attempts).map_err(std::io::Error::other)?;
        fs::write(self.dir.join("events-attempts.json"), json)
    }

    pub fn save_achievements(&self, defs: &[AchievementDef]) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(defs).map_err(std::io::Error::other)?;
        fs::write(self.dir.join("achievements.json"), json)
    }

    pub fn load_achievements(&self) -> Vec<AchievementDef> {
        fs::read(self.dir.join("achievements.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_dlc(&self, dlc_ids: &[u64]) -> std::io::Result<()> {
        let json = serde_json::to_vec(dlc_ids).map_err(std::io::Error::other)?;
        fs::write(self.dir.join("dlc.json"), json)
    }

    pub fn load_dlc(&self) -> Vec<u64> {
        fs::read(self.dir.join("dlc.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Токен сессии — чтобы после перезапуска игры не менять ticket заново.
    pub fn save_session_token(&self, token: &str) -> std::io::Result<()> {
        fs::write(self.dir.join("session"), token)
    }

    pub fn load_session_token(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("session"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

fn cache_root() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        // Windows: %APPDATA%\GuildWyd\game-sdk
        PathBuf::from(appdata).join("GuildWyd").join("game-sdk")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("GuildWyd")
            .join("game-sdk")
    } else {
        PathBuf::from(".guildwyd-cache")
    }
}

/// Текущее время в ISO-8601 UTC без внешних зависимостей (достаточно для unlocked_at).
pub fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Грубое, но валидное преобразование: сервер принимает RFC3339, точность до секунды.
    let (days, rem) = (secs / 86400, secs % 86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = days_to_ymd(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Дни с epoch → (год, месяц, день). Алгоритм Ховарда Хиннанта.
fn days_to_ymd(z: u64) -> (i64, u32, u32) {
    let z = z as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
