use super::*;
use serde_json::{json, Value};

const YES: &str = r#"{"verdict":"通过","reason":"核对了产物与测试"}"#;
const NO: &str = "详细问题：负数未覆盖\n{\"verdict\":\"不通过\",\"reason\":\"补测负值\"}";
const UNCLEAR: &str = "示例\n```json\n{\"verdict\":\"通过\",\"reason\":\"仅示例\"}\n```";

fn accept(g: &mut SharedInner, key: &str, value: Value) -> Result<Option<mobile::Job>, String> {
    let turn = serde_json::from_value(value).unwrap();
    Ok(turn::accept(g, Some(("phone", key)), turn, |_| Ok(()))?
        .1
        .and_then(|l| l.loop_job))
}
fn queued(limit: u8) -> Result<(SharedInner, mobile::Job), String> {
    let mut g = SharedInner::default();
    g.capabilities = capabilities::default_capabilities();
    let data = json!({"newSessionAllowedAgents":["Gpt","Gemini"],"selectedAgent":"All","content":"仅修复计算结果",
        "chatOptions":{"mode":"Loop","max_rounds":limit,"roles":{"execute":{"agent":"Gpt","effort":"high"},
        "review":{"agent":"Gpt","effort":"max"}}}});
    let job = accept(&mut g, "open", data.clone())?.unwrap();
    assert!(accept(&mut g, "open", data)?.is_none());
    Ok((g, job))
}
fn start(limit: u8) -> Result<SharedInner, String> {
    let (mut g, job) = queued(limit)?;
    let (p, _) = mobile::claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
    assert_eq!(p.task.steps.len(), 2);
    assert_eq!(p.review_step_indices, [2]);
    assert_eq!(p.task.steps[0].requested_effort(), "high");
    assert!(mobile::claim_saved(&mut g, &job, true, |_| panic!()).is_none());
    Ok(g)
}
fn state(g: &SharedInner) -> &LoopState {
    g.persisted.tasks[0].loop_state.as_ref().unwrap()
}
fn checkpoint(g: &SharedInner) -> PausedTaskState {
    g.persisted.tasks[0].paused_state.clone().unwrap()
}
fn last(g: &SharedInner) -> &ChatMessage {
    g.persisted.sessions[0].messages.last().unwrap()
}
fn act(g: &mut SharedInner, key: &str, kind: &str) -> Result<Option<mobile::Job>, String> {
    let s = &g.persisted.sessions[0];
    let target = summary(&g.persisted.tasks[0], s).unwrap().target;
    let data = json!({"sessionId":s.id,"content":"","chatOptions":{"loop_action":{"target":target,"kind":kind}}});
    let result = accept(g, key, data.clone())?;
    assert!(accept(g, key, data)?.is_none());
    Ok(result)
}
fn proceed(g: &mut SharedInner, key: &str, kind: &str) {
    let job = act(g, key, kind).unwrap().unwrap();
    mobile::claim_saved(g, &job, true, |_| Ok(())).unwrap();
}
#[test]
fn loop_controls_after_failed_save_use_committed_revision() {
    for kind in ["redo", "pause", "end"] {
        let mut g = start(3).unwrap();
        let sid = g.persisted.sessions[0].id.clone();
        let tid = g.persisted.tasks[0].task_id.clone();
        g.execution_notice(&sid, &tid, "替换状态文件失败".into());
        assert_eq!(g.notice_view().tasks[0].status, TaskStatus::Interrupted);
        let snapshot = AppController::state_snapshot(&g, false, |_| 0);
        let target = &snapshot.sessions[0].active_loop.as_ref().unwrap().target;
        let data = json!({"sessionId":sid,"content":"","chatOptions":{"loop_action":{"target":target,"kind":kind}}});
        let turn = serde_json::from_value(data.clone()).unwrap();
        assert!(turn::accept(&mut g, Some(("phone", kind)), turn, |_| Err("写盘失败".into())).is_err());
        assert!(g.execution_notices.contains_key(&tid));
        let job = accept(&mut g, kind, data).unwrap();
        assert!(!g.execution_notices.contains_key(&tid));
        assert_eq!(job.is_some(), kind == "redo");
        assert_eq!(active(&g.persisted.tasks[0]), kind != "end");
    }
}
fn amend_once(g: &mut SharedInner, text: &str) {
    let count = g.persisted.sessions[0].messages.len();
    let data =
        json!({"sessionId":g.persisted.sessions[0].id,"content":text,"selectedAgent":"Auto"});
    for _ in 0..2 {
        assert!(accept(g, text, data.clone()).unwrap().is_none());
    }
    assert_eq!(g.persisted.sessions[0].messages.len(), count + 1);
    assert_eq!(last(g).content, text);
}
fn deliver(
    g: &mut SharedInner,
    mut p: PausedTaskState,
    output: &str,
    reported: &str,
    final_reply: bool,
) -> Result<(), String> {
    let step = p.task.steps[p.failed_step_pos].clone();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let result = execution::StepReply {
        step,
        elapsed: 3,
        reported: Some(reported.into()),
        acp_effort: None,
        save_native: false,
        attachments: vec![],
        result: agent::AgentRunResult {
            output: output.into(),
            has_final_reply: final_reply,
            used_fallback_model: false,
            notes: vec![],
            native_session_id: None,
            resumed_native_session: false,
            process_events: vec![serde_json::from_value(json!({
                "id":"event","kind":"FileOp","title":"Edited AGENTS.md",
                "detail":format!("[update] {}",root.join("AGENTS.md").display()),
                "status":"Done","timestamp":"t"
            }))
            .unwrap()],
        },
    };
    execution::advance(&mut p, &result);
    execution::commit(
        &mut g.persisted,
        &p,
        Some(result),
        |r, s| reply(r, s, p.clone(), root),
        |_| Ok(()),
    )
}
fn send(g: &mut SharedInner, output: &str) {
    deliver(g, checkpoint(g), output, "actual", true).unwrap();
}
fn judge(g: &mut SharedInner) {
    assert_eq!(state(g).phase, EvaluatingVerdict);
    let p = checkpoint(g);
    decide(&mut g.persisted, &p, |_| Ok(())).unwrap();
}
fn run_round(g: &mut SharedInner, decision: &str) {
    send(g, "执行者自称审查通过");
    send(g, decision);
    judge(g);
}
fn restart(g: &mut SharedInner) {
    g.persisted = serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
    mobile::on_restart(&mut g.persisted);
}
fn prompt(g: &SharedInner) -> String {
    let p = checkpoint(g);
    let step = &p.task.steps[p.failed_step_pos];
    let prev: Vec<_> = p
        .completed_outputs
        .iter()
        .filter(|o| o.step_index + 1 == step.index && step.role == Some(StepRole::Review))
        .map(|o| (o.step_index, o.agent, o.output.clone()))
        .collect();
    let prompt = agent::build_raw_prompt(&p.task, step, &prev, true);
    assert!(prompt.contains("仅修复计算结果") && !prompt.contains(&p.task.task_id));
    prompt
}

