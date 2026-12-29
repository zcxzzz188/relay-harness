//! A session slot owns execution. Every entry point hands over the same checkpoint.
//! Only the original batch decides which delivery (if any) follows the final save.
use super::*;
use mobile::Origin;
use tokio::sync::watch;

// A turn can start from a chat message or from two independently resumed checkpoints.
// The owner takes one normal session slot. Peers wait only for that slot to be acquired,
// then each rechecks its own checkpoint. The last lease keeps unrelated work queued.
pub(super) type TurnLease = watch::Receiver<Option<u64>>;
type TurnOwner = watch::Sender<Option<u64>>;

pub(super) fn share_turn(
    g: &mut SharedInner,
    key: (String, String),
    generation: Option<u64>,
) -> (TurnOwner, Arc<TurnLease>) {
    let (owner, lease) = watch::channel(generation);
    let lease = Arc::new(lease);
    g.parallel_members.retain(|_, m| m.strong_count() > 0);
    g.parallel_members.insert(key, Arc::downgrade(&lease));
    (owner, lease)
}

pub(super) enum RetrySlot {
    Member(Arc<TurnLease>),
    Owner(SessionAcquireResult, Option<(TurnOwner, Arc<TurnLease>)>),
}

impl AppController {
    pub(super) fn reserve_retry_slot(&self, sid: &str, tid: &str, immediate: bool) -> RetrySlot {
        let mut g = self.inner.lock().unwrap();
        let key = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == tid && r.session_id.as_deref() == Some(sid))
            .and_then(|r| r.paused_state.as_ref())
            .filter(|p| {
                p.task.mode == ExecutionMode::Parallel
                    && p.task.steps.len() == 1
                    && p.task.steps[0].role == Some(StepRole::Execute)
                    && p.task.email_id.starts_with("local:")
            })
            .map(|p| (sid.to_owned(), p.muse_msg_id.clone()));
        if let Some(lease) = key
            .as_ref()
            .and_then(|k| g.parallel_members.get(k))
            .and_then(std::sync::Weak::upgrade)
        {
            let current = g.latest_local_gen.get(sid).copied().unwrap_or(0);
            if lease
                .borrow()
                .is_none_or(|generation| generation == current)
            {
                return RetrySlot::Member(lease);
            }
        }
        let slot = if immediate {
            self.session_locks.enqueue_immediate(sid)
        } else {
            self.session_locks.enqueue(sid)
        };
        RetrySlot::Owner(slot, key.map(|key| share_turn(&mut g, key, None)))
    }

    pub(super) async fn run_in_retry_slot<F, Fut>(
        &self,
        sid: &str,
        slot: RetrySlot,
        run: F,
    ) -> Result<(), String>
    where
        F: FnOnce(Option<u64>) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let (ticket, group) = match slot {
            RetrySlot::Member(lease) => {
                let mut ready = lease.as_ref().clone();
                let generation = *ready
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| "并行任务未启动")?;
                let result = run(generation).await;
                drop(lease);
                return result;
            }
            RetrySlot::Owner(ticket, group) => (ticket, group),
        };
        let _slot = match ticket {
            SessionAcquireResult::Immediate(guard) => guard,
            SessionAcquireResult::Queued(waiter) => waiter.wait().await,
        };
        let generation = group.as_ref().map(|(owner, _)| {
            let mut g = self.inner.lock().unwrap();
            let generation = *g.latest_local_gen.entry(sid.into()).or_default();
            owner.send_replace(Some(generation));
            generation
        });
        let result = run(generation).await;
        if let Some((owner, members)) = group {
            drop(members);
            owner.closed().await;
        }
        if generation.is_none_or(|n| self.is_latest_local_gen(sid, n)) {
            self.resume_suspended_email_task(sid).await;
        }
        result
    }
}

// The session map is keyed by agent, so a different model could otherwise
// resume the old CLI thread. Change only the claimed step's handle, in the claim save.
pub(super) fn reset_changed_model(
    session: &mut Session,
    before: &PausedTaskState,
    after: &DispatchTask,
) {
    let pos = before.failed_step_pos;
    let original = &before.task.steps[pos];
    let replacement = &after.steps[pos];
    // These attempts never lease the conversation's native handle. In particular,
    // changing reviewer must not detach a same-agent executor's thread.
    if after.mode == ExecutionMode::Loop
        || after.mode == ExecutionMode::Collab && replacement.role == Some(StepRole::Review)
        || after.mode == ExecutionMode::Parallel
            && after.steps.len() == 1
            && replacement.role.is_some()
    {
        return;
    }
    if original.agent != replacement.agent || original.model != replacement.model {
        session.native_sessions.remove(replacement.agent.key_name());
    }
}

pub(super) fn start(record: &mut TaskRecord, p: &PausedTaskState) {
    record.paused_state = Some(p.clone());
    Batch::resume(record, &p.task, &p.session_id, p.failed_step_pos);
    if let Some(b) = record.batches.last_mut() {
        b.control.queued = false;
        b.control.pause = false;
    }
    record.status = TaskStatus::Running;
    record.current_step = "已领取，准备执行".into();
    record.updated_at = now_str();
}

pub(super) fn notice(s: &mut Session, tid: &str, content: String) {
    let message = status_message(tid, content);
    s.updated_at.clone_from(&message.timestamp);
    s.messages.push(message);
}

fn status_message(tid: &str, content: String) -> ChatMessage {
    ChatMessage {
        id: next_message_id(),
        sender: ChatSender::Muse,
        timestamp: now_str(),
        content,
        task_id: Some(tid.into()),
        attachments: vec![],
        is_status: true,
        is_queued: false,
        process_events: vec![],
        process_duration_secs: None,
        turn_meta: None,
    }
}

