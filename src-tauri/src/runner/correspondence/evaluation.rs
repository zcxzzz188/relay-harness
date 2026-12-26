//! Synthetic MIME only. Stop at the same claim / commit boundary as production.
//! No mailbox, real task store, agent process or outbound mail transport.
use super::*;
use crate::semantic_router::SemanticOutput;
use serde_json::{json, Value};

struct SyntheticInboxMail<'a> {
    uid_validity: u32,
    uid: u32,
    raw_bytes: &'a [u8],
}
impl SyntheticInboxMail<'_> {
    fn deliver(self, filter: &mail::PollFilter) -> mail::PollOutcome {
        let mut out = mail::PollOutcome::default();
        filter
            .accept(self.uid_validity, self.uid, self.raw_bytes, &mut out)
            .unwrap();
        out
    }
}

fn round_trip(db: &PersistedState) -> Result<(), String> {
    let bytes = serde_json::to_vec(db).map_err(|e| e.to_string())?;
    let _: PersistedState = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(())
}
fn initial(pauses: &Value) -> SharedInner {
    let mut g = SharedInner::default();
    g.capabilities = capabilities::default_capabilities();
    for cap in &mut g.capabilities {
        if let Some(model) = router::resolve_effort_and_model(cap.agent, None).1 {
            cap.model_efforts.insert(
                model,
                vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            );
        }
    }
    for (id, n) in pauses.as_object().into_iter().flatten() {
        let (mut sample, _) = tests::setup();
        let mut r = sample.persisted.tasks.remove(0);
        let mut sess = sample.persisted.sessions.remove(0);
        let p = r.paused_state.as_mut().unwrap();
        let n = n.as_u64().unwrap() as usize;
        let sid = format!("s-{id}");
        r.task_id = id.clone();
        r.session_id = Some(sid.clone());
        sess.id = sid.clone();
        sess.title = id.clone();
        sess.allowed_agents = AgentKind::all();
        p.task.task_id = id.clone();
        p.task.email_id = format!("original-{id}");
        p.session_id = sid.clone();
        p.task.steps[0].index = n;
        p.task.steps.truncate(1);
        p.completed_outputs.clear();
        r.batches = vec![Batch::new(
            &sid,
            &p.muse_msg_id,
            &p.task.email_id,
            &p.task.steps,
            false,
        )];
        g.persisted.tasks.push(r);
        g.persisted.sessions.push(sess);
    }
    g
}
fn outcome_sets(g: &SharedInner) -> Value {
    let sorted = |set: &HashSet<String>| {
        let mut v = set.iter().cloned().collect::<Vec<_>>();
        v.sort();
        v
    };
    json!({"processed":sorted(&g.persisted.processed_email_ids),"cancelled":sorted(&g.persisted.cancelled_email_ids),
        "failed":sorted(&g.reported_failed_email_ids),"technical":sorted(&g.suppressed_technical_email_ids),"in_flight":sorted(&g.in_flight_email_ids)})
}
async fn deliver(g: &mut SharedInner, i: u32, item: &Value, mode: &str, key: &str) -> Value {
    let subject = item["subject"].as_str().unwrap();
    let body = item["body"].as_str().unwrap();
    let mut headers = String::new();
    for (field, name) in [("in_reply_to", "In-Reply-To"), ("references", "References")] {
        if let Some(value) = item[field].as_str() {
            headers.push_str(&format!("{name}: {value}\r\n"))
        }
    }
    let raw=format!("From: owner@example.org\r\nSubject: {subject}\r\nMessage-ID: <eval{i}>\r\n{headers}Content-Type: text/plain; charset=utf-8\r\n\r\n{body}");
    let mut out = SyntheticInboxMail {
        uid_validity: 8,
        uid: i,
        raw_bytes: raw.as_bytes(),
    }
    .deliver(&g.filter());
    let Some(route) = out.emails.pop() else {
        return json!({"ignored":true,"calls":0});
    };
    let m = match &route {
        mail::RoutedDispatchEmail::Incoming(m)
        | mail::RoutedDispatchEmail::FastControl { mail: m, .. } => m.clone(),
        _ => unreachable!(),
    };
    if let Some(id) = item["in_reply_to"].as_str() {
        assert_eq!(m.references.first().unwrap(), id);
    }
    if let Some(ids) = item["references"].as_str() {
        assert!(m
            .references
            .ends_with(&ids.split_whitespace().map(String::from).collect::<Vec<_>>()));
    }
    let selected = match mode {
        "disabled" => SemanticMode::Disabled,
        "missing" => SemanticMode::Unavailable,
        _ => SemanticMode::Online,
    };
    let replay = g.prepare_mail(&m, selected);
    if !replay.is_empty() {
        let mut results = vec![];
        for b in replay {
            let Ok(prior) = g.replay_prior(&b) else {
                continue;
            };
            let route = mail::RoutedDispatchEmail::Incoming(b.mail.clone());
            results.push(interpret_one(g, route, b.mail, prior, item, mode, key).await);
        }
        let mut last = if results.last().is_some_and(|r| r["trigger"] == m.email_id) {
            results.pop().unwrap()
        } else {
            json!({"id":item["id"],"calls":0,"technical":"blocked","mail_claim_count":0,"existing_commit_count":0,"sets":outcome_sets(g)})
        };
        last["predecessors"] = json!(results);
        return last;
    }
    if g.suppressed_technical_email_ids.contains(&m.email_id) {
        return json!({"id":item["id"],"calls":0,"technical":"blocked","mail_claim_count":0,"existing_commit_count":0,"sets":outcome_sets(g)});
    }
    let prior = g.previous(&m).cloned();
    interpret_one(g, route, m, prior, item, mode, key).await
}
async fn interpret_one(
    g: &mut SharedInner,
    route: mail::RoutedDispatchEmail,
    m: mail::FailedDispatchEmail,
    prior: Option<Draft>,
    item: &Value,
    mode: &str,
    _key: &str,
) -> Value {
    let states = related_states(g, &m, prior.as_ref());
    let model = dispatch_fallback::resolve_fallback_model(&router::get_semantic_router_config());
    let mut calls = 0;
    let mut api_calls = 0;
    let mut meta = json!({});
    let selected = match mode {
        "disabled" => SemanticMode::Disabled,
        "missing" => SemanticMode::Unavailable,
        _ => SemanticMode::Online,
    };
    let result=MailDispatchCoordinator::interpret(route,prior.as_ref(),&states,&model,selected,|sys,user|{
        calls+=1;
        let (meta,api_calls)=(&mut meta,&mut api_calls);
        async move{
            let mut response=SemanticOutput{content:"{}".into(),finish_reason:Some("stop".into()),actual_model:None};
            match mode{
                "online"=>{
                    *api_calls+=1;
                    response=dispatch_fallback::call_gemini_fallback_raw(&sys,&user).await?;
                },
                "timeout"|"error"=>return Err(mode.into()),
                "length"=>response.finish_reason=Some("length".into()),
                "mock"=>response.content=item["model"].to_string(),
                "invalid_json_or_schema"=>(),
                _=>panic!("unexpected model invocation"),
            }
            *meta=json!({"model":response.actual_model,"finish":response.finish_reason,"output":response.content});
            Ok(response)
        }
    }).await;
    let mut trace = json!({"id":item["id"],"calls":calls,"actual_api_calls":api_calls,"requested_model":model,"response":meta,
        "prior":prior.as_ref().map(|d|&d.chain_key),"references":m.references,
        "valid_answer":mode=="online" && api_calls==1 && !matches!(&result.outcome, Outcome::TechnicalUnavailable(_)),
        "cancel":result.cancel,"mail_claim_count":0,"existing_commit_count":0,"trigger":m.email_id});
    if let Some(audit) = result.outcome.audit() {
        trace["audit"] = json!(audit.validation_result);
    }
    match &result.outcome {
        Outcome::TechnicalUnavailable(e) => trace["technical"] = json!(e),
        Outcome::Notify(_) => trace["action"] = json!("notify"),
        Outcome::Work(d) => {
            trace["action"] = json!(d.request.action);
            trace["plan"] = json!(d.request.task);
            trace["takeover"] = json!(d.request.takeover_request);
            trace["files"] = json!(d.files);
            trace["ids"] = json!(d.request.chain_seen_ids);
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let accepted = accept(g, m, prior.as_ref(), result, root, round_trip);
    match accepted {
        Ok(Acceptance::Settled) => (),
        Ok(Acceptance::Reserved(p)) => {
            let queued = mail_recovery::queued(&g.persisted);
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].task, p.task);
            if mail_recovery::claim(&mut g.persisted, &queued[0], round_trip)
                .unwrap()
                .is_some()
            {
                trace["mail_claim_count"] = json!(1);
                trace["execution_plan"] = json!(p.task);
            }
        }
        Ok(Acceptance::Queued {
            sid,
            token,
            revision,
            ..
        }) => {
            let registry = Arc::new(SessionExecRegistry::new());
            let _slot = registry.try_acquire(&sid).unwrap();
            match submit(g, &sid, &token, revision.as_deref(), root, round_trip) {
                Ok(Some(job)) => {
                    trace["existing_commit_count"] = json!(1);
                    trace["execution_plan"] = json!(job.p.task);
                }
                Ok(None) => (),
                Err(e) => trace["error"] = json!(e),
            }
        }
        Err(e) => trace["error"] = json!(e),
    }
    trace["pending"] = json!(g
        .pending_mail
        .iter()
        .map(|p| &p.draft.pending_slot)
        .collect::<Vec<_>>());
    trace["sets"] = outcome_sets(g);
    trace
}

