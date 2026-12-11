//! Дисковый кэш SDK: очереди событий, определения ачивок, DLC и реестр установок.
//!
//! Целевая модель версии 0.4.0: постоянный кэш создаётся только после того,
//! как SDK узнал `(game_id, player_id)`. Это исключает перенос событий одного
//! пользователя в сессию другого пользователя на том же компьютере.
//!
//! Структура:
//! `%APPDATA%/GuildWyd/game-sdk/games/<game_id>/players/<player_id>/`
//!
//! `installations.json` в корне связывает исполняемый файл с последней
//! подтверждённой идентичностью. Он нужен только для прямого запуска игры без
//! лаунчера и не используется для авторизации.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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

/// Запись реестра локальных установок.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallationRecord {
    pub game_id: u64,
    pub player_id: u64,
    pub updated_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct InstallationsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    installations: HashMap<String, InstallationRecord>,
}

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// Открыть постоянный кэш конкретного пользователя конкретной игры.
    pub fn open_user(game_id: u64, player_id: u64) -> std::io::Result<Self> {
        let dir = cache_root()
            .join("games")
            .join(game_id.to_string())
            .join("players")
            .join(player_id.to_string());
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// SHA-256 от нормализованного пути текущего executable.
    ///
    /// Реестр локальных установок связывается именно с executable, поэтому
    /// прямой запуск той же сборки может восстановить последнюю идентичность.
    pub fn current_install_id() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        let exe = fs::canonicalize(&exe).unwrap_or(exe);
        let normalized = exe.to_string_lossy();
        let normalized = if cfg!(windows) {
            normalized.to_lowercase()
        } else {
            normalized.into_owned()
        };

        let digest = Sha256::digest(normalized.as_bytes());
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            out.push_str(&format!("{byte:02x}"));
        }
        Some(out)
    }

    /// Найти последнюю подтверждённую идентичность для executable.
    pub fn lookup_installation(install_id: &str) -> Option<InstallationRecord> {
        load_installations()
            .installations
            .get(install_id)
            .cloned()
    }

    /// Сохранить идентичность, подтверждённую сервером.
    pub fn save_installation(
        install_id: &str,
        game_id: u64,
        player_id: u64,
    ) -> std::io::Result<()> {
        fs::create_dir_all(cache_root())?;
        let mut data = load_installations();
        data.version = 1;
        data.installations.insert(
            install_id.to_string(),
            InstallationRecord {
                game_id,
                player_id,
                updated_at: now_iso8601(),
            },
        );

        let path = installations_path();
        let tmp = cache_root().join("installations.json.tmp");
        let json = serde_json::to_vec_pretty(&data).map_err(std::io::Error::other)?;
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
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
    pub fn read_events_snapshot(&self) -> (Vec<Event>, usize) {
        let Ok(bytes) = fs::read(self.dir.join("events.jsonl")) else {
            return (Vec::new(), 0);
        };
        let text = String::from_utf8_lossy(&bytes);
        let events = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        (events, bytes.len())
    }

    /// Оставить отклонённые события плюс хвост, дописанный игрой во время синка.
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
    pub fn load_attempts(&self) -> HashMap<String, u32> {
        fs::read(self.dir.join("events-attempts.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_attempts(&self, attempts: &HashMap<String, u32>) -> std::io::Result<()> {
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
    /// Каталог кэша пользователя (нужен подсистеме сейвов для манифеста и бэкапов).
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Тестовый конструктор: Cache по произвольному каталогу без APPDATA.
    #[cfg(test)]
    pub(crate) fn for_test(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }
}

fn load_installations() -> InstallationsFile {
    fs::read(installations_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn installations_path() -> PathBuf {
    cache_root().join("installations.json")
}

pub(crate) fn cache_root() -> PathBuf {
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

/// Текущее время в ISO-8601 UTC без внешних зависимостей.
pub fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso8601_from_secs(secs)
}

/// Unix-секунды → строка ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn iso8601_from_secs(secs: u64) -> String {
    let (days, rem) = (secs / 86400, secs % 86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = days_to_ymd(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Строка ISO-8601 → Unix-секунды. Принимает минимум `YYYY-MM-DDTHH:MM:SS`;
/// дробные секунды и таймзона игнорируются (сервер отдаёт UTC с суффиксом `Z`).
pub(crate) fn iso8601_to_secs(s: &str) -> Option<u64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let h: u32 = s.get(11..13)?.parse().ok()?;
    let mi: u32 = s.get(14..16)?.parse().ok()?;
    let sec: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&mo) || d == 0 || d > 31 || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let days = ymd_to_days(y, mo, d);
    let secs = days * 86_400 + h as i64 * 3_600 + mi as i64 * 60 + sec as i64;
    u64::try_from(secs).ok()
}

/// Дни с epoch → (год, месяц, день). Алгоритм Ховарда Хиннанта.
fn days_to_ymd(z: u64) -> (i64, u32, u32) {
    let z = z as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = (doe - (365 * yoe + yoe / 4 - yoe / 100 + yoe / 400)) as u32;
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (год, месяц, день) → дни с epoch. Обратное преобразование к days_to_ymd.
fn ymd_to_days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp_adjusted = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = ((153 * mp_adjusted + 2) / 5 + d as i64 - 1) as i64;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_id_is_stable() {
        let first = Cache::current_install_id().expect("install id");
        let second = Cache::current_install_id().expect("install id");
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn iso8601_roundtrip() {
        let s = "2026-12-11T18:00:00Z";
        let secs = iso8601_to_secs(s).expect("parse");
        assert_eq!(iso8601_from_secs(secs), s);
        assert!(iso8601_to_secs("не дата").is_none());
        assert!(iso8601_to_secs("2026-13-11T18:00:00Z").is_none());
    }
}
