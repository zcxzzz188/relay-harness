//! Read-only projection. Queue entries live as long as their waiters. Only identifiers,
// step metadata and the delivery receipt are added to the desktop task record.
use super::digest;
#[cfg(test)]
#[path = "task_tests.rs"]
pub(super) mod tests;
use crate::{
    config::PersistedState,
    models::*,
    runner::{self, AppController, SharedInner},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{LazyLock, Mutex, Weak};

fn key(session: &str, trigger: &str) -> String {
    digest(format!("{session}\0{trigger}"))
}

pub(crate) struct Waiting {
    pub trigger: String,
    session: String,
    task: Option<String>,
    source: &'static str,
    routing: bool,
    at: i64,
}

pub(crate) struct Ticket(Weak<Mutex<SharedInner>>, String);
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(state) = self.0.upgrade() {
            if let Ok(mut state) = state.lock() {
                state.mobile_queue.retain(|q| q.trigger != self.1);
            }
        }
    }
}

impl Waiting {
    pub fn track(
        controller: &AppController,
        session: &str,
        trigger: &str,
        task: Option<&str>,
        source: &'static str,
    ) -> Ticket {
        controller.inner.lock().unwrap().mobile_queue.push(Self {
            trigger: trigger.into(),
            session: session.into(),
            task: task.map(str::to_owned),
            source,
            routing: false,
            at: chrono::Utc::now().timestamp_millis(),
        });
        Ticket(std::sync::Arc::downgrade(&controller.inner), trigger.into())
    }
    pub fn routing(controller: &AppController, trigger: &str) {
        if let Some(item) = controller
            .inner
            .lock()
            .unwrap()
            .mobile_queue
            .iter_mut()
            .find(|q| q.trigger == trigger)
        {
            item.routing = true;
        }
    }
    pub fn remove(controller: &AppController, trigger: &str) {
        controller
            .inner
            .lock()
            .unwrap()
            .mobile_queue
            .retain(|q| q.trigger != trigger);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) control: runner::mobile::Control,
    session: String,
    dispatch: String,
    local: bool,
    at: i64,
    steps: Vec<Step>,
    outcome: Option<String>,
    delivery: Option<String>,
    #[serde(default)]
    explicit_files: bool,
    files: Vec<(String, u64)>,
    #[serde(skip)]
    active: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    number: usize,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    requested: Option<String>,
    #[serde(default)]
    mapped: Option<String>,
    #[serde(default)]
    reported: Option<String>,
    agent: AgentKind,
    review: bool,
    reply: Option<String>,
    // T245's "confirmed" also accepted progress messages. Never trust that field on reload.
    #[serde(default, rename = "final_reply_verified")]
    confirmed: bool,
    // Older Gemini confirmations could include unphased ACP text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gemini_body_sha256: Option<String>,
}

