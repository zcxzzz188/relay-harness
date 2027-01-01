//! Drive the actual session queue and persistence with the existing test transport and engine.
use super::*;

fn ordered_chat(options: Value, agents: Vec<AgentKind>) -> (SharedInner, PausedTaskState) {
    let mut g = SharedInner::default();
    g.capabilities = capabilities::default_capabilities();
    let input = serde_json::from_value(json!({
        "content":"审查这段话", "selectedAgent":"All", "newSessionAllowedAgents":agents,
        "chatOptions":options
    })).unwrap();
    let (_, launch) = turn::accept(&mut g, Some(("phone","key")), input, |_| Ok(())).unwrap();
    let launch = launch.unwrap();
    let mut plan = resolve_local_dispatch_plan(&launch.content, Some(&launch.mode), &launch.allowed).unwrap();
    launch.options.order(&mut plan.targets);
    let mode = launch.options.mode(plan.targets.len());
    let steps = turn::FieldDefaultsResolver(&g.capabilities).chat_steps(&plan, &launch.options, &launch.content);
    let (mut record, p) = turn::local_record(&g.persisted.sessions[0], &launch.trigger, &launch.trigger,
        "custom".into(), mode, steps, &launch.content, &launch.allowed, "手动指定");
    assert!(p.review_step_indices.is_empty());
    execution::start(&mut record, &p);
    g.persisted.tasks.push(record);
    (g, p)
}

fn custom_chat(choices: Value, agents: Vec<AgentKind>) -> (SharedInner, PausedTaskState) {
    let (g, p) = ordered_chat(json!({"mode":"Custom","custom_steps":choices}), agents);
    assert_eq!(p.task.mode, ExecutionMode::Custom);
    assert_eq!(p.task.steps.len(), choices.as_array().unwrap().len());
    assert!(p.task.steps.iter().all(|s| s.role == Some(StepRole::Execute) && !is_review_step(s) && !s.auto_routed));
    (g, p)
}

fn custom_reply(step: &TaskStep, fallback: bool, reported: Option<&str>) -> execution::StepReply {
    let native = AgentNativeSession {
        session_id:format!("thread-{}",step.index), last_synced_message_id:None,
        requested_model:if fallback { None } else { step.model.clone() },
        reported_model:reported.map(str::to_owned), used_fallback_model:fallback,
    };
    execution::StepReply {
        step:step.clone(), attachments:vec![], elapsed:1, reported:native.reported_model.clone(),
        acp_effort:None, save_native:true,
        result: agent::AgentRunResult {
            has_final_reply:true, output:format!("第{}步输出",step.index), used_fallback_model:fallback,
            notes:vec![], native_session_id:Some(native), resumed_native_session:false, process_events:vec![],
        },
    }
}

#[test]
fn invalid_custom_steps_never_drop_a_row_or_fall_back_to_broadcast() {
    let mut g = SharedInner::default();
    g.capabilities = capabilities::default_capabilities();
    for options in [
        json!({"mode":"Custom"}),
        json!({"mode":"Custom","custom_steps":[]}),
        json!({"mode":"Serial","custom_steps":[{"agent":"Gpt"}]}),
        json!({"mode":"Custom","reverse":true,"custom_steps":[{"agent":"Gpt"}]}),
        json!({"mode":"Custom","custom_steps":[{"agent":"Gpt"},{"agent":"Gemini"}]}),
        json!({"mode":"Custom","custom_steps":[{"agent":"Gpt"},{"agent":"Gpt","effort":"invalid"}]}),
        json!({"mode":"Custom","custom_steps":[{"agent":"Gpt","model":""}]}),
    ] {
        let input = serde_json::from_value(json!({
            "content":"检查", "selectedAgent":"All", "newSessionAllowedAgents":["Gpt"], "chatOptions":options
        })).unwrap();
        assert!(turn::accept(&mut g, None, input, |_| panic!("不应写盘")).is_err(), "{options}");
    }
    assert!(g.persisted.sessions.is_empty() && g.persisted.tasks.is_empty());
}

