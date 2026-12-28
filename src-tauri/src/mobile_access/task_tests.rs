use super::*;

fn dispatch(email: &str) -> DispatchTask {
    crate::parser::parse_dispatch_body("任务编号：T103\n任务：检查\n执行方式：串行\n步骤：\n步骤 1：agent GPT；做什么：审查实现并给出审查结论\n",Some("T103"),None,email).unwrap()
}

pub(in crate::mobile_access) fn fixture() -> PersistedState {
    let mut db:PersistedState=serde_json::from_value(json!({
        "sessions":[{"id":"s","title":"会话","project_id":"p","allowed_agents":["Gpt"],"created_at":"t","updated_at":"t",
            "messages":[{"id":"m","sender":"Gpt","task_id":"T103","timestamp":"t","content":"{\"verdict\":\"通过\"}",
                "attachments":[{"id":"a","file_name":"result.md","file_path":"DO_NOT_SEND","mime_type":"text/plain","size_bytes":42,"is_image":false}],
                "process_events":[{"id":"e","title":"DO_NOT_SEND","kind":"Command","status":"Done","timestamp":"t"}]},
                {"id":"other","sender":"Me","task_id":"T103","timestamp":"t","content":"DO_NOT_SEND"}]}],
        "projects":[{"id":"p","name":"示例","path":"DO_NOT_SEND","created_at":"t"}],
        "tasks":[{"task_id":"T103","description":"DO_NOT_SEND","mode":"Serial","status":"Completed","current_step":"DO_NOT_SEND","logs":["DO_NOT_SEND"],"created_at":"t","updated_at":"t","session_id":"s"}]
    })).unwrap();
    let task = dispatch("first");
    let rec = &mut db.tasks[0];
    rec.batches
        .push(Batch::new("s", "start", "first", &task.steps, false));
    Batch::index(
        rec,
        &task,
        "s",
        &task.steps[0],
        "m",
        Some(&db.sessions[0].messages[0].content),
    );
    Batch::finish(rec, "completed");
    db
}

fn results(db: &PersistedState, id: &str, cursor: &str) -> Value {
    read(
        db,
        &[],
        &[],
        &AppConfig::default(),
        Some(id),
        true,
        &Filter {
            batch: id.into(),
            cursor: cursor.into(),
            ..Default::default()
        },
    )
    .unwrap()
}

fn list_and_detail(db: &PersistedState, cfg: &AppConfig) -> [Value; 2] {
    let query = |id: Option<&str>| read(db, &[], &[], cfg, id, false, &Filter::default()).unwrap();
    [
        query(None)["items"][0].clone(),
        query(Some(&key("s", "start"))),
    ]
}

#[test]
fn mobile_titles_filter_full_local_upload_and_dispatch_sources_before_cutting() {
    let cfg = AppConfig {
        gmail_app_password: "abcdefghijklmnoP".into(),
        ..Default::default()
    };
    let prefix = "甲".repeat(12);
    let source = format!("{prefix}{}尾", cfg.gmail_app_password);
    let upload = AttachmentUpload {
        file_name: source.clone(),
        mime_type: String::new(),
        data_base64: String::new(),
    };
    let mut task = dispatch("first");
    task.description = source.clone();
    let (_, desktop, _, _) = runner::resolve_or_create_session_in_list(&mut vec![], &task);
    let mail = runner::dispatch_mobile_title(&cfg, &task, &desktop);
    let mut db = fixture();
    for ((desktop, mobile), expected) in [
        (
            runner::derive_new_session_titles(&cfg, None, &source, &[]),
            format!("{prefix}[已隐藏]尾"),
        ),
        (
            runner::derive_new_session_titles(&cfg, None, "", &[upload]),
            format!("{prefix}[已隐藏]尾"),
        ),
        ((desktop, mail), format!("T103 {prefix}[已隐藏]尾")),
    ] {
        assert!(desktop.ends_with("abcdefgh"));
        db.sessions[0].title = desktop;
        db.sessions[0].mobile_title = Some(mobile);
        let restored = serde_json::from_value(serde_json::to_value(&db).unwrap()).unwrap();
        for view in list_and_detail(&restored, &cfg) {
            assert_eq!(view["session"], expected);
            assert!(!view.to_string().contains("abcdefgh"));
        }
    }
}