pub(super) struct StepReply {
    pub step: TaskStep,
    pub result: agent::AgentRunResult,
    pub attachments: Vec<Attachment>,
    pub elapsed: u64,
    pub reported: Option<String>,
    pub acp_effort: Option<agent::AcpEffort>,
    pub save_native: bool,
}

fn sequence(events: &mut [ProcessEvent]) {
    for (index, event) in events.iter_mut().enumerate() {
        event.seq = Some(index as u64 + 1);
    }
}

impl StepReply {
    fn append(self, r: &mut TaskRecord, s: &mut Session, p: &PausedTaskState) {
        let Self {
            step,
            mut result,
            elapsed,
            attachments,
            reported,
            acp_effort,
            save_native,
        } = self;
        let id = next_message_id();
        let ts = now_str();
        let text = result.output.trim();
        sequence(&mut result.process_events);
        for line in stream_parser::format_events_for_log(&result.process_events) {
            r.logs.push(format!("[{ts}] {line}"));
        }
        r.logs.push(format!(
            "[{ts}] 步骤 {} ({}) 完成（用时 {} 秒，原生续接：{}，过程事件：{} 条，提取附件：{} 个），输出：\n{}",
            step.index, step.agent.display_name(), elapsed, if result.resumed_native_session { "是" } else { "否" },
            result.process_events.len(), attachments.len(), result.output
        ));
        let mut meta = collaboration::metadata(p, &step, "completed");
        if meta.mode.is_some() {
            meta.reported_model = reported.clone();
            meta.reported_effort = acp_effort.as_ref().and_then(|e| e.reported.clone());
        }
        if p.task.mode.paired() && step.role == Some(StepRole::Review) {
            meta.review = Some(collaboration::outcome(
                &s.messages,
                &r.task_id,
                step.agent,
                reported.as_deref(),
                if result.has_final_reply { text } else { "" },
            ));
        }
        if let Some(b) = r.batches.last_mut() {
            b.report(step.index, reported, acp_effort);
        }
        Batch::index(
            r,
            &p.task,
            &s.id,
            &step,
            &id,
            result.has_final_reply.then_some(text),
        );
        if let Some(native) = result.native_session_id.filter(|_| save_native) {
            s.native_sessions.insert(
                step.agent.key_name().into(),
                AgentNativeSession {
                    session_id: native,
                    last_synced_message_id: Some(id.clone()),
                },
            );
        }
        s.updated_at = ts.clone();
        s.messages.push(ChatMessage {
            id,
            timestamp: ts,
            sender: ChatSender::from(step.agent),
            task_id: Some(r.task_id.clone()),
            content: if text.is_empty() && meta.review.is_some() {
                "执行端未提供审查最终答复".into()
            } else if text.is_empty() {
                "已完成".into()
            } else {
                text.into()
            },
            attachments,
            is_status: false,
            is_queued: false,
            process_events: result.process_events,
            process_duration_secs: Some(elapsed),
            turn_meta: Some(meta),
        });
    }
}

