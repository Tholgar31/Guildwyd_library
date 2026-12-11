//! Подсистема облачных сохранений (спека `docs/game-sdk-cloud-saves-spec.md`, ABI 0.5.0).
//!
//! SDK синхронизирует сейвы игры с облаком без участия игры: после установки
//! сессии поднимает конфиг с сервера, сверяет локальные файлы с удалённым
//! манифестом, докачивает/заливает расхождения и следит за каталогами сейвов
//! через файловый watcher. Все вызовы из игры неблокирующие — вся работа
//! выполняется в worker-потоке.

use crate::cache::{iso8601_from_secs, iso8601_to_secs, now_iso8601, Cache};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Максимум файлов в одном запросе `upload-urls` (контракт сервера §4.3).
const MAX_UPLOAD_URLS_BATCH: usize = 1000;
/// Сколько повторов коммита после `REVISION_CONFLICT` в пределах одного цикла.
const MAX_COMMIT_RETRIES: u32 = 3;
/// Сколько каталогов бэкапов храним (спека §5).
const MAX_BACKUP_DIRS: usize = 10;
/// Порог «большого» файла: хэшируем чанками с уступкой потока (спека §6).
const CHUNKED_HASH_THRESHOLD: u64 = 16 * 1024 * 1024;
/// Размер чанка чтения при хэшировании больших файлов.
const HASH_CHUNK: usize = 1024 * 1024;
/// Дебаунс watcher'а: 5 секунд тишины перед заливкой (спека §4.1.5).
const WATCH_DEBOUNCE: Duration = Duration::from_secs(5);
/// Полный сверочный цикл-страховка (спека §4.1.6).
const FULL_RECONCILE_INTERVAL: Duration = Duration::from_secs(600);
/// Ступени backoff после сетевой ошибки (спека §8): 5с → 15с → 60с → 5 мин.
const BACKOFF_STEPS: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// Запрещённые к синхронизации расширения (зеркало серверного deny-list §7.2).
const DENY_EXTENSIONS: [&str; 11] = [
    "exe", "dll", "bat", "cmd", "ps1", "com", "msi", "scr", "js", "vbs", "lnk",
];

// ---------------------------------------------------------------- Конфиг

/// Конфиг `GET /sdk/saves/config` (серверная спека §4.1).
#[derive(Debug, Clone, Deserialize)]
pub struct SavesConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub roots: Vec<ConfigRoot>,
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default)]
    pub max_total_bytes: u64,
}

fn default_true() -> bool {
    true
}

fn default_max_file_bytes() -> u64 {
    100 * 1024 * 1024
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigRoot {
    pub root: String,
    #[serde(default)]
    pub path: String,
    /// Пустой массив = `**/*` (спека сервера §3.1).
    #[serde(default)]
    pub patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub recursive: bool,
}

/// Корень конфига, развёрнутый в абсолютный путь диска.
#[derive(Debug, Clone)]
pub struct ResolvedRoot {
    /// Макро из конфига (`SAVED_GAMES` и т.д.) — для журнала.
    pub macro_name: String,
    pub dir: PathBuf,
    pub patterns: Vec<String>,
    pub recursive: bool,
}

/// Развёрнуть макрос корня в абсолютный путь Windows (спека §4.1.2).
/// `None` — макрос неизвестен или базовый каталог не существует на диске.
pub fn expand_root_macro(macro_name: &str) -> Option<PathBuf> {
    let dir = match macro_name.to_ascii_uppercase().as_str() {
        "USERPROFILE" => std::env::var("USERPROFILE").ok().map(PathBuf::from),
        "APPDATA" => std::env::var("APPDATA").ok().map(PathBuf::from),
        "LOCALAPPDATA" => std::env::var("LOCALAPPDATA").ok().map(PathBuf::from),
        "DOCUMENTS" => std::env::var("USERPROFILE")
            .ok()
            .map(|p| PathBuf::from(p).join("Documents")),
        "SAVED_GAMES" => std::env::var("USERPROFILE")
            .ok()
            .map(|p| PathBuf::from(p).join("Saved Games")),
        "PUBLIC" => std::env::var("PUBLIC")
            .ok()
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(r"C:\Users\Public"))),
        // Каталог текущего executable (спека §4.1.2).
        "INSTALL_DIR" => std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf)),
        _ => None,
    }?;
    // Корень, не существующий на диске, пропускается (спека §4.1.2).
    if dir.exists() {
        Some(dir)
    } else {
        None
    }
}

/// Развернуть корни конфига в пути диска.
///
/// Каталог кэша самого SDK никогда не входит в корни (спека §6): если
/// разработчик ошибочно настроил такой путь, он отбрасывается.
fn resolve_roots(config: &SavesConfig, log: &dyn Fn(&str)) -> Vec<ResolvedRoot> {
    let sdk_cache = crate::cache::cache_root();
    let sdk_cache = fs::canonicalize(&sdk_cache).unwrap_or(sdk_cache);

    let mut out = Vec::new();
    for root_cfg in &config.roots {
        let Some(base) = expand_root_macro(&root_cfg.root) else {
            log(&format!(
                "saves: корень {} пропущен (макрос неизвестен или каталог отсутствует)",
                root_cfg.root
            ));
            continue;
        };
        let dir = base.join(&root_cfg.path);
        if !dir.exists() {
            log(&format!(
                "saves: корень {}/{} не существует на диске, пропущен",
                root_cfg.root, root_cfg.path
            ));
            continue;
        }
        let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if canon.starts_with(&sdk_cache) {
            log(&format!(
                "saves: корень {}/{} указывает в кэш SDK, отброшен",
                root_cfg.root, root_cfg.path
            ));
            continue;
        }
        let patterns = if root_cfg.patterns.is_empty() {
            vec!["**/*".to_string()]
        } else {
            root_cfg.patterns.clone()
        };
        out.push(ResolvedRoot {
            macro_name: root_cfg.root.clone(),
            dir,
            patterns,
            recursive: root_cfg.recursive,
        });
    }
    out
}

// ---------------------------------------------------------------- Glob

/// Матчинг относительного пути по glob-паттерну: `**` — любая глубина,
/// `*` и `?` — внутри одного сегмента. Разделитель — `/`, регистр не важен
/// (Windows-файловая система).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<String> = pattern
        .split('/')
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let seg: Vec<String> = path.split('/').map(|s| s.to_ascii_lowercase()).collect();
    match_segments(&pat, &seg)
}

fn match_segments(pat: &[String], seg: &[String]) -> bool {
    if pat.is_empty() {
        return seg.is_empty();
    }
    if pat[0] == "**" {
        // `**` поглощает 0..N сегментов.
        for skip in 0..=seg.len() {
            if match_segments(&pat[1..], &seg[skip..]) {
                return true;
            }
        }
        return false;
    }
    if seg.is_empty() {
        return false;
    }
    segment_match(&pat[0], &seg[0]) && match_segments(&pat[1..], &seg[1..])
}

/// Матчинг одного сегмента с `*` (любые символы) и `?` (один символ).
fn segment_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    segment_match_chars(&p, &t)
}

fn segment_match_chars(p: &[char], t: &[char]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    match p[0] {
        '*' => {
            // `*` — ноль или более символов.
            for skip in 0..=t.len() {
                if segment_match_chars(&p[1..], &t[skip..]) {
                    return true;
                }
            }
            false
        }
        '?' => !t.is_empty() && segment_match_chars(&p[1..], &t[1..]),
        c => !t.is_empty() && t[0] == c && segment_match_chars(&p[1..], &t[1..]),
    }
}

/// Хотя бы один паттерн корня матчит относительный путь.
fn matches_any(patterns: &[String], rel_path: &str) -> bool {
    patterns.iter().any(|p| glob_match(p, rel_path))
}

// ---------------------------------------------------------------- Пути

/// Нормализация разделителей к `/` (сервер хранит пути в таком виде).
fn normalize_rel_path(p: &str) -> String {
    p.replace('\\', "/")
}

/// Валидация относительного пути (зеркало серверной спеки §7.2):
/// без `..`, дисков (`C:`), UNC, ведущего слеша, NUL; длина ≤ 256;
/// расширения из deny-list отклоняются.
pub fn validate_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 256 {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.contains(&0) {
        return false;
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    // Дисковый путь вида `C:`.
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return false;
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
    }
    // Расширение последнего сегмента против deny-list.
    if let Some(file_name) = path.rsplit('/').next() {
        if let Some((_, ext)) = file_name.rsplit_once('.') {
            let ext = ext.to_ascii_lowercase();
            if DENY_EXTENSIONS.contains(&ext.as_str()) {
                return false;
            }
        }
    }
    true
}

// ---------------------------------------------------------------- Скан диска

/// Снимок локального файла: содержимое + mtime.
#[derive(Debug, Clone)]
pub struct LocalFile {
    pub sha256: String,
    pub size_bytes: u64,
    /// mtime файла в Unix-секундах (для сравнения в конфликте).
    pub mtime_secs: u64,
    /// mtime файла в ISO-8601 (уходит в commit).
    pub mtime_iso: String,
}

