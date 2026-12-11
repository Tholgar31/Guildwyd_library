//! Фоновый рабочий поток SDK: ticket → session, загрузка определений, sync очереди.
//!
//! Версия 0.4.0: `game_id` не передаётся игрой. Сервер возвращает его вместе с
//! `player.id` после обмена одноразового launcher ticket на session token.
//! Постоянный дисковый кэш создаётся только после подтверждения обоих id.

use crate::cache::{AchievementDef, Cache, Event};
use crate::saves::SavesSync;
use serde::Deserialize;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Команды из игрового потока в worker.
pub enum Command {
    Shutdown,
    Flush, // немедленно попробовать установить сессию или слить очередь
    SyncSaves, // GW_SyncSaves: немедленный синк облачных сохранений (спека §3)
}

/// Нотификация для игры (забирается в GW_Tick на потоке игры).
#[derive(Debug, Clone)]
pub struct UnlockNotification {
    pub api_name: String,
    pub title: String,
    pub icon_path: Option<String>,
}

/// Внутренняя идентификация SDK.
#[derive(Debug, Clone)]
pub enum Identity {
    /// Нет ни ticket, ни локально известной идентичности.
    Unknown,
    /// Есть launcher ticket, но сервер ещё не вернул `(game_id, player_id)`.
    PendingLauncherSession,
    /// Прямой запуск executable с ранее подтверждённой локальной идентичностью.
    KnownLocal { game_id: u64, player_id: u64 },
    /// Активная серверная сессия.
    ActiveSession { game_id: u64, player_id: u64 },
}

/// Общее состояние, которое одновременно меняют worker и игровой поток.
pub struct CoreState {
    pub identity: Identity,
    pub cache: Option<Arc<Cache>>,
    /// События, принятые до подтверждения идентичности. Только память процесса:
    /// без player_id их нельзя безопасно сохранять в общий файл.
    pub pending_events: Vec<Event>,
}

pub struct SharedState {
    pub core: Mutex<CoreState>,
    /// Обновлённый список DLC (для GW_IsDlcInstalled).
    pub dlc: Arc<Mutex<Vec<u64>>>,
    /// Новые разблокировки для колбэка игры.
    pub notifications: Arc<Mutex<Vec<UnlockNotification>>>,
    /// Worker поднял активную серверную сессию.
    pub online: Arc<Mutex<bool>>,
    /// Shutdown-флаг: длинные циклы (синк сейвов) прерываются между файлами.
    pub shutdown: Arc<AtomicBool>,
}

impl SharedState {
    fn new(identity: Identity, cache: Option<Arc<Cache>>, dlc: Vec<u64>) -> Self {
        Self {
            core: Mutex::new(CoreState {
                identity,
                cache,
                pending_events: Vec::new(),
            }),
            dlc: Arc::new(Mutex::new(dlc)),
            notifications: Arc::new(Mutex::new(Vec::new())),
            online: Arc::new(Mutex::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub struct WorkerHandle {
    pub tx: Sender<Command>,
    pub shared: Arc<SharedState>,
    pub join: Option<std::thread::JoinHandle<()>>,
}

#[derive(Deserialize)]
struct SessionResponse {
    session_token: String,
    game_id: u64,
    player: SessionPlayer,
}

#[derive(Deserialize)]
struct SessionPlayer {
    id: u64,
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
    identity: Identity,
    ticket: Option<String>,
    branch: Option<String>,
    api_url: String,
    install_id: Option<String>,
    cache: Option<Arc<Cache>>,
) -> WorkerHandle {
    let (tx, rx) = std::sync::mpsc::channel::<Command>();
    let initial_dlc = cache.as_ref().map(|c| c.load_dlc()).unwrap_or_default();
    let shared = Arc::new(SharedState::new(identity, cache, initial_dlc));

    let h = WorkerHandle {
        tx,
        shared: shared.clone(),
        join: None,
    };

    let join = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(ticket, branch, api_url, install_id, rx, shared);
        }));
    });

    WorkerHandle { join: Some(join), ..h }
}

