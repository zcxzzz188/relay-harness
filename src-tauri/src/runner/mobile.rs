//! Phone commands use the same TaskRecord, checkpoint and FIFO as desktop commands.
//! A receipt and its transition are persisted together before any executor is started.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Origin {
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
    pub(super) root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bound_project: Option<String>,
    pub(super) admission: Vec<AgentKind>,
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
    pub(super) fn mail(&self) -> bool {
        matches!(self.origin, Origin::MailDone) && self.pending_takeover.is_none()
    }
    pub fn phone(&self) -> bool {
        matches!(self.origin, Origin::PhoneOnly)
    }
}

// An old outbox entry can be retried without a dispatch ID. It is not
// evidence for creating another email from a paused task.
pub(super) fn origin(r: &TaskRecord, task: Option<&DispatchTask>) -> Origin {
    let pending = r.pending_done.as_ref().filter(|p| {
        p.session_id.as_ref().zip(r.session_id.as_ref()).is_none_or(|(a,b)| a == b)
            && task.is_none_or(|t| !t.email_id.trim().is_empty() && p.dispatch_email_id.as_ref() == Some(&t.email_id))
    });
    if task.is_none() && r.pending_done.is_some() && pending.is_none() {
        return Origin::LocalOnly;
    }
    let dispatch = task.map(|t| t.email_id.as_str())
        .or_else(|| pending.and_then(|p| p.dispatch_email_id.as_deref()));
    let batch = r.batches.iter().rev().find(|b| dispatch.is_none_or(|id| b.owns(r.session_id.as_deref(), id)));
    if let Some(b) = batch {
        if b.control.origin != Origin::Legacy {
            return b.control.origin;
        }
        if b.local {
            return if b.has_returns() && task.is_none_or(|t| t.reply_to.trim().is_empty())
                && pending.is_none_or(|p| p.reply_to.trim().is_empty())
            { Origin::PhoneOnly } else { Origin::LocalOnly };
        }
    }
    if pending.is_some_and(|p| !p.body.trim().is_empty())
        || task.is_some_and(|t| !t.email_id.trim().is_empty() && !t.email_id.starts_with("local:")
            && mail::parse_target_mailbox(&t.reply_to).is_some())
    {
        Origin::MailDone
    } else {
        Origin::LocalOnly
    }
}

pub(super) fn latch_paused_origin(r: &mut TaskRecord) {
    let Some(p) = &r.paused_state else { return };
    let origin = origin(r, Some(&p.task));
    if let Some(b) = r.batches.iter_mut().rev().find(|b| b.matches(&p.session_id, &p.task)) {
        b.control.origin = origin;
    } else {
        let mut b = Batch::new(&p.session_id, &p.muse_msg_id, &p.task.email_id, &p.task.steps, origin == Origin::LocalOnly);
        // Old pause cards already address this batch by the dispatch hash.
        if r.batches.is_empty() { b.id = hash(&p.task.email_id); }
        b.control.origin = origin;
        b.control.generation = r.legacy_generation.unwrap_or_default();
        r.batches.push(b);
    }
}