#[test]
fn legacy_titles_use_stable_identifier_and_explicit_titles_are_filtered() {
    let mut db = fixture();
    db.sessions[0].title = "无法还原的残片".into();
    let cfg = AppConfig {
        deepseek_api_key: "privateValue".into(),
        ..Default::default()
    };
    for view in list_and_detail(&db, &cfg) {
        assert_eq!(view["session"], format!("会话 {}", &digest("s")[..12]));
        assert!(!view.to_string().contains("残片"));
    }
    let custom = "自定义标题 privateValue";
    let mut task = dispatch("first");
    task.session_name = Some(custom.into());
    for title in [
        runner::derive_new_session_titles(&cfg, Some(custom), "原消息", &[]).1,
        runner::dispatch_mobile_title(&cfg, &task, custom),
    ] {
        db.sessions[0].mobile_title = Some(title);
        for view in list_and_detail(&db, &cfg) {
            assert_eq!(view["session"], "自定义标题 [已隐藏]");
        }
    }
}

#[test]
fn codex_phase_controls_mobile_summary_review_text_and_attachments() {
    let progress = json!({"type":"agentMessage","phase":"commentary","text":"进度内容"});
    let no_phase = json!({"type":"agentMessage","text":"进度内容"});
    let final_msg =
        json!({"type":"agentMessage","phase":"final_answer","text":"{\"verdict\":\"通过\"}"});
    let blank = json!({"type":"agentMessage","phase":"final_answer","text":"  "});
    let failed =
        json!({"type":"agentMessage","phase":"final_answer","status":"failed","text":"进度内容"});
    let mut incomplete = crate::agent::CodexReply::default();
    incomplete.completed_item(&final_msg);
    assert!(!incomplete.finish(false).1);
    for (items, terminal, expected) in [
        (vec![&progress], vec![], false),
        (vec![&no_phase], vec![], false),
        (vec![], vec![&failed], false),
        (vec![], vec![&progress, &blank], false),
        (vec![&progress, &final_msg], vec![], true),
        (vec![], vec![&final_msg, &progress], true),
    ] {
        let mut reply = crate::agent::CodexReply::default();
        for item in items {
            reply.completed_item(item);
        }
        reply.completed_turn(&json!({"items":terminal}));
        let (text, verified) = reply.finish(true);
        assert_eq!(verified, expected);
        if !expected {
            assert_eq!(text, "进度内容");
        }
        let mut db = fixture();
        db.sessions[0].messages[0].content = text;
        let task = dispatch("first");
        Batch::index(
            &mut db.tasks[0],
            &task,
            "s",
            &task.steps[0],
            "m",
            verified.then_some(db.sessions[0].messages[0].content.as_str()),
        );
        let views = list_and_detail(&db, &AppConfig::default());
        assert_eq!(views[1]["steps"][0]["done"], true);
        for view in views {
            assert_eq!(view["summary"].is_string(), expected);
            assert!(!view.to_string().contains("进度内容"));
        }
        let page = results(&db, &key("s", "start"), "");
        assert_eq!(page["missing"], !expected);
        if expected {
            assert_eq!(page["result"]["verdict"], "通过");
            assert_eq!(page["result"]["text"], final_msg["text"]);
            assert_eq!(
                results(&db, &key("s", "start"), "1")["files"][0]["name"],
                "result.md"
            );
        } else {
            assert!(
                page["result"].is_null() && page["files"] == json!([]) && page["next"].is_null()
            );
        }
    }
}