impl Batch {
    pub fn new(
        session: &str,
        trigger: &str,
        dispatch: &str,
        steps: &[TaskStep],
        local: bool,
    ) -> Self {
        Self {
            id: key(session, trigger),
            control: runner::mobile::Control::new(local),
            session: session.into(),
            dispatch: digest(dispatch),
            local,
            at: chrono::Utc::now().timestamp_millis(),
            active: true,
            steps: steps
                .iter()
                .map(|s| Step {
                    number: s.index,
                    model: s.model.clone(),
                    requested: s.explicit_effort.clone(),
                    mapped: s.effective_effort.clone(),
                    reported: None,
                    agent: s.agent,
                    review: !local && runner::is_review_step(s),
                    reply: None,
                    confirmed: false,
                    gemini_body_sha256: None,
                })
                .collect(),
            outcome: None,
            delivery: None,
            explicit_files: false,
            files: vec![],
        }
    }
    pub(crate) fn matches(&self, session: &str, task: &DispatchTask) -> bool {
        self.session == session && self.dispatch == digest(&task.email_id)
    }
    pub(crate) fn set_files(&mut self, files: Vec<(String, u64)>) {
        self.explicit_files = true;
        self.files = files;
    }
    pub fn resume(record: &mut TaskRecord, task: &DispatchTask, session: &str, start: usize) {
        if let Some(batch) = record
            .batches
            .last_mut()
            .filter(|b| b.session == session && b.dispatch == digest(&task.email_id))
        {
            batch.active = true;
            batch.control.serial = task.mode == ExecutionMode::Serial && !batch.local;
            batch.control.step = task.steps.get(start).map(|s| s.index).unwrap_or_default();
            batch.control.generation += 1;
            batch.outcome = None;
            for step in &mut batch.steps {
                if step.reply.is_none() || (step.review && task.mode == ExecutionMode::Serial) {
                    if let Some(s) = task
                        .steps
                        .iter()
                        .skip(start)
                        .find(|s| s.index == step.number)
                    {
                        step.agent = s.agent;
                        step.model = s.model.clone();
                        step.requested = s.explicit_effort.clone();
                        step.mapped = s.effective_effort.clone();
                        step.reported = None;
                        step.reply = None;
                    }
                }
            }
        }
    }
    pub fn finish(record: &mut TaskRecord, outcome: &str) {
        if let Some(b) = record.batches.last_mut() {
            b.control.pause = false;
            // Local quota retries may cover only one participant of a parallel run.
            let partial =
                b.local && outcome == "completed" && b.steps.iter().any(|s| s.reply.is_none());
            b.outcome = Some(if partial { "partial" } else { outcome }.into());
        }
    }
    pub fn report(&mut self, step: usize, model: Option<String>) {
        if let Some(s) = self.steps.iter_mut().find(|s| s.number == step) {
            s.reported = model
        }
    }
    pub fn index(
        record: &mut TaskRecord,
        task: &DispatchTask,
        session: &str,
        step: &TaskStep,
        reply: &str,
        verified_body: Option<&str>,
    ) {
        if let Some(batch) = record
            .batches
            .last_mut()
            .filter(|b| b.session == session && b.dispatch == digest(&task.email_id))
        {
            let Some(s) = batch.steps.iter_mut().find(|s| s.number == step.index) else {
                return;
            };
            batch.explicit_files = matches!(task.return_files, Some(ReturnFilesSpec::Explicit(_)));
            s.reply = Some(reply.into());
            s.confirmed = verified_body.is_some();
            s.gemini_body_sha256 = verified_body
                .filter(|_| step.agent == AgentKind::Gemini)
                .map(digest);
            s.agent = step.agent;
        }
    }
    pub fn delivery(record: &mut TaskRecord, pending: &PendingDoneEmail, delivery: &str) {
        let Some(dispatch) = pending.dispatch_email_id.as_ref().map(digest) else {
            return;
        };
        if let Some(b) = record
            .batches
            .iter_mut()
            .rev()
            .find(|b| b.dispatch == dispatch && Some(&b.session) == pending.session_id.as_ref())
        {
            b.outcome = Some(
                if pending.final_status == Some(TaskStatus::Interrupted) {
                    "interrupted"
                } else {
                    "completed"
                }
                .into(),
            );
            b.delivery = Some(delivery.into());
            b.files = pending
                .attachments
                .iter()
                .map(|a| (a.file_name.clone(), a.size_bytes))
                .collect();
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Filter {
    status: String,
    project: String,
    task: String,
    cursor: String,
    batch: String,
}

static CREDENTIAL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
    r#"(?im)-----BEGIN [^\r\n]*PRIVATE KEY-----[\s\S]*?(?:-----END [^\r\n]*PRIVATE KEY-----|\z)|(?:authorization|bearer|password|passwd|api[_-]?key|token|credential|secret|密码|密钥)["'\s:=：]+[^\r\n]+|(?:sk-|ghp_|github_pat_)[a-z0-9_-]{8,}|\b(?:eyJ|ya29\.|AIza)[a-z0-9_.-]+|\b[0-9a-f]{32,64}\b"#).unwrap()
});
pub(crate) fn clean(cfg: &AppConfig, text: &str) -> String {
    let mut value = text.to_owned();
    let compact = cfg
        .gmail_app_password
        .split_whitespace()
        .collect::<String>();
    for secret in [
        &cfg.gmail_app_password,
        &compact,
        &cfg.deepseek_api_key,
        &cfg.gmail_account,
    ] {
        if !secret.trim().is_empty() {
            value = value.replace(secret.trim(), "[已隐藏]")
        }
    }
    CREDENTIAL.replace_all(&value, "[已隐藏]").into_owned()
}
fn label(cfg: &AppConfig, text: &str) -> String {
    clean(cfg, text).chars().take(96).collect()
}

struct Row<'a> {
    id: String,
    at: i64,
    session: &'a Session,
    task: &'a str,
    batch: Option<&'a Batch>,
    record: Option<&'a TaskRecord>,
    status: &'static str,
    source: &'static str,
    note: String,
    quota: Option<&'a crate::quota::QuotaWait>,
    runs: Vec<&'a LiveStepRun>,
}

