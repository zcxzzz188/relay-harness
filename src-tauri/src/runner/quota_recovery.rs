use super::*;
use crate::codex_accounts::AccountStore;
use crate::quota::{Availability, Check, QuotaTarget, QuotaWait};
use chrono::Utc;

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
        for mut event in other.process_events {
            event.id = format!("step-{index}:{}", event.id);
            failure.process_events.push(event);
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
    // Retain the checkpoint and actions. Loop attempts and collaboration
    // reviews always start from their own explicit inputs in a new CLI session.
    if paused.task.mode == ExecutionMode::Loop
        || paused.task.mode == ExecutionMode::Collab && step.role == Some(StepRole::Review)
    {
        wait.native_session_id = None;
    }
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
        Some(mut paused) => {
            mobile::latch_paused_origin(record);
            let notice = record.current_step.clone();
            if record.loop_state.is_some() {
                loop_mode::resume(record, &mut paused);
            }
            execution::start(record, &paused);
            record.current_step.clone_from(&notice);
            Some(Ok((paused, allowed, notice)))
        }
        None => {
            quota::stop(record, quota::Stop::System);
            let step = record.paused_state.as_ref().and_then(|p| p.task.steps.get(p.failed_step_pos))
                .map_or(1, |s| s.index);
            record.current_step = format!("步骤 {step} 会话不存在或准入已变更，停止自动恢复。请核实会话后点“接手”选择准入成员。");
            if let Some(p) = &mut record.paused_state { p.failure_reason.clone_from(&record.current_step); }
            Some(Err(record.current_step.clone()))
        }
    }
}

