//! Фоновый рабочий поток SDK: сессия, загрузка определений, синк очереди.
//!
//! Вся сеть — только здесь, через reqwest::blocking. Игровой поток никогда
//! не блокируется на HTTP. Команды приходят по mpsc-каналу, результаты
//! (нотификации об ачивках) складываются в очередь для GW_Tick.

use crate::cache::{AchievementDef, Cache, Event};
use serde::Deserialize;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Команды из игрового потока в worker.
pub enum Command {
    Shutdown,
    Flush, // немедленно попробовать слить офлайн-очередь
}

/// Нотификация для игры (забирается в GW_Tick на потоке игры).
#[derive(Debug, Clone)]
pub struct UnlockNotification {
    pub api_name: String,
    pub title: String,
    pub icon_path: Option<String>,
}

pub struct WorkerHandle {
    pub tx: Sender<Command>,
    /// Новые разблокировки для колбэка игры.
    pub notifications: Arc<Mutex<Vec<UnlockNotification>>>,
    /// Обновлённый список DLC (для GW_IsDlcInstalled).
    pub dlc: Arc<Mutex<Vec<u64>>>,
    /// Worker поднял сессию и ходит в сеть.
    pub online: Arc<Mutex<bool>>,
    pub join: Option<std::thread::JoinHandle<()>>,
}

#[derive(Deserialize)]
struct SessionResponse {
    session_token: String,
}

#[derive(Deserialize)]
struct AchievementsResponse {
    achievements: Vec<AchievementDef>,
}

#[derive(Deserialize)]
struct DlcResponse {
    #[serde(default)]
    installed: Vec<DlcEntry>,
    #[serde(default)]
    owned: Vec<DlcEntry>,
}

/// Ответ `GET /api/v1/sdk/achievements/me` — нужны только имена разблокированных,
/// чтобы занести их в блок-лист тостов (не показывать повторно после перезапуска).
#[derive(Deserialize)]
struct PlayerMeResponse {
    #[serde(default)]
    unlocked: Vec<PlayerUnlocked>,
}

#[derive(Deserialize)]
struct PlayerUnlocked {
    api_name: String,
}

#[derive(Deserialize)]
struct DlcEntry {
    dlc_id: u64,
}

pub fn spawn(
    game_id: u64,
    ticket: Option<String>,
    branch: Option<String>,
    api_url: String,
    cache: Arc<Cache>,
) -> WorkerHandle {
    let (tx, rx) = std::sync::mpsc::channel::<Command>();
    let notifications = Arc::new(Mutex::new(Vec::new()));
    let dlc = Arc::new(Mutex::new(cache.load_dlc()));
    let online = Arc::new(Mutex::new(false));

    let h = WorkerHandle {
        tx,
        notifications: notifications.clone(),
        dlc: dlc.clone(),
        online: online.clone(),
        join: None,
    };

    let join = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(game_id, ticket, branch, api_url, cache, rx, notifications, dlc, online);
        }));
    });

    WorkerHandle { join: Some(join), ..h }
}

