use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::models::{
    AgentKind, AppConfig, ChatMessage, DoneSentRecord, Project, Session, TaskRecord,
    DEFAULT_CONTEXT_MAX_KB, DEFAULT_CONTEXT_MAX_MESSAGES, DEFAULT_CONTEXT_QUOTA_PERCENT,
    MAX_CONTEXT_HARD_CAP_KB, MAX_CONTEXT_MAX_MESSAGES, MAX_CONTEXT_QUOTA_PERCENT,
    MIN_CONTEXT_MAX_KB, MIN_CONTEXT_MAX_MESSAGES, MIN_CONTEXT_QUOTA_PERCENT,
};

pub const CONFIG_FILE_NAME: &str = "harness.config.json";
pub const STATE_FILE_NAME: &str = "harness.state.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MailBaseline {
    pub account: String,
    pub uid_validity: u32,
    pub initial_max_uid: u32,
    pub established_at: String,
    #[serde(default)]
    pub incomplete_uids: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MailDisposition {
    DeferredOffline,
    LegacyUnverified,
    DeferredTechnical,
    DeferredQuota,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeferredMail {
    pub disposition: MailDisposition,
    pub account: String,
    pub sender: String,
    pub subject: String,
    pub bound_key: String,
    pub aliases: Vec<String>,
    pub context_hash: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(crate) operations: HashMap<String, crate::runner::mobile::Receipt>,
    #[serde(default)]
    pub mail_baseline: Option<MailBaseline>,
    #[serde(default)]
    pub deferred_mail: HashMap<String, DeferredMail>,
    #[serde(default)]
    pub processed_email_ids: HashSet<String>,
    #[serde(default)]
    pub cancelled_email_ids: HashSet<String>,
    #[serde(default)]
    pub settled_note_chains: HashMap<String,String>,
    #[serde(default)]
    pub mail_notices: Vec<crate::models::MailNotice>,
    /// Persisted task-level DONE sent registry (task_id -> record) to guarantee at-most-once DONE delivery.
    #[serde(default)]
    pub sent_done_tasks: HashMap<String, DoneSentRecord>,
    #[serde(default)]
    pub tasks: Vec<TaskRecord>,
    /// Legacy v3 flat messages; migrated automatically into a Session on load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub sessions: Vec<Session>,
    #[serde(default)]
    pub projects: Vec<Project>,
}

/// Resolve directory for local config and state files.
/// In dev mode (inside repo), stores in repo root (ignored by .gitignore).
/// In installed mode, stores in %APPDATA%\Harness to ensure write permissions.
pub fn resolve_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("HARNESS_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        // Running from repo root (e.g. <repo_root>)
        if cwd.join("src-tauri").join("Cargo.toml").exists() {
            return cwd;
        }
        // Running from src-tauri (e.g. <repo_root>/src-tauri during cargo tauri dev)
        if cwd.join("Cargo.toml").exists() {
            if let Some(parent) = cwd.parent() {
                if parent.join("package.json").exists() {
                    return parent.to_path_buf();
                }
            }
        }
    }

    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("Harness");
        }
    }

    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile).join(".harness");
        }
    }

    PathBuf::from(".")
}

pub fn config_path() -> PathBuf {
    resolve_data_dir().join(CONFIG_FILE_NAME)
}

pub fn state_path() -> PathBuf {
    resolve_data_dir().join(STATE_FILE_NAME)
}

// Hold the sibling lock before loading the snapshot. Replacing the JSON file
// must not let a second window start from stale checkpoints or receipts.
#[cfg(windows)]
pub(crate) fn task_writer(path: &Path) -> Result<fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let error = "无法锁定任务状态，请检查目录权限";
    fs::create_dir_all(path.parent().ok_or(error)?).map_err(|_| error)?;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path.with_extension("lock"))
        .map_err(|e| {
            if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32) {
                "另一个窗口正在管理任务，本窗口仅显示启动时的任务记录，请在原窗口操作".into()
            } else {
                error.into()
            }
        })
}