impl Row<'_> {
    fn reply(&self, step: &Step) -> Option<&ChatMessage> {
        if !step.confirmed {
            return None;
        }
        let id = step.reply.as_ref()?;
        let mut matches = self.session.messages.iter().filter(|m| &m.id == id);
        let m = matches.next()?;
        if step.agent == AgentKind::Gemini
            && step.gemini_body_sha256.as_ref() != Some(&digest(&m.content))
        {
            return None;
        }
        (matches.next().is_none()
            && m.task_id.as_deref() == Some(self.task)
            && !m.is_status
            && !m.is_queued
            && m.sender == ChatSender::from(step.agent))
        .then_some(m)
    }
    fn view(&self, cfg: &AppConfig, project: &str, detail: bool) -> Value {
        let summary = if self.status == "completed" {
            self.batch
                .and_then(|b| b.steps.iter().rev().find_map(|step| self.reply(step)))
                .map(|m| label(cfg, &m.content))
        } else {
            None
        };
        let session = self
            .session
            .mobile_title
            .as_deref()
            .map(|title| label(cfg, title))
            .unwrap_or_else(|| format!("会话 {}", &digest(&self.session.id)[..12]));
        let mut data = json!({
            "id":self.id,"task":label(cfg,self.task),"session":session,
            "project":label(cfg,project),"status":self.status,"source":self.source,"at":self.at,
            "note":self.note,"summary":summary,
            "quota":self.quota.map(|q|json!({"checking":q.checking,"reset":q.reset_at,"next":q.next_check_at})),
            "runs":self.runs.iter().map(|r|json!({"number":r.step_index,"agent":r.agent.display_name(),"seconds":r.elapsed_secs,"approval":r.pending_approval.is_some()})).collect::<Vec<_>>(),
            "delivery":self.batch.and_then(|b|b.delivery.as_ref()).map(String::as_str).or_else(||{
                if self.batch.is_some(){return None;}
                match self.record?.status {
                    TaskStatus::RetryingSend=>Some("retry"),TaskStatus::SendFailed=>Some("failed"),_=>None
                }
            })
        });
        if detail {
            data["batch"] = json!(self.batch.map(|b| &b.id));
            data["steps"] = json!(self
                .batch
                .map(|b| b
                    .steps
                    .iter()
                    .map(|s| json!({
                        "number":s.number,"agent":s.agent.display_name(),"review":s.review,
                        "done":s.reply.is_some(),
                        "model":s.model.as_ref().map(|m|label(cfg,m)),
                        "requested":s.requested.as_ref().map(|e|label(cfg,e)),
                        "mapped":s.mapped.as_ref().map(|e|label(cfg,e)),
                        "reported":s.reported.as_ref().map(|m|label(cfg,m))
                    }))
                    .collect::<Vec<_>>())
                .unwrap_or_default());
            data["actions"] = json!([]);
            if let (Some(b), Some(record)) = (self.batch, self.record) {
                if record.batches.last().is_some_and(|last| last.id == b.id) {
                    runner::mobile::describe(&mut data, record, self.session, cfg);
                }
            }
        }
        data
    }

    fn results(&self, cfg: &AppConfig, filter: &Filter) -> Option<Value> {
        let b = self.batch.filter(|b| b.id == filter.batch)?;
        let cursor = if filter.cursor.is_empty() {
            0
        } else {
            filter.cursor.parse::<usize>().ok()?
        };
        // ReviewNeeded may select DONE files from the same unverified text.
        let mut files = if !b.explicit_files
            && b.steps
                .iter()
                .any(|s| s.reply.is_some() && self.reply(s).is_none())
        {
            vec![]
        } else {
            b.files.clone()
        };
        let mut page = 0;
        let mut item = None;
        let mut missing = false;
        for s in &b.steps {
            let Some(m) = self.reply(s) else {
                missing |= s.reply.is_some() || self.status == "completed";
                continue;
            };
            for a in &m.attachments {
                let f = (a.file_name.clone(), a.size_bytes);
                if !files.contains(&f) {
                    files.push(f)
                }
            }
            let text = clean(cfg, &m.content);
            let mut chars = text.chars().peekable();
            while chars.peek().is_some() {
                let chunk: String = chars.by_ref().take(4096).collect();
                if page == cursor {
                    item = Some(
                        json!({"number":s.number,"agent":s.agent.display_name(),"text":chunk,
                        "verdict":s.review.then(||runner::extract_review_conclusion(&m.content))}),
                    );
                }
                page += 1;
            }
        }
        let mut names = Vec::new();
        for group in files.chunks(30) {
            if page == cursor {
                names=group.iter().map(|(name,size)| json!({"name":label(cfg,name.rsplit(['/', '\\']).next().unwrap_or_default()),"size":size})).collect();
            }
            page += 1;
        }
        if cursor >= page && cursor != 0 {
            return None;
        }
        Some(
            json!({"batch":b.id,"result":item,"files":names,"missing":missing || page==0,
            "next":(cursor+1<page).then(||(cursor+1).to_string())}),
        )
    }
}

