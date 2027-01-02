use crate::{codex_accounts, config, context, models, router, runner, usage};

#[cfg(desktop_assets)]
#[test]
fn production_context_embeds_frontend_assets() {
    assert!(!tauri::is_dev(), "默认构建必须启用生产协议");
    let context: tauri::Context<tauri::Wry> = tauri::generate_context!();
    assert!(context.assets().get(&"index.html".into()).is_some());
    assert!(context.assets().iter().any(|(key, _)| key.ends_with(".js")));
}

use std::collections::HashMap;
use std::fs;
use tauri::{Manager, State};

use crate::models::{
    AgentKind, AgentModelSelection, AppConfig, AppSnapshot, AttachmentUpload, ModelSettingsPayload,
    SaveModelResult, SemanticRouterConfig, SendMessageResult,
};
use crate::runner::AppController;

#[tauri::command]
fn network_restored(controller: State<'_, AppController>) {
    controller.network_restored();
}

#[tauri::command]
async fn check_desktop_update(webview: tauri::Webview) -> Result<Option<serde_json::Value>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let config = &webview.config().plugins.0["updater"];
    let endpoint = config["endpoints"][0].as_str().ok_or("缺少更新清单地址")?;
    let updater = crate::update_check::fresh_manifest(webview.updater_builder(), endpoint)?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    // Keep the plugin resource for its signed download and install commands.
    let mut metadata = serde_json::json!({
        "currentVersion": update.current_version, "version": update.version,
        "body": update.body, "date": update.raw_json.get("pub_date"), "rawJson": update.raw_json,
    });
    metadata["rid"] = webview.resources_table().add(update).into();
    Ok(Some(metadata))
}

