//! Drive the actual session queue and persistence with the existing test transport and engine.
use super::*;

impl AppController {
    #[cfg(windows)]
    pub(crate) async fn recover_parallel_member_for_test(&self, tid: &str) {
        let check = {
            let mut g = self.inner.lock().unwrap();
            let r = g
                .persisted
                .tasks
                .iter_mut()
                .find(|r| r.task_id == tid)
                .unwrap();
            quota::Check::begin(r, 230).unwrap()
        };
        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_secs(4),
                self.finish_quota_check(&check, Ok(quota::Availability::Ready)),
            )
            .await
            .unwrap()
            .unwrap();
        }
    }

    pub(in crate::runner) async fn smoke_step(
        &self,
        sid: &str,
        task: &DispatchTask,
        step: &TaskStep,
        generation: Option<u64>,
    ) -> Result<(), StepFailure> {
        if task.mode == ExecutionMode::Loop {
            if task.description == "hold-loop-amend" && step.index <= 2 {
                let expected = if step.index == 1 {
                    "执行期间补充甲"
                } else {
                    "审查期间补充乙"
                };
                wait(self, |g| {
                    g.persisted
                        .sessions
                        .iter()
                        .find(|s| s.id == sid)?
                        .messages
                        .iter()
                        .any(|m| m.content == expected)
                        .then_some(())
                })
                .await;
                if step.index == 1 {
                    let path = config::task_verdict_file_path(sid, &task.task_id);
                    context::write_review_verdict_file(
                        &path,
                        &ReviewVerdictRecord {
                            session_id: sid.into(),
                            task_id: task.task_id.clone(),
                            step_index: 2,
                            verdict: "通过".into(),
                            reviewer_agent: "GPT".into(),
                            reviewed_at: now_str(),
                            reason: "无效旧结论".into(),
                            raw_conclusion_line: "审查结论：通过".into(),
                        },
                    )
                    .unwrap();
                    assert!(matches!(
                        context::read_review_verdict_file(&path),
                        context::VerdictFileStatus::Valid(_)
                    ));
                }
                return Ok(());
            }
            // Only the second review runs out of quota. The first review in
            // the redo case waits on the real cancellation token.
            if !matches!(
                (task.description.as_str(), step.index),
                (
                    "quota-loop-auto" | "quota-loop-switch" | "quota-loop-pause",
                    4
                ) | ("hold-loop-redo", 2)
            ) {
                return Ok(());
            }
        }
        let reopen = task.description == "hold-members-reopen";
        let hold = reopen
            || step.instruction.starts_with("hold-")
                && !(step.instruction == "hold-boundary" && step.index == 1);
        if !hold
            && !step.instruction.starts_with("quota-")
            && !step.instruction.starts_with("fail-member")
        {
            return Ok(());
        }
        if starts(&self.inner.lock().unwrap(), &task.task_id, step.index)
            > if reopen { 2 } else { 1 }
        {
            return Ok(());
        }
        let mut fail = StepFailure {
            agent: step.agent,
            error: "额度耗尽".into(),
            process_events: vec![],
            duration_secs: None,
            interrupted: false,
            preempted: false,
            quota_wait: None,
        };
        if step.instruction.starts_with("fail-member") {
            if step.index == 2 {
                return Ok(());
            }
            fail.error = "成员执行失败".into();
            return Err(fail);
        }
        if !hold || step.instruction == "hold-members-quota" && step.index == 1 {
            fail.quota_wait = Some(quota::QuotaWait::new(
                "pool".into(),
                None,
                100,
                Some(200),
                false,
                0,
            ));
            return Err(fail);
        }
        let run_id = next_message_id();
        let token = StepCancelToken::new();
        let _cancel = self.register_cancel_token(
            sid,
            run_id.clone(),
            task.task_id.clone(),
            step.index,
            "GPT".into(),
            token.clone(),
            generation,
        );
        self.inner.lock().unwrap().live_runs.push(
            serde_json::from_value(json!({
                "run_id":run_id,"session_id":sid,"task_id":task.task_id,"step_index":step.index,
                "agent":step.agent,"label":"回归","elapsed_secs":0
            }))
            .unwrap(),
        );
        let _guard = LiveRunGuard {
            controller: self.clone(),
            run_id,
        };
        self.emit_live_runs();
        if step.index == 1 && step.instruction.starts_with("hold-parallel-") {
            wait(self, |g| {
                g.live_runs
                    .iter()
                    .any(|run| run.task_id == task.task_id && run.step_index == 2)
                    .then_some(())
            })
            .await;
            return Ok(());
        }
        let reason = tokio::time::timeout(Duration::from_secs(12), token.cancelled())
            .await
            .expect("no cancel");
        fail.interrupted = reason == agent::CancelReason::ManualInterrupt;
        fail.preempted = !fail.interrupted;
        fail.error = "步骤已打断".into();
        Err(fail)
    }
}