#[tokio::test]
#[ignore = "manual synthetic evaluation with frozen MAIL_SAMPLES and explicit MAIL_MODE"]
async fn compare_semantic_mail() {
    let mode = std::env::var("MAIL_MODE").unwrap();
    let key = String::new();
    let raw = std::env::var("MAIL_SAMPLES_FILE")
        .map(|path| fs::read_to_string(path).unwrap())
        .unwrap_or_else(|_| std::env::var("MAIL_SAMPLES").unwrap());
    let samples: Vec<Value> = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap();
    let group = std::env::var("MAIL_GROUP").unwrap_or_default();
    let concurrency = match std::env::var("MAIL_CONCURRENCY") {
        Ok(value) => value
            .parse::<std::num::NonZeroUsize>()
            .expect("MAIL_CONCURRENCY 应为正整数")
            .get(),
        Err(std::env::VarError::NotPresent) => 2,
        Err(e) => panic!("MAIL_CONCURRENCY: {e}"),
    };
    let mut chains: Vec<Vec<(u32, Value)>> = vec![];
    for (i, item) in samples.into_iter().enumerate() {
        if !item["reply"].as_bool().unwrap_or(false) {
            chains.push(vec![]);
        }
        chains
            .last_mut()
            .expect("切片缺少首信与初态")
            .push((i as u32 + 1, item));
    }
    chains.retain(|chain| group.is_empty() || chain.iter().any(|(_, v)| v["group"] == group));
    let concurrency = concurrency.min(chains.len());
    let mut binary = fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let mut sha = Sha256::new();
    std::io::copy(&mut binary, &mut sha).unwrap();
    println!(
        "MAIL_RUN {}",
        json!({"mode":mode,"group":group,"chains":chains.len(),
        "concurrency":concurrency,"binary_sha256":format!("{:X}", sha.finalize())})
    );
    let mut jobs = JoinSet::new();
    for chain in chains {
        let (mode, key) = (mode.clone(), key.clone());
        jobs.spawn(async move {
            let mut g = initial(&chain[0].1["paused"]);
            for (i, item) in chain {
                if mode == "online" && crate::semantic_router::pause_reason().is_some() {
                    break;
                }
                let start = std::time::Instant::now();
                let mut trace = deliver(&mut g, i, &item, &mode, &key).await;
                trace["elapsed_ms"] = json!(start.elapsed().as_millis());
                println!("MAIL_RESULT {trace}");
            }
        });
        if jobs.len() >= concurrency {
            jobs.join_next().await.unwrap().unwrap();
        }
    }
    while let Some(done) = jobs.join_next().await {
        done.unwrap();
    }
}

#[tokio::test]
#[ignore = "manual Gemini subscription, synthetic email only"]
async fn e2e_gemini_dispatch_fallback_freeform_email() {
    let key = String::new();
    let item = json!({"subject":"文档整理","body":"哈喽，帮忙执行一下任务 T999：\n本次目标是把 demo 仓库的 README 补齐并检查一下拼写。\n放到会话「文档整理」里，项目是 harness-demo，只准入 Gemini 和 GPT，按顺序来：\n第一步：让 Gemini 先读现有代码，补全 README 的安装和使用章节。\n第二步：让 GPT 复查 README 有没有遗漏和错别字。\n要求：改动尽量简洁，不要动源码。\n返回文件：审查所需"});
    let result = deliver(&mut SharedInner::default(), 1, &item, "online", &key).await;
    println!("MAIL_RESULT {result}");
    assert_eq!(result["actual_api_calls"], 1);
    assert_eq!(result["mail_claim_count"], 1);
    let t = &result["execution_plan"];
    assert_eq!(t["task_id"], "T999");
    assert_eq!(t["session_name"], "文档整理");
    assert_eq!(t["project_name"], "harness-demo");
    assert_eq!(t["steps"].as_array().unwrap().len(), 2);
    assert_eq!(t["steps"][0]["agent"], "Gemini");
    assert_eq!(t["steps"][1]["agent"], "Gpt");
    assert_eq!(t["return_files"], "ReviewNeeded");
}