#[test]
fn gemini_acp_mobile_results_require_only_final_chunks_and_matching_body() {
    let answer = r#"{"verdict":"通过"}"#;
    let final_chunk = json!({"phase":"final_answer","content":{"text":answer}});
    let unmarked = json!({"content":{"text":"正在核实。"}});
    let progress = json!({"phase":"commentary","content":{"text":"进度"}});
    let unknown = json!({"phase":"unknown","content":{"text":"未知"}});
    for (chunks, stop, verified) in [
        (vec![&final_chunk], "end_turn", true),
        (vec![&unmarked], "end_turn", false),
        (vec![&unmarked, &final_chunk], "end_turn", false),
        (vec![&final_chunk, &unmarked], "end_turn", false),
        (vec![&progress, &final_chunk], "end_turn", false),
        (vec![&unknown], "end_turn", false),
        (vec![&final_chunk], "cancelled", false),
    ] {
        let mut reply = crate::agent::AcpReply::default();
        let mut desktop = String::new();
        for chunk in chunks {
            desktop.push_str(chunk["content"]["text"].as_str().unwrap());
            reply.update("agent_message_chunk", chunk);
        }
        assert_eq!(reply.text, desktop);
        let confirmed = reply.verified(&json!({"result":{"stopReason":stop}}));
        assert_eq!(confirmed, verified);
        let mut db = fixture();
        let mut task = dispatch("first");
        task.steps[0].agent = AgentKind::Gemini;
        task.return_files = Some(ReturnFilesSpec::ReviewNeeded);
        db.tasks[0].batches[0].files.push(("result.md".into(), 42));
        db.sessions[0].allowed_agents = vec![AgentKind::Gemini];
        let msg = &mut db.sessions[0].messages[0];
        msg.sender = ChatSender::Gemini;
        msg.content = reply.text.clone();
        Batch::index(
            &mut db.tasks[0],
            &task,
            "s",
            &task.steps[0],
            "m",
            confirmed.then_some(&reply.text),
        );
        let mut data = serde_json::to_value(db).unwrap();
        let restored: PersistedState = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(restored.sessions[0].messages[0].content, desktop);
        if verified {
            let page = results(&restored, &key("s", "start"), "");
            assert_eq!(page["result"]["text"], answer);
            assert_eq!(page["result"]["verdict"], "通过");
            assert_eq!(
                results(&restored, &key("s", "start"), "1")["files"][0]["name"],
                "result.md"
            );
            let mut changed = restored;
            changed.sessions[0].messages[0].content.push_str("changed");
            assert_gemini_hidden(&changed);
            let step = &mut data["tasks"][0]["batches"][0]["steps"][0];
            assert_eq!(step["final_reply_verified"], true);
            assert!(step
                .as_object_mut()
                .unwrap()
                .remove("gemini_body_sha256")
                .is_some());
            assert_gemini_hidden(&serde_json::from_value(data).unwrap());
        } else {
            assert_gemini_hidden(&restored);
            let mut explicit = restored;
            task.return_files = Some(ReturnFilesSpec::Explicit(vec!["report.md".into()]));
            Batch::index(
                &mut explicit.tasks[0],
                &task,
                "s",
                &task.steps[0],
                "m",
                None,
            );
            explicit.tasks[0].batches[0].files = vec![("report.md".into(), 42)];
            let page = results(&explicit, &key("s", "start"), "");
            assert_eq!(page["files"], json!([{"name":"report.md","size":42}]));
            assert!(page["result"].is_null());
        }
    }
}

fn assert_gemini_hidden(db: &PersistedState) {
    let views = list_and_detail(db, &AppConfig::default());
    assert_eq!(views[1]["steps"][0]["done"], true);
    assert!(views.iter().all(|v| v["summary"].is_null()));
    let id = key("s", "start");
    let page = results(db, &id, "");
    assert_eq!(page["missing"], true);
    assert!(page["result"].is_null() && page["files"] == json!([]) && page["next"].is_null());
    assert!(read(
        db,
        &[],
        &[],
        &AppConfig::default(),
        Some(&id),
        true,
        &Filter {
            batch: id.clone(),
            cursor: "1".into(),
            ..Default::default()
        }
    )
    .is_none());
}

#[test]
fn legacy_confirmed_flag_cannot_confirm_mobile_results_on_reload() {
    let mut data = serde_json::to_value(fixture()).unwrap();
    let step = &mut data["tasks"][0]["batches"][0]["steps"][0];
    assert_eq!(
        step.as_object_mut().unwrap().remove("final_reply_verified"),
        Some(json!(true))
    );
    step["confirmed"] = json!(true);
    let db = serde_json::from_value(data).unwrap();
    let views = list_and_detail(&db, &AppConfig::default());
    assert_eq!(views[1]["steps"][0]["done"], true);
    assert!(views.iter().all(|v| v["summary"].is_null()));
    let page = results(&db, &key("s", "start"), "");
    assert_eq!(page["missing"], true);
    assert!(page["result"].is_null() && page["files"] == json!([]));
}