fn run(
    game_id: u64,
    ticket: Option<String>,
    branch: Option<String>,
    api_url: String,
    cache: Arc<Cache>,
    rx: Receiver<Command>,
    notifications: Arc<Mutex<Vec<UnlockNotification>>>,
    dlc: Arc<Mutex<Vec<u64>>>,
    online: Arc<Mutex<bool>>,
) {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build();

    let Ok(client) = client else {
        return; // нет TLS/сетевого стека — чистый офлайн
    };

    cache.append_sync_log(&format!(
        "worker start api_url={} game_id={} branch={:?} cached_token={} ticket={}",
        api_url,
        game_id,
        branch,
        cache.load_session_token().is_some(),
        ticket.is_some()
    ));

    // 1. Сессия: сначала пробуем закэшированный токен, потом обмен ticket.
    let mut token = cache.load_session_token();
    let mut authed = token.is_some() && check_session(&client, &api_url, token.as_deref().unwrap_or(""));

    if !authed {
        if let Some(t) = ticket {
            match exchange_ticket(&client, &api_url, game_id, &t, branch.as_deref()) {
                Some(new_token) => {
                    let _ = cache.save_session_token(&new_token);
                    token = Some(new_token);
                    authed = true;
                }
                None => {
                    // Плохой ticket ≠ офлайн навсегда: без токена работаем офлайн.
                    *online.lock().unwrap() = false;
                }
            }
        }
    }
    *online.lock().unwrap() = authed;

    if authed {
        // 2. Определения ачивок + DLC — обновляем кэш.
        if let Some(ref tk) = token {
            if let Some(defs) = fetch_achievements(&client, &api_url, tk) {
                let _ = cache.save_achievements(&defs);
            }
            if let Some(ids) = fetch_dlc(&client, &api_url, tk) {
                *dlc.lock().unwrap() = ids.clone();
                let _ = cache.save_dlc(&ids);
            }
            // Уже полученные ачивки — в блок-лист тоста: повторный unlock
            // после перезапуска игры не должен показывать тост снова.
            if let Some(names) = fetch_unlocked_names(&client, &api_url, tk) {
                crate::notify::prefill_emitted(names);
            }
        }
        // 3. Слить очередь прошлых сессий.
        if let Some(ref tk) = token {
            flush_queue(&client, &api_url, tk, &cache, &notifications);
        }
    }

    // 4. Главный цикл: команды + периодический синк (раз в 60 сек).
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Command::Shutdown) => break,
            Ok(Command::Flush) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if *online.lock().unwrap() {
                    if let Some(ref tk) = token {
                        flush_queue(&client, &api_url, tk, &cache, &notifications);
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Финальный flush при Shutdown — лучшая попытка, ошибки игнорируем.
    if *online.lock().unwrap() {
        if let Some(ref tk) = token {
            flush_queue(&client, &api_url, tk, &cache, &notifications);
        }
    }
}

fn exchange_ticket(
    client: &reqwest::blocking::Client,
    api_url: &str,
    game_id: u64,
    ticket: &str,
    branch: Option<&str>,
) -> Option<String> {
    let mut body = serde_json::json!({
        "ticket": ticket,
        "game_id": game_id,
        "sdk_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(b) = branch {
        body["branch"] = serde_json::Value::String(b.to_string());
    }
    let res = client
        .post(format!("{api_url}/api/v1/sdk/session"))
        .json(&body)
        .send()
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let parsed: SessionResponse = res.json().ok()?;
    Some(parsed.session_token)
}

fn check_session(client: &reqwest::blocking::Client, api_url: &str, token: &str) -> bool {
    client
        .get(format!("{api_url}/api/v1/sdk/achievements/me"))
        .bearer_auth(token)
        .send()
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

fn fetch_achievements(
    client: &reqwest::blocking::Client,
    api_url: &str,
    token: &str,
) -> Option<Vec<AchievementDef>> {
    let res = client
        .get(format!("{api_url}/api/v1/sdk/achievements"))
        .bearer_auth(token)
        .send()
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let parsed: AchievementsResponse = res.json().ok()?;
    Some(parsed.achievements)
}

/// Имена уже разблокированных ачивок игрока (для блок-листа тостов).
fn fetch_unlocked_names(
    client: &reqwest::blocking::Client,
    api_url: &str,
    token: &str,
) -> Option<Vec<String>> {
    let res = client
        .get(format!("{api_url}/api/v1/sdk/achievements/me"))
        .bearer_auth(token)
        .send()
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let parsed: PlayerMeResponse = res.json().ok()?;
    Some(parsed.unlocked.into_iter().map(|u| u.api_name).collect())
}

fn fetch_dlc(client: &reqwest::blocking::Client, api_url: &str, token: &str) -> Option<Vec<u64>> {    let res = client
        .get(format!("{api_url}/api/v1/sdk/dlc"))
        .bearer_auth(token)
        .send()
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let parsed: DlcResponse = res.json().ok()?;
    let ids = if !parsed.installed.is_empty() {
        parsed.installed
    } else {
        parsed.owned
    };
    Some(ids.into_iter().map(|e| e.dlc_id).collect())
}

/// Ответ `POST /api/v1/sdk/sync`.
///
/// Контракт: сервер применяет события по одному и возвращает индексы тех,
/// которые не принял. Очередь чистит **клиент**, поэтому только он и может
/// сохранить отклонённое — раньше файл стирался на любой 2xx, и события
/// (вместе с разблокировками) пропадали без следа.
#[derive(Debug, Default, Deserialize)]
struct SyncResponse {
    #[serde(default)]
    applied: u32,
    #[serde(default)]
    rejected: Vec<RejectedEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RejectedEvent {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    error: String,
}

/// Сколько раз отправляем одно и то же событие, прежде чем отложить его
/// в `dropped.jsonl` (аудит вместо тихой потери).
const MAX_EVENT_ATTEMPTS: u32 = 20;

/// Сколько событий отправляем за один запрос (сервер режет тела больше 500).
const MAX_BATCH_EVENTS: usize = 100;

/// Ключ события для счётчика попыток.
fn event_key(event: &Event) -> String {
    match event {
        Event::Unlock { api_name, .. } => format!("unlock:{api_name}"),
        Event::Progress { api_name, .. } => format!("progress:{api_name}"),
    }
}

/// Что делать с очередью после ответа сервера.
#[derive(Debug, Default)]
struct FlushPlan {
    /// Применено сервером: можно удалить из очереди и отдать нотификацию.
    applied: Vec<Event>,
    /// Отклонено: остаётся в очереди до следующей попытки.
    kept: Vec<Event>,
    /// Попытки исчерпаны: уходит в `dropped.jsonl`.
    dropped: Vec<(Event, u32)>,
    /// Счётчики попыток для оставшихся событий.
    attempts: std::collections::HashMap<String, u32>,
}

/// Чистая логика разбора ответа — без сети и диска, поэтому покрыта тестами.
fn plan_flush(
    events: &[Event],
    rejected: &[RejectedEvent],
    attempts: &std::collections::HashMap<String, u32>,
) -> FlushPlan {
    let rejected_indices: std::collections::HashSet<usize> = rejected
        .iter()
        .map(|item| item.index)
        .filter(|index| *index < events.len())
        .collect();

    let mut plan = FlushPlan::default();
    for (index, event) in events.iter().enumerate() {
        if !rejected_indices.contains(&index) {
            plan.applied.push(event.clone());
            continue;
        }

        let key = event_key(event);
        let next = attempts.get(&key).copied().unwrap_or(0) + 1;
        plan.attempts.insert(key, next);

        // Разблокировку не выбрасываем никогда: она одноразовая, и потерять её
        // значит потерять достижение навсегда. Ждём, пока сервер её примет
        // (например, разработчик добавит ачивку, которую игра шлёт заранее).
        // Прогресс — абсолютный, поэтому устаревшее значение дропаем после
        // лимита попыток; актуальное значение придёт следующим событием.
        let may_drop = matches!(event, Event::Progress { .. });
        if may_drop && next >= MAX_EVENT_ATTEMPTS {
            plan.dropped.push((event.clone(), next));
        } else {
            plan.kept.push(event.clone());
        }
    }

    plan.kept = dedupe_progress(plan.kept);
    plan
}

/// По прогрессной ачивке оставляем только последнее (максимальное) значение:
/// прогресс абсолютный, история значений серверу не нужна.
fn dedupe_progress(events: Vec<Event>) -> Vec<Event> {
    let mut result: Vec<Event> = Vec::new();
    let mut progress_pos: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for event in events {
        match &event {
            Event::Unlock { .. } => result.push(event),
            Event::Progress {
                api_name, progress, ..
            } => match progress_pos.get(api_name) {
                Some(&pos) => {
                    let better = match &result[pos] {
                        Event::Progress {
                            progress: previous, ..
                        } => progress > previous,
                        _ => false,
                    };
                    if better {
                        result[pos] = event;
                    }
                }
                None => {
                    progress_pos.insert(api_name.clone(), result.len());
                    result.push(event);
                }
            },
        }
    }

    result
}

/// Слить офлайн-очередь батчем.
///
/// Очищаем только применённые события; отклонённые остаются на диске и
/// отправляются в следующий раз. Счётчик попыток не даёт ретраить вечно —
/// после `MAX_EVENT_ATTEMPTS` событие уходит в `dropped.jsonl` с причиной.
fn flush_queue(
    client: &reqwest::blocking::Client,
    api_url: &str,
    token: &str,
    cache: &Cache,
    notifications: &Arc<Mutex<Vec<UnlockNotification>>>,
) {
    let (events, snapshot_len) = cache.read_events_snapshot();
    if events.is_empty() {
        return;
    }

    let mut attempts = cache.load_attempts();
    let mut applied: Vec<Event> = Vec::new();
    let mut kept: Vec<Event> = Vec::new();
    let mut dropped: Vec<(Event, u32)> = Vec::new();

    // Отправляем частями: сервер отвергает тело больше MAX_EVENTS целиком (422),
    // и тогда длинная офлайн-очередь не уехала бы никогда.
    for chunk in events.chunks(MAX_BATCH_EVENTS) {
        match send_batch(client, api_url, token, cache, chunk) {
            Some(rejected) => {
                for item in &rejected {
                    eprintln!(
                        "[game-sdk] sync rejected: index={} error={}",
                        item.index, item.error
                    );
                }
                let plan = plan_flush(chunk, &rejected, &attempts);
                attempts.extend(plan.attempts);
                applied.extend(plan.applied);
                dropped.extend(plan.dropped);
                kept.extend(plan.kept);
            }
            None => {
                // Сеть/5xx: этот кусок остаётся на диске, остальные не трогаем.
                kept.extend_from_slice(chunk);
            }
        }
    }

    for (event, count) in &dropped {
        let reason = format!("rejected {count} times, last response kept the event rejected");
        eprintln!(
            "[game-sdk] event dropped after {count} attempts: {}",
            event_key(event)
        );
        let _ = cache.push_dropped(event, &reason);
    }

    // Нотификации — только по применённым событиям (то, что сервер подтвердил).
    let defs = cache.load_achievements();
    let mut notifs = notifications.lock().unwrap();
    for event in &applied {
        if let Event::Unlock { api_name, .. } = event {
            let def = defs.iter().find(|d| &d.api_name == api_name);
            let title = def.map(|d| d.title.clone()).unwrap_or_else(|| api_name.clone());
            // Тост платформы для случаев, когда локально разблокировку не видно
            // (например, прогрессная ачивка добита сервером): notify сам гасит дубли.
            crate::notify::unlock_event(
                api_name,
                &title,
                def.and_then(|d| d.icon_url.clone()).as_deref(),
            );
            notifs.push(UnlockNotification {
                api_name: api_name.clone(),
                title,
                icon_path: None, // иконки скачиваются по icon_url — следующий этап
            });
        }
    }
    drop(notifs);

    // Оставляем отклонённое + хвост, дописанный игрой во время синка:
    // удалять файл целиком значит терять анлоки, случившиеся «в полёте».
    let kept = dedupe_progress(kept);
    if let Err(err) = cache.rewrite_after_sync(&kept, snapshot_len) {
        eprintln!("[game-sdk] sync: не удалось обновить очередь ({err})");
    }
    let _ = cache.save_attempts(&attempts);
}

/// Отправить один батч. `None` — сеть/5xx: события нельзя считать обработанными.
fn send_batch(
    client: &reqwest::blocking::Client,
    api_url: &str,
    token: &str,
    cache: &Cache,
    events: &[Event],
) -> Option<Vec<RejectedEvent>> {
    let body = serde_json::json!({ "events": events });
    let response = client
        .post(format!("{api_url}/api/v1/sdk/sync"))
        .bearer_auth(token)
        .json(&body)
        .send();

    let parsed = match response {
        Ok(res) if res.status().is_success() => res.json::<SyncResponse>().ok(),
        Ok(res) => {
            eprintln!("[game-sdk] sync: HTTP {} — очередь остаётся", res.status());
            cache.append_sync_log(&format!("batch={} http={} -> очередь остаётся", events.len(), res.status()));
            return None;
        }
        Err(err) => {
            eprintln!("[game-sdk] sync: network error ({err}) — очередь остаётся");
            cache.append_sync_log(&format!("batch={} network_error={} -> очередь остаётся", events.len(), err));
            return None;
        }
    };

    match parsed {
        Some(parsed) => {
            eprintln!(
                "[game-sdk] sync: applied={} rejected={}",
                parsed.applied,
                parsed.rejected.len()
            );
            // Логируем api_name вместе с индексом: по одному числу отказ не найти.
            let rejected_desc = parsed
                .rejected
                .iter()
                .map(|item| {
                    let name = events
                        .get(item.index)
                        .map(event_key)
                        .unwrap_or_else(|| "?".to_string());
                    format!("{}({}):{}", item.index, name, item.error)
                })
                .collect::<Vec<_>>()
                .join(",");
            cache.append_sync_log(&format!(
                "batch={} http=200 applied={} rejected=[{}]",
                events.len(),
                parsed.applied,
                rejected_desc
            ));
            Some(parsed.rejected)
        }
        None => {
            // 2xx без разбираемого тела (чужой сервер/прокси): считаем «всё
            // применено», иначе очередь зависла бы навсегда. Наш сервер всегда
            // отвечает JSON.
            eprintln!("[game-sdk] sync: 2xx без тела ответа — считаем всё применённым");
            cache.append_sync_log(&format!(
                "batch={} http=2xx без разбираемого тела -> считаем применённым",
                events.len()
            ));
            Some(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unlock(name: &str) -> Event {
        Event::Unlock {
            api_name: name.to_string(),
            unlocked_at: "2026-12-02T07:24:23Z".to_string(),
        }
    }

    fn progress(name: &str, value: u32) -> Event {
        Event::Progress {
            api_name: name.to_string(),
            progress: value,
            at: "2026-12-02T07:24:23Z".to_string(),
        }
    }

    fn rejected(index: usize, error: &str) -> RejectedEvent {
        RejectedEvent {
            index,
            error: error.to_string(),
        }
    }

    #[test]
    fn all_applied_clears_queue() {
        let events = vec![unlock("first_blood"), progress("beast_hunter", 2)];
        let plan = plan_flush(&events, &[], &std::collections::HashMap::new());

        assert_eq!(plan.applied.len(), 2);
        assert!(plan.kept.is_empty());
        assert!(plan.dropped.is_empty());
        assert!(plan.attempts.is_empty());
    }

    #[test]
    fn rejected_event_stays_in_queue_with_attempt_counter() {
        let events = vec![unlock("first_blood")];
        let plan = plan_flush(&events, &[rejected(0, "UNKNOWN_ACHIEVEMENT")], &std::collections::HashMap::new());

        assert!(plan.applied.is_empty());
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.attempts.get("unlock:first_blood"), Some(&1));
    }

    #[test]
    fn mixed_batch_keeps_only_rejected() {
        let events = vec![unlock("first_blood"), progress("coin_purse", 37)];
        let plan = plan_flush(&events, &[rejected(1, "INVALID_EVENT")], &std::collections::HashMap::new());

        assert_eq!(plan.applied.len(), 1);
        assert!(matches!(plan.applied[0], Event::Unlock { .. }));
        assert_eq!(plan.kept.len(), 1);
        assert!(matches!(plan.kept[0], Event::Progress { .. }));
    }

    #[test]
    fn progress_is_dropped_after_attempt_limit() {
        let mut attempts = std::collections::HashMap::new();
        attempts.insert("progress:coin_purse".to_string(), MAX_EVENT_ATTEMPTS - 1);

        let events = vec![progress("coin_purse", 42)];
        let plan = plan_flush(&events, &[rejected(0, "INVALID_EVENT")], &attempts);

        assert!(plan.kept.is_empty());
        assert_eq!(plan.dropped.len(), 1);
        assert_eq!(plan.dropped[0].1, MAX_EVENT_ATTEMPTS);
    }

    #[test]
    fn unlock_is_never_dropped() {
        // Даже после сотни отказов разблокировка остаётся в очереди: она
        // одноразовая, ждём пока сервер её примет.
        let mut attempts = std::collections::HashMap::new();
        attempts.insert("unlock:first_blood".to_string(), 100);

        let events = vec![unlock("first_blood")];
        let plan = plan_flush(&events, &[rejected(0, "UNKNOWN_ACHIEVEMENT")], &attempts);

        assert!(plan.dropped.is_empty());
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.attempts.get("unlock:first_blood"), Some(&101));
    }

    #[test]
    fn out_of_range_rejection_index_is_ignored() {
        let events = vec![unlock("first_blood")];
        let plan = plan_flush(&events, &[rejected(99, "INVALID_EVENT")], &std::collections::HashMap::new());

        assert_eq!(plan.applied.len(), 1);
        assert!(plan.kept.is_empty());
    }

    #[test]
    fn progress_dedup_keeps_latest_value() {
        let events = vec![
            progress("coin_purse", 10),
            unlock("first_blood"),
            progress("coin_purse", 42),
            progress("coin_purse", 7),
        ];
        let plan = plan_flush(&events, &[rejected(0, "x"), rejected(1, "x"), rejected(2, "x"), rejected(3, "x")], &std::collections::HashMap::new());

        let progress_events: Vec<u32> = plan
            .kept
            .iter()
            .filter_map(|event| match event {
                Event::Progress { progress, .. } => Some(*progress),
                _ => None,
            })
            .collect();
        assert_eq!(progress_events, vec![42]);
        // Unlock в очереди сохраняется
        assert!(plan.kept.iter().any(|event| matches!(event, Event::Unlock { .. })));
    }

    #[test]
    fn event_key_separates_types() {
        assert_eq!(event_key(&unlock("a")), "unlock:a");
        assert_eq!(event_key(&progress("a", 1)), "progress:a");
    }
}