#[test]
fn limits_and_dynamic_steps_stop_on_pass_or_include_all_unresolved_items() {
    for n in [2, 6] {
        assert!(start(n).err().unwrap().contains("循环上限"));
    }
    for n in 3..=5 {
        let mut g = start(n).unwrap();
        for k in 1..=n {
            assert_eq!(state(&g).current_round, k);
            let p = checkpoint(&g);
            assert_eq!(p.task.steps.len(), 2 * k as usize);
            assert_eq!(
                json!(g.persisted.tasks[0].batches[0])["steps"]
                    .as_array()
                    .unwrap()
                    .len(),
                p.task.steps.len()
            );
            assert_eq!(p.failed_step_pos, p.task.steps.len() - 2);
            if k > 1 {
                assert!(prompt(&g).contains(NO) && prompt(&g).contains("AGENTS.md"));
            }
            send(&mut g, "交付物全文");
            assert!(prompt(&g).contains("交付物全文") && prompt(&g).contains("独立运行相关测试"));
            if k == n {
                amend_once(&mut g, "还要支持小数");
            }
            send(&mut g, NO);
            judge(&mut g);
        }
        assert_eq!(state(&g).terminal_reason, Some(Terminal::MaxRoundsReached));
        let summary = &last(&g).content;
        assert!(summary.contains("负数未覆盖") && summary.contains("还要支持小数"));
        assert!(summary.contains("补测负值") && !summary.contains("\"verdict\""));
        assert_eq!(state(&g).rounds.last().unwrap().feedback, NO);
        assert_eq!(state(&g).rounds.len(), n as usize);
        restart(&mut g);
        assert!(!active(&g.persisted.tasks[0]));
    }
    let mut g = start(5).unwrap();
    run_round(&mut g, YES);
    assert_eq!(state(&g).terminal_reason, Some(Terminal::Approved));
    assert_eq!(state(&g).rounds.len(), 1);
    assert!(last(&g).content.contains("同模型复核"));
    let new = serde_json::from_value(
        json!({"sessionId":g.persisted.sessions[0].id,"selectedAgent":"Auto","content":"下一件事"}),
    )
    .unwrap();
    let launch = turn::accept(&mut g, None, new, |_| Ok(()))
        .unwrap()
        .1
        .unwrap();
    assert_eq!(launch.options.mode(1), ExecutionMode::Serial);
}