fn storage_dir(env: &str, configured: Option<String>, default: &str) -> PathBuf {
    std::env::var(env).ok().filter(|s| !s.trim().is_empty())
        .or(configured).filter(|s| !s.trim().is_empty())
        .map(|s| PathBuf::from(s.trim()))
        .unwrap_or_else(|| resolve_data_dir().join(default))
}

pub fn attachments_root_dir() -> PathBuf {
    storage_dir("HARNESS_ATTACHMENTS_DIR", load_config().attachments_dir, "attachments")
}

pub fn cache_dir() -> PathBuf {
    storage_dir("HARNESS_CACHE_DIR", load_config().cache_dir, "cache")
}

pub(crate) fn legacy_attachments_dir() -> PathBuf {
    resolve_data_dir().join("attachments")
}

// Check canonical files against the configured or original root, scoped to the
// same session for mobile reply attachments.
pub(crate) fn contains_attachment(path: &Path, session: Option<&str>) -> bool {
    [attachments_root_dir(), legacy_attachments_dir()].into_iter().any(|mut root| {
        if let Some(sid) = session {
            root.push(sanitize_path_segment(sid));
        }
        root.canonicalize().is_ok_and(|dir| path.starts_with(dir))
    })
}

pub fn session_attachments_dir(session_id: &str) -> PathBuf {
    let safe = sanitize_path_segment(session_id);
    attachments_root_dir().join(safe)
}

/// Canonical review verdict file path scoped to session + task:
/// `<data_dir>/attachments/<session_id>/<task_id>/verdict.json`.
pub fn task_verdict_file_path(session_id: &str, task_id: &str) -> PathBuf {
    let safe_tid = sanitize_path_segment(task_id);
    session_attachments_dir(session_id)
        .join(safe_tid)
        .join("verdict.json")
}

/// Fallback directory for DISPATCH input attachments when no project directory is specified:
/// `<data_dir>/attachments/<session_id>/<task_id>/input`.
pub fn task_input_attachments_dir(session_id: &str, task_id: &str) -> PathBuf {
    let safe_tid = sanitize_path_segment(task_id);
    session_attachments_dir(session_id)
        .join(safe_tid)
        .join("input")
}

/// Normalize a task ID to its canonical base task ID for DONE deduplication by stripping
/// trailing variant suffixes like `V175503`, `-V20261126175503`, `_v175503` (V/v + digits).
/// Examples:
/// - `T035` -> `T035`
/// - `T035V175503` -> `T035`
/// - `t035-v20261126175503` -> `T035`
/// - `DEV123` -> `DEV123` (preserved because `DE` has no separator and doesn't end with a digit)
pub fn canonical_done_task_id(task_id: &str) -> String {
    let upper = task_id.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return upper;
    }
    let bytes = upper.as_bytes();
    let mut digit_start = bytes.len();
    while digit_start > 0 && bytes[digit_start - 1].is_ascii_digit() {
        digit_start -= 1;
    }
    let trailing_digits = bytes.len() - digit_start;
    if trailing_digits > 0 && digit_start > 0 && bytes[digit_start - 1] == b'V' {
        let before_v = &upper[..digit_start - 1];
        let trimmed_sep = before_v.trim_end_matches(|c| c == '-' || c == '_');
        let had_sep = trimmed_sep.len() < before_v.len();
        if !trimmed_sep.is_empty()
            && (had_sep
                || trimmed_sep
                    .as_bytes()
                    .last()
                    .map(|b| b.is_ascii_digit())
                    .unwrap_or(false))
        {
            return trimmed_sep.to_string();
        }
    }
    upper
}

/// Directory storing atomic per-task DONE-sent markers so markers survive abrupt kills/restarts.
pub fn done_sent_markers_dir() -> PathBuf {
    resolve_data_dir().join("done_sent")
}

pub fn done_sent_marker_path_in(dir: &Path, task_id: &str) -> PathBuf {
    let canonical = canonical_done_task_id(task_id);
    let safe = sanitize_path_segment(&canonical);
    dir.join(format!("{safe}.json"))
}

