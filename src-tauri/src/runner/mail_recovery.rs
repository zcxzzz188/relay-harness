//! A mail acceptance, its unstarted step and its idempotency key share a checkpoint.
use super::*;
use crate::models::MessageSendMode;
use tokio::sync::Semaphore;

pub(super) fn pending(r: &TaskRecord) -> Option<&PausedTaskState> {
    let b = r.batches.last()?;
    let p = r.paused_state.as_ref()?;
    (r.status == TaskStatus::Pending
        && r.pending_done.is_none()
        && b.control.mail()
        && b.control.queued
        && !b.control.pause
        && b.control.generation == 0
        && p.failed_step_pos == 0
        && matches!(p.pause_reason, PauseReason::StepBoundary)
        && p.completed_outputs.is_empty()
        && p.quota_wait.is_none()
        && p.task.takeover.is_none()
        && p.task.task_id == r.task_id
        && r.session_id.as_ref() == Some(&p.session_id)
        && !p.task.steps.is_empty()
        && !p.task.email_id.is_empty()
        && b.matches(&p.session_id, &p.task))
    .then_some(p)
}

pub(super) fn reserve(
    persisted: &mut PersistedState,
    chain: &[String],
    mut record: TaskRecord,
    task: DispatchTask,
    content: String,
    note: Option<String>,
    request: Option<&dispatch_fallback::MailExecutionRequest>,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<PausedTaskState, String> {
    let mut next = persisted.clone();
    let db = &mut next;
    let sid = record.session_id.as_deref().ok_or("邮件缺少会话")?;
    let first = task.steps.first().ok_or("邮件缺少步骤")?;
    let root = resolve_session_workdir_in_state(db, sid)?;
    let s = db
        .sessions
        .iter_mut()
        .find(|s| s.id == sid)
        .ok_or("会话已删除")?;
    let id = next_message_id();
    let mut b = Batch::new(sid, &id, &task.email_id, &task.steps, false);
    b.sync_mail(&task);
    b.control.queued = true;
    b.control.serial = task.mode == ExecutionMode::Serial;
    b.control.step = first.index;
    b.control.root = Some(root);
    b.control.admission = normalize_allowed_agents(Some(s.allowed_agents.clone()));
    b.mail_sender = request.map(|req| req.sender.clone()).filter(|v| !v.is_empty());
    b.mail_title = request.and_then(|req| req.title.clone());
    let mut p = mobile::checkpoint(task, s, &id, note);
    record.batches.push(b);
    if p.task.mode == ExecutionMode::Loop {
        let rounds = request.and_then(|req| req.max_rounds).ok_or("缺少循环轮数")?;
        loop_mode::initialize(&mut record, &mut p, rounds);
    }
    record.paused_state = Some(p.clone());
    s.updated_at = record.updated_at.clone();
    s.messages.push(ChatMessage {
        id,
        sender: ChatSender::Muse,
        content,
        timestamp: record.updated_at.clone(),
        task_id: Some(record.task_id.clone()),
        attachments: vec![],
        is_status: false,
        process_events: vec![],
        process_duration_secs: None,
        is_queued: true,
        turn_meta: None,
    });
    db.tasks.insert(0, record);
    db.processed_email_ids.extend(chain.iter().cloned());
    db.processed_email_ids.insert(p.task.email_id.clone());
    save(db)?;
    *persisted = next;
    Ok(p)
}

pub(super) fn claim(
    persisted: &mut PersistedState,
    p: &PausedTaskState,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Option<(PausedTaskState, Vec<AgentKind>)>, String> {
    let mut next = persisted.clone();
    let db = &mut next;
    let sid = &p.session_id;
    let root = resolve_session_workdir_in_state(db, sid);
    let Some(r) = db.tasks.iter_mut().find(|r| r.task_id == p.task.task_id) else {
        return Ok(None);
    };
    if !pending(r).is_some_and(|v| v.muse_msg_id == p.muse_msg_id && v.task == p.task) {
        return Ok(None);
    }
    let b = r.batches.last_mut().unwrap();
    let target = db.sessions.iter_mut().find(|s| &s.id == sid).and_then(|s| {
        let allowed = normalize_allowed_agents(Some(s.allowed_agents.clone()));
        if (!b.control.admission.is_empty() && b.control.admission != allowed)
            || !p.task.steps.iter().all(|st| allowed.contains(&st.agent))
            || root.is_err() || b.control.root.as_ref().is_some_and(|old| Some(old) != root.as_ref().ok())
            || (b.control.root.is_none() && s.project_id.is_none())
        {
            return None;
        }
        let msg = s.messages.iter_mut().find(|m| {
            m.id == p.muse_msg_id
                && m.task_id.as_ref() == Some(&r.task_id)
                && m.sender == ChatSender::Muse
        })?;
        Some((allowed, msg))
    });
    b.control.queued = false;
    let Some((allowed, msg)) = target else {
        r.status = TaskStatus::Paused;
        b.control.generation += 1;
        r.current_step = root.err().unwrap_or_else(|| "会话、项目或准入变化，未启动，请核实后接手。".into());
        if let Some(p) = &mut r.paused_state { p.failure_reason.clone_from(&r.current_step); }
        r.logs.push(r.current_step.clone());
        save(db)?;
        *persisted = next;
        return Ok(None);
    };
    msg.is_queued = false;
    let mut claimed = r.paused_state.take().unwrap();
    if r.loop_state.is_some() {
        loop_mode::resume(r, &mut claimed);
    }
    execution::start(r, &claimed);
    if r.loop_state.is_none() {
        r.paused_state = None;
    }
    save(db)?;
    *persisted = next;
    Ok(Some((claimed, allowed)))
}

pub(super) fn queued(db: &PersistedState) -> Vec<PausedTaskState> {
    db.tasks.iter().rev().filter_map(pending).cloned().collect()
}
// The caller holds the session execution slot. A failed save leaves both the
// interruption point and the failure notice available to the next attempt.
fn resume_checkpoint(
    g: &mut SharedInner,
    sid: &str,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Option<(PausedTaskState, Vec<AgentKind>)>, String> {
    let snapshot = loop {
        let Some(id) = g.suspended_email_tasks.get(sid).and_then(|v| v.last()) else { break None };
        let checkpoint = g.persisted.tasks.iter().find(|r| &r.task_id == id && r.status == TaskStatus::Pending
            && r.session_id.as_deref() == Some(sid)).and_then(|r| r.paused_state.as_ref()
                .filter(|p| r.batches.last().is_some_and(|b| b.suspended(sid, &p.task))));
        if let Some(p) = checkpoint { break Some(p.clone()); }
        let stack = g.suspended_email_tasks.get_mut(sid).unwrap();
        stack.pop();
        if stack.is_empty() { g.suspended_email_tasks.remove(sid); }
    };
    if snapshot.is_none() && g.ephemeral_mail_notices.is_empty() { return Ok(None); }
    let mut db = g.mail_notice_view().into_owned();
    let mut job = None;
    if let Some(p) = &snapshot {
        let root = resolve_session_workdir_in_state(&db, sid);
        let r = db.tasks.iter_mut().find(|r| r.task_id == p.task.task_id).unwrap();
        let allowed = db.sessions.iter().find(|s| s.id == sid)
            .map(mobile::session_participants).unwrap_or_default();
        if let Err(reason) = root {
            r.batches.last_mut().unwrap().clear_suspension();
            mobile::boundary(r, p.clone());
            r.current_step.clone_from(&reason);
            r.paused_state.as_mut().unwrap().failure_reason = reason;
        } else {
            execution::start(r, p);
            let step = p.task.steps[p.failed_step_pos].index;
            r.current_step = format!("自动恢复任务 {}，从步骤 {} 继续", r.task_id, step);
            job = Some((p.clone(), allowed));
        }
        r.logs.push(r.current_step.clone());
        if let Some(s) = db.sessions.iter_mut().find(|s| s.id == sid) {
            execution::notice(s, &r.task_id, r.current_step.clone());
        }
    }
    save(&db)?;
    g.persisted = db;
    if !g.ephemeral_mail_notices.is_empty() {
        g.ephemeral_mail_notices.clear();
        g.poller_status = "存储已恢复，未受理邮件已保留".into();
    }
    if snapshot.is_some() {
        let stack = g.suspended_email_tasks.get_mut(sid).unwrap();
        stack.pop();
        if stack.is_empty() {
            g.suspended_email_tasks.remove(sid);
        }
    }
    Ok(job)
}

impl AppController {
    async fn drain_suspended(&self, sid: &str) -> Result<(), String> {
        loop {
            let next = {
                let mut g = self.inner.lock().unwrap();
                let slots = self.session_locks.slots.lock().unwrap();
                if !slots.get(sid).is_some_and(|slot| {
                    slot.busy
                        && slot.urgent_waiter.as_ref().is_none_or(|w| w.is_closed())
                        && slot
                            .urgent_email_waiters
                            .iter()
                            .chain(&slot.fifo_waiters)
                            .all(|w| w.is_closed())
                }) {
                    return Ok(());
                }
                if !g.suspended_email_tasks.contains_key(sid) && g.ephemeral_mail_notices.is_empty()
                {
                    return Ok(());
                }
                resume_checkpoint(&mut g, sid, |db| {
                    #[cfg(test)]
                    tests::inject_save_failure(false)?;
                    config::save_state(db)
                })?
            };
            self.emit_snapshot();
            let Some((p, allowed)) = next else {
                if self.inner.lock().unwrap().suspended_email_tasks.contains_key(sid) { continue; }
                return Ok(());
            };
            let _running = SessionRunningGuard::acquire(self.clone(), sid.into());
            self.execute_unified_job(p, allowed, None, true, None).await;
        }
    }

    pub(super) async fn resume_suspended_email_task(&self, sid: &str) {
        if let Err(e) = self.drain_suspended(sid).await {
            self.set_poller_status(format!("挂起恢复写盘失败：{e}"), false);
            self.schedule_suspended_recovery(sid.into());
        }
    }

    pub(super) fn schedule_suspended_recovery(&self, sid: String) {
        if !self
            .inner
            .lock()
            .unwrap()
            .pending_suspended_recovery
            .insert(sid.clone())
        {
            return;
        }
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut delay = 1;
            loop {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(30);
                let Some(_slot) = controller.session_locks.try_acquire(&sid) else {
                    continue;
                };
                if let Err(e) = controller.drain_suspended(&sid).await {
                    controller.set_poller_status(format!("挂起恢复写盘失败：{e}"), false);
                    continue;
                }
                let mut g = controller.inner.lock().unwrap();
                if !g.suspended_email_tasks.contains_key(&sid)
                    && g.ephemeral_mail_notices.is_empty()
                {
                    g.pending_suspended_recovery.remove(&sid);
                    break;
                }
            }
        });
    }

    pub fn resume_queued_mail(&self) {
        self.resume_queued_mail_with_limit(Arc::new(Semaphore::new(2)));
    }

    fn resume_queued_mail_with_limit(&self, limit: Arc<Semaphore>) {
        // Task records are prepended. Reserve session slots oldest first, before polling.
        let jobs = queued(&self.inner.lock().unwrap().persisted);
        for p in jobs {
            self.schedule_mail(p, Some(limit.clone()));
        }
    }

    pub(super) fn schedule_mail(&self, p: PausedTaskState, limit: Option<Arc<Semaphore>>) {
        let sid = p.session_id.clone();
        let slot = if p.task.send_mode == MessageSendMode::Immediate {
            if limit.is_none() {
                self.preempt_session_for_local_message(&sid);
            }
            self.session_locks.enqueue_immediate(&sid)
        } else {
            self.session_locks.enqueue(&sid)
        };
        let yield_after = matches!(slot, SessionAcquireResult::Queued(_))
            && p.task.send_mode == MessageSendMode::Queue;
        if yield_after {
            *self
                .inner
                .lock()
                .unwrap()
                .yield_after_step
                .entry(sid.clone())
                .or_default() += 1;
        }
        self.emit_snapshot();
        let c = self.clone();
        tauri::async_runtime::spawn(async move {
            let _slot = match slot {
                SessionAcquireResult::Immediate(g) => g,
                SessionAcquireResult::Queued(w) => w.wait().await,
            };
            let _permit = match limit {
                Some(s) => Some(s.acquire_owned().await.unwrap()),
                None => None,
            };
            let result = {
                let mut g = c.inner.lock().unwrap();
                if yield_after {
                    if let Some(n) = g.yield_after_step.get_mut(&sid) {
                        *n = n.saturating_sub(1);
                        if *n == 0 {
                            g.yield_after_step.remove(&sid);
                        }
                    }
                }
                claim(&mut g.persisted, &p, config::save_state)
            };
            let (p, allowed) = match result {
                Ok(Some(a)) => a,
                other => {
                    if let Err(e) = other {
                        append_poller_log_lines(&[format!("{} 领取失败：{e}", p.task.task_id)]);
                        c.execution_error(&sid, &p.task.task_id, format!("领取邮件任务失败。{e}"));
                    }
                    c.emit_snapshot();
                    c.resume_suspended_email_task(&sid).await;
                    return;
                }
            };
            let _running = SessionRunningGuard::acquire(c.clone(), sid.clone());
            c.execute_unified_job(p, allowed, None, false, None).await;
            c.resume_suspended_email_task(&sid).await;
        });
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    static SUBMITS: AtomicU64 = AtomicU64::new(0);
    static RECOVERIES: AtomicU64 = AtomicU64::new(0);
    pub(in crate::runner) fn inject_save_failure(submit: bool) -> Result<(), String> {
        let phase = std::env::var("HARNESS_DISPATCH_SMOKE_PHASE").unwrap_or_default();
        if !phase.starts_with("last-") {
            return Ok(());
        }
        let (counter, failures) = if submit {
            (&SUBMITS, 1)
        } else {
            (&RECOVERIES, if phase == "last-repeat" { 2 } else { 0 })
        };
        if counter.fetch_add(1, Ordering::SeqCst) < failures {
            Err("injected disk failure".into())
        } else {
            Ok(())
        }
    }

    #[cfg(windows)]
    fn last_followup(c: &AppController, phase: &str) {
        let mut task = mail_task("T905");
        let mut step = task.steps[0].clone();
        step.index = 2;
        step.instruction = "第二步".into();
        task.steps.push(step);
        let sid = resolve_or_create_session_in_list(
            &mut c.inner.lock().unwrap().persisted.sessions,
            &task,
        )
        .0;
        let hold = c.session_locks.try_acquire(&sid).unwrap();
        c.enqueue_task(task).unwrap();
        let raw="From: dispatch-test@example.invalid\r\nSubject: [HARNESS] T905 DISPATCH\r\nIn-Reply-To: <T905@example.invalid>\r\nMessage-ID: <last>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n发送方式：排队\n步骤：1. GPT：失败跟进不得执行";
        let mut inbox = mail::PollOutcome::default();
        c.inner
            .lock()
            .unwrap()
            .filter()
            .accept(23, 9, raw.as_bytes(), &mut inbox)
            .unwrap();
        let route = inbox.emails.remove(0);
        let mail::RoutedDispatchEmail::Incoming(source) = route.clone() else {
            panic!()
        };
        let states = mail_states(&c.inner.lock().unwrap(), &source);
        let effect = tauri::async_runtime::block_on(
            dispatch_fallback::MailDispatchCoordinator::interpret(
                route,
                None,
                &states,
                "test",
                dispatch_fallback::SemanticMode::Online,
                |_, _| async {
                    Ok(semantic_router::SemanticOutput{content:r#"{"intent_note":"追加步骤","action":"followup","target":{"resolved":"T905"},"steps":[{"source_line":2}]}"#.into(),actual_model:None,finish_reason:Some("stop".into())})
                },
            ),
        );
        assert!(c.apply_mail(source, None, effect).unwrap());
        assert_eq!(c.session_locks.queued_count(&sid), 2);
        drop(hold);
        let failures = if phase == "last-repeat" { 2 } else { 0 };
        let mut observed = HashSet::new();
        for _ in 0..800 {
            {
                let g = c.inner.lock().unwrap();
                if SUBMITS.load(Ordering::SeqCst) > 0 {
                    assert!(g.retry_pending("<last>"));
                    assert!(!g.persisted.processed_email_ids.contains("<last>"));
                    assert_eq!(g.notice_view().mail_notices.len(), 1);
                    assert!(crate::mobile_access::tasks::task_alerts(&g, 64)
                        .iter()
                        .any(|a| a.kind == "rejected"));
                    let attempts = RECOVERIES.load(Ordering::SeqCst);
                    if attempts <= failures {
                        assert_eq!(g.suspended_email_tasks[&sid][0], "T905");
                        let t = g.persisted.tasks[0].paused_state.as_ref().unwrap();
                        assert_eq!(
                            (
                                t.failed_step_pos,
                                t.completed_outputs.len(),
                                t.completed_outputs[0].step_index
                            ),
                            (1, 1, 1)
                        );
                        assert_eq!(g.ephemeral_mail_notices.len(), 1);
                        assert!(g.persisted.mail_notices.is_empty());
                        assert_eq!(g.persisted.tasks[0].status, TaskStatus::Pending);
                        if observed.insert(attempts) {
                            println!("BLOCK2 {phase} failed_recoveries={attempts} peek=2 completed=[1] pending_retry=true visible=true");
                        }
                    } else if g.active_sends.is_empty()
                        && g.persisted.tasks[0].status == TaskStatus::Completed
                        && g.pending_suspended_recovery.is_empty()
                    {
                        assert_eq!(observed.len(), failures as usize + 1);
                        assert_eq!(SUBMITS.load(Ordering::SeqCst), 1);
                        assert_eq!(attempts, failures + 1);
                        assert!(
                            g.suspended_email_tasks.is_empty()
                                && g.ephemeral_mail_notices.is_empty()
                        );
                        let db = config::load_state();
                        assert_eq!(db.mail_notices.len(), 1);
                        let n = &db.mail_notices[0];
                        assert!(db.sessions.iter().any(|s| s
                            .messages
                            .iter()
                            .any(|m| m.id == n.message_id && m.content.contains("写盘失败"))));
                        let r = &db.tasks[0];
                        assert_eq!(r.batches[0].control.generation, 2);
                        let steps = r
                            .logs
                            .iter()
                            .filter_map(|s| {
                                s.split_once("dispatch-smoke-start ").map(|(_, step)| step)
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(steps, ["1", "2"]);
                        assert_eq!(
                            r.logs.iter().filter(|s| s.contains("自动恢复任务")).count(),
                            1
                        );
                        assert_eq!(db.sent_done_tasks["T905"].via, "test-transport");
                        println!("BLOCK2 {phase} submits=1 saved_followups=0 recovery_saves={attempts} generation=2 executed={steps:?} notice_saved=1 retry_pending=true");
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("未完成断点恢复");
    }

    fn mail_task(id: &str) -> DispatchTask {
        let raw = format!("From: dispatch-test@example.invalid\r\nSubject: [HARNESS] {id} DISPATCH\r\nMessage-ID: <{id}@example.invalid>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务编号：{id}\r\n任务：测试派发\r\n会话：恢复测试\r\n执行方式：串行\r\n步骤：\r\n1. GPT：回复 dispatch-smoke-ok\r\n");
        match mail::parse_explicit_protocol_email_bytes(raw.as_bytes(), "uid:1:2").unwrap() {
            mail::ParsedDispatchEmail::Task { task, .. } => task,
            _ => panic!("invalid smoke message"),
        }
    }

    #[test]
    fn restart_checks_ownership_admission_and_failed_saves() {
        let mut db = PersistedState::default();
        let task = mail_task("T901");
        let (sid, ..) = resolve_or_create_session_in_list_with_projects(
            &mut db.sessions,
            &mut db.projects,
            &task,
        );
        let r = TaskRecord {
            loop_state: None,
            delivered_attachments: vec![],
            legacy_generation: None,
            batches: vec![],
            task_id: task.task_id.clone(),
            description: task.description.clone(),
            mode: task.mode,
            status: TaskStatus::Pending,
            current_step: "等待".into(),
            logs: vec![],
            created_at: now_str(),
            updated_at: now_str(),
            pending_done: None,
            session_id: Some(sid),
            paused_state: None,
        };
        assert!(reserve(
            &mut db,
            &[],
            r.clone(),
            task.clone(),
            "test".into(),
            None,
            None,
            |_| Err("disk".into())
        )
        .is_err());
        assert!(
            db.tasks.is_empty()
                && db.processed_email_ids.is_empty()
                && db.sessions[0].messages.is_empty()
        );
        let p = reserve(
            &mut db,
            &["parent".into()],
            r,
            task,
            "test".into(),
            None,
            None,
            |_| Ok(()),
        )
        .unwrap();
        mobile::on_restart(&mut db);
        let mut stale = db.clone();
        stale.sessions[0].allowed_agents = vec![AgentKind::Gemini];
        assert!(claim(&mut stale, &p, |_| Ok(())).unwrap().is_none());
        assert_eq!(stale.tasks[0].status, TaskStatus::Paused);
        let mut paused = db.clone();
        paused.tasks[0].status = TaskStatus::Paused;
        assert!(claim(&mut paused, &p, |_| panic!()).unwrap().is_none());
        let mut failed = db.clone();
        assert!(claim(&mut failed, &p, |_| Err("disk".into())).is_err());
        assert!(pending(&failed.tasks[0]).is_some());
        assert!(failed.sessions[0].messages.last().unwrap().is_queued);
        failed.processed_email_ids.insert("other".into());
        let mut db: PersistedState =
            serde_json::from_slice(&serde_json::to_vec(&failed).unwrap()).unwrap();
        mobile::on_restart(&mut db);
        assert!(db.processed_email_ids.contains("parent"));
        let mut old = serde_json::to_value(&db).unwrap();
        old.as_object_mut().unwrap().remove("cancelled_email_ids");
        old["tasks"][0]
            .as_object_mut()
            .unwrap()
            .remove("delivered_attachments");
        let legacy: PersistedState = serde_json::from_value(old).unwrap();
        assert_eq!(legacy.processed_email_ids, db.processed_email_ids);
        assert!(
            legacy.cancelled_email_ids.is_empty()
                && legacy.tasks[0].delivered_attachments.is_empty()
        );
        assert!(claim(&mut db, &p, |_| Ok(())).unwrap().is_some());
        assert!(claim(&mut db, &p, |_| panic!()).unwrap().is_none());
        mobile::on_restart(&mut db);
        mobile::on_restart(&mut db);
        assert_eq!(db.tasks[0].status, TaskStatus::Interrupted);
        assert_eq!(db.sessions[0].messages.len(), 2);
        assert!(pending(&db.tasks[0]).is_none());
    }

    #[test]
    #[ignore = "read-only measurement of a supplied installed state"]
    fn measure_state_round_trip() {
        let bytes = fs::read(std::env::var_os("HARNESS_MEASURE_STATE").unwrap()).unwrap();
        let db: PersistedState = serde_json::from_slice(&bytes).unwrap();
        let compact = serde_json::to_vec(&db).unwrap();
        let restored: PersistedState = serde_json::from_slice(&compact).unwrap();
        let mut before: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let mut after = serde_json::to_value(&restored).unwrap();
        for v in [&mut before, &mut after] {
            v["processed_email_ids"]
                .as_array_mut()
                .unwrap()
                .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        }
        println!(
            "before={} compact={} tasks={} sessions={} messages={} equivalent={}",
            bytes.len(),
            compact.len(),
            db.tasks.len(),
            db.sessions.len(),
            db.sessions.iter().map(|s| s.messages.len()).sum::<usize>(),
            before == after
        );
        for k in before.as_object().unwrap().keys() {
            assert!(before[k] == after[k], "changed field {k}");
        }
        assert!(before == after);
    }

    // Run in two processes so queued futures and execution locks cannot survive the restart.
    #[cfg(windows)]
    #[test]
    fn dispatch_restart_smoke() {
        const PHASE: &str = "HARNESS_DISPATCH_SMOKE_PHASE";
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        if let Ok(phase) = std::env::var(PHASE) {
            assert_eq!(config::resolve_data_dir(), dir);
            assert!(!config::config_path().exists());
            let app = tauri::Builder::default()
                .any_thread()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let c = AppController::new(app.handle().clone());
            c.require_task_writer().unwrap();
            {
                let mut g = c.inner.lock().unwrap();
                g.config.gmail_account = "dispatch-test@example.invalid".into();
                g.config.gmail_app_password = "unused".into();
            }
            let wait = |id: &str| {
                for _ in 0..300 {
                    {
                        let g = c.inner.lock().unwrap();
                        if g.active_sends.is_empty()
                            && g.persisted
                                .tasks
                                .iter()
                                .any(|r| r.task_id == id && r.status == TaskStatus::Completed)
                        {
                            assert_eq!(g.persisted.sent_done_tasks[id].via, "test-transport");
                            assert_eq!(
                                fs::read_to_string(config::task_log_file_path(id))
                                    .unwrap()
                                    .matches("dispatch-smoke-start")
                                    .count(),
                                1
                            );
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                panic!("no DONE for {id}");
            };
            if phase == "workspace" {
                // The roles lookup searches the working directory before HARNESS_CONFIG_DIR.
                std::env::set_current_dir(dir).unwrap();
                let roles = dir.join("agent-roles.json");
                fs::write(&roles, include_bytes!("../../../agent-roles.json")).unwrap();
                assert_eq!(crate::router::resolve_roles_json_path(), roles);
                tauri::async_runtime::block_on(crate::mobile_access::workspace_desktop_roundtrip(c));
            } else if phase == "unified" {
                tauri::async_runtime::block_on(mobile::unified_tests::exercise(&c,
                    mail_task("T909"), mail_task("T910"), mail_task("T911")));
            } else if phase == "legacy" {
                let mut old = super::super::overhaul_tests::paused_record();
                old.task_id = "T906".into();
                old.paused_state = None;
                old.status = TaskStatus::SendFailed;
                old.current_step = "发信失败".into();
                let pending: PendingDoneEmail = serde_json::from_value(serde_json::json!({
                    "subject":"[HARNESS] T906 DONE", "reply_to":"dispatch-test@example.invalid",
                    "body":"dispatch-smoke-ok 原始正文", "message_id":"<old@dispatch.invalid>"
                })).unwrap();
                old.pending_done = Some(pending.clone());
                c.inner.lock().unwrap().persisted.tasks.push(old);
                c.resume_pending_done_emails();
                c.resume_pending_done_emails();
                for _ in 0..200 {
                    {
                        let g = c.inner.lock().unwrap();
                        if g.active_sends.is_empty() && g.persisted.tasks[0].pending_done.is_none() {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                {
                    let mut g = c.inner.lock().unwrap();
                    let sent = &g.persisted.sent_done_tasks["T906"];
                    assert_eq!(sent.via, "test-transport");
                    assert_eq!(sent.message_id, pending.message_id);
                    assert_eq!(sent.dispatch_email_id, None);
                    assert!(g.persisted.tasks[0].pending_done.is_none());
                    // Simulate a crash between the disk marker and clearing the pending state.
                    g.persisted.sent_done_tasks.clear();
                    g.persisted.tasks[0].pending_done = Some(pending);
                }
                c.resume_pending_done_emails();
                let mut g = c.inner.lock().unwrap();
                assert!(g.persisted.tasks[0].pending_done.is_none() && g.active_sends.is_empty());
                assert_eq!(g.persisted.tasks[0].logs.iter().filter(|l| l.contains("已发送完成邮件")).count(), 1);
                let sends = || mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst);
                assert_eq!(sends(), 1);

                // Consume both pre-batch pauses via the desktop command, with the same mail settings.
                g.persisted.sessions.insert(0, serde_json::from_value(serde_json::json!({
                    "id":"session", "title":"旧会话", "allowed_agents":["Gpt","Gemini"],
                    "created_at":"a","updated_at":"a","messages":[]
                })).unwrap());
                for id in ["T907", "T908"] {
                    let mut r = super::super::overhaul_tests::paused_record();
                    r.task_id = id.into();
                    r.legacy_generation = Some(7);
                    let p = r.paused_state.as_mut().unwrap();
                    p.task = mail_task(id);
                    p.completed_outputs.clear();
                    if id == "T907" {
                        p.task.reply_to.clear();
                        p.task.email_id = "old-chat".into();
                    }
                    g.persisted.tasks.push(r);
                }
                for _ in 0..2 {
                    config::save_state(&g.persisted).unwrap();
                    g.persisted = config::load_state();
                }
                drop(g);
                for (id, is_mail) in [("T907", false), ("T908", true)] {
                    let (target, dispatch) = {
                        let g = c.inner.lock().unwrap();
                        let r = g.persisted.tasks.iter().find(|r| r.task_id == id).unwrap();
                        assert!(r.batches.is_empty());
                        (mobile::pause_target(r, &g.persisted.sessions[0]).unwrap(),
                            r.paused_state.as_ref().unwrap().task.email_id.clone())
                    };
                    c.takeover_paused_task("session".into(), id.into(), target, AgentKind::Gpt,
                        None, None, None).unwrap();
                    for _ in 0..200 {
                        {
                            let g = c.inner.lock().unwrap();
                            if g.active_sends.is_empty() && g.persisted.tasks.iter()
                                .any(|r| r.task_id == id && r.status == TaskStatus::Completed) { break; }
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    let g = c.inner.lock().unwrap();
                    let r = g.persisted.tasks.iter().find(|r| r.task_id == id).unwrap();
                    assert_eq!(r.status, TaskStatus::Completed, "{id}: {:?}", r.logs);
                    assert!(r.paused_state.is_none() && r.pending_done.is_none());
                    assert_eq!(r.legacy_generation, Some(8));
                    assert_eq!(g.persisted.sent_done_tasks.get(id).and_then(|s| s.dispatch_email_id.as_ref()),
                        is_mail.then_some(&dispatch));
                    assert_eq!(sends(), 1 + usize::from(is_mail));
                }
            } else if phase.starts_with("last-") {
                last_followup(&c, &phase);
            } else if phase == "accept" {
                c.enqueue_task(mail_task("T901")).unwrap();
                wait("T901");
                let sid = c.inner.lock().unwrap().persisted.sessions[0].id.clone();
                let hold = c.session_locks.try_acquire(&sid).unwrap();
                let token = StepCancelToken::new();
                let _registered = c.register_cancel_token(
                    &sid,
                    "busy".into(),
                    "T901".into(),
                    1,
                    "GPT".into(),
                    token.clone(),
                    None,
                );
                let before = c.session_locks.queued_count(&sid);
                let raw="From: dispatch-test@example.invalid\r\nSubject: [HARNESS] T904 DISPATCH\r\nMessage-ID: <archive>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n会话：恢复测试\n步骤：1. GPT：旧步骤\n发送方式：立即执行\n要求：存档";
                let mut inbox = mail::PollOutcome::default();
                c.inner
                    .lock()
                    .unwrap()
                    .filter()
                    .accept(23, 4, raw.as_bytes(), &mut inbox)
                    .unwrap();
                let email = inbox.emails.remove(0);
                let mail::RoutedDispatchEmail::Incoming(m) = &email else {
                    panic!()
                };
                let source = m.clone();
                let effect = tauri::async_runtime::block_on(
                    dispatch_fallback::MailDispatchCoordinator::interpret(
                        email,
                        None,
                        &[],
                        "test",
                        dispatch_fallback::SemanticMode::Online,
                        |_, _| async {
                            Ok(semantic_router::SemanticOutput{content:r#"{"action":"notify","intent_note":"本信委托","steps":[],"ignored_lines":[1,2,3,4]}"#.into(),actual_model:None,finish_reason:Some("stop".into())})
                        },
                    ),
                );
                assert!(!c.apply_mail(source, None, effect).unwrap());
                assert_eq!(token.cancel_reason(), None);
                assert_eq!(c.session_locks.queued_count(&sid), before);
                let raw="From: dispatch-test@example.invalid\r\nSubject: [HARNESS] T902 DISPATCH\r\nMessage-ID: <T902@example.invalid>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务编号：T902\n任务：测试派发\n会话：恢复测试\n执行方式：串行\n步骤：\n1. GPT：回复 dispatch-smoke-ok";
                let mut inbox = mail::PollOutcome::default();
                c.inner
                    .lock()
                    .unwrap()
                    .filter()
                    .accept(23, 2, raw.as_bytes(), &mut inbox)
                    .unwrap();
                assert!(tauri::async_runtime::block_on(c.receive_mail(
                    inbox.emails.remove(0),
                    dispatch_fallback::SemanticMode::Disabled
                ))
                .unwrap());
                assert_eq!(token.cancel_reason(), None);
                assert_eq!(c.session_locks.queued_count(&sid), before + 1);
                let saved = config::load_state();
                assert!(
                    saved.processed_email_ids.contains("<archive>")
                        && saved.processed_email_ids.contains("uid:23:2")
                );
                assert!(!saved.tasks.iter().any(|r| r.task_id == "T904"));

                assert!(pending(&config::load_state().tasks[0]).is_some());
                std::mem::forget(hold);
            } else {
                let limit = Arc::new(Semaphore::new(0));
                c.resume_queued_mail_with_limit(limit.clone());
                let mut fresh = mail_task("T903");
                fresh.session_name = Some("独立新会话".into());
                c.enqueue_task(fresh).unwrap();
                wait("T903");
                assert!(config::load_state()
                    .tasks
                    .iter()
                    .any(|r| r.task_id == "T902" && pending(r).is_some()));
                limit.add_permits(1);
                wait("T902");
                c.enqueue_task(mail_task("T902")).unwrap();
                assert_eq!(config::load_state().tasks.len(), 3);
            }
            println!("phase={phase} pid={} OK", std::process::id());
            return;
        }
        let paths = [
            "harness.config.json",
            "agent-roles.json",
            "harness.state.json",
            "harness.state.lock",
            "logs/T918.log", "done_sent/T918.json",
            "logs/T919.log", "done_sent/T919.json",
            "logs/T920.log", "done_sent/T920.json",
            "logs/T921.log", "done_sent/T921.json",
            "logs/T922.log", "done_sent/T922.json",
            "logs/T923.log", "done_sent/T923.json",
            "logs/T924.log", "done_sent/T924.json",
            "logs/T925.log", "done_sent/T925.json",
            "logs/T926.log", "done_sent/T926.json",
            "logs/T927.log", "done_sent/T927.json",
            "logs/T928.log", "done_sent/T928.json",
            "logs/T929.log", "done_sent/T929.json",
            "logs/T930.log", "done_sent/T930.json",
            "logs/T909.log", "done_sent/T909.json",
            "logs/T910.log", "done_sent/T910.json",
            "logs/T911.log", "done_sent/T911.json",
            "logs/T912.log", "done_sent/T912.json",
            "logs/T906.log",
            "done_sent/T906.json",
            "logs/T907.log",
            "done_sent/T907.json",
            "logs/T908.log",
            "done_sent/T908.json",
            "logs/T905.log",
            "done_sent/T905.json",
            "logs/T901.log",
            "logs/T902.log",
            "logs/T903.log",
            "done_sent/T901.json",
            "done_sent/T902.json",
            "done_sent/T903.json",
        ];
        for path in paths {
            assert!(!dir.join(path).exists(), "smoke path occupied: {path}");
        }
        for phase in ["workspace", "unified", "legacy", "last-once", "last-repeat", "accept", "restart"] {
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "runner::mail_recovery::tests::dispatch_restart_smoke",
                    "--nocapture",
                ])
                .env(PHASE, phase)
                .env("HARNESS_CONFIG_DIR", dir)
                .status()
                .unwrap();
            for path in &paths[if phase == "workspace" { 0 } else { 2 }..] {
                if !status.success() || phase != "accept" {
                    let file = dir.join(path);
                    if file.is_file() {
                        fs::remove_file(file).unwrap();
                    }
                }
            }
            assert!(status.success(), "{phase}");
        }
    }
}