#[test]
fn ending_an_unclear_last_review_returns_the_pending_request_without_any_restart() {
    let mut g = start(3).unwrap();
    run_round(&mut g, NO);
    run_round(&mut g, NO);
    send(&mut g, "末轮产物");
    amend_once(&mut g, "待执行的新范围");
    send(&mut g, UNCLEAR);
    restart(&mut g);
    let target = summary(&g.persisted.tasks[0], &g.persisted.sessions[0])
        .unwrap()
        .target;
    assert_eq!(target.step, 6);
    assert!(act(&mut g, "finish", "end").unwrap().is_none());
    restart(&mut g);
    assert_eq!(
        state(&g).terminal_reason,
        Some(Terminal::UserEndedAfterUnclear)
    );
    assert_eq!(state(&g).rounds.len(), 3);
    assert_eq!(state(&g).rounds[2].review_attempt_id, 1);
    assert_eq!(
        last(&g)
            .content
            .matches("未执行的追加要求：待执行的新范围")
            .count(),
        1
    );
    assert!(!last(&g).content.contains("审查通过"));
    assert!(summary(&g.persisted.tasks[0], &g.persisted.sessions[0]).is_none());
}

#[test]
fn pending_amendments_are_frozen_through_re_review_then_consumed_once() {
    let mut g = start(3).unwrap();
    amend_once(&mut g, "新增甲");
    send(&mut g, YES);
    amend_once(&mut g, "新增乙");
    for text in ["新增甲", "新增乙"] {
        assert!(!prompt(&g).contains(text));
    }
    send(&mut g, UNCLEAR);
    judge(&mut g);
    assert_eq!(state(&g).phase, PausedUnclearVerdict);
    let old = checkpoint(&g);
    proceed(&mut g, "recheck", "resume");
    for text in ["新增甲", "新增乙"] {
        assert!(!prompt(&g).contains(text));
    }
    assert_eq!(checkpoint(&g).completed_outputs.len(), 1);
    assert!(deliver(&mut g, old, YES, "old", true).is_err());
    send(&mut g, YES);
    judge(&mut g);
    assert_eq!(state(&g).current_round, 2);
    let raw = prompt(&g);
    for a in ["新增甲", "新增乙"] {
        assert_eq!(raw.matches(a).count(), 1);
    }
    assert!(state(&g).pending_amendments.is_empty());
    assert_eq!(state(&g).rounds[1].round_goal_revision, 3);
    assert_eq!(state(&g).rounds[0].exec_attempt_id, 1);
    assert_eq!(state(&g).rounds[0].review_attempt_id, 2);
}