fn starts(g: &SharedInner, tid: &str, index: usize) -> usize {
    let r = g.persisted.tasks.iter().find(|r| r.task_id == tid).unwrap();
    let marker = format!("dispatch-smoke-start {index}");
    r.logs.iter().filter(|l| l.ends_with(&marker)).count()
}

async fn wait<T>(c: &AppController, read: impl Fn(&SharedInner) -> Option<T>) -> T {
    for _ in 0..400 {
        if let Some(v) = read(&c.inner.lock().unwrap()) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let g = c.inner.lock().unwrap();
    panic!(
        "no transition: {:?}, {:?}",
        g.poller_status,
        g.persisted
            .tasks
            .iter()
            .map(|r| (&r.task_id, r.status, &r.current_step))
            .collect::<Vec<_>>()
    )
}

async fn live(c: &AppController, except: &str) -> LiveStepRun {
    wait(c, |g| {
        AppController::state_snapshot(g, true, |_| 0)
            .live_runs
            .into_iter()
            .find(|v| v.task_id != except && v.target.is_some())
    })
    .await
}

fn chat(c: &AppController, sid: &str, content: &str, agent: Option<&str>) {
    c.send_user_chat(
        Some(("phone", content)),
        serde_json::from_value(json!({
            "sessionId":sid, "content":content, "selectedAgent":agent
        }))
        .unwrap(),
    )
    .unwrap();
}

fn control(c: &AppController, run: &LiveStepRun, op: &str) {
    let t = run.target.as_ref().unwrap();
    let mut body = json!({"batch":t.id,"expected":t.expected,"kind":t.live_key});
    if op == "pause" {
        body["kind"] = json!("running");
        body["live_key"] = json!(t.live_key);
    }
    let (receipt, _) = submit(
        &mut c.inner.lock().unwrap(),
        "phone",
        &run.run_id,
        op,
        &t.id,
        &t.revision,
        body.to_string().as_bytes(),
        config::save_state,
    )
    .unwrap();
    assert_eq!(receipt.state, "done", "{}", receipt.reason);
}

async fn status(c: &AppController, tid: &str, expected: TaskStatus) {
    wait(c, |g| {
        g.persisted
            .tasks
            .iter()
            .find(|r| r.task_id == tid && r.status == expected)
            .map(|_| ())
    })
    .await;
}

async fn sent(c: &AppController, tid: &str, original: &str, count: usize) {
    wait(c, |g| {
        (g.active_sends.is_empty() && g.persisted.sent_done_tasks.contains_key(tid)).then_some(())
    })
    .await;
    let g = c.inner.lock().unwrap();
    let receipt = &g.persisted.sent_done_tasks[tid];
    assert_eq!(receipt.dispatch_email_id.as_deref(), Some(original));
    assert_eq!(receipt.via, "test-transport");
    assert_eq!(
        mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst),
        count
    );
}

async fn phone_claim(c: &AppController, job: Job) {
    let _slot = c.session_locks.acquire_queued(&job.sid).await;
    let (p, allowed) = {
        let mut g = c.inner.lock().unwrap();
        let claim = claim_saved(&mut g, &job, true, config::save_state).unwrap();
        assert!(claim_saved(&mut g, &job, true, config::save_state).is_none());
        claim
    };
    c.execute_unified_job(p, allowed, None, false, None).await;
}