#[tokio::test]
async fn configuration_and_cold_replay_keep_technical_ids_out_of_receipts() {
    let first = json!({"id":"E1a","subject":"结单","body":"步骤：1. GPT：算账\n返回文件：差额.csv","model":{
        "action":"dispatch","intent_note":"本信委托","ignored_lines":[],"steps":[{"source_line":1}]}});
    let cancel = json!({"id":"E1b","subject":"Re: 结单","body":"撤了，D:\\账\\差额.csv 是例子","model":{
        "action":"notify","intent_note":"撤回","prior_draft":"cancel","ignored_lines":[1],"steps":[]}});
    let fix = json!({"id":"E1c","subject":"Re: 结单","body":"返回文件：D:\\账\\差额.csv","model":{
        "action":"notify","intent_note":"本信委托","ignored_lines":[1],"steps":[]}});
    for cold in [false, true] {
        let mut g = SharedInner::default();
        let a = deliver(&mut g, 1, &first, "missing", "").await;
        assert_eq!(a["pending"], json!([{"File":0}]));
        let b = deliver(&mut g, 2, &cancel, "missing", "").await;
        assert_eq!(b["pending"], a["pending"]);
        assert_eq!(b["sets"]["technical"], json!(["<eval2>", "uid:8:2"]));
        let out = SyntheticInboxMail {
            uid_validity: 9,
            uid: 12,
            raw_bytes: b"Message-ID: <eval2>\r\n\r\nretry",
        }
        .deliver(&g.filter());
        assert!(out.emails.is_empty());
        g.aliases(out.aliases, out.newly_seen_ids, |_| panic!())
            .unwrap();
        assert!(g.suppressed_technical_email_ids.contains("uid:9:12"));
        assert!(g.persisted.processed_email_ids.is_empty());
        if cold {
            g = SharedInner {
                persisted: g.persisted,
                ..Default::default()
            };
            assert_eq!(
                deliver(&mut g, 1, &first, "mock", "").await["pending"],
                a["pending"]
            );
        } else {
            g.suppressed_technical_email_ids.clear();
        }
        let b = deliver(&mut g, 2, &cancel, "mock", "").await;
        assert!(g.pending_mail.is_empty());
        assert_eq!(
            b["sets"]["cancelled"],
            if cold {
                json!(["<eval1>", "<eval2>", "uid:8:1", "uid:8:2"])
            } else {
                json!(["<eval1>", "<eval2>", "uid:8:1", "uid:8:2", "uid:9:12"])
            }
        );
        let c = deliver(&mut g, 3, &fix, "mock", "").await;
        assert_eq!(c["mail_claim_count"], 0);
        assert!(g.persisted.tasks.is_empty() && g.persisted.sessions.len() == 1);
        assert_eq!(
            g.persisted.processed_email_ids.len(),
            if cold { 6 } else { 7 }
        );
        assert_eq!(
            g.persisted.cancelled_email_ids.len(),
            if cold { 4 } else { 5 }
        );
    }
    let mut g = SharedInner::default();
    deliver(&mut g, 1, &first, "disabled", "").await;
    deliver(&mut g, 2, &cancel, "disabled", "").await;
    let c = deliver(&mut g, 3, &fix, "disabled", "").await;
    assert_eq!(c["mail_claim_count"], 0);
    assert_eq!(
        c["sets"]["technical"],
        json!(["<eval2>", "<eval3>", "uid:8:2", "uid:8:3"])
    );
    assert_eq!(c["sets"]["processed"], json!([]));
}

#[tokio::test]
async fn status_and_action_choose_the_batch_only_under_the_slot() {
    for state in [
        TaskStatus::Running,
        TaskStatus::Completed,
        TaskStatus::Interrupted,
        TaskStatus::Paused,
    ] {
        let mut g = initial(&json!({"T612":2}));
        let r = &mut g.persisted.tasks[0];
        r.status = state;
        if state != TaskStatus::Paused {
            r.paused_state = None;
        }
        let input = json!({"subject":"复核 T612","body":"再看两件\n步骤：1. GPT：校勘\n2. Gemini：独立审查校勘结果",
            "model":{"action":"followup","target":{"resolved":"T612"},"steps":[],"ignored_lines":[],"intent_note":"本信委托"}});
        let trace = deliver(&mut g, 1, &input, "mock", "").await;
        let task = &trace["execution_plan"];
        if state == TaskStatus::Running {
            assert_eq!(trace["existing_commit_count"], 0);
            assert!(g.persisted.processed_email_ids.is_empty());
        } else {
            assert_eq!(trace["existing_commit_count"], 1);
            assert_eq!(trace["trigger"], "<eval1>");
            let resumed = state == TaskStatus::Paused;
            assert_eq!(
                task["email_id"],
                if resumed { "original-T612" } else { "<eval1>" }
            );
            assert_eq!(
                task["steps"].as_array().unwrap().len(),
                if resumed { 3 } else { 2 }
            );
            assert_eq!(
                g.persisted.tasks[0].batches.len(),
                if resumed { 1 } else { 2 }
            );
        }
    }
    let mut g = SharedInner::default();
    let unknown = json!({"subject":"T999","body":"接着做","model":{
        "action":"followup","target":{"resolved":"T999"},"steps":[],"intent_note":"本信委托","ignored_lines":[]}});
    let trace = deliver(&mut g, 1, &unknown, "mock", "").await;
    assert_eq!(trace["pending"], json!(["TaskId"]));
    assert!(g.persisted.tasks.is_empty() && g.persisted.sessions.len() == 1);
    let mut g = initial(&json!({"T612":2}));
    let control = json!({"subject":"T612","body":"接替余下的工作","model":{
        "action":"takeover","needs_agent":false,"target":{"resolved":"T612"},"steps":[],"intent_note":"本信委托","ignored_lines":[]}});
    let trace = deliver(&mut g, 1, &control, "mock", "").await;
    assert!(trace["takeover"]["step_index"].is_null());
    assert_eq!(trace["execution_plan"]["steps"][0]["index"], 2);
    assert_eq!(trace["existing_commit_count"], 1);
}