pub fn done_sent_marker_path(task_id: &str) -> PathBuf {
    done_sent_marker_path_in(&done_sent_markers_dir(), task_id)
}

pub fn read_done_sent_marker_in(dir: &Path, task_id: &str) -> Option<DoneSentRecord> {
    let path = done_sent_marker_path_in(dir, task_id);
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(rec) = serde_json::from_str::<DoneSentRecord>(&raw) {
            return Some(rec);
        }
    }
    // Backward compatibility: also check legacy raw-sanitized filename if different
    let legacy_path = dir.join(format!("{}.json", sanitize_path_segment(task_id)));
    if legacy_path != path {
        if let Ok(raw) = fs::read_to_string(&legacy_path) {
            if let Ok(rec) = serde_json::from_str::<DoneSentRecord>(&raw) {
                return Some(rec);
            }
        }
    }
    None
}

pub fn read_done_sent_marker(task_id: &str) -> Option<DoneSentRecord> {
    read_done_sent_marker_in(&done_sent_markers_dir(), task_id)
}

pub fn write_done_sent_marker_in(dir: &Path, record: &DoneSentRecord) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建 DONE 标记目录失败: {e}"))?;
    let canonical = canonical_done_task_id(&record.task_id);
    let target = done_sent_marker_path_in(dir, &canonical);
    let tmp = dir.join(format!("{}.tmp", sanitize_path_segment(&canonical)));
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| format!("序列化 DONE 标记失败: {e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("写入 DONE 临时标记失败: {e}"))?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&tmp, &target).map_err(|e| format!("落盘 DONE 标记失败: {e}"))?;
    Ok(target)
}

pub fn write_done_sent_marker(record: &DoneSentRecord) -> Result<PathBuf, String> {
    write_done_sent_marker_in(&done_sent_markers_dir(), record)
}

pub(crate) fn merge_settings(config: AppConfig, old: &AppConfig, fields: Option<Vec<String>>) -> Result<AppConfig, String> {
    let Some(fields) = fields else { return Ok(config) };
    let mut merged = serde_json::json!(old);
    let proposed = serde_json::json!(config);
    for key in fields {
        if let Some(value) = proposed.get(&key) {
            merged[key] = value.clone();
        }
    }
    serde_json::from_value(merged).map_err(|_| "配置格式错误".into())
}

pub fn normalize_config(cfg: &mut AppConfig) {
    cfg.gmail_account = cfg.gmail_account.trim().to_string();
    if cfg.poll_interval_secs < 5 {
        cfg.poll_interval_secs = 5;
    }
    if cfg.context_max_messages == 0 {
        cfg.context_max_messages = DEFAULT_CONTEXT_MAX_MESSAGES;
    } else {
        cfg.context_max_messages = cfg
            .context_max_messages
            .clamp(MIN_CONTEXT_MAX_MESSAGES, MAX_CONTEXT_MAX_MESSAGES);
    }
    if cfg.context_max_kb == 0 {
        cfg.context_max_kb = DEFAULT_CONTEXT_MAX_KB;
    } else {
        cfg.context_max_kb = cfg
            .context_max_kb
            .clamp(MIN_CONTEXT_MAX_KB, MAX_CONTEXT_HARD_CAP_KB);
    }
    if cfg.context_quota_percent == 0 {
        cfg.context_quota_percent = DEFAULT_CONTEXT_QUOTA_PERCENT;
    } else {
        cfg.context_quota_percent = cfg
            .context_quota_percent
            .clamp(MIN_CONTEXT_QUOTA_PERCENT, MAX_CONTEXT_QUOTA_PERCENT);
    }
}

pub fn sanitize_path_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else if c.is_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

pub fn load_config() -> AppConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> AppConfig {
    match fs::read_to_string(path) {
        Ok(content) => {
            let mut cfg: AppConfig = serde_json::from_str(&content).unwrap_or_default();
            if cfg.poll_interval_secs < 5 {
                cfg.poll_interval_secs = 30;
            }
            normalize_config(&mut cfg);
            cfg
        }
        Err(_) => AppConfig::default(),
    }
}

