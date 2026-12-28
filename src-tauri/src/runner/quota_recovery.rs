use super::*;
use crate::codex_accounts::AccountStore;
use crate::quota::{Availability, Check, QuotaTarget, QuotaWait};
use chrono::Utc;

fn local_checkpoint(original: &DispatchTask, step: &TaskStep) -> DispatchTask {
    // Parallel replies are independent. Serial participants after this step haven't run yet.
    let mut task = original.clone();
    task.steps.retain(|s| s.index == step.index
        || original.mode == ExecutionMode::Serial && s.index > step.index);
    task.mode = ExecutionMode::Serial;
    task
}

fn local_parallel_checkpoint(original: &DispatchTask, step_indices: &[usize]) -> DispatchTask {
    let mut task = original.clone();
    task.steps.retain(|s| step_indices.contains(&s.index));
    task.mode = if task.steps.len() > 1 {
        ExecutionMode::Parallel
    } else {
        ExecutionMode::Serial
    };
    task
}

pub(crate) fn resolve_check_availability(
    check: &Check,
    gpt: Option<&Result<Availability, String>>,
    gemini: Option<&crate::usage::Usage>,
    now: i64,
) -> Result<Availability, String> {
    if check.targets.is_empty() {
        return gpt
            .cloned()
            .unwrap_or_else(|| Err("未确定额度恢复目标".into()));
    }
    let mut waiting_account: Option<String> = None;
    let mut waiting_reset: Option<i64> = None;
    let mut waiting_unknown = false;
    let mut first_error: Option<String> = None;
    let mut saw_unavailable = false;

    for target in &check.targets {
        let outcome = match target {
            QuotaTarget::Gpt => gpt
                .cloned()
                .unwrap_or_else(|| Err("未查询 Codex 官方用量".into())),
            QuotaTarget::Gemini { pool } => {
                crate::usage::gemini_pool_availability(gemini, pool, now, true)
            }
        };
        match outcome {
            Ok(Availability::Ready) => {}
            Ok(Availability::Waiting {
                account,
                reset_at,
                unknown,
            }) => {
                waiting_account.get_or_insert(account);
                if let Some(t) = reset_at.filter(|&t| t > now) {
                    waiting_reset = Some(waiting_reset.map_or(t, |prior| prior.max(t)));
                }
                if unknown {
                    waiting_unknown = true;
                }
            }
            Ok(Availability::Unavailable) => {
                saw_unavailable = true;
                waiting_unknown = true;
            }
            Err(err) => {
                first_error.get_or_insert(err);
                waiting_unknown = true;
            }
        }
    }

    if let Some(account) = waiting_account {
        return Ok(Availability::Waiting {
            account,
            reset_at: waiting_reset,
            unknown: waiting_unknown,
        });
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    if saw_unavailable {
        return Ok(Availability::Unavailable);
    }
    Ok(Availability::Ready)
}

// A quota timer is safe only when every unfinished step failed for quota reasons.
// Preserve the earliest unfinished position even when a later error needs manual takeover.
pub(super) fn parallel_failure(
    mut failures: Vec<(usize, StepFailure)>,
    steps: &[TaskStep],
) -> Option<(usize, StepFailure)> {
    failures.sort_by_key(|(pos, _)| *pos);
    let mut failures = failures.into_iter();
    let (first, mut failure) = failures.next()?;
    for (pos, mut other) in failures {
        let index = steps[pos].index;
        match (&mut failure.quota_wait, other.quota_wait.take()) {
            (Some(wait), Some(extra)) => {
                wait.next_check_at = wait.next_check_at.min(extra.next_check_at);
                wait.reset_at = wait.reset_at.into_iter().chain(extra.reset_at).min();
                wait.parallel.insert(
                    index,
                    quota::ParallelStep {
                        account: extra.account,
                        pool: extra.pool,
                        native_session_id: extra.native_session_id,
                        actions: extract_partial_progress_from_events(&other.process_events),
                    },
                );
            }
            _ => {
                failure.quota_wait = None;
                failure
                    .error
                    .push_str(&format!("\n并发步骤 {index} 失败：{}", other.error));
            }
        }
    }
    Some((first, failure))
}

pub(super) fn retry_context(
    paused: &PausedTaskState,
    step: &TaskStep,
) -> Option<(QuotaWait, Vec<String>)> {
    let mut wait = paused.quota_wait.clone()?;
    let progress = if paused
        .task
        .steps
        .get(paused.failed_step_pos)
        .is_some_and(|s| s.index == step.index && s.agent == step.agent)
    {
        paused.partial_progress_summary.clone()
    } else {
        if !paused
            .task
            .steps
            .iter()
            .any(|s| s.index == step.index && s.agent == step.agent)
        {
            return None;
        }
        let extra = wait.parallel.remove(&step.index)?;
        wait.account = extra.account;
        wait.pool = extra.pool;
        wait.native_session_id = extra.native_session_id;
        extra.actions
    };
    wait.parallel.clear();
    Some((wait, progress))
}

// A second quota error can arrive before any new events. Preserve progress by
// step index even when the first failed step has since completed.
pub(super) fn retain_retry_progress(previous: &PausedTaskState, paused: &mut PausedTaskState) {
    let Some(prior) = previous.quota_wait.as_ref() else { return };
    let Some(first) = previous.task.steps.get(previous.failed_step_pos) else { return };
    let merge = |index, actions: &mut Vec<String>| {
        let earlier = if index == first.index {
            &previous.partial_progress_summary
        } else if let Some(step) = prior.parallel.get(&index) {
            &step.actions
        } else {
            return;
        };
        for action in earlier {
            if actions.len() >= 15 { break; }
            if !actions.contains(action) { actions.push(action.clone()); }
        }
    };
    merge(paused.task.steps[paused.failed_step_pos].index, &mut paused.partial_progress_summary);
    if let Some(wait) = &mut paused.quota_wait {
        for (&index, step) in &mut wait.parallel {
            merge(index, &mut step.actions);
        }
    }
}

pub(crate) fn claim_recovery(
    check: &Check,
    record: &mut TaskRecord,
    session: Option<&Session>,
) -> Option<Result<(PausedTaskState, Vec<AgentKind>, String), String>> {
    if !check.matches(record) {
        return None;
    }
    let allowed = session
        .map(|s| normalize_allowed_agents(Some(s.allowed_agents.clone())))
        .unwrap_or_default();
    match check.claim(record, &allowed) {
        Some(paused) => Some(Ok((paused, allowed, record.current_step.clone()))),
        None => {
            quota::stop(record, quota::Stop::System);
            record.current_step = "会话不存在或准入已变更，停止自动恢复".into();
            Some(Err(record.current_step.clone()))
        }
    }
}

fn save_change<R>(
    state: &mut PersistedState,
    pos: usize,
    record: TaskRecord,
    out: R,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<R, String> {
    let old = std::mem::replace(&mut state.tasks[pos], record);
    if let Err(e) = save(state) {
        state.tasks[pos] = old;
        return Err(e);
    }
    Ok(out)
}

fn stop_after_storage_error(record: &mut TaskRecord, notice: &str) -> Option<String> {
    if !quota::stop(record, quota::Stop::System) {
        return None;
    }
    record.current_step = notice.into();
    record.logs.push(notice.into());
    record.session_id.clone()
}

impl AppController {
    // Conditional state transitions use the same mutex as manual takeover. No network
    // I/O under this lock, and no automatic dispatch until the claim is on disk.
    fn change_quota<R>(
        &self,
        task_id: &str,
        change: impl FnOnce(&mut TaskRecord, Option<&Session>) -> Option<R>,
    ) -> Result<Option<R>, String> {
        let mut guard = self.inner.lock().unwrap();
        let state = &mut guard.persisted;
        let Some(pos) = state.tasks.iter().position(|r| r.task_id == task_id) else {
            return Ok(None);
        };
        let mut record = state.tasks[pos].clone();
        let session = state
            .sessions
            .iter()
            .find(|s| Some(&s.id) == record.session_id.as_ref());
        let Some(out) = change(&mut record, session) else {
            return Ok(None);
        };
        record.updated_at = now_str();
        record.logs.push(format!(
            "[{}] [额度恢复] {}",
            record.updated_at, record.current_step
        ));
        let out = save_change(state, pos, record, out, config::save_state)?;
        drop(guard);
        self.notify_quota.notify_one();
        self.emit_snapshot();
        Ok(Some(out))
    }

    fn quota_notice(&self, sid: &str, tid: &str, text: String) {
        self.flush_task_log_file(tid);
        self.append_session_message(
            sid,
            ChatSender::Muse,
            format!("[{tid}] {text}"),
            Some(tid.into()),
            Vec::new(),
            true,
        );
    }

    pub(super) fn disable_queued_recovery(&self, sid: &str, tid: &str, expected: String) -> Result<String, String> {
        // Never replace the originally selected revision with a newer checkpoint
        // that happened to appear between validation and enqueue.
        let stopped = self.change_quota(tid, |record, session| {
            let s = session.filter(|s| s.id == sid)?;
            if mobile::revision(record, s) != expected || !quota::stop(record, quota::Stop::Takeover) {
                return None;
            }
            record.current_step = "已收到手动接手，取消自动恢复".into();
            Some(mobile::revision(record, s))
        })?;
        let revision = stopped.unwrap_or(expected);
        if self.paused_revision(sid, tid).as_ref() != Some(&revision) {
            return Err("暂停任务已变化，请刷新后重新确认".into());
        }
        Ok(revision)
    }

    pub fn stop_quota_recovery(
        &self,
        sid: &str,
        tid: &str,
        cancel: bool,
    ) -> Result<AppSnapshot, String> {
        let cause = if cancel { quota::Stop::Cancel } else { quota::Stop::UserPause };
        let notice = self
            .change_quota(tid, |record, _| {
                if record.session_id.as_deref() != Some(sid) || !quota::stop(record, cause) {
                    return None;
                }
                Some(record.current_step.clone())
            })?
            .ok_or("任务已不在等待状态，如已开始执行请使用打断")?;
        self.quota_notice(sid, tid, notice);
        Ok(self.snapshot())
    }

    pub(super) fn persist_quota_pause(
        &self,
        mut paused: PausedTaskState,
        events: Vec<ProcessEvent>,
        duration: Option<u64>,
    ) {
        let sid = paused.session_id.clone();
        let tid = paused.task.task_id.clone();
        let wait = paused.quota_wait.as_ref().unwrap();
        let step = paused.task.steps[paused.failed_step_pos].index;
        let status = if wait.checks == 0 {
            "额度耗尽"
        } else {
            "恢复后再次遇到额度限制"
        };
        let mut notice = format!("步骤 {step} {status}，{}", wait.notice());
        let result = self.change_quota(&tid, |record, session| {
            session?;
            if record.status != TaskStatus::Running {
                return None;
            }
            if let Some(previous) = &record.paused_state {
                retain_retry_progress(previous, &mut paused);
            }
            record.current_step = notice.clone();
            record.paused_state = Some(paused.clone());
            record.status = TaskStatus::Paused;
            if super::mobile::hold_quota(record) {notice=record.current_step.clone();}
            Some(())
        });
        match result {
            Ok(None) => return,
            Err(error) => {
                notice = format!("额度等待状态写入失败，已暂停自动恢复，请手动接手。{error}");
                self.update_task(&tid, |r| {
                    r.status = TaskStatus::Paused;
                    r.current_step = notice.clone();
                    let mut checkpoint = paused;
                    checkpoint.quota_wait = None;
                    r.paused_state = Some(checkpoint);
                    r.logs.push(notice.clone());
                });
            }
            Ok(Some(())) => {}
        }
        self.flush_task_log_file(&tid);
        self.append_session_message_with_process(
            &sid,
            ChatSender::Muse,
            format!("[{tid}] {notice}"),
            Some(tid),
            Vec::new(),
            true,
            events,
            duration,
        );
    }

    pub(super) fn pause_local_quota(
        &self,
        sid: &str,
        original: &DispatchTask,
        step: &TaskStep,
        trigger: &str,
        fail: StepFailure,
    ) {
        let paused = PausedTaskState {
            pause_reason: PauseReason::Unknown,
            task: local_checkpoint(original, step),
            session_id: sid.into(),
            session_title: self.get_session_title(sid),
            project_note: None,
            muse_msg_id: trigger.into(),
            failed_step_pos: 0,
            failed_agent: fail.agent,
            failure_reason: fail.error,
            quota_wait: fail.quota_wait,
            completed_outputs: vec![],
            notes: vec![],
            collected_events: vec![],
            review_step_indices: vec![],
            partial_progress_summary: extract_partial_progress_from_events(&fail.process_events),
        };
        self.persist_quota_pause(paused, fail.process_events, fail.duration_secs);
    }

    pub(super) fn pause_local_quota_batch(
        &self,
        sid: &str,
        original: &DispatchTask,
        trigger: &str,
        mut failures: Vec<(usize, TaskStep, StepFailure)>,
    ) {
        failures.sort_by_key(|(pos, _, _)| *pos);
        if failures.len() == 1 {
            let (_, step, fail) = failures.remove(0);
            self.pause_local_quota(sid, original, &step, trigger, fail);
            return;
        }
        let step_indices: Vec<usize> = failures.iter().map(|(_, s, _)| s.index).collect();
        let checkpoint_task = local_parallel_checkpoint(original, &step_indices);
        let remapped: Vec<(usize, StepFailure)> = failures
            .into_iter()
            .filter_map(|(_, step, fail)| {
                let pos = checkpoint_task
                    .steps
                    .iter()
                    .position(|s| s.index == step.index)?;
                Some((pos, fail))
            })
            .collect();
        let Some((failed_step_pos, fail)) = parallel_failure(remapped, &checkpoint_task.steps)
        else {
            return;
        };
        let paused = PausedTaskState {
            pause_reason: PauseReason::Unknown,
            task: checkpoint_task,
            session_id: sid.into(),
            session_title: self.get_session_title(sid),
            project_note: None,
            muse_msg_id: trigger.into(),
            failed_step_pos,
            failed_agent: fail.agent,
            failure_reason: fail.error,
            quota_wait: fail.quota_wait,
            completed_outputs: vec![],
            notes: vec![],
            collected_events: vec![],
            review_step_indices: vec![],
            partial_progress_summary: extract_partial_progress_from_events(&fail.process_events),
        };
        self.persist_quota_pause(paused, fail.process_events, fail.duration_secs);
    }

    pub(super) async fn resume_local_checkpoint(
        &self,
        sid: String,
        task: DispatchTask,
        trigger: String,
    ) {
        let history = self.get_session_messages_snapshot(&sid);
        let attachments = history
            .iter()
            .find(|m| m.id == trigger)
            .map(|m| m.attachments.clone())
            .unwrap_or_default();
        let generation = self
            .inner
            .lock()
            .unwrap()
            .latest_local_gen
            .get(&sid)
            .copied()
            .unwrap_or(0);
        let tid = task.task_id.clone();
        self.execute_local_task_body(sid, task, history, trigger, attachments, generation)
            .await;
        self.update_task(&tid, |r| {
            if r.status != TaskStatus::Paused {
                r.paused_state = None;
            }
        });
    }

    pub(super) fn running_quota_retry(
        &self,
        tid: &str,
        step: &TaskStep,
    ) -> Option<(QuotaWait, Vec<String>)> {
        let guard = self.inner.lock().unwrap();
        let paused = guard
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == tid && r.status == TaskStatus::Running)?
            .paused_state
            .as_ref()?;
        retry_context(paused, step)
    }

    pub fn network_restored(&self) {
        self.quota_online.notify_one();
    }

    pub fn start_quota_recovery(&self) {
        let ctrl = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut reconnected = false;
            loop {
                let online = std::mem::take(&mut reconnected);
                let now = Utc::now().timestamp();
                let (due, delay) = {
                    let guard = ctrl.inner.lock().unwrap();
                    let mut delay = 60;
                    let mut due = vec![];
                    for r in &guard.persisted.tasks {
                        if let Some(wait) = quota::waiting(r).filter(|w| !w.checking) {
                            if online || wait.next_check_at <= now {
                                due.push(r.task_id.clone());
                            } else {
                                delay = delay.min(wait.next_check_at - now);
                            }
                        }
                    }
                    (due, delay)
                };
                if due.is_empty() {
                    tokio::select! {
                        _ = ctrl.quota_online.notified() => reconnected = true,
                        _ = ctrl.notify_quota.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(delay as u64)) => {},
                    }
                    continue;
                }

                let mut checks = vec![];
                for tid in due {
                    match ctrl.change_quota(&tid, |record, _| Check::begin_after_wake(record, now, online)) {
                        Ok(Some(check)) => checks.push(check),
                        Err(e) => ctrl.quota_storage_error(&tid, e),
                        Ok(None) => {}
                    }
                }
                if checks.is_empty() {
                    continue;
                }
                // Batch all due tasks into one metadata refresh per provider. Never call AccountStore::probe.
                let need_gpt = checks
                    .iter()
                    .any(|c| c.targets.iter().any(|t| matches!(t, QuotaTarget::Gpt)));
                let need_gemini = checks.iter().any(|c| {
                    c.targets
                        .iter()
                        .any(|t| matches!(t, QuotaTarget::Gemini { .. }))
                });
                let gpt_fut = async {
                    if !need_gpt {
                        return None;
                    }
                    let store = AccountStore::current();
                    Some(match store.refresh_recovery_usage(true).await {
                        Ok(()) => store.quota_availability(true),
                        Err(e) => Err(e),
                    })
                };
                let gemini_fut = async {
                    if !need_gemini {
                        return None;
                    }
                    Some(crate::usage::refresh_gemini(true).await)
                };
                let (gpt_availability, gemini_usage) = tokio::join!(gpt_fut, gemini_fut);
                let checked_now = Utc::now().timestamp();
                for check in checks {
                    let availability = resolve_check_availability(
                        &check,
                        gpt_availability.as_ref(),
                        gemini_usage.as_ref(),
                        checked_now,
                    );
                    // Commit deferrals before consuming any reconnect queued during this query.
                    if !matches!(availability, Ok(Availability::Ready)) {
                        if let Err(e) = ctrl.finish_quota_check(&check, availability).await {
                            ctrl.quota_storage_error(&check.task_id, e);
                        }
                        continue;
                    }
                    let worker = ctrl.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = worker.finish_quota_check(&check, availability).await {
                            worker.quota_storage_error(&check.task_id, e);
                        }
                    });
                }
            }
        });
    }

    fn quota_storage_error(&self, tid: &str, e: String) {
        // A failed disk claim must never dispatch or spin on the same due timestamp.
        let notice = format!("额度恢复状态保存失败，已停止自动恢复，请手动接手。{e}");
        let sid = {
            let mut guard = self.inner.lock().unwrap();
            let Some(r) = guard.persisted.tasks.iter_mut().find(|r| r.task_id == tid) else {
                return;
            };
            stop_after_storage_error(r, &notice)
        };
        if let Some(sid) = sid {
            self.quota_notice(&sid, tid, notice);
        }
    }

    async fn finish_quota_check(
        &self,
        check: &Check,
        availability: Result<Availability, String>,
    ) -> Result<(), String> {
        let tid = &check.task_id;
        let sid = &check.session_id;
        if !matches!(availability, Ok(Availability::Ready)) {
            let (reset, unknown, reason) = match availability {
                Ok(Availability::Waiting {
                    reset_at, unknown, ..
                }) => (reset_at, unknown, "官方额度尚未确认恢复".into()),
                Err(e) => (check.wait.reset_at, true, format!("额度查询失败（{e}）")),
                _ => (None, true, "没有已登录且启用的账号".into()),
            };
            let notice = self.change_quota(tid, |record, _| {
                let status = check.defer(record, Utc::now().timestamp(), reset, unknown)?;
                record.current_step = format!("{reason}，{status}");
                Some(record.current_step.clone())
            })?;
            if let Some(notice) = notice {
                self.quota_notice(sid, tid, notice);
            }
            return Ok(());
        }
        let _slot = self.session_locks.acquire_queued(sid).await;
        let claim = self.change_quota(tid, |record, session| {
            claim_recovery(check, record, session)
        })?;
        let (paused, allowed, notice) = match claim {
            Some(Ok(data)) => data,
            Some(Err(notice)) => {
                self.quota_notice(sid, tid, notice);
                return Ok(());
            }
            None => return Ok(()),
        };
        let _running = SessionRunningGuard::acquire(self.clone(), sid.clone());
        self.quota_notice(sid, tid, notice);
        if paused.task.email_id.starts_with("local:") && paused.task.reply_to.is_empty() {
            self.resume_local_checkpoint(sid.clone(), paused.task, paused.muse_msg_id)
                .await;
        } else {
            self.execute_pipeline_from_step(
                sid.clone(),
                paused.session_title,
                allowed,
                paused.muse_msg_id,
                paused.project_note,
                paused.task,
                paused.failed_step_pos,
                None,
                paused.completed_outputs,
                paused.notes,
                paused.collected_events,
                paused.review_step_indices,
                true,
            )
            .await;
        }
        self.resume_suspended_email_task(sid).await;
        Ok(())
    }
}