#[test]
fn custom_single_member_keeps_order_and_only_replaces_the_paused_step() {
    use AgentKind::{Gemini, Gpt};
    for replacement in [Gpt, Gemini] {
        let (mut g, mut p) = custom_chat(json!([
            {"agent":"Gpt","model":"model-a","effort":"high"},
            {"agent":"Gpt","model":"model-b","effort":"low"},
            {"agent":"Gpt","model":"model-a","effort":"xhigh"}
        ]), if replacement == Gpt { vec![Gpt] } else { vec![Gpt,Gemini] });
        let original = p.task.steps.clone();
        assert_eq!(original.iter().map(|s| s.requested_effort()).collect::<Vec<_>>(), ["high","low","xhigh"]);
        let reply = custom_reply(&original[0], false, None);
        execution::advance(&mut p, &reply);
        execution::commit(&mut g.persisted, &p, Some(reply), |r,_| boundary(r,p.clone()), |_| Ok(())).unwrap();
        let s = &g.persisted.sessions[0];
        let handle = &s.native_sessions["Gpt"];
        assert!(native_model_matches(handle,&s.id,&original[0],&g.persisted.tasks));
        assert!(!native_model_matches(handle,&s.id,&original[1],&g.persisted.tasks));
        assert_eq!(s.messages.last().unwrap().turn_meta.as_ref().unwrap().total_steps,Some(3));
        let target = pause_target(&g.persisted.tasks[0],s).unwrap();
        assert_eq!(target.step,2);
        let cap = g.capabilities.iter_mut().find(|c| c.agent == replacement).unwrap();
        cap.models.push("new-model".into());
        cap.model_efforts.insert("new-model".into(),vec!["high".into()]);
        let body = json!({"batch":target.batch,"expected":2,"agent":replacement,"model":"new-model","effort":"high"});
        let (receipt,job) = submit(&mut g,"desktop","replace","takeover",&target.batch,&target.revision,
            body.to_string().as_bytes(), |_|Ok(())).unwrap();
        assert_eq!(receipt.state,"accepted","{}",receipt.reason);
        let (resumed,_) = claim_saved(&mut g,&job.unwrap(),true,|_|Ok(())).unwrap();
        assert_eq!(resumed.task.mode, ExecutionMode::Custom);
        assert_eq!(resumed.failed_step_pos,1);
        assert_eq!(resumed.task.steps[0],original[0]);
        assert_eq!(resumed.task.steps[2],original[2]);
        assert_eq!(execution::remaining(&resumed),[1,2]);
        assert_eq!(resumed.completed_outputs[0].output,"第1步输出");
        let step = &resumed.task.steps[1];
        assert_eq!(step.agent,replacement);
        assert_eq!(step.model.as_deref(),Some("new-model"));
        assert_eq!(step.role,Some(StepRole::Execute));
        if replacement == Gpt {
            let s = &g.persisted.sessions[0];
            let old = &s.native_sessions["Gpt"];
            assert!(!native_model_matches(old, &s.id, step, &g.persisted.tasks));
            assert!(native_model_matches(old, &s.id, &original[0], &g.persisted.tasks));
        }
        let prompt = agent::build_raw_prompt(&resumed.task,step,&[(1,Gpt,resumed.completed_outputs[0].output.clone())],true);
        assert!(prompt.contains("第1步输出"));
        assert!(check_target(&g.persisted.tasks[0],&g.persisted.sessions[0],&target).is_err());
        let mut resumed = resumed;
        let reply = custom_reply(&resumed.task.steps[1], false, Some("new-model"));
        execution::advance(&mut resumed, &reply);
        execution::commit(&mut g.persisted, &resumed, Some(reply), |r,_| boundary(r,resumed.clone()), |_| Ok(())).unwrap();
        let s = &g.persisted.sessions[0];
        let native = &s.native_sessions["Gpt"];
        assert_eq!(native.session_id, if replacement == Gpt { "thread-2" } else { "thread-1" });
        assert_eq!(native_model_matches(native,&s.id,&original[2],&g.persisted.tasks), replacement != Gpt);
        assert_eq!(execution::remaining(&resumed), [2]);
    }
}