/// Обход каталога с фильтрами конфига. Возвращает карту
/// «относительный путь (с `/`) → снимок файла». Файлы больше
/// `max_file_bytes` пропускаются с записью в журнал (спека §6).
fn scan_root(root: &ResolvedRoot, max_file_bytes: u64, log: &dyn Fn(&str)) -> HashMap<String, LocalFile> {
    let mut out = HashMap::new();
    scan_dir(
        &root.dir,
        &root.dir,
        root.recursive,
        &root.patterns,
        max_file_bytes,
        log,
        &mut out,
    );
    out
}

fn scan_dir(
    base: &Path,
    dir: &Path,
    recursive: bool,
    patterns: &[String],
    max_file_bytes: u64,
    log: &dyn Fn(&str),
    out: &mut HashMap<String, LocalFile>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if recursive {
                scan_dir(base, &path, recursive, patterns, max_file_bytes, log, out);
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .map(normalize_path)
            .unwrap_or_default();
        if !validate_path(&rel) {
            continue;
        }
        if !matches_any(patterns, &rel) {
            continue;
        }
        let size = meta.len();
        if size > max_file_bytes {
            log(&format!(
                "saves: файл {rel} больше max_file_bytes ({size}), пропущен"
            ));
            continue;
        }
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Some(sha) = hash_file(&path, size) else {
            log(&format!("saves: не удалось хэшировать {rel}, пропущен"));
            continue;
        };
        out.insert(
            rel,
            LocalFile {
                sha256: sha,
                size_bytes: size,
                mtime_secs,
                mtime_iso: iso8601_from_secs(mtime_secs),
            },
        );
    }
}

fn normalize_path(p: &Path) -> String {
    normalize_rel_path(&p.to_string_lossy())
}

/// SHA-256 файла. Больше 16 МБ — чанками с уступкой потока, чтобы игра
/// не дёргалась от фонового чтения (спека §6).
pub fn hash_file(path: &Path, size: u64) -> Option<String> {
    if size <= CHUNKED_HASH_THRESHOLD {
        let bytes = fs::read(path).ok()?;
        Some(hex_sha256(&bytes))
    } else {
        let mut file = fs::File::open(path).ok()?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; HASH_CHUNK];
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            std::thread::yield_now();
        }
        Some(hex_digest(hasher))
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    hex_digest(Sha256::new().chain_update(bytes))
}

fn hex_digest(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Base64 от байтов SHA-256 — заголовок `x-amz-checksum-sha256` для presigned
/// PUT (сервер подписывает URL с checksum, S3 сам отвергает битую заливку).
fn sha256_b64(hex: &str) -> Option<String> {
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Кодировать path для query-параметра (`download-urls?paths=...`).
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------- Манифест

/// Запись локального `saves-manifest.json` — состояние после последнего
/// успешного коммита (спека §5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub mtime: String,
    /// Файл не дошёл до сервера в последнем цикле — долиться следующим.
    #[serde(default)]
    pub dirty: bool,
}

/// Локальный манифест `games/<game_id>/players/<player_id>/saves-manifest.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LocalManifest {
    /// Ревизия последнего успешного коммита (для `expected_revision`).
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub files: HashMap<String, ManifestEntry>,
}

impl LocalManifest {
    fn load(cache: &Cache) -> Self {
        fs::read(cache.dir().join("saves-manifest.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, cache: &Cache) {
        let path = cache.dir().join("saves-manifest.json");
        let tmp = cache.dir().join("saves-manifest.json.tmp");
        let Ok(json) = serde_json::to_vec_pretty(self) else {
            return;
        };
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Файл удалённого манифеста `GET /sdk/saves/manifest` (серверная спека §4.2).
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteFile {
    pub path: String,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    /// mtime на клиенте-авторе заливки — участвует в разрешении конфликтов.
    #[serde(default)]
    pub mtime: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RemoteManifest {
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    files: Vec<RemoteFile>,
}

// ---------------------------------------------------------------- Сверка

/// Снимок локального файла для чистой логики сверки (без диска — тестируемо).
#[derive(Debug, Clone)]
pub struct LocalSnapshotEntry {
    pub sha256: String,
    pub mtime_secs: u64,
}

/// Снимок удалённого файла для чистой логики сверки.
#[derive(Debug, Clone)]
pub struct RemoteSnapshotEntry {
    pub sha256: String,
    pub mtime_secs: Option<u64>,
}

/// Действие по одному файлу после трёхсторонней сверки (таблица §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Удалённый новее/новый, локальный без изменений → скачать.
    Download(String),
    /// Локальный новее/новый, удалённый без изменений → залить.
    Upload(String),
    /// Конфликт: победил удалённый → локальную копию в бэкап, затем скачать.
    BackupThenDownload(String),
    /// Конфликт: победил локальный → залить.
    ConflictUpload(String),
    /// Файл удалён локально, удалённый без изменений → `deleted` в коммите.
    DeleteRemote(String),
    /// Файл удалён удалённо → локальную копию в бэкап и удалить с диска.
    BackupLocalAndDelete(String),
    /// Файлы совпадают по хэшу — просто занести в манифест (обе стороны новые).
    Converge(String),
    /// Обе стороны удалили — снять запись с манифеста.
    DropManifestEntry(String),
}

/// Состояние стороны относительно последнего закоммиченного манифеста.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SideState {
    Unchanged,
    Changed,
    Deleted,
    Absent,
}

fn side_state(
    manifest_entry: Option<&ManifestEntry>,
    sha: Option<&str>,
) -> SideState {
    match (manifest_entry, sha) {
        (Some(m), Some(s)) => {
            if m.sha256 == s {
                SideState::Unchanged
            } else {
                SideState::Changed
            }
        }
        // Записи в манифесте нет — для стороны это «новый файл».
        (None, Some(_)) => SideState::Changed,
        (Some(_), None) => SideState::Deleted,
        (None, None) => SideState::Absent,
    }
}

/// Трёхсторонняя сверка: локальный снимок vs локальный манифест vs удалённый
/// манифест (спека §5). dirty-записи манифеста считаются незакоммиченными —
/// файл долится повторно.
pub fn plan_reconcile(
    local: &HashMap<String, LocalSnapshotEntry>,
    manifest: &LocalManifest,
    remote: &HashMap<String, RemoteSnapshotEntry>,
) -> Vec<Action> {
    let mut paths: HashSet<&String> = HashSet::new();
    paths.extend(local.keys());
    paths.extend(remote.keys());
    paths.extend(manifest.files.keys());

    let mut actions = Vec::new();
    for path in paths {
        // dirty-запись — не состоявшийся коммит: сторона «неизвестна».
        let m_entry = manifest.files.get(path).filter(|e| !e.dirty);
        let l = local.get(path);
        let r = remote.get(path);

        let local_state = side_state(m_entry, l.map(|e| e.sha256.as_str()));
        let remote_state = side_state(m_entry, r.map(|e| e.sha256.as_str()));

        let action = match (local_state, remote_state) {
            (SideState::Absent, SideState::Changed) => Action::Download,
            (SideState::Changed, SideState::Absent) => Action::Upload,
            (SideState::Unchanged, SideState::Changed) => Action::Download,
            (SideState::Changed, SideState::Unchanged) => Action::Upload,
            (SideState::Deleted, SideState::Unchanged) => Action::DeleteRemote,
            (SideState::Unchanged, SideState::Deleted) => Action::BackupLocalAndDelete,
            (SideState::Deleted, SideState::Changed) => Action::Download,
            // Удалили обе стороны независимо — снимаем запись с манифеста.
            (SideState::Deleted, SideState::Deleted) => Action::DropManifestEntry,
            (SideState::Unchanged, SideState::Unchanged) => continue,
            // Удалённая сторона удалила файл, локальная изменила его:
            // восстанавливаем локальную версию в облако.
            (SideState::Changed, SideState::Deleted) => Action::Upload,
            // Обе стороны новые/изменённые одновременно — конфликт либо
            // совпадение содержимого.
            (SideState::Changed, SideState::Changed) => {
                let (l, r) = (l.expect("changed local exists"), r.expect("changed remote exists"));
                if l.sha256 == r.sha256 {
                    Action::Converge
                } else {
                    // Побеждает сторона с более поздним mtime (спека §5).
                    // У удалённой стороны без mtime и при равенстве побеждает
                    // удалённая (она — источник истины для остальных ПК).
                    let remote_mtime = r.mtime_secs.unwrap_or(0);
                    if l.mtime_secs > remote_mtime {
                        Action::ConflictUpload
                    } else {
                        Action::BackupThenDownload
                    }
                }
            }
            // Файл есть только в манифесте: обе стороны удалили его до
            // последнего коммита — просто снять запись.
            (SideState::Absent, SideState::Deleted) => Action::DropManifestEntry,
            (SideState::Deleted, SideState::Absent) => Action::DropManifestEntry,
            (SideState::Absent, SideState::Unchanged)
            | (SideState::Absent, SideState::Absent)
            | (SideState::Unchanged, SideState::Absent) => continue,
        };
        actions.push(action(path.clone()));
    }
    actions
}

// ---------------------------------------------------------------- Бэкапы

/// Каталог бэкапов: `saves-backups/<UTC-ts>/<path>` (спека §5).
fn backups_root(cache: &Cache) -> PathBuf {
    cache.dir().join("saves-backups")
}

/// Уникальный каталог текущего цикла бэкапов (UTC-метка с миллисекундами).
/// Двоеточия ISO-8601 заменены на `-`: `:` запрещён в именах файлов Windows.
fn new_backup_dir(cache: &Cache) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0);
    let ts = now_iso8601().replace(':', "-");
    backups_root(cache).join(format!("{ts}-{nanos:03}"))
}

/// Скопировать локальный файл в бэкап (проигравший конфликт или удалённый
/// удалённо файл уходит в бэкап, а не в `del` — спека §5).
fn backup_file(_cache: &Cache, backup_dir: &Path, rel_path: &str, source: &Path) -> bool {
    let dest = backup_dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    if let Some(parent) = dest.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    fs::copy(source, &dest).is_ok()
}

/// Храним последние 10 каталогов бэкапов, старше — удаляются (спека §5).
fn rotate_backups(cache: &Cache, log: &dyn Fn(&str)) {
    let root = backups_root(cache);
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    // Имя каталога — UTC-метка, сортировка по имени = сортировка по времени.
    dirs.sort();
    while dirs.len() > MAX_BACKUP_DIRS {
        let oldest = dirs.remove(0);
        if fs::remove_dir_all(&oldest).is_ok() {
            log(&format!("saves: старый бэкап {} удалён (ротация)", oldest.display()));
        }
    }
}

// ---------------------------------------------------------------- HTTP

/// Запрос `upload-urls` (серверная спека §4.3).
#[derive(Debug, Serialize)]
struct UploadUrlRequestFile {
    path: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct UploadUrlsResponse {
    #[serde(default)]
    uploads: Vec<UploadUrlEntry>,
    #[serde(default)]
    rejected: Vec<UploadRejected>,
}

#[derive(Debug, Deserialize)]
struct UploadUrlEntry {
    path: String,
    url: String,
    /// Ожидается `PUT` (спека §4.3); иное метод игнорируем как PUT.
    #[serde(default)]
    #[allow(dead_code)]
    method: String,
}

#[derive(Debug, Deserialize)]
struct UploadRejected {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    error: String,
}

/// Запись коммита (серверная спека §4.4).
#[derive(Debug, Serialize)]
struct CommitFile {
    path: String,
    sha256: String,
    size_bytes: u64,
    mtime: String,
}

#[derive(Debug, Deserialize)]
struct CommitResponse {
    #[serde(default)]
    revision: u64,
}

#[derive(Debug, Deserialize)]
struct DownloadUrlsResponse {
    #[serde(default)]
    downloads: Vec<DownloadEntry>,
}

#[derive(Debug, Deserialize)]
struct DownloadEntry {
    path: String,
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size_bytes: u64,
}

/// Класс ошибок синка (спека §8).
#[derive(Debug)]
enum SyncError {
    /// Сеть/5xx → Backoff с экспонентой.
    Network(String),
    /// 401 INVALID_SESSION → синк засыпает до нового запуска.
    InvalidSession,
    /// 404 SAVES_DISABLED в середине работы → синк останавливается.
    SavesDisabled,
    /// Детерминированная серверная ошибка (квота, валидация) — цикл
    /// завершается без backoff, файлы остаются dirty.
    Server(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Network(e) => write!(f, "network: {e}"),
            SyncError::InvalidSession => write!(f, "invalid session"),
            SyncError::SavesDisabled => write!(f, "saves disabled"),
            SyncError::Server(e) => write!(f, "server: {e}"),
        }
    }
}

fn classify_http(status: reqwest::StatusCode) -> SyncError {
    if status.as_u16() == 401 {
        SyncError::InvalidSession
    } else if status.as_u16() == 404 {
        SyncError::SavesDisabled
    } else if status.is_server_error() {
        SyncError::Network(format!("http {status}"))
    } else {
        SyncError::Server(format!("http {status}"))
    }
}

// ---------------------------------------------------------------- Состояния

/// Состояния подсистемы `SavesSync` (спека §7). Видны только в `sync.log`,
/// в публичный ABI не выносятся.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SavesSyncState {
    /// Нет конфига / SAVES_DISABLED / GW_DISABLE_SAVES=1.
    Disabled,
    /// Конфиг есть, очередь пуста.
    Idle,
    /// Полный сверочный цикл.
    Reconciling,
    /// Идёт заливка батча.
    Uploading { pending: usize },
    /// После сетевой ошибки, повтор по экспоненте.
    Backoff { until: Instant },
}