#[test]
fn chat_quota_keeps_later_serial_steps_and_never_replays_completed_participants() {
    let mut task = super::overhaul_tests::quota_record().paused_state.unwrap().task;
    task.mode = ExecutionMode::Serial;
    assert_eq!(local_checkpoint(&task, &task.steps[0]).steps, task.steps);
    assert_eq!(local_checkpoint(&task, &task.steps[1]).steps, task.steps[1..]);
    task.mode = ExecutionMode::Parallel;
    let retry = local_checkpoint(&task, &task.steps[0]);
    assert_eq!(retry.steps, task.steps[..1]);
    assert_eq!(retry.mode, ExecutionMode::Serial);
}

#[test]
fn quota_save_failure_rolls_back_claim_and_stops_without_dispatch() {
    let mut record = super::overhaul_tests::quota_record();
    let check = Check::begin(&mut record, 230).unwrap();
    let mut state = PersistedState { tasks: vec![record.clone()], ..Default::default() };
    let claim = check.claim(&mut record, &AgentKind::all()).unwrap();
    let result = save_change(&mut state, 0, record, claim, |state| {
        assert!(matches!(state.tasks[0].status, TaskStatus::Running));
        Err("simulated save failure".into())
    });
    assert!(result.is_err()); // no checkpoint returned to the dispatcher
    let r = &mut state.tasks[0];
    assert!(check.matches(r));
    assert_eq!(stop_after_storage_error(r, "internal").as_deref(), Some("session"));
    assert!(matches!(r.status, TaskStatus::Paused));
    let paused = r.paused_state.as_ref().unwrap();
    assert!(paused.quota_wait.is_none());
    assert!(matches!(paused.pause_reason, PauseReason::Unknown));
    assert_eq!(paused.completed_outputs.len(), 1);
    assert!(check.claim(r, &AgentKind::all()).is_none());
    assert!(Check::begin(r, 9999).is_none());
}

