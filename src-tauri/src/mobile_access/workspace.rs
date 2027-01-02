//! Desktop operations over the existing paired channel. A transfer is bound to
//! one device and its grants. Data larger than a transport frame stays in memory.
use super::*;
use crate::{codex_accounts::PoolAction, desktop, models::*, runner::AppController};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::HashMap;
use tauri::Manager;

#[derive(Deserialize)]
#[serde(
    tag = "cmd",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(super) enum Command {
    GetSnapshot { session_id: Option<String>, count: Option<usize>, edits: Option<u64>, loop_revision: Option<String> },
    GetTaskAlert { id: String, rejected_message: Option<String> },
    BrowseProjects { path: String },
    SyncUsage,
    Dispatch { key: String, payload: String },
    OpenAttachment { file_path: String },
    TaskLogs {
        batch: String,
    },
    GetSessionBatches {
        session_id: String,
    },
    GetSessionMessages {
        session_id: String,
    },
    SaveSettings {
        config: AppConfig,
        fields: Option<Vec<String>>,
    },
    GetModelSettings {
        refresh: bool,
    },
    SaveModelSettings {
        revision: String,
        selections: HashMap<String, AgentModelSelection>,
        semantic_router: Option<SemanticRouterConfig>,
        watchdog_enabled: Option<bool>,
        llm_parser_fallback_enabled: Option<bool>,
    },
    CodexAccountPool {
        action: Option<PoolAction>,
        refresh: Option<bool>,
        revision: Option<String>,
    },
    StartCodexDeviceLogin { name: String },
    StartCodexAccountLogin {
        name: String,
    },
    ProbeCodexAccount {
        name: String,
    },
    AddProject {
        path: String,
        name: Option<String>,
    },
    RenameProject {
        project_id: String,
        name: String,
    },
    DeleteProject {
        project_id: String,
    },
    SetSessionProject {
        session_id: String,
        project_id: Option<String>,
    },
    DeleteSession {
        session_id: String,
    },
    ReadAttachmentDataUrl {
        file_path: String,
    },
    SubmitTurn { client_request_key: String, turn: crate::runner::Turn },
    GetTurnReceipt { client_request_key: String },
    SendChatMessage {
        session_id: Option<String>,
        new_session_title: Option<String>,
        new_session_allowed_agents: Option<Vec<AgentKind>>,
        new_session_project_id: Option<String>,
        content: String,
        selected_agent: Option<String>,
        attachments: Option<Vec<AttachmentUpload>>,
        chat_options: Option<crate::runner::mobile::ChatOptions>,
    },
    RespondApproval {
        request_id: String,
        approved: bool,
    },
    InterruptSession {
        session_id: String,
        route_key: Option<String>,
    },
    StopQuotaRecovery {
        session_id: String,
        task_id: String,
        cancel: bool,
    },
    TakeoverPausedTask {
        session_id: String,
        task_id: String,
        target: PauseTarget,
        agent: AgentKind,
        model_override: Option<String>,
        effort_override: Option<String>,
        extra_instruction: Option<String>,
    },
    MobileAccess {
        command: Manage,
    },
}

fn checked_directory(path: &std::path::Path) -> Result<(), &'static str> {
    let meta = path.symlink_metadata().map_err(|_| "目录不存在或无访问权限")?;
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
        return Err("不能使用链接目录");
    }
    if !meta.is_dir() { return Err("请选择本机目录"); }
    if crate::runner::mobile::is_harness_root(path) { return Err("禁止访问 Harness 源码目录"); }
    Ok(())
}

fn local_folder(raw: &str) -> Result<std::path::PathBuf, String> {
    use std::path::{Component, Path};
    let path = Path::new(raw.trim());
    let invalid = "请选择本机绝对目录，不能使用上级路径或链接";
    if !path.is_absolute() || path.components().any(|part| match part {
        Component::ParentDir => true,
        Component::Normal(name) => {
            let s = name.to_string_lossy();
            s.contains(':') || s.eq_ignore_ascii_case(".codex") || s.ends_with([' ', '.'])
        }
        #[cfg(windows)]
        Component::Prefix(pre) => !matches!(pre.kind(), std::path::Prefix::Disk(_)),
        _ => false,
    }) { return Err(invalid.into()); }
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        checked_directory(ancestor)?;
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let resolved = path.canonicalize().map_err(|_| invalid)?;
    if repo.canonicalize().is_ok_and(|r| resolved.starts_with(r)) {
        return Err("禁止访问 Harness 源码目录".into());
    }
    Ok(path.components().collect())
}

fn project_allowed(path: &std::path::Path) -> bool {
    let project = Project {
        path: path.to_string_lossy().into_owned(), name: String::new(),
        id: String::new(), created_at: String::new(),
    };
    crate::runner::mobile::project_root(&project).is_some()
}

