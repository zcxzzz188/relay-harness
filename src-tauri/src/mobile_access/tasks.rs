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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) done_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mail_sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mail_title: Option<String>,
    pub(crate) local: bool,
    at: i64,
    steps: Vec<Step>,
    outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_note: Option<String>,
    delivery: Option<String>,
    #[serde(default)]
    pub(crate) explicit_files: bool,
    files: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    returns: Vec<ReturnFile>,
    #[serde(default)]
    pub(crate) phone_title: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acp_effort: Option<crate::agent::AcpEffort>,
    agent: AgentKind,
    review: bool,
    reply: Option<String>,
    // T245's "confirmed" also accepted progress messages. Never trust that field on reload.
    #[serde(default, rename = "final_reply_verified")]
    confirmed: bool,
    // Older Gemini confirmations could include progress mixed into the reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gemini_body_sha256: Option<String>,
}

impl Batch {
    // Only the reply that advanced this handle can identify a legacy thread.
    // A request alone may have fallen back to an unreported CLI default.
    pub(crate) fn native_models(&self, mode: ExecutionMode, session: &str, agent: AgentKind, reply: &str)
        -> Option<(Option<&str>, &str)>
    {
        if self.session != session || mode == ExecutionMode::Loop
            || (self.local && mode == ExecutionMode::Parallel && self.steps.len() == 1)
        {
            return None;
        }
        let step = self.steps.iter().find(|s| s.agent == agent && !s.review && s.reply.as_deref() == Some(reply))?;
        Some((step.model.as_deref(), step.reported.as_deref()?))
    }