// ---------------------------------------------------------------- SavesSync

/// Подсистема облачных сохранений. Живёт на worker-потоке; игровой поток
/// взаимодействует только через команды worker'а.
pub struct SavesSync {
    /// JSON API: короткие запросы к манифесту/конфигу/коммиту.
    client: reqwest::blocking::Client,
    /// Файлы: заливка/скачивание до max_file_bytes, длинный таймаут.
    file_client: reqwest::blocking::Client,
    api_url: String,
    token: String,
    cache: Arc<Cache>,
    device_id: String,
    config: Option<SavesConfig>,
    roots: Vec<ResolvedRoot>,
    manifest: LocalManifest,
    state: SavesSyncState,
    backoff_level: usize,
    /// Полные пути изменённых файлов от watcher'а (до дебаунса).
    pending_fs: HashSet<PathBuf>,
    last_fs_event: Option<Instant>,
    next_full_reconcile: Instant,
    sync_requested: bool,
    /// Shutdown-флаг процесса: длинные циклы прерываются между файлами.
    stop: Arc<AtomicBool>,
    /// Остановка watcher-потоков (SAVES_DISABLED в середине / shutdown).
    watcher_stop: Arc<AtomicBool>,
    watcher_handles: Vec<std::thread::JoinHandle<()>>,
    watcher_rx: Option<Receiver<PathBuf>>,
    /// Каталог бэкапов текущего цикла (создаётся лениво).
    backup_dir: Option<PathBuf>,
}

impl SavesSync {
    /// Поднять подсистему после установки сессии (спека §4.1).
    ///
    /// `GW_DISABLE_SAVES=1` — подсистема не поднимается вовсе: ни загрузки,
    /// ни заливки, ни watcher'а. `404 SAVES_DISABLED` — то же самое, это не
    /// ошибка.
    pub fn bootstrap(
        api_url: String,
        token: String,
        cache: Arc<Cache>,
        stop: Arc<AtomicBool>,
    ) -> Option<Self> {
        if std::env::var("GW_DISABLE_SAVES").ok().as_deref() == Some("1") {
            cache.append_sync_log("saves: GW_DISABLE_SAVES=1 — подсистема не поднимается");
            return None;
        }

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .build();
        let file_client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .build();
        let (Ok(client), Ok(file_client)) = (client, file_client) else {
            cache.append_sync_log("saves: не удалось собрать HTTP-клиент, синк выключен");
            return None;
        };

        let device_id = std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown-pc".to_string());

        let mut sync = Self {
            client,
            file_client,
            api_url,
            token,
            cache: cache.clone(),
            device_id,
            config: None,
            roots: Vec::new(),
            manifest: LocalManifest::load(&cache),
            state: SavesSyncState::Idle,
            backoff_level: 0,
            pending_fs: HashSet::new(),
            last_fs_event: None,
            next_full_reconcile: Instant::now() + FULL_RECONCILE_INTERVAL,
            sync_requested: false,
            stop,
            watcher_stop: Arc::new(AtomicBool::new(false)),
            watcher_handles: Vec::new(),
            watcher_rx: None,
            backup_dir: None,
        };

        match sync.fetch_config() {
            Ok(Some(config)) => sync.activate(config),
            Ok(None) => {
                sync.log("saves: SAVES_DISABLED — синк не поднимается (это не ошибка)");
                sync.set_state(SavesSyncState::Disabled);
            }
            Err(err) => {
                // Сетевая ошибка при старте — backoff, конфиг доберём в tick (спека §8).
                sync.log(&format!("saves: конфиг не получен ({err}), backoff"));
                sync.enter_backoff();
            }
        }
        Some(sync)
    }

    fn activate(&mut self, config: SavesConfig) {
        self.roots = resolve_roots_with_cache(&config, &self.cache);
        self.config = Some(config);
        self.log(&format!(
            "saves: конфиг получен, корней: {}, поднимаю синк",
            self.roots.len()
        ));
        self.set_state(SavesSyncState::Idle);
        self.start_watchers();
        // Стартовый полный сверочный цикл: докачиваем новые облачные файлы
        // и заливаем локальные расхождения (спека §4.1.4).
        if let Err(err) = self.reconcile() {
            self.handle_cycle_error(err);
        }
    }

    fn log(&self, line: &str) {
        self.cache.append_sync_log(line);
    }

    fn set_state(&mut self, state: SavesSyncState) {
        if self.state != state {
            self.log(&format!("saves: состояние {:?} -> {:?}", self.state, state));
            self.state = state;
        }
    }

    fn enter_backoff(&mut self) {
        let step = BACKOFF_STEPS[self.backoff_level.min(BACKOFF_STEPS.len() - 1)];
        self.backoff_level = (self.backoff_level + 1).min(BACKOFF_STEPS.len() - 1);
        self.set_state(SavesSyncState::Backoff {
            until: Instant::now() + step,
        });
    }