fn browse_projects(raw: &str) -> Result<Value, String> {
    if raw.is_empty() {
        #[cfg(windows)]
        let folders: Vec<_> = ('A'..='Z').map(|d| format!("{d}:\\"))
            .filter(|d| std::path::Path::new(d).is_dir()).collect();
        #[cfg(not(windows))]
        let folders = ["/"];
        return Ok(json!({"folders":folders,"selectable":false}));
    }
    let path = local_folder(raw)?;
    // The parent was validated once. Revalidate the whole path on navigation or add.
    let repo=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut folders = Vec::new();
    for entry in path.read_dir().map_err(|_| "没有访问该文件夹的权限")?.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if let Some(name) = entry.path().to_str() {
                let leaf=entry.file_name();
                let leaf=leaf.to_string_lossy();
                if !leaf.starts_with('.') && !leaf.ends_with([' ','.']) && !leaf.contains(':')
                    && !name.eq_ignore_ascii_case(&repo.to_string_lossy()) && checked_directory(&entry.path()).is_ok() {
                    folders.push(name.to_owned());
                }
            }
        }
    }
    folders.sort_unstable();
    Ok(json!({"folders":folders,"parent":path.parent().unwrap_or(std::path::Path::new("")),
        "selectable":project_allowed(&path)}))
}

fn usage_result(pool:Result<(),String>, gemini:&crate::usage::Usage) -> Result<Value,String> {
    match (pool.is_err(), crate::usage::gemini_failure_reason(gemini)) {
        (false, None) => Ok(Value::Null),
        (true, None) => Err("Codex 官方用量同步失败".into()),
        (false, Some(reason)) => Err(format!("Gemini 官方用量同步失败。{reason}")),
        (true, Some(reason)) => Err(format!("Codex 和 Gemini 官方用量同步失败。Gemini 提示「{reason}」")),
    }
}

fn phone_models(payload:&mut ModelSettingsPayload) {
    payload.capabilities.retain(|cap| cap.agent != AgentKind::DeepSeek);
    payload.selections.remove("DeepSeek");
}

const MASK: &str = "••••••••";
fn protect(cfg: &mut AppConfig) {
    if !cfg.deepseek_api_key.is_empty() {
        cfg.deepseek_api_key = MASK.into();
    }
    if !cfg.gmail_app_password.is_empty() {
        cfg.gmail_app_password = MASK.into();
    }
}
fn preserve(cfg: &mut AppConfig, old: &AppConfig) {
    if cfg.gmail_app_password == MASK {
        cfg.gmail_app_password.clone_from(&old.gmail_app_password)
    }
    if cfg.deepseek_api_key == MASK {
        cfg.deepseek_api_key.clone_from(&old.deepseek_api_key);
    }
}

fn merge_config(mut config: AppConfig, old: &AppConfig, fields: Option<Vec<String>>) -> Result<AppConfig, String> {
    preserve(&mut config, old);
    // Earlier phones sent the entire form with a blank placeholder for the hidden key.
    if fields.is_none() {
        config.deepseek_api_key.clone_from(&old.deepseek_api_key);
    }
    crate::config::merge_settings(config, old, fields)
}

fn clean_event(config: &AppConfig, event: &mut ProcessEvent) {
    event.title = tasks::clean(config, &event.title);
    event.summary_line = event.summary_line.as_ref().map(|s| tasks::clean(config, s));
    if let Some(detail) = &event.detail {
        let safe = tasks::clean(config, detail);
        let refresh = safe != *detail && event.kind == ProcessEventKind::Thinking && event.summary_line.is_some();
        event.detail = Some(safe);
        // A short preview can end halfway through a credential.
        if refresh { crate::stream_parser::refresh_line(event); }
    }
}

fn clean_usage(config: &AppConfig, usage: &mut crate::models::ContextUsageSnapshot) {
    usage.native_session_id = None;
    if let Some(model) = &mut usage.model { *model = tasks::clean(config, model); }
}

fn snapshot(mut snap: AppSnapshot, permissions: &[String], session: Option<&str>) -> Value {
    // The desktop pause panel needs completed step numbers, not a second
    // copy of every response, input attachment and accumulated process log.
    for summary in &mut snap.sessions {
        for usage in summary.context_usage.values_mut() { clean_usage(&snap.config, usage); }
        if let Some(title) = summary.mobile_title.take() { summary.title = title; }
        if let (Some(alias), Some(original)) = (summary.mobile_alias.take(), summary.search_aliases.first_mut()) {
            *original = alias;
        }
        for value in &mut summary.search_aliases { *value = tasks::clean(&snap.config, value); }
    }
    for item in &mut snap.tasks {
        let p = &mut item.paused_state;
        p.collected_events.clear();
        p.notes.clear();
        p.task.reply_to.clear();
        p.task.email_id.clear();
        p.task.dispatch_attachments.clear();
        p.task.requirements.clear();
        p.task.expected_return.clear();
        p.failure_reason = tasks::clean(&snap.config, &p.failure_reason);
        for step in &mut p.task.steps {
            step.instruction = tasks::clean(&snap.config, &step.instruction);
        }
        for output in &mut p.completed_outputs {
            output.output.clear()
        }
    }
    for run in &mut snap.live_runs {
        if let Some(usage) = &mut run.context_usage { clean_usage(&snap.config, usage); }
        // Keep control/approval targets globally. Only the open timeline needs
        // full commands and output, including when several steps run in parallel.
        if Some(run.session_id.as_str()) != session {
            run.events.clear();
            continue;
        }
        for event in &mut run.events {
            clean_event(&snap.config, event);
        }
    }
    if permissions.iter().any(|s| s == "accounts") {
        protect(&mut snap.config);
    } else {
        snap.poller_status = tasks::clean(&snap.config, &snap.poller_status);
        snap.config = AppConfig::default();
    }
    let mut value = json!(snap);
    value["chat_options"] = json!(true);
    value["context_meter"] = json!(true);
    value
}