#[test]
fn last_unclear_plus_amendment_always_pauses_and_only_rechecks_step_six() {
    let mut base = start(3).unwrap();
    for _ in 0..2 {
        run_round(&mut base, NO);
    }
    send(&mut base, "第三轮执行全文");
    amend_once(&mut base, "未执行的补充");
    send(&mut base, UNCLEAR);
    for restarted in [false, true] {
        for decision in [NO, YES] {
            let mut g = SharedInner::default();
            g.capabilities = base.capabilities.clone();
            g.persisted = base.persisted.clone();
            if restarted {
                restart(&mut g)
            } else {
                judge(&mut g)
            }
            restart(&mut g);
            assert_eq!(state(&g).phase, PausedUnclearVerdict);
            assert!(state(&g).terminal_reason.is_none());
            assert_eq!(checkpoint(&g).failed_step_pos, 5);
            assert_eq!(state(&g).pending_amendments.len(), 1);
            assert!(act(&mut g, "no-more", "next").is_err());
            proceed(&mut g, "again", "resume");
            assert!(!prompt(&g).contains("未执行的补充"));
            assert!(prompt(&g).contains("第三轮执行全文"));
            send(&mut g, decision);
            judge(&mut g);
            assert_eq!(state(&g).terminal_reason, Some(Terminal::MaxRoundsReached));
            assert!(last(&g).content.contains("未执行的补充"));
            assert_eq!(last(&g).content.contains("负数未覆盖"), decision == NO);
            assert_eq!(state(&g).rounds[2].exec_attempt_id, 1);
            assert_eq!(state(&g).rounds.len(), 3);
            assert!(g.persisted.tasks[0].paused_state.is_none());
        }
    }
}