async fn late_quota_results(c: &AppController, sid: &str) {
    for (i, action) in ["pause", "cancel", "takeover", "moved", "missing"]
        .into_iter()
        .enumerate()
    {
        // Keep the trigger neutral. "takeover" in a chat directly resumes the previous pause.
        chat(c, sid, &format!("quota-{i}"), Some("Gpt"));
        let tid = wait(c, |g| {
            g.persisted
                .tasks
                .iter()
                .find(|r| quota::waiting(r).is_some())
                .map(|r| r.task_id.clone())
        })
        .await;
        let check = {
            let mut g = c.inner.lock().unwrap();
            let r = g
                .persisted
                .tasks
                .iter_mut()
                .find(|r| r.task_id == tid)
                .unwrap();
            let check = quota::Check::begin(r, 230).unwrap();
            config::save_state(&g.persisted).unwrap();
            check
        };
        match action {
            "cancel" | "pause" => {
                c.stop_quota_recovery(sid, &tid, action == "cancel")
                    .unwrap();
            }
            "takeover" => {
                let target = c
                    .initial_snapshot()
                    .tasks
                    .into_iter()
                    .find(|r| r.task_id == tid)
                    .unwrap()
                    .target;
                c.takeover_paused_task(
                    sid.into(),
                    tid.clone(),
                    target,
                    AgentKind::Gpt,
                    Some("replacement".into()),
                    None,
                    None,
                )
                .unwrap();
            }
            _ => {
                let mut g = c.inner.lock().unwrap();
                let db = &mut g.persisted;
                db.sessions[0].project_id = Some("missing".into());
                if action == "moved" {
                    db.projects.push(Project {
                        id: "missing".into(),
                        name: "已移动".into(),
                        created_at: now_str(),
                        path: std::env::temp_dir()
                            .join("absent-project-T469")
                            .display()
                            .to_string(),
                    });
                }
            }
        }
        for _ in 0..2 {
            c.finish_quota_check(&check, Ok(quota::Availability::Ready))
                .await
                .unwrap();
        }
        // Stale callbacks return immediately. The separately queued manual takeover
        // must finish on its own before we count starts and inspect the final state.
        if action == "takeover" {
            status(c, &tid, TaskStatus::Completed).await;
        }
        let mut g = c.inner.lock().unwrap();
        assert_eq!(
            starts(&g, &tid, 1),
            if action == "takeover" { 2 } else { 1 }
        );
        let r = g.persisted.tasks.iter().find(|r| r.task_id == tid).unwrap();
        assert!(r.pending_done.is_none() && quota::waiting(r).is_none());
        match action {
            "cancel" => assert_eq!(r.status, TaskStatus::Interrupted),
            "takeover" => assert_eq!(r.status, TaskStatus::Completed),
            "pause" => assert!(matches!(
                r.paused_state.as_ref().unwrap().pause_reason,
                PauseReason::ManualStop
            )),
            _ => {
                assert_eq!(r.status, TaskStatus::Paused);
                let p = r.paused_state.as_ref().unwrap();
                assert_eq!(p.failed_step_pos, 0);
                assert!(p.failure_reason.contains("重新绑定"));
                assert_eq!(
                    p.failure_reason.contains("absent-project-T469"),
                    action == "moved"
                );
                g.persisted.sessions[0].project_id = None;
                g.persisted.projects.retain(|p| p.id != "missing");
            }
        }
        assert_eq!(
            mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst),
            3
        );
    }
}