#[test]
fn pause_reasons_survive_reload_without_exposing_failure_details() {
    let mut db = fixture();
    db.tasks[0].batches[0].outcome = None;
    db.tasks[0].batches[0].steps[0].reply = None;
    db.tasks[0].status = TaskStatus::Paused;
    db.tasks[0].paused_state = Some(
        serde_json::from_value(json!({
            "task":dispatch("first"),"session_id":"s","session_title":"会话","failed_step_pos":0,
            "failed_agent":"Gpt","failure_reason":"DO_NOT_SEND"
        }))
        .unwrap(),
    );
    let check = |db: &PersistedState, status: &str, note: &str| {
        let restored = serde_json::from_value(serde_json::to_value(db).unwrap()).unwrap();
        for view in list_and_detail(&restored, &AppConfig::default()) {
            assert_eq!(view["status"], status);
            assert_eq!(view["note"], format!("第 1 步 · GPT · {note}"));
            assert!(!view.to_string().contains("DO_NOT_SEND"));
        }
    };
    check(&db, "paused", "暂停原因待确认，请回桌面核实");
    db.tasks[0].paused_state.as_mut().unwrap().pause_reason = PauseReason::StepFailed;
    check(&db, "paused", "步骤失败，等待接手");
    db.tasks[0].paused_state.as_mut().unwrap().quota_wait = Some(crate::quota::QuotaWait::new(
        "DO_NOT_SEND".into(),
        None,
        100,
        Some(200),
        false,
        0,
    ));
    for absent in [false, true] {
        let mut denied = db.clone();
        denied.sessions[0].allowed_agents = vec![AgentKind::Gemini];
        let record = &mut denied.tasks[0];
        let probe = crate::quota::Check::begin(record, 230).unwrap();
        let session = (!absent).then_some(&denied.sessions[0]);
        assert!(matches!(
            runner::claim_recovery(&probe, record, session),
            Some(Err(_))
        ));
        let paused = record.paused_state.as_ref().unwrap();
        assert!(paused.quota_wait.is_none());
        assert!(matches!(paused.pause_reason, PauseReason::Unknown));
        assert!(probe.claim(record, &AgentKind::all()).is_none());
        check(&denied, "paused", "暂停原因待确认，请回桌面核实");
    }
    crate::quota::on_restart(&mut db.tasks[0]);
    check(&db, "quota", "额度耗尽");
    let mut restarted: PersistedState =
        serde_json::from_value(serde_json::to_value(&db).unwrap()).unwrap();
    assert!(crate::quota::stop(
        &mut db.tasks[0],
        crate::quota::Stop::UserPause
    ));
    crate::quota::on_restart(&mut db.tasks[0]);
    check(&db, "paused", "已手动暂停自动恢复，可手动接手");
    restarted.tasks[0].status = TaskStatus::Running;
    crate::quota::on_restart(&mut restarted.tasks[0]);
    check(
        &restarted,
        "paused",
        "自动恢复执行期间退出，请先回桌面核实进度",
    );
    let paused = db.tasks[0].paused_state.as_mut().unwrap();
    paused.pause_reason = PauseReason::StepFailed;
    paused.completed_outputs.push(CompletedStepOutput {
        step_index: 2,
        agent: AgentKind::Gpt,
        output: "DO_NOT_SEND".into(),
        is_review_step: false,
    });
    check(&db, "paused", "部分步骤已完成，当前步骤失败，等待接手");
}

