//! Phone commands use the same TaskRecord, checkpoint and FIFO as desktop commands.
//! A receipt and its transition are persisted together before any executor is started.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum Origin {
    #[default]
    Legacy,
    MailDone,
    LocalOnly,
    PhoneOnly,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Control {
    origin: Origin,
    pub generation: u64,
    pub step: usize,
    pub serial: bool,
    pub pause: bool,
    pub queued: bool,
    root: Option<PathBuf>,
    admission: Vec<AgentKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_takeover: Option<PendingTakeover>,
}

impl Control {
    pub(super) fn clear_takeover(&mut self) {
        self.pending_takeover = None;
    }
    pub fn new(local: bool) -> Self {
        Self {
            origin: if local {
                Origin::LocalOnly
            } else {
                Origin::MailDone
            },
            ..Default::default()
        }
    }
    pub fn phone(&self) -> bool {
        matches!(self.origin, Origin::PhoneOnly)
    }
}

// Only records predating explicit delivery routing need the old text heuristic.
pub(super) fn recover_done(r: &TaskRecord) -> bool {
    match r.batches.last().map(|b| &b.control.origin) {
        Some(Origin::PhoneOnly | Origin::LocalOnly) => false,
        Some(Origin::MailDone) => r.pending_done.is_some(),
        _ => true,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) hash: String,
    pub(crate) id: String,
    task: String,
    pub(crate) state: String,
    reason: String,
    pub(crate) code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settings_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) order: Option<Vec<String>>,
}
impl Receipt {
    pub(crate) fn settings(hash: String, id: String, at: i64) -> Self {
        Self {
            hash,
            id,
            task: String::new(),
            state: "accepted".into(),
            reason: "已受理，正在处理".into(),
            code: 202,
            settings_at: Some(at),
            order: None,
        }
    }
    pub fn response(&self, cfg: &AppConfig) -> (u16, Value) {
        let mut value = json!({"state":self.state,"id":self.id,"task":clean_mobile(cfg, &self.task),"reason":self.reason});
        if let Some(order) = &self.order {
            value["order"] = json!(order);
        }
        (self.code, value)
    }
    pub(crate) fn finish(&mut self, state: &str, reason: &str) {
        self.state = state.into();
        self.reason = reason.into();
        self.code = 200;
    }
}
pub(crate) fn on_restart(db: &mut PersistedState) {
    for record in &mut db.tasks {
        if let Some(b) = record.batches.last_mut() {
            if record.status == TaskStatus::Running {
                // No executor survives a process restart. Never accept a stale pause.
                b.control.serial = false;
                b.control.generation += 1;
                for receipt in db
                    .operations
                    .values_mut()
                    .filter(|v| v.id == b.id && v.state == "done")
                {
                    receipt.finish("uncertain", "执行中桌面重启，请回桌面核实实际进度");
                }
            }
            if b.control.queued && record.status == TaskStatus::Pending {
                b.control.queued = false;
                b.control.generation += 1;
                record.status = TaskStatus::Paused;
                record.current_step = "重启前排队，尚未启动，请确认后继续".into();
                if b.control.pending_takeover.is_some() {
                    for receipt in db
                        .operations
                        .values_mut()
                        .filter(|v| v.id == b.id && v.state == "accepted")
                    {
                        receipt.finish("paused", "接手待继续，重启前尚未启动");
                    }
                }
            }
            // load_state clears runtime queue flags. A paused first step has not
            // entered the session yet and must stay out of other prompts.
            if let Some(p) = record.paused_state.as_ref().filter(|p| {
                p.failed_step_pos == 0 && matches!(p.pause_reason, PauseReason::StepBoundary)
            }) {
                if let Some(m) = db
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == p.session_id)
                    .and_then(|s| s.messages.iter_mut().find(|m| m.id == p.muse_msg_id))
                {
                    m.is_queued = true;
                }
            }
        }
    }
    for r in db.operations.values_mut() {
        if r.state == "accepted" {
            r.finish("uncertain", "桌面已重启，请核对进度，未自动重发");
        }
    }
}

fn hash(value: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(value))
}
pub fn revision(r: &TaskRecord, s: &Session) -> String {
    let b = r.batches.last();
    hash(
        json!([
            b.map(|b| &b.id),
            b.map(|b| &b.control),
            r.legacy_generation,
            r.status,
            s.id,
            s.project_id,
            s.allowed_agents,
            r.paused_state.as_ref().map(|p| (
                &p.task.email_id,
                p.failed_step_pos,
                p.task.steps.get(p.failed_step_pos).map(|step| step.index),
                p.pause_reason,
                &p.quota_wait
            ))
        ])
        .to_string(),
    )
}
pub(crate) fn pause_target(r: &TaskRecord, s: &Session) -> Option<PauseTarget> {
    let p = r.paused_state.as_ref()?;
    if r.status != TaskStatus::Paused
        || r.session_id.as_ref() != Some(&s.id)
        || p.session_id != s.id
        || p.task.task_id != r.task_id
    {
        return None;
    }
    Some(PauseTarget {
        batch: r
            .batches
            .last()
            .map(|b| b.id.clone())
            .unwrap_or_else(|| hash(&p.task.email_id)),
        step: p.task.steps.get(p.failed_step_pos)?.index,
        revision: revision(r, s),
    })
}
pub(super) fn check_target(
    r: &TaskRecord,
    s: &Session,
    target: &PauseTarget,
) -> Result<(), String> {
    if pause_target(r, s).as_ref() != Some(target) {
        return Err(STALE.into());
    }
    Ok(())
}
// A follow-up queued before a pause cannot implicitly claim the new checkpoint.
pub(super) fn mail_slot_current(r: &TaskRecord, s: &Session, seen: Option<&str>) -> bool {
    if r.status == TaskStatus::Paused {
        return seen == Some(revision(r, s).as_str());
    }
    seen.is_none() && !r.batches.last().is_some_and(|b| b.control.queued)
}

fn expected(r: &TaskRecord) -> usize {
    if r.status == TaskStatus::Running {
        return r.batches.last().map(|b| b.control.step).unwrap_or_default();
    }
    r.paused_state
        .as_ref()
        .and_then(|p| p.task.steps.get(p.failed_step_pos))
        .map(|s| s.index)
        .or_else(|| r.batches.last().map(|b| b.control.step))
        .unwrap_or_default()
}
fn actions(r: &TaskRecord, s: &Session) -> Vec<&'static str> {
    let Some(b) = r.batches.last() else {
        return vec![];
    };
    if r.session_id.as_ref() != Some(&s.id) || s.project_id.is_none() || r.pending_done.is_some() {
        return vec![];
    }
    match r.status {
        TaskStatus::Pending if b.control.queued => vec!["pause"],
        TaskStatus::Running if b.control.serial && !b.control.pause && b.control.step > 0 => {
            vec!["pause"]
        }
        TaskStatus::Paused => {
            let Some(p) = r.paused_state.as_ref().filter(|p| {
                p.session_id == s.id
                    && p.task.task_id == r.task_id
                    && p.failed_step_pos < p.task.steps.len()
                    && b.matches(&s.id, &p.task)
            }) else {
                return vec![];
            };
            if p.quota_wait.is_some() {
                vec!["pause", "takeover"]
            } else if p.task.mode == ExecutionMode::Serial || b.control.pending_takeover.is_some() {
                vec!["resume", "takeover"]
            } else {
                vec!["takeover"]
            }
        }
        _ => vec![],
    }
}
pub fn describe(data: &mut Value, r: &TaskRecord, s: &Session, cfg: &AppConfig) {
    data["revision"] = json!(revision(r, s));
    data["expected"] = json!(expected(r));
    data["allowed"] = json!(normalize_allowed_agents(Some(s.allowed_agents.clone())));
    if data["status"] != "unknown" && data["status"] != "completed" {
        data["actions"] = json!(actions(r, s));
    }
    if let Some(t) = r
        .batches
        .last()
        .and_then(|b| b.control.pending_takeover.as_ref())
    {
        data["original"] = json!({"pending":true, "agent": t.request.agent,
            "model":t.model.as_ref().map(|m|clean_mobile(cfg,m)),
            "requested":t.request.effort.as_ref().map(|e|clean_mobile(cfg,e)),
            "effort":t.mapped.as_ref().map(|e|clean_mobile(cfg,e)),
            "supplement": t.request.extra.as_ref().is_some_and(|v|!v.trim().is_empty())});
    } else if let Some(p) = r.paused_state.as_ref() {
        if let Some(step) = p.task.steps.get(p.failed_step_pos) {
            data["original"] = json!({"agent":step.agent,"model":step.model.as_ref().map(|m|clean_mobile(cfg,m)),
                "effort":step.effective_effort.as_ref().map(|e|clean_mobile(cfg,e))});
        }
    }
}