pub(in crate::runner) async fn exercise(
    c: &AppController,
    mut mail: DispatchTask,
    mut second: DispatchTask,
    mut third: DispatchTask,
) {
    c.inner.lock().unwrap().capabilities = capabilities::default_capabilities();
    mail.steps[0].instruction = "hold-email".into();
    let original = mail.email_id.clone();
    c.enqueue_task(mail).unwrap();
    let first = live(c, "").await;
    let sid = &first.session_id;
    chat(c, sid, "仅记录", None);
    chat(c, sid, "仅记录", None);
    {
        let g = c.inner.lock().unwrap();
        assert_eq!(g.persisted.tasks.len(), 1);
        assert!(!g.active_cancels[sid][0].token.is_cancelled());
        assert_eq!(
            g.persisted.sessions[0]
                .messages
                .iter()
                .filter(|m| m.content == "仅记录")
                .count(),
            1
        );
    }
    chat(c, sid, "hold-first", Some("Gpt"));
    let insert = live(c, "T909").await;
    chat(c, sid, "第二次插队", Some("Gpt"));
    sent(c, "T909", &original, 1).await;
    {
        let g = c.inner.lock().unwrap();
        assert_eq!(starts(&g, "T909", 1), 2);
        let r = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == "T909")
            .unwrap();
        assert_eq!(
            r.logs.iter().filter(|l| l.contains("自动恢复任务")).count(),
            1
        );
        assert_eq!(
            g.persisted
                .tasks
                .iter()
                .find(|r| r.task_id == insert.task_id)
                .unwrap()
                .status,
            TaskStatus::Interrupted
        );
        assert!(g.suspended_email_tasks.is_empty());
    }
    chat(c, sid, "hold-local", Some("Gpt"));
    let local = live(c, "").await;
    control(c, &local, "pause");
    status(c, &local.task_id, TaskStatus::Paused).await;
    let target = {
        let g = c.inner.lock().unwrap();
        let r = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == local.task_id)
            .unwrap();
        pause_target(r, &g.persisted.sessions[0]).unwrap()
    };
    c.takeover_paused_task(
        sid.clone(),
        local.task_id.clone(),
        target,
        AgentKind::Gpt,
        None,
        None,
        Some("保留 T469-note.md".into()),
    )
    .unwrap();
    status(c, &local.task_id, TaskStatus::Completed).await;
    chat(c, sid, "hold-stop", Some("Gpt"));
    let stop = live(c, "").await;
    control(c, &stop, "interrupt");
    status(c, &stop.task_id, TaskStatus::Interrupted).await;
    {
        let g = c.inner.lock().unwrap();
        assert!(g.persisted.sessions[0]
            .messages
            .iter()
            .all(|m| !m.content.contains(&local.task_id)));
        assert_eq!(
            mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(g.persisted.sent_done_tasks.len(), 1);
        assert!(g.persisted.tasks.iter().all(|r| r.pending_done.is_none()));
    }
    second.email_id = "uid:1:3".into();
    second.steps[0].instruction = "hold-takeover".into();
    c.enqueue_task(second).unwrap();
    let run = live(c, "").await;
    control(c, &run, "pause");
    status(c, "T910", TaskStatus::Paused).await;
    let job = {
        let mut g = c.inner.lock().unwrap();
        let cap = g
            .capabilities
            .iter_mut()
            .find(|c| c.agent == AgentKind::Gpt)
            .unwrap();
        cap.models.push("replacement".into());
        cap.model_efforts
            .insert("replacement".into(), vec!["high".into()]);
        g.persisted.sessions[0].native_sessions.insert(
            "Gpt".into(),
            AgentNativeSession {
                session_id: "prior-model-thread".into(),
                last_synced_message_id: None,
            },
        );
        let r = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == "T910")
            .unwrap();
        let t = pause_target(r, &g.persisted.sessions[0]).unwrap();
        let id = r.batches.last().unwrap().id.clone();
        let body = json!({"batch":id,"expected":expected(r),"agent":"Gpt",
            "model":"replacement","effort":"high","extra":"继续核对"})
        .to_string();
        let submit_once = |g: &mut SharedInner| {
            submit(
                g,
                "phone",
                "resume",
                "takeover",
                &id,
                &t.revision,
                body.as_bytes(),
                config::save_state,
            )
            .unwrap()
        };
        let (receipt, job) = submit_once(&mut g);
        assert_eq!(receipt.state, "accepted", "{}", receipt.reason);
        assert!(submit_once(&mut g).1.is_none());
        let old = job.unwrap();
        let (restored, error) = config::load_state_for_startup(true);
        assert!(error.is_none());
        g.persisted = restored;
        let disk: PersistedState =
            serde_json::from_slice(&std::fs::read(config::state_path()).unwrap()).unwrap();
        assert_eq!(disk.operations[&old.receipt].state, "paused");
        assert_eq!(
            disk.tasks
                .iter()
                .find(|r| r.task_id == "T910")
                .unwrap()
                .status,
            TaskStatus::Paused
        );
        assert_eq!(submit_once(&mut g).0.state, "paused");
        assert!(mail_recovery::queued(&g.persisted).is_empty());
        assert!(claim_saved(&mut g, &old, true, config::save_state).is_none());
        assert_eq!(
            g.persisted.sessions[0].native_sessions["Gpt"].session_id,
            "prior-model-thread"
        );
        let record = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == "T910")
            .unwrap();
        let target = pause_target(record, &g.persisted.sessions[0]).unwrap();
        reserve_takeover(&mut g, sid, "T910", &target, None, None).unwrap()
    };
    phone_claim(c, job).await;
    sent(c, "T910", "uid:1:3", 2).await;
    {
        let g = c.inner.lock().unwrap();
        assert!(!g.persisted.sessions[0].native_sessions.contains_key("Gpt"));
        assert_eq!(starts(&g, "T910", 1), 2);
        let r = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == "T910")
            .unwrap();
        assert_eq!(json!(r.batches[0])["steps"][0]["model"], "replacement");
    }
    third.email_id = "uid:1:4".into();
    let mut next = third.steps[0].clone();
    next.index = 2;
    next.instruction = "quota-second".into();
    third.steps.push(next);
    let mut failed_save = third.clone();
    failed_save.task_id = "T912".into();
    failed_save.email_id = "uid:1:5".into();
    c.enqueue_task(third).unwrap();
    status(c, "T911", TaskStatus::Paused).await;
    let (old, check) = {
        let mut g = c.inner.lock().unwrap();
        let r = g
            .persisted
            .tasks
            .iter_mut()
            .find(|r| r.task_id == "T911")
            .unwrap();
        let p = r.paused_state.as_ref().unwrap();
        assert_eq!(p.failed_step_pos, 1);
        assert_eq!(p.completed_outputs[0].step_index, 1);
        let old = quota::Check::begin(r, 230).unwrap();
        config::save_state(&g.persisted).unwrap();
        let (restored, error) = config::load_state_for_startup(true);
        assert!(error.is_none());
        g.persisted = restored;
        let r = g
            .persisted
            .tasks
            .iter_mut()
            .find(|r| r.task_id == "T911")
            .unwrap();
        (old, quota::Check::begin(r, 230).unwrap())
    };
    c.finish_quota_check(&old, Ok(quota::Availability::Ready))
        .await
        .unwrap();
    {
        let g = c.inner.lock().unwrap();
        assert_eq!(starts(&g, "T911", 2), 1);
        assert!(check.matches(
            g.persisted
                .tasks
                .iter()
                .find(|r| r.task_id == "T911")
                .unwrap()
        ));
    }
    for _ in 0..2 {
        c.finish_quota_check(&check, Ok(quota::Availability::Ready))
            .await
            .unwrap();
    }
    sent(c, "T911", "uid:1:4", 3).await;
    late_quota_results(c, sid).await;
    c.enqueue_task(failed_save).unwrap();
    wait(c, |g| {
        g.execution_notices.contains_key("T912").then_some(())
    })
    .await;
    {
        let g = c.inner.lock().unwrap();
        assert_eq!(starts(&g, "T912", 1), 1);
        assert_eq!(starts(&g, "T912", 2), 0);
        let disk: PersistedState =
            serde_json::from_slice(&std::fs::read(config::state_path()).unwrap()).unwrap();
        let prior = disk.tasks.iter().find(|r| r.task_id == "T912").unwrap();
        let in_memory = g
            .persisted
            .tasks
            .iter()
            .find(|r| r.task_id == "T912")
            .unwrap();
        assert_eq!(json!(prior), json!(in_memory));
        assert!(prior.pending_done.is_none() && prior.paused_state.is_none());
        let view = g.notice_view();
        assert_eq!(
            view.tasks
                .iter()
                .find(|r| r.task_id == "T912")
                .unwrap()
                .status,
            TaskStatus::Interrupted
        );
        assert!(view
            .sessions
            .iter()
            .find(|s| &s.id == sid)
            .unwrap()
            .messages
            .iter()
            .any(|m| m.content.contains("模拟步骤写盘失败")));
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let file = root.join("AGENTS.md");
    let job = {
        let mut g = c.inner.lock().unwrap();
        assert_eq!(starts(&g, "T911", 1), 1);
        assert_eq!(starts(&g, "T911", 2), 2);
        g.persisted.projects.push(Project {
            id: "p".into(),
            name: "既有项目".into(),
            path: root.display().to_string(),
            created_at: now_str(),
        });
        g.persisted
            .sessions
            .iter_mut()
            .find(|s| s.id == *sid)
            .unwrap()
            .project_id = Some("p".into());
        let step = json!({"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"核对"});
        let req = json!({"session":sid,"project":"p","title":"旧版多步骤","requirements":"回传","steps":[step,step],"files":[file]});
        let (receipt, job) = submit(
            &mut g,
            "phone",
            "legacy",
            "dispatch",
            "",
            "",
            req.to_string().as_bytes(),
            config::save_state,
        )
        .unwrap();
        assert_eq!(receipt.state, "accepted", "{}", receipt.reason);
        let original = job.unwrap();
        let control = |g: &mut SharedInner, verb: &str, fields: Value| {
            let r = g
                .persisted
                .tasks
                .iter()
                .find(|r| r.task_id == original.tid)
                .unwrap();
            let s = g.persisted.sessions.iter().find(|s| s.id == *sid).unwrap();
            let rev = revision(r, s);
            let mut body = json!({"batch":original.id,"expected":expected(r)});
            body.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let (receipt, job) = submit(
                g,
                "legacy",
                verb,
                verb,
                &original.id,
                &rev,
                body.to_string().as_bytes(),
                config::save_state,
            )
            .unwrap();
            assert_ne!(receipt.state, "rejected", "{}", receipt.reason);
            job
        };
        assert!(control(&mut g, "pause", json!({"kind":"queued"})).is_none());
        assert!(claim_saved(&mut g, &original, true, config::save_state).is_none());
        control(
            &mut g,
            "takeover",
            json!({"agent":"Gpt","extra":"继续并返回原文件"}),
        )
        .unwrap()
    };
    let tid = job.tid.clone();
    phone_claim(c, job).await;
    let g = c.inner.lock().unwrap();
    assert_eq!(starts(&g, &tid, 1), 1);
    assert_eq!(starts(&g, &tid, 2), 1);
    let r = g.persisted.tasks.iter().find(|r| r.task_id == tid).unwrap();
    assert_eq!(r.status, TaskStatus::Completed);
    let result =
        crate::mobile_access::tasks::read_first_return(&g.persisted, r.batches.last().unwrap());
    use base64::Engine;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(result["chunk"].as_str().unwrap())
            .unwrap(),
        std::fs::read(file).unwrap()
    );
    assert_eq!(
        mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst),
        3
    );
    drop(g);
    println!("unified: record-only, two inserts, local pause/takeover/stop, original DONE, quota and phone file OK");
    exercise_loops(c).await;
}