#[test]
fn followup_and_reload_keep_separate_replies_and_delivery() {
    let mut db = fixture();
    let task = dispatch("second");
    let rec = &mut db.tasks[0];
    rec.batches
        .push(Batch::new("s", "next", "second", &task.steps, false));
    let first = &key("s", "start");
    let second = &key("s", "next");
    Batch::index(
        rec,
        &dispatch("first"),
        "s",
        &task.steps[0],
        "m",
        Some(&db.sessions[0].messages[0].content),
    );
    Batch::index(
        rec,
        &task,
        "wrong",
        &task.steps[0],
        "m",
        Some(&db.sessions[0].messages[0].content),
    );
    assert!(results(&db, second, "")["missing"].as_bool().unwrap());
    let mut reply = db.sessions[0].messages[0].clone();
    reply.id = "new".into();
    reply.content = "新批次".into();
    reply.attachments.clear();
    db.sessions[0].messages.push(reply);
    Batch::index(
        &mut db.tasks[0],
        &task,
        "s",
        &task.steps[0],
        "new",
        Some(&db.sessions[0].messages[2].content),
    );
    let pending:PendingDoneEmail=serde_json::from_value(json!({"subject":"DO_NOT_SEND","body":"DO_NOT_SEND","reply_to":"DO_NOT_SEND","session_id":"s","dispatch_email_id":"first","final_status":"Completed"})).unwrap();
    let mut newer: PendingDoneEmail = pending.clone();
    newer.dispatch_email_id = Some("second".into());
    db.tasks[0].pending_done = Some(newer);
    for delivery in ["retry", "failed", "sent"] {
        runner::apply_done_receipt(&mut db.tasks[0], &pending, delivery, |_| {
            panic!("stale receipt changed current task")
        });
        assert_eq!(
            db.tasks[0]
                .pending_done
                .as_ref()
                .unwrap()
                .dispatch_email_id
                .as_deref(),
            Some("second")
        );
        let rows = rows(&db, &[], &[]);
        let view = |id: &str| {
            rows.iter()
                .find(|r| r.id == id)
                .unwrap()
                .view(&AppConfig::default(), "示例", false)
        };
        assert_eq!(view(first)["delivery"], delivery);
        assert!(view(second)["delivery"].is_null());
    }
    let mut db: PersistedState = serde_json::from_slice(&serde_json::to_vec(&db).unwrap()).unwrap();
    assert_eq!(results(&db, first, "")["result"]["verdict"], "通过");
    assert_eq!(
        results(&db, first, "1")["files"],
        json!([{"name":"result.md","size":42}])
    );
    assert_eq!(results(&db, second, "")["result"]["text"], "新批次");
    assert!(read(
        &db,
        &[],
        &[],
        &AppConfig::default(),
        Some(first),
        true,
        &Filter {
            batch: second.clone(),
            ..Default::default()
        }
    )
    .is_none());
    db.sessions[0].messages[2].task_id = Some("T104".into());
    assert_eq!(results(&db, second, "")["missing"], true);
}

#[test]
fn deleted_session_does_not_hide_or_supply_a_new_batch() {
    let mut db = fixture();
    db.sessions[0].id = "replacement".into();
    db.sessions[0].messages[0].content = "新会话".into();
    let task = dispatch("new");
    let rec = &mut db.tasks[0];
    rec.batches.push(Batch::new(
        "replacement",
        "start",
        "new",
        &task.steps,
        false,
    ));
    Batch::index(
        rec,
        &task,
        "replacement",
        &task.steps[0],
        "m",
        Some(&db.sessions[0].messages[0].content),
    );
    let visible = rows(&db, &[], &[]);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, key("replacement", "start"));
    assert_eq!(results(&db, &visible[0].id, "")["result"]["text"], "新会话");
    assert!(read(
        &db,
        &[],
        &[],
        &AppConfig::default(),
        Some(&key("s", "start")),
        false,
        &Filter::default()
    )
    .is_none());
}

#[test]
fn queue_binds_once_without_inventing_a_wait_from_pending() {
    let mut db = fixture();
    let mut q = Waiting {
        trigger: "start".into(),
        session: "s".into(),
        task: None,
        at: 100,
        routing: false,
        source: "本地",
    };
    let id = rows(&db, &[], &[])[0].id.clone();
    let mut empty = db.clone();
    empty.tasks.clear();
    assert_eq!(rows(&empty, std::slice::from_ref(&q), &[])[0].id, id);
    q.task = Some("T103".into());
    q.source = "邮件";
    db.tasks[0].batches.clear();
    db.tasks[0].status = TaskStatus::Pending;
    db.tasks[0].current_step = "排队".into();
    assert_eq!(rows(&db, &[], &[])[0].status, "unknown");
    let waiting = rows(&db, std::slice::from_ref(&q), &[]);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, id);
    assert_eq!(waiting[0].status, "queued");
    db.tasks[0].batches = fixture().tasks.remove(0).batches;
    for outcome in ["rejected", "failed", "partial", "interrupted", "completed"] {
        Batch::finish(&mut db.tasks[0], outcome);
        assert_eq!(rows(&db, &[], &[])[0].status, outcome);
    }
}