fn run(
    ticket: Option<String>,
    branch: Option<String>,
    api_url: String,
    install_id: Option<String>,
    rx: Receiver<Command>,
    shared: Arc<SharedState>,
) {
    let client = reqwest::blocking::Client::builder()
        // Shutdown и повторная установка сессии не должны надолго блокировать игру.
        .timeout(Duration::from_secs(2))
        .build();

    let Ok(client) = client else {
        set_unknown_and_clear_pending(&shared);
        return;
    };

    // Сессию поднимаем только если лаунчер передал ticket. Для KnownLocal сеть
    // намеренно не используется: без нового ticket нельзя доказать текущего игрока.
    if ticket.is_some() {
        let ticket = ticket.expect("ticket checked above");
        if !bootstrap_session(
            &client,
            &api_url,
            &ticket,
            branch.as_deref(),
            install_id.as_deref(),
            &rx,
            &shared,
        ) {
            return;
        }
    }

    // Подсистема облачных сохранений поднимается только в активной сессии
    // (спека game-sdk-cloud-saves-spec.md §2.2). В KnownLocal сети нет —
    // изменения ждут следующего запуска через лаунчер.
    let mut saves: Option<SavesSync> = None;
    if *shared.online.lock().unwrap() {
        let token = current_session_token(&shared);
        let cache = shared.core.lock().unwrap().cache.clone();
        if let (Some(token), Some(cache)) = (token, cache) {
            saves = SavesSync::bootstrap(
                api_url.clone(),
                token,
                cache,
                shared.shutdown.clone(),
            );
        }
    }

    // Главный цикл: команды + тик подсистемы сейвов + синк очереди раз в 60 с.
    // Короткий таймаут (0.5 с) нужен, чтобы debounce/backoff сейвов срабатывали
    // вовремя, а Shutdown во время длинного цикла не ждал дольше бюджета.
    let mut last_flush = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Command::Shutdown) => {
                // Best-effort flush очереди заливки с бюджетом (спека §4.3).
                if let Some(sync) = saves.as_mut() {
                    sync.shutdown_flush();
                }
                break;
            }
            Ok(Command::SyncSaves) => {
                if let Some(sync) = saves.as_mut() {
                    sync.request_sync();
                }
                // Синк не поднят (нет сессии / SAVES_DISABLED /
                // GW_DISABLE_SAVES=1): файлы на диске никуда не деваются,
                // зальются при следующем запуске через лаунчер (спека §3).
            }
            Ok(Command::Flush) => {
                flush_if_online(&client, &api_url, &shared);
                last_flush = Instant::now();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if let Some(sync) = saves.as_mut() {
            sync.tick();
        }
        if last_flush.elapsed() >= Duration::from_secs(60) {
            flush_if_online(&client, &api_url, &shared);
            last_flush = Instant::now();
        }
    }

    // Финальный best-effort flush. Клиент имеет короткий общий timeout, поэтому
    // shutdown не зависает надолго на HTTP.
    flush_if_online(&client, &api_url, &shared);
}

const BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_secs(5);
const BOOTSTRAP_MAX_ATTEMPTS: u32 = 12;

fn bootstrap_session(
    client: &reqwest::blocking::Client,
    api_url: &str,
    ticket: &str,
    branch: Option<&str>,
    install_id: Option<&str>,
    rx: &Receiver<Command>,
    shared: &Arc<SharedState>,
) -> bool {
    let mut attempts = 0;

    loop {
        match exchange_ticket(client, api_url, ticket, branch) {
            Ok(session) => {
                activate_session(shared, install_id, session);
                load_platform_data(client, api_url, &shared);
                flush_if_online(client, api_url, shared);
                return true;
            }
            Err(SessionError::Invalid) => {
                set_unknown_and_clear_pending(shared);
                return false;
            }
            Err(SessionError::Temporary) => {
                attempts += 1;
                if attempts >= BOOTSTRAP_MAX_ATTEMPTS {
                    set_unknown_and_clear_pending(shared);
                    return false;
                }

                match rx.recv_timeout(BOOTSTRAP_RETRY_DELAY) {
                    Ok(Command::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        clear_pending(shared);
                        return false;
                    }
                    Ok(Command::Flush)
                    | Ok(Command::SyncSaves)
                    | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // Повторяем установку сессии.
                    }
                }
            }
        }
    }
}

