//! In-memory correspondence. Only durable transitions consume message IDs.
use super::staging::Staging;
use super::*;
use crate::models::{EmailTakeover, MailNotice, MailNoticeKind, MessageSendMode};
use dispatch_fallback::{
    ids, Draft, Interpretation, MailBusinessAction as Action, MailDispatchCoordinator,
    MailExecutionRequest, Outcome, SemanticMode, Slot,
};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub(super) struct Pending {
    draft: Draft,
    submission_token: Option<String>,
}
#[derive(Clone)]
pub(super) struct BlockedMail {
    pub(super) bound_chain_key: String,
    pub(super) mail: mail::FailedDispatchEmail,
}
impl PersistedState {
    fn settle_chain(&mut self, chain: &[String], receipt: &str) {
        for n in self
            .mail_notices
            .iter()
            .filter(|n| chain.contains(&n.chain_key))
        {
            if let Some(session) = self.sessions.iter_mut().find(|s| s.id == n.session_id) {
                let now = now_str();
                session.updated_at = now.clone();
                session.messages.push(ChatMessage {
                    id: next_message_id(),
                    sender: ChatSender::Muse,
                    content: format!("{} · {receipt}", n.task_label),
                    timestamp: now,
                    task_id: None,
                    attachments: vec![],
                    is_status: true,
                    process_events: vec![],
                    process_duration_secs: None,
                    is_queued: false,
                    turn_meta: None,
                });
            }
        }
        self.settled_note_chains
            .retain(|_, key| !chain.contains(key));
        self.mail_notices.retain(|n| !chain.contains(&n.chain_key));
    }
}
impl SharedInner {
    #[cfg(test)]
    pub(super) fn retry_pending(&self, key: &str) -> bool {
        self.pending_mail.iter().any(|p| {
            p.draft.chain_key == key
                && p.submission_token.is_none()
                && p.draft.pending_slot == Some(Slot::Retry)
        })
    }
    pub(super) fn filter(&self) -> mail::PollFilter {
        mail::PollFilter {
            processed: self.persisted.processed_email_ids.clone(),
            failed: self.reported_failed_email_ids.clone(),
            technical: self.suppressed_technical_email_ids.clone(),
            in_flight: self.in_flight_email_ids.clone(),
        }
    }
    pub(super) fn aliases(
        &mut self,
        aliases: Vec<(String, String)>,
        mut seen: Vec<String>,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut cancelled = vec![];
        let mut notes = HashMap::new();
        for (mid, key) in aliases {
            if self.persisted.processed_email_ids.contains(&mid) || seen.contains(&mid) {
                if self.persisted.cancelled_email_ids.contains(&mid) {
                    cancelled.push(key.clone())
                }
                if let Some(chain) = self.persisted.settled_note_chains.get(&mid) {
                    notes.insert(key.clone(), chain.clone());
                }
                seen.push(key);
            } else if self.suppressed_technical_email_ids.contains(&mid) {
                if let Some(b) = self
                    .blocked_mails
                    .iter_mut()
                    .find(|b| b.mail.email_id == mid)
                {
                    if !b.mail.supplemented_ids.contains(&key) {
                        b.mail.supplemented_ids.push(key.clone());
                    }
                }
                self.suppressed_technical_email_ids.insert(key);
            } else {
                let set = if self.in_flight_email_ids.contains(&mid) {
                    &mut self.in_flight_email_ids
                } else if self.reported_failed_email_ids.contains(&mid) {
                    &mut self.reported_failed_email_ids
                } else {
                    continue;
                };
                set.insert(key.clone());
                if let Some(p) = self
                    .pending_mail
                    .iter_mut()
                    .find(|p| p.draft.request.chain_seen_ids.contains(&mid))
                {
                    p.draft.request.chain_seen_ids.push(key);
                }
            }
        }
        self.record_seen_ids(seen, cancelled, notes, save)
    }
    fn record_seen_ids(
        &mut self,
        seen: Vec<String>,
        cancel: Vec<String>,
        notes: HashMap<String, String>,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        if seen.is_empty() {
            return Ok(());
        }
        let mut db = self.persisted.clone();
        db.processed_email_ids.extend(seen);
        db.settle_chain(&cancel, "已取消");
        db.cancelled_email_ids.extend(cancel);
        db.settled_note_chains.extend(notes);
        save(&db)?;
        self.persisted = db;
        Ok(())
    }
    fn active(&self, key: &str) -> Option<&Pending> {
        self.pending_mail.iter().find(|p| {
            p.draft.chain_key == key
                && !self.persisted.processed_email_ids.contains(key)
                && !self.persisted.cancelled_email_ids.contains(key)
        })
    }
    // A chain exists from the first technical failure, even before it has a Draft.
    fn previous_key(&self, m: &mail::FailedDispatchEmail) -> Option<&str> {
        let same_sender = |s: &str| !m.sender.is_empty() && m.sender.eq_ignore_ascii_case(s);
        let live = |p: &Pending| {
            same_sender(&p.draft.source.sender)
                && !self
                    .persisted
                    .processed_email_ids
                    .contains(&p.draft.chain_key)
                && !self
                    .persisted
                    .cancelled_email_ids
                    .contains(&p.draft.chain_key)
        };
        for id in &m.references {
            if self.persisted.processed_email_ids.contains(id)
                || self.persisted.cancelled_email_ids.contains(id)
            {
                let key = self.persisted.settled_note_chains.get(id)?;
                return self
                    .active(key)
                    .filter(|p| same_sender(&p.draft.source.sender))
                    .map(|p| p.draft.chain_key.as_str());
            }
            if self.suppressed_technical_email_ids.contains(id) {
                if let Some(b) = self
                    .blocked_mails
                    .iter()
                    .find(|b| same_sender(&b.mail.sender) && ids(&b.mail).contains(id))
                {
                    return Some(&b.bound_chain_key);
                }
            }
            if let Some(p) = self
                .pending_mail
                .iter()
                .find(|p| live(p) && p.draft.request.chain_seen_ids.contains(id))
            {
                return Some(&p.draft.chain_key);
            }
        }
        let subject = crate::parser::normalize_reply_subject(&m.subject);
        let mut candidates = self
            .pending_mail
            .iter()
            .filter(|p| {
                live(p)
                    && crate::parser::normalize_reply_subject(&p.draft.source.subject) == subject
            })
            .map(|p| p.draft.chain_key.as_str());
        // Only a reply without headers can fall back to an unparsed original.
        if m.references.is_empty() && !subject.is_empty() && subject != m.subject.trim() {
            let mut roots = self.blocked_mails.iter().filter(|b| {
                b.mail.email_id == b.bound_chain_key
                    && same_sender(&b.mail.sender)
                    && crate::parser::normalize_reply_subject(&b.mail.subject) == subject
            });
            if let Some(b) = roots.next() {
                return (roots.next().is_none() && candidates.next().is_none())
                    .then_some(b.bound_chain_key.as_str());
            }
        }
        let key = candidates.next()?;
        candidates.next().is_none().then_some(key)
    }
    fn previous(&self, m: &mail::FailedDispatchEmail) -> Option<&Draft> {
        self.active(self.previous_key(m)?).map(|p| &p.draft)
    }
    fn block(&mut self, key: &str, mail: mail::FailedDispatchEmail) {
        if self
            .blocked_mails
            .iter()
            .any(|b| b.mail.email_id == mail.email_id)
        {
            return;
        }
        self.suppressed_technical_email_ids.extend(ids(&mail));
        self.blocked_mails.push(BlockedMail {
            bound_chain_key: key.into(),
            mail,
        });
    }
    pub(super) fn drain_blocked(&mut self, key: Option<&str>) -> Vec<BlockedMail> {
        let (replay, rest): (Vec<_>, _) = std::mem::take(&mut self.blocked_mails)
            .into_iter()
            .partition(|b| key.is_none_or(|k| k == b.bound_chain_key));
        self.blocked_mails = rest;
        for b in &replay {
            for id in ids(&b.mail) {
                self.suppressed_technical_email_ids.remove(&id);
            }
        }
        replay
    }
    fn prepare_mail(
        &mut self,
        m: &mail::FailedDispatchEmail,
        mode: SemanticMode,
    ) -> Vec<BlockedMail> {
        let Some(key) = self.previous_key(m).map(str::to_owned) else {
            return vec![];
        };
        if !self.blocked_mails.iter().any(|b| b.bound_chain_key == key) {
            return vec![];
        }
        self.block(&key, m.clone());
        // Without a draft, wait for configuration recovery or ordered IMAP replay.
        // A reply must never cause a fresh dispatch or an implicit retry of the original.
        if mode == SemanticMode::Online && self.active(&key).is_some() {
            self.drain_blocked(Some(&key))
        } else {
            vec![]
        }
    }
    fn replay_prior(&mut self, b: &BlockedMail) -> Result<Option<Draft>, ()> {
        if self
            .blocked_mails
            .iter()
            .any(|head| head.bound_chain_key == b.bound_chain_key)
        {
            self.block(&b.bound_chain_key, b.mail.clone());
            return Err(());
        }
        // An earlier reply in this batch may have started its own chain.
        let Some(key) = self.previous_key(&b.mail) else {
            return Ok(None);
        };
        if self
            .blocked_mails
            .iter()
            .any(|head| head.bound_chain_key == key)
        {
            let key = key.to_owned();
            self.block(&key, b.mail.clone());
            return Err(());
        }
        Ok(self.active(key).map(|p| p.draft.clone()))
    }
    fn remove_chain(&mut self, chain: &[String]) {
        self.ephemeral_mail_notices
            .retain(|n| !chain.contains(&n.chain_key));
        self.blocked_mails.retain(|b| {
            if !chain.contains(&b.bound_chain_key) {
                return true;
            }
            for id in ids(&b.mail) {
                self.suppressed_technical_email_ids.remove(&id);
            }
            false
        });
        self.pending_mail.retain(|p| {
            !p.draft
                .request
                .chain_seen_ids
                .iter()
                .any(|id| chain.contains(id))
        });
        for id in chain {
            self.reported_failed_email_ids.remove(id);
            self.in_flight_email_ids.remove(id);
        }
    }
    fn pending(&mut self, mut draft: Draft, submission_token: Option<String>) {
        let chain = &mut draft.request.chain_seen_ids;
        if let Some(p) = self.pending_mail.iter().find(|p| {
            p.draft
                .request
                .chain_seen_ids
                .iter()
                .any(|id| chain.contains(id))
        }) {
            for id in &p.draft.request.chain_seen_ids {
                if !chain.contains(id) {
                    chain.push(id.clone())
                }
            }
        }
        self.pending_mail
            .retain(|p| p.draft.chain_key != draft.chain_key);
        for id in chain.iter() {
            self.reported_failed_email_ids.remove(id);
            self.in_flight_email_ids.remove(id);
        }
        if submission_token.is_some() {
            self.in_flight_email_ids.extend(chain.iter().cloned())
        } else {
            self.reported_failed_email_ids.extend(chain.iter().cloned())
        }
        self.pending_mail.push(Pending {
            draft,
            submission_token,
        });
    }
    fn cancel(
        &mut self,
        prior: Option<&Draft>,
        reply: &[String],
        only: bool,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        let live = prior
            .and_then(|old| {
                self.pending_mail.iter().find(|p| {
                    p.draft
                        .request
                        .chain_seen_ids
                        .contains(&old.source.email_id)
                })
            })
            .map(|p| p.draft.request.chain_seen_ids.clone())
            .unwrap_or_default();
        let mut seen = live.clone();
        if only {
            seen.extend_from_slice(reply)
        }
        let cancelled = if live.is_empty() {
            vec![]
        } else {
            seen.clone()
        };
        self.record_seen_ids(seen, cancelled, HashMap::new(), save)?;
        self.remove_chain(&live);
        if live.is_empty()
            && prior.is_some_and(|d| {
                self.persisted
                    .processed_email_ids
                    .contains(&d.source.email_id)
                    && !self
                        .persisted
                        .cancelled_email_ids
                        .contains(&d.source.email_id)
            })
        {
            append_poller_log_lines(&["原邮件已提交，取消未改变已提交任务".into()])
        }
        Ok(())
    }
}