#[test]
fn gemini_and_mixed_parallel_targets_resolve_and_preserve_pool_and_threads() {
    let mut record = super::overhaul_tests::quota_record();
    let paused = record.paused_state.as_mut().unwrap();
    paused.completed_outputs.clear();
    paused.task.mode = ExecutionMode::Serial;
    paused.task.steps[0].agent = AgentKind::Gemini;
    paused.task.steps[0].model = Some("gemini-4-neon".into());
    paused.task.steps[1].agent = AgentKind::Gpt;
    paused.failed_agent = AgentKind::Gemini;
    paused.quota_wait = Some(QuotaWait::new_for_pool(
        "Gemini 模型池".into(),
        crate::usage::GEMINI_MODELS_POOL.into(),
        Some("agy-1".into()),
        100,
        Some(200),
        false,
        0,
    ));

    // Serial Gemini step followed by GPT step must only check Gemini Models pool.
    let check = Check::begin(&mut record, 230).unwrap();
    assert_eq!(
        check.targets,
        vec![QuotaTarget::Gemini {
            pool: crate::usage::GEMINI_MODELS_POOL.into()
        }]
    );
    let now = Utc::now().timestamp();
    let future = chrono::DateTime::from_timestamp(now + 1800, 0)
        .unwrap()
        .to_rfc3339();
    let gemini_exhausted = crate::usage::parse_gemini(&serde_json::json!({
        "command":{"data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":0.9},
                {"window":"5h","remaining_fraction":0.0,"reset_time":future}
            ]},
            {"name":"Claude and GPT models","buckets":[
                {"window":"weekly","remaining_fraction":1.0},
                {"window":"5h","remaining_fraction":1.0}
            ]}
        ]}}
    }))
    .unwrap();
    let gemini_ready = crate::usage::parse_gemini(&serde_json::json!({
        "command":{"data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":0.9},
                {"window":"5h","remaining_fraction":0.8}
            ]}
        ]}}
    }))
    .unwrap();
    assert!(matches!(
        resolve_check_availability(&check, None, Some(&gemini_exhausted), now),
        Ok(Availability::Waiting { reset_at: Some(_), unknown: false, .. })
    ));
    // Defer must preserve the Gemini pool metadata.
    check.defer(&mut record, 230, Some(300), false).unwrap();
    assert_eq!(
        quota::waiting(&record).unwrap().pool.as_deref(),
        Some(crate::usage::GEMINI_MODELS_POOL)
    );
    let check = Check::begin(&mut record, 330).unwrap();
    assert_eq!(
        resolve_check_availability(&check, None, Some(&gemini_ready), now),
        Ok(Availability::Ready)
    );
    let resumed = check.claim(&mut record, &[AgentKind::Gemini, AgentKind::Gpt]).unwrap();
    assert_eq!(resumed.failed_agent, AgentKind::Gemini);

    // Parallel mixed GPT + Gemini requires both targets ready and keeps each step's thread/pool.
    let mut mixed = super::overhaul_tests::quota_record();
    let paused = mixed.paused_state.as_mut().unwrap();
    paused.completed_outputs.clear();
    paused.task.mode = ExecutionMode::Parallel;
    paused.task.steps[0].agent = AgentKind::Gpt;
    paused.task.steps[1].agent = AgentKind::Gemini;
    paused.task.steps[1].model = Some("gemini-4-neon".into());
    let gpt_fail = StepFailure {
        quota_wait: Some(QuotaWait::new("pool-a".into(), Some("codex-t1".into()), 100, Some(200), false, 0)),
        agent: AgentKind::Gpt,
        error: "额度耗尽".into(),
        process_events: vec![],
        duration_secs: None,
        interrupted: false,
        preempted: false,
    };
    let gemini_fail = StepFailure {
        quota_wait: Some(QuotaWait::new_for_pool(
            "Gemini 模型池".into(),
            crate::usage::GEMINI_MODELS_POOL.into(),
            Some("agy-t2".into()),
            100,
            Some(400),
            false,
            0,
        )),
        agent: AgentKind::Gemini,
        error: "额度耗尽".into(),
        process_events: vec![],
        duration_secs: None,
        interrupted: false,
        preempted: false,
    };
    let (first, merged) = parallel_failure(vec![(0, gpt_fail), (1, gemini_fail)], &paused.task.steps).unwrap();
    assert_eq!(first, 0);
    paused.failed_step_pos = first;
    paused.failed_agent = merged.agent;
    paused.quota_wait = merged.quota_wait;
    let check = Check::begin(&mut mixed, 230).unwrap();
    assert_eq!(
        check.targets,
        vec![
            QuotaTarget::Gpt,
            QuotaTarget::Gemini {
                pool: crate::usage::GEMINI_MODELS_POOL.into()
            }
        ]
    );
    let gpt_ready = Ok(Availability::Ready);
    assert!(matches!(
        resolve_check_availability(&check, Some(&gpt_ready), Some(&gemini_exhausted), now),
        Ok(Availability::Waiting { .. })
    ));
    assert_eq!(
        resolve_check_availability(&check, Some(&gpt_ready), Some(&gemini_ready), now),
        Ok(Availability::Ready)
    );
    let resumed = check.claim(&mut mixed, &[AgentKind::Gpt, AgentKind::Gemini]).unwrap();
    let (w1, _) = retry_context(&resumed, &resumed.task.steps[0]).unwrap();
    let (w2, _) = retry_context(&resumed, &resumed.task.steps[1]).unwrap();
    assert_eq!(w1.native_session_id.as_deref(), Some("codex-t1"));
    assert_eq!(w1.pool, None);
    assert_eq!(w2.native_session_id.as_deref(), Some("agy-t2"));
    assert_eq!(w2.pool.as_deref(), Some(crate::usage::GEMINI_MODELS_POOL));

    let local = local_parallel_checkpoint(&resumed.task, &[1, 2]);
    assert_eq!(local.mode, ExecutionMode::Parallel);
    assert_eq!(local.steps.len(), 2);
}
