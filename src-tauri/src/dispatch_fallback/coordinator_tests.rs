use super::*;
use crate::mail::{PollFilter, PollOutcome};
use serde_json::json;

fn route(subject: &str, body: &str, id: u32) -> RoutedDispatchEmail {
    let raw=format!("From: user@example.org\r\nSubject: {subject}\r\nMessage-ID: <m{id}>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}");
    let mut out = PollOutcome::default();
    PollFilter::default()
        .decode_candidate(7, id, raw.as_bytes(), &mut out)
        .unwrap();
    out.emails.remove(0)
}
fn response(v: Value) -> semantic_router::SemanticOutput {
    semantic_router::SemanticOutput {
        content: v.to_string(),
        actual_model: None,
        finish_reason: Some("stop".into()),
    }
}
async fn run(route: RoutedDispatchEmail, prior: Option<&Draft>, v: Value) -> Interpretation {
    let mut calls = 0;
    // Exercise model decoding directly, including inputs now handled locally.
    let mail = match route {
        RoutedDispatchEmail::Incoming(m) | RoutedDispatchEmail::FastControl { mail: m, .. } => m,
        _ => panic!(),
    };
    let r = semantic::online(mail, prior, &[], "test", |_, _| {
        calls += 1;
        let output = response(v.clone());
        async move { Ok(output) }
    }).await;
    assert_eq!(calls, 1);
    r
}
fn work(i: Interpretation) -> Draft {
    match i.outcome {
        Outcome::Work(d) => d,
        Outcome::TechnicalUnavailable(e) => panic!("{e}"),
        _ => panic!("notify"),
    }
}
fn plan(action: &str, rows: Value) -> Value {
    json!({"action":action,"intent_note":"本信委托","ignored_lines":[],"steps":rows})
}
#[tokio::test]
async fn controls_and_active_scope() {
    for field in ["", "返回文件：无", "返回文件：review_needed"] {
        let r = route(
            "[HARNESS] T301 DISPATCH",
            &format!("操作：接手\n接手步骤：1\n{field}"),
            1,
        );
        let d = work(
            MailDispatchCoordinator::interpret(
                r,
                None,
                &[],
                "test",
                SemanticMode::Online,
                |_, _| async { panic!() },
            )
            .await,
        );
        assert_eq!(d.request.action, MailBusinessAction::Takeover);
        assert_eq!(d.request.task.task_id, "T301");
        assert!(d.pending_slot.is_none());
    }
    for extra in [
        "会话：海鸥",
        "模型：limited",
        r"返回文件：D:\留存，不用办.txt",
    ] {
        let r = route(
            "[HARNESS] T301 DISPATCH",
            &format!("操作：接手\n接手步骤：1\n{extra}"),
            1,
        );
        let mut v = plan("notify", json!([]));
        v["ignored_lines"] = json!([1, 2, 3]);
        assert!(matches!(run(r, None, v).await.outcome, Outcome::Notify(_)));
    }
    for id in ["T101", "T102", "T111"] {
        let r = route(
            &format!("[HARNESS] {id} DISPATCH"),
            "操作：重启\n步骤：1. GPT：核对「模型：未设置」！推理强度：high\n模型：limited",
            1,
        );
        let mut v = plan("followup", json!([]));
        v["ignored_lines"] = json!([1]);
        let d = work(run(r, None, v).await);
        assert_eq!(d.request.action, MailBusinessAction::Followup);
        assert_eq!(d.request.task.task_id, id);
        assert!(d.pending_slot.is_none());
        assert_eq!(
            d.request.task.steps[0].explicit_model.as_deref(),
            Some("limited")
        );
        assert_eq!(
            d.request.task.steps[0].explicit_effort.as_deref(),
            Some("high")
        );
    }
}
#[tokio::test]
async fn mixed_source_order_and_gap_fill() {
    let r = route(
        "Mix",
        "步骤：1. GPT：头\n2. Gemini：尾\n补一件\n> 1. GPT：引文",
        1,
    );
    let mut v = plan(
        "followup",
        json!([{"source_line":2},{"source_line":1},{"source_line":1},{"instruction":"同义改写","source_lines":[2]},{"quote_ref":{"block":1,"step":1}},{"instruction":"补一件","source_lines":[3]}]),
    );
    v["target"] = json!({"resolved":"T612"});
    v["quote_selections"] = json!([{"block":1,"step":1}]);
    let d = work(run(r, None, v).await);
    assert_eq!(
        d.request
            .task
            .steps
            .iter()
            .map(|s| s.instruction.as_str())
            .collect::<Vec<_>>(),
        ["头", "尾", "引文", "补一件"]
    );
    let r = route("[HARNESS] T900 DISPATCH", "用引文\n> 1. GPT：加水", 2);
    let v = plan(
        "dispatch",
        json!([{"quote_ref":{"block":1,"step":3}},{"quote_ref":{"block":1,"step":1}}]),
    );
    let d = work(run(r, None, v).await);
    assert_eq!(d.pending_slot, Some(Slot::StepSlot(0)));
    let mut v = plan("dispatch", json!([{"source_line":1}]));
    v["prior_draft"] = json!("answer");
    v["target"] = json!({"resolved":"T999"});
    let d = work(run(route("Re: Mix", "步骤：1. GPT：醒面", 3), Some(&d), v).await);
    assert_eq!(d.request.task.task_id, "T900");
    assert!(d.pending_slot.is_none());
    assert_eq!(
        d.request
            .task
            .steps
            .iter()
            .map(|s| s.instruction.as_str())
            .collect::<Vec<_>>(),
        ["醒面", "加水"]
    );
}
#[tokio::test]
async fn corrections_only_replace_their_slot() {
    let body = "步骤：1. GPT：汇总\n返回文件：\nD:\\头.md\nbad\nbad2\nD:\\尾.md";
    let d = work(
        run(
            route("[HARNESS] T900 DISPATCH", body, 1),
            None,
            plan("dispatch", json!([])),
        )
        .await,
    );
    assert_eq!(d.pending_slot, Some(Slot::File(1)));
    let mut v = plan("dispatch", json!([]));
    v["prior_draft"] = json!("answer");
    v["target"] = json!({"resolved":"T999"});
    let d = work(
        run(
            route("Re: Case", r"返回文件：D:\中.md", 2),
            Some(&d),
            v.clone(),
        )
        .await,
    );
    assert_eq!(d.pending_slot, Some(Slot::File(2)));
    v["return_files"] = json!([r"D:\中二.md"]);
    let d = work(run(route("Re: Case", r"D:\中二.md", 3), Some(&d), v).await);
    assert!(d.pending_slot.is_none());
    assert_eq!(d.request.task.task_id, "T900");
    assert_eq!(
        d.files,
        [r"D:\头.md", r"D:\中.md", r"D:\中二.md", r"D:\尾.md"]
    );
    assert_eq!(d.request.chain_seen_ids.len(), 6);
    let mut cancel = plan("notify", json!([]));
    cancel["prior_draft"] = json!("cancel");
    let i = run(
        route("Re: Case", r"返回文件：D:\示例.md", 4),
        Some(&d),
        cancel,
    )
    .await;
    assert!(i.cancel && matches!(i.outcome, Outcome::Notify(_)));
}
#[tokio::test]
async fn deferred_choice_and_empty_explanation() {
    let mut v = plan("takeover", json!([]));
    v["target"] = json!({"pending":"sender_reserved"});
    v["agent"] = json!("Gemini");
    let d = work(
        run(
            route("Case", "这事我再选\n发送方式：排队\n返回文件：无", 1),
            None,
            v,
        )
        .await,
    );
    assert_eq!(d.pending_slot, Some(Slot::TaskId));
    let mut v = plan("dispatch", json!([]));
    v["prior_draft"] = json!("answer");
    v["target"] = json!({"resolved":"T612"});
    let d = work(run(route("Re: Case", "用 T612", 2), Some(&d), v).await);
    let r = d.request.takeover_request.unwrap();
    assert_eq!((r.step_index, r.agent), (None, Some(AgentKind::Gemini)));
    assert_eq!(d.request.task.send_mode, MessageSendMode::Queue);
    assert!(d.request.task.clear_return_files);
    let mut v = plan("followup", json!([]));
    v["target"] = json!({"resolved":"T612"});
    v["task"] = json!("补一条说明");
    let d = work(run(route("Case", "给 T612 补一条说明", 1), None, v).await);
    assert!(d.pending_slot.is_none() && d.request.task.steps.is_empty())
}
#[tokio::test]
async fn pending_reply_uses_the_decision_when_relation_is_omitted() {
    let d = work(
        run(
            route(
                "轮班",
                "等我选定单号后接手，保留批注\n返回文件：无\n发送方式：排队",
                1,
            ),
            None,
            json!({"intent_note":"编号待定","action":"takeover","takeover_step":3,
            "agent":"Gemini","task":"保留批注"}),
        )
        .await,
    );
    for (intent, cancel) in [("知会", false), ("撤回", true)] {
        let t = run(
            route("Re: 轮班", "说明", 2),
            Some(&d),
            json!({"intent_note":intent,"action":"notify"}),
        )
        .await;
        assert!(matches!(t.outcome, Outcome::Notify(_)));
        assert_eq!(t.cancel, cancel);
    }
    let mut answer = json!({"intent_note":"办理","action":"takeover",
        "target":{"resolved":"T812"},"task":"多余的改写","send_mode":"立即执行"});
    let reply = || route("Re: 轮班", "定 T812", 3);
    let completed = work(run(reply(), Some(&d), answer.clone()).await);
    assert_eq!(completed.chain_key, d.chain_key);
    assert!(completed.pending_slot.is_none());
    assert_eq!(completed.request.task.description, "保留批注");
    assert_eq!(completed.request.task.send_mode, MessageSendMode::Queue);
    assert!(completed.request.task.clear_return_files);
    assert_eq!(completed.request.task.task_id, "T812");
    answer["prior_draft"] = json!("unrelated");
    assert_ne!(
        work(run(reply(), Some(&d), answer).await).chain_key,
        d.chain_key
    );
}