fn activate_session(
    shared: &Arc<SharedState>,
    install_id: Option<&str>,
    session: SessionResponse,
) {
    let game_id = session.game_id;
    let player_id = session.player.id;
    let token = session.session_token;

    let cache = match Cache::open_user(game_id, player_id) {
        Ok(cache) => Arc::new(cache),
        Err(err) => {
            eprintln!("[game-sdk] не удалось открыть кэш пользователя: {err}");
            return;
        }
    };

    if let Some(install_id) = install_id {
        if let Err(err) = Cache::save_installation(install_id, game_id, player_id) {
            eprintln!("[game-sdk] не удалось обновить registry установки: {err}");
        }
    }

    let pending = {
        let mut core = shared.core.lock().unwrap();
        let pending = std::mem::take(&mut core.pending_events);
        core.cache = Some(cache.clone());
        core.identity = Identity::ActiveSession { game_id, player_id };
        pending
    };

    for event in pending {
        if let Err(err) = cache.push_event(&event) {
            eprintln!("[game-sdk] событие из pending-очереди потеряно: {err}");
        }
    }

    cache.append_sync_log(&format!(
        "session established game_id={game_id} player_id={player_id}"
    ));

    // Токен живёт только в памяти процесса. Для повторного online-запуска
    // лаунчер выдаёт новый ticket.
    *shared.online.lock().unwrap() = true;
    store_session_token(shared, token);
}

/// Временное хранилище token текущей сессии. Отдельный Mutex нужен потому, что
/// token не должен попадать в локальный кэш пользователя.
fn store_session_token(shared: &Arc<SharedState>, token: String) {
    SESSION_TOKEN.with(|slot| {
        *slot.borrow_mut() = Some(SessionToken {
            shared: shared.clone(),
            token,
        });
    });
}

struct SessionToken {
    shared: Arc<SharedState>,
    token: String,
}

thread_local! {
    static SESSION_TOKEN: std::cell::RefCell<Option<SessionToken>> =
        std::cell::RefCell::new(None);
}

fn current_session_token(shared: &Arc<SharedState>) -> Option<String> {
    SESSION_TOKEN.with(|slot| {
        let guard = slot.borrow();
        guard.as_ref().and_then(|entry| {
            if Arc::ptr_eq(&entry.shared, shared) {
                Some(entry.token.clone())
            } else {
                None
            }
        })
    })
}

fn clear_pending(shared: &Arc<SharedState>) {
    shared.core.lock().unwrap().pending_events.clear();
}

fn set_unknown_and_clear_pending(shared: &Arc<SharedState>) {
    let mut core = shared.core.lock().unwrap();
    core.identity = Identity::Unknown;
    core.cache = None;
    core.pending_events.clear();
    *shared.online.lock().unwrap() = false;
}

fn load_platform_data(
    client: &reqwest::blocking::Client,
    api_url: &str,
    shared: &Arc<SharedState>,
) {
    let Some(token) = current_session_token(shared) else {
        return;
    };
    let cache = shared.core.lock().unwrap().cache.clone();
    let Some(cache) = cache else {
        return;
    };

    if let Some(defs) = fetch_achievements(client, api_url, &token) {
        let _ = cache.save_achievements(&defs);
    }
    if let Some(ids) = fetch_dlc(client, api_url, &token) {
        *shared.dlc.lock().unwrap() = ids.clone();
        let _ = cache.save_dlc(&ids);
    }
    // Уже полученные ачивки — в блок-лист тостов.
    if let Some(names) = fetch_unlocked_names(client, api_url, &token) {
        crate::notify::prefill_emitted(names);
    }
}