pub(super) fn recover_done(r: &TaskRecord) -> bool {
    r.pending_done.is_some() && origin(r, None) == Origin::MailDone
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) hash: String,
    pub(crate) id: String,
    task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session: Option<String>,
    pub(crate) state: String,
    reason: String,
    pub(crate) code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settings_at: Option<i64>,
    // A service epoch is process-local. Recovery never resumes accepted queries.
    #[serde(skip)]
    pub(crate) usage_epoch: Option<crate::mobile_access::ServiceEpoch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) order: Option<Vec<String>>,
}
impl Receipt {
    pub(super) fn turn(hash: String, id: String, session: String) -> Self {
        Self {
            hash, id, session: Some(session), task: String::new(), state: "done".into(),
            reason: "消息已保存".into(), code: 200, settings_at: None, usage_epoch: None, order: None,
        }
    }
    pub(crate) fn settings(hash: String, id: String, at: i64) -> Self {
        Self {
            hash,
            id,
            task: String::new(),
            session: None,
            state: "accepted".into(),
            reason: "已受理，正在处理".into(),
            code: 202,
            settings_at: Some(at),
            usage_epoch: None,
            order: None,
        }
    }
    pub fn response(&self, cfg: &AppConfig) -> (u16, Value) {
        let mut value = json!({"state":self.state,"id":self.id,"task":clean_mobile(cfg, &self.task),"reason":self.reason});
        if let Some(session) = &self.session {
            value["session"] = json!(session);
        }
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
/// Return whether startup needs to persist a recovery transition.
pub(crate) fn on_restart(db: &mut PersistedState) -> bool {
    let mut changed = false;
    for record in &mut db.tasks {
        // Resolve a pre-origin queue against its own checkpoint before deciding
        // whether it is a reserved email or a phone operation awaiting confirmation.
        if let (Some(b), Some(p)) = (record.batches.last(), record.paused_state.as_ref()) {
            if b.control.origin == Origin::Legacy && b.control.queued && b.matches(&p.session_id, &p.task) {
                latch_paused_origin(record);
                changed = true;
            }
        }
        // Classify once, before clearing the in-flight wait or changing the queue flags.
        changed |= record.status == TaskStatus::Running
            || quota::waiting(record).is_some_and(|wait| wait.checking);
        if record.status == TaskStatus::Running && record.pending_done.is_some() {
            record.status = TaskStatus::RetryingSend;
            record.current_step = "已结束执行，等待补发 DONE 邮件".into();
        }
        let running = record.status == TaskStatus::Running;
        let recover_mail = mail_recovery::pending(record).is_some();
        let suspended = record.status == TaskStatus::Pending && record.paused_state.as_ref()
            .is_some_and(|p| record.batches.last().is_some_and(|b| b.suspended(&p.session_id, &p.task)));
        if suspended {
            changed = true;
            record.status = TaskStatus::Running;
            record.batches.last_mut().unwrap().clear_suspension();
        }
        if running && record.loop_state.as_ref().is_some_and(|l| l.phase == loop_mode::LoopPhase::EvaluatingVerdict) {
            if let Some(s) = db.sessions.iter_mut().find(|s| Some(&s.id) == record.session_id.as_ref()) {
                loop_mode::evaluate(record, s, true);
                continue;
            }
        }
        quota::on_restart(record);
        if running && record.status == TaskStatus::Paused {
            loop_mode::paused(record, loop_mode::LoopPhase::PausedUser);
        }
        if running && record.paused_state.is_none() {
            if let Some(b) = record.batches.last_mut() {
                b.control.serial = false;
                b.control.queued = false;
                b.control.pause = false;
                b.control.generation += 1;
            } else {
                *record.legacy_generation.get_or_insert(0) += 1;
            }
            record.status = TaskStatus::Interrupted;
            Batch::finish(record, "interrupted");
            record.current_step = "执行期间进程退出，进度待核实，未自动重放。请核实已执行的操作后重新派发。".into();
            record.logs.push(format!("[{}] {}", now_str(), record.current_step));
            if let Some(s) = db.sessions.iter_mut().find(|s| Some(&s.id) == record.session_id.as_ref()) {
                s.messages.push(ChatMessage {
                    id: next_message_id(), sender: ChatSender::Muse,
                    content: record.current_step.clone(), timestamp: now_str(),
                    task_id: Some(record.task_id.clone()), attachments: vec![], is_status: true,
                    process_events: vec![], process_duration_secs: None, is_queued: false, turn_meta: None,
                });
            }
        }
        if let Some(b) = record.batches.last_mut() {
            if running {
                for receipt in db.operations.values_mut()
                    .filter(|v| v.id == b.id && matches!(v.state.as_str(), "accepted" | "done")) {
                    receipt.finish("uncertain", "执行中桌面重启，请核实实际进度后手动接手");
                }
            }
            if b.control.queued && record.status == TaskStatus::Pending && !recover_mail {
                changed = true;
                b.control.queued = false;
                b.control.generation += 1;
                record.status = TaskStatus::Paused;
                record.current_step = "重启前排队，尚未启动，请确认后继续".into();
                loop_mode::queue_paused(record.loop_state.as_mut());
                if let Some(p) = &mut record.paused_state {
                    if !matches!(p.pause_reason, PauseReason::StepFailed) {
                        p.failure_reason.clone_from(&record.current_step);
                    }
                }
                if b.control.pending_takeover.is_some() {
                    for receipt in db.operations.values_mut().filter(|v| v.id == b.id && v.state == "accepted") {
                        receipt.finish("paused", "接手待继续，重启前尚未启动");
                    }
                }
            }
            // A paused dispatch may not have entered the session yet. A chat goal is
            // already visible and is also the common anchor of all parallel members.
            if let Some(p) = record.paused_state.as_ref().filter(|p| {
                recover_mail || !p.task.email_id.starts_with("local:")
                    && p.failed_step_pos == 0 && matches!(p.pause_reason, PauseReason::StepBoundary)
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
            changed = true;
            r.finish("uncertain", "桌面已重启，请核对进度，未自动重发");
        }
    }
    changed
}

pub(super) fn hash(value: impl AsRef<[u8]>) -> String {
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
    if r.session_id.as_ref() != Some(&s.id) || r.pending_done.is_some() {
        return vec![];
    }
    match r.status {
        TaskStatus::Pending if b.control.queued => vec!["pause"],
        TaskStatus::Running if (b.control.serial || b.control.phone()) && !b.control.pause && b.control.step > 0 => {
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
            } else if p.task.mode != ExecutionMode::Parallel || b.control.phone() || b.control.pending_takeover.is_some() {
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
    let allowed = session_participants(s);
    data["allowed"] = json!(allowed);
    if data["status"] != "unknown" && data["status"] != "completed" {
        // Pending configurations need both verbs so an invalid saved model can
        // be replaced. Phones group them under the same serial checkpoint.
        let mut visible = actions(r,s);
        if r.paused_state.as_ref().is_some_and(|p| p.task.mode != ExecutionMode::Parallel)
            && visible.contains(&"resume") && visible.contains(&"takeover") {
            let pending=r.batches.last().is_some_and(|b| b.control.pending_takeover.is_some());
            if !pending { visible.retain(|v| *v != "resume"); }
        }
        if allowed.is_empty() { visible.retain(|v| !matches!(*v,"takeover"|"resume")); }
        data["actions"] = json!(visible);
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

pub(crate) fn project_root(p: &Project) -> Option<PathBuf> {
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
        || root.ancestors().any(is_harness_root)
    {
        return None;
    }
    Some(root)
}
pub(crate) fn is_harness_root(path: &Path) -> bool {
    path.join("AGENTS.md").is_file() && path.join("src-tauri/src/runner.rs").is_file()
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
pub(crate) fn model_allowed(m: &str) -> bool {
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
    let sessions:Vec<_>=g.persisted.sessions.iter().filter(|s| session_root(&g.persisted, s).is_ok())
        .filter_map(|s|{
            let allowed = session_participants(s);
            (!allowed.is_empty()).then(||json!({"id":s.id,"project":s.project_id.as_deref().unwrap_or_default(),
                "name":super::mobile_conversation_title(&g.config, s, g.persisted.tasks.iter().find(|r| r.session_id.as_ref()==Some(&s.id))),"allowed":allowed}))
        }).collect();
    let mut models = vec![];
    let mut live = HashMap::new();
    let mut notes = HashMap::new();
    for cap in &g.capabilities {
        if cap.agent == AgentKind::DeepSeek { continue; }
        live.insert(cap.agent.key_name(), cap.queried_live);
        if !cap.queried_live {
            if let Some(note) = cap.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let cleaned = clean_mobile(&g.config, note);
                if !cleaned.is_empty() {
                    notes.insert(cap.agent.key_name(), cleaned);
                }
            }
        }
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
    json!({"projects":projects,"sessions":sessions,"models":models,"live":live,"notes":notes})
}
fn mapped(cap: &AgentCapability, m: &str, e: &str) -> Option<String> {
    if !crate::models::PROTOCOL_EFFORTS.contains(&e)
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

// Per-message overrides travel with the local run, never through shared model settings.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatOptions {
    #[serde(default)]
    reverse: bool,
    mode: Option<ExecutionMode>,
    #[serde(default)]
    selections: HashMap<AgentKind, ChatSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) roles: Option<CollabRoles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) custom_steps: Option<Vec<RoleChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_rounds: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) loop_action: Option<loop_mode::Action>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChatSelection {
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct RoleChoice {
    pub(super) agent: AgentKind,
    #[serde(flatten)]
    pub(super) selection: ChatSelection,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CollabRoles {
    pub(super) execute: RoleChoice,
    pub(super) review: RoleChoice,
}

pub(super) fn chat_roster(input: Option<Vec<AgentKind>>) -> Result<Vec<AgentKind>, String> {
    match input {
        None => Ok(vec![AgentKind::Gpt, AgentKind::Gemini]),
        Some(list) if list.is_empty() => Err("至少选择一个准入成员".into()),
        Some(list) if list.contains(&AgentKind::DeepSeek) => Err("DeepSeek 在线调用已停用".into()),
        Some(list) => Ok(normalize_allowed_agents(Some(list))),
    }
}

pub(super) fn chat_participants(allowed: &[AgentKind]) -> Vec<AgentKind> {
    [AgentKind::Gpt, AgentKind::Gemini].into_iter()
        .filter(|a| allowed.contains(a)).collect()
}

pub(super) fn session_participants(session: &Session) -> Vec<AgentKind> {
    // Only an originally empty legacy roster has implicit admission. Filtering
    // a disabled-only roster must never grant another member access.
    chat_participants(&normalize_allowed_agents(Some(session.allowed_agents.clone())))
}

impl ChatOptions {
    pub(super) fn custom(&self) -> bool {
        self.mode == Some(ExecutionMode::Custom) || self.custom_steps.is_some()
    }

    pub(super) fn validate(&mut self, g: &SharedInner, allowed: &[AgentKind], target: &str) -> Result<(), String> {
        if self.custom() && (self.mode != Some(ExecutionMode::Custom) || target != "All"
            || self.custom_steps.as_ref().is_none_or(Vec::is_empty)
            || self.roles.is_some() || self.reverse || self.loop_action.is_some() || self.max_rounds.is_some()) {
            return Err("自定义需要按顺序选择至少一个步骤".into());
        }
        if self.reverse && (target != "All" || self.mode != Some(ExecutionMode::Serial) || chat_participants(allowed).len() != 2) {
            return Err("反向串行需要同时准入 GPT 和 Gemini".into());
        }
        if self.selections.contains_key(&AgentKind::DeepSeek) || parse_mode_agent(target) == Some(AgentKind::DeepSeek) {
            return Err("DeepSeek 在线调用已停用".into());
        }
        if target == "All" && chat_participants(allowed).is_empty()
            || parse_mode_agent(target).is_some_and(|a| !allowed.contains(&a))
        {
            return Err("所选成员未准入当前会话".into());
        }
        self.selections.retain(|a, _| allowed.contains(a));
        let slots = self.roles.as_ref().into_iter().flat_map(|r| [&r.execute, &r.review])
            .chain(self.custom_steps.iter().flatten());
        if self.mode == Some(ExecutionMode::Loop) && !matches!(self.max_rounds, Some(3..=5)) {
            return Err("循环上限请选择 3、4 或 5 轮".into());
        }
        if self.mode.is_some_and(ExecutionMode::paired) != self.roles.is_some()
            || self.roles.is_some() && target != "All"
        {
            return Err("协作需要选择执行和审查模型".into());
        }
        for (agent, item) in self.selections.iter().map(|(&a, v)| (a, v))
            .chain(slots.map(|v| (v.agent, &v.selection))) {
            if !allowed.contains(&agent) || !agent.executable() {
                return Err("所选成员未准入当前会话".into());
            }
            let invalid = || format!("{} 模型或推理强度不可用", agent.display_name());
            if let Some(model) = &item.model {
                if !model_allowed(model) || clean_mobile(&g.config, model) != *model
                    || agent == AgentKind::Gemini && !capabilities::safe_agy_option(&g.config, model)
                {
                    return Err(invalid());
                }
            }
            if !g.capabilities.iter().any(|c| c.agent == agent)
                || item.effort.as_ref().is_some_and(|e| !crate::models::PROTOCOL_EFFORTS.contains(&e.as_str()))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub(super) fn order<T>(&self, targets: &mut [T]) {
        if self.reverse && self.mode == Some(ExecutionMode::Serial) && targets.len() == 2 {
            targets.reverse();
        }
    }

    pub(super) fn mode(&self, count: usize) -> ExecutionMode {
        if self.mode == Some(ExecutionMode::Custom) && self.custom_steps.is_some() { ExecutionMode::Custom }
        else if self.roles.is_some() { self.mode.unwrap_or(ExecutionMode::Collab) }
        else if count > 1 { self.mode.unwrap_or(ExecutionMode::Parallel) } else { ExecutionMode::Serial }
    }

    pub(super) fn separate_branches(&self) -> bool {
        self.mode == Some(ExecutionMode::Parallel)
    }

    pub(super) fn selection(&self, agent: AgentKind) -> (Option<String>, Option<String>) {
        self.selections.get(&agent).map(|s| (s.model.clone(), s.effort.clone())).unwrap_or_default()
    }

    pub(super) fn takeover(&self, intent: &mut TakeoverIntent) {
        if let Some(selection) = self.selections.get(&intent.agent) {
            if selection.model.is_some() { intent.model_override = selection.model.clone(); }
            if selection.effort.is_some() { intent.effort_override = selection.effort.clone(); }
        }
    }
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
    task_id: Option<String>,
    session_name: Option<String>,
    checkpoints: Option<String>,
    expected_return: Option<String>,
    mode: Option<ExecutionMode>,
    #[serde(default)]
    attachments: Vec<AttachmentUpload>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_key: Option<String>,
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
    immediate: bool,
    sid: String,
    tid: String,
    id: String,
    receipt: String,
    revision: String,
}
pub(super) fn queue_loop(r: &mut TaskRecord, s: &Session, receipt: String) -> Job {
    let b = r.batches.last_mut().unwrap();
    b.control.generation += 1;
    b.control.queued = true;
    b.control.pause = false;
    // A takeover queued before a restart still owns its replacement model.
    b.control.admission = session_participants(s);
    r.status = TaskStatus::Pending;
    r.current_step = "等待继续循环".into();
    let id = b.id.clone();
    Job {
        immediate: true, sid: s.id.clone(), tid: r.task_id.clone(),
        id, receipt, revision: revision(r, s),
    }
}

pub(super) fn save_loop_receipt(db: &mut PersistedState, job: &Job, fingerprint: String) {
    let mut receipt = Receipt::turn(fingerprint, job.id.clone(), job.sid.clone());
    receipt.state = "accepted".into();
    db.operations.insert(job.receipt.clone(), receipt);
}
fn prepare_dispatch(
    db: &mut PersistedState,
    cfg: &AppConfig,
    caps: &[AgentCapability],
    req: Dispatch,
) -> Result<(String, String), String> {
    let mode = req.mode.unwrap_or(ExecutionMode::Serial);
    if mode == ExecutionMode::Custom { return Err("请在对话里安排自定义步骤".into()); }
    if mode.paired() { return Err("请在对话里选择执行和审查模型".into()); }
    let session = match &req.session {
        Some(id) => Some(
            db.sessions
                .iter()
                .find(|s| s.id == *id)
                .ok_or("会话或项目已变化")?,
        ),
        None => None,
    };
    let project_id = match session {
        Some(s) => s.project_id.clone(),
        None => (!req.project.is_empty()).then_some(req.project),
    };
    let (root, bound_project) = match session {
        Some(s) => (session_root(db, s)?, s.project_id.clone()),
        None => (dispatch_root(db, project_id.as_deref())?, None),
    };
    let allowed = match (session, req.allowed) {
        (Some(s), None) => normalize_allowed_agents(Some(s.allowed_agents.clone())),
        (None, Some(list)) if !list.is_empty() => chat_roster(Some(list))?,
        _ => return Err("新会话必须指定准入，已有会话不可修改准入".into()),
    };
    if req.title.trim().is_empty()
        || req.title.chars().count() > 120
        || req.title.contains(['\r', '\n'])
        || req.requirements.trim().is_empty()
        || req.steps.is_empty()
    {
        return Err("请填写单行标题、要求和步骤".into());
    }
    let mut steps = vec![];
    for (i, line) in req.steps.into_iter().enumerate() {
        let index = i + 1;
        if line.agent == AgentKind::DeepSeek { return Err("DeepSeek 在线调用已停用".into()); }
        if !allowed.contains(&line.agent) || line.instruction.trim().is_empty() {
            return Err(format!("第 {index} 步未准入或缺少指令"));
        }
        if clean_mobile(cfg, &line.model) != line.model ||
            (line.agent == AgentKind::Gemini && !capabilities::safe_agy_option(cfg, &line.model)) {
            return Err(format!("第 {index} 步模型不可用"));
        }
        if !caps.iter().any(|c| c.agent == line.agent) || !model_allowed(&line.model)
            || !crate::models::PROTOCOL_EFFORTS.contains(&line.effort.as_str())
        {
            return Err(format!("第 {index} 步模型或档位不可用"));
        }
        let step = turn::FieldDefaultsResolver(caps).step(
            index, line.agent, line.instruction, false, Some(line.model), Some(line.effort),
        );
        crate::parser::validate_ultra_step_subagent_policy(
            step.index,
            step.effective_effort.as_deref(),
            step.effort,
            &[&step.instruction, &req.requirements],
        )?;
        steps.push(step);
    }
    let review_files=req.files==["审查所需"];
    for (i, file) in req.files.iter().enumerate() {
        if !review_files && !valid_file(&root, file) {
            return Err(format!(
                "返回文件第 {} 行须为项目内绝对文件路径，不含通配符",
                i + 1
            ));
        }
    }
    let tid = if let Some(id) = req.task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if db.tasks.iter().any(|r| r.task_id.eq_ignore_ascii_case(id)) {
            return Err("任务编号已存在，请使用新编号".into());
        }
        id.to_string()
    } else { format!(
        "M{:03}",
        db.tasks
            .iter()
            .filter_map(|r| r.task_id.strip_prefix('M')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("无法分配任务号")?
    ) };
    let title = req.session_name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| req.title.clone());
    let sid = session
        .map(|s| s.id.clone())
        .unwrap_or_else(next_session_id);
    let trigger = next_message_id();
    use base64::Engine;
    let raw = req.attachments.into_iter().enumerate().map(|(part_index, a)| {
        let data = base64::engine::general_purpose::STANDARD.decode(a.data_base64)
            .map_err(|_| "附件编码错误")?;
        Ok::<_, String>(IncomingEmailAttachment { source_email_id: trigger.clone(), part_index,
            file_name: a.file_name, mime_type: a.mime_type, data })
    }).collect::<Result<Vec<_>, _>>()?;
    let mut task = DispatchTask {
        task_id: tid.clone(),
        description: req.title.clone(),
        mode,
        steps,
        requirements: req.requirements,
        expected_return: req.expected_return.filter(|s| !s.trim().is_empty()).unwrap_or_else(||req.files.join("\n")),
        checkpoints: req.checkpoints.unwrap_or_default(),
        reply_to: String::new(),
        email_id: trigger.clone(),
        session_name: Some(session.map(|s| s.title.clone()).unwrap_or_else(|| title.clone())),
        project_name: None,
        allowed_agents: Some(allowed.clone()),
        return_files: if review_files {Some(ReturnFilesSpec::ReviewNeeded)} else {(!req.files.is_empty()).then_some(ReturnFilesSpec::Explicit(req.files))},
        clear_return_files: false,
        raw_attachments: raw,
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
                title: title.clone(),
                mobile_title: Some(clean_mobile(cfg, &title)),
                allowed_agents: allowed.clone(),
                project_id,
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
    apply_dispatch_attachments_in_state(db, &sid, &mut task);
    if task.dispatch_attachment_total_count != task.dispatch_attachments.len() {
        return Err(task.dispatch_attachment_notes.join("，"));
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
        turn_meta: None,
    });
    s.updated_at = now.clone();
    let mut batch = Batch::new(&sid, &trigger, &task.email_id, &task.steps, false);
    batch.phone_title = Some(clean_mobile(cfg, &req.title));
    batch.control = Control {
        origin: Origin::PhoneOnly,
        root: Some(root),
        bound_project,
        admission: allowed,
        queued: true,
        serial: mode == ExecutionMode::Serial,
        step: 1,
        ..Default::default()
    };
    let paused = checkpoint(task, s, &trigger, None);
    db.tasks.insert(
        0,
        TaskRecord {
            loop_state: None,
            delivered_attachments: vec![],
            task_id: tid.clone(),
            description: req.title,
            mode,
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

pub(super) fn checkpoint(
    task: DispatchTask,
    s: &Session,
    trigger: &str,
    project_note: Option<String>,
) -> PausedTaskState {
    PausedTaskState {
        loop_attempt: None,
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
fn dispatch_root(db: &PersistedState, id: Option<&str>) -> Result<PathBuf, String> {
    project_workdir(db, id)?;
    match id {
        None => default_workdir().canonicalize().map_err(|_| "默认工作目录不可用".into()),
        Some(id) => db.projects.iter().find(|p| p.id == id).and_then(project_root)
            .ok_or_else(|| "项目无效或不允许远程操作".into()),
    }
}

// Only a session already bound on the desktop can address the source root.
fn session_root(db: &PersistedState, s: &Session) -> Result<PathBuf, String> {
    let path = project_workdir(db, s.project_id.as_deref())?;
    if s.project_id.is_some() && path.is_absolute() && is_harness_root(&path) {
        return path.canonicalize().map_err(|_| format!("项目目录不可用（{}），请恢复目录后再试。", path.display()));
    }
    dispatch_root(db, s.project_id.as_deref())
}

pub(crate) fn validate_target(db: &PersistedState, s: &Session, r: &TaskRecord) -> Result<PathBuf, String> {
    let b = r.batches.last().ok_or(STALE)?;
    let root = if b.control.phone() && b.control.bound_project.is_none() {
        dispatch_root(db, s.project_id.as_deref())?
    } else {
        session_root(db, s)?
    };
    // Mail checkpoints may have the original drive path while phones store
    // a Windows canonical path (including its extended-length prefix).
    if b.control.root.as_ref().is_some_and(|path| path != &root && path.canonicalize().ok().as_ref()!=Some(&root)) {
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
    if agent == AgentKind::DeepSeek { return Err("DeepSeek 在线调用已停用".into()); }
    resolve_takeover_configuration(original, agent, a.model.clone(), a.effort.clone(), caps)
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
        let unchanged = agent == original.agent && a.model.as_ref().is_none_or(|m| Some(m) == original.model.as_ref());
        if !unchanged && a.model.as_ref().is_some_and(|m| {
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
        if !unchanged && !caps
            .iter()
            .any(|c| c.agent == agent && model.as_ref().is_some_and(|m| c.models.contains(m)))
            || replacement.is_none()
                && saved.is_some_and(|t| t.model != model || t.mapped != mapped)
        {
            return Err("接手配置已变化，请重新选择接手配置并确认".into());
        }
        crate::parser::validate_ultra_step_subagent_policy(
            original.index,
            mapped.as_deref(),
            original.effort,
            &[
                &original.instruction,
                &p.task.requirements,
                a.extra.as_deref().unwrap_or(""),
            ],
        )?;
        Some(PendingTakeover {
            request: a.clone(),
            model,
            mapped,
        })
    } else {
        None
    };
    for (i, step) in p.task.steps.iter().enumerate().skip(p.failed_step_pos) {
        if i == p.failed_step_pos && takeover.is_some() || p.completed_outputs.iter().any(|o| o.step_index == step.index) {
            continue;
        }
        if step.agent == AgentKind::DeepSeek || !allowed.contains(&step.agent) {
            return Err(format!("第 {} 步未准入", step.index));
        }
    }
    Ok((allowed, takeover))
}

pub(super) fn live_snapshot(g: &SharedInner) -> Vec<LiveStepRun> {
    let mut runs = g.live_runs.clone();
    for run in &mut runs {
        let Some(r) = g.persisted.tasks.iter().find(|r| r.task_id == run.task_id
            && r.status == TaskStatus::Running && r.session_id.as_ref() == Some(&run.session_id)) else { continue };
        let Some(b) = r.batches.last() else { continue };
        let Some(s) = g.persisted.sessions.iter().find(|s| s.id == run.session_id) else { continue };
        if let Some(p) = r.paused_state.as_ref().filter(|p| p.task.mode != ExecutionMode::Serial) {
            if let Some(step) = p.task.steps.iter().find(|step| step.index == run.step_index) {
                run.turn_meta = Some(collaboration::metadata(p, step, "running"));
            }
        }
        let active = g.live_runs.iter().filter(|a| a.session_id == s.id && a.task_id == r.task_id);
        run.target = Some(crate::models::LiveBatchTarget {
            id: b.id.clone(), revision: revision(r, s), expected: expected(r), live_key: live_key(active),
        });
    }
    runs
}

pub(crate) fn live_key<'a>(runs: impl Iterator<Item=&'a LiveStepRun>) -> String {
    hash(json!(runs.map(|r|(&r.run_id,r.step_index)).collect::<Vec<_>>()).to_string())
}

fn approvals<'a>(g:&'a SharedInner,id:&str)->Vec<(&'a LiveStepRun,&'a PendingApproval,String)>{
    let Some(record)=g.persisted.tasks.iter().find(|r|r.batches.last().is_some_and(|b|b.id==id)) else {return vec![]};
    g.live_runs.iter().filter(|r|Some(&r.session_id)==record.session_id.as_ref() && r.task_id==record.task_id)
        .filter_map(|r| {
            let p=r.pending_approval.as_ref()?;
            let tx=g.pending_approvals.get(&p.request_id)?;
            if tx.is_closed() || p.run_id!=r.run_id || p.session_id!=r.session_id {return None}
            Some((r,p,hash(json!([id,r.run_id,p.request_id]).to_string())))
        }).collect()
}
pub(crate) fn show_approvals(g:&SharedInner,id:&str,data:&mut Value){
    let mut budget=32768;
    let pending:Vec<_>=approvals(g,id).into_iter().filter_map(|(r,p,key)|{
        let item=json!({"key":key,"step":r.step_index,"agent":r.agent.display_name(),
            "tool":clean_mobile(&g.config,&p.tool_name),"summary":clean_mobile(&g.config,&p.summary),
            "detail":clean_mobile(&g.config,&p.detail)});
        // Never ask a user to approve a truncated command.
        let size=item.to_string().len();
        if size>budget {return None}
        budget-=size;
        Some(item)
    }).collect();
    if !pending.is_empty() {
        data["approvals"]=json!(pending);
        if let Some(actions)=data["actions"].as_array_mut(){actions.insert(0,json!("approval"))}
    }
}
fn decision(g:&SharedInner,id:&str,body:&[u8])->Result<(String,bool),String>{
    let a:Action=serde_json::from_slice(body).map_err(|_|"审批参数无效")?;
    let allow=match a.kind.as_deref(){Some("allow")=>true,Some("deny")=>false,_=>return Err("请选择批准或拒绝".into())};
    let (_,p,_)=approvals(g,id).into_iter().find(|(_,_,k)|Some(k)==a.extra.as_ref()).ok_or("该审批已失效或已处理")?;
    Ok((p.request_id.clone(),allow))
}

// Resolve the exact runs before saving, signal them only after a successful save.
fn active_tokens(g:&SharedInner,id:&str,body:&[u8],parallel_pause:bool)->Result<Vec<StepCancelToken>,String>{
    let a:Action=serde_json::from_slice(body).map_err(|_|"操作参数无效")?;
    let r=g.persisted.tasks.iter().find(|r|r.batches.last().is_some_and(|b|b.id==id)).ok_or(STALE)?;
    let sid=r.session_id.as_ref().ok_or(STALE)?;
    let runs:Vec<_>=g.live_runs.iter().filter(|run|run.session_id==*sid && run.task_id==r.task_id).collect();
    let key = if a.kind.as_deref() == Some("running") { a.live_key } else { a.kind };
    if !parallel_pause && key.as_deref().is_none_or(str::is_empty) {
        return Err("缺少运行步骤信息，请刷新对话后再试。".into());
    }
    if r.status!=TaskStatus::Running || runs.is_empty() || !parallel_pause && key!=Some(live_key(runs.iter().copied())){
        return Err(STALE.into());
    }
    let entries=g.active_cancels.get(sid).ok_or(STALE)?;
    runs.into_iter().map(|run|entries.iter().find(|e|e.task_id==r.task_id && e.run_key==run.run_id &&
        e.step_index==run.step_index && !e.token.is_cancelled()).map(|e|e.token.clone()).ok_or_else(||STALE.to_owned())).collect()
}

fn action_target<'a>(
    db: &'a PersistedState, id: &str, rev: &str, step: usize,
) -> Result<(usize, &'a Session), String> {
    let pos = db.tasks.iter()
        .position(|r| r.batches.last().is_some_and(|b| b.id == id))
        .ok_or(STALE)?;
    let r = &db.tasks[pos];
    let s = db.sessions.iter().find(|s| Some(&s.id) == r.session_id.as_ref()).ok_or(STALE)?;
    if rev != revision(r, s) || expected(r) != step {
        return Err(STALE.into());
    }
    Ok((pos, s))
}

fn pause_batch(db: &mut PersistedState, pos: usize, kind: Option<&str>) -> Result<(), String> {
    let r = &mut db.tasks[pos];
    match (r.status, kind) {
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
            loop_mode::queue_paused(r.loop_state.as_mut());
            if let Some(p) = r.paused_state.as_mut().filter(|_| r.loop_state.is_some()) {
                p.failure_reason.clone_from(&r.current_step);
            }
            for receipt in db.operations.values_mut().filter(|x| x.id == b.id && x.state == "accepted") {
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
    Ok(())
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
        // A pre-batch pause is addressed by its existing card hash. Materialize its
        // original delivery only on this candidate, after matching the old revision.
        let migrated;
        let rev = if verb == "takeover" && !db.tasks.iter().any(|r| r.batches.last().is_some_and(|b| b.id == id)) {
            let r = db.tasks.iter_mut().find(|r| r.batches.is_empty() && r.status == TaskStatus::Paused
                && r.paused_state.as_ref().is_some_and(|p| hash(&p.task.email_id) == id)
                && db.sessions.iter().any(|s| Some(&s.id) == r.session_id.as_ref() && revision(r,s) == rev))
                .ok_or(STALE)?;
            let s = db.sessions.iter().find(|s| Some(&s.id) == r.session_id.as_ref()).ok_or(STALE)?;
            latch_paused_origin(r);
            *r.legacy_generation.get_or_insert(0) += 1;
            migrated = revision(r,s);
            migrated.as_str()
        } else { rev };
        let (pos, s) = action_target(db, id, rev, a.expected)?;
        let r = &db.tasks[pos];
        if a.batch != id {
            return Err(STALE.into());
        }
        if verb == "approval" {
            return Ok((id.into(),r.task_id.clone(),None))
        }
        if verb == "interrupt" {
            if a.agent.is_some() || a.model.is_some() || a.extra.is_some() || a.effort.is_some() {
                return Err("打断不能修改配置".into());
            }
            return Ok((id.into(),r.task_id.clone(),None))
        }
        if matches!(verb,"message"|"correct") {
            validate_target(db,s,r)?;
            let instruction=a.extra.filter(|v|!v.trim().is_empty()).ok_or("请输入消息")?;
            let line=Line{agent:a.agent.ok_or("请选择 Agent")?,model:a.model.ok_or("请选择模型")?,
                effort:a.effort.ok_or("请选择档位")?,instruction};
            let title=format!("{} · {}",if verb=="correct"{"更正指令"}else{"会话消息"},r.task_id);
            let req=Dispatch{task_id:None,session_name:None,checkpoints:None,expected_return:None,attachments:vec![],project:s.project_id.clone().unwrap_or_default(),session:Some(s.id.clone()),allowed:None,
                mode:None,requirements:format!("在本会话中回应对任务 {} 的{}。",r.task_id,if verb=="correct"{"最新更正，以本次指令为准"}else{"后续消息"}),
                title,steps:vec![line],files:vec![]};
            prepare_dispatch(db,cfg,caps,req)?
        } else {
        let live_pause = verb == "pause" && a.kind.as_deref() == Some("running") && a.live_key.is_some()
            && r.status == TaskStatus::Running;
        if !live_pause && !actions(r, s).contains(&verb) {
            return Err("当前状态不支持此操作".into());
        }
        if verb != "takeover"
            && (a.agent.is_some() || a.model.is_some() || a.effort.is_some() || a.extra.is_some())
        {
            return Err("此操作不允许修改步骤".into());
        }
        if verb == "pause" {
            // Unbound legacy phone dispatches still use the remote project catalog.
            if r.batches.last().is_some_and(|b| b.control.phone() && b.control.bound_project.is_none()) {
                validate_target(db, s, r).map_err(|_| "项目无效或不允许远程操作")?;
            }
            pause_batch(db, pos, a.kind.as_deref())?;
            if live_pause { db.tasks[pos].current_step = "正在暂停当前步骤".into(); }
            return Ok((id.into(), db.tasks[pos].task_id.clone(), None));
        }
        let root = validate_target(db, s, r)?;
        let (allowed, takeover) = validate_claim(r, s, caps, (verb == "takeover").then_some(&a))?;
        let sid = s.id.clone();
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
        (sid, r.task_id.clone())
        }
    };
    let r = db.tasks.iter().find(|r| r.task_id == tid).ok_or(STALE)?;
    let s = db.sessions.iter().find(|s| s.id == sid).ok_or(STALE)?;
    let id = r.batches.last().unwrap().id.clone();
    let job = Job {
        immediate: verb == "correct",
        revision: revision(r, s),
        sid,
        tid: tid.clone(),
        id: id.clone(),
        receipt: key.into(),
    };
    Ok((id, tid, Some(job)))
}

pub(crate) fn pause_queued_batch(g: &mut SharedInner, id: &str, rev: &str, expected: usize,
    save: impl FnOnce(&PersistedState) -> Result<(), String>) -> Result<(), String> {
    let (pos, s) = action_target(&g.persisted, id, rev, expected)?;
    if !actions(&g.persisted.tasks[pos], s).contains(&"pause") {
        return Err("当前状态不支持此操作".into());
    }
    let mut next = g.persisted.clone();
    pause_batch(&mut next, pos, Some("queued"))?;
    save(&next)?;
    g.persisted = next;
    Ok(())
}

pub(crate) fn desktop_live_action(g: &mut SharedInner, sid: &str, target: crate::models::LiveBatchTarget,
    pause: bool) -> Result<(), String> {
    let (pos,s) = action_target(&g.persisted, &target.id, &target.revision, target.expected)?;
    if s.id != sid { return Err(STALE.into()); }
    let body = json!({"batch":target.id,"expected":target.expected,"kind":target.live_key});
    let tokens = active_tokens(g, &target.id, body.to_string().as_bytes(), false)?;
    if pause {
        let mut db = g.persisted.clone();
        pause_batch(&mut db, pos, Some("running"))?;
        db.tasks[pos].current_step = "正在暂停当前步骤".into();
        config::save_state(&db)?;
        g.persisted = db;
    }
    for token in tokens { if pause { token.preempt() } else { token.cancel() } }
    Ok(())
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
        usage_epoch: None,
        order: None,
        hash: fingerprint,
        id: id.into(),
        task: String::new(),
        session: None,
        state: "accepted".into(),
        reason: "已受理，等待会话空闲".into(),
        code: 202,
    };
    next.operations.insert(key.clone(), receipt.clone());
    let mut tokens = vec![];
    let live_pause = verb == "pause" && serde_json::from_slice::<Action>(body)
        .is_ok_and(|a| a.kind.as_deref() == Some("running") && a.live_key.is_some());
    let parallel_pause=!live_pause && verb=="pause" && g.persisted.tasks.iter().any(|r|r.status==TaskStatus::Running &&
        r.mode==ExecutionMode::Parallel && r.batches.last().is_some_and(|b|b.id==id && b.control.phone()));
    let mut approval=None;
    let target = if verb=="approval" {
        decision(g,id,body).map(|p|approval=Some(p))
    } else if matches!(verb, "interrupt" | "correct") || parallel_pause || live_pause {
        active_tokens(g,id,body,parallel_pause).map(|active|tokens=active)
    } else { Ok(()) };
    let job = match target.and_then(|_| apply(
        &mut next,
        &g.config,
        &g.capabilities,
        verb,
        id,
        rev,
        body,
        &key,
    )) {
        Ok((id, tid, job)) => {
            receipt.id = id.clone();
            receipt.task = clean_mobile(&g.config, &tid);
            receipt.session = job.as_ref().map(|j| j.sid.clone()).or_else(|| {
                next.tasks
                    .iter()
                    .find(|r| r.batches.last().is_some_and(|b| b.id == id))
                    .and_then(|r| r.session_id.clone())
            });
            if job.is_none() {
                receipt.finish("done", if verb=="approval" {"已提交审批决定"} else if verb=="interrupt" {"已向当前运行步骤发出打断信号"} else {"已执行暂停请求，请查看任务当前状态"});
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
    if receipt.state != "rejected" {
        if let Some((request,allow))=approval {
            if let Some(tx)=g.pending_approvals.remove(&request){
                let _=tx.send(allow);
            }
        }
        for token in tokens { if parallel_pause || live_pause {token.preempt()} else {token.cancel()} }
    }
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
    latch_paused_origin(r);
    let mut paused = r.paused_state.take().unwrap();
    let local = origin(r, Some(&paused.task)) == Origin::LocalOnly;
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
        let (notice, task) = prepare_takeover(&mut paused, agent, t.model, t.mapped,
            (a.model, a.effort), a.extra.as_deref(), None, local);
        let s = db.sessions.iter_mut().find(|s| s.id == job.sid).unwrap();
        execution::reset_changed_model(s, &paused, &task);
        execution::notice(s, &r.task_id, notice);
        paused.task = task;
    }
    if r.loop_state.is_some() {
        let session = db.sessions.iter_mut().find(|s| s.id == job.sid).unwrap();
        loop_mode::resume(r, &mut paused);
        loop_mode::mark_old(r, session);
    }
    execution::start(r, &paused);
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

pub(super) fn claim_saved(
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
    let result = match claim(&mut next, &g.capabilities, job, authorized) {
        Ok(data) => Some(data),
        Err(reason) => {
            next.operations.get_mut(&job.receipt).unwrap().finish("rejected", &reason);
            if let Some(r) = next.tasks.iter_mut().find(|r| r.task_id == job.tid && r.status == TaskStatus::Pending
                && r.batches.last().is_some_and(|b| b.id == job.id && b.control.queued)) {
                let c = &mut r.batches.last_mut().unwrap().control;
                c.queued = false;
                c.generation += 1;
                r.status = TaskStatus::Paused;
                loop_mode::queue_paused(r.loop_state.as_mut());
                if let Some(p) = &mut r.paused_state { p.failure_reason.clone_from(&reason); }
                r.current_step = reason;
            }
            None
        }
    };
    if save(&next).is_err() {
        g.execution_notice(&job.sid, &job.tid, SAVE.into());
        return None;
    }
    g.persisted = next;
    if let Some(r) = g.persisted.tasks.iter().find(|r| r.task_id == job.tid && result.is_some()) {
        loop_mode::sync_verdict(r);
    }
    g.execution_notices.remove(&job.tid);
    result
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
        claim_saved(&mut g, job, authorized, save)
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
        self.queue_saved(job, Some((service, epoch, device)));
    }

    pub(super) fn queue_saved(&self, job: Job,
        phone: Option<(crate::mobile_access::MobileAccess, crate::mobile_access::ServiceEpoch, String)>) {
        let slot = self.reserve_retry_slot(&job.sid, &job.tid, job.immediate);
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            let (controller, job) = (&controller, &job);
            let result = controller.run_in_retry_slot(&job.sid, slot, |generation| async move {
                let claim = match phone {
                    Some((service, epoch, device)) => claim_queued(&service, epoch, &device,
                        &controller.inner, job, config::save_state),
                    None => claim_saved(&mut controller.inner.lock().unwrap(), job, true, config::save_state),
                };
                controller.emit_snapshot();
                if let Some((p, allowed)) = claim {
                    let _running = SessionRunningGuard::acquire(controller.clone(), job.sid.clone());
                    controller.execute_unified_job(p, allowed, None, false, generation).await;
                }
                Ok(())
            }).await;
            if let Err(reason) = result {
                controller.execution_error(&job.sid, &job.tid, reason);
            }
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
    batch.control.serial = task.mode != ExecutionMode::Parallel;
    true
}
pub(super) fn boundary(record: &mut TaskRecord, p: PausedTaskState) {
    match p.pause_reason {
        PauseReason::PendingNextRound | PauseReason::UnclearVerdict => {}
        PauseReason::StepFailed => loop_mode::paused(record, loop_mode::LoopPhase::PausedError),
        _ => loop_mode::paused(record, loop_mode::LoopPhase::PausedUser),
    }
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
            let (paths,entries):(Vec<_>,Vec<_>) = files.iter()
                .filter(|p| valid_file(root, p))
                .filter_map(|p| {
                    let path = Path::new(p);
                    let m = path.metadata().ok()?;
                    Some((p.clone(),(path.file_name()?.to_string_lossy().to_string(), m.len())))
                }).unzip();
            b.set_files(entries);
            b.remember_files(paths.into_iter());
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
// Desktop cards and direct chat takeovers reserve exactly the same queued
// checkpoint as a phone. The caller either owns the session slot or waits for it.
pub(super) fn reserve_takeover(
    g: &mut SharedInner, sid: &str, tid: &str, target: &PauseTarget,
    intent: Option<TakeoverIntent>, extra: Option<String>,
) -> Result<Job, String> {
    let s = g.persisted.sessions.iter().find(|s| s.id == sid).ok_or(STALE)?;
    let r = g.persisted.tasks.iter().find(|r| r.task_id == tid).ok_or(STALE)?;
    check_target(r,s,target)?;
    let (verb, body) = match intent {
        Some(intent) => ("takeover", json!({"batch":target.batch, "expected":target.step, "agent":intent.agent,
            "model":intent.model_override,"effort":intent.effort_override,"extra":extra})),
        None => ("resume", json!({"batch":target.batch, "expected":target.step})),
    };
    let (receipt, job) = submit(g, "desktop", &next_message_id(), verb,
        &target.batch, &target.revision, body.to_string().as_bytes(), config::save_state)?;
    job.ok_or(receipt.reason)
}

#[cfg(test)]
#[path = "unified_tests.rs"]
pub(super) mod unified_tests;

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

    #[test]
    fn reverse_order_requires_two_admitted_members_and_serial_mode() {
        use AgentKind::{Gemini, Gpt};
        let mut options: ChatOptions = serde_json::from_value(json!({"mode":"Serial","reverse":true})).unwrap();
        let g=state();
        assert!(options.validate(&g, &[Gpt], "All").is_err());
        assert!(options.validate(&g, &[Gpt,Gemini], "Auto").is_err());
        options.validate(&g, &[Gpt,Gemini], "All").unwrap();
        let mut targets=chat_participants(&[Gemini,Gpt]);
        options.order(&mut targets);
        assert_eq!(targets, [Gemini,Gpt]);
        options.mode=Some(ExecutionMode::Parallel);
        assert!(options.validate(&g, &[Gpt,Gemini], "All").is_err());
    }

    #[test]
    fn serial_detail_offers_one_takeover_and_never_expands_legacy_admission() {
        let mut g=state();
        post(&mut g,"start",request());
        act(&mut g,"pause","pause","queued");
        let mut detail=json!({"status":"paused"});
        describe(&mut detail,&g.persisted.tasks[0],&g.persisted.sessions[0],&g.config);
        assert_eq!(detail["actions"],json!(["takeover"]));
        g.persisted.sessions[0].allowed_agents=vec![AgentKind::DeepSeek];
        describe(&mut detail,&g.persisted.tasks[0],&g.persisted.sessions[0],&g.config);
        assert_eq!(detail["allowed"],json!([]));
        assert_eq!(detail["actions"],json!([]));
        let cat=catalog(&g);
        assert_eq!(cat["sessions"],json!([]));
        assert!(!cat.to_string().contains("DeepSeek"));
        g.persisted.sessions[0].allowed_agents.push(AgentKind::Gemini);
        assert_eq!(catalog(&g)["sessions"][0]["allowed"],json!(["Gemini"]));
        let session = &mut g.persisted.sessions[0];
        session.allowed_agents.push(AgentKind::Gpt);
        assert_eq!(session_participants(session), [AgentKind::Gpt, AgentKind::Gemini]);
        let rev = revision(&g.persisted.tasks[0],session);
        session.allowed_agents.reverse();
        assert_eq!(session_participants(session), [AgentKind::Gpt, AgentKind::Gemini]);
        assert_ne!(rev, revision(&g.persisted.tasks[0],session));
    }

    #[test]
    fn disabled_member_cannot_enter_mobile_dispatch() {
        let mut g=state();
        assert!(chat_roster(Some(vec![AgentKind::DeepSeek])).is_err());
        for (key, allowed) in [("empty",json!([])),("disabled",json!(["Gpt","DeepSeek"]))] {
            let mut req=request();
            req["allowed"]=allowed;
            assert_eq!(post(&mut g, key, req).0.state, "rejected");
        }
        assert!(g.persisted.tasks.is_empty());
    }

    #[test]
    fn chat_admission_and_order_are_bound_to_the_session() {
        use AgentKind::{DeepSeek, Gemini, Gpt};
        assert_eq!(chat_roster(None).unwrap(), [Gpt, Gemini]);
        assert!(chat_roster(Some(vec![])).is_err());
        assert_eq!(chat_roster(Some(vec![Gemini, Gemini])).unwrap(), [Gemini]);
        let g = state();
        let mut options = ChatOptions::default();
        assert!(options.validate(&g, &[DeepSeek], "All").is_err());
        assert!(options.validate(&g, &[Gemini], "GPT").is_err());
        let plan = resolve_local_dispatch_plan("请 GPT 处理", Some("All"), &AgentKind::all()).unwrap();
        assert_eq!(plan.targets.iter().map(|t| t.agent).collect::<Vec<_>>(), [Gpt, Gemini]);
        assert!(plan.targets.iter().all(|t| !t.auto_routed));
        let single = resolve_local_dispatch_plan("继续", Some("All"), &[Gemini]).unwrap();
        assert_eq!(single.targets.len(), 1);
        assert_eq!(single.targets[0].agent, Gemini);
        assert_eq!(options.mode(2), ExecutionMode::Parallel);
    }

    #[test]
    fn chat_overrides_keep_requested_and_effective_efforts_per_message() {
        let mut g = state();
        let cap = g.capabilities.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts.insert("custom-gpt".into(), vec!["medium".into(), "high".into(), "max".into()]);
        let mut options: ChatOptions = serde_json::from_value(json!({
            "mode":"Serial", "selections":{"Gpt":{"model":"custom-gpt","effort":"xhigh"},
                "Gemini":{"model":"gemini-4-neon","effort":"medium"}}
        })).unwrap();
        options.validate(&g, &AgentKind::all(), "All").unwrap();
        assert_eq!(options.mode(2), ExecutionMode::Serial);
        let plan = resolve_local_dispatch_plan("执行", Some("All"), &AgentKind::all()).unwrap();
        let resolver = turn::FieldDefaultsResolver(&g.capabilities);
        let initial = resolver.chat_steps(&plan, &ChatOptions::default(), "执行");
        let steps = resolver.chat_steps(&plan, &options, "执行");
        assert_eq!(resolver.chat_steps(&plan, &ChatOptions::default(), "执行"), initial);
        assert_eq!(steps[0].model.as_deref(), Some("custom-gpt"));
        assert_eq!(steps[0].explicit_effort.as_deref(), Some("xhigh"));
        assert_eq!(steps[0].effective_effort.as_deref(), Some("high"));
        assert_eq!(steps[1].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(steps[1].explicit_effort.as_deref(), Some("medium"));
        let mut intent = TakeoverIntent {agent:AgentKind::Gpt,model_override:None,effort_override:None};
        options.takeover(&mut intent);
        assert_eq!(intent.model_override, steps[0].model);
        assert_eq!(intent.effort_override, steps[0].explicit_effort);
    }

    #[test]
    fn chat_invalid_overrides_are_rejected_before_preempting() {
        let g = state();
        for v in [json!({"model":"--unsafe"}), json!({"effort":"invalid"})] {
            let mut options: ChatOptions = serde_json::from_value(json!({"selections":{"Gpt":v}})).unwrap();
            assert!(options.validate(&g, &[AgentKind::Gpt], "Gpt").is_err());
        }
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
    fn delivery_uses_the_original_batch_and_recovery_never_constructs_mail() {
        let mut record = super::super::overhaul_tests::paused_record();
        record.current_step = "发信失败".into();
        let mut task = record.paused_state.as_ref().unwrap().task.clone();
        assert_eq!(origin(&record, Some(&task)), Origin::LocalOnly);
        assert!(!recover_done(&record));
        assert!(matches!(retry_pending_done(&mut record, &[], |_| panic!()), (None, false)));
        assert!(record.pending_done.is_none());
        task.reply_to = "sender@example.org".into();
        assert_eq!(origin(&record, Some(&task)), Origin::MailDone);
        task.email_id = "local:old".into();
        assert_eq!(origin(&record, Some(&task)), Origin::LocalOnly);
        task.email_id = "original-id".into();
        let mut batch = Batch::new("session", "old", &task.email_id, &task.steps, true);
        batch.control.origin = Origin::Legacy;
        record.batches.push(batch);
        record.batches.push(Batch::new("session", "other", "different", &task.steps, false));
        assert_eq!(origin(&record, Some(&task)), Origin::LocalOnly);
        record.pending_done = Some(serde_json::from_value(json!({
            "subject":"[HARNESS] T103 DONE", "reply_to":task.reply_to, "body":"原件",
            "session_id":"session", "dispatch_email_id":"original-id"
        })).unwrap());
        for explicit in [Origin::LocalOnly, Origin::PhoneOnly, Origin::MailDone] {
            record.batches[0].control.origin = explicit;
            assert_eq!(origin(&record, Some(&task)), explicit);
            assert_eq!(recover_done(&record), explicit == Origin::MailDone);
        }
        record.pending_done.as_mut().unwrap().session_id = Some("other".into());
        assert!(!recover_done(&record));
        record.batches.clear();
        let pending = record.pending_done.as_mut().unwrap();
        pending.dispatch_email_id = None;
        pending.session_id = None;
        task.reply_to.clear();
        assert_eq!(origin(&record, Some(&task)), Origin::LocalOnly);
        assert!(recover_done(&record));
        record.pending_done.as_mut().unwrap().permanent_failure = true;
        assert!(matches!(retry_pending_done(&mut record, &[], |_| None), (None, false)));
    }

    #[test]
    fn equivalent_plans_keep_delivery_independent_for_all_four_entries() {
        let mut g = state();
        g.capabilities.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap()
            .model_efforts.insert("limited".into(), vec!["medium".into(),"high".into(),"max".into()]);
        for goal in ["核对文件", "独立审查文件"] {
            let mut steps = Vec::new();
            let mut deliveries = vec![];
            for device in ["desktop", "phone"] {
                let input = serde_json::from_value(json!({
                    "content":goal,"selectedAgent":"Gpt","newSessionAllowedAgents":["Gpt"],
                    "chatOptions":{"selections":{"Gpt":{"model":"limited","effort":"xhigh"}}}
                })).unwrap();
                let (sid, launch) = turn::accept(&mut g, Some((device,goal)), input, |_|Ok(())).unwrap();
                let launch = launch.unwrap();
                let plan = resolve_local_dispatch_plan(&launch.content, Some(&launch.mode), &launch.allowed).unwrap();
                let resolved = turn::FieldDefaultsResolver(&g.capabilities).chat_steps(&plan,&launch.options,&plan.prompt_text);
                let batch = Batch::local_chat(&sid, &launch.trigger, "run", &resolved);
                deliveries.push(batch.control.origin);
                steps.push(resolved);
            }
            let mut old = request();
            old["steps"] = json!([{"instruction":goal,"agent":"Gpt","model":"limited","effort":"xhigh"}]);
            let (_, job) = post(&mut g,goal,old);
            assert!(job.is_some());
            let r = &g.persisted.tasks[0];
            deliveries.push(r.batches[0].control.origin);
            steps.push(r.paused_state.as_ref().unwrap().task.steps.clone());
            let mut mail = crate::parser::parse_dispatch_body(
                &format!("任务：{goal}\n步骤：1. GPT：{goal}，模型：limited，推理强度：xhigh"),
                Some("T468"),Some("a@example.invalid"),"dispatch-a").unwrap();
            correspondence::route_steps(&mut mail, &[AgentKind::Gpt], &g.capabilities).unwrap();
            let email = Batch::new("session","trigger",&mail.email_id,&mail.steps,false);
            deliveries.push(email.control.origin);
            steps.push(mail.steps);
            for plan in &steps {
                assert_eq!(plan, &steps[0]);
                assert_eq!(plan.len(),1);
                let s = &plan[0];
                assert_eq!((s.index, s.agent, s.instruction.as_str()), (1, AgentKind::Gpt, goal));
                assert_eq!(is_review_step(s),goal.contains("审查"));
                assert_eq!(s.model.as_deref(), Some("limited"));
                assert_eq!(s.requested_effort(),"xhigh");
                assert_eq!(s.effective_effort.as_deref(),Some("high"));
            }
            assert_eq!(deliveries,[Origin::LocalOnly,Origin::LocalOnly,Origin::PhoneOnly,Origin::MailDone]);
        }
    }

    #[test]
    fn existing_bound_source_is_selectable_without_exposing_a_new_project() {
        let mut g = state();
        let first = post(&mut g,"start",request()).1.unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        g.persisted.projects[0].path = root.display().to_string();
        let catalog = catalog(&g);
        assert_eq!(catalog["projects"],json!([]));
        assert_eq!(catalog["sessions"][0]["project"],"p");
        assert_eq!(catalog["sessions"][0]["id"],first.sid);
        let mut req = request();
        req["session"] = json!(first.sid);
        req["project"] = json!("stale");
        req.as_object_mut().unwrap().remove("allowed");
        req["files"] = json!([root.join("AGENTS.md")]);
        let (_, job) = post(&mut g,"bound",req);
        let (p, allowed) = claim_saved(&mut g,&job.unwrap(),true,|_|Ok(())).unwrap();
        assert_eq!(allowed, [AgentKind::Gpt]);
        let r = &mut g.persisted.tasks[0];
        assert_eq!(r.batches[0].control.root.as_ref(),Some(&root.canonicalize().unwrap()));
        assert_eq!(r.batches[0].control.origin,Origin::PhoneOnly);
        finish_phone(r,&p.task,false);
        assert!(r.pending_done.is_none() && r.batches[0].has_returns());
        let mut legacy = json!(r);
        legacy["batches"][0].as_object_mut().unwrap().remove("control");
        legacy["batches"][0]["local"] = json!(true);
        let restored: TaskRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(origin(&restored,Some(&p.task)), Origin::PhoneOnly);
    }

    #[test]
    fn mobile_dispatch_named_session_and_task_end_to_end() {
        let mut g = state();
        let mut v = request();
        v["task_id"] = json!("T901");
        v["session_name"] = json!("验收会话");
        v["checkpoints"] = json!("验收节点");
        v["mode"] = json!("Parallel");
        v["expected_return"]=json!("报告摘要");
        v["files"]=json!(["审查所需"]);
        let (_, job) = post(&mut g,"named",v.clone());
        assert!(job.is_some());
        assert_eq!(g.persisted.sessions[0].title,"验收会话");
        let t = &g.persisted.tasks[0].paused_state.as_ref().unwrap().task;
        assert_eq!(t.task_id, "T901");
        assert_eq!(t.checkpoints, "验收节点");
        assert_eq!(t.expected_return,"报告摘要");
        assert_eq!(t.return_files,Some(ReturnFilesSpec::ReviewNeeded));
        assert!(matches!(t.mode, ExecutionMode::Parallel));
        assert_eq!(t.steps[0].explicit_effort.as_deref(),Some("high"));
        assert!(post(&mut g,"other",v).1.is_none());
        assert_eq!(g.persisted.tasks.len(),1);
    }
    #[test]
    fn mobile_no_project_custom_model_and_review_delivery() {
        let mut g = state();
        let mut v = request();
        v["project"] = json!("");
        v["steps"][0]["model"] = json!("custom-gpt");
        v["files"] = json!(["审查所需"]);
        assert!(post(&mut g, "ordinary", v).1.is_some());
        assert!(g.persisted.sessions[0].project_id.is_none());
        let r = &mut g.persisted.tasks[0];
        let mut task = r.paused_state.as_ref().unwrap().task.clone();
        assert_eq!(task.steps[0].model.as_deref(), Some("custom-gpt"));
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().unwrap();
        let outputs = [
            CompletedStepOutput { step_index:1, agent:AgentKind::Gpt, output:"返回文件列表：\n- Cargo.toml".into(), is_review_step:false },
            CompletedStepOutput { step_index:2, agent:AgentKind::Gemini, output:"审查完成".into(), is_review_step:true },
        ];
        let paths = review_paths(&outputs, &root, true);
        assert_eq!(paths, ["Cargo.toml"]);
        r.batches[0].control.root = Some(root.clone());
        task.return_files = Some(ReturnFilesSpec::Explicit(paths.iter().map(|p|
            root.join(p).display().to_string().trim_start_matches(r"\\?\").to_owned()).collect()));
        finish_phone(r, &task, false);
        assert!(serde_json::to_string(&r.batches[0]).unwrap().contains("Cargo.toml"));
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
        let cat = catalog(&g);
        assert!(cat["projects"].as_array().unwrap().is_empty());
        assert_eq!(cat["live"]["Gpt"], json!(false));
        assert_eq!(cat["live"]["Gemini"], json!(false));
        assert!(cat["notes"]["Gpt"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(cat["notes"]["Gemini"].as_str().is_some_and(|s| !s.is_empty()));
        serde_json::from_value::<crate::mobile_protocol::TaskPage>(json!({"data": cat})).unwrap();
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

    fn queue_gemini(g: &mut SharedInner) -> Job {
        g.capabilities.iter_mut().find(|c| c.agent==AgentKind::Gemini).unwrap()
            .model_efforts.insert("gemini-4-neon".into(), vec!["medium".into(),"high".into(),"max".into()]);
        let mut req = request();
        req["allowed"] = json!(["Gpt", "Gemini"]);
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
        let body = json!({"batch":id,"expected":2,"agent":"Gemini","model":"gemini-4-neon","effort":"xhigh","extra":"extra-261"}).to_string();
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
            let old = queue_gemini(&mut g);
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
                json!({"pending":true,"agent":"Gemini","model":"gemini-4-neon","requested":"xhigh","effort":"high","supplement":true})
            );
            assert_eq!(detail["actions"],json!(["resume","takeover"]));
            assert!(!detail.to_string().contains("extra-261"));
            let failed = act(&mut g, "r", "resume", "").1.unwrap();
            let before = json!(g.persisted);
            assert!(claim_saved(&mut g, &failed, true, |_| Err("disk".into())).is_none());
            assert_eq!(json!(g.persisted), before);
            on_restart(&mut g.persisted);
            assert_eq!(g.persisted.operations["device:r"].state, "paused");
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
            assert_eq!(step.agent, AgentKind::Gemini);
            assert_eq!(step.model.as_deref(), Some("gemini-4-neon"));
            assert_eq!(step.explicit_effort.as_deref(), Some("xhigh"));
            assert_eq!(step.effective_effort.as_deref(), Some("high"));
            assert_eq!(step.instruction.matches("extra-261").count(), 1);
            assert!(claim_saved(&mut g, &retry, true, |_| Ok(())).is_none());
            // A restart after the claim must show the member that actually took over.
            assert!(on_restart(&mut g.persisted));
            let snapshot = AppController::state_snapshot(&g, true, |_| 0);
            let checkpoint = &snapshot.tasks[0].paused_state;
            assert_eq!(checkpoint.failed_agent, AgentKind::Gemini);
            assert_eq!(checkpoint.failed_step_pos, 1);
            assert_eq!(checkpoint.task.steps[1].instruction.matches("extra-261").count(), 1);
            assert_eq!(execution::remaining(checkpoint), [1]);
            assert_eq!(g.persisted.operations[&retry.receipt].state, "uncertain");
            assert!(claim_saved(&mut g, &retry, true, |_| Ok(())).is_none());
        }
    }

    #[test]
    fn mobile_pending_takeover_rechecks_capability_and_authorization() {
        for changed in 0..4 {
            let mut g = state();
            queue_gemini(&mut g);
            act(&mut g, "pause", "pause", "queued");
            if changed == 0 {
                g.persisted.tasks[0].batches[0]
                    .control
                    .pending_takeover
                    .as_mut()
                    .unwrap()
                    .mapped = Some("low".into());
                assert_eq!(act(&mut g, "r", "resume", "").0.state, "rejected");
                let mut detail = json!({"status":"paused"});
                describe(&mut detail, &g.persisted.tasks[0], &g.persisted.sessions[0], &g.config);
                assert_eq!(detail["actions"], json!(["resume","takeover"]));
            } else {
                let j = act(&mut g, "r", "resume", "").1.unwrap();
                if changed == 1 {
                    g.capabilities.retain(|c| c.agent != AgentKind::Gemini);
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
            assert!(on_restart(&mut g.persisted));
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
        g.capabilities.iter_mut().find(|c| c.agent==AgentKind::Gemini).unwrap()
            .model_efforts.insert("gemini-4-neon".into(), vec!["medium".into(),"high".into(),"max".into()]);
        let mut req = request();
        req["allowed"] = json!(["Gpt", "Gemini"]);
        let (_, job) = post(&mut g, "one", req);
        let id = job.unwrap().id;
        act(&mut g, "p", "pause", "queued");
        let rev = revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
        let body = json!({"batch":id,"expected":1,"agent":"Gemini","model":"gemini-4-neon","effort":"xhigh"});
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
        assert_eq!(p.task.steps[0].explicit_effort.as_deref(), Some("xhigh"));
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

    #[test]
    fn mobile_ultra_dispatch_and_takeover_enforce_no_subagent_policy() {
        let mut g = state();
        let cap = g.capabilities.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts.insert(
            crate::models::DEFAULT_GPT_MODEL.into(),
            vec!["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into(), "ultra".into()],
        );

        let mut bad_dispatch = request();
        bad_dispatch["steps"] = json!([{
            "agent": "Gpt",
            "model": crate::models::DEFAULT_GPT_MODEL,
            "effort": "ultra",
            "instruction": "开启子智能体并行分析"
        }]);
        let (r_bad, job_bad) = post(&mut g, "u1", bad_dispatch);
        assert_eq!(r_bad.state, "rejected");
        assert!(job_bad.is_none());
        assert!(r_bad.reason.contains("ultra") && r_bad.reason.contains("子智能体"), "got: {}", r_bad.reason);

        let mut ok_dispatch = request();
        ok_dispatch["requirements"] = json!("ultra 步骤禁止开子智能体");
        ok_dispatch["steps"] = json!([{
            "agent": "Gpt",
            "model": crate::models::DEFAULT_GPT_MODEL,
            "effort": "ultra",
            "instruction": "单线程排查故障"
        }]);
        let (r_ok, job_ok) = post(&mut g, "u2", ok_dispatch);
        assert_eq!(r_ok.code, 202);
        let (p, _) = claim_saved(&mut g, &job_ok.unwrap(), true, |_| Ok(())).unwrap();
        g.persisted.tasks[0].paused_state = Some(p);
        g.persisted.tasks[0].status = TaskStatus::Paused;

        let r = &g.persisted.tasks[0];
        let id = r.batches[0].id.clone();
        let rev = revision(r, &g.persisted.sessions[0]);
        let bad_takeover = json!({
            "batch": id,
            "expected": expected(r),
            "agent": "Gpt",
            "model": crate::models::DEFAULT_GPT_MODEL,
            "effort": "ultra",
            "extra": "请使用 subagent 并行收尾"
        });
        let (r_tk, job_tk) = submit(&mut g, "device", "u3", "takeover", &id, &rev, bad_takeover.to_string().as_bytes(), |_| Ok(())).unwrap();
        assert_eq!(r_tk.state, "rejected");
        assert!(job_tk.is_none());
        assert!(r_tk.reason.contains("ultra") && r_tk.reason.contains("子智能体"), "got: {}", r_tk.reason);
    }

    #[test]
    fn mobile_takeover_updates_batch_step_metadata_and_phone_card() {
        let mut g = state();
        g.capabilities
            .iter_mut()
            .find(|c| c.agent == AgentKind::Gemini)
            .unwrap()
            .model_efforts
            .insert(
                "gemini-4-neon".into(),
                vec!["low".into(), "medium".into(), "high".into()],
            );
        let mut req = request();
        req["allowed"] = json!(["Gpt", "Gemini"]);
        req["steps"] = json!([
            {"agent":"Gpt","model":"gpt-6.3-astra","effort":"low","instruction":"第一步"},
            {"agent":"Gpt","model":"gpt-6.3-astra","effort":"low","instruction":"第二步"}
        ]);
        let (_, job) = post(&mut g, "m1", req);
        let job = job.unwrap();
        let (mut p, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        // Step 1 finishes, then pause at Step 2 checkpoint (same flow as T443/T446 M002/M005)
        let sid = job.sid.clone();
        Batch::index(&mut g.persisted.tasks[0], &p.task, &sid, &p.task.steps[0], "m-s1", Some("ok"));
        p.failed_step_pos = 1;
        p.failed_agent = p.task.steps[1].agent;
        boundary(&mut g.persisted.tasks[0], p);

        let id = g.persisted.tasks[0].batches[0].id.clone();
        let rev = revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
        let body = json!({
            "batch": id,
            "expected": 2,
            "agent": "Gemini",
            "model": "gemini-4-neon",
            "effort": "xhigh",
            "extra": "按新模型接手"
        });
        let (_, tk_job) = submit(
            &mut g,
            "device",
            "tk",
            "takeover",
            &id,
            &rev,
            body.to_string().as_bytes(),
            |_| Ok(()),
        )
        .unwrap();
        let (p2, _) = claim_saved(&mut g, &tk_job.unwrap(), true, |_| Ok(())).unwrap();

        // Immediately after takeover claim, persisted batch metadata reflects the new model/efforts.
        let batch_json = serde_json::to_value(&g.persisted.tasks[0].batches[0]).unwrap();
        assert_eq!(batch_json["steps"][1]["agent"], "Gemini");
        assert_eq!(batch_json["steps"][1]["model"], "gemini-4-neon");
        assert_eq!(batch_json["steps"][1]["requested"], "xhigh");
        assert_eq!(batch_json["steps"][1]["mapped"], "high");

        // Completing the step via Batch::index keeps the new model/efforts and preserves reported model.
        g.persisted.tasks[0].batches[0].report(2, Some("gemini-4-neon-actual".into()), None);
        Batch::index(
            &mut g.persisted.tasks[0],
            &p2.task,
            &sid,
            &p2.task.steps[1],
            "m-s2",
            Some("T446_RECONFIG_V2_OK"),
        );
        let after_json = serde_json::to_value(&g.persisted.tasks[0].batches[0]).unwrap();
        assert_eq!(after_json["steps"][1]["agent"], "Gemini");
        assert_eq!(after_json["steps"][1]["model"], "gemini-4-neon");
        assert_eq!(after_json["steps"][1]["requested"], "xhigh");
        assert_eq!(after_json["steps"][1]["mapped"], "high");
        assert_eq!(after_json["steps"][1]["reported"], "gemini-4-neon-actual");
    }

    #[test]
    fn missing_and_moved_projects_never_create_turns_or_claim_queued_work() {
        for removed in [false, true] {
            let mut g = state();
            let (_, job) = post(&mut g, "old", request());
            let job = job.unwrap();
            let sid = job.sid.clone();
            if removed { g.persisted.projects.clear(); }
            else { g.persisted.projects[0].path = std::env::temp_dir().join("absent-project-T469").display().to_string(); }
            let original = serde_json::to_value(&g.persisted).unwrap();
            for channel in [None, Some(("phone", "turn"))] {
                let turn = serde_json::from_value(json!({"sessionId":sid,"selectedAgent":"Gpt","content":"测试",
                    "attachments":[{"file_name":"draft.txt","mime_type":"text/plain","data_base64":"invalid!"}]})).unwrap();
                let error = turn::accept(&mut g, channel, turn, |_| panic!("invalid turn persisted")).err().unwrap();
                assert!(error.contains("重新绑定"), "{error}");
            }
            let draft = serde_json::from_value(json!({"newSessionProjectId":"p", "selectedAgent":"Gpt", "content":"新草稿"})).unwrap();
            assert!(turn::accept(&mut g, None, draft, |_| panic!("empty session")).err().unwrap().contains("重新绑定"));
            let mut record = super::super::overhaul_tests::paused_record();
            record.session_id = Some(sid.clone());
            let task = record.paused_state.take().unwrap().task;
            let error = mail_recovery::reserve(&mut g.persisted, &[], record, task, "mail".into(),
                None, None, |_| panic!("invalid email persisted")).unwrap_err();
            assert!(error.contains("重新绑定"), "{error}");
            assert_eq!(original, serde_json::to_value(&g.persisted).unwrap());
            assert!(claim_saved(&mut g, &job, true, |_| Ok(())).is_none());
            assert_eq!(g.persisted.tasks[0].status, TaskStatus::Paused);
            assert!(g.persisted.tasks[0].current_step.contains("重新绑定"));
            assert_eq!(g.persisted.operations[&job.receipt].state, "rejected");
            let detail = crate::mobile_access::tasks::session_batches(&g, &sid, true).remove(0);
            assert_eq!(detail["status"], "paused");
            assert_eq!(detail["note"], g.persisted.tasks[0].current_step);
            let checkpoint = json!(g.persisted.tasks[0]);
            let (takeover, queued) = act(&mut g, "takeover", "takeover", "");
            assert!(queued.is_none() && takeover.reason.contains("重新绑定"));
            assert_eq!(json!(g.persisted.tasks[0]), checkpoint);
            let mut old = request();
            old.as_object_mut().unwrap().remove("allowed");
            old["session"] = json!(sid);
            let (receipt, next) = post(&mut g, "old_dispatch", old);
            assert!(next.is_none() && receipt.reason.contains("重新绑定"));
            assert_eq!(g.persisted.tasks.len(), 1);
        }
    }

    #[test]
    fn conversation_stop_uses_live_batch_fields_and_only_cancels_target_run() {
        let mut g = state();
        let (_, job) = post(&mut g, "run", request());
        let job = job.unwrap();
        let (checkpoint, _) = claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
        let token = StepCancelToken::new();
        let other = StepCancelToken::new();
        g.active_cancels.insert(job.sid.clone(), vec![
            ActiveCancelEntry { run_key: "active".into(), task_id: job.tid.clone(), step_index: 1,
                agent_label: "GPT".into(), token: token.clone() },
            ActiveCancelEntry { run_key: "other".into(), task_id: "other".into(), step_index: 1,
                agent_label: "GPT".into(), token: other.clone() },
        ]);
        g.live_runs.push(serde_json::from_value(json!({
            "run_id":"active", "session_id":job.sid, "task_id":job.tid, "step_index":1,
            "agent":"Gpt", "label":"验证", "elapsed_secs":1
        })).unwrap());
        let item = crate::mobile_access::tasks::session_batches(&g, &job.sid, true).remove(0);
        assert!(item["actions"].as_array().unwrap().contains(&json!("interrupt")));
        let snapshot = AppController::state_snapshot(&g, true, |_| 0);
        let live = snapshot.live_runs[0].target.as_ref().unwrap();
        assert_eq!(item["id"], live.id);
        assert_eq!(item["revision"], live.revision);
        assert_eq!(item["expected"], live.expected);
        assert_eq!(item["live_key"], live.live_key);
        let mut body = json!({"batch":live.id,"expected":live.expected});
        let (missing, _) = submit(&mut g, "device", "missing", "interrupt", &live.id,
            &live.revision, body.to_string().as_bytes(), |_| Ok(())).unwrap();
        assert_eq!(missing.state, "rejected");
        assert!(missing.reason.contains("刷新"));
        assert!(!token.is_cancelled());
        body["kind"] = json!(live.live_key);
        let (receipt, _) = submit(&mut g, "device", "stop", "interrupt", &live.id,
            &live.revision, body.to_string().as_bytes(), |_| Ok(())).unwrap();
        assert_eq!(receipt.state, "done");
        assert!(token.is_cancelled());
        assert!(!other.is_cancelled());
        finish_phone(&mut g.persisted.tasks[0], &checkpoint.task, token.is_cancelled());
        assert_eq!(g.persisted.tasks[0].status, TaskStatus::Interrupted);
    }

    #[test]
    fn desktop_source_pause_prevents_claim_of_reserved_mail_batch() {
        let mut g = state();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        g.persisted.projects[0].path = source.display().to_string();
        let mut record = overhaul_tests::paused_record();
        let task = record.paused_state.take().unwrap().task;
        let (sid, ..) = resolve_or_create_session_in_list(&mut g.persisted.sessions, &task);
        g.persisted.sessions[0].project_id = Some("p".into());
        record.session_id = Some(sid.clone());
        record.status = TaskStatus::Pending;
        let pending = mail_recovery::reserve(&mut g.persisted, &[], record, task,
            "排队".into(), None, None, |_| Ok(())).unwrap();
        assert!(mail_recovery::pending(&g.persisted.tasks[0]).is_some());
        assert_eq!(g.persisted.tasks[0].batches[0].control.root.as_deref(), Some(source));
        let card = crate::mobile_access::tasks::desktop_session_batches(&g, &sid).remove(0);
        assert_eq!(card["actions"], json!(["pause"]));
        pause_queued_batch(&mut g, card["id"].as_str().unwrap(), card["revision"].as_str().unwrap(),
            card["expected"].as_u64().unwrap() as usize, |_| Ok(())).unwrap();
        assert_eq!(g.persisted.tasks[0].status, TaskStatus::Paused);
        assert!(g.persisted.tasks[0].batches[0].control.mail());
        assert!(mail_recovery::claim(&mut g.persisted, &pending, |_| Ok(())).unwrap().is_none());
    }

    #[test]
    fn desktop_can_pause_source_or_missing_project_but_remote_cannot() {
        use crate::mobile_access::tasks::{desktop_session_batches, session_batches};
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert!(is_harness_root(source));
        for project in [source.to_path_buf(), source.join("missing-project-T467")] {
            let mut g = state();
            let (receipt, job) = post(&mut g, "dispatch", request());
            let job = job.unwrap();
            let sid = &job.sid;
            g.persisted.projects[0].path = project.display().to_string();
            g.persisted.tasks[0].batches[0].control.root = Some(project);

            let desktop = desktop_session_batches(&g, sid).remove(0);
            assert_eq!(desktop["status"], "queued");
            assert_eq!(desktop["id"], receipt.id);
            assert_eq!(desktop["actions"], json!(["pause"]));
            let rev = desktop["revision"].as_str().unwrap();
            let step = desktop["expected"].as_u64().unwrap() as usize;
            let remote = session_batches(&g, sid, true).remove(0);
            assert_eq!(remote["actions"], json!([]));
            let (denied, pending) = act(&mut g, "remote", "pause", "queued");
            assert_eq!(denied.state, "rejected");
            assert_eq!(denied.reason, "项目无效或不允许远程操作");
            assert!(pending.is_none());
            assert_eq!(post(&mut g, "new", request()).0.state, "rejected");

            assert!(pause_queued_batch(&mut g, &job.id, "old", step, |_| Ok(())).is_err());
            assert!(pause_queued_batch(&mut g, &job.id, rev, step + 1, |_| Ok(())).is_err());
            assert!(pause_queued_batch(&mut g, &job.id, rev, step, |_| Err("保存失败".into())).is_err());
            assert_eq!(g.persisted.tasks[0].status, TaskStatus::Pending);
            assert!(g.persisted.tasks[0].batches[0].control.queued);
            pause_queued_batch(&mut g, &job.id, rev, step, |db| {
                assert_eq!(db.tasks[0].status, TaskStatus::Paused);
                assert!(!db.tasks[0].batches[0].control.queued);
                assert_eq!(db.operations[&job.receipt].state, "done");
                Ok(())
            }).unwrap();
            assert_eq!(desktop_session_batches(&g, sid)[0]["status"], "paused");
            assert!(claim_saved(&mut g, &job, true, |_| Ok(())).is_none());
            assert_eq!(act(&mut g, "resume", "resume", "").0.state, "rejected");
        }
    }

    #[test]
    fn desktop_pause_uses_same_queue_and_preserves_other_pause_target() {
        let mut g = state();
        let (first, _) = post(&mut g, "first", request());
        let sid = first.session.clone().unwrap();
        let mut second = request();
        second["session"] = json!(sid);
        second.as_object_mut().unwrap().remove("allowed");
        let (second, _) = post(&mut g, "second", second);
        let items = crate::mobile_access::tasks::desktop_session_batches(&g, &sid);
        for receipt in [&first,&second] {
            let item = items.iter().find(|i| i["id"] == receipt.id).unwrap();
            assert_eq!(item["status"], "queued");
            let rev = item["revision"].as_str().unwrap();
            pause_queued_batch(&mut g, &receipt.id, rev, 1, |_| Ok(())).unwrap();
            assert!(pause_queued_batch(&mut g, &receipt.id, rev, 1, |_| Ok(())).is_err());
            assert!(crate::mobile_access::tasks::task_logs(&g, &receipt.id).is_ok());
        }
        let snap = AppController::state_snapshot(&g,true, |_|0);
        assert_eq!(snap.tasks.len(),2);
        assert_ne!(snap.tasks[0].target.batch,snap.tasks[1].target.batch);
        assert_eq!(snap.sessions[0].id, sid);
        assert!(snap.sessions[0].search_aliases.contains(&first.task));
        let selected = snap.tasks.iter().find(|t| t.task_id == first.task).unwrap();
        let idx = g.persisted.tasks.iter().position(|r| r.task_id == first.task).unwrap();
        let session = &g.persisted.sessions[0];
        check_target(&g.persisted.tasks[idx], session, &selected.target).unwrap();
        let resumed = begin_paused_takeover(&mut g.persisted.tasks[idx], &sid).unwrap();
        assert_eq!(resumed.task.task_id, first.task);
        assert!(check_target(&g.persisted.tasks[idx], session, &selected.target).is_err());
        let other = g.persisted.tasks.iter().find(|r| r.task_id == second.task).unwrap();
        assert!(check_target(other, session, &selected.target).is_err());
        assert_eq!(other.status, TaskStatus::Paused);
    }

    #[test]
    fn dispatch_receipt_carries_actual_session_id_and_pause_only_affects_selected_queued_batch() {
        let mut g = state();
        let mut first = request();
        first["title"] = json!("检查手机界面");
        first["task_id"] = json!("M012");
        let (r1, job1) = post(&mut g, "k1", first);
        assert_eq!(r1.state, "accepted");
        let sid = g.persisted.sessions[0].id.clone();
        assert_eq!(r1.response(&g.config).1["session"], sid);
        assert_eq!(
            g.persisted.operations["device:k1"].response(&g.config).1["session"],
            sid
        );
        assert_eq!(job1.unwrap().sid, sid);

        // Dispatch a second queued task into the same session.
        let mut second = request();
        second["session"] = json!(sid);
        second.as_object_mut().unwrap().remove("allowed");
        second["title"] = json!("第二条排队任务");
        second["task_id"] = json!("M013");
        let (r2, _) = post(&mut g, "k2", second);
        assert_eq!(r2.state, "accepted");
        assert_eq!(r2.response(&g.config).1["session"], sid);
        assert_ne!(r1.id, r2.id);

        // Pause only M012 (batch r1.id); M013 must remain Pending + queued.
        let rec1 = g.persisted.tasks.iter().find(|t| t.task_id == "M012").unwrap();
        let rev1 = revision(rec1, &g.persisted.sessions[0]);
        let body = json!({"batch": r1.id, "expected": 1, "kind": "queued"});
        let (paused, _) = submit(
            &mut g,
            "device",
            "pause1",
            "pause",
            &r1.id,
            &rev1,
            body.to_string().as_bytes(),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(paused.state, "done");
        assert_eq!(paused.response(&g.config).1["session"], sid);

        let t1 = g.persisted.tasks.iter().find(|t| t.task_id == "M012").unwrap();
        let t2 = g.persisted.tasks.iter().find(|t| t.task_id == "M013").unwrap();
        assert_eq!(t1.status, TaskStatus::Paused);
        assert!(!t1.batches[0].control.queued);
        assert_eq!(t2.status, TaskStatus::Pending);
        assert!(t2.batches[0].control.queued);
    }
}