async fn exercise_loops(c: &AppController) {
    for case in [
        "quota-loop-auto",
        "quota-loop-switch",
        "quota-loop-pause",
        "hold-loop-redo",
    ] {
        let open = json!({"content":case,"newSessionAllowedAgents":["Gpt","Gemini"],
            "selectedAgent":"All","chatOptions":{"mode":"Loop","max_rounds":3,
            "roles":{"execute":{"agent":"Gpt"},"review":{"agent":"Gpt"}}}});
        let send = |key: &str, data: &Value| {
            c.send_user_chat(
                Some(("phone", key)),
                serde_json::from_value(data.clone()).unwrap(),
            )
            .unwrap()
        };
        let sid = send(case, &open).session_id;
        let tid = wait(c, |g| {
            g.persisted
                .tasks
                .iter()
                .find(|r| r.session_id.as_ref() == Some(&sid))
                .map(|r| r.task_id.clone())
        })
        .await;
        let action = |kind: &str| {
            let summary = c
                .initial_snapshot()
                .sessions
                .into_iter()
                .find(|s| s.id == sid)
                .unwrap();
            let target = json!(summary.active_loop)["target"].clone();
            let request = json!({"sessionId":sid,"content":"","chatOptions":{"loop_action":{"kind":kind,"target":target}}});
            for _ in 0..2 {
                send(&format!("{case}-{kind}"), &request);
            }
        };
        if case == "hold-loop-redo" {
            let run = live(c, "").await;
            assert_eq!(run.step_index, 2);
            assert_eq!(run.task_id, tid);
            chat(c, &sid, "仅在重做中纳入甲", Some("Auto"));
            chat(c, &sid, "仅在重做中纳入甲", Some("Auto"));
            action("redo");
        } else {
            status(c, &tid, TaskStatus::Paused).await;
            let saved = config::load_state();
            let r = saved.tasks.iter().find(|r| r.task_id == tid).unwrap();
            assert!(quota::waiting(r).is_some());
            let p = r.paused_state.as_ref().unwrap();
            assert_eq!(p.failed_step_pos, 3);
            assert_eq!(p.completed_outputs.len(), 3);
            assert!(p.completed_outputs[2].output.contains("已补齐"));
            let check = {
                let mut g = c.inner.lock().unwrap();
                let r = g
                    .persisted
                    .tasks
                    .iter_mut()
                    .find(|r| r.task_id == tid)
                    .unwrap();
                quota::Check::begin(r, 230).unwrap()
            };
            match case {
                "quota-loop-switch" => {
                    let target = c
                        .initial_snapshot()
                        .tasks
                        .into_iter()
                        .find(|t| t.task_id == tid)
                        .unwrap()
                        .target;
                    c.takeover_paused_task(
                        sid.clone(),
                        tid.clone(),
                        target,
                        AgentKind::Gemini,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                }
                "quota-loop-pause" => {
                    c.stop_quota_recovery(&sid, &tid, false).unwrap();
                    action("resume");
                }
                _ => {}
            }
            for _ in 0..2 {
                c.finish_quota_check(&check, Ok(quota::Availability::Ready))
                    .await
                    .unwrap();
            }
        }
        status(c, &tid, TaskStatus::Completed).await;
        let restored = config::load_state();
        let r = restored.tasks.iter().find(|r| r.task_id == tid).unwrap();
        assert_eq!(
            r.loop_state.as_ref().unwrap().terminal_reason,
            Some(loop_mode::Terminal::Approved)
        );
        let s = restored.sessions.iter().find(|s| s.id == sid).unwrap();
        let final_review = s
            .messages
            .iter()
            .rev()
            .find(|m| m.turn_meta.as_ref().is_some_and(|v| v.review.is_some()))
            .unwrap();
        assert_eq!(
            final_review.sender,
            if case == "quota-loop-switch" {
                ChatSender::Gemini
            } else {
                ChatSender::Gpt
            }
        );
        let meta = final_review.turn_meta.as_ref().unwrap();
        assert_eq!(meta.review.as_ref().unwrap().verdict, "通过");
        assert_eq!(json!(meta.loop_attempt)["phase_attempt_id"], 2);
        let verdict: ReviewVerdictRecord = serde_json::from_slice(
            &std::fs::read(config::task_verdict_file_path(&sid, &tid)).unwrap(),
        )
        .unwrap();
        assert_eq!(verdict.verdict, "通过");
        assert_eq!(verdict.step_index, meta.step);
        let g = c.inner.lock().unwrap();
        let counts: Vec<_> = (1..=5).map(|i| starts(&g, &tid, i)).collect();
        if case == "hold-loop-redo" {
            assert_eq!(counts, [2, 2, 0, 0, 0]);
            assert_eq!(
                s.messages
                    .iter()
                    .filter(|m| m.content == "仅在重做中纳入甲")
                    .count(),
                1
            );
        } else {
            assert_eq!(counts, [1, 1, 1, 2, 0]);
        }
    }
    println!("unified: loop feedback, review-only quota recovery, model switch, manual resume and redo OK");
}