pub fn save_config(config: &AppConfig) -> Result<(), String> {
    save_config_to(&config_path(), config)
}

pub fn save_config_to(path: &Path, config: &AppConfig) -> Result<(), String> {
    let mut normalized = config.clone();
    normalize_config(&mut normalized);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("序列化配置失败: {e}"))?;
    fs::write(path, json).map_err(|e| format!("写入配置文件失败: {e}"))
}

impl PersistedState {
    pub(crate) fn register_done(&mut self, record: DoneSentRecord) {
        let base = canonical_done_task_id(&record.task_id);
        // Keep the legacy key readable, and never overwrite a different dispatch.
        let key = match self.sent_done_tasks.get(&base) {
            Some(old) if old.dispatch_email_id != record.dispatch_email_id =>
                format!("{}\0{}", base, record.dispatch_email_id.as_deref().unwrap_or("")),
            _ => base,
        };
        self.sent_done_tasks.entry(key).or_insert(record);
    }
}

// Only remove untouched, automatically generated holds. A reused session keeps
// its user messages, task history and bindings, even when it has the same title.
pub(crate) fn prune_ordinary_mail(state: &mut PersistedState) -> bool {
    let ordinary: HashSet<_> = state.deferred_mail.iter()
        .filter(|(id, m)| m.bound_key == **id
            && !crate::mail::unnumbered_dispatch(&m.subject)
            && crate::parser::parse_dispatch_subject(&m.subject).is_none()
            && matches!(m.disposition, MailDisposition::LegacyUnverified | MailDisposition::DeferredOffline)
            && !state.deferred_mail.iter().any(|(other, r)| other != *id && r.bound_key == **id))
        .map(|(id, _)| id.clone()).collect();
    if ordinary.is_empty() { return false; }
    for session in &mut state.sessions {
        session.messages.retain(|msg| {
            msg.sender != crate::models::ChatSender::Muse || msg.task_id.is_some()
                || !msg.attachments.is_empty() || !msg.process_events.is_empty() || msg.turn_meta.is_some()
                || !state.mail_notices.iter().any(|n| ordinary.contains(&n.chain_key)
                    && n.session_id == session.id && n.message_id == msg.id && n.summary == msg.content
                    && n.summary.starts_with("邮件暂留 · 未执行 · "))
        });
    }
    state.sessions.retain(|s| {
        !s.messages.is_empty() || s.project_id.is_some() || s.last_execution.is_some()
            || !s.native_sessions.is_empty() || s.running_count != 0 || s.queued_count != 0
            || state.tasks.iter().any(|t| t.session_id.as_ref() == Some(&s.id))
            || state.mail_notices.iter().any(|n| n.session_id == s.id && !ordinary.contains(&n.chain_key))
            || !state.mail_notices.iter().any(|n| n.session_id == s.id && ordinary.contains(&n.chain_key)
                && s.title == format!("{} · 待补邮件", n.task_label)
                && s.mobile_title.as_ref().is_none_or(|title| title == &s.title))
    });
    state.mail_notices.retain(|n| !ordinary.contains(&n.chain_key));
    state.deferred_mail.retain(|id, _| !ordinary.contains(id));
    true
}

pub(crate) fn load_state_for_startup(writable: bool) -> (PersistedState, Option<String>) {
    let path = state_path();
    let (mut state, mut changed) = recover_state_from(&path);
    if writable { changed |= prune_ordinary_mail(&mut state); }
    // A successful SMTP receipt can reach disk just before the state save.
    if let Ok(entries) = fs::read_dir(done_sent_markers_dir()) {
        for entry in entries.flatten().filter(|e| e.path().extension().is_some_and(|v| v == "json")) {
            if let Some(sent) = fs::read(entry.path()).ok()
                .and_then(|bytes| serde_json::from_slice::<DoneSentRecord>(&bytes).ok()) {
                state.register_done(sent);
            }
        }
    }
    let error = if writable && changed {
        save_state_to(&path, &state).err().map(|e| format!("未能保存重启恢复状态，请核实进度。{e}"))
    } else {
        None
    };
    (state, error)
}