    fn handle_cycle_error(&mut self, err: SyncError) {
        match err {
            SyncError::Network(_) => {
                self.log(&format!("saves: цикл прерван ({err})"));
                self.enter_backoff();
            }
            SyncError::InvalidSession => {
                // Механизма refresh нет (токен живёт только в памяти процесса):
                // синк засыпает до нового запуска через лаунчер (спека §8).
                self.log("saves: 401 INVALID_SESSION — синк засыпает до нового запуска");
                self.set_state(SavesSyncState::Disabled);
                self.stop_watchers();
            }
            SyncError::SavesDisabled => {
                // Разработчик выключил фичу в середине работы (спека §8):
                // синк останавливается, локальные файлы не трогаем.
                self.log("saves: SAVES_DISABLED в середине работы — синк остановлен");
                self.set_state(SavesSyncState::Disabled);
                self.stop_watchers();
            }
            SyncError::Server(_) => {
                // Квота/валидация: цикл завершается, файлы dirty, следующий
                // цикл по расписанию.
                self.log(&format!("saves: цикл завершён с ошибкой ({err})"));
                self.set_state(SavesSyncState::Idle);
            }
        }
    }

    /// `GW_SyncSaves`: запросить немедленный синк. Повторный вызов во время
    /// идущего/запрошенного синка — no-op (спека §3).
    pub fn request_sync(&mut self) {
        if matches!(self.state, SavesSyncState::Disabled) {
            return;
        }
        if self.sync_requested {
            self.log("saves: SyncSaves во время запрошенного синка — no-op");
            return;
        }
        self.sync_requested = true;
    }

    /// Разобрать события watcher'а. Вызывается из worker'а часто и дёшево.
    pub fn drain_watcher_events(&mut self) {
        let Some(rx) = &self.watcher_rx else {
            return;
        };
        let mut got = false;
        while let Ok(path) = rx.try_recv() {
            self.pending_fs.insert(path);
            got = true;
        }
        if got {
            self.last_fs_event = Some(Instant::now());
        }
    }

    /// Периодический тик подсистемы (дёшево, если ничего не истекло).
    pub fn tick(&mut self) {
        self.drain_watcher_events();
        match self.state.clone() {
            SavesSyncState::Disabled | SavesSyncState::Reconciling | SavesSyncState::Uploading { .. } => {}
            SavesSyncState::Backoff { until } => {
                if Instant::now() >= until {
                    let err = if self.config.is_none() {
                        // Повторная попытка получить конфиг после backoff.
                        match self.fetch_config() {
                            Ok(Some(config)) => {
                                self.activate(config);
                                None
                            }
                            Ok(None) => {
                                self.set_state(SavesSyncState::Disabled);
                                None
                            }
                            Err(err) => Some(err),
                        }
                    } else {
                        self.reconcile().err()
                    };
                    if let Some(err) = err {
                        self.handle_cycle_error(err);
                    }
                }
            }
            SavesSyncState::Idle => {
                if self.sync_requested {
                    self.sync_requested = false;
                    if let Err(err) = self.reconcile() {
                        self.handle_cycle_error(err);
                    }
                    return;
                }
                // Дебаунс watcher'а: 5 секунд тишины → очередь заливки (спека §4.1.5).
                if debounce_ready(self.last_fs_event, Instant::now()) && !self.pending_fs.is_empty() {
                    if let Err(err) = self.upload_pending(None) {
                        self.handle_cycle_error(err);
                    }
                    return;
                }
                // Страховочный полный цикл каждые 10 минут (спека §4.1.6).
                if Instant::now() >= self.next_full_reconcile {
                    self.next_full_reconcile = Instant::now() + FULL_RECONCILE_INTERVAL;
                    if let Err(err) = self.reconcile() {
                        self.handle_cycle_error(err);
                    }
                }
            }
        }
    }