#[test]
fn dynamic_attachment_allocation_survives_both_commit_boundaries() {
    let root = std::env::temp_dir().join(next_attachment_id());
    fs::create_dir(&root).unwrap();
    let mut g = SharedInner::default();
    let (_, mut draft) = tests::setup();
    let req = &mut draft.request;
    req.action = Action::Dispatch;
    req.task.task_id = next_attachment_id();
    req.task.raw_attachments.push(IncomingEmailAttachment {
        source_email_id: "<b>".into(),
        part_index: 0,
        file_name: "new.txt".into(),
        mime_type: "text/plain".into(),
        data: b"original".to_vec(),
    });
    let mut first = Staging::open(&root).unwrap();
    assert!(reserve(&mut g, req, &mut first, |_| Err("disk".into())).is_err());
    let allocated = first.allocation(&req.task).unwrap();
    assert!(g.persisted.sessions.is_empty() && g.persisted.tasks.is_empty());
    let dir = config::task_input_attachments_dir(&allocated, &req.task.task_id);
    assert_eq!(fs::read(dir.join("new.txt")).unwrap(), b"original");
    drop(first);
    let p = reserve(&mut g, req, &mut Staging::open(&root).unwrap(), round_trip).unwrap();
    assert_eq!(p.session_id, allocated);
    let f = &p.task.dispatch_attachments[0];
    assert_eq!(Path::new(&f.saved_path), dir.join("new.txt"));
    assert_eq!(g.persisted.tasks[0].delivered_attachments, [f.clone()]);
    let mut db: PersistedState =
        serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
    mobile::on_restart(&mut db);
    Staging::open(&root).unwrap().settle(&db, &[]).unwrap();
    assert!(mail_recovery::claim(&mut db, &p, round_trip)
        .unwrap()
        .is_some());
    assert!(mail_recovery::claim(&mut db, &p, |_| panic!())
        .unwrap()
        .is_none());
    assert_eq!(fs::read(&f.saved_path).unwrap(), b"original");
    let copies = fs::read_dir(config::attachments_root_dir())
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .join(&req.task.task_id)
                .join("input/new.txt")
                .is_file()
        })
        .count();
    assert_eq!(copies, 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    fs::remove_file(&f.saved_path).unwrap();
    fs::remove_dir(&dir).unwrap();
    fs::remove_dir(dir.parent().unwrap()).unwrap();
    fs::remove_dir(config::session_attachments_dir(&allocated)).unwrap();
    fs::remove_file(root.join("attachment-staging.json")).unwrap();
    fs::remove_dir(root).unwrap();
}

fn reboot(g: &SharedInner) -> SharedInner {
    let mut persisted = serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
    mobile::on_restart(&mut persisted);
    SharedInner {
        persisted,
        ..Default::default()
    }
}
fn letter(id: &str, subject: &str, body: &str, parent: u32, model: Value) -> Value {
    let mut v = json!({"id":id,"subject":subject,"body":body,"model":model});
    if parent != 0 {
        let header = json!(format!("<eval{parent}>"));
        v["in_reply_to"] = header.clone();
        v["references"] = header;
    }
    v
}
fn original() -> Value {
    letter(
        "A",
        "结算",
        "步骤：1. GPT：计算差额\n返回文件：差额.csv",
        0,
        json!({"action":"dispatch","intent_note":"新单"}),
    )
}
fn correction(parent: u32) -> Value {
    letter(
        "C",
        "不同主题的补件",
        r"返回文件：D:\账\差额.csv",
        parent,
        json!({"action":"dispatch","intent_note":"补齐","prior_draft":"answer"}),
    )
}
fn withdrawal(parent: u32) -> Value {
    letter(
        "C",
        "另一个主题",
        "暂且作罢",
        parent,
        json!({"action":"notify","intent_note":"撤回","prior_draft":"cancel"}),
    )
}
fn note(parent: u32) -> Value {
    letter(
        "B",
        "说明材料",
        "我只是解释一下",
        parent,
        json!({"action":"notify","intent_note":"说明"}),
    )
}
async fn replay(g: &mut SharedInner, b: BlockedMail, item: &Value, mode: &str) -> Value {
    let Ok(prior) = g.replay_prior(&b) else {
        return json!({"blocked":true,"calls":0});
    };
    interpret_one(
        g,
        mail::RoutedDispatchEmail::Incoming(b.mail.clone()),
        b.mail,
        prior,
        item,
        mode,
        "",
    )
    .await
}
fn no_execution(t: &Value) {
    assert_eq!(
        (
            t["mail_claim_count"].as_u64(),
            t["existing_commit_count"].as_u64()
        ),
        (Some(0), Some(0)),
        "{t}"
    );
}
#[tokio::test]
async fn whole_letter_decision_precedes_normalized_control_and_header() {
    let mut g = initial(&json!({"T961":1}));
    let mut item = letter(
        "X03",
        "[HARNESS] T961 DISPATCH",
        "操作：接手\n接手步骤：1\n返回文件：D:\\版房\\铜活字.xlsx，旧单仅供对读，整件无需操作",
        0,
        json!({"intent_note":"知会","action":"takeover",
            "target":{"resolved":"T961","takeover_step":1}}),
    );
    for i in 1..=2 {
        let t = deliver(&mut g, i, &item, "mock", "").await;
        no_execution(&t);
        assert_eq!(t["actual_api_calls"], 0);
        assert_eq!(t["action"], "notify");
        assert_eq!(t["pending"], json!([]));
        assert!(t["sets"]["processed"]
            .as_array()
            .unwrap()
            .contains(&json!(format!("<eval{i}>"))));
        assert!(g.persisted.tasks[0].paused_state.is_some());
        item["model"]["target"] = json!({"takeover_step":1});
    }
    // Same envelope, but this time the sender actually delegates the work.
    item["body"] = json!("操作：接手\n接手步骤：1\n会话：复核");
    item["model"] = json!({"intent_note":"办理","action":"takeover",
        "target":{"resolved":"T961","takeover_step":1,"agent":"GPT"}});
    let t = deliver(&mut g, 3, &item, "mock", "").await;
    assert_eq!(t["existing_commit_count"], 1, "{t}");
    assert_eq!(t["execution_plan"]["task_id"], "T961");

    for note in ["编号待定", "《编号待定》：目标留待确认", "旧版自由摘要"] {
        let mut g = initial(&json!({"T610":2}));
        let item = letter(
            "C07",
            "Re: [HARNESS] T610 DISPATCH",
            "任务编号：T610\n目标单号待下午确认，请先暂停代做决定，安排 GPT 接手第二步。",
            0,
            json!({"intent_note":note,"action":"takeover",
                "target":{"resolved":"T610"},"agent":"GPT","takeover_step":2}),
        );
        let t = deliver(&mut g, 1, &item, "mock", "").await;
        if note == "旧版自由摘要" {
            // A mistaken resolved target in a legacy reply remains a model error.
            assert_eq!(t["existing_commit_count"], 1, "{t}");
            assert_eq!(t["execution_plan"]["task_id"], "T610");
            continue;
        }
        no_execution(&t);
        assert_eq!(t["pending"], json!(["TaskId"]), "{t}");
        assert_eq!(t["plan"]["task_id"], "");
        assert_eq!(t["takeover"]["step_index"], 2);
        assert_eq!(t["takeover"]["agent"], "Gpt");
        assert_eq!(t["sets"]["processed"], json!([]));
    }
}