#[test]
fn old_serial_both_orders_survive_restart_and_pre_batch_takeover() {
    use AgentKind::{Gemini, Gpt};
    for reverse in [false, true] {
        let (mut g, mut p) = ordered_chat(json!({
            "mode":"Serial","reverse":reverse,
            "selections":{"Gpt":{"effort":"high"},"Gemini":{"effort":"medium"}}
        }), vec![Gpt, Gemini]);
        let order = if reverse { [Gemini,Gpt] } else { [Gpt,Gemini] };
        assert_eq!(p.task.mode, ExecutionMode::Serial);
        assert_eq!(p.task.steps.iter().map(|s| s.agent).collect::<Vec<_>>(), order);
        if reverse {
            p.task.email_id = "<legacy@example.org>".into();
            p.task.reply_to = "sender@example.org".into();
            let record = &mut g.persisted.tasks[0];
            record.batches[0] = Batch::new(&p.session_id, &p.muse_msg_id, &p.task.email_id, &p.task.steps, false);
            execution::start(record, &p);
        }
        let reply = custom_reply(&p.task.steps[0], false, None);
        execution::advance(&mut p,&reply);
        execution::commit(&mut g.persisted,&p,Some(reply),|r,_| boundary(r,p.clone()), |_| Ok(())).unwrap();
        let mut old = json!(g.persisted);
        old["tasks"][0].as_object_mut().unwrap().remove("batches");
        let key = order[0].key_name();
        old["sessions"][0]["native_sessions"][key] = json!({"session_id":"legacy-thread"});
        for state in ["Completed", "Paused", "Quota", "Running", "NoCheckpoint"] {
            let mut db: PersistedState = serde_json::from_value(old.clone()).unwrap();
            let r = &mut db.tasks[0];
            let status = match state {
                "Completed" => {
                    r.status = TaskStatus::Completed;
                    r.paused_state = None;
                    TaskStatus::Completed
                }
                "NoCheckpoint" => {
                    r.status = TaskStatus::Running;
                    r.paused_state = None;
                    TaskStatus::Interrupted
                }
                "Running" => {
                    r.status = TaskStatus::Running;
                    TaskStatus::Paused
                }
                "Quota" => {
                    let mut wait = quota::QuotaWait::new("one".into(),Some("saved".into()),100,Some(200),false,0);
                    wait.checking = true;
                    r.paused_state.as_mut().unwrap().quota_wait = Some(wait);
                    TaskStatus::Paused
                }
                _ => TaskStatus::Paused,
            };
            for _ in 0..2 {
                db = serde_json::from_value(json!(db)).unwrap();
                config::reconcile_task_records(&mut db.tasks);
                on_restart(&mut db);
                let r = &db.tasks[0];
                assert_eq!((r.status,r.mode),(status,ExecutionMode::Serial));
                assert!(r.batches.is_empty());
                let s = &db.sessions[0];
                assert_eq!(s.native_sessions[key].session_id,"legacy-thread");
                assert!(s.messages.iter().any(|m| m.content == "第1步输出"));
                if status == TaskStatus::Paused {
                    let saved = r.paused_state.as_ref().unwrap();
                    assert_eq!(saved.task.steps,p.task.steps);
                    assert_eq!(saved.completed_outputs[0].output,"第1步输出");
                    assert_eq!(execution::remaining(saved),[1]);
                    if state == "Quota" {
                        let wait = saved.quota_wait.as_ref().unwrap();
                        assert!(!wait.checking && wait.next_check_at == 230);
                        assert_eq!(wait.native_session_id.as_deref(),Some("saved"));
                    }
                } else {
                    assert!(pause_target(r,s).is_none());
                }
            }
            if state != "Paused" { continue; }
            g.persisted = db;
            let target = pause_target(&g.persisted.tasks[0],&g.persisted.sessions[0]).unwrap();
            let body = json!({"batch":target.batch,"expected":2,"agent":order[1]}).to_string();
            let (receipt,job) = submit(&mut g,"desk","take","takeover",&target.batch,
                &target.revision,body.as_bytes(),|_| Ok(())).unwrap();
            assert_eq!(receipt.state,"accepted","{}",receipt.reason);
            let (resumed,_) = claim_saved(&mut g,&job.unwrap(),true,|_| Ok(())).unwrap();
            let r = &g.persisted.tasks[0];
            assert_eq!(r.batches.len(),1);
            assert_eq!(r.batches[0].id,target.batch);
            assert!(check_target(r,&g.persisted.sessions[0],&target).is_err());
            assert_eq!(origin(r,Some(&resumed.task)),if reverse { Origin::MailDone } else { Origin::LocalOnly });
            assert_eq!(resumed.task.reply_to,p.task.reply_to);
            assert_eq!(resumed.task.steps[1].agent,order[1]);
            assert_eq!(execution::remaining(&resumed),[1]);
            assert_eq!(resumed.completed_outputs[0].output,"第1步输出");
        }
    }
}