#[test]
fn notification_targets_stay_in_their_batch_even_without_a_reply() {
    let mut state = SharedInner::default();
    state.persisted = fixture();
    let session = &mut state.persisted.sessions[0];
    session.messages[1].id = "start".into();
    let mut next = session.messages[0].clone();
    next.id = "new".into();
    session.messages.push(next);
    let task = dispatch("second");
    let rec = &mut state.persisted.tasks[0];
    rec.batches.push(Batch::new("s", "next", "second", &task.steps, false));
    Batch::index(rec, &task, "s", &task.steps[0], "new", None);
    Batch::finish(rec, "completed");
    for (kind, reply, expected) in [
        ("delivery", Some("m"), "m"),
        ("failed", Some("m"), "m"),
        ("failed", None, "start"),
        ("interrupted", None, "start"),
    ] {
        let old = &mut state.persisted.tasks[0].batches[0];
        old.outcome = Some(if kind == "delivery" { "completed" } else { kind }.into());
        old.delivery = (kind == "delivery").then(|| "failed".into());
        old.steps[0].reply = reply.map(String::from);
        let alerts = task_alerts(&state, 2);
        let old = alerts.iter().find(|a| a.id == key("s", "start")).unwrap();
        assert_eq!(old.kind, kind);
        assert_eq!(old.message.as_deref(), Some(expected));
        assert_eq!(alerts[0].message.as_deref(), Some("new"));
    }
    state.persisted.sessions[0].messages.remove(1);
    assert!(task_alerts(&state, 2)[1].message.is_none());
}

#[test]
fn notification_outcomes_follow_detail_and_hide_private_fields() {
    let mut state = SharedInner::default();
    state.persisted = fixture();
    for outcome in ["completed","partial","failed","rejected","interrupted"] {
        Batch::finish(&mut state.persisted.tasks[0], outcome);
        let alert = task_alerts(&state, 1).pop().unwrap();
        assert_eq!(alert.kind, outcome);
        assert_eq!(alert.id, key("s", "start"));
        assert_eq!(alert.message.as_deref(), Some("m"));
    }
    state.persisted.tasks[0].batches[0].outcome = None;
    state.persisted.tasks[0].status = TaskStatus::Paused;
    assert_eq!(task_alerts(&state, 1)[0].kind, "takeover");
    state.persisted.tasks[0].status = TaskStatus::Running;
    assert!(task_alerts(&state, 1).is_empty());
    state.live_runs.push(serde_json::from_value(json!({"run_id":"live","session_id":"s","task_id":"T103","step_index":1,"agent":"Gpt","label":"DO_NOT_SEND","elapsed_secs":37,
        "pending_approval":{"request_id":"request","session_id":"s","run_id":"live","agent":"Gpt","tool_name":"DO_NOT_SEND","summary":"DO_NOT_SEND"}})).unwrap());
    let mut running = state.live_runs[0].clone();
    running.run_id = "other".into();
    running.pending_approval = None;
    state.live_runs.push(running);
    assert_eq!(task_alerts(&state, 1)[0].request.as_deref(), Some("request"));
    let source = std::sync::Arc::new(Mutex::new(state));
    let weak = std::sync::Arc::downgrade(&source);
    let alerts = phone_alerts(&weak).unwrap();
    assert_eq!(alerts[0].1, "approval");
    let wire = serde_json::to_string(&alerts).unwrap();
    assert!(!wire.contains("DO_NOT_SEND") && !wire.contains("request") && !wire.contains("T103"));
    let mut guard = source.lock().unwrap();
    assert!(phone_alerts(&weak).is_none());
    guard.live_runs[0].pending_approval = None;
    drop(guard);
    assert!(phone_alerts(&weak).unwrap().is_empty());
}