#[test]
fn restarting_after_decision_never_replays_or_consumes_before_confirmation() {
    let mut g = start(4).unwrap();
    send(&mut g, "已写入文档");
    amend_once(&mut g, "追加表格");
    send(&mut g, NO);
    let p = checkpoint(&g);
    let old = json!(g.persisted);
    let failure = decide(&mut g.persisted, &p, |db| {
        assert_eq!(
            db.tasks[0].paused_state.as_ref().unwrap().task.steps.len(),
            4
        );
        Err("模拟下一轮领取保存失败".into())
    });
    assert!(failure.is_err());
    assert_eq!(json!(g.persisted), old);
    restart(&mut g);
    let stable = json!(g.persisted);
    restart(&mut g);
    assert_eq!(json!(g.persisted), stable);
    assert_eq!(state(&g).phase, PausedPendingNextRound);
    assert_eq!(state(&g).pending_amendments.len(), 1);
    assert_eq!(checkpoint(&g).task.steps.len(), 2);
    assert_eq!(
        mobile::pause_target(&g.persisted.tasks[0], &g.persisted.sessions[0])
            .unwrap()
            .step,
        2
    );
    let mut cancelled = SharedInner::default();
    cancelled.persisted = g.persisted.clone();
    act(&mut cancelled, "cancel", "end").unwrap();
    assert!(
        last(&cancelled).content.contains("负数未覆盖")
            && last(&cancelled).content.contains("追加表格")
    );
    let job = act(&mut g, "continue", "next").unwrap().unwrap();
    assert_eq!(checkpoint(&g).task.steps.len(), 2);
    assert!(mobile::claim_saved(&mut g, &job, true, |_| Err("模拟写失败".into())).is_none());
    assert_eq!(state(&g).pending_amendments.len(), 1);
    mobile::claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
    assert_eq!(checkpoint(&g).task.steps.len(), 4);
    assert_eq!(prompt(&g).matches("追加表格").count(), 1);
    assert!(mobile::claim_saved(&mut g, &job, true, |_| panic!()).is_none());
    send(&mut g, "表格已补上");
    send(&mut g, YES);
    restart(&mut g);
    assert_eq!(state(&g).terminal_reason, Some(Terminal::Approved));
}
#[test]
fn redo_discards_the_two_indexes_and_all_late_callbacks_without_losing_history() {
    let mut g = start(3).unwrap();
    let exec = checkpoint(&g);
    send(&mut g, "作废的执行");
    let review = checkpoint(&g);
    amend_once(&mut g, "修清之前的错误");
    let job = act(&mut g, "redo", "redo").unwrap().unwrap();
    assert!(checkpoint(&g).completed_outputs.is_empty());
    assert!(last(&g).content.contains("修清"));
    let old = &g.persisted.sessions[0].messages[1];
    assert!(old.turn_meta.as_ref().unwrap().superseded);
    assert!(!old.process_events.is_empty());
    mobile::claim_saved(&mut g, &job, true, |_| Ok(())).unwrap();
    let before = json!(g.persisted);
    assert!(deliver(&mut g, exec, "过期执行", "old", true).is_err());
    assert_eq!(json!(g.persisted), before);
    assert_eq!(state(&g).rounds[0].exec_attempt_id, 2);
    assert_eq!(state(&g).current_round, 1);
    assert_eq!(checkpoint(&g).task.steps.len(), 2);
    assert_eq!(prompt(&g).matches("修清之前的错误").count(), 1);
    send(&mut g, "新执行");
    let before = json!(g.persisted);
    assert!(deliver(&mut g, review, YES, "old", true).is_err());
    assert_eq!(json!(g.persisted), before);
    assert_eq!(state(&g).rounds[0].review_attempt_id, 2);
    assert!(!prompt(&g).contains("作废的执行") && prompt(&g).contains("新执行"));
}
#[test]
fn stop_wins_before_reply_between_steps_or_before_claim_but_never_overwrites_terminal() {
    for replies in 0..=3 {
        let mut g = start(3).unwrap();
        let target = summary(&g.persisted.tasks[0], &g.persisted.sessions[0])
            .unwrap()
            .target;
        if replies > 0 {
            send(&mut g, "已落盘");
        }
        if replies > 1 {
            send(&mut g, if replies == 3 { YES } else { NO });
        }
        let p = checkpoint(&g);
        if replies == 3 {
            judge(&mut g);
        }
        let data = json!({"sessionId":p.session_id,"content":"","chatOptions":{"loop_action":{"target":target,"kind":"end"}}});
        let result = accept(&mut g, "stop", data);
        if replies == 3 {
            assert!(result.is_err());
            assert_eq!(state(&g).terminal_reason, Some(Terminal::Approved));
        } else {
            assert!(result.unwrap().is_none());
            assert_eq!(state(&g).terminal_reason, Some(Terminal::UserStopped));
            assert_eq!(g.persisted.sessions[0].messages.len(), replies + 2);
            let old = json!(g.persisted);
            if replies == 2 {
                assert!(decide(&mut g.persisted, &p, |_| panic!())
                    .unwrap()
                    .is_none());
            } else {
                assert!(deliver(&mut g, p, YES, "late", true).is_err());
            }
            assert_eq!(old, json!(g.persisted));
        }
    }
}
#[test]
fn stop_and_restart_keep_review_cursor_and_output_instead_of_repeating_execution() {
    for manual in [false, true] {
        let mut g = start(3).unwrap();
        run_round(&mut g, NO);
        send(&mut g, "第二轮产物");
        if manual {
            act(&mut g, "pause", "pause").unwrap();
        }
        restart(&mut g);
        restart(&mut g);
        assert_eq!(state(&g).phase, PausedUser);
        assert_eq!(checkpoint(&g).failed_step_pos, 3);
        proceed(&mut g, "resume", "resume");
        assert_eq!(state(&g).rounds[1].exec_attempt_id, 1);
        assert_eq!(state(&g).rounds[1].review_attempt_id, 2);
        assert_eq!(execution::remaining(&checkpoint(&g)), [3]);
        assert!(prompt(&g).contains("第二轮产物"));
        send(&mut g, YES);
        judge(&mut g);
        assert_eq!(state(&g).terminal_reason, Some(Terminal::Approved));
    }
}
#[test]
fn only_a_confirmed_unambiguous_review_can_approve_this_execution() {
    for (output, confirmed) in [
        (YES.to_owned(), false),
        (UNCLEAR.to_owned(), true),
        (format!("{NO}\n{YES}"), true),
        ("".into(), true),
    ] {
        let mut g = start(3).unwrap();
        send(&mut g, YES);
        let p = checkpoint(&g);
        deliver(&mut g, p, &output, "real", confirmed).unwrap();
        judge(&mut g);
        assert_eq!(state(&g).phase, PausedUnclearVerdict);
        assert_eq!(checkpoint(&g).completed_outputs.len(), 1);
        proceed(&mut g, "next", "next");
        assert_eq!(state(&g).current_round, 2);
        if confirmed && !output.is_empty() {
            assert!(prompt(&g).contains(&output));
        }
    }
}