#[test]
fn custom_one_step_fallback_records_actual_or_unknown_and_does_not_resume_a() {
    for report in [None,Some("model-b")] {
        let (mut g,mut p) = custom_chat(json!([{"agent":"Gpt","model":"model-a","effort":"high"}]),vec![AgentKind::Gpt]);
        let reply = custom_reply(&p.task.steps[0],true,report);
        execution::advance(&mut p,&reply);
        execution::commit(&mut g.persisted,&p,Some(reply),|r,_| {
            r.paused_state = None;
            r.status = TaskStatus::Completed;
            Batch::finish(r,"completed");
        }, |_| Ok(())).unwrap();
        let db: PersistedState = serde_json::from_value(json!(g.persisted)).unwrap();
        let r = &db.tasks[0];
        let s = &db.sessions[0];
        assert!(r.paused_state.is_none());
        let notice = s.messages.iter().find(|m| m.is_status && m.content.contains("自动回退")).unwrap();
        assert!(notice.content.contains(report.unwrap_or("执行端未回报具体模型名")));
        assert!(r.logs.iter().any(|line| line.contains(&notice.content)));
        let meta = s.messages.last().unwrap().turn_meta.as_ref().unwrap();
        assert_eq!((meta.mode,meta.total_steps),(Some(ExecutionMode::Custom),Some(1)));
        assert_eq!(meta.reported_model.as_deref(),report);
        let batch = json!(r.batches[0]);
        assert_eq!(batch["steps"][0]["model"],"model-a");
        assert_eq!(batch["steps"][0]["reply"],s.messages.last().unwrap().id);
        let native = &s.native_sessions["Gpt"];
        assert!(native.used_fallback_model && native.requested_model.is_none());
        let mut next = p.task.steps[0].clone();
        for name in ["model-a","model-b"] {
            next.model = Some(name.into());
            let selected = Some(native).filter(|n| native_model_matches(n,&s.id,&next,&db.tasks));
            assert_eq!(resolve_resume_context(selected,&s.messages,None).0.as_deref(),(report==Some(name)).then_some("thread-1"));
        }
    }
}