fn project_root(p: &Project) -> Option<PathBuf> {
    let path = Path::new(&p.path);
    if !path.is_absolute() || !path.is_dir() {
        return None;
    }
    let root = path.canonicalize().ok()?;
    // Do not expose the Harness source project as a remote execution target.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .canonicalize()
        .ok();
    if repo.is_some_and(|repo| root.starts_with(&repo) || repo.starts_with(&root))
        || root.join("src-tauri/src/runner.rs").is_file() && root.join("AGENTS.md").is_file()
    {
        return None;
    }
    Some(root)
}
fn valid_file(root: &Path, file: &str) -> bool {
    let p = Path::new(file);
    if file.contains(['*', '?', '\r', '\n', '\0'])
        || !p.is_absolute()
        || p.file_name().is_none()
        || p.components().any(|c| {
            matches!(c, std::path::Component::ParentDir)
                || matches!(c,std::path::Component::Normal(v) if v.to_string_lossy().contains(':'))
        })
    {
        return false;
    }
    #[cfg(windows)]
    if !matches!(p.components().next(),Some(std::path::Component::Prefix(v)) if matches!(v.kind(),std::path::Prefix::Disk(_)))
    {
        return false;
    }
    if p.is_dir() {
        return false;
    }
    for parent in p.ancestors() {
        match parent.symlink_metadata() {
            Ok(_) => return parent.canonicalize().is_ok_and(|a| a.starts_with(root)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    false
}
fn model_allowed(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 128
        && !m.starts_with('-')
        && m.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c))
}
pub fn catalog(g: &SharedInner) -> Value {
    let projects: Vec<_> = g
        .persisted
        .projects
        .iter()
        .filter(|p| project_root(p).is_some())
        .map(|p| json!({"id":p.id,"name":clean_mobile(&g.config,&p.name)}))
        .collect();
    let sessions:Vec<_>=g.persisted.sessions.iter().filter(|s| s.project_id.as_ref().is_some_and(|id|projects.iter().any(|p|p["id"]==*id)))
        .map(|s|json!({"id":s.id,"project":s.project_id,"name":s.mobile_title.as_ref().map(|t|clean_mobile(&g.config,t)).unwrap_or_else(||format!("会话 {}",&hash(&s.id)[..12])),
            "allowed":normalize_allowed_agents(Some(s.allowed_agents.clone()))})).collect();
    let mut models = vec![];
    for cap in &g.capabilities {
        let default = router::resolve_effort_and_model(cap.agent, None).1;
        for m in &cap.models {
            if !model_allowed(m)
                || clean_mobile(&g.config, m) != *m
                || (cap.agent == AgentKind::Gemini && !capabilities::safe_agy_option(&g.config, m))
            {
                continue;
            }
            let efforts: HashMap<_, _> = crate::models::PROTOCOL_EFFORTS
                .iter()
                .filter_map(|&e| mapped(cap, m, e).map(|a| (e, a)))
                .collect();
            models.push(json!({"agent":cap.agent,"model":m,"efforts":efforts,"preferred":default.as_ref()==Some(m)}));
        }
    }
    json!({"projects":projects,"sessions":sessions,"models":models})
}
fn mapped(cap: &AgentCapability, m: &str, e: &str) -> Option<String> {
    if !crate::models::PROTOCOL_EFFORTS.contains(&e)
        || !cap.models.iter().any(|v| v == m)
        || !model_allowed(m)
    {
        return None;
    }
    let a = router::resolve_dispatch_effort(cap.agent, Some(m), e, std::slice::from_ref(cap));
    if e == "high" && capabilities::effort_rank(&a) > 4 {
        return None;
    }
    Some(a)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    agent: AgentKind,
    model: String,
    effort: String,
    instruction: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    project: String,
    session: Option<String>,
    allowed: Option<Vec<AgentKind>>,
    title: String,
    requirements: String,
    steps: Vec<Line>,
    files: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Action {
    batch: String,
    expected: usize,
    kind: Option<String>,
    agent: Option<AgentKind>,
    model: Option<String>,
    effort: Option<String>,
    extra: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingTakeover {
    request: Action,
    model: Option<String>,
    mapped: Option<String>,
}
pub struct Job {
    sid: String,
    tid: String,
    id: String,
    receipt: String,
    revision: String,
}
fn prepare_dispatch(
    db: &mut PersistedState,
    cfg: &AppConfig,
    caps: &[AgentCapability],
    req: Dispatch,
) -> Result<(String, String), String> {
    let project = db
        .projects
        .iter()
        .find(|p| p.id == req.project)
        .ok_or("项目已失效")?;
    let root = project_root(project).ok_or("请选择可用的非 Harness 项目")?;
    let session = match &req.session {
        Some(id) => Some(
            db.sessions
                .iter()
                .find(|s| s.id == *id && s.project_id.as_ref() == Some(&req.project))
                .ok_or("会话或项目已变化")?,
        ),
        None => None,
    };
    let allowed = match (session, req.allowed) {
        (Some(s), None) => normalize_allowed_agents(Some(s.allowed_agents.clone())),
        (None, Some(list)) if !list.is_empty() => normalize_allowed_agents(Some(list)),
        _ => return Err("新会话必须指定准入，已有会话不可修改准入".into()),
    };
    if req.title.trim().is_empty()
        || req.title.chars().count() > 120
        || req.title.contains(['\r', '\n'])
        || req.requirements.trim().is_empty()
        || req.steps.is_empty()
    {
        return Err("请填写单行标题、要求和串行步骤".into());
    }
    let mut steps = vec![];
    for (i, line) in req.steps.into_iter().enumerate() {
        let index = i + 1;
        if !allowed.contains(&line.agent) || line.instruction.trim().is_empty() {
            return Err(format!("第 {index} 步未准入或缺少指令"));
        }
        let effort = caps
            .iter()
            .find(|c| c.agent == line.agent)
            .and_then(|c| mapped(c, &line.model, &line.effort))
            .ok_or_else(|| format!("第 {index} 步模型或档位不可用"))?;
        steps.push(TaskStep {
            index,
            agent: line.agent,
            instruction: line.instruction,
            model: Some(line.model.clone()),
            effort: EffortLevel::from_protocol(&line.effort),
            effective_effort: Some(effort),
            auto_routed: false,
            explicit_model: Some(line.model),
            explicit_effort: Some(line.effort),
        });
    }
    for (i, file) in req.files.iter().enumerate() {
        if !valid_file(&root, file) {
            return Err(format!(
                "返回文件第 {} 行须为项目内绝对文件路径，不含通配符",
                i + 1
            ));
        }
    }
    let tid = format!(
        "M{:03}",
        db.tasks
            .iter()
            .filter_map(|r| r.task_id.strip_prefix('M')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("无法分配任务号")?
    );
    let sid = session
        .map(|s| s.id.clone())
        .unwrap_or_else(next_session_id);
    let trigger = next_message_id();
    let task = DispatchTask {
        task_id: tid.clone(),
        description: req.title.clone(),
        mode: ExecutionMode::Serial,
        steps,
        requirements: req.requirements,
        expected_return: req.files.join("\n"),
        checkpoints: String::new(),
        reply_to: String::new(),
        email_id: trigger.clone(),
        session_name: None,
        project_name: None,
        allowed_agents: Some(allowed.clone()),
        return_files: (!req.files.is_empty()).then_some(ReturnFilesSpec::Explicit(req.files)),
        raw_attachments: vec![],
        dispatch_attachments: vec![],
        dispatch_attachment_notes: vec![],
        dispatch_attachment_total_count: 0,
        send_mode: Default::default(),
        takeover: None,
    };
    validate_dispatch_admission(&task, session).map_err(|_| "会话准入已变化")?;
    let now = now_str();
    if session.is_none() {
        db.sessions.insert(
            0,
            Session {
                id: sid.clone(),
                title: req.title.clone(),
                mobile_title: Some(clean_mobile(cfg, &req.title)),
                allowed_agents: allowed.clone(),
                project_id: Some(req.project),
                created_at: now.clone(),
                updated_at: now.clone(),
                messages: vec![],
                native_sessions: HashMap::new(),
                last_execution: None,
                running_count: 0,
                queued_count: 0,
            },
        );
    }
    let s = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
    s.messages.push(ChatMessage {
        id: trigger.clone(),
        sender: ChatSender::Muse,
        content: format!(
            "[{tid}] 手机派发 · {}\n{}\n{}",
            task.description,
            task.requirements,
            task.steps
                .iter()
                .map(|s| format!("{}. {}：{}", s.index, s.agent.display_name(), s.instruction))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        timestamp: now.clone(),
        task_id: Some(tid.clone()),
        attachments: vec![],
        is_status: false,
        process_events: vec![],
        process_duration_secs: None,
        is_queued: true,
    });
    s.updated_at = now.clone();
    let mut batch = Batch::new(&sid, &trigger, &task.email_id, &task.steps, false);
    batch.control = Control {
        origin: Origin::PhoneOnly,
        root: Some(root),
        admission: allowed,
        queued: true,
        serial: true,
        step: 1,
        ..Default::default()
    };
    let paused = checkpoint(task, s, &trigger, None);
    db.tasks.insert(
        0,
        TaskRecord {
            task_id: tid.clone(),
            description: req.title,
            mode: ExecutionMode::Serial,
            status: TaskStatus::Pending,
            current_step: "手机派发排队中".into(),
            logs: vec![],
            created_at: now.clone(),
            updated_at: now,
            session_id: Some(sid.clone()),
            paused_state: Some(paused),
            pending_done: None,
            batches: vec![batch],
            legacy_generation: None,
        },
    );
    Ok((sid, tid))
}

fn checkpoint(
    task: DispatchTask,
    s: &Session,
    trigger: &str,
    project_note: Option<String>,
) -> PausedTaskState {
    PausedTaskState {
        review_step_indices: identify_review_step_indices(&task),
        failed_agent: task.steps[0].agent,
        task,
        session_id: s.id.clone(),
        session_title: s.title.clone(),
        project_note,
        muse_msg_id: trigger.into(),
        failed_step_pos: 0,
        quota_wait: None,
        pause_reason: PauseReason::StepBoundary,
        failure_reason: "开始前暂停".into(),
        completed_outputs: vec![],
        notes: vec![],
        collected_events: vec![],
        partial_progress_summary: vec![],
    }
}

const STALE: &str = "任务状态或步骤已变化，请刷新后重新确认";
const SAVE: &str = "未能保存任务状态，未启动操作，请回桌面核实";
fn validate_target(db: &PersistedState, s: &Session, r: &TaskRecord) -> Result<PathBuf, String> {
    let root = db
        .projects
        .iter()
        .find(|p| Some(&p.id) == s.project_id.as_ref())
        .and_then(project_root)
        .ok_or("项目无效或不允许远程操作")?;
    let b = r.batches.last().ok_or(STALE)?;
    if b.control.root.as_ref().is_some_and(|path| path != &root) {
        return Err("项目已变更，请回桌面核实".into());
    }
    if let Some(p) = &r.paused_state {
        if let Some(ReturnFilesSpec::Explicit(files)) = &p.task.return_files {
            if b.control.phone() && files.iter().any(|file| !valid_file(&root, file)) {
                return Err("返回文件已超出项目范围".into());
            }
        }
    }
    Ok(root)
}
fn takeover_config(
    original: &TaskStep,
    a: &Action,
    caps: &[AgentCapability],
) -> Result<(Option<String>, Option<String>), String> {
    let agent = a.agent.ok_or("请选择接手 Agent")?;
    let model = a.model.clone().or_else(|| {
        if agent == original.agent {
            original.model.clone()
        } else {
            router::resolve_effort_and_model(agent, None).1
        }
    });
    let effort = a
        .effort
        .as_deref()
        .map(|requested| {
            caps.iter()
                .find(|c| c.agent == agent)
                .and_then(|c| mapped(c, model.as_deref()?, requested))
                .ok_or("接手模型或档位不可用")
        })
        .transpose()?;
    resolve_takeover_configuration(original, agent, model, effort, caps)
        .map_err(|_| "接手模型或档位不兼容".into())
}

fn validate_claim(
    r: &TaskRecord,
    s: &Session,
    caps: &[AgentCapability],
    replacement: Option<&Action>,
) -> Result<(Vec<AgentKind>, Option<PendingTakeover>), String> {
    let p = r.paused_state.as_ref().ok_or(STALE)?;
    let b = r.batches.last().ok_or(STALE)?;
    if !b.matches(&s.id, &p.task)
        || p.session_id != s.id
        || p.task.task_id != r.task_id
        || r.session_id.as_ref() != Some(&s.id)
    {
        return Err(STALE.into());
    }
    let original = p.task.steps.get(p.failed_step_pos).ok_or(STALE)?;
    let allowed = normalize_allowed_agents(Some(s.allowed_agents.clone()));
    if !b.control.admission.is_empty() && b.control.admission != allowed {
        return Err("会话准入已变化，请回桌面核实".into());
    }
    let saved = b.control.pending_takeover.as_ref();
    let takeover = if let Some(a) = replacement.or_else(|| saved.map(|t| &t.request)) {
        if a.batch != b.id || a.expected != original.index {
            return Err(STALE.into());
        }
        let agent = a.agent.ok_or("请选择接手 Agent")?;
        if !allowed.contains(&agent) {
            return Err("接手 Agent 未准入".into());
        }
        if a.model.as_ref().is_some_and(|m| {
            !model_allowed(m)
                || !caps
                    .iter()
                    .any(|c| c.agent == agent && c.models.contains(m))
        }) || a
            .effort
            .as_ref()
            .is_some_and(|e| !crate::models::PROTOCOL_EFFORTS.contains(&e.as_str()))
        {
            return Err("接手模型或档位不可用".into());
        }
        let (model, mapped) = takeover_config(original, a, caps)?;
        if !caps
            .iter()
            .any(|c| c.agent == agent && model.as_ref().is_some_and(|m| c.models.contains(m)))
            || replacement.is_none()
                && saved.is_some_and(|t| t.model != model || t.mapped != mapped)
        {
            return Err("接手配置已变化，请重新选择接手配置并确认".into());
        }
        Some(PendingTakeover {
            request: a.clone(),
            model,
            mapped,
        })
    } else {
        None
    };
    for (i, step) in p.task.steps.iter().enumerate().skip(p.failed_step_pos) {
        if i == p.failed_step_pos && takeover.is_some() {
            continue;
        }
        if !allowed.contains(&step.agent) {
            return Err(format!("第 {} 步未准入", step.index));
        }
    }
    Ok((allowed, takeover))
}

fn apply(
    db: &mut PersistedState,
    cfg: &AppConfig,
    caps: &[AgentCapability],
    verb: &str,
    id: &str,
    rev: &str,
    body: &[u8],
    key: &str,
) -> Result<(String, String, Option<Job>), String> {
    let (sid, tid) = if verb == "dispatch" {
        let req =
            serde_json::from_slice(body).map_err(|_| "派发格式有误，请检查项目、准入和步骤")?;
        prepare_dispatch(db, cfg, caps, req)?
    } else {
        let a: Action = serde_json::from_slice(body).map_err(|_| "操作参数无效")?;
        let pos = db
            .tasks
            .iter()
            .position(|r| r.batches.last().is_some_and(|b| b.id == id))
            .ok_or(STALE)?;
        let r = &db.tasks[pos];
        let s = db
            .sessions
            .iter()
            .find(|s| Some(&s.id) == r.session_id.as_ref())
            .ok_or(STALE)?;
        if rev != revision(r, s) || a.batch != id || expected(r) != a.expected {
            return Err(STALE.into());
        }
        if !actions(r, s).contains(&verb) {
            return Err("当前状态不支持此操作".into());
        }
        if verb != "takeover"
            && (a.agent.is_some() || a.model.is_some() || a.effort.is_some() || a.extra.is_some())
        {
            return Err("此操作不允许修改步骤".into());
        }
        let root = validate_target(db, s, r)?;
        if verb == "pause" {
            let r = &mut db.tasks[pos];
            match (r.status, a.kind.as_deref()) {
                (TaskStatus::Paused, Some("quota")) => {
                    if !quota::stop(r, quota::Stop::UserPause) {
                        return Err(STALE.into());
                    }
                }
                (TaskStatus::Pending, Some("queued")) => {
                    let b = r.batches.last_mut().unwrap();
                    b.control.queued = false;
                    r.status = TaskStatus::Paused;
                    r.current_step = "已暂停排队，等待继续".into();
                    for receipt in db
                        .operations
                        .values_mut()
                        .filter(|x| x.id == id && x.state == "accepted")
                    {
                        if b.control.pending_takeover.is_some() {
                            receipt.finish("paused", "接手待继续，尚未启动");
                        } else {
                            receipt.finish("done", "已暂停排队，未启动");
                        }
                    }
                }
                (TaskStatus::Running, Some("running")) => {
                    r.batches.last_mut().unwrap().control.pause = true;
                    r.current_step = "已请求暂停，当前步仍在运行".into();
                }
                _ => return Err(STALE.into()),
            }
            r.batches.last_mut().unwrap().control.generation += 1;
            r.updated_at = now_str();
            return Ok((id.into(), r.task_id.clone(), None));
        }
        let (allowed, takeover) = validate_claim(r, s, caps, (verb == "takeover").then_some(&a))?;
        let r = &mut db.tasks[pos];
        if verb == "takeover" {
            quota::stop(r, quota::Stop::Takeover);
        }
        let b = r.batches.last_mut().unwrap();
        b.control.generation += 1;
        b.control.queued = true;
        b.control.root = Some(root);
        b.control.admission = allowed;
        b.control.pending_takeover = takeover;
        r.status = TaskStatus::Pending;
        r.current_step = "等待会话空闲后继续".into();
        r.updated_at = now_str();
        (s.id.clone(), r.task_id.clone())
    };
    let r = db.tasks.iter().find(|r| r.task_id == tid).ok_or(STALE)?;
    let s = db.sessions.iter().find(|s| s.id == sid).ok_or(STALE)?;
    let id = r.batches.last().unwrap().id.clone();
    let job = Job {
        revision: revision(r, s),
        sid,
        tid: tid.clone(),
        id: id.clone(),
        receipt: key.into(),
    };
    Ok((id, tid, Some(job)))
}

pub fn submit(
    g: &mut SharedInner,
    device: &str,
    key: &str,
    verb: &str,
    id: &str,
    rev: &str,
    body: &[u8],
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<(Receipt, Option<Job>), &'static str> {
    let key = format!("{device}:{key}");
    let fingerprint = hash([verb.as_bytes(), id.as_bytes(), rev.as_bytes(), body].join(&0));
    if let Some(old) = g.persisted.operations.get(&key) {
        return if old.hash == fingerprint {
            Ok((old.clone(), None))
        } else {
            Err("同一请求键的操作内容不一致")
        };
    }
    let mut next = g.persisted.clone();
    let mut receipt = Receipt {
        settings_at: None,
        order: None,
        hash: fingerprint,
        id: id.into(),
        task: String::new(),
        state: "accepted".into(),
        reason: "已受理，等待会话空闲".into(),
        code: 202,
    };
    next.operations.insert(key.clone(), receipt.clone());
    let job = match apply(
        &mut next,
        &g.config,
        &g.capabilities,
        verb,
        id,
        rev,
        body,
        &key,
    ) {
        Ok((id, tid, job)) => {
            receipt.id = id;
            receipt.task = clean_mobile(&g.config, &tid);
            if job.is_none() {
                receipt.finish("done", "已执行暂停请求，请查看任务当前状态");
            }
            job
        }
        Err(reason) => {
            receipt.finish("rejected", &reason);
            receipt.code = if reason == STALE { 412 } else { 409 };
            next = g.persisted.clone();
            None
        }
    };
    next.operations.insert(key, receipt.clone());
    save(&next).map_err(|_| SAVE)?;
    g.persisted = next;
    Ok((receipt, job))
}

type Claim = (PausedTaskState, Vec<AgentKind>);
fn claim(
    db: &mut PersistedState,
    caps: &[AgentCapability],
    job: &Job,
    authorized: bool,
) -> Result<Claim, String> {
    let r = db
        .tasks
        .iter()
        .find(|r| r.task_id == job.tid)
        .ok_or(STALE)?;
    let s = db.sessions.iter().find(|s| s.id == job.sid).ok_or(STALE)?;
    if !authorized {
        return Err("授权已失效，未启动".into());
    }
    if revision(r, s) != job.revision
        || r.status != TaskStatus::Pending
        || !r
            .batches
            .last()
            .is_some_and(|b| b.id == job.id && b.control.queued)
        || !db
            .operations
            .get(&job.receipt)
            .is_some_and(|r| r.state == "accepted")
    {
        return Err(STALE.into());
    }
    validate_target(db, s, r)?;
    let (allowed, _) = validate_claim(r, s, caps, None)?;
    let r = db.tasks.iter_mut().find(|r| r.task_id == job.tid).unwrap();
    let mut paused = r.paused_state.take().unwrap();
    // Consume only on the candidate snapshot. claim_saved commits it before launch.
    if let Some(t) = r
        .batches
        .last_mut()
        .unwrap()
        .control
        .pending_takeover
        .take()
    {
        let a = t.request;
        let agent = a.agent.unwrap();
        let (_, task) = prepare_takeover(&mut paused, agent, t.model, t.mapped, a.extra.as_deref());
        paused.task = task;
        let step = &mut paused.task.steps[paused.failed_step_pos];
        step.explicit_model = a.model.clone();
        step.explicit_effort = a.effort.clone();
    }
    let b = r.batches.last_mut().unwrap();
    b.control.queued = false;
    b.control.generation += 1;
    b.control.step = paused.task.steps[paused.failed_step_pos].index;
    r.status = TaskStatus::Running;
    r.current_step = "准备执行".into();
    r.updated_at = now_str();
    if let Some(m) = db
        .sessions
        .iter_mut()
        .find(|s| s.id == job.sid)
        .and_then(|s| s.messages.iter_mut().find(|m| m.id == paused.muse_msg_id))
    {
        m.is_queued = false;
    }
    db.operations
        .get_mut(&job.receipt)
        .unwrap()
        .finish("done", "已执行操作，任务结果请看详情");
    Ok((paused, allowed))
}

fn claim_saved(
    g: &mut SharedInner,
    job: &Job,
    authorized: bool,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Option<Claim> {
    if !g
        .persisted
        .operations
        .get(&job.receipt)
        .is_some_and(|r| r.state == "accepted")
    {
        return None;
    }
    let mut next = g.persisted.clone();
    let result = claim(&mut next, &g.capabilities, job, authorized);
    let reason = match result {
        Ok(data) if save(&next).is_ok() => {
            g.persisted = next;
            return Some(data);
        }
        Ok(_) => SAVE.to_owned(),
        Err(e) => e,
    };
    let db = &mut g.persisted;
    db.operations
        .get_mut(&job.receipt)
        .unwrap()
        .finish("rejected", &reason);
    if let Some(r) = db.tasks.iter_mut().find(|r| {
        r.task_id == job.tid
            && r.status == TaskStatus::Pending
            && r.batches
                .last()
                .is_some_and(|b| b.id == job.id && b.control.queued)
    }) {
        let c = &mut r.batches.last_mut().unwrap().control;
        c.queued = false;
        c.generation += 1;
        r.status = TaskStatus::Paused;
        r.current_step = reason;
    }
    None
}

// Called after acquiring the session slot. Hold the service lock until the
// guarded transition is saved, including rejection after revocation.
pub(crate) fn claim_queued(
    service: &crate::mobile_access::MobileAccess,
    epoch: crate::mobile_access::ServiceEpoch,
    device: &str,
    source: &Mutex<SharedInner>,
    job: &Job,
    save: fn(&PersistedState) -> Result<(), String>,
) -> Option<Claim> {
    service.with_control(epoch, device, |authorized| {
        let mut g = source.lock().unwrap();
        let result = claim_saved(&mut g, job, authorized, save);
        if result.is_none() {
            let _ = save(&g.persisted);
        }
        result
    })
}

impl AppController {
    pub(crate) fn queue_mobile(
        &self,
        job: Job,
        service: crate::mobile_access::MobileAccess,
        epoch: crate::mobile_access::ServiceEpoch,
        device: String,
    ) {
        let slot = self.session_locks.enqueue(&job.sid);
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            let _slot = match slot {
                SessionAcquireResult::Immediate(g) => g,
                SessionAcquireResult::Queued(w) => w.wait().await,
            };
            let claim = claim_queued(
                &service,
                epoch,
                &device,
                &controller.inner,
                &job,
                config::save_state,
            );
            controller.emit_snapshot();
            let Some((p, allowed)) = claim else {
                controller.resume_suspended_email_task(&job.sid).await;
                return;
            };
            let _running = SessionRunningGuard::acquire(controller.clone(), job.sid.clone());
            if p.task.email_id.starts_with("local:") && p.task.reply_to.is_empty() {
                controller
                    .resume_local_checkpoint(job.sid.clone(), p.task, p.muse_msg_id)
                    .await;
            } else {
                controller
                    .execute_pipeline_from_step(
                        job.sid.clone(),
                        p.session_title,
                        allowed,
                        p.muse_msg_id,
                        p.project_note,
                        p.task,
                        p.failed_step_pos,
                        None,
                        p.completed_outputs,
                        p.notes,
                        p.collected_events,
                        p.review_step_indices,
                        false,
                    )
                    .await;
            }
            controller.resume_suspended_email_task(&job.sid).await;
        });
    }
}

pub(super) fn next_step(record: &mut TaskRecord, task: &DispatchTask, step: &TaskStep) -> bool {
    let Some(batch) = record.batches.last_mut() else {
        return true;
    };
    if batch.control.pause {
        return false;
    }
    batch.control.step = step.index;
    batch.control.serial = task.mode == ExecutionMode::Serial;
    true
}
pub(super) fn boundary(record: &mut TaskRecord, p: PausedTaskState) {
    let b = record.batches.last_mut().unwrap();
    b.control.step = p.task.steps[p.failed_step_pos].index;
    b.control.pause = false;
    b.control.generation += 1;
    record.status = TaskStatus::Paused;
    record.current_step = format!("已暂停，等待继续第 {} 步", b.control.step);
    record.paused_state = Some(p);
}

pub(super) fn hold_quota(record: &mut TaskRecord) -> bool {
    if record.batches.last().is_some_and(|b| b.control.pause)
        && quota::stop(record, quota::Stop::UserPause)
    {
        record.batches.last_mut().unwrap().control.pause = false;
        true
    } else {
        false
    }
}

pub(super) fn finish_phone(r: &mut TaskRecord, task: &DispatchTask, interrupted: bool) {
    if let (Some(b), Some(ReturnFilesSpec::Explicit(files))) =
        (r.batches.last_mut(), &task.return_files)
    {
        if let Some(root) = &b.control.root {
            let entries = files
                .iter()
                .filter(|p| valid_file(root, p))
                .filter_map(|p| {
                    let path = Path::new(p);
                    let m = path.metadata().ok()?;
                    Some((path.file_name()?.to_string_lossy().to_string(), m.len()))
                })
                .collect();
            b.set_files(entries);
        }
    }
    Batch::finish(
        r,
        if interrupted {
            "interrupted"
        } else {
            "completed"
        },
    );
    r.status = if interrupted {
        TaskStatus::Interrupted
    } else {
        TaskStatus::Completed
    };
    r.paused_state = None;
    r.pending_done = None;
    r.current_step = if interrupted {
        "用户中断"
    } else {
        "手机任务已完成"
    }
    .into();
}
impl AppController {
    pub(super) fn phone_workdir(
        &self,
        task: &DispatchTask,
        sid: &str,
    ) -> Option<Result<PathBuf, String>> {
        let g = self.inner.lock().unwrap();
        let db = &g.persisted;
        let r = db.tasks.iter().find(|r| r.task_id == task.task_id)?;
        let b = r.batches.last()?;
        if !b.control.phone() {
            return None;
        }
        let Some(s) = db.sessions.iter().find(|s| s.id == sid) else {
            return Some(Err(STALE.into()));
        };
        if !b.matches(sid, task)
            || b.control.admission != normalize_allowed_agents(Some(s.allowed_agents.clone()))
        {
            return Some(Err(STALE.into()));
        }
        Some(validate_target(db, s, r))
    }
    pub(super) fn reserve_mail(
        &self,
        sid: &str,
        task: &DispatchTask,
        trigger: &str,
        note: Option<String>,
    ) -> bool {
        if task.mode != ExecutionMode::Serial || task.takeover.is_some() || task.steps.is_empty() {
            return false;
        }
        let mut g = self.inner.lock().unwrap();
        let db = &mut g.persisted;
        let Some(s) = db
            .sessions
            .iter()
            .find(|s| s.id == sid && s.project_id.is_some())
        else {
            return false;
        };
        let Some(r) = db.tasks.iter_mut().find(|r| {
            r.task_id == task.task_id && r.batches.is_empty() && r.status == TaskStatus::Pending
        }) else {
            return false;
        };
        let mut b = Batch::new(sid, trigger, &task.email_id, &task.steps, false);
        b.control.queued = true;
        b.control.serial = true;
        b.control.step = task.steps[0].index;
        r.batches.push(b);
        r.paused_state = Some(checkpoint(task.clone(), s, trigger, note));
        true
    }
    pub(super) fn dequeue_mail(&self, task: &DispatchTask, sid: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        let db = &mut g.persisted;
        let Some(r) = db
            .tasks
            .iter_mut()
            .find(|r| r.task_id == task.task_id && r.status == TaskStatus::Pending)
        else {
            return false;
        };
        let Some(b) = r
            .batches
            .last_mut()
            .filter(|b| b.matches(sid, task) && b.control.queued && b.control.generation == 0)
        else {
            return false;
        };
        let allowed = db
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| normalize_allowed_agents(Some(s.allowed_agents.clone())));
        if !allowed.is_some_and(|a| task.steps.iter().all(|s| a.contains(&s.agent))) {
            b.control.queued = false;
            r.status = TaskStatus::Paused;
            r.current_step = "会话或准入变化，未启动".into();
            if let Some(p) = &mut r.paused_state {
                p.pause_reason = PauseReason::Unknown;
            }
            let _ = config::save_state(db);
            return false;
        }
        b.control.queued = false;
        r.paused_state = None;
        true
    }
    pub(super) fn paused_revision(&self, sid: &str, tid: &str) -> Option<String> {
        let g = self.inner.lock().unwrap();
        let s = g.persisted.sessions.iter().find(|s| s.id == sid)?;
        let r = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == tid && r.status == TaskStatus::Paused)?;
        Some(revision(r, s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> SharedInner {
        let mut g = SharedInner::default();
        g.capabilities = capabilities::default_capabilities();
        g.persisted.projects.push(Project {
            id: "p".into(),
            name: "测试".into(),
            path: std::env::temp_dir().to_string_lossy().into(),
            created_at: now_str(),
        });
        g
    }
    fn request() -> Value {
        let line = json!({"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"执行"});
        json!({"title":"示例","project":"p","allowed":["Gpt"],"requirements":"测试","steps":[line,line],"files":[]})
    }
    fn post(g: &mut SharedInner, k: &str, req: Value) -> (Receipt, Option<Job>) {
        submit(
            g,
            "device",
            k,
            "dispatch",
            "",
            "",
            req.to_string().as_bytes(),
            |_| Ok(()),
        )
        .unwrap()
    }
    fn act(g: &mut SharedInner, k: &str, op: &str, kind: &str) -> (Receipt, Option<Job>) {
        let r = &g.persisted.tasks[0];
        let id = r.batches[0].id.clone();
        let rev = revision(r, &g.persisted.sessions[0]);
        let mut body = json!({"batch":id,"expected":expected(r)});
        if op == "pause" {
            body["kind"] = json!(kind)
        }
        if op == "takeover" {
            body["agent"] = json!("Gpt");
            body["extra"] = json!("补充")
        }
        submit(
            g,
            "device",
            k,
            op,
            &id,
            &rev,
            body.to_string().as_bytes(),
            |_| Ok(()),
        )
        .unwrap()
    }
    #[test]
    fn mobile_duplicate_lost_response_and_restart() {
        let mut g = state();
        let (receipt, job) = post(&mut g, "one", request());
        assert_eq!(receipt.code, 202);
        assert!(post(&mut g, "one", request()).1.is_none());
        assert!(
            submit(&mut g, "device", "one", "dispatch", "", "", b"{}", |_| Ok(
                ()
            ))
            .is_err()
        );
        assert_eq!(g.persisted.tasks.len(), 1);
        let mut restored: PersistedState =
            serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
        on_restart(&mut restored);
        assert_eq!(restored.operations["device:one"].state, "uncertain");
        assert_eq!(restored.tasks[0].status, TaskStatus::Paused);
        g.persisted = restored;
        assert!(claim_saved(&mut g, &job.unwrap(), true, |_| Ok(())).is_none());
        assert!(post(&mut g, "one", request()).1.is_none());
        let job = act(&mut g, "again", "resume", "").1.unwrap();
        assert!(claim_saved(&mut g, &job, true, |_| Ok(())).is_some());
        assert!(claim_saved(&mut g, &job, true, |_| Ok(())).is_none());
        g.persisted.tasks[0].current_step = "步骤 1/2：检查发信失败".into();
        on_restart(&mut g.persisted);
        assert!(!recover_done(&g.persisted.tasks[0]));
        assert_eq!(g.persisted.operations["device:again"].state, "uncertain");
        assert_eq!(g.persisted.tasks.len(), 1);
    }
    #[test]
    fn mobile_rejects_whole_dispatch_and_bad_project() {
        let mut g = state();
        let mut bad = request();
        bad["steps"][1]["agent"] = json!("Gemini");
        assert!(post(&mut g, "a", bad).0.reason.contains("第 2 步"));
        let mut bad = request();
        bad["files"] = json!(["..\\*.txt"]);
        assert!(post(&mut g, "b", bad).0.reason.contains("第 1 行"));
        let mut bad = request();
        bad["allowed"] = json!([]);
        assert_eq!(post(&mut g, "c", bad).0.state, "rejected");
        assert!(g.persisted.sessions.is_empty() && g.persisted.tasks.is_empty());
        let root = std::env::temp_dir().canonicalize().unwrap();
        assert!(valid_file(
            &root,
            std::env::temp_dir()
                .join("mobile-output.md")
                .to_str()
                .unwrap()
        ));
        assert!(!valid_file(&root, r"D:\harness\AGENTS.md"));
        g.persisted.projects[0].path = env!("CARGO_MANIFEST_DIR").into();
        assert!(catalog(&g)["projects"].as_array().unwrap().is_empty());
        assert_eq!(post(&mut g, "d", request()).0.state, "rejected");
    }
    #[test]
    fn mobile_pause_is_not_claimed_by_earlier_mail() {
        let mut g = state();
        post(&mut g, "one", request());
        act(&mut g, "p", "pause", "queued");
        let s = &g.persisted.sessions[0];
        let r = &g.persisted.tasks[0];
        let seen = revision(r, s);
        assert!(!mail_slot_current(r, s, None));
        assert!(mail_slot_current(r, s, Some(&seen)));
        act(&mut g, "resume", "resume", "");
        let s = &g.persisted.sessions[0];
        let r = &g.persisted.tasks[0];
        assert!(!mail_slot_current(r, s, None));
        assert!(!mail_slot_current(r, s, Some(&seen)));
    }

    #[test]
    fn mobile_old_desktop_modal_same_step_repaused_after_claim() {
        for legacy in [false, true] {
            let mut g = state();
            let job = post(&mut g, "first", request()).1.unwrap();
            act(&mut g, "p", "pause", "queued");
            let r = &mut g.persisted.tasks[0];
            if legacy {
                r.batches.clear();
            }
            let s = &g.persisted.sessions[0];
            let old = pause_target(r, s).unwrap();
            check_target(r, s, &old).unwrap();
            let same = begin_paused_takeover(r, &job.sid).unwrap();
            r.status = TaskStatus::Paused;
            r.paused_state = Some(same);
            let restored: TaskRecord = serde_json::from_value(json!(r)).unwrap();
            let current = pause_target(&restored, s).unwrap();
            assert_eq!(old.batch, current.batch);
            assert_eq!(old.step, current.step);
            assert!(check_target(&restored, s, &old).is_err());
            check_target(&restored, s, &current).unwrap();
        }
    }

    #[test]
    fn mobile_old_desktop_modal_cannot_claim_another_pause() {
        let mut g = state();
        let job = post(&mut g, "first", request()).1.unwrap();
        act(&mut g, "p", "pause", "queued");
        let snapshot =
            PausedTaskSummary::from_record(&g.persisted.tasks[0], &g.persisted.sessions[0])
                .unwrap();
        let old: PauseTarget = serde_json::from_value(json!(snapshot)["target"].clone()).unwrap();
        assert_eq!(old.step, 1);
        let resume = act(&mut g, "r", "resume", "").1.unwrap();
        let (mut p, _) = claim_saved(&mut g, &resume, true, |_| Ok(())).unwrap();
        let r = &mut g.persisted.tasks[0];
        Batch::resume(r, &p.task, &job.sid, 0);
        assert!(next_step(r, &p.task, &p.task.steps[0]));
        act(&mut g, "p2", "pause", "running");
        let r = &mut g.persisted.tasks[0];
        let s = &g.persisted.sessions[0];
        assert!(!next_step(r, &p.task, &p.task.steps[1]));
        p.failed_step_pos = 1;
        boundary(r, p);
        assert!(check_target(r, s, &old).is_err());
        let current = pause_target(r, s).unwrap();
        assert_eq!(current.step, 2);
        check_target(r, s, &current).unwrap();
        for field in ["step", "batch", "revision"] {
            let mut stale = current.clone();
            match field {
                "step" => stale.step = 1,
                "batch" => stale.batch = "prior".into(),
                _ => stale.revision = old.revision.clone(),
            }
            assert!(check_target(r, s, &stale).is_err());
        }
        r.batches[0].control.generation += 1;
        assert!(check_target(r, s, &current).is_err());
        let same_step = pause_target(r, s).unwrap();
        r.batches[0].id.push('2');
        assert!(check_target(r, s, &same_step).is_err());
        let before_wait = pause_target(r, s).unwrap();
        r.paused_state.as_mut().unwrap().quota_wait = Some(quota::QuotaWait::new(
            "sample".into(),
            None,
            100,
            Some(200),
            false,
            0,
        ));
        assert!(check_target(r, s, &before_wait).is_err());
        let waiting = pause_target(r, s).unwrap();
        check_target(r, s, &waiting).unwrap();
        assert!(quota::stop(r, quota::Stop::Takeover));
        assert!(check_target(r, s, &waiting).is_err());
        let updated = PauseTarget {
            revision: revision(r, s),
            ..waiting
        };
        check_target(r, s, &updated).unwrap();
        assert_eq!(
            begin_paused_takeover(r, &job.sid).unwrap().failed_step_pos,
            1
        );
        assert!(check_target(r, s, &updated).is_err());
    }

    fn queue_deepseek(g: &mut SharedInner) -> Job {
        let mut req = request();
        req["allowed"] = json!(["Gpt", "DeepSeek"]);
        let id = post(g, "first", req).1.unwrap().id;
        act(g, "p", "pause", "queued");
        let p = g.persisted.tasks[0].paused_state.as_mut().unwrap();
        p.completed_outputs.push(CompletedStepOutput {
            step_index: 1,
            agent: AgentKind::Gpt,
            output: "保留".into(),
            is_review_step: false,
        });
        p.failed_step_pos = 1;
        let rev = revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
        let body = json!({"batch":id,"expected":2,"agent":"DeepSeek","model":"deepseek-v4-pro","effort":"medium","extra":"extra-261"}).to_string();
        let enqueue = |g: &mut SharedInner| {
            submit(
                g,
                "device",
                "t",
                "takeover",
                &id,
                &rev,
                body.as_bytes(),
                |_| Ok(()),
            )
            .unwrap()
        };
        let job = enqueue(g).1.unwrap();
        assert!(enqueue(g).1.is_none());
        job
    }

    #[test]
    fn mobile_queued_takeover_survives_pause_restart_and_save_failure_once() {
        for restart in [false, true] {
            let mut g = state();
            let old = queue_deepseek(&mut g);
            if !restart {
                act(&mut g, "p2", "pause", "queued");
            }
            g.persisted =
                serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
            if restart {
                on_restart(&mut g.persisted);
            }
            assert_eq!(g.persisted.operations["device:t"].state, "paused");
            let mut detail = json!({"status":"paused"});
            describe(
                &mut detail,
                &g.persisted.tasks[0],
                &g.persisted.sessions[0],
                &g.config,
            );
            assert_eq!(
                detail["original"],
                json!({"pending":true,"agent":"DeepSeek","model":"deepseek-v4-pro","requested":"medium","effort":"high","supplement":true})
            );
            assert!(!detail.to_string().contains("extra-261"));
            let failed = act(&mut g, "r", "resume", "").1.unwrap();
            assert!(claim_saved(&mut g, &failed, true, |_| Err("disk".into())).is_none());
            let retry = act(&mut g, "retry", "resume", "").1.unwrap();
            assert!(claim_saved(&mut g, &old, true, |_| Ok(())).is_none());
            assert!(claim_saved(&mut g, &failed, true, |_| Ok(())).is_none());
            let (p, _) = claim_saved(&mut g, &retry, true, |db| {
                assert!(db.tasks[0].batches[0].control.pending_takeover.is_none());
                Ok(())
            })
            .unwrap();
            assert_eq!(p.completed_outputs[0].output, "保留");
            let step = &p.task.steps[1];
            assert_eq!(step.agent, AgentKind::DeepSeek);
            assert_eq!(step.model.as_deref(), Some("deepseek-v4-pro"));
            assert_eq!(step.explicit_effort.as_deref(), Some("medium"));
            assert_eq!(step.effective_effort.as_deref(), Some("high"));
            assert_eq!(step.instruction.matches("extra-261").count(), 1);
            assert!(claim_saved(&mut g, &retry, true, |_| Ok(())).is_none());
        }
    }

    #[test]
    fn mobile_pending_takeover_rechecks_capability_and_authorization() {
        for changed in 0..4 {
            let mut g = state();
            queue_deepseek(&mut g);
            act(&mut g, "pause", "pause", "queued");
            if changed == 0 {
                g.persisted.tasks[0].batches[0]
                    .control
                    .pending_takeover
                    .as_mut()
                    .unwrap()
                    .mapped = Some("low".into());
                assert_eq!(act(&mut g, "r", "resume", "").0.state, "rejected");
            } else {
                let j = act(&mut g, "r", "resume", "").1.unwrap();
                if changed == 1 {
                    g.capabilities.retain(|c| c.agent != AgentKind::DeepSeek);
                }
                if changed == 2 {
                    g.persisted.sessions[0].allowed_agents = vec![AgentKind::Gpt];
                }
                assert!(claim_saved(&mut g, &j, changed != 3, |_| Ok(())).is_none());
            }
            let r = &g.persisted.tasks[0];
            assert_eq!(r.status, TaskStatus::Paused);
            assert!(r.batches[0].control.pending_takeover.is_some());
            assert_eq!(
                r.paused_state.as_ref().unwrap().task.steps[1].agent,
                AgentKind::Gpt
            );
        }
    }

    #[test]
    fn mobile_restart_during_quota_pause_consumes_only_old_request() {
        for operation in ["resume", "takeover"] {
            let mut g = state();
            let job = post(&mut g, "first", request()).1.unwrap();
            let (mut p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
            let r = &mut g.persisted.tasks[0];
            p.quota_wait = Some(quota::QuotaWait::new(
                "sample".into(),
                None,
                100,
                Some(200),
                false,
                0,
            ));
            r.paused_state = Some(p);
            r.status = TaskStatus::Paused;
            let c = quota::Check::begin(r, 230).unwrap();
            let retry = c.claim(r, &AgentKind::all()).unwrap();
            Batch::resume(r, &retry.task, &job.sid, 0);
            assert!(next_step(r, &retry.task, &retry.task.steps[0]));
            assert_eq!(act(&mut g, "p", "pause", "running").0.state, "done");
            let generation = g.persisted.tasks[0].batches[0].control.generation;
            g.persisted =
                serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
            quota::on_restart(&mut g.persisted.tasks[0]);
            on_restart(&mut g.persisted);
            let r = &g.persisted.tasks[0];
            assert_eq!(r.status, TaskStatus::Paused);
            assert_eq!(r.batches[0].control.generation, generation + 1);
            assert!(matches!(
                r.paused_state.as_ref().unwrap().pause_reason,
                PauseReason::RecoveryInterrupted
            ));
            let resume = act(&mut g, "r", operation, "").1.unwrap();
            let (p, _) = claim_saved(&mut g, &resume, true, |_| Ok(())).unwrap();
            assert!(claim_saved(&mut g, &resume, true, |_| Ok(())).is_none());
            let r = &mut g.persisted.tasks[0];
            Batch::resume(r, &p.task, &job.sid, 0);
            assert!(next_step(r, &p.task, &p.task.steps[0]));
            act(&mut g, "new", "pause", "running");
            assert!(!next_step(
                &mut g.persisted.tasks[0],
                &p.task,
                &p.task.steps[1]
            ));
        }
    }

    #[test]
    fn mobile_takeover_preserves_requested_and_mapped_efforts() {
        let mut g = state();
        let mut req = request();
        req["allowed"] = json!(["Gpt", "DeepSeek"]);
        let (_, job) = post(&mut g, "one", req);
        let id = job.unwrap().id;
        act(&mut g, "p", "pause", "queued");
        let rev = revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
        let body = json!({"batch":id,"expected":1,"agent":"DeepSeek","model":"deepseek-v4-pro","effort":"medium"});
        let (_, job) = submit(
            &mut g,
            "device",
            "t",
            "takeover",
            &id,
            &rev,
            body.to_string().as_bytes(),
            |_| Ok(()),
        )
        .unwrap();
        let (p, _) = claim_saved(&mut g, &job.unwrap(), true, |_| Ok(())).unwrap();
        assert_eq!(p.task.steps[0].explicit_effort.as_deref(), Some("medium"));
        assert_eq!(p.task.steps[0].effective_effort.as_deref(), Some("high"));
    }

    #[test]
    fn mobile_queue_pause_resume_rechecks_permission_and_admission() {
        for change in 0..3 {
            let mut g = state();
            let original = post(&mut g, "one", request()).1.unwrap();
            assert_eq!(act(&mut g, "p", "pause", "queued").0.state, "done");
            let job = act(&mut g, "r", "resume", "").1.unwrap();
            assert!(claim_saved(&mut g, &original, true, |_| Ok(())).is_none());
            if change == 1 {
                g.persisted.sessions[0].allowed_agents = vec![AgentKind::Gemini];
            }
            if change == 2 {
                g.persisted.sessions[0].project_id = None;
            }
            assert!(claim_saved(&mut g, &job, change != 0, |_| Ok(())).is_none());
            assert_eq!(g.persisted.tasks[0].status, TaskStatus::Paused);
            assert_eq!(g.persisted.operations["device:r"].state, "rejected");
        }
    }
    #[test]
    fn mobile_checkpoint_before_second_step_and_takeover_race() {
        let mut g = state();
        let job = post(&mut g, "one", request()).1.unwrap();
        let (mut p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        let task = p.task.clone();
        Batch::resume(&mut g.persisted.tasks[0], &task, &job.sid, 0);
        assert!(next_step(&mut g.persisted.tasks[0], &task, &task.steps[0]));
        let old = revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
        assert_eq!(act(&mut g, "p", "pause", "running").0.state, "done");
        assert!(!next_step(&mut g.persisted.tasks[0], &task, &task.steps[1]));
        p.completed_outputs.push(CompletedStepOutput {
            step_index: 1,
            agent: AgentKind::Gpt,
            output: "保留".into(),
            is_review_step: false,
        });
        p.failed_step_pos = 1;
        boundary(&mut g.persisted.tasks[0], p);
        g.persisted = serde_json::from_value(serde_json::to_value(&g.persisted).unwrap()).unwrap();
        let body = json!({"batch":job.id,"expected":2});
        assert_eq!(
            submit(
                &mut g,
                "device",
                "stale",
                "resume",
                &job.id,
                &old,
                body.to_string().as_bytes(),
                |_| Ok(())
            )
            .unwrap()
            .0
            .code,
            412
        );
        let job = act(&mut g, "t", "takeover", "").1.unwrap();
        assert!(begin_paused_takeover(&mut g.persisted.tasks[0], &job.sid).is_err());
        assert!(act(&mut g, "r", "resume", "").1.is_none());
        let (p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        assert_eq!(p.failed_step_pos, 1);
        assert_eq!(p.completed_outputs[0].output, "保留");
        assert!(p.task.steps[1].instruction.contains("补充"));
        assert_eq!(p.task.steps[0], task.steps[0]);
        assert!(g.persisted.tasks[0].batches[0].control.phone());
        finish_phone(&mut g.persisted.tasks[0], &p.task, false);
        assert_eq!(g.persisted.tasks[0].status, TaskStatus::Completed);
        assert!(g.persisted.tasks[0].pending_done.is_none());
        assert!(done_marker_covers_dispatch(&serde_json::from_value(json!({"task_id":"T1","sent_at":"t","via":"test","subject":"done","dispatch_email_id":"mail"})).unwrap(),Some("mail")));
    }
    #[test]
    fn mobile_guarded_save_and_existing_session() {
        let mut g = state();
        assert!(submit(
            &mut g,
            "device",
            "x",
            "dispatch",
            "",
            "",
            request().to_string().as_bytes(),
            |_| Err("internal".into())
        )
        .is_err());
        assert!(g.persisted.operations.is_empty() && g.persisted.tasks.is_empty());
        let job = post(&mut g, "one", request()).1.unwrap();
        assert!(claim_saved(&mut g, &job, true, |_| Err("internal".into())).is_none());
        assert_ne!(g.persisted.tasks[0].status, TaskStatus::Running);
        assert!(!g.persisted.operations["device:one"]
            .reason
            .contains("internal"));
        let mut req = request();
        req["session"] = json!(job.sid);
        assert_eq!(post(&mut g, "bad", req.clone()).0.state, "rejected");
        req.as_object_mut().unwrap().remove("allowed");
        let job = post(&mut g, "two", req).1.unwrap();
        let (p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        assert_eq!(p.task.steps[0].effective_effort.as_deref(), Some("high"));
        assert_eq!(g.persisted.sessions.len(), 1);
        assert!(p.task.reply_to.is_empty());
        finish_phone(&mut g.persisted.tasks[0], &p.task, true);
        assert_eq!(g.persisted.tasks[0].status, TaskStatus::Interrupted);
        assert!(g.persisted.tasks[0].pending_done.is_none());
    }
    #[test]
    fn mobile_pause_wins_on_quota_and_last_step_finishes() {
        let mut g = state();
        let job = post(&mut g, "one", request()).1.unwrap();
        let (mut p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        act(&mut g, "pause", "pause", "running");
        let r = &mut g.persisted.tasks[0];
        assert!(r.batches[0].control.pause);
        let mut last = r.clone();
        finish_phone(&mut last, &p.task, false);
        assert_eq!(last.status, TaskStatus::Completed);
        assert!(!last.batches[0].control.pause);
        p.quota_wait = Some(quota::QuotaWait::new(
            "sample".into(),
            None,
            100,
            Some(200),
            false,
            0,
        ));
        r.paused_state = Some(p);
        r.status = TaskStatus::Paused;
        assert!(hold_quota(r));
        assert!(quota::Check::begin(r, 230).is_none());
        assert!(matches!(
            r.paused_state.as_ref().unwrap().pause_reason,
            PauseReason::ManualStop
        ));
        let job = act(&mut g, "resume", "resume", "").1.unwrap();
        let (p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        assert_eq!(p.failed_step_pos, 0);
        assert!(p.quota_wait.is_none());
    }
    #[test]
    fn mobile_manual_intent_wins_against_check_and_restart() {
        for op in ["pause", "takeover", "cancel"] {
            let mut g = state();
            let job = post(&mut g, "one", request()).1.unwrap();
            let (mut p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
            p.quota_wait = Some(quota::QuotaWait::new(
                "sample".into(),
                None,
                100,
                Some(200),
                false,
                0,
            ));
            let r = &mut g.persisted.tasks[0];
            r.paused_state = Some(p);
            r.status = TaskStatus::Paused;
            let check = quota::Check::begin(r, 230).unwrap();
            if op == "cancel" {
                assert!(quota::stop(r, quota::Stop::Cancel));
            } else {
                assert_ne!(act(&mut g, "two", op, "quota").0.state, "rejected");
            }
            let r = &mut g.persisted.tasks[0];
            assert!(check.claim(r, &AgentKind::all()).is_none());
            quota::on_restart(r);
            assert_eq!(
                op == "pause",
                r.paused_state
                    .as_ref()
                    .is_some_and(|p| matches!(p.pause_reason, PauseReason::ManualStop))
            );
            assert_eq!(op == "cancel", r.paused_state.is_none());
        }
    }
}