pub(super) fn route_steps(
    task: &mut DispatchTask,
    allowed: &[AgentKind],
    caps: &[AgentCapability],
) -> Result<(), String> {
    if !allowed.iter().any(|a| a.executable()) {
        return Err("本会话没有可用的执行成员，请新建会话".into());
    }
    task.allowed_agents = Some(allowed.to_vec());
    let desc = if task.steps.len() == 1 {
        &task.description[..]
    } else {
        ""
    };
    for step in &mut task.steps {
        if step.auto_routed {
            let d = router::route_dispatch_with_allowed(
                None,
                &step.instruction,
                desc,
                step.explicit_model.as_deref(),
                step.explicit_effort.as_deref(),
                Some(allowed),
            );
            step.agent = d.agent;
        }
        if !step.agent.executable() || !allowed.contains(&step.agent) {
            return Err(format!(
                "步骤 {} 的 {} 未准入本会话",
                step.index,
                step.agent.display_name()
            ));
        }
        *step = turn::FieldDefaultsResolver(caps).step(
            step.index, step.agent, std::mem::take(&mut step.instruction), step.auto_routed,
            step.explicit_model.take(), step.explicit_effort.take(),
        );
    }
    Ok(())
}
fn reserve(
    g: &mut SharedInner,
    req: &MailExecutionRequest,
    staging: &mut Staging,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<PausedTaskState, String> {
    let mut db = g.persisted.clone();
    let mut task = req.task.clone();
    // A fresh numbered dispatch retains its session and prior batches. Reuse the
    // ordinary reservation so the new checkpoint and its mail chain commit once.
    let previous = db.tasks.iter().position(|r| r.task_id == task.task_id)
        .map(|i| db.tasks.remove(i));
    let (mut sid, title, allowed, existing, note) = if let Some(r) = &previous {
        if !matches!(r.status, TaskStatus::Completed | TaskStatus::Interrupted)
            || r.pending_done.is_some() || !req.independent_steps || task.steps.is_empty()
            || task.email_id.trim().is_empty() || r.batches.iter().any(|b| b.owns(None, &task.email_id))
        {
            return Err("已有同号任务，请补充任务编号".into());
        }
        let s = db.sessions.iter().find(|s| Some(&s.id) == r.session_id.as_ref()).ok_or("原会话已删除")?;
        (s.id.clone(), s.title.clone(), normalize_allowed_agents(Some(s.allowed_agents.clone())), true, None)
    } else {
        resolve_or_create_session_in_list_with_projects(&mut db.sessions, &mut db.projects, &task)
    };
    if !existing {
        let s = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
        if let Some(old) = staging
            .allocation(&task)
            .filter(|id| !g.persisted.sessions.iter().any(|s| s.id == *id))
        {
            sid = old;
            s.id = sid.clone()
        }
        s.mobile_title = Some(dispatch_mobile_title(&g.config, &task, &s.title));
    }
    route_steps(&mut task, &allowed, &g.capabilities)?;
    if task.steps.is_empty() {
        return Err("请补充步骤".into());
    }
    resolve_session_workdir_in_state(&db, &sid)?;
    staging.attach(&db, &sid, &mut task)?;
    let now = now_str();
    let (logs, text) = build_dispatch_initial_logs_and_muse_text(
        &now,
        &format!("会话「{title}」"),
        note.as_deref(),
        &task,
        req.fallback_audit.as_ref(),
    );
    let mut rec = TaskRecord {
        loop_state: None,
        legacy_generation: None,
        batches: vec![],
        delivered_attachments: task.dispatch_attachments.clone(),
        task_id: task.task_id.clone(),
        description: task.description.clone(),
        mode: task.mode,
        status: TaskStatus::Pending,
        current_step: "等待执行".into(),
        logs,
        created_at: now.clone(),
        updated_at: now,
        pending_done: None,
        session_id: Some(sid),
        paused_state: None,
    };
    if let Some(mut old) = previous {
        rec.batches = old.batches;
        rec.created_at = old.created_at;
        old.logs.append(&mut rec.logs);
        rec.logs = old.logs;
        old.delivered_attachments.append(&mut rec.delivered_attachments);
        rec.delivered_attachments = old.delivered_attachments;
    }
    db.settle_chain(&req.chain_seen_ids, "已受理");
    let p = mail_recovery::reserve(&mut db, &req.chain_seen_ids, rec, task, text, note, save)?;
    g.persisted = db;
    Ok(p)
}
pub(super) fn extend_resume(
    p: &mut PausedTaskState,
    req: &mut MailExecutionRequest,
    allowed: &[AgentKind],
    caps: &[AgentCapability],
    local: bool,
) -> Result<(), String> {
    let t = &mut req.task;
    let pos = p.failed_step_pos;
    let step = p.task.steps.get(pos).ok_or("恢复位置已变化")?;
    if t.return_files.is_none() && !t.clear_return_files {
        t.return_files = p.task.return_files.clone();
        t.clear_return_files = p.task.clear_return_files
    }
    let extra = format!("{}\n{}", t.description, t.requirements);
    if req.action == Action::Takeover {
        let r = req.takeover_request.as_ref().ok_or("缺少接手信息")?;
        let requested_model = r.model.clone();
        let requested_effort = r.effort.clone();
        t.takeover = Some(EmailTakeover {
            step_index: r.step_index.unwrap_or(step.index),
            agent: r.agent,
            model: r.model.clone(),
            effort: r.effort.clone(),
        });
        resolve_email_takeover(t, p, allowed, caps)?;
        let r = t.takeover.as_ref().unwrap();
        let takeover_agent = r.agent.unwrap();
        let (_, resumed) = prepare_takeover(
            p,
            takeover_agent,
            r.model.clone(),
            r.effort.clone(),
            (requested_model, requested_effort),
            Some(&extra),
            Some(t),
            local,
        );
        p.task = resumed;
    } else {
        p.task.return_files = t.return_files.clone();
        p.task.clear_return_files = t.clear_return_files;
        if req.independent_steps && !t.steps.is_empty() {
            let last = p.task.steps.iter().map(|s| s.index).max().unwrap_or(0);
            for (offset, step) in t.steps.iter_mut().enumerate() {
                step.index = last.checked_add(offset + 1).ok_or("步骤编号溢出")?
            }
            p.task.steps.extend(t.steps.clone());
            if !extra.trim().is_empty() {
                p.task.requirements.push_str(&format!("\n{}", extra.trim()))
            }
        } else {
            let instruction = t.steps.first().map_or("", |s| s.instruction.as_str());
            p.task.steps[pos].instruction.push_str(&format!(
                "\n\n后续邮件：{}\n{}",
                extra.trim(),
                instruction
            ));
        }
        if !t.expected_return.is_empty() {
            p.task.expected_return = t.expected_return.clone()
        }
        if !t.checkpoints.is_empty() {
            p.task.checkpoints = t.checkpoints.clone()
        }
    }
    if p.task
        .steps
        .iter()
        .skip(pos)
        .any(|s| !allowed.contains(&s.agent))
    {
        return Err("后续步骤未准入本会话".into());
    }
    for step in p.task.steps.iter().skip(pos) {
        crate::parser::validate_ultra_step_subagent_policy(
            step.index,
            step.effective_effort.as_deref(),
            step.effort,
            &[&step.instruction, &p.task.requirements],
        )?;
    }
    let mut duplicates = 0;
    for a in &t.dispatch_attachments {
        if p.task.dispatch_attachments.iter().any(|old| old.saved_path == a.saved_path) {
            duplicates += 1;
        } else {
            p.task.dispatch_attachments.push(a.clone());
        }
    }
    p.task
        .dispatch_attachment_notes
        .extend(t.dispatch_attachment_notes.clone());
    p.task.dispatch_attachment_total_count += t.dispatch_attachment_total_count.saturating_sub(duplicates);
    p.task.dispatch_attachment_total_count = p.task.dispatch_attachment_total_count.max(p.task.dispatch_attachments.len());
    p.review_step_indices = identify_review_step_indices(&p.task);
    Ok(())
}
struct Job {
    p: PausedTaskState,
    allowed: Vec<AgentKind>,
    trigger: String,
}
fn commit(
    g: &mut SharedInner,
    sid: &str,
    mut req: MailExecutionRequest,
    revision: Option<&str>,
    staging: &mut Staging,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Job, SubmitError> {
    let mut db = g.persisted.clone();
    let idx = db
        .tasks
        .iter()
        .position(|r| r.task_id == req.task.task_id && r.session_id.as_deref() == Some(sid))
        .ok_or("未找到目标任务")?;
    let r = &db.tasks[idx];
    let session = db
        .sessions
        .iter()
        .find(|s| s.id == sid)
        .ok_or("会话已删除")?;
    resolve_session_workdir_in_state(&db, sid)?;
    if !mobile::mail_slot_current(r, session, revision) {
        return Err("排队期间任务已变化，请核实当前步骤后再发。".into());
    }
    if r.pending_done.is_some() && matches!(r.status, TaskStatus::Completed | TaskStatus::Interrupted) {
        return Err("原任务仍在发信".into());
    }
    let suspended = g
        .suspended_email_tasks
        .get(sid)
        .and_then(|v| v.iter().position(|id| id == &r.task_id));
    let allowed = normalize_allowed_agents(Some(session.allowed_agents.clone()));
    let trigger = next_message_id();
    route_steps(&mut req.task, &allowed, &g.capabilities)?;
    let mut p = match r.status {
        TaskStatus::Paused => r.paused_state.clone().ok_or("没有可恢复的暂停步骤")?,
        _ if req.action == Action::Takeover => return Err(takeover_unavailable(&r.status).into()),
        _ if suspended.is_some() => {
            r.paused_state.clone().ok_or("挂起步骤已变化，请刷新后确认")?
        }
        TaskStatus::Completed | TaskStatus::Interrupted if !req.task.steps.is_empty() => {
            mobile::checkpoint(req.task.clone(), session, &trigger, None)
        }
        TaskStatus::Completed | TaskStatus::Interrupted => {
            return Err("没有可恢复的步骤，请补充新步骤".into())
        }
        _ => return Err("目标任务仍在执行或发信".into()),
    };
    let resume = r.status == TaskStatus::Paused || suspended.is_some();
    staging
        .attach(&db, sid, &mut req.task)
        .map_err(SubmitError::Storage)?;
    let r = &mut db.tasks[idx];
    if resume {
        if r.status == TaskStatus::Paused {
            quota::stop(r, quota::Stop::Takeover);
            begin_paused_takeover(r, sid)?;
        }
        p.quota_wait = None;
        let local = mobile::origin(r, Some(&p.task)) == mobile::Origin::LocalOnly;
        extend_resume(&mut p, &mut req, &allowed, &g.capabilities, local)?;
    } else {
        p.task = req.task.clone()
    }
    if !r.batches.last().is_some_and(|b| b.matches(sid, &p.task)) {
        r.batches.push(Batch::new(
            sid,
            &p.muse_msg_id,
            &p.task.email_id,
            &p.task.steps,
            false,
        ));
    }
    r.batches.last_mut().unwrap().sync_mail(&p.task);
    execution::start(r, &p);
    let now = now_str();
    let (logs, text) = build_dispatch_initial_logs_and_muse_text(
        &now,
        &session.title,
        None,
        &req.task,
        req.fallback_audit.as_ref(),
    );
    r.logs.extend(logs);
    r.logs.push(format!("触发邮件 {}", req.task.email_id));
    r.updated_at = now.clone();
    for a in &p.task.dispatch_attachments {
        if !r.delivered_attachments.contains(a) {
            r.delivered_attachments.push(a.clone())
        }
    }
    let s = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
    if req.action == Action::Takeover {
        if let Some(previous) = &g.persisted.tasks[idx].paused_state {
            execution::reset_changed_model(s, previous, &p.task);
        }
    }
    for m in &mut s.messages {
        if m.id == p.muse_msg_id {
            m.is_queued = false
        }
    }
    s.updated_at = now.clone();
    s.messages.push(ChatMessage {
        id: trigger.clone(),
        sender: ChatSender::Muse,
        content: text,
        timestamp: now,
        task_id: Some(r.task_id.clone()),
        attachments: vec![],
        is_status: false,
        process_events: vec![],
        process_duration_secs: None,
        is_queued: false,
        turn_meta: None,
    });
    db.settle_chain(&req.chain_seen_ids, "已受理");
    db.processed_email_ids.extend(req.chain_seen_ids);
    save(&db).map_err(SubmitError::Storage)?;
    g.persisted = db;
    if let Some(i) = suspended {
        let tasks = g.suspended_email_tasks.get_mut(sid).unwrap();
        tasks.remove(i);
        if tasks.is_empty() {
            g.suspended_email_tasks.remove(sid);
        }
    }
    Ok(Job {
        p,
        allowed,
        trigger,
    })
}

pub(super) fn cleanup(g: &SharedInner, failed: &[String]) {
    cleanup_at(g, &config::resolve_data_dir(), failed)
}
fn cleanup_at(g: &SharedInner, root: &Path, failed: &[String]) {
    if let Err(e) = Staging::open(root).and_then(|mut s| s.settle(&g.persisted, failed)) {
        append_poller_log_lines(&[format!("附件索引待恢复：{e}")])
    }
}
impl PersistedState {
    pub(super) fn store_notice(&mut self, n: &MailNotice) {
        if self
            .mail_notices
            .iter()
            .any(|v| v.chain_key == n.chain_key && v.token == n.token)
        {
            return;
        }
        let now = chrono::DateTime::from_timestamp_millis(n.updated_at_ms)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let title = format!("{} · 待补邮件", n.task_label);
        let session = if let Some(i) = self.sessions.iter().position(|s| s.id == n.session_id) {
            &mut self.sessions[i]
        } else {
            self.sessions.push(Session {
                id: n.session_id.clone(),
                title: title.clone(),
                mobile_title: Some(title),
                created_at: now.clone(),
                updated_at: now.clone(),
                allowed_agents: AgentKind::all(),
                messages: vec![],
                native_sessions: HashMap::new(),
                last_execution: None,
                running_count: 0,
                queued_count: 0,
                project_id: None,
            });
            self.sessions.last_mut().unwrap()
        };
        session.updated_at = now.clone();
        if !session.messages.iter().any(|m| m.id == n.message_id) {
            session.messages.push(ChatMessage {
                id: n.message_id.clone(),
                sender: ChatSender::Muse,
                content: n.summary.clone(),
                timestamp: now,
                task_id: None,
                attachments: vec![],
                is_status: false,
                process_events: vec![],
                process_duration_secs: None,
                is_queued: false,
                turn_meta: None,
            });
        }
        self.mail_notices.retain(|v| v.chain_key != n.chain_key);
        self.mail_notices.push(n.clone());
    }
}
impl SharedInner {
    pub(crate) fn notice_view(&self) -> std::borrow::Cow<'_, PersistedState> {
        let mut view = self.mail_notice_view();
        // Storage failures are display-only. A later unrelated save must never persist a failed transition.
        for (tid, (sid, message)) in &self.execution_notices {
            let db = view.to_mut();
            if let Some(s) = db.sessions.iter_mut().find(|s| &s.id == sid) {
                s.messages.push(message.clone());
            }
            if let Some(r) = db.tasks.iter_mut().find(|r| &r.task_id == tid && r.status == TaskStatus::Running) {
                r.status = TaskStatus::Interrupted;
                r.current_step.clone_from(&message.content);
            }
        }
        view
    }

    pub(super) fn mail_notice_view(&self) -> std::borrow::Cow<'_, PersistedState> {
        if self.ephemeral_mail_notices.is_empty() {
            return std::borrow::Cow::Borrowed(&self.persisted);
        }
        let mut db = self.persisted.clone();
        for n in &self.ephemeral_mail_notices {
            db.store_notice(n);
        }
        std::borrow::Cow::Owned(db)
    }
}
fn takeover_unavailable(status: &TaskStatus) -> String {
    let action = match status {
        TaskStatus::Running | TaskStatus::Pending =>
            "请在任务详情选择暂停，等状态变为已暂停后，用原任务编号重发接手 DISPATCH，并注明接手步骤。",
        _ => "请核对任务详情。已结束的任务如需继续，请使用新编号派发新任务；接手其他暂停任务请填写对应编号和步骤。",
    };
    format!("目标未暂停（{}），本次接手未入队。{action}", status.as_zh())
}