impl Command {
    pub(super) fn scopes(&self, permissions: &[String]) -> &'static [&'static str] {
        use Command::*;
        match self {
            GetModelSettings { .. } if !permissions.iter().any(|s| s == "accounts") => &["tasks"],
            MobileAccess {
                command:
                    Manage::Pair
                    | Manage::Decide { .. }
                    | Manage::RemotePair
                    | Manage::RemoteDecide { .. },
            } => &["tasks", "accounts"],
            SyncUsage | GetTaskAlert { .. } | GetSnapshot { .. } | GetSessionMessages { .. } | GetSessionBatches { .. } | ReadAttachmentDataUrl { .. } | OpenAttachment { .. } | TaskLogs { .. } => &["view"],
            SaveSettings { .. }
            | GetModelSettings { .. }
            | SaveModelSettings { .. }
            | CodexAccountPool { .. }
            | StartCodexDeviceLogin { .. }
            | StartCodexAccountLogin { .. }
            | ProbeCodexAccount { .. }
            | MobileAccess { .. } => &["accounts"],
            _ => &["tasks"],
        }
    }

    pub(super) async fn run(
        self,
        app: Option<tauri::AppHandle>,
        source: std::sync::Weak<Mutex<crate::runner::SharedInner>>,
        permissions: &[String],
        device: &str,
    ) -> Result<Value, String> {
        use Command::*;
        if let GetTaskAlert { id, rejected_message } = &self {
            let inner = source.upgrade().ok_or("任务列表不可用")?;
            let g = inner.lock().map_err(|_| "无法读取任务")?;
            return Ok(tasks::lookup_task_alert(&g, id, rejected_message.as_deref()));
        }
        if let TaskLogs { batch } = &self {
            let inner = source.upgrade().ok_or("任务列表不可用")?;
            let g = inner.lock().map_err(|_| "无法读取任务")?;
            return Ok(json!(tasks::task_logs(&g, batch)?));
        }
        if let GetSnapshot { .. } | GetSessionMessages { .. } | GetSessionBatches { .. } = &self {
            let state = source.upgrade().ok_or("工作区不可用")?;
            let g = state.lock().map_err(|_| "工作区不可用")?;
            if let GetSessionBatches { session_id } = &self {
                let control = permissions.iter().any(|p| p == "tasks");
                return Ok(json!(tasks::session_batches(&g, session_id, control)));
            }
            let messages_for = |session_id: &str| {
                let mut messages = g.notice_view().sessions.iter().find(|s| s.id == session_id)
                    .map(|s| s.messages.clone()).unwrap_or_default();
                for message in &mut messages {
                    message.content = tasks::clean(&g.config, &message.content);
                    if let Some(meta) = &mut message.turn_meta {
                        if let Some(usage) = &mut meta.context_usage { clean_usage(&g.config, usage); }
                        for text in [&mut meta.reported_model, &mut meta.reported_effort, &mut meta.model].into_iter().flatten() {
                            *text = tasks::clean(&g.config, text);
                        }
                        if let Some(review) = &mut meta.review {
                            review.reason = tasks::clean(&g.config, &review.reason);
                            review.independence = tasks::clean(&g.config, &review.independence);
                        }
                    }
                    for event in &mut message.process_events {
                        clean_event(&g.config, event);
                    }
                }
                json!(messages)
            };
            if let GetSessionMessages { session_id } = &self {
                return Ok(messages_for(session_id));
            }
            let GetSnapshot { session_id, count, edits, loop_revision } = &self else { unreachable!() };
            let ctrl = app.as_ref().and_then(|app| app.try_state::<AppController>());
            let mut value = snapshot(AppController::state_snapshot(&g, true, |id|
                ctrl.as_ref().map_or(0, |c| c.session_locks.queued_count(id))), permissions, session_id.as_deref());
            // Use the same locked state and redaction as the normal history read.
            if let Some(id) = session_id {
                if let Some(s) = value["sessions"].as_array().and_then(|rows| rows.iter().find(|s| s["id"] == *id)) {
                    if s["message_count"] != json!(count) || s["message_edits"] != json!(edits)
                        || s["active_loop"]["target"]["revision"] != json!(loop_revision)
                    {
                        value["history"] = json!({"id": id, "messages": messages_for(id)});
                    }
                }
            }
            value["alert_lookup"] = json!(true);
            value["alerts"] = json!(tasks::task_alerts(&g, 64));
            return Ok(value);
        }
        let app = app.ok_or("桌面尚未启动")?;
        let c = app.try_state::<AppController>().ok_or("桌面正在初始化")?;
        let snap = |s| snapshot(s, permissions, None);
        if let GetTurnReceipt { client_request_key } = &self {
            return Ok(match c.get_turn_receipt(device, client_request_key) {
                Some(r) => json!({"session_id":r.session_id,"snapshot":snap(r.snapshot)}),
                None => Value::Null,
            });
        }
        c.require_task_writer()?;
        Ok(match self {
            GetTaskAlert { .. } | TaskLogs { .. } | GetSnapshot { .. } | GetTurnReceipt { .. } | GetSessionMessages { .. } | GetSessionBatches { .. } | Dispatch { .. } | OpenAttachment { .. } => unreachable!(),
            SaveSettings { config, fields } => snap(c.edit_config(|old| merge_config(config, old, fields))?),
            GetModelSettings { refresh } => {
                let mut payload = c.get_model_settings(refresh).await;
                phone_models(&mut payload);
                if let Some(state) = source.upgrade() {
                    if let Ok(g) = state.lock() {
                        for cap in &mut payload.capabilities {
                            if let Some(note) = &mut cap.note {
                                *note = tasks::clean(&g.config, note);
                            }
                        }
                    }
                }
                json!(payload)
            }
            SaveModelSettings {
                revision,
                selections,
                semantic_router,
                watchdog_enabled,
                llm_parser_fallback_enabled,
            } => {
                if selections.contains_key("DeepSeek") { return Err("DeepSeek 在线调用已停用".into()); }
                let mut saved = c.save_model_settings(
                    &revision,
                    selections,
                    semantic_router,
                    watchdog_enabled,
                    llm_parser_fallback_enabled,
                )?;
                phone_models(&mut saved.payload);
                json!(saved)
            }
            CodexAccountPool {
                action,
                refresh,
                revision,
            } => json!(desktop::codex_account_pool(c, action, refresh, revision).await?),
            StartCodexDeviceLogin { name } => {
                json!(crate::codex_accounts::AccountStore::current().device_login(&name).await?)
            }
            StartCodexAccountLogin { name } => {
                desktop::start_codex_account_login(name).await?;
                Value::Null
            }
            ProbeCodexAccount { name } => json!(desktop::probe_codex_account(c, name).await?),
            SyncUsage => {
                let store = crate::codex_accounts::AccountStore::current();
                let (pool, gemini) = tokio::join!(store.refresh_usage(true), crate::usage::refresh_gemini(true));
                usage_result(pool,&gemini)?
            }
            BrowseProjects { path } => tokio::task::spawn_blocking(move || browse_projects(&path))
                .await.map_err(|_| "无法读取电脑目录")??,
            AddProject { path, name } => {
                let dir = local_folder(&path)?;
                if !project_allowed(&dir) { return Err("不能把 Harness 或受保护目录添加为项目".into()); }
                snap(c.add_project(dir.to_string_lossy().into_owned(), name)?)
            },
            RenameProject { project_id, name } => snap(c.rename_project(&project_id, name)?),
            DeleteProject { project_id } => snap(c.delete_project(&project_id)?),
            SetSessionProject {
                session_id,
                project_id,
            } => snap(c.set_session_project(&session_id, project_id)?),
            DeleteSession { session_id } => snap(c.delete_session(&session_id)?),
            ReadAttachmentDataUrl { file_path } => {
                json!(desktop::read_attachment_data_url(file_path)?)
            }
            SubmitTurn { client_request_key, turn } => {
                let r = c.send_user_chat(Some((device, &client_request_key)), turn)?;
                json!({"session_id":r.session_id,"snapshot":snap(r.snapshot)})
            }
            SendChatMessage {
                session_id,
                new_session_title,
                new_session_allowed_agents,
                new_session_project_id,
                content,
                selected_agent,
                attachments,
                chat_options,
            } => {
                let r = c.send_user_chat(None, crate::runner::Turn {
                    session_id, new_session_title, new_session_allowed_agents, new_session_project_id,
                    content, selected_agent, attachments: attachments.unwrap_or_default(),
                    chat_options: Some(chat_options.unwrap_or_default()),
                })?;
                json!({"session_id":r.session_id,"snapshot":snap(r.snapshot)})
            }
            RespondApproval {
                request_id,
                approved,
            } => {
                c.respond_approval(&request_id, approved)?;
                Value::Null
            }
            InterruptSession { session_id, route_key } => snap(c.interrupt_route(&session_id, route_key.as_deref())?),
            StopQuotaRecovery {
                session_id,
                task_id,
                cancel,
            } => snap(c.stop_quota_recovery(&session_id, &task_id, cancel)?),
            TakeoverPausedTask { agent: AgentKind::DeepSeek, .. } => return Err("DeepSeek 在线调用已停用".into()),
            TakeoverPausedTask {session_id,task_id,target,agent,model_override,effort_override,extra_instruction} => snap(c.takeover_paused_task(
                session_id,
                task_id,
                target,
                agent,
                model_override,
                effort_override,
                extra_instruction,
            )?),
            MobileAccess { command } => {
                let service = app.state::<super::MobileAccess>();
                if matches!(command, Manage::RemotePair) {
                    let rx = service
                        .0
                        .lock()
                        .map_err(|_| "手机访问不可用")?
                        .remote_qr(Arc::new(|| {}))?;
                    tokio::time::timeout(Duration::from_secs(9), rx)
                        .await
                        .map_err(|_| "登记超时，请重试")?
                        .map_err(|_| "登记已中断，请重新生成")?
                } else {
                    service.manage(command)?
                }
            }
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Part {
    pub offset: usize,
    #[serde(default)]
    pub data: String,
    #[serde(default)]
    pub more: bool,
}
#[derive(Default)]
pub(super) struct Transfers(HashMap<String, Transfer>);
struct Transfer {
    key: String,
    permissions: Vec<String>,
    data: Vec<u8>,
    result: Option<Arc<Mutex<Option<Vec<u8>>>>>,
    file: Option<std::fs::File>,
    touched: Instant,
}
pub(super) fn page(data: &[u8], more: bool, waiting: bool) -> Value {
    json!({"workspace":STANDARD.encode(data),"more":more,"waiting":waiting})
}
fn file_page(file: &mut std::fs::File, offset: usize) -> Result<Value, String> {
    use std::io::{Read, Seek, SeekFrom};
    let size = file.metadata().map_err(|_| "附件已失效")?.len();
    let left = size.checked_sub(offset as u64).ok_or("附件分段位置无效")?;
    let mut block = vec![0; left.min(360000) as usize];
    file.seek(SeekFrom::Start(offset as u64)).and_then(|_| file.read_exact(&mut block))
        .map_err(|_| "读取附件失败")?;
    let mut result = page(&block, left > block.len() as u64, false);
    result["total"] = json!(size);
    Ok(result)
}

impl Transfers {
    pub(super) fn accept(
        &mut self,
        device: &str,
        permissions: Vec<String>,
        key: String,
        part: Part,
    ) -> Result<(Value, Option<(Command, Arc<Mutex<Option<Vec<u8>>>>)>), String> {
        self.0
            .retain(|_, v| v.touched.elapsed() < Duration::from_secs(300));
        if part.offset == 0
            && !part.data.is_empty()
            && self.0.get(device).is_none_or(|v| v.key != key)
        {
            self.0.insert(
                device.into(),
                Transfer {
                    key: key.clone(),
                    permissions: permissions.clone(),
                    data: vec![],
                    result: None,
                    file: None,
                    touched: Instant::now(),
                },
            );
        }
        let t = self
            .0
            .get_mut(device)
            .filter(|t| t.key == key && t.permissions == permissions)
            .ok_or("传输已过期")?;
        t.touched = Instant::now();
        if let Some(file) = &mut t.file {
            return Ok((file_page(file, part.offset)?, None));
        }
        if let Some(result) = &t.result {
            let lock = result.lock().map_err(|_| "传输已结束")?;
            let Some(bytes) = lock.as_ref() else {
                return Ok((page(&[], false, true), None));
            };
            let rest = bytes.get(part.offset..).ok_or("分段位置无效")?;
            let n = rest.len().min(360000);
            return Ok((page(&rest[..n], n < rest.len(), false), None));
        }
        if part.offset != t.data.len() || part.data.is_empty() {
            return Err("请求分段不连续".into());
        }
        t.data
            .extend(STANDARD.decode(part.data.replace('_', "/")).map_err(|_| "请求编码错误")?);
        if part.more {
            return Ok((page(&[], true, false), None));
        }
        let cmd: Command =
            serde_json::from_slice(&std::mem::take(&mut t.data)).map_err(|_| "无法解析桌面操作")?;
        if let Command::OpenAttachment { file_path } = cmd {
            let path = crate::runner::validate_attachment_path(&file_path)?;
            let mut file = std::fs::File::open(path).map_err(|_| "无法读取附件")?;
            let first = file_page(&mut file, 0)?;
            t.file = Some(file);
            return Ok((first, None));
        }
        let result = Arc::new(Mutex::new(None));
        t.result = Some(result.clone());
        Ok((page(&[], false, true), Some((cmd, result))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn phone_resolves_older_notification_beyond_meta_window_until_deleted() {
        let mut state = crate::runner::SharedInner::default();
        state.persisted = tasks::tests::fixture();
        let id = tasks::task_alerts(&state, 1).remove(0).id;
        for n in 0..64 {
            let mut batch = json!(state.persisted.tasks[0].batches[0]);
            batch["id"] = json!(format!("{n:064x}"));
            batch["at"] = json!(batch["at"].as_i64().unwrap() + n + 1);
            state.persisted.tasks[0].batches.push(serde_json::from_value(batch).unwrap());
        }
        let source = std::sync::Arc::new(Mutex::new(state));
        let permissions = ["view".to_string()];
        let run = |cmd: Command| cmd.run(None, std::sync::Arc::downgrade(&source), &permissions, "test");
        let snap = run(Command::GetSnapshot { session_id: None, count: None, edits: None, loop_revision: None }).await.unwrap();
        assert_eq!(snap["alerts"].as_array().unwrap().len(), 64);
        assert!(!snap["alerts"].as_array().unwrap().iter().any(|a| a["id"] == id));
        let lookup = || serde_json::from_value(json!({"cmd":"get_task_alert","id":id})).unwrap();
        let target = run(lookup()).await.unwrap();
        assert_eq!(target["session"], "s");
        assert_eq!(target["message"], "m");
        // Retain another conversation, including when its task number is reused.
        {
            let mut g = source.lock().unwrap();
            g.persisted.sessions[0].id = "other".into();
            g.persisted.tasks[0].session_id = Some("other".into());
        }
        assert_eq!(run(lookup()).await.unwrap(), json!({"deleted": true}));
    }

    #[test]
    fn phone_filters_full_text_before_short_title_and_event_preview() {
        let mut state = crate::runner::SharedInner::default();
        state.persisted = tasks::tests::fixture();
        state.config.gmail_app_password = "abcdefghijklmnoP".into();
        let title = format!("{}{}", "文".repeat(12), state.config.gmail_app_password);
        let (desktop, mobile) = crate::runner::derive_new_session_titles(&state.config, None, &title, &[]);
        state.persisted.sessions[0].title = desktop;
        state.persisted.sessions[0].mobile_title = Some(mobile);
        let summary = snapshot(AppController::state_snapshot(&state, true, |_|0), &[], None);
        assert!(!summary["sessions"].to_string().contains("abcdefgh"));
        let raw = format!("{}{}\n{}", "文".repeat(74), state.config.gmail_app_password, "尾".repeat(3000));
        let mut event: ProcessEvent = serde_json::from_value(json!({
            "id":"e","title":"思考：abcdef","summary_line":"abcdef","kind":"Thinking","status":"Done",
            "timestamp":"t","detail":raw,"thought_source":"NativeThought"
        })).unwrap();
        clean_event(&state.config, &mut event);
        assert!(!event.title.contains("abcdef"));
        assert_eq!(event.detail.unwrap(), raw.replace(&state.config.gmail_app_password, "[已隐藏]"));
    }

    #[tokio::test]
    async fn workspace_reads_resident_live_and_isolated_windows_without_native_handles() {
        let mut state = crate::runner::SharedInner::default();
        state.persisted = tasks::tests::fixture();
        let mut window = crate::stream_parser::AcpWindow::default();
        window.update(&json!({"used":20000,"size":100000}));
        let reading = window.finish("private-thread", &json!({"id":4,"result":{"stopReason":"end_turn","usage":{"totalTokens":90000}}}));
        let session = &mut state.persisted.sessions[0];
        session.allowed_agents = crate::models::AgentKind::all();
        let reply = &mut session.messages[0];
        reply.sender = crate::models::ChatSender::Gemini;
        reply.turn_meta = Some(crate::models::MessageTurnMeta {step:1,context_usage:Some(reading.clone()),..Default::default()});
        session.native_sessions.insert("Gemini".into(),crate::models::AgentNativeSession {
            session_id:"private-thread".into(),last_synced_message_id:Some(reply.id.clone()),..Default::default()
        });
        let mut isolated = reply.clone();
        isolated.id = "review".into();
        let usage = isolated.turn_meta.as_mut().unwrap().context_usage.as_mut().unwrap();
        usage.isolated = true;
        usage.used_tokens = Some(85000);
        session.messages.push(isolated);
        state.live_runs.push(serde_json::from_value(json!({"run_id":"live","session_id":"s","task_id":"T103",
            "step_index":1,"agent":"Gemini","label":"test","elapsed_secs":1,"context_usage":reading})).unwrap());
        let source = std::sync::Arc::new(Mutex::new(state));
        let run = |cmd: Command| cmd.run(None, std::sync::Arc::downgrade(&source), &[], "test");
        let snap = run(Command::GetSnapshot { session_id: None, count: None, edits: None, loop_revision: None }).await.unwrap();
        assert_eq!(snap["context_meter"],true);
        let resident = &snap["sessions"][0]["context_usage"]["Gemini"];
        assert_eq!(resident["used_tokens"],20000);
        assert_eq!(resident["breakdown"]["reference_total_tokens"],90000);
        assert_eq!(snap["live_runs"][0]["context_usage"],*resident);
        let history = run(Command::GetSessionMessages {session_id:"s".into()}).await.unwrap();
        assert_eq!(history.as_array().unwrap().last().unwrap()["turn_meta"]["context_usage"]["used_tokens"],85000);
        assert!(!snap.to_string().contains("private-thread") && !history.to_string().contains("private-thread"));
        let resume = |count| serde_json::from_value::<Command>(json!({
            "cmd":"get_snapshot", "sessionId":"s", "count":count,"edits":0
        })).unwrap();
        let fresh = run(resume(1)).await.unwrap();
        assert_eq!(fresh["history"]["messages"],history);
        assert_eq!(fresh["live_runs"],snap["live_runs"]);
        assert_eq!(history.as_array().unwrap().len(), 3);
        assert!(run(resume(3)).await.unwrap().get("history").is_none());
        assert!(run(serde_json::from_value(json!({"cmd":"get_snapshot"})).unwrap()).await.unwrap().get("history").is_none());
    }

    #[tokio::test]
    async fn long_timeline_survives_disk_reload_live_and_history_on_two_reads() {
        let mut state = crate::runner::SharedInner::default();
        state.persisted = tasks::tests::fixture();
        let full = "保留空白  \n下一段\n".repeat(12000);
        let event = ProcessEvent {
            id:"e".into(), title:"思考".into(), status:ProcessEventStatus::Done,
            timestamp:"t".into(), kind:ProcessEventKind::Thinking, duration_ms:Some(13),
            seq:Some(1), thought_source:Some(ThoughtSource::NativeThought), summary_line:Some("首行".into()),
            detail:Some(full.clone()),
        };
        state.persisted.sessions[0].messages[0].process_events = vec![event.clone()];
        state.persisted.sessions[0].messages[0].turn_meta = Some(crate::models::MessageTurnMeta {
            step: 1, role: "execute".into(), requested: "xhigh".into(), mapped: Some("high".into()), ..Default::default()
        });
        let path = std::env::temp_dir().join(format!("harness_timeline_{}.json",std::process::id()));
        crate::config::save_state_to(&path,&state.persisted).unwrap();
        state.persisted = crate::config::load_state_from(&path);
        std::fs::remove_file(path).unwrap();
        let mut running = event.clone();
        running.status = ProcessEventStatus::Running;
        state.live_runs.push(serde_json::from_value(json!({"run_id":"live","session_id":"s","task_id":"T103","step_index":1,
            "agent":"Gpt","label":"测试","elapsed_secs":1,"events":[running]})).unwrap());
        let source = std::sync::Arc::new(Mutex::new(state));
        let run = |cmd: Command| cmd.run(None, std::sync::Arc::downgrade(&source), &[], "test");
        assert_eq!(run(Command::GetSnapshot { session_id: Some("s".into()), count: None, edits: None, loop_revision: None }).await.unwrap()["live_runs"][0]["events"][0]["detail"],full);
        for _ in 0..2 {
            let history = run(Command::GetSessionMessages { session_id:"s".into() }).await.unwrap();
            assert!(history.is_array());
            assert_eq!(history[0]["turn_meta"], json!({"step":1,"role":"execute","requested":"xhigh","mapped":"high"}));
            assert_eq!(history[0]["process_events"][0], json!(event));
        }
    }

    #[tokio::test]
    async fn background_commands_do_not_inflate_phone_snapshots() {
        let mut state = crate::runner::SharedInner::default();
        let command = |id:&str, detail:&str| json!({
            "id":id,"kind":"Command","status":"Done","title":"Ran command: test","timestamp":"t","detail":detail
        });
        for (sid, events) in [("open", vec![command("one", "$ test\nok")]),
            ("busy", vec![command("big", &"x".repeat(450_000)); 32])] {
            state.live_runs.push(serde_json::from_value(json!({
                "run_id":sid,"session_id":sid,"task_id":"T103","step_index":2,
                "agent":"Gpt","label":"test","elapsed_secs":45,"events":events,
                "pending_approval":{"request_id":"approve","run_id":sid,"session_id":sid,
                    "agent":"Gpt","tool_name":"test","summary":"check","detail":"why"}
            })).unwrap());
        }
        let source = std::sync::Arc::new(Mutex::new(state));
        for sid in [None, Some("open"), Some("busy")] {
            let snap = Command::GetSnapshot { session_id:sid.map(String::from), count:None, edits:None, loop_revision:None }
                .run(None, std::sync::Arc::downgrade(&source), &[], "test").await.unwrap();
            let runs = &snap["live_runs"];
            assert_eq!(runs[1]["pending_approval"]["request_id"], "approve");
            assert_eq!(runs[1]["step_index"], 2);
            assert_eq!(runs[0]["events"].as_array().unwrap().len(), usize::from(sid == Some("open")));
            if sid == Some("busy") {
                assert_eq!(runs[1]["events"][31]["detail"].as_str().unwrap().len(), 450_000);
            } else {
                assert_eq!(runs[1]["events"],json!([]));
                assert!(snap.to_string().len() < 16_384);
            }
        }
    }

    #[test]
    fn secrets_are_write_only_and_done_list_round_trips() {
        let old = AppConfig {
            gmail_app_password: "password".into(),
            deepseek_api_key: "key".into(),
            ..Default::default()
        };
        let mut edit = old.clone();
        protect(&mut edit);
        assert_eq!(edit.gmail_app_password, MASK);
        assert_eq!(edit.deepseek_api_key, MASK);
        edit.done_recipients = Some(vec!["a@b.co".into(), "c@d.co".into()]);
        preserve(&mut edit, &old);
        assert_eq!(edit.gmail_app_password, "password");
        assert_eq!(edit.deepseek_api_key,"key");
        assert_eq!(edit.done_recipients.unwrap().len(), 2);
    }
    #[test]
    fn mobile_key_is_changed_only_by_explicit_edits() {
        let old = AppConfig { deepseek_api_key:"original".into(), ..Default::default() };
        for (input, fields, expected) in [
            ("", None, "original"),
            ("", Some(vec!["gmail_account".into()]), "original"),
            (MASK, Some(vec!["deepseek_api_key".into()]), "original"),
            ("changed", Some(vec!["deepseek_api_key".into()]), "changed"),
            ("", Some(vec!["deepseek_api_key".into()]), ""),
        ] {
            let edit = AppConfig { deepseek_api_key:input.into(), ..Default::default() };
            let mut saved = merge_config(edit, &old, fields).unwrap();
            assert_eq!(saved.deepseek_api_key, expected);
            protect(&mut saved);
            assert_eq!(saved.deepseek_api_key, if expected.is_empty() { "" } else { MASK });
        }
    }

    #[test]
    fn usage_failure_is_reported_without_provider_details() {
        let mut u=crate::usage::parse_gemini(&json!({"command":{"data":{"groups":[
            {"name":"Gemini","buckets":[{"window":"weekly","remaining_fraction":0.5}]}]}}})).unwrap();
        assert!(usage_result(Ok(()),&u).is_ok());
        assert!(usage_result(Err("private".into()),&u).unwrap_err().contains("Codex"));
        u.error=Some("private".into());
        let error = usage_result(Ok(()), &u).unwrap_err();
        assert!(error.starts_with("Gemini 官方用量同步失败") && !error.contains("private"));
        let both = usage_result(Err("private".into()), &u).unwrap_err();
        assert!(both.starts_with("Codex 和 Gemini 官方用量同步失败") && !both.contains("private"));
        u.error = Some("agy 官方用量查询超时（25 秒）".into());
        assert!(usage_result(Ok(()), &u).unwrap_err().contains("超时（25 秒）"));
    }

    #[test]
    fn folder_browser_and_refresh_scopes() {
        let view = vec!["view".to_owned()];
        assert_eq!(Command::BrowseProjects {path:String::new()}.scopes(&view), &["tasks"]);
        assert_eq!(Command::SyncUsage.scopes(&view), &["view"]);
        assert!(!browse_projects("").unwrap()["selectable"].as_bool().unwrap());
        assert!(local_folder(env!("CARGO_MANIFEST_DIR")).is_err());
        let subdir=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert!(subdir.ancestors().any(crate::runner::mobile::is_harness_root));
        assert!(local_folder(subdir.to_str().unwrap()).unwrap_err().contains("Harness"));
        assert!(local_folder("../").is_err());
        assert!(local_folder(&format!("{}/../", env!("CARGO_MANIFEST_DIR"))).is_err());
        assert!(local_folder(std::env::temp_dir().to_str().unwrap()).is_ok());
    }

    #[test]
    fn permission_save_keeps_concurrent_desktop_changes() {
        let old = AppConfig { gmail_account: "new@example.org".into(), poll_interval_secs: 77, ..Default::default() };
        let edit = AppConfig { permission_mode: PermissionMode::AskApproval, ..Default::default() };
        let saved = merge_config(edit, &old, Some(vec!["permission_mode".into()])).unwrap();
        assert_eq!(saved.gmail_account, old.gmail_account);
        assert_eq!(saved.poll_interval_secs, 77);
        assert_eq!(saved.permission_mode, PermissionMode::AskApproval);
    }
    #[test]
    fn desktop_payloads_use_the_same_dtos_and_scopes() {
        let commands = [
            (
                json!({"cmd":"save_settings","config":{"done_recipients":["x@a.co","y@b.co"]}}),
                "accounts",
            ),
            (json!({"cmd":"get_model_settings","refresh":true}), "tasks"),
            (
                json!({"cmd":"save_model_settings","revision":"x","selections":{},"semanticRouter":{"agent":"GPT","enabled":true,"model":"gpt-6.3-astra"},"watchdogEnabled":true,"llmParserFallbackEnabled":false}),
                "accounts",
            ),
            (
                json!({"cmd":"stop_quota_recovery","sessionId":"s","taskId":"t","cancel":true}),
                "tasks",
            ),
            (
                json!({"cmd":"send_chat_message","newSessionAllowedAgents":["Gpt"],"selectedAgent":"Auto","content":"hello","attachments":[]}),
                "tasks",
            ),
            (
                json!({"cmd":"respond_approval","requestId":"req","approved":false}),
                "tasks",
            ),
            (
                json!({"cmd":"takeover_paused_task","sessionId":"s","taskId":"t","target":{"batch":"b","step":1,"revision":"r"},"agent":"Gpt","effortOverride":"high"}),
                "tasks",
            ),
            (
                json!({"cmd":"codex_account_pool","revision":"r","action":{"type":"move","name":"a","delta":1}}),
                "accounts",
            ),
        ];
        for (value, scope) in commands {
            let cmd: Command = serde_json::from_value(value).unwrap();
            assert_eq!(cmd.scopes(&[]), &[scope]);
        }
        let pair: Command = serde_json::from_value(
            json!({"cmd":"mobile_access","command":{"action":"remote_pair"}}),
        )
        .unwrap();
        assert_eq!(pair.scopes(&[]), &["tasks", "accounts"]);
    }
    #[test]
    fn chat_options_survive_snapshot_refresh_and_require_task_control() {
        let state = crate::runner::SharedInner::default();
        let snap = AppController::state_snapshot(&state, true, |_| 0);
        assert_eq!(snapshot(snap, &["view".into()], None)["chat_options"], true);
        let command: Command = serde_json::from_value(json!({
            "cmd":"send_chat_message", "content":"整理测试结果", "selectedAgent":"All",
            "newSessionAllowedAgents":["Gpt","Gemini"], "newSessionProjectId":"p",
            "chatOptions":{"mode":"Parallel","selections":{"Gpt":{"effort":"high"}}}
        })).unwrap();
        assert!(matches!(&command, Command::SendChatMessage { chat_options: Some(_), .. }));
        assert_eq!(command.scopes(&["view".into()]), &["tasks"]);
    }

    #[test]
    fn android_solidus_free_frames_reassemble() {
        let mut transfers = Transfers::default();
        let data = STANDARD.encode(br#"{"cmd":"task_logs","batch":"????????????"}"#);
        assert!(data.contains('/'));
        let (_, job) = transfers.accept("phone", vec!["view".into()], "key".into(), Part {
            offset: 0, data: data.replace('/', "_"), more: false,
        }).unwrap();
        assert!(matches!(job, Some((Command::TaskLogs { batch }, _)) if batch == "????????????"));
    }

    #[test]
    fn frames_are_bound_to_the_device_and_do_not_repeat_writes() {
        let mut transfers = Transfers::default();
        let mut submit = |device: &str, offset, bytes: &[u8], more| {
            transfers.accept(
                device,
                vec!["tasks".into()],
                "K".into(),
                Part {
                    offset,
                    data: STANDARD.encode(bytes),
                    more,
                },
            )
        };
        let prefix = br#"{"cmd":"delete_session","#;
        assert!(submit("A", 0, prefix, true).unwrap().1.is_none());
        assert!(submit("B", prefix.len(), b"}", false).is_err());
        let (cmd, out) = submit("A", prefix.len(), br#""sessionId":"s"}"#, false)
            .unwrap()
            .1
            .unwrap();
        assert_eq!(cmd.scopes(&[]), &["tasks"]);
        assert!(submit("A", 0, prefix, true).unwrap().1.is_none());
        *out.lock().unwrap() = Some(vec![5; 360010]);
        assert_eq!(submit("A", 0, b"", false).unwrap().0["more"], true);
        assert_eq!(submit("A", 360000, b"", false).unwrap().0["more"], false);
    }
}
