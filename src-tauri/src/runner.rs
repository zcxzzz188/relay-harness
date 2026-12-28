use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;
use tokio::task::JoinSet;

use crate::agent::{
    self, ApprovalPrompt, CancelReason, StepCancelToken, StepExecutionContext, StepHooks,
    StepTimeoutPolicy,
};
use crate::capabilities;
use crate::config::{self, PersistedState};
use crate::context;
use crate::dispatch_fallback::{self, FallbackAudit};
use crate::done_bundle;
use crate::mail;
use crate::mobile_access::tasks::{clean as clean_mobile, Batch, Waiting};
use crate::models::{
    AgentCapability, AgentKind, AgentModelSelection, AgentNativeSession, AppConfig, AppSnapshot,
    Attachment, AttachmentUpload, ChatMessage, ChatSender, CompletedStepOutput, DispatchTask,
    DoneSentRecord, EffortLevel, ExecutionMode, IncomingEmailAttachment, LiveStepRun,
    ModelSettingsPayload, PausedTaskState, PendingApproval, PendingDoneEmail, ProcessEvent,
    ProcessEventKind, Project, ReturnFilesSpec, ReviewVerdictRecord, SaveModelResult,
    SavedDispatchAttachment, SemanticRouterConfig, SendMessageResult, Session, TaskRecord,
    PauseReason, PauseTarget, PausedTaskSummary, SessionSummary, TaskStatus, TaskStep,
};
use crate::parser::{format_done_body, format_done_subject};
use crate::router;
use crate::quota;
mod quota_recovery;
mod mail_recovery;
mod staging;
mod correspondence;
pub(crate) mod mobile;
#[cfg(test)]
pub(crate) use quota_recovery::claim_recovery;
use crate::semantic_router;
use crate::stream_parser;

const DONE_SEND_MAX_RETRIES: usize = 3;
const DONE_SEND_RETRY_DELAYS_SECS: &[u64] = &[15, 30, 60];
const PROGRESS_TICK_SECS: u64 = 1;
pub const SESSION_BUSY_PREEMPT_HINT: &str = "发送将打断当前步骤并立即执行";

#[cfg(test)]
mod overhaul_tests {
    use super::*;

    pub(super) fn paused_record() -> TaskRecord {
        let task = crate::parser::parse_dispatch_body("任务编号：T103\n任务：检查\n执行方式：并发\n步骤：\n步骤 1：agent GPT；做什么：检查；模型：gpt-6.3-astra；推理强度：高\n步骤 2：agent Gemini；做什么：独立检查\n", Some("T103"), None, "original-id").unwrap();
        serde_json::from_value(serde_json::json!({
            "task_id":"T103", "description":"检查", "mode":"Parallel", "status":"Paused", "current_step":"已暂停", "logs":["original-log"],
            "created_at":"2026-12-02 02:23:00", "updated_at":"2026-12-02 02:57:00", "session_id":"session",
            "paused_state":{"task":task,"session_id":"session","session_title":"T103", "failed_step_pos":0,"failed_agent":"Gpt","failure_reason":"进程异常",
                "completed_outputs":[{"step_index":2,"agent":"Gemini","output":"已完成报告"}],"partial_progress_summary":["GPT报告已写入磁盘"]}
        })).unwrap()
    }


    use dispatch_fallback::{MailDispatchCoordinator,SemanticMode,Outcome,Draft,Slot,MailBusinessAction};
    fn incoming(id: u32,subject:&str,body:&str)->mail::RoutedDispatchEmail {
        let raw=format!("From: user@example.org\r\nSubject: {subject}\r\nMessage-ID: <{id}>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}");
        let mut out=mail::PollOutcome::default();
        mail::PollFilter::default().accept(1,id,raw.as_bytes(),&mut out).unwrap();
        out.emails.remove(0)
    }
    async fn interpreted(input:mail::RoutedDispatchEmail,previous:Option<&Draft>,output:serde_json::Value)->Draft{
        let result=MailDispatchCoordinator::interpret(input,previous,&[],"test",SemanticMode::Online,|_,_| async move{
            Ok(semantic_router::SemanticOutput{actual_model:None,content:output.to_string(),finish_reason:Some("stop".into())})
        }).await;
        match result.outcome{Outcome::Work(d)=>d,_=>panic!("expected work")}
    }
    #[tokio::test]
    async fn protocol_rejection_preserves_source_for_a_step_only_correction() {
        let first=incoming(1,"[HARNESS] T103 DISPATCH","操作：接手\n接手步骤：3\n接手Agent：GPT\n发送方式：排队");
        let mut old=interpreted(first,None,serde_json::Value::Null).await;
        old.pending_slot=Some(Slot::TakeoverStep);
        old.request.task.raw_attachments.push(IncomingEmailAttachment{source_email_id:"<1>".into(),part_index:0,file_name:"note.txt".into(),mime_type:"text/plain".into(),data:vec![42]});
        let reply=incoming(2,"Re: [HARNESS] T103 DISPATCH","1");
        let d=interpreted(reply,Some(&old),serde_json::json!({"action":"takeover","intent_note":"补答","prior_draft":"answer","ignored_lines":[],"steps":[],"takeover_step":1})).await;
        let r=d.request.takeover_request.unwrap();
        assert_eq!((r.agent,r.step_index),(Some(AgentKind::Gpt),Some(1)));
        assert_eq!(d.request.task.send_mode,crate::models::MessageSendMode::Queue);
        assert_eq!(d.request.chain_seen_ids,["<1>","uid:1:1","<2>","uid:1:2"]);
        assert_eq!(d.request.task.raw_attachments,old.request.task.raw_attachments);
    }
    #[tokio::test]
    async fn answer_only_mail_restores_original_handoff_and_deduplication_ids(){
        let first=incoming(1,"交接","T103、T104 中有一单让 Gemini 顶上，保留注释\n发送方式：排队\n返回文件：无");
        let old=interpreted(first,None,serde_json::json!({"action":"takeover","intent_note":"本信委托","task":"保留注释","target":{"pending":"sender_reserved"},"agent":"Gemini","steps":[],"ignored_lines":[]})).await;
        assert_eq!(old.pending_slot,Some(Slot::TaskId));
        let mut d=interpreted(incoming(2,"Re: 交接","T103"),Some(&old),serde_json::json!({"action":"takeover","intent_note":"补答","prior_draft":"answer","target":{"resolved":"T103"},"steps":[],"ignored_lines":[]})).await;
        assert_eq!(d.request.task.email_id,"<2>");
        assert_eq!(d.request.task.task_id,"T103");
        assert!(d.request.task.description.contains("保留注释") && d.request.task.clear_return_files);
        assert_eq!(d.request.task.send_mode,crate::models::MessageSendMode::Queue);
        let mut caps=capabilities::default_capabilities();
        let (_,model)=router::resolve_effort_and_model(AgentKind::Gemini,None);
        caps.iter_mut().find(|c|c.agent==AgentKind::Gemini).unwrap().model_efforts.insert(model.unwrap(),vec!["medium".into(),"high".into()]);
        let mut p=paused_record().paused_state.unwrap();
        correspondence::extend_resume(&mut p,&mut d.request,&AgentKind::all(),&caps).unwrap();
        assert_eq!(p.task.steps[0].agent,AgentKind::Gemini);
        assert!(p.task.steps[0].instruction.contains("保留注释"));
        assert_eq!(p.task.email_id,"original-id");
    }

    async fn resume_request(id:&str,body:&str,takeover:bool,step:usize)->dispatch_fallback::MailExecutionRequest{
        let action=if takeover{"takeover"}else{"followup"};
        let d=interpreted(incoming(2,"继续",body),None,serde_json::json!({"action":action,"intent_note":"本信委托","target":{"resolved":id},
            "task":body.lines().next(),"takeover_step":step,"steps":[],"ignored_lines":[]})).await;
        assert_eq!(d.request.action,if takeover{MailBusinessAction::Takeover}else{MailBusinessAction::Followup});
        d.request
    }

    #[test]
    fn rejected_followup_preserves_previous_logs_and_pause() {
        let mut db = PersistedState::default();
        db.tasks.push(paused_record());
        db.sessions.push(serde_json::from_value(serde_json::json!({
            "id":"session", "title":"T103", "allowed_agents":["Gpt"], "created_at":"a", "updated_at":"b",
            "messages":[]
        })).unwrap());
        let raw = "Subject: [HARNESS] T103 DISPATCH\r\n\r\n接手第 9 步";
        let mail::ParsedDispatchEmail::Failed(failed) = mail::parse_explicit_protocol_email_bytes(
            raw.as_bytes(), "uid:1:9").unwrap() else { panic!() };
        for _ in 0..2 {
            let (sid, logs) = record_failed_dispatch_in_state(&mut db, &mut HashSet::new(), &failed, None);
            assert_eq!(sid, "session");
            assert_eq!(logs[0], "original-log");
            assert_eq!(logs.iter().filter(|l| l.contains("失败原因")).count(), 1);
            assert_eq!(db.tasks[0].status, TaskStatus::Paused);
            assert_eq!(db.sessions[0].messages.len(), 1);
            assert!(db.processed_email_ids.is_empty());
        }
    }

    #[test]
    fn session_summary_size_is_independent_of_message_bodies() {
        let mut session: Session = serde_json::from_value(serde_json::json!({
            "id":"s", "title":"history", "allowed_agents":["Gpt"], "created_at":"a", "updated_at":"b",
            "messages":[{"id":"m","sender":"Me","timestamp":"t","content":"short"}]
        })).unwrap();
        let summary = |s: &Session, edits| serde_json::to_value(SessionSummary::new(s, 2, 3, edits)).unwrap();
        let small = summary(&session, 0);
        session.messages[0].content = "x".repeat(1_000_000);
        assert_eq!(small, summary(&session, 0));
        assert!(small.get("messages").is_none());
        assert_eq!(small["running_count"], 2);
        assert_eq!(small["queued_count"], 3);
        assert_eq!(summary(&session, 1)["message_edits"], 1);
        session.messages.push(session.messages[0].clone());
        assert_eq!(summary(&session, 1)["message_count"], 2);
    }

    #[test]
    fn ui_task_summary_keeps_pause_controls_without_logs() {
        let mut task = quota_record();
        task.logs.push("x".repeat(1_000_000));
        let s: Session = serde_json::from_value(serde_json::json!({
            "id":"session","title":"T103","allowed_agents":["Gpt","Gemini"],
            "created_at":"a","updated_at":"b","messages":[]
        })).unwrap();
        let summary = serde_json::to_value(PausedTaskSummary::from_record(&task, &s).unwrap()).unwrap();
        assert_eq!(summary["target"]["step"], 1);
        assert!(summary.get("logs").is_none());
        assert_eq!(summary["task_id"], task.task_id);
        assert_eq!(summary["paused_state"], serde_json::to_value(&task.paused_state).unwrap());
        assert_eq!(task.logs.last().unwrap().len(), 1_000_000);
        task.status = TaskStatus::Completed;
        assert!(PausedTaskSummary::from_record(&task, &s).is_none());
        task.status = TaskStatus::Paused;
        task.paused_state = None;
        assert!(PausedTaskSummary::from_record(&task, &s).is_none());
    }

    #[test]
    fn progress_deltas_update_initial_snapshot_without_replaying_history() {
        let mut run: LiveStepRun = serde_json::from_value(serde_json::json!({
            "run_id":"r", "session_id":"s", "task_id":"t", "agent":"Gpt", "step_index":1,
            "label":"step", "elapsed_secs":0
        })).unwrap();
        let mut event = ProcessEvent {
            id: "e".into(), kind: ProcessEventKind::Command, title: "start".into(),
            detail: Some("x".repeat(100_000)), status: crate::models::ProcessEventStatus::Running,
            duration_ms: None, timestamp: "t".into(),
        };
        LiveProgress::Event(event.clone()).apply(&mut run);
        let tick = LiveProgress::Elapsed(5);
        tick.apply(&mut run);
        assert_eq!(serde_json::to_value(("r", tick)).unwrap(), serde_json::json!(["r", {"elapsed":5}]));
        assert_eq!(run.elapsed_secs, 5);
        assert_eq!(run.events[0], event);
        event.status = crate::models::ProcessEventStatus::Done;
        event.detail = None;
        let change = LiveProgress::Event(event.clone());
        change.apply(&mut run);
        assert_eq!(run.events, vec![event]);
        let payload = serde_json::to_value(("r", change)).unwrap();
        assert_eq!(payload[1]["event"]["status"], "Done");
        assert!(payload.to_string().len() < 256);
    }

    pub(super) fn quota_record() -> TaskRecord {
        let mut record = paused_record();
        record.paused_state.as_mut().unwrap().quota_wait = Some(quota::QuotaWait::new(
            "pool-one".into(), Some("thread-one".into()), 100, Some(200), false, 0));
        record
    }

    #[test]
    fn quota_checkpoint_survives_restart_during_wait_and_check() {
        let path = std::env::temp_dir().join(format!("harness-quota-state-{}.json", std::process::id()));
        let mut state = PersistedState { tasks: vec![quota_record()], ..Default::default() };
        config::save_state_to(&path, &state).unwrap();
        state = config::load_state_from(&path);
        let r = &mut state.tasks[0];
        assert!(quota::Check::begin(r, 229).is_none());
        let first = quota::Check::begin(r, 230).unwrap();
        assert_eq!(first.wait.account, "pool-one");
        assert_eq!(first.wait.native_session_id.as_deref(), Some("thread-one"));
        config::save_state_to(&path, &state).unwrap();
        state = config::load_state_from(&path);
        let r = &mut state.tasks[0];
        let check = quota::Check::begin(r, 235).unwrap();
        let resumed = check.claim(r, &AgentKind::all()).unwrap();
        assert_eq!((resumed.task.task_id.as_str(), resumed.session_id.as_str(), resumed.failed_step_pos), ("T103", "session", 0));
        assert_eq!(resumed.completed_outputs[0].step_index, 2);
        assert_eq!(resumed.task.email_id, "original-id");
        assert!(check.claim(r, &AgentKind::all()).is_none());
        config::save_state_to(&path, &state).unwrap();
        state = config::load_state_from(&path);
        let r = &mut state.tasks[0];
        assert_eq!(r.status, TaskStatus::Paused);
        assert!(matches!(r.paused_state.as_ref().unwrap().pause_reason, PauseReason::RecoveryInterrupted));
        assert!(quota::Check::begin(r, 500).is_none(), "已发起的外部执行不能在重启时重复提交");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn gemini_quota_checkpoint_survives_restart_and_respects_manual_actions() {
        let mut r = paused_record();
        let paused = r.paused_state.as_mut().unwrap();
        paused.task.steps[0].agent = AgentKind::Gemini;
        paused.task.steps[0].model = Some("gemini-4-neon".into());
        paused.failed_agent = AgentKind::Gemini;
        paused.quota_wait = Some(quota::QuotaWait::new_for_pool(
            "Gemini 模型池".into(),
            crate::usage::GEMINI_MODELS_POOL.into(),
            Some("agy-session-1".into()),
            100,
            Some(200),
            false,
            0,
        ));
        let path = std::env::temp_dir().join(format!("harness-gemini-quota-state-{}.json", std::process::id()));
        let mut state = PersistedState { tasks: vec![r], ..Default::default() };
        config::save_state_to(&path, &state).unwrap();
        state = config::load_state_from(&path);
        let r = &mut state.tasks[0];
        assert_eq!(quota::waiting(r).unwrap().pool.as_deref(), Some(crate::usage::GEMINI_MODELS_POOL));
        assert!(quota::Check::begin(r, 229).is_none());
        let check = quota::Check::begin(r, 230).unwrap();
        assert_eq!(check.wait.native_session_id.as_deref(), Some("agy-session-1"));
        assert!(quota::stop(r, quota::Stop::UserPause));
        assert!(check.claim(r, &AgentKind::all()).is_none());
        assert!(matches!(r.paused_state.as_ref().unwrap().pause_reason, PauseReason::ManualStop));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn parallel_quota_retries_keep_distinct_threads_and_never_skip_mixed_failures() {
        let mut record = quota_record();
        let failed = |thread: &str, quota: bool| StepFailure {
            quota_wait: quota.then(|| quota::QuotaWait::new(
                "account".into(), Some(thread.into()), 100, Some(200), false, 0)),
            agent: AgentKind::Gpt,
            error: if quota { "额度耗尽".into() } else { "构建失败".into() },
            process_events: vec![], duration_secs: None, interrupted: false, preempted: false,
        };
        let paused = record.paused_state.as_mut().unwrap();
        paused.completed_outputs.clear();
        paused.task.steps[1].agent = AgentKind::Gpt;
        paused.task.steps[1].index = 5;
        let steps = &paused.task.steps;
        for reverse in [false, true] {
            let mut jobs = vec![(0, failed("one", true)), (1, failed("two", false))];
            if reverse { jobs.reverse(); }
            let (first, fail) = quota_recovery::parallel_failure(jobs, steps).unwrap();
            assert_eq!(first, 0);
            assert!(fail.quota_wait.is_none());
            assert!(fail.error.contains("构建失败"));
        }
        let jobs = vec![(1, failed("two", true)), (0, failed("one", true))];
        let (first, fail) = quota_recovery::parallel_failure(jobs, steps).unwrap();
        assert_eq!(first, 0);
        paused.quota_wait = fail.quota_wait;
        let check = quota::Check::begin(&mut record, 230).unwrap();
        check.defer(&mut record, 230, Some(300), false).unwrap();
        let mut record: TaskRecord = serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
        quota::on_restart(&mut record);
        let check = quota::Check::begin(&mut record, 330).unwrap();
        let resumed = check.claim(&mut record, &[AgentKind::Gpt]).unwrap();
        for (step, expected) in resumed.task.steps.iter().zip(["one", "two"]) {
            let (wait, _) = quota_recovery::retry_context(&resumed, step).unwrap();
            assert_eq!(wait.native_session_id.as_deref(), Some(expected));
        }
    }

    #[test]
    fn parallel_quota_retries_keep_earliest_timer_and_progress_per_step() {
        let mut previous = quota_record().paused_state.unwrap();
        previous.completed_outputs.clear();
        previous.task.steps[1].agent = AgentKind::Gpt;
        let failed = |reset| StepFailure {
            quota_wait: Some(quota::QuotaWait::new("a".into(), None, 100, Some(reset), false, 0)),
            agent: AgentKind::Gpt, error: "额度耗尽".into(), process_events: vec![],
            duration_secs: None, interrupted: false, preempted: false,
        };
        let (_, failure) = quota_recovery::parallel_failure(
            vec![(0, failed(400)), (1, failed(200))], &previous.task.steps,
        ).unwrap();
        previous.quota_wait = failure.quota_wait;
        let wait = previous.quota_wait.as_mut().unwrap();
        assert_eq!((wait.reset_at, wait.next_check_at), (Some(200), 230));
        wait.parallel.get_mut(&2).unwrap().actions = vec!["第二步已写入".into()];
        previous.partial_progress_summary = vec!["第一步已写入".into()];
        let mut next = previous.clone();
        next.quota_wait.as_mut().unwrap().parallel.get_mut(&2).unwrap().actions.clear();
        quota_recovery::retain_retry_progress(&previous, &mut next);
        assert_eq!(next.partial_progress_summary, ["第一步已写入"]);
        assert_eq!(next.quota_wait.as_ref().unwrap().parallel[&2].actions, ["第二步已写入"]);
        next.failed_step_pos = 1;
        next.partial_progress_summary.clear();
        next.quota_wait.as_mut().unwrap().parallel.clear();
        quota_recovery::retain_retry_progress(&previous, &mut next);
        assert_eq!(next.partial_progress_summary, ["第二步已写入"]);
    }

    #[test]
    fn quota_duplicate_wakeups_claim_exactly_once() {
        let record = Arc::new(Mutex::new(quota_record()));
        let jobs: Vec<_> = (0..8).map(|_| {
            let record = record.clone();
            std::thread::spawn(move || {
                let Some(check) = quota::Check::begin(&mut record.lock().unwrap(), 230) else { return 0; };
                let mut r = record.lock().unwrap();
                usize::from(check.claim(&mut r, &AgentKind::all()).is_some())
            })
        }).collect();
        assert_eq!(jobs.into_iter().map(|j| j.join().unwrap()).sum::<usize>(), 1);
    }

    #[test]
    fn quota_manual_actions_win_while_query_in_flight() {
        for cancel in [false, true] {
            let mut r = quota_record();
            let check = quota::Check::begin(&mut r, 230).unwrap();
            assert!(quota::stop(&mut r, if cancel { quota::Stop::Cancel } else { quota::Stop::UserPause }));
            assert!(check.claim(&mut r, &AgentKind::all()).is_none());
            assert!(check.defer(&mut r, 230, None, true).is_none());
            assert_eq!(r.paused_state.is_none(), cancel);
            if !cancel {
                assert!(matches!(r.paused_state.as_ref().unwrap().pause_reason, PauseReason::ManualStop));
            }
            assert!(quota::Check::begin(&mut r, 10000).is_none());
        }
        let mut r = quota_record();
        let check = quota::Check::begin(&mut r, 230).unwrap();
        assert!(check.claim(&mut r, &[AgentKind::Gemini]).is_none());
        assert!(quota::stop(&mut r, quota::Stop::Takeover));
        assert!(matches!(r.paused_state.as_ref().unwrap().pause_reason, PauseReason::Unknown));
        begin_paused_takeover(&mut r, "session").unwrap();
        assert!(check.claim(&mut r, &AgentKind::all()).is_none());
        assert!(quota::Check::begin(&mut paused_record(), 10000).is_none());
        let mut completed = quota_record();
        completed.paused_state.as_mut().unwrap().completed_outputs[0].step_index = 1;
        assert!(quota::Check::begin(&mut completed, 10000).is_none());
    }

    #[test]
    fn reconnect_rechecks_once_and_respects_manual_pause() {
        let mut r = quota_record();
        assert!(quota::Check::begin(&mut r, 110).is_none());
        let check = quota::Check::begin_after_wake(&mut r, 110, true).unwrap();
        assert!(quota::Check::begin_after_wake(&mut r, 111, true).is_none());
        check.defer(&mut r, 112, Some(200), false).unwrap();
        assert_eq!(quota::waiting(&r).unwrap().next_check_at, 230);
        let check = quota::Check::begin_after_wake(&mut r, 120, true).unwrap();
        assert!(quota::stop(&mut r, quota::Stop::UserPause));
        assert!(check.claim(&mut r, &AgentKind::all()).is_none());
        assert!(quota::Check::begin_after_wake(&mut r, 121, true).is_none());
    }

    #[test]
    fn unknown_quota_backoff_is_capped_and_yields_to_new_reset() {
        let mut r = quota_record();
        let mut now = 100;
        r.paused_state.as_mut().unwrap().quota_wait = Some(quota::QuotaWait::new("a".into(), None, now, None, true, 0));
        for expected in [60,120,240,300,300,300,300,300] {
            assert_eq!(quota::waiting(&r).unwrap().next_check_at - now, expected);
            now += expected;
            assert!(quota::Check::begin(&mut r, now - 1).is_none());
            let check = quota::Check::begin(&mut r, now).unwrap();
            check.defer(&mut r, now, None, true).unwrap();
            assert!(check.claim(&mut r, &AgentKind::all()).is_none());
        }
        now += 3600;
        let check = quota::Check::begin(&mut r, now).unwrap();
        check.defer(&mut r, now, Some(now + 30), false).unwrap();
        assert_eq!(quota::waiting(&r).unwrap().next_check_at, now + 60);
    }

    #[test]
    fn later_gpt_execution_is_not_implicitly_a_review() {
        let task = crate::parser::parse_dispatch_body("任务：构建\n步骤：\n1. GPT：修复，不设审查步骤\n2. GPT：打包", Some("T196"), None, "m").unwrap();
        assert!(identify_review_step_indices(&task).is_empty());
    }

    #[test]
    fn failure_pause_takeover_completion_uses_one_record_and_preserves_outputs() {
        let paused = paused_record();
        let mut stale = paused.clone();
        stale.status = TaskStatus::Running;
        stale.paused_state = None;
        stale.logs = vec!["followup-log".into()];
        let mut state = PersistedState::default();
        state.tasks = vec![stale, paused];
        config::reconcile_task_records(&mut state.tasks);
        assert_eq!(state.tasks.len(), 1);
        let visible = &state.tasks[0];
        assert_eq!(visible.status, TaskStatus::Paused);
        assert!(paused_task_for_takeover(&state, "wrong-session", "T103").is_err());
        let backend = paused_task_for_takeover(&state, "session", "T103").unwrap();
        assert_eq!(
            backend.failed_step_pos,
            visible.paused_state.as_ref().unwrap().failed_step_pos
        );
        let resumed = begin_paused_takeover(&mut state.tasks[0], "session").unwrap();
        assert_eq!(state.tasks[0].status, TaskStatus::Running);
        assert!(state.tasks[0].paused_state.is_none());
        assert_eq!(resumed.completed_outputs[0].step_index, 2);
        assert_eq!(resumed.partial_progress_summary, vec!["GPT报告已写入磁盘"]);
        assert!(begin_paused_takeover(&mut state.tasks[0], "session").is_err());
        state.tasks[0].status = TaskStatus::Completed;
        assert!(paused_task_for_takeover(&state, "session", "T103").is_err());
        assert_eq!(state.tasks[0].logs.len(), 2);
    }

    #[test]
    fn takeover_defaults_and_model_specific_effort_validation() {
        let paused = paused_record().paused_state.unwrap();
        let original = &paused.task.steps[0];
        let mut caps = capabilities::default_capabilities();
        let cap = caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts
            .insert("gpt-6.3-astra".into(), vec!["high".into(), "ultra".into()]);
        cap.model_efforts
            .insert("model-low".into(), vec!["low".into(), "medium".into()]);
        cap.model_default_efforts
            .insert("model-low".into(), "low".into());
        let original_config =
            resolve_takeover_configuration(original, AgentKind::Gpt, None, None, &caps).unwrap();
        assert_eq!(original_config.0, original.model);
        assert_eq!(original_config.1, original.effective_effort);
        let changed = resolve_takeover_configuration(
            original,
            AgentKind::Gpt,
            Some("model-low".into()),
            None,
            &caps,
        )
        .unwrap();
        assert_eq!(changed.1.as_deref(), Some("low"));
        assert!(resolve_takeover_configuration(
            original,
            AgentKind::Gpt,
            Some("model-low".into()),
            Some("ultra".into()),
            &caps
        )
        .is_err());
    }

    #[tokio::test]
    async fn freeform_mail_without_model_or_with_error_keeps_original_unprocessed(){
        for body in ["T305 请 GPT 接手","T305 请 GPT 马上帮忙接手","T305 请 GPT 酌情接手第二步","T309 抓紧时间接手第二步","T309 GPT酌情接管第２步"]{
            for mode in [SemanticMode::Online, SemanticMode::Disabled,SemanticMode::Unavailable]{
                let mut calls=0;
                let result=MailDispatchCoordinator::interpret(incoming(2,"工作安排",body),None,&[],"test",mode,|_,_|{
                    calls+=1;async{Err("模型繁忙".into())}
                }).await;
                assert_eq!(calls,usize::from(mode==SemanticMode::Online));
                assert!(matches!(result.outcome,Outcome::TechnicalUnavailable(_)));
            }
        }
    }

    #[tokio::test]
    async fn inferred_takeover_new_return_path_reaches_ui_logs_resumed_step_and_done_attachments() {
        check_resume_files("请 GPT 接手第二步", true).await;
    }

    #[tokio::test]
    async fn failed_gemini_handoff_result_keeps_original_gpt_in_resume_logs_and_done() {
        for body in ["Gemini 接手第一步，结果失败了，请接手第二步",
            "Gemini 接手第一步，跑了三分钟，结果失败了两次（超时），请接手第二步",
            "请 GPT 接手第二步，之前第一步失败了",
            "Gemini 接手第一步最终失败了，请接手第二步", "Gemini 接手第二步最终失败了，请接手第二步"] {
            check_resume_files(body, true).await;
        }
    }

    #[tokio::test]
    async fn unnamed_takeover_after_failed_background_keeps_the_paused_agent_and_model() {
        let mut paused = paused_record().paused_state.unwrap();
        paused.failed_step_pos = 1;
        let body = "GPT 接手第一步没成功，请接手第二步";
        let mut request=resume_request("T103",body,true,2).await;
        assert_eq!(request.takeover_request.as_ref().unwrap().agent,None);
        correspondence::extend_resume(&mut paused,&mut request,&AgentKind::all(),&[]).unwrap();
        let req=request.task.takeover.unwrap();
        assert_eq!((req.agent, req.step_index), (Some(AgentKind::Gemini), 2));
        assert_eq!(req.model, paused.task.steps[1].model);
        assert_eq!(req.effort, paused.task.steps[1].effective_effort);
    }

    #[test]
    fn structured_ordinary_followup_maps_effort_on_the_resumed_model_and_displays_the_same_files() {
        let mut paused = paused_record().paused_state.unwrap();
        let mut caps = capabilities::default_capabilities();
        let cap = caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts.insert("limited".into(), vec!["low".into(), "high".into()]);
        let mut task = crate::parser::parse_dispatch_body(
            "任务：继续修正\n步骤：GPT：补测试，模型：limited，推理强度：xhigh\n返回文件：D:\\harness\\gpt.md",
            Some("T103"), None, "followup").unwrap();
        assert!(task.takeover.is_none());
        correspondence::route_steps(&mut task,&[AgentKind::Gpt],&caps).unwrap();
        let before=paused.task.steps.clone();
        let mut req=dispatch_fallback::MailExecutionRequest{action:dispatch_fallback::MailBusinessAction::Followup,task,
            independent_steps:true,chain_seen_ids:vec!["followup".into()],takeover_request:None,fallback_audit:None};
        correspondence::extend_resume(&mut paused,&mut req,&[AgentKind::Gpt,AgentKind::Gemini],&caps).unwrap();
        assert_eq!(&paused.task.steps[..2],&before);
        let step=&paused.task.steps[2];
        assert_eq!(step.model.as_deref(),Some("limited"));
        assert_eq!(step.explicit_effort.as_deref(),Some("xhigh"));
        assert_eq!(step.effective_effort.as_deref(),Some("high"));
        assert_eq!(paused.task.return_files,req.task.return_files);
        assert_eq!(paused.task.email_id,"original-id");
        let (logs,ui)=build_dispatch_initial_logs_and_muse_text("now","会话",None,&req.task,None);
        for value in ["模型 limited","强度 high",r"返回文件 D:\harness\gpt.md"] {
            assert!(ui.contains(value) && logs.iter().any(|l|l.contains(value)),"{ui}");
        }
        let mut r=paused_record();
        let mut batch=Batch::new("session","trigger","original-id",&before,false);
        batch.sync_mail(&paused.task);
        r.batches.push(batch);
        Batch::index(&mut r,&paused.task,"session",step,"reply",None);
        assert_eq!(serde_json::to_value(&r.batches[0]).unwrap()["steps"][2]["reply"],"reply");
    }

    #[tokio::test]
    async fn ordinary_same_id_followup_uses_paused_configuration_for_ui_logs_and_done_attachments() {
        check_resume_files("请 GPT 继续修复", false).await;
        check_resume_files("麻烦帮我修一下遗漏的问题", false).await;
        check_resume_files("请 GPT 接着修正遗漏的条目", false).await;
    }

    async fn check_resume_files(instruction: &str, explicit: bool) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let actual_file = dir.join("Cargo.toml");
        for path in [r"D:\harness\result.md", actual_file.to_str().unwrap()] {
            let mut paused = paused_record().paused_state.unwrap();
            paused.task = crate::parser::parse_dispatch_body(
                "任务：检查\n步骤：1. Gemini：准备\n2. GPT：检查，模型：gpt-6.3-astra，推理强度：high",
                Some("T305"), None, "original-id").unwrap();
            paused.failed_step_pos = 1;
            paused.completed_outputs[0].step_index = 1;
            assert!(paused.task.return_files.is_none());
            let body = format!("{instruction}\n返回文件：{path}");
            let mut request=resume_request("T305",&body,explicit,2).await;
            correspondence::extend_resume(&mut paused,&mut request,&AgentKind::all(),&[]).unwrap();
            let task=request.task;
            let (logs,ui)=build_dispatch_initial_logs_and_muse_text("now","会话",None,&task,request.fallback_audit.as_ref());
            assert!(ui.contains(path) && logs.iter().any(|l|l.contains(path)));
            let resumed=&paused.task;
            assert_eq!(task.takeover.is_some(),explicit);
            assert_eq!(resumed.steps[1].model.as_deref(),Some("gpt-6.3-astra"));
            assert_eq!(resumed.steps[1].effective_effort.as_deref(),Some("high"));
            assert!(resumed.steps[1].instruction.contains(instruction));
            assert_eq!(resumed.email_id, "original-id");
            assert_eq!(resumed.return_files, task.return_files);
            let Some(ReturnFilesSpec::Explicit(paths)) = &resumed.return_files else { panic!() };
            assert_eq!(paths, &[path]);
            if path == actual_file.to_str().unwrap() {
                let bundle = done_bundle::prepare_done_attachments(&resumed.task_id, paths, dir);
                assert_eq!(bundle.attachments.len(), 1);
                assert_eq!(bundle.attachments[0].file_name, "Cargo.toml");
                let done = format_done_body(&resumed.task_id, "完成", "", "", &bundle.attachments_line,
                    &bundle.omitted_files, &paused.notes.join("\n"));
                assert!(done.contains("Cargo.toml"));
                if explicit {assert!(done.contains("gpt-6.3-astra") && done.contains("high"));}
            }
        }
    }

    #[tokio::test]
    async fn takeover_inherits_omitted_files_and_honors_explicit_none_or_replacement() {
        check_resume_inheritance("请接手第一步",true).await;
    }

    #[tokio::test]
    async fn ordinary_followup_inherits_omitted_files_and_honors_explicit_none_or_replacement() {
        check_resume_inheritance("请 GPT 继续排查",false).await;
    }

    async fn check_resume_inheritance(instruction: &str,explicit:bool) {
        for (field, expected, label) in [
            ("", Some(ReturnFilesSpec::ReviewNeeded), "审查所需"),
            ("\n返回文件：无", None, "无"),
            ("\n返回文件：D:\\new.md", Some(ReturnFilesSpec::Explicit(vec![r"D:\new.md".into()])), r"D:\new.md"),
        ] {
            let mut paused = paused_record().paused_state.unwrap();
            paused.task.return_files = Some(ReturnFilesSpec::ReviewNeeded);
            let mut req=resume_request("T103",&format!("{instruction}{field}"),explicit,1).await;
            correspondence::extend_resume(&mut paused,&mut req,&AgentKind::all(),&[]).unwrap();
            let (logs,ui)=build_dispatch_initial_logs_and_muse_text("now","会话",None,&req.task,req.fallback_audit.as_ref());
            let fact=format!("返回文件 {label}");
            assert!(ui.contains(&fact) && logs.iter().any(|l|l.contains(&fact)));
            let resumed=&paused.task;
            assert_eq!(resumed.return_files, expected);
        }
    }

    #[test]
    fn dispatch_logs_requested_and_effective_model_efforts() {
        let mut task = crate::parser::parse_dispatch_body("任务编号：T107\n任务：检查\n步骤：\n1. GPT：检查，模型：limited，推理强度：ultra", Some("T107"), None, "test").unwrap();
        let mut caps = capabilities::default_capabilities();
        caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap()
            .model_efforts.insert("limited".into(), vec!["low".into(), "high".into()]);
        let step = &mut task.steps[0];
        step.effective_effort = Some(router::resolve_dispatch_effort(step.agent, step.model.as_deref(), step.explicit_effort.as_deref().unwrap(), &caps));
        let (logs, _) = build_dispatch_initial_logs_and_muse_text("now", "session", None, &task, None);
        assert!(logs.iter().any(|line| line.contains("请求 ultra，映射为 high")));
        assert!(!logs.iter().any(|line| line.contains("[子智能体限制]")));

        let mut ultra_task = crate::parser::parse_dispatch_body(
            "任务编号：T108\n任务：检查\n步骤：\n1. GPT：单线程排查，模型：gpt-6.3-astra，推理强度：ultra",
            Some("T108"),
            None,
            "test-ultra",
        ).unwrap();
        ultra_task.steps[0].effective_effort = Some("ultra".into());
        let (u_logs, _) = build_dispatch_initial_logs_and_muse_text("now", "session", None, &ultra_task, None);
        assert!(u_logs.iter().any(|line| line.contains("[子智能体限制]") && line.contains("ultra")));
    }

    #[tokio::test]
    async fn ultra_takeover_and_correspondence_enforce_no_subagent_policy() {
        let mut caps = capabilities::default_capabilities();
        caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap()
            .model_efforts.insert("gpt-6.3-astra".into(), vec!["high".into(), "max".into(), "ultra".into()]);

        // 1. Email takeover inheriting ultra from paused step rejects subagent request
        let mut paused = paused_record().paused_state.unwrap();
        paused.task = crate::parser::parse_dispatch_body(
            "任务：检查\n步骤：1. GPT：主线程排查，模型：gpt-6.3-astra，推理强度：ultra",
            Some("T970"), None, "orig-970").unwrap();
        paused.task.steps[0].effective_effort = Some("ultra".into());
        let mut tk_task = crate::parser::parse_dispatch_body(
            "任务编号：T970\n操作：接手\n接手步骤：1\n接手Agent：GPT\n要求：请开启子智能体并行收尾",
            Some("T970"), None, "tk-970").unwrap();
        let err = resolve_email_takeover(&mut tk_task, &paused, &AgentKind::all(), &caps).unwrap_err();
        assert!(err.contains("ultra") && err.contains("子智能体"), "got: {err}");

        // 2. Correspondence follow-up appending subagent instruction onto ultra paused step is rejected
        let mut paused2 = paused.clone();
        let mut follow = resume_request("T970", "请开启子智能体并行分析剩余模块", false, 1).await;
        let err2 = correspondence::extend_resume(&mut paused2, &mut follow, &AgentKind::all(), &caps).unwrap_err();
        assert!(err2.contains("ultra") && err2.contains("子智能体"), "got: {err2}");
    }

    #[tokio::test]
    async fn immediate_emails_precede_fifo_without_losing_multiple_messages() {
        let registry = Arc::new(SessionExecRegistry::new());
        let active = registry.try_acquire("session").unwrap();
        let normal = match registry.enqueue("session") {
            SessionAcquireResult::Queued(w) => w,
            _ => panic!(),
        };
        let first = match registry.enqueue_immediate("session") {
            SessionAcquireResult::Queued(w) => w,
            _ => panic!(),
        };
        let second = match registry.enqueue_immediate("session") {
            SessionAcquireResult::Queued(w) => w,
            _ => panic!(),
        };
        assert_eq!(registry.queued_count("session"), 3);
        assert!(registry.has_immediate_email("session"));
        drop(active);
        let guard = tokio::time::timeout(Duration::from_secs(5), first.wait())
            .await
            .unwrap();
        assert_eq!(registry.queued_count("session"), 2);
        drop(guard);
        let guard = tokio::time::timeout(Duration::from_secs(5), second.wait())
            .await
            .unwrap();
        assert!(!registry.has_immediate_email("session"));
        drop(guard);
        let guard = tokio::time::timeout(Duration::from_secs(5), normal.wait())
            .await
            .unwrap();
        drop(guard);
        assert!(!registry.is_busy("session"));
    }

    #[test]
    fn done_dedup_distinguishes_new_followup_from_retry() {
        let sent = DoneSentRecord {
            task_id: "T103".into(),
            subject: "DONE".into(),
            sent_at: "now".into(),
            via: "test".into(),
            message_id: None,
            dispatch_email_id: Some("first-email".into()),
        };
        assert!(done_marker_covers_dispatch(&sent, Some("first-email")));
        assert!(!done_marker_covers_dispatch(&sent, Some("followup-email")));
        assert!(done_marker_covers_dispatch(&sent, None));
    }

    #[test]
    fn takeover_and_fallback_keep_original_report_assignment() {
        let mut task = paused_record().paused_state.unwrap().task;
        task.return_files = Some(crate::models::ReturnFilesSpec::Explicit(vec!["report-gpt.md".into(), "report-gemini.md".into()]));
        let original = task.steps[0].clone();
        let mut takeover = original.clone();
        takeover.agent = AgentKind::Gemini;
        bind_step_report_paths(&task, &original, &mut takeover.instruction);
        assert_eq!(crate::artifact_acceptance::report_paths_for_step(&task, &takeover), vec!["report-gpt.md"]);
        assert_eq!(crate::artifact_acceptance::report_paths_for_step(&task, &task.steps[1]), vec!["report-gemini.md"]);
    }

    #[test]
    fn resume_preserves_completed_work_but_requires_fresh_review() {
        let mut outputs = paused_record().paused_state.unwrap().completed_outputs;
        assert!(!resume_step_required(&mut outputs, 2, false));
        assert_eq!(outputs.len(), 1);
        outputs.push(CompletedStepOutput { step_index:3, agent:AgentKind::Gpt,
            output:"旧审查通过".into(), is_review_step:true });
        assert!(resume_step_required(&mut outputs, 3, true));
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].step_index, 2);
        assert!(resume_step_required(&mut outputs, 1, false));
    }
}

pub const PREEMPTED_SESSION_NOTICE: &str =
    "上一步被新消息打断，已完成步骤、磁盘文件和会话上下文保留，待后续消息完成后继续";
static MSG_SEQ: AtomicU64 = AtomicU64::new(1);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static ATT_SEQ: AtomicU64 = AtomicU64::new(1);
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(1);
static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static APPROVAL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct SessionSlot {
    busy: bool,
    /// Single urgent slot for the latest local user message preempting the currently running step (never a queue).
    urgent_waiter: Option<tokio::sync::oneshot::Sender<()>>,
    urgent_email_waiters: VecDeque<tokio::sync::oneshot::Sender<()>>,
    /// FIFO queue for email DISPATCH tasks and paused-task takeovers.
    fifo_waiters: VecDeque<tokio::sync::oneshot::Sender<()>>,
}

/// Exclusive execution guard for one session. Dropping it automatically hands off the slot
/// to an urgent preempting local message first, or otherwise the next FIFO email waiter.
pub struct SessionExecGuard {
    registry: Arc<SessionExecRegistry>,
    session_id: String,
}

impl Drop for SessionExecGuard {
    fn drop(&mut self) {
        self.registry.release(&self.session_id);
    }
}

/// Execution slot ticket returned when a session is currently busy.
/// - For FIFO email/takeover callers, `wait().await` yields the `SessionExecGuard` strictly in enqueue order.
/// - For urgent local message preemption, `wait_or_superseded().await` returns `None` if an even newer
///   local message superseded this one before the previous step finished terminating.
pub struct SessionExecWaiter {
    registry: Arc<SessionExecRegistry>,
    session_id: String,
    rx: tokio::sync::oneshot::Receiver<()>,
    acquired: bool,
}

impl SessionExecWaiter {
    pub async fn wait(mut self) -> SessionExecGuard {
        let _ = (&mut self.rx).await;
        self.acquired = true;
        SessionExecGuard {
            registry: self.registry.clone(),
            session_id: self.session_id.clone(),
        }
    }

    pub async fn wait_or_superseded(mut self) -> Option<SessionExecGuard> {
        match (&mut self.rx).await {
            Ok(()) => {
                self.acquired = true;
                Some(SessionExecGuard {
                    registry: self.registry.clone(),
                    session_id: self.session_id.clone(),
                })
            }
            Err(_) => None,
        }
    }
}

impl Drop for SessionExecWaiter {
    fn drop(&mut self) {
        if !self.acquired {
            self.rx.close();
            if self.rx.try_recv().is_ok() {
                // Baton was already passed to us right before drop; release so the next waiter isn't starved.
                self.registry.release(&self.session_id);
            }
        }
    }
}

pub enum SessionAcquireResult {
    Immediate(SessionExecGuard),
    Queued(SessionExecWaiter),
}

/// Per-session execution lock registry:
/// - Email DISPATCH & paused-task takeovers use `enqueue` (strict FIFO queue).
/// - Local chat messages use `acquire_urgent` (preempts running step and jumps straight to the front;
///   rapid consecutive local messages replace the single urgent slot so only the latest executes).
#[derive(Default)]
pub struct SessionExecRegistry {
    slots: Mutex<HashMap<String, SessionSlot>>,
}

impl SessionExecRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically acquire exclusive execution slot for `session_id` without blocking.
    /// Returns `None` if a task/step is currently running or waiting in this session.
    pub fn try_acquire(self: &Arc<Self>, session_id: &str) -> Option<SessionExecGuard> {
        let mut map = self.slots.lock().unwrap();
        let slot = map.entry(session_id.to_string()).or_default();
        if !slot.busy && slot.urgent_waiter.is_none() && slot.urgent_email_waiters.is_empty() && slot.fifo_waiters.is_empty() {
            slot.busy = true;
            Some(SessionExecGuard {
                registry: self.clone(),
                session_id: session_id.to_string(),
            })
        } else {
            None
        }
    }

    /// Synchronously acquire immediately if idle, or enqueue a FIFO waiter at the tail (used by email DISPATCH / takeover).
    pub fn enqueue(self: &Arc<Self>, session_id: &str) -> SessionAcquireResult {
        let mut map = self.slots.lock().unwrap();
        let slot = map.entry(session_id.to_string()).or_default();
        if !slot.busy && slot.urgent_waiter.is_none() && slot.urgent_email_waiters.is_empty() && slot.fifo_waiters.is_empty() {
            slot.busy = true;
            SessionAcquireResult::Immediate(SessionExecGuard {
                registry: self.clone(),
                session_id: session_id.to_string(),
            })
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            slot.fifo_waiters.push_back(tx);
            SessionAcquireResult::Queued(SessionExecWaiter {
                registry: self.clone(),
                session_id: session_id.to_string(),
                rx,
                acquired: false,
            })
        }
    }

    /// Acquire immediately if idle, or install in the single urgent slot ahead of any FIFO email waiters
    /// (used ONLY by local user chat messages that preempt the currently running step).
    /// Replacing any previous urgent waiter drops it immediately so rapid consecutive messages never queue.
    pub fn acquire_urgent(self: &Arc<Self>, session_id: &str) -> SessionAcquireResult {
        let mut map = self.slots.lock().unwrap();
        let slot = map.entry(session_id.to_string()).or_default();
        if !slot.busy && slot.urgent_waiter.is_none() && slot.urgent_email_waiters.is_empty() && slot.fifo_waiters.is_empty() {
            slot.busy = true;
            SessionAcquireResult::Immediate(SessionExecGuard {
                registry: self.clone(),
                session_id: session_id.to_string(),
            })
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let superseded = slot.urgent_waiter.replace(tx);
            drop(superseded);
            SessionAcquireResult::Queued(SessionExecWaiter {
                registry: self.clone(),
                session_id: session_id.to_string(),
                rx,
                acquired: false,
            })
        }
    }

    pub fn enqueue_immediate(self: &Arc<Self>, session_id: &str) -> SessionAcquireResult {
        let mut map = self.slots.lock().unwrap();
        let slot = map.entry(session_id.to_string()).or_default();
        if !slot.busy {
            slot.busy = true;
            SessionAcquireResult::Immediate(SessionExecGuard { registry: self.clone(), session_id: session_id.into() })
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            slot.urgent_email_waiters.push_back(tx);
            SessionAcquireResult::Queued(SessionExecWaiter { registry: self.clone(), session_id: session_id.into(), rx, acquired: false })
        }
    }

    /// Wait in FIFO order until `session_id` becomes idle, then acquire its exclusive execution slot.
    pub async fn acquire_queued(self: &Arc<Self>, session_id: &str) -> SessionExecGuard {
        match self.enqueue(session_id) {
            SessionAcquireResult::Immediate(g) => g,
            SessionAcquireResult::Queued(w) => w.wait().await,
        }
    }

    fn release(&self, session_id: &str) {
        let mut map = self.slots.lock().unwrap();
        if let Some(slot) = map.get_mut(session_id) {
            if let Some(tx) = slot.urgent_waiter.take() {
                if tx.send(()).is_ok() {
                    // Handed off directly to the urgent preempting local message; keep `busy = true`.
                    return;
                }
            }
            while let Some(tx) = slot.urgent_email_waiters.pop_front().or_else(|| slot.fifo_waiters.pop_front()) {
                if tx.send(()).is_ok() {
                    // Handed off directly to the next FIFO email waiter; keep `busy = true`.
                    return;
                }
            }
            slot.busy = false;
        }
    }

    pub fn is_busy(&self, session_id: &str) -> bool {
        let map = self.slots.lock().unwrap();
        map.get(session_id).map(|s| s.busy).unwrap_or(false)
    }

    fn has_immediate_email(&self, session_id: &str) -> bool {
        self.slots.lock().unwrap().get(session_id)
            .is_some_and(|slot| slot.urgent_email_waiters.iter().any(|tx| !tx.is_closed()))
    }

    /// Number of FIFO-queued email/takeover tasks waiting behind the current step.
    /// Urgent preempting local messages are NOT counted as queued.
    pub fn queued_count(&self, session_id: &str) -> usize {
        let map = self.slots.lock().unwrap();
        map.get(session_id)
            .map(|s| s.fifo_waiters.iter().chain(&s.urgent_email_waiters).filter(|tx| !tx.is_closed()).count())
            .unwrap_or(0)
    }

    pub fn remove_if_idle(&self, session_id: &str) {
        let mut map = self.slots.lock().unwrap();
        if let Some(slot) = map.get(session_id) {
            if !slot.busy && slot.urgent_waiter.is_none() && slot.urgent_email_waiters.is_empty() && slot.fifo_waiters.is_empty() {
                map.remove(session_id);
            }
        }
    }
}

#[derive(Clone)]
pub struct ActiveCancelEntry {
    pub run_key: String,
    pub task_id: String,
    pub step_index: usize,
    pub agent_label: String,
    pub token: StepCancelToken,
}

/// Snapshot of an email DISPATCH task that was preempted mid-step by a local user message.
/// Held in memory so it automatically resumes (re-running the interrupted step with the new message in context)
/// right after the preempting local message completes.
#[derive(Clone)]
pub struct SuspendedEmailTask {
    pub task: DispatchTask,
    pub session_id: String,
    pub session_title: String,
    pub allowed_agents: Vec<AgentKind>,
    pub muse_msg_id: String,
    pub project_note: Option<String>,
    pub resume_step_pos: usize,
    pub completed_outputs: Vec<CompletedStepOutput>,
    pub notes: Vec<String>,
    pub collected_events: Vec<ProcessEvent>,
    pub review_step_indices: Vec<usize>,
}

#[cfg_attr(test, derive(Default))]
pub struct SharedInner {
    pub(crate) mobile_queue: Vec<Waiting>,
    local_number: u32,
    pub config: AppConfig,
    pub persisted: PersistedState,
    pub poller_status: String,
    pub last_poll_at: Option<String>,
    pub active_sends: HashSet<String>,
    pub capabilities: Vec<AgentCapability>,
    /// Runtime count of running tasks per session_id
    pub session_running_counts: HashMap<String, usize>,
    // Appends change the message count. Edits can occur within the same timestamp.
    message_edits: HashMap<String, u64>,
    /// Active cancellable steps per session_id (used by manual interrupt button & local message preemption)
    pub active_cancels: HashMap<String, Vec<ActiveCancelEntry>>,
    /// Monotonic generation counter per session incremented on every local message send (ensures only latest executes)
    pub latest_local_gen: HashMap<String, u64>,
    /// Email DISPATCH task suspended by a local user message, awaiting automatic resume once local chat finishes
    pub suspended_email_tasks: HashMap<String, Vec<SuspendedEmailTask>>,
    pub yield_after_step: HashMap<String, usize>,
    /// Leases preventing two concurrent tasks in the same session from resuming the same native CLI session simultaneously
    pub active_native_sessions: HashSet<(String, AgentKind)>,
    /// Active in-memory live step runs (shown while executing; removed upon completion).
    pub live_runs: Vec<LiveStepRun>,
    /// Pending interactive approval waiters keyed by request_id.
    pub pending_approvals: HashMap<String, tokio::sync::oneshot::Sender<bool>>,
    /// In-memory-only IDs of DISPATCH emails that failed parsing in this run.
    /// Kept out of persisted `processed_email_ids` so failed emails are never permanently swallowed across restarts,
    /// while preventing 30s polling spam during the same run.
    pub reported_failed_email_ids: HashSet<String>,
    suppressed_technical_email_ids:HashSet<String>,
    blocked_mails: Vec<correspondence::BlockedMail>,
    in_flight_email_ids:HashSet<String>,
    pending_mail:Vec<correspondence::Pending>,
    pub(crate) ephemeral_mail_notices:Vec<crate::models::MailNotice>,
    pending_suspended_recovery:HashSet<String>,
}

#[derive(Clone)]
pub struct AppController {
    #[cfg(windows)]
    task_writer: Result<Arc<std::fs::File>, String>,
    pub inner: Arc<Mutex<SharedInner>>,
    pub session_locks: Arc<SessionExecRegistry>,
    pub notify_poll: Arc<Notify>,
    notify_quota: Arc<Notify>,
    quota_online: Arc<Notify>,
    // Keep full lifecycle events ordered with progress deltas without holding inner during IPC.
    live_delivery: Arc<Mutex<()>>,
    pub app_handle: AppHandle,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LiveProgress {
    Elapsed(u64),
    Event(ProcessEvent),
}

impl LiveProgress {
    fn apply(&self, run: &mut LiveStepRun) {
        match self {
            Self::Elapsed(seconds) => run.elapsed_secs = *seconds,
            Self::Event(event) => {
                if let Some(existing) = run.events.iter_mut().find(|e| e.id == event.id) {
                    *existing = event.clone();
                } else {
                    run.events.push(event.clone());
                }
            }
        }
    }
}

struct StepFailure {
    quota_wait: Option<quota::QuotaWait>,
    agent: AgentKind,
    error: String,
    process_events: Vec<ProcessEvent>,
    duration_secs: Option<u64>,
    interrupted: bool,
    preempted: bool,
}

enum PipelineOutcome {
    Completed {
        outputs: Vec<CompletedStepOutput>,
        notes: Vec<String>,
        all_events: Vec<ProcessEvent>,
    },
    Paused {
        failed_step_pos: usize,
        fail: StepFailure,
        completed_outputs: Vec<CompletedStepOutput>,
        notes: Vec<String>,
        all_events: Vec<ProcessEvent>,
    },
    Interrupted {
        interrupted_step_index: usize,
        interrupted_agent: AgentKind,
        completed_outputs: Vec<CompletedStepOutput>,
        notes: Vec<String>,
    },
    PreemptedForAutoResume {
        resume_step_pos: usize,
        completed_outputs: Vec<CompletedStepOutput>,
        notes: Vec<String>,
        all_events: Vec<ProcessEvent>,
    },
}

/// RAII guard that removes an `ActiveCancelEntry` when a step exits.
struct CancelEntryGuard {
    inner: Arc<Mutex<SharedInner>>,
    session_id: String,
    run_key: String,
}

impl Drop for CancelEntryGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(list) = guard.active_cancels.get_mut(&self.session_id) {
                list.retain(|e| e.run_key != self.run_key);
                if list.is_empty() {
                    guard.active_cancels.remove(&self.session_id);
                }
            }
        }
    }
}

/// RAII guard that decrements `session_running_counts` when a task finishes (even on early return/panic).
struct SessionRunningGuard {
    controller: AppController,
    session_id: String,
}

impl SessionRunningGuard {
    fn acquire(controller: AppController, session_id: String) -> Self {
        {
            let mut guard = controller.inner.lock().unwrap();
            *guard
                .session_running_counts
                .entry(session_id.clone())
                .or_insert(0) += 1;
        }
        controller.emit_snapshot();
        Self {
            controller,
            session_id,
        }
    }
}

impl Drop for SessionRunningGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.controller.inner.lock().unwrap();
            if let Some(cnt) = guard.session_running_counts.get_mut(&self.session_id) {
                if *cnt > 1 {
                    *cnt -= 1;
                } else {
                    guard.session_running_counts.remove(&self.session_id);
                }
            }
        }
        self.controller.emit_snapshot();
    }
}

/// RAII guard for exclusive access to one `(session_id, agent)` native CLI session resume slot.
struct NativeSessionLease {
    inner: Arc<Mutex<SharedInner>>,
    key: (String, AgentKind),
}

impl Drop for NativeSessionLease {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.active_native_sessions.remove(&self.key);
        }
    }
}

/// RAII guard that removes a `LiveStepRun` (and cleans up any dangling approval waiter) on exit.
struct LiveRunGuard {
    controller: AppController,
    run_id: String,
}

impl Drop for LiveRunGuard {
    fn drop(&mut self) {
        let removed_req = {
            if let Ok(mut guard) = self.controller.inner.lock() {
                let req_id = guard
                    .live_runs
                    .iter()
                    .find(|r| r.run_id == self.run_id)
                    .and_then(|r| r.pending_approval.as_ref().map(|p| p.request_id.clone()));
                guard.live_runs.retain(|r| r.run_id != self.run_id);
                if let Some(ref rid) = req_id {
                    guard.pending_approvals.remove(rid);
                }
                req_id.is_some()
            } else {
                false
            }
        };
        let _ = removed_req;
        self.controller.emit_live_runs();
    }
}

impl AppController {
    pub(crate) fn require_task_writer(&self) -> Result<(), String> {
        #[cfg(windows)]
        self.task_writer.as_ref().map_err(Clone::clone)?;
        Ok(())
    }

    pub fn new(app_handle: AppHandle) -> Self {
        #[cfg(windows)]
        let task_writer = config::task_writer(&config::state_path()).map(Arc::new);
        let config = config::load_config();
        let persisted = config::load_state();
        let initial_status = if config.gmail_account.trim().is_empty()
            || config.gmail_app_password.trim().is_empty()
        {
            "未配置 Gmail 账号或应用专用密码，等待设置".to_string()
        } else {
            format!(
                "监听中（每 {} 秒轮询 {}）",
                config.poll_interval_secs,
                config.gmail_account.trim()
            )
        };

        #[cfg(windows)]
        let initial_status = task_writer.as_ref().err().cloned().unwrap_or(initial_status);
        Self {
            #[cfg(windows)]
            task_writer,
            inner: Arc::new(Mutex::new(SharedInner {
                mobile_queue: Vec::new(),
                local_number: 0,
                config,
                persisted,
                poller_status: initial_status,
                last_poll_at: None,
                active_sends: HashSet::new(),
                capabilities: capabilities::default_capabilities(),
                session_running_counts: HashMap::new(),
                message_edits: HashMap::new(),
                active_cancels: HashMap::new(),
                latest_local_gen: HashMap::new(),
                suspended_email_tasks: HashMap::new(),
                yield_after_step: HashMap::new(),
                active_native_sessions: HashSet::new(),
                live_runs: Vec::new(),
                pending_approvals: HashMap::new(),
                reported_failed_email_ids: HashSet::new(),
                suppressed_technical_email_ids:HashSet::new(),blocked_mails:vec![],in_flight_email_ids:HashSet::new(),pending_mail:vec![],ephemeral_mail_notices:vec![],pending_suspended_recovery:HashSet::new(),
            })),
            session_locks: Arc::new(SessionExecRegistry::new()),
            notify_poll: Arc::new(Notify::new()),
            notify_quota: Arc::new(Notify::new()),
            quota_online: Arc::new(Notify::new()),
            live_delivery: Arc::new(Mutex::new(())),
            app_handle,
        }
    }

    /// Query live model & effort capabilities once in background on app startup.
    pub fn start_initial_capability_probe(&self) {
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            let _ = controller.refresh_capabilities().await;
        });
    }

    pub async fn refresh_capabilities(&self) -> Vec<AgentCapability> {
        let config = {
            let guard = self.inner.lock().unwrap();
            guard.config.clone()
        };
        let caps = capabilities::query_all_capabilities(&config).await;
        {
            let mut guard = self.inner.lock().unwrap();
            guard.capabilities = caps.clone();
        }
        caps
    }

    pub async fn get_model_settings(&self, refresh: bool) -> ModelSettingsPayload {
        let caps = if refresh {
            self.refresh_capabilities().await
        } else {
            let guard = self.inner.lock().unwrap();
            guard.capabilities.clone()
        };
        let roles = router::reload_roles_config();
        let roles_file_path = router::resolve_roles_json_path().display().to_string();
        ModelSettingsPayload {
            revision: router::settings_revision(&roles),
            capabilities: caps,
            semantic_router: router::normalize_semantic_router_config(&roles.semantic_router),
            watchdog_enabled: roles.watchdog_enabled,
            llm_parser_fallback_enabled: roles.llm_parser_fallback_enabled,
            selections: router::selections(roles),
            roles_file_path,
        }
    }

    pub fn save_model_settings(
        &self,
        revision: &str,
        selections: HashMap<String, AgentModelSelection>,
        semantic_router: Option<SemanticRouterConfig>,
        watchdog_enabled: Option<bool>,
        llm_parser_fallback_enabled: Option<bool>,
    ) -> Result<SaveModelResult, String> {
        let roles = router::save_model_and_router_settings(
            &selections,
            semantic_router.as_ref(),
            watchdog_enabled,
            llm_parser_fallback_enabled,
            revision,
        )?;

        let caps = {
            let guard = self.inner.lock().unwrap();
            guard.capabilities.clone()
        };

        let mut warnings = Vec::new();
        for cap in &caps {
            if let Some(sel) = selections.get(&cap.name) {
                let trimmed = sel.model.trim();
                if !trimmed.is_empty() && !cap.models.iter().any(|m| m == trimmed) {
                    warnings.push(format!(
                        "{} 的 \"{}\" 未在查询到的列表中，请确认模型名正确",
                        cap.name, trimmed
                    ));
                }
            }
        }
        if let Some(ref sr) = semantic_router {
            let sr_model = sr.model.trim();
            if !sr_model.is_empty() {
                if let Some(cap) = caps.iter().find(|c| c.name.eq_ignore_ascii_case(&sr.agent)) {
                    if !cap.models.iter().any(|m| m == sr_model) {
                        warnings.push(format!(
                            "路由模型（{}）的 \"{}\" 未在查询到的列表中，请确认模型名正确",
                            cap.name, sr_model
                        ));
                    }
                }
            }
        }

        let roles_file_path = router::resolve_roles_json_path().display().to_string();
        Ok(SaveModelResult {
            payload: ModelSettingsPayload {
                revision: router::settings_revision(&roles),
                capabilities: caps,
                semantic_router: router::normalize_semantic_router_config(&roles.semantic_router),
                watchdog_enabled: roles.watchdog_enabled,
                llm_parser_fallback_enabled: roles.llm_parser_fallback_enabled,
                selections: router::selections(roles),
                roles_file_path,
            },
            warnings,
        })
    }

    pub fn initial_snapshot(&self) -> AppSnapshot {
        self.build_snapshot(true)
    }

    pub fn snapshot(&self) -> AppSnapshot {
        self.build_snapshot(false)
    }

    fn build_snapshot(&self, include_live: bool) -> AppSnapshot {
        let guard = self.inner.lock().unwrap();
        Self::state_snapshot(&guard, include_live, |id| self.session_locks.queued_count(id))
    }

    pub(crate) fn state_snapshot(guard: &SharedInner, include_live: bool, queued: impl Fn(&str) -> usize) -> AppSnapshot {
        let db = guard.notice_view();
        let mut sessions: Vec<_> = db.sessions.iter().map(|s| {
            SessionSummary::new(
                s,
                guard.session_running_counts.get(&s.id).copied().unwrap_or(0),
                queued(&s.id),
                guard.message_edits.get(&s.id).copied().unwrap_or(0),
            )
        }).collect();
        // Sort newest-updated session first
        sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        AppSnapshot {
            tasks: guard.persisted.tasks.iter().filter(|r| r.status == TaskStatus::Paused).filter_map(|r| {
                let sid = r.session_id.as_ref()?;
                let session = guard.persisted.sessions.iter().find(|s| &s.id == sid)?;
                PausedTaskSummary::from_record(r, session)
            }).collect(),
            sessions,
            projects: guard.persisted.projects.clone(),
            live_runs: if include_live { guard.live_runs.clone() } else { Vec::new() },
            poller_status: guard.ephemeral_mail_notices.last().map(|n|format!("写盘失败，{}",n.summary)).unwrap_or_else(||guard.poller_status.clone()),
            last_poll_at: guard.last_poll_at.clone(),
            config: guard.config.clone(),
        }
    }

    pub fn emit_live_runs(&self) {
        let _delivery = self.live_delivery.lock().unwrap();
        let runs = {
            let guard = self.inner.lock().unwrap();
            guard.live_runs.clone()
        };
        let _ = self.app_handle.emit("harness:live-runs-changed", runs);
    }

    fn emit_progress(&self, run_id: &str, progress: LiveProgress) {
        let _delivery = self.live_delivery.lock().unwrap();
        {
            let mut guard = self.inner.lock().unwrap();
            let Some(run) = guard.live_runs.iter_mut().find(|r| r.run_id == run_id) else {
                return;
            };
            progress.apply(run);
        }
        let _ = self.app_handle.emit("harness:live-progress", (run_id, progress));
    }

    pub fn add_project(
        &self,
        raw_path: String,
        raw_name: Option<String>,
    ) -> Result<AppSnapshot, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            add_project_in_state(&mut guard.persisted, raw_path, raw_name)?;
            config::save_state(&guard.persisted)?;
        }
        self.emit_snapshot();
        Ok(self.snapshot())
    }

    pub fn rename_project(
        &self,
        project_id: &str,
        raw_name: String,
    ) -> Result<AppSnapshot, String> {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return Err("项目名称不能为空".to_string());
        }
        {
            let mut guard = self.inner.lock().unwrap();
            let proj = guard
                .persisted
                .projects
                .iter_mut()
                .find(|p| p.id == project_id)
                .ok_or_else(|| "未找到指定项目".to_string())?;
            proj.name = trimmed.to_string();
            config::save_state(&guard.persisted)?;
        }
        self.emit_snapshot();
        Ok(self.snapshot())
    }

    /// Delete a project record ONLY. Never deletes any folder or file on disk.
    /// Sessions belonging to this project are preserved and moved back to the uncategorized session list.
    pub fn delete_project(&self, project_id: &str) -> Result<AppSnapshot, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            delete_project_in_state(&mut guard.persisted, project_id)?;
            config::save_state(&guard.persisted)?;
        }
        self.emit_snapshot();
        Ok(self.snapshot())
    }

    pub fn set_session_project(
        &self,
        session_id: &str,
        project_id: Option<String>,
    ) -> Result<AppSnapshot, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            set_session_project_in_state(&mut guard.persisted, session_id, project_id)?;
            config::save_state(&guard.persisted)?;
        }
        self.emit_snapshot();
        Ok(self.snapshot())
    }

    pub fn respond_approval(&self, request_id: &str, approved: bool) -> Result<(), String> {
        let tx = {
            let mut guard = self.inner.lock().unwrap();
            for run in &mut guard.live_runs {
                if run
                    .pending_approval
                    .as_ref()
                    .map(|p| p.request_id == request_id)
                    .unwrap_or(false)
                {
                    run.pending_approval = None;
                }
            }
            guard.pending_approvals.remove(request_id)
        };
        self.emit_live_runs();
        if let Some(sender) = tx {
            let _ = sender.send(approved);
            Ok(())
        } else {
            Err("该审批请求已过期或已处理".to_string())
        }
    }

    pub fn resolve_session_workdir(&self, session_id: &str) -> PathBuf {
        let guard = self.inner.lock().unwrap();
        resolve_session_workdir_in_state(&guard.persisted, session_id)
    }

    pub fn is_session_bound_to_project(&self, session_id: &str) -> bool {
        let guard = self.inner.lock().unwrap();
        if let Some(sess) = guard.persisted.sessions.iter().find(|s| s.id == session_id) {
            if let Some(ref pid) = sess.project_id {
                if let Some(proj) = guard.persisted.projects.iter().find(|p| p.id == *pid) {
                    return Path::new(&proj.path).is_dir();
                }
            }
        }
        false
    }

    pub fn delete_session(&self, session_id: &str) -> Result<AppSnapshot, String> {
        let existed = {
            let mut guard = self.inner.lock().unwrap();
            let mut db = guard.persisted.clone();
            let removed = db.sessions.iter().any(|s| s.id == session_id)
                || guard.ephemeral_mail_notices.iter().any(|n| n.session_id == session_id);
            if removed {
                db.sessions.retain(|s|s.id != session_id);
                db.mail_notices.retain(|n|n.session_id!=session_id);
                for record in &mut db.tasks {
                    if record.session_id.as_deref() == Some(session_id) {
                        quota::stop(record, quota::Stop::Cancel);
                    }
                }
                config::save_state(&db)?;
                guard.persisted = db;
                guard.message_edits.remove(session_id);
                guard.ephemeral_mail_notices.retain(|n| n.session_id!=session_id);
                guard.suspended_email_tasks.remove(session_id);
            }
            removed
        };

        if !existed {
            return Err("未找到指定会话".to_string());
        }

        let att_dir = config::session_attachments_dir(session_id);
        if att_dir.exists() {
            let _ = fs::remove_dir_all(&att_dir);
        }
        self.session_locks.remove_if_idle(session_id);

        self.emit_snapshot();
        Ok(self.snapshot())
    }

    pub fn append_session_message(
        &self,
        session_id: &str,
        sender: ChatSender,
        content: String,
        task_id: Option<String>,
        attachments: Vec<Attachment>,
        is_status: bool,
    ) -> String {
        self.append_session_message_with_process(
            session_id,
            sender,
            content,
            task_id,
            attachments,
            is_status,
            Vec::new(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_session_message_with_process(
        &self,
        session_id: &str,
        sender: ChatSender,
        content: String,
        task_id: Option<String>,
        attachments: Vec<Attachment>,
        is_status: bool,
        process_events: Vec<ProcessEvent>,
        process_duration_secs: Option<u64>,
    ) -> String {
        self.append_indexed_message(session_id, sender, content, task_id, attachments, is_status,
            process_events, process_duration_secs, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_indexed_message(
        &self,
        session_id: &str,
        sender: ChatSender,
        content: String,
        task_id: Option<String>,
        attachments: Vec<Attachment>,
        is_status: bool,
        process_events: Vec<ProcessEvent>,
        process_duration_secs: Option<u64>,
        result: Option<(&DispatchTask, &TaskStep, Option<&str>)>,
    ) -> String {
        let id = next_message_id();
        let ts = now_str();
        let msg = ChatMessage {
            id: id.clone(),
            sender,
            content,
            timestamp: ts.clone(),
            task_id,
            attachments,
            is_status,
            process_events,
            process_duration_secs,
            is_queued: false,
        };
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(session) = guard
                .persisted
                .sessions
                .iter_mut()
                .find(|s| s.id == session_id)
            {
                session.messages.push(msg);
                session.updated_at = ts;
                // Persist a successful reply and its index in the same state replacement.
                if let Some((task, step, confirmed)) = result {
                    if let Some(rec) = guard.persisted.tasks.iter_mut().find(|r| r.task_id == task.task_id) {
                        Batch::index(rec, task, session_id, step, &id, confirmed);
                    }
                }
                let _ = config::save_state(&guard.persisted);
            }
        }
        self.emit_snapshot();
        id
    }

    pub fn append_session_message_queued(
        &self,
        session_id: &str,
        sender: ChatSender,
        content: String,
        task_id: Option<String>,
        attachments: Vec<Attachment>,
        is_status: bool,
        is_queued: bool,
    ) -> String {
        let id = next_message_id();
        let ts = now_str();
        let msg = ChatMessage {
            id: id.clone(),
            sender,
            content,
            timestamp: ts.clone(),
            task_id,
            attachments,
            is_status,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued,
        };
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(session) = guard
                .persisted
                .sessions
                .iter_mut()
                .find(|s| s.id == session_id)
            {
                session.messages.push(msg);
                session.updated_at = ts;
                let _ = config::save_state(&guard.persisted);
            }
        }
        self.emit_snapshot();
        id
    }

    pub fn set_message_queued(&self, session_id: &str, msg_id: &str, is_queued: bool) {
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(session) = guard
                .persisted
                .sessions
                .iter_mut()
                .find(|s| s.id == session_id)
            {
                if let Some(m) = session.messages.iter_mut().find(|m| m.id == msg_id) {
                    m.is_queued = is_queued;
                    *guard.message_edits.entry(session_id.to_owned()).or_default() += 1;
                }
                let _ = config::save_state(&guard.persisted);
            }
        }
        self.emit_snapshot();
    }

    fn register_cancel_token(
        &self,
        session_id: &str,
        run_key: String,
        task_id: String,
        step_index: usize,
        agent_label: String,
        token: StepCancelToken,
        local_gen: Option<u64>,
    ) -> CancelEntryGuard {
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(expected_gen) = local_gen {
                let latest = guard.latest_local_gen.get(session_id).copied().unwrap_or(0);
                if latest != expected_gen {
                    token.preempt();
                }
            }
            guard
                .active_cancels
                .entry(session_id.to_string())
                .or_default()
                .push(ActiveCancelEntry {
                    run_key: run_key.clone(),
                    task_id,
                    step_index,
                    agent_label,
                    token,
                });
        }
        CancelEntryGuard {
            inner: self.inner.clone(),
            session_id: session_id.to_string(),
            run_key,
        }
    }

    /// Atomically increment the per-session local generation counter and preempt all currently active step(s).
    /// Returns the newly assigned local generation number.
    fn preempt_session_for_local_message(&self, session_id: &str) -> u64 {
        let mut guard = self.inner.lock().unwrap();
        let entry = guard
            .latest_local_gen
            .entry(session_id.to_string())
            .or_insert(0);
        *entry += 1;
        let new_gen = *entry;
        if let Some(cancels) = guard.active_cancels.get(session_id) {
            for c in cancels {
                c.token.preempt();
            }
        }
        new_gen
    }

    fn is_latest_local_gen(&self, session_id: &str, gen: u64) -> bool {
        let guard = self.inner.lock().unwrap();
        guard.latest_local_gen.get(session_id).copied() == Some(gen)
    }

    fn save_suspended_email_task(&self, session_id: &str, suspended: SuspendedEmailTask) {
        let mut guard = self.inner.lock().unwrap();
        guard
            .suspended_email_tasks
            .entry(session_id.to_string()).or_default().push(suspended);
    }

    /// Manually interrupt the currently running step(s) in `session_id` without clearing queued email tasks.
    pub fn interrupt_session(&self, session_id: &str) -> Result<AppSnapshot, String> {
        let entries = {
            let guard = self.inner.lock().unwrap();
            guard
                .active_cancels
                .get(session_id)
                .cloned()
                .unwrap_or_default()
        };
        if entries.is_empty() {
            return Err("当前会话没有正在运行的步骤".to_string());
        }
        for entry in &entries {
            entry.token.cancel();
        }
        Ok(self.snapshot())
    }

    fn find_latest_paused_task_for_session(&self, session_id: &str) -> Option<(String, PausedTaskState, String)> {
        let guard = self.inner.lock().unwrap();
        let session = guard.persisted.sessions.iter().find(|s| s.id == session_id)?;
        guard
            .persisted
            .tasks
            .iter()
            .find(|t| {
                t.status == TaskStatus::Paused
                    && t.session_id.as_deref() == Some(session_id)
                    && t.paused_state.is_some()
            })
            .and_then(|t| t.paused_state.clone().map(|ps| (t.task_id.clone(), ps, mobile::revision(t, session))))
    }

    /// Explicitly take over a paused task via UI button (with chosen agent and optional model/effort override).
    pub fn takeover_paused_task(
        &self,
        session_id: String,
        task_id: String,
        mut target: PauseTarget,
        agent: AgentKind,
        model_override: Option<String>,
        effort_override: Option<String>,
        extra_instruction: Option<String>,
    ) -> Result<AppSnapshot, String> {
        if agent == AgentKind::DeepSeek { return Err("DeepSeek 在线调用已停用".into()); }
        let allowed_agents = {
            let guard = self.inner.lock().unwrap();
            let sess = guard
                .persisted
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .ok_or_else(|| "当前会话不存在".to_string())?;
            let allowed = mobile::session_participants(sess);
            if !allowed.contains(&agent) {
                return Err(format!("{} 未准入当前会话，无法接手", agent.display_name()));
            }
            let record = guard.persisted.tasks.iter().find(|r| r.task_id == task_id)
                .ok_or("暂停任务已变化，请刷新后重新确认")?;
            mobile::check_target(record, sess, &target)?;
            let paused = paused_task_for_takeover(&guard.persisted, &session_id, &task_id)?;
            if paused.task.steps.iter().skip(paused.failed_step_pos + 1).any(|step| !allowed.contains(&step.agent)) {
                return Err("后续步骤包含未准入或已停用的成员，无法接手".into());
            }
            let orig_step = &paused.task.steps[paused.failed_step_pos];
            let (_, chosen_effort) = resolve_takeover_configuration(orig_step, agent,
                model_override.clone(), effort_override.clone(), &guard.capabilities)?;
            crate::parser::validate_ultra_step_subagent_policy(
                orig_step.index,
                chosen_effort.as_deref(),
                orig_step.effort,
                &[
                    &orig_step.instruction,
                    &paused.task.requirements,
                    extra_instruction.as_deref().unwrap_or(""),
                ],
            )?;
            allowed
        };

        target.revision = self.disable_queued_recovery(&session_id, &task_id, target.revision)?;
        let model_clean = model_override
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let effort_clean = effort_override
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let acquire = self.session_locks.enqueue(&session_id);
        let queue_msg_id = match &acquire {
            SessionAcquireResult::Immediate(_) => None,
            SessionAcquireResult::Queued(_) => Some(self.append_session_message(
                &session_id,
                ChatSender::Muse,
                format!(
                    "[{}] 排队等待当前会话空闲后由 {} 接手…",
                    task_id,
                    agent.display_name()
                ),
                Some(task_id.clone()),
                Vec::new(),
                true,
            )),
        };

        let queued = queue_msg_id.as_ref().map(|id| Waiting::track(self, &session_id, id, Some(&task_id), "接手"));
        let controller = self.clone();
        let sid_clone = session_id.clone();
        tauri::async_runtime::spawn(async move {
            let exec_guard = match acquire {
                SessionAcquireResult::Immediate(g) => g,
                SessionAcquireResult::Queued(w) => {
                    let g = w.wait().await;
                    if let Some(ref qid) = queue_msg_id {
                        controller.update_session_message(
                            &sid_clone,
                            qid,
                            format!("[{}] 当前会话已空闲，正在核对接手步骤", task_id),
                        );
                    }
                    g
                }
            };
            drop(queued);
            let _exec_guard = exec_guard;
            let _running_guard =
                SessionRunningGuard::acquire(controller.clone(), sid_clone.clone());
            controller
                .execute_paused_task_takeover(
                    sid_clone,
                    task_id,
                    agent,
                    model_clean,
                    effort_clean,
                    extra_instruction,
                    None,
                    None,
                    allowed_agents,
                    Some(target.revision.clone()),
                    Some(target),
                )
                .await;
        });

        Ok(self.snapshot())
    }

    pub fn update_session_message(&self, session_id: &str, msg_id: &str, new_content: String) {
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(session) = guard
                .persisted
                .sessions
                .iter_mut()
                .find(|s| s.id == session_id)
            {
                if let Some(m) = session.messages.iter_mut().find(|m| m.id == msg_id) {
                    m.content = new_content;
                    *guard.message_edits.entry(session_id.to_owned()).or_default() += 1;
                }
                let _ = config::save_state(&guard.persisted);
            }
        }
        self.emit_snapshot();
    }

    pub fn get_session_messages_snapshot(&self, session_id: &str) -> Vec<ChatMessage> {
        let guard = self.inner.lock().unwrap();
        let db = guard.notice_view();
        db.sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.messages.clone())
            .unwrap_or_default()
    }

    fn get_session_allowed_agents(&self, session_id: &str) -> Vec<AgentKind> {
        let guard = self.inner.lock().unwrap();
        guard
            .persisted
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| normalize_allowed_agents(Some(s.allowed_agents.clone())))
            .unwrap_or_else(AgentKind::all)
    }

    fn get_session_title(&self, session_id: &str) -> String {
        let guard = self.inner.lock().unwrap();
        guard
            .persisted
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| session_id.to_string())
    }

    fn try_acquire_native_lease(
        &self,
        session_id: &str,
        agent: AgentKind,
    ) -> Option<(NativeSessionLease, Option<AgentNativeSession>)> {
        let mut guard = self.inner.lock().unwrap();
        let key = (session_id.to_string(), agent);
        if !guard.active_native_sessions.insert(key.clone()) {
            return None;
        }
        let existing = guard
            .persisted
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.native_sessions.get(agent.key_name()).cloned());
        Some((
            NativeSessionLease {
                inner: self.inner.clone(),
                key,
            },
            existing,
        ))
    }

    fn save_native_session(
        &self,
        session_id: &str,
        agent: AgentKind,
        native_id: String,
        last_synced_msg_id: Option<String>,
    ) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(session) = guard
            .persisted
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
        {
            session.native_sessions.insert(
                agent.key_name().to_string(),
                AgentNativeSession {
                    session_id: native_id,
                    last_synced_message_id: last_synced_msg_id,
                },
            );
            let _ = config::save_state(&guard.persisted);
        }
    }

    fn clear_native_session(&self, session_id: &str, agent: AgentKind, native_id: &str) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap();
        if let Some(session) = guard.persisted.sessions.iter_mut().find(|s| s.id == session_id) {
            if session.native_sessions.get(agent.key_name()).is_some_and(|native| native.session_id == native_id) {
                session.native_sessions.remove(agent.key_name());
                config::save_state(&guard.persisted)?;
            }
        }
        Ok(())
    }

    /// Local chat send: appends into an existing session (or lazily creates one on first message).
    /// When the target session is busy, local messages NEVER queue: they immediately preempt the
    /// currently running step (killing its process tree via `StepCancelToken` + `kill_process_tree`)
    /// and execute immediately in the same session.
    /// If consecutive local messages are sent rapidly, each preempts the previous and only the latest runs.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_user_chat(
        &self,
        session_id: Option<String>,
        new_session_title: Option<String>,
        new_session_allowed_agents: Option<Vec<AgentKind>>,
        new_session_project_id: Option<String>,
        raw_content: String,
        selected_mode: Option<String>,
        uploads: Vec<AttachmentUpload>,
        mut chat_options: Option<mobile::ChatOptions>,
    ) -> Result<SendMessageResult, String> {
        let content = raw_content.trim().to_string();
        if content.is_empty() && uploads.is_empty() {
            return Err("消息内容和附件不能同时为空".to_string());
        }

        // Determine target allowed_agents BEFORE mutating state so invalid agent selection never creates an empty session
        let existing_sid = session_id
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        let allowed_agents: Vec<AgentKind> = if let Some(ref sid) = existing_sid {
            let guard = self.inner.lock().unwrap();
            let sess = guard
                .persisted
                .sessions
                .iter()
                .find(|s| s.id == *sid)
                .ok_or_else(|| "当前会话不存在，请重新选择或新建对话".to_string())?;
            mobile::session_participants(sess)
        } else {
            mobile::chat_roster(new_session_allowed_agents)?
        };

        if allowed_agents.is_empty() && selected_mode.is_some() {
            return Err("本会话没有可用的执行成员，请新建会话".into());
        }
        let mode_owned = selected_mode
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        // Validate explicit picker value upfront (before lazily creating any session)
        let is_auto_mode = match mode_owned.as_deref() {
            Some(m) if m.eq_ignore_ascii_case("auto") => true,
            Some("All") if chat_options.is_some() => false,
            Some(m) => {
                let agent = parse_mode_agent(m).ok_or_else(||format!("未知的派发成员: {m}"))?;
                if agent == AgentKind::DeepSeek { return Err("DeepSeek 在线调用已停用".into()); }
                if !allowed_agents.contains(&agent) {
                    return Err(format!("{} 未准入当前会话", agent.display_name()));
                }
                false
            }
            None => false,
        };
        if let (Some(options), Some(target)) = (&mut chat_options, mode_owned.as_deref()) {
            options.validate(&self.inner.lock().unwrap(), &allowed_agents, target)?;
        }
        let chat_options = chat_options.unwrap_or_default();

        // Validate optional project_id upfront if creating a new session
        let validated_project_id = if existing_sid.is_none() {
            if let Some(pid) = new_session_project_id
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                let guard = self.inner.lock().unwrap();
                if guard.persisted.projects.iter().any(|p| p.id == pid) {
                    Some(pid.to_string())
                } else {
                    return Err("所选项目不存在".to_string());
                }
            } else {
                None
            }
        } else {
            None
        };

        // Ensure or lazily create the session now that validation succeeded
        let target_session_id = if let Some(sid) = existing_sid {
            sid
        } else {
            let (derived_title, mobile_title) = derive_new_session_titles(
                &self.inner.lock().unwrap().config,
                new_session_title.as_deref(),
                &content,
                &uploads,
            );
            self.create_session_record(derived_title, mobile_title, allowed_agents.clone(), validated_project_id)
        };

        // Save uploaded attachments under <data_dir>/attachments/<session_id>/
        let saved_attachments = save_uploaded_attachments(&target_session_id, &uploads)?;

        // Picker == "无" -> plain message only, never dispatch or interrupt
        if mode_owned.is_none() {
            self.append_session_message(
                &target_session_id,
                ChatSender::Me,
                content,
                None,
                saved_attachments,
                false,
            );
            return Ok(SendMessageResult {
                session_id: target_session_id,
                snapshot: self.snapshot(),
            });
        }

        // Persist user message immediately (never marked as queued)
        let user_msg_id = self.append_session_message(
            &target_session_id,
            ChatSender::Me,
            content.clone(),
            None,
            saved_attachments.clone(),
            false,
        );

        // Immediately preempt any running step in this session and claim the urgent execution slot
        // (ahead of any queued email tasks; rapid consecutive local messages replace the single urgent slot).
        let my_gen = self.preempt_session_for_local_message(&target_session_id);
        let acquire = self.session_locks.acquire_urgent(&target_session_id);
        let was_busy = matches!(acquire, SessionAcquireResult::Queued(_));

        if was_busy {
            self.append_session_message(
                &target_session_id,
                ChatSender::Muse,
                PREEMPTED_SESSION_NOTICE.to_string(),
                None,
                Vec::new(),
                false,
            );
        }

        let controller = self.clone();
        let sid_for_run = target_session_id.clone();
        let queued = was_busy.then(|| Waiting::track(self, &target_session_id, &user_msg_id, None, "本地"));
        match acquire {
            SessionAcquireResult::Immediate(exec_guard) => {
                let running_guard =
                    SessionRunningGuard::acquire(self.clone(), target_session_id.clone());
                tauri::async_runtime::spawn(async move {
                    let _exec_guard = exec_guard;
                    let _running_guard = running_guard;
                    controller
                        .run_local_message_and_resume_suspended(
                            sid_for_run,
                            content,
                            mode_owned,
                            is_auto_mode,
                            chat_options,
                            allowed_agents,
                            user_msg_id,
                            saved_attachments,
                            my_gen,
                        )
                        .await;
                });
            }
            SessionAcquireResult::Queued(waiter) => {
                tauri::async_runtime::spawn(async move {
                    let _queued = queued;
                    // Wait only until the preempted step finishes killing its process tree and drops its guard.
                    let Some(exec_guard) = waiter.wait_or_superseded().await else {
                        // A newer local message arrived before the previous step exited; latest wins.
                        return;
                    };
                    if !controller.is_latest_local_gen(&sid_for_run, my_gen) {
                        drop(exec_guard);
                        return;
                    }
                    let _exec_guard = exec_guard;
                    let _running_guard =
                        SessionRunningGuard::acquire(controller.clone(), sid_for_run.clone());
                    controller
                        .run_local_message_and_resume_suspended(
                            sid_for_run,
                            content,
                            mode_owned,
                            is_auto_mode,
                            chat_options,
                            allowed_agents,
                            user_msg_id,
                            saved_attachments,
                            my_gen,
                        )
                        .await;
                });
            }
        }

        Ok(SendMessageResult {
            session_id: target_session_id,
            snapshot: self.snapshot(),
        })
    }

    /// Execute the local user message, and once it finishes (without being superseded by another newer
    /// local message), automatically resume any email DISPATCH task that was suspended by local preemption.
    #[allow(clippy::too_many_arguments)]
    async fn run_local_message_and_resume_suspended(
        &self,
        session_id: String,
        content: String,
        mode_owned: Option<String>,
        is_auto_mode: bool,
        chat_options: mobile::ChatOptions,
        allowed_agents: Vec<AgentKind>,
        user_msg_id: String,
        saved_attachments: Vec<Attachment>,
        local_gen: u64,
    ) {
        Waiting::routing(self, &user_msg_id);
        self.dispatch_and_execute_local_message(
            session_id.clone(),
            content,
            mode_owned,
            is_auto_mode,
            chat_options,
            allowed_agents,
            user_msg_id.clone(),
            saved_attachments,
            local_gen,
        )
        .await;
        Waiting::remove(self, &user_msg_id);

        // If a newer local message preempted us, leave `suspended_email_tasks` intact so the latest
        // local message will auto-resume the email task once IT completes.
        if !self.is_latest_local_gen(&session_id, local_gen) {
            return;
        }

        self.resume_suspended_email_task(&session_id).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_and_execute_local_message(
        &self,
        session_id: String,
        content: String,
        mode_owned: Option<String>,
        is_auto_mode: bool,
        chat_options: mobile::ChatOptions,
        allowed_agents: Vec<AgentKind>,
        user_msg_id: String,
        saved_attachments: Vec<Attachment>,
        local_gen: u64,
    ) {
        if !self.is_latest_local_gen(&session_id, local_gen) {
            return;
        }

        // 1. Check if this local message is taking over a paused task in the same session.
        if let Some((paused_tid, paused_state, revision)) = self.find_latest_paused_task_for_session(&session_id)
        {
            let caps = {
                let guard = self.inner.lock().unwrap();
                guard.capabilities.clone()
            };
            match detect_local_takeover_intent(
                &content,
                mode_owned.as_deref(),
                &allowed_agents,
                &paused_state,
                &caps,
            ) {
                TakeoverDetection::Matched(mut intent) => {
                    chat_options.takeover(&mut intent);
                    Waiting::remove(self, &user_msg_id);
                    self.execute_paused_task_takeover(
                        session_id,
                        paused_tid,
                        intent.agent,
                        intent.model_override,
                        intent.effort_override,
                        Some(content),
                        None,
                        Some(user_msg_id),
                        allowed_agents,
                        Some(revision),
                        None,
                    )
                    .await;
                    return;
                }
                TakeoverDetection::Disallowed(bad_agent) => {
                    self.append_session_message(
                        &session_id,
                        ChatSender::Muse,
                        format!(
                            "{} 未准入本会话，无法接手已暂停的任务 {}",
                            bad_agent.display_name(),
                            paused_tid
                        ),
                        Some(paused_tid),
                        Vec::new(),
                        true,
                    );
                    return;
                }
                TakeoverDetection::NotTakeover => {}
            }
        }

        // 2. Refresh history snapshot now that we hold the exclusive session lock
        let history_snapshot = self.get_session_messages_snapshot(&session_id);
        let sr_cfg = router::get_semantic_router_config();

        if is_auto_mode && sr_cfg.enabled {
            let task_id = self.next_local_task_id();
            self.route_and_execute_local_auto(
                session_id,
                task_id,
                content,
                chat_options,
                allowed_agents,
                sr_cfg,
                history_snapshot,
                user_msg_id,
                saved_attachments,
                local_gen,
            )
            .await;
            return;
        }

        let allowed_agents = if mode_owned.as_deref() == Some("All") {
            mobile::chat_participants(&allowed_agents)
        } else {
            allowed_agents
        };
        let mut plan = match resolve_local_dispatch_plan_with_history(
            &content,
            mode_owned.as_deref(),
            &allowed_agents,
            &history_snapshot,
            Some(&user_msg_id),
        ) {
            Ok(p) => p,
            Err(err) => {
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!("本地派发失败：{err}"),
                    None,
                    Vec::new(),
                    true,
                );
                return;
            }
        };
        chat_options.order(&mut plan.targets);
        let route_source_note = if is_auto_mode {
            "规则匹配（语义路由已关闭）".to_string()
        } else {
            "手动指定".to_string()
        };

        if plan.targets.is_empty() {
            for disallowed in &plan.disallowed_agents {
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!("{} 未准入本会话，未派发", disallowed.display_name()),
                    None,
                    Vec::new(),
                    true,
                );
            }
            return;
        }

        let task_id = self.next_local_task_id();
        let task = self.prepare_local_dispatch_task(
            &session_id,
            &task_id,
            &content,
            &allowed_agents,
            &plan,
            &chat_options,
            &saved_attachments,
            &route_source_note,
            &user_msg_id,
        );

        self.execute_local_task_body(
            session_id,
            task,
            history_snapshot,
            user_msg_id,
            saved_attachments,
            local_gen,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn route_and_execute_local_auto(
        &self,
        session_id: String,
        task_id: String,
        content: String,
        chat_options: mobile::ChatOptions,
        allowed_agents: Vec<AgentKind>,
        sr_cfg: SemanticRouterConfig,
        history_snapshot: Vec<ChatMessage>,
        user_msg_id: String,
        saved_attachments: Vec<Attachment>,
        local_gen: u64,
    ) {
        let app_cfg = {
            let guard = self.inner.lock().unwrap();
            guard.config.clone()
        };
        let workdir = self.resolve_session_workdir(&session_id);

        // Always detect explicitly named disallowed agents so chat displays clear explanation
        let explicit_disallowed: Vec<AgentKind> = parse_mentioned_agents(&content)
            .into_iter()
            .map(|m| m.agent)
            .filter(|a| !allowed_agents.contains(a))
            .collect();

        // Register cancel token during semantic routing so both manual interrupt and newer local message preemption work immediately
        let route_cancel = StepCancelToken::new();
        let route_cancel_guard = self.register_cancel_token(
            &session_id,
            format!("route-{}", next_run_id()),
            task_id.clone(),
            0,
            "语义路由".to_string(),
            route_cancel.clone(),
            Some(local_gen),
        );

        let route_fut = semantic_router::route_with_model(
            &sr_cfg,
            &app_cfg,
            &workdir,
            &content,
            &allowed_agents,
            &history_snapshot,
            Some(&user_msg_id),
        );
        let route_outcome = tokio::select! {
            res = route_fut => Ok(res),
            reason = route_cancel.cancelled() => Err(reason),
        };
        drop(route_cancel_guard);

        let route_result = match route_outcome {
            Ok(res) => res,
            Err(CancelReason::ManualInterrupt) => {
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!("[{}] 用户打断了语义路由，当前步骤已停止", task_id),
                    Some(task_id),
                    Vec::new(),
                    false,
                );
                return;
            }
            Err(CancelReason::PreemptedByLocalMessage) => {
                // Preemption notice was already appended when the newer local message arrived.
                return;
            }
        };

        let (plan, route_source_note) = match route_result {
            Ok(outcome) => {
                let targets = outcome
                    .agents
                    .into_iter()
                    .map(|agent| {
                        let d = router::route_with_allowed(
                            Some(agent),
                            &content,
                            &content,
                            None,
                            None,
                            Some(&allowed_agents),
                        );
                        LocalTargetDecision {
                            agent: d.agent,
                            model: d.model,
                            effective_effort: d.effective_effort,
                            auto_routed: true,
                        }
                    })
                    .collect();
                (
                    LocalDispatchPlan {
                        targets,
                        disallowed_agents: explicit_disallowed,
                        prompt_text: content.clone(),
                    },
                    format!("语义路由 ({})", outcome.router_label),
                )
            }
            Err(reason) if semantic_router::pause_reason().is_some() => {
                self.append_session_message(&session_id, ChatSender::Muse,
                    format!("[{task_id}] {reason}，原消息已保留，未自动派发"), Some(task_id), Vec::new(), true);
                return;
            }
            Err(fallback_reason) => {
                let rule_plan = resolve_local_dispatch_plan_with_history(
                    &content,
                    Some("Auto"),
                    &allowed_agents,
                    &history_snapshot,
                    Some(&user_msg_id),
                )
                .unwrap_or(LocalDispatchPlan {
                    targets: Vec::new(),
                    disallowed_agents: explicit_disallowed,
                    prompt_text: content.clone(),
                });
                (
                    rule_plan,
                    format!(
                        "规则兜底（语义路由回退：{}）",
                        truncate_single_line(&fallback_reason, 120)
                    ),
                )
            }
        };

        if plan.targets.is_empty() {
            for disallowed in &plan.disallowed_agents {
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!("{} 未准入本会话，未派发", disallowed.display_name()),
                    Some(task_id.clone()),
                    Vec::new(),
                    true,
                );
            }
            return;
        }

        let task = self.prepare_local_dispatch_task(
            &session_id,
            &task_id,
            &content,
            &allowed_agents,
            &plan,
            &chat_options,
            &saved_attachments,
            &route_source_note,
            &user_msg_id,
        );

        self.execute_local_task_body(
            session_id,
            task,
            history_snapshot,
            user_msg_id,
            saved_attachments,
            local_gen,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_local_dispatch_task(
        &self,
        session_id: &str,
        task_id: &str,
        content: &str,
        allowed_agents: &[AgentKind],
        plan: &LocalDispatchPlan,
        chat_options: &mobile::ChatOptions,
        saved_attachments: &[Attachment],
        route_source_note: &str,
        trigger: &str,
    ) -> DispatchTask {
        for disallowed in &plan.disallowed_agents {
            self.append_session_message(
                session_id,
                ChatSender::Muse,
                format!("{} 未准入本会话，未派发", disallowed.display_name()),
                Some(task_id.to_string()),
                Vec::new(),
                true,
            );
        }

        let mode = chat_options.mode(plan.targets.len());

        let mut base_prompt = plan.prompt_text.clone();
        if base_prompt.trim().is_empty() && !saved_attachments.is_empty() {
            base_prompt = "请查看我附带的文件/图片并回复。".to_string();
        }

        let mut steps = Vec::with_capacity(plan.targets.len());
        let mut target_names = Vec::with_capacity(plan.targets.len());
        for (idx, target) in plan.targets.iter().enumerate() {
            // Identity & session roster header is injected uniformly in agent::run_step for every dispatch
            let instruction = if plan.targets.len() >= 2 && !content.trim().is_empty() {
                content.to_string()
            } else {
                base_prompt.clone()
            };
            target_names.push(target.agent.display_name());
            let mut step = TaskStep {
                index: idx + 1,
                agent: target.agent,
                instruction,
                model: target.model.clone(),
                effort: target.effective_effort.as_deref().map(EffortLevel::from_protocol).unwrap_or(EffortLevel::Medium),
                effective_effort: target.effective_effort.clone(),
                auto_routed: target.auto_routed,
                explicit_model: None,
                explicit_effort: None,
            };
            chat_options.apply(&mut step);
            steps.push(step);
        }

        let now = now_str();
        let mode_note = if plan.targets.len() >= 2 {
            format!("{}步{}，不发送邮件", plan.targets.len(), mode.as_zh())
        } else {
            "单步串行，不发送邮件".to_string()
        };
        let record = TaskRecord {
            delivered_attachments: vec![],
            legacy_generation: None,
            batches: vec![Batch::new(session_id, trigger, &format!("local:{task_id}"), &steps, true)],
            task_id: task_id.to_string(),
            description: base_prompt.clone(),
            mode,
            status: TaskStatus::Pending,
            current_step: "等待执行".to_string(),
            logs: vec![format!(
                "[{}] 会话 {} 本地派发任务 {} -> {}（{}；{}）",
                now,
                session_id,
                task_id,
                target_names.join(" + "),
                route_source_note,
                mode_note
            )],
            created_at: now.clone(),
            updated_at: now,
            pending_done: None,
            session_id: Some(session_id.to_string()),
            paused_state: None,
        };

        {
            let mut guard = self.inner.lock().unwrap();
            guard.mobile_queue.retain(|q| q.trigger != trigger);
            guard.persisted.tasks.insert(0, record);
            let _ = config::save_state(&guard.persisted);
        }
        self.emit_snapshot();

        DispatchTask {
            task_id: task_id.to_string(),
            description: base_prompt,
            mode,
            steps,
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: format!("local:{task_id}"),
            session_name: None,
            project_name: None,
            allowed_agents: Some(allowed_agents.to_vec()),
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        }
    }

    fn create_session_record(
        &self,
        title: String,
        mobile_title: String,
        allowed_agents: Vec<AgentKind>,
        project_id: Option<String>,
    ) -> String {
        let id = next_session_id();
        let now = now_str();
        let sess = Session {
            id: id.clone(),
            title,
            mobile_title: Some(mobile_title),
            allowed_agents: if allowed_agents.is_empty() {
                AgentKind::all()
            } else {
                allowed_agents
            },
            created_at: now.clone(),
            updated_at: now,
            messages: Vec::new(),
            native_sessions: HashMap::new(),
            last_execution: None,
            running_count: 0,
            queued_count: 0,
            project_id,
        };
        {
            let mut guard = self.inner.lock().unwrap();
            guard.persisted.sessions.insert(0, sess);
            let _ = config::save_state(&guard.persisted);
        }
        self.emit_snapshot();
        id
    }

    /// Match existing session by title or create a new session according to DISPATCH rules
    /// (including optional `项目` matching by exact project name or local directory path).
    /// Returns `(session_id, session_title, allowed_agents, was_existing, project_note)`.
    pub fn resolve_or_create_session_for_dispatch(
        &self,
        task: &DispatchTask,
    ) -> (String, String, Vec<AgentKind>, bool, Option<String>) {
        let mut guard = self.inner.lock().unwrap();
        let SharedInner { config, persisted, .. } = &mut *guard;
        let projects_before = persisted.projects.len();
        let res = resolve_or_create_session_in_list_with_projects(
            &mut persisted.sessions,
            &mut persisted.projects,
            task,
        );
        if !res.3 {
            if let Some(session) = persisted.sessions.iter_mut().find(|s| s.id == res.0) {
                session.mobile_title = Some(dispatch_mobile_title(config, task, &session.title));
            }
        }
        if !res.3 || persisted.projects.len() != projects_before {
            let _ = config::save_state(&guard.persisted);
        }
        res
    }

    fn next_local_task_id(&self) -> String {
        let mut guard = self.inner.lock().unwrap();
        let max_num = guard
            .persisted
            .tasks
            .iter()
            .filter_map(|t| t.task_id.strip_prefix('L'))
            .filter_map(|s| s.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        guard.local_number = guard.local_number.max(max_num) + 1;
        format!("L{:03}", guard.local_number)
    }

    async fn execute_local_task_body(
        &self,
        session_id: String,
        task: DispatchTask,
        history_snapshot: Vec<ChatMessage>,
        trigger_msg_id: String,
        current_attachments: Vec<Attachment>,
        local_gen: u64,
    ) {
        let task_id = task.task_id.clone();
        let config_snapshot = {
            let guard = self.inner.lock().unwrap();
            guard.config.clone()
        };
        let workdir = self.resolve_session_workdir(&session_id);

        self.update_task(&task_id, |rec| {
            Batch::resume(rec, &task, &session_id, 0);
            rec.status = TaskStatus::Running;
            rec.current_step = "准备执行（本地派发）".to_string();
        });

        let mut allowed_agents = self.get_session_allowed_agents(&session_id);
        if let Some(roster) = &task.allowed_agents {
            allowed_agents.retain(|agent| roster.contains(agent));
        }
        let total = task.steps.len();
        if task.mode == ExecutionMode::Serial || total <= 1 {
            let mut previous_outputs = Vec::new();
            for (pos, step) in task.steps.iter().enumerate() {
                let fail = match self
                    .execute_step_with_progress_and_fallback(
                        &session_id,
                        &task,
                        step,
                        pos + 1,
                        total,
                        &previous_outputs,
                        &history_snapshot,
                        Some(&trigger_msg_id),
                        &current_attachments,
                        &allowed_agents,
                        &config_snapshot,
                        &workdir,
                        false,
                        false,
                        Some(local_gen),
                    )
                    .await
                {
                    Ok((agent, result)) => {
                        previous_outputs.push((step.index, agent, result.output));
                        continue;
                    }
                    Err(fail) => fail,
                };
                if fail.preempted {
                    self.append_log(
                        &task_id,
                        format!(
                            "步骤 {} ({}) 被新消息打断：{}",
                            step.index,
                            fail.agent.display_name(),
                            fail.error
                        ),
                    );
                    let _ = self.flush_task_log_file(&task_id);
                    self.update_task(&task_id, |rec| {
                        rec.status = TaskStatus::Interrupted;
                        Batch::finish(rec, "interrupted");
                        rec.current_step = "被新消息打断".to_string();
                    });
                } else if fail.interrupted {
                    self.append_log(
                        &task_id,
                        format!(
                            "步骤 {} ({}) 记为“用户中断”：{}",
                            step.index,
                            fail.agent.display_name(),
                            fail.error
                        ),
                    );
                    let _ = self.flush_task_log_file(&task_id);
                    self.append_session_message_with_process(
                        &session_id,
                        ChatSender::Muse,
                        format!(
                            "用户打断了步骤 {}（{}），当前步骤已停止（已写到磁盘的文件保留）",
                            step.index,
                            fail.agent.display_name()
                        ),
                        Some(task_id.clone()),
                        Vec::new(),
                        false,
                        fail.process_events,
                        fail.duration_secs,
                    );
                    self.update_task(&task_id, |rec| {
                        rec.status = TaskStatus::Interrupted;
                        Batch::finish(rec, "interrupted");
                        rec.current_step = "用户中断".to_string();
                    });
                } else if fail.quota_wait.is_some() {
                    self.pause_local_quota(&session_id, &task, step, &trigger_msg_id, fail);
                } else {
                    self.append_log(&task_id, format!("本地任务执行失败: {}", fail.error));
                    let _ = self.flush_task_log_file(&task_id);
                    self.append_session_message_with_process(
                        &session_id,
                        ChatSender::from(fail.agent),
                        format!("执行失败：{}", fail.error),
                        Some(task_id.clone()),
                        Vec::new(),
                        false,
                        fail.process_events,
                        fail.duration_secs,
                    );
                    self.update_task(&task_id, |rec| {
                        rec.status = TaskStatus::Pending;
                        Batch::finish(rec, "failed");
                        rec.current_step =
                            format!("执行失败: {}", truncate_single_line(&fail.error, 80));
                    });
                }
                return;
            }
            self.update_task(&task_id, |rec| {
                rec.status = TaskStatus::Completed;
                Batch::finish(rec, "completed");
                rec.current_step = "已完成（本地对话）".to_string();
            });
            return;
        }

        // Multi-agent parallel local dispatch: reuse JoinSet parallel runner, allowing independent replies even if one fails
        self.update_task(&task_id, |rec| {
            rec.current_step = format!("并发执行 {} 个 agent", total);
        });

        let mut set = JoinSet::new();
        for (pos, step) in task.steps.clone().into_iter().enumerate() {
            let sid = session_id.clone();
            let task_clone = task.clone();
            let allowed_clone = allowed_agents.clone();
            let hist_clone = history_snapshot.clone();
            let trig_id = trigger_msg_id.clone();
            let atts_clone = current_attachments.clone();
            let cfg_clone = config_snapshot.clone();
            let workdir_clone = workdir.clone();
            let controller = self.clone();

            set.spawn(async move {
                let res = controller
                    .execute_step_with_progress_and_fallback(
                        &sid,
                        &task_clone,
                        &step,
                        pos + 1,
                        total,
                        &[],
                        &hist_clone,
                        Some(&trig_id),
                        &atts_clone,
                        &allowed_clone,
                        &cfg_clone,
                        &workdir_clone,
                        false,
                        false,
                        Some(local_gen),
                    )
                    .await;
                (pos, step, res)
            });
        }

        let mut completed_count = 0usize;
        let mut preempted_any = false;
        let mut quota_failures: Vec<(usize, TaskStep, StepFailure)> = Vec::new();
        let mut interrupted_steps: Vec<(usize, AgentKind)> = Vec::new();
        let mut errors: Vec<(AgentKind, String)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_, _, Ok(_))) => {
                    completed_count += 1;
                    self.update_task(&task_id, |rec| {
                        rec.current_step = format!("并发执行中（已完成 {}/{}）", completed_count, total);
                    });
                }
                Ok((_, step, Err(fail))) if fail.preempted => {
                    self.append_log(
                        &task_id,
                        format!(
                            "本地并发步骤 {} ({}) 被新消息打断：{}",
                            step.index,
                            fail.agent.display_name(),
                            fail.error
                        ),
                    );
                    preempted_any = true;
                }
                Ok((_, step, Err(fail))) if fail.interrupted => {
                    self.append_log(
                        &task_id,
                        format!(
                            "本地并发步骤 {} ({}) 记为“用户中断”：{}",
                            step.index,
                            fail.agent.display_name(),
                            fail.error
                        ),
                    );
                    interrupted_steps.push((step.index, fail.agent));
                }
                Ok((pos, step, Err(fail))) if fail.quota_wait.is_some() => {
                    quota_failures.push((pos, step, fail));
                }
                Ok((_, _, Err(fail))) => {
                    self.append_log(&task_id, format!("本地并发步骤执行失败: {}", fail.error));
                    let _ = self.flush_task_log_file(&task_id);
                    self.append_session_message_with_process(
                        &session_id,
                        ChatSender::from(fail.agent),
                        format!("执行失败：{}", fail.error),
                        Some(task_id.clone()),
                        Vec::new(),
                        false,
                        fail.process_events,
                        fail.duration_secs,
                    );
                    errors.push((fail.agent, fail.error));
                }
                Err(e) => {
                    let msg = format!("并发任务线程异常: {e}");
                    self.append_log(&task_id, msg.clone());
                    errors.push((AgentKind::Gemini, msg));
                }
            }
        }

        if preempted_any {
            let _ = self.flush_task_log_file(&task_id);
            self.update_task(&task_id, |rec| {
                rec.status = TaskStatus::Interrupted;
                Batch::finish(rec, "interrupted");
                rec.current_step = "被新消息打断".to_string();
            });
        } else if !interrupted_steps.is_empty() {
            let _ = self.flush_task_log_file(&task_id);
            let desc = interrupted_steps
                .iter()
                .map(|(i, a)| format!("步骤 {}（{}）", i, a.display_name()))
                .collect::<Vec<_>>()
                .join("、");
            self.append_session_message(
                &session_id,
                ChatSender::Muse,
                format!("用户打断了 {desc}，当前步骤已停止（已写到磁盘的文件保留）"),
                Some(task_id.clone()),
                Vec::new(),
                false,
            );
            self.update_task(&task_id, |rec| {
                rec.status = TaskStatus::Interrupted;
                Batch::finish(rec, "interrupted");
                rec.current_step = "用户中断".to_string();
            });
        } else if !quota_failures.is_empty() {
            self.pause_local_quota_batch(&session_id, &task, &trigger_msg_id, quota_failures);
        } else if errors.is_empty() {
            self.update_task(&task_id, |rec| {
                rec.status = TaskStatus::Completed;
                Batch::finish(rec, "completed");
                rec.current_step = format!("已完成（本地并发 {} 个 agent）", total);
            });
        } else {
            let summary = errors
                .iter()
                .map(|(a, e)| format!("{}: {}", a.display_name(), truncate_single_line(e, 40)))
                .collect::<Vec<_>>()
                .join("; ");
            self.update_task(&task_id, |rec| {
                rec.status = if completed_count > 0 {
                    TaskStatus::Completed
                } else {
                    TaskStatus::Pending
                };
                Batch::finish(rec, if completed_count > 0 { "partial" } else { "failed" });
                rec.current_step = format!("部分失败 ({}/{}): {}", completed_count, total, summary);
            });
        }
    }

    pub fn emit_snapshot(&self) {
        let snap = self.snapshot();
        let _ = self.app_handle.emit("harness:state-changed", snap);
    }

    pub fn update_config(&self, new_cfg: AppConfig) -> Result<AppSnapshot, String> {
        self.edit_config(|_| Ok(new_cfg))
    }

    pub(crate) fn edit_config(&self, edit: impl FnOnce(&AppConfig) -> Result<AppConfig, String>) -> Result<AppSnapshot, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            let mut new_cfg = edit(&guard.config)?;
            config::normalize_config(&mut new_cfg);
            config::save_config(&new_cfg)?;
            guard.config = new_cfg.clone();
            if new_cfg.gmail_account.trim().is_empty()
                || new_cfg.gmail_app_password.trim().is_empty()
            {
                guard.poller_status = "未配置 Gmail 账号或应用专用密码，等待设置".to_string();
            } else {
                guard.poller_status = format!(
                    "监听中（每 {} 秒轮询 {}）",
                    new_cfg.poll_interval_secs,
                    new_cfg.gmail_account.trim()
                );
            }
        }
        self.notify_poll.notify_one();
        self.resume_pending_done_emails();
        let snap = self.snapshot();
        let _ = self.app_handle.emit("harness:state-changed", snap.clone());
        Ok(snap)
    }

    fn check_done_already_sent(&self, task_id: &str, pending: &PendingDoneEmail) -> Option<DoneSentRecord> {
        let canonical = config::canonical_done_task_id(task_id);
        let state_hit = {
            let guard = self.inner.lock().unwrap();
            find_sent_done_in_state(&guard.persisted, &canonical)
        };
        state_hit.or_else(|| config::read_done_sent_marker(&canonical))
            .filter(|sent| done_marker_covers_dispatch(sent, pending.dispatch_email_id.as_deref()))
    }

    fn persist_done_sent_record(&self, record: DoneSentRecord) {
        let canonical = config::canonical_done_task_id(&record.task_id);
        // 1. Write atomic per-task marker file FIRST (keyed by canonical base task ID)
        let _ = config::write_done_sent_marker(&record);
        // 2. Also record inside PersistedState (`harness.state.json`) under canonical base task ID
        let mut guard = self.inner.lock().unwrap();
        guard
            .persisted
            .sent_done_tasks
            .insert(canonical, record);
        let _ = config::save_state(&guard.persisted);
    }

    /// Resume sending any DONE emails that finished executing before a restart or failed transiently.
    /// Guarantees at-most-once delivery: skips tasks already marked sent on disk (by canonical base task ID)
    /// AND skips permanent 5xx failures.
    pub fn resume_pending_done_emails(&self) {
        let to_resume: Vec<(String, PendingDoneEmail)> = {
            let mut guard = self.inner.lock().unwrap();
            if guard.config.gmail_account.trim().is_empty()
                || guard.config.gmail_app_password.trim().is_empty()
            {
                return;
            }
            let default_reply_to = guard.config.gmail_account.trim().to_string();
            let workdir = default_workdir();
            let mut list = Vec::new();
            let mut mutated = false;
            let sent_records: Vec<DoneSentRecord> = guard.persisted.sent_done_tasks.values().cloned().collect();

            for rec in &mut guard.persisted.tasks {
                if !mobile::recover_done(rec) { continue; }
                let base_id = config::canonical_done_task_id(&rec.task_id);
                // Already sent according to persisted state or atomic disk marker -> never resend!
                let sent = sent_records.iter().find(|record| config::canonical_done_task_id(&record.task_id) == base_id)
                    .cloned().or_else(|| config::read_done_sent_marker(&base_id));
                if sent.as_ref().is_some_and(|sent| done_marker_covers_dispatch(sent, rec.pending_done.as_ref().and_then(|p| p.dispatch_email_id.as_deref()))) {
                    if let Some(pending) = rec.pending_done.take() {
                        Batch::delivery(rec, &pending, "sent");
                        if !matches!(rec.status, TaskStatus::Completed | TaskStatus::Interrupted) {
                            rec.status = TaskStatus::Completed;
                            rec.current_step = "已完成".to_string();
                        }
                        mutated = true;
                    }
                    continue;
                }
                if matches!(rec.status, TaskStatus::Completed | TaskStatus::Interrupted)
                    && rec.pending_done.is_none()
                {
                    continue;
                }
                if rec.pending_done.is_none() && rec.current_step.contains("发信失败") {
                    // Never auto-resurrect a permanent SMTP 5xx rejection (e.g. 552 BlockedMessage)
                    if mail::classify_smtp_error(&rec.current_step)
                        == mail::SmtpErrorKind::PermanentRejected
                    {
                        continue;
                    }
                    let summary = reconstruct_legacy_summary(rec);
                    let subject = format_done_subject(&rec.task_id);
                    let body = format_done_body(
                        &rec.task_id,
                        &summary,
                        &workdir.display().to_string(),
                        "未明确",
                        "无",
                        &[],
                        "程序重启后自动续发",
                    );
                    rec.pending_done = Some(PendingDoneEmail {
                        reply_to: default_reply_to.clone(),
                        subject,
                        body,
                        summary,
                        review_conclusion: "未明确".to_string(),
                        has_gpt_review: false,
                        session_id: rec.session_id.clone(),
                        attachments: Vec::new(),
                        final_status: None,
                        message_id: Some(mail::make_done_message_id(&rec.task_id)),
                        permanent_failure: false,
                    dispatch_email_id: None,
                    });
                    rec.status = TaskStatus::SendFailed;
                    mutated = true;
                }
                if let Some(ref pending) = rec.pending_done {
                    if pending.permanent_failure
                        || mail::classify_smtp_error(&rec.current_step)
                            == mail::SmtpErrorKind::PermanentRejected
                    {
                        continue;
                    }
                    list.push((rec.task_id.clone(), pending.clone()));
                }
            }

            if mutated {
                let _ = config::save_state(&guard.persisted);
            }
            list
        };

        // Old deliveries use a bounded lane. Fresh DONE sends never wait on this permit.
        for (task_id, pending) in to_resume {
            let controller = self.clone();
            tauri::async_runtime::spawn(async move {
                static RETRIES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
                let Ok(_permit) = RETRIES.acquire().await else { return };
                let current = {
                    let g = controller.inner.lock().unwrap();
                    g.persisted.tasks.iter().find(|r| r.task_id == task_id)
                        .and_then(|r| r.pending_done.as_ref())
                        .is_some_and(|p| !p.permanent_failure && p.dispatch_email_id == pending.dispatch_email_id)
                };
                if current {
                    controller.spawn_done_sender(task_id, pending, Some(_permit));
                }
            });
        }
    }

    fn spawn_done_sender(&self, task_id: String, mut pending: PendingDoneEmail,
        permit: Option<tokio::sync::SemaphorePermit<'static>>) {
        let base_id = config::canonical_done_task_id(&task_id);
        // Fast disk-backed idempotency check by canonical base task ID BEFORE spawning any sender task
        if let Some(existing) = self.check_done_already_sent(&task_id, &pending) {
            self.append_log(
                &task_id,
                format!(
                    "[DONE 去重] 任务 {}（基础编号：{}）已于 {} 发送过 DONE（通道：{}），跳过重复发送",
                    task_id, base_id, existing.sent_at, existing.via
                ),
            );
            let _ = self.flush_task_log_file(&task_id);
            let target_status = pending.final_status.unwrap_or(TaskStatus::Completed);
            self.update_done_task(&task_id, &pending, "sent", |rec| {
                rec.pending_done = None;
                rec.paused_state = None;
                if !matches!(rec.status, TaskStatus::Completed | TaskStatus::Interrupted) {
                    rec.status = target_status;
                    rec.current_step = if target_status == TaskStatus::Interrupted {
                        "用户中断（已发送 DONE）".to_string()
                    } else {
                        "已完成".to_string()
                    };
                }
            });
            return;
        }

        if pending.message_id.is_none() {
            pending.message_id = Some(mail::make_done_message_id(&base_id));
        }

        // Keep a generated DONE archive as a session delivery, without
        // duplicating it. The mail transport still owns any unmoved temp file.
        if let Some(sid) = pending.session_id.as_deref() {
            for file in pending.attachments.iter_mut().filter(|a|a.is_temp) {
                let dir=config::session_attachments_dir(sid).join("returns");
                let path=dir.join(format!("{}.zip",next_attachment_id()));
                if fs::create_dir_all(&dir).is_ok() && !path.exists() && fs::rename(&file.file_path,&path).is_ok(){
                    file.file_path=path.to_string_lossy().into_owned();
                    file.is_temp=false;
                }
            }
        }
        self.update_task(&task_id, |rec| {
            Batch::delivery(rec, &pending, "sending");
            rec.pending_done = Some(pending.clone());
        });
        {
            let mut guard = self.inner.lock().unwrap();
            // Key active_sends by canonical base task ID so variant suffixes (e.g. T035 vs T035V175503) cannot race
            if !guard.active_sends.insert(base_id.clone()) {
                return;
            }
        }
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            let is_resume = permit.is_some();
            let _permit = permit;
            if is_resume {
                controller.append_log(
                    &task_id,
                    "检测到未发出的 DONE 邮件，启动断点续发...".to_string(),
                );
                let _ = controller.flush_task_log_file(&task_id);
            }
            let dispatch_id = pending.dispatch_email_id.clone();
            controller.send_done_with_retry(&task_id, pending, is_resume).await;
            let next = {
                let mut guard = controller.inner.lock().unwrap();
                guard.active_sends.remove(&base_id);
                guard.persisted.tasks.iter().find(|rec| rec.task_id == task_id)
                    .and_then(|rec| rec.pending_done.clone())
                    .filter(|pending| pending.dispatch_email_id != dispatch_id)
            };
            if let Some(next) = next { controller.spawn_done_sender(task_id, next, None); }
        });
    }

    fn finalize_done_sent_success(
        &self,
        task_id: &str,
        pending: &PendingDoneEmail,
        recipients: &[String],
        via: &str,
        skipped_warnings: Vec<String>,
    ) {
        // Persist disk-backed sent marker IMMEDIATELY so restarts/duplicates can never resend
        self.persist_done_sent_record(DoneSentRecord {
            task_id: task_id.to_string(),
            subject: pending.subject.clone(),
            sent_at: now_str(),
            via: via.to_string(),
            dispatch_email_id: pending.dispatch_email_id.clone(),
            message_id: pending.message_id.clone(),
        });

        for w in skipped_warnings {
            self.append_log(task_id, format!("[附件跳过] {w}"));
        }
        for att in &pending.attachments {
            if att.is_temp {
                let _ = fs::remove_file(&att.file_path);
            }
        }
        self.append_log(
            task_id,
            format!(
                "已发送完成邮件 \"{}\" 至 {}（通道：{}，附件：{} 个）",
                pending.subject,
                if recipients.is_empty() { pending.reply_to.clone() } else { recipients.join(", ") },
                via,
                pending.attachments.len()
            ),
        );
        let _ = self.flush_task_log_file(task_id);

        let target_status = pending.final_status.unwrap_or(TaskStatus::Completed);
        let target_step_label = if target_status == TaskStatus::Interrupted {
            "用户中断（已发送 DONE）".to_string()
        } else {
            "已完成".to_string()
        };
        self.update_done_task(task_id, &pending, "sent", |rec| {
            rec.pending_done = None;
            rec.paused_state = None;
            rec.status = target_status;
            rec.current_step = target_step_label;
        });
        let summary_text = if pending.summary.trim().is_empty() {
            extract_done_summary_from_body(&pending.body)
        } else {
            pending.summary.clone()
        };
        if let Some(ref sid) = pending.session_id {
            if target_status == TaskStatus::Interrupted {
                self.append_session_message(
                    sid,
                    ChatSender::Muse,
                    format!(
                        "任务 {} 已按“用户中断”发送 DONE 邮件\n结果摘要：{}",
                        task_id, summary_text
                    ),
                    Some(task_id.to_string()),
                    Vec::new(),
                    true,
                );
            } else if pending.has_gpt_review {
                let conclusion = if pending.review_conclusion.trim().is_empty() {
                    "未明确".to_string()
                } else {
                    pending.review_conclusion.clone()
                };
                self.append_session_message(
                    sid,
                    ChatSender::Gpt,
                    format!(
                        "任务 {} 审查结论：{}\n结果摘要：{}",
                        task_id, conclusion, summary_text
                    ),
                    Some(task_id.to_string()),
                    Vec::new(),
                    true,
                );
            } else {
                self.append_session_message(
                    sid,
                    ChatSender::Muse,
                    format!(
                        "任务 {} 已完成并发送 DONE 邮件\n结果摘要：{}",
                        task_id, summary_text
                    ),
                    Some(task_id.to_string()),
                    Vec::new(),
                    true,
                );
            }
        }
    }

    async fn send_done_with_retry(&self, task_id: &str, mut pending: PendingDoneEmail, is_resume: bool) {
        if let Some(existing) = self.check_done_already_sent(task_id, &pending) {
            self.update_task(task_id, |rec| Batch::delivery(rec, &pending, "sent"));
            self.append_log(
                task_id,
                format!(
                    "[DONE 去重] 任务 {} 已存在已发送标记（{}），取消发送",
                    task_id, existing.sent_at
                ),
            );
            let _ = self.flush_task_log_file(task_id);
            return;
        }

        if pending.message_id.is_none() {
            pending.message_id = Some(mail::make_done_message_id(task_id));
        }

        self.update_done_task(task_id, &pending, "sending", |rec| {
            rec.pending_done = Some(pending.clone());
            rec.status = TaskStatus::Running;
            rec.current_step = "正在发送 DONE 完成邮件".to_string();
        });

        let total_attempts = 1 + DONE_SEND_MAX_RETRIES;
        let mut last_err = String::new();
        let mut is_permanent = false;

        for attempt in 1..=total_attempts {
            // Re-check disk marker before EVERY attempt
            if let Some(existing) = self.check_done_already_sent(task_id, &pending) {
                self.update_task(task_id, |rec| Batch::delivery(rec, &pending, "sent"));
                self.append_log(
                    task_id,
                    format!(
                        "[DONE 去重] 第 {} 次尝试前检测到已发送标记（{}），停止重发",
                        attempt, existing.sent_at
                    ),
                );
                let _ = self.flush_task_log_file(task_id);
                return;
            }

            let (gmail_account, gmail_password, recipients) = {
                let guard = self.inner.lock().unwrap();
                (
                    guard.config.gmail_account.clone(),
                    guard.config.gmail_app_password.clone(),
                    guard.config.done_recipients.clone().unwrap_or_default(),
                )
            };

            if gmail_account.trim().is_empty() || gmail_password.trim().is_empty() {
                last_err = "未配置 Gmail 账号或应用专用密码".to_string();
                break;
            }

            // Startup is also a retry: SMTP may have succeeded before a crash.
            // Check Gmail IMAP Sent/INBOX to verify
            // the previous attempt did not already land (e.g. SMTP timeout after DATA).
            if attempt > 1 || is_resume {
                match mail::check_done_email_already_delivered(
                    gmail_account.clone(),
                    gmail_password.clone(),
                    pending.subject.clone(),
                    pending.message_id.clone(),
                    pending.dispatch_email_id.is_some(),
                )
                .await
                {
                    Ok(Some(folder)) => {
                        self.append_log(
                            task_id,
                            format!(
                                "[DONE 去重] 重试前通过 IMAP 在 {folder} 中确认 \"{}\" 已实际送达，停止重发并写入已发送标记",
                                pending.subject
                            ),
                        );
                        self.finalize_done_sent_success(
                            task_id,
                            &pending,
                            &recipients,
                            &format!("IMAP 核查已送达 ({folder})"),
                            Vec::new(),
                        );
                        return;
                    }
                    Ok(None) => {
                        self.append_log(
                            task_id,
                            format!(
                                "[DONE 重试前核查] IMAP 未发现已送达的 \"{}\"，继续第 {}/{} 次重试",
                                pending.subject,
                                attempt - 1,
                                DONE_SEND_MAX_RETRIES
                            ),
                        );
                    }
                    Err(check_err) => {
                        self.append_log(
                            task_id,
                            format!(
                                "[DONE 重试前核查] IMAP 核查未完成（{check_err}），为防止重复发信暂不盲目重发"
                            ),
                        );
                        last_err = format!("前次发信结果不确定且 IMAP 核查失败（{check_err}），已中止重试以防重复发信；原错误: {last_err}");
                        break;
                    }
                }
            }

            match mail::send_done_email(
                &gmail_account,
                &gmail_password,
                &pending.reply_to,
                &recipients,
                &pending.subject,
                &pending.body,
                &pending.attachments,
                pending.message_id.as_deref(),
            )
            .await
            {
                Ok((via, skipped_warnings)) => {
                    self.finalize_done_sent_success(task_id, &pending, &recipients, &via, skipped_warnings);
                    return;
                }
                Err(send_err) => {
                    last_err = send_err.message.clone();
                    match send_err.kind {
                        mail::SmtpErrorKind::PermanentRejected => {
                            is_permanent = true;
                            pending.permanent_failure = true;
                            self.append_log(
                                task_id,
                                format!(
                                    "[DONE 永久拒收] SMTP 返回永久错误（不回退 465、不重试、重启不重发）: {}",
                                    last_err
                                ),
                            );
                            let _ = self.flush_task_log_file(task_id);
                            break;
                        }
                        mail::SmtpErrorKind::TimeoutOrUncertain => {
                            // Never assume timeout == unsent: check IMAP right away!
                            self.append_log(
                                task_id,
                                format!(
                                    "[DONE 超时/不确定] SMTP 返回超时或连接异常（不直接判定为未发出），正在通过 IMAP 核查是否已送达: {}",
                                    last_err
                                ),
                            );
                            let _ = self.flush_task_log_file(task_id);
                            if let Ok(Some(folder)) = mail::check_done_email_already_delivered(
                                gmail_account.clone(),
                                gmail_password.clone(),
                                pending.subject.clone(),
                                pending.message_id.clone(),
                                pending.dispatch_email_id.is_some(),
                            )
                            .await
                            {
                                self.append_log(
                                    task_id,
                                    format!(
                                        "[DONE 去重] 尽管 SMTP 超时，但已在 {folder} 确认 \"{}\" 已实际送达，跳过重试",
                                        pending.subject
                                    ),
                                );
                                self.finalize_done_sent_success(
                                    task_id,
                                    &pending,
                                    &recipients,
                                    &format!("SMTP 超时后 IMAP 核查已送达 ({folder})"),
                                    Vec::new(),
                                );
                                return;
                            }
                        }
                        mail::SmtpErrorKind::ConnectionBlocked => {}
                    }

                    if attempt <= DONE_SEND_MAX_RETRIES {
                        let retry_no = attempt;
                        let delay_secs = DONE_SEND_RETRY_DELAYS_SECS
                            .get(retry_no - 1)
                            .copied()
                            .unwrap_or(60);
                        let msg = format!(
                            "发送 DONE 邮件失败（将在 {} 秒后核查状态并进行第 {}/{} 次重试）: {}",
                            delay_secs, retry_no, DONE_SEND_MAX_RETRIES, last_err
                        );
                        self.append_log(task_id, msg);
                        let _ = self.flush_task_log_file(task_id);
                        self.update_done_task(task_id, &pending, "retry", |rec| {
                            rec.status = TaskStatus::RetryingSend;
                            rec.current_step = format!(
                                "等待重试 ({}/{}): {}",
                                retry_no, DONE_SEND_MAX_RETRIES, last_err
                            );
                        });
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                    }
                }
            }
        }

        let final_msg = if is_permanent {
            format!("发送 DONE 邮件被服务器永久拒收，已停止重试: {last_err}")
        } else {
            format!(
                "发送 DONE 邮件已达重试上限（{} 次）仍未确认送达，已停止重试: {}",
                DONE_SEND_MAX_RETRIES, last_err
            )
        };
        self.append_log(task_id, final_msg);
        let _ = self.flush_task_log_file(task_id);
        self.update_done_task(task_id, &pending, "failed", |rec| {
            rec.pending_done = Some(pending.clone());
            rec.status = TaskStatus::SendFailed;
            rec.current_step = format!("发信失败: {}", last_err);
        });
    }

    pub fn start_poller(&self) {
        let controller = self.clone();
        tauri::async_runtime::spawn(async move {
            // Failed originals stay unread by the deduplicator. A restart
            // reconstructs this conversation context in IMAP UID order.
            let mut previous_config=None;
            let mut mail_offline = false;
            {
                let g=controller.inner.lock().unwrap();
                correspondence::cleanup(&g,&[]);
            }
            loop {
                let (cfg,replay,mode)={
                    let mut g=controller.inner.lock().unwrap();
                    let mode=dispatch_fallback::SemanticMode::select(router::get_llm_parser_fallback_enabled());
                    let replay = if previous_config == Some(dispatch_fallback::SemanticMode::Disabled)
                        && mode == dispatch_fallback::SemanticMode::Online {
                        semantic_router::resume_semantics();
                        g.drain_blocked(None)
                    } else {vec![]};
                    previous_config=Some(mode);
                    (g.config.clone(),replay,mode)
                };
                if let Err(e)=controller.replay_mail(replay,mode).await {
                    append_poller_log_lines(&[e]);
                }
                let skip_ids=controller.inner.lock().unwrap().filter();

                let interval_secs = cfg.poll_interval_secs.max(5);

                if cfg.gmail_account.trim().is_empty() || cfg.gmail_app_password.trim().is_empty() {
                    controller.set_poller_status(
                        "未配置 Gmail 账号或应用专用密码，等待设置".to_string(),
                        false,
                    );
                } else {
                    controller.set_poller_status(
                        format!("正在检查邮箱 {} ...", cfg.gmail_account.trim()),
                        false,
                    );
                    match mail::poll_dispatch_emails(
                        cfg.gmail_account.clone(),
                        cfg.gmail_app_password.clone(),
                        skip_ids,
                        {
                            let progress_controller = controller.clone();
                            Arc::new(move |stage| {
                                append_poller_log_lines(&[format!("[IMAP] {stage}")]);
                                progress_controller.set_poller_status(format!("正在检查邮箱 · {stage}"), false);
                            })
                        },
                    )
                    .await
                    {
                        Ok(outcome) => {
                            if std::mem::take(&mut mail_offline) {
                                controller.network_restored();
                            }
                            let mut new_task_count = 0usize;
                            let mut failed_count = 0usize;
                            let mut warnings_to_log = outcome.warnings.clone();

                            for email in outcome.emails {
                                match controller.receive_mail(email,mode).await{
                                    Ok(true)=>new_task_count+=1,
                                    Ok(false)=>(),
                                    Err(e)=>{failed_count+=1;warnings_to_log.push(e)}
                                }
                            }
                            if let Err(e)=controller.inner.lock().unwrap().aliases(outcome.aliases,outcome.newly_seen_ids,config::save_state){
                                warnings_to_log.push(e);
                            }
                            if !warnings_to_log.is_empty() {
                                append_poller_log_lines(&warnings_to_log);
                            }
                            let status = if failed_count > 0 {
                                format!(
                                    "监听中（每 {} 秒）| {} 封邮件未受理，{}",
                                    interval_secs, failed_count, warnings_to_log.join("；")
                                )
                            } else if !outcome.warnings.is_empty() {
                                format!(
                                    "监听中（每 {} 秒）| 警告: {}",
                                    interval_secs,
                                    outcome.warnings.join("; ")
                                )
                            } else if new_task_count > 0 {
                                format!(
                                    "监听中（每 {} 秒）| 已接收 {} 封任务邮件",
                                    interval_secs, new_task_count
                                )
                            } else {
                                format!(
                                    "监听中（每 {} 秒轮询 {}）",
                                    interval_secs,
                                    cfg.gmail_account.trim()
                                )
                            };
                            controller.set_poller_status(status, true);
                        }
                        Err(err) => {
                            mail_offline = true;
                            append_poller_log_lines(&[format!("邮件轮询失败: {err}")]);
                            controller.set_poller_status(
                                format!("轮询失败（{} 秒后重试）: {}", interval_secs, err),
                                true,
                            );
                        }
                    }
                }

                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                    _ = controller.notify_poll.notified() => {}
                }
            }
        });
    }

    fn set_poller_status(&self, status: String, update_timestamp: bool) {
        let update = {
            let mut guard = self.inner.lock().unwrap();
            guard.poller_status = status;
            if update_timestamp {
                guard.last_poll_at = Some(now_str());
            }
            (guard.poller_status.clone(), guard.last_poll_at.clone())
        };
        let _ = self.app_handle.emit("harness:poller-status", update);
    }

    fn update_task<F>(&self, task_id: &str, updater: F)
    where
        F: FnOnce(&mut TaskRecord),
    {
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(record) = guard
                .persisted
                .tasks
                .iter_mut()
                .find(|t| t.task_id == task_id)
            {
                updater(record);
                record.updated_at = now_str();
            }
            let _ = config::save_state(&guard.persisted);
        }
        self.emit_snapshot();
    }

    fn update_done_task<F>(&self, task_id: &str, pending: &PendingDoneEmail, delivery: &str, updater: F)
    where F: FnOnce(&mut TaskRecord),
    {
        self.update_task(task_id, |record| apply_done_receipt(record, pending, delivery, updater));
    }

    fn append_log(&self, task_id: &str, msg: String) {
        let line = format!("[{}] {}", now_str(), msg);
        self.update_task(task_id, |rec| {
            rec.logs.push(line);
        });
    }

    async fn execute_task(
        &self,
        session_id: String,
        session_title: String,
        allowed_agents: Vec<AgentKind>,
        muse_msg_id: String,
        project_note: Option<String>,
        task: DispatchTask,
        expected_revision:Option<String>,
    ) {
        let task_id = task.task_id.clone();
        let current = {
            let g = self.inner.lock().unwrap();
            let db = &g.persisted;
            db.tasks.iter().find(|r| r.task_id == task_id)
                .zip(db.sessions.iter().find(|s| s.id == session_id))
                .is_some_and(|(r, s)| mobile::mail_slot_current(r, s, expected_revision.as_deref()))
        };
        if !current {
            Waiting::remove(self, &muse_msg_id);
            self.set_message_queued(&session_id, &muse_msg_id, true);
            self.append_session_message(&session_id, ChatSender::Muse,
                format!("[{task_id}] 排队期间任务状态已变化，本次邮件未执行，请核实后重新确认"),
                Some(task_id), Vec::new(), true);
            self.resume_suspended_email_task(&session_id).await;
            return;
        }

        // Enforce session allow-list for explicitly specified steps
        for step in &task.steps {
            if !allowed_agents.contains(&step.agent) {
                let err = format!(
                    "步骤 {} 指定的 {} 未准入当前会话「{}」（当前准入：{}），已中止执行",
                    step.index,
                    step.agent.display_name(),
                    session_title,
                    format_allowed_agents_zh(&allowed_agents)
                );
                self.append_log(&task_id, err.clone());
                let _ = self.flush_task_log_file(&task_id);
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!("任务 {} 无法执行：{}", task_id, err),
                    Some(task_id.clone()),
                    Vec::new(),
                    false,
                );
                self.update_task(&task_id, |rec| {
                    rec.status = TaskStatus::Pending;
                    Batch::finish(rec, "rejected");
                    rec.current_step = truncate_single_line(&err, 80);
                });
                return;
            }
        }

        let review_step_indices = identify_review_step_indices(&task);
        self.execute_pipeline_from_step(
            session_id.clone(),
            session_title,
            allowed_agents,
            muse_msg_id,
            project_note,
            task,
            0,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            review_step_indices,
            false,
        )
        .await;
        self.resume_suspended_email_task(&session_id).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_paused_task_takeover(
        &self,
        session_id: String,
        task_id: String,
        takeover_agent: AgentKind,
        model_override: Option<String>,
        effort_override: Option<String>,
        extra_instruction: Option<String>,
        email_takeover: Option<&DispatchTask>,
        trigger_msg_id: Option<String>,
        allowed_agents: Vec<AgentKind>,
        expected_revision: Option<String>,
        desktop_target: Option<PauseTarget>,
    ) {
        let paused_opt = {
            let guard = self.inner.lock().unwrap();
            guard
                .persisted
                .tasks
                .iter()
                .find(|t| t.task_id == task_id && t.status == TaskStatus::Paused)
                .and_then(|t| t.paused_state.clone())
        };
        let Some(mut paused) = paused_opt else {
            self.append_session_message(
                &session_id,
                ChatSender::Muse,
                format!("[{}] 任务当前已不在暂停状态，跳过重复接手。", task_id),
                Some(task_id),
                Vec::new(),
                true,
            );
            return;
        };

        let failed_pos = paused.failed_step_pos;
        if failed_pos >= paused.task.steps.len() {
            return;
        }
        let orig_step = paused.task.steps[failed_pos].clone();

        let configuration = if email_takeover.is_some() {
            // The email already carries the configuration resolved against this pause revision.
            Ok((model_override, effort_override))
        } else {
            let guard = self.inner.lock().unwrap();
            resolve_takeover_configuration(&orig_step, takeover_agent, model_override, effort_override, &guard.capabilities)
        };
        let (chosen_model, chosen_effort) = match configuration {
            Ok(config) => config,
            Err(error) => {
                self.append_session_message(&session_id, ChatSender::Muse, format!("[{task_id}] 接手失败：{error}"), Some(task_id), Vec::new(), true);
                return;
            }
        };
        if let Err(error) = crate::parser::validate_ultra_step_subagent_policy(
            orig_step.index,
            chosen_effort.as_deref(),
            orig_step.effort,
            &[
                &orig_step.instruction,
                &paused.task.requirements,
                extra_instruction.as_deref().unwrap_or(""),
            ],
        ) {
            self.append_session_message(&session_id, ChatSender::Muse, format!("[{task_id}] 接手失败：{error}"), Some(task_id), Vec::new(), true);
            return;
        }

        let (takeover_notice,resume_task) = prepare_takeover(&mut paused,takeover_agent,chosen_model,chosen_effort,extra_instruction.as_deref(),email_takeover);

        // Compare the original checkpoint under the session slot and persist before launch.
        {
            let mut g=self.inner.lock().unwrap();
            let mut db=g.persisted.clone();
            let Some(s)=db.sessions.iter().find(|s|s.id==session_id) else{return};
            let Some(rec)=db.tasks.iter_mut().find(|r|r.task_id==task_id) else{return};
            if desktop_target.as_ref().is_some_and(|t| mobile::check_target(rec,s,t).is_err()) {
                drop(g);
                self.append_session_message(&session_id, ChatSender::Muse,
                    format!("[{task_id}] 暂停任务已变化，未接手，请刷新后重新确认"), Some(task_id), Vec::new(), true);
                return;
            }
            if mobile::session_participants(s)!=mobile::chat_participants(&allowed_agents) ||
                !allowed_agents.contains(&takeover_agent) ||
                resume_task.steps.iter().skip(failed_pos).any(|step| !allowed_agents.contains(&step.agent)) ||
                expected_revision.as_deref()!=Some(mobile::revision(rec,s).as_str()) ||
                begin_paused_takeover(rec,&session_id).is_err(){return}
            rec.current_step=format!("{} 接手步骤 {}，准备继续执行",takeover_agent.display_name(),orig_step.index);
            if let Some(m) = db.sessions.iter_mut().find(|s| s.id == session_id)
                .and_then(|s| s.messages.iter_mut().find(|m| m.id == paused.muse_msg_id)) {
                m.is_queued = false;
            }
            if config::save_state(&db).is_err(){return}
            g.persisted=db;
        }
        self.append_log(&task_id, format!("[接手] {takeover_notice}"));
        self.append_session_message(&session_id, ChatSender::Muse,takeover_notice,Some(task_id.clone()),Vec::new(),false);

        if resume_task.email_id.starts_with("local:") && resume_task.reply_to.is_empty() {
            self.resume_local_checkpoint(session_id, resume_task, paused.muse_msg_id).await;
            return;
        }
        self.execute_pipeline_from_step(
            session_id,
            paused.session_title,
            allowed_agents,
            paused.muse_msg_id,
            paused.project_note,
            resume_task,
            failed_pos,
            trigger_msg_id,
            paused.completed_outputs,
            paused.notes,
            paused.collected_events,
            paused.review_step_indices,
            false,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_pipeline_from_step(
        &self,
        session_id: String,
        session_title: String,
        allowed_agents: Vec<AgentKind>,
        muse_msg_id: String,
        project_note: Option<String>,
        task: DispatchTask,
        start_pos: usize,
        trigger_msg_id: Option<String>,
        prior_outputs: Vec<CompletedStepOutput>,
        prior_notes: Vec<String>,
        prior_events: Vec<ProcessEvent>,
        review_step_indices: Vec<usize>,
        is_auto_resume: bool,
    ) {
        let task_id = task.task_id.clone();
        let config_snapshot = {
            let guard = self.inner.lock().unwrap();
            guard.config.clone()
        };
        let phone_root=self.phone_workdir(&task,&session_id);
        let phone=phone_root.is_some();
        let workdir=match phone_root {
            Some(Ok(root))=>root,
            Some(Err(_))=>{
                self.update_task(&task_id,|r|{
                    Batch::finish(r,"rejected"); r.status=TaskStatus::Pending;
                    r.current_step="项目或会话已变更，未执行".into();
                });
                return
            }
            None=>self.resolve_session_workdir(&session_id)
        };

        self.update_task(&task_id, |rec| {
            if !rec.batches.last().is_some_and(|b| b.running(&session_id,&task)) {
                Batch::resume(rec, &task, &session_id, start_pos);
            }
            rec.status = TaskStatus::Running;
            if rec.pending_done.as_ref().is_some_and(|pending| pending.dispatch_email_id.as_deref() != Some(task.email_id.as_str())) {
                rec.pending_done = None;
            }
            rec.current_step = if is_auto_resume {
                format!("自动恢复执行（{}）", task.mode.as_zh())
            } else {
                format!("准备执行（{}）", task.mode.as_zh())
            };
        });

        let outcome = match task.mode {
            ExecutionMode::Serial => {
                self.execute_serial_from(
                    &session_id,
                    &task,
                    &allowed_agents,
                    &muse_msg_id,
                    start_pos,
                    trigger_msg_id.as_deref(),
                    prior_outputs,
                    prior_notes,
                    prior_events,
                    &review_step_indices,
                    &config_snapshot,
                    &workdir,
                    is_auto_resume,
                )
                .await
            }
            ExecutionMode::Parallel => {
                self.execute_parallel_from(
                    &session_id,
                    &task,
                    &allowed_agents,
                    &muse_msg_id,
                    start_pos,
                    prior_outputs,
                    prior_notes,
                    prior_events,
                    &review_step_indices,
                    &config_snapshot,
                    &workdir,
                    is_auto_resume,
                )
                .await
            }
        };

        if phone && matches!(outcome, PipelineOutcome::Interrupted { .. }) {
            self.update_task(&task_id, |r| mobile::finish_phone(r, &task, true));
            return;
        }
        match outcome {
            PipelineOutcome::Completed {
                outputs,
                mut notes,
                all_events,
            } => {
                let (review_conclusion, has_review_step) =
                    resolve_done_review_conclusion(&outputs);

                let legacy_tuples: Vec<(usize, AgentKind, String)> = outputs
                    .iter()
                    .map(|o| (o.step_index, o.agent, o.output.clone()))
                    .collect();
                let summary = summarize_outputs_preserving_review(&task, &outputs);
                let artifact_location = extract_artifact_location(&legacy_tuples, &workdir);

                if phone && !matches!(task.return_files, Some(ReturnFilesSpec::ReviewNeeded)) {
                    self.update_task(&task_id, |r| mobile::finish_phone(r, &task, false));
                    return;
                }
                let bundle = match &task.return_files {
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
                            let ws_files =
                                done_bundle::list_workspace_files_for_review(&workdir, 120);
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
                                let pick_ctx = StepExecutionContext::default();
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
                                    selected_paths = selected_review_files(&pick_res.output, &workdir, phone);
                                }
                            }
                        }

                        if selected_paths.is_empty() {
                            selected_paths = done_bundle::fallback_modified_files_from_events(
                                &all_events,
                                &workdir,
                            );
                            if !selected_paths.is_empty() {
                                notes.push(
                                    "GPT 未输出返回文件列表，已自动附带本轮新增/修改的文件"
                                        .to_string(),
                                );
                            }
                        }

                        if phone {
                            let mut delivery = task.clone();
                            delivery.return_files = Some(ReturnFilesSpec::Explicit(selected_paths.iter()
                                .map(|p| workdir.join(p).display().to_string().trim_start_matches(r"\\?\").to_owned())
                                .collect()));
                            self.update_task(&task_id, |r| mobile::finish_phone(r, &delivery, false));
                            return;
                        }
                        done_bundle::prepare_done_attachments(&task_id, &selected_paths, &workdir)
                    }
                };

                for n in bundle.notes {
                    self.append_log(&task_id, format!("[返回文件] {n}"));
                    notes.push(n);
                }

                self.update_task(&task_id, |rec| {
                    rec.paused_state = None;
                    rec.current_step = "正在发送 DONE 完成邮件".to_string();
                });

                let current_title = self.get_session_title(&session_id);
                if let Some(att_note) = format_dispatch_attachments_done_note(&task) {
                    notes.insert(0, att_note);
                }
                if let Some(pnote) = project_note {
                    notes.insert(0, pnote);
                }
                notes.insert(0, format!("会话：{current_title}"));
                let notes_text = notes.join("；");

                let subject = format_done_subject(&task_id);
                let body = format_done_body(
                    &task_id,
                    &summary,
                    &artifact_location,
                    review_conclusion,
                    &bundle.attachments_line,
                    &bundle.omitted_files,
                    &notes_text,
                );

                let pending = PendingDoneEmail {
                    reply_to: task.reply_to.clone(),
                    subject,
                    body,
                    summary,
                    review_conclusion: review_conclusion.to_string(),
                    has_gpt_review: has_review_step,
                    session_id: Some(session_id.clone()),
                    attachments: bundle.attachments,
                    final_status: Some(TaskStatus::Completed),
                    message_id: Some(mail::make_done_message_id(&task_id)),
                    permanent_failure: false,
                    dispatch_email_id: Some(task.email_id.clone()),
                };
                self.spawn_done_sender(task_id.clone(), pending, None);
            }
            PipelineOutcome::Interrupted {
                interrupted_step_index,
                interrupted_agent,
                completed_outputs,
                mut notes,
            } => {
                let interrupt_note = format!(
                    "用户中断（用户打断了步骤 {} - {}）",
                    interrupted_step_index,
                    interrupted_agent.display_name()
                );
                self.append_log(&task_id, format!("步骤 {} ({}) 记为“用户中断”", interrupted_step_index, interrupted_agent.display_name()));
                let _ = self.flush_task_log_file(&task_id);
                self.append_session_message(
                    &session_id,
                    ChatSender::Muse,
                    format!(
                        "[{}] 用户打断了步骤 {}（{}）：该步骤已记为“用户中断”，任务结束并发送 DONE（未完成工作已停止，已写到磁盘的文件保留）",
                        task_id,
                        interrupted_step_index,
                        interrupted_agent.display_name()
                    ),
                    Some(task_id.clone()),
                    Vec::new(),
                    false,
                );

                let legacy_tuples: Vec<(usize, AgentKind, String)> = completed_outputs
                    .iter()
                    .map(|o| (o.step_index, o.agent, o.output.clone()))
                    .collect();
                let mut summary = if legacy_tuples.is_empty() {
                    format!(
                        "步骤 {}（{}）已被用户中断",
                        interrupted_step_index,
                        interrupted_agent.display_name()
                    )
                } else {
                    format!(
                        "{} | 步骤 {}（{}）已被用户中断",
                        summarize_outputs_preserving_review(&task, &completed_outputs),
                        interrupted_step_index,
                        interrupted_agent.display_name()
                    )
                };
                if summary.trim().is_empty() {
                    summary = "用户中断".to_string();
                }
                let artifact_location = extract_artifact_location(&legacy_tuples, &workdir);
                let (review_conclusion, has_review_step) =
                    if completed_outputs.iter().any(|o| o.is_review_step) {
                        resolve_done_review_conclusion(&completed_outputs)
                    } else {
                        ("未执行（用户中断）", false)
                    };

                let current_title = self.get_session_title(&session_id);
                notes.push(interrupt_note);
                if let Some(att_note) = format_dispatch_attachments_done_note(&task) {
                    notes.insert(0, att_note);
                }
                if let Some(pnote) = project_note {
                    notes.insert(0, pnote);
                }
                notes.insert(0, format!("会话：{current_title}"));
                let notes_text = notes.join("；");

                let subject = format_done_subject(&task_id);
                let body = format_done_body(
                    &task_id,
                    &summary,
                    &artifact_location,
                    review_conclusion,
                    "无",
                    &[],
                    &notes_text,
                );

                self.update_task(&task_id, |rec| {
                    rec.paused_state = None;
                    rec.current_step = "用户中断，正在发送 DONE 邮件".to_string();
                });

                let pending = PendingDoneEmail {
                    reply_to: task.reply_to.clone(),
                    subject,
                    body,
                    summary,
                    review_conclusion: review_conclusion.to_string(),
                    has_gpt_review: has_review_step,
                    session_id: Some(session_id.clone()),
                    attachments: Vec::new(),
                    final_status: Some(TaskStatus::Interrupted),
                    message_id: Some(mail::make_done_message_id(&task_id)),
                    permanent_failure: false,
                    dispatch_email_id: Some(task.email_id.clone()),
                };
                self.spawn_done_sender(task_id.clone(), pending, None);
            }
            PipelineOutcome::PreemptedForAutoResume {
                resume_step_pos,
                completed_outputs,
                notes,
                all_events,
            } => {
                {
                    let mut g=self.inner.lock().unwrap();
                    if let Some(r)=g.persisted.tasks.iter_mut().find(|r|r.task_id==task_id &&
                        r.batches.last().is_some_and(|b|b.control.pause)){
                        let previous=r.clone();
                        let p=PausedTaskState{failed_agent:task.steps[resume_step_pos].agent,
                            task, session_id,session_title,project_note,muse_msg_id,failed_step_pos:resume_step_pos,
                            completed_outputs,notes,collected_events:all_events,review_step_indices,
                            quota_wait:None,pause_reason:PauseReason::StepBoundary,failure_reason:"用户请求在步骤边界暂停".into(),
                            partial_progress_summary:vec![]};
                        mobile::boundary(r,p);
                        if config::save_state(&g.persisted).is_err(){
                            let r=g.persisted.tasks.iter_mut().find(|r|r.task_id==task_id).unwrap();
                            *r=previous;
                            r.status=TaskStatus::Pending;
                            r.current_step="检查点保存失败，已停止，请核实进度".into();
                        }
                        drop(g);
                        self.emit_snapshot();
                        return
                    }
                }
                let resume_step_num = task
                    .steps
                    .get(resume_step_pos)
                    .map(|s| s.index)
                    .unwrap_or(resume_step_pos + 1);
                self.append_log(
                    &task_id,
                    format!(
                        "会话切换到后续消息，任务暂挂（保留已完成步骤、不结束、不发 DONE），待新消息完成后从步骤 {} 自动恢复",
                        resume_step_num
                    ),
                );
                let _ = self.flush_task_log_file(&task_id);
                let suspended = SuspendedEmailTask {
                    task: task.clone(),
                    session_id: session_id.clone(),
                    session_title,
                    allowed_agents,
                    muse_msg_id,
                    project_note,
                    resume_step_pos,
                    completed_outputs,
                    notes,
                    collected_events: all_events,
                    review_step_indices,
                };
                self.save_suspended_email_task(&session_id, suspended);
                self.update_task(&task_id, |rec| {
                    Batch::finish(rec, "suspended");
                    rec.paused_state = None;
                    rec.status = TaskStatus::Pending;
                    rec.current_step = format!(
                        "等待后续消息完成后从步骤 {} 自动恢复（已完成步骤保留）",
                        resume_step_num
                    );
                });
            }
            PipelineOutcome::Paused {
                failed_step_pos,
                fail,
                completed_outputs,
                notes,
                all_events,
            } => {
                let partial_progress_summary = extract_partial_progress_from_events(&fail.process_events);
                let paused_state = PausedTaskState {
                    pause_reason: if fail.quota_wait.is_some() {
                        PauseReason::Unknown
                    } else {
                        PauseReason::StepFailed
                    },
                    task: task.clone(),
                    session_id: session_id.clone(),
                    session_title: session_title.clone(),
                    project_note,
                    muse_msg_id,
                    failed_step_pos,
                    failed_agent: fail.agent,
                    quota_wait: fail.quota_wait,
                    failure_reason: fail.error.clone(),
                    completed_outputs,
                    notes,
                    collected_events: all_events,
                    review_step_indices: review_step_indices.clone(),
                    partial_progress_summary,
                };

                if paused_state.quota_wait.is_some() {
                    self.persist_quota_pause(paused_state, fail.process_events, fail.duration_secs);
                    return;
                }
                let failed_step_num = task
                    .steps
                    .get(failed_step_pos)
                    .map(|s| s.index)
                    .unwrap_or(failed_step_pos + 1);
                self.append_log(
                    &task_id,
                    format!(
                        "任务已暂停（步骤 {} - {} 失败，等待接手；不发送 FAIL 邮件）: {}",
                        failed_step_num,
                        fail.agent.display_name(),
                        fail.error
                    ),
                );
                let _ = self.flush_task_log_file(&task_id);

                // Persist the failed agent's process events on its failure bubble, plus a clear paused notice
                // showing failure reason and all remaining steps with exact agent/model/effort.
                let pause_notice = format_paused_task_notice(&paused_state);
                self.append_session_message_with_process(
                    &session_id,
                    ChatSender::from(fail.agent),
                    pause_notice,
                    Some(task_id.clone()),
                    Vec::new(),
                    false,
                    fail.process_events,
                    fail.duration_secs,
                );
                self.update_task(&task_id, |rec| {
                    rec.status = TaskStatus::Paused;
                    rec.current_step = format!(
                        "已暂停（步骤 {} {} 失败，等待接手）",
                        failed_step_num,
                        fail.agent.display_name()
                    );
                    if let Some(b)=rec.batches.last_mut(){b.control.pause=false;}
                    rec.paused_state = Some(paused_state);
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_serial_from(
        &self,
        session_id: &str,
        task: &DispatchTask,
        allowed_agents: &[AgentKind],
        muse_msg_id: &str,
        start_pos: usize,
        trigger_msg_id: Option<&str>,
        mut outputs: Vec<CompletedStepOutput>,
        mut all_notes: Vec<String>,
        mut all_events: Vec<ProcessEvent>,
        review_step_indices: &[usize],
        cfg: &AppConfig,
        workdir: &PathBuf,
        is_auto_resume: bool,
    ) -> PipelineOutcome {
        let total = task.steps.len();

        for pos in start_pos..total {
            let step = &task.steps[pos];
            let is_review = review_step_indices.contains(&step.index);
            if !resume_step_required(&mut outputs, step.index, is_review) { continue; }
            let proceed={
                let mut g=self.inner.lock().unwrap();
                g.persisted.tasks.iter_mut().find(|r|r.task_id==task.task_id).is_some_and(|r|mobile::next_step(r,task,step))
            };
            if !proceed || self.session_locks.has_immediate_email(session_id) {
                return PipelineOutcome::PreemptedForAutoResume {
                    resume_step_pos: pos, completed_outputs: outputs, notes: all_notes, all_events,
                };
            }
            // Enforce independent review isolation: if this is a dedicated review step and the same
            // agent already executed a non-review step in this task (e.g. GPT took over execution),
            // force a fresh independent CLI session so review runs cleanly with DISPATCH model/effort.
            let same_agent_executed_before = is_review
                && outputs
                    .iter()
                    .any(|o| !o.is_review_step && o.agent == step.agent);

            let history_snapshot = self.get_session_messages_snapshot(session_id);
            let exclude_id = if is_auto_resume {
                // Include the newly executed local message and reply in context when auto-resuming
                None
            } else if pos == 0 && start_pos == 0 {
                Some(muse_msg_id)
            } else if pos == start_pos {
                trigger_msg_id
            } else {
                None
            };

            let prior_review_exists = outputs.iter().any(|o| o.is_review_step)
                || review_step_indices.iter().any(|&r| r < step.index);

            let step_res = self
                .execute_step_with_progress_and_fallback(
                    session_id,
                    task,
                    step,
                    pos + 1,
                    total,
                    &[],
                    &history_snapshot,
                    exclude_id,
                    &[],
                    allowed_agents,
                    cfg,
                    workdir,
                    same_agent_executed_before,
                    prior_review_exists,
                    None,
                )
                .await;

            match step_res {
                Ok((actual_agent, run_res)) => {
                    if self.running_quota_retry(&task.task_id, step).is_some() {
                        self.update_task(&task.task_id, |rec| rec.paused_state = None);
                    }
                    all_notes.extend(run_res.notes);
                    all_events.extend(run_res.process_events);
                    if is_review {
                        self.write_task_verdict_file(
                            session_id,
                            &task.task_id,
                            step.index,
                            actual_agent,
                            &run_res.output,
                        );
                    }
                    outputs.push(CompletedStepOutput {
                        step_index: step.index,
                        agent: actual_agent,
                        output: run_res.output,
                        is_review_step: is_review,
                    });
                    if pos + 1 < total && self.inner.lock().unwrap().yield_after_step.get(session_id).copied().unwrap_or(0) > 0 {
                        return PipelineOutcome::PreemptedForAutoResume {
                            resume_step_pos: pos + 1, completed_outputs: outputs,
                            notes: all_notes, all_events,
                        };
                    }
                }
                Err(fail) if fail.preempted => {
                    return PipelineOutcome::PreemptedForAutoResume {
                        resume_step_pos: pos,
                        completed_outputs: outputs,
                        notes: all_notes,
                        all_events,
                    };
                }
                Err(fail) if fail.interrupted => {
                    return PipelineOutcome::Interrupted {
                        interrupted_step_index: step.index,
                        interrupted_agent: fail.agent,
                        completed_outputs: outputs,
                        notes: all_notes,
                    };
                }
                Err(fail) => {
                    return PipelineOutcome::Paused {
                        failed_step_pos: pos,
                        fail,
                        completed_outputs: outputs,
                        notes: all_notes,
                        all_events,
                    };
                }
            }
        }

        PipelineOutcome::Completed {
            outputs,
            notes: all_notes,
            all_events,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_parallel_from(
        &self,
        session_id: &str,
        task: &DispatchTask,
        allowed_agents: &[AgentKind],
        muse_msg_id: &str,
        start_pos: usize,
        mut collected: Vec<CompletedStepOutput>,
        mut all_notes: Vec<String>,
        mut all_events: Vec<ProcessEvent>,
        review_step_indices: &[usize],
        cfg: &AppConfig,
        workdir: &PathBuf,
        is_auto_resume: bool,
    ) -> PipelineOutcome {
        let total = task.steps.len();
        let done_indices: HashSet<usize> = collected.iter().map(|o| o.step_index).collect();
        let pending_positions: Vec<usize> = (start_pos..total)
            .filter(|&pos| !done_indices.contains(&task.steps[pos].index))
            .collect();

        if pending_positions.is_empty() {
            collected.sort_by_key(|o| o.step_index);
            return PipelineOutcome::Completed {
                outputs: collected,
                notes: all_notes,
                all_events,
            };
        }

        self.update_task(&task.task_id, |rec| {
            rec.current_step = format!("并发执行 {} 个步骤", pending_positions.len());
        });

        let history_snapshot = self.get_session_messages_snapshot(session_id);
        let mut set = JoinSet::new();
        let mut positions = HashMap::new();
        for pos in pending_positions {
            let step = task.steps[pos].clone();
            let sid = session_id.to_string();
            let task_clone = task.clone();
            let allowed_clone = allowed_agents.to_vec();
            let hist_clone = history_snapshot.clone();
            let exclude_owned = if is_auto_resume {
                None
            } else {
                Some(muse_msg_id.to_string())
            };
            let cfg_clone = cfg.clone();
            let workdir_clone = workdir.clone();
            let controller = self.clone();

            let handle = set.spawn(async move {
                let res = controller
                    .execute_step_with_progress_and_fallback(
                        &sid,
                        &task_clone,
                        &step,
                        pos + 1,
                        total,
                        &[],
                        &hist_clone,
                        exclude_owned.as_deref(),
                        &[],
                        &allowed_clone,
                        &cfg_clone,
                        &workdir_clone,
                        false,
                        false,
                        None,
                    )
                    .await;
                (pos, step, res)
            });
            positions.insert(handle.id(), pos);
        }

        let mut completed_count = collected.len();
        let mut first_preempted_pos: Option<usize> = None;
        let mut first_interrupted: Option<(usize, AgentKind)> = None;
        let mut failures = Vec::new();

        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_pos, step, Ok((actual_agent, run_res)))) => {
                    completed_count += 1;
                    self.update_task(&task.task_id, |rec| {
                        rec.current_step =
                            format!("并发执行中（已完成 {}/{}）", completed_count, total);
                    });
                    all_notes.extend(run_res.notes);
                    all_events.extend(run_res.process_events);
                    let is_rev = review_step_indices.contains(&step.index);
                    if is_rev {
                        self.write_task_verdict_file(
                            session_id,
                            &task.task_id,
                            step.index,
                            actual_agent,
                            &run_res.output,
                        );
                    }
                    collected.push(CompletedStepOutput {
                        step_index: step.index,
                        agent: actual_agent,
                        output: run_res.output,
                        is_review_step: is_rev,
                    });
                }
                Ok((pos, _step, Err(fail))) if fail.preempted => {
                    if first_preempted_pos.is_none() {
                        first_preempted_pos = Some(pos);
                    }
                }
                Ok((_pos, step, Err(fail))) if fail.interrupted => {
                    if first_interrupted.is_none() {
                        first_interrupted = Some((step.index, fail.agent));
                    }
                }
                Ok((pos, _step, Err(fail))) => failures.push((pos, fail)),
                Err(e) => {
                    let pos = positions[&e.id()];
                    failures.push((pos, StepFailure {
                        quota_wait: None,
                        agent: task.steps[pos].agent,
                        error: format!("并发任务线程异常: {e}"),
                        process_events: Vec::new(),
                        duration_secs: None,
                        interrupted: false,
                        preempted: false,
                    }));
                }
            }
        }

        collected.sort_by_key(|o| o.step_index);

        if let Some(pos) = first_preempted_pos {
            // Concurrent workers can exit in any order. A phone checkpoint must
            // include every unfinished position, including an earlier failed worker.
            let resume_step_pos = (start_pos..total).find(|&i|
                !collected.iter().any(|o|o.step_index==task.steps[i].index)).unwrap_or(pos);
            return PipelineOutcome::PreemptedForAutoResume {
                resume_step_pos,
                completed_outputs: collected,
                notes: all_notes,
                all_events,
            };
        }
        if let Some((idx, agent)) = first_interrupted {
            return PipelineOutcome::Interrupted {
                interrupted_step_index: idx,
                interrupted_agent: agent,
                completed_outputs: collected,
                notes: all_notes,
            };
        }
        if let Some((failed_pos, fail)) = quota_recovery::parallel_failure(failures, &task.steps) {
            return PipelineOutcome::Paused {
                failed_step_pos: failed_pos,
                fail,
                completed_outputs: collected,
                notes: all_notes,
                all_events,
            };
        }

        PipelineOutcome::Completed {
            outputs: collected,
            notes: all_notes,
            all_events,
        }
    }

    fn write_task_verdict_file(
        &self,
        session_id: &str,
        task_id: &str,
        step_index: usize,
        reviewer: AgentKind,
        review_output: &str,
    ) {
        let details = extract_review_verdict_details(review_output);
        let record = ReviewVerdictRecord {
            task_id: task_id.to_string(),
            session_id: session_id.to_string(),
            step_index,
            verdict: details.verdict.to_string(),
            reviewer_agent: reviewer.display_name().to_string(),
            reviewed_at: now_str(),
            raw_conclusion_line: details.raw_conclusion_line,
            reason: details.reason,
        };
        let path = config::task_verdict_file_path(session_id, task_id);
        match context::write_review_verdict_file(&path, &record) {
            Ok(()) => {
                self.append_log(
                    task_id,
                    format!(
                        "[审查结论文件] 已写入 {}（结论：{}，审查方：{}）",
                        path.display(),
                        record.verdict,
                        record.reviewer_agent
                    ),
                );
                let _ = self.flush_task_log_file(task_id);
            }
            Err(err) => {
                self.append_log(
                    task_id,
                    format!("[审查结论文件] 写入 {} 失败：{err}", path.display()),
                );
                let _ = self.flush_task_log_file(task_id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_step_with_progress_and_fallback(
        &self,
        session_id: &str,
        task: &DispatchTask,
        step: &TaskStep,
        pos: usize,
        total: usize,
        previous_outputs: &[(usize, AgentKind, String)],
        history_snapshot: &[ChatMessage],
        exclude_msg_id: Option<&str>,
        current_attachments: &[Attachment],
        allowed_agents: &[AgentKind],
        cfg: &AppConfig,
        workdir: &PathBuf,
        force_fresh_session: bool,
        prior_review_exists: bool,
        local_gen: Option<u64>,
    ) -> Result<(AgentKind, agent::AgentRunResult), StepFailure> {
        #[cfg(test)]
        if cfg.gmail_account == "dispatch-test@example.invalid" {
            self.append_log(&task.task_id, format!("dispatch-smoke-start {}",step.index));
            return Ok((step.agent, agent::AgentRunResult {
                has_final_reply: true, output: "dispatch-smoke-ok".into(), used_fallback_model: false,
                notes: vec![], native_session_id: None, resumed_native_session: false, process_events: vec![],
            }));
        }
        let mut bound_step = step.clone();
        bind_step_report_paths(task, step, &mut bound_step.instruction);
        let step = &bound_step;
        match self
            .run_single_agent_attempt(
                session_id,
                task,
                step,
                pos,
                total,
                previous_outputs,
                history_snapshot,
                exclude_msg_id,
                current_attachments,
                cfg,
                workdir,
                force_fresh_session,
                prior_review_exists,
                local_gen,
            )
            .await
        {
            Ok(res) => Ok((step.agent, res)),
            Err(primary_fail) => {
                // Manual interrupt, local preemption, or step timeout/watchdog kill must NEVER trigger agent fallback.
                if primary_fail.quota_wait.is_some()
                    || primary_fail.interrupted
                    || primary_fail.preempted
                    || agent::is_step_timeout_error(&primary_fail.error)
                {
                    return Err(primary_fail);
                }

                // Legacy role files may name disabled executors. Never switch to one.
                if let Some(fb_agent) =
                    router::fallback_agent_with_allowed(step.agent, Some(allowed_agents))
                {
                    let fb_note = format!(
                        "步骤 {} 主执行方 {} 不可用（{}），已自动切换至 {} 执行",
                        step.index,
                        step.agent.display_name(),
                        truncate_single_line(&primary_fail.error, 120),
                        fb_agent.display_name()
                    );
                    self.append_log(&task.task_id, format!("[Fallback] {fb_note}"));
                    self.append_session_message(
                        session_id,
                        ChatSender::from(fb_agent),
                        fb_note.clone(),
                        Some(task.task_id.clone()),
                        Vec::new(),
                        true,
                    );

                    let (mut fb_eff, fb_model) = router::resolve_effort_and_model(fb_agent, None);
                    if let Some(requested) = step.explicit_effort.as_deref() {
                        let caps = self.inner.lock().unwrap().capabilities.clone();
                        fb_eff = Some(router::resolve_dispatch_effort(
                            fb_agent, fb_model.as_deref(), requested, &caps,
                        ));
                    }
                    self.append_log(&task.task_id, format!("[Fallback] 步骤 {} 传入推理强度 {}", step.index, fb_eff.as_deref().unwrap_or("默认")));
                    let fb_step = TaskStep {
                        index: step.index,
                        agent: fb_agent,
                        instruction: step.instruction.clone(),
                        model: fb_model,
                        effort: step.effort,
                        effective_effort: fb_eff,
                        auto_routed: step.auto_routed,
                        explicit_model: None,
                        explicit_effort: step.explicit_effort.clone(),
                    };

                    match self
                        .run_single_agent_attempt(
                            session_id,
                            task,
                            &fb_step,
                            pos,
                            total,
                            previous_outputs,
                            history_snapshot,
                            exclude_msg_id,
                            current_attachments,
                            cfg,
                            workdir,
                            force_fresh_session,
                            prior_review_exists,
                            local_gen,
                        )
                        .await
                    {
                        Ok(mut fb_res) => {
                            fb_res.notes.push(fb_note);
                            Ok((fb_agent, fb_res))
                        }
                        Err(fb_fail) if fb_fail.interrupted || fb_fail.preempted => Err(fb_fail),
                        Err(fb_fail) => {
                            let both_err = format!(
                                "写代码 agent 均不可用（{} 失败：{}；备选 {} 失败：{}）",
                                step.agent.display_name(),
                                truncate_single_line(&primary_fail.error, 120),
                                fb_agent.display_name(),
                                truncate_single_line(&fb_fail.error, 120)
                            );
                            self.append_log(&task.task_id, both_err.clone());
                            Err(StepFailure {
                                quota_wait: None,
                                agent: fb_agent,
                                error: both_err,
                                process_events: fb_fail.process_events,
                                duration_secs: fb_fail.duration_secs,
                                interrupted: false,
                                preempted: false,
                            })
                        }
                    }
                } else {
                    Err(primary_fail)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_agent_attempt(
        &self,
        session_id: &str,
        task: &DispatchTask,
        step: &TaskStep,
        pos: usize,
        total: usize,
        previous_outputs: &[(usize, AgentKind, String)],
        history_snapshot: &[ChatMessage],
        exclude_msg_id: Option<&str>,
        current_attachments: &[Attachment],
        cfg: &AppConfig,
        workdir: &PathBuf,
        force_fresh_session: bool,
        prior_review_exists: bool,
        local_gen: Option<u64>,
    ) -> Result<agent::AgentRunResult, StepFailure> {
        let route_tag = if step.auto_routed { "（自动路由）" } else { "" };
        let base_start_msg = format!(
            "第 {} 步{}：{}",
            step.index,
            route_tag,
            truncate_single_line(step.instruction.trim(), 60)
        );
        let step_label = format!(
            "步骤 {}/{}: {}{} - {}",
            pos,
            total,
            step.agent.display_name(),
            route_tag,
            truncate_single_line(&step.instruction, 40)
        );

        self.update_task(&task.task_id, |rec| {
            rec.current_step = format!("{}（执行中…已用 0 秒）", step_label);
        });

        let run_id = next_run_id();
        {
            let mut guard = self.inner.lock().unwrap();
            guard.live_runs.push(LiveStepRun {
                run_id: run_id.clone(),
                session_id: session_id.to_string(),
                task_id: task.task_id.clone(),
                step_index: step.index,
                agent: step.agent,
                model: step.model.clone(),
                effort: step.effective_effort.clone().or_else(|| Some(step.effort.as_cli_str().into())),
                label: base_start_msg.clone(),
                elapsed_secs: 0,
                events: Vec::new(),
                pending_approval: None,
            });
        }
        self.emit_live_runs();
        let live_guard = LiveRunGuard {
            controller: self.clone(),
            run_id: run_id.clone(),
        };

        // Register user-interrupt & local-preemption cancel token for this active step
        let cancel_token = StepCancelToken::new();
        let cancel_guard = self.register_cancel_token(
            session_id,
            run_id.clone(),
            task.task_id.clone(),
            step.index,
            step.agent.display_name().to_string(),
            cancel_token.clone(),
            local_gen,
        );

        // Prepare shared context and optional native session resume (guarded by lease to prevent concurrent resume collision).
        // For independent review steps running on the same agent as a prior execution step (`force_fresh_session`),
        // intentionally start a fresh CLI session with full shared history so execution & review stay strictly separate.
        let lease_info = if force_fresh_session {
            None
        } else {
            self.try_acquire_native_lease(session_id, step.agent)
        };

        // Resolve per-model token budget from user settings + model context window (configurable quota, default 50%, 300KB hard cap)
        let live_windows = {
            let guard = self.inner.lock().unwrap();
            guard
                .capabilities
                .iter()
                .find(|c| c.agent == step.agent)
                .map(|c| c.model_context_windows.clone())
        };
        let budget = context::ContextBudget::resolve(
            cfg,
            step.model.as_deref(),
            live_windows.as_ref(),
        );

        // Read persisted verdict.json (if present or expected after a prior review step)
        let verdict_path = config::task_verdict_file_path(session_id, &task.task_id);
        let verdict_status = context::read_review_verdict_file(&verdict_path);
        let verdict_handoff_block = context::format_verdict_handoff_block(
            &verdict_status,
            &verdict_path,
            prior_review_exists,
        );
        let known_verdicts: Vec<ReviewVerdictRecord> = match &verdict_status {
            context::VerdictFileStatus::Valid(rec) => vec![rec.clone()],
            _ => Vec::new(),
        };
        if prior_review_exists {
            match &verdict_status {
                context::VerdictFileStatus::Valid(rec) => {
                    self.append_log(
                        &task.task_id,
                        format!(
                            "[审查结论文件] 步骤 {} 启动前已读取 {}（结论：{}）",
                            step.index,
                            verdict_path.display(),
                            rec.verdict
                        ),
                    );
                }
                context::VerdictFileStatus::Missing(p) => {
                    self.append_log(
                        &task.task_id,
                        format!(
                            "[审查结论文件] 警告：未找到 {}，步骤 {} 将按“未明确”处理",
                            p.display(),
                            step.index
                        ),
                    );
                }
                context::VerdictFileStatus::Incomplete { path: p, reason } => {
                    self.append_log(
                        &task.task_id,
                        format!(
                            "[审查结论文件] 警告：{} 内容不完整（{}），步骤 {} 将按“未明确”处理",
                            p.display(),
                            reason,
                            step.index
                        ),
                    );
                }
            }
        }

        // Check & auto-compact BEFORE injecting context into the step
        let full_ctx = context::build_full_history_context_with_budget(
            history_snapshot,
            exclude_msg_id,
            &budget,
            &known_verdicts,
        );
        if full_ctx.compacted {
            self.append_log(
                &task.task_id,
                format!(
                    "[上下文自动压缩] 窗口预算：{} 条 / {} KB / {} tokens（模型配额：{}）；已将较早 {} 条消息压缩为滚动摘要，保留最近 {} 条原始消息（当前约 {} tokens）",
                    budget.max_messages,
                    budget.max_bytes / 1024,
                    budget.max_tokens,
                    if budget.used_model_quota { "是" } else { "默认" },
                    full_ctx.compacted_count,
                    full_ctx.included_count,
                    full_ctx.estimated_tokens,
                ),
            );
            let _ = self.flush_task_log_file(&task.task_id);
        }
        if !full_ctx.missing_critical_items.is_empty() {
            let bug_notice = format!(
                "[上下文压缩告警] 自动压缩后的摘要中缺失关键结论/信息，请核查：\n- {}",
                full_ctx.missing_critical_items.join("\n- ")
            );
            self.append_log(&task.task_id, bug_notice.clone());
            let _ = self.flush_task_log_file(&task.task_id);
            self.append_session_message(
                session_id,
                ChatSender::Muse,
                bug_notice,
                Some(task.task_id.clone()),
                Vec::new(),
                false,
            );
        }

        let (quota_retry, previous_actions) = self.running_quota_retry(&task.task_id, step)
            .map_or((None, Vec::new()), |(wait, actions)| (Some(wait), actions));
        let saved_native = quota_retry.as_ref().and_then(|w| w.native_session_id.clone())
            .map(|session_id| AgentNativeSession { session_id, last_synced_message_id: None });
        let existing_native_ref = if quota_retry.is_some() {
            // Another turn may have changed the session's current native thread while waiting.
            saved_native.as_ref()
        } else {
            lease_info.as_ref().and_then(|(_, existing)| existing.as_ref())
        };
        let (resume_session_id, raw_delta_history_block, delta_missing) =
            resolve_resume_context_with_budget(
                existing_native_ref,
                history_snapshot,
                exclude_msg_id,
                &budget,
                &known_verdicts,
            );
        if !delta_missing.is_empty() {
            let bug_notice = format!(
                "[上下文压缩告警] 增量上下文压缩摘要缺失关键结论：\n- {}",
                delta_missing.join("\n- ")
            );
            self.append_log(&task.task_id, bug_notice.clone());
            let _ = self.flush_task_log_file(&task.task_id);
            self.append_session_message(
                session_id,
                ChatSender::Muse,
                bug_notice,
                Some(task.task_id.clone()),
                Vec::new(),
                false,
            );
        }

        let prepend_verdict = |hist: String| -> String {
            if verdict_handoff_block.is_empty() {
                hist
            } else if hist.trim().is_empty() {
                verdict_handoff_block.clone()
            } else {
                format!("{verdict_handoff_block}\n\n{hist}")
            }
        };
        let mut full_history_block = prepend_verdict(full_ctx.history_block);
        let mut delta_history_block = prepend_verdict(raw_delta_history_block);
        if quota_retry.is_some() {
            let mut checkpoint = "\n\n本步骤因额度限制中断，请核对已完成的工作，接续原步骤，避免重复操作。".to_owned();
            for action in previous_actions { checkpoint.push_str(&format!("\n- {action}")); }
            full_history_block.push_str(&checkpoint);
            delta_history_block.push_str(&checkpoint);
        }

        if force_fresh_session && quota_retry.is_none() {
            self.append_log(
                &task.task_id,
                format!(
                    "[独立审查] 步骤 {} ({}) 使用独立 CLI 会话执行审查（模型：{}，推理强度：{}）",
                    step.index,
                    step.agent.display_name(),
                    step.model.as_deref().unwrap_or("默认"),
                    step.effective_effort
                        .as_deref()
                        .unwrap_or_else(|| step.effort.as_cli_str()),
                ),
            );
        }

        let session_allowed = self.get_session_allowed_agents(session_id);
        let exec_ctx = StepExecutionContext {
            full_history_block,
            resume_session_id,
            delta_history_block,
            current_attachments: current_attachments.to_vec(),
            session_allowed_agents: session_allowed,
        };

        // Snapshot existing images before running step (workdir + resumed native image dir if any)
        let is_project_wd = self.is_session_bound_to_project(session_id);
        let mut before_img_roots = context::workdir_snapshot_roots(workdir, is_project_wd);
        before_img_roots.extend(context::agent_generated_image_dirs(
            step.agent,
            exec_ctx.resume_session_id.as_deref(),
        ));
        let before_img_snapshot = context::capture_image_snapshot(&before_img_roots);

        let started_at = Instant::now();
        let ticker_controller = self.clone();
        let ticker_run_id = run_id.clone();

        let ticker_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(PROGRESS_TICK_SECS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                // Elapsed time is live UI state. Only real task transitions need a checkpoint.
                ticker_controller.emit_progress(
                    &ticker_run_id,
                    LiveProgress::Elapsed(started_at.elapsed().as_secs()),
                );
            }
        });

        let ev_controller = self.clone();
        let ev_run_id = run_id.clone();
        let on_event = Arc::new(move |ev: ProcessEvent| {
            ev_controller.emit_progress(&ev_run_id, LiveProgress::Event(ev));
        });

        // Interactive approval callback -> expose PendingApproval to chat UI and await user click
        let ap_controller = self.clone();
        let ap_run_id = run_id.clone();
        let ap_sid = session_id.to_string();
        let ap_task_id = task.task_id.clone();
        let ap_agent = step.agent;
        let on_approval: agent::ApprovalCallback = Arc::new(move |prompt: ApprovalPrompt| {
            let ctrl = ap_controller.clone();
            let rid = ap_run_id.clone();
            let sid = ap_sid.clone();
            let tid = ap_task_id.clone();
            Box::pin(async move {
                let req_id = next_approval_id();
                let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
                {
                    let mut guard = ctrl.inner.lock().unwrap();
                    guard.pending_approvals.insert(req_id.clone(), tx);
                    if let Some(run) = guard.live_runs.iter_mut().find(|r| r.run_id == rid) {
                        run.pending_approval = Some(PendingApproval {
                            request_id: req_id.clone(),
                            run_id: rid.clone(),
                            session_id: sid,
                            agent: ap_agent,
                            tool_name: prompt.tool_name.clone(),
                            summary: prompt.summary.clone(),
                            detail: prompt.detail.clone(),
                        });
                    }
                }
                ctrl.append_log(&tid, format!("[权限请求] {}：{}", ap_agent.display_name(), prompt.summary));
                ctrl.emit_live_runs();

                let approved = rx.await.unwrap_or(false);
                {
                    let mut guard = ctrl.inner.lock().unwrap();
                    guard.pending_approvals.remove(&req_id);
                    if let Some(run) = guard.live_runs.iter_mut().find(|r| r.run_id == rid) {
                        if run
                            .pending_approval
                            .as_ref()
                            .map(|p| p.request_id == req_id)
                            .unwrap_or(false)
                        {
                            run.pending_approval = None;
                        }
                    }
                }
                ctrl.append_log(
                    &tid,
                    format!(
                        "[权限决定] {} -> {}（{}）",
                        prompt.summary,
                        if approved { "批准" } else { "拒绝" },
                        ap_agent.display_name()
                    ),
                );
                ctrl.emit_live_runs();
                approved
            })
        });

        // Persist native CLI session ID as soon as the CLI emits it so even if this turn times out
        // and its process tree is killed, sending "继续" next will resume the original CLI conversation.
        let ns_controller = self.clone();
        let ns_sid = session_id.to_string();
        let ns_agent = step.agent;
        let ns_has_lease = lease_info.is_some();
        let ns_anchor = exclude_msg_id
            .map(|s| s.to_string())
            .or_else(|| history_snapshot.last().map(|m| m.id.clone()));
        let on_native_session_id: agent::NativeSessionCallback = Arc::new(move |native_sid| {
            if ns_has_lease {
                ns_controller.save_native_session(&ns_sid, ns_agent, native_sid, ns_anchor.clone());
            }
        });
        let clear_controller = self.clone();
        let clear_session_id = session_id.to_string();
        let on_native_session_invalidated: agent::NativeSessionInvalidatedCallback = Arc::new(move |native_sid| {
            if ns_has_lease { clear_controller.clear_native_session(&clear_session_id, ns_agent, &native_sid)?; }
            Ok(())
        });

        let wd_enabled = router::get_watchdog_enabled();
        let wd_judge: agent::WatchdogJudgeCallback = Arc::new(move |input| {
            Box::pin(async move { crate::watchdog::evaluate_with_gemini(&input).await })
        });

        let wd_log_ctrl = self.clone();
        let wd_log_tid = task.task_id.clone();
        let on_log: agent::LogCallback = Arc::new(move |msg| {
            wd_log_ctrl.append_log(&wd_log_tid, msg);
        });

        let config_ctrl = self.clone();
        let config_run_id = run_id.clone();
        let config_session_id = session_id.to_string();
        let config_agent = step.agent;
        let on_execution_config = Arc::new(move |model: Option<String>, effort: String| {
            {
                let mut guard = config_ctrl.inner.lock().unwrap();
                if let Some(run) = guard.live_runs.iter_mut().find(|r| r.run_id == config_run_id) {
                    run.model = model.clone();
                    run.effort = Some(effort.clone());
                }
                if let Some(session) = guard.persisted.sessions.iter_mut().find(|s| s.id == config_session_id) {
                    session.last_execution = Some(format!("{} / {} / {}", config_agent.display_name(), model.as_deref().unwrap_or("CLI 默认模型"), effort));
                }
            }
            config_ctrl.emit_live_runs();
        });

        let hooks = StepHooks {
            codex_account: None,
            reported_model:Default::default(),
            quota_wait: Default::default(),
            quota_retry,
            on_event: Some(on_event),
            on_approval: Some(on_approval),
            on_native_session_id: Some(on_native_session_id),
            on_native_session_invalidated: Some(on_native_session_invalidated),
            watchdog_judge: Some(wd_judge),
            on_log: Some(on_log),
            on_execution_config: Some(on_execution_config),
            cancel_token: Some(cancel_token),
        };

        let policy = StepTimeoutPolicy {
            watchdog_enabled: wd_enabled,
            ..StepTimeoutPolicy::default()
        };

        let log_controller = self.clone();
        let log_tid = task.task_id.clone();
        let run_result = agent::run_step_with_hooks_and_policy(
            task,
            step,
            previous_outputs,
            &exec_ctx,
            cfg,
            workdir,
            &hooks,
            policy,
            move |msg| {
                log_controller.append_log(&log_tid, msg);
            },
        )
        .await;

        drop(cancel_guard);
        ticker_handle.abort();
        let elapsed = started_at.elapsed();
        let elapsed_secs = elapsed.as_secs();
        let elapsed_ms = elapsed.as_millis() as u64;

        // Capture any live events gathered so far in case of failure/timeout
        let live_events_fallback = {
            let guard = self.inner.lock().unwrap();
            guard
                .live_runs
                .iter()
                .find(|r| r.run_id == run_id)
                .map(|r| r.events.clone())
                .unwrap_or_default()
        };

        match run_result {
            Ok(mut res) => {
                // Remove live execution status immediately upon completion
                drop(live_guard);

                // Discover newly created/modified images from workdir & agent-native generated_images dirs
                let mut after_img_roots = context::workdir_snapshot_roots(workdir, is_project_wd);
                after_img_roots.extend(context::agent_generated_image_dirs(
                    step.agent,
                    res.native_session_id.as_deref(),
                ));
                let discovered_images =
                    context::diff_new_or_modified_images(&before_img_snapshot, &after_img_roots);

                // Record newly generated images as honest process events when not already mentioned
                for (img_idx, img_path) in discovered_images.iter().enumerate() {
                    let fname = img_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image");
                    let already_logged = res.process_events.iter().any(|ev| {
                        ev.title.contains(fname)
                            || ev
                                .detail
                                .as_deref()
                                .map(|d| d.contains(fname))
                                .unwrap_or(false)
                    });
                    if !already_logged {
                        res.process_events.push(ProcessEvent {
                            id: format!("gen-img-{img_idx}"),
                            kind: crate::models::ProcessEventKind::ToolCall,
                            title: format!("Generated image {fname}"),
                            detail: Some(img_path.display().to_string()),
                            status: crate::models::ProcessEventStatus::Done,
                            duration_ms: None,
                            timestamp: stream_parser::now_hms(),
                        });
                    }
                }

                // Guarantee at least one honest process record when CLI emitted no tool/thinking events
                res.process_events = stream_parser::ensure_non_empty_process_events(
                    res.process_events,
                    elapsed_secs,
                    elapsed_ms,
                );

                let reply_text = if res.output.trim().is_empty() {
                    "已完成".to_string()
                } else {
                    res.output.trim().to_string()
                };
                let input_att_paths: Vec<PathBuf> = current_attachments
                    .iter()
                    .map(|a| PathBuf::from(&a.file_path))
                    .collect();
                let reply_attachments = context::extract_reply_attachments_with_sources(
                    session_id,
                    &reply_text,
                    &res.process_events,
                    &discovered_images,
                    workdir,
                    &input_att_paths,
                    next_attachment_id,
                );

                // Write full process chain into task logs & logs/<task_id>.log
                let process_log_lines = stream_parser::format_events_for_log(&res.process_events);
                self.update_task(&task.task_id, |rec| {
                    let ts = now_str();
                    for pl in process_log_lines {
                        rec.logs.push(format!("[{ts}] {pl}"));
                    }
                    rec.logs.push(format!(
                        "[{ts}] 步骤 {} ({}) 完成（用时 {} 秒，原生续接：{}，过程事件：{} 条，提取附件：{} 个），输出：\n{}",
                        step.index,
                        step.agent.display_name(),
                        elapsed_secs,
                        if res.resumed_native_session { "是" } else { "否" },
                        res.process_events.len(),
                        reply_attachments.len(),
                        res.output
                    ));
                });
                let _ = self.flush_task_log_file(&task.task_id);
                {
                    let mut g=self.inner.lock().unwrap();
                    if let Some(b)=g.persisted.tasks.iter_mut().find(|r|r.task_id==task.task_id)
                        .and_then(|r|r.batches.last_mut()).filter(|b|b.matches(session_id,task)){
                        b.report(step.index,hooks.reported_model.lock().unwrap().clone());
                    }
                }
                let reply_msg_id = self.append_indexed_message(
                    session_id,
                    ChatSender::from(step.agent),
                    reply_text,
                    Some(task.task_id.clone()),
                    reply_attachments,
                    false,
                    res.process_events.clone(),
                    Some(elapsed_secs),
                    Some((task, step, res.has_final_reply.then(|| res.output.trim()))),
                );
                // Persist native CLI session ID & synced message watermark if we held the exclusive lease
                if lease_info.is_some() {
                    if let Some(ref native_sid) = res.native_session_id {
                        self.save_native_session(
                            session_id,
                            step.agent,
                            native_sid.clone(),
                            Some(reply_msg_id),
                        );
                    }
                }
                drop(lease_info);
                Ok(res)
            }
            Err(err) => {
                drop(live_guard);
                let process_log_lines = stream_parser::format_events_for_log(&live_events_fallback);
                if !process_log_lines.is_empty() {
                    self.update_task(&task.task_id, |rec| {
                        let ts = now_str();
                        for pl in process_log_lines {
                            rec.logs.push(format!("[{ts}] {pl}"));
                        }
                    });
                }
                if agent::is_step_timeout_error(&err) || agent::is_any_cancel_error(&err) {
                    self.append_log(&task.task_id, err.clone());
                    let _ = self.flush_task_log_file(&task.task_id);
                }
                let interrupted = agent::is_user_interrupted_error(&err);
                let preempted = agent::is_preempted_by_message_error(&err);
                drop(lease_info);
                let quota_wait = hooks.quota_wait.lock().unwrap().take();
                Err(StepFailure {
                    quota_wait,
                    agent: step.agent,
                    error: err,
                    process_events: live_events_fallback,
                    duration_secs: Some(elapsed_secs),
                    interrupted,
                    preempted,
                })
            }
        }
    }

    fn flush_task_log_file(&self, task_id: &str) -> PathBuf {
        let logs = {
            let guard = self.inner.lock().unwrap();
            guard
                .persisted
                .tasks
                .iter()
                .find(|t| t.task_id == task_id)
                .map(|t| t.logs.clone())
                .unwrap_or_default()
        };
        config::write_task_log_file(task_id, &logs)
    }
}

// A late receipt belongs to its original batch, even if a follow-up owns the task now.
pub(crate) fn apply_done_receipt(
    record: &mut TaskRecord,
    pending: &PendingDoneEmail,
    delivery: &str,
    updater: impl FnOnce(&mut TaskRecord),
) {
    Batch::delivery(record, pending, delivery);
    if record.pending_done.as_ref().is_some_and(|current| current.dispatch_email_id == pending.dispatch_email_id) {
        updater(record);
    }
}

fn append_poller_log_lines(lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let path = config::task_log_file_path("poller");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = now_str();
    let formatted: String = lines
        .iter()
        .map(|l| format!("[{ts}] {l}\n"))
        .collect();
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = file.write_all(formatted.as_bytes());
    }
}

fn resume_step_required(outputs: &mut Vec<CompletedStepOutput>, step_index: usize, is_review: bool) -> bool {
    if is_review {
        // A takeover can change the work; an earlier review cannot approve the new result.
        outputs.retain(|output| output.step_index != step_index);
        true
    } else {
        !outputs.iter().any(|output| output.step_index == step_index)
    }
}

fn bind_step_report_paths(task: &DispatchTask, original: &TaskStep, instruction: &mut String) {
    let paths = crate::artifact_acceptance::report_paths_for_step(task, original);
    if !paths.is_empty() && !paths.iter().all(|path| instruction.contains(path)) {
        instruction.push_str(&format!("\n\n本步骤指定的返回报告文件（接手或回退时沿用，不改用其他步骤的报告）：\n{}", paths.join("\n")));
    }
}

fn done_marker_covers_dispatch(sent: &DoneSentRecord, email_id: Option<&str>) -> bool {
    email_id.is_none() || sent.dispatch_email_id.as_deref() == email_id
}

fn mail_states(inner: &SharedInner, mail: &mail::FailedDispatchEmail) -> Vec<dispatch_fallback::MailState> {
    let state = &inner.persisted;
    let ids: Vec<_> = mail::candidate_ids(&mail.subject)
        .chain(mail::candidate_ids(&mail.raw_body))
        .chain(std::iter::once(mail.task_id.as_str()))
        .collect();
    state
        .tasks
        .iter()
        .filter(|r| ids.iter().any(|id| r.task_id.eq_ignore_ascii_case(id)))
        .map(|r| {
            use dispatch_fallback::MailStatus::*;
            let queued = mail_recovery::pending(r).is_some();
            let suspended = r.session_id.as_ref().and_then(|sid| inner.suspended_email_tasks.get(sid))
                .and_then(|list|list.iter().find(|s|s.task.task_id == r.task_id)).filter(|_| !queued);
            let status = match r.status {
                _ if queued => PendingQueued,
                _ if suspended.is_some() => Suspended,
                TaskStatus::Paused => Paused,
                TaskStatus::Interrupted => Interrupted,
                TaskStatus::Completed | TaskStatus::RetryingSend | TaskStatus::SendFailed => Completed,
                _ => Running,
            };
            let current = suspended.map(|s|(&s.task,s.resume_step_pos))
                .or_else(|| r.paused_state.as_ref().map(|p|(&p.task,p.failed_step_pos)));
            let step = current.and_then(|(t,pos)|t.steps.get(pos)).filter(|_| matches!(status, Paused|Suspended));
            dispatch_fallback::MailState {
                status, has_return_files: current.map_or_else(||r.batches.last().is_some_and(|b|b.explicit_files),|(t,_)|t.return_files.is_some()),
                id: r.task_id.clone(),
                paused_step: step.map(|s| s.index),
                agent: step.map(|s| s.agent.display_name().to_owned()),
            }
        })
        .collect()
}

fn resolve_email_takeover(
    task: &mut DispatchTask, paused: &PausedTaskState, allowed: &[AgentKind], caps: &[AgentCapability],
) -> Result<(), String> {
    let original = &paused.task.steps[paused.failed_step_pos];
    let request=task.takeover.get_or_insert(crate::models::EmailTakeover{
        step_index:original.index,agent:None,model:None,effort:None
    });
    if request.step_index != original.index {
        return Err(format!("指定接手第 {} 步，当前暂停在第 {} 步，请回复正确的步骤编号", request.step_index, original.index));
    }
    let agent = request.agent.unwrap_or(original.agent);
    if !allowed.contains(&agent) { return Err(format!("{} 未准入当前会话", agent.display_name())); }
    let (model, effort) = resolve_takeover_configuration(
        original, agent, request.model.clone(), request.effort.clone(), caps,
    )?;
    crate::parser::validate_ultra_step_subagent_policy(
        original.index,
        effort.as_deref(),
        original.effort,
        &[
            &original.instruction,
            &paused.task.requirements,
            &task.requirements,
            &task.description,
        ],
    )?;
    request.agent = Some(agent);
    request.model = model;
    request.effort = effort;
    if task.return_files.is_none() && !task.clear_return_files {
        task.return_files = paused.task.return_files.clone();
    }
    Ok(())
}

fn prepare_takeover(
    paused: &mut PausedTaskState,
    takeover_agent: AgentKind,
    chosen_model: Option<String>,
    chosen_effort: Option<String>,
    extra_instruction: Option<&str>,
    email_takeover: Option<&DispatchTask>,
) -> (String, DispatchTask) {
        // Use the same resolved files for step instructions, future pauses and DONE.
        if let Some(mail) = email_takeover {
            paused.task.return_files = mail.return_files.clone();
            paused.task.clear_return_files = mail.clear_return_files;
        }
        let task_id=&paused.task.task_id;
        let failed_pos=paused.failed_step_pos;
        let orig_step=paused.task.steps[failed_pos].clone();
        let takeover_notice = format_takeover_notice(
            &task_id,
            orig_step.index,
            takeover_agent,
            paused.failed_agent,
            &paused.failure_reason,
            chosen_model.as_deref(),
            chosen_effort.as_deref(),
        );

        paused.notes.push(takeover_notice.clone());

        // Compose handoff instruction for the takeover step (strictly factual, no extra review/optimization prompt)
        let mut takeover_instruction = format!(
            "请接手任务 {} 的第 {} 步继续完成（原执行方 {} 因故中断：{}）。请先基于本会话历史与工作区现有磁盘文件确认前序已做到哪一步，接着完成剩余工作，不要推倒重做。\n\n原步骤指令：{}",
            task_id,
            orig_step.index,
            paused.failed_agent.display_name(),
            truncate_single_line(&paused.failure_reason, 180),
            orig_step.instruction.trim()
        );
        if !paused.partial_progress_summary.is_empty() {
            takeover_instruction.push_str("\n\n前序执行方已记录的部分操作：\n");
            for item in &paused.partial_progress_summary {
                takeover_instruction.push_str(&format!("- {item}\n"));
            }
        }
        if let Some(ref extra) = extra_instruction {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                takeover_instruction.push_str(&format!("\n\n用户接手说明：{trimmed}"));
            }
        }
        bind_step_report_paths(&paused.task, &orig_step, &mut takeover_instruction);

        let takeover_step = TaskStep {
            index: orig_step.index,
            agent: takeover_agent,
            instruction: takeover_instruction,
            model: chosen_model,
            effort: chosen_effort.as_deref().map(EffortLevel::from_protocol).unwrap_or(orig_step.effort),
            effective_effort: chosen_effort,
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        };

        // Preserve original task steps for all remaining steps (`failed_pos + 1 ..`),
        // only overriding `failed_pos` with the takeover step.
        let mut resume_task = paused.task.clone();
        resume_task.steps[failed_pos] = takeover_step;
        // Takeover executes the failed step first, then any remaining steps sequentially
        // so review steps always run AFTER execution completes.
        if resume_task.mode == ExecutionMode::Parallel {
            resume_task.mode = ExecutionMode::Serial;
        }

        (takeover_notice,resume_task)
}

fn begin_paused_takeover(
    record: &mut TaskRecord,
    session_id: &str,
) -> Result<PausedTaskState, String> {
    if record.status != TaskStatus::Paused
        || record.session_id.as_deref() != Some(session_id)
        || !record
            .paused_state
            .as_ref()
            .is_some_and(|p| p.session_id == session_id && p.failed_step_pos < p.task.steps.len())
    {
        return Err("任务已不在本会话暂停状态，不能重复接手".into());
    }
    let paused = record.paused_state.take().unwrap();
    if let Some(batch) = record.batches.last_mut() {
        batch.control.clear_takeover();
        batch.control.generation += 1;
    } else {
        *record.legacy_generation.get_or_insert(0) += 1;
    }
    record.status = TaskStatus::Running;
    Ok(paused)
}

fn paused_task_for_takeover<'a>(
    state: &'a PersistedState,
    session_id: &str,
    task_id: &str,
) -> Result<&'a PausedTaskState, String> {
    state
        .tasks
        .iter()
        .find(|t| {
            t.task_id == task_id
                && t.session_id.as_deref() == Some(session_id)
                && t.status == TaskStatus::Paused
        })
        .and_then(|t| t.paused_state.as_ref())
        .filter(|paused| {
            paused.session_id == session_id && paused.failed_step_pos < paused.task.steps.len()
        })
        .ok_or_else(|| format!("任务 {task_id} 当前不是已暂停状态，无法接手"))
}

fn resolve_takeover_configuration(
    original: &TaskStep,
    agent: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    caps: &[AgentCapability],
) -> Result<(Option<String>, Option<String>), String> {
    let (default_effort, default_model) = router::resolve_effort_and_model(agent, None);
    let model = model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if agent == original.agent {
                original.model.clone()
            } else {
                default_model
            }
        });
    let changed = agent != original.agent || model != original.model;
    let explicit_effort = effort
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_ascii_lowercase());
    let mut chosen = explicit_effort.clone().or_else(|| {
        if agent == original.agent {
            original
                .effective_effort
                .clone()
                .or_else(|| Some(original.effort.as_cli_str().into()))
        } else {
            default_effort
        }
    });
    if let Some(cap) = caps.iter().find(|c| c.agent == agent) {
        let model_name = model.as_deref().unwrap_or("");
        let available = capabilities::efforts_for_model(cap, model_name);
        if !available.is_empty() && !chosen.as_ref().is_some_and(|e| available.contains(e)) {
            if explicit_effort.is_some() {
                return Err(format!(
                    "模型 {model_name} 不支持强度 {}",
                    chosen.as_deref().unwrap_or("")
                ));
            }
            chosen = capabilities::default_effort_for_model(cap, model_name);
        } else if available.is_empty()
            && (changed
                || explicit_effort.as_ref().is_some_and(|e| {
                    Some(e.as_str())
                        != original
                            .effective_effort
                            .as_deref()
                            .or(Some(original.effort.as_cli_str()))
                }))
        {
            return Err(format!(
                "模型 {model_name} 的合法推理强度尚未查询到，请刷新模型列表"
            ));
        }
    } else if changed {
        return Err("Agent 能力列表尚未查询到".into());
    }
    Ok((model, chosen))
}

pub fn build_dispatch_initial_logs_and_muse_text(
    now: &str,
    session_note: &str,
    project_note: Option<&str>,
    task: &DispatchTask,
    fallback_audit: Option<&FallbackAudit>,
) -> (Vec<String>, String) {
    let plan = match &task.takeover {
        None if task.steps.is_empty()=> "补充当前恢复步骤".into(),
        Some(request) => format!("接手第 {} 步，{}，模型 {}，强度 {}", request.step_index,
            request.agent.map(|a| a.display_name()).unwrap_or("原执行方"),
            request.model.as_deref().unwrap_or("沿用配置"), request.effort.as_deref().unwrap_or("沿用配置")),
        None => format!("{}，共 {} 步", task.mode.as_zh(), task.steps.len()),
    };
    let mut initial_logs = vec![format!("[{now}] 收到 DISPATCH 邮件，{session_note}，执行方式：{plan}")];
    if let Some(pnote) = project_note {
        initial_logs.push(format!("[{now}] [项目匹配] {pnote}"));
    }
    if let Some(request) = &task.takeover {
        if let Some(requested) = task.steps.first().and_then(|s| s.explicit_effort.as_deref()) {
            initial_logs.push(format!("[{now}] [推理强度] 接手第 {} 步请求 {}，映射为 {}",
                request.step_index, requested, request.effort.as_deref().unwrap_or(requested)));
        }
        if request.effort.as_deref().is_some_and(|e| e.trim().eq_ignore_ascii_case("ultra")) {
            initial_logs.push(format!("[{now}] [子智能体限制] 接手第 {} 步（ultra）已明确禁用 subagent", request.step_index));
        }
    } else {
        for step in &task.steps {
            if let Some(requested) = &step.explicit_effort {
                initial_logs.push(format!("[{now}] [推理强度] 步骤 {}（{}，模型 {}）请求 {}，映射为 {}", step.index, step.agent.display_name(), step.model.as_deref().unwrap_or("默认"), requested, step.effective_effort.as_deref().unwrap_or(requested)));
            }
            if step.is_ultra_effort() {
                initial_logs.push(format!("[{now}] [子智能体限制] 步骤 {}（ultra）已明确禁用 subagent", step.index));
            }
        }
    }
    if let Some(att_note) = format_dispatch_attachments_done_note(task) {
        initial_logs.push(format!("[{now}] [DISPATCH 附件] {att_note}"));
    }
    if let Some(audit) = fallback_audit {
        for line in audit.to_log_lines() {
            initial_logs.push(format!("[{now}] {line}"));
        }
    }

    let muse_summary = if task.description.trim().is_empty() {
        "（无任务描述）".to_string()
    } else {
        truncate_single_line(&task.description, 300)
    };
    let mut muse_text = format!("[{}] {}（{}）\n发送方式：{}",
        task.task_id, muse_summary, plan, task.send_mode.as_zh());
    if fallback_audit.is_some() || task.takeover.is_some() || task.return_files.is_some() || task.clear_return_files {
        if let Some(audit) = fallback_audit {
            muse_text.push_str(if audit.model_name.is_empty() {
                "（已按邮件内容推断）"
            } else { dispatch_fallback::FALLBACK_SESSION_NOTICE });
            muse_text.push_str(&format!("\n{}", audit.validation_result));
        }
        let mut details = vec![format!("{session_note}，{plan}，{}", task.send_mode.as_zh())];
        for step in task.steps.iter().filter(|_| task.takeover.is_none()) {
            details.push(format!("第 {} 步由 {} 执行「{}」，模型 {}，强度 {}", step.index,
                step.agent.display_name(), truncate_single_line(&step.instruction, 180),
                step.model.as_deref().unwrap_or("默认"),
                step.effective_effort.as_deref().unwrap_or(step.effort.as_cli_str())));
        }
        if let Some(project) = &task.project_name { details.push(format!("项目 {project}")); }
        if let Some(files) = &task.return_files {
            details.push(format!("返回文件 {}", match files {
                ReturnFilesSpec::ReviewNeeded => "审查所需".into(),
                ReturnFilesSpec::Explicit(paths) => paths.join("、"),
            }));
        } else if task.takeover.is_some() || task.clear_return_files {
            details.push("返回文件 无".into());
        }
        for detail in details {
            initial_logs.push(format!("[{now}] [邮件推断] {detail}"));
            muse_text.push_str(&format!("\n{detail}"));
        }
        muse_text.push_str("\n如需纠正，可在本会话发送更正指令，或用同一任务编号发新邮件。");
    }
    if let Some(att_line) = agent::format_dispatch_attachments_line(&task.dispatch_attachments) {
        muse_text.push('\n');
        muse_text.push_str(&att_line);
    }
    (initial_logs, muse_text)
}

/// Record a DISPATCH email parse/dispatch failure visibly in a session without polluting persisted `processed_email_ids`.
/// - If `failed.session_name` matches an existing session title, posts the error message directly into that session.
/// - Otherwise creates a new session titled `<task_id> 派发失败` so the failure is immediately visible at the top of the UI.
/// Returns `(target_session_id, log_lines)`.
pub fn record_failed_dispatch_in_state(
    persisted: &mut PersistedState,
    reported_failed_email_ids: &mut HashSet<String>,
    failed: &mail::FailedDispatchEmail,
    fallback_audit: Option<&FallbackAudit>,
) -> (String, Vec<String>) {
    reported_failed_email_ids.insert(failed.uid_key.clone());
    if let Some(ref mid) = failed.message_id {
        reported_failed_email_ids.insert(mid.clone());
    }

    let ts = now_str();
    let existing_session = persisted.tasks.iter().find(|t| t.task_id == failed.task_id)
        .and_then(|t| t.session_id.as_ref())
        .filter(|id| persisted.sessions.iter().any(|s| &s.id == *id)).cloned();
    let target_session_id = existing_session.or_else(|| failed
        .session_name
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .and_then(|req_name| {
            persisted
                .sessions
                .iter()
                .find(|s| s.title.trim() == req_name)
                .map(|s| s.id.clone())
        }))
        .or_else(|| {
            let title = format!("{} 派发失败", failed.task_id.trim());
            persisted.sessions.iter().find(|s| s.title == title
                && s.messages.iter().any(|m| m.task_id.as_ref() == Some(&failed.task_id)
                    && m.content.contains("DISPATCH 邮件解析/派发失败"))).map(|s| s.id.clone())
        })
        .unwrap_or_else(|| {
            let sid = next_session_id();
            let title = format!("{} 派发失败", failed.task_id.trim());
            persisted.sessions.insert(
                0,
                Session {
                    id: sid.clone(),
                    mobile_title: None,
                    title,
                    allowed_agents: AgentKind::all(),
                    created_at: ts.clone(),
                    updated_at: ts.clone(),
                    messages: Vec::new(),
                    native_sessions: HashMap::new(),
            last_execution: None,
                    running_count: 0,
                    queued_count: 0,
                    project_id: None,
                },
            );
            sid
        });

    let msg_content = format!(
        "[{}] DISPATCH 邮件解析/派发失败，任务未执行\n邮件主题：{}\n失败原因：{}\n邮件未标记为已处理。{}",
        failed.task_id, failed.subject, failed.error,
        if failed.sender.is_empty() { "" }
        else if failed.error.contains("返回文件") { "请用同一发件人回复原邮件，补正所指文件的绝对路径。" }
        else if failed.error.contains("接手人") || failed.error.contains("任务编号") || failed.error.contains("步骤编号") {
            "请用同一发件人回复原邮件，只需说明所问的编号、人选或步号。"
        } else { "" }
    );
    let msg = ChatMessage {
        id: next_message_id(),
        sender: ChatSender::Muse,
        content: msg_content,
        timestamp: ts.clone(),
        task_id: Some(failed.task_id.clone()),
        attachments: Vec::new(),
        is_status: false,
        process_events: Vec::new(),
        process_duration_secs: None,
        is_queued: false,
    };

    let mut new_notice = false;
    if let Some(sess) = persisted
        .sessions
        .iter_mut()
        .find(|s| s.id == target_session_id)
    {
        // Invalid mail stays retryable. Re-parsing it after restart should not duplicate
        // the same failure notice or move the old session above new work.
        if !sess.messages.iter().any(|m| m.sender == ChatSender::Muse
            && m.task_id == msg.task_id && m.content == msg.content) {
            new_notice = true;
            sess.messages.push(msg);
            sess.updated_at = ts.clone();
        }
    }

    let mut log_lines = vec![
        format!("[{ts}] DISPATCH 邮件解析/派发失败，任务未执行"),
        format!("[{ts}] 邮件主题: {}", failed.subject),
        format!("[{ts}] UID: {}", failed.uid_key),
        format!(
            "[{ts}] Message-ID: {}",
            failed.message_id.as_deref().unwrap_or("（无）")
        ),
        format!(
            "[{ts}] 目标会话提示: {}",
            failed.session_name.as_deref().unwrap_or("（未指定）")
        ),
        format!("[{ts}] 失败原因: {}", failed.error),
    ];
    if let Some(audit) = fallback_audit {
        for line in audit.to_log_lines() {
            log_lines.push(format!("[{ts}] {line}"));
        }
    }
    // write_task_log_file replaces its file. Keep the running task's history
    // when a follow-up cannot be parsed or the requested takeover is stale.
    if let Some(record) = persisted.tasks.iter_mut().find(|r| r.task_id == failed.task_id) {
        if new_notice {
            record.logs.extend(log_lines);
        }
        return (target_session_id, record.logs.clone());
    }
    if !failed.body_preview.trim().is_empty() {
        log_lines.push(format!("[{ts}] 邮件正文预览:\n{}", failed.body_preview));
    }

    (target_session_id, log_lines)
}

pub fn resolve_or_create_session_in_list(
    sessions: &mut Vec<Session>,
    task: &DispatchTask,
) -> (String, String, Vec<AgentKind>, bool) {
    let mut empty_projects = Vec::new();
    let (id, title, allowed, existed, _) =
        resolve_or_create_session_in_list_with_projects(sessions, &mut empty_projects, task);
    (id, title, allowed, existed)
}

fn normalize_dir_key(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>'))
        .trim_start_matches(r"\\?\")
        .replace('/', "\\");
    let trimmed = cleaned.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!("{trimmed}\\").to_ascii_lowercase()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Resolve or create a session for a DISPATCH task, applying optional `项目` matching rules:
/// - Existing session matched by `会话` title: keeps its existing `project_id` (`项目` ignored).
/// - New session with `会话` + `项目`: titled by `会话`, matched by exact project name or local folder path.
/// - New session with `项目` only (no `会话`): titled by `task_id`, bound to matched project.
/// - If `项目` is an existing local directory not yet in `projects`, automatically registers it and binds the session.
/// - Missing project/path: still creates unbound session and returns a non-failing note for DONE.
/// - No `项目`: identical to previous behavior.
pub fn resolve_or_create_session_in_list_with_projects(
    sessions: &mut Vec<Session>,
    projects: &mut Vec<Project>,
    task: &DispatchTask,
) -> (String, String, Vec<AgentKind>, bool, Option<String>) {
    let requested_name = task
        .session_name
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    if let Some(name) = requested_name {
        if let Some(existing) = sessions.iter().find(|s| s.title.trim() == name) {
            let allowed = normalize_allowed_agents(Some(existing.allowed_agents.clone()));
            return (
                existing.id.clone(),
                existing.title.clone(),
                allowed,
                true,
                None,
            );
        }
    }

    let requested_project = task
        .project_name
        .as_deref()
        .map(|s| s.trim().trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>')))
        .filter(|s| !s.is_empty());

    let new_title = if let Some(name) = requested_name {
        name.to_string()
    } else if requested_project.is_some() {
        task.task_id.trim().to_string()
    } else {
        default_dispatch_session_title(&task.task_id, &task.description)
    };

    let (bound_project_id, project_note) = if let Some(req_proj) = requested_project {
        // 1. Exact project name match first
        let matched: Vec<&Project> = projects
            .iter()
            .filter(|p| p.name.trim() == req_proj)
            .collect();
        if let Some(first) = matched.first() {
            let note = if matched.len() > 1 {
                format!(
                    "存在同名项目“{req_proj}”，已取第一个（路径：{}）",
                    first.path
                )
            } else {
                format!("项目：{req_proj}（路径：{}）", first.path)
            };
            (Some(first.id.clone()), Some(note))
        } else if let Some(local_dir) = context::parse_local_file_path(req_proj)
            .or_else(|| {
                let p = PathBuf::from(req_proj);
                if p.is_absolute() {
                    Some(p)
                } else {
                    None
                }
            })
        {
            // 2. Local directory path match (existing project or auto-register if directory exists on disk)
            let target_key = normalize_dir_key(&local_dir.display().to_string());
            if let Some(existing_proj) = projects
                .iter()
                .find(|p| normalize_dir_key(&p.path) == target_key)
            {
                let note = format!("项目：{}（路径：{}）", existing_proj.name, existing_proj.path);
                (Some(existing_proj.id.clone()), Some(note))
            } else if local_dir.is_dir() {
                let clean_path = local_dir
                    .display()
                    .to_string()
                    .trim_end_matches(['\\', '/'])
                    .to_string();
                let final_path = if clean_path.len() == 2 && clean_path.ends_with(':') {
                    format!("{clean_path}\\")
                } else {
                    clean_path
                };
                let folder_name = Path::new(&final_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| final_path.clone());
                let new_proj = Project {
                    id: next_project_id(),
                    name: folder_name.clone(),
                    path: final_path.clone(),
                    created_at: now_str(),
                };
                let pid = new_proj.id.clone();
                projects.push(new_proj);
                let note = format!("已按路径自动添加并归属项目“{folder_name}”（路径：{final_path}）");
                (Some(pid), Some(note))
            } else {
                (
                    None,
                    Some(format!("项目“{req_proj}”不存在，会话未归属项目")),
                )
            }
        } else {
            (
                None,
                Some(format!("项目“{req_proj}”不存在，会话未归属项目")),
            )
        }
    } else {
        (None, None)
    };

    let allowed = normalize_allowed_agents(task.allowed_agents.clone());
    let id = next_session_id();
    let now = now_str();
    let sess = Session {
        id: id.clone(),
        title: new_title.clone(),
        mobile_title: None,
        allowed_agents: allowed.clone(),
        created_at: now.clone(),
        updated_at: now,
        messages: Vec::new(),
        native_sessions: HashMap::new(),
            last_execution: None,
        running_count: 0,
        queued_count: 0,
        project_id: bound_project_id,
    };
    sessions.insert(0, sess);
    (id, new_title, allowed, false, project_note)
}

pub fn add_project_in_state(
    state: &mut PersistedState,
    raw_path: String,
    raw_name: Option<String>,
) -> Result<Project, String> {
    let trimmed_path = raw_path.trim().trim_end_matches(['\\', '/']).to_string();
    let check_path = if trimmed_path.len() == 2 && trimmed_path.ends_with(':') {
        format!("{trimmed_path}\\")
    } else {
        trimmed_path.clone()
    };
    let dir = Path::new(&check_path);
    if check_path.is_empty() || !dir.is_dir() {
        return Err("所选路径不是有效的本地文件夹".to_string());
    }

    let normalized_key = check_path.replace('/', "\\").to_ascii_lowercase();
    if state
        .projects
        .iter()
        .any(|p| p.path.replace('/', "\\").to_ascii_lowercase() == normalized_key)
    {
        return Err("该项目文件夹已存在于项目列表中".to_string());
    }

    let default_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| check_path.clone());
    let name = raw_name
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or(default_name);

    let proj = Project {
        id: next_project_id(),
        name,
        path: check_path,
        created_at: now_str(),
    };
    state.projects.push(proj.clone());
    Ok(proj)
}

/// Remove project from state ONLY — never touches disk files or folders.
/// Clears `project_id` on all sessions previously attached to this project.
pub fn delete_project_in_state(state: &mut PersistedState, project_id: &str) -> Result<(), String> {
    let before = state.projects.len();
    state.projects.retain(|p| p.id != project_id);
    if state.projects.len() == before {
        return Err("未找到指定项目".to_string());
    }
    for sess in &mut state.sessions {
        if sess.project_id.as_deref() == Some(project_id) {
            sess.project_id = None;
        }
    }
    Ok(())
}

pub fn set_session_project_in_state(
    state: &mut PersistedState,
    session_id: &str,
    project_id: Option<String>,
) -> Result<(), String> {
    let normalized_pid = project_id
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    if let Some(ref pid) = normalized_pid {
        if !state.projects.iter().any(|p| p.id == *pid) {
            return Err("目标项目不存在".to_string());
        }
    }
    let sess = state
        .sessions
        .iter_mut()
        .find(|s| s.id == session_id)
        .ok_or_else(|| "未找到指定会话".to_string())?;
    if sess.project_id != normalized_pid {
        sess.project_id = normalized_pid;
        // Clear native CLI resume handles since the working directory changed; full shared history stays intact.
        sess.native_sessions.clear();
    }
    Ok(())
}

pub fn resolve_session_workdir_in_state(state: &PersistedState, session_id: &str) -> PathBuf {
    if let Some(sess) = state.sessions.iter().find(|s| s.id == session_id) {
        if let Some(ref pid) = sess.project_id {
            if let Some(proj) = state.projects.iter().find(|p| p.id == *pid) {
                let p = PathBuf::from(&proj.path);
                if p.is_dir() {
                    return p;
                }
            }
        }
    }
    default_workdir()
}

/// Result of saving incoming DISPATCH email attachments to disk.
#[derive(Debug, Clone, Default)]
pub struct DispatchAttachmentSaveResult {
    pub saved: Vec<SavedDispatchAttachment>,
    pub notes: Vec<String>,
    pub total_count: usize,
}

/// Resolve the target directory for saving DISPATCH email attachments:
/// 1. Prefer the project directory root specified in DISPATCH `项目` (by project name or local path).
/// 2. Otherwise, if the resolved session is bound to a project directory, use that project root.
/// 3. Otherwise (no project), use `<data_dir>/attachments/<session_id>/<task_id>/input`.
pub fn resolve_dispatch_attachment_dir_in_state(
    state: &PersistedState,
    session_id: &str,
    task: &DispatchTask,
) -> PathBuf {
    if let Some(req_proj) = task
        .project_name
        .as_deref()
        .map(|s| s.trim().trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>')))
        .filter(|s| !s.is_empty())
    {
        if let Some(proj) = state.projects.iter().find(|p| p.name.trim() == req_proj) {
            let dir = PathBuf::from(&proj.path);
            if dir.is_dir() {
                return dir;
            }
        }
        if let Some(local_dir) = context::parse_local_file_path(req_proj).or_else(|| {
            let p = PathBuf::from(req_proj);
            if p.is_absolute() {
                Some(p)
            } else {
                None
            }
        }) {
            if local_dir.is_dir() {
                return local_dir;
            }
        }
    }

    if let Some(sess) = state.sessions.iter().find(|s| s.id == session_id) {
        if let Some(ref pid) = sess.project_id {
            if let Some(proj) = state.projects.iter().find(|p| p.id == *pid) {
                let dir = PathBuf::from(&proj.path);
                if dir.is_dir() {
                    return dir;
                }
            }
        }
    }

    config::task_input_attachments_dir(session_id, &task.task_id)
}

fn sanitize_dispatch_attachment_filename(raw: &str) -> String {
    let base = raw
        .trim()
        .rsplit(|c| c == '/' || c == '\\')
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or("attachment.bin");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "attachment.bin".to_string();
    }
    if trimmed.chars().count() <= 180 {
        return trimmed.to_string();
    }
    let p = Path::new(trimmed);
    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        let ext_len = ext.chars().count();
        if ext_len < 32 {
            let stem_budget = 180usize.saturating_sub(ext_len + 1).max(1);
            let stem: String = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment")
                .chars()
                .take(stem_budget)
                .collect();
            return format!("{stem}.{ext}");
        }
    }
    trimmed.chars().take(180).collect()
}

fn apply_gmail_attachment_safety_rename(clean_name: &str) -> (String, bool) {
    let ext = Path::new(clean_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_blocked_exec = matches!(ext.as_str(), "exe" | "dll" | "msi");
    if is_blocked_exec || done_bundle::GMAIL_BLOCKED_SCRIPT_EXTS.contains(&ext.as_str()) {
        (format!("{clean_name}.txt"), true)
    } else {
        (clean_name.to_string(), false)
    }
}

fn candidate_name_with_suffix(base_name: &str, suffix_num: usize) -> String {
    let p = Path::new(base_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    match p.extension().and_then(|e| e.to_str()).filter(|e| !e.is_empty()) {
        Some(ext) => format!("{stem}_{suffix_num}.{ext}"),
        None => format!("{stem}_{suffix_num}"),
    }
}

/// Save incoming DISPATCH MIME attachments into `target_dir`:
/// - Never overwrites existing files (auto-renames with `_1`, `_2`, ...).
/// - Enforces `max_total_bytes` (20 MB in production): keeps prefix that fits, records skipped remainder in notes.
/// - Renames Gmail-blocked script/executable extensions (`.exe`, `.ps1`, `.bat`, etc.) by appending `.txt` and records a note.
/// - Never fails the task on attachment I/O or limit issues.
pub fn save_dispatch_attachments_with_limit(
    attachments: &[IncomingEmailAttachment],
    target_dir: &Path,
    max_total_bytes: u64,
) -> DispatchAttachmentSaveResult {
    let total_count = attachments.len();
    if total_count == 0 {
        return DispatchAttachmentSaveResult::default();
    }

    let abs_dir = if target_dir.is_absolute() {
        target_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(target_dir))
            .unwrap_or_else(|_| target_dir.to_path_buf())
    };
    let abs_dir = PathBuf::from(
        abs_dir
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string(),
    );

    if let Err(e) = fs::create_dir_all(&abs_dir) {
        return DispatchAttachmentSaveResult {
            saved: Vec::new(),
            notes: vec![format!("创建 DISPATCH 附件保存目录失败（{e}），未保存附件")],
            total_count,
        };
    }

    let mut saved = Vec::new();
    let mut notes = Vec::new();
    let mut renamed_for_safety = Vec::new();
    let mut skipped_over_limit = Vec::new();
    let mut saved_total_bytes: u64 = 0;
    let mut limit_exceeded = false;

    for att in attachments {
        let att_size = att.data.len() as u64;
        let orig_display = if att.file_name.trim().is_empty() {
            "attachment.bin"
        } else {
            att.file_name.trim()
        };

        if limit_exceeded || saved_total_bytes.saturating_add(att_size) > max_total_bytes {
            limit_exceeded = true;
            skipped_over_limit.push(format!(
                "{orig_display}（{}）",
                done_bundle::format_bytes_human(att_size)
            ));
            continue;
        }

        let clean_name = sanitize_dispatch_attachment_filename(orig_display);
        let (base_name, was_safety_renamed) = apply_gmail_attachment_safety_rename(&clean_name);

        let mut written: Option<(String, PathBuf)> = None;
        let mut write_err: Option<String> = None;

        for attempt in 0..10_000usize {
            let candidate_name = if attempt == 0 {
                base_name.clone()
            } else {
                candidate_name_with_suffix(&base_name, attempt)
            };
            let candidate_path = abs_dir.join(&candidate_name);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate_path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    match f.write_all(&att.data) {
                        Ok(()) => {
                            written = Some((candidate_name, candidate_path));
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&candidate_path);
                            write_err = Some(e.to_string());
                        }
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    write_err = Some(e.to_string());
                    break;
                }
            }
        }

        match written {
            Some((final_name, final_path)) => {
                saved_total_bytes = saved_total_bytes.saturating_add(att_size);
                if was_safety_renamed {
                    renamed_for_safety.push(format!("{clean_name} -> {final_name}"));
                }
                saved.push(SavedDispatchAttachment {
                    original_name: orig_display.to_string(),
                    saved_name: final_name,
                    saved_path: final_path.display().to_string(),
                    size_bytes: att_size,
                    renamed_for_safety: was_safety_renamed,
                });
            }
            None => {
                let err_msg = write_err.unwrap_or_else(|| "文件名冲突次数过多".to_string());
                notes.push(format!(
                    "保存 DISPATCH 附件 {orig_display} 失败（{err_msg}），已跳过"
                ));
            }
        }
    }

    if !renamed_for_safety.is_empty() {
        notes.push(format!(
            "为安全与兼容 Gmail 附件策略，已为脚本/可执行附件追加 .txt 后缀（内容未改动）：{}",
            renamed_for_safety.join("、")
        ));
    }
    if !skipped_over_limit.is_empty() {
        notes.push(format!(
            "DISPATCH 附件总大小超出 {} 上限，已保存前 {} 个，其余 {} 个未保存：{}",
            done_bundle::format_bytes_human(max_total_bytes),
            saved.len(),
            skipped_over_limit.len(),
            skipped_over_limit.join("、")
        ));
    }

    DispatchAttachmentSaveResult {
        saved,
        notes,
        total_count,
    }
}

/// Save `task.raw_attachments` in-place using state-resolved project/session input directory.
pub fn apply_dispatch_attachments_in_state(
    state: &PersistedState,
    session_id: &str,
    task: &mut DispatchTask,
) {
    let raw = std::mem::take(&mut task.raw_attachments);
    if raw.is_empty() {
        return;
    }
    let target_dir = resolve_dispatch_attachment_dir_in_state(state, session_id, task);
    let res = save_dispatch_attachments_with_limit(
        &raw,
        &target_dir,
        done_bundle::MAX_DONE_ATTACH_BYTES,
    );
    task.dispatch_attachments = res.saved;
    task.dispatch_attachment_notes = res.notes;
    task.dispatch_attachment_total_count = res.total_count;
}

/// Format the DONE remark segment summarizing received DISPATCH attachments (count, saved paths, and any cap/rename notes).
pub fn format_dispatch_attachments_done_note(task: &DispatchTask) -> Option<String> {
    if task.dispatch_attachment_total_count == 0
        && task.dispatch_attachments.is_empty()
        && task.dispatch_attachment_notes.is_empty()
    {
        return None;
    }

    let total = task
        .dispatch_attachment_total_count
        .max(task.dispatch_attachments.len());
    let main_part = if !task.dispatch_attachments.is_empty() {
        let items: Vec<String> = task
            .dispatch_attachments
            .iter()
            .map(|a| {
                let sz = done_bundle::format_bytes_human(a.size_bytes);
                if a.saved_name != a.original_name {
                    format!("{}（{}，原文件名：{}）", a.saved_path, sz, a.original_name)
                } else {
                    format!("{}（{}）", a.saved_path, sz)
                }
            })
            .collect();
        if task.dispatch_attachments.len() == total {
            format!("DISPATCH 附件：共 {total} 个，已保存到 {}", items.join("、"))
        } else {
            format!(
                "DISPATCH 附件：共 {total} 个，已保存 {} 个到 {}",
                task.dispatch_attachments.len(),
                items.join("、")
            )
        }
    } else {
        format!("DISPATCH 附件：共 {total} 个，未保存（0 个）")
    };

    if task.dispatch_attachment_notes.is_empty() {
        Some(main_part)
    } else {
        Some(format!(
            "{main_part}；{}",
            task.dispatch_attachment_notes.join("；")
        ))
    }
}

fn save_uploaded_attachments(
    session_id: &str,
    uploads: &[AttachmentUpload],
) -> Result<Vec<Attachment>, String> {
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    let dir = config::session_attachments_dir(session_id);
    fs::create_dir_all(&dir).map_err(|e| format!("创建附件目录失败: {e}"))?;

    let mut out = Vec::with_capacity(uploads.len());
    for up in uploads {
        let bytes = context::decode_base64(&up.data_base64)
            .map_err(|e| format!("解码附件 {} 失败: {e}", up.file_name))?;
        let att_id = next_attachment_id();
        let orig_name = if up.file_name.trim().is_empty() {
            "attachment.bin".to_string()
        } else {
            up.file_name.trim().to_string()
        };
        let safe_name = config::sanitize_path_segment(&orig_name);
        let disk_path = dir.join(format!("{att_id}_{safe_name}"));
        fs::write(&disk_path, &bytes)
            .map_err(|e| format!("保存附件 {} 到本地失败: {e}", orig_name))?;

        let mime_type = context::guess_mime_type(&orig_name, &up.mime_type);
        let is_image = context::is_image_file(&orig_name, &mime_type);
        out.push(Attachment {
            id: att_id,
            file_name: orig_name,
            file_path: disk_path.display().to_string(),
            mime_type,
            size_bytes: bytes.len() as u64,
            is_image,
            source_paths: Vec::new(),
        });
    }
    Ok(out)
}

/// Validate that a requested attachment path resides strictly inside Harness's attachments root directory.
pub fn validate_attachment_path(raw_path: &str) -> Result<PathBuf, String> {
    let target = Path::new(raw_path);
    if !target.is_file() {
        return Err("附件文件不存在".to_string());
    }
    let canonical_target = fs::canonicalize(target).map_err(|e| format!("读取附件路径失败: {e}"))?;
    let root = config::attachments_root_dir();
    let canonical_root = fs::canonicalize(&root).map_err(|e| format!("附件根目录不存在: {e}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("无权访问附件目录之外的文件".to_string());
    }
    Ok(canonical_target)
}

// Validate before session creation, attachment writes or queue changes.
fn validate_dispatch_admission(task: &DispatchTask, session: Option<&Session>) -> Result<Vec<AgentKind>, String> {
    let allowed = normalize_allowed_agents(session.map(|s| s.allowed_agents.clone())
        .or_else(|| task.allowed_agents.clone()));
    if allowed.is_empty() {
        return Err("本会话没有可用的执行成员，请新建会话".into());
    }
    for step in &task.steps {
        if !step.auto_routed && !allowed.contains(&step.agent) {
            return Err(format!("步骤 {} 的 {} 未准入本会话（准入：{}）",
                step.index, step.agent.display_name(), format_allowed_agents_zh(&allowed)));
        }
    }
    Ok(allowed)
}

fn normalize_allowed_agents(raw: Option<Vec<AgentKind>>) -> Vec<AgentKind> {
    let Some(list) = raw.filter(|list| !list.is_empty()) else {
        return AgentKind::all();
    };
    let mut out = Vec::new();
    for a in list {
        if a.executable() && !out.contains(&a) {
            out.push(a);
        }
    }
    // A disabled-only historical roster is closed, never an implicit wildcard.
    out
}

pub(crate) fn derive_new_session_titles(
    cfg: &AppConfig,
    explicit_title: Option<&str>,
    content: &str,
    uploads: &[AttachmentUpload],
) -> (String, String) {
    if let Some(t) = explicit_title.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return (t.to_string(), clean_mobile(cfg, t));
    }
    let cleaned = parse_agent_mention(content)
        .map(|(_, s)| if s.is_empty() { content.to_string() } else { s })
        .unwrap_or_else(|| content.to_string());
    let single = cleaned
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let source = if single.is_empty() {
        uploads.first()
            .map(|u| u.file_name.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("新对话")
    } else {
        &single
    };
    let mobile = clean_mobile(cfg, source);
    (source.chars().take(20).collect(), mobile.chars().take(20).collect())
}

pub(crate) fn dispatch_mobile_title(cfg: &AppConfig, task: &DispatchTask, title: &str) -> String {
    if task.session_name.as_deref().is_some_and(|s| !s.trim().is_empty()) || title == task.task_id.trim() {
        return clean_mobile(cfg, title);
    }
    default_dispatch_session_title(
        &clean_mobile(cfg, &task.task_id),
        &clean_mobile(cfg, &task.description),
    )
}

fn default_dispatch_session_title(task_id: &str, description: &str) -> String {
    let desc_single = description
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if desc_single.is_empty() {
        task_id.trim().to_string()
    } else {
        let short: String = desc_single.chars().take(20).collect();
        format!("{} {}", task_id.trim(), short)
    }
}

fn format_allowed_agents_zh(allowed: &[AgentKind]) -> String {
    allowed
        .iter()
        .map(|a| a.display_name())
        .collect::<Vec<_>>()
        .join("、")
}

fn default_workdir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile);
        if p.is_dir() {
            return p;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Determine whether a DISPATCH step is a dedicated review/acceptance step.
/// Explicitly excludes gated/post-review execution steps (e.g. T035 Step 5: "仅当 GPT 审查通过时执行清理与 GitHub 上传")
/// or fix steps ("修复审查指出的问题") so only true review steps are flagged.
pub fn is_review_step(step: &TaskStep) -> bool {
    let mut cleaned = step.instruction.to_ascii_lowercase();
    // Strip conditional/gating/post-review reference phrases so mentioning a prior review does not turn
    // an execution/cleanup/upload step into a review step.
    const NON_REVIEW_REF_PHRASES: &[&str] = &[
        "不设审查",
        "无需审查",
        "不做审查",
        "跳过审查",
        "不需要审查",
        "若审查通过",
        "如果审查通过",
        "当审查通过",
        "仅当审查通过",
        "审查通过时",
        "审查通过后",
        "审查通过才",
        "审查通过再",
        "审查结论通过",
        "审查结论为通过",
        "审查未通过",
        "审查不通过",
        "根据审查结论",
        "依据审查结论",
        "按审查结论",
        "根据审查意见",
        "依据审查意见",
        "按审查意见",
        "根据审查",
        "依据审查",
        "按审查",
        "修复审查",
        "整改审查",
        "审查指出",
        "审查意见",
        "审查发现",
        "审查问题",
        "审查报告",
        "审查结论文件",
        "验收通过时",
        "验收通过后",
        "验收通过才",
        "after review passes",
        "if review passes",
        "when review passes",
        "based on review",
    ];
    for phrase in NON_REVIEW_REF_PHRASES {
        cleaned = cleaned.replace(phrase, " ");
    }

    let review_keywords = [
        "审查",
        "验收",
        "评审",
        "复核",
        "检查代码",
        "review",
        "audit",
    ];
    review_keywords.iter().any(|kw| cleaned.contains(kw))
}

/// Identify all 1-based `step.index` values in a DISPATCH task that are dedicated review steps.
/// Execution steps (even if taken over by GPT) are NEVER treated as review steps.
pub fn identify_review_step_indices(task: &DispatchTask) -> Vec<usize> {
    task.steps.iter().filter(|s| is_review_step(s)).map(|s| s.index).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewVerdictDetails {
    pub verdict: &'static str,
    pub raw_conclusion_line: String,
    pub reason: String,
}

fn contains_ascii_word(haystack_upper: &str, word_upper: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut from = 0usize;
    while let Some(rel) = haystack_upper[from..].find(word_upper) {
        let start = from + rel;
        let end = start + word_upper.len();
        from = end;
        let left_ok = haystack_upper[..start]
            .chars()
            .next_back()
            .map(|c| !is_ident(c))
            .unwrap_or(true);
        let right_ok = haystack_upper[end..]
            .chars()
            .next()
            .map(|c| !is_ident(c))
            .unwrap_or(true);
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

fn evaluate_conclusion_fragment(text: &str) -> Option<&'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    // 1. Explicit uncertain / unconfirmed verdict MUST be respected first
    if trimmed.contains("未明确")
        || trimmed.contains("暂不明确")
        || trimmed.contains("无法确认")
        || trimmed.contains("未获取到")
        || contains_ascii_word(&upper, "UNCLEAR")
        || contains_ascii_word(&upper, "UNKNOWN")
    {
        return Some("未明确");
    }
    // 2. Negative verdict checked BEFORE positive so "不通过" is never matched as "通过"
    if trimmed.contains("不通过")
        || trimmed.contains("未通过")
        || trimmed.contains("无法通过")
        || trimmed.contains("不同意通过")
        || contains_ascii_word(&upper, "FAIL")
        || contains_ascii_word(&upper, "FAILED")
        || contains_ascii_word(&upper, "REJECT")
        || contains_ascii_word(&upper, "REJECTED")
        || upper.contains("NOT PASS")
    {
        return Some("不通过");
    }
    // 3. Explicit positive verdict
    if trimmed.contains("通过")
        || contains_ascii_word(&upper, "PASS")
        || contains_ascii_word(&upper, "PASSED")
        || contains_ascii_word(&upper, "APPROVED")
    {
        return Some("通过");
    }
    None
}

/// Extract the first sentence/clause after a conclusion label so trailing prose
/// (such as "原有离线测试独立重跑 7/7 通过") cannot pollute verdict evaluation.
fn take_conclusion_clause(after_colon: &str) -> &str {
    let trimmed = after_colon.trim();
    if let Some(pos) = trimmed.find(|c: char| matches!(c, '。' | '\n' | ';' | '；')) {
        trimmed[..pos].trim()
    } else {
        trimmed
    }
}

/// Evaluate a standalone (unlabeled) verdict line such as `不通过（B，需定向修订）`, `C，不通过`,
/// `通过（A）`, `PASS`, `FAIL`, `未明确`.
/// Deliberately rejects incidental lines like `7/7 通过`, `单元测试全部通过`, `仅当审查通过时`.
fn evaluate_standalone_verdict_line(cleaned_line: &str) -> Option<&'static str> {
    let trimmed = cleaned_line
        .trim()
        .trim_matches(|c: char| matches!(c, '。' | '.' | '!' | '！' | ' ' | '\t'));
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return None;
    }

    // Strip optional leading grade prefix like "A，" / "B," / "C，" / "A级：" / "C "
    let mut core = trimmed;
    let bytes = core.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'A'..=b'F' | b'a'..=b'f') {
        let rest = &core[1..];
        for sep in ["，", ",", "、", "：", ":", " ", "（", "(", "级：", "级:", "级 "] {
            if let Some(after) = rest.strip_prefix(sep) {
                core = after.trim_start();
                break;
            }
        }
    }

    let upper = core.to_ascii_uppercase();
    if core.starts_with("未明确") || core.starts_with("暂不明确") {
        return Some("未明确");
    }
    if core.starts_with("不通过")
        || core.starts_with("未通过")
        || core.starts_with("无法通过")
        || upper == "FAIL"
        || upper.starts_with("FAIL:")
        || upper.starts_with("FAIL：")
        || upper.starts_with("FAIL（")
        || upper.starts_with("FAIL(")
        || upper == "REJECT"
        || upper == "REJECTED"
        || upper.starts_with("REJECT:")
        || upper.starts_with("REJECT：")
    {
        return Some("不通过");
    }
    if core.starts_with("通过")
        || upper == "PASS"
        || upper.starts_with("PASS:")
        || upper.starts_with("PASS：")
        || upper.starts_with("PASS（")
        || upper.starts_with("PASS(")
        || upper == "APPROVED"
        || upper.starts_with("APPROVED:")
        || upper.starts_with("APPROVED：")
    {
        return Some("通过");
    }
    None
}

/// Extract structured review verdict details (verdict + verbatim conclusion line + one-sentence reason)
/// STRICTLY from explicit conclusion lines of a dedicated review step's raw output.
/// NEVER scans arbitrary summary prose for "通过" (so "7/7 通过" never produces a false positive).
/// Returns verdict = "未明确" whenever no explicit conclusion line is found.
pub fn extract_review_verdict_details(output: &str) -> ReviewVerdictDetails {
    let normalized = output.replace("\r\n", "\n");
    #[derive(serde::Deserialize)]
    struct Verdict {
        verdict: String,
        reason: Option<String>,
    }
    // Parse complete JSON objects only. A quoted example or a nested key cannot approve a task.
    let mut result: Option<ReviewVerdictDetails> = None;
    let mut block = String::new();
    for line in normalized.lines().map(str::trim) {
        if block.is_empty() && !line.starts_with('{') && line != "[" { continue; }
        if block.len() > 32768 { block.clear(); continue; }
        block.push_str(line);
        block.push('\n');
        if !line.ends_with(['}', ']']) { continue; }
        let value = match serde_json::from_str::<serde_json::Value>(&block) {
            Ok(v) => v,
            Err(e) if e.is_eof() => continue,
            Err(_) => { block.clear(); continue; }
        };
        let raw = std::mem::take(&mut block);
        if value.get("verdict").is_none() { continue; }
        // The typed decoder rejects duplicate keys instead of accepting the last verdict.
        let Ok(fields) = serde_json::from_str::<Verdict>(&raw) else {
            return ReviewVerdictDetails {
                verdict: "未明确",
                raw_conclusion_line: value.to_string(),
                reason: "结构化审查字段重复或类型错误".into(),
            };
        };
        let verdict = match fields.verdict.trim().to_ascii_lowercase().as_str() {
            "通过" | "pass" => "通过",
            "不通过" | "fail" => "不通过",
            _ => "未明确",
        };
        let mut details = ReviewVerdictDetails {
            verdict,
            raw_conclusion_line: value.to_string(),
            reason: fields.reason.as_deref().map(str::trim)
                .filter(|s| !s.is_empty()).unwrap_or("未提供结构化理由").to_owned(),
        };
        if result.as_ref().is_some_and(|prior| prior.verdict != verdict) {
            details.verdict = "未明确";
            details.reason = "多个结构化审查结论冲突".into();
            return details;
        }
        result = Some(details);
    }
    if let Some(details) = result { return details; }
    const CONCLUSION_LABELS: &[&str] = &[
        "独立审查结论",
        "审查结论",
        "验收结论",
        "评审结论",
        "总体结论",
        "最终结论",
        "结论",
        "review conclusion",
        "verdict",
    ];

    // 1. Scan lines for explicit labeled conclusion anywhere in the line (e.g.
    //    `大哥，**T035 的 GPT 独立审查结论：C，不通过，暂不具备正式自动运行的验收条件。**`
    //    or `**审查结论**：不通过（B）` or `总体来看，第 1 项检查通过，但最终结论：不通过（B，需定向修订）`)
    for raw_line in normalized.lines() {
        let cleaned = raw_line
            .trim()
            .trim_start_matches(|c: char| matches!(c, '#' | '-' | '*' | '•' | '·' | '>'))
            .trim()
            .replace("**", "");
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        for label in CONCLUSION_LABELS {
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find(label) {
                let start = search_from + rel;
                let after_idx = start + label.len();
                search_from = after_idx;
                let rest = cleaned[after_idx..].trim_start();
                let value_opt = rest
                    .strip_prefix('：')
                    .or_else(|| rest.strip_prefix(':'))
                    .map(|v| v.trim());
                if let Some(val) = value_opt {
                    let clause = take_conclusion_clause(val);
                    if let Some(verdict) = evaluate_conclusion_fragment(clause) {
                        let raw_line_clean = raw_line.trim().replace("**", "");
                        let reason = derive_one_sentence_reason(&cleaned, clause, verdict);
                        return ReviewVerdictDetails {
                            verdict,
                            raw_conclusion_line: raw_line_clean,
                            reason,
                        };
                    }
                }
            }
        }
    }

    // 2. Fallback ONLY to standalone explicit verdict lines (never arbitrary body keyword scan!)
    for raw_line in normalized.lines() {
        let cleaned = raw_line
            .trim()
            .trim_start_matches(|c: char| matches!(c, '#' | '-' | '*' | '•' | '·' | '>'))
            .trim()
            .replace("**", "");
        if let Some(verdict) = evaluate_standalone_verdict_line(&cleaned) {
            let reason = derive_one_sentence_reason(&cleaned, &cleaned, verdict);
            return ReviewVerdictDetails {
                verdict,
                raw_conclusion_line: cleaned,
                reason,
            };
        }
    }

    // 3. No explicit conclusion line found -> strictly "未明确" (NEVER default to "通过")
    let fallback_line = normalized
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .map(|l| truncate_single_line(l, 160))
        .unwrap_or_else(|| "审查输出为空或未包含明确结论行".to_string());
    ReviewVerdictDetails {
        verdict: "未明确",
        raw_conclusion_line: fallback_line,
        reason: "审查步骤输出中未找到明确的通过/不通过结论行".to_string(),
    }
}

fn derive_one_sentence_reason(full_line: &str, clause: &str, verdict: &str) -> String {
    let trimmed_clause = clause.trim();
    if !trimmed_clause.is_empty() && trimmed_clause != verdict {
        return truncate_single_line(trimmed_clause, 160);
    }
    let trimmed_full = full_line.trim();
    if !trimmed_full.is_empty() {
        return truncate_single_line(trimmed_full, 160);
    }
    format!("审查结论：{verdict}")
}

/// Extract real review conclusion strictly from a dedicated review step's explicit conclusion line.
pub fn extract_review_conclusion(output: &str) -> &'static str {
    extract_review_verdict_details(output).verdict
}

/// Resolve DONE `审查结论` ONLY from dedicated review steps (`is_review_step == true`).
/// Execution agent replies claiming "审查通过" or containing "7/7 通过" are ignored completely.
/// Returns `(conclusion_text, has_dedicated_review_step)`.
pub fn resolve_done_review_conclusion(outputs: &[CompletedStepOutput]) -> (&'static str, bool) {
    // Prefer the latest dedicated review step executed by GPT when multiple review steps exist,
    // otherwise fall back to the latest dedicated review step.
    if let Some(rev) = outputs
        .iter()
        .rev()
        .find(|o| o.is_review_step && o.agent == AgentKind::Gpt)
        .or_else(|| outputs.iter().rev().find(|o| o.is_review_step))
    {
        (extract_review_conclusion(&rev.output), true)
    } else {
        ("无 GPT 审查步骤（已直接完成）", false)
    }
}

fn extract_partial_progress_from_events(events: &[ProcessEvent]) -> Vec<String> {
    let mut out = Vec::new();
    for ev in events {
        if matches!(ev.kind, ProcessEventKind::FileOp | ProcessEventKind::Command) {
            let t = ev.title.trim();
            if !t.is_empty() && !out.iter().any(|x| x == t) {
                out.push(t.to_string());
                if out.len() >= 15 {
                    break;
                }
            }
        }
    }
    out
}

fn format_step_spec_brief(step: &TaskStep) -> String {
    let model = step.model.as_deref().unwrap_or("默认");
    let effort = step
        .effective_effort
        .as_deref()
        .unwrap_or_else(|| step.effort.as_cli_str());
    format!(
        "{}｜模型：{}｜推理强度：{}",
        step.agent.display_name(),
        model,
        effort
    )
}

/// Build the visible paused-task message shown in the session when a pipeline step fails.
pub fn format_paused_task_notice(paused: &PausedTaskState) -> String {
    let failed_step = paused.task.steps.get(paused.failed_step_pos);
    let failed_step_num = failed_step
        .map(|s| s.index)
        .unwrap_or(paused.failed_step_pos + 1);
    let failed_spec = failed_step
        .map(format_step_spec_brief)
        .unwrap_or_else(|| paused.failed_agent.display_name().to_string());

    let mut lines = vec![
        format!("任务 {} 已暂停（等待接手）", paused.task.task_id),
        format!("失败步骤：步骤 {}（{}）", failed_step_num, failed_spec),
        format!("失败原因：{}", paused.failure_reason.trim()),
    ];

    if !paused.partial_progress_summary.is_empty() {
        lines.push("前序已执行操作：".to_string());
        for item in paused.partial_progress_summary.iter().take(6) {
            lines.push(format!("- {item}"));
        }
    }

    lines.push("剩余步骤：".to_string());
    for (pos, step) in paused.task.steps.iter().enumerate().skip(paused.failed_step_pos) {
        let role_tag = if pos == paused.failed_step_pos {
            "待接手"
        } else if paused.review_step_indices.contains(&step.index) {
            "独立审查"
        } else {
            "后续步骤"
        };
        lines.push(format!(
            "- 步骤 {}（{}）：{} — {}",
            step.index,
            role_tag,
            format_step_spec_brief(step),
            truncate_single_line(&step.instruction, 80)
        ));
    }
    lines.push("提示：可在下方点击“接手”选择 agent，或在对话中直接发消息点名某个 agent 接手（如“GPT 接上”）。".to_string());
    lines.join("\n")
}

/// Build the visible takeover message recorded in the session and DONE notes.
pub fn format_takeover_notice(
    task_id: &str,
    step_index: usize,
    new_agent: AgentKind,
    failed_agent: AgentKind,
    failure_reason: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> String {
    let reason_short = truncate_single_line(failure_reason, 120);
    let mut cfg_parts = Vec::new();
    if let Some(m) = model.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        cfg_parts.push(format!("模型：{m}"));
    }
    if let Some(e) = effort.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        cfg_parts.push(format!("推理强度：{e}"));
    }
    let cfg_suffix = if cfg_parts.is_empty() {
        String::new()
    } else {
        format!("；{}", cfg_parts.join("，"))
    };
    format!(
        "[{}] {} 接手步骤 {}（接替 {}；原因：{}{}）",
        task_id,
        new_agent.display_name(),
        step_index,
        failed_agent.display_name(),
        reason_short,
        cfg_suffix
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeoverIntent {
    pub agent: AgentKind,
    pub model_override: Option<String>,
    pub effort_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeoverDetection {
    Matched(TakeoverIntent),
    Disallowed(AgentKind),
    NotTakeover,
}

fn has_takeover_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let zh_kws = [
        "接手",
        "接上",
        "接着",
        "接替",
        "继续执行",
        "继续完成",
        "继续做",
        "继续干",
        "顶上",
        "改由",
        "换成",
        "替它",
        "帮它继续",
        "接管",
    ];
    if zh_kws.iter().any(|kw| text.contains(kw)) {
        return true;
    }
    lower.contains("takeover") || lower.contains("take over") || is_continuation_message(text)
}

fn normalize_model_match_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn resolve_shorthand_model(
    raw_token: &str,
    target_agent: AgentKind,
    caps: &[AgentCapability],
) -> String {
    let token = raw_token.trim();
    let needle = normalize_model_match_key(token);
    if needle.is_empty() {
        return token.to_string();
    }

    let mut candidates: Vec<String> = caps
        .iter()
        .find(|c| c.agent == target_agent)
        .map(|c| c.models.clone())
        .unwrap_or_default();

    // Ensure common built-in names are also searchable even before live capability probe finishes
    let defaults: &[&str] = match target_agent {
        AgentKind::Gpt => &[crate::models::DEFAULT_GPT_MODEL],
        AgentKind::Gemini => &["gemini-4-neon", "gemini-3.8-flash"],
        AgentKind::DeepSeek => &["deepseek-v4-pro", "deepseek-flash"],
    };
    for d in defaults {
        if !candidates.iter().any(|m| m.eq_ignore_ascii_case(d)) {
            candidates.push((*d).to_string());
        }
    }

    // 1. Exact case-insensitive match
    if let Some(exact) = candidates.iter().find(|m| m.eq_ignore_ascii_case(token)) {
        return exact.clone();
    }
    // 2. Normalized suffix or substring match (e.g. "6.3astra" -> "gpt-6.3-astra")
    if let Some(matched) = candidates
        .iter()
        .find(|m| normalize_model_match_key(m).ends_with(&needle))
    {
        return matched.clone();
    }
    if let Some(matched) = candidates
        .iter()
        .find(|m| normalize_model_match_key(m).contains(&needle))
    {
        return matched.clone();
    }
    token.to_string()
}

/// Parse optional model and reasoning effort overrides from a natural-language local takeover message,
/// e.g. "模型采用6.3astra，推理强度为极高".
pub fn parse_takeover_model_and_effort(
    content: &str,
    target_agent: AgentKind,
    caps: &[AgentCapability],
) -> (Option<String>, Option<String>) {
    let mut model_override: Option<String> = None;
    let mut effort_override: Option<String> = None;

    // Parse model after `模型` + connector (`采用`/`使用`/`用`/`为`/`是`/`：`/`:`)
    if let Some(pos) = content.find("模型") {
        let mut rest = content[pos + "模型".len()..].trim_start();
        for prefix in ["采用", "使用", "选用", "用", "设为", "为", "是", "：", ":"] {
            if let Some(after) = rest.strip_prefix(prefix) {
                rest = after.trim_start();
                break;
            }
        }
        // Take ASCII model token (`a-z`, `A-Z`, `0-9`, `.`, `-`, `_`)
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect();
        if !token.is_empty() && token.chars().any(|c| c.is_ascii_alphanumeric()) {
            model_override = Some(resolve_shorthand_model(&token, target_agent, caps));
        }
    }

    // Parse effort after `推理强度` or `强度`
    let effort_after = content
        .find("推理强度")
        .map(|p| &content[p + "推理强度".len()..])
        .or_else(|| content.find("强度").map(|p| &content[p + "强度".len()..]));
    if let Some(mut rest) = effort_after {
        rest = rest.trim_start();
        for prefix in ["设为", "采用", "使用", "为", "用", "是", "：", ":"] {
            if let Some(after) = rest.strip_prefix(prefix) {
                rest = after.trim_start();
                break;
            }
        }
        let lower_rest = rest.to_ascii_lowercase();
        let mapped = if rest.starts_with("极高") || lower_rest.starts_with("xhigh") {
            Some("xhigh")
        } else if rest.starts_with("超高") || lower_rest.starts_with("ultra") {
            Some("ultra")
        } else if rest.starts_with("最高") || rest.starts_with("最大") || lower_rest.starts_with("max")
        {
            Some("max")
        } else if rest.starts_with("高") || lower_rest.starts_with("high") {
            Some("high")
        } else if rest.starts_with("中等") || rest.starts_with("中") || lower_rest.starts_with("medium")
        {
            Some("medium")
        } else if rest.starts_with("低") || lower_rest.starts_with("low") {
            Some("low")
        } else if rest.starts_with("关闭") || rest.starts_with("无") || lower_rest.starts_with("none")
        {
            Some("none")
        } else {
            None
        };
        if let Some(e) = mapped {
            effort_override = Some(e.to_string());
        }
    }

    (model_override, effort_override)
}

/// Detect whether a local chat message in a session with a paused task is instructing an agent
/// to take over and continue the paused task pipeline.
pub fn detect_local_takeover_intent(
    content: &str,
    mode_str: Option<&str>,
    allowed_agents: &[AgentKind],
    paused: &PausedTaskState,
    caps: &[AgentCapability],
) -> TakeoverDetection {
    if !has_takeover_keyword(content) {
        return TakeoverDetection::NotTakeover;
    }

    // 1. Explicit agent selected in composer picker
    let chosen_agent: Option<AgentKind> = match mode_str {
        Some(m) if !m.eq_ignore_ascii_case("auto") => parse_mode_agent(m),
        _ => {
            let mentions = parse_mentioned_agents(content);
            if mentions.is_empty() {
                None
            } else if mentions.len() == 1 {
                Some(mentions[0].agent)
            } else {
                // Multiple agents mentioned (e.g. "Gemini没额度了，gpt接着执行"):
                // exclude the failed agent so the newly named replacement agent is selected.
                mentions
                    .iter()
                    .find(|m| m.agent != paused.failed_agent)
                    .map(|m| m.agent)
                    .or_else(|| Some(mentions[0].agent))
            }
        }
    };

    let Some(agent) = chosen_agent else {
        return TakeoverDetection::NotTakeover;
    };

    if !allowed_agents.contains(&agent) {
        return TakeoverDetection::Disallowed(agent);
    }

    let (model_override, effort_override) = parse_takeover_model_and_effort(content, agent, caps);
    TakeoverDetection::Matched(TakeoverIntent {
        agent,
        model_override,
        effort_override,
    })
}

fn selected_review_files(output: &str, root: &Path, phone: bool) -> Vec<String> {
    done_bundle::filter_review_paths(done_bundle::parse_gpt_selected_files(output), root)
        .into_iter()
        .filter(|p| {
            let path = root.join(p);
            path.is_file() && (!phone || path.canonicalize().is_ok_and(|p| p.starts_with(root)))
        })
        .collect()
}

fn review_paths(outputs: &[CompletedStepOutput], root: &Path, phone: bool) -> Vec<String> {
    outputs.iter().rev().filter(|o| o.is_review_step)
        .chain(outputs.iter().rev().filter(|o| !o.is_review_step && o.agent == AgentKind::Gpt))
        .map(|o| selected_review_files(&o.output, root, phone))
        .find(|paths| !paths.is_empty()).unwrap_or_default()
}

/// Build the full step output summary for the DONE email body without truncating content.
/// Preserves complete step outputs (including multi-line structure) and guarantees that a
/// dedicated review step's full verbatim conclusion line is always present.
pub fn summarize_outputs_preserving_review(
    task: &DispatchTask,
    outputs: &[CompletedStepOutput],
) -> String {
    let mut parts = Vec::new();
    for o in outputs {
        let full_text = o.output.trim();
        let body_text = if o.is_review_step {
            let details = extract_review_verdict_details(&o.output);
            let raw_line = details.raw_conclusion_line.trim();
            if !raw_line.is_empty() && !full_text.contains(raw_line) {
                if full_text.is_empty() {
                    raw_line.to_string()
                } else {
                    format!("{raw_line}\n{full_text}")
                }
            } else if full_text.is_empty() {
                "已完成".to_string()
            } else {
                full_text.to_string()
            }
        } else if full_text.is_empty() {
            "已完成".to_string()
        } else {
            full_text.to_string()
        };
        let header = format!("[步骤{} {}]", o.step_index, o.agent.display_name());
        if body_text.contains('\n') {
            parts.push(format!("{header}\n{body_text}"));
        } else {
            parts.push(format!("{header} {body_text}"));
        }
    }
    if parts.is_empty() {
        task.description.clone()
    } else if parts.len() == 1 {
        parts.into_iter().next().unwrap_or_default()
    } else {
        parts.join("\n\n")
    }
}

fn find_sent_done_in_state(
    state: &PersistedState,
    canonical_base_id: &str,
) -> Option<DoneSentRecord> {
    if let Some(rec) = state.sent_done_tasks.get(canonical_base_id) {
        return Some(rec.clone());
    }
    state
        .sent_done_tasks
        .iter()
        .find(|(k, v)| {
            config::canonical_done_task_id(k) == canonical_base_id
                || config::canonical_done_task_id(&v.task_id) == canonical_base_id
        })
        .map(|(_, v)| v.clone())
}

/// Testable helper: checks both persisted state and atomic disk marker directory for DONE idempotency
/// using the canonical base task ID (stripping variant suffixes like `V175503` before comparing).
pub fn is_done_already_sent_in(
    state: &PersistedState,
    marker_dir: &Path,
    task_id: &str,
) -> bool {
    let base_id = config::canonical_done_task_id(task_id);
    find_sent_done_in_state(state, &base_id).is_some()
        || config::read_done_sent_marker_in(marker_dir, &base_id).is_some()
}

/// Testable helper: records DONE sent to both atomic disk marker and persisted state under canonical base task ID.
pub fn record_done_sent_in(
    state: &mut PersistedState,
    marker_dir: &Path,
    record: DoneSentRecord,
) -> Result<(), String> {
    let base_id = config::canonical_done_task_id(&record.task_id);
    config::write_done_sent_marker_in(marker_dir, &record)?;
    state.sent_done_tasks.insert(base_id, record);
    Ok(())
}

fn extract_artifact_location(outputs: &[(usize, AgentKind, String)], workdir: &PathBuf) -> String {
    for (_, _, out) in outputs.iter().rev() {
        for line in out.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("产物位置：")
                .or_else(|| trimmed.strip_prefix("产物位置:"))
            {
                let v = rest.trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    workdir.display().to_string()
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let single = s
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let cut: String = single.chars().take(max_chars).collect();
        format!("{cut}...")
    }
}

fn now_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn reconstruct_legacy_summary(rec: &TaskRecord) -> String {
    for log in rec.logs.iter().rev() {
        if let Some((_, rest)) = log.split_once("完成，输出：") {
            let cleaned = rest.trim().to_string();
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    if !rec.description.trim().is_empty() {
        rec.description.trim().to_string()
    } else {
        "已完成".to_string()
    }
}

fn next_message_id() -> String {
    let seq = MSG_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("m-{ts}-{seq}")
}

fn next_session_id() -> String {
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("s-{ts}-{seq}")
}

fn next_attachment_id() -> String {
    let seq = ATT_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("a-{ts}-{seq}")
}

fn next_project_id() -> String {
    let seq = PROJECT_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("p-{ts}-{seq}")
}

fn next_run_id() -> String {
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("r-{ts}-{seq}")
}

fn next_approval_id() -> String {
    let seq = APPROVAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = Local::now().timestamp_millis();
    format!("ap-{ts}-{seq}")
}

fn extract_done_summary_from_body(body: &str) -> String {
    for line in body.lines() {
        if let Some(rest) = line
            .trim()
            .strip_prefix("结果摘要：")
            .or_else(|| line.trim().strip_prefix("结果摘要:"))
        {
            let v = rest.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    "已完成".to_string()
}

fn parse_mode_agent(mode: &str) -> Option<AgentKind> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "gemini" => Some(AgentKind::Gemini),
        "gpt" => Some(AgentKind::Gpt),
        "deepseek" => Some(AgentKind::DeepSeek),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionMatch {
    pub agent: AgentKind,
    pub explicit_at: bool,
}

#[derive(Debug, Clone)]
pub struct LocalTargetDecision {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effective_effort: Option<String>,
    pub auto_routed: bool,
}

#[derive(Debug, Clone)]
pub struct LocalDispatchPlan {
    pub targets: Vec<LocalTargetDecision>,
    pub disallowed_agents: Vec<AgentKind>,
    pub prompt_text: String,
}

/// Find all distinct agents mentioned in a local chat message (either `@Agent` or bare name,
/// case-insensitive, strict word boundary to avoid false positives like `ChatGPT`, `gpt4`, `gemini.png`, `user@gpt.com`).
pub fn parse_mentioned_agents(text: &str) -> Vec<MentionMatch> {
    let normalized = text.replace('＠', "@");
    let lower = normalized.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let keywords: &[(&str, AgentKind)] = &[
        ("deepseek", AgentKind::DeepSeek),
        ("gemini", AgentKind::Gemini),
        ("gpt", AgentKind::Gpt),
    ];

    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';

    let mut raw_hits: Vec<(usize, AgentKind, bool)> = Vec::new();
    for &(kw, kind) in keywords {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(kw) {
            let start = search_from + rel;
            let end = start + kw.len();
            search_from = end;

            let prev_char = lower[..start].chars().next_back();
            let next_char = lower[end..].chars().next();

            // Right boundary: must not be part of a longer ASCII identifier (e.g. gpt4, gemini_pro)
            if next_char.map(is_ident).unwrap_or(false) {
                continue;
            }

            let explicit_at = prev_char == Some('@');
            if explicit_at {
                // Reject emails like `user@gpt.com`
                let before_at = lower[..start - 1].chars().next_back();
                if before_at.map(is_ident).unwrap_or(false) {
                    continue;
                }
                if next_char == Some('.') {
                    let after_dot = lower[end + 1..].chars().next();
                    if after_dot.map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
                        continue;
                    }
                }
            } else {
                // Left boundary: must not be preceded by ASCII identifier char (excludes ChatGPT, my_gpt) or path separator
                if let Some(pc) = prev_char {
                    if is_ident(pc) || pc == '\\' || pc == '/' {
                        continue;
                    }
                }
                // Exclude file extensions / domains like `gemini.png`, `deepseek.py`, `gpt.com`
                if next_char == Some('.') {
                    let after_dot = lower[end + 1..].chars().next();
                    if after_dot.map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
                        continue;
                    }
                }
            }

            let _ = bytes;
            raw_hits.push((start, kind, explicit_at));
        }
    }

    raw_hits.sort_by_key(|(pos, _, _)| *pos);

    let mut result: Vec<MentionMatch> = Vec::new();
    for (_, kind, explicit_at) in raw_hits {
        if let Some(existing) = result.iter_mut().find(|m| m.agent == kind) {
            existing.explicit_at |= explicit_at;
        } else {
            result.push(MentionMatch {
                agent: kind,
                explicit_at,
            });
        }
    }
    result
}

/// Detect collective addressing phrases (e.g. 全部 / 所有 / 大家 / 全体 / 每个 / 各位 / 你们都)
/// used as rule fallback when no specific agent is explicitly named.
pub fn has_collective_mention(text: &str) -> bool {
    let zh_markers = ["全部", "所有", "大家", "全体", "每个", "各位", "你们都"];
    if zh_markers.iter().any(|kw| text.contains(kw)) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("all agents") {
        return true;
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("everyone") {
        let start = search_from + rel;
        let end = start + "everyone".len();
        search_from = end;
        let prev_ok = lower[..start]
            .chars()
            .next_back()
            .map(|c| !is_ident(c))
            .unwrap_or(true);
        let next_ok = lower[end..]
            .chars()
            .next()
            .map(|c| !is_ident(c))
            .unwrap_or(true);
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

/// Resolve `(resume_session_id, delta_history_block)` from a persisted `AgentNativeSession`.
/// Preserves native session resume even if a prior turn timed out mid-run (where `last_synced_message_id`
/// points to the triggering user/muse message or is absent).
pub fn resolve_resume_context(
    existing_native: Option<&AgentNativeSession>,
    history_snapshot: &[ChatMessage],
    exclude_msg_id: Option<&str>,
) -> (Option<String>, String) {
    let (sid, delta, _) = resolve_resume_context_with_budget(
        existing_native,
        history_snapshot,
        exclude_msg_id,
        &context::ContextBudget::default(),
        &[],
    );
    (sid, delta)
}

pub fn resolve_resume_context_with_budget(
    existing_native: Option<&AgentNativeSession>,
    history_snapshot: &[ChatMessage],
    exclude_msg_id: Option<&str>,
    budget: &context::ContextBudget,
    known_verdicts: &[ReviewVerdictRecord],
) -> (Option<String>, String, Vec<String>) {
    let Some(native) = existing_native else {
        return (None, String::new(), Vec::new());
    };
    let sid = native.session_id.trim();
    if sid.is_empty() {
        return (None, String::new(), Vec::new());
    }
    let delta_ctx = native.last_synced_message_id.as_deref().and_then(|last_id| {
        context::build_delta_history_context_with_budget(
            history_snapshot,
            last_id,
            exclude_msg_id,
            budget,
            known_verdicts,
        )
    });
    match delta_ctx {
        Some(d) => (Some(sid.to_string()), d.history_block, d.missing_critical_items),
        None => (Some(sid.to_string()), String::new(), Vec::new()),
    }
}

/// Detect short continuation messages such as "继续", "接着做", "continue" so rule-based routing
/// continues with the most recently active allowed agent in the session.
pub fn is_continuation_message(text: &str) -> bool {
    let cleaned = text
        .trim()
        .trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(c, '。' | '.' | '！' | '!' | '？' | '?' | '，' | ',' | '~' | '～')
        })
        .to_ascii_lowercase();
    matches!(
        cleaned.as_str(),
        "继续"
            | "继续吧"
            | "继续做"
            | "继续执行"
            | "继续干"
            | "继续完成"
            | "接着"
            | "接着做"
            | "接着说"
            | "接着来"
            | "接着写"
            | "接着跑"
            | "continue"
            | "resume"
            | "go on"
            | "keep going"
    )
}

fn last_allowed_agent_in_history(
    history: &[ChatMessage],
    allowed_agents: &[AgentKind],
    exclude_msg_id: Option<&str>,
) -> Option<AgentKind> {
    for msg in history.iter().rev() {
        if msg.is_status {
            continue;
        }
        if let Some(ex) = exclude_msg_id {
            if msg.id == ex {
                continue;
            }
        }
        let kind = match msg.sender {
            ChatSender::Gemini => Some(AgentKind::Gemini),
            ChatSender::Gpt => Some(AgentKind::Gpt),
            ChatSender::DeepSeek => Some(AgentKind::DeepSeek),
            ChatSender::Me | ChatSender::Muse => None,
        };
        if let Some(a) = kind {
            if allowed_agents.contains(&a) {
                return Some(a);
            }
        }
    }
    None
}

/// Resolve local chat dispatch targets via deterministic rules (used directly for explicit picker / "无",
/// and as fallback when semantic routing is disabled or fails):
/// - Picker == "无" (`None`) -> plain message, never dispatch
/// - Picker == explicit agent -> dispatch directly to that agent (no router)
/// - Picker == "自动" (`Auto`):
///   1) Specific agent(s) named -> dispatch only to those (parallel if 2+, disallow notice for non-allowed)
///   2) Collective addressing (全部/所有/大家/全体/每个/各位/你们都) -> broadcast to all allowed agents in parallel
///   3) Continuation prompt (e.g. "继续") -> route to the most recent allowed agent in session history
///   4) Otherwise -> existing keyword auto-routing (default Gemini)
pub fn resolve_local_dispatch_plan(
    content: &str,
    mode_str: Option<&str>,
    allowed_agents: &[AgentKind],
) -> Result<LocalDispatchPlan, String> {
    resolve_local_dispatch_plan_with_history(content, mode_str, allowed_agents, &[], None)
}

pub fn resolve_local_dispatch_plan_with_history(
    content: &str,
    mode_str: Option<&str>,
    allowed_agents: &[AgentKind],
    history: &[ChatMessage],
    exclude_msg_id: Option<&str>,
) -> Result<LocalDispatchPlan, String> {
    let eligible: Vec<_> = allowed_agents.iter().copied().filter(|a| a.executable()).collect();
    let allowed_agents = eligible.as_slice();
    if mode_str.is_some() && allowed_agents.is_empty() {
        return Err("本会话没有可用的执行成员，请新建会话".into());
    }
    let broadcast = |participants: &[AgentKind], auto_routed| LocalDispatchPlan {
        targets: participants.iter().map(|&agent| {
            let (effective_effort, model) = router::resolve_effort_and_model(agent, None);
            LocalTargetDecision { agent, model, effective_effort, auto_routed }
        }).collect(),
        disallowed_agents: Vec::new(),
        prompt_text: content.to_string(),
    };
    match mode_str {
        None => Ok(LocalDispatchPlan {
            targets: Vec::new(),
            disallowed_agents: Vec::new(),
            prompt_text: content.to_string(),
        }),
        Some("All") => Ok(broadcast(&mobile::chat_participants(allowed_agents), false)),
        Some(m) if !m.eq_ignore_ascii_case("auto") => {
            let explicit =
                parse_mode_agent(m).ok_or_else(|| format!("未知的派发成员: {m}"))?;
            if !allowed_agents.contains(&explicit) {
                return Ok(LocalDispatchPlan {
                    targets: Vec::new(),
                    disallowed_agents: vec![explicit],
                    prompt_text: content.to_string(),
                });
            }
            let decision = router::route_with_allowed(
                Some(explicit),
                content,
                content,
                None,
                None,
                Some(allowed_agents),
            );
            Ok(LocalDispatchPlan {
                targets: vec![LocalTargetDecision {
                    agent: decision.agent,
                    model: decision.model,
                    effective_effort: decision.effective_effort,
                    auto_routed: false,
                }],
                disallowed_agents: Vec::new(),
                prompt_text: content.to_string(),
            })
        }
        Some(_) => {
            // Auto mode rule fallback:
            // 1. Specific named agent(s) take precedence over collective words
            let mentions = parse_mentioned_agents(content);
            if !mentions.is_empty() {
                let mut allowed_targets = Vec::new();
                let mut disallowed = Vec::new();
                let prompt = if mentions.len() == 1 && mentions[0].explicit_at {
                    parse_agent_mention(content)
                        .map(|(_, s)| if s.is_empty() { content.to_string() } else { s })
                        .unwrap_or_else(|| content.to_string())
                } else {
                    content.to_string()
                };

                for m in &mentions {
                    if allowed_agents.contains(&m.agent) {
                        let d = router::route_with_allowed(
                            Some(m.agent),
                            &prompt,
                            &prompt,
                            None,
                            None,
                            Some(allowed_agents),
                        );
                        allowed_targets.push(LocalTargetDecision {
                            agent: d.agent,
                            model: d.model,
                            effective_effort: d.effective_effort,
                            auto_routed: false,
                        });
                    } else {
                        disallowed.push(m.agent);
                    }
                }

                return Ok(LocalDispatchPlan {
                    targets: allowed_targets,
                    disallowed_agents: disallowed,
                    prompt_text: prompt,
                });
            }

            // 2. Collective addressing -> broadcast to all allowed agents.
            if has_collective_mention(content) {
                return Ok(broadcast(allowed_agents, true));
            }

            // 3. Short continuation ("继续" etc.) -> continue with the most recent allowed agent
            if is_continuation_message(content) {
                if let Some(last_agent) =
                    last_allowed_agent_in_history(history, allowed_agents, exclude_msg_id)
                {
                    let d = router::route_with_allowed(
                        Some(last_agent),
                        content,
                        content,
                        None,
                        None,
                        Some(allowed_agents),
                    );
                    return Ok(LocalDispatchPlan {
                        targets: vec![LocalTargetDecision {
                            agent: d.agent,
                            model: d.model,
                            effective_effort: d.effective_effort,
                            auto_routed: true,
                        }],
                        disallowed_agents: Vec::new(),
                        prompt_text: content.to_string(),
                    });
                }
            }

            // 4. Default keyword auto-routing
            let decision = router::route_with_allowed(
                None,
                content,
                content,
                None,
                None,
                Some(allowed_agents),
            );
            Ok(LocalDispatchPlan {
                targets: vec![LocalTargetDecision {
                    agent: decision.agent,
                    model: decision.model,
                    effective_effort: decision.effective_effort,
                    auto_routed: decision.auto_routed,
                }],
                disallowed_agents: Vec::new(),
                prompt_text: content.to_string(),
            })
        }
    }
}

/// Detect `@Gemini`, `@GPT`, or `@DeepSeek` (also supports full-width `＠`) mention in user message.
pub fn parse_agent_mention(text: &str) -> Option<(AgentKind, String)> {
    let normalized = text.replace('＠', "@");
    let lower = normalized.to_ascii_lowercase();
    let patterns: &[(&str, AgentKind)] = &[
        ("@gemini", AgentKind::Gemini),
        ("@deepseek", AgentKind::DeepSeek),
        ("@gpt", AgentKind::Gpt),
    ];

    let mut best: Option<(usize, usize, AgentKind)> = None;
    for &(pat, kind) in patterns {
        if let Some(pos) = lower.find(pat) {
            let after = pos + pat.len();
            let boundary_ok = lower[after..]
                .chars()
                .next()
                .map(|c| !c.is_ascii_alphanumeric())
                .unwrap_or(true);
            if boundary_ok {
                if best.map(|(bpos, _, _)| pos < bpos).unwrap_or(true) {
                    best = Some((pos, after, kind));
                }
            }
        }
    }

    let (start, end, kind) = best?;
    let mut cleaned = String::new();
    cleaned.push_str(normalized[..start].trim_end());
    let tail = normalized[end..]
        .trim_start_matches(|c: char| {
            c.is_whitespace() || c == ':' || c == '：' || c == ',' || c == '，'
        });
    if !cleaned.is_empty() && !tail.is_empty() {
        cleaned.push(' ');
    }
    cleaned.push_str(tail.trim());
    Some((kind, cleaned.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_GMAIL_ACCOUNT: &str = "user@example.com";

    #[test]
    fn mention_parsing() {
        assert_eq!(
            parse_agent_mention("@Gemini 回复在线"),
            Some((AgentKind::Gemini, "回复在线".to_string()))
        );
        assert_eq!(
            parse_agent_mention("＠DeepSeek 推导公式"),
            Some((AgentKind::DeepSeek, "推导公式".to_string()))
        );
        assert_eq!(
            parse_agent_mention("@gpt：审查一下代码"),
            Some((AgentKind::Gpt, "审查一下代码".to_string()))
        );
        assert_eq!(
            parse_agent_mention("请 @DeepSeek 写个脚本"),
            Some((AgentKind::DeepSeek, "请 写个脚本".to_string()))
        );
        assert_eq!(parse_agent_mention("今天天气不错"), None);
    }

    #[test]
    fn multi_agent_word_boundary_and_dispatch_plan() {
        let all = AgentKind::all();

        // Multi-agent Chinese sentence without spaces
        let m1 = parse_mentioned_agents("gemini和gpt你们给我生个图呗，各自生成一个小鸟的图片");
        assert_eq!(
            m1.iter().map(|m| m.agent).collect::<Vec<_>>(),
            vec![AgentKind::Gemini, AgentKind::Gpt]
        );

        // Word-boundary exclusions: ChatGPT, gpt4, file paths, emails
        assert!(parse_mentioned_agents("用 ChatGPT 帮我写个文案").is_empty());
        assert!(parse_mentioned_agents("测试 gpt4 和 my_gpt 和 gemini2").is_empty());
        assert!(parse_mentioned_agents("看下 C:\\tmp\\gemini.png 和 deepseek.py").is_empty());
        assert!(parse_mentioned_agents("发邮件给 user@gpt.com").is_empty());

        // ChatGPT + explicit @GPT still picks @GPT
        let m2 = parse_mentioned_agents("对比 ChatGPT 和 @GPT 的结果");
        assert_eq!(m2.iter().map(|m| m.agent).collect::<Vec<_>>(), vec![AgentKind::Gpt]);
        assert!(m2[0].explicit_at);

        // Single bare mention routes to that agent when picker is Auto
        let plan_single = resolve_local_dispatch_plan("deepseek 算个题", Some("Auto"), &all).unwrap();
        assert!(plan_single.targets.is_empty());
        assert_eq!(plan_single.disallowed_agents, [AgentKind::DeepSeek]);

        // Multi mention with one disallowed agent: dispatches allowed, reports disallowed
        let restricted = vec![AgentKind::Gemini, AgentKind::DeepSeek];
        let plan_partial = resolve_local_dispatch_plan(
            "gemini和gpt你们各生一张小鸟的图片",
            Some("Auto"),
            &restricted,
        )
        .unwrap();
        assert_eq!(plan_partial.targets.len(), 1);
        assert_eq!(plan_partial.targets[0].agent, AgentKind::Gemini);
        assert_eq!(plan_partial.disallowed_agents, vec![AgentKind::Gpt]);

        // No mention + Auto -> existing auto-routing preserved
        let plan_auto = resolve_local_dispatch_plan("审查这段代码有没有 bug", Some("Auto"), &all).unwrap();
        assert_eq!(plan_auto.targets.len(), 1);
        assert_eq!(plan_auto.targets[0].agent, AgentKind::Gpt);
        assert!(plan_auto.targets[0].auto_routed);

        // Collective addressing -> broadcasts to all allowed agents in parallel
        let plan_all = resolve_local_dispatch_plan("全部agent 回答一下是否收到", Some("Auto"), &all).unwrap();
        assert_eq!(
            plan_all.targets.iter().map(|t| t.agent).collect::<Vec<_>>(),
            all
        );
        let plan_everyone = resolve_local_dispatch_plan("大家都回一下", Some("Auto"), &restricted).unwrap();
        assert_eq!(
            plan_everyone.targets.iter().map(|t| t.agent).collect::<Vec<_>>(),
            [AgentKind::Gemini]
        );

        // Specific mention overrides collective word ("gemini和gpt 你们都回一下")
        let plan_named_over_collective =
            resolve_local_dispatch_plan("gemini和gpt 你们都回一下", Some("Auto"), &all).unwrap();
        assert_eq!(
            plan_named_over_collective
                .targets
                .iter()
                .map(|t| t.agent)
                .collect::<Vec<_>>(),
            vec![AgentKind::Gemini, AgentKind::Gpt]
        );

        // Picker == "无" -> plain message, never dispatches even with agent names
        let plan_none = resolve_local_dispatch_plan("gemini和gpt 你们回一下", None, &all).unwrap();
        assert!(plan_none.targets.is_empty());

        // Picker == explicit agent -> dispatches directly to that agent regardless of text mentions
        let plan_explicit =
            resolve_local_dispatch_plan("gemini和gpt 你们回一下", Some("DeepSeek"), &all).unwrap();
        assert!(plan_explicit.targets.is_empty());
        assert_eq!(plan_explicit.disallowed_agents, [AgentKind::DeepSeek]);
        assert!(resolve_local_dispatch_plan("继续", Some("Auto"), &[AgentKind::DeepSeek]).is_err());
    }

    #[test]
    fn disabled_only_admission_never_becomes_default() {
        use AgentKind::*;
        assert_eq!(AgentKind::all(), [Gemini, Gpt]);
        assert_eq!(normalize_allowed_agents(Some(vec![])), [Gemini, Gpt]);
        assert_eq!(normalize_allowed_agents(Some(vec![DeepSeek, Gpt, Gpt])), [Gpt]);
        let blocked = normalize_allowed_agents(Some(vec![DeepSeek]));
        assert!(blocked.is_empty());
        let mut task = crate::parser::parse_dispatch_body("任务：检查\n准入：DeepSeek\n步骤：1. 自动：检查", Some("T423"), None, "m").unwrap();
        assert!(validate_dispatch_admission(&task, None).is_err());
        assert!(correspondence::route_steps(&mut task, &blocked, &[]).is_err());
    }

    #[test]
    fn title_derivation_and_dispatch_title() {
        assert_eq!(
            derive_new_session_titles(&AppConfig::default(), Some("自定义标题"), "正文内容", &[]).0,
            "自定义标题"
        );
        assert_eq!(
            derive_new_session_titles(&AppConfig::default(), None, "这是一个超过二十个字的测试消息标题用来验证自动截断功能", &[]).0,
            "这是一个超过二十个字的测试消息标题用来验"
        );
        assert_eq!(
            default_dispatch_session_title("T004", "自动路由测试"),
            "T004 自动路由测试"
        );
        assert_eq!(default_dispatch_session_title("T005", ""), "T005");
    }

    #[test]
    fn dispatch_session_resolution_rules() {
        let mut sessions: Vec<Session> = Vec::new();

        // 1. No `会话` field -> creates session named after task_id + description, default all allowed
        let t1 = crate::parser::parse_dispatch_body(
            "任务编号：T004\n任务：自动路由测试\n执行方式：串行\n步骤：\n1. 自动：写测试\n",
            Some("T004"),
            None,
            "e1",
        )
        .unwrap();
        let (sid1, title1, allowed1, existing1) =
            resolve_or_create_session_in_list(&mut sessions, &t1);
        assert!(!existing1);
        assert_eq!(title1, "T004 自动路由测试");
        assert_eq!(allowed1, AgentKind::all());

        // 2. With `会话` and `准入` (new session) -> creates session with restricted allow-list
        let t2 = crate::parser::parse_dispatch_body(
            "任务编号：T005\n会话：支付重构\n准入：Gemini、GPT\n任务：重构支付\n执行方式：串行\n步骤：\n1. Gemini：改代码\n",
            Some("T005"),
            None,
            "e2",
        )
        .unwrap();
        let (sid2, title2, allowed2, existing2) =
            resolve_or_create_session_in_list(&mut sessions, &t2);
        assert!(!existing2);
        assert_ne!(sid1, sid2);
        assert_eq!(title2, "支付重构");
        assert_eq!(allowed2, vec![AgentKind::Gemini, AgentKind::Gpt]);

        // 3. Matching existing `会话` with different `准入` -> reuses existing session AND preserves original allow-list
        let t3 = crate::parser::parse_dispatch_body(
            "任务编号：T006\n会话：支付重构\n准入：DeepSeek\n任务：继续审查\n执行方式：串行\n步骤：\n1. GPT：审查\n",
            Some("T006"),
            None,
            "e3",
        )
        .unwrap();
        let (sid3, title3, allowed3, existing3) =
            resolve_or_create_session_in_list(&mut sessions, &t3);
        assert!(existing3);
        assert_eq!(sid3, sid2);
        assert_eq!(title3, "支付重构");
        assert_eq!(allowed3, vec![AgentKind::Gemini, AgentKind::Gpt]);
        assert_eq!(sessions.len(), 2);
    }

    /// Real CLI end-to-end verification (run explicitly with `cargo test -- --ignored --nocapture`).
    #[tokio::test]
    #[ignore]
    async fn e2e_shared_context_isolation_and_multimodal() {
        let cfg = config::load_config();
        let workdir = default_workdir();

        // --- Test 1: Shared context (Gemini writes function -> GPT reviews it) + Isolation in Session B ---
        let step_a1 = TaskStep {
            index: 1,
            agent: AgentKind::Gemini,
            instruction: "用 Python 写一个很短的 divide_alpha(x, y) 函数，只返回代码，故意不检查 y==0。暗号是 MANGO-7749。".to_string(),
            model: Some("gemini-3.8-flash".to_string()),
            effort: EffortLevel::Low,
            effective_effort: Some("low".to_string()),
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        };
        let task_a1 = DispatchTask {
            task_id: "E2E1".into(),
            description: step_a1.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step_a1.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E1".into(),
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

        // Session B runs concurrently with Session A1
        let step_b1 = TaskStep {
            index: 1,
            agent: AgentKind::Gemini,
            instruction: "如果本对话的历史消息里提到过 MANGO-7749，请复述它；如果完全没提过，只回复 NO_SECRET。".to_string(),
            model: Some("gemini-3.8-flash".to_string()),
            effort: EffortLevel::Low,
            effective_effort: Some("low".to_string()),
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        };
        let task_b1 = DispatchTask {
            task_id: "E2E_B".into(),
            description: step_b1.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step_b1.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E_B".into(),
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

        let empty_ctx = StepExecutionContext::default();
        let (res_a1, res_b1) = tokio::join!(
            agent::run_step(&task_a1, &step_a1, &[], &empty_ctx, &cfg, &workdir, |_| {}),
            agent::run_step(&task_b1, &step_b1, &[], &empty_ctx, &cfg, &workdir, |_| {}),
        );
        let res_a1 = res_a1.expect("Gemini step A1 should succeed");
        let res_b1 = res_b1.expect("Gemini step B1 should succeed");
        println!("[E2E A1 Gemini] sid={:?}\n{}", res_a1.native_session_id, res_a1.output);
        println!("[E2E B1 Gemini Isolation] sid={:?}\n{}", res_b1.native_session_id, res_b1.output);
        assert!(res_b1.output.contains("NO_SECRET"), "Session B must be isolated from Session A");

        // Now ask GPT in Session A with shared history from Session A
        let session_a_history = vec![
            ChatMessage {
                id: "m1".into(),
                sender: ChatSender::Me,
                content: step_a1.instruction.clone(),
                timestamp: now_str(),
                task_id: Some("E2E1".into()),
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            ChatMessage {
                id: "m2".into(),
                sender: ChatSender::Gemini,
                content: res_a1.output.clone(),
                timestamp: now_str(),
                task_id: Some("E2E1".into()),
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
        ];
        let full_hist = context::build_full_history_context(&session_a_history, None);
        let step_a2 = TaskStep {
            index: 1,
            agent: AgentKind::Gpt,
            instruction: "刚才 Gemini 写的函数叫什么名字，有什么明显 bug？顺便说出上面提到的暗号。一句话简答。".to_string(),
            model: Some("gpt-6.3-astra".to_string()),
            effort: EffortLevel::Low,
            effective_effort: Some("low".to_string()),
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        };
        let task_a2 = DispatchTask {
            task_id: "E2E2".into(),
            description: step_a2.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step_a2.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E2".into(),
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
        let ctx_a2 = StepExecutionContext {
            full_history_block: full_hist.history_block,
            ..Default::default()
        };
        let res_a2 = agent::run_step(&task_a2, &step_a2, &[], &ctx_a2, &cfg, &workdir, |_| {})
            .await
            .expect("GPT step A2 should succeed");
        println!("[E2E A2 GPT Shared Context] sid={:?}\n{}", res_a2.native_session_id, res_a2.output);
        assert!(res_a2.output.contains("divide_alpha"), "GPT must reference Gemini's function name");
        assert!(res_a2.output.contains("MANGO-7749"), "GPT must see shared session context");

        // --- Test 2: Multimodal (1 PNG image + 1 text file sent to Gemini) ---
        let test_dir = config::session_attachments_dir("e2e_multimodal_tmp");
        let _ = fs::create_dir_all(&test_dir);
        let txt_path = test_dir.join("sample_note.txt");
        fs::write(&txt_path, "Project Codename: STARLIGHT-2026\nOwner: Harness\n").unwrap();
        // Valid 32x32 pure-red PNG generated via System.Drawing
        let red_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAYAAABzenr0AAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAJcEhZcwAADsMAAA7DAcdvqGQAAAAvSURBVFhH7c6hAQAACMOw/f/08BwAJqKmKmnSz7LHdQAAAAAAAAAAAAAAAAAAAANUDfhqnpuFxwAAAABJRU5ErkJggg==";
        let png_bytes = context::decode_base64(red_png_b64).unwrap();
        let img_path = test_dir.join("red_square.png");
        fs::write(&img_path, &png_bytes).unwrap();

        let attachments = vec![
            Attachment {
                id: "att-img".into(),
                file_name: "red_square.png".into(),
                file_path: img_path.display().to_string(),
                mime_type: "image/png".into(),
                size_bytes: png_bytes.len() as u64,
                is_image: true,
                source_paths: Vec::new(),
            },
            Attachment {
                id: "att-txt".into(),
                file_name: "sample_note.txt".into(),
                file_path: txt_path.display().to_string(),
                mime_type: "text/plain".into(),
                size_bytes: 48,
                is_image: false,
                source_paths: Vec::new(),
            },
        ];
        let step_mm = TaskStep {
            index: 1,
            agent: AgentKind::Gemini,
            instruction: "请告诉我：1）附件图片的主颜色是什么；2）文本文件里的 Project Codename 是什么？简短回答。".to_string(),
            model: Some("gemini-3.8-flash".to_string()),
            effort: EffortLevel::Low,
            effective_effort: Some("low".to_string()),
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        };
        let task_mm = DispatchTask {
            task_id: "E2E_MM".into(),
            description: step_mm.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step_mm.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E_MM".into(),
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
        let ctx_mm = StepExecutionContext {
            current_attachments: attachments,
            ..Default::default()
        };
        let res_mm = agent::run_step(&task_mm, &step_mm, &[], &ctx_mm, &cfg, &workdir, |_| {})
            .await
            .expect("Gemini multimodal step should succeed");
        println!("[E2E Multimodal Gemini]\n{}", res_mm.output);
        let _ = fs::remove_dir_all(&test_dir);
        assert!(res_mm.output.contains("STARLIGHT-2026"), "Gemini must read text file content");
        assert!(
            res_mm.output.contains("红") || res_mm.output.to_ascii_lowercase().contains("red"),
            "Gemini must perceive the red PNG image"
        );
    }

    #[test]
    fn project_lifecycle_preserves_disk_and_resolves_workdir() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let proj_dir = std::env::temp_dir().join(format!("harness_proj_safe_{nanos}"));
        fs::create_dir_all(&proj_dir).unwrap();
        let sentinel = proj_dir.join("keep_me.txt");
        fs::write(&sentinel, "do not delete").unwrap();

        let mut state = PersistedState::default();
        let proj = add_project_in_state(&mut state, proj_dir.display().to_string(), None).unwrap();
        assert_eq!(proj.name, proj_dir.file_name().unwrap().to_str().unwrap());

        // Duplicate path rejected
        assert!(add_project_in_state(&mut state, proj_dir.display().to_string(), None).is_err());

        // Attach a session to project and verify workdir resolution
        let sess = Session {
            id: "s-proj-1".to_string(),
            title: "项目会话".to_string(),
            mobile_title: None,
            allowed_agents: AgentKind::all(),
            created_at: now_str(),
            updated_at: now_str(),
            messages: Vec::new(),
            native_sessions: HashMap::new(),
            last_execution: None,
            running_count: 0,
            queued_count: 0,
            project_id: None,
        };
        state.sessions.push(sess);
        set_session_project_in_state(&mut state, "s-proj-1", Some(proj.id.clone())).unwrap();
        let wd = resolve_session_workdir_in_state(&state, "s-proj-1");
        assert_eq!(wd, proj_dir);

        // Email DISPATCH matching session by title naturally preserves project_id & workdir
        let dispatch = DispatchTask {
            task_id: "T900".to_string(),
            description: "mail task".to_string(),
            mode: ExecutionMode::Serial,
            steps: Vec::new(),
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: "u@example.com".to_string(),
            email_id: "e900".to_string(),
            session_name: Some("项目会话".to_string()),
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
        let (matched_id, _, _, was_existing) =
            resolve_or_create_session_in_list(&mut state.sessions, &dispatch);
        assert!(was_existing);
        assert_eq!(matched_id, "s-proj-1");
        assert_eq!(resolve_session_workdir_in_state(&state, &matched_id), proj_dir);

        // Delete project -> MUST NOT delete disk folder or file; session kept with project_id cleared
        delete_project_in_state(&mut state, &proj.id).unwrap();
        assert!(state.projects.is_empty());
        assert!(proj_dir.is_dir(), "Project directory on disk must never be deleted");
        assert!(sentinel.is_file(), "Files inside project directory must never be deleted");
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.sessions[0].project_id, None);
        assert_eq!(resolve_session_workdir_in_state(&state, "s-proj-1"), default_workdir());

        // Cleanup test temp dir
        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn dispatch_project_field_resolution_rules() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir1 = std::env::temp_dir().join(format!("harness_dp1_{nanos}"));
        let dir2 = std::env::temp_dir().join(format!("harness_dp2_{nanos}"));
        let dir3 = std::env::temp_dir().join(format!("harness_dp3_{nanos}"));
        fs::create_dir_all(&dir1).unwrap();
        fs::create_dir_all(&dir2).unwrap();
        fs::create_dir_all(&dir3).unwrap();

        let mut state = PersistedState::default();
        let p1 = add_project_in_state(
            &mut state,
            dir1.display().to_string(),
            Some("demo-stack".to_string()),
        )
        .unwrap();
        let p_dup1 = add_project_in_state(
            &mut state,
            dir2.display().to_string(),
            Some("dup-proj".to_string()),
        )
        .unwrap();
        let _p_dup2 = add_project_in_state(
            &mut state,
            dir3.display().to_string(),
            Some("dup-proj".to_string()),
        )
        .unwrap();

        let mk_task = |tid: &str, sess: Option<&str>, proj: Option<&str>| DispatchTask {
            task_id: tid.to_string(),
            description: "测试任务描述".to_string(),
            mode: ExecutionMode::Serial,
            steps: Vec::new(),
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: "muse@example.com".to_string(),
            email_id: format!("e-{tid}"),
            session_name: sess.map(|s| s.to_string()),
            project_name: proj.map(|s| s.to_string()),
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

        // 1. 项目 + 新会话标题 -> 归属该项目，工作目录为项目目录
        let t1 = mk_task("T101", Some("新特性测试"), Some("demo-stack"));
        let (sid1, title1, _, existed1, note1) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t1,
        );
        assert!(!existed1);
        assert_eq!(title1, "新特性测试");
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid1).unwrap().project_id.as_deref(),
            Some(p1.id.as_str())
        );
        assert_eq!(resolve_session_workdir_in_state(&state, &sid1), dir1);
        assert!(note1.unwrap_or_default().contains(&p1.path));

        // 2. 只写项目、不写会话 -> 以任务编号命名并归属该项目
        let t2 = mk_task("T102", None, Some("demo-stack"));
        let (sid2, title2, _, existed2, _) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t2,
        );
        assert!(!existed2);
        assert_eq!(title2, "T102");
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid2).unwrap().project_id.as_deref(),
            Some(p1.id.as_str())
        );
        assert_eq!(resolve_session_workdir_in_state(&state, &sid2), dir1);

        // 3. 项目不存在 -> 照常新建但不归属项目，DONE 备注精确写明原因
        let t3 = mk_task("T103", Some("无项目测试"), Some("no-such-proj"));
        let (sid3, title3, _, existed3, note3) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t3,
        );
        assert!(!existed3);
        assert_eq!(title3, "无项目测试");
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid3).unwrap().project_id,
            None
        );
        assert_eq!(
            note3.as_deref(),
            Some("项目“no-such-proj”不存在，会话未归属项目")
        );

        // 4. 项目 + 已有会话标题 -> 沿用已有会话原归属，忽略项目字段
        let t4 = mk_task("T104", Some("新特性测试"), Some("dup-proj"));
        let (sid4, _, _, existed4, note4) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t4,
        );
        assert!(existed4);
        assert_eq!(sid4, sid1);
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid4).unwrap().project_id.as_deref(),
            Some(p1.id.as_str()),
            "Existing session's project_id must remain unchanged"
        );
        assert_eq!(note4, None);

        // 5. 同名项目 -> 精确匹配取第一个，备注写明匹配到的路径
        let t5 = mk_task("T105", None, Some("dup-proj"));
        let (sid5, title5, _, existed5, note5) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t5,
        );
        assert!(!existed5);
        assert_eq!(title5, "T105");
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid5).unwrap().project_id.as_deref(),
            Some(p_dup1.id.as_str())
        );
        assert!(note5.as_deref().unwrap_or("").contains(&p_dup1.path));

        // 6. 不带项目且不带会话 -> 保持现有默认标题与不归属行为
        let t6 = mk_task("T106", None, None);
        let (sid6, title6, _, existed6, note6) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t6,
        );
        assert!(!existed6);
        assert_eq!(title6, "T106 测试任务描述");
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid6).unwrap().project_id,
            None
        );
        assert_eq!(note6, None);

        // 7. 直接传已有项目的本地路径（含正斜杠）-> 匹配到已有项目 p1，不重复建项目
        let dir1_fwd = dir1.display().to_string().replace('\\', "/");
        let count_before_path = state.projects.len();
        let t7 = mk_task("T107", Some("按路径匹配已有项目"), Some(&dir1_fwd));
        let (sid7, _, _, existed7, _) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t7,
        );
        assert!(!existed7);
        assert_eq!(state.projects.len(), count_before_path);
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid7).unwrap().project_id.as_deref(),
            Some(p1.id.as_str())
        );

        // 8. 直接传尚未加入列表但真实存在的本地目录 -> 自动注册为项目并归属
        let dir4 = std::env::temp_dir().join(format!("harness_dp4_auto_{nanos}"));
        fs::create_dir_all(&dir4).unwrap();
        let dir4_str = dir4.display().to_string();
        let t8 = mk_task("T108", None, Some(&dir4_str));
        let (sid8, title8, _, existed8, note8) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t8,
        );
        assert!(!existed8);
        assert_eq!(title8, "T108");
        assert_eq!(state.projects.len(), count_before_path + 1);
        assert_eq!(resolve_session_workdir_in_state(&state, &sid8), dir4);
        assert!(note8.unwrap_or_default().contains("自动添加并归属项目"));

        // 9. 传不存在的本地路径 -> 不失败，不归属，备注说明
        let missing_dir = format!("C:\\nonexistent_harness_proj_{nanos}");
        let t9 = mk_task("T109", Some("坏路径"), Some(&missing_dir));
        let (sid9, _, _, _, note9) = resolve_or_create_session_in_list_with_projects(
            &mut state.sessions,
            &mut state.projects,
            &t9,
        );
        assert_eq!(
            state.sessions.iter().find(|s| s.id == sid9).unwrap().project_id,
            None
        );
        assert!(note9.unwrap_or_default().contains("不存在，会话未归属项目"));

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
        let _ = fs::remove_dir_all(&dir3);
        let _ = fs::remove_dir_all(&dir4);
    }

    #[tokio::test]
    async fn session_exec_registry_prevents_concurrent_runs_and_queues_fifo() {
        let reg = Arc::new(SessionExecRegistry::new());

        // Acquire Session A -> busy
        let guard_a1 = reg.try_acquire("sess-A").expect("first acquire must succeed");
        assert!(reg.is_busy("sess-A"));

        // Second local send on Session A -> MUST be rejected immediately (never start second process)
        assert!(
            reg.try_acquire("sess-A").is_none(),
            "busy session must reject concurrent local dispatch"
        );

        // Independent Session B -> NOT blocked by Session A
        let guard_b = reg
            .try_acquire("sess-B")
            .expect("different session must run independently");
        assert!(reg.is_busy("sess-B"));
        drop(guard_b);
        assert!(!reg.is_busy("sess-B"));

        // Email task queued on Session A waits until guard_a1 drops
        let reg_clone = reg.clone();
        let acquired_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_clone = acquired_flag.clone();
        let waiter = tokio::spawn(async move {
            let _g = reg_clone.acquire_queued("sess-A").await;
            flag_clone.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !acquired_flag.load(Ordering::SeqCst),
            "queued task must wait while first step is still running"
        );

        drop(guard_a1);
        waiter.await.unwrap();
        assert!(
            acquired_flag.load(Ordering::SeqCst),
            "queued task must run once previous step finishes"
        );
        assert!(!reg.is_busy("sess-A"));
    }

    #[test]
    fn timeout_preserves_native_resume_and_continue_routes_back_to_same_agent() {
        // Simulate Round 1: User asks GPT to review; GPT emits native thread_id before timing out.
        let m1 = ChatMessage {
            id: "m-1".into(),
            sender: ChatSender::Me,
            content: "请审查整个网络同步模块".into(),
            timestamp: now_str(),
            task_id: Some("L001".into()),
            attachments: Vec::new(),
            is_status: false,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued: false,
        };
        let m2 = ChatMessage {
            id: "m-2".into(),
            sender: ChatSender::Gpt,
            content: "执行失败：步骤 1 (GPT) 执行超时（连续 10 分钟无输出/事件，已运行 15 分钟），已终止进程（PID 9999）".into(),
            timestamp: now_str(),
            task_id: Some("L001".into()),
            attachments: Vec::new(),
            is_status: false,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued: false,
        };
        let m3 = ChatMessage {
            id: "m-3".into(),
            sender: ChatSender::Me,
            content: "继续".into(),
            timestamp: now_str(),
            task_id: Some("L002".into()),
            attachments: Vec::new(),
            is_status: false,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued: false,
        };
        let history = vec![m1, m2, m3];

        // Real-time hook saved native session anchored at m-1 before timeout
        let saved_native = AgentNativeSession {
            session_id: "thread-gpt-t011".into(),
            last_synced_message_id: Some("m-1".into()),
        };

        // 1. Rule-based auto routing for "继续" routes back to GPT (most recent allowed agent)
        let plan = resolve_local_dispatch_plan_with_history(
            "继续",
            Some("Auto"),
            &AgentKind::all(),
            &history,
            Some("m-3"),
        )
        .unwrap();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].agent, AgentKind::Gpt);

        // 2. Native resume context recovers "thread-gpt-t011" and includes only delta (m-2 timeout notice), not m-1
        let (resume_sid, delta) = resolve_resume_context(Some(&saved_native), &history, Some("m-3"));
        assert_eq!(resume_sid.as_deref(), Some("thread-gpt-t011"));
        assert!(delta.contains("已终止进程"));
        assert!(!delta.contains("请审查整个网络同步模块"));

        // 3. Even when last_synced_message_id is None, native session_id is still preserved for resume
        let native_no_anchor = AgentNativeSession {
            session_id: "conv-agy-1".into(),
            last_synced_message_id: None,
        };
        let (resume_sid2, delta2) =
            resolve_resume_context(Some(&native_no_anchor), &history, Some("m-3"));
        assert_eq!(resume_sid2.as_deref(), Some("conv-agy-1"));
        assert!(delta2.is_empty());
    }

    #[test]
    fn failed_dispatch_is_visible_in_session_and_does_not_pollute_processed_ids() {
        let mut persisted = PersistedState::default();
        persisted.sessions.push(Session {
            id: "sess-isaac".into(),
            mobile_title: None,
            title: "以撒联机开发".into(),
            allowed_agents: vec![AgentKind::Gemini, AgentKind::Gpt],
            created_at: "2026-11-24 13:00:00".into(),
            updated_at: "2026-11-24 13:09:24".into(),
            messages: Vec::new(),
            native_sessions: HashMap::new(),
            last_execution: None,
            running_count: 0,
            queued_count: 0,
            project_id: None,
        });
        let mut reported = HashSet::new();

        // 1. Failed email with matching `会话：` routes directly into existing session
        let failed_match = mail::FailedDispatchEmail {
            sender: String::new(), references: vec![], supplemented_ids: vec![], quotes: vec![],
            task_id: "T013".into(),
            subject: "[HARNESS] T013 DISPATCH".into(),
            error: "任务 T013 未解析到任何有效步骤".into(),
            session_name: Some("以撒联机开发".into()),
            uid_key: "uid:1:348".into(),
            message_id: Some("<msg-t013@mail.gmail.com>".into()),
            reply_to: Some("user@example.com".into()),
            email_id: "<msg-t013@mail.gmail.com>".into(),
            raw_body: "任务编号：T013\n会话：以撒联机开发".into(),
            body_preview: "任务编号：T013\n会话：以撒联机开发".into(),
            raw_attachments: Vec::new(),
        };
        let sample_audit = FallbackAudit {
            finish_reason: Some("stop".into()),
            rule_error: "任务 T013 未解析到任何有效步骤".into(),
            model_name: "deepseek-flash".into(),
            json_summary: Some(r#"{"task_id":"T013","task":"","steps":[]}"#.into()),
            validation_result: "失败：模型解析结果验证不通过：任务描述（task）为空".into(),
        };
        let (sid, logs) = record_failed_dispatch_in_state(
            &mut persisted,
            &mut reported,
            &failed_match,
            Some(&sample_audit),
        );
        assert_eq!(sid, "sess-isaac");
        assert_eq!(persisted.sessions.len(), 1);
        assert_eq!(persisted.sessions[0].messages.len(), 1);
        assert!(!persisted.sessions[0].messages[0].is_status);
        assert!(persisted.sessions[0].messages[0].content.contains("DISPATCH 邮件解析/派发失败"));
        assert!(persisted.sessions[0].messages[0].content.contains("未解析到任何有效步骤"));
        // Persisted processed_email_ids MUST remain untouched!
        assert!(!persisted.processed_email_ids.contains("uid:1:348"));
        assert!(!persisted.processed_email_ids.contains("<msg-t013@mail.gmail.com>"));
        // In-memory reported set prevents 30s polling spam during the same run
        assert!(reported.contains("uid:1:348"));
        assert!(reported.contains("<msg-t013@mail.gmail.com>"));
        assert!(logs.iter().any(|l| l.contains("T013")));
        assert!(logs.iter().any(|l| l.contains("[解析兜底] 调用记录") && l.contains("T013")));
        assert!(logs.iter().any(|l| l.contains("[解析兜底] finish_reason=stop")));
        assert!(logs.iter().any(|l| l.contains("[解析兜底] 验证结果")));

        // 2. Failed email with unknown/no session creates `<task_id> 派发失败` session
        let failed_orphan = mail::FailedDispatchEmail {
            sender: String::new(), references: vec![], supplemented_ids: vec![], quotes: vec![],
            task_id: "T099".into(),
            subject: "[HARNESS] T099 DISPATCH".into(),
            error: "无法解析步骤".into(),
            session_name: None,
            uid_key: "uid:1:399".into(),
            message_id: None,
            reply_to: None,
            email_id: "uid:1:399".into(),
            raw_body: "broken".into(),
            body_preview: "broken".into(),
            raw_attachments: Vec::new(),
        };
        let (sid2, logs2) =
            record_failed_dispatch_in_state(&mut persisted, &mut reported, &failed_orphan, None);
        assert_eq!(persisted.sessions.len(), 2);
        let created = persisted.sessions.iter().find(|s| s.id == sid2).unwrap();
        assert_eq!(created.title, "T099 派发失败");
        assert_eq!(created.messages.len(), 1);
        assert!(created.messages[0].content.contains("无法解析步骤"));
        assert!(!persisted.processed_email_ids.contains("uid:1:399"));
        assert!(!logs2.iter().any(|l| l.contains("[解析兜底]")));
        reported.clear();
        persisted.sessions.iter_mut().find(|s| s.id == sid).unwrap().updated_at = "unchanged".into();
        record_failed_dispatch_in_state(&mut persisted, &mut reported, &failed_match, None);
        record_failed_dispatch_in_state(&mut persisted, &mut reported, &failed_orphan, None);
        assert_eq!(persisted.sessions.len(), 2);
        assert!(persisted.sessions.iter().all(|s| s.messages.len() == 1));
        assert_eq!(persisted.sessions.iter().find(|s| s.id == sid).unwrap().updated_at, "unchanged");
        assert!(persisted.processed_email_ids.is_empty());
    }

    #[test]
    fn fallback_success_marks_session_message_and_logs_while_rule_success_stays_clean() {
        let task = DispatchTask {
            task_id: "T301".into(),
            description: "补齐联机心跳".into(),
            mode: ExecutionMode::Serial,
            steps: vec![TaskStep {
                index: 1,
                agent: AgentKind::Gemini,
                instruction: "补齐联机心跳".into(),
                model: Some("gemini-4-neon".into()),
                effort: EffortLevel::High,
                effective_effort: Some("high".into()),
                auto_routed: false,
                explicit_model: None,
                explicit_effort: None,
            }],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: TEST_GMAIL_ACCOUNT.into(),
            email_id: "uid:1:601".into(),
            session_name: Some("以撒联机开发".into()),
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

        // 1. Rule-parsed success: NO fallback notice in session message, NO `[解析兜底]` in logs
        let (rule_logs, rule_msg) = build_dispatch_initial_logs_and_muse_text(
            "2026-11-24 15:20:00",
            "加入已有会话「以撒联机开发」",
            None,
            &task,
            None,
        );
        assert!(!rule_msg.contains("模型兜底解析"));
        assert!(!rule_logs.iter().any(|l| l.contains("[解析兜底]")));

        // 2. Fallback-parsed success: session message carries notice, logs carry rule error + JSON + validation
        let audit = FallbackAudit {
            finish_reason: Some("stop".into()),
            rule_error: "任务 T301 未解析到任何有效步骤".into(),
            model_name: "deepseek-flash".into(),
            json_summary: Some(r#"{"task_id":"T301","task":"补齐联机心跳","steps":[...]}"#.into()),
            validation_result: "验证通过（共 1 步）".into(),
        };
        let (fb_logs, fb_msg) = build_dispatch_initial_logs_and_muse_text(
            "2026-11-24 15:20:00",
            "加入已有会话「以撒联机开发」",
            None,
            &task,
            Some(&audit),
        );
        assert!(fb_msg.contains("（已使用邮件语义理解）"));
        assert!(fb_logs.iter().any(|l| l.contains("[解析兜底] 解析背景")));
        assert!(fb_logs.iter().any(|l| l.contains("[解析兜底] 调用记录") && l.contains("T301")));
        assert!(fb_logs.iter().any(|l| l.contains("[解析兜底] finish_reason=stop")));
        assert!(fb_logs.iter().any(|l| l.contains("[解析兜底] 验证结果：验证通过")));
    }

    #[test]
    fn t013_exact_dispatch_parses_and_resolves_to_existing_session() {
        let body = r#"任务编号：T013
任务：长任务“以撒局域网联机”第 1 轮（T012 未被取走，重发）。目标：两台电脑通过局域网稳定联机玩 The Binding of Isaac: Rebirth。Codex 之前做过联机组件但没做通。先盘点项目现状（Codex 的代码 + T011 可能留下的改动），弄清联机链路通到哪一步、还缺什么；然后继续开发，优先把 host+join 同一局跑通。
项目：The.Binding.of.Isaac.Rebirth
会话：以撒联机开发
准入：Gemini、GPT
执行方式：串行
步骤：
步骤 1：agent Gemini；做什么：盘点项目现有代码并继续开发联机组件，推进到下一个可验证的状态；模型：gemini-4-neon；推理强度：高
步骤 2：agent GPT；做什么：审查步骤 1 的改动，给出审查结论（通过/不通过 + 理由）；模型：gpt-6.3-astra；推理强度：中
要求：只做任务要求的事，不额外加功能；改动要能编译/运行，不要留半截代码。
返回：现状小结 + 本轮改了什么 + 联机链路现在通到哪一步 + 还差什么。
返回文件：审查所需
检查点：15:50 / 16:20 / 16:50"#;

        let task = crate::parser::parse_dispatch_body(
            body,
            Some("T013"),
            Some("user@example.com"),
            "uid:1:348",
        )
        .expect("T013 DISPATCH body must parse cleanly");

        let mut sessions = vec![Session {
            id: "s-1795496364075-2".into(),
            mobile_title: None,
            title: "以撒联机开发".into(),
            allowed_agents: vec![AgentKind::Gemini, AgentKind::Gpt],
            created_at: "2026-11-24 13:00:00".into(),
            updated_at: "2026-11-24 13:09:24".into(),
            messages: Vec::new(),
            native_sessions: HashMap::new(),
            last_execution: None,
            running_count: 0,
            queued_count: 0,
            project_id: Some("p-1".into()),
        }];
        let mut projects = vec![Project {
            id: "p-1".into(),
            name: "The.Binding.of.Isaac.Rebirth".into(),
            path: "D:\\sample-projects\\The.Binding.of.Isaac.Rebirth".into(),
            created_at: "2026-11-24 12:00:00".into(),
        }];

        let (sid, title, allowed, was_existing, project_note) =
            resolve_or_create_session_in_list_with_projects(&mut sessions, &mut projects, &task);
        assert_eq!(sid, "s-1795496364075-2");
        assert_eq!(title, "以撒联机开发");
        assert!(was_existing);
        assert_eq!(allowed, vec![AgentKind::Gemini, AgentKind::Gpt]);
        assert!(project_note.is_none());
        assert_eq!(task.steps.len(), 2);
        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(task.steps[1].agent, AgentKind::Gpt);
    }

    #[test]
    fn structured_verdict_and_session_admission_are_authoritative() {
        let json = "结论：通过\n{\n\"verdict\":\"FAIL\",\n\"reason\":\"漏测\"\n}";
        let result = extract_review_verdict_details(json);
        assert_eq!((result.verdict, result.reason.as_str()), ("不通过", "漏测"));
        assert_eq!(extract_review_conclusion("{\"verdict\":\"pass\"}"), "通过");
        assert_eq!(extract_review_conclusion(&format!("{json}\n{{\"verdict\":\"pass\"}}")), "未明确");
        assert_eq!(extract_review_conclusion("{\"verdict\":true}\n结论：通过"), "未明确");
        assert_eq!(extract_review_conclusion(r#"{"verdict":"不通过","verdict":"通过"}"#), "未明确");
        assert_eq!(extract_review_conclusion("[\n{\"verdict\":\"通过\"}\n]"), "未明确");
        let mut task = crate::parser::parse_dispatch_body("任务：检查\n准入：Gemini\n步骤：1. GPT：检查", Some("T196"), None, "m").unwrap();
        assert!(validate_dispatch_admission(&task, None).is_err());
        let mut sessions = Vec::new();
        task.allowed_agents = Some(vec![AgentKind::Gpt]);
        resolve_or_create_session_in_list(&mut sessions, &task);
        task.allowed_agents = Some(vec![AgentKind::Gemini]);
        assert_eq!(validate_dispatch_admission(&task, sessions.first()).unwrap(), [AgentKind::Gpt]);
        task.steps[0].agent = AgentKind::Gemini;
        assert!(validate_dispatch_admission(&task, sessions.first()).is_err());
    }

    #[test]
    fn review_conclusion_extraction_matches_t014_t015_t016_and_pass_cases() {
        // Real T014/T015/T016 failure mode: GPT text says "不通过（B，需定向修订）"
        assert_eq!(
            extract_review_conclusion("不通过（B，需定向修订）"),
            "不通过"
        );
        assert_eq!(
            extract_review_conclusion("审查结论：不通过（B，需定向修订）\n主要问题：第 1 项通过，第 2 项缺失"),
            "不通过"
        );
        assert_eq!(
            extract_review_conclusion("总体来看，第 1 项检查通过，但最终结论：不通过（B，需定向修订）"),
            "不通过"
        );
        assert_eq!(
            extract_review_conclusion("**审查结论**：不通过（B）"),
            "不通过"
        );

        // Explicit pass cases
        assert_eq!(extract_review_conclusion("通过（A）"), "通过");
        assert_eq!(extract_review_conclusion("审查结论：通过（A）\n所有验收项满足。"), "通过");
        assert_eq!(extract_review_conclusion("PASS"), "通过");

        // Ambiguous / no verdict -> MUST return "未明确", never default PASS
        assert_eq!(
            extract_review_conclusion("已检查 src-tauri/src/runner.rs 与 App.tsx 的变更。"),
            "未明确"
        );
        assert_eq!(extract_review_conclusion(""), "未明确");

        // Review separation: execution agent claiming "审查通过" is NEVER treated as review conclusion
        let exec_only_claiming_pass = vec![CompletedStepOutput {
            step_index: 1,
            agent: AgentKind::Gpt,
            output: "已接上 T017，并交给独立 gpt-6.3-astra / xhigh 审查，结论为 A，通过".into(),
            is_review_step: false,
        }];
        let (concl_no_rev, has_rev) = resolve_done_review_conclusion(&exec_only_claiming_pass);
        assert!(!has_rev);
        assert_ne!(concl_no_rev, "通过");
        assert!(!concl_no_rev.contains("PASS"));

        // Dedicated review step overrides execution step's self-claimed pass
        let exec_and_real_review = vec![
            CompletedStepOutput {
                step_index: 1,
                agent: AgentKind::Gpt,
                output: "已完成实现，自查审查通过，结论为 A，通过".into(),
                is_review_step: false,
            },
            CompletedStepOutput {
                step_index: 2,
                agent: AgentKind::Gpt,
                output: "审查结论：不通过（B，需定向修订）\n存在边界条件遗漏。".into(),
                is_review_step: true,
            },
        ];
        let (concl_real, has_rev2) = resolve_done_review_conclusion(&exec_and_real_review);
        assert!(has_rev2);
        assert_eq!(concl_real, "不通过");

        // Dedicated review step passing
        let exec_and_pass_review = vec![
            CompletedStepOutput {
                step_index: 1,
                agent: AgentKind::Gpt,
                output: "已接手完成剩余功能".into(),
                is_review_step: false,
            },
            CompletedStepOutput {
                step_index: 2,
                agent: AgentKind::Gpt,
                output: "通过（A）".into(),
                is_review_step: true,
            },
        ];
        let (concl_pass, has_rev3) = resolve_done_review_conclusion(&exec_and_pass_review);
        assert!(has_rev3);
        assert_eq!(concl_pass, "通过");
    }

    #[test]
    fn t035_regression_review_step_isolation_conclusion_and_no_truncation() {
        // Exact T035 scenario:
        // Step 1-3: Gemini executes; Step 4: GPT independent review ("C，不通过" + "7/7 通过");
        // Step 5: Gemini gated cleanup & upload ("仅当 GPT 审查通过时执行清理与 GitHub 上传", output has "7/7 全部通过")
        let dispatch_body = r#"任务编号：T035
任务：搭建 Boss直聘自动投递工具
会话：Boss直聘自动投递
准入：Gemini、GPT
执行方式：串行
步骤：
1. Gemini：安装 boss-agent-cli 与登录
2. Gemini：编写配置与试运行脚本
3. Gemini：配置定时任务与自动回复
4. GPT：独立审查上述全部实现与安全限制，给出审查结论
5. Gemini：仅当 GPT 审查通过时执行清理与 GitHub 上传
要求：安全合规
返回：总结
检查点：无"#;
        let task = crate::parser::parse_dispatch_body(
            dispatch_body,
            Some("T035"),
            Some("user@example.com"),
            "uid:1:999",
        )
        .unwrap();

        // Step 5 MUST NOT be misclassified as a review step just because it mentions "仅当 GPT 审查通过时"
        let review_indices = identify_review_step_indices(&task);
        assert_eq!(review_indices, vec![4]);

        let gpt_step4_output = "大哥，**T035 的 GPT 独立审查结论：C，不通过，暂不具备正式自动运行的验收条件。** 已核对本机文件，9 个关键文件与附件 SHA-256 一致；原有离线测试独立重跑 **7/7 通过**，但补充边界检查发现误发和虚报成功问题。";
        let gemini_step5_output = "大哥，本轮本地单元测试复验 7/7 全部通过。依据“仅当 GPT 审查通过时执行清理与 GitHub 上传”的门控规则，已跳过本步。";

        let outputs = vec![
            CompletedStepOutput {
                step_index: 4,
                agent: AgentKind::Gpt,
                output: gpt_step4_output.to_string(),
                is_review_step: review_indices.contains(&4),
            },
            CompletedStepOutput {
                step_index: 5,
                agent: AgentKind::Gemini,
                output: gemini_step5_output.to_string(),
                is_review_step: review_indices.contains(&5),
            },
        ];

        // DONE conclusion MUST be "不通过" (never "通过" from "7/7 通过" or step 5!)
        let (concl, has_rev) = resolve_done_review_conclusion(&outputs);
        assert!(has_rev);
        assert_eq!(concl, "不通过");

        // Review step with ONLY "7/7 通过" and NO explicit conclusion line MUST be "未明确"
        assert_eq!(
            extract_review_conclusion("已检查代码，原有离线测试独立重跑 7/7 通过，暂无其他发现。"),
            "未明确"
        );

        // Even when review output is > 400 chars and conclusion line is at the very end,
        // summarize_outputs_preserving_review MUST preserve the full conclusion line without truncation!
        let long_prefix = "详细核验过程与文件清单说明：".repeat(30);
        let verdict_tail_line = "T035 的 GPT 独立审查结论：C，不通过，暂不具备正式自动运行的验收条件。";
        let long_review_output = format!("{long_prefix}\n{verdict_tail_line}");
        let long_outputs = vec![CompletedStepOutput {
            step_index: 4,
            agent: AgentKind::Gpt,
            output: long_review_output,
            is_review_step: true,
        }];
        let summary = summarize_outputs_preserving_review(&task, &long_outputs);
        assert!(
            summary.contains(verdict_tail_line),
            "DONE summary must preserve full review conclusion line even under truncation: {summary}"
        );
    }

    #[test]
    fn done_dedup_persists_on_disk_and_blocks_duplicate_send_across_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("harness_done_dedup_{nanos}"));
        let state_file = dir.join("harness.state.json");
        let marker_dir = dir.join("done_sent");

        let mut state = PersistedState::default();
        assert!(!is_done_already_sent_in(&state, &marker_dir, "T035"));

        // First send succeeds -> record persisted to both state and atomic disk marker
        let rec = DoneSentRecord {
            task_id: "T035".to_string(),
            subject: "[HARNESS] T035 DONE".to_string(),
            sent_at: "2026-11-26 17:12:05".to_string(),
            via: "smtp.gmail.com:587 (STARTTLS)".to_string(),
            dispatch_email_id: None,
            message_id: Some("<harness-done-T035-1@harness.local>".to_string()),
        };
        record_done_sent_in(&mut state, &marker_dir, rec).unwrap();
        config::save_state_to(&state_file, &state).unwrap();

        // Duplicate trigger in same process -> blocked
        assert!(is_done_already_sent_in(&state, &marker_dir, "T035"));

        // Reload after restart -> still blocked
        let reloaded = config::load_state_from(&state_file);
        assert!(is_done_already_sent_in(&reloaded, &marker_dir, "T035"));

        // Even if state.json were wiped/corrupted by an abrupt kill, atomic disk marker STILL blocks resend!
        let empty_state = PersistedState::default();
        assert!(is_done_already_sent_in(&empty_state, &marker_dir, "T035"));

        // Unrelated task ID is unaffected
        assert!(!is_done_already_sent_in(&reloaded, &marker_dir, "T036"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn done_dedup_strips_variant_suffix_and_sends_only_once_for_t035_and_t035v175503() {
        // 1. Canonical base task ID normalization strips `V` + timestamp/digits variants
        assert_eq!(config::canonical_done_task_id("T035"), "T035");
        assert_eq!(config::canonical_done_task_id("T035V175503"), "T035");
        assert_eq!(config::canonical_done_task_id("t035v175503"), "T035");
        assert_eq!(config::canonical_done_task_id("T035-V175503"), "T035");
        assert_eq!(config::canonical_done_task_id("T035_V20261126175503"), "T035");
        assert_eq!(config::canonical_done_task_id("T035V2"), "T035");
        assert_eq!(config::canonical_done_task_id("DEV123"), "DEV123");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        // Helper simulating DONE dispatch guarded by base-ID dedup
        let try_send = |state: &mut PersistedState,
                        marker_dir: &Path,
                        tid: &str,
                        sent_count: &mut usize| {
            if is_done_already_sent_in(state, marker_dir, tid) {
                return false;
            }
            *sent_count += 1;
            record_done_sent_in(
                state,
                marker_dir,
                DoneSentRecord {
                    task_id: tid.to_string(),
                    subject: format_done_subject(tid),
                    sent_at: "2026-11-26 17:55:03".to_string(),
                    via: "smtp.gmail.com:587 (STARTTLS)".to_string(),
            dispatch_email_id: None,
                    message_id: Some(mail::make_done_message_id(
                        &config::canonical_done_task_id(tid),
                    )),
                },
            )
            .unwrap();
            true
        };

        // 2. Same base task: trigger T035 first, then T035V175503 -> MUST send only once!
        let dir1 = std::env::temp_dir().join(format!("harness_var_dedup_a_{nanos}"));
        let marker_dir1 = dir1.join("done_sent");
        let state_file1 = dir1.join("harness.state.json");
        let mut state1 = PersistedState::default();
        let mut count1 = 0usize;

        assert!(try_send(&mut state1, &marker_dir1, "T035", &mut count1));
        assert!(!try_send(&mut state1, &marker_dir1, "T035V175503", &mut count1));
        assert!(!try_send(&mut state1, &marker_dir1, "T035-V20261126175503", &mut count1));
        assert_eq!(count1, 1, "T035 followed by T035V175503 must send only 1 DONE");

        // Survives restart / reload from disk
        config::save_state_to(&state_file1, &state1).unwrap();
        let mut reloaded1 = config::load_state_from(&state_file1);
        assert!(!try_send(&mut reloaded1, &marker_dir1, "T035V175503", &mut count1));
        assert!(!try_send(&mut PersistedState::default(), &marker_dir1, "T035V175503", &mut count1));
        assert_eq!(count1, 1);

        // 3. Reverse order: trigger T035V175503 first, then T035 -> MUST also send only once!
        let dir2 = std::env::temp_dir().join(format!("harness_var_dedup_b_{nanos}"));
        let marker_dir2 = dir2.join("done_sent");
        let mut state2 = PersistedState::default();
        let mut count2 = 0usize;

        assert!(try_send(&mut state2, &marker_dir2, "T035V175503", &mut count2));
        assert!(!try_send(&mut state2, &marker_dir2, "T035", &mut count2));
        assert!(!try_send(&mut PersistedState::default(), &marker_dir2, "T035", &mut count2));
        assert_eq!(count2, 1, "T035V175503 followed by T035 must send only 1 DONE");

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    #[ignore = "requires local T035 state in %APPDATA%\\Harness (no external email sent)"]
    async fn e2e_t035_compaction_verdict_and_zip_sanitization() {
        let appdata = std::env::var("APPDATA").expect("APPDATA must be set");
        let harness_dir = PathBuf::from(&appdata).join("Harness");
        let state = config::load_state_from(&harness_dir.join(config::STATE_FILE_NAME));
        let t035_task = state
            .tasks
            .iter()
            .find(|t| t.task_id == "T035")
            .expect("T035 task must exist in local harness.state.json");
        let sid = t035_task.session_id.as_deref().expect("T035 session_id");
        let t035_session = state
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .expect("T035 session must exist");

        let gpt_msg = t035_session
            .messages
            .iter()
            .find(|m| m.sender == ChatSender::Gpt && !m.is_status)
            .expect("T035 GPT review message");
        let gemini_last = t035_session
            .messages
            .iter()
            .rev()
            .find(|m| m.sender == ChatSender::Gemini && !m.is_status)
            .expect("T035 final Gemini message");

        let outputs = vec![
            CompletedStepOutput {
                step_index: 4,
                agent: AgentKind::Gpt,
                output: gpt_msg.content.clone(),
                is_review_step: true,
            },
            CompletedStepOutput {
                step_index: 5,
                agent: AgentKind::Gemini,
                output: gemini_last.content.clone(),
                is_review_step: false,
            },
        ];

        // 1. Real T035 review conclusion extraction
        let (verdict, has_rev) = resolve_done_review_conclusion(&outputs);
        assert!(has_rev);
        assert_eq!(verdict, "不通过", "T035 real review conclusion must be 不通过");
        let details = extract_review_verdict_details(&gpt_msg.content);
        assert_eq!(details.verdict, "不通过");
        assert!(details.raw_conclusion_line.contains("C，不通过"));

        // 2. Verdict file roundtrip
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("harness_e2e_t035_{nanos}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        let verdict_path = tmp_dir.join("verdict.json");
        let vrec = ReviewVerdictRecord {
            task_id: "T035".to_string(),
            session_id: sid.to_string(),
            step_index: 4,
            verdict: details.verdict.to_string(),
            reviewer_agent: "GPT".to_string(),
            reviewed_at: now_str(),
            raw_conclusion_line: details.raw_conclusion_line.clone(),
            reason: details.reason.clone(),
        };
        context::write_review_verdict_file(&verdict_path, &vrec).unwrap();
        assert_eq!(
            context::read_review_verdict_file(&verdict_path),
            context::VerdictFileStatus::Valid(vrec.clone())
        );

        // 3. Auto-compaction on REAL T035 session messages
        let small_budget = context::ContextBudget {
            max_messages: 100,
            max_bytes: 20 * 1024,
            max_tokens: 4_800,
            model_context_window: Some(32_000),
            used_model_quota: true,
        };
        let built = context::build_full_history_context_with_budget(
            &t035_session.messages,
            None,
            &small_budget,
            &[vrec],
        );
        assert!(built.compacted);
        assert!(built.missing_critical_items.is_empty());
        let summary = built.summary_text.as_deref().unwrap();
        assert!(summary.contains("不通过"));

        // 4. Pack sample project files (including .ps1 -> .ps1.txt) without inventing variant task IDs
        let sample_dir = std::env::var("HARNESS_TEST_SAMPLE_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_dir());
        if let Some(proj_dir) = sample_dir {
            let paths = vec![
                "README.md".to_string(),
                "config.json".to_string(),
                "run_scheduled.ps1".to_string(),
                "register_schedule.ps1".to_string(),
                "DONE.md".to_string(),
                "test_auto_apply.py".to_string(),
            ];
            let bundle = done_bundle::prepare_done_attachments_with_limits(
                "T035",
                &paths,
                &proj_dir,
                &tmp_dir,
                5,
                5 * 1024 * 1024,
                20 * 1024 * 1024,
            );
            assert_eq!(bundle.attachments.len(), 1);
            assert!(bundle.notes.iter().any(|n| n.contains(".txt")));
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn session_exec_registry_strict_fifo_order_and_drop_safety() {
        let reg = Arc::new(SessionExecRegistry::new());
        let first = match reg.enqueue("sess-fifo") {
            SessionAcquireResult::Immediate(g) => g,
            SessionAcquireResult::Queued(_) => panic!("idle session must acquire immediately"),
        };
        assert!(reg.is_busy("sess-fifo"));
        assert_eq!(reg.queued_count("sess-fifo"), 0);

        // Synchronously enqueue 3 local/email items while busy -> exact FIFO order guaranteed
        let w1 = match reg.enqueue("sess-fifo") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("must queue while busy"),
        };
        let w2_dropped = match reg.enqueue("sess-fifo") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("must queue while busy"),
        };
        let w3 = match reg.enqueue("sess-fifo") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("must queue while busy"),
        };
        assert_eq!(reg.queued_count("sess-fifo"), 3);

        // Drop middle waiter before its turn -> queue must seamlessly skip it without starving w3
        drop(w2_dropped);
        assert_eq!(reg.queued_count("sess-fifo"), 2);

        // Different session is completely unblocked
        let other = reg.try_acquire("sess-other").expect("other session must not block");
        drop(other);

        let order = Arc::new(Mutex::new(Vec::<u32>::new()));
        let o1 = order.clone();
        let h1 = tokio::spawn(async move {
            let _g = w1.wait().await;
            o1.lock().unwrap().push(1);
            tokio::time::sleep(Duration::from_millis(30)).await;
        });
        let o3 = order.clone();
        let h3 = tokio::spawn(async move {
            let _g = w3.wait().await;
            o3.lock().unwrap().push(3);
        });

        drop(first);
        h1.await.unwrap();
        h3.await.unwrap();

        assert_eq!(*order.lock().unwrap(), vec![1, 3]);
        assert!(!reg.is_busy("sess-fifo"));
        assert_eq!(reg.queued_count("sess-fifo"), 0);
    }

    #[test]
    fn paused_task_notice_and_t017_local_takeover_detection() {
        let body = r#"任务编号：T017
任务：继续完善联机同步
会话：以撒联机开发
准入：Gemini、GPT
执行方式：串行
步骤：
步骤 1：agent Gemini；做什么：完成主从房间状态同步；模型：gemini-4-neon；推理强度：高
步骤 2：agent GPT；做什么：审查步骤 1 的改动并给出审查结论；模型：gpt-6.3-astra；推理强度：中
要求：不破坏现有功能
返回：改动摘要
"#;
        let task = crate::parser::parse_dispatch_body(
            body,
            Some("T017"),
            Some("user@example.com"),
            "uid:1:701",
        )
        .unwrap();

        let review_indices = identify_review_step_indices(&task);
        assert_eq!(review_indices, vec![2], "Only step 2 is a dedicated review step");

        let paused = PausedTaskState {
            pause_reason: PauseReason::StepFailed,
            task: task.clone(),
            session_id: "sess-isaac".into(),
            session_title: "以撒联机开发".into(),
            project_note: None,
            muse_msg_id: "m-muse-1".into(),
            failed_step_pos: 0,
            failed_agent: AgentKind::Gemini,
            quota_wait: None,
            failure_reason: "quota exceeded (429)".into(),
            completed_outputs: Vec::new(),
            notes: Vec::new(),
            collected_events: Vec::new(),
            review_step_indices: review_indices,
            partial_progress_summary: vec!["Edited file src/net.lua".into()],
        };

        let notice = format_paused_task_notice(&paused);
        assert!(notice.contains("任务 T017 已暂停"));
        assert!(notice.contains("quota exceeded (429)"));
        assert!(notice.contains("Gemini"));
        assert!(notice.contains("gemini-4-neon"));
        assert!(notice.contains("gpt-6.3-astra"));
        assert!(notice.contains("独立审查"));
        assert!(notice.contains("Edited file src/net.lua"));

        let caps = capabilities::default_capabilities();
        let allowed = vec![AgentKind::Gemini, AgentKind::Gpt];

        // 1. T017-style takeover: picks GPT (excluding failed Gemini) + model gpt-6.3-astra + effort xhigh
        let t017_msg = "Gemini没额度了，gpt有上下文嘛，能看到Gemini执行到哪一步可以接上的话就继续执行，模型采用6.3astra，推理强度为极高，执行完继续交给指定的gpt模型去审查。";
        let det = detect_local_takeover_intent(t017_msg, Some("Auto"), &allowed, &paused, &caps);
        assert_eq!(
            det,
            TakeoverDetection::Matched(TakeoverIntent {
                agent: AgentKind::Gpt,
                model_override: Some("gpt-6.3-astra".into()),
                effort_override: Some("xhigh".into()),
            })
        );

        // 2. Concise takeover message "GPT 接上"
        let det_short = detect_local_takeover_intent("GPT 接上", Some("Auto"), &allowed, &paused, &caps);
        assert_eq!(
            det_short,
            TakeoverDetection::Matched(TakeoverIntent {
                agent: AgentKind::Gpt,
                model_override: None,
                effort_override: None,
            })
        );

        // 3. Disallowed agent
        let det_disallowed =
            detect_local_takeover_intent("DeepSeek 接手吧", Some("Auto"), &allowed, &paused, &caps);
        assert_eq!(det_disallowed, TakeoverDetection::Disallowed(AgentKind::DeepSeek));

        // 4. Unrelated chat while paused -> NotTakeover
        let det_unrelated =
            detect_local_takeover_intent("帮我查下端口占用命令是什么", Some("Auto"), &allowed, &paused, &caps);
        assert_eq!(det_unrelated, TakeoverDetection::NotTakeover);

        // 5. Queued messages are excluded from context history until they start executing
        let msgs = vec![
            ChatMessage {
                id: "m-done".into(),
                sender: ChatSender::Me,
                content: "已完成的历史消息".into(),
                timestamp: now_str(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            ChatMessage {
                id: "m-queued".into(),
                sender: ChatSender::Me,
                content: "还在排队的未来消息".into(),
                timestamp: now_str(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: true,
            },
        ];
        let ctx = context::build_full_history_context(&msgs, None);
        assert!(ctx.history_block.contains("已完成的历史消息"));
        assert!(!ctx.history_block.contains("还在排队的未来消息"));
    }

    #[tokio::test]
    async fn local_message_preempts_running_step_immediately_and_latest_wins_over_email_queue() {
        let reg = Arc::new(SessionExecRegistry::new());
        let running_guard = match reg.enqueue("sess-preempt") {
            SessionAcquireResult::Immediate(g) => g,
            SessionAcquireResult::Queued(_) => panic!("idle session must acquire immediately"),
        };

        // An email DISPATCH task queues FIFO behind the currently running step
        let email_waiter = match reg.enqueue("sess-preempt") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("email dispatch must queue while busy"),
        };
        assert_eq!(
            reg.queued_count("sess-preempt"),
            1,
            "FIFO email task must be counted in queued_count"
        );

        // User sends local message M1 -> preempts running step and claims urgent slot (NOT queued)
        let active_token = StepCancelToken::new();
        active_token.preempt();
        assert_eq!(
            active_token.cancel_reason(),
            Some(CancelReason::PreemptedByLocalMessage)
        );

        let local_m1 = match reg.acquire_urgent("sess-preempt") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("must wait briefly for running step cleanup"),
        };
        // Urgent local message must NOT inflate email queued_count
        assert_eq!(reg.queued_count("sess-preempt"), 1);

        // User rapidly sends local message M2 before previous step finishes exiting:
        // M2 replaces M1 in the single urgent slot (no local queue!), M1 is immediately superseded
        let local_m2 = match reg.acquire_urgent("sess-preempt") {
            SessionAcquireResult::Queued(w) => w,
            SessionAcquireResult::Immediate(_) => panic!("must wait briefly for running step cleanup"),
        };
        assert!(
            local_m1.wait_or_superseded().await.is_none(),
            "Superseded local message M1 must exit immediately without executing"
        );

        let exec_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let ord_m2 = exec_order.clone();
        let h_m2 = tokio::spawn(async move {
            let _g = local_m2
                .wait_or_superseded()
                .await
                .expect("latest local message M2 must win the slot");
            ord_m2.lock().unwrap().push("local_M2");
            tokio::time::sleep(Duration::from_millis(20)).await;
        });

        let ord_email = exec_order.clone();
        let h_email = tokio::spawn(async move {
            let _g = email_waiter.wait().await;
            ord_email.lock().unwrap().push("email_FIFO");
        });

        // Preempted step finishes killing its process tree and drops its guard -> M2 jumps ahead of queued email!
        drop(running_guard);
        h_m2.await.unwrap();
        h_email.await.unwrap();

        assert_eq!(
            *exec_order.lock().unwrap(),
            vec!["local_M2", "email_FIFO"],
            "Latest local message must run immediately ahead of FIFO email queue, followed by queued email"
        );
        assert!(!reg.is_busy("sess-preempt"));
        assert_eq!(reg.queued_count("sess-preempt"), 0);
    }

    #[test]
    fn suspended_email_task_auto_resume_state_and_context_include_new_local_message() {
        let body = r#"任务编号：T018
任务：补齐断线重连心跳
会话：以撒联机开发
准入：Gemini、GPT
执行方式：串行
步骤：
步骤 1：agent Gemini；做什么：实现客户端断线重连逻辑；模型：gemini-4-neon；推理强度：高
步骤 2：agent GPT；做什么：审查步骤 1 的改动并给出审查结论；模型：gpt-6.3-astra；推理强度：中
要求：不破坏现有功能
返回：改动摘要
"#;
        let task = crate::parser::parse_dispatch_body(
            body,
            Some("T018"),
            Some("user@example.com"),
            "uid:1:801",
        )
        .unwrap();
        let review_indices = identify_review_step_indices(&task);
        assert_eq!(review_indices, vec![2]);

        // Simulate step 1 of T018 being preempted by a local user message -> saved in SuspendedEmailTask (no DONE)
        let suspended = SuspendedEmailTask {
            task: task.clone(),
            session_id: "sess-isaac".into(),
            session_title: "以撒联机开发".into(),
            allowed_agents: vec![AgentKind::Gemini, AgentKind::Gpt],
            muse_msg_id: "m-muse-t018".into(),
            project_note: None,
            resume_step_pos: 0,
            completed_outputs: Vec::new(),
            notes: Vec::new(),
            collected_events: Vec::new(),
            review_step_indices: review_indices.clone(),
        };
        assert_eq!(suspended.resume_step_pos, 0);
        assert_eq!(suspended.task.steps.len(), 2);

        // Session messages after local message ran: original DISPATCH, local supplement, preemption notice, local reply
        let session_msgs = vec![
            ChatMessage {
                id: "m-muse-t018".into(),
                sender: ChatSender::Muse,
                content: "[T018] 补齐断线重连心跳（串行，共 2 步）".into(),
                timestamp: now_str(),
                task_id: Some("T018".into()),
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            ChatMessage {
                id: "m-local-1".into(),
                sender: ChatSender::Me,
                content: "补充需求：重连间隔改为 3 秒，最多重试 5 次".into(),
                timestamp: now_str(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            ChatMessage {
                id: "m-preempt-notice".into(),
                sender: ChatSender::Muse,
                content: PREEMPTED_SESSION_NOTICE.into(),
                timestamp: now_str(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            ChatMessage {
                id: "m-local-reply".into(),
                sender: ChatSender::Gemini,
                content: "收到，已记下重连 3 秒、最多 5 次的要求。".into(),
                timestamp: now_str(),
                task_id: Some("L001".into()),
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            },
            // Another later DISPATCH email queued behind T018 must stay excluded from T018's auto-resume context
            ChatMessage {
                id: "m-muse-t019-queued".into(),
                sender: ChatSender::Muse,
                content: "[T019] 下一个排队邮件任务".into(),
                timestamp: now_str(),
                task_id: Some("T019".into()),
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: true,
            },
        ];

        // When T018 auto-resumes (`is_auto_resume = true`, `exclude_id = None`):
        // it sees the local supplement + reply, while keeping queued T019 excluded!
        let ctx = context::build_full_history_context(&session_msgs, None);
        assert!(ctx.history_block.contains("重连间隔改为 3 秒"));
        assert!(ctx.history_block.contains("已记下重连 3 秒"));
        assert!(!ctx.history_block.contains("T019"));

        // If auto-resume later fails, it falls back cleanly to PausedTaskState with remaining steps intact
        let paused_fallback = PausedTaskState {
            pause_reason: PauseReason::StepFailed,
            task: suspended.task,
            session_id: suspended.session_id,
            session_title: suspended.session_title,
            project_note: suspended.project_note,
            muse_msg_id: suspended.muse_msg_id,
            failed_step_pos: suspended.resume_step_pos,
            failed_agent: AgentKind::Gemini,
            quota_wait: None,
            failure_reason: "quota exceeded during auto-resume".into(),
            completed_outputs: suspended.completed_outputs,
            notes: suspended.notes,
            collected_events: suspended.collected_events,
            review_step_indices: suspended.review_step_indices,
            partial_progress_summary: Vec::new(),
        };
        let notice = format_paused_task_notice(&paused_fallback);
        assert!(notice.contains("任务 T018 已暂停"));
        assert!(notice.contains("quota exceeded during auto-resume"));
        assert!(notice.contains("gpt-6.3-astra"));
        assert_eq!(SESSION_BUSY_PREEMPT_HINT, "发送将打断当前步骤并立即执行");
    }

    #[test]
    fn dispatch_with_mime_attachment_saves_to_project_notifies_agent_and_done_remarks() {
        use lettre::message::{
            header::ContentType, Attachment as MailAttachment, MultiPart, SinglePart,
        };
        use lettre::Message;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_dir = std::env::temp_dir().join(format!("harness_t041_proj_{nanos}"));
        fs::create_dir_all(&project_dir).unwrap();

        let csv_payload = "会员ID,消费金额\nM001,128.5\nM002,340.0\n".as_bytes().to_vec();
        let body_text = format!(
            "任务编号：T041\n任务：数据挖掘大作业分析\n项目：{}\n执行方式：串行\n步骤：\n1. Gemini：读取本地消费数据并生成分析报告\n",
            project_dir.display()
        );
        let raw_email = Message::builder()
            .from(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .to(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .subject("[HARNESS] T041 DISPATCH")
            .multipart(
                MultiPart::mixed()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(body_text),
                    )
                    .singlepart(
                        MailAttachment::new("member_consumption.csv".to_string()).body(
                            csv_payload.clone(),
                            ContentType::parse("text/csv").unwrap(),
                        ),
                    ),
            )
            .unwrap()
            .formatted();

        let parsed = mail::parse_explicit_protocol_email_bytes(&raw_email, "uid:1:410").unwrap();
        let mail::ParsedDispatchEmail::Task { mut task, .. } = parsed else {
            panic!("expected ParsedDispatchEmail::Task");
        };
        assert_eq!(task.raw_attachments.len(), 1);

        let mut persisted = PersistedState::default();
        let (sid, _, _, _, project_note) = resolve_or_create_session_in_list_with_projects(
            &mut persisted.sessions,
            &mut persisted.projects,
            &task,
        );
        apply_dispatch_attachments_in_state(&persisted, &sid, &mut task);

        let expected_path = project_dir.join("member_consumption.csv");
        assert!(expected_path.is_file(), "attachment must be saved to project root");
        assert_eq!(fs::read(&expected_path).unwrap(), csv_payload);
        assert!(task.raw_attachments.is_empty());
        assert_eq!(task.dispatch_attachments.len(), 1);
        assert_eq!(
            task.dispatch_attachments[0].saved_path,
            expected_path.display().to_string()
        );

        // Agent prompt must include exact saved attachment absolute path
        let agent_prompt = agent::build_raw_prompt(&task, &task.steps[0], &[]);
        let expected_prefix = format!("附件已保存：{}（", expected_path.display());
        assert!(
            agent_prompt.contains(&expected_prefix),
            "agent prompt must tell agent exact attachment path, got:\n{agent_prompt}"
        );

        // DONE remarks must report count and exact saved path
        let att_done_note = format_dispatch_attachments_done_note(&task)
            .expect("DONE attachment remark must be present");
        assert!(att_done_note.contains("共 1 个"));
        assert!(att_done_note.contains(&expected_path.display().to_string()));
        let mut done_notes = vec![format!("会话：{}", task.task_id)];
        if let Some(pn) = project_note {
            done_notes.push(pn);
        }
        done_notes.push(att_done_note);
        let done_body = format_done_body(
            "T041",
            "分析完成",
            &project_dir.display().to_string(),
            "未明确",
            "无",
            &[],
            &done_notes.join("；"),
        );
        assert!(done_body.contains("备注："));
        assert!(done_body.contains("DISPATCH 附件：共 1 个"));
        assert!(done_body.contains(&expected_path.display().to_string()));

        let _ = fs::remove_dir_all(&project_dir);
    }

    #[test]
    fn dispatch_attachments_fallback_dir_conflict_rename_size_cap_and_gmail_blocked_exts() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("harness_att_rules_{nanos}"));
        fs::create_dir_all(&temp_dir).unwrap();

        // 1. No project -> fallback dir is attachments/<session_id>/<task_id>/input
        let mut persisted = PersistedState::default();
        let no_proj_task = crate::parser::parse_dispatch_body(
            "任务编号：T044\n任务：无项目附件测试\n步骤：\n1. Gemini：查看附件\n",
            Some("T044"),
            None,
            "uid:1:44",
        )
        .unwrap();
        let (sid, _, _, _, _) = resolve_or_create_session_in_list_with_projects(
            &mut persisted.sessions,
            &mut persisted.projects,
            &no_proj_task,
        );
        let fallback_dir = resolve_dispatch_attachment_dir_in_state(&persisted, &sid, &no_proj_task);
        assert_eq!(
            fallback_dir,
            config::task_input_attachments_dir(&sid, "T044")
        );
        assert!(fallback_dir
            .to_string_lossy()
            .ends_with(&format!("attachments\\{sid}\\T044\\input")));

        // 2. Filename conflict auto-rename (_1, _2) without overwriting existing files
        fs::write(temp_dir.join("data.csv"), b"original_0").unwrap();
        fs::write(temp_dir.join("data_1.csv"), b"original_1").unwrap();
        let conflict_res = save_dispatch_attachments_with_limit(
            &[
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "data.csv".into(),
                    mime_type: "text/csv".into(),
                    data: b"incoming_2".to_vec(),
                },
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "run.ps1".into(),
                    mime_type: "text/plain".into(),
                    data: b"Write-Host 'ok'".to_vec(),
                },
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "tool.exe".into(),
                    mime_type: "application/octet-stream".into(),
                    data: b"MZtest".to_vec(),
                },
            ],
            &temp_dir,
            done_bundle::MAX_DONE_ATTACH_BYTES,
        );
        assert_eq!(conflict_res.saved.len(), 3);
        assert_eq!(conflict_res.saved[0].saved_name, "data_2.csv");
        assert_eq!(fs::read(temp_dir.join("data.csv")).unwrap(), b"original_0");
        assert_eq!(fs::read(temp_dir.join("data_1.csv")).unwrap(), b"original_1");
        assert_eq!(fs::read(temp_dir.join("data_2.csv")).unwrap(), b"incoming_2");
        // Gmail-blocked .ps1 and .exe renamed with .txt suffix + note
        assert_eq!(conflict_res.saved[1].saved_name, "run.ps1.txt");
        assert!(conflict_res.saved[1].renamed_for_safety);
        assert_eq!(conflict_res.saved[2].saved_name, "tool.exe.txt");
        assert!(conflict_res.saved[2].renamed_for_safety);
        assert!(conflict_res.notes.iter().any(|n| n.contains(".txt")));

        // 3. Total size cap: saves prefix, skips remainder with note, never fails task
        let cap_dir = temp_dir.join("cap_case");
        let cap_res = save_dispatch_attachments_with_limit(
            &[
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "first.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    data: vec![1u8; 60],
                },
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "second.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    data: vec![2u8; 60],
                },
                IncomingEmailAttachment {source_email_id:"test".into(),part_index:0,
                    file_name: "third.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    data: vec![3u8; 20],
                },
            ],
            &cap_dir,
            100,
        );
        assert_eq!(cap_res.total_count, 3);
        assert_eq!(cap_res.saved.len(), 1);
        assert_eq!(cap_res.saved[0].saved_name, "first.bin");
        assert!(cap_dir.join("first.bin").is_file());
        assert!(!cap_dir.join("second.bin").exists());
        assert!(!cap_dir.join("third.bin").exists());
        assert!(cap_res
            .notes
            .iter()
            .any(|n| n.contains("上限") && n.contains("second.bin") && n.contains("third.bin")));

        let mut cap_task = no_proj_task;
        cap_task.dispatch_attachments = cap_res.saved;
        cap_task.dispatch_attachment_notes = cap_res.notes;
        cap_task.dispatch_attachment_total_count = cap_res.total_count;
        let done_note = format_dispatch_attachments_done_note(&cap_task).unwrap();
        assert!(done_note.contains("共 3 个"));
        assert!(done_note.contains("已保存 1 个"));
        assert!(done_note.contains("second.bin"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn done_summary_preserves_full_long_report_without_truncation() {
        let task = DispatchTask {
            task_id: "T047-LONG-TEST".to_string(),
            description: "核实安装、MCP、Skill 与记事本最小实测".to_string(),
            mode: ExecutionMode::Serial,
            steps: vec![],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: TEST_GMAIL_ACCOUNT.to_string(),
            email_id: "test-long-done".to_string(),
            session_name: Some("验证会话".to_string()),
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

        let long_gemini_report = format!(
            "大哥，收到 T047。我先一次性核实安装、Antigravity 与 Codex 的 MCP/Skill 配置，并同步执行记事本最小实测。\n\
             大哥，T047 核实结论：\n\
             1. **安装与 MCP**：`agent-desktop@1.3.1` **已装好**（无缺失、未重装）；Antigravity 与 Codex 的 MCP **均已配通**（75 个工具含 `desktop_snapshot`/`desktop_click`）。\n\
             2. **Skill**：Antigravity 与 Codex 两侧 Skill **均已就位并加载**。\n\
             3. **记事本最小实测**：{}\n\
             4. **最终结论**：所有检查项全部通过，无新增修改与偏离。",
            "已启动 notepad.exe、抓取无障碍树、写入文本并清理关闭进程（实测通过）。".repeat(45)
        );
        assert!(long_gemini_report.chars().count() > 1500);

        let review_output = "本轮独立复核已完成。\n详细核验过程：".to_string()
            + &"核对测试与源码逻辑正常。".repeat(30)
            + "\nGPT 独立审查结论：通过（18/18 离线测试通过，12/12 DOM 场景通过）。";

        let outputs = vec![
            CompletedStepOutput {
                step_index: 1,
                agent: AgentKind::Gemini,
                output: long_gemini_report.clone(),
                is_review_step: false,
            },
            CompletedStepOutput {
                step_index: 2,
                agent: AgentKind::Gpt,
                output: review_output.clone(),
                is_review_step: true,
            },
        ];

        let summary = summarize_outputs_preserving_review(&task, &outputs);
        let (review_conclusion, _) = resolve_done_review_conclusion(&outputs);
        let body = format_done_body(
            &task.task_id,
            &summary,
            r"D:\workspace",
            review_conclusion,
            "无",
            &[],
            "会话：验证会话",
        );

        assert!(body.contains("2. **Skill**：Antigravity 与 Codex 两侧 Skill **均已就位并加载**。"));
        assert!(body.contains("4. **最终结论**：所有检查项全部通过，无新增修改与偏离。"));
        assert!(body.contains("GPT 独立审查结论：通过（18/18 离线测试通过，12/12 DOM 场景通过）。"));
        assert!(body.contains("审查结论：通过"));
        assert!(!body.contains("desktop_snapshot`/..."));

        // Verify RFC 5322 email serialization roundtrip keeps full body intact
        let subject = format_done_subject(&task.task_id);
        let (msg, skipped) = mail::build_done_email_message_with_id(
            TEST_GMAIL_ACCOUNT,
            TEST_GMAIL_ACCOUNT,
            &[],
            &subject,
            &body,
            &[],
            None,
        )
        .unwrap();
        assert!(skipped.is_empty());
        let raw_bytes = msg.formatted();
        let parsed = mailparse::parse_mail(&raw_bytes).unwrap();
        let decoded_body = parsed.get_body().unwrap();
        assert_eq!(decoded_body.replace("\r\n", "\n"), body);
    }
}