fn rows<'a>(db: &'a PersistedState, queue: &'a [Waiting], live: &'a [LiveStepRun]) -> Vec<Row<'a>> {
    let mut out = Vec::new();
    for q in queue {
        let Some(session) = db.sessions.iter().find(|s| s.id == q.session) else {
            continue;
        };
        out.push(Row {
            id: key(&q.session, &q.trigger),
            session,
            at: q.at,
            task: q.task.as_deref().unwrap_or_default(),
            batch: None,
            record: None,
            status: if q.routing { "running" } else { "queued" },
            source: q.source,
            note: if q.routing {
                "正在选择执行步骤"
            } else {
                "等待会话空闲"
            }
            .into(),
            quota: None,
            runs: vec![],
        });
    }
    for r in &db.tasks {
        // A new email has a placeholder record before it obtains the session slot.
        if r.batches.is_empty()
            && r.status == TaskStatus::Pending
            && queue.iter().any(|q| {
                Some(&q.session) == r.session_id.as_ref() && q.task.as_ref() == Some(&r.task_id)
            })
        {
            continue;
        }
        for i in 0..r.batches.len().max(1) {
            let b = r.batches.get(i);
            // Task numbers can be reused after deletion. Never fall back to a different session.
            let sid = b.map(|b| &b.session).or(r.session_id.as_ref());
            let Some(session) = db.sessions.iter().find(|s| Some(&s.id) == sid) else {
                continue;
            };
            let latest = i + 1 >= r.batches.len();
            let runs: Vec<_> = live
                .iter()
                .filter(|l| latest && l.session_id == session.id && l.task_id == r.task_id)
                .collect();
            let mut quota = None;
            let mut note = String::new();
            let status = if let Some(outcome) = b.and_then(|b| b.outcome.as_deref()) {
                match outcome {
                    "partial" => {
                        note = "部分步骤失败".into();
                        "partial"
                    }
                    "failed" => "failed",
                    "rejected" => "rejected",
                    "interrupted" => "interrupted",
                    "completed" => "completed",
                    "suspended" if latest && b.unwrap().active => {
                        note = "等待插队任务结束后继续".into();
                        "paused"
                    }
                    _ => "unknown",
                }
            } else if !latest {
                "unknown"
            } else if b.is_some_and(|b| b.control.queued) && r.status == TaskStatus::Pending {
                note = "等待会话空闲".into();
                "queued"
            } else if !runs.is_empty() {
                "running"
            } else {
                match r.status {
                    TaskStatus::Paused => {
                        if let Some(p) = &r.paused_state {
                            quota = p.quota_wait.as_ref();
                            let n = p
                                .task
                                .steps
                                .get(p.failed_step_pos)
                                .map(|s| s.index)
                                .unwrap_or(p.failed_step_pos + 1);
                            note = format!(
                                "第 {n} 步 · {} · {}",
                                p.failed_agent.display_name(),
                                if quota.is_some() {
                                    "额度不足"
                                } else {
                                    match p.pause_reason {
                                        PauseReason::StepFailed
                                            if !p.completed_outputs.is_empty() =>
                                        {
                                            "部分步骤已完成，当前步骤失败，等待接手"
                                        }
                                        PauseReason::StepFailed => "步骤失败，等待接手",
                                        PauseReason::StepBoundary => "已暂停，继续时从本步开始",
                                        PauseReason::ManualStop => "已手动暂停自动恢复，可手动接手",
                                        PauseReason::RecoveryInterrupted => {
                                            "自动恢复执行期间退出，请先回桌面核实进度"
                                        }
                                        PauseReason::Unknown => "暂停原因待确认，请回桌面核实",
                                    }
                                }
                            );
                        }
                        if quota.is_some() {
                            "quota"
                        } else {
                            "paused"
                        }
                    }
                    TaskStatus::Interrupted => "interrupted",
                    TaskStatus::Completed if b.is_none() && r.mode == ExecutionMode::Parallel => {
                        "unknown"
                    }
                    TaskStatus::Completed => "completed",
                    TaskStatus::RetryingSend | TaskStatus::SendFailed => {
                        if r.pending_done
                            .as_ref()
                            .is_some_and(|p| p.final_status == Some(TaskStatus::Interrupted))
                        {
                            "interrupted"
                        } else {
                            "completed"
                        }
                    }
                    TaskStatus::Running if b.is_some_and(|b| b.active) => "running",
                    _ => "unknown",
                }
            };
            if status == "running" && b.is_some_and(|b| b.control.pause) {
                note = "已请求暂停，当前步仍在运行".into();
            }
            let at = b.map(|b| b.at).unwrap_or_else(|| {
                chrono::NaiveDateTime::parse_from_str(&r.created_at, "%Y-%m-%d %H:%M:%S")
                    .ok()
                    .and_then(|d| d.and_local_timezone(chrono::Local).earliest())
                    .map(|d| d.timestamp_millis())
                    .unwrap_or_default()
            });
            out.push(Row {
                id: b
                    .map(|b| b.id.clone())
                    .unwrap_or_else(|| key(&session.id, &format!("legacy:{}", r.task_id))),
                at,
                session,
                task: &r.task_id,
                batch: b,
                record: Some(r),
                status,
                note,
                quota,
                runs,
                source: match b {
                    Some(b) if b.control.phone() => "手机",
                    Some(b) if b.local => "本地",
                    Some(_) => "邮件",
                    None => "历史",
                },
            });
        }
    }
    out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
    out
}