#[test]
fn queue_pause_and_interrupted_takeover_keep_the_reviewer_and_claim_once() {
    let (mut g, original) = queued(3).unwrap();
    let target = summary(&g.persisted.tasks[0], &g.persisted.sessions[0])
        .unwrap()
        .target;
    mobile::pause_queued_batch(&mut g, &target.batch, &target.revision, target.step, |_| {
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&g).phase, PausedUser);
    assert!(mobile::claim_saved(&mut g, &original, true, |_| panic!()).is_none());
    proceed(&mut g, "confirm", "resume");
    run_round(&mut g, NO);
    send(&mut g, "步骤三的产物");
    act(&mut g, "hold", "pause").unwrap();
    let target = mobile::pause_target(&g.persisted.tasks[0], &g.persisted.sessions[0]).unwrap();
    let data = json!({"batch":target.batch, "expected":4, "agent":"Gemini", "extra":"仅核实原件"});
    let (_, reserved) = mobile::submit(
        &mut g,
        "phone",
        "switch",
        "takeover",
        &target.batch,
        &target.revision,
        data.to_string().as_bytes(),
        |_| Ok(()),
    )
    .unwrap();
    restart(&mut g);
    restart(&mut g);
    assert!(mobile::claim_saved(&mut g, &reserved.unwrap(), true, |_| panic!()).is_none());
    proceed(&mut g, "after-restart", "resume");
    let p = checkpoint(&g);
    assert_eq!(execution::remaining(&p), [3]);
    assert_eq!(p.task.steps[3].agent, AgentKind::Gemini);
    assert_eq!(prompt(&g).matches("仅核实原件").count(), 1);
    assert!(prompt(&g).contains("步骤三的产物"));
    deliver(&mut g, p, YES, "different", true).unwrap();
    judge(&mut g);
    let round = &state(&g).rounds[1];
    assert_eq!((round.exec_attempt_id, round.review_attempt_id), (1, 2));
    assert_eq!(round.review.as_ref().unwrap().agent, AgentKind::Gemini);
    assert_eq!(
        round.decision.as_ref().unwrap().independence,
        "跨端独立审查"
    );
    assert_eq!(state(&g).terminal_reason, Some(Terminal::Approved));
    assert!(!last(&g).content.contains("补测负值"));
}