#[cfg(test)]
pub fn load_state() -> PersistedState {
    load_state_from(&state_path())
}

pub fn load_state_from(path: &Path) -> PersistedState {
    recover_state_from(path).0
}

fn recover_state_from(path: &Path) -> (PersistedState, bool) {
    let mut state: PersistedState = match fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => PersistedState::default(),
    };

    // A missing project is still a binding. Never turn it into an unbound session.
    for s in &mut state.sessions {
        s.running_count = 0;
        s.queued_count = 0;
        for m in &mut s.messages {
            m.is_queued = false;
        }
        if s.allowed_agents.is_empty() {
            s.allowed_agents = AgentKind::all();
        }
    }

    // Migrate legacy v3 flat messages into a single preserved session
    if state.sessions.is_empty() && !state.messages.is_empty() {
        let legacy_msgs = std::mem::take(&mut state.messages);
        let created_at = legacy_msgs
            .first()
            .map(|m| m.timestamp.clone())
            .unwrap_or_else(|| Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
        let updated_at = legacy_msgs
            .last()
            .map(|m| m.timestamp.clone())
            .unwrap_or_else(|| created_at.clone());
        state.sessions.push(Session {
            id: "s-legacy".to_string(),
            title: "历史群聊".to_string(),
            mobile_title: None,
            allowed_agents: AgentKind::all(),
            created_at,
            updated_at,
            messages: legacy_msgs,
            native_sessions: HashMap::new(),
            last_execution: None,
            running_count: 0,
            queued_count: 0,
            project_id: None,
        });
    } else if !state.messages.is_empty() {
        state.messages.clear();
    }

    reconcile_task_records(&mut state.tasks);
    let changed = crate::runner::mobile::on_restart(&mut state);
    (state, changed)
}

/// Older versions inserted the same task ID for every follow-up. Preserve the paused
/// pipeline instead of letting a newer, stale Running row hide its takeover state.
pub fn reconcile_task_records(tasks: &mut Vec<crate::models::TaskRecord>) {
    let mut unique: Vec<crate::models::TaskRecord> = Vec::new();
    for mut record in std::mem::take(tasks) {
        if let Some(existing) = unique.iter_mut().find(|t| t.task_id == record.task_id) {
            let mut logs = std::mem::take(&mut existing.logs);
            for line in &record.logs {
                if !logs.contains(line) { logs.push(line.clone()); }
            }
            if existing.status == crate::models::TaskStatus::Running
                && existing.paused_state.is_none()
                && record.status == crate::models::TaskStatus::Paused
                && record.paused_state.is_some()
            {
                std::mem::swap(existing, &mut record);
            }
            for file in record.delivered_attachments {
                if !existing.delivered_attachments.iter().any(|f| f.saved_path == file.saved_path) {
                    existing.delivered_attachments.push(file);
                }
            }
            existing.logs = logs;
        } else {
            unique.push(record);
        }
    }
    *tasks = unique;
}

pub fn save_state(state: &PersistedState) -> Result<(), String> {
    save_state_to(&state_path(), state)
}

pub fn save_state_to(path: &Path, state: &PersistedState) -> Result<(), String> {
    save_json_to(path,state)
}

pub(crate) fn save_json_to(path:&Path,state:&impl Serialize)->Result<(),String>{
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建状态目录失败: {e}"))?;
    }
    // Replace in the same directory. A failed write leaves the last complete checkpoint intact.
    use std::io::Write;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let file = fs::File::create(&temp).map_err(|e| format!("创建状态临时文件失败: {e}"))?;
        // Keep the legacy schema, without building a second full JSON string under the state lock.
        let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
        serde_json::to_writer(&mut writer, state).map_err(|e| format!("写入状态文件失败: {e}"))?;
        writer.flush().map_err(|e| format!("刷新状态文件失败: {e}"))?;
        drop(writer);
        fs::rename(&temp, path).map_err(|e| format!("替换状态文件失败: {e}"))
    })();
    if result.is_err() { let _ = fs::remove_file(&temp); }
    result
}