#[tokio::test]
async fn compact_dispatch_and_misplaced_file_list_keep_the_plan() {
    let r = route("清点", "请 Gemini 清点库存，排在后面", 1);
    let v = json!({"intent_note":"办理","action":"dispatch","task":"清点库存",
        "agent":"Gemini","send_mode":"排队","expected_return":[r"D:\总表.xlsx","明细.xlsx"]});
    let d = work(run(r, None, v).await);
    assert_eq!(d.request.task.steps.len(), 1);
    assert_eq!(d.request.task.steps[0].agent, AgentKind::Gemini);
    assert_eq!(d.request.task.steps[0].instruction, "清点库存");
    assert_eq!(d.request.task.send_mode, MessageSendMode::Queue);
    assert_eq!(d.pending_slot, Some(Slot::File(1)));
    assert_eq!(d.files, [r"D:\总表.xlsx", "明细.xlsx"]);
}

#[tokio::test]
async fn m2_online_failures_never_run_ambiguous_embedded_protocol() {
    for error in [
        "timeout",
        "error",
        "length",
        "invalid_json",
        "schema",
        "bounds",
    ] {
        let mut calls = 0;
        let r = route("[HARNESS] T900 DISPATCH", "背景材料，是否执行待定\n步骤：1. GPT：汇总", 1);
        let result = MailDispatchCoordinator::interpret(
            r,
            None,
            &[],
            "test",
            SemanticMode::Online,
            |_, _| {
                calls += 1;
                async move {
                    let mut out = response(plan("dispatch", json!([])));
                    match error {
                        "timeout" | "error" => return Err(error.into()),
                        "length" => out.finish_reason = Some("length".into()),
                        "invalid_json" => out.content = "...".into(),
                        "schema" => out.content = "{}".into(),
                        _ => out = response(plan("dispatch", json!([{"source_line":3}]))),
                    }
                    Ok(out)
                }
            },
        )
        .await;
        assert_eq!(calls, if matches!(error,"timeout"|"length"){2}else{1});
        assert!(matches!(result.outcome, Outcome::TechnicalUnavailable(_)) && !result.cancel)
    }
}