fn flush_if_online(client: &reqwest::blocking::Client, api_url: &str, shared: &Arc<SharedState>) {
    if !*shared.online.lock().unwrap() {
        return;
    }
    let Some(token) = current_session_token(shared) else {
        return;
    };
    let cache = shared.core.lock().unwrap().cache.clone();
    let Some(cache) = cache else {
        return;
    };

    flush_queue(
        client,
        api_url,
        &token,
        &cache,
        &shared.notifications,
    );
}

enum SessionError {
    Invalid,
    Temporary,
}

fn exchange_ticket(
    client: &reqwest::blocking::Client,
    api_url: &str,
    ticket: &str,
    branch: Option<&str>,
) -> Result<SessionResponse, SessionError> {
    let mut body = serde_json::json!({
        "ticket": ticket,
        "sdk_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(b) = branch {
        body["branch"] = serde_json::Value::String(b.to_string());
    }

    let response = client
        .post(format!("{api_url}/api/v1/sdk/session"))
        .json(&body)
        .send();

    let response = match response {
        Ok(response) => response,
        Err(_) => return Err(SessionError::Temporary),
    };

    if response.status().is_success() {
        return response
            .json::<SessionResponse>()
            .map_err(|_| SessionError::Invalid);
    }

    let status = response.status().as_u16();
    if status == 401 || status == 409 {
        Err(SessionError::Invalid)
    } else {
        Err(SessionError::Temporary)
    }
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

fn fetch_dlc(client: &reqwest::blocking::Client, api_url: &str, token: &str) -> Option<Vec<u64>> {
    let res = client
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
    applied: Vec<Event>,
    kept: Vec<Event>,
    dropped: Vec<(Event, u32)>,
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

        // Разблокировку не выбрасываем никогда: она одноразовая.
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

/// По прогрессной ачивке оставляем только последнее (максимальное) значение.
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

    for chunk in events.chunks(MAX_BATCH_EVENTS) {
        match send_batch(client, api_url, token, cache, chunk) {
            Some(rejected) => {
                let plan = plan_flush(chunk, &rejected, &attempts);
                attempts.extend(plan.attempts);
                applied.extend(plan.applied);
                dropped.extend(plan.dropped);
                kept.extend(plan.kept);
            }
            None => {
                kept.extend_from_slice(chunk);
            }
        }
    }

    for (event, count) in &dropped {
        let reason = format!("rejected {count} times");
        let _ = cache.push_dropped(event, &reason);
    }

    // Нотификации и тосты — только по применённым сервером событиям.
    let defs = cache.load_achievements();
    let mut notifs = notifications.lock().unwrap();
    for event in &applied {
        if let Event::Unlock { api_name, .. } = event {
            let def = defs.iter().find(|d| &d.api_name == api_name);
            let title = def.map(|d| d.title.clone()).unwrap_or_else(|| api_name.clone());
            crate::notify::unlock_event(
                api_name,
                &title,
                def.and_then(|d| d.icon_url.clone()).as_deref(),
            );
            notifs.push(UnlockNotification {
                api_name: api_name.clone(),
                title,
                icon_path: None,
            });
        }
    }
    drop(notifs);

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
            cache.append_sync_log(&format!("batch={} http={} -> очередь остаётся", events.len(), res.status()));
            return None;
        }
        Err(err) => {
            cache.append_sync_log(&format!("batch={} network_error={err} -> очередь остаётся", events.len()));
            return None;
        }
    };

    match parsed {
        Some(parsed) => {
            cache.append_sync_log(&format!(
                "batch={} http=200 applied={} rejected={}",
                events.len(),
                parsed.applied,
                parsed.rejected.len()
            ));
            Some(parsed.rejected)
        }
        None => {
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
        assert!(plan.kept.iter().any(|event| matches!(event, Event::Unlock { .. })));
    }
}