// A failed write leaves both the reply index and the execution cursor at the last durable state.
pub(super) fn commit(
    db: &mut PersistedState,
    p: &PausedTaskState,
    reply: Option<StepReply>,
    transition: impl FnOnce(&mut TaskRecord, &mut Session),
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<(), String> {
    let mut next = db.clone();
    let r = next
        .tasks
        .iter_mut()
        .find(|r| {
            r.task_id == p.task.task_id
                && r.status == TaskStatus::Running
                && loop_mode::current(r, p)
                && r.batches
                    .last()
                    .is_some_and(|b| b.running(&p.session_id, &p.task))
        })
        .ok_or("当前步骤已经结束或被接手，请刷新对话。")?;
    let s = next
        .sessions
        .iter_mut()
        .find(|s| s.id == p.session_id)
        .ok_or("会话已删除")?;
    if let Some(reply) = reply {
        reply.append(r, s, p);
    }
    transition(r, s);
    r.updated_at = now_str();
    #[cfg(test)]
    if p.task.task_id == "T912"
        && std::env::var("HARNESS_DISPATCH_SMOKE_PHASE").as_deref() == Ok("unified")
    {
        return Err("模拟步骤写盘失败".into());
    }
    save(&next)?;
    *db = next;
    Ok(())
}

enum Delivery {
    Local,
    Phone(DispatchTask),
    Mail(PendingDoneEmail),
}

// Keep a generated archive for retrieval. The transport owns any unmoved temp file.
pub(super) fn archive(pending: &mut PendingDoneEmail) {
    if let Some(sid) = pending.session_id.as_deref() {
        for file in pending.attachments.iter_mut().filter(|a| a.is_temp) {
            let dir = config::session_attachments_dir(sid).join("returns");
            let path = dir.join(format!("{}.zip", next_attachment_id()));
            if fs::create_dir_all(&dir).is_ok()
                && !path.exists()
                && fs::rename(&file.file_path, &path).is_ok()
            {
                file.file_path = path.to_string_lossy().into_owned();
                file.is_temp = false;
            }
        }
    }
}

#[derive(Clone)]
struct Job {
    allowed: Vec<AgentKind>,
    config: AppConfig,
    workdir: PathBuf,
    origin: Origin,
    trigger: Option<String>,
    auto_resume: bool,
    generation: u64,
}

pub(super) fn remaining(p: &PausedTaskState) -> Vec<usize> {
    (p.failed_step_pos..p.task.steps.len())
        .filter(|&pos| {
            !p.completed_outputs
                .iter()
                .any(|o| o.step_index == p.task.steps[pos].index)
        })
        .collect()
}

pub(super) fn advance(p: &mut PausedTaskState, reply: &StepReply) {
    let step = &reply.step;
    let result = &reply.result;
    let review = p.review_step_indices.contains(&step.index);
    p.notes.extend(result.notes.iter().cloned());
    p.collected_events
        .extend(result.process_events.iter().cloned());
    p.completed_outputs.push(CompletedStepOutput {
        step_index: step.index,
        agent: step.agent,
        is_review_step: review,
        output: if p.task.mode.paired() && review && !result.has_final_reply {
            "执行端未确认审查最终答复".into()
        } else {
            step_result(
                step.agent,
                review,
                result.has_final_reply,
                result.output.clone(),
            )
        },
    });
    p.completed_outputs.sort_by_key(|o| o.step_index);
    if let Some(next) = remaining(p).first().copied() {
        if next != p.failed_step_pos {
            p.partial_progress_summary.clear();
            if let Some(wait) = &mut p.quota_wait {
                if let Some(extra) = wait.parallel.remove(&p.task.steps[next].index) {
                    wait.account = extra.account;
                    wait.pool = extra.pool;
                    wait.native_session_id = extra.native_session_id;
                    p.partial_progress_summary = extra.actions;
                } else {
                    p.quota_wait = None;
                }
            }
        }
        p.failed_step_pos = next;
        p.failed_agent = p.task.steps[next].agent;
    }
}

impl SharedInner {
    pub(super) fn owns_loop_attempt(&self, p: &PausedTaskState) -> bool {
        self.persisted
            .tasks
            .iter()
            .any(|r| r.task_id == p.task.task_id && loop_mode::current(r, p))
    }

    pub(super) fn execution_notice(&mut self, sid: &str, tid: &str, reason: String) {
        let text = format!("未能继续执行，请核实进度后再试。{reason}");
        self.poller_status.clone_from(&text);
        self.execution_notices
            .insert(tid.into(), (sid.into(), status_message(tid, text)));
    }
}

impl AppController {
    pub(super) fn execution_error(&self, sid: &str, tid: &str, reason: String) {
        let mut g = self.inner.lock().unwrap();
        g.execution_notice(sid, tid, reason);
        drop(g);
        self.emit_snapshot();
    }

    pub(super) async fn execute_unified_job(
        &self,
        mut p: PausedTaskState,
        allowed: Vec<AgentKind>,
        trigger: Option<String>,
        auto_resume: bool,
        generation: Option<u64>,
    ) {
        let result = self
            .run_claimed(&mut p, allowed, trigger, auto_resume, generation)
            .await;
        if let Err(reason) = result {
            self.execution_error(&p.session_id, &p.task.task_id, reason);
        }
    }

    async fn run_claimed(
        &self,
        p: &mut PausedTaskState,
        mut allowed: Vec<AgentKind>,
        trigger: Option<String>,
        auto_resume: bool,
        generation: Option<u64>,
    ) -> Result<(), String> {
        let sid = &p.session_id;
        let tid = &p.task.task_id;
        let (origin, config, root, generation) = {
            let g = self.inner.lock().unwrap();
            let db = &g.persisted;
            let r = db
                .tasks
                .iter()
                .find(|r| &r.task_id == tid && r.status == TaskStatus::Running)
                .ok_or("任务已经停止，请刷新对话。")?;
            let s = db
                .sessions
                .iter()
                .find(|s| &s.id == sid)
                .ok_or("会话已删除")?;
            let origin = mobile::origin(r, Some(&p.task));
            allowed.retain(|a| s.allowed_agents.contains(a));
            let root = if remaining(p)
                .iter()
                .any(|&pos| !allowed.contains(&p.task.steps[pos].agent))
            {
                Err("会话准入已变化，请核实后接手。".into())
            } else if origin == Origin::PhoneOnly {
                mobile::validate_target(db, s, r)
            } else {
                resolve_session_workdir_in_state(db, sid)
            };
            (
                origin,
                g.config.clone(),
                root,
                generation.unwrap_or_else(|| g.latest_local_gen.get(sid).copied().unwrap_or(0)),
            )
        };
        let workdir = match root {
            Ok(root) => root,
            Err(reason) => return self.pause_unavailable(p, reason),
        };
        let job = Job {
            origin,
            config,
            workdir,
            allowed,
            trigger,
            auto_resume,
            generation,
        };
        let pending = remaining(p);
        if pending.is_empty() {
            return self.finish_job(&job, p, None, None).await;
        }
        if p.task.mode == ExecutionMode::Parallel && pending.len() > 1 {
            return self.run_existing_parallel(&job, p, pending).await;
        }
        let first = pending[0];
        while let Some(pos) = remaining(p).first().copied() {
            if !job.workdir.is_dir() {
                return self.pause_unavailable(
                    p,
                    format!(
                        "项目目录不可用（{}），请恢复原目录后接手。",
                        job.workdir.display()
                    ),
                );
            }
            let yield_now = {
                let g = self.inner.lock().unwrap();
                let r = g
                    .persisted
                    .tasks
                    .iter()
                    .find(|r| r.task_id == p.task.task_id)
                    .ok_or("任务已删除")?;
                if !loop_mode::current(r, p) {
                    return Ok(());
                }
                r.batches.last().is_some_and(|b| b.control.pause)
                    || g.latest_local_gen.get(&p.session_id).copied().unwrap_or(0) != job.generation
                    || (job.origin != Origin::LocalOnly
                        && (self.session_locks.has_urgent_waiter(&p.session_id)
                            || pos != first
                                && g.yield_after_step.get(&p.session_id).copied().unwrap_or(0) > 0))
            };
            if yield_now {
                return self.yield_job(&job, p, None);
            }
            let result = self.run_position(&job, p, pos, pos == first).await;
            if p.loop_attempt.is_some() && !self.inner.lock().unwrap().owns_loop_attempt(p) {
                return Ok(());
            }
            match result {
                Ok(reply) => {
                    advance(p, &reply);
                    if p.task.mode == ExecutionMode::Loop {
                        if !self.save_loop_reply(p, reply, &job.workdir)? {
                            return Ok(());
                        }
                        continue;
                    }
                    if remaining(p).is_empty() {
                        return self.finish_job(&job, p, Some(reply), None).await;
                    }
                    self.save_progress(p, reply)?;
                }
                Err(fail) => return self.fail_job(&job, p, pos, fail).await,
            }
        }
        Ok(())
    }

    fn pause_unavailable(&self, p: &mut PausedTaskState, reason: String) -> Result<(), String> {
        p.quota_wait = None;
        p.failure_reason.clone_from(&reason);
        let mut g = self.inner.lock().unwrap();
        commit(
            &mut g.persisted,
            p,
            None,
            |r, s| {
                mobile::boundary(r, p.clone());
                r.current_step.clone_from(&reason);
                notice(s, &r.task_id, reason);
            },
            config::save_state,
        )?;
        drop(g);
        self.emit_snapshot();
        Ok(())
    }

    async fn run_position(
        &self,
        job: &Job,
        p: &PausedTaskState,
        pos: usize,
        first: bool,
    ) -> Result<StepReply, StepFailure> {
        let task = &p.task;
        let step = &task.steps[pos];
        let local = job.origin == Origin::LocalOnly;
        let review = p.review_step_indices.contains(&step.index);
        let serial = task.mode != ExecutionMode::Parallel;
        let isolate = task.mode == ExecutionMode::Loop
            || (local && !serial && task.steps.len() == 1)
            || (serial
                && review
                && (task.mode == ExecutionMode::Collab
                    || p.completed_outputs
                        .iter()
                        .any(|o| !o.is_review_step && o.agent == step.agent)));
        let prior_review = task.mode != ExecutionMode::Loop
            && serial
            && (p.completed_outputs.iter().any(|o| o.is_review_step)
                || p.review_step_indices.iter().any(|&r| r < step.index));
        let history = self.get_session_messages_snapshot(&p.session_id);
        let loop_inputs = if task.mode == ExecutionMode::Loop {
            let g = self.inner.lock().unwrap();
            g.persisted
                .tasks
                .iter()
                .find(|r| r.task_id == task.task_id)
                .and_then(|r| r.loop_state.as_ref())
                .map(|l| loop_mode::inputs(p, &history, l))
        } else {
            None
        };
        let attachments = loop_inputs
            .as_deref()
            .or_else(|| {
                history
                    .iter()
                    .find(|m| m.id == p.muse_msg_id && local)
                    .map(|m| m.attachments.as_slice())
            })
            .unwrap_or_default();
        let exclude = if task.mode == ExecutionMode::Loop {
            Some(p.muse_msg_id.as_str())
        } else if first && job.trigger.is_some() {
            job.trigger.as_deref()
        } else if local {
            Some(p.muse_msg_id.as_str())
        } else if job.auto_resume {
            None
        } else if !serial || pos == 0 {
            Some(p.muse_msg_id.as_str())
        } else {
            None
        };
        // All parallel members see the same conversation as of the common trigger.
        // The reviewer receives the committed execution explicitly, once, outside the history budget.
        let history = if local
            && (task.mode == ExecutionMode::Loop
                || task.mode == ExecutionMode::Parallel
                || task.mode == ExecutionMode::Collab && review)
        {
            &history[..history
                .iter()
                .position(|m| m.id == p.muse_msg_id)
                .map_or(history.len(), |i| i + 1)]
        } else {
            &history[..]
        };
        let previous_outputs = p
            .completed_outputs
            .iter()
            .filter(|o| {
                local
                    && serial
                    && o.step_index < step.index
                    && (task.mode != ExecutionMode::Loop
                        || review && o.step_index + 1 == step.index)
            })
            .map(|o| (o.step_index, o.agent, o.output.clone()))
            .collect::<Vec<_>>();
        self.execute_step_with_progress_and_fallback(
            &p.session_id,
            p,
            step,
            pos + 1,
            task.steps.len(),
            &previous_outputs,
            history,
            exclude,
            attachments,
            &job.allowed,
            &job.config,
            &job.workdir,
            isolate,
            prior_review,
            Some(job.generation),
            local,
        )
        .await
    }

    fn save_loop_reply(
        &self,
        p: &mut PausedTaskState,
        reply: StepReply,
        root: &Path,
    ) -> Result<bool, String> {
        let review = reply.step.role == Some(StepRole::Review);
        {
            let mut g = self.inner.lock().unwrap();
            if !g.owns_loop_attempt(p) {
                return Ok(false);
            }
            commit(
                &mut g.persisted,
                p,
                Some(reply),
                |r, s| loop_mode::reply(r, s, p.clone(), root),
                config::save_state,
            )?;
            let r = g
                .persisted
                .tasks
                .iter()
                .find(|r| r.task_id == p.task.task_id)
                .unwrap();
            if review {
                loop_mode::sync_verdict(r);
            } else {
                *p = r.paused_state.clone().unwrap();
            }
        }
        self.flush_task_log_file(&p.task.task_id);
        self.emit_snapshot();
        if !review {
            return Ok(true);
        }
        // Let a stop, amendment or restart see the committed verdict before claiming more work.
        let next = loop_mode::decide(
            &mut self.inner.lock().unwrap().persisted,
            p,
            config::save_state,
        )?;
        self.emit_snapshot();
        if let Some(next) = next {
            *p = next;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn save_progress(&self, p: &PausedTaskState, reply: StepReply) -> Result<(), String> {
        let index = reply.step.index;
        let mut g = self.inner.lock().unwrap();
        commit(
            &mut g.persisted,
            p,
            Some(reply),
            |r, _| {
                let next = &p.task.steps[p.failed_step_pos];
                mobile::next_step(r, &p.task, next);
                r.paused_state = Some(p.clone());
                r.current_step = format!("已完成步骤 {index}，下一步为第 {} 步", next.index);
            },
            config::save_state,
        )?;
        // The finished run was removed before this commit advanced the surviving runs' target.
        let still_running = g.live_runs.iter().any(|run| run.task_id == p.task.task_id);
        drop(g);
        if still_running {
            self.emit_live_runs();
        }
        self.after_reply(p, index);
        Ok(())
    }

    fn after_reply(&self, p: &PausedTaskState, index: usize) {
        if let Some(o) = p
            .completed_outputs
            .iter()
            .find(|o| o.step_index == index && o.is_review_step)
        {
            let details = if p.task.mode == ExecutionMode::Collab {
                collaboration::verdict(&o.output)
            } else {
                extract_review_verdict_details(&o.output)
            };
            self.write_task_verdict_file(&p.session_id, &p.task.task_id, index, o.agent, details);
        }
        self.flush_task_log_file(&p.task.task_id);
        self.emit_snapshot();
    }

    // Retain the legacy multi-step mode. It uses the same reply and checkpoint commit as serial jobs.
    async fn run_existing_parallel(
        &self,
        job: &Job,
        p: &mut PausedTaskState,
        positions: Vec<usize>,
    ) -> Result<(), String> {
        let mut set = JoinSet::new();
        let mut ids = HashMap::new();
        let initial = Arc::new(p.clone());
        for pos in positions {
            let c = self.clone();
            let state = initial.clone();
            let settings = job.clone();
            let handle =
                set.spawn(async move { (pos, c.run_position(&settings, &state, pos, true).await) });
            ids.insert(handle.id(), pos);
        }
        let mut errors = vec![];
        while let Some(result) = set.join_next().await {
            let (pos, result) = match result {
                Ok(v) => v,
                Err(e) => {
                    let pos = ids[&e.id()];
                    (
                        pos,
                        Err(StepFailure {
                            agent: p.task.steps[pos].agent,
                            error: format!("并发步骤异常：{e}"),
                            quota_wait: None,
                            process_events: vec![],
                            duration_secs: None,
                            interrupted: false,
                            preempted: false,
                        }),
                    )
                }
            };
            match result {
                Ok(reply) => {
                    advance(p, &reply);
                    if remaining(p).is_empty() {
                        return self.finish_job(job, p, Some(reply), None).await;
                    }
                    self.save_progress(p, reply)?;
                }
                Err(fail) => errors.push((pos, fail)),
            }
        }
        let preempted = errors.iter().any(|(_, f)| f.preempted);
        let interrupted = errors.iter().any(|(_, f)| f.interrupted);
        if let Some((pos, mut fail)) = quota_recovery::parallel_failure(errors, &p.task.steps) {
            fail.interrupted = interrupted;
            fail.preempted = preempted && !interrupted;
            self.fail_job(job, p, pos, fail).await?;
        }
        Ok(())
    }

    async fn fail_job(
        &self,
        job: &Job,
        p: &mut PausedTaskState,
        pos: usize,
        mut fail: StepFailure,
    ) -> Result<(), String> {
        p.failed_step_pos = pos;
        p.failed_agent = fail.agent;
        p.failure_reason.clone_from(&fail.error);
        p.partial_progress_summary = extract_partial_progress_from_events(&fail.process_events);
        sequence(&mut fail.process_events);
        if p.task.mode == ExecutionMode::Loop && (fail.interrupted || fail.preempted) {
            return self.yield_job(job, p, Some(fail));
        }
        if fail.interrupted {
            return self.finish_job(job, p, None, Some(fail)).await;
        }
        if fail.preempted {
            return self.yield_job(job, p, Some(fail));
        }
        p.quota_wait = fail.quota_wait.take();
        if p.quota_wait.is_some() {
            p.pause_reason = PauseReason::Unknown;
            self.persist_quota_pause(p.clone(), fail.process_events, fail.duration_secs);
            return Ok(());
        }
        p.pause_reason = PauseReason::StepFailed;
        let reason = format_paused_task_notice(p, job.origin == Origin::LocalOnly);
        let mut g = self.inner.lock().unwrap();
        commit(
            &mut g.persisted,
            p,
            None,
            |r, s| {
                mobile::boundary(r, p.clone());
                r.current_step = format!("步骤 {} 失败，等待接手", p.task.steps[pos].index);
                r.logs.push(format!("{}：{}", r.current_step, fail.error));
                notice(s, &r.task_id, reason);
                let msg = s.messages.last_mut().unwrap();
                msg.turn_meta = Some(collaboration::metadata(p, &p.task.steps[pos], "failed"));
                msg.sender = ChatSender::from(fail.agent);
                msg.is_status = false;
                msg.process_events = fail.process_events;
                msg.process_duration_secs = fail.duration_secs;
            },
            config::save_state,
        )?;
        drop(g);
        self.flush_task_log_file(&p.task.task_id);
        self.emit_snapshot();
        Ok(())
    }

    fn yield_job(
        &self,
        job: &Job,
        p: &mut PausedTaskState,
        fail: Option<StepFailure>,
    ) -> Result<(), String> {
        let pos = p.failed_step_pos;
        let step = p.task.steps[pos].index;
        p.quota_wait = None;
        p.pause_reason = PauseReason::StepBoundary;
        p.failed_agent = p.task.steps[pos].agent;
        let mut suspend = false;
        let mut g = self.inner.lock().unwrap();
        commit(
            &mut g.persisted,
            p,
            None,
            |r, s| {
                let pause =
                    r.loop_state.is_some() || r.batches.last().is_some_and(|b| b.control.pause);
                if let Some(f) = fail.filter(|f| {
                    !f.process_events.is_empty() || p.task.mode != ExecutionMode::Serial
                }) {
                    notice(
                        s,
                        &r.task_id,
                        if pause {
                            "步骤已暂停"
                        } else {
                            "步骤被新消息打断"
                        }
                        .into(),
                    );
                    let m = s.messages.last_mut().unwrap();
                    if p.task.mode != ExecutionMode::Serial {
                        m.turn_meta = Some(collaboration::metadata(
                            p,
                            &p.task.steps[p.failed_step_pos],
                            if f.interrupted || !r.batches.last().is_some_and(|b| b.control.pause) {
                                "stopped"
                            } else {
                                "paused"
                            },
                        ));
                        m.sender = ChatSender::from(f.agent);
                    }
                    m.process_events = f.process_events;
                    m.process_duration_secs = f.duration_secs;
                }
                if pause {
                    let mut checkpoint = p.clone();
                    checkpoint.failure_reason = "已按要求暂停，确认后可继续。".into();
                    mobile::boundary(r, checkpoint);
                } else if job.origin == Origin::LocalOnly {
                    r.status = TaskStatus::Interrupted;
                    r.paused_state = None;
                    Batch::finish(r, "interrupted");
                    r.current_step = "被新消息打断".into();
                } else {
                    suspend = true;
                    r.status = TaskStatus::Pending;
                    r.paused_state = Some(p.clone());
                    Batch::finish(r, "suspended");
                    r.current_step = format!("新消息完成后从步骤 {step} 自动恢复");
                }
                r.logs.push(r.current_step.clone());
            },
            config::save_state,
        )?;
        if suspend {
            g.suspended_email_tasks
                .entry(p.session_id.clone())
                .or_default()
                .push(p.task.task_id.clone());
        }
        drop(g);
        self.emit_snapshot();
        Ok(())
    }

    async fn finish_job(
        &self,
        job: &Job,
        p: &PausedTaskState,
        reply: Option<StepReply>,
        failure: Option<StepFailure>,
    ) -> Result<(), String> {
        let interrupted = failure.is_some();
        let delivery = self.prepare_delivery(job, p, interrupted).await;
        let index = reply.as_ref().map(|v| v.step.index);
        let mut pending = None;
        let mut g = self.inner.lock().unwrap();
        commit(
            &mut g.persisted,
            p,
            reply,
            |r, s| {
                if !interrupted
                    && p.task.mode == ExecutionMode::Collab
                    && collaboration::pending_review(r, s, p)
                {
                    return;
                }
                r.paused_state = None;
                r.status = if interrupted {
                    TaskStatus::Interrupted
                } else {
                    TaskStatus::Completed
                };
                r.current_step = if interrupted {
                    "用户中断"
                } else {
                    "已完成"
                }
                .into();
                if let Some(f) = failure {
                    notice(
                        s,
                        &r.task_id,
                        format!(
                            "用户打断了步骤 {}（{}），已停止执行，保留已写入的文件。",
                            p.task.steps[p.failed_step_pos].index,
                            f.agent.display_name()
                        ),
                    );
                    let m = s.messages.last_mut().unwrap();
                    if p.task.mode != ExecutionMode::Serial {
                        m.turn_meta = Some(collaboration::metadata(
                            p,
                            &p.task.steps[p.failed_step_pos],
                            if f.interrupted || !r.batches.last().is_some_and(|b| b.control.pause) {
                                "stopped"
                            } else {
                                "paused"
                            },
                        ));
                        m.sender = ChatSender::from(f.agent);
                    }
                    m.process_events = f.process_events;
                    m.process_duration_secs = f.duration_secs;
                }
                match delivery {
                    Delivery::Local => Batch::finish(
                        r,
                        if interrupted {
                            "interrupted"
                        } else {
                            "completed"
                        },
                    ),
                    Delivery::Phone(task) => mobile::finish_phone(r, &task, interrupted),
                    Delivery::Mail(mail) => {
                        Batch::delivery(r, &mail, "sending");
                        r.pending_done = Some(mail.clone());
                        r.current_step = "正在发送 DONE 邮件".into();
                        pending = Some(mail);
                    }
                }
            },
            config::save_state,
        )?;
        drop(g);
        if let Some(index) = index {
            self.after_reply(p, index);
        } else {
            self.emit_snapshot();
        }
        if let Some(mail) = pending {
            self.spawn_done_sender(p.task.task_id.clone(), mail, None);
        }
        Ok(())
    }

    async fn prepare_delivery(
        &self,
        job: &Job,
        p: &PausedTaskState,
        interrupted: bool,
    ) -> Delivery {
        if !matches!(job.origin, Origin::MailDone | Origin::PhoneOnly) {
            return Delivery::Local;
        }
        let phone = job.origin == Origin::PhoneOnly;
        let task = &p.task;
        if phone
            && (interrupted || !matches!(task.return_files, Some(ReturnFilesSpec::ReviewNeeded)))
        {
            return Delivery::Phone(task.clone());
        }
        let task_id = task.task_id.clone();
        let workdir = &job.workdir;
        let allowed_agents = &job.allowed;
        let config_snapshot = &job.config;
        let outputs = &p.completed_outputs;
        let all_events = &p.collected_events;
        let mut notes = p.notes.clone();
        let (mut review_conclusion, has_review_step) = resolve_done_review_conclusion(outputs);
        let legacy_tuples = outputs
            .iter()
            .map(|o| (o.step_index, o.agent, o.output.clone()))
            .collect::<Vec<_>>();
        let artifact_location = extract_artifact_location(&legacy_tuples, workdir);
        let mut summary = summarize_outputs_preserving_review(task, outputs);
        let bundle = if interrupted {
            let step = task.steps[p.failed_step_pos].index;
            let agent = p.failed_agent.display_name();
            let reason = format!("步骤 {step}（{agent}）已被用户中断");
            summary = if outputs.is_empty() {
                reason
            } else {
                format!("{summary} | {reason}")
            };
            if !has_review_step {
                review_conclusion = "未执行（用户中断）";
            }
            notes.push(format!("用户中断（用户打断了步骤 {step} - {agent}）"));
            done_bundle::DoneBundleResult {
                attachments: vec![],
                attachments_line: "无".into(),
                omitted_files: vec![],
                notes: vec![],
            }
        } else {
            match &task.return_files {
                None => done_bundle::DoneBundleResult {
                    attachments: Vec::new(),
                    attachments_line: "无".to_string(),
                    omitted_files: Vec::new(),
                    notes: Vec::new(),
                },
                Some(ReturnFilesSpec::Explicit(paths)) => {
                    self.update_task(&task_id, |rec| {
                        rec.current_step = "正在整理 DONE 返回文件".to_string();
                    });
                    done_bundle::prepare_done_attachments(&task_id, paths, &workdir)
                }
                Some(ReturnFilesSpec::ReviewNeeded) => {
                    self.update_task(&task_id, |rec| {
                        rec.current_step = "正在确定评审所需返回文件".to_string();
                    });
                    let mut selected_paths = review_paths(&outputs, &workdir, phone);

                    if selected_paths.is_empty() && allowed_agents.contains(&AgentKind::Gpt) {
                        let ws_files = done_bundle::list_workspace_files_for_review(&workdir, 120);
                        if !ws_files.is_empty() {
                            let (eff, model) = router::resolve_effort_and_model(
                                AgentKind::Gpt,
                                Some(EffortLevel::Low),
                            );
                            let pick_prompt = format!(
                                    "任务：{}\n本轮结果摘要：{}\n工作区候选文件（已过滤依赖与构建目录）：\n{}\n\n请只按重要程度从高到低挑选评审真正需要的文件路径（不要修改文件，不要执行命令），严格按如下格式输出：\n返回文件列表：\n- 相对路径",
                                    task.description.trim(),
                                    summary,
                                    ws_files.join("\n")
                                );
                            let pick_step = TaskStep {
                                role: None,
                                index: task.steps.len() + 1,
                                agent: AgentKind::Gpt,
                                instruction: pick_prompt,
                                model,
                                effort: EffortLevel::Low,
                                effective_effort: eff,
                                auto_routed: false,
                                explicit_model: None,
                                explicit_effort: Some("low".into()),
                            };
                            let pick_task = DispatchTask {
                                task_id: task.task_id.clone(),
                                description: String::new(),
                                mode: ExecutionMode::Serial,
                                steps: vec![pick_step.clone()],
                                requirements: String::new(),
                                expected_return: String::new(),
                                checkpoints: String::new(),
                                reply_to: String::new(),
                                email_id: format!("local:pick_{}", task.task_id),
                                session_name: None,
                                project_name: None,
                                allowed_agents: None,
                                return_files: None,
                                clear_return_files: false,
                                raw_attachments: Vec::new(),
                                dispatch_attachments: Vec::new(),
                                dispatch_attachment_notes: Vec::new(),
                                dispatch_attachment_total_count: 0,
                                send_mode: Default::default(),
                                takeover: None,
                            };
                            let pick_ctx = StepExecutionContext {
                                local_chat: true,
                                ..Default::default()
                            };
                            let log_ctrl = self.clone();
                            let log_tid = task_id.clone();
                            let pick_policy = StepTimeoutPolicy {
                                idle_timeout: Duration::from_secs(90),
                                max_duration: Duration::from_secs(90),
                                watchdog_enabled: false,
                                ..StepTimeoutPolicy::default()
                            };
                            if let Ok(pick_res) = agent::run_step_with_hooks_and_policy(
                                &pick_task,
                                &pick_step,
                                &[],
                                &pick_ctx,
                                &config_snapshot,
                                &workdir,
                                &StepHooks::default(),
                                pick_policy,
                                move |m| log_ctrl.append_log(&log_tid, m),
                            )
                            .await
                            {
                                selected_paths =
                                    selected_review_files(&pick_res.output, &workdir, phone);
                            }
                        }
                    }

                    if selected_paths.is_empty() {
                        selected_paths =
                            done_bundle::fallback_modified_files_from_events(&all_events, &workdir);
                        if !selected_paths.is_empty() {
                            notes.push(
                                "GPT 未输出返回文件列表，已自动附带本轮新增/修改的文件".to_string(),
                            );
                        }
                    }

                    if phone {
                        let mut delivery = task.clone();
                        delivery.return_files = Some(ReturnFilesSpec::Explicit(
                            selected_paths
                                .iter()
                                .map(|p| {
                                    workdir
                                        .join(p)
                                        .display()
                                        .to_string()
                                        .trim_start_matches(r"\\?\")
                                        .to_owned()
                                })
                                .collect(),
                        ));
                        return Delivery::Phone(delivery);
                    }
                    done_bundle::prepare_done_attachments(&task_id, &selected_paths, &workdir)
                }
            }
        };
        notes.extend(bundle.notes);
        if let Some(att_note) = format_dispatch_attachments_done_note(task) {
            notes.insert(0, att_note);
        }
        if let Some(note) = &p.project_note {
            notes.insert(0, note.clone());
        }
        notes.insert(
            0,
            format!("会话：{}", self.get_session_title(&p.session_id)),
        );
        let body = format_done_body(
            &task_id,
            &summary,
            &artifact_location,
            review_conclusion,
            &bundle.attachments_line,
            &bundle.omitted_files,
            &notes.join("；"),
        );
        let mut mail = PendingDoneEmail {
            reply_to: task.reply_to.clone(),
            subject: format_done_subject(&task_id),
            body,
            summary,
            review_conclusion: review_conclusion.to_string(),
            has_gpt_review: has_review_step,
            session_id: Some(p.session_id.clone()),
            attachments: bundle.attachments,
            final_status: Some(if interrupted {
                TaskStatus::Interrupted
            } else {
                TaskStatus::Completed
            }),
            message_id: Some(dispatch_done_message_id(task)),
            permanent_failure: false,
            dispatch_email_id: Some(task.email_id.clone()),
        };
        archive(&mut mail);
        Delivery::Mail(mail)
    }
}

#[test]
fn local_prompt_and_handoff_only_include_the_users_identifiers() {
    let mut p = super::overhaul_tests::paused_record().paused_state.unwrap();
    p.task.task_id = "run_456_internal".into();
    p.task.steps[0].instruction = "请查 T469-note.md".into();
    let original = agent::build_raw_prompt(&p.task, &p.task.steps[0], &[], true);
    let (status, task) = prepare_takeover(
        &mut p,
        AgentKind::Gpt,
        None,
        None,
        (None, None),
        Some("再对照 T469-other.md"),
        None,
        true,
    );
    let resumed = agent::build_raw_prompt(&task, &task.steps[0], &[], true);
    for text in [&original, &resumed, &status] {
        assert!(!text.contains(&task.task_id), "{text}");
    }
    let with_prior = agent::build_raw_prompt(
        &task,
        &task.steps[1],
        &[(1, AgentKind::Gpt, "前一步结果".into())],
        true,
    );
    assert!(with_prior.contains("前一步结果") && !with_prior.contains(&task.task_id));
    assert!(original.contains("T469-note.md"));
    assert!(resumed.contains("T469-note.md"));
    assert_eq!(resumed.matches("T469-other.md").count(), 1);
    assert!(agent::build_raw_prompt(&task, &task.steps[0], &[], false).contains(&task.task_id));
}

#[test]
fn failed_reply_save_rolls_back_history_index_native_and_checkpoint() {
    use serde_json::json;
    let mut r = super::overhaul_tests::paused_record();
    mobile::latch_paused_origin(&mut r);
    let mut p = r.paused_state.take().unwrap();
    p.task.mode = ExecutionMode::Serial;
    p.completed_outputs.clear();
    start(&mut r, &p);
    let mut db=PersistedState{tasks:vec![r],sessions:vec![serde_json::from_value(json!({
        "id":"session","title":"test","allowed_agents":["Gpt","Gemini"],"created_at":"a","updated_at":"b","messages":[]
    })).unwrap()],..Default::default()};
    let before = json!(db);
    let reply=StepReply{
        step:p.task.steps[0].clone(),elapsed:5,reported:Some("model".into()),acp_effort:None,attachments:vec![],save_native:true,
        result:agent::AgentRunResult{has_final_reply:true,output:"written".into(),used_fallback_model:false,notes:vec![],
            native_session_id:Some("native".into()),resumed_native_session:false,
            process_events:vec![serde_json::from_value(json!({"id":"e","kind":"Thinking","status":"Running","timestamp":"t","title":"核对"})).unwrap()]}
    };
    advance(&mut p, &reply);
    let result = commit(
        &mut db,
        &p,
        Some(reply),
        |r, _| {
            mobile::next_step(r, &p.task, &p.task.steps[1]);
            r.paused_state = Some(p.clone());
        },
        |next| {
            let r = &next.tasks[0];
            let saved = r.paused_state.as_ref().unwrap();
            assert_eq!(saved.failed_step_pos, 1);
            assert_eq!(saved.completed_outputs[0].output, "written");
            let session = &next.sessions[0];
            let m = &session.messages[0];
            assert_eq!(m.content, "written");
            assert_eq!(m.process_events[0].seq, Some(1));
            assert_eq!(json!(r.batches[0])["steps"][0]["reply"], m.id);
            assert_eq!(
                session
                    .native_sessions
                    .values()
                    .next()
                    .unwrap()
                    .last_synced_message_id
                    .as_ref(),
                Some(&m.id)
            );
            Err("disk".into())
        },
    );
    assert!(result.is_err());
    assert_eq!(json!(db), before);
}

#[test]
fn suspended_restart_has_one_manual_checkpoint_and_no_mail_queue_entry() {
    let mut r = super::overhaul_tests::paused_record();
    mobile::latch_paused_origin(&mut r);
    let p = r.paused_state.take().unwrap();
    start(&mut r, &p);
    r.status = TaskStatus::Pending;
    Batch::finish(&mut r, "suspended");
    let mut db = PersistedState {
        tasks: vec![r],
        ..Default::default()
    };
    mobile::on_restart(&mut db);
    let saved = serde_json::to_value(&db).unwrap();
    mobile::on_restart(&mut db);
    assert_eq!(serde_json::to_value(&db).unwrap(), saved);
    let r = &db.tasks[0];
    assert_eq!(r.status, TaskStatus::Paused);
    assert!(!r.batches[0].suspended(&p.session_id, &p.task));
    assert!(matches!(
        r.paused_state.as_ref().unwrap().pause_reason,
        PauseReason::RecoveryInterrupted
    ));
    assert!(mail_recovery::queued(&db).is_empty());
}