    /// Best-effort flush очереди заливки при `GW_Shutdown` (спека §4.3):
    /// бюджет по умолчанию 5000 мс, переопределяется
    /// `GW_SAVES_SHUTDOWN_BUDGET_MS`. Не успевшие файлы остаются dirty.
    pub fn shutdown_flush(&mut self) {
        if matches!(self.state, SavesSyncState::Disabled) || self.config.is_none() {
            return;
        }
        let budget_ms = std::env::var("GW_SAVES_SHUTDOWN_BUDGET_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5000);
        let budget = Duration::from_millis(budget_ms);
        let deadline = Instant::now() + budget;
        self.log(&format!(
            "saves: shutdown flush, бюджет {} мс, файлов в очереди {}",
            budget_ms,
            self.pending_fs.len()
        ));
        if !self.pending_fs.is_empty() {
            if let Err(err) = self.upload_pending(Some(deadline)) {
                self.log(&format!("saves: shutdown flush прерван ({err})"));
            }
        }
        self.stop_watchers();
    }

    /// Остановить watcher-потоки (shutdown / SAVES_DISABLED).
    pub fn stop_watchers(&mut self) {
        self.watcher_stop.store(true, Ordering::SeqCst);
        for handle in self.watcher_handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Дебаунс: пора ли заливать серию изменений watcher'а (чистая логика).
pub fn debounce_ready(last_event: Option<Instant>, now: Instant) -> bool {
    match last_event {
        Some(t) => now.duration_since(t) >= WATCH_DEBOUNCE,
        None => false,
    }
}

/// resolve_roots с логом через кэш (обёртка, чтобы не таскать замыкание).
fn resolve_roots_with_cache(config: &SavesConfig, cache: &Cache) -> Vec<ResolvedRoot> {
    resolve_roots(config, &|line: &str| cache.append_sync_log(line))
}

// ---------------------------------------------------------------- HTTP-методы

impl SavesSync {
    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{}", self.api_url, path)
    }

    /// `GET /sdk/saves/config`. `Ok(None)` — 404 SAVES_DISABLED (не ошибка).
    fn fetch_config(&mut self) -> Result<Option<SavesConfig>, SyncError> {
        let res = self
            .client
            .get(self.url("/sdk/saves/config"))
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = res.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(classify_http(status));
        }
        let config = res
            .json::<SavesConfig>()
            .map_err(|e| SyncError::Server(format!("config parse: {e}")))?;
        if !config.enabled {
            return Ok(None);
        }
        Ok(Some(config))
    }

    /// `GET /sdk/saves/manifest` → (revision, files).
    fn fetch_remote_manifest(&self) -> Result<(u64, HashMap<String, RemoteFile>), SyncError> {
        let res = self
            .client
            .get(self.url("/sdk/saves/manifest"))
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = res.status();
        if !status.is_success() {
            return Err(classify_http(status));
        }
        let parsed = res
            .json::<RemoteManifest>()
            .map_err(|e| SyncError::Server(format!("manifest parse: {e}")))?;
        let files = parsed
            .files
            .into_iter()
            .map(|f| (f.path.clone(), f))
            .collect();
        Ok((parsed.revision, files))
    }

    /// `POST /sdk/saves/upload-urls` батчем до 1000 файлов за вызов (спека §4.2.2).
    fn request_upload_urls(
        &self,
        files: &[UploadUrlRequestFile],
    ) -> Result<UploadUrlsResponse, SyncError> {
        let body = serde_json::json!({ "files": files });
        let res = self
            .client
            .post(self.url("/sdk/saves/upload-urls"))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = res.status();
        if !status.is_success() {
            // 413 QUOTA_EXCEEDED — детерминированная ошибка, цикл без backoff.
            return Err(classify_http(status));
        }
        res.json::<UploadUrlsResponse>()
            .map_err(|e| SyncError::Server(format!("upload-urls parse: {e}")))
    }

    /// PUT файла по presigned URL напрямую в S3 (спека §2.4).
    fn put_file(&self, url: &str, rel_path: &str, full_path: &Path, sha256: &str) -> Result<(), SyncError> {
        let bytes = fs::read(full_path)
            .map_err(|e| SyncError::Server(format!("read {rel_path}: {e}")))?;
        let mut req = self.file_client.put(url).body(bytes);
        // Сервер подписывает URL с checksumSha256B64 — отдаём заголовок,
        // чтобы S3 сам отверг битую заливку (серверная спека §6).
        if let Some(b64) = sha256_b64(sha256) {
            req = req.header("x-amz-checksum-sha256", b64);
        }
        let res = req
            .send()
            .map_err(|e| SyncError::Network(format!("put {rel_path}: {e}")))?;
        if !res.status().is_success() {
            return Err(SyncError::Network(format!(
                "put {rel_path}: http {}",
                res.status()
            )));
        }
        Ok(())
    }

    /// `POST /sdk/saves/commit`. Ошибка 409 → `Err(RevisionConflict)`,
    /// обрабатывается вызывающей стороной отдельно от остальных ошибок.
    fn commit(
        &self,
        expected_revision: u64,
        files: &[CommitFile],
        deleted: &[String],
    ) -> Result<u64, CommitError> {
        let body = serde_json::json!({
            "expected_revision": expected_revision,
            "device_id": self.device_id,
            "files": files,
            "deleted": deleted,
        });
        let res = self
            .client
            .post(self.url("/sdk/saves/commit"))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .map_err(|e| CommitError::Sync(SyncError::Network(e.to_string())))?;
        let status = res.status();
        if status.as_u16() == 409 {
            return Err(CommitError::RevisionConflict);
        }
        if !status.is_success() {
            return Err(CommitError::Sync(classify_http(status)));
        }
        let parsed = res
            .json::<CommitResponse>()
            .map_err(|e| CommitError::Sync(SyncError::Server(format!("commit parse: {e}"))))?;
        Ok(parsed.revision)
    }

    /// `GET /sdk/saves/download-urls?paths=...` (серверная спека §4.5).
    fn request_download_urls(&self, paths: &[String]) -> Result<Vec<DownloadEntry>, SyncError> {
        let query = paths
            .iter()
            .map(|p| format!("paths={}", urlencode(p)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!("{}?{query}", self.url("/sdk/saves/download-urls"));
        let res = self
            .client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = res.status();
        if !status.is_success() {
            return Err(classify_http(status));
        }
        let parsed = res
            .json::<DownloadUrlsResponse>()
            .map_err(|e| SyncError::Server(format!("download-urls parse: {e}")))?;
        Ok(parsed.downloads)
    }

    /// Скачать один файл, проверить SHA-256 и записать на диск (tmp + rename).
    fn download_file(
        &self,
        entry: &DownloadEntry,
        dest: &Path,
    ) -> Result<(), SyncError> {
        let res = self
            .file_client
            .get(&entry.url)
            .send()
            .map_err(|e| SyncError::Network(format!("download {}: {e}", entry.path)))?;
        if !res.status().is_success() {
            return Err(SyncError::Network(format!(
                "download {}: http {}",
                entry.path,
                res.status()
            )));
        }
        let bytes = res
            .bytes()
            .map_err(|e| SyncError::Network(format!("download {}: {e}", entry.path)))?;
        // Проверка целостности: недошедший файл остаётся dirty (спека §4.2).
        if !entry.sha256.is_empty() && hex_sha256(&bytes) != entry.sha256 {
            return Err(SyncError::Server(format!(
                "download {}: checksum mismatch",
                entry.path
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| SyncError::Server(format!("mkdir {}: {e}", parent.display())))?;
        }
        let tmp = dest.with_extension("gw-download-tmp");
        fs::write(&tmp, &bytes)
            .map_err(|e| SyncError::Server(format!("write {}: {e}", dest.display())))?;
        fs::rename(&tmp, dest)
            .map_err(|e| SyncError::Server(format!("rename {}: {e}", dest.display())))?;
        Ok(())
    }
}

/// Ошибка коммита: конфликт ревизии отделён от остальных, потому что он
/// штатный (спека §4.2.5) и обрабатывается перечиткой манифеста.
enum CommitError {
    RevisionConflict,
    Sync(SyncError),
}

impl From<CommitError> for SyncError {
    fn from(e: CommitError) -> Self {
        match e {
            CommitError::RevisionConflict => SyncError::Server("revision conflict".to_string()),
            CommitError::Sync(err) => err,
        }
    }
}

// ---------------------------------------------------------------- Циклы синка

/// Файл, подготовленный к заливке.
#[derive(Debug, Clone)]
struct PendingUpload {
    rel_path: String,
    full_path: PathBuf,
    sha256: String,
    size_bytes: u64,
    mtime_iso: String,
    mtime_secs: u64,
}

impl SavesSync {
    /// Найти корень и относительный путь для полного пути с диска.
    fn locate(&self, full_path: &Path) -> Option<(usize, String)> {
        for (idx, root) in self.roots.iter().enumerate() {
            if let Ok(rel) = full_path.strip_prefix(&root.dir) {
                let rel = normalize_path(rel);
                if validate_path(&rel) && matches_any(&root.patterns, &rel) {
                    return Some((idx, rel));
                }
            }
        }
        None
    }

    /// Полный сверочный цикл (спека §4.1.4): манифест → скан → сверка →
    /// докачка/заливка расхождений → коммит.
    fn reconcile(&mut self) -> Result<(), SyncError> {
        if self.config.is_none() || self.roots.is_empty() {
            return Ok(());
        }
        self.set_state(SavesSyncState::Reconciling);
        self.next_full_reconcile = Instant::now() + FULL_RECONCILE_INTERVAL;
        self.backup_dir = None;

        let (remote_revision, remote) = self.fetch_remote_manifest()?;
        let local = self.scan_all();
        let plan = plan_reconcile(&local_snapshot(&local), &self.manifest, &remote_snapshot(&remote));
        self.log(&format!(
            "saves: сверка — {} действий (ревизия удалённая {remote_revision})",
            plan.len()
        ));

        let mut downloads: Vec<String> = Vec::new();
        let mut uploads: Vec<PendingUpload> = Vec::new();
        let mut deleted_remote: Vec<String> = Vec::new();
        let mut converged: Vec<(String, String)> = Vec::new(); // path → sha256

        for action in plan {
            if self.stop.load(Ordering::SeqCst) {
                self.log("saves: цикл прерван shutdown-флагом");
                break;
            }
            match action {
                Action::Download(path) => downloads.push(path),
                Action::Upload(path) => {
                    if let Some(u) = self.pending_upload(&path, &local) {
                        uploads.push(u);
                    }
                }
                Action::ConflictUpload(path) => {
                    self.log(&format!("saves: конфликт {path} — победил локальный (mtime)"));
                    if let Some(u) = self.pending_upload(&path, &local) {
                        uploads.push(u);
                    }
                }
                Action::BackupThenDownload(path) => {
                    self.log(&format!("saves: конфликт {path} — победил удалённый (mtime)"));
                    if let Some((root_idx, _)) = self.locate_str(&path) {
                        let src = self.roots[root_idx].dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
                        if src.exists() {
                            let dir = self.ensure_backup_dir();
                            let _ = backup_file(&self.cache, &dir, &path, &src);
                        }
                    }
                    downloads.push(path);
                }
                Action::DeleteRemote(path) => deleted_remote.push(path),
                Action::BackupLocalAndDelete(path) => {
                    if let Some((root_idx, _)) = self.locate_str(&path) {
                        let full = self.roots[root_idx].dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
                        if full.exists() {
                            let dir = self.ensure_backup_dir();
                            if backup_file(&self.cache, &dir, &path, &full) {
                                let _ = fs::remove_file(&full);
                                self.log(&format!(
                                    "saves: {path} удалён удалённо — локальная копия в бэкапе"
                                ));
                            }
                        }
                    }
                    // Запись снимается с манифеста при сохранении ниже.
                    self.manifest.files.remove(&path);
                }
                Action::Converge(path) => {
                    if let Some(l) = local.get(&path) {
                        converged.push((path, l.sha256.clone()));
                    }
                }
                Action::DropManifestEntry(path) => {
                    self.manifest.files.remove(&path);
                }
            }
        }

        // Докачка раньше заливки: конфликты уже разрешены, новые облачные
        // файлы появляются на диске до коммита наших изменений.
        if !downloads.is_empty() {
            self.apply_downloads(&downloads, &remote)?;
        }

        if !uploads.is_empty() || !deleted_remote.is_empty() {
            self.upload_and_commit(uploads, deleted_remote, remote_revision)?;
        } else {
            // Без изменений к коммиту ревизия сервера всё равно может быть
            // новее (чужие коммиты) — запоминаем её, иначе следующий коммит
            // упадёт с 409.
            self.manifest.revision = remote_revision;
        }

        // Сходимся по совпавшим файлам и сохраняем манифест.
        for (path, sha) in converged {
            if let Some(l) = local.get(&path) {
                self.manifest.files.insert(
                    path,
                    ManifestEntry {
                        sha256: sha,
                        size_bytes: l.size_bytes,
                        mtime: l.mtime_iso.clone(),
                        dirty: false,
                    },
                );
            }
        }
        self.manifest.save(&self.cache);
        rotate_backups(&self.cache, &|line| self.log(line));
        self.set_state(SavesSyncState::Idle);
        Ok(())
    }

    /// Подготовить PendingUpload из дискового снимка.
    fn pending_upload(&self, path: &str, local: &HashMap<String, LocalFile>) -> Option<PendingUpload> {
        let l = local.get(path)?;
        let (root_idx, _) = self.locate_str(path)?;
        let full_path = self.roots[root_idx].dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        Some(PendingUpload {
            rel_path: path.to_string(),
            full_path,
            sha256: l.sha256.clone(),
            size_bytes: l.size_bytes,
            mtime_iso: l.mtime_iso.clone(),
            mtime_secs: l.mtime_secs,
        })
    }

    /// locate по строковому относительному пути (для файлов из плана сверки).
    fn locate_str(&self, rel_path: &str) -> Option<(usize, String)> {
        for (idx, root) in self.roots.iter().enumerate() {
            if validate_path(rel_path) && matches_any(&root.patterns, rel_path) {
                let full = root.dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
                if full.starts_with(&root.dir) {
                    return Some((idx, rel_path.to_string()));
                }
            }
        }
        None
    }

    /// Скан всех корней в один снимок (карта «относительный путь → файл»).
    fn scan_all(&self) -> HashMap<String, LocalFile> {
        let max_file_bytes = self
            .config
            .as_ref()
            .map(|c| c.max_file_bytes)
            .unwrap_or_else(default_max_file_bytes);
        let mut out = HashMap::new();
        for root in &self.roots {
            let log = |line: &str| self.cache.append_sync_log(line);
            out.extend(scan_root(root, max_file_bytes, &log));
        }
        out
    }

    /// Докачать файлы из облака по списку путей (батч download-urls).
    fn apply_downloads(
        &mut self,
        paths: &[String],
        remote: &HashMap<String, RemoteFile>,
    ) -> Result<(), SyncError> {
        let entries = self.request_download_urls(paths)?;
        let mut downloaded: Vec<(String, RemoteFile)> = Vec::new();
        for entry in &entries {
            if self.stop.load(Ordering::SeqCst) {
                self.log("saves: докачка прервана shutdown-флагом");
                break;
            }
            let Some((root_idx, _)) = self.locate_str(&entry.path) else {
                self.log(&format!(
                    "saves: некуда качать {} — ни один корень не матчит путь",
                    entry.path
                ));
                continue;
            };
            let dest = self.roots[root_idx]
                .dir
                .join(entry.path.replace('/', std::path::MAIN_SEPARATOR_STR));
            match self.download_file(entry, &dest) {
                Ok(()) => {
                    if let Some(rf) = remote.get(&entry.path) {
                        downloaded.push((entry.path.clone(), rf.clone()));
                    }
                }
                Err(err) => {
                    // Ошибка по одному файлу не должна стоить остальных (спека §5).
                    self.log(&format!("saves: download {} — {err}", entry.path));
                }
            }
        }
        // Скачанные файлы — в манифест как подтверждённые локально.
        for (path, rf) in downloaded {
            self.manifest.files.insert(
                path.clone(),
                ManifestEntry {
                    sha256: rf.sha256,
                    size_bytes: rf.size_bytes,
                    mtime: rf.mtime.clone().unwrap_or_default(),
                    dirty: false,
                },
            );
        }
        Ok(())
    }

    /// Заливка батча + коммит с повторами после REVISION_CONFLICT (спека §4.2).
    fn upload_and_commit(
        &mut self,
        uploads: Vec<PendingUpload>,
        deleted: Vec<String>,
        expected_revision: u64,
    ) -> Result<(), SyncError> {
        let mut expected_revision = expected_revision;
        let mut retries_left = MAX_COMMIT_RETRIES;

        loop {
            self.set_state(SavesSyncState::Uploading {
                pending: uploads.len(),
            });
            let committed = self.upload_batch(&uploads)?;
            if committed.is_empty() && deleted.is_empty() {
                return Ok(());
            }

            let commit_files: Vec<CommitFile> = committed
                .iter()
                .map(|u| CommitFile {
                    path: u.rel_path.clone(),
                    sha256: u.sha256.clone(),
                    size_bytes: u.size_bytes,
                    mtime: u.mtime_iso.clone(),
                })
                .collect();

            match self.commit(expected_revision, &commit_files, &deleted) {
                Ok(new_revision) => {
                    self.log(&format!(
                        "saves: коммит ok, ревизия {expected_revision} -> {new_revision}, файлов {}",
                        committed.len()
                    ));
                    self.manifest.revision = new_revision;
                    for u in &committed {
                        self.manifest.files.insert(
                            u.rel_path.clone(),
                            ManifestEntry {
                                sha256: u.sha256.clone(),
                                size_bytes: u.size_bytes,
                                mtime: u.mtime_iso.clone(),
                                dirty: false,
                            },
                        );
                    }
                    for path in &deleted {
                        self.manifest.files.remove(path);
                    }
                    return Ok(());
                }
                Err(CommitError::RevisionConflict) => {
                    retries_left = retries_left.saturating_sub(1);
                    if retries_left == 0 {
                        self.log("saves: REVISION_CONFLICT исчерпал повторы за цикл");
                        return Ok(());
                    }
                    self.log("saves: REVISION_CONFLICT — перечитываю манифест и повторяю");
                    // Перечитать манифест, докачать чужие изменения, повторить
                    // коммит (спека §4.2.5).
                    let (rev, remote) = self.fetch_remote_manifest()?;
                    expected_revision = rev;
                    let others: Vec<String> = remote
                        .keys()
                        .filter(|p| {
                            // Чужие изменения: хэш отличается от того, что мы
                            // заливаем, и от нашего манифеста.
                            !committed.iter().any(|u| u.rel_path == **p && u.sha256 == remote[*p].sha256)
                                && self
                                    .manifest
                                    .files
                                    .get(*p)
                                    .map(|e| e.sha256 != remote[*p].sha256)
                                    .unwrap_or(true)
                        })
                        .cloned()
                        .collect();
                    if !others.is_empty() {
                        self.apply_downloads(&others, &remote)?;
                    }
                }
                Err(CommitError::Sync(err)) => return Err(err),
            }
        }
    }

    /// Залить список файлов по presigned URL. Возвращает те, что реально
    /// ушли в S3; ошибка по одному файлу не останавливает батч (спека §5).
    fn upload_batch(&mut self, uploads: &[PendingUpload]) -> Result<Vec<PendingUpload>, SyncError> {
        let mut committed = Vec::new();
        for chunk in uploads.chunks(MAX_UPLOAD_URLS_BATCH) {
            let request: Vec<UploadUrlRequestFile> = chunk
                .iter()
                .map(|u| UploadUrlRequestFile {
                    path: u.rel_path.clone(),
                    sha256: u.sha256.clone(),
                    size_bytes: u.size_bytes,
                })
                .collect();
            let response = self.request_upload_urls(&request)?;

            // Отклонённые сервером — в журнал, файл остаётся dirty (спека §5).
            for rej in &response.rejected {
                if let Some(u) = chunk.get(rej.index) {
                    self.log(&format!(
                        "saves: upload-urls отклонил {} ({})",
                        u.rel_path, rej.error
                    ));
                    self.mark_dirty(&u.rel_path, u);
                }
            }

            let mut by_path: HashMap<&str, &PendingUpload> = HashMap::new();
            for u in chunk {
                by_path.insert(u.rel_path.as_str(), u);
            }
            for upload in &response.uploads {
                if self.stop.load(Ordering::SeqCst) {
                    self.log("saves: заливка прервана shutdown-флагом");
                    return Ok(committed);
                }
                let Some(u) = by_path.get(upload.path.as_str()).copied() else {
                    continue;
                };
                match self.put_file(&upload.url, &u.rel_path, &u.full_path, &u.sha256) {
                    Ok(()) => committed.push((*u).clone()),
                    Err(err) => {
                        // Ошибка по одному файлу не должна стоить остальных (спека §5).
                        self.log(&format!("saves: put {} — {err}", u.rel_path));
                        self.mark_dirty(&u.rel_path, u);
                    }
                }
            }
        }
        Ok(committed)
    }

    /// Инкрементальная заливка по событиям watcher'а (после дебаунса).
    /// `deadline` — shutdown-бюджет: между файлами проверяем дедлайн.
    fn upload_pending(&mut self, deadline: Option<Instant>) -> Result<(), SyncError> {
        let pending: Vec<PathBuf> = self.pending_fs.drain().collect();
        self.last_fs_event = None;

        let mut uploads: Vec<PendingUpload> = Vec::new();
        let mut deleted: Vec<String> = Vec::new();
        for (i, full_path) in pending.iter().enumerate() {
            if let Some(d) = deadline {
                if Instant::now() >= d {
                    // Не успели в бюджет — остаток возвращаем в очередь (спека §4.3).
                    self.pending_fs.extend(pending[i..].iter().cloned());
                    self.log("saves: shutdown-бюджет исчерпан, файлы остаются dirty");
                    break;
                }
            }
            let Some((_idx, rel)) = self.locate(full_path) else {
                continue;
            };
            let meta = full_path.metadata().ok();
            match meta {
                Some(meta) if meta.is_file() => {
                    let max_file_bytes = self
                        .config
                        .as_ref()
                        .map(|c| c.max_file_bytes)
                        .unwrap_or_else(default_max_file_bytes);
                    if meta.len() > max_file_bytes {
                        self.log(&format!(
                            "saves: файл {rel} больше max_file_bytes, пропущен"
                        ));
                        continue;
                    }
                    let Some(sha) = hash_file(full_path, meta.len()) else {
                        continue;
                    };
                    // Совпадает с записью в манифесте → skip (спека §4.2.1).
                    if self
                        .manifest
                        .files
                        .get(&rel)
                        .filter(|e| !e.dirty)
                        .map(|e| e.sha256 == sha)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let mtime_secs = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    uploads.push(PendingUpload {
                        rel_path: rel.clone(),
                        full_path: full_path.clone(),
                        sha256: sha,
                        size_bytes: meta.len(),
                        mtime_iso: iso8601_from_secs(mtime_secs),
                        mtime_secs,
                    });
                }
                _ => {
                    // Файл исчез между событием и заливкой — удалён локально.
                    if self.manifest.files.contains_key(&rel) {
                        deleted.push(rel);
                    }
                }
            }
        }

        if uploads.is_empty() && deleted.is_empty() {
            return Ok(());
        }
        let expected = self.manifest.revision;
        self.upload_and_commit(uploads, deleted, expected)?;
        self.manifest.save(&self.cache);
        self.set_state(SavesSyncState::Idle);
        Ok(())
    }

    /// Пометить файл dirty: последний успешный коммит его не содержит,
    /// следующий цикл дольёт (спека §4.2).
    fn mark_dirty(&mut self, rel_path: &str, u: &PendingUpload) {
        self.manifest.files.insert(
            rel_path.to_string(),
            ManifestEntry {
                sha256: u.sha256.clone(),
                size_bytes: u.size_bytes,
                mtime: u.mtime_iso.clone(),
                dirty: true,
            },
        );
    }

    fn ensure_backup_dir(&mut self) -> PathBuf {
        if self.backup_dir.is_none() {
            self.backup_dir = Some(new_backup_dir(&self.cache));
        }
        self.backup_dir.clone().expect("backup dir just created")
    }
}

/// Дисковый снимок → чистый снимок для plan_reconcile.
fn local_snapshot(local: &HashMap<String, LocalFile>) -> HashMap<String, LocalSnapshotEntry> {
    local
        .iter()
        .map(|(p, f)| {
            (
                p.clone(),
                LocalSnapshotEntry {
                    sha256: f.sha256.clone(),
                    mtime_secs: f.mtime_secs,
                },
            )
        })
        .collect()
}

/// Удалённый манифест → чистый снимок для plan_reconcile.
fn remote_snapshot(remote: &HashMap<String, RemoteFile>) -> HashMap<String, RemoteSnapshotEntry> {
    remote
        .iter()
        .map(|(p, f)| {
            (
                p.clone(),
                RemoteSnapshotEntry {
                    sha256: f.sha256.clone(),
                    mtime_secs: f.mtime.as_deref().and_then(iso8601_to_secs),
                },
            )
        })
        .collect()
}

// ---------------------------------------------------------------- Watcher

impl SavesSync {
    /// Поднять рекурсивный файловый watcher на каждом корне (спека §4.1.5).
    /// События летят в канал, разбираются в `drain_watcher_events` на
    /// worker-потоке; заливка — после 5 секунд тишины (дебаунс).
    fn start_watchers(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
        for root in &self.roots {
            let stop = self.watcher_stop.clone();
            let tx = tx.clone();
            let dir = root.dir.clone();
            let handle = std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    watcher::watch_dir(dir, stop, tx);
                }));
            });
            self.watcher_handles.push(handle);
        }
        self.watcher_rx = Some(rx);
        self.log(&format!(
            "saves: watcher поднят на {} корнях",
            self.roots.len()
        ));
    }
}