#[test]
fn model_changes_ignore_isolated_replies_and_require_evidence_from_legacy_anchor() {
    let (mut g,p) = custom_chat(json!([
        {"agent":"Gpt","model":"model-a"},{"agent":"Gemini"},{"agent":"Gpt","model":"model-b"}
    ]), vec![AgentKind::Gpt,AgentKind::Gemini]);
    let first = &p.task.steps[0];
    let last = &p.task.steps[2];
    let sid = &p.session_id;
    let legacy: AgentNativeSession = serde_json::from_value(json!({"session_id":"old","last_synced_message_id":"reply-a"})).unwrap();
    let r = &mut g.persisted.tasks[0];
    r.mode = ExecutionMode::Serial;
    let matches = |r: &TaskRecord| native_model_matches(&legacy,sid,first,std::slice::from_ref(r));
    assert!(!matches(r));
    Batch::index(r,&p.task,sid,first,"reply-a",Some("原回复"));
    assert!(!matches(r));
    r.batches[0].report(1,Some("model-b".into()),None);
    assert!(!matches(r));
    r.batches[0].report(1,Some("MODEL-A".into()),None);
    assert!(matches(r));
    let mut isolated = r.clone();
    isolated.mode = ExecutionMode::Loop;
    assert!(!matches(&isolated));
    Batch::index(&mut isolated,&p.task,sid,last,"reply-b",Some("隔离执行"));
    isolated.batches[0].report(3,Some("model-b".into()),None);
    g.persisted.tasks.insert(0,isolated);
    let tasks = &g.persisted.tasks;
    assert!(native_model_matches(&legacy,sid,first,tasks));
    assert!(!native_model_matches(&legacy,sid,last,tasks));
    let mut current = AgentNativeSession {requested_model:Some("model-a".into()),..legacy};
    assert!(native_model_matches(&current,sid,first,tasks));
    assert!(!native_model_matches(&current,sid,last,tasks));
    current.reported_model = Some("model-b".into());
    assert!(!native_model_matches(&current,sid,first,tasks) && !native_model_matches(&current,sid,last,tasks));
}

#[test]
fn custom_resolves_the_default_before_matching_and_keeps_distinct_codex_model_names() {
    let (_, p) = custom_chat(json!([{"agent":"Gpt"}]), vec![AgentKind::Gpt]);
    let mut step = p.task.steps[0].clone();
    assert!(step.explicit_model.is_none());
    let current = step.model.clone().expect("应解析默认模型");
    let mut thread = AgentNativeSession {
        session_id: "thread".into(), requested_model: Some(current), ..Default::default()
    };
    assert!(native_model_matches(&thread, &p.session_id, &step, &[]));
    thread.requested_model = Some("previous-default".into());
    assert!(!native_model_matches(&thread, &p.session_id, &step, &[]));
    thread.requested_model = Some("gpt-5.1-codex-max".into());
    step.model = Some("gpt-5.1-codex".into());
    assert!(!native_model_matches(&thread, &p.session_id, &step, &[]));
    step.agent = AgentKind::Gemini;
    step.model = Some("gemini-4-neon".into());
    thread.requested_model = step.model.clone();
    thread.reported_model = Some("Gemini-4-Neon-high".into());
    assert!(native_model_matches(&thread, &p.session_id, &step, &[]));
}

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
        if task.task_id == "T921" && step.index == 2 {
            return Err(StepFailure {
                agent: step.agent, error: "步骤已打断".into(), process_events: vec![],
                duration_secs: None, interrupted: true, preempted: false, quota_wait: None,
            });
        }
        #[cfg(windows)]
        if matches!(step.instruction.as_str(), "limit-exit" | "limit-alive" | "empty-exit" | "empty-alive") {
            if step.instruction.starts_with("limit-") && starts(&self.inner.lock().unwrap(), &task.task_id, step.index) > 1 {
                return Ok(());
            }
            let ctrl = self.clone();
            let id = task.task_id.clone();
            let (error, quota_wait) = agent::terminal_failure_fixture(step, Arc::new(move |line| {
                println!("{id} {line}");
                ctrl.append_log(&id, line);
            })).await;
            return Err(StepFailure { agent: step.agent, error, quota_wait,
                process_events: vec![], duration_secs: None, interrupted: false, preempted: false });
        }
        if matches!(step.instruction.as_str(), "idle-once" | "finish-once" | "idle-repeat")
            && (step.instruction == "idle-repeat" || starts(&self.inner.lock().unwrap(), &task.task_id, step.index) == 1)
        {
            let error = if step.instruction == "finish-once" {
                "[Codex 收尾异常] 排空到期，最终消息缺失"
            } else { "步骤 2 (GPT) 执行超时（连续 10 分钟无输出/事件），已终止进程" };
            return Err(StepFailure { agent: step.agent, error: error.into(), quota_wait: None,
                process_events: vec![], duration_secs: None, interrupted: false, preempted: false });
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
                assert!(p.failure_reason.contains("步骤 1") && p.failure_reason.contains("点击“接手”"));
                assert_eq!(r.current_step, p.failure_reason);
                assert_eq!(g.persisted.sessions[0].messages.iter().filter(|m|
                    m.task_id.as_deref() == Some(tid.as_str()) && m.content == p.failure_reason
                ).count(), 1);
                println!("quota {action}: {}", p.failure_reason);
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
    let template = mail.clone();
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
                ..Default::default()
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
    {
        let g = c.inner.lock().unwrap();
        assert_eq!((starts(&g, "T911", 1), starts(&g, "T911", 2)), (1, 2));
        println!("T911 quota recovered, duplicate claim ignored, starts=[1,2], DONE=1");
    }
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
    exercise_custom(c).await;
    exercise_loops(c).await;
    exercise_m1(c).await;
    exercise_recovery(c, template).await;
}