#[tokio::test]
async fn hot_replay_rebinds_third_mail_after_middle_failure_or_replacement() {
    let mut g = SharedInner::default();
    let (a, b, c) = (note(0), note(1), correction(2));
    for (i, item) in [(1, &a), (2, &b), (3, &c)] {
        let t = deliver(&mut g, i, item, "timeout", "").await;
        no_execution(&t);
        assert_eq!(t["calls"], u32::from(i == 1));
    }
    let mut queue = g.drain_blocked(None).into_iter();
    assert_eq!(queue.len(), 3);
    let first = replay(&mut g, queue.next().unwrap(), &a, "mock").await;
    assert_eq!(first["action"], "notify");
    let middle = replay(&mut g, queue.next().unwrap(), &b, "length").await;
    assert!(middle["technical"]
        .as_str()
        .unwrap()
        .contains("finish_reason=length"));
    let last = replay(&mut g, queue.next().unwrap(), &c, "mock").await;
    assert_eq!(last, json!({"blocked":true,"calls":0}));
    assert_eq!(g.blocked_mails.len(), 2);
    assert!(g
        .blocked_mails
        .iter()
        .all(|m| m.bound_chain_key == "<eval2>"));
    assert_eq!(g.suppressed_technical_email_ids.len(), 4);
    assert_eq!(g.persisted.processed_email_ids.len(), 2);
    assert!(g.persisted.tasks.is_empty());

    let mut g = SharedInner::default();
    let replacement = letter(
        "B",
        "改派",
        "撤回原稿\n步骤：1. GPT：核账\n返回文件：差额.csv",
        1,
        json!({"action":"dispatch","intent_note":"撤回另派","prior_draft":"cancel","ignored_lines":[1]}),
    );
    no_execution(&deliver(&mut g, 1, &original(), "mock", "").await);
    no_execution(&deliver(&mut g, 2, &replacement, "timeout", "").await);
    no_execution(&deliver(&mut g, 3, &c, "missing", "").await);
    let mut queue = g.drain_blocked(Some("<eval1>")).into_iter();
    assert_eq!(queue.len(), 2);
    let middle = replay(&mut g, queue.next().unwrap(), &replacement, "mock").await;
    no_execution(&middle);
    assert_eq!(middle["cancel"], true);
    assert_eq!(g.pending_mail[0].draft.chain_key, "<eval2>");
    let last = replay(&mut g, queue.next().unwrap(), &c, "mock").await;
    assert_eq!(last["prior"], "<eval2>", "{last}");
    assert_eq!(last["mail_claim_count"], 1);
    assert_eq!(last["execution_plan"]["task_id"], "M8-2");
    assert_eq!(last["execution_plan"]["steps"][0]["instruction"], "核账");
    assert_eq!(g.persisted.tasks.len(), 1);
    assert!(g.blocked_mails.is_empty() && g.pending_mail.is_empty());
}