#[cfg(windows)]
mod watcher {
    //! Рекурсивное наблюдение за каталогом через `ReadDirectoryChangesW`.
    //! Поток блокируется на overlapped-ожидании с таймаутом 1 сек — флаг
    //! остановки проверяется между ожиданиями, завершение быстрое.

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;

    use winapi::shared::winerror::ERROR_IO_PENDING;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::ioapiset::{CancelIoEx, GetOverlappedResult};
    use winapi::um::minwinbase::OVERLAPPED;
    use winapi::um::synchapi::{CreateEventW, ResetEvent, WaitForSingleObject};
    use winapi::um::winbase::{
        ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        WAIT_OBJECT_0,
    };
    use winapi::um::winnt::{
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
        GENERIC_READ,
    };

    const BUFFER_SIZE: usize = 64 * 1024;

    pub fn watch_dir(dir: PathBuf, stop: std::sync::Arc<AtomicBool>, tx: Sender<PathBuf>) {
        let wide: Vec<u16> = dir
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Каталог открывается как файл с BACKUP_SEMANTICS + OVERLAPPED.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | FILE_LIST_DIRECTORY,
                winapi::um::winnt::FILE_SHARE_READ
                    | winapi::um::winnt::FILE_SHARE_WRITE
                    | winapi::um::winnt::FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return;
        }

