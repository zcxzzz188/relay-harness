//! Accept a single user message and its receipt before invoking the existing scheduler.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Turn {
    pub session_id: Option<String>,
    pub new_session_title: Option<String>,
    pub new_session_allowed_agents: Option<Vec<AgentKind>>,
    pub new_session_project_id: Option<String>,
    pub content: String,
    pub selected_agent: Option<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentUpload>,
    pub chat_options: Option<mobile::ChatOptions>,
}

pub(super) struct Launch {
    pub loop_job: Option<mobile::Job>,
    pub content: String,
    pub mode: String,
    pub options: mobile::ChatOptions,
    pub allowed: Vec<AgentKind>,
    pub trigger: String,
    pub attachments: Vec<Attachment>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn local_record(
    session: &Session,
    trigger: &str,
    batch_trigger: &str,
    id: String,
    mode: ExecutionMode,
    steps: Vec<TaskStep>,
    base_prompt: &str,
    allowed_agents: &[AgentKind],
    route_source_note: &str,
) -> (TaskRecord, PausedTaskState) {
    let session_id = &session.id;
    let target_names: Vec<_> = steps.iter().map(|s| s.agent.display_name()).collect();

    let now = now_str();
    let mode_note = if steps.len() >= 2 {
        format!("{}步{}，不发送邮件", steps.len(), mode.as_zh())
    } else {
        format!("{}，不发送邮件", mode.as_zh())
    };
    let record = TaskRecord {
        loop_state: None,
        delivered_attachments: vec![],
        legacy_generation: None,
        batches: vec![Batch::local_chat(session_id, batch_trigger, &id, &steps)],
        task_id: id.clone(),
        description: base_prompt.to_owned(),
        mode,
        status: TaskStatus::Pending,
        current_step: "等待执行".to_string(),
        logs: vec![format!(
            "[{}] 会话 {} 本地派发任务 {} -> {}（{}；{}）",
            now,
            session_id,
            id,
            target_names.join(" + "),
            route_source_note,
            mode_note
        )],
        created_at: now.clone(),
        updated_at: now,
        pending_done: None,
        session_id: Some(session_id.to_string()),
        paused_state: None,
    };

    let task = DispatchTask {
        task_id: id.clone(),
        description: base_prompt.to_owned(),
        mode,
        steps,
        requirements: String::new(),
        expected_return: String::new(),
        checkpoints: String::new(),
        reply_to: String::new(),
        email_id: format!("local:{id}"),
        session_name: None,
        project_name: None,
        allowed_agents: Some(allowed_agents.to_vec()),
        return_files: None,
        clear_return_files: false,
        raw_attachments: Vec::new(),
        dispatch_attachments: Vec::new(),
        dispatch_attachment_notes: Vec::new(),
        dispatch_attachment_total_count: 0,
        send_mode: Default::default(),
        takeover: None,
    };
    let p = mobile::checkpoint(task, session, trigger, None);
    (record, p)
}

pub(super) fn receipt(db: &PersistedState, device: &str, key: &str) -> Option<String> {
    db.operations
        .get(&format!("{device}:{key}"))
        .filter(|r| r.hash.starts_with("turn:"))?
        .session
        .clone()
}

pub(super) fn accept(
    g: &mut SharedInner,
    request: Option<(&str, &str)>,
    mut turn: Turn,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<(String, Option<Launch>), String> {
    let operation = if let Some((device, key)) = request {
        if key.trim().is_empty() {
            return Err("缺少请求键".into());
        }
        let key = format!("{device}:{key}");
        let mut data = serde_json::to_value(&turn).map_err(|e| e.to_string())?;
        data.sort_all_objects();
        let fingerprint = format!("turn:{}", mobile::hash(data.to_string()));
        if let Some(old) = g.persisted.operations.get(&key) {
            if old.hash != fingerprint {
                return Err("同一请求键的操作内容不一致".into());
            }
            return Ok((old.session.clone().ok_or("缺少会话回执")?, None));
        }
        Some((key, fingerprint))
    } else {
        None
    };

    let content = turn.content.trim().to_owned();
    let command = turn
        .chat_options
        .as_ref()
        .and_then(|o| o.loop_action.as_ref())
        .map(|_| ());
    if command.is_none() && content.is_empty() && turn.attachments.is_empty() {
        return Err("消息内容和附件不能同时为空".into());
    }
    let existing = turn
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let allowed = match existing {
        Some(id) => mobile::session_participants(
            g.persisted
                .sessions
                .iter()
                .find(|s| s.id == id)
                .ok_or("当前会话不存在，请重新选择或新建对话")?,
        ),
        None => mobile::chat_roster(turn.new_session_allowed_agents)?,
    };
    let mode = turn
        .selected_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if mode.is_none() && turn.chat_options.as_ref().is_some_and(mobile::ChatOptions::custom) {
        return Err("自定义需要指定执行成员".into());
    }
    if let Some(target) = mode {
        if allowed.is_empty() {
            return Err("本会话没有可用的执行成员，请新建会话".into());
        }
        if !target.eq_ignore_ascii_case("auto") && target != "All" {
            let agent =
                parse_mode_agent(target).ok_or_else(|| format!("未知的派发成员: {target}"))?;
            if !agent.executable() {
                return Err("DeepSeek 在线调用已停用".into());
            }
            if !allowed.contains(&agent) {
                return Err(format!("{} 未准入当前会话", agent.display_name()));
            }
        }
        if let Some(options) = &mut turn.chat_options {
            options.validate(g, &allowed, target)?;
        }
    }
    let now = now_str();
    let mut db = g.persisted.clone();
    if command.is_some() && existing.is_none() {
        return Err("请选择循环所在的对话".into());
    }
    let sid = if let Some(id) = existing {
        id.to_owned()
    } else {
        let project_id = turn
            .new_session_project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let (title, mobile_title) = derive_new_session_titles(
            &g.config,
            turn.new_session_title.as_deref(),
            &content,
            &turn.attachments,
        );
        let id = next_session_id();
        db.sessions.insert(
            0,
            Session {
                id: id.clone(),
                title,
                mobile_title: Some(mobile_title),
                allowed_agents: allowed.clone(),
                created_at: now.clone(),
                updated_at: now.clone(),
                project_id,
                messages: vec![],
                native_sessions: HashMap::new(),
                last_execution: None,
                running_count: 0,
                queued_count: 0,
            },
        );
        id
    };
    // Check the persisted binding before saving uploads or committing the draft.
    if command.is_none() {
        resolve_session_workdir_in_state(&db, &sid)?;
    }
    let attachments = save_uploaded_attachments(&sid, &turn.attachments)?;
    let trigger = next_message_id();
    let session = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
    session.updated_at = now.clone();
    if command.is_none() {
        session.messages.push(ChatMessage {
            id: trigger.clone(),
            sender: ChatSender::Me,
            content: content.clone(),
            timestamp: now,
            task_id: None,
            attachments: attachments.clone(),
            is_status: false,
            process_events: vec![],
            process_duration_secs: None,
            is_queued: false,
            turn_meta: None,
        });
    }
    let mut loop_job = None;
    let mut cancel = None;
    let mut launch = mode.is_some();
    let active = db
        .tasks
        .iter()
        .position(|r| r.session_id.as_ref() == Some(&sid) && loop_mode::active(r));
    let options = turn.chat_options.unwrap_or_default();
    if let Some(action) = &options.loop_action {
        let pos = active.ok_or("循环已结束")?;
        let r = &mut db.tasks[pos];
        let running = r.status == TaskStatus::Running;
        launch = loop_mode::control(r, session, action, &g.live_runs)?;
        if running {
            cancel = Some(r.task_id.clone());
        }
        if launch {
            loop_job = Some(mobile::queue_loop(
                r,
                session,
                operation
                    .as_ref()
                    .map(|o| o.0.clone())
                    .unwrap_or_else(next_message_id),
            ));
        }
    } else if mode.is_some() {
        if let Some(pos) = active {
            loop_mode::amend(&mut db.tasks[pos], session.messages.last_mut().unwrap());
            launch = false;
        } else if let Some(limit) = options
            .max_rounds
            .filter(|_| options.mode(2) == ExecutionMode::Loop)
        {
            let id = AppController::unused_local_task_id(&db);
            let session = db.sessions.iter().find(|s| s.id == sid).unwrap();
            let goal = if content.is_empty() {
                "请查看我附带的文件/图片并回复。"
            } else {
                &content
            };
            let steps = collaboration::steps(
                &FieldDefaultsResolver(&g.capabilities),
                options.roles.as_ref().unwrap(),
                goal,
            );
            let (mut r, mut p) = local_record(
                session,
                &trigger,
                &trigger,
                id,
                ExecutionMode::Loop,
                steps,
                goal,
                &allowed,
                "对话循环",
            );
            loop_mode::initialize(&mut r, &mut p, limit);
            r.paused_state = Some(p);
            loop_job = Some(mobile::queue_loop(
                &mut r,
                session,
                operation
                    .as_ref()
                    .map(|o| o.0.clone())
                    .unwrap_or_else(next_message_id),
            ));
            db.tasks.insert(0, r);
        }
    }
    if let Some(job) = &loop_job {
        mobile::save_loop_receipt(
            &mut db,
            job,
            operation
                .map(|o| o.1)
                .unwrap_or_else(|| "turn:local".into()),
        );
    } else if let Some((key, hash)) = operation {
        db.operations.insert(
            key,
            mobile::Receipt::turn(hash, trigger.clone(), sid.clone()),
        );
    }
    save(&db)?;
    g.persisted = db;
    if let Some(tid) = cancel {
        g.execution_notices.remove(&tid);
        for entry in g
            .active_cancels
            .get(&sid)
            .into_iter()
            .flatten()
            .filter(|e| e.task_id == tid)
        {
            entry.token.cancel();
        }
    }
    if options
        .loop_action
        .as_ref()
        .is_some_and(loop_mode::Action::redo)
    {
        // Redo invalidates the old verdict in the same save as its receipt.
        // Do not leave a stale approval around while waiting for the old CLI to exit.
        if let Some(pos) = active {
            loop_mode::sync_verdict(&g.persisted.tasks[pos]);
        }
    }
    Ok((
        sid,
        launch.then(|| Launch {
            loop_job,
            content,
            mode: mode.unwrap_or("All").into(),
            allowed,
            trigger,
            attachments,
            options,
        }),
    ))
}

/// All entry points resolve the same requested values before capability mapping.
/// Delivery belongs to the batch, never to the choice of model or agent.
pub(super) struct FieldDefaultsResolver<'a>(pub &'a [AgentCapability]);

impl FieldDefaultsResolver<'_> {
    pub(super) fn settings(
        &self,
        agent: AgentKind,
        model: Option<String>,
        effort: Option<String>,
        original: Option<&TaskStep>,
    ) -> (Option<String>, String) {
        let (saved_effort, saved_model) = router::resolve_effort_and_model(agent, None);
        let inherited = original.filter(|s| s.agent == agent);
        let role = original
            .and_then(|s| s.role)
            .and_then(|role| router::role_selection(agent, role));
        let (saved_model, saved_effort) = match role {
            Some(selection) => (
                selection.model.or(saved_model),
                selection.effort.or(saved_effort),
            ),
            None => (saved_model, saved_effort),
        };
        let saved_model = saved_model.filter(|name| {
            // A live inventory can invalidate a saved model when changing members.
            !original.is_some_and(|s| s.agent != agent)
                || self
                    .0
                    .iter()
                    .find(|c| c.agent == agent && c.queried_live)
                    .is_none_or(|c| c.models.contains(name) || c.model_efforts.contains_key(name))
        });
        let model = model
            .or_else(|| inherited.and_then(|s| s.model.clone()))
            .or(saved_model)
            .or_else(|| router::fallback_builtin_model(agent));
        let requested = effort
            .or_else(|| inherited.map(|s| s.requested_effort().into()))
            .or(saved_effort)
            .unwrap_or_else(|| "medium".into());
        (model, requested)
    }