#[test]
fn live_paused_and_quota_hide_internal_context() {
    let mut db = fixture();
    db.tasks[0].batches[0].outcome = None;
    db.tasks[0].status = TaskStatus::Running;
    let live=serde_json::from_value(json!({"run_id":"live","session_id":"s","task_id":"T103","step_index":1,"agent":"Gpt","label":"DO_NOT_SEND","elapsed_secs":37,
        "pending_approval":{"request_id":"request","session_id":"s","run_id":"live","agent":"Gpt","tool_name":"DO_NOT_SEND","summary":"DO_NOT_SEND"}})).unwrap();
    let list = read(
        &db,
        &[],
        &[live],
        &AppConfig::default(),
        None,
        false,
        &Filter::default(),
    )
    .unwrap();
    assert_eq!(list["items"][0]["status"], "running");
    assert_eq!(list["items"][0]["runs"][0]["seconds"], 37);
    assert_eq!(list["items"][0]["runs"][0]["approval"], true);
    assert!(!list.to_string().contains("DO_NOT_SEND"));
    let paused=serde_json::from_value(json!({"task":dispatch("first"),"session_id":"s","session_title":"会话","failed_step_pos":0,"failed_agent":"Gpt","failure_reason":"DO_NOT_SEND"})).unwrap();
    db.tasks[0].status = TaskStatus::Paused;
    db.tasks[0].paused_state = Some(paused);
    assert_eq!(rows(&db, &[], &[])[0].status, "paused");
    let mut wait = crate::quota::QuotaWait::new(
        "DO_NOT_SEND".into(),
        Some("DO_NOT_SEND".into()),
        100,
        Some(200),
        false,
        0,
    );
    wait.checking = true;
    db.tasks[0].paused_state.as_mut().unwrap().quota_wait = Some(wait);
    let detail = rows(&db, &[], &[])[0].view(&AppConfig::default(), "示例", true);
    assert_eq!(detail["status"], "quota");
    assert_eq!(
        detail["quota"],
        json!({"checking":true,"reset":200,"next":230})
    );
    assert!(!detail.to_string().contains("DO_NOT_SEND"));

    // Gemini quota wait exposes the same unified mobile status, note, and quota fields.
    let mut gemini_task = dispatch("first");
    gemini_task.steps[0].agent = AgentKind::Gemini;
    gemini_task.steps[0].model = Some("gemini-4-neon".into());
    db.sessions[0].allowed_agents = vec![AgentKind::Gemini];
    let paused = db.tasks[0].paused_state.as_mut().unwrap();
    paused.task = gemini_task;
    paused.failed_agent = AgentKind::Gemini;
    paused.quota_wait = Some(crate::quota::QuotaWait::new_for_pool(
        "DO_NOT_SEND".into(),
        crate::usage::GEMINI_MODELS_POOL.into(),
        Some("DO_NOT_SEND".into()),
        100,
        Some(200),
        false,
        0,
    ));
    let gemini_detail = rows(&db, &[], &[])[0].view(&AppConfig::default(), "示例", true);
    assert_eq!(gemini_detail["status"], "quota");
    assert_eq!(gemini_detail["note"], "第 1 步 · Gemini · 额度耗尽");
    assert_eq!(
        gemini_detail["quota"],
        json!({"checking":false,"reset":200,"next":230})
    );
    assert!(!gemini_detail.to_string().contains("DO_NOT_SEND"));
}

#[test]
fn local_parallel_partial_success_and_legacy_are_not_success() {
    let mut db = fixture();
    let rec = &mut db.tasks[0];
    rec.mode = ExecutionMode::Parallel;
    rec.batches[0].local = true;
    rec.batches[0].steps.push(Step {
        model: None,
        requested: None,
        mapped: None,
        reported: None,
        number: 2,
        agent: AgentKind::Gemini,
        review: false,
        reply: None,
        confirmed: false,
        gemini_body_sha256: None,
    });
    Batch::finish(rec, "completed");
    assert_eq!(rows(&db, &[], &[])[0].status, "partial");
    db.tasks[0].batches.clear();
    assert_eq!(rows(&db, &[], &[])[0].status, "unknown");
}

#[test]
fn unconfirmed_reply_never_reaches_summary_files_or_text() {
    let mut db = fixture();
    let mut task = dispatch("first");
    task.return_files = Some(ReturnFilesSpec::ReviewNeeded);
    Batch::index(&mut db.tasks[0], &task, "s", &task.steps[0], "m", None);
    db.tasks[0].batches[0].files = vec![("unverified.md".into(), 42)];
    let view = rows(&db, &[], &[])[0].view(&AppConfig::default(), "示例", true);
    assert!(view["summary"].is_null());
    assert_eq!(view["steps"][0]["done"], true);
    let page = results(&db, &key("s", "start"), "");
    assert_eq!(page["missing"], true);
    assert!(page["result"].is_null() && page["files"] == json!([]));
}