// A takeover of a running or finished task cannot be fixed by supplying a step.
// Settle the mail and its notice together, including when status changed in queue.
fn reject_unpaused(
    g: &mut SharedInner,
    d: &Draft,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Option<String>, String> {
    if d.request.action != Action::Takeover { return Ok(None); }
    let Some(r) = g.persisted.tasks.iter().find(|r| r.task_id == d.request.task.task_id)
        .filter(|r| r.status != TaskStatus::Paused) else { return Ok(None) };
    let reason = takeover_unavailable(&r.status);
    let chain = &d.request.chain_seen_ids;
    let mut db = g.persisted.clone();
    db.settle_chain(chain, &reason);
    db.processed_email_ids.extend(chain.iter().cloned());
    if let Some(session) = db.sessions.iter_mut().find(|s| Some(&s.id) == r.session_id.as_ref()) {
        session.updated_at = now_str();
        session.messages.push(ChatMessage {
            id: next_message_id(), sender: ChatSender::Muse,
            content: format!("{} · {reason}", r.task_id),
            timestamp: session.updated_at.clone(), task_id: Some(r.task_id.clone()),
            attachments: vec![], is_status: true, process_events: vec![],
            process_duration_secs: None, is_queued: false,
            turn_meta: None,
        });
    }
    save(&db)?;
    g.persisted = db;
    g.remove_chain(chain);
    Ok(Some(reason))
}

fn defer(
    g: &mut SharedInner,
    mut d: Draft,
    slot: Slot,
    error: String,
    save: Option<impl FnOnce(&PersistedState) -> Result<(), String>>,
) {
    let kind = if d.pending_slot.is_some() {
        MailNoticeKind::Clarify
    } else {
        MailNoticeKind::Rejected
    };
    d.pending_slot = Some(slot.clone());
    d.pending_issues.retain(|(s, _)| s != &slot);
    d.pending_issues.insert(0, (slot.clone(), error.clone()));
    d.source.error = error.clone();
    let label = if d.request.task.task_id.is_empty() {
        d.source.subject.clone()
    } else {
        d.request.task.task_id.clone()
    };
    let title = format!("{label} · 待补邮件");
    let action = match slot {
        Slot::Retry => "请排除上述问题后重新发送 DISPATCH。",
        _ => "请回复原邮件补齐上述信息，或回复“撤回待补稿”。",
    };
    let summary = format!("待补邮件 · 本次请求尚未执行 · {}\n{error}\n{action}", d.source.subject);
    let hash = |v: &str| format!("{:x}", Sha256::digest(v.as_bytes()));
    let token = hash(&format!("{}\0{}", d.source.email_id, summary))[..16].to_owned();
    let view = g.notice_view();
    let sid = view
        .sessions
        .iter()
        .find(|s| s.title == title)
        .map(|s| s.id.clone())
        .unwrap_or_else(next_session_id);
    drop(view);
    let n = MailNotice {
        id: hash(&d.chain_key),
        chain_key: d.chain_key.clone(),
        session_id: sid,
        message_id: next_message_id(),
        task_label: label,
        kind,
        summary,
        token,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    g.pending(d, None);
    g.ephemeral_mail_notices
        .retain(|old| old.chain_key != n.chain_key);
    if let Some(save) = save {
        let mut db = g.persisted.clone();
        db.store_notice(&n);
        if save(&db).is_ok() {
            g.persisted = db;
            return;
        }
    }
    g.poller_status = format!("写盘失败，{}", n.summary);
    g.ephemeral_mail_notices.push(n);
}

#[derive(Debug, serde::Serialize)]
enum SubmitError {
    Business(String),
    Storage(String),
}
impl From<String> for SubmitError {
    fn from(e: String) -> Self {
        Self::Business(e)
    }
}
impl From<&str> for SubmitError {
    fn from(e: &str) -> Self {
        Self::Business(e.into())
    }
}
fn submit(
    g: &mut SharedInner,
    sid: &str,
    token: &str,
    revision: Option<&str>,
    root: &Path,
    save: impl Copy + Fn(&PersistedState) -> Result<(), String>,
) -> Result<Option<Job>, SubmitError> {
    let Some(d) = g
        .pending_mail
        .iter()
        .find(|p| p.submission_token.as_deref() == Some(token))
        .map(|p| p.draft.clone())
    else {
        return Ok(None);
    };
    let chain = d.request.chain_seen_ids.clone();
    if chain
        .iter()
        .any(|id| g.persisted.processed_email_ids.contains(id))
    {
        g.remove_chain(&chain);
        return Ok(None);
    }
    let slot = match d.request.action {
        Action::Takeover => Slot::TakeoverStep,
        _ if d.request.task.steps.is_empty() => Slot::Steps,
        _ => Slot::Retry,
    };
    let result = match reject_unpaused(g, &d, save) {
        Ok(Some(reason)) => return Err(SubmitError::Business(reason)),
        Err(e) => Err(SubmitError::Storage(e)),
        Ok(None) => Staging::open(root)
            .map_err(SubmitError::Storage)
            .and_then(|mut staging| commit(g, sid, d.request.clone(), revision, &mut staging, save)),
    };
    match result {
        Ok(job) => {
            g.remove_chain(&chain);
            Ok(Some(job))
        }
        Err(e) => {
            match &e {
                SubmitError::Business(reason) => defer(g, d, slot, reason.clone(), Some(save)),
                SubmitError::Storage(reason) => defer(
                    g,
                    d,
                    Slot::Retry,
                    format!("写盘失败：{reason}"),
                    None::<fn(&PersistedState) -> Result<(), String>>,
                ),
            }
            Err(e)
        }
    }
}
fn related_states(
    g: &SharedInner,
    source: &mail::FailedDispatchEmail,
    old: Option<&Draft>,
) -> Vec<dispatch_fallback::MailState> {
    let mut states = mail_states(g, source);
    if let Some(d) = old {
        for s in mail_states(g, &d.source) {
            if !states.iter().any(|a| a.id == s.id) {
                states.push(s)
            }
        }
    }
    states
}
enum Acceptance {
    Settled,
    Reserved(PausedTaskState),
    Queued {
        sid: String,
        token: String,
        revision: Option<String>,
        immediate: bool,
        queue: bool,
    },
}
// Only after this transition may the controller schedule work outside the lock.
fn accept(
    g: &mut SharedInner,
    m: mail::FailedDispatchEmail,
    prior: Option<&Draft>,
    result: Interpretation,
    root: &Path,
    save: impl Copy + Fn(&PersistedState) -> Result<(), String>,
) -> Result<Acceptance, String> {
    let reply = ids(&m);
    if g.persisted.processed_email_ids.contains(&m.email_id) {
        return Ok(Acceptance::Settled);
    }
    if result.cancel {
        g.cancel(
            prior,
            &reply,
            matches!(result.outcome, Outcome::Notify(_)),
            save,
        )?;
        cleanup_at(g, root, &[]);
    }
    let d = match result.outcome {
        Outcome::TechnicalUnavailable(error) => {
            let key = prior.map_or(&m.email_id, |old| &old.chain_key);
            g.block(key, m.clone());
            return Err(format!("{} 技术原因未理解，未执行：{error}", m.email_id));
        }
        Outcome::Notify(_) => {
            if !result.cancel {
                let mut notes = HashMap::new();
                if let Some(old) = prior.filter(|d| g.active(&d.chain_key).is_some()) {
                    notes.extend(reply.iter().map(|id| (id.clone(), old.chain_key.clone())));
                }
                g.record_seen_ids(reply, vec![], notes, save)?
            }
            return Ok(Acceptance::Settled);
        }
        Outcome::Work(d) => d,
    };
    if d.request
        .chain_seen_ids
        .iter()
        .any(|id| g.persisted.processed_email_ids.contains(id))
    {
        g.record_seen_ids(reply, vec![], HashMap::new(), save)?;
        return Err("原请求已办结，本次补答未重复提交".into());
    }
    let dispatch = &d.request.task.email_id;
    // Old records may have no batch (or a pruned seen list). Only an exact
    // original message ID proves a replay. A task number alone never does.
    if g.persisted.tasks.iter().any(|r| {
        r.batches.iter().any(|b| b.owns(None, dispatch))
            || r.paused_state.as_ref().is_some_and(|p| &p.task.email_id == dispatch)
            || r.pending_done.as_ref().and_then(|p| p.dispatch_email_id.as_ref()) == Some(dispatch)
    }) || g.persisted.sent_done_tasks.values().any(|s| s.dispatch_email_id.as_ref() == Some(dispatch)) {
        g.record_seen_ids(d.request.chain_seen_ids, vec![], HashMap::new(), save)?;
        return Ok(Acceptance::Settled);
    }
    if let Some(reason) = reject_unpaused(g, &d, save)? {
        return Err(reason);
    }
    if let Some(slot) = d.pending_slot.clone() {
        let e = d.source.error.clone();
        defer(g, d, slot, e.clone(), Some(save));
        return Err(e);
    }
    if d.request.action == Action::Dispatch {
        let duplicate = g
            .persisted
            .tasks
            .iter()
            .any(|r| r.task_id == d.request.task.task_id);
        let result =
            Staging::open(root).and_then(|mut staging| reserve(g, &d.request, &mut staging, save));
        match result {
            Ok(p) => {
                g.remove_chain(&d.request.chain_seen_ids);
                cleanup_at(g, root, &[]);
                return Ok(Acceptance::Reserved(p));
            }
            Err(e) => {
                cleanup_at(g, root, &d.request.chain_seen_ids);
                defer(
                    g,
                    d,
                    if duplicate { Slot::TaskId } else { Slot::Retry },
                    e.clone(),
                    Some(save),
                );
                return Err(e);
            }
        }
    }
    let target = g
        .persisted
        .tasks
        .iter()
        .find(|r| r.task_id == d.request.task.task_id)
        .and_then(|r| {
            g.persisted
                .sessions
                .iter()
                .find(|s| Some(&s.id) == r.session_id.as_ref())
                .map(|s| (r, s))
        });
    let Some((r, s)) = target else {
        defer(
            g,
            d,
            Slot::TaskId,
            "未找到目标任务，请补充任务编号".into(),
            Some(save),
        );
        return Err("未找到目标任务".into());
    };
    let revision = (r.status == TaskStatus::Paused).then(|| mobile::revision(r, s));
    let sid = s.id.clone();
    let token = next_message_id();
    let immediate =
        d.request.task.send_mode == MessageSendMode::Immediate && r.status != TaskStatus::Running;
    let queue = d.request.task.send_mode == MessageSendMode::Queue;
    g.pending(d, Some(token.clone()));
    Ok(Acceptance::Queued {
        sid,
        token,
        revision,
        immediate,
        queue,
    })
}
impl AppController {
    pub(super) async fn receive_mail(
        &self,
        route: mail::RoutedDispatchEmail,
        mode: SemanticMode,
    ) -> Result<bool, String> {
        let source = match &route {
            mail::RoutedDispatchEmail::FastControl { mail, .. }
            | mail::RoutedDispatchEmail::Incoming(mail) => mail.clone(),
            _ => return Ok(false),
        };
        let (prior, replay) = {
            let mut g = self.inner.lock().unwrap();
            if g.persisted.processed_email_ids.contains(&source.email_id) {
                return Ok(false);
            }
            let replay = g.prepare_mail(&source, mode);
            if g.suppressed_technical_email_ids.contains(&source.email_id) {
                append_poller_log_lines(&[format!(
                    "{} 前信技术失败，已按原链排队，未执行",
                    source.email_id
                )]);
                return Ok(false);
            }
            (g.previous(&source).cloned(), replay)
        };
        if !replay.is_empty() {
            return self.replay_mail(replay, mode).await;
        }
        self.interpret_mail(route, source, prior, mode).await
    }
    pub(super) async fn replay_mail(
        &self,
        replay: Vec<BlockedMail>,
        mode: SemanticMode,
    ) -> Result<bool, String> {
        let mut started = false;
        let mut errors = vec![];
        for b in replay {
            let Ok(prior) = self.inner.lock().unwrap().replay_prior(&b) else {
                continue;
            };
            let route = mail::RoutedDispatchEmail::Incoming(b.mail.clone());
            match self.interpret_mail(route, b.mail, prior, mode).await {
                Ok(v) => started |= v,
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() {
            Ok(started)
        } else {
            Err(errors.join("；"))
        }
    }
    async fn interpret_mail(
        &self,
        route: mail::RoutedDispatchEmail,
        source: mail::FailedDispatchEmail,
        prior: Option<Draft>,
        mode: SemanticMode,
    ) -> Result<bool, String> {
        let states = related_states(&self.inner.lock().unwrap(), &source, prior.as_ref());
        let model =
            dispatch_fallback::resolve_fallback_model(&router::get_semantic_router_config());
        let result = MailDispatchCoordinator::interpret(
            route,
            prior.as_ref(),
            &states,
            &model,
            mode,
            |sys, user| {
                let model = &model;
                async move {
                    let response =
                        dispatch_fallback::call_gemini_fallback_raw(&sys, &user)
                            .await?;
                    append_poller_log_lines(&[format!(
                        "邮件语义理解 requested_model={model} actual_model={} finish_reason={}",
                        response.actual_model.as_deref().unwrap_or("执行端未提供"),
                        response.finish_reason.as_deref().unwrap_or("unknown")
                    )]);
                    Ok(response)
                }
            },
        )
        .await;
        // Notifications and pending drafts have no committed task log.
        if let Some(audit) = result.outcome.audit() {
            if !matches!(&result.outcome, Outcome::Work(d) if d.pending_slot.is_none()) {
                append_poller_log_lines(&[format!(
                    "邮件语义理解 {} {}",
                    source.email_id, audit.validation_result
                )]);
            }
        }
        self.apply_mail(source, prior.as_ref(), result)
    }
    pub(super) fn apply_mail(
        &self,
        m: mail::FailedDispatchEmail,
        prior: Option<&Draft>,
        result: Interpretation,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        let accepted = accept(
            &mut g,
            m,
            prior,
            result,
            &config::resolve_data_dir(),
            config::save_state,
        );
        drop(g);
        self.emit_snapshot();
        let (sid, token, revision, immediate, queue) = match accepted? {
            Acceptance::Settled => return Ok(false),
            Acceptance::Reserved(p) => {
                self.flush_task_log_file(&p.task.task_id);
                self.schedule_mail(p, None);
                return Ok(true);
            }
            Acceptance::Queued {
                sid,
                token,
                revision,
                immediate,
                queue,
            } => (sid, token, revision, immediate, queue),
        };
        let slot = if immediate {
            self.session_locks.enqueue_immediate(&sid)
        } else {
            self.session_locks.enqueue(&sid)
        };
        let yield_after = queue && matches!(slot, SessionAcquireResult::Queued(_));
        if yield_after {
            *self
                .inner
                .lock()
                .unwrap()
                .yield_after_step
                .entry(sid.clone())
                .or_default() += 1
        }
        let c = self.clone();
        tauri::async_runtime::spawn(async move {
            let _held = match slot {
                SessionAcquireResult::Immediate(g) => g,
                SessionAcquireResult::Queued(w) => w.wait().await,
            };
            let job = {
                let mut g = c.inner.lock().unwrap();
                if yield_after {
                    if let Some(n) = g.yield_after_step.get_mut(&sid) {
                        *n = n.saturating_sub(1);
                        if *n == 0 {
                            g.yield_after_step.remove(&sid);
                        }
                    }
                }
                let chain = g
                    .pending_mail
                    .iter()
                    .find(|p| p.submission_token.as_ref() == Some(&token))
                    .map(|p| p.draft.request.chain_seen_ids.clone())
                    .unwrap_or_default();
                let job = submit(
                    &mut g,
                    &sid,
                    &token,
                    revision.as_deref(),
                    &config::resolve_data_dir(),
                    |db| {
                        #[cfg(test)]
                        mail_recovery::tests::inject_save_failure(true)?;
                        config::save_state(db)
                    },
                );
                if !chain.is_empty() {
                    cleanup(&g, if job.is_err() { &chain } else { &[] });
                }
                job
            };
            if job.is_err() {
                c.emit_snapshot();
            }
            if matches!(job, Err(SubmitError::Storage(_))) {
                drop(_held);
                c.schedule_suspended_recovery(sid);
                return;
            }
            if let Ok(Some(Job {
                p,
                allowed,
                trigger,
            })) = job
            {
                let _running = SessionRunningGuard::acquire(c.clone(), sid.clone());
                c.emit_snapshot();
                c.execute_unified_job(p, allowed, Some(trigger), false, None).await;
            }
            c.resume_suspended_email_task(&sid).await;
        });
        Ok(true)
    }
    #[cfg(test)]
    pub(super) fn enqueue_task(&self, task: DispatchTask) -> Result<(), String> {
        let req = MailExecutionRequest {
            action: Action::Dispatch,
            chain_seen_ids: vec![task.email_id.clone()],
            task,
            takeover_request: None,
            independent_steps: true,
            fallback_audit: None,
        };
        let p = {
            let mut g = self.inner.lock().unwrap();
            if g.persisted.processed_email_ids.contains(&req.task.email_id) {
                return Ok(());
            }
            reserve(
                &mut g,
                &req,
                &mut Staging::open(&config::resolve_data_dir())?,
                config::save_state,
            )?
        };
        self.schedule_mail(p, None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::overhaul_tests::incoming;

    async fn interpret_for_test(g: &SharedInner, mut route: mail::RoutedDispatchEmail, references: &[&str],
        prior: Option<&Draft>, mode: SemanticMode, response: serde_json::Value) -> Interpretation {
        let states = if let mail::RoutedDispatchEmail::Incoming(m) = &mut route {
            m.references = references.iter().map(|id| id.to_string()).collect();
            related_states(g, m, prior)
        } else { vec![] };
        MailDispatchCoordinator::interpret(route,prior,&states,"test",mode,|_,_| async move {
            Ok(semantic_router::SemanticOutput { actual_model:None, content:response.to_string(),
                finish_reason:Some("stop".into()) })
        }).await
    }

    fn work(result: Interpretation) -> Draft {
        match result.outcome {
            Outcome::Work(d) => d,
            Outcome::TechnicalUnavailable(e) => panic!("{e}"),
            _ => panic!("expected work"),
        }
    }

    fn accept_for_test(g: &mut SharedInner, d: Draft) -> Option<PausedTaskState> {
        let result = Interpretation { cancel:false, outcome:Outcome::Work(d.clone()) };
        match accept(g,d.source,None,result,Path::new(env!("CARGO_MANIFEST_DIR")),|_|Ok(())).unwrap() {
            Acceptance::Reserved(p) => Some(p),
            Acceptance::Settled => None,
            _ => panic!("unexpected followup"),
        }
    }

    #[tokio::test]
    async fn same_number_fresh_dispatch_retains_session_and_late_receipt_only_matches_a() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let mut g = SharedInner::default();
            let envelope = "[HARNESS] T897 DISPATCH";
            let mut launches = vec![];
            for (n,goal) in [(31,"先核对"),(32,"再检查")] {
                let raw = format!("步骤：1. GPT：{goal}\n准入：GPT");
                let response = serde_json::json!({"action":if n == 32 {"followup"} else {"dispatch"},
                    "intent_note":"办理","steps":[{"source_line":1}]});
                let d = work(interpret_for_test(&g,incoming(n,envelope,&raw),&[],None,mode,response).await);
                assert_eq!(d.request.action, Action::Dispatch);
                assert_eq!(d.pending_slot,None,"{}",d.source.error);
                let p = accept_for_test(&mut g,d.clone()).unwrap();
                assert_eq!(p.task.steps[0].instruction,goal);
                assert!(accept_for_test(&mut g,d.clone()).is_none());
                g.persisted.processed_email_ids.clear();
                assert!(accept_for_test(&mut g,d).is_none());
                assert!(mail_recovery::claim(&mut g.persisted,&p,|_|Ok(())).unwrap().is_some());
                assert!(mail_recovery::claim(&mut g.persisted,&p,|_|panic!()).unwrap().is_none());
                if n == 31 {
                    let r = &mut g.persisted.tasks[0];
                    r.paused_state = Some(p.clone());
                    r.status = TaskStatus::Paused;
                    let same = begin_paused_takeover(r,&p.session_id).unwrap();
                    assert_eq!(same.task.email_id, "<31>");
                    assert_eq!(mobile::origin(r,Some(&same.task)),mobile::Origin::MailDone);
                    r.status = TaskStatus::Completed;
                }
                launches.push(p);
            }
            let [a,b] = &launches[..] else {panic!()};
            assert_eq!(a.session_id,b.session_id);
            assert_ne!(dispatch_done_message_id(&a.task),dispatch_done_message_id(&b.task));
            assert_eq!(g.persisted.sessions.len(),1);
            assert_eq!(g.persisted.tasks.len(),1);
            let r = &mut g.persisted.tasks[0];
            assert_eq!(r.batches.len(),2);
            let delivery = |p:&PausedTaskState| -> PendingDoneEmail {
                serde_json::from_value(serde_json::json!({"subject":"[HARNESS] T897 DONE",
                    "reply_to":"a@example.org", "body":"结果", "session_id":p.session_id,
                    "dispatch_email_id":p.task.email_id})).unwrap()
            };
            r.pending_done = Some(delivery(b));
            Batch::delivery(r,&delivery(b),"sending");
            apply_done_receipt(r,&delivery(a),"sent",|_|panic!("late A touched B"));
            assert_eq!(serde_json::json!(r.batches)[0]["delivery"],"sent");
            assert_eq!(serde_json::json!(r.batches)[1]["delivery"],"sending");
            assert_eq!(r.pending_done.as_ref().unwrap().dispatch_email_id.as_deref(),Some("<32>"));
            apply_done_receipt(r,&delivery(b),"sent",finish_marked_done);
            assert!(r.pending_done.is_none());
        }
    }

    #[tokio::test]
    async fn legacy_marker_can_identify_a_replay_without_blocking_a_new_dispatch() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let (mut g, _) = setup();
            let r = &mut g.persisted.tasks[0];
            r.status = TaskStatus::Interrupted;
            r.paused_state = None;
            r.batches.clear();
            g.persisted.sent_done_tasks.insert("T103".into(), DoneSentRecord {
                task_id: "T103".into(), subject: "[HARNESS] T103 DONE".into(),
                via: "smtp".into(), sent_at: "old".into(), message_id: None,
                dispatch_email_id: Some("<71>".into()),
            });
            for id in [71, 72] {
                let d = work(interpret_for_test(&g,
                    incoming(id, "[HARNESS] T103 DISPATCH", "步骤：1. GPT：核对原件\n准入：Gemini"),
                    &[], None, mode, serde_json::json!({"intent_note":"办理","action":"dispatch"})).await);
                if id == 71 {
                    assert!(accept_for_test(&mut g,d).is_none());
                    assert!(g.persisted.tasks[0].batches.is_empty());
                    g.persisted.sent_done_tasks.get_mut("T103").unwrap().dispatch_email_id = None;
                } else {
                    let p = accept_for_test(&mut g,d).unwrap();
                    assert_eq!(p.task.email_id, "<72>");
                    assert_eq!(p.task.allowed_agents, Some(g.persisted.sessions[0].allowed_agents.clone()));
                    assert_eq!(p.session_id, "session");
                    assert_eq!(g.persisted.tasks[0].batches.len(), 1);
                }
            }
        }
    }

    #[tokio::test]
    async fn unnumbered_dispatch_fills_one_step_and_answers_keep_the_original_identity() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let mut g = SharedInner::default();
            let response = serde_json::json!({"intent_note":"办理","action":"dispatch","task":"核对文件"});
            let d = work(interpret_for_test(&g,incoming(41,"请办理","任务：核对文件"),&[],None,mode,response).await);
            assert_eq!(d.pending_slot,None,"{}",d.source.error);
            assert_eq!(d.request.task.steps.len(),1);
            assert!(!d.request.independent_steps);
            let p = accept_for_test(&mut g,d.clone()).unwrap();
            assert_eq!(p.task.task_id,"M1-41");
            assert!(accept_for_test(&mut g,d).is_none());
            assert!(p.task.steps[0].model.is_some() && p.task.steps[0].effective_effort.is_some());
            for (n,action,body) in [(42,"followup","任务：继续核对"),(43,"takeover","操作：接手\n接手Agent：GPT")] {
                let r = work(interpret_for_test(&g,incoming(n,"Re: 请办理",body),&["<41>"],None,mode,
                    serde_json::json!({"intent_note":"办理","action":action,"agent":"GPT"})).await);
                assert_eq!(r.request.task.task_id,"M1-41");
                assert_ne!(r.request.action,Action::Dispatch);
            }
            let mut other = g.persisted.tasks[0].clone();
            other.task_id = "M1-99".into();
            g.persisted.tasks.push(other);
            let r = work(interpret_for_test(&g,incoming(44,"Re: 请办理","任务：继续"),&["<41>"],None,mode,
                serde_json::json!({"intent_note":"办理","action":"followup"})).await);
            assert_eq!(r.pending_slot,Some(Slot::TaskId));
        }
        let g = SharedInner::default();
        let mode = SemanticMode::Online;
        let d = work(interpret_for_test(&g,incoming(45,"委托","任务：检查\n步骤："),&[],None,mode,
            serde_json::json!({"intent_note":"办理","action":"dispatch","task":"检查"})).await);
        assert_eq!(d.pending_slot,Some(Slot::Steps));
        let r = work(interpret_for_test(&g,incoming(46,"Re: 委托","步骤：1. GPT：核对"),&[],Some(&d),mode,
            serde_json::json!({"intent_note":"办理","action":"dispatch","prior_draft":"answer","steps":[{"source_line":1}]})).await);
        assert_eq!(r.pending_slot,None,"{}",r.source.error);
        assert_eq!(r.request.task.task_id,"M1-45");
        assert_eq!(r.request.task.email_id,"<45>");
        assert_eq!(r.request.chain_seen_ids,["<45>","uid:1:45","<46>","uid:1:46"]);
    }

    #[tokio::test]
    async fn omitted_steps_follow_the_decided_action_and_corrections_keep_identity() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let (g, _) = setup();
            let subject = "[HARNESS] T103 DISPATCH";
            let interpret = async |id, body: &str, action: &str| {
                interpret_for_test(&g, incoming(id, subject, body), &[], None, mode,
                    serde_json::json!({"action":action,"intent_note":"办理"})).await
            };
            let mut follow = work(interpret(61,"任务：再核对一项","followup").await);
            assert_eq!(follow.request.action, Action::Followup);
            assert!(follow.request.task.steps.is_empty());
            let mut takeover = work(interpret(62,"操作：接手\n要求：沿用设置","takeover").await);
            assert!(takeover.pending_slot.is_none());
            assert_eq!(takeover.request.action, Action::Takeover);
            for req in [&mut follow.request, &mut takeover.request] {
                let mut p = g.persisted.tasks[0].paused_state.clone().unwrap();
                let before = p.task.steps.clone();
                extend_resume(&mut p, req, &AgentKind::all(), &g.capabilities, false).unwrap();
                assert_eq!(p.task.email_id, "original-id");
                assert_eq!(p.task.steps.len(), 2);
                assert_eq!(p.task.steps[0].model, before[0].model);
                assert_eq!(p.task.steps[0].requested_effort(), before[0].requested_effort());
                assert_eq!(p.task.steps[1], before[1]);
            }
            let note = interpret(63,"任务：核对，暂存\n要求：仅记录，不必执行","dispatch").await;
            assert!(matches!(note.outcome, Outcome::Notify(_)));
            let d = work(interpret_for_test(&g, incoming(64,"[HARNESS] T604 DISPATCH","任务：检查\n返回文件：无效路径"),
                &[], None, mode, serde_json::json!({"action":"dispatch","intent_note":"办理"})).await);
            assert!(matches!(d.pending_slot, Some(Slot::File(_))));
            let fixed = work(interpret_for_test(&g, incoming(65,"Re: [HARNESS] T604 DISPATCH","返回文件：无"),
                &["<64>"], Some(&d), mode,
                serde_json::json!({"action":"dispatch","intent_note":"补答","prior_draft":"answer"})).await);
            assert!(fixed.pending_slot.is_none(), "{}",fixed.source.error);
            assert!(!fixed.request.independent_steps);
            assert_eq!(fixed.request.task.email_id, "<64>");
            assert!(fixed.request.task.clear_return_files);
        }
    }

    #[tokio::test]
    async fn record_only_or_unresolved_reply_never_infers_work() {
        let g = SharedInner::default();
        for mode in [SemanticMode::Online, SemanticMode::Disabled] {
            let result = interpret_for_test(&g,incoming(50,"资料","任务：核对表\n要求：仅记录，无需执行"),
                &[],None,mode,serde_json::json!({"intent_note":"知会","action":"notify"})).await;
            assert!(matches!(result.outcome,Outcome::Notify(_)));
            let answer = work(interpret_for_test(&g,incoming(51,"Re: 资料","任务：继续"),
                &[],None,mode,serde_json::json!({"intent_note":"办理","action":"followup"})).await);
            assert_eq!(answer.pending_slot,Some(Slot::TaskId));
            assert!(answer.request.task.steps.is_empty());
            let conflict = work(interpret_for_test(&g,incoming(52,"[HARNESS] T200 DISPATCH","任务编号：T201\n任务：检查"),
                &[],None,mode,serde_json::json!({"intent_note":"办理","action":"dispatch"})).await);
            assert_eq!(conflict.pending_slot,Some(Slot::TaskId));
        }
    }

    #[test]
    fn takeover_defaults_are_per_member_and_keep_the_raw_effort() {
        let (g,d) = setup();
        let mut caps = capabilities::default_capabilities();
        let gemini = caps.iter_mut().find(|c| c.agent == AgentKind::Gemini).unwrap();
        gemini.model_efforts.insert("limited".into(),vec!["medium".into(),"high".into(),"max".into()]);
        let saved = router::resolve_effort_and_model(AgentKind::Gemini,None);
        for (agent,model,effort) in [
            (AgentKind::Gpt,None,None), (AgentKind::Gemini,None,None),
            (AgentKind::Gemini,Some("limited"),Some("xhigh")),
        ] {
            let mut p = g.persisted.tasks[0].paused_state.clone().unwrap();
            let mut req = d.request.clone();
            req.action = Action::Takeover;
            req.task.description = "只补本段".into();
            req.takeover_request = Some(dispatch_fallback::TakeoverRequest {
                step_index: Some(1),agent:Some(agent),model:model.map(str::to_owned),effort:effort.map(str::to_owned),
            });
            let before = p.task.steps.clone();
            extend_resume(&mut p,&mut req,&AgentKind::all(),&caps, false).unwrap();
            assert_eq!(p.task.steps[1], before[1]);
            let step = &p.task.steps[0];
            assert_eq!(step.instruction.matches("只补本段").count(),1);
            assert_eq!(step.agent,agent);
            if agent == AgentKind::Gpt {
                assert_eq!(step.model,before[0].model);
                assert_eq!(step.requested_effort(),before[0].requested_effort());
                assert_eq!(step.effective_effort,before[0].effective_effort);
            } else if model.is_none() {
                assert_eq!(step.model,saved.1);
                assert_ne!(step.model,before[0].model);
                assert_eq!(step.requested_effort(),saved.0.as_deref().unwrap());
            } else {
                assert_eq!(step.model.as_deref(),Some("limited"));
                assert_eq!(step.requested_effort(),"xhigh");
                assert_eq!(step.effective_effort.as_deref(),Some("high"));
            }
        }
    }

    pub(super) fn setup() -> (SharedInner, Draft) {
        let mut g = SharedInner::default();
        let mut r = super::super::overhaul_tests::paused_record();
        let p = r.paused_state.as_ref().unwrap();
        r.batches.push(Batch::new(
            "session",
            "trigger",
            &p.task.email_id,
            &p.task.steps,
            false,
        ));
        g.persisted.tasks.push(r);
        g.persisted.sessions.push(serde_json::from_value(serde_json::json!({
            "id":"session","title":"T103","allowed_agents":["Gpt","Gemini"],"created_at":"a","updated_at":"b","messages":[]
        })).unwrap());
        let mut o = mail::PollOutcome::default();
        let raw="From: a@example.org\r\nSubject: Work\r\nMessage-ID: <b>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n添两步";
        g.filter().accept(1, 2, raw.as_bytes(), &mut o).unwrap();
        let mail::RoutedDispatchEmail::Incoming(mut m) = o.emails.pop().unwrap() else {
            panic!()
        };
        m.supplemented_ids = vec!["<a>".into(), "uid:1:1".into()];
        let task = crate::parser::parse_dispatch_body(
            "步骤：1. GPT：补图\n2. Gemini：独立审查结果\n返回文件：D:\\回单.md",
            Some("T103"),
            None,
            "<b>",
        )
        .unwrap();
        let mut d = Draft::explicit(m, task);
        d.request.action = Action::Followup;
        (g, d)
    }
    #[test]
    fn unpaused_takeover_is_final_even_if_status_changed_while_queued() {
        for queued in [false, true] {
            let (mut g, mut d) = setup();
            d.request.action = Action::Takeover;
            g.persisted.tasks[0].status = TaskStatus::Running;
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            if queued {
                g.pending(d.clone(), Some("attempt".into()));
                assert!(matches!(submit(&mut g,"session","attempt",Some("old"),root,|_|Ok(())),
                    Err(SubmitError::Business(e)) if e.contains("未暂停")));
            } else {
                d.pending_slot = Some(Slot::TakeoverStep);
                let m = d.source.clone();
                let result = Interpretation {cancel:false, outcome:Outcome::Work(d)};
                assert!(matches!(accept(&mut g,m,None,result,root,|_|Ok(())),Err(e) if e.contains("未暂停")));
            }
            assert!(g.pending_mail.is_empty() && g.persisted.mail_notices.is_empty());
            assert!(g.persisted.processed_email_ids.contains("<b>"));
            let msg=&g.persisted.sessions[0].messages.last().unwrap().content;
            assert!(msg.contains("未暂停") && !msg.ends_with('\n') && !msg.contains("待补"));
        }
    }

    #[test]
    fn earlier_queued_mail_cannot_take_a_later_user_pause() {
        let (mut g, d) = setup();
        let before = serde_json::to_value(&g.persisted.tasks).unwrap();
        g.pending(d, Some("queued-before-pause".into()));
        let result = submit(&mut g, "session", "queued-before-pause", None,
            Path::new(env!("CARGO_MANIFEST_DIR")), |_| Ok(()));
        assert!(matches!(result, Err(SubmitError::Business(reason)) if reason.contains("排队期间任务已变化")));
        assert_eq!(serde_json::to_value(&g.persisted.tasks).unwrap(), before);
        assert!(g.persisted.processed_email_ids.is_empty());
    }

    #[test]
    fn cancellation_and_replacement_have_separate_receipts() {
        for order in ["cancel", "commit", "failed"] {
            for only in [true, false] {
                let (mut g, d) = setup();
                let seen = mobile::revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
                g.pending(d.clone(), Some("old".into()));
                g.pending(d.clone(), Some("new".into()));
                let root = Path::new(env!("CARGO_MANIFEST_DIR"));
                assert!(submit(&mut g, "session", "old", None, root, |_| panic!())
                    .unwrap()
                    .is_none());
                if order == "failed" {
                    assert!(
                        submit(&mut g, "session", "new", Some(&seen), root, |_| Err("disk".into()))
                            .is_err()
                    );
                    assert_eq!(g.persisted.tasks[0].status, TaskStatus::Paused);
                    assert!(g.reported_failed_email_ids.contains("<a>"));
                } else if order == "commit" {
                    let j = submit(&mut g, "session", "new", Some(&seen), root, |_| Ok(()))
                        .unwrap()
                        .unwrap();
                    assert_eq!(j.p.task.email_id, "original-id");
                    assert_eq!(j.p.task.steps.len(), 4);
                    assert!(j.p.review_step_indices.contains(&4));
                    assert_eq!(j.p.completed_outputs.len(), 1);
                    let r = &mut g.persisted.tasks[0];
                    for s in &j.p.task.steps[2..] {
                        Batch::index(
                            r,
                            &j.p.task,
                            "session",
                            s,
                            &format!("reply{}", s.index),
                            None,
                        )
                    }
                    let b = serde_json::to_value(&r.batches[0]).unwrap();
                    assert_eq!(b["steps"][2]["reply"], "reply3");
                    assert_eq!(b["steps"][3]["reply"], "reply4");
                    assert_eq!(b["explicit_files"], true);
                }
                let reply = vec!["<c>".to_string(), "uid:1:3".into()];
                g.cancel(Some(&d), &reply, only, |_| Ok(())).unwrap();
                assert!(submit(&mut g, "session", "new", None, root, |_| panic!())
                    .unwrap()
                    .is_none());
                let mut db: PersistedState =
                    serde_json::from_value(serde_json::to_value(&g.persisted).unwrap()).unwrap();
                mobile::on_restart(&mut db);
                assert_eq!(db.processed_email_ids.contains("<c>"), only);
                assert_eq!(
                    db.cancelled_email_ids.len(),
                    if order == "commit" {
                        0
                    } else if only {
                        6
                    } else {
                        4
                    }
                );
                assert!(
                    g.pending_mail.is_empty()
                        && g.in_flight_email_ids.is_empty()
                        && g.reported_failed_email_ids.is_empty()
                );
                if !only {
                    g.persisted = db;
                    let mut new = d.request.clone();
                    new.task.task_id = "T555".into();
                    new.action = Action::Dispatch;
                    new.task.email_id = "<c>".into();
                    new.chain_seen_ids = reply;
                    let mut staging = Staging::open(root).unwrap();
                    assert!(reserve(&mut g, &new, &mut staging, |_| Err("disk".into())).is_err());
                    assert!(!g.persisted.processed_email_ids.contains("<c>"));
                    assert_eq!(g.persisted.sessions.len(), 1);
                    reserve(&mut g, &new, &mut staging, |_| Ok(())).unwrap();
                    assert_eq!(
                        g.persisted
                            .tasks
                            .iter()
                            .filter(|t| t.task_id == "T555")
                            .count(),
                        1
                    );
                    assert!(g.persisted.processed_email_ids.contains("<c>"))
                }
            }
        }
    }
    #[test]
    fn suspended_commit_peeks_and_consumes_after_save() {
        for explain in [true, false] {
            let (mut g, mut d) = setup();
            let r = &mut g.persisted.tasks[0];
            r.paused_state.as_mut().unwrap().failed_step_pos = 1;
            r.status = TaskStatus::Pending;
            g.suspended_email_tasks.insert("session".into(), vec![r.task_id.clone()]);
            if explain {
                d.request.task.steps.clear();
                d.request.task.description = "只补一条说明".into()
            }
            let mut journal = Staging::open(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
            assert!(commit(
                &mut g,
                "session",
                d.request.clone(),
                None,
                &mut journal,
                |_| Err("disk".into())
            )
            .is_err());
            assert!(g.persisted.processed_email_ids.is_empty());
            assert_eq!(g.suspended_email_tasks["session"][0],g.persisted.tasks[0].task_id);
            assert_eq!(g.persisted.tasks[0].paused_state.as_ref().unwrap().failed_step_pos, 1);
            let job = commit(&mut g, "session", d.request, None, &mut journal, |_| Ok(())).unwrap();
            assert_eq!(job.p.failed_step_pos, 1);
            assert_eq!(job.p.task.steps.len(), if explain { 2 } else { 4 });
            assert_eq!(
                job.p.task.steps[1].instruction.contains("只补一条说明"),
                explain
            );
            assert!(!g.suspended_email_tasks.contains_key("session"))
        }
    }
    #[test]
    fn storage_and_business_rejections_are_cancellable_without_a_receipt() {
        for storage in [true, false] {
            let (mut g, d) = setup();
            g.pending(d.clone(), Some("attempt".into()));
            let seen = mobile::revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
            let result = submit(
                &mut g,
                "session",
                "attempt",
                Some(if storage { &seen } else { "stale" }),
                Path::new(env!("CARGO_MANIFEST_DIR")),
                |_| if storage { Err("disk".into()) } else { Ok(()) },
            );
            assert!(matches!(result, Err(SubmitError::Storage(_))) == storage);
            assert_eq!(g.ephemeral_mail_notices.len(), usize::from(storage));
            assert_eq!(g.persisted.mail_notices.len(), usize::from(!storage));
            assert_eq!(g.notice_view().mail_notices.len(), 1);
            assert!(g.pending_mail[0].submission_token.is_none());
            assert!(g.persisted.processed_email_ids.is_empty());
            g.cancel(Some(&d), &["cancel".into()], true, |_| Ok(()))
                .unwrap();
            assert!(g.persisted.cancelled_email_ids.contains("<b>"));
            assert!(g.pending_mail.is_empty() && g.notice_view().mail_notices.is_empty());
        }
    }
    #[test]
    fn only_matching_threads_and_memory_aliases() {
        let (mut g, d) = setup();
        let mut next = d.source.clone();
        next.subject = "other".into();
        g.pending(d.clone(), None);
        assert!(g.previous(&next).is_none());
        next.subject = "Re: Work".into();
        assert!(g.previous(&next).is_some());
        next.references.push("done".into());
        g.persisted.processed_email_ids.insert("done".into());
        assert!(g.previous(&next).is_none());
        g.suppressed_technical_email_ids.insert("tech".into());
        g.aliases(
            vec![
                ("tech".into(), "uid:t".into()),
                ("<a>".into(), "uid:a".into()),
            ],
            vec![],
            |_| panic!(),
        )
        .unwrap();
        assert!(
            g.suppressed_technical_email_ids.contains("uid:t")
                && g.reported_failed_email_ids.contains("uid:a")
        );
        assert_eq!(g.persisted.processed_email_ids.len(), 1);
    }
}

#[cfg(test)]
mod evaluation;