#[test]
fn quota_retry_is_bound_to_the_attempt_and_retries_only_the_interrupted_step() {
    for reviewing in [false, true] {
        let mut g = start(3).unwrap();
        run_round(&mut g, NO);
        if reviewing {
            send(&mut g, "有效执行");
        }
        let mut p = checkpoint(&g);
        let original = p.loop_attempt.clone().unwrap();
        p.quota_wait = Some(quota::QuotaWait::new(
            "pool".into(),
            Some("old-thread".into()),
            100,
            Some(200),
            false,
            0,
        ));
        let r = &mut g.persisted.tasks[0];
        r.paused_state = Some(p);
        r.status = TaskStatus::Paused;
        paused(r, PausedQuotaWait);
        restart(&mut g);
        let r = &mut g.persisted.tasks[0];
        let check = quota::Check::begin(r, 230).unwrap();
        let mut changed = r.clone();
        changed
            .paused_state
            .as_mut()
            .unwrap()
            .loop_attempt
            .as_mut()
            .unwrap()
            .phase_attempt_id += 1;
        assert!(!check.matches(&changed));
        let (p, _, _) = quota_recovery::claim_recovery(&check, r, Some(&g.persisted.sessions[0]))
            .unwrap()
            .unwrap();
        assert!(!check.matches(r));
        let next = p.loop_attempt.as_ref().unwrap();
        assert_eq!(next.phase_attempt_id, original.phase_attempt_id + 1);
        assert_eq!(next.step_index, original.step_index);
        assert_eq!(
            next.reviewed_exec_attempt_id,
            original.reviewed_exec_attempt_id
        );
        let step = &p.task.steps[p.failed_step_pos];
        let (retry, _) = quota_recovery::retry_context(&p, step).unwrap();
        assert!(retry.native_session_id.is_none());
        if reviewing {
            assert_eq!(execution::remaining(&p), [3]);
            assert!(prompt(&g).contains("有效执行"));
        } else {
            assert_eq!(execution::remaining(&p), [2, 3]);
        }
    }
}

#[tokio::test]
async fn m1_mail_claim_pause_and_three_terminal_paths_preserve_the_same_outbox() {
    for path in ["auto", "end", "restart", "limit"] {
        let mut g = SharedInner::default();
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let sample = json!({"subject":"核对清单","body":format!(
            "模式：循环 3轮 GPT(high) -> Gemini(max)\n返回文件：{}\n\n改正遗漏",file.display())});
        let trace = correspondence::evaluation::deliver(&mut g, 1, &sample, "disabled","").await;
        assert_eq!(trace["mail_claim_count"],1,"{trace}");
        let p = checkpoint(&g);
        assert_eq!(p.review_step_indices,[2]);
        assert!(current(&g.persisted.tasks[0],&p));
        assert!(!agent::build_raw_prompt(&p.task,&p.task.steps[0],&[],false).contains("任务编号"));
        if path == "end" {
            act(&mut g,"stop","pause").unwrap();
            assert!(g.persisted.tasks[0].pending_done.is_none());
            act(&mut g,"finish","end").unwrap();
        } else {
            run_round(&mut g,NO);
            assert_eq!(state(&g).current_round,2);
            assert!(g.persisted.tasks[0].pending_done.is_none());
            if path == "limit" {
                run_round(&mut g,NO);
                run_round(&mut g,NO);
            } else {
                send(&mut g,"已修改");
                send(&mut g,YES);
                assert!(g.persisted.tasks[0].pending_done.is_none());
                if path == "restart" {restart(&mut g);} else {judge(&mut g);}
            }
        }
        assert_eq!(state(&g).phase,LoopPhase::Completed);
        let r = &g.persisted.tasks[0];
        assert!(r.paused_state.is_none());
        let mail = r.pending_done.clone().unwrap();
        assert_eq!(mail.dispatch_email_id.as_deref(),Some("<eval1>"));
        assert_eq!(mail.reply_to,"owner@example.org");
        assert_eq!(mail.subject,"[HARNESS] M8-1 核对清单 DONE");
        assert_eq!(mail.message_id,Some(dispatch_done_message_id(&p.task)));
        assert_eq!(mail.message_id,r.batches[0].done_message_id);
        assert_eq!(json!(r.batches[0])["delivery"],"sending");
        assert_eq!(mail.attachments.len(),1);
        assert!(Path::new(&mail.attachments[0].file_path).is_file());
        assert!(mail.body.contains("Cargo.toml") && mail.body.contains("轮"));
        restart(&mut g);
        assert_eq!(json!(g.persisted.tasks[0].pending_done),json!(mail));
        let r = &mut g.persisted.tasks[0];
        apply_done_receipt(r,&mail,"sent",finish_marked_done);
        restart(&mut g);
        assert!(g.persisted.tasks[0].pending_done.is_none());
        println!("M1 loop {path} one outbox, attachment verified");
    }
}