fn save_change<R>(
    state: &mut PersistedState,
    pos: usize,
    record: TaskRecord,
    out: R,
    timeline: Option<(&[ProcessEvent], Option<u64>)>,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<R, String> {
    // A quota checkpoint and the interrupted step's message must survive the same restart.
    let appended = timeline.and_then(|(events, duration)| {
        let index = state.sessions.iter().position(|s| Some(&s.id) == record.session_id.as_ref())?;
        let session = &mut state.sessions[index];
        let previous = std::mem::replace(&mut session.updated_at, record.updated_at.clone());
        let mut process_events = events.to_vec();
        for (i, event) in process_events.iter_mut().enumerate() {
            event.seq = Some(i as u64 + 1);
        }
        let member = record.paused_state.as_ref()
            .filter(|p| p.task.mode != ExecutionMode::Serial)
            .and_then(|p| Some((p, p.task.steps.get(p.failed_step_pos)?)));
        session.messages.push(ChatMessage {
            id: next_message_id(),
            sender: member.map_or(ChatSender::Muse, |(_, step)| ChatSender::from(step.agent)),
            content: record.current_step.clone(),
            timestamp: record.updated_at.clone(), task_id: Some(record.task_id.clone()),
            attachments: vec![], is_status: true, is_queued: false,
            turn_meta: member.map(|(p, step)| collaboration::metadata(p, step, "paused")),
            process_events, process_duration_secs: duration,
        });
        Some((index, previous))
    });
    let loop_claim = record.loop_state.is_some() && record.status == TaskStatus::Running;
    let prior = if loop_claim {
        state.sessions.iter_mut().enumerate().find(|(_, s)| Some(&s.id) == record.session_id.as_ref()).map(|(index, s)| {
            let old = s.clone();
            loop_mode::mark_old(&record, s);
            (index, old)
        })
    } else {
        None
    };
    let old = std::mem::replace(&mut state.tasks[pos], record);
    if let Err(e) = save(state) {
        state.tasks[pos] = old;
        if let Some((index, session)) = prior {
            state.sessions[index] = session;
        }
        if let Some((index, previous)) = appended {
            state.sessions[index].messages.pop();
            state.sessions[index].updated_at = previous;
        }
        return Err(e);
    }
    if loop_claim {
        loop_mode::sync_verdict(&state.tasks[pos]);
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
        self.change_quota_with_progress(task_id, None, |r, s, _| change(r, s))
    }

    fn change_quota_with_progress<R>(
        &self,
        task_id: &str,
        timeline: Option<(&[ProcessEvent], Option<u64>)>,
        change: impl FnOnce(&mut TaskRecord, Option<&Session>, &PersistedState) -> Option<R>,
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
        let Some(out) = change(&mut record, session, state) else {
            return Ok(None);
        };
        record.updated_at = now_str();
        record.logs.push(format!(
            "[{}] [额度恢复] {}",
            record.updated_at, record.current_step
        ));
        let out = save_change(state, pos, record, out, timeline, config::save_state)?;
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
            text,
            Some(tid.into()),
            Vec::new(),
            true,
        );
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
        let notice = format!("步骤 {step} {status}，{}", wait.notice());
        let result = self.change_quota_with_progress(&tid, Some((&events, duration)), |record, session, _| {
            session?;
            if record.status != TaskStatus::Running || !loop_mode::current(record, &paused) {
                return None;
            }
            if let Some(previous) = &record.paused_state {
                retain_retry_progress(previous, &mut paused);
            }
            record.current_step = notice.clone();
            if let Some(b) = record.batches.last_mut() {
                b.control.generation += 1;
            } else {
                *record.legacy_generation.get_or_insert(0) += 1;
            }
            record.paused_state = Some(paused.clone());
            record.status = TaskStatus::Paused;
            loop_mode::paused(record, loop_mode::LoopPhase::PausedQuotaWait);
            super::mobile::hold_quota(record);
            Some(())
        });
        match result {
            Ok(None) => {}
            Ok(Some(())) => { self.flush_task_log_file(&tid); }
            Err(error) => self.execution_error(&sid, &tid, format!("额度等待状态写入失败。{error}")),
        }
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
                ctrl.check_stalled_tasks();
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

    pub(super) async fn finish_quota_check(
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
        // A duplicate usage result for an already completed member has no turn to
        // rejoin. Don't queue it behind the sibling that still holds the session.
        if !self.inner.lock().unwrap().persisted.tasks.iter().any(|r| check.matches(r)) {
            return Ok(());
        }
        let slot = self.reserve_retry_slot(sid, tid, false);
        self.run_in_retry_slot(sid, slot, |generation| async move {
            let claim = self.change_quota_with_progress(tid, None, |record, session, db| {
                if !check.matches(record) { return None; }
                if let Err(reason) = resolve_session_workdir_in_state(db, sid) {
                    let step = record.paused_state.as_ref()?.task.steps[check.step].index;
                    let reason = format!("步骤 {step} 已停止自动恢复。{reason}处理后可在本会话点击“接手”继续。");
                    quota::stop(record, quota::Stop::System);
                    record.current_step.clone_from(&reason);
                    if let Some(p) = &mut record.paused_state { p.failure_reason.clone_from(&reason); }
                    return Some(Err(reason));
                }
                claim_recovery(check, record, session)
            })?;
            match claim {
                Some(Ok((paused, allowed, notice))) => {
                    let _running = SessionRunningGuard::acquire(self.clone(), sid.clone());
                    self.quota_notice(sid, tid, notice);
                    self.execute_unified_job(paused, allowed, None, true, generation).await;
                }
                Some(Err(notice)) => self.quota_notice(sid, tid, notice),
                None => {}
            }
            Ok(())
        }).await
    }
}

#[test]
fn collab_quota_recovery_restarts_only_the_reviewer_with_a_fresh_session() {
    let mut p = super::overhaul_tests::quota_record().paused_state.unwrap();
    p.task.mode = ExecutionMode::Collab;
    p.task.steps[0].role = Some(StepRole::Execute);
    p.task.steps[1].role = Some(StepRole::Review);
    p.quota_wait.as_mut().unwrap().native_session_id = Some("previous".into());
    let (executor, _) = retry_context(&p, &p.task.steps[0]).unwrap();
    assert_eq!(executor.native_session_id.as_deref(), Some("previous"));
    p.completed_outputs[0].step_index = 1;
    p.completed_outputs[0].agent = p.task.steps[0].agent;
    p.failed_step_pos = 1;
    p.failed_agent = p.task.steps[1].agent;
    p.partial_progress_summary = vec!["已核对文件".into()];
    let (reviewer, actions) = retry_context(&p, &p.task.steps[1]).unwrap();
    assert!(reviewer.native_session_id.is_none());
    assert_eq!(actions, ["已核对文件"]);
    assert_eq!(execution::remaining(&p), [1]);
    assert_eq!(p.quota_wait.unwrap().native_session_id.as_deref(), Some("previous"));
}

#[test]
fn chat_quota_keeps_later_serial_steps_and_never_replays_completed_participants() {
    let mut p = super::overhaul_tests::quota_record().paused_state.unwrap();
    p.task.mode = ExecutionMode::Serial;
    assert_eq!(execution::remaining(&p), [0]);
    p.completed_outputs.clear();
    assert_eq!(execution::remaining(&p), [0, 1]);
    p.failed_step_pos = 1;
    assert_eq!(execution::remaining(&p), [1]);
    p.task.mode = ExecutionMode::Parallel;
    assert_eq!(execution::remaining(&p), [1]);
}

#[test]
fn quota_pause_saves_and_rolls_back_the_complete_timeline_with_the_checkpoint() {
    let record = super::overhaul_tests::quota_record();
    let mut db = PersistedState { tasks: vec![record.clone()], ..Default::default() };
    db.tasks[0].status = TaskStatus::Running;
    db.sessions.push(serde_json::from_value(serde_json::json!({
        "id":"session","title":"整理账单","allowed_agents":["Gpt"],"created_at":"t","updated_at":"old","messages":[]
    })).unwrap());
    let full = "完整正文  \n".repeat(5000);
    let event: ProcessEvent = serde_json::from_value(serde_json::json!({
        "id":"e", "kind":"Thinking", "status":"Done", "title":"首行", "timestamp":"t",
        "detail":full, "thought_source":"NativeThought"
    })).unwrap();
    let events = [event];
    for fail in [true, false] {
        let result = save_change(&mut db, 0, record.clone(), (), Some((&events, Some(9))), |data| {
            assert_eq!(data.tasks[0].status, TaskStatus::Paused);
            assert!(data.tasks[0].paused_state.as_ref().unwrap().quota_wait.is_some());
            let message = data.sessions[0].messages.last().unwrap();
            assert_eq!(message.process_events[0].detail.as_deref(), Some(full.as_str()));
            assert_eq!(message.process_duration_secs, Some(9));
            if fail { Err("save failed".into()) } else { Ok(()) }
        });
        assert_eq!(result.is_err(), fail);
        if fail {
            assert_eq!(db.sessions[0].updated_at, "old");
            assert_eq!(db.tasks[0].status, TaskStatus::Running);
        }
        assert_eq!(db.sessions[0].messages.len(), usize::from(!fail));
    }
}

#[test]
fn quota_save_failure_rolls_back_claim_and_stops_without_dispatch() {
    let mut record = super::overhaul_tests::quota_record();
    let check = Check::begin(&mut record, 230).unwrap();
    let mut state = PersistedState { tasks: vec![record.clone()], ..Default::default() };
    let claim = check.claim(&mut record, &AgentKind::all()).unwrap();
    let result = save_change(&mut state, 0, record, claim, None, |state| {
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

    assert_eq!(resumed.task.mode, ExecutionMode::Parallel);
    assert_eq!(execution::remaining(&resumed), [0, 1]);
}

#[test]
fn repeated_identical_quota_wait_does_not_accept_a_previous_claim() {
    for legacy in [true, false] {
        let mut r = super::overhaul_tests::quota_record();
        if !legacy { mobile::latch_paused_origin(&mut r); }
        let old = Check::begin(&mut r, 230).unwrap();
        assert!(quota::stop(&mut r, quota::Stop::UserPause));
        assert!(old.claim(&mut r, &AgentKind::all()).is_none());
        r.paused_state.as_mut().unwrap().quota_wait = super::overhaul_tests::quota_record()
            .paused_state.unwrap().quota_wait;
        let current = Check::begin(&mut r, 230).unwrap();
        assert_eq!(old.wait, current.wait);
        assert!(!old.matches(&r));
        assert!(old.defer(&mut r, 230, None, true).is_none());
        assert!(current.claim(&mut r, &AgentKind::all()).is_some());
        assert!(!current.matches(&r));
    }
}