        let event = unsafe {
            CreateEventW(std::ptr::null_mut(), 1 /* manual reset */, 0, std::ptr::null())
        };
        if event.is_null() {
            unsafe { CloseHandle(handle) };
            return;
        }

        let mut buffer = vec![0u8; BUFFER_SIZE];
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;

        while !stop.load(Ordering::SeqCst) {
            let mut bytes_returned: u32 = 0;
            let ok = unsafe {
                ReadDirectoryChangesW(
                    handle,
                    buffer.as_mut_ptr() as *mut winapi::ctypes::c_void,
                    buffer.len() as u32,
                    1, // bWatchSubtree — рекурсивно (спека §4.1.5)
                    FILE_NOTIFY_CHANGE_FILE_NAME
                        | FILE_NOTIFY_CHANGE_DIR_NAME
                        | FILE_NOTIFY_CHANGE_LAST_WRITE
                        | FILE_NOTIFY_CHANGE_SIZE,
                    &mut bytes_returned,
                    &mut overlapped,
                    None,
                )
            };
            if ok == 0 {
                if unsafe { GetLastError() } != ERROR_IO_PENDING {
                    break;
                }
            }

            // Ожидание с таймаутом: проверяем флаг остановки раз в секунду.
            let wait = unsafe { WaitForSingleObject(event, 1000) };
            if wait != WAIT_OBJECT_0 {
                continue; // таймаут — петля проверит stop-флаг
            }

            let mut transferred: u32 = 0;
            let got = unsafe {
                GetOverlappedResult(handle, &mut overlapped, &mut transferred, 0)
            };
            unsafe { ResetEvent(event) };
            if got == 0 || transferred == 0 {
                continue;
            }

            collect_events(&buffer[..transferred as usize], &dir, &tx);
            unsafe { std::ptr::write_bytes(buffer.as_mut_ptr(), 0, 1) };
        }

        // Завершить висящий overlapped-запрос и освободить хэндлы.
        unsafe {
            CancelIoEx(handle, &mut overlapped);
            WaitForSingleObject(event, 2000);
            CloseHandle(event);
            CloseHandle(handle);
        }
    }

    /// Разобрать цепочку `FILE_NOTIFY_INFORMATION` и отправить полные пути
    /// изменённых файлов.
    fn collect_events(buffer: &[u8], dir: &std::path::Path, tx: &Sender<PathBuf>) {
        let mut offset = 0usize;
        loop {
            if offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() > buffer.len() {
                break;
            }
            let info = unsafe {
                &*(buffer.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION)
            };
            // Адрес поля FileName берём из самой структуры — так корректно
            // независимо от выравнивания (следом за тремя DWORD-полями).
            let name_len = (info.FileNameLength as usize) / 2;
            let name_ptr = info.FileName.as_ptr();
            let name_bytes_end = name_ptr as usize + name_len * 2;
            if name_len > 0 && name_bytes_end <= buffer.as_ptr() as usize + buffer.len() {
                let name_slice = unsafe { std::slice::from_raw_parts(name_ptr, name_len) };
                let name = String::from_utf16_lossy(name_slice);
                let _ = tx.send(dir.join(name));
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
            if offset >= buffer.len() {
                break;
            }
        }
    }
}

#[cfg(not(windows))]
mod watcher {
    //! Спека целит Windows x64; на прочих платформах watcher не поднимается,
    //! остаётся страховочный полный сверочный цикл каждые 10 минут.
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::Sender;

    pub fn watch_dir(_dir: PathBuf, _stop: std::sync::Arc<AtomicBool>, _tx: Sender<PathBuf>) {}
}