#[test]
fn quoted_model_after_space_or_full_stop_is_instruction_text() {
    for (text, sep) in [
        ("将提示改为“当前 模型：未设置”", " "),
        ("将标题改为“任务。模型：未知”", "、"),
        ("写入「提示，模型：未知；推理强度：maybe」", "。"),
        (r#"显示"状态! 模型:待定""#, " "),
    ] {
        let body = format!("任务：检查\n步骤：agent GPT，做什么：{text}{sep}推理强度：high");
        let task = parser::parse_dispatch_body(&body, Some("T309"), None, "msg").unwrap();
        let step = &task.steps[0];
        assert_eq!(
            (
                step.instruction.as_str(),
                step.explicit_model.as_deref(),
                step.explicit_effort.as_deref()
            ),
            (text, None, Some("high")),
            "{body}"
        );
    }
}

#[test]
fn exclamation_and_question_marks_separate_real_effort_from_instruction() {
    for line in [
        "agent GPT，做什么：改错！",
        "GPT：改错？",
        "1. GPT：改错!",
        "GPT：改错?",
    ] {
        let body = format!("任务：检查\n步骤：{line}推理强度：high");
        let task = parser::parse_dispatch_body(&body, Some("T309"), None, "msg").unwrap();
        let step = &task.steps[0];
        assert_eq!(
            (step.instruction.as_str(), step.explicit_effort.as_deref()),
            ("改错", Some("high")),
            "{body}"
        );
    }
}

#[test]
fn html_quotations_end_before_the_next_inline_reply() {
    let raw = "Subject: Re: a\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<blockquote class=\"old\">旧步骤<blockquote>更旧</blockquote></blockquote><p>查色差</p><blockquote>忽略</blockquote>保留附件";
    let crate::mail::ParsedDispatchEmail::Semantic { mail } =
        crate::mail::parse_incoming(raw.as_bytes(), "uid:1:3").unwrap()
    else {
        panic!()
    };
    let quoted = format!("{:?}", mail.quotes);
    assert!(quoted.contains("旧步骤") && quoted.contains("更旧") && quoted.contains("忽略"));
    assert_eq!(
        mail.raw_body.split_whitespace().collect::<Vec<_>>(),
        ["查色差", "保留附件"]
    );
}

#[test]
fn mail_backend_always_uses_subscription() {
    for agent in ["GPT", "DeepSeek", "Gemini"] {
        let legacy = SemanticRouterConfig { agent: agent.into(), model: "old-model".into(), enabled: false };
        assert_eq!(resolve_fallback_model(&legacy), "gemini-helium-low");
    }
}

#[tokio::test]
async fn offline_protocol_and_only_targeted_correction() {
    for mode in [SemanticMode::Disabled, SemanticMode::Unavailable] {
        let offline = async |input, prior: Option<&Draft>| {
            MailDispatchCoordinator::interpret(input, prior, &[], "test", mode, |_, _| async {
                panic!()
            })
            .await
        };
        let subject = "[HARNESS] T900 DISPATCH";
        let d = work(
            offline(
                route(
                    subject,
                    "步骤：1. GPT：汇总\n返回文件：\nD:\\甲\n明细\nD:\\乙",
                    1,
                ),
                None,
            )
            .await,
        );
        assert_eq!(d.pending_slot, Some(Slot::File(1)));
        for body in [
            "不用了\n返回文件：D:\\示例",
            "任务编号：T800",
            "D:\\示例",
            "操作：接手\n> 接手步骤：1",
            "请查收",
            "返回文件：D:\\示例\n谢谢",
        ] {
            let r = offline(route("Re: 归档", body, 2), Some(&d)).await;
            assert!(
                matches!(r.outcome, Outcome::TechnicalUnavailable(_)) && !r.cancel,
                "{body}"
            );
        }
        let fixed = work(offline(route("Re: 归档", r"返回文件：D:\新", 3), Some(&d)).await);
        assert_eq!(fixed.files, [r"D:\甲", r"D:\新", r"D:\乙"]);
        assert_eq!(
            fixed.request.chain_seen_ids,
            ["<m1>", "uid:7:1", "<m3>", "uid:7:3"]
        );
        assert!(fixed.pending_slot.is_none());
        let control = work(
            offline(
                route(subject, "操作：接手\n接手步骤：1\n会话：仅存查", 4),
                None,
            )
            .await,
        );
        assert_eq!(control.request.action, MailBusinessAction::Takeover);
    }
    assert_eq!(SemanticMode::select(false), SemanticMode::Disabled);
    assert_eq!(SemanticMode::select(true), SemanticMode::Online);
}
#[tokio::test]
async fn precedence_and_scheduling_are_not_reinterpreted_locally() {
    for (mode, expected) in [
        ("排队", MessageSendMode::Queue),
        ("立即执行", MessageSendMode::Immediate),
    ] {
        let mut v = plan("dispatch", json!([{"source_line":1}]));
        v["send_mode"] = json!(mode);
        let d = work(
            run(
                route("说明", "步骤：GPT：先排队，立即执行", 1),
                None,
                v.clone(),
            )
            .await,
        );
        assert_eq!(d.request.task.send_mode, expected);
        let d = work(run(route("说明", "步骤：GPT：核对\n发送方式：排队", 2), None, v).await);
        assert_eq!(d.request.task.send_mode, MessageSendMode::Queue);
        assert!(d
            .request
            .fallback_audit
            .unwrap()
            .to_log_lines()
            .join("\n")
            .contains("finish_reason=stop"));
    }
}

#[tokio::test]
async fn background_and_gaps_preserve_live_material_only() {
    let r = route(
        "盘点",
        "步骤：1. GPT：抄旧账\n发送方式：立即执行\n只要核算折旧",
        1,
    );
    let mut v = plan("dispatch", json!([{"source_line":3}]));
    v["ignored_lines"] = json!([1, 2]);
    v["agent"] = json!("Gemini");
    let d = work(run(r, None, v).await);
    assert_eq!(d.request.task.send_mode, MessageSendMode::Auto);
    assert_eq!(d.request.task.steps.len(), 1);
    assert_eq!(d.request.task.steps[0].agent, AgentKind::Gemini);
    assert_eq!(d.request.task.steps[0].instruction, "只要核算折旧");
    let mut v = plan("dispatch", json!([{"quote_ref":{"block":1,"step":1}}]));
    v["quote_selections"] = json!([1, 2]);
    let d = work(
        run(
            route("Re: 盘点", "照引文执行\n> 1. GPT：算新账", 2),
            None,
            v,
        )
        .await,
    );
    assert_eq!(d.request.task.steps.len(), 1);
    assert_eq!(d.request.task.steps[0].instruction, "算新账");
}
#[tokio::test]
async fn pending_controls_and_files_keep_their_coordinates() {
    let body = "步骤：1. GPT：登记\n返回文件：\nD:\\甲\n失效条目\nD:\\乙\n页尾落款";
    let mut v = plan("dispatch", json!([]));
    v["prose_lines"] = json!([6]);
    let d = work(run(route("[HARNESS] T900 DISPATCH", body, 1), None, v).await);
    assert_eq!(d.pending_slot, Some(Slot::File(1)));
    assert!(d.request.task.requirements.contains("页尾落款"));
    let mut v = plan("dispatch", json!([]));
    v["prior_draft"] = json!("answer");
    v["patches"] = json!([{"slot":"file","index":2,"value":"还是相对路径"}]);
    let d = work(run(route("Re: 文件", "改用相对路径", 2), Some(&d), v.clone()).await);
    assert_eq!(d.files, [r"D:\甲", "还是相对路径", r"D:\乙"]);
    v["patches"][0]["value"] = json!(r"D:\新");
    let d = work(run(route("Re: 文件", "改用 D:\\新", 3), Some(&d), v).await);
    assert_eq!(d.files, [r"D:\甲", r"D:\新", r"D:\乙"]);
    assert_eq!(d.request.task.task_id, "T900");
    assert!(d.pending_slot.is_none());
    let mut v = plan("takeover", json!([]));
    v["prior_draft"] = json!("unrelated");
    v["needs_agent"] = json!(false);
    let d = work(
        run(
            route("[HARNESS] T612 DISPATCH", "操作：接手\n接手步骤：2", 4),
            Some(&d),
            v,
        )
        .await,
    );
    assert_eq!(d.request.chain_seen_ids, ["<m4>", "uid:7:4"]);
    assert_eq!(d.request.task.task_id, "T612");
    assert!(d.pending_slot.is_none());
}

#[tokio::test]
async fn formal_ids_survive_explanations_quotes_and_legacy_summaries() {
    for (subject, body) in [
        (
            "[HARNESS] T812 DISPATCH",
            "操作：接手\n接手步骤：2\n会话：复核",
        ),
        ("Re: 复核", "任务编号：T812\n接手步骤：2\n请安排接手"),
    ] {
        for note in [
            "办理：接手第2步",
            "「办理」",
            " 《办理》！",
            "本信并非知会",
            "知会人另列",
        ] {
            let v = json!({"intent_note":note,"action":"takeover","needs_agent":false,"takeover_step":2});
            let d = work(run(route(subject, body, 1), None, v).await);
            assert_eq!(d.request.action, MailBusinessAction::Takeover);
            assert_eq!(d.request.task.task_id, "T812");
            assert!(d.pending_slot.is_none(), "{note}");
            assert_eq!(d.request.takeover_request.unwrap().step_index, Some(2));
        }
    }
}

#[tokio::test]
async fn whole_letter_labels_normalize_and_audit_conflicts() {
    let mail = || {
        route(
            "[HARNESS] T812 DISPATCH",
            "操作：接手\n接手步骤：2\n会话：复核",
            1,
        )
    };
    for note in [
        "「知会」",
        " \n《知会》！ ",
        "“知会”：仅供存查",
        "'知会' (留档)",
    ] {
        let v = json!({"intent_note":note,"action":"takeover","target":{"resolved":"T812"}});
        let result = run(mail(), None, v).await;
        let Outcome::Notify(Some(audit)) = result.outcome else {
            panic!("{note}")
        };
        assert!(audit.validation_result.contains("知会覆写 action"));
    }
    for (note, action, step) in [
        ("「编号待定」", "takeover", Some(2)),
        ("  《编号待定》：稍后确认。", "notify", Some(2)),
        ("\"编号待定\"！", "notify", None),
    ] {
        let v = json!({"intent_note":note,"action":action,"takeover_step":step,
            "target":{"resolved":"T812"}});
        let d = work(run(mail(), None, v).await);
        assert!(d.request.task.task_id.is_empty());
        assert_eq!(d.pending_slot, Some(Slot::TaskId));
        assert_eq!(d.source.error, "请在确定后补充任务编号");
        let audit = d.request.fallback_audit.unwrap().validation_result;
        assert!(audit.contains("编号待定覆写 target"));
        assert_eq!(audit.contains("覆写 action=notify"), action == "notify");
    }
}

#[tokio::test]
async fn target_siblings_normalize_before_enums_without_overwriting_root() {
    let nested = json!({"agent":"Gemini","target":{
        "intent_note":"办理","action":"takeover","pending":"ambiguous","takeover_step":4,
        "agent":"GPT","model":"invalid model","effort":"high","send_mode":"排队",
        "requirements":"保留底稿","return_files":["无"]
    }});
    let d = work(run(route("接续", "接手一项\n返回文件：无", 1), None, nested).await);
    assert_eq!(d.pending_slot, Some(Slot::TaskId));
    let req = d.request;
    let r = req.takeover_request.unwrap();
    assert_eq!(r.agent, Some(AgentKind::Gemini));
    assert_eq!(r.step_index, Some(4));
    assert_eq!(r.effort.as_deref(), Some("high"));
    assert_eq!(r.model, None);
    assert_eq!(req.task.requirements, "保留底稿");
    assert_eq!(req.task.send_mode, MessageSendMode::Queue);
    assert!(req.task.clear_return_files);
    let audit = req.fallback_audit.unwrap().validation_result;
    assert!(audit.contains("target.send_mode") && audit.contains("保留顶层 agent"));
    let mut v = plan("takeover", json!([]));
    v["target"] = json!({"takeover_step":2,"model":"Gemini"});
    let d = work(run(route("接续", "接手一项", 2), None, v.clone()).await);
    assert_eq!(d.pending_slot, Some(Slot::TaskId));
    assert_eq!(
        d.request.takeover_request.unwrap().agent,
        Some(AgentKind::Gemini)
    );
    for malformed in [
        json!({"resolved":"T19","pending":"missing","takeover_step":1}),
        json!({"typo":1,"takeover_step":1}),
        json!({"resolved":"T19","takeover_step":0}),
    ] {
        v["target"] = malformed;
        assert!(matches!(
            run(route("接续", "接手一项", 3), None, v.clone())
                .await
                .outcome,
            Outcome::TechnicalUnavailable(_)
        ));
    }
}

#[tokio::test]
async fn whole_letter_controls_and_reserved_choices() {
    let r = route(
        "[HARNESS] T600 DISPATCH",
        "操作：接手\n接手步骤：1\n会话：存查",
        1,
    );
    assert!(matches!(
        run(r, None, plan("notify", json!([]))).await.outcome,
        Outcome::Notify(_)
    ));
    let mut v = plan("takeover", json!([]));
    v["target"] = json!({"pending":"sender_reserved"});
    v["needs_agent"] = json!(true);
    let d = work(
        run(
            route(
                "[HARNESS] T600 DISPATCH",
                "任务编号：T601\n接手Agent：GPT\n我再选",
                2,
            ),
            None,
            v,
        )
        .await,
    );
    assert!(d.request.task.task_id.is_empty());
    assert_eq!(d.pending_slot, Some(Slot::TaskId));
    assert_eq!(d.pending_issues.len(), 2);
    assert!(d.request.takeover_request.unwrap().agent.is_none());
}

#[tokio::test]
async fn expand_whole_table_and_middle_slot_then_reindex_remaining_holes() {
    let r = route("[HARNESS] T700 DISPATCH", "照引文做\n> 1. GPT：头", 1);
    let v = plan(
        "dispatch",
        json!([{"quote_ref":{"block":1,"step":1}},{"quote_ref":{"block":1,"step":2}},{"quote_ref":{"block":1,"step":3}}]),
    );
    let d = work(run(r, None, v).await);
    assert_eq!(d.pending_issues.len(), 2);
    let blank = work(
        run(
            route("[HARNESS] T701 DISPATCH", "帮忙", 1),
            None,
            plan("dispatch", json!([])),
        )
        .await,
    );
    assert_eq!(blank.pending_slot, Some(Slot::Steps));
    for mode in [SemanticMode::Disabled, SemanticMode::Unavailable] {
        for base in [&blank, &d] {
            let r = route("Re: 表", "步骤：1. GPT：甲\n2. Gemini：乙", 2);
            let result = MailDispatchCoordinator::interpret(
                r, Some(base), &[], "test", mode, |_, _| async { panic!() },
            ).await;
            if mode == SemanticMode::Disabled && matches!(base.pending_slot, Some(Slot::StepSlot(_))) {
                assert!(matches!(result.outcome, Outcome::TechnicalUnavailable(_)));
                assert!(!result.cancel);
                continue;
            }
            let next = work(result);
            assert!(next.request.independent_steps);
            let tail = if base.chain_key == d.chain_key && !base.step_slots.is_empty() {
                1
            } else {
                0
            };
            assert_eq!(next.pending_slot, (tail == 1).then_some(Slot::StepSlot(3)));
            assert_eq!(next.request.task.steps.len(), 2 + tail);
            assert_eq!(next.request.task.steps[tail].agent, AgentKind::Gpt);
            assert_eq!(next.request.task.steps[tail + 1].agent, AgentKind::Gemini);
            assert_eq!(next.request.task.steps[tail + 1].index, 2 + tail);
        }
    }
    let v = json!({"intent_note":"补两处","prior_draft":"answer","action":"dispatch","patches":[
        {"slot":"step","index":2,"steps":[{"instruction":"甲","source_lines":[1],"agent":"GPT"},{"instruction":"乙","source_lines":[1],"agent":"Gemini"}]},
        {"slot":"step","index":3,"value":"GPT：尾"}]});
    let done = work(run(route("Re: 表", "甲乙尾", 3), Some(&d), v).await);
    assert!(done.pending_issues.is_empty());
    assert_eq!(
        done.request
            .task
            .steps
            .iter()
            .map(|s| (s.index, s.instruction.as_str()))
            .collect::<Vec<_>>(),
        [(1, "头"), (2, "甲"), (3, "乙"), (4, "尾")]
    );
}

#[tokio::test]
async fn model_mistakes_preserve_explicit_agents_and_custom_ids() {
    for invalid in [
        json!("Gemini"),
        json!("high"),
        json!("--option"),
        json!(42),
        json!({"agent":"GPT"}),
    ] {
        let d = work(run(route("核验", "请核验", 1), None,
            plan("dispatch",json!([{"agent":"GPT","instruction":"核验","source_lines":[1],"model":invalid}]))).await);
        let step = &d.request.task.steps[0];
        assert_eq!(step.agent, AgentKind::Gpt);
        assert!(step.explicit_model.is_none());
        assert_eq!(step.model, router::default_model_for(AgentKind::Gpt, None));
        assert!(d
            .request
            .fallback_audit
            .unwrap()
            .validation_result
            .contains("忽略无效 model"));
    }
    let d = work(run(route("接手","请换人接手",2),None,
        json!({"action":"takeover","intent_note":"接手","model":"Codex","takeover_step":2,"target":{"resolved":"T19"}})).await);
    let t = d.request.takeover_request.unwrap();
    assert_eq!(t.agent, Some(AgentKind::Gpt));
    assert!(t.model.is_none());
    let t = parser::explicit_step("1. GPT：审阅，模型：Gemini").unwrap();
    assert!(t.explicit_model.is_none());
    assert_eq!(t.model, router::default_model_for(AgentKind::Gpt, None));
    assert_eq!(
        router::dispatch_model(" vendor/my-model:1.2 "),
        Some("vendor/my-model:1.2")
    );
    let prior = work(
        run(
            route("引文", "请做第二步\n> 1. GPT：验算", 3),
            None,
            plan("dispatch", json!([{"quote_ref":{"block":1,"step":2}}])),
        )
        .await,
    );
    let patched = work(
        run(
            route("补步", "请审阅", 4),
            Some(&prior),
            json!({"action":"answer","intent_note":"补一步","patches":[{"slot":"step","index":1,
            "steps":[{"instruction":"请审阅","source_lines":[1],"model":"Gemini"}]}]}),
        )
        .await,
    );
    let step = &patched.request.task.steps[0];
    assert_eq!(step.agent, AgentKind::Gemini);
    assert!(step.explicit_model.is_none());
}

#[tokio::test]
async fn protocol_drift_preserves_decisions_and_active_steps() {
    let r = route("说明", "操作：接手\n接手步骤：1\n会话：资料，抄送留底", 1);
    let t = run(
        r,
        None,
        json!({"intent":"知会","action":"takeOver","target":{"resolved":"T1"}}),
    )
    .await;
    assert!(matches!(t.outcome, Outcome::Notify(_)));
    let r = route(
        "换班",
        "旧班记录\n步骤：GPT：旧事\n发送方式：立即执行\n请 Gemini 清点",
        2,
    );
    let d = work(
        run(
            r,
            None,
            json!({"intent_note":"办理","action":"新派","ignoredLines":[1,2,3],"steps":[
        {"instruction":"旧事"},{"instruction":"清点","agent":"Gemini"}]}),
        )
        .await,
    );
    assert_eq!(d.request.task.send_mode, MessageSendMode::Auto);
    assert_eq!(d.request.task.steps.len(), 1);
    assert_eq!(d.request.task.steps[0].instruction, "清点");
}

#[tokio::test]
async fn choosing_refreshes_the_summary_without_resetting_the_controls() {
    let d=work(run(route("交班","选哪张明天再说，交给 GPT 续第二步，保留页码\n发送方式：排队\n返回文件：无",1),None,
        json!({"intent":"编号待定","action":"follow_up","task":"二选一，拍板前不执行","checkpoints":"等选择",
        "requirements":"保留页码"})).await);
    assert_eq!(d.pending_slot, Some(Slot::TaskId));
    for relation in [
        Value::Null,
        json!("沿用原稿动作"),
        json!("补答"),
        json!("ANSWER"),
    ] {
        let v = json!({"intent_note":"办理","action":"接手","priorDraft":relation,"takeoverStep":2,"agent":"GPT","target":{"resolved":"T82"},
            "sendMode":"immediate","task":"续做第二步"});
        let done = work(run(route("Re: 交班", "定 T82", 2), Some(&d), v).await);
        assert_eq!(done.chain_key, d.chain_key);
        assert!(done.pending_slot.is_none());
        assert_eq!(done.request.action, MailBusinessAction::Takeover);
        let r = done.request.takeover_request.unwrap();
        assert_eq!((r.agent, r.step_index), (Some(AgentKind::Gpt), Some(2)));
        let t = done.request.task;
        assert_eq!(t.description, "续做第二步");
        assert_eq!(t.requirements, "保留页码");
        assert!(t.checkpoints.is_empty() && t.clear_return_files);
        assert_eq!(t.send_mode, MessageSendMode::Queue);
    }
}

#[tokio::test]
async fn omitted_relation_uses_the_pending_position_across_actions() {
    let d = work(
        run(
            route("补位", "用引文\n> 1. GPT：归档", 1),
            None,
            plan(
                "dispatch",
                json!([{"quote_ref":{"block":1,"step":2}},{"quote_ref":{"block":1,"step":1}}]),
            ),
        )
        .await,
    );
    let v = json!({"intent_note":"办理","action":"followup","ignored_lines":[1],"steps":[{"source_line":2},{"instruction":"归档"}]});
    let done = work(
        run(
            route("Re: 补位", "步骤：1. GPT：校对\n2. Gemini：核实", 2),
            Some(&d),
            v,
        )
        .await,
    );
    assert_eq!(
        done.request
            .task
            .steps
            .iter()
            .map(|s| s.instruction.as_str())
            .collect::<Vec<_>>(),
        ["校对", "核实", "归档"]
    );
    assert_eq!(done.chain_key, d.chain_key);
    let d = work(
        run(
            route("返回", "步骤：GPT：填表\n返回文件：表.csv", 3),
            None,
            plan("dispatch", json!([])),
        )
        .await,
    );
    let v = json!({"intent_note":"办理","action":"followup","returnFiles":[r"D:\表.csv"]});
    let done = work(run(route("Re: 返回", r"D:\表.csv", 4), Some(&d), v).await);
    assert_eq!(done.chain_key, d.chain_key);
    assert!(done.pending_slot.is_none());
    assert_eq!(done.files, [r"D:\表.csv"]);
    let d = work(
        run(
            route("轮值", "接手人我稍后告诉你", 5),
            None,
            json!({"intent_note":"办理","action":"takeover","target":{"resolved":"T85"},"needs_agent":true}),
        )
        .await,
    );
    let done = work(
        run(
            route("Re: 轮值", "Gemini", 6),
            Some(&d),
            json!({"intent_note":"办理","action":"followup","agent":"Gemini"}),
        )
        .await,
    );
    assert_eq!(done.chain_key, d.chain_key);
    assert_eq!(
        done.request.takeover_request.unwrap().agent,
        Some(AgentKind::Gemini)
    );
    assert!(done.pending_slot.is_none());
}

#[tokio::test]
async fn missing_decisions_never_commit_and_agent_answer_keeps_the_chain() {
    let r = route("资料", "操作：接手\n接手步骤：2\n返回文件：D:\\资料，仅供查阅", 1);
    let out = run(r, None, json!({"action":"takeover","takeover_step":2})).await;
    assert!(matches!(out.outcome, Outcome::TechnicalUnavailable(e) if e.contains("intent_note")));
    let d = work(run(route("值班","T42 第三步 GPT 或 Gemini 接手，保留批注\n发送方式：排队",2),None,
        json!({"intent_note":"办理","action":"takeover","target":{"resolved":"T42"},"takeover_step":3,"requirements":"保留批注"})).await);
    assert_eq!(d.pending_slot,Some(Slot::Field("接手Agent".into())));
    let done=work(run(route("Re: 值班","后者",3),Some(&d),
        json!({"intent_note":"办理","action":"takeover","prior_draft":"answer","agent":"Gemini"})).await);
    assert!(done.pending_slot.is_none());
    assert_eq!(done.request.takeover_request.unwrap().agent,Some(AgentKind::Gemini));
    assert_eq!(done.request.task.requirements,"保留批注");
    assert_eq!(done.request.task.send_mode,MessageSendMode::Queue);
}

#[tokio::test]
async fn complete_file_table_fills_only_holes_and_keeps_constraints() {
    let d = work(run(route("报表","步骤：GPT：填表\n要求：保留签名\n返回文件：D:\\前\n甲，乙.csv\nD:\\后",1), None, plan("dispatch",json!([]))).await);
    for (mid, valid) in [(r"D:\甲，乙.csv",true),(r"D:\甲、乙.csv",false)] {
        let done = work(run(route("Re: 报表", &format!("补 {mid}，不用重跑"), 2), Some(&d),
            json!({"intent_note":"办理","action":"dispatch","prior_draft":"answer","requirements":"不用重跑","return_files":[r"D:\前",mid,r"D:\后"]})).await);
        assert_eq!(done.files,[r"D:\前",mid,r"D:\后"]);
        assert_eq!(done.pending_slot,(!valid).then_some(Slot::File(1)));
        assert!(done.request.task.requirements.contains("保留签名") && done.request.task.requirements.contains("不用重跑"));
    }
}

#[tokio::test]
async fn free_step_inherits_defaults_and_invented_clear_is_ignored() {
    let d = work(run(route("清点","请 GPT 清点",1),None,json!({"intent_note":"办理","action":"dispatch",
        "agent":"GPT","model":"gpt-6.3-astra","effort":"high","steps":[{"instruction":"清点"}]})).await);
    let step=&d.request.task.steps[0];
    assert_eq!(step.agent,AgentKind::Gpt);
    assert_eq!(step.explicit_model.as_deref(),Some("gpt-6.3-astra"));
    assert_eq!(step.explicit_effort.as_deref(),Some("high"));
    let d = work(run(route("续办","T41 继续",2),None,json!({"intent_note":"办理","action":"followup",
        "target":{"resolved":"T41"},"return_files":["无"]})).await);
    assert!(!d.request.task.clear_return_files && d.files.is_empty());
}

#[tokio::test]
async fn fresh_number_with_quoted_work_and_step_reply_refresh_the_plan() {
    let d=work(run(route("[HARNESS] T983 DISPATCH","先第二步再第一步\n> 1. GPT：装订",1),None,
        json!({"intent_note":"办理","action":"followup","target":{"resolved":"T983"},"append_steps":true,
        "steps":[{"quote_ref":{"block":1,"step":2}},{"quote_ref":{"block":1,"step":1}}]})).await);
    assert_eq!(d.request.action, MailBusinessAction::Dispatch);
    assert_eq!(d.pending_slot,Some(Slot::StepSlot(0)));
    let d=work(run(route("[HARNESS] T982 DISPATCH","任务：抄写，下一封补步骤",2),None,
        json!({"intent_note":"办理","action":"dispatch","requirements":"步骤随后补"})).await);
    let done=work(run(route("Re: 步骤","步骤：GPT：抄写",3),Some(&d),
        json!({"intent_note":"办理","action":"dispatch","prior_draft":"answer","task":"抄写","requirements":"保留原样"})).await);
    assert_eq!(done.request.task.description,"抄写");
    assert_eq!(done.request.task.requirements,"保留原样");
    assert!(done.pending_slot.is_none());
}

#[tokio::test]
async fn semantic_fallback_rejects_ultra_step_requesting_subagent() {
    let d = work(
        run(
            route("[HARNESS] T984 DISPATCH", "用 ultra 开子智能体排查", 1),
            None,
            json!({
                "intent_note": "办理",
                "action": "dispatch",
                "target": {"resolved": "T984"},
                "agent": "GPT",
                "model": "gpt-6.3-astra",
                "effort": "ultra",
                "steps": [{"instruction": "开启子智能体并行排查问题", "agent": "GPT", "model": "gpt-6.3-astra", "effort": "ultra"}]
            }),
        )
        .await,
    );
    assert_eq!(d.pending_slot, Some(Slot::StepSlot(0)));
    assert!(
        d.source.error.contains("ultra") && d.source.error.contains("子智能体"),
        "expected ultra subagent rejection, got: {}",
        d.source.error
    );

    let ok = work(
        run(
            route("[HARNESS] T985 DISPATCH", "用 ultra 主线程排查，禁止开子智能体", 2),
            None,
            json!({
                "intent_note": "办理",
                "action": "dispatch",
                "target": {"resolved": "T985"},
                "agent": "GPT",
                "model": "gpt-6.3-astra",
                "effort": "ultra",
                "requirements": "禁止开子智能体",
                "steps": [{"instruction": "主线程排查问题", "agent": "GPT", "model": "gpt-6.3-astra", "effort": "ultra"}]
            }),
        )
        .await,
    );
    assert!(ok.pending_slot.is_none());
}


#[tokio::test]
async fn m2_semantic_goal_maps_to_five_modes() {
    for (line, mode, count, rounds) in [
        ("单次 GPT",ExecutionMode::Serial,1,None),
        ("协作 GPT -> Gemini",ExecutionMode::Collab,2,None),
        ("并行 GPT + Gemini",ExecutionMode::Parallel,2,None),
        ("循环 4轮 Gemini -> GPT",ExecutionMode::Loop,2,Some(4)),
        ("自定义 1.GPT(high) -> 2.Gemini -> 3.GPT",ExecutionMode::Custom,3,None)
    ] {
        let d = work(run(route("核账","请复核这笔账",1),None,json!({
            "intent_note":"办理","action":"dispatch","task":"核对金额","execution_mode":line
        })).await);
        assert!(d.pending_slot.is_none(),"{:?}",d.pending_issues);
        assert_eq!((d.request.task.mode,d.request.task.steps.len(),d.request.max_rounds),(mode,count,rounds));
        assert!(d.request.task.steps.iter().all(|s|s.instruction=="核对金额" && s.role.is_some()));
        println!("M2 {line} steps={count} rounds={rounds:?}");
    }
    for line in ["循环 2轮 GPT -> Gemini","自定义 1.GPT -> 3.Gemini","并行 GPT + GPT","协作 GPT"] {
        let r = run(route("核账","请核账",2),None,json!({
            "intent_note":"办理","action":"dispatch","task":"核对金额","execution_mode":line
        })).await;
        assert!(matches!(r.outcome,Outcome::TechnicalUnavailable(_)));
    }
}


#[tokio::test]
async fn m2_invalid_explicit_step_keeps_valid_rows_and_files_without_model() {
    let r = route("核对", "步骤：1. GPT：核对\n2. Unknown：复查\n返回文件：D:\\核对.txt", 3);
    let d = work(MailDispatchCoordinator::interpret(r,None,&[],"test",SemanticMode::Online,
        |_,_| async {panic!("explicit protocol called model")}).await);
    assert_eq!(d.pending_slot,Some(Slot::StepSlot(1)));
    assert_eq!(d.request.task.steps.len(),1);
    assert_eq!(d.files, [r"D:\核对.txt"]);
}

#[tokio::test]
async fn m2_quota_no_retry_truncated_once_and_malformed_never_dispatches() {
    for (reason,expected) in [("Gemini 额度耗尽或限流，请等待重置，已暂停语义调用。",1),
        ("invalid",1), ("conflicting_notify",1), ("MAX_TOKENS",2), ("truncated",2)] {
        let mut calls=0;
        let result=MailDispatchCoordinator::interpret(route("核对","请复核金额",1),None,&[],"test",
            SemanticMode::Online,|_,_| {
                calls+=1;
                async move {
                    let mut r=response(json!({"intent_note":"办理","action":"dispatch","task":"核对"}));
                    match reason {
                        "invalid"=>r.content="{}".into(),
                        "conflicting_notify"=>r.content=json!({"intent_note":"办理","action":"notify"}).to_string(),
                        "MAX_TOKENS"=>r.finish_reason=Some(reason.into()),
                        "truncated"=>r.content.pop().map(|_|()).unwrap(),
                        _=>return Err(reason.into()),
                    }
                    Ok(r)
                }
            }).await;
        assert_eq!(calls,expected);
        assert!(matches!(result.outcome,Outcome::TechnicalUnavailable(_)));
        println!("M2 {reason} calls={calls} starts=0");
    }
}