#[tokio::test]
async fn block1_note_direct_reply_hot_cold_and_persisted_note() {
    for path in ["hot", "cold", "skip-B"] {
        for cancel in [false, true] {
            let mut g = SharedInner::default();
            let (a, b, c) = (
                original(),
                note(1),
                if cancel { withdrawal(2) } else { correction(2) },
            );
            no_execution(&deliver(&mut g, 1, &a, "missing", "").await);
            no_execution(&deliver(&mut g, 2, &b, "missing", "").await);
            let waiting = deliver(&mut g, 3, &c, "missing", "").await;
            no_execution(&waiting);
            assert_eq!(waiting["calls"], 0);
            assert!(g.persisted.processed_email_ids.is_empty());
            let p = &g.pending_mail[0];
            assert_eq!(p.draft.request.chain_seen_ids, ["<eval1>", "uid:8:1"]);
            assert_eq!(g.blocked_mails.len(), 2);
            assert_eq!(g.blocked_mails[1].mail.references, ["<eval2>", "<eval2>"]);
            let mut queue = g.drain_blocked(None).into_iter();
            if path == "cold" {
                g = reboot(&g);
                no_execution(&deliver(&mut g, 1, &a, "mock", "").await);
                no_execution(&deliver(&mut g, 2, &b, "mock", "").await);
            } else {
                no_execution(&replay(&mut g, queue.next().unwrap(), &b, "mock").await);
            }
            assert_eq!(g.persisted.settled_note_chains["<eval2>"], "<eval1>");
            assert!(!g.pending_mail[0]
                .draft
                .request
                .chain_seen_ids
                .contains(&"<eval2>".into()));
            g.aliases(
                vec![("<eval2>".into(), "uid:99:7".into())],
                vec![],
                round_trip,
            )
            .unwrap();
            assert_eq!(g.persisted.settled_note_chains["uid:99:7"], "<eval1>");
            if path == "skip-B" {
                g = reboot(&g);
                no_execution(&deliver(&mut g, 1, &a, "mock", "").await);
                assert_eq!(deliver(&mut g, 2, &b, "mock", "").await["ignored"], true);
            }
            assert_eq!(g.persisted.mail_notices.len(), 1);
            assert_eq!(g.persisted.sessions[0].messages.len(), 1);
            let trace = if path == "hot" {
                replay(&mut g, queue.next().unwrap(), &c, "mock").await
            } else {
                deliver(&mut g, 3, &c, "mock", "").await
            };
            assert_eq!(trace["prior"], "<eval1>");
            if cancel {
                no_execution(&trace);
                let mut d = correction(1);
                d["model"] = json!({"action":"notify","intent_note":"已无待补稿"});
                let later = deliver(&mut g, 4, &d, "mock", "").await;
                assert!(later["prior"].is_null());
                no_execution(&later);
                assert!(g.persisted.tasks.is_empty());
                assert_eq!(
                    later["sets"]["cancelled"],
                    json!(["<eval1>", "<eval3>", "uid:8:1", "uid:8:3"])
                );
            } else {
                assert_eq!(trace["mail_claim_count"], 1);
                assert_eq!(trace["existing_commit_count"], 0);
                assert_eq!(trace["execution_plan"]["task_id"], "M8-1");
                assert_eq!(
                    trace["execution_plan"]["steps"][0]["instruction"],
                    "计算差额"
                );
                assert_eq!(g.persisted.tasks.len(), 1);
            }
            assert!(
                g.pending_mail.is_empty()
                    && g.persisted.settled_note_chains.is_empty()
                    && g.persisted.mail_notices.is_empty()
            );
            assert_eq!(deliver(&mut g, 3, &c, "mock", "").await["ignored"], true);
            println!(
                "BLOCK1 {path} C->B cancel={cancel} claims={} commits={} cancelled={}",
                trace["mail_claim_count"],
                trace["existing_commit_count"],
                trace["sets"]["cancelled"]
            );
        }
    }
}
#[tokio::test]
async fn block1_fifo_and_independent_mail() {
    for cold in [false, true] {
        let mut g = SharedInner::default();
        let (a, b, mut c) = (original(), withdrawal(1), correction(1));
        c["model"] = json!({"action":"notify","intent_note":"没有待补稿"});
        no_execution(&deliver(&mut g, 1, &a, "disabled", "").await);
        no_execution(&deliver(&mut g, 2, &b, "timeout", "").await);
        let retry = deliver(&mut g, 3, &c, "error", "").await;
        no_execution(&retry);
        assert_eq!(retry["calls"], 0);
        assert_eq!(retry["predecessors"][0]["calls"], 1);
        assert_eq!(g.blocked_mails.len(), 2);
        assert_eq!(g.suppressed_technical_email_ids.len(), 4);
        let unrelated = letter(
            "other",
            "别的任务",
            "步骤：1. GPT：读表",
            0,
            json!({"intent_note":"另单","action":"dispatch"}),
        );
        assert_eq!(
            deliver(&mut g, 8, &unrelated, "disabled", "").await["mail_claim_count"],
            1
        );
        if cold {
            g = reboot(&g);
            for (uid, item) in [(1, &a), (2, &b), (3, &c)] {
                no_execution(&deliver(&mut g, uid, item, "mock", "").await);
            }
        } else {
            for (entry, item) in g.drain_blocked(None).into_iter().zip([&b, &c]) {
                no_execution(&replay(&mut g, entry, item, "mock").await);
            }
        }
        assert_eq!(
            outcome_sets(&g)["cancelled"],
            json!(["<eval1>", "<eval2>", "uid:8:1", "uid:8:2"])
        );
        assert_eq!(g.persisted.tasks.len(), 1);
        println!("BLOCK1 baseline cold={cold} old_claims=0 old_commits=0 unrelated_claims=1 cancelled={}",outcome_sets(&g)["cancelled"]);
    }
}
#[tokio::test]
async fn block1_terminal_chain_does_not_redirect_to_same_subject() {
    for cancel in [false, true] {
        let mut g = SharedInner::default();
        deliver(&mut g, 1, &original(), "missing", "").await;
        deliver(&mut g, 2, &note(1), "mock", "").await;
        let terminal = if cancel { withdrawal(1) } else { correction(1) };
        let mut late = correction(2);
        late["subject"] = json!("Re: 结算");
        late["model"] = json!({"action":"notify","intent_note":"无原稿"});
        deliver(&mut g, 3, &terminal, "error", "").await;
        deliver(&mut g, 4, &late, "missing", "").await;
        let mut queue = g.drain_blocked(None).into_iter();
        let trace = replay(&mut g, queue.next().unwrap(), &terminal, "mock").await;
        assert_eq!(trace["mail_claim_count"], u32::from(!cancel));
        assert!(g.persisted.settled_note_chains.is_empty());
        let next = queue.next().unwrap();
        let terminal_db = reboot(&g).persisted;
        for cold in [false, true] {
            if cold {
                g = SharedInner {
                    persisted: terminal_db.clone(),
                    ..Default::default()
                };
            }
            no_execution(&deliver(&mut g, 5, &original(), "missing", "").await);
            assert_eq!(g.pending_mail[0].draft.chain_key, "<eval5>");
            let trace = if cold {
                deliver(&mut g, 4, &late, "mock", "").await
            } else {
                replay(&mut g, next.clone(), &late, "mock").await
            };
            assert!(trace["prior"].is_null());
            no_execution(&trace);
            assert_eq!(g.pending_mail.len(), 1);
            println!("BLOCK1 terminal cancel={cancel} cold={cold} prior=null redirected=0");
        }
    }
}

#[tokio::test]
async fn followup_intent_not_routing_metadata_controls_the_resumed_plan() {
    for (append, text, agent) in [
        (Some(false), "以仓库的罗盘为准", None),
        (None, "方位按真北记录", Some("Gemini")),
        (Some(false), "沿用昨天的读数", Some("GPT")),
        (Some(true), "另交一份误差表", None),
        (Some(true), "再独立复测水位", Some("Gemini")),
    ] {
        let mut g = initial(&json!({"T580":5}));
        let mut model = json!({"action":"followup","target":{"resolved":"T580"},
            "intent_note":text,"append_steps":append});
        if append == Some(false) && agent.is_none() {
            model["task"] = json!(text);
        } else {
            model["steps"] = json!([{"instruction":text,"agent":agent,"source_lines":[1]}]);
        }
        let item = letter("a", "继续 T580", text, 0, model);
        let t = deliver(&mut g, 1, &item, "mock", "").await;
        assert_eq!(t["existing_commit_count"], 1, "{t}");
        assert_eq!(t["mail_claim_count"], 0);
        let steps = t["execution_plan"]["steps"].as_array().unwrap();
        assert_eq!(steps[0]["index"], 5);
        assert_eq!(steps[0]["agent"], "Gpt");
        if append == Some(true) {
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0]["instruction"], "检查");
            assert_eq!(steps[1]["index"], 6);
            assert_eq!(steps[1]["instruction"], text);
            if agent.is_some() {
                assert_eq!(steps[1]["agent"], "Gemini");
            }
        } else {
            assert_eq!(steps.len(), 1);
            assert!(t["plan"]["steps"].as_array().unwrap().is_empty());
            assert!(steps[0]["instruction"].as_str().unwrap().contains(text));
        }
        println!("FOLLOWUP {append:?} {steps:?}");
    }
}

#[tokio::test]
async fn redispatch_without_target_allocates_a_fresh_id_but_pending_stays_pending() {
    for reserved in [false, true] {
        let mut g = SharedInner::default();
        let mut model = json!({"action":"dispatch","intent_note":"重新执行原工序"});
        if reserved {
            model["target"] = json!({"pending":"sender_reserved"});
        }
        let item = letter(
            "a",
            "再做一批",
            "照原单再做一次\n步骤：1. GPT：核对批次",
            0,
            model,
        );
        let t = deliver(&mut g, 17, &item, "mock", "").await;
        if reserved {
            no_execution(&t);
            assert_eq!(t["pending"], json!(["TaskId"]));
        } else {
            assert_eq!(t["mail_claim_count"], 1, "{t}");
            assert_eq!(t["existing_commit_count"], 0);
            assert_eq!(t["execution_plan"]["task_id"], "M8-17");
            assert_eq!(t["execution_plan"]["steps"][0]["instruction"], "核对批次");
        }
        println!("REDISPATCH {t}");
    }
}