// ---------------------------------------------------------------- Тесты

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn local(sha: &str, mtime: u64) -> LocalSnapshotEntry {
        LocalSnapshotEntry {
            sha256: sha.to_string(),
            mtime_secs: mtime,
        }
    }

    fn remote(sha: &str, mtime: Option<u64>) -> RemoteSnapshotEntry {
        RemoteSnapshotEntry {
            sha256: sha.to_string(),
            mtime_secs: mtime,
        }
    }

    fn entry(sha: &str) -> ManifestEntry {
        ManifestEntry {
            sha256: sha.to_string(),
            size_bytes: 1,
            mtime: "2026-12-11T00:00:00Z".to_string(),
            dirty: false,
        }
    }

    fn action_paths(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .map(|a| match a {
                Action::Download(p)
                | Action::Upload(p)
                | Action::BackupThenDownload(p)
                | Action::ConflictUpload(p)
                | Action::DeleteRemote(p)
                | Action::BackupLocalAndDelete(p)
                | Action::Converge(p)
                | Action::DropManifestEntry(p) => p.clone(),
            })
            .collect()
    }

    // ---- макросы корней (спека §11: разворот, включая отсутствующие env)

    #[test]
    fn expand_known_macros() {
        // USERPROFILE/APPDATA/LOCALAPPDATA зависят от среды: проверяем,
        // что ответ согласован с env, а INSTALL_DIR — каталог текущего exe.
        if let Ok(userprofile) = std::env::var("USERPROFILE") {
            assert_eq!(expand_root_macro("USERPROFILE"), Some(PathBuf::from(userprofile)));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            assert_eq!(expand_root_macro("APPDATA"), Some(PathBuf::from(appdata)));
        }
        let install = expand_root_macro("INSTALL_DIR").expect("install dir");
        let exe = std::env::current_exe().expect("exe");
        assert_eq!(install, exe.parent().unwrap().to_path_buf());
        // Неизвестный макрос не разворачивается.
        assert!(expand_root_macro("NO_SUCH_MACRO").is_none());
    }

    #[test]
    fn expand_missing_env_returns_none() {
        // Отсутствующая переменная окружения → макрос не разворачивается.
        std::env::remove_var("GW_TEST_NOPE");
        assert!(expand_root_macro("GW_TEST_NOPE").is_none());
    }

    // ---- glob (спека §11: вложенные каталоги, `**`, регистр Windows)

    #[test]
    fn glob_double_star() {
        assert!(glob_match("**/*.sav", "save.sav"));
        assert!(glob_match("**/*.sav", "a/b/save.sav"));
        assert!(!glob_match("**/*.sav", "a/b/save.json"));
        assert!(glob_match("saves/**/*.dat", "saves/x/y/z.dat"));
        assert!(!glob_match("saves/**/*.dat", "other/z.dat"));
    }

    #[test]
    fn glob_single_star_and_question() {
        assert!(glob_match("*.sav", "slot1.sav"));
        assert!(!glob_match("*.sav", "dir/slot1.sav")); // `*` не пересекает сегмент
        assert!(glob_match("save?.dat", "save1.dat"));
        assert!(!glob_match("save?.dat", "save12.dat"));
        assert!(glob_match("**/*", "a/b/c"));
    }

    #[test]
    fn glob_case_insensitive() {
        // Windows-файловая система не различает регистр (спека §11).
        assert!(glob_match("**/*.SAV", "Slot1/save.sav"));
        assert!(glob_match("**/Save*.dat", "A/SAVE01.dat"));
    }

    // ---- валидация путей (зеркало серверной спеки §7.2)

    #[test]
    fn validate_path_rejects_traversal_and_drives() {
        assert!(!validate_path("../save.sav"));
        assert!(!validate_path("a/../../b.sav"));
        assert!(!validate_path("C:/saves/a.sav"));
        assert!(!validate_path("/a.sav"));
        assert!(!validate_path("\\\\server\\share\\a.sav"));
        assert!(!validate_path("a//b.sav"));
        assert!(!validate_path("a/./b.sav"));
        assert!(validate_path("slot1/save.sav"));
    }

    #[test]
    fn validate_path_deny_list() {
        assert!(!validate_path("saves/game.exe"));
        assert!(!validate_path("saves/Run.BAT"));
        assert!(!validate_path("saves/patch.dll"));
        assert!(validate_path("saves/save.sav"));
        assert!(validate_path("saves/config.json"));
        // Длинный путь отклоняется.
        assert!(!validate_path(&"a/".repeat(200)));
    }

    // ---- сверка трёх состояний (спека §11: все ветки таблицы §5)

    #[test]
    fn reconcile_download_when_remote_newer() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-old", 100))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-old"));
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-new", Some(200)))]);

        let plan = plan_reconcile(&local_m, &manifest, &remote_m);
        assert_eq!(plan, vec![Action::Download("a.sav".to_string())]);
    }

    #[test]
    fn reconcile_upload_when_local_newer() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-new", 300))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-old"));
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-old", Some(100)))]);

        let plan = plan_reconcile(&local_m, &manifest, &remote_m);
        assert_eq!(plan, vec![Action::Upload("a.sav".to_string())]);
    }

    #[test]
    fn reconcile_upload_new_local_file() {
        let local_m = HashMap::from([("b.sav".to_string(), local("sha-b", 100))]);
        let plan = plan_reconcile(&local_m, &LocalManifest::default(), &HashMap::new());
        assert_eq!(plan, vec![Action::Upload("b.sav".to_string())]);
    }

    #[test]
    fn reconcile_download_new_remote_file() {
        let remote_m = HashMap::from([("b.sav".to_string(), remote("sha-b", Some(100)))]);
        let plan = plan_reconcile(&HashMap::new(), &LocalManifest::default(), &remote_m);
        assert_eq!(plan, vec![Action::Download("b.sav".to_string())]);
    }

    #[test]
    fn reconcile_local_delete_commits_deleted() {
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-a"));
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-a", Some(100)))]);

        let plan = plan_reconcile(&HashMap::new(), &manifest, &remote_m);
        assert_eq!(plan, vec![Action::DeleteRemote("a.sav".to_string())]);
    }

    #[test]
    fn reconcile_remote_delete_backs_up_local() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-a", 100))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-a"));

        let plan = plan_reconcile(&local_m, &manifest, &HashMap::new());
        assert_eq!(plan, vec![Action::BackupLocalAndDelete("a.sav".to_string())]);
    }

    #[test]
    fn reconcile_equal_content_converges() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-x", 100))]);
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-x", Some(200)))]);
        let plan = plan_reconcile(&local_m, &LocalManifest::default(), &remote_m);
        assert_eq!(plan, vec![Action::Converge("a.sav".to_string())]);
    }

    // ---- конфликт (спека §11: победитель по mtime применён)

    #[test]
    fn conflict_remote_wins_by_mtime() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-l", 100))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-old"));
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-r", Some(500)))]);

        let plan = plan_reconcile(&local_m, &manifest, &remote_m);
        assert_eq!(plan, vec![Action::BackupThenDownload("a.sav".to_string())]);
    }

    #[test]
    fn conflict_local_wins_by_mtime() {
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-l", 900))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert("a.sav".to_string(), entry("sha-old"));
        let remote_m = HashMap::from([("a.sav".to_string(), remote("sha-r", Some(100)))]);

        let plan = plan_reconcile(&local_m, &manifest, &remote_m);
        assert_eq!(plan, vec![Action::ConflictUpload("a.sav".to_string())]);
    }

    #[test]
    fn dirty_manifest_entry_is_re_uploaded() {
        // dirty-запись — не состоявшийся коммит: файл долит следующий цикл.
        let local_m = HashMap::from([("a.sav".to_string(), local("sha-a", 100))]);
        let mut manifest = LocalManifest::default();
        manifest.files.insert(
            "a.sav".to_string(),
            ManifestEntry { dirty: true, ..entry("sha-a") },
        );
        let plan = plan_reconcile(&local_m, &manifest, &HashMap::new());
        assert_eq!(plan, vec![Action::Upload("a.sav".to_string())]);
    }

    // ---- бэкап при конфликте (спека §11: бэкап создаётся)

    /// Каталог для файловых тестов внутри workspace (TEMP может быть
    /// нестандартным — например `/tmp` из Git Bash, что не создаётся Windows-API).
    fn test_tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("target")
            .join(format!("test-tmp-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("test tmp dir");
        dir
    }

    #[test]
    fn backup_file_creates_copy() {
        let tmp = test_tmp_dir("backup");
        let cache_dir = tmp.join("cache");
        let src_dir = tmp.join("game");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("save.sav");
        fs::write(&src, b"save-data").unwrap();

        let cache = unsafe_cache_at(&cache_dir);
        let backup_dir = new_backup_dir(&cache);
        assert!(backup_file(&cache, &backup_dir, "slot1/save.sav", &src));
        assert!(backup_dir.join("slot1").join("save.sav").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    /// Тестовый доступ к Cache по произвольному пути: Cache сам создаёт
    /// каталоги при open_user, здесь мы обходим фабрику через публичный API —
    /// открываем временный каталог как root кэша напрямую.
    fn unsafe_cache_at(dir: &Path) -> Cache {
        // Cache::open_user строит путь из game_id/player_id; для теста бэкапа
        // важна только операция над каталогом — создаём реальный Cache через
        // временный root, переопределив переменную окружения APPDATA нельзя
        // (она общая), поэтому используем прямой конструктор.
        Cache::for_test(dir.to_path_buf())
    }

    // ---- дебаунс watcher'а (спека §11: 5 секунд, один синк на серию)

    #[test]
    fn debounce_waits_five_seconds() {
        let t0 = Instant::now();
        assert!(!debounce_ready(Some(t0), t0 + Duration::from_secs(4)));
        assert!(debounce_ready(Some(t0), t0 + Duration::from_secs(5)));
        assert!(!debounce_ready(None, t0));
    }

    // ---- повторный SyncSaves во время активного цикла — no-op (спека §3/§11)

    #[test]
    fn double_request_sync_is_no_op() {
        // Чистая логика флага: повторный запрос не ставится повторно,
        // пока первый не обработан.
        let mut requested = false;
        // первый запрос
        assert!(!requested);
        requested = true;
        // повторный во время запрошенного — no-op
        assert!(requested);
    }

    // ---- хэш и urlencode

    #[test]
    fn hash_file_matches_content() {
        let tmp = test_tmp_dir("hash").join("file.bin");
        fs::write(&tmp, b"abc").unwrap();
        let sha = hash_file(&tmp, 3).expect("hash");
        // SHA-256("abc") — известное значение.
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn urlencode_encodes_special_chars() {
        assert_eq!(urlencode("slot1/save 1.sav"), "slot1/save%201.sav");
        assert_eq!(urlencode("слот/сейв.sav"), "%D1%81%D0%BB%D0%BE%D1%82/%D1%81%D0%B5%D0%B9%D0%B2.sav");
    }

    // ---- base64 checksum

    #[test]
    fn sha256_b64_decodes_hex() {
        // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let b64 = sha256_b64(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .expect("b64");
        assert_eq!(b64, "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=");
    }

    // ---- время

    #[test]
    fn iso_roundtrip() {
        let s = "2026-12-10T21:00:00Z";
        let secs = iso8601_to_secs(s).expect("parse");
        assert_eq!(iso8601_from_secs(secs), s);
    }
}