pub(super) fn read(
    db: &PersistedState,
    queue: &[Waiting],
    live: &[LiveStepRun],
    cfg: &AppConfig,
    id: Option<&str>,
    results: bool,
    filter: &Filter,
) -> Option<Value> {
    let rows = rows(db, queue, live);
    let project = |s: &Session| {
        db.projects
            .iter()
            .find(|p| Some(&p.id) == s.project_id.as_ref())
            .map(|p| p.name.as_str())
            .unwrap_or("未分类")
    };
    if let Some(id) = id {
        let row = rows.iter().find(|r| r.id == id)?;
        return if results {
            row.results(cfg, filter)
        } else {
            Some(row.view(cfg, project(row.session), true))
        };
    }
    let active = rows
        .iter()
        .any(|r| matches!(r.status, "running" | "queued" | "quota"));
    let mut matches = rows.iter().filter(|r| {
        (filter.status.is_empty() || filter.status == r.status)
            && (filter.project.is_empty()
                || label(cfg, project(r.session)).contains(&filter.project))
            && (filter.task.is_empty()
                || label(cfg, r.task)
                    .to_lowercase()
                    .contains(&filter.task.to_lowercase()))
    });
    if !filter.cursor.is_empty() && !matches.any(|r| r.id == filter.cursor) {
        return None;
    }
    let items: Vec<_> = matches
        .by_ref()
        .take(30)
        .map(|r| r.view(cfg, project(r.session), false))
        .collect();
    let next = matches
        .next()
        .and_then(|_| items.last().map(|item| &item["id"]));
    Some(json!({"items":items,"next":next,"active":active}))
}