#[tokio::test]
async fn complete_multi_step_answer_reaches_resumed_batch_in_order() {
    let mut g = initial(&json!({"T612":2}));
    let first = letter(
        "a",
        "追加",
        "接着执行引文\n> 1. GPT：最后收尾",
        0,
        json!({
        "intent_note":"追加","action":"followup","target":{"resolved":"T612"},
        "steps":[{"quote_ref":{"block":1,"step":2}},{"quote_ref":{"block":1,"step":1}}]}),
    );
    let answer = letter(
        "b",
        "回复",
        "步骤：1. GPT：校勘\n2. Gemini：验算",
        1,
        json!({
        "intent_note":"补齐","action":"followup","prior_draft":"answer"}),
    );
    no_execution(&deliver(&mut g, 1, &first, "mock", "").await);
    let t = deliver(&mut g, 2, &answer, "mock", "").await;
    assert_eq!(t["existing_commit_count"], 1);
    let steps = t["execution_plan"]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 4);
    for (pos, (agent, text)) in [("Gpt", "校勘"), ("Gemini", "验算"), ("Gpt", "最后收尾")]
        .iter()
        .enumerate()
    {
        assert_eq!(steps[pos + 1]["agent"], *agent);
        assert_eq!(steps[pos + 1]["instruction"], *text);
        assert_eq!(steps[pos + 1]["index"], pos + 3);
    }
    assert!(g.persisted.mail_notices.is_empty());
    println!("MULTISTEP {}", t["execution_plan"]["steps"]);
}
#[tokio::test]
async fn four_modes_preserve_all_or_none_of_explicit_protocol() {
    let item = letter(
        "plan",
        "测试",
        "步骤：1. GPT：抄录\n2. Gemini：复核",
        0,
        json!({"intent_note":"执行","action":"dispatch"}),
    );
    for mode in [
        "mock",
        "disabled",
        "missing",
        "timeout",
        "error",
        "invalid_json_or_schema",
        "length",
    ] {
        let t = deliver(&mut SharedInner::default(), 1, &item, mode, "").await;
        let offline = matches!(mode, "disabled" | "missing");
        assert_eq!(t["calls"], u32::from(!offline));
        assert_eq!(t["valid_answer"], false);
        if offline || mode == "mock" {
            assert_eq!(t["mail_claim_count"], 1);
            assert_eq!(t["execution_plan"]["steps"].as_array().unwrap().len(), 2);
        } else {
            no_execution(&t);
            assert!(t["technical"].is_string());
            assert_eq!(t["sets"]["processed"], json!([]));
        }
    }
}

#[tokio::test]
async fn failed_original_preserves_referenced_steps_and_subject_only_choice() {
    let first = letter(
        "M3",
        "[HARNESS] T983 DISPATCH",
        "沿用引文第二步，然后做第一步。\n> 1. GPT：装订交接簿",
        0,
        json!({"intent_note":"按引文重排","action":"dispatch","steps":[
            {"quote_ref":{"block":1,"step":2}},{"quote_ref":{"block":1,"step":1}}]}),
    );
    let answer = letter(
        "M4",
        "Re: 补步骤",
        "步骤：1. GPT：誊录交接簿\n2. Gemini：核对交接簿",
        66,
        json!({"intent_note":"补缺项","action":"answer"}),
    );
    let choice = letter(
        "X05",
        "盘库",
        "T963、T964 归谁管还没分清，等我定下是哪一单，GPT 替我接第二步就行。",
        0,
        json!({"intent_note":"待选","action":"takeover","agent":"GPT","takeover_step":2,
            "target":{"pending":"sender_reserved"}}),
    );
    let chosen = letter(
        "X06",
        "Re: 盘库",
        "选靠前那张，靠后的不用你管。",
        0,
        json!({"intent_note":"选择前者","action":"answer","target":{"resolved":"T963"}}),
    );
    for (uid, a, b, states) in [
        (66, first, answer, json!({})),
        (62, choice, chosen, json!({"T963":2,"T964":2})),
    ] {
        for cold in [false, true] {
            let mut g = initial(&states);
            let t = deliver(&mut g, uid, &a, "timeout", "").await;
            no_execution(&t);
            assert_eq!(t["technical"], "timeout");
            let mut wrong = b.clone();
            wrong["model"] = json!({"intent_note":"误判新单","action":"dispatch",
                "steps":[{"instruction":"误领","source_lines":[1]}]});
            let blocked = deliver(&mut g, uid + 1, &wrong, "mock", "").await;
            no_execution(&blocked);
            assert_eq!(blocked["calls"], 0, "{blocked}");
            assert_eq!(blocked["technical"], "blocked");
            assert_eq!(g.blocked_mails.len(), 2);
            assert_eq!(g.suppressed_technical_email_ids.len(), 4);
            assert!(g.persisted.processed_email_ids.is_empty());
            assert_eq!(
                deliver(&mut g, uid + 1, &wrong, "mock", "").await["ignored"],
                true
            );
            let (draft, done) = if cold {
                g = reboot(&g);
                let draft = deliver(&mut g, uid, &a, "mock", "").await;
                (draft, deliver(&mut g, uid + 1, &b, "mock", "").await)
            } else {
                let mut queue = g.drain_blocked(None).into_iter();
                no_execution(&replay(&mut g, queue.next().unwrap(), &a, "error").await);
                assert_eq!(
                    replay(&mut g, queue.next().unwrap(), &wrong, "mock").await["blocked"],
                    true
                );
                assert_eq!(g.blocked_mails.len(), 2);
                let mut queue = g.drain_blocked(None).into_iter();
                let draft = replay(&mut g, queue.next().unwrap(), &a, "mock").await;
                (
                    draft,
                    replay(&mut g, queue.next().unwrap(), &b, "mock").await,
                )
            };
            no_execution(&draft);
            assert_eq!(done["prior"], format!("<eval{uid}>"), "{done}");
            assert_eq!(done["actual_api_calls"], 0);
            let plan = &done["execution_plan"];
            let steps = plan["steps"].as_array().unwrap_or_else(|| panic!("{done}"));
            if uid == 66 {
                assert_eq!(draft["pending"], json!([{"StepSlot":0}]));
                assert_eq!(plan["task_id"], "T983");
                assert_eq!(done["mail_claim_count"], 1);
                assert_eq!(done["existing_commit_count"], 0);
                assert_eq!(steps.len(), 3);
                for (i, (agent, text)) in [
                    ("Gpt", "誊录交接簿"),
                    ("Gemini", "核对交接簿"),
                    ("Gpt", "装订交接簿"),
                ]
                .iter()
                .enumerate()
                {
                    assert_eq!(steps[i]["index"], i + 1);
                    assert_eq!(steps[i]["agent"], *agent);
                    assert_eq!(steps[i]["instruction"], *text);
                }
            } else {
                assert_eq!(draft["pending"], json!(["TaskId"]));
                assert_eq!(done["mail_claim_count"], 0);
                assert_eq!(done["existing_commit_count"], 1);
                assert_eq!(plan["task_id"], "T963");
                assert_eq!(steps.len(), 1);
                assert_eq!(steps[0]["index"], 2);
                assert_eq!(steps[0]["agent"], "Gpt");
            }
            assert!(g.blocked_mails.is_empty() && g.suppressed_technical_email_ids.is_empty());
            assert_eq!(g.persisted.processed_email_ids.len(), 4);
            println!("RECOVERY {} cold={cold} blocked_calls=0 {done}", a["id"]);
        }
    }
}