pub fn task_log_file_path(task_id: &str) -> PathBuf {
    let safe_id: String = task_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    resolve_data_dir()
        .join("logs")
        .join(format!("{safe_id}.log"))
}

pub fn write_task_log_file(task_id: &str, logs: &[String]) -> PathBuf {
    let path = task_log_file_path(task_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, logs.join("\n"));
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ChatSender, PermissionMode, ProcessEvent, ProcessEventKind, ProcessEventStatus};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn config_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("harness_cfg_test_{nanos}.json"));

        let cfg = AppConfig {
            gmail_account: "user@example.com".to_string(),
            done_recipients: Some(vec!["notify@example.com".into()]),
            gmail_app_password: "test-app-password".to_string(),
            deepseek_api_key: "sk-test-key".to_string(),
            poll_interval_secs: 45,
            permission_mode: PermissionMode::AskApproval,
            context_max_messages: 120,
            context_max_kb: 240,
            context_quota_percent: 35,
            attachments_dir: Some("D:/attachments".into()),
            cache_dir: Some("D:/cache".into()),
        };
        save_config_to(&path, &cfg).unwrap();
        let loaded = load_config_from(&path);
        assert_eq!(loaded.gmail_account, "user@example.com");
        assert_eq!(loaded.done_recipients, cfg.done_recipients);
        assert_eq!(loaded.gmail_app_password, "test-app-password");
        assert_eq!(loaded.deepseek_api_key, "sk-test-key");
        assert_eq!(loaded.poll_interval_secs, 45);
        assert_eq!(loaded.permission_mode, PermissionMode::AskApproval);
        assert_eq!(loaded.context_max_messages, 120);
        assert_eq!(loaded.context_max_kb, 240);
        assert_eq!(loaded.context_quota_percent, 35);
        assert_eq!(loaded.attachments_dir, cfg.attachments_dir);
        assert_eq!(loaded.cache_dir, cfg.cache_dir);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn legacy_messages_migrate_into_session() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("harness_state_mig_{nanos}.json"));

        let legacy = PersistedState {
            mail_baseline: None,
            deferred_mail: HashMap::new(),
            settled_note_chains:HashMap::new(), mail_notices:vec![],
            cancelled_email_ids: Default::default(),
            operations: HashMap::new(),
            processed_email_ids: HashSet::new(),
            sent_done_tasks: HashMap::new(),
            tasks: Vec::new(),
            messages: vec![ChatMessage {
                id: "m-1".to_string(),
                sender: ChatSender::Me,
                content: "hello legacy".to_string(),
                timestamp: "2026-11-23 10:00:00".to_string(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: vec![ProcessEvent {
                    seq: None, thought_source: None, summary_line: None,
                    id: "e-1".to_string(),
                    kind: ProcessEventKind::Command,
                    title: "Ran command: python hello.py".to_string(),
                    detail: Some("hi".to_string()),
                    status: ProcessEventStatus::Done,
                    duration_ms: Some(120),
                    timestamp: "10:00:01".to_string(),
                }],
                process_duration_secs: Some(2),
                is_queued: false,
                turn_meta: None,
            }],
            sessions: Vec::new(),
            projects: Vec::new(),
        };
        save_state_to(&path, &legacy).unwrap();
        let loaded = load_state_from(&path);
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].title, "历史群聊");
        assert_eq!(loaded.sessions[0].messages.len(), 1);
        assert_eq!(loaded.sessions[0].messages[0].content, "hello legacy");
        assert_eq!(loaded.sessions[0].messages[0].process_events.len(), 1);
        assert_eq!(loaded.sessions[0].messages[0].process_duration_secs, Some(2));
        assert!(loaded.messages.is_empty());
        let _ = fs::remove_file(&path);
    }
}