#[test]
fn duplicate_message_id_and_stale_running_fail_closed() {
    let mut db = fixture();
    let duplicate = db.sessions[0].messages[0].clone();
    db.sessions[0].messages.push(duplicate);
    assert_eq!(results(&db, &key("s", "start"), "")["missing"], true);
    db.tasks[0].batches[0].outcome = None;
    db.tasks[0].status = TaskStatus::Running;
    let db: PersistedState = serde_json::from_value(serde_json::to_value(db).unwrap()).unwrap();
    assert_eq!(rows(&db, &[], &[])[0].status, "unknown");
}

#[test]
fn filter_and_list_cursor_page_thirty_at_a_time() {
    let mut db = fixture();
    for n in 0..31 {
        let mut r = db.tasks[0].clone();
        r.task_id = format!("T2{n:02}");
        r.batches[0].id = key("s", &r.task_id);
        db.tasks.push(r);
    }
    let mut filter = Filter {
        task: "t2".into(),
        project: "示例".into(),
        status: "completed".into(),
        ..Default::default()
    };
    let list = |f: &Filter| read(&db, &[], &[], &AppConfig::default(), None, false, f);
    let first = list(&filter).unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 30);
    filter.cursor = first["next"].as_str().unwrap().into();
    let last = list(&filter).unwrap();
    assert!(last["next"].is_null());
    assert_eq!(last["items"].as_array().unwrap().len(), 1);
    assert!(!first["items"]
        .as_array()
        .unwrap()
        .contains(&last["items"][0]));
    filter.cursor = "invalid".into();
    assert!(list(&filter).is_none());
}

#[test]
fn redact_before_unicode_paging_and_remove_paths() {
    let mut db = fixture();
    let cfg = AppConfig {
        gmail_app_password: "DO_NOT_SEND".into(),
        deepseek_api_key: "privateValue".into(),
        ..Default::default()
    };
    let m = &mut db.sessions[0].messages[0];
    m.content = format!(
        "{}DO_NOT_SEND privateValue\nBearer abcdef\nsk-1234567890\n结束",
        "甲".repeat(4094)
    );
    m.attachments[0].file_name = r"C:\DO_NOT_SEND\文件.md".into();
    let id = key("s", "start");
    let page = |n: &str| {
        read(
            &db,
            &[],
            &[],
            &cfg,
            Some(&id),
            true,
            &Filter {
                batch: id.clone(),
                cursor: n.into(),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let joined = format!(
        "{}{}",
        page("0")["result"]["text"].as_str().unwrap(),
        page("1")["result"]["text"].as_str().unwrap()
    );
    assert_eq!(joined, clean(&cfg, &db.sessions[0].messages[0].content));
    for secret in ["DO_NOT_SEND", "privateValue", "abcdef", "1234567890"] {
        assert!(!joined.contains(secret))
    }
    assert_eq!(page("2")["files"][0]["name"], "文件.md");
}

#[test]
fn mail_notice_precedes_record_filter_and_phone_only_sends_v1_tuple() {
    let mut state=SharedInner::default();
    let n=MailNotice{id:digest("test"),chain_key:"<mail>".into(),session_id:"s".into(),message_id:"m".into(),
        task_label:"代号".into(),kind:MailNoticeKind::Clarify,summary:"只在详情提供完整说明".into(),token:"f1234567".into(),updated_at_ms:1234};
    state.ephemeral_mail_notices.push(n.clone());
    for saved in [false,true] {
        if saved {
            state.persisted=serde_json::from_value(json!(&*state.notice_view())).unwrap();
            state.ephemeral_mail_notices.clear();
        }
        let alerts=task_alerts(&state,1);
        assert_eq!(alerts.len(),1);
        let alert=&alerts[0];
        assert_eq!(alert.session,"s");
        assert_eq!(alert.message.as_deref(),Some("m"));
        let view=state.notice_view();
        assert!(view.tasks.is_empty());
        let detail=read(&view,&[],&[],&state.config,Some(&n.id),false,&Filter::default()).unwrap();
        assert_eq!(detail["note"],n.summary);
        assert_eq!(detail["status"],"rejected");
        drop(view);
        let source=std::sync::Arc::new(Mutex::new(state));
        assert_eq!(phone_alerts(&std::sync::Arc::downgrade(&source)).unwrap(),[(n.id.clone(),"rejected".into(),n.token.clone())]);
        state=std::sync::Arc::into_inner(source).unwrap().into_inner().unwrap();
    }
}