async fn exercise_recovery(c: &AppController, template: DispatchTask) {
    let count = || mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst);
    for (id, case, expected, attempts) in [
        ("T922", "cli-alive", "按最终答复收口", 1),
        ("T923", "pipe-open", "进程已退出，管道排空到期", 1),
        ("T924", "idle-once", "自动接续本步骤", 2),
        ("T925", "finish-once", "自动接续本步骤", 2),
        ("T926", "idle-repeat", "自动接续后仍失败", 2),
        ("T927", "limit-exit", "退出原因 额度耗尽", 2),
        ("T928", "limit-alive", "退出原因 额度耗尽", 2),
        ("T929", "empty-exit", "最终消息缺失", 2),
        ("T930", "empty-alive", "最终消息缺失", 2),
    ] {
        let mut task = template.clone();
        task.task_id = id.into();
        task.email_id = format!("<{id}@example.invalid>");
        let mut second = task.steps[0].clone();
        second.index = 2;
        second.instruction = case.into();
        task.steps.push(second);
        let before = count();
        c.enqueue_task(task.clone()).unwrap();
        let paused = case == "idle-repeat" || case.starts_with("empty-");
        if case.starts_with("limit-") {
            status(c, id, TaskStatus::Paused).await;
            let check = {
                let mut g = c.inner.lock().unwrap();
                assert_eq!((starts(&g, id, 1), starts(&g, id, 2)), (1, 1));
                let r = g.persisted.tasks.iter_mut().find(|r| r.task_id == id).unwrap();
                assert!(!r.logs.iter().any(|l| l.contains("自动接续本步骤")));
                assert!(r.logs.iter().any(|l| l.contains("标记耗尽")));
                let check = quota::Check::begin(r, i64::MAX).unwrap();
                assert_eq!(check.step, 1);
                assert_eq!(check.wait.native_session_id.as_deref(), Some("original-thread"));
                check
            };
            assert_eq!(count(), before);
            c.finish_quota_check(&check, Ok(quota::Availability::Ready)).await.unwrap();
        }
        if paused {
            status(c, id, TaskStatus::Paused).await;
        } else {
            sent(c, id, &task.email_id, before + 1).await;
            c.resume_pending_done_emails();
        }
        let g = c.inner.lock().unwrap();
        let r = g.persisted.tasks.iter().find(|r| r.task_id == id).unwrap();
        assert_eq!((starts(&g, id, 1), starts(&g, id, 2)), (1, attempts));
        assert!(r.logs.iter().any(|l| l.contains(expected)), "{:?}", r.logs);
        if paused {
            assert_eq!(count(), before);
            assert!(r.current_step.contains("步骤 2") && r.current_step.contains("接手"));
            let p = r.paused_state.as_ref().unwrap();
            assert_eq!(p.failed_step_pos, 1);
            assert_eq!(p.completed_outputs.len(), 1);
            assert_eq!(p.completed_outputs[0].step_index, 1);
            assert!(r.pending_done.is_none());
            let cause = if case == "idle-repeat" { "超时" } else { "最终消息缺失" };
            assert!(p.failure_reason.contains(cause) && !p.failure_reason.contains("turn.completed"));
            let alerts = crate::mobile_access::tasks::task_alerts(&g, 100);
            assert!(alerts.iter().any(|a| {
                let alert = json!(a);
                let body = alert["body"].as_str().unwrap();
                ["步骤 2", cause, "接手"].iter().all(|s| body.contains(s))
            }));
        } else {
            assert_eq!(r.status, TaskStatus::Completed);
            assert!(r.paused_state.is_none() && r.pending_done.is_none());
            assert!(!r.logs.iter().any(|l| l.contains("等待接手")));
            if attempts == 1 {
                assert!(r.logs.iter().any(|l| l.contains("terminal-reply")));
                assert!(r.logs.iter().any(|l| l.contains("[进程终态]") && l.contains("退出码 Some(")));
            }
        }
        println!("{id} {case}: {:?} {expected}, starts=[1,{attempts}], DONE={}", r.status, count()-before);
    }

    // A stale timestamp alone must never take a running session away.
    let sid = c.inner.lock().unwrap().persisted.tasks.iter().find(|r| r.task_id == "T926")
        .unwrap().session_id.clone().unwrap();
    let slot = c.session_locks.acquire_queued(&sid).await;
    {
        let mut g = c.inner.lock().unwrap();
        let r = g.persisted.tasks.iter_mut().find(|r| r.task_id == "T926").unwrap();
        execution::start(r, &r.paused_state.clone().unwrap());
        r.updated_at = "2000-01-01 01:00:00".into();
    }
    c.check_stalled_tasks();
    status(c, "T926", TaskStatus::Running).await;
    drop(slot);
    let before = count();
    c.check_stalled_tasks();
    c.check_stalled_tasks();
    let g = c.inner.lock().unwrap();
    let r = g.persisted.tasks.iter().find(|r| r.task_id == "T926").unwrap();
    assert_eq!(r.status, TaskStatus::Paused);
    assert_eq!(r.logs.iter().filter(|s| s.contains("[空运行自检]")).count(), 1);
    assert!(r.current_step.contains("无事件或输出") && r.current_step.contains("接手"));
    assert_eq!(count(), before);
    println!("T926 held session preserved; orphan reported once: {}", r.current_step);
}