    pub(crate) fn local_chat(session: &str, trigger: &str, task_id: &str, steps: &[TaskStep]) -> Self {
        Self::new(session, trigger, &format!("local:{task_id}"), steps, true)
    }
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
            done_message_id: None,
            mail_sender: None,
            mail_title: None,
            local,
            at: chrono::Utc::now().timestamp_millis(),
            active: true,
            steps: steps
                .iter()
                .map(|s| Step {
                    number: s.index,
                    model: s.model.clone(),
                    requested: Some(s.requested_effort().to_owned()),
                    mapped: s.effective_effort.clone(),
                    reported: None,
                    acp_effort: None,
                    agent: s.agent,
                    review: runner::is_review_step(s),
                    reply: None,
                    confirmed: false,
                    gemini_body_sha256: None,
                })
                .collect(),
            outcome: None,
            failure_note: None,
            delivery: None,
            explicit_files: false,
            files: vec![],
            returns: vec![],
            phone_title: None,
        }
    }
    pub(crate) fn owns(&self, session: Option<&str>, dispatch: &str) -> bool {
        session.is_none_or(|s| self.session == s) && self.dispatch == digest(dispatch)
    }
    pub(crate) fn has_returns(&self) -> bool {
        !self.returns.is_empty()
    }
    pub(crate) fn matches(&self, session: &str, task: &DispatchTask) -> bool {
        self.owns(Some(session), &task.email_id)
    }
    pub(crate) fn remember_files(&mut self, paths: impl Iterator<Item=String>) {
        self.returns = paths.enumerate().filter_map(|(i,path)| {
            ReturnFile::bind(&self.id, i, &path, self.files.get(i)?.1)
        }).collect();
    }
    pub(crate) fn set_files(&mut self, files: Vec<(String, u64)>) {
        self.explicit_files = true;
        self.files = files;
    }
    pub(crate) fn sync_mail(&mut self, task:&DispatchTask) {
        self.explicit_files=matches!(task.return_files,Some(ReturnFilesSpec::Explicit(_)));
        self.phone_title = Some(if task.description.trim().is_empty() {
            task.steps.first().map(|s| s.instruction.trim()).filter(|s| !s.is_empty())
                .or_else(|| task.dispatch_attachments.first().map(|a| a.original_name.as_str()))
                .unwrap_or("新对话").chars().take(20).collect()
        } else { task.description.clone() });
        let updated=Self::new(&self.session,"",&task.email_id,&task.steps,false);
        for step in updated.steps {
            if !self.steps.iter().any(|s|s.number==step.number){self.steps.push(step)}
        }
    }
    pub(crate) fn running(&self, sid:&str,task:&DispatchTask) -> bool {
        self.active && self.outcome.is_none() && self.matches(sid,task) && self.control.generation>0
    }
    pub(crate) fn suspended(&self, sid:&str,task:&DispatchTask) -> bool {
        self.matches(sid,task) && self.outcome.as_deref()==Some("suspended") && !self.control.pause
    }
    pub(crate) fn clear_suspension(&mut self) {
        self.outcome = None;
    }
    pub(crate) fn append_round(&mut self, steps: &[TaskStep]) {
        let more = Self::new(&self.session, "", "", steps, true);
        self.steps.extend(more.steps);
    }
    pub(crate) fn sync_steps(&mut self, task: &DispatchTask, start: usize,
        completed: &[crate::models::CompletedStepOutput]) {
        let start_index = task.steps.get(start).map(|s| s.index);
        for step in &mut self.steps {
            if completed.iter().any(|o| o.step_index == step.number) { continue; }
            if Some(step.number) == start_index
                || step.reply.is_none()
                || (step.review && task.mode != ExecutionMode::Parallel)
            {
                if let Some(s) = task
                    .steps
                    .iter()
                    .skip(start)
                    .find(|s| s.index == step.number)
                {
                    step.agent = s.agent;
                    step.model = s.model.clone();
                    step.requested = Some(s.requested_effort().to_owned());
                    step.mapped = s.effective_effort.clone();
                    step.reported = None;
                    step.acp_effort = None;
                    step.reply = None;
                    step.confirmed = false;
                    step.gemini_body_sha256 = None;
                }
            }
        }
    }
    pub fn resume(record: &mut TaskRecord, task: &DispatchTask, session: &str, start: usize) {
        if let Some(batch) = record
            .batches
            .last_mut()
            .filter(|b| b.session == session && b.dispatch == digest(&task.email_id))
        {
            batch.active = true;
            batch.control.serial = task.mode != ExecutionMode::Parallel && !batch.local;
            batch.control.step = task.steps.get(start).map(|s| s.index).unwrap_or_default();
            batch.control.generation += 1;
            batch.outcome = None;
            batch.failure_note = None;
            let completed = record.paused_state.as_ref().map(|p|p.completed_outputs.as_slice()).unwrap_or_default();
            batch.sync_steps(task, start, completed);
        }
    }
    pub fn finish(record: &mut TaskRecord, outcome: &str) {
        if let Some(b) = record.batches.last_mut() {
            b.control.pause = false;
            // Local quota retries may cover only one participant of a parallel run.
            let partial = record.mode != ExecutionMode::Loop && b.local
                && outcome == "completed" && b.steps.iter().any(|s| s.reply.is_none());
            let outcome = if partial { "partial" } else { outcome };
            b.outcome = Some(outcome.into());
            // A step error belongs to this dispatch only while its failed checkpoint
            // still identifies the same unfinished step. Never borrow the task log.
            b.failure_note = if matches!(outcome, "failed" | "partial") {
                record.paused_state.as_ref().filter(|p| {
                    matches!(p.pause_reason, PauseReason::StepFailed)
                        && p.task.task_id == record.task_id && b.matches(&p.session_id, &p.task)
                        && p.task.steps.get(p.failed_step_pos).is_some_and(|step|
                            b.steps.iter().any(|s| s.number == step.index && s.reply.is_none()))
                        && !p.failure_reason.trim().is_empty()
                }).map(|p| p.failure_reason.clone())
            } else { None };
        }
    }
    pub fn report(&mut self, step: usize, model: Option<String>, acp_effort: Option<crate::agent::AcpEffort>) {
        if let Some(s) = self.steps.iter_mut().find(|s| s.number == step) {
            s.reported = model;
            s.acp_effort = acp_effort;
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
            s.model = step.model.clone();
            s.requested = Some(step.requested_effort().to_owned());
            s.mapped = step.effective_effort.clone();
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
            if b.done_message_id.is_none() {
                b.done_message_id.clone_from(&pending.message_id);
            }
            b.delivery = Some(delivery.into());
            b.files = pending
                .attachments
                .iter()
                .map(|a| (a.file_name.clone(), a.size_bytes))
                .collect();
            if b.returns.is_empty() {
                b.remember_files(pending.attachments.iter().map(|a|a.file_path.clone()));
            }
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

// The phone can address only an indexed delivery, never supply a filesystem path.
#[derive(Clone,Debug,Serialize,Deserialize)]
pub(super) struct ReturnFile {
    index: usize,
    path: std::path::PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    key: String,
}
#[cfg(test)]
pub(crate) fn read_first_return(db: &PersistedState, batch: &Batch) -> Value {
    let key = &batch.returns[0].key;
    return_file(db, &batch.id, key).unwrap().read(key, 0).unwrap()
}
impl ReturnFile {
    fn bind(batch:&str,index:usize,path:&str,size:u64) -> Option<Self> {
        let path=std::path::Path::new(path).canonicalize().ok()?;
        let meta=path.metadata().ok()?;
        if !meta.is_file() || meta.len()!=size {return None}
        let modified=meta.modified().ok()?;
        let key=digest(format!("{batch}/{index}/{path:?}/{size}/{modified:?}"));
        Some(Self{index,path,size,modified,key})
    }
    pub(super) fn read(&self,key:&str,offset:u64)->Option<Value>{
        use std::io::{Read,Seek,SeekFrom};
        use base64::Engine;
        if key!=self.key || offset>self.size {return None}
        let path = self.path.canonicalize().ok()?;
        if path != self.path {
            // A stored canonical path may predate the attachment root junction.
            // Only the root may change, never the path beneath it.
            let root = crate::config::legacy_attachments_dir();
            let saved = self.path.to_str()?;
            let relative = std::path::Path::new(saved.strip_prefix(r"\\?\").unwrap_or(saved))
                .strip_prefix(&root).ok()?;
            if path != root.canonicalize().ok()?.join(relative) { return None }
        }
        let mut f=std::fs::File::open(path).ok()?;
        let unchanged=|f:&std::fs::File| f.metadata().is_ok_and(|m|m.is_file() && m.len()==self.size && m.modified().ok()==Some(self.modified));
        if !unchanged(&f){return None}
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut bytes=vec![0;(self.size-offset).min(360*1024) as usize];
        f.read_exact(&mut bytes).ok()?;
        if !unchanged(&f){return None}
        Some(json!({"key":key,"total":self.size,"offset":offset,"chunk":base64::engine::general_purpose::STANDARD.encode(bytes)}))
    }
}
pub(super) fn return_file(db:&PersistedState,id:&str,key:&str)->Option<ReturnFile>{
    let rows=rows(db,&[],&[]);
    let row=rows.iter().find(|r|r.id==id)?;
    row.files(row.batch?).into_iter().find_map(|(_,_,f)|f.filter(|f|f.key==key))
}

#[test]
#[ignore = "requires an existing attachment root junction and archived returns"]
fn read_migrated_attachments_and_returns() {
    use crate::{config, runner::validate_attachment_path};
    let db: PersistedState = serde_json::from_slice(&std::fs::read(config::state_path()).unwrap()).unwrap();
    let root = config::legacy_attachments_dir();
    let mut opened = 0;
    let mut prefixed = 0;
    for session in &db.sessions {
        for a in session.messages.iter().flat_map(|m| &m.attachments) {
            let raw = a.file_path.strip_prefix(r"\\?\").unwrap_or(&a.file_path);
            if !std::path::Path::new(raw).starts_with(root.join(&session.id)) || !std::path::Path::new(raw).is_file() {
                continue;
            }
            let path = validate_attachment_path(&a.file_path).unwrap();
            assert!(config::contains_attachment(&path, Some(&session.id)));
            let bound = ReturnFile::bind("test", 0, &a.file_path, path.metadata().unwrap().len()).unwrap();
            bound.read(&bound.key, 0).unwrap();
            opened += 1;
            prefixed += usize::from(raw != a.file_path);
        }
    }
    let mut archives = 0;
    for batch in db.tasks.iter().flat_map(|t| &t.batches) {
        for f in &batch.returns {
            let raw = f.path.to_str().unwrap();
            if !std::path::Path::new(raw.strip_prefix(r"\\?\").unwrap_or(raw))
                .starts_with(root.join(&batch.session).join("returns")) { continue }
            let path = validate_attachment_path(raw).unwrap();
            let result = return_file(&db, &batch.id, &f.key).unwrap().read(&f.key, 0).unwrap();
            assert_eq!(result["total"], f.size);
            println!("mobile return {raw} -> {} bytes={}", path.display(), f.size);
            archives += 1;
        }
    }
    println!("readable session attachments={opened} prefixed={prefixed} returns={archives}");
    assert!(opened > 0 && archives > 0);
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

// Collaboration already decided from the final reply in the same save as the message.
// Historical dispatches only have the legacy review text.
fn review_verdict(message: &ChatMessage) -> &str {
    message.turn_meta.as_ref().and_then(|m| m.review.as_ref())
        .map(|r| r.verdict.as_str())
        .unwrap_or_else(|| runner::extract_review_conclusion(&message.content))
}

impl Row<'_> {
    fn batch_messages(&self) -> &[ChatMessage] {
        let Some(b) = self.batch else { return &[] };
        let messages = &self.session.messages;
        let Some(start) = messages.iter().rposition(|m| key(&b.session, &m.id) == b.id) else {
            return &[];
        };
        let next = self.record.and_then(|r| r.batches.iter().skip_while(|other| other.id != b.id)
            .skip(1).find(|other| other.session == b.session));
        let tail = &messages[start + 1..];
        let end = next.map_or(tail.len(), |next| tail.iter()
            .position(|m| key(&b.session, &m.id) == next.id).unwrap_or(0));
        &tail[..end]
    }

    fn failed_message(&self) -> Option<&ChatMessage> {
        let b = self.batch?;
        self.batch_messages().iter().rev().find(|m| {
            m.task_id.as_deref() == Some(self.task) && m.sender != ChatSender::Me && !m.is_queued
                && !b.steps.iter().any(|s| s.reply.as_ref() == Some(&m.id))
                && m.turn_meta.as_ref().is_some_and(|meta|
                    !meta.superseded && meta.status.as_deref() == Some("failed"))
        })
    }

    fn notification_message(&self, kind: &str) -> Option<String> {
        let messages = &self.session.messages;
        let Some(b) = self.batch else {
            return messages.iter().rev().find(|m| m.task_id.as_deref() == Some(self.task)).map(|m| m.id.clone());
        };
        if kind == "completed" {
            if self.record.is_some_and(|r| r.loop_state.is_some() && r.batches.last().is_some_and(|last| last.id == b.id)) {
                return self.batch_messages().iter().rev()
                    .find(|m| m.task_id.as_deref() == Some(self.task) && !m.is_status &&
                        m.turn_meta.as_ref().is_some_and(|meta| !meta.superseded && meta.review.is_some()))
                    .or_else(|| self.batch_messages().iter().rev()
                        .find(|m| m.task_id.as_deref() == Some(self.task) && m.is_status))
                    .map(|m| m.id.clone());
            }
            if let Some(review) = b.steps.iter().rev().find(|s| s.review).and_then(|s| s.reply.clone()) {
                return Some(review);
            }
        }
        let reply = b.steps.iter().rev().find_map(|s| s.reply.clone());
        let trigger = || messages.iter().rposition(|m| key(&self.session.id, &m.id) == b.id);
        if matches!(kind, "failed" | "partial" | "interrupted") {
            if kind != "interrupted" {
                if let Some(m) = self.failed_message() {
                    return Some(m.id.clone());
                }
            }
            // A failed step has no verified reply. Only look within this dispatch.
            if let Some(start) = trigger() {
                if let Some(m) = self.batch_messages().iter().rev().find(|m| {
                    m.task_id.as_deref() == Some(self.task) && m.sender != ChatSender::Me &&
                        !m.is_queued && !b.steps.iter().any(|s| s.reply.as_ref() == Some(&m.id))
                }) {
                    return Some(m.id.clone());
                }
                return reply.or_else(|| Some(messages[start].id.clone()));
            }
        }
        reply.or_else(|| trigger().map(|i| messages[i].id.clone()))
    }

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
    fn completed_review(&self) -> Option<&crate::models::ReviewOutcome> {
        if self.status != "completed" { return None; }
        let step = self.batch?.steps.iter().rev().find(|s| s.review)?;
        self.reply(step)?.turn_meta.as_ref()?.completed_review()
    }

    fn view(&self, cfg: &AppConfig, project: &str, detail: bool) -> Value {
        let review = self.completed_review();
        let summary = if let Some(result) = review {
            Some(label(cfg, &result.reason))
        } else if let Some(r) = self.record.filter(|r| r.loop_state.is_some() && self.status == "completed") {
            Some(label(cfg, &r.current_step))
        } else if self.status == "completed" {
            self.batch
                .and_then(|b| b.steps.iter().rev().find_map(|step| self.reply(step)))
                .map(|m| label(cfg, &m.content))
        } else {
            None
        };
        let session = if self.session.mobile_title.is_none()
            && runner::conversation_title(&self.session.title, self.session, self.record) == self.session.title {
            // The old task-list API has no safe, pre-shortening source for a legacy custom title.
            format!("会话 {}", &digest(&self.session.id)[..12])
        } else {
            label(cfg, &runner::mobile_conversation_title(cfg, self.session, self.record))
        };
        let mut data = json!({
            "id":self.id,"task":label(cfg,self.task),"session":session,"session_id":self.session.id,
            "project":label(cfg,project),"status":self.status,"source":self.source,"at":self.at,
            "note":clean(cfg,&self.note),"summary":summary,"review_status":review.map(|r| r.completion_label()),
            "title":self.batch.and_then(|b|b.phone_title.as_ref()).map(|v|label(cfg,v)),
            "mode":self.record.map(|r|r.mode.as_zh()),
            "progress":self.batch.map(|b|(b.steps.iter().filter(|s|s.reply.is_some()).count(),b.steps.len())) ,
            "quota":self.quota.map(|q|json!({"checking":q.checking,"reset":q.reset_at,"next":q.next_check_at})),
            "runs":self.runs.iter().map(|r|json!({"number":r.step_index,"agent":r.agent.display_name(),"seconds":r.elapsed_secs,"approval":r.pending_approval.is_some(),
                "model":r.model.as_ref().map(|m|label(cfg,m)), "effort":r.effort.as_ref().map(|e|label(cfg,e)),
                "events":detail.then(|| r.events.iter().rev().take(24 / self.runs.len().max(1) + 1)
                    .map(|e|json!({"status":e.status,"title":if e.kind==ProcessEventKind::Thinking {"正在分析".into()} else {label(cfg,&e.title)},
                        "at":label(cfg,&e.timestamp),"duration":e.duration_ms})).collect::<Vec<_>>())
            })).collect::<Vec<_>>(),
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
                        "reported":s.reported.as_ref().map(|m|label(cfg,m)),
                        "acp_effort":s.acp_effort.as_ref().map(|e| json!({
                            "sent":e.sent.as_ref().map(|v|label(cfg,v)),
                            "reported":e.reported.as_ref().map(|v|label(cfg,v))
                        }))
                    }))
                    .collect::<Vec<_>>())
                .unwrap_or_default());
            data["actions"] = json!([]);
            if let (Some(b), Some(record)) = (self.batch, self.record) {
                if record.batches.last().is_some_and(|last| last.id == b.id) {
                    runner::mobile::describe(&mut data, record, self.session, cfg);
                    let actions=data["actions"].as_array_mut().unwrap();
                    if self.status=="running" && !self.runs.is_empty() {
                        actions.push(json!("interrupt"));
                        data["live_key"]=json!(runner::mobile::live_key(self.runs.iter().copied()));
                    }
                }
            }
        }
        data
    }

    fn files(&self,b:&Batch)->Vec<(String,u64,Option<ReturnFile>)>{
        let mut files=vec![];
        if b.explicit_files || !b.steps.iter().any(|s|s.reply.is_some() && self.reply(s).is_none()){
            for (i,(name,size)) in b.files.iter().enumerate(){
                files.push((name.clone(),*size,b.returns.iter().find(|f|f.index==i).cloned()));
            }
        }
        for m in b.steps.iter().filter_map(|s|self.reply(s)){
            for a in &m.attachments {
                if files.iter().any(|(name,size,_)|name==&a.file_name && *size==a.size_bytes){continue}
                let bound=ReturnFile::bind(&b.id,files.len(),&a.file_path,a.size_bytes)
                    .filter(|f|crate::config::contains_attachment(&f.path, Some(&self.session.id)));
                files.push((a.file_name.clone(),a.size_bytes,bound));
            }
        }
        files
    }

    fn results(&self, cfg: &AppConfig, filter: &Filter) -> Option<Value> {
        let b = self.batch.filter(|b| b.id == filter.batch)?;
        let cursor = if filter.cursor.is_empty() {
            0
        } else {
            filter.cursor.parse::<usize>().ok()?
        };
        // ReviewNeeded may select DONE files from the same unverified text.
        let files = self.files(b);
        let mut page = 0;
        let mut item = None;
        let mut missing = false;
        for s in &b.steps {
            let Some(m) = self.reply(s) else {
                missing |= s.reply.is_some() || self.status == "completed";
                continue;
            };
            let text = clean(cfg, &m.content);
            let mut chars = text.chars().peekable();
            while chars.peek().is_some() {
                let chunk: String = chars.by_ref().take(4096).collect();
                if page == cursor {
                    item = Some(
                        json!({"number":s.number,"agent":s.agent.display_name(),"text":chunk,
                        "verdict":s.review.then(||review_verdict(m))}),
                    );
                }
                page += 1;
            }
        }
        let mut names = Vec::new();
        for group in files.chunks(30) {
            if page == cursor {
                names=group.iter().map(|(name,size,file)| {
                    let mut item=json!({"name":label(cfg,name.rsplit(['/', '\\']).next().unwrap_or_default()),"size":size});
                    if let Some(f)=file {item["key"]=json!(f.key)}
                    item
                }).collect();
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
    for n in &db.mail_notices {
        if let Some(session)=db.sessions.iter().find(|s|s.id==n.session_id) {
            out.push(Row {
                id:n.id.clone(),at:n.updated_at_ms,session,task:&n.task_label,
                batch:None,record:None,status:"rejected",source:"邮件",note:n.summary.clone(),quota:None,runs:vec![],
            });
        }
    }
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
                                    "额度耗尽"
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
                                        PauseReason::PendingNextRound => "等待确认下一轮",
                                        PauseReason::UnclearVerdict => "审查结论未明确",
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

#[derive(Serialize)]
pub(crate) struct TaskAlert {
    #[serde(skip)]
    updated: String,
    title: String,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pause: Option<PauseTarget>,
    pub id: String,
    pub kind: &'static str,
    pub token: String,
    session: String,
    task: String,
    message: Option<String>,
    request: Option<String>,
}

// Match the execution metadata stripped by cleanReply before taking a preview.
static REPLY_FIELD: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"^(?:(?:本次(?:会话)?)?实际(?:执行)?模型(?:(?:与|及|和|、)?(?:实际)?(?:生效)?(?:推理)?(?:档位|强度))?",
        r"|实际(?:生效)?(?:推理)?(?:档位|强度)|独立性待核实|本次审查回报模型)(?:[：:（]|均为|为执行端未提供|$)"
    )).unwrap()
});

fn reply_summary(text: &str) -> &str {
    text.lines().find_map(|line| {
        let line = line.trim().trim_start_matches(['#', '*', '>', '•', '-', ' '])
            .trim_end_matches(['*', '：', ':', ' ']);
        if line.starts_with("```") || line.starts_with("~~~")
            || matches!(line, "" | "提示词要求的" | "任务完成" | "已完成" | "执行结果" | "结果"
                | "执行信息" | "执行端信息" | "模型与推理强度")
            || REPLY_FIELD.is_match(&line.replace("**", "")) {
            return None;
        }
        Some(line)
    }).unwrap_or_default()
}

// Use the same batch identity and outcome rules as the phone detail page.
fn notification_body(cfg: &AppConfig, row: &Row<'_>, kind: &str) -> String {
    let reason = |s: &str| {
        let value = clean(cfg, s);
        let value = value.trim().trim_start_matches(&format!("[{}] ", row.task));
        let value = value.replace(&format!("任务 {} ", row.task), "任务")
            .replace(&format!("任务 {}（", row.task), "任务（")
            .replace(&format!("会话「{} ", row.task), "会话「")
            .replace(&format!("会话「{}」", row.task), "该对话");
        value.lines().next().unwrap_or_default().chars().take(60).collect::<String>()
    };
    match kind {
        "completed" => {
            let summary = |m: &ChatMessage| {
                let clean_text = clean(cfg, &m.content);
                reason(reply_summary(&clean_text))
            };
            let steps = row.batch.map(|b| b.steps.as_slice()).unwrap_or_default();
            let last = |review| steps.iter().rev().filter(|s| s.review == review)
                .find_map(|s| row.reply(s));
            let execution = last(false).map(summary).filter(|s| !s.is_empty());
            let decision = |verdict: &str, why: &str| {
                let detail = if verdict == "通过" {
                    execution.clone().unwrap_or_else(|| reason(why))
                } else {
                    reason(why)
                };
                if detail.is_empty() || detail == "未提供结构化理由" {
                    format!("审查{verdict}，点按查看答复。")
                } else {
                    format!("审查{verdict}，{detail}")
                }
            };
            if let Some(r) = row.record.filter(|r| r.loop_state.is_some() && r.batches.last().is_some_and(|b| b.id == row.id)) {
                let messages = row.batch_messages();
                if let Some(review) = messages.iter().rev().filter(|m| m.task_id.as_deref() == Some(row.task))
                    .filter_map(|m| m.turn_meta.as_ref()).filter(|meta| !meta.superseded)
                    .find_map(|meta| meta.review.as_ref()) {
                    return decision(&review.verdict, &review.reason);
                }
                return reason(&r.current_step);
            }
            if let Some(step) = steps.iter().rev().find(|s| s.review) {
                if let Some(reply) = row.reply(step) {
                    if let Some(review) = reply.turn_meta.as_ref().and_then(|m| m.review.as_ref()) {
                        return decision(&review.verdict, &review.reason);
                    }
                    let review = runner::extract_review_verdict_details(&reply.content);
                    if review.verdict != "未明确" {
                        return decision(review.verdict, &review.reason);
                    }
                }
                return "已完成，审查结论未明确，请核对答复。".into();
            }
            execution.unwrap_or_else(|| "已完成，点按查看答复。".into())
        }
        "approval" => "需要你的确认，请查看操作并选择批准或拒绝。".into(),
        "takeover" => {
            let paused = row.record.filter(|r| runner::mobile::pause_target(r, row.session)
                .is_some_and(|target| row.batch.is_none_or(|b| b.id == target.batch)))
                .and_then(|r| r.paused_state.as_ref())
                .filter(|p| row.batch.is_none_or(|b| b.matches(&p.session_id, &p.task)));
            let step = paused.and_then(|p| p.task.steps.get(p.failed_step_pos))
                .map(|s| format!("步骤 {}（{}）", s.index, s.agent.display_name())).unwrap_or_default();
            if paused.is_some_and(|p| p.quota_wait.is_some()) {
                return format!("{step}额度耗尽，恢复后自动继续。可打开对话点“接手”更换成员。");
            }
            if paused.is_some_and(|p| p.task.mode == ExecutionMode::Collab && matches!(p.pause_reason, PauseReason::StepBoundary)) {
                if let Some(review) = row.batch.and_then(|b| b.steps.iter().find(|s| s.review))
                    .and_then(|s| row.reply(s)).and_then(|m| m.turn_meta.as_ref()?.review.as_ref()) {
                    return format!("审查{}，{}。已暂停，请打开对话接手。", review.verdict, reason(&review.reason));
                }
            }
            if paused.is_some_and(|p| matches!(p.pause_reason, PauseReason::PendingNextRound)) {
                return "已暂停，请确认是否继续下一轮。".into();
            }
            let why = paused.map(|p| match p.pause_reason {
                PauseReason::ManualStop => "已手动停止等待".to_owned(),
                PauseReason::StepBoundary => "已按请求暂停执行".to_owned(),
                PauseReason::UnclearVerdict => "审查结论未明确，请核对答复".to_owned(),
                PauseReason::RecoveryInterrupted => "自动恢复中断，请先回电脑核实进度".to_owned(),
                _ => reason(&p.failure_reason),
            }).filter(|s| !s.is_empty())
                .unwrap_or_default();
            let action = if paused.is_some_and(|p| p.task.mode == ExecutionMode::Loop) { "继续" } else { "接手" };
            let why = if why.is_empty() { "进度待核实" } else { &why };
            format!("请打开对话点“{action}”。{step}已暂停，{why}。")
        }
        "delivery" => "结果回信失败，请检查邮箱设置和日志。".into(),
        "interrupted" => "已停止，已完成的操作保留。点按查看进度。".into(),
        "failed" | "partial" => {
            let why = row.batch.and_then(|b| b.failure_note.as_deref())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| row.failed_message().map(|m| m.content.as_str()))
                .map(reason).filter(|s| !s.is_empty()).unwrap_or_else(|| "原因未提供".into());
            if kind == "partial" { format!("部分步骤失败（{why}），请查看结果和日志。") }
            else { format!("执行失败（{why}），请查看对话和日志。") }
        }
        "rejected" => "尚未执行，请查看待补内容并补充信息。".into(),
        _ => "执行失败，请查看失败原因和日志。".into(),
    }
}

pub(crate) fn task_alerts(state: &SharedInner, limit: usize) -> Vec<TaskAlert> {
    let db = state.notice_view();
    let mut items = rows(&db, &[], &state.live_runs);
    items.sort_by_key(|r| {
        let latest = r.record.is_some_and(|t| t.batches.last().is_none_or(|b| b.id == r.id));
        let pending = (r.record.is_none() && r.status=="rejected") || r.runs.iter().any(|l| l.pending_approval.is_some())
            || matches!(r.status, "paused" | "quota") && r.batch.is_none_or(|b| b.outcome.is_none());
        std::cmp::Reverse((pending, latest, r.record.map(|t| &t.updated_at), r.at))
    });
    items.into_iter().filter_map(|r| {
        let title = runner::mobile_conversation_title(&state.config, r.session, r.record);
        if r.record.is_none() {
            let n=db.mail_notices.iter().find(|n| n.id==r.id)?;
            return Some(TaskAlert {updated: r.session.updated_at.clone(),title,body:notification_body(&state.config,&r,"rejected"),pause:None,id:r.id,kind:"rejected",token:n.token.clone(),session:n.session_id.clone(),
                task:label(&state.config,&n.task_label),message:Some(n.message_id.clone()),request:None});
        }
        let record = r.record?;
        let approval = r.runs.iter().filter_map(|l| l.pending_approval.as_ref()).next();
        let kind = if approval.is_some() {
            "approval"
        } else if r.batch.is_some_and(|b| b.delivery.as_deref() == Some("failed"))
            || (r.batch.is_none() && record.status == TaskStatus::SendFailed) {
            "delivery"
        } else {
            match r.status {
                "completed" | "partial" | "failed" | "rejected" | "interrupted" => r.status,
                "paused" | "quota" if r.batch.is_none_or(|b| b.outcome.is_none()) => "takeover",
                _ => return None,
            }
        };
        let generation = r.batch.map(|b| b.control.generation).or(record.legacy_generation).unwrap_or(0);
        let token = approval.map(|p| digest(&p.request_id)[..16].to_string())
            .unwrap_or_else(|| generation.to_string());
        let message = if matches!(kind, "takeover" | "approval") { None } else { r.notification_message(kind) };
        let pause = (kind == "takeover").then(|| runner::mobile::pause_target(record, r.session)).flatten();
        Some(TaskAlert {
            updated: record.updated_at.clone(),
            title, body: notification_body(&state.config, &r, kind), pause,
            id: r.id, kind, token, session: r.session.id.clone(), task: r.task.into(),
            message, request: approval.map(|p| p.request_id.clone()),
        })
    }).take(limit).collect()
}

// Old clicks carry the batch id, not the conversation id. A running batch can
// disappear from task_alerts without its conversation having been deleted.
pub(crate) fn lookup_task_alert(state: &SharedInner, id: &str, rejected_message: Option<&str>) -> Value {
    if let Some(alert) = task_alerts(state, usize::MAX).into_iter().find(|a| a.id == id) {
        return json!(alert);
    }
    let db = state.notice_view();
    let owner = db.tasks.iter().find_map(|task| {
        if task.batches.is_empty() {
            let sid = task.session_id.as_deref()?;
            return (key(sid, &format!("legacy:{}", task.task_id)) == id).then_some(sid);
        }
        task.batches.iter().find(|b| b.id == id).map(|b| b.session.as_str())
    });
    let deleted = match owner {
        Some(sid) => !db.sessions.iter().any(|s| s.id == sid),
        // Settling a mail notice removes its row but keeps the original message.
        None => rejected_message.is_some_and(|message| !message.is_empty()
            && !db.sessions.iter().any(|s| s.messages.iter().any(|m| m.id == message))),
    };
    if deleted { json!({"deleted": true}) } else { Value::Null }
}

pub(super) fn with_alerts(mut meta: crate::mobile_protocol::DesktopMeta, source: &Weak<Mutex<SharedInner>>)
    -> crate::mobile_protocol::DesktopMeta {
    // A busy writer must not block the relay or appear to clear the inbox.
    let Some(source) = source.upgrade() else { return meta };
    let Ok(state) = source.try_lock() else { return meta };
    let mut alerts = task_alerts(&state, 64);
    drop(state);
    meta.alerts = Some(alerts.iter().map(|a| (a.id.clone(), a.kind.into(), a.token.clone())).collect());
    if !meta.permissions.iter().any(|p| p == "view") { return meta; }
    // Preserve the pending-first inbox, but spend the limited metadata bytes
    // on new events first. Old pauses must not crowd out today's answer.
    alerts.sort_by(|a,b| b.updated.cmp(&a.updated));
    let targets = meta.protocol_minor >= 1 && meta.features.iter().any(|f| f == "alert_targets");
    for alert in alerts {
        if targets {
            use crate::mobile_protocol::AlertTargetMeta;
            let target = if let Some(p) = &alert.pause {
                AlertTargetMeta {
                    batch: Some(p.batch.clone()), step: Some(p.step), revision: Some(p.revision.clone()),
                    ..Default::default()
                }
            } else if alert.request.is_some() || alert.message.is_some() {
                AlertTargetMeta { request: alert.request.clone(), message: alert.message.clone(), ..Default::default() }
            } else { continue };
            meta.alert_targets.insert(alert.id.clone(), target);
            if serde_json::to_vec(&meta).map_or(true, |wire| wire.len() > 8192) {
                meta.alert_targets.remove(&alert.id);
                break;
            }
        }
        meta.alert_titles.insert(alert.id.clone(), alert.title.chars().take(48).collect());
        meta.alert_bodies.insert(alert.id.clone(), alert.body);
        if serde_json::to_vec(&meta).map_or(true, |wire| wire.len() > 8192) {
            meta.alert_bodies.remove(&alert.id);
            if serde_json::to_vec(&meta).map_or(true, |wire| wire.len() > 8192) {
                meta.alert_titles.remove(&alert.id);
            }
            break;
        }
    }
    meta
}

#[cfg(test)]
fn phone_alerts(source: &Weak<Mutex<SharedInner>>) -> Option<Vec<(String,String,String)>> {
    with_alerts(crate::mobile_protocol::DesktopMeta {
        alerts: None, alert_titles: Default::default(), alert_bodies: Default::default(), alert_targets: Default::default(),
        desktop_version: "test".into(), protocol_major: 1, protocol_minor: 0, instance_id: "test".into(),
        receipt_scope: None, permissions: vec!["view".into()], features: vec![],
    }, source).alerts
}

fn detail_view(db: &PersistedState, cfg: &AppConfig, row: &Row<'_>, project: &str) -> Value {
    let mut item = row.view(cfg, project, true);
    if let Some(record) = row
        .record
        .filter(|r| r.batches.last().is_some_and(|b| b.id == row.id))
    {
        let can_dispatch = item["allowed"]
            .as_array()
            .is_some_and(|agents| !agents.is_empty());
        if let Some(actions) = item["actions"].as_array_mut() {
            match runner::mobile::validate_target(db, row.session, record) {
                Ok(_) if can_dispatch => {
                    actions.push(json!("message"));
                    if row.status == "running" && !row.runs.is_empty() {
                        actions.push(json!("correct"));
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    actions.retain(|v| v == "interrupt");
                    // A directory check while reading an old batch is not its pause reason.
                    if record.current_step == error || row.status == "queued" {
                        item["note"] = json!(clean(cfg, &error));
                    } else if item["note"] == "" {
                        item["note"] = json!("项目不可用，请回桌面核实项目绑定。");
                    }
                }
            }
        }
    }
    item
}

pub(crate) fn task_logs(state: &SharedInner, batch: &str) -> Result<Vec<String>, String> {
    let record = state.persisted.tasks.iter().find(|r| r.batches.iter().any(|b| b.id == batch)
        || r.batches.is_empty() && r.session_id.as_ref().is_some_and(|s| key(s, &format!("legacy:{}", r.task_id)) == batch))
        .ok_or("任务不存在")?;
    Ok(record.logs.iter().map(|line| clean(&state.config, line)).collect())
}

pub(crate) fn session_batches(state: &SharedInner, session_id: &str, control: bool) -> Vec<Value> {
    session_batch_views(state, session_id, control, detail_view)
}

pub(crate) fn desktop_session_batches(state: &SharedInner, session_id: &str) -> Vec<Value> {
    // Local conversation controls do not use the remote dispatch directory policy.
    session_batch_views(state, session_id, true, |_, cfg, row, project| row.view(cfg, project, true))
}

fn session_batch_views(
    state: &SharedInner, session_id: &str, control: bool,
    view: impl Fn(&PersistedState, &AppConfig, &Row<'_>, &str) -> Value,
) -> Vec<Value> {
    let db = state.notice_view();
    let rows = rows(&db, &state.mobile_queue, &state.live_runs);
    let project = |s: &Session| {
        db.projects
            .iter()
            .find(|p| Some(&p.id) == s.project_id.as_ref())
            .map(|p| p.name.as_str())
            .unwrap_or("未分类")
    };
    rows.into_iter()
        .filter(|r| r.session.id == session_id)
        .map(|r| {
            let mut item = view(&db, &state.config, &r, project(r.session));
            if r.batch.is_none() && r.record.is_some() { item["batch"] = json!(r.id); }
            if control {
                runner::mobile::show_approvals(state, &r.id, &mut item);
            }
            item
        })
        .collect()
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
            Some(detail_view(db, cfg, row, project(row.session)))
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