    pub(super) fn step(
        &self,
        index: usize,
        agent: AgentKind,
        instruction: String,
        auto_routed: bool,
        explicit_model: Option<String>,
        explicit_effort: Option<String>,
    ) -> TaskStep {
        let (model, requested) =
            self.settings(agent, explicit_model.clone(), explicit_effort.clone(), None);
        let mapped = router::resolve_dispatch_effort(agent, model.as_deref(), &requested, self.0);
        TaskStep {
            role: None,
            index,
            agent,
            instruction,
            auto_routed,
            model,
            explicit_model,
            explicit_effort,
            effort: EffortLevel::from_protocol(&requested),
            effective_effort: Some(mapped),
        }
    }

    pub(super) fn chat_steps(
        &self,
        plan: &LocalDispatchPlan,
        options: &mobile::ChatOptions,
        instruction: &str,
    ) -> Vec<TaskStep> {
        if let Some(steps) = &options.custom_steps {
            return steps.iter().enumerate().map(|(i, choice)| {
                let mut step = self.step(i + 1, choice.agent, instruction.into(), false,
                    choice.selection.model.clone(), choice.selection.effort.clone());
                step.role = Some(StepRole::Execute);
                step
            }).collect();
        }
        if let Some(roles) = &options.roles {
            return collaboration::steps(self, roles, instruction);
        }
        plan.targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                let (model, effort) = options.selection(target.agent);
                let mut step = self.step(
                    i + 1,
                    target.agent,
                    instruction.into(),
                    target.auto_routed,
                    model,
                    effort,
                );
                if plan.targets.len() > 1 {
                    step.role = Some(StepRole::Execute);
                }
                step
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lost_receipt_is_device_scoped_and_replay_cannot_launch_or_append() {
        let mut g = SharedInner::default();
        g.capabilities = capabilities::default_capabilities();
        assert!(g.config.gmail_account.is_empty() && g.config.gmail_app_password.is_empty());
        let input = |text: &str| {
            serde_json::from_value(json!({
                "content":text, "selectedAgent":"Gpt", "newSessionAllowedAgents":["Gpt"],
                "chatOptions":{"selections":{"Gpt":{"effort":"high"}}}
            }))
            .unwrap()
        };
        let key = Some(("desktop", "once"));
        assert!(accept(&mut g, key, input("对话"), |_| Err("写盘失败".into())).is_err());
        assert!(g.persisted.operations.is_empty() && g.persisted.sessions.is_empty());
        let path = std::env::temp_dir().join(format!("harness-turn-{}.json", std::process::id()));
        let (sid, launch) = accept(&mut g, key, input("对话"), |db| {
            config::save_state_to(&path, db)
        })
        .unwrap();
        assert_eq!(launch.unwrap().allowed, [AgentKind::Gpt]);
        g.persisted = config::load_state_from(&path);
        fs::remove_file(path).unwrap();
        assert_eq!(receipt(&g.persisted, "desktop", "once"), Some(sid.clone()));
        assert_eq!(receipt(&g.persisted, "phone", "once"), None);
        let (same, duplicate) = accept(&mut g, key, input("对话"), |_| panic!()).unwrap();
        assert_eq!(same, sid);
        assert!(duplicate.is_none());
        assert!(accept(&mut g, key, input("不同内容"), |_| panic!()).is_err());
        for _ in 0..2 {
            let record = serde_json::from_value(
                json!({"sessionId":sid,"content":"补充","selectedAgent":null}),
            )
            .unwrap();
            assert!(accept(&mut g, Some(("phone", "once")), record, |_| Ok(()))
                .unwrap()
                .1
                .is_none());
        }
        assert_eq!(g.persisted.sessions.len(), 1);
        assert_eq!(g.persisted.sessions[0].messages.len(), 2);
        assert_eq!(g.persisted.operations.len(), 2);
        assert!(g.persisted.processed_email_ids.is_empty());
    }
}

impl AppController {
    pub(crate) fn get_turn_receipt(&self, device: &str, key: &str) -> Option<SendMessageResult> {
        let session_id = receipt(&self.inner.lock().unwrap().persisted, device, key)?;
        Some(SendMessageResult {
            session_id,
            snapshot: self.snapshot(),
        })
    }
}