#[tauri::command]
async fn notification_tasks(controller: State<'_, AppController>) -> Result<Vec<crate::mobile_access::tasks::TaskAlert>, String> {
    let inner = controller.inner.clone();
    tokio::task::spawn_blocking(move || {
        let state = inner.lock().map_err(|_| "任务状态不可用".to_string())?;
        Ok(crate::mobile_access::tasks::task_alerts(&state, usize::MAX))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_task_alert(controller: State<'_, AppController>, id: String, rejected_message: Option<String>) -> Result<serde_json::Value, String> {
    let inner = controller.inner.clone();
    tokio::task::spawn_blocking(move || {
        let state = inner.lock().map_err(|_| "任务状态不可用".to_string())?;
        Ok(crate::mobile_access::tasks::lookup_task_alert(&state, &id, rejected_message.as_deref()))
    }).await.map_err(|e| e.to_string())?
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NotificationActivation {
    pub id: String,
    pub kind: Option<String>,
    pub token: Option<String>,
    pub pause: Option<models::PauseTarget>,
    pub request: Option<String>,
    pub message: Option<String>,
    #[serde(default)]
    pub legacy: bool,
}

#[derive(serde::Deserialize)]
pub(crate) struct ToastItem {
    #[serde(flatten)]
    pub target: NotificationActivation,
    pub title: String,
    pub body: String,
}

#[tauri::command]
fn take_notification_target() -> Option<NotificationActivation> {
    #[cfg(windows)]
    return crate::notifications::take_target();
    #[cfg(not(windows))]
    None
}

#[tauri::command]
fn task_notifications(window: tauri::WebviewWindow, count: usize, show: Vec<ToastItem>, clear: Vec<String>) -> Result<(), String> {
    #[cfg(windows)]
    return crate::notifications::update(window, count, show, clear);
    #[cfg(not(windows))]
    Ok(())
}

#[tauri::command]
fn get_snapshot(controller: State<'_, AppController>) -> AppSnapshot {
    controller.initial_snapshot()
}

#[tauri::command]
async fn get_session_messages(
    controller: State<'_, AppController>,
    session_id: String,
) -> Result<Vec<models::ChatMessage>, String> {
    let controller = controller.inner().clone();
    tokio::task::spawn_blocking(move || controller.get_session_messages_snapshot(&session_id))
        .await.map_err(|e| format!("读取会话失败：{e}"))
}

#[tauri::command]
fn get_session_batches(controller: State<'_, AppController>, session_id: String) -> Vec<serde_json::Value> {
    let state = controller.inner.lock().unwrap();
    crate::mobile_access::tasks::desktop_session_batches(&state, &session_id)
}

#[tauri::command]
fn pause_queued_batch(controller: State<'_, AppController>, batch: String, revision: String, expected: usize) -> Result<(), String> {
    controller.require_task_writer()?;
    runner::mobile::pause_queued_batch(&mut controller.inner.lock().unwrap(), &batch, &revision, expected, config::save_state)?;
    controller.emit_snapshot();
    Ok(())
}

#[tauri::command]
fn get_task_logs(controller: State<'_, AppController>, batch: String) -> Result<Vec<String>, String> {
    crate::mobile_access::tasks::task_logs(&controller.inner.lock().unwrap(), &batch)
}

#[tauri::command]
fn save_settings(
    controller: State<'_, AppController>,
    config: AppConfig,
    fields: Option<Vec<String>>,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.edit_config(|old| crate::config::merge_settings(config, old, fields))
}

#[tauri::command]
pub(crate) async fn codex_account_pool(controller: State<'_, AppController>, action: Option<codex_accounts::PoolAction>, refresh: Option<bool>, revision: Option<String>) -> Result<codex_accounts::PoolView, String> {
    let store = codex_accounts::AccountStore::current();
    if let Some(action) = action {
        controller.require_task_writer()?;
        let expected = revision.ok_or(codex_accounts::CONFLICT)?;
        let worker = store.clone();
        tokio::task::spawn_blocking(move || worker.configure_checked(&expected, |_| Ok(action)))
            .await.map_err(|_| "账号池操作失败")??;
    }
    if refresh.unwrap_or(false) {
        // Official refresh can persist an updated cooldown in the same pool.
        controller.require_task_writer()?;
        let (accounts, _) = tokio::join!(store.refresh_usage(true), usage::refresh_gemini(true));
        accounts?;
    }
    store.configure(None).map(Into::into)
}

#[tauri::command]
pub(crate) async fn start_codex_account_login(name: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || codex_accounts::AccountStore::current().start_login(&name))
        .await.map_err(|e| format!("登录终端操作失败：{e}"))?
}

#[tauri::command]
pub(crate) async fn probe_codex_account(controller: State<'_, AppController>, name: String) -> Result<codex_accounts::ProbeResult, String> {
    controller.require_task_writer()?;
    codex_accounts::AccountStore::current().probe(&name).await
}

#[tauri::command]
fn send_chat_message(
    controller: State<'_, AppController>,
    session_id: Option<String>,
    new_session_title: Option<String>,
    new_session_allowed_agents: Option<Vec<AgentKind>>,
    new_session_project_id: Option<String>,
    content: String,
    selected_agent: Option<String>,
    attachments: Option<Vec<AttachmentUpload>>,
    chat_options: Option<crate::runner::mobile::ChatOptions>,
) -> Result<SendMessageResult, String> {
    controller.require_task_writer()?;
    controller.send_user_chat(None, crate::runner::Turn {
        session_id, new_session_title, new_session_allowed_agents, new_session_project_id,
        content, selected_agent, attachments: attachments.unwrap_or_default(), chat_options,
    })
}

#[tauri::command]
fn submit_turn(
    controller: State<'_, AppController>, client_request_key: String, turn: crate::runner::Turn,
) -> Result<SendMessageResult, String> {
    controller.require_task_writer()?;
    controller.send_user_chat(Some(("desktop", &client_request_key)), turn)
}

#[tauri::command]
fn get_turn_receipt(controller: State<'_, AppController>, client_request_key: String) -> Option<SendMessageResult> {
    controller.get_turn_receipt("desktop", &client_request_key)
}

#[tauri::command]
fn delete_session(
    controller: State<'_, AppController>,
    session_id: String,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.delete_session(&session_id)
}

#[tauri::command]
async fn pick_folder() -> Result<Option<String>, String> {
    let picked = tokio::task::spawn_blocking(|| rfd::FileDialog::new().pick_folder())
        .await
        .map_err(|e| format!("打开文件夹选择框失败: {e}"))?;
    Ok(picked.map(|p| p.display().to_string()))
}

#[tauri::command]
fn add_project(
    controller: State<'_, AppController>,
    path: String,
    name: Option<String>,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.add_project(path, name)
}

#[tauri::command]
fn rename_project(
    controller: State<'_, AppController>,
    project_id: String,
    name: String,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.rename_project(&project_id, name)
}

#[tauri::command]
fn delete_project(
    controller: State<'_, AppController>,
    project_id: String,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.delete_project(&project_id)
}

#[tauri::command]
fn set_session_project(
    controller: State<'_, AppController>,
    session_id: String,
    project_id: Option<String>,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.set_session_project(&session_id, project_id)
}

#[tauri::command]
fn respond_approval(
    controller: State<'_, AppController>,
    request_id: String,
    approved: bool,
) -> Result<(), String> {
    controller.respond_approval(&request_id, approved)
}

#[tauri::command]
pub(crate) fn interrupt_session(
    controller: State<'_, AppController>,
    session_id: String,
    target: Option<crate::models::LiveBatchTarget>,
    route_key: Option<String>,
    pause: Option<bool>,
) -> Result<AppSnapshot, String> {
    let pause = pause.unwrap_or_default();
    if let Some(target) = target {
        if pause { controller.require_task_writer()?; }
        runner::mobile::desktop_live_action(&mut controller.inner.lock().unwrap(), &session_id, target, pause)?;
        if pause { controller.emit_live_runs(); }
        return Ok(controller.snapshot());
    }
    if pause { return Err("缺少运行步骤信息，请刷新对话后再试。".into()); }
    controller.interrupt_route(&session_id, route_key.as_deref())
}

#[tauri::command]
fn stop_quota_recovery(
    controller: State<'_, AppController>,
    session_id: String,
    task_id: String,
    cancel: bool,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    controller.stop_quota_recovery(&session_id, &task_id, cancel)
}

#[tauri::command]
fn takeover_paused_task(
    controller: State<'_, AppController>,
    session_id: String,
    task_id: String,
    target: crate::models::PauseTarget,
    agent: AgentKind,
    model_override: Option<String>,
    effort_override: Option<String>,
    extra_instruction: Option<String>,
    resume_pending: Option<bool>,
) -> Result<AppSnapshot, String> {
    controller.require_task_writer()?;
    if resume_pending == Some(true) {
        return controller.schedule_takeover(&session_id, &task_id, &target, None, None);
    }
    controller.takeover_paused_task(
        session_id,
        task_id,
        target,
        agent,
        model_override,
        effort_override,
        extra_instruction,
    )
}

#[tauri::command]
pub(crate) fn read_attachment_data_url(file_path: String) -> Result<String, String> {
    let valid_path = runner::validate_attachment_path(&file_path)?;
    let bytes = fs::read(&valid_path).map_err(|e| format!("读取附件失败: {e}"))?;
    let file_name = valid_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let mime = context::guess_mime_type(file_name, "");
    let b64 = context::encode_base64(&bytes);
    Ok(format!("data:{mime};base64,{b64}"))
}

#[tauri::command]
fn open_attachment(file_path: String) -> Result<(), String> {
    let valid_path = runner::validate_attachment_path(&file_path)?;
    #[cfg(windows)]
    {
        // Use explorer.exe instead of cmd /C start to avoid RUNASADMIN os error 740 on cmd.exe
        std::process::Command::new("explorer.exe")
            .arg(&valid_path)
            .spawn()
            .map_err(|e| format!("打开文件失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(&valid_path)
            .spawn()
            .map_err(|e| format!("打开文件失败: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
async fn get_model_settings(
    controller: State<'_, AppController>,
    refresh: bool,
) -> Result<ModelSettingsPayload, String> {
    Ok(controller.get_model_settings(refresh).await)
}

#[tauri::command]
fn save_model_settings(
    controller: State<'_, AppController>,
    revision: String,
    selections: HashMap<String, AgentModelSelection>,
    semantic_router: Option<SemanticRouterConfig>,
    watchdog_enabled: Option<bool>,
    llm_parser_fallback_enabled: Option<bool>,
) -> Result<SaveModelResult, String> {
    controller.require_task_writer()?;
    controller.save_model_settings(
        &revision,
        selections,
        semantic_router,
        watchdog_enabled,
        llm_parser_fallback_enabled,
    )
}

pub fn run() {
    #[cfg(windows)]
    let std::ops::ControlFlow::Continue(pipe) = crate::notifications::forward_activation() else { return };
    std::panic::set_hook(Box::new(|info| {
        let log_path = config::resolve_data_dir().join("harness_panic.log");
        let msg = format!(
            "[{}] PANIC: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            info
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }));

    // Load agent-roles.json once at startup
    let _ = router::get_roles_config();

    let builder = tauri::Builder::<tauri::Wry>::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let controller = AppController::new(app.handle().clone());
            app.manage(crate::mobile_access::MobileAccess::init(&controller));
            if controller.require_task_writer().is_ok() {
                controller.resume_queued_mail();
                controller.start_poller();
                controller.start_quota_recovery();
                controller.resume_pending_done_emails();
            }
            controller.start_initial_capability_probe();
            app.manage(controller);
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                crate::notifications::listen(window.clone(), pipe);
                let _ = window.show();
                let _ = window.set_focus();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            network_restored,
            check_desktop_update,
            notification_tasks,
            get_task_alert,
            take_notification_target,
            task_notifications,
            crate::mobile_access::mobile_access,
            crate::mobile_access::grant_mobile_tasks,
            get_snapshot,
            get_session_messages,
            get_session_batches,
            pause_queued_batch,
            get_task_logs,
            save_settings,
            codex_account_pool,
            start_codex_account_login,
            probe_codex_account,
            send_chat_message,
            submit_turn,
            get_turn_receipt,
            delete_session,
            pick_folder,
            add_project,
            rename_project,
            delete_project,
            set_session_project,
            respond_approval,
            interrupt_session,
            stop_quota_recovery,
            takeover_paused_task,
            read_attachment_data_url,
            open_attachment,
            get_model_settings,
            save_model_settings
        ]);
    #[cfg(test)]
    drop(builder);
    #[cfg(not(test))]
    builder.run(tauri::generate_context!())
        .expect("error while running Harness Tauri application");
}