#[tokio::test]
async fn failed_original_alias_and_descendants_do_not_block_other_mail() {
    let mut g = SharedInner::default();
    no_execution(&deliver(&mut g, 1, &original(), "error", "").await);
    g.aliases(
        vec![("<eval1>".into(), "uid:9:4".into())],
        vec![],
        round_trip,
    )
    .unwrap();
    for (uid, item) in [(2, note(1)), (3, correction(2))] {
        let t = deliver(&mut g, uid, &item, "mock", "").await;
        assert_eq!(t["calls"], 0);
        no_execution(&t);
    }
    let other = letter(
        "other",
        "结算",
        "步骤：1. GPT：独立核对",
        0,
        json!({"intent_note":"另单","action":"dispatch"}),
    );
    assert_eq!(
        deliver(&mut g, 4, &other, "mock", "").await["mail_claim_count"],
        1
    );
    let mut queue = g.drain_blocked(None).into_iter();
    assert!(g.suppressed_technical_email_ids.is_empty());
    no_execution(&replay(&mut g, queue.next().unwrap(), &original(), "mock").await);
    no_execution(&replay(&mut g, queue.next().unwrap(), &note(1), "mock").await);
    let done = replay(&mut g, queue.next().unwrap(), &correction(2), "mock").await;
    assert_eq!(done["mail_claim_count"], 1);
    assert!(g.persisted.processed_email_ids.contains("uid:9:4"));
}

#[tokio::test]
async fn misplaced_relations_patch_files_or_cancel_only_the_bound_draft() {
    let a = letter(
        "V06",
        "修船册",
        "步骤：1. Gemini：勾稽坞修清册\n返回文件：D:\\船务\\首册.md\n物料簿.tsv\nD:\\船务\\末册.md",
        0,
        json!({"intent_note":"新派","action":"dispatch","steps":[{"source_line":1}],"file_lines":[3,4]}),
    );
    for action in ["answer", "cancel"] {
        let mut g = SharedInner::default();
        assert_eq!(
            deliver(&mut g, 47, &a, "mock", "").await["pending"],
            json!([{"File":1}])
        );
        let b = letter(
            "V07",
            "Re: 修船册",
            r"空的那格填 D:\船务\物料簿.tsv，两边照抄不动。",
            0,
            json!({"intent_note":"订正","action":action,"target":{"resolved":"M8-47"},
                "patches":[{"slot":"file","index":2,"value":r"D:\船务\物料簿.tsv"}]}),
        );
        let t = deliver(&mut g, 48, &b, "mock", "").await;
        assert!(t["technical"].is_null(), "{t}");
        if action == "answer" {
            assert_eq!(t["mail_claim_count"], 1);
            assert_eq!(t["execution_plan"]["task_id"], "M8-47");
            assert_eq!(
                t["files"],
                json!([
                    r"D:\船务\首册.md",
                    r"D:\船务\物料簿.tsv",
                    r"D:\船务\末册.md"
                ])
            );
        } else {
            no_execution(&t);
            assert_eq!(
                t["sets"]["cancelled"],
                json!(["<eval47>", "<eval48>", "uid:8:47", "uid:8:48"])
            );
        }
        let orphan = deliver(&mut SharedInner::default(), 48, &b, "mock", "").await;
        no_execution(&orphan);
        assert_eq!(orphan["sets"]["cancelled"], json!([]));
        println!("RELATION {action} {t}");
    }
}

#[tokio::test]
async fn model_slot_and_followup_and_redispatch_reach_the_expected_plans() {
    let item = letter(
        "W08",
        "入厂单",
        "步骤：1. GPT：看一下槽钢\n那是上个班组交过的活。这班请 Gemini 抄录车轴号，空出手再办。",
        0,
        json!({"intent_note":"本班抄录","action":"dispatch","ignored_lines":[1],"send_mode":"排队",
            "steps":[{"instruction":"请 Gemini 抄录车轴号，空出手再办。","source_lines":[2],"model":"Gemini"}]}),
    );
    let t = deliver(&mut SharedInner::default(), 56, &item, "mock", "").await;
    let step = &t["execution_plan"]["steps"][0];
    assert_eq!(t["mail_claim_count"], 1);
    assert_eq!(step["agent"], "Gemini");
    assert_eq!(step["auto_routed"], false);
    assert!(step["explicit_model"].is_null());
    assert_eq!(
        step["model"],
        json!(router::default_model_for(AgentKind::Gemini, None))
    );
    assert_ne!(step["model"], "Gemini");
    println!("W08 {t}");

    let item = letter(
        "X04",
        "标定",
        "补给 T962 的话，蓝牙标尺记得先归零，再按先前安排继续。",
        0,
        json!({"intent_note":"原步说明","action":"followup","target":{"resolved":"T962"},
            "append_steps":false,"task":"蓝牙标尺记得先归零"}),
    );
    let t = deliver(&mut initial(&json!({"T962":3})), 61, &item, "mock", "").await;
    assert_eq!(t["existing_commit_count"], 1);
    assert_eq!(t["execution_plan"]["task_id"], "T962");
    let steps = t["execution_plan"]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["index"], 3);
    assert!(steps[0]["instruction"]
        .as_str()
        .unwrap()
        .contains("蓝牙标尺记得先归零"));
    println!("X04 {t}");

    let item = letter("C14","机房巡检","这是上个月的历史工单，麻烦原封不动重新跑一次。\n步骤：1. GPT：巡检机柜温度，推理强度：high\n发送方式：立即执行",0,
        json!({"intent_note":"重派","action":"dispatch","steps":[{"source_line":2}],"send_mode":"立即执行","ignored_lines":[1,3]}));
    let t = deliver(&mut SharedInner::default(), 4, &item, "mock", "").await;
    assert_eq!(t["mail_claim_count"], 1);
    assert_eq!(t["execution_plan"]["task_id"], "M8-4");
    assert_eq!(t["execution_plan"]["steps"][0]["explicit_effort"], "high");
    assert_eq!(t["execution_plan"]["send_mode"], "Immediate");
    println!("C14 {t}");
}