async fn exercise_m1(c: &AppController) {
    use crate::dispatch_fallback::SemanticMode;
    let count = || mail::TEST_DONE_SENDS.load(std::sync::atomic::Ordering::SeqCst);
    let before = count();
    let parallel = format!("任务号：T921\n模式：并行 GPT + Gemini\n返回文件：{}\\Cargo.toml\n\n核对两项",env!("CARGO_MANIFEST_DIR"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let collab = format!("任务号：T920\n模式：协作 GPT -> Gemini\n返回文件：\n{}\n{}\n\n核对清单",
        root.join("README.md").display(), root.join("AGENTS.md").display());
    for (i,(id,subject,body)) in [
        ("T918", "[HARNESS] T918 DISPATCH", "任务号：T918\n模式：循环 3轮 GPT -> GPT\n\n核对清单"),
        ("T919", "[HARNESS] T919 DISPATCH", "步骤：1. GPT：核对清单"),
        ("T921", "[HARNESS] T921 DISPATCH", parallel.as_str()),
        ("T920", "[HARNESS] T920 DISPATCH", collab.as_str()),
    ].into_iter().enumerate() {
        let mid = format!("<{id}@example.invalid>");
        let raw = format!("From: dispatch-test@example.invalid\r\nSubject: {subject}\r\nMessage-ID: {mid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}");
        let mut out = mail::PollOutcome::default();
        c.inner.lock().unwrap().filter().accept(45, i as u32 + 1, raw.as_bytes(), &mut out).unwrap();
        let route = out.emails.remove(0);
        assert!(c.receive_mail(route.clone(),SemanticMode::Disabled).await.unwrap());
        assert!(!c.receive_mail(route,SemanticMode::Disabled).await.unwrap());
        sent(c,id,&mid,before+i+1).await;
        let db = config::load_state();
        let r = db.tasks.iter().find(|r|r.task_id==id).unwrap();
        assert_eq!(r.batches.len(),1);
        assert!(r.pending_done.is_none());
        let receipt=&db.sent_done_tasks[id];
        assert_eq!(receipt.message_id,r.batches[0].done_message_id);
        assert_eq!(receipt.subject,format!("[HARNESS] {id} DONE"));
        if id=="T920" {
            assert_eq!(r.status,TaskStatus::Completed);
            assert_eq!(r.current_step,"已完成（审查不通过）");
            assert!(r.paused_state.is_none());
            assert_eq!(r.logs.iter().filter(|line| line.contains("dispatch-smoke-start")).count(),2);
            let files = json!(r.batches[0])["files"].clone();
            assert_eq!(files[0][0],"README.md");
            assert_eq!(files[1][0],"AGENTS.md");
        } else if id=="T921" {
            assert_eq!(r.status,TaskStatus::Interrupted);
            assert_eq!(json!(r.batches[0])["files"][0][0],"Cargo.toml");
        }
        println!("M1 {id} {:?} starts={} cumulative DONE={}",r.status,starts(&c.inner.lock().unwrap(),id,1),count()-before);
    }
}

async fn exercise_custom(c: &AppController) {
    let steps = json!([
        {"agent":"Gpt","model":"model-a","effort":"high"},
        {"agent":"Gpt","model":"model-b","effort":"medium"},
        {"agent":"Gpt","model":"model-a","effort":"xhigh"}
    ]);
    let turn = json!({"content":"审查这份草稿", "newSessionAllowedAgents":["Gpt"],
        "selectedAgent":"All","chatOptions":{"mode":"Custom","custom_steps":steps}});
    let submit = || c.send_user_chat(Some(("phone","custom-once")), serde_json::from_value(turn.clone()).unwrap()).unwrap();
    let sid = submit().session_id;
    assert_eq!(submit().session_id, sid);
    wait(c, |g| g.persisted.tasks.iter().any(|r|
        r.session_id.as_ref() == Some(&sid) && r.status == TaskStatus::Completed
    ).then_some(())).await;
    let db = config::load_state();
    let mut tasks = db.tasks.iter().filter(|r| r.session_id.as_ref() == Some(&sid));
    let task = tasks.next().unwrap();
    assert!(tasks.next().is_none() && task.paused_state.is_none());
    assert_eq!(task.mode, ExecutionMode::Custom);
    let session = db.sessions.iter().find(|s| s.id == sid).unwrap();
    let batch = json!(task.batches[0]);
    let replies: Vec<_> = session.messages.iter().filter(|m| m.turn_meta.is_some()).collect();
    assert_eq!(replies.len(), 3);
    for (i, message) in replies.iter().enumerate() {
        let meta = message.turn_meta.as_ref().unwrap();
        assert_eq!((meta.step, meta.total_steps, meta.role.as_str()), (i+1, Some(3), "execute"));
        assert_eq!(meta.mode, Some(ExecutionMode::Custom));
        assert_eq!(meta.requested, steps[i]["effort"]);
        assert_eq!(json!(meta.model), steps[i]["model"]);
        assert_eq!(batch["steps"][i]["reply"], message.id);
        assert_eq!(batch["steps"][i]["model"], steps[i]["model"]);
        assert_eq!(message.content, "dispatch-smoke-ok");
    }
    println!("unified: custom three-step submission, duplicate receipt and terminal history OK");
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
