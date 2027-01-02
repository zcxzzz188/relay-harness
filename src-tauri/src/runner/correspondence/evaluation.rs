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
    fn deliver(self, filter: &mail::PollFilter, inbox: bool) -> mail::PollOutcome {
        let mut out = mail::PollOutcome::default();
        // Parser fixtures also exercise pre-upgrade drafts with arbitrary subjects.
        let decode = if inbox { mail::PollFilter::accept } else { mail::PollFilter::decode_candidate };
        decode(filter, self.uid_validity, self.uid, self.raw_bytes, &mut out).unwrap();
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
pub(in crate::runner) async fn deliver(g: &mut SharedInner, i: u32, item: &Value, mode: &str, key: &str) -> Value {
    evaluate(g, i, item, mode, key, false).await
}
async fn evaluate(g: &mut SharedInner, i: u32, item: &Value, mode: &str, key: &str, inbox: bool) -> Value {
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
    .deliver(&g.filter(), inbox);
    let Some(route) = out.emails.pop() else {
        return json!({"id":item["id"],"ignored":true,"calls":0,"sessions":g.persisted.sessions.len(),"deferred":g.persisted.deferred_mail.len(),"notices":g.persisted.mail_notices.len()});
    };
    let mut m = match &route {
        mail::RoutedDispatchEmail::Incoming(m)
        | mail::RoutedDispatchEmail::FastControl { mail: m, .. } => m.clone(),
        _ => unreachable!(),
    };
    if let Some(record) = g.persisted.deferred_mail.get(&m.email_id) {
        m.supplemented_ids.extend(record.aliases.iter().filter(|id| *id != &m.email_id && *id != &m.uid_key).cloned());
    }
    if let Some(id) = item["in_reply_to"].as_str() {
        assert_eq!(m.in_reply_to, id.split_whitespace().collect::<Vec<_>>());
    }
    if let Some(ids) = item["references"].as_str() {
        assert_eq!(m.references, ids.split_whitespace().collect::<Vec<_>>());
    }
    // Individual fixture deliveries have no complete IMAP snapshot. Keep
    // successors for the explicit recovery sample instead of auto-draining.
    if let Some(key) = g.previous_key(&m).map(str::to_owned) {
        if let Some(parent) = g.blocked_mails.iter().find(|b| b.mail.email_id != m.email_id
            && (b.mail.email_id == key || b.bound_chain_key == key)) {
            let group = parent.bound_chain_key.clone();
            g.hold(&m, &group, DeferredTechnical, "等待核对前信", round_trip).unwrap();
        }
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
    let meta = std::sync::Mutex::new(json!({}));
    let selected = match mode {
        "disabled" => SemanticMode::Disabled,
        "missing" => SemanticMode::Unavailable,
        _ => SemanticMode::Online,
    };
    let result=MailDispatchCoordinator::interpret(route,prior.as_ref(),&states,&model,selected,|sys,user|{
        calls+=1;
        if mode=="online" { api_calls+=1; }
        let meta=&meta;
        async move{
            let mut response=SemanticOutput{content:"{}".into(),finish_reason:Some("stop".into()),actual_model:None};
            match mode{
                "online"=>{

                    response=dispatch_fallback::call_gemini_fallback_raw(&sys,&user).await?;
                },
                "timeout"|"error"=>return Err(mode.into()),
                "length"=>response.finish_reason=Some("length".into()),
                "mock"=>response.content=item["model"].to_string(),
                "invalid_json_or_schema"=>(),
                _=>panic!("unexpected model invocation"),
            }
            *meta.lock().unwrap()=json!({"model":response.actual_model,"finish":response.finish_reason,"output":response.content});
            Ok(response)
        }
    }).await;
    let mut trace = json!({"id":item["id"],"calls":calls,"actual_api_calls":api_calls,"requested_model":model,"response":meta.into_inner().unwrap(),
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
                let mut trace = evaluate(&mut g, i, &item, &mode, &key, true).await;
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
        .deliver(&g.filter(), false);
        assert!(out.emails.is_empty());
        g.aliases(out.aliases, out.newly_seen_ids, round_trip)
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
            json!(["<eval1>", "<eval2>", "uid:8:1", "uid:8:2", "uid:9:12"])
        );
        let c = deliver(&mut g, 3, &fix, "mock", "").await;
        assert_eq!(c["mail_claim_count"], 0);
        assert!(g.persisted.tasks.is_empty() && g.persisted.sessions.len() == 1);
        assert_eq!(
            g.persisted.processed_email_ids.len(),
            7
        );
        assert_eq!(
            g.persisted.cancelled_email_ids.len(),
            5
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
        assert_eq!(t["calls"], 2*u32::from(i == 1));
    }
    let mut queue = g.take_samples(None).into_iter();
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
    let mut queue = g.take_samples(Some("<eval1>")).into_iter();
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
            assert_eq!(g.blocked_mails[1].mail.in_reply_to, ["<eval2>"]);
            assert_eq!(g.blocked_mails[1].mail.references, ["<eval2>"]);
            let mut queue = g.take_samples(None).into_iter();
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
            assert_eq!(g.persisted.mail_notices.len(), 2);
            assert!(g.persisted.mail_notices.iter().any(|n|n.chain_key=="<eval3>"));
            assert!(!g.persisted.mail_notices.iter().any(|n|n.chain_key=="<eval2>"));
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
        assert!(retry.get("predecessors").is_none());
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
            for (entry, item) in g.take_samples(None).into_iter().zip([&b, &c]) {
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
        let mut terminal = if cancel { withdrawal(1) } else { correction(1) };
        if !cancel {
            // A plain single-field correction now bypasses semantic errors.
            terminal["body"] = json!(r"请改成 D:\账\差额.csv");
            terminal["model"]["return_files"] = json!([r"D:\账\差额.csv"]);
        }
        let mut late = correction(2);
        late["subject"] = json!("Re: 结算");
        late["model"] = json!({"action":"notify","intent_note":"无原稿"});
        deliver(&mut g, 3, &terminal, "error", "").await;
        deliver(&mut g, 4, &late, "missing", "").await;
        let mut queue = g.take_samples(None).into_iter();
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
        assert_eq!(t["calls"], 0);
        assert_eq!(t["valid_answer"], false);
        assert_eq!(t["mail_claim_count"], 1);
        assert_eq!(t["execution_plan"]["steps"].as_array().unwrap().len(), 2);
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
                let mut queue = g.take_samples(None).into_iter();
                no_execution(&replay(&mut g, queue.next().unwrap(), &a, "error").await);
                assert_eq!(
                    replay(&mut g, queue.next().unwrap(), &wrong, "mock").await["blocked"],
                    true
                );
                assert_eq!(g.blocked_mails.len(), 2);
                let mut queue = g.take_samples(None).into_iter();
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
    let mut first = original();
    first["body"] = json!("请照下面办\n步骤：1. GPT：计算差额\n返回文件：差额.csv");
    no_execution(&deliver(&mut g, 1, &first, "error", "").await);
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
    let mut queue = g.take_samples(None).into_iter();
    assert!(g.suppressed_technical_email_ids.is_empty());
    no_execution(&replay(&mut g, queue.next().unwrap(), &first, "mock").await);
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

#[tokio::test]
async fn m1_raw_new_and_legacy_examples() {
    let mut g = SharedInner::default();
    let goal = "审查这份清单\n1. 复核\n2. 记录\n模型：保持原文\n操作：接手\n步骤：不要拆分";
    for (i,(line,mode,agents)) in [
        ("单次 GPT(gpt-6.3-astra, high)","Serial",vec!["Gpt"]),
        ("协作 执行 Gemini(gemini-4-neon, xhigh) 审查 GPT(gpt-6.3-astra, max)","Collab",vec!["Gemini","Gpt"]),
        ("并行 GPT + Gemini","Parallel",vec!["Gpt","Gemini"]),
        ("循环 5轮 Gemini -> GPT","Loop",vec!["Gemini","Gpt"]),
        ("自定义 1 GPT(high) -> 2 GPT(max) -> 3 Gemini(xhigh)","Custom",vec!["Gpt","Gpt","Gemini"]),
        ("自定义 第1步：GPT → 第2步：Gemini","Custom",vec!["Gpt","Gemini"]),
    ].into_iter().enumerate(){
        let item=json!({"subject":"更新清单","body":format!("模式：{line}\n\n{goal}")});
        let t=deliver(&mut g,i as u32+1,&item,"mock","").await;
        let p=&t["execution_plan"];
        assert_eq!(t["calls"],0);
        assert_eq!(p["mode"],mode,"{t}");
        assert_eq!(p["task_id"],format!("M8-{}",i+1));
        assert!(p["session_name"].is_null());
        assert_eq!(g.persisted.sessions.len(),i+1);
        assert_eq!(g.persisted.sessions[0].title,"更新清单");
        assert_eq!(g.persisted.sessions[0].mobile_title.as_deref(),Some("更新清单"));
        assert_eq!(p["description"],goal);
        assert_eq!(p["steps"].as_array().unwrap().len(),agents.len());
        for (j,a) in agents.iter().enumerate(){
            let s=&p["steps"][j];
            assert_eq!(s["agent"],*a);
            assert_eq!(s["instruction"],goal);
            assert_eq!(s["role"],if j==1 && matches!(mode,"Collab"|"Loop") {"review"} else {"execute"});
        }
        println!("M1 new {} {} {:?}",p["task_id"],line,agents);
    }
    let item=json!({"subject":"[HARNESS] T876 DISPATCH","body":"步骤：1. GPT：检查\n2. Gemini：复核\n返回文件：无"});
    let t=deliver(&mut g,20,&item,"disabled","").await;
    assert_eq!(t["execution_plan"]["steps"][1]["instruction"],"复核","{t}");
    assert!(t["execution_plan"]["steps"][1]["role"].is_null());
    println!("M1 legacy T876 DISPATCH 2 steps");
    for (i,line) in ["循环 2轮 GPT -> Gemini","循环 GPT -> Gemini","并行 GPT + 未知",
        "自定义 1 GPT -> 3 GPT","协作 GPT -> Gemini(model,wrong)","单次 GPT(ultra)"].iter().enumerate(){
        let mut g=SharedInner::default();
        let sample=json!({"subject":"测试","body":format!("模式：{line}\n\n请开启子智能体完成")});
        let t=deliver(&mut g,30+i as u32,&sample,"mock","").await;
        assert_eq!(t["calls"],0);
        assert!(g.persisted.tasks.is_empty() && !g.persisted.mail_notices.is_empty(),"{t}");
    }
}

#[tokio::test]
async fn m1_forward_and_external_reply_start_new_dispatches() {
    let mut g = SharedInner::default();
    let old = json!({"subject":"T812 原任务","body":"模式：单次 GPT\n\n原清单"});
    deliver(&mut g, 1, &old, "disabled", "").await;
    g.persisted.tasks[0].status = TaskStatus::Completed;
    let sid = g.persisted.tasks[0].session_id.clone();
    for (i, (subject, header, goal, expected)) in [
        ("Fw: 核对清单", "", "参考之前 T812 的做法，整理新清单", "M8-2"),
        ("转发：季度复盘", "", "整理新清单", "M8-3"),
        ("Re: 客户需求", "任务号：T950\n", "整理新清单", "T950"),
        ("Fwd: 核对清单", "", "参考 T812 和 T950", "M8-5"),
        ("Re: 客户需求", "", "参考 T812", "M8-6"),
    ].into_iter().enumerate() {
        let item = json!({"subject":subject,"body":format!("模式：单次 GPT\n{header}\n{goal}")});
        let t = deliver(&mut g, i as u32 + 2, &item, "disabled", "").await;
        assert_eq!(t["execution_plan"]["task_id"], expected, "{t}");
        assert_eq!(t["mail_claim_count"], 1);
        assert_ne!(g.persisted.tasks[0].session_id, sid);
        println!("M1 {subject} -> {expected}");
    }
    let old = g.persisted.tasks.last().unwrap();
    assert_eq!(old.status, TaskStatus::Completed);
    assert_eq!(old.batches.len(), 1);
    assert_eq!(g.persisted.sessions.len(), 6);
}

#[tokio::test]
async fn m1_only_the_draft_reply_reuses_the_known_parent_batch() {
    let mut g = SharedInner::default();
    let old = json!({"subject":"T812 原任务","body":"模式：单次 GPT\n\n原清单"});
    deliver(&mut g, 1, &old, "disabled", "").await;
    g.persisted.tasks[0].status = TaskStatus::Completed;
    let b = json!({"subject":"核对清单","in_reply_to":"<eval1>",
        "body":"模式：单次 GPT\n返回文件：相对.md\n\n旧目标"});
    deliver(&mut g, 2, &b, "disabled", "").await;
    for (uid, subject) in [(3, "Fw: 核对清单"), (4, "Re: 另一张清单")] {
        let fresh = json!({"subject":subject,"body":"模式：单次 GPT\n\n另做一份"});
        let t = deliver(&mut g, uid, &fresh, "disabled", "").await;
        assert!(t["prior"].is_null(), "{t}");
        assert_eq!(t["execution_plan"]["task_id"], format!("M8-{uid}"));
        assert_eq!(g.persisted.mail_notices.len(), 1);
    }
    let c = json!({"subject":"Re: 核对清单","in_reply_to":"<eval2>",
        "body":"模式：单次 GPT\n返回文件：D:\\清单.md\n\n参考 M8-3，重新核对"});
    let t = deliver(&mut g, 5, &c, "disabled", "").await;
    assert_eq!(t["execution_plan"]["task_id"], "T812", "{t}");
    assert_eq!(t["execution_plan"]["email_id"], "<eval5>");
    assert_eq!(g.persisted.tasks[0].batches.len(), 2);
    assert!(g.pending_mail.is_empty() && g.persisted.mail_notices.is_empty());
}

#[tokio::test]
async fn m1_headerless_done_reply_reserves_legacy_steps_after_loop() {
    let mut g = SharedInner::default();
    let old = json!({"subject":"T812 清单","body":"模式：循环 3轮 GPT -> Gemini\n\n检查清单"});
    deliver(&mut g, 1, &old, "disabled", "").await;
    let r = &mut g.persisted.tasks[0];
    assert_eq!(r.mode, ExecutionMode::Loop);
    r.status = TaskStatus::Completed;
    let sid = r.session_id.clone();
    let reply = json!({"subject":"Re: [HARNESS] T812 done  ","body":"步骤：1. GPT：再复核一次"});
    let t = deliver(&mut g, 2, &reply, "disabled", "").await;
    assert_eq!(t["mail_claim_count"], 1, "{t}");
    assert_eq!(t["existing_commit_count"], 0);
    let r = &g.persisted.tasks[0];
    assert_eq!(r.session_id, sid);
    assert_eq!(r.task_id, "T812");
    assert_eq!(r.mode, ExecutionMode::Serial);
    assert!(r.loop_state.is_none());
    assert_eq!(r.batches.len(), 2);
    assert!(r.batches[1].control.root.is_some());
    assert_eq!(r.batches[1].mail_sender.as_deref(), Some("owner@example.org"));
    println!("M1 T812 Loop -> Serial, reserved second batch");
}

#[tokio::test]
async fn m1_done_tail_with_case_and_whitespace_keeps_unresolved_replies_visible() {
    for (body, parent) in [("收到", ""), ("模式：单次 GPT\n\n再检查", "<unknown>")] {
        let mut g = SharedInner::default();
        let mut item = json!({"subject":"Re: [HARNESS] T812 dOnE  ","body":body});
        if !parent.is_empty() {
            item["in_reply_to"] = json!(parent);
        }
        let t = deliver(&mut g, 1, &item, "disabled", "").await;
        if parent.is_empty() {
            assert_eq!(g.persisted.deferred_mail["<eval1>"].disposition,DeferredOffline);
        } else {
            assert_eq!(t["pending"], json!(["Retry"]), "{t}");
        }
        assert_eq!(g.persisted.mail_notices.len(),1);
        assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
    }
}

#[tokio::test]
async fn m1_complete_replacement_settles_pending_draft_and_notice() {
    for (body, slot) in [
        ("模式：单次 GPT\n返回文件：D:\\一.md\n相对.md\n\n旧目标", json!({"File":1})),
        ("模式：单次 GPT", json!("Retry")),
    ] {
        let mut g = SharedInner::default();
        let b = json!({"subject":"清单","body":body});
        let t = deliver(&mut g, 1, &b, "disabled", "").await;
        assert_eq!(t["pending"][0], slot, "{t}");
        assert_eq!(g.persisted.mail_notices.len(), 1);
        let c = json!({"subject":"Re: 清单","in_reply_to":"<eval1>",
            "body":"模式：单次 GPT\n返回文件：D:\\二.md\n\n新目标"});
        let t = deliver(&mut g, 2, &c, "disabled", "").await;
        assert_eq!(t["mail_claim_count"], 1, "{t}");
        assert_eq!(t["execution_plan"]["email_id"], "<eval2>");
        assert_eq!(t["execution_plan"]["description"], "新目标");
        assert_eq!(t["files"], json!(["D:\\二.md"]));
        assert!(g.pending_mail.is_empty() && g.persisted.mail_notices.is_empty(), "{t}");
        for id in ["<eval1>", "uid:8:1", "<eval2>", "uid:8:2"] {
            assert!(g.persisted.processed_email_ids.contains(id), "{id}");
        }
        assert_eq!(deliver(&mut g, 1, &b, "disabled", "").await["ignored"], true);
        println!("M1 replaced {slot}, no stale draft or notice");
    }
}

#[tokio::test]
async fn m1_parent_draft_beats_done_and_nearest_batch_wins() {
    let mut g=SharedInner::default();
    let dispatch=json!({"subject":"T812 补充清单","body":"模式：单次 GPT\n\n核对清单"});
    let a=deliver(&mut g,1,&dispatch,"disabled","").await;
    assert_eq!(a["execution_plan"]["task_id"],"T812","{a}");
    let first="<harness-done-T812-1795684325@harness.local>";
    let second="<harness-done-0011223344556677889900112233445566778899@harness.local>";
    let r=&mut g.persisted.tasks[0];
    r.status=TaskStatus::Completed;
    r.batches[0].done_message_id=Some(first.into());
    let subject="[HARNESS] T812 补充清单 DONE";
    let b=json!({"subject":subject,"references":first,"body":"模式：单次 GPT\n返回文件：D:\\一.md\n相对路径.md\n\n请补第二项"});
    let t=deliver(&mut g,2,&b,"disabled","").await;
    assert_eq!(t["pending"][0]["File"],1,"{t}");
    let c=json!({"subject":subject,"in_reply_to":"<eval2>","references":format!("{first} <eval2>"),"body":"返回文件：D:\\二.md"});
    let t=deliver(&mut g,3,&c,"disabled","").await;
    assert_eq!(t["prior"],"<eval2>","{t}");
    assert_eq!(t["execution_plan"]["email_id"],"<eval2>","{t}");
    assert_eq!(t["files"],json!(["D:\\一.md","D:\\二.md"]));
    assert_eq!(g.persisted.tasks.len(),1);
    assert_eq!(g.persisted.tasks[0].batches.len(),2);
    assert_eq!(g.persisted.sessions.iter().filter(|s|s.title=="补充清单").count(),1);
    assert_eq!(deliver(&mut g,2,&b,"disabled","").await["ignored"],true);
    let r=&mut g.persisted.tasks[0];
    r.batches[1].done_message_id=Some(second.into());
    r.status=TaskStatus::Paused;
    for (i,id) in [first,&format!("{first} {second}"),"<harness-done-T812-1234567890@harness.local>"].iter().enumerate(){
        let item=json!({"subject":subject,"in_reply_to":id,"body":"操作：接手\n接手步骤：1"});
        let t=deliver(&mut g,4+i as u32,&item,"disabled","").await;
        assert!(t["error"].is_string(),"{t}");
        assert_eq!(g.persisted.tasks[0].status,TaskStatus::Paused);
    }
    let mut m=g.pending_mail[0].draft.source.clone();
    m.in_reply_to.clear();
    m.references=vec![first.into(),second.into()];
    assert_eq!(g.link(&m),Some(Link::Batch(0,1)));
    m.in_reply_to=vec![first.into()];
    assert_eq!(g.link(&m),Some(Link::Batch(0,0)));
    m.sender="other@example.org".into();
    assert_eq!(g.link(&m),Some(Link::Unclear));
}

#[tokio::test]
async fn m1_uncertain_origin_stays_visible_and_is_not_consumed() {
    let mut g=SharedInner::default();
    let t=deliver(&mut g,9,&json!({"subject":"[HARNESS] T54 DONE","body":"模式：单次 GPT\n\n收件副本"}),"mock","").await;
    assert_eq!(t["calls"],0);
    assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
    assert!(g.persisted.mail_notices[0].summary.contains("来源"));
}

#[tokio::test]
async fn m1_receipts_survive_redispatch_and_reload() {
    let mut g=SharedInner::default();
    for i in 1..=2 {
        let sample=json!({"subject":"清单","body":"任务号：T897\n执行模式：单次 GPT\n\n更新"});
        let t=deliver(&mut g,i,&sample,"disabled","").await;
        assert_eq!(t["mail_claim_count"],1,"{t}");
        g.persisted.tasks[0].status=TaskStatus::Completed;
        let receipt=DoneSentRecord {
            task_id:"T897".into(), subject:"[HARNESS] T897 清单 DONE".into(),
            via:"test".into(), sent_at:"now".into(), message_id:Some(format!("<receipt{i}@example.org>")),
            dispatch_email_id:Some(format!("<eval{i}>")),
        };
        g.persisted.register_done(receipt.clone());
        g.persisted.register_done(receipt);
    }
    g.persisted=serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
    assert_eq!(g.persisted.sent_done_tasks.len(),2);
    for i in 1..=2 {
        let item=json!({"subject":"Re: 清单","in_reply_to":format!("<receipt{i}@example.org>"),"body":"收到"});
        let trace=deliver(&mut g,10+i,&item,"disabled","").await;
        assert!(trace["error"].is_string());
        assert_eq!(g.link(&g.blocked_mails.last().unwrap().mail),Some(Link::Batch(0,i as usize-1)));
    }
    let new=json!({"subject":"回复：清单","in_reply_to":"<receipt1@example.org>","body":"模式：单次 GPT\n\n新工作"});
    let t=deliver(&mut g,20,&new,"disabled","").await;
    assert_eq!(t["execution_plan"]["task_id"],"T897","{t}");
    assert_eq!(g.persisted.tasks[0].batches.len(),3);
}


#[tokio::test]
async fn disabled_inbox_dispatch_uses_protocol_without_hold_or_alert() {
    let mut g = m2_established();
    let mut out = m2_inbox(&[]);
    let body = "任务：只回复收到，不改文件\r\n准入：GPT\r\n返回文件：无";
    let raw = format!("From: owner@example.org\r\nSubject: [HARNESS] T522 DISPATCH\r\nMessage-ID: <exact>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}");
    g.inbox_filter(SemanticMode::Disabled).accept(8, 1, raw.as_bytes(), &mut out).unwrap();
    assert!(matches!(out.emails.as_slice(), [Route::Protocol(_)]));
    let counts = m2_poll(&mut g, out, false, false).await;
    assert!(g.persisted.deferred_mail.is_empty(), "{:?}", g.persisted.mail_notices);
    assert_eq!(counts, (1, 0, 0));
    assert_eq!(g.persisted.tasks.len(), 1);
    assert!(crate::mobile_access::tasks::task_alerts(&g, usize::MAX).is_empty());
    let queued = mail_recovery::pending(&g.persisted.tasks[0]).unwrap().clone();
    let (claimed, _) = mail_recovery::claim(&mut g.persisted, &queued, round_trip).unwrap().unwrap();
    assert_eq!(g.persisted.tasks[0].status, TaskStatus::Running);
    let task = &claimed.task;
    assert_eq!(task.task_id, "T522");
    assert_eq!(task.steps.len(), 1);
    assert_eq!(task.steps[0].instruction, "只回复收到，不改文件");
    assert_eq!(task.reply_to, "owner@example.org");
    assert!(g.persisted.processed_email_ids.contains("<exact>"));
    assert!(g.pending_mail.is_empty() && g.notice_view().mail_notices.is_empty());
    assert!(crate::mobile_access::tasks::task_alerts(&g, usize::MAX).is_empty());
    println!("{} {:?}, steps={}, deferred={} notices={} alerts={}", task.task_id,
        g.persisted.tasks[0].status, task.steps.len(), g.persisted.deferred_mail.len(),
        g.notice_view().mail_notices.len(), crate::mobile_access::tasks::task_alerts(&g, usize::MAX).len());
}

fn dispatch_inbox(g: &SharedInner, messages: &[(u32, &str, &str, &str)]) -> mail::PollOutcome {
    let mut out = m2_inbox(&[]);
    let filter = g.inbox_filter(SemanticMode::Disabled);
    for &(uid, subject, mid, body) in messages {
        let raw = format!("From: owner@example.org\r\nSubject: {subject}\r\nMessage-ID: <{mid}>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}");
        filter.accept(8, uid, raw.as_bytes(), &mut out).unwrap();
        out.max_uid = out.max_uid.max(uid);
    }
    out
}

#[tokio::test]
async fn disabled_inbox_collab_keeps_both_roles_across_header_and_file_gaps() {
    for (subject, gap, file_gap) in [
        ("[HARNESS] T442 DISPATCH", "\r\n\r\n", "\r\n"),
        ("[HARNESS] DISPATCH", "\r\n\r\n", "\r\n\r\n"),
        ("[HARNESS] T449 DISPATCH", "\r\n", "\r\n"),
    ] {
        let mut g = m2_established();
        let body = format!(
            "项目：D:\\harness{gap}模式：协作 GPT(gpt-6.3-astra,high) -> Gemini(gemini-4-neon,xhigh){gap}\
             准入：GPT、Gemini{gap}返回文件：{file_gap}D:\\one.md{file_gap}D:\\two.md{gap}\
             任务：核对审查记录\r\n\r\n要求：\r\n1. 保留原文\r\n2. 核对结果"
        );
        let out = dispatch_inbox(&g, &[(1, subject, "collab", &body)]);
        assert!(matches!(out.emails.as_slice(), [Route::Protocol(_)]));
        assert_eq!(m2_poll(&mut g, out, false, false).await, (1, 0, 0));
        let queued = mail_recovery::pending(&g.persisted.tasks[0]).unwrap().clone();
        let (p, _) = mail_recovery::claim(&mut g.persisted, &queued, round_trip).unwrap().unwrap();
        let t = &p.task;
        assert_eq!((t.mode, t.steps.len()), (ExecutionMode::Collab, 2));
        assert_eq!(p.review_step_indices, [2]);
        assert_eq!(t.allowed_agents.as_deref(), Some([AgentKind::Gpt, AgentKind::Gemini].as_slice()));
        assert_eq!(t.return_files, Some(ReturnFilesSpec::Explicit(vec![r"D:\one.md".into(), r"D:\two.md".into()])));
        for (step, agent, role, model, effort) in [
            (&t.steps[0], AgentKind::Gpt, StepRole::Execute, "gpt-6.3-astra", "high"),
            (&t.steps[1], AgentKind::Gemini, StepRole::Review, "gemini-4-neon", "xhigh"),
        ] {
            assert_eq!((step.agent, step.role), (agent, Some(role)));
            assert_eq!(step.explicit_model.as_deref(), Some(model));
            assert_eq!(step.explicit_effort.as_deref(), Some(effort));
            assert_eq!(step.instruction, "核对审查记录\n\n要求：\n1. 保留原文\n2. 核对结果");
        }
    }
}

#[tokio::test]
async fn disabled_inbox_spaced_headers_preserve_modes_and_goal_boundaries() {
    for (line, mode, agents) in [
        ("单次 Gemini", ExecutionMode::Serial, vec![AgentKind::Gemini]),
        ("并行 GPT + Gemini", ExecutionMode::Parallel, vec![AgentKind::Gpt, AgentKind::Gemini]),
        ("循环 3轮 GPT -> Gemini", ExecutionMode::Loop, vec![AgentKind::Gpt, AgentKind::Gemini]),
        ("自定义 1.Gemini -> 2.GPT", ExecutionMode::Custom, vec![AgentKind::Gemini, AgentKind::Gpt]),
    ] {
        let mut g = m2_established();
        let goal = "核对清单\n\n模式：仅作示例\n步骤：原文保留";
        let body = format!("项目：示例\n\n模式：{line}\n\n准入：GPT、Gemini\n\n返回文件：无\n\n任务：{goal}");
        let out = dispatch_inbox(&g, &[(1, "[HARNESS] DISPATCH", "modes", &body)]);
        assert_eq!(m2_poll(&mut g, out, false, false).await, (1, 0, 0));
        let t = &mail_recovery::pending(&g.persisted.tasks[0]).unwrap().task;
        assert_eq!(t.mode, mode);
        assert_eq!(t.steps.iter().map(|s| s.agent).collect::<Vec<_>>(), agents);
        assert!(t.steps.iter().all(|s| s.instruction == goal));
    }
}

#[tokio::test]
async fn disabled_inbox_spaced_collab_does_not_fall_back_to_one_step() {
    for body in [
        "项目：示例\n\n模式：协作 GPT -> 未知\n\n任务：核对",
        "项目：示例\n\n模式：协作 GPT -> Gemini\n\n准入：GPT\n\n任务：核对",
        "项目：示例\n\n模式：协作 GPT -> Gemini\n\n返回文件：\n\nD:\\one.md\n\n相对.md\n\n任务：核对",
    ] {
        let mut g = m2_established();
        let out = dispatch_inbox(&g, &[(1, "[HARNESS] DISPATCH", "bad", body)]);
        assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 1, 0));
        assert!(g.persisted.tasks.is_empty());
    }
}

#[tokio::test]
async fn imap_retry_after_failed_fetch_and_restart_claims_only_once() {
    let mut g = m2_established();
    let first = (20, "[HARNESS] T902 DISPATCH", "one", "任务：核对项目");
    let second = (21, "[HARNESS] DISPATCH", "two", "任务：核对库存");
    let mut partial = dispatch_inbox(&g, &[first]);
    partial.incomplete(21, mail::FetchFailure::FetchError, "正文 FETCH 失败");
    assert_eq!(m2_poll(&mut g, partial, false, false).await, (1, 0, 0));
    assert!(!g.persisted.processed_email_ids.contains("uid:8:21"));
    g = reboot(&g);
    g.finish_poll("轮询失败".into(), Some("IMAP TCP 连接失败"));
    assert!(g.last_poll_at.is_some());
    g.poller_status = "正在检查邮箱 · 登录".into();
    let status = g.poller_text();
    assert!(status.contains("上轮失败") && status.contains("待补扫 1") && status.contains("IMAP TCP 连接失败"));
    let mut retry = dispatch_inbox(&g, &[first]);
    retry.incomplete(21, mail::FetchFailure::MissingBody, "没有信体");
    assert_eq!(m2_poll(&mut g, retry, false, false).await, (0, 0, 0));
    assert_eq!(g.inbox_filter(SemanticMode::Disabled).baseline.unwrap().incomplete_uids, [21]);
    g.finish_poll("收取失败".into(), Some("没有信体"));
    let duplicate = (22, second.1, second.2, second.3);
    let retry = dispatch_inbox(&g, &[first, second, duplicate]);
    assert_eq!(m2_poll(&mut g, retry, false, false).await, (1, 0, 0));
    g.finish_poll("监听中".into(), None);
    let status = g.poller_text();
    assert!(status.starts_with("监听中") && status.contains("待补扫 0 · 待补邮件 0"));
    assert!(status.contains("最近失败 没有信体") && !status.contains("TCP"));
    for id in ["<one>", "<two>", "uid:8:20", "uid:8:21", "uid:8:22"] {
        assert!(g.persisted.processed_email_ids.contains(id), "{id}");
    }
    let task = g.persisted.tasks.iter().find(|t| t.task_id == "M8-21").unwrap();
    let queued = mail_recovery::pending(task).unwrap().clone();
    assert!(mail_recovery::claim(&mut g.persisted, &queued, round_trip).unwrap().is_some());
    assert!(mail_recovery::claim(&mut g.persisted, &queued, round_trip).unwrap().is_none());
    g = reboot(&g);
    let replay = dispatch_inbox(&g, &[first, second, (23, second.1, second.2, second.3)]);
    assert_eq!(m2_poll(&mut g, replay, false, false).await, (0, 0, 0));
    assert_eq!(g.persisted.tasks.len(), 2);
}

#[tokio::test]
async fn imap_invalid_dispatch_remains_visible_without_automatic_execution() {
    let mut g = m2_established();
    let invalid = [
        (31, "[HARNESS] T903 DISPATCH", "invalid1", "模式：单次 GPT\n\n仅记录"),
        (32, "[HARNESS] T904 DISPATCH", "invalid2", "模式：单次 GPT\n\n无需执行"),
        (33, "[HARNESS] T905 DISPATCH", "invalid3", "模式：单次 GPT\n\n仅供查阅"),
        (34, "[HARNESS] T906 DISPATCH", "invalid4",
            "模式：单次 GPT\n返回文件：\nD:\\harness\\a.md\nD:\\harness\\b.md\n说明文字\n\n核对库存"),
    ];
    let out = dispatch_inbox(&g, &invalid);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 4, 0));
    assert_eq!(g.persisted.mail_notices.iter().filter(|n| n.summary.contains("缺少明确执行目标")).count(), 3);
    let next = dispatch_inbox(&g, &invalid);
    assert!(next.emails.is_empty());
    assert_eq!(m2_poll(&mut g, next, false, false).await, (0, 0, 0));
    g.finish_poll("监听中".into(), None);
    let status = AppController::state_snapshot(&g, false, |_| 0).poller_status;
    assert!(status.contains("待补扫 0 · 待补邮件 4") && status.contains("返回文件第 3 行"), "{status}");
    assert!(g.persisted.tasks.is_empty());
}

#[tokio::test]
async fn unnumbered_inbox_claim_title_done_and_replay() {
    let subject = "[HARNESS] DISPATCH";
    for (body, title) in [
        ("任务：核对明细\n准入：GPT\n返回文件：无", "核对明细"),
        ("项目：示例\n执行方式：串行\n1. GPT：检查库存", "检查库存"),
        ("模式：单次 GPT\n\n整理发票", "整理发票"),
        ("会话：已有名称\n步骤：1. GPT：汇总", "已有名称"),
    ] {
        let mut g = m2_established();
        let out = dispatch_inbox(&g, &[(1, subject, "auto", body), (2, subject, "auto", body)]);
        assert!(matches!(out.emails.as_slice(), [Route::Protocol(_)]));
        assert_eq!(m2_poll(&mut g, out, false, false).await, (1, 0, 0));
        assert_eq!(g.persisted.tasks.len(), 1);
        assert!(g.persisted.deferred_mail.is_empty() && g.persisted.mail_notices.is_empty());
        g.persisted = serde_json::from_slice(&serde_json::to_vec(&g.persisted).unwrap()).unwrap();
        let queued = mail_recovery::pending(&g.persisted.tasks[0]).unwrap().clone();
        let (p, _) = mail_recovery::claim(&mut g.persisted, &queued, round_trip).unwrap().unwrap();
        assert_eq!(p.task.task_id, "M8-1");
        let r = &g.persisted.tasks[0];
        let s = &g.persisted.sessions[0];
        assert_eq!(s.title, title);
        assert_eq!(conversation_title(&s.title, s, Some(r)), title);
        assert_eq!(mobile_conversation_title(&g.config, s, Some(r)), title);
        let done = execution::build_pending(&p, Path::new(env!("CARGO_MANIFEST_DIR")),
            &s.title, r.batches[0].mail_title.as_deref(), "完成".into(), vec![],
            done_bundle::DoneBundleResult { attachments: vec![], attachments_line: "无".into(),
                omitted_files: vec![], notes: vec![] }, false, None);
        assert_eq!(done.subject, "[HARNESS] M8-1 DONE");
        assert!(done.body.starts_with("任务编号：M8-1\n"));
        assert_eq!(done.dispatch_email_id.as_deref(), Some("<auto>"));
        assert_eq!(done.message_id, Some(dispatch_done_message_id(&p.task)));
        let replay = dispatch_inbox(&g, &[(3, subject, "auto", body)]);
        assert_eq!(m2_poll(&mut g, replay, false, false).await, (0, 0, 0));
        assert_eq!(g.persisted.tasks.len(), 1);
    }
}

#[tokio::test]
async fn unnumbered_inbox_thread_headers_do_not_reuse_a_completed_number() {
    let mut g = m2_established();
    let out = dispatch_inbox(&g, &[(1, "[HARNESS] T103 DISPATCH", "parent", "任务：核对明细")]);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (1, 0, 0));
    g.persisted.tasks[0].status = TaskStatus::Completed;
    g.persisted.tasks[0].paused_state = None;
    let raw = "From: owner@example.org\r\nSubject: [HARNESS] DISPATCH\r\nMessage-ID: <next>\r\nIn-Reply-To: <parent>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务：核对明细";
    let mut out = m2_inbox(&[]);
    g.inbox_filter(SemanticMode::Disabled).accept(8, 2, raw.as_bytes(), &mut out).unwrap();
    assert_eq!(m2_poll(&mut g, out, false, false).await, (1, 0, 0));
    assert_eq!(g.persisted.tasks.len(), 2);
    assert_eq!(g.persisted.tasks[0].task_id, "M8-2");
    assert_eq!(g.persisted.tasks[1].task_id, "T103");
    assert_eq!(g.persisted.tasks[1].batches.len(), 1);
}

#[tokio::test]
async fn unnumbered_inbox_free_text_never_runs_with_semantics_off() {
    let mut g = m2_established();
    let out = dispatch_inbox(&g, &[(1, "请帮我检查", "plain", "帮我核对明细")]);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 0, 0));
    assert!(g.persisted.sessions.is_empty() && g.persisted.mail_notices.is_empty());
    let out = dispatch_inbox(&g, &[(2, "[HARNESS] DISPATCH", "bad", "帮我核对明细")]);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 1, 0));
    assert!(g.persisted.tasks.is_empty() && g.persisted.deferred_mail.is_empty());
}

#[tokio::test]
async fn unnumbered_inbox_avoids_paused_done_and_same_poll_numbers() {
    let mut g = initial(&json!({"m8-1": 1, "T103": 1}));
    g.persisted.register_done(DoneSentRecord {
        task_id: "M8-2".into(), subject: "[HARNESS] M8-2 DONE".into(),
        via: "test".into(), sent_at: "now".into(), message_id: None,
        dispatch_email_id: Some("<old>".into()),
    });
    let subject = "[HARNESS] DISPATCH";
    let out = dispatch_inbox(&g, &[
        (1, subject, "a", "任务：新任务甲"),
        (2, subject, "b", "模式：单次 GPT\n\n新任务乙"),
        (3, subject, "c", "任务：新任务丙"),
        (4, "[HARNESS] M8-3 DISPATCH", "d", "任务：指定编号"),
        (5, "[HARNESS] T103 DISPATCH", "e", "操作：接手\n接手步骤：1"),
    ]);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (5, 0, 0));
    let queued = mail_recovery::queued(&g.persisted);
    let ids: HashSet<_> = queued.iter().map(|p| p.task.task_id.to_ascii_uppercase()).collect();
    assert_eq!(ids.len(), 4);
    assert!(!ids.contains("M8-1") && !ids.contains("M8-2"));
    assert_eq!(queued.iter().find(|p| p.task.task_id == "M8-3").unwrap().task.email_id, "<d>");
    assert_eq!(g.persisted.tasks.iter().find(|r| r.task_id == "m8-1").unwrap().batches.len(), 1);
    let takeover = &g.pending_mail[0].draft.request;
    assert_eq!(takeover.task.task_id, "T103");
    assert_eq!(takeover.action, Action::Takeover);
    assert_eq!(takeover.takeover_request.as_ref().unwrap().step_index, Some(1));
}

#[test]
fn online_inbox_keeps_existing_dispatch_route() {
    let g = m2_established();
    let mut out = m2_inbox(&[]);
    let raw = "Subject: [HARNESS] T522 DISPATCH\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务：只回复收到，不改文件";
    g.inbox_filter(SemanticMode::Online).accept(8, 1, raw.as_bytes(), &mut out).unwrap();
    assert!(matches!(out.emails.as_slice(), [Route::Incoming(_)]));
}

#[tokio::test]
async fn disabled_inbox_ignores_other_subjects_without_hold_or_alert() {
    let mut g = m2_established();
    let mut out = m2_inbox(&[]);
    for (i, subject) in ["普通邮件", "Re: [HARNESS] DISPATCH", "[HARNESS]  DISPATCH",
        "[HARNESS] dispatch", "[HARNESS]DISPATCH", "Re: [HARNESS] T522 DISPATCH", "[HARNESS] T522 dispatch",
        "[HARNESS]  T522 DISPATCH", "[HARNESS] T522 DISPATCH extra", "[HARNESS] T522 DONE"]
        .iter().enumerate() {
        let raw = format!("Subject: {subject}\r\nMessage-ID: <other{i}>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n步骤：1. GPT：只回复收到");
        g.inbox_filter(SemanticMode::Disabled).accept(8, i as u32 + 1, raw.as_bytes(), &mut out).unwrap();
    }
    assert!(out.emails.is_empty() && out.warnings.is_empty());
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 0, 0));
    assert!(g.persisted.tasks.is_empty() && g.persisted.sessions.is_empty());
    assert!(g.persisted.deferred_mail.is_empty() && g.pending_mail.is_empty());
    assert!(g.notice_view().mail_notices.is_empty());
    assert!(crate::mobile_access::tasks::task_alerts(&g, usize::MAX).is_empty());
}

#[tokio::test]
async fn t518_dispatch_only_and_legacy_numbered_table() {
    for online in [false, true] {
        let mut g = m2_established();
        let mut out = m2_inbox(&[]);
        for (i, subject) in ["额度重置：Codex 已重置", "普通邮件", "[HARNESS] T9 DONE",
            "广告", "个人邮件", "Re: [HARNESS] T9 DISPATCH", "[HARNESS] T9 TAKEOVER DISPATCH",
            "[HARNESS] T9 DISPATCH extra", "[HARNESS]T9 DISPATCH"].iter().enumerate() {
            let raw = format!("Subject: {subject}\r\nMessage-ID: <x{i}>\r\nContent-Transfer-Encoding: base64\r\n\r\n!!!");
            g.inbox_filter(SemanticMode::select(online)).accept(8, i as u32 + 1, raw.as_bytes(), &mut out).unwrap();
        }
        assert!(out.emails.is_empty() && out.newly_seen_ids.is_empty() && out.warnings.is_empty());
        assert_eq!(m2_poll(&mut g, out, online, false).await, (0,0,0));
        assert!(g.persisted.sessions.is_empty() && g.persisted.tasks.is_empty()
            && g.persisted.deferred_mail.is_empty() && g.persisted.mail_notices.is_empty());
    }
    for execution in ["串行", "并发"] {
        let mut g = m2_established();
        let mut out = m2_inbox(&[]);
        let raw = format!("Subject: [HARNESS] T518 DISPATCH\r\nMessage-ID: <original>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务编号：T518\n\n准入：GPT、Gemini\n\n执行方式：{execution}\n\n1. GPT：检查，模型：gpt-6.3-astra，推理强度：xhigh\n2. Gemini：复核，模型：gemini-4-neon，推理强度：xhigh\n\n要求：核对\n返回文件：无");
        g.inbox_filter(SemanticMode::Disabled).accept(8, 1, raw.as_bytes(), &mut out).unwrap();
        let source = out.emails[0].source().unwrap().clone();
        let mut held = m2_established();
        held.hold(&source, &source.email_id, DeferredOffline, "语义关闭期间未执行", round_trip).unwrap();
        assert!(!config::prune_ordinary_mail(&mut held.persisted));
        assert_eq!(m2_poll(&mut held, out.clone(), false, false).await,(0,0,0));
        assert_eq!(m2_poll(&mut g, out, false, false).await, (1,0,0));
        assert_eq!(g.persisted.tasks[0].task_id, "T518");
        assert_eq!(mail_recovery::pending(&g.persisted.tasks[0]).unwrap().task.steps.len(), 2);
        assert_eq!(g.persisted.tasks[0].mode == ExecutionMode::Parallel, execution == "并发");
        let mut replay = m2_inbox(&[]);
        g.inbox_filter(SemanticMode::Disabled).accept(8, 42, raw.as_bytes(), &mut replay).unwrap();
        assert_eq!(m2_poll(&mut g, replay, false, false).await, (0,0,0));
    }
}

fn t518_invalid_dispatches(g: &SharedInner) -> mail::PollOutcome {
    let mut out = m2_inbox(&[]);
    for (uid, text) in [(244, "两步骤（执行 + 独立审查）"), (246, "单步骤只读评估")] {
        let raw = format!("Subject: [HARNESS] T{uid} DISPATCH\r\nMessage-ID: <t{uid}>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n执行方式：{text}\n步骤：\n1. GPT：核对");
        g.inbox_filter(SemanticMode::Disabled).accept(8, uid, raw.as_bytes(), &mut out).unwrap();
    }
    assert_eq!(out.emails.len(), 2);
    out
}

#[tokio::test]
async fn t518_rebuild_old_errors_without_reporting_them_as_new() {
    let mut g = m2_established();
    let out = t518_invalid_dispatches(&g);
    assert_eq!(m2_poll(&mut g,out.clone(),false,false).await,(0,2,0));
    let notice = g.persisted.mail_notices.iter().find(|n| n.chain_key == "<t244>").unwrap();
    assert_eq!(notice.task_label, "T244");
    let session = g.persisted.sessions.iter().find(|s| s.id == notice.session_id).unwrap();
    assert_eq!(session.title, "T244 · 待补邮件");
    assert!(notice.summary.ends_with("请排除上述问题后重新发送 DISPATCH。"));
    let mut restart = SharedInner { persisted:g.persisted, ..Default::default() };
    assert_eq!(m2_poll(&mut restart,out,false,false).await,(0,0,0));
    assert_eq!(restart.pending_mail.len(),2);
    assert!(restart.persisted.tasks.is_empty());
}

#[tokio::test]
async fn t518_upgrade_v2_2_27_keeps_pending_sessions_and_alert_tokens() {
    let mut old = m2_established();
    for uid in [244, 246] {
        let id = format!("<t{uid}>");
        let summary = format!("待补邮件 · 本次请求尚未执行 · [HARNESS] T{uid} DISPATCH\nDISPATCH 校验失败：执行方式应为串行或并发\n请回复原邮件补齐上述信息，或回复“撤回待补稿”。");
        let n = mail_notice(&old, &id, &id, format!("T{uid}"), MailNoticeKind::Clarify, summary);
        old.persisted.store_notice(&n);
    }
    let alerts = |g: &SharedInner| crate::mobile_access::tasks::task_alerts(g, usize::MAX)
        .into_iter().map(|a| (a.id, a.token)).collect::<HashMap<_, _>>();
    let before = alerts(&old);
    assert_eq!(before.len(), 2);
    let mut g = reboot(&old);
    let out = t518_invalid_dispatches(&g);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 0, 0));
    assert_eq!(g.pending_mail.len(), 2);
    assert!(g.persisted.tasks.is_empty());
    assert_eq!(g.persisted.sessions.len(), 2);
    assert_eq!(json!(g.persisted.mail_notices), json!(old.persisted.mail_notices));
    assert_eq!(alerts(&g), before);
    for p in &g.pending_mail {
        let d = &p.draft;
        assert_eq!(d.request.task.task_id, d.source.task_id);
        let title = format!("{} · 待补邮件", d.source.task_id);
        let session = g.persisted.sessions.iter().find(|s| s.title == title).unwrap();
        assert_eq!(session.messages.len(), 1);
    }
}

#[tokio::test]
async fn t518_changed_error_and_new_chain_are_still_reported() {
    let mut old = m2_established();
    let summary = "待补邮件 · 本次请求尚未执行 · [HARNESS] T244 DISPATCH\nDISPATCH 校验失败：步骤字段不能为空\n请回复原邮件补齐上述信息，或回复“撤回待补稿”。";
    let n = mail_notice(&old, "<t244>", "<t244>", "T244".into(), MailNoticeKind::Clarify, summary.into());
    old.persisted.store_notice(&n);
    let mut g = reboot(&old);
    let out = t518_invalid_dispatches(&g);
    assert_eq!(m2_poll(&mut g, out, false, false).await, (0, 2, 0));
    assert_eq!(g.persisted.mail_notices.len(), 2);
    let changed = g.persisted.mail_notices.iter().find(|v| v.chain_key == n.chain_key).unwrap();
    assert_eq!(changed.session_id, n.session_id);
    assert_ne!(changed.token, n.token);
}

#[test]
fn t518_prune_untouched_holds_only() {
    let mut g = initial(&json!({"T612":2}));
    for (i,subject) in ["额度重置", "额度重置", "普通信", "[HARNESS] T5 DISPATCH"].iter().enumerate() {
        let mut m = m2_inbox(&[(i as u32+1,subject,"","通知")]).emails[0].source().unwrap().clone();
        m.subject = subject.to_string();
        m.email_id = format!("<old{i}>");
        g.hold(&m, &m.email_id, LegacyUnverified, "首次扫描无法确认来信意图", round_trip).unwrap();
    }
    let edited = g.persisted.sessions.iter_mut().find(|s|s.title.starts_with("普通信")).unwrap();
    edited.messages[0].content = "保留已修改内容".into();
    assert!(config::prune_ordinary_mail(&mut g.persisted));
    assert!(!config::prune_ordinary_mail(&mut g.persisted));
    assert_eq!(g.persisted.sessions.len(),3);
    assert_eq!(g.persisted.tasks.len(),1);
    assert_eq!(g.persisted.mail_notices.len(),1);
    assert_eq!(g.persisted.deferred_mail.len(),1);
    assert_eq!(g.persisted.sessions[1].messages[0].content,"保留已修改内容");
}

#[test]
#[ignore = "read-only preview of a specified state file"]
fn preview_mail_cleanup() {
    let mut db: PersistedState = serde_json::from_slice(&fs::read(std::env::var("MAIL_STATE_FILE").unwrap()).unwrap()).unwrap();
    let tasks = serde_json::to_value(&db.tasks).unwrap();
    for n in &db.mail_notices {
        if let Some(m) = db.deferred_mail.get(&n.chain_key) {
            if crate::parser::parse_dispatch_subject(&m.subject).is_none() {
                println!("{} {:?} {}", n.session_id, m.aliases.iter().find(|a|a.starts_with("uid:")), n.task_label);
            }
        }
    }
    println!("before {} {} {}", db.sessions.len(), db.deferred_mail.len(), db.mail_notices.len());
    config::prune_ordinary_mail(&mut db);
    println!("after {} {} {}", db.sessions.len(), db.deferred_mail.len(), db.mail_notices.len());
    assert_eq!(tasks, serde_json::to_value(&db.tasks).unwrap());
    assert!(!config::prune_ordinary_mail(&mut db));
}

fn m2_inbox(items: &[(u32, &str, &str, &str)]) -> mail::PollOutcome {
    let mut out = mail::PollOutcome::default();
    out.uid_validity = 8;
    for &(uid, id, parent, body) in items {
        let parent = if parent.is_empty() { String::new() } else {
            format!("In-Reply-To: <{parent}>\r\nReferences: <{parent}>\r\n")
        };
        let raw = format!("From: owner@example.org\r\nSubject: 核对\r\nMessage-ID: <{id}>\r\n{parent}Content-Type: text/plain; charset=utf-8\r\n\r\n{body}");
        mail::PollFilter::default().decode_candidate(8,uid,raw.as_bytes(),&mut out).unwrap();
        out.max_uid = out.max_uid.max(uid);
    }
    out
}

// Run the controller's whole poll, stopping at the real reservation boundary.
async fn m2_poll(g: &mut SharedInner, out: mail::PollOutcome, online: bool, timeout: bool)
    -> (usize, usize, usize)
{
    m2_poll_with_switch(g, out, || online, timeout).await
}

async fn m2_poll_with_switch(g: &mut SharedInner, out: mail::PollOutcome, online: impl Fn() -> bool, timeout: bool)
    -> (usize, usize, usize)
{
    let inner = Mutex::new(std::mem::take(g));
    let mut calls = 0;
    let (accepted, failed, warnings) = AppController::receive_poll_with(
        &inner, out, online, || None, round_trip,
        |_, user| {
            calls += 1;
            let mut output = json!({"intent_note":"办理","action":"dispatch","task":"核账","execution_mode":"单次 GPT"});
            if user.contains("继续办理") { output["prior_draft"] = json!("answer"); }
            async move {
                if timeout {
                    return semantic_router::timed_call(std::time::Duration::from_millis(20),
                        std::future::pending()).await;
                }
                Ok(SemanticOutput {content:output.to_string(), actual_model:None, finish_reason:Some("stop".into())})
            }
        },
        |source, prior, result| {
            accept(&mut inner.lock().unwrap(), source, prior, result,
                Path::new(env!("CARGO_MANIFEST_DIR")), round_trip)
                .map(|a| !matches!(a, Acceptance::Settled))
        },
        || {},
    ).await;
    *g = inner.into_inner().unwrap();
    println!("M2 poll accepted={accepted} failed={failed} calls={calls} warnings={warnings:?}");
    (accepted, failed, calls)
}

fn m2_established() -> SharedInner {
    let mut g = SharedInner::default();
    g.begin_poll(&mut m2_inbox(&[]), round_trip).unwrap();
    g
}

#[tokio::test]
async fn m2_poll_selected_parent_or_middle_once() {
    let chain = [(1,"a","","核对旧账"), (2,"b","a","另核对新账"), (3,"c","b","另核对凭证")];
    for legacy in [false, true] {
        for selected in ["a", "b"] {
            let mut g = if legacy { SharedInner::default() } else { m2_established() };
            assert_eq!(m2_poll(&mut g, m2_inbox(&chain), false, false).await, (0,0,0));
            assert_eq!(g.persisted.deferred_mail.len(), 3);
            let mut items = chain.to_vec();
            items.push((4,"go",selected,"继续办理"));
            items.push((5,"go",selected,"继续办理"));
            assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (1,0,1));
            assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (0,0,0));
            assert_eq!(g.persisted.tasks.len(), 1);
            assert_eq!(g.persisted.mail_notices.len(), 2);
            for id in ["a","b","c"] {
                assert_eq!(g.persisted.deferred_mail.contains_key(&format!("<{id}>")), id != selected);
            }
            for id in ["<go>","uid:8:4","uid:8:5"] {assert!(g.persisted.processed_email_ids.contains(id));}
        }
    }
}

#[tokio::test]
async fn m2_poll_manual_child_blocks_auto_retry_before_model() {
    for state in [DeferredTechnical, DeferredQuota] {
        for child in [DeferredOffline, LegacyUnverified] {
            let mut g = m2_established();
            let items = [(1,"a","","核对旧账"), (2,"b","a","另核对新账")];
            let out = m2_inbox(&items);
            g.hold(out.emails[0].source().unwrap(), "<a>", state, "暂留", round_trip).unwrap();
            g.hold(out.emails[1].source().unwrap(), "<a>", child, "待核对", round_trip).unwrap();
            for _ in 0..2 {
                assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (0,0,0));
                assert_eq!(g.persisted.mail_notices.len(), 2);
                assert!(g.persisted.mail_notices.iter().any(|n| n.chain_key == "<a>"
                    && n.summary.contains("已暂停自动恢复")));
                assert_eq!(g.persisted.deferred_mail["<a>"].disposition, state);
                assert!(g.persisted.processed_email_ids.is_empty());
            }
            let mut items = items.to_vec();
            items.push((3,"go","a","继续办理旧账"));
            assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (1,0,1));
            assert_eq!(g.persisted.deferred_mail["<b>"].disposition, child);
        }
    }
}

#[tokio::test]
async fn m2_confirm_retry_cannot_skip_manual_sibling() {
    let items = [(1,"a","","核对旧账"), (2,"b","a","继续办理旧账"), (3,"c","a","算了不用办了，取消旧账")];
    let out = m2_inbox(&items);
    for parent in [DeferredOffline, DeferredTechnical, DeferredQuota] {
        for retry in [DeferredTechnical, DeferredQuota] {
            for manual in [DeferredOffline, LegacyUnverified] {
                let mut g = m2_established();
                for (route, state) in out.emails.iter().zip([parent, retry, manual]) {
                    g.hold(route.source().unwrap(), "<a>", state, "暂留", round_trip).unwrap();
                }
                for _ in 0..2 {
                    assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (0,0,0));
                    assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
                    assert_eq!(g.persisted.deferred_mail["<a>"].disposition, parent);
                    assert_eq!(g.persisted.deferred_mail["<b>"].disposition, retry);
                    assert_eq!(g.persisted.deferred_mail["<c>"].disposition, manual);
                    assert!(g.persisted.mail_notices.iter().any(|n| n.chain_key == "<b>"
                        && n.summary.contains("已暂停自动恢复")));
                }
            }
        }
    }
}

#[tokio::test]
async fn m2_confirm_offline_parent_and_timed_out_answer_resume_once() {
    let items = [(1,"a","","核对旧账"), (2,"b","a","继续办理旧账")];
    let mut g = m2_established();
    assert_eq!(m2_poll(&mut g, m2_inbox(&items[..1]), false, false).await, (0,0,0));
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, true).await, (0,1,2));
    assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredOffline);
    assert_eq!(g.persisted.deferred_mail["<b>"].bound_key, "<a>");
    assert_eq!(g.persisted.deferred_mail["<b>"].disposition, DeferredTechnical);
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (1,0,1));
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (0,0,0));
    assert_eq!(g.persisted.tasks.len(), 1);
    assert_eq!(g.persisted.tasks[0].task_id, "M8-1");
    assert!(g.persisted.deferred_mail.is_empty() && g.persisted.mail_notices.is_empty());
}

#[tokio::test]
async fn m2_confirm_switch_off_before_reply_holds_missing_original() {
    let items = [(1,"a","","核对旧账"), (2,"w","a","算了不用办了，取消旧账")];
    let mut g = m2_established();
    let online = std::cell::Cell::new(true);
    assert_eq!(m2_poll_with_switch(&mut g, m2_inbox(&items), || online.replace(false), false).await, (0,0,1));
    assert!(g.pending_mail.is_empty() && !g.persisted.deferred_mail.contains_key("<a>"));
    assert_eq!(g.persisted.deferred_mail["<w>"].bound_key, "<a>");
    assert_eq!(g.persisted.deferred_mail["<w>"].disposition, DeferredOffline);
    for _ in 0..2 {
        assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (0,0,0));
        assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredTechnical);
        assert_eq!(g.persisted.deferred_mail["<a>"].bound_key, "<a>");
        assert!(g.persisted.mail_notices.iter().any(|n| n.chain_key == "<a>"
            && n.summary.contains("已暂停自动恢复")));
        assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
    }
}

#[tokio::test]
async fn m2_confirm_manual_grandchild_blocks_chain_before_model() {
    let items = [(1,"a","","核对旧账"), (2,"b","a","继续办理旧账"), (3,"c","b","算了不用办了，取消旧账"),
        (4,"go","a","继续办理旧账")];
    let out = m2_inbox(&items);
    for state in [DeferredTechnical, DeferredQuota] {
        for manual in [DeferredOffline, LegacyUnverified] {
            let mut g = m2_established();
            g.hold(out.emails[0].source().unwrap(), "<a>", state, "暂留", round_trip).unwrap();
            g.hold(out.emails[1].source().unwrap(), "<a>", state, "暂留", round_trip).unwrap();
            g.hold(out.emails[2].source().unwrap(), "<b>", manual, "暂留", round_trip).unwrap();
            for len in [3,3,4,4] {
                assert_eq!(m2_poll(&mut g, m2_inbox(&items[..len]), true, false).await, (0,0,0));
                for id in ["<a>", "<b>"] {
                    assert_eq!(g.persisted.deferred_mail[id].disposition, state);
                    assert_eq!(g.persisted.deferred_mail[id].bound_key, "<a>");
                    assert!(g.persisted.mail_notices.iter().any(|n| n.chain_key == id
                        && n.summary.contains("已暂停自动恢复")));
                }
                assert_eq!(g.persisted.deferred_mail["<c>"].disposition, manual);
                assert_eq!(g.persisted.deferred_mail["<c>"].bound_key, "<b>");
                if len == 4 {
                    assert_eq!(g.persisted.deferred_mail["<go>"].bound_key, "<a>");
                    assert!(g.persisted.mail_notices.iter().any(|n| n.chain_key == "<go>"
                        && n.summary.contains("已暂停自动恢复")));
                }
                assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn t515_disabled_conflicting_withdrawal_preserves_takeover() {
    for (subject, body) in [
        ("Re: [HARNESS] T833 DISPATCH", "撤回"),
        ("Re: [HARNESS] T834 DISPATCH", "撤回"),
        ("Re: [HARNESS] T834 DISPATCH", "撤回原稿。。。"),
        ("Re: T834 核验", "撤回待补稿"),
        ("Re: [HARNESS] T834 DISPATCH", "先别跑，原稿作废吧"),
    ] {
        let mut g = initial(&json!({"T833":2,"T834":2}));
        let a = json!({"subject":"[HARNESS] T833 DISPATCH","body":"操作：接手\n接手步骤：2\n返回文件：表.csv"});
        let t = deliver(&mut g, 33, &a, "disabled", "").await;
        assert_eq!(t["pending"], json!([{"File":0}]), "{t}");
        let b = json!({"subject":subject,"body":body,"in_reply_to":"<eval33>"});
        let t = deliver(&mut g, 34, &b, "disabled", "").await;
        no_execution(&t);
        assert_eq!(t["calls"], 0);
        assert_eq!(t["cancel"], false);
        assert_eq!(t["pending"], json!([{"File":0}]), "{t}");
        assert_eq!(g.pending_mail[0].draft.request.task.task_id, "T833");
        assert!(g.persisted.cancelled_email_ids.is_empty() && g.persisted.processed_email_ids.is_empty());
        assert!(g.persisted.tasks.iter().all(|r| r.status == TaskStatus::Paused));
    }
}

#[tokio::test]
async fn t515_disabled_mode_reply_cannot_claim_or_displace_file_answer() {
    for (subject, second, linked) in [
        ("Re: 核验", false, false),
        ("Re: T833 核验", false, false),
        ("Re: 核验", true, false),
        ("Re: [HARNESS] T833 DISPATCH", false, false),
        ("Re: 复核", false, true),
    ] {
        let mut g = SharedInner::default();
        for (uid, id) in [(43, "T833"), (44, "T834")].into_iter().take(if second { 2 } else { 1 }) {
            let a = json!({"subject":"核验","body":format!("模式：单次 GPT\n任务号：{id}\n返回文件：表.csv\n\n核对")});
            no_execution(&deliver(&mut g, uid, &a, "disabled", "").await);
        }
        let mut b = json!({"subject":subject,"body":"模式：单次 GPT\n\n算了，不用核对了，原稿撤回"});
        if linked { b["in_reply_to"] = json!("<eval43>"); }
        let t = deliver(&mut g, 45, &b, "disabled", "").await;
        no_execution(&t);
        assert_eq!(t["calls"], 0);
        assert_eq!(t["cancel"], false);
        assert!(g.persisted.tasks.is_empty() && g.persisted.cancelled_email_ids.is_empty());
        assert!(g.persisted.processed_email_ids.is_empty());
        assert_eq!(g.pending_mail.len(), if second { 2 } else { 1 });
        assert!(g.pending_mail.iter().all(|p| p.draft.pending_slot == Some(Slot::File(0))));
        let c = json!({"subject":"Re: 核验","body":"返回文件：D:\\新.csv","in_reply_to":"<eval43>"});
        let t = deliver(&mut g, 46, &c, "disabled", "").await;
        assert_eq!(t["mail_claim_count"], 1, "{t}");
        assert_eq!(t["execution_plan"]["task_id"], "T833");
        assert_eq!(t["execution_plan"]["description"], "核对");
        assert_eq!(t["files"], json!([r"D:\新.csv"]));
        assert!(!g.persisted.processed_email_ids.contains("<eval45>"));
        assert_eq!(g.pending_mail.len(), usize::from(second));
    }
}

#[tokio::test]
async fn t515_disabled_step_answer_only_fills_the_numbered_hole() {
    let mut g = SharedInner::default();
    let a = json!({"subject":"[HARNESS] T833 DISPATCH",
        "body":"步骤：1. GPT：核对\n2. Unknown：待定\n3. Gemini：复核"});
    let t = deliver(&mut g,1,&a,"disabled","").await;
    assert_eq!(t["pending"],json!([{"StepSlot":1}]));
    for (i,body) in [
        "步骤：3. GPT：重核",
        "步骤：09. GPT：重核",
        "GPT：先停一下，别做了，原稿撤回",
        "步骤：1. GPT：先停一下，别做了，原稿撤回\n2. Gemini：第三步也不用做了",
    ].iter().enumerate() {
        let reply = json!({"subject":"Re: [HARNESS] T833 DISPATCH","in_reply_to":"<eval1>","body":body});
        let t = deliver(&mut g,2+i as u32,&reply,"disabled","").await;
        no_execution(&t);
        assert_eq!(t["pending"],json!([{"StepSlot":1}]),"{t}");
        assert_eq!(t["calls"],0);
        assert_eq!(t["cancel"],false);
    }
    let reply = json!({"subject":"Re: [HARNESS] T833 DISPATCH","in_reply_to":"<eval1>","body":"步骤：2. GPT：重核"});
    let t = deliver(&mut g,6,&reply,"disabled","").await;
    assert_eq!(t["mail_claim_count"],1,"{t}");
    assert_eq!(t["execution_plan"]["steps"][1]["instruction"],"重核");
    assert_eq!(t["execution_plan"]["steps"][2]["instruction"],"复核");
}

#[tokio::test]
async fn t515_disabled_poll_keeps_machine_dispatch_independent() {
    let mut g = m2_established();
    let mut out = m2_inbox(&[
        (1,"plain","","请帮我安排 GPT 做个核对"),
        (2,"goal","","任务：请帮我核对"),
        (3,"loose","","GPT：先停一下，别做了，原稿撤回"),
        (4,"broken","","模式：单次 GPT\n没有空行"),
        (5,"order","","步骤：1. GPT：核对\n3. Gemini：重排"),
        (6,"machine","","步骤：1. GPT：核对单据\n2. Gemini：核实\n返回文件：无"),
        (7,"comment","machine","撤回"),
    ]);
    for route in &mut out.emails {
        if let Route::Incoming(m) = route {
            m.subject = match m.email_id.as_str() {
                "<comment>" => "Re: [HARNESS] T833 DISPATCH",
                _ => "[HARNESS] T833 DISPATCH",
            }.into();
            m.task_id = "T833".into();
        }
    }
    assert_eq!(m2_poll(&mut g,out,false,false).await,(1,0,0));
    assert_eq!(g.persisted.tasks.len(), 1);
    assert_eq!(g.persisted.tasks[0].task_id,"T833");
    assert_eq!(g.persisted.processed_email_ids, HashSet::from(["<machine>".into(),"uid:8:6".into()]));
    assert!(g.persisted.cancelled_email_ids.is_empty());
}

#[tokio::test]
async fn m2_poll_disabled_explicit_answer() {
    let mut g = m2_established();
    let items = [(1,"a","","核对旧账"), (2,"go","a","步骤：1. GPT：核对附件")];
    assert_eq!(m2_poll(&mut g, m2_inbox(&items[..1]), false, false).await, (0,0,0));
    let mut partial = m2_inbox(&items);
    partial.incomplete(3, mail::FetchFailure::MissingBody, "sample");
    assert_eq!(m2_poll(&mut g, partial, false, false).await, (0,0,0));
    assert!(g.persisted.processed_email_ids.is_empty());
    assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredOffline);
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), false, false).await, (1,0,0));
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), false, false).await, (0,0,0));
    assert_eq!(g.persisted.tasks.len(), 1);
    assert_eq!(g.persisted.tasks[0].task_id, "M8-1");
    assert!(g.persisted.mail_notices.is_empty() && g.persisted.deferred_mail.is_empty());
    for id in ["<a>", "<go>", "uid:8:1", "uid:8:2"] {assert!(g.persisted.processed_email_ids.contains(id));}
}

#[tokio::test]
async fn m2_poll_answer_cannot_skip_unresolved_change() {
    for state in [DeferredTechnical, DeferredQuota] {
        let mut g = m2_established();
        let items = [(1,"a","","核对旧账"), (2,"b","a","更改要求"), (3,"go","a","步骤：1. GPT：核账")];
        let out = m2_inbox(&items);
        g.hold(out.emails[0].source().unwrap(), "<a>", DeferredOffline, "关闭", round_trip).unwrap();
        g.hold(out.emails[1].source().unwrap(), "<a>", state, "待核对", round_trip).unwrap();
        assert_eq!(m2_poll(&mut g, out, false, false).await, (0,0,0));
        assert!(g.persisted.processed_email_ids.is_empty() && g.persisted.tasks.is_empty());
        assert_eq!(g.persisted.deferred_mail["<b>"].disposition, state);
    }
}

#[tokio::test]
async fn m2_poll_new_semantic_waits_for_missing_withdrawal() {
    use mail::FetchFailure::*;
    for failure in [FetchError, EmptyFetch, MissingBody, MimeParseError] {
        let mut g = m2_established();
        let mut out = m2_inbox(&[(10,"a","","请核账"), (12,"local","","步骤：1. GPT：汇总")]);
        out.incomplete(11, failure, "sample");
        assert_eq!(m2_poll(&mut g, out, true, false).await, (1,0,0));
        assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredTechnical);
        assert!(g.persisted.processed_email_ids.contains("<local>"));
        assert!(!g.persisted.processed_email_ids.contains("<a>"));
        let out = m2_inbox(&[(10,"a","","请核账"), (11,"withdraw","a","撤回")]);
        assert_eq!(m2_poll(&mut g, out, true, false).await, (0,0,1));
        assert!(g.persisted.cancelled_email_ids.contains("<a>"));
        assert_eq!(g.persisted.tasks.len(), 1);
        assert!(g.persisted.mail_baseline.as_ref().unwrap().incomplete_uids.is_empty());
    }
}

#[tokio::test]
async fn m2_poll_subject_only_withdrawal() {
    for (body, calls) in [("请核账",1), ("步骤：1. GPT：核对附件",0)] {
        let mut g = m2_established();
        let mut out = m2_inbox(&[(1,"a","",body)]);
        let raw = "From: OWNER@example.org\r\nSubject: Re: 核对\r\nMessage-ID: <withdraw>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n撤回";
        mail::PollFilter::default().decode_candidate(8,2,raw.as_bytes(),&mut out).unwrap();
        out.max_uid = 2;
        assert_eq!(m2_poll(&mut g, out, true, false).await, (0,0,calls));
        assert!(g.persisted.tasks.is_empty());
        assert!(g.persisted.cancelled_email_ids.contains("<a>"));
        assert!(g.persisted.cancelled_email_ids.contains("<withdraw>"));
    }
}

#[tokio::test]
async fn m2_poll_timeout_then_alias_recovers_once() {
    let mut g = m2_established();
    let items = [(1,"a","","请核账"),(9,"a","","请核账")];
    let start = std::time::Instant::now();
    assert_eq!(m2_poll(&mut g, m2_inbox(&items[..1]), true, true).await, (0,1,2));
    assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredTechnical);
    assert!(g.persisted.tasks.is_empty() && g.persisted.processed_email_ids.is_empty());
    assert_eq!(g.persisted.mail_notices.len(), 1);
    println!("M2 poll timeout elapsed={:?} calls=2 processed=0 tasks=0 notices=1", start.elapsed());
    assert_eq!(m2_poll(&mut g, m2_inbox(&items), true, false).await, (1,0,1));
    let mut repeat = m2_inbox(&[]);
    let raw = "From: owner@example.org\r\nSubject: 核对\r\nMessage-ID: <a>\r\n\r\n请核账";
    g.filter().decode_candidate(8,10,raw.as_bytes(),&mut repeat).unwrap();
    assert!(repeat.emails.is_empty() && repeat.aliases.len() == 1);
    assert_eq!(m2_poll(&mut g, repeat, true, false).await, (0,0,0));
    assert_eq!(g.persisted.tasks.len(), 1);
    assert!(g.persisted.mail_notices.is_empty());
    for id in ["<a>","uid:8:1","uid:8:9","uid:8:10"] {assert!(g.persisted.processed_email_ids.contains(id));}
}

async fn m2_model(route: Route, prior: Option<&Draft>, output: Value) -> Interpretation {
    MailDispatchCoordinator::interpret(route, prior, &[], "test", SemanticMode::Online, |_,_| {
        let content = output.to_string();
        async move { Ok(SemanticOutput {content, actual_model:None, finish_reason: Some("stop".into())}) }
    }).await
}

#[tokio::test]
async fn m2_timeout_keeps_identity_then_recovers_once() {
    let mut g = SharedInner::default();
    g.begin_poll(&mut m2_inbox(&[]),round_trip).unwrap();
    let mut out = m2_inbox(&[(1,"a","","请核账"),(2,"b","","步骤：1. GPT：汇总")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    assert_eq!(out.emails[0].source().unwrap().email_id,"<b>");
    let mut calls = 0;
    let mut run = async |route: Route| {
        MailDispatchCoordinator::interpret(route,None,&[],"test",SemanticMode::Online,|_,_| {
            calls+=1;
            semantic_router::timed_call(std::time::Duration::from_millis(20), std::future::pending())
        }).await
    };
    let explicit = run(out.emails[0].clone()).await;
    assert!(matches!(explicit.outcome, Outcome::Work(ref d) if d.pending_slot.is_none()));
    let source = out.emails[1].source().unwrap().clone();
    let start = std::time::Instant::now();
    let result = run(out.emails[1].clone()).await;
    assert_eq!(calls,2);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(accept(&mut g,source,None,result,root,round_trip).is_err());
    assert_eq!(g.persisted.deferred_mail["<a>"].disposition, DeferredTechnical);
    assert_eq!(g.persisted.mail_notices.len(),1);
    assert!(g.persisted.processed_email_ids.is_empty() && g.persisted.tasks.is_empty());
    println!("M2 timeout elapsed={:?} calls={calls} processed=0 notices=1 tasks=0 state=DeferredTechnical",start.elapsed());

    let mut g = reboot(&g);
    let mut changed = m2_inbox(&[(1,"a","","正文变更")]);
    g.begin_poll(&mut changed,round_trip).unwrap();
    assert!(changed.emails.is_empty() && !changed.warnings.is_empty());
    let mut out = m2_inbox(&[(1,"a","","请核账"),(9,"a","","请核账")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    let a = out.emails.pop().unwrap();
    let source = a.source().unwrap().clone();
    for (mode,complete,paused) in [(SemanticMode::Disabled,true,false),(SemanticMode::Online,false,false),(SemanticMode::Online,true,true)] {
        assert!(!g.poll_ready(&source,mode,complete,paused));
    }
    assert!(g.poll_ready(&source,SemanticMode::Online,true,false));
    let mut result = m2_model(a,None,json!({"intent_note":"办理","action":"dispatch","task":"核账","execution_mode":"单次 GPT"})).await;
    let staged = g.provisional(&source,None,&mut result,false,round_trip).unwrap().unwrap();
    assert!(g.confirm(&staged,true,true));
    assert!(matches!(accept(&mut g,source.clone(),None,result,root,round_trip), Ok(Acceptance::Reserved(_))));
    assert!(!g.poll_ready(&source,SemanticMode::Online,true,false));
    assert_eq!(g.persisted.tasks.len(),1);
    assert!(g.persisted.deferred_mail.is_empty() && g.persisted.mail_notices.is_empty());
    for id in ["<a>","uid:8:1","uid:8:9"] {assert!(g.persisted.processed_email_ids.contains(id));}
    println!("M2 recovered reservations=1 duplicate=0 aliases=2 notices=0");
}

#[tokio::test]
async fn m2_legacy_offline_quota_and_explicit_continuation() {
    let mut g = SharedInner::default();
    let mut out = m2_inbox(&[(1,"old","","核对旧稿")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    assert!(g.prepare_incoming(&out.emails[0],SemanticMode::Online,true,false,None,round_trip).unwrap().is_none());
    let mut out = m2_inbox(&[(8,"old","","核对旧稿"),(9,"off","","请核账"),(10,"quota","","请汇总")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    for (i,mode,reason,state) in [(0,SemanticMode::Online,None,LegacyUnverified),
        (1,SemanticMode::Disabled,None,DeferredOffline),(2,SemanticMode::Online,Some("配额耗尽"),DeferredQuota)] {
        assert!(g.prepare_incoming(&out.emails[i],mode,true,false,reason,round_trip).unwrap().is_none());
        assert_eq!(g.persisted.deferred_mail[&out.emails[i].source().unwrap().email_id].disposition,state);
    }
    assert_eq!(g.persisted.mail_notices.len(),3);
    for cold in [false,true] {
        if cold {g=reboot(&g);}
        g.begin_poll(&mut out,round_trip).unwrap();
        for (i,r) in out.emails.iter().enumerate() {
            assert_eq!(g.prepare_incoming(r,SemanticMode::Online,true,false,None,round_trip).unwrap().is_some(),i==2);
        }
        assert!(g.persisted.tasks.is_empty());
    }
    let reply = m2_inbox(&[(11,"go","off","按原信继续办理")]).emails.pop().unwrap();
    let prior = g.prepare_incoming(&reply,SemanticMode::Online,true,false,None,round_trip).unwrap().unwrap().unwrap();
    let mut result = m2_model(reply.clone(),Some(&prior),json!({"intent_note":"办理","action":"dispatch",
        "prior_draft":"answer","task":"核账","execution_mode":"单次 GPT"})).await;
    let source = reply.source().unwrap();
    let item = g.provisional(source,Some(&prior),&mut result,false,round_trip).unwrap().unwrap();
    assert!(g.confirm(&item,true,true));
    assert!(matches!(accept(&mut g,source.clone(),Some(&prior),result,Path::new(env!("CARGO_MANIFEST_DIR")),round_trip),Ok(Acceptance::Reserved(_))));
    assert!(g.persisted.processed_email_ids.contains("<off>") && g.persisted.processed_email_ids.contains("<go>"));
    assert_eq!(g.persisted.deferred_mail.len(),2);
    assert_eq!(g.persisted.tasks.len(),1);
    assert!(!g.poll_ready(source,SemanticMode::Online,true,false));
}

#[tokio::test]
async fn m2_incomplete_poll_then_withdrawal_never_reserves_original() {
    use mail::FetchFailure::*;
    for failure in [FetchError,EmptyFetch,MissingBody,MimeParseError] {
        let mut g = SharedInner::default();
        g.begin_poll(&mut m2_inbox(&[]),round_trip).unwrap();
        let mut out = m2_inbox(&[(1,"a","","请检查")]);
        let m = out.emails[0].source().unwrap().clone();
        g.hold(&m,"<a>",DeferredTechnical,"超时",round_trip).unwrap();
        out.incomplete(2,failure,"sample");
        g.begin_poll(&mut out,round_trip).unwrap();
        assert_eq!(g.persisted.mail_baseline.as_ref().unwrap().incomplete_uids,[2]);
        assert!(!g.poll_ready(&m,SemanticMode::Online,false,false));
        assert!(g.persisted.processed_email_ids.is_empty());
        let mut out = m2_inbox(&[(1,"a","","请检查"),(2,"cancel","a","撤回")]);
        g.begin_poll(&mut out,round_trip).unwrap();
        let mut result = m2_model(out.emails[0].clone(),None,json!({"intent_note":"办理","action":"dispatch",
            "task":"检查","execution_mode":"单次 GPT"})).await;
        let item = g.provisional(&m,None,&mut result,true,round_trip).unwrap().unwrap();
        let b = &out.emails[1];
        let prior = g.poll_prior(b.source().unwrap()).unwrap();
        let cancel = MailDispatchCoordinator::local(b.clone(),Some(&prior),&[],SemanticMode::Online);
        assert!(cancel.cancel);
        accept(&mut g,b.source().unwrap().clone(),Some(&prior),cancel,Path::new(env!("CARGO_MANIFEST_DIR")),round_trip).unwrap();
        assert!(!g.confirm(&item,true,true));
        assert!(g.persisted.tasks.is_empty() && g.persisted.cancelled_email_ids.contains("<a>"));
        println!("M2 {failure:?} withdrawal original_starts=0");
    }
}

#[tokio::test]
async fn m2_redelivered_original_precedes_its_withdrawal_and_keeps_both_uids() {
    let mut g = SharedInner::default();
    g.begin_poll(&mut m2_inbox(&[]), round_trip).unwrap();
    let a = m2_inbox(&[(1,"a","","请核账")]).emails.remove(0);
    g.hold(a.source().unwrap(), "<a>", DeferredQuota, "额度耗尽", round_trip).unwrap();
    let mut g = reboot(&g);
    let mut out = m2_inbox(&[(2,"withdraw","a","撤回"), (18,"a","","请核账")]);
    g.begin_poll(&mut out, round_trip).unwrap();
    let source = out.emails[0].source().unwrap();
    assert_eq!(source.email_id, "<a>");
    assert_eq!(source.uid_key, "uid:8:1");
    let mut result = m2_model(out.emails[0].clone(), None, json!({"intent_note":"办理",
        "action":"dispatch","task":"核账","execution_mode":"单次 GPT"})).await;
    let ready = g.provisional(source, None, &mut result, true, round_trip).unwrap().unwrap();
    let b = &out.emails[1];
    let prior = g.prepare_incoming(b, SemanticMode::Online, true, false, None, round_trip)
        .unwrap().unwrap().unwrap();
    let cancel = MailDispatchCoordinator::local(b.clone(), Some(&prior), &[], SemanticMode::Online);
    accept(&mut g, b.source().unwrap().clone(), Some(&prior), cancel,
        Path::new(env!("CARGO_MANIFEST_DIR")), round_trip).unwrap();
    assert!(!g.confirm(&ready, true, true));
    assert!(g.persisted.tasks.is_empty() && g.persisted.deferred_mail.is_empty());
    for id in ["<a>", "uid:8:1", "uid:8:18", "<withdraw>", "uid:8:2"] {
        assert!(g.persisted.cancelled_email_ids.contains(id), "{id}");
    }
    println!("M2 original UID=1, withdrawal UID=2, redelivery UID=18, starts=0");
}

#[tokio::test]
async fn m2_direct_reply_continues_only_the_selected_offline_request() {
    let mut g = SharedInner::default();
    g.begin_poll(&mut m2_inbox(&[]), round_trip).unwrap();
    let mut out = m2_inbox(&[(1,"a","","核对旧账"), (2,"b","a","另核对新账")]);
    g.begin_poll(&mut out, round_trip).unwrap();
    for r in &out.emails {
        assert!(g.prepare_incoming(r, SemanticMode::Disabled, true, false, None, round_trip).unwrap().is_none());
    }
    assert_eq!(g.persisted.deferred_mail.len(),2);
    let mut g = reboot(&g);
    let mut out = m2_inbox(&[(1,"a","","核对旧账"), (8,"b","a","另核对新账"), (9,"c","b","继续办理新账")]);
    g.begin_poll(&mut out, round_trip).unwrap();
    let reply = out.emails.pop().unwrap();
    let source = reply.source().unwrap();
    let old = g.prepare_incoming(&reply, SemanticMode::Online, true, false, None, round_trip)
        .unwrap().unwrap().unwrap();
    assert_eq!(old.source.email_id, "<b>");
    let mut result = m2_model(reply.clone(), Some(&old), json!({"action":"dispatch",
        "intent_note":"办理","prior_draft":"answer","task":"新账","execution_mode":"单次 GPT"})).await;
    let ready = g.provisional(source,Some(&old),&mut result,false,round_trip).unwrap().unwrap();
    assert!(g.confirm(&ready,true,true));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let Ok(Acceptance::Reserved(p)) = accept(&mut g, source.clone(), Some(&old),result,root,round_trip)
        else {panic!("expected one reservation")};
    assert_eq!(p.task.task_id,"M8-2");
    assert_eq!(p.task.email_id,"<b>");
    assert!(g.persisted.deferred_mail.contains_key("<a>"));
    assert_eq!(g.persisted.mail_notices.len(),1);
    for id in ["<b>","uid:8:2","uid:8:8","<c>","uid:8:9"] {
        assert!(g.persisted.processed_email_ids.contains(id));
    }
    assert!(!g.persisted.processed_email_ids.contains("<a>"));
    assert!(!g.poll_ready(source,SemanticMode::Online,true,false));
    println!("M2 direct reply selected B once, A still visible, old and new UIDs settled");
}

#[tokio::test]
async fn m2_completed_parent_absorbs_only_its_own_alias() {
    let mut g = SharedInner::default();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    g.begin_poll(&mut m2_inbox(&[]),round_trip).unwrap();
    let first = m2_inbox(&[(1,"a","","模式：单次 GPT\n\n原账")]).emails.pop().unwrap();
    let dispatch = MailDispatchCoordinator::local(first.clone(),None,&[],SemanticMode::Disabled);
    let source = first.source().unwrap().clone();
    accept(&mut g,source.clone(),None,dispatch,root,round_trip).unwrap();
    g.persisted.tasks[0].status = TaskStatus::Completed;
    g.persisted.tasks[0].paused_state = None;
    let mut out = m2_inbox(&[(2,"b","a","另核对新账")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    assert!(g.prepare_incoming(&out.emails[0],SemanticMode::Disabled,true,false,None,round_trip).unwrap().is_none());
    let mut g = reboot(&g);
    let mut out = m2_inbox(&[(2,"b","a","另核对新账"),(3,"a","","模式：单次 GPT\n\n原账"),(4,"c","b","继续办理新账")]);
    g.begin_poll(&mut out,round_trip).unwrap();
    assert_eq!(out.emails.len(),2);
    assert!(g.persisted.processed_email_ids.contains("uid:8:3"));
    assert_eq!(g.persisted.mail_notices.len(),1);
    let c = &out.emails[1];
    let old = g.poll_prior(c.source().unwrap()).unwrap();
    let mut result = m2_model(c.clone(),Some(&old),json!({"action":"dispatch","intent_note":"办理",
        "prior_draft":"answer","task":"核对新账","execution_mode":"单次 GPT"})).await;
    let item = g.provisional(c.source().unwrap(),Some(&old),&mut result,false,round_trip).unwrap().unwrap();
    assert!(g.confirm(&item,true,true));
    let Ok(Acceptance::Reserved(p)) = accept(&mut g,c.source().unwrap().clone(),Some(&old),result,root,round_trip)
        else {panic!("second batch was not reserved")};
    assert_eq!(p.task.email_id,"<b>");
    assert_eq!(g.persisted.tasks.len(),1);
    assert_eq!(g.persisted.tasks[0].batches.len(),2);
    assert!(g.persisted.mail_notices.is_empty());
    assert!(!g.poll_ready(c.source().unwrap(),SemanticMode::Online,true,false));
    println!("M2 completed A alias absorbed, explicit B continuation reserved batch 2 once");
}

#[tokio::test]
async fn m2_replacement_then_file_answer_never_starts_old_request() {
    let mut g = SharedInner::default();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    g.begin_poll(&mut m2_inbox(&[]),round_trip).unwrap();
    let mut out = m2_inbox(&[(1,"a","","旧账"),(2,"b","a","撤回原稿\n步骤：1. GPT：核账\n返回文件：差额.csv"),
        (3,"c","b",r"返回文件：D:\账\差额.csv")]);
    let first = out.emails[0].source().unwrap().clone();
    g.hold(&first,"<a>",DeferredTechnical,"超时",round_trip).unwrap();
    g.begin_poll(&mut out,round_trip).unwrap();
    let mut a = m2_model(out.emails[0].clone(),None,json!({"intent_note":"办理","action":"dispatch",
        "task":"旧账","execution_mode":"单次 GPT"})).await;
    let ready = g.provisional(&first,None,&mut a,true,round_trip).unwrap().unwrap();
    let b = &out.emails[1];
    let old = g.poll_prior(b.source().unwrap()).unwrap();
    let replacement = m2_model(b.clone(),Some(&old),json!({"intent_note":"办理","action":"dispatch",
        "prior_draft":"cancel","ignored_lines":[1]})).await;
    assert!(replacement.cancel);
    assert!(accept(&mut g,b.source().unwrap().clone(),Some(&old),replacement,root,round_trip).is_err());
    assert!(!g.confirm(&ready,true,true));
    let c = &out.emails[2];
    let prior = g.poll_prior(c.source().unwrap()).unwrap();
    assert_eq!(prior.chain_key,"<b>");
    let correction = MailDispatchCoordinator::local(c.clone(),Some(&prior),&[],SemanticMode::Online);
    let Ok(Acceptance::Reserved(p)) = accept(&mut g,c.source().unwrap().clone(),Some(&prior),
        correction,root,round_trip) else {panic!("replacement was not reserved")};
    assert_eq!(p.task.email_id,"<b>");
    assert_eq!(p.task.steps[0].instruction,"核账");
    assert!(g.persisted.cancelled_email_ids.contains("<a>"));
    assert_eq!(g.persisted.tasks.len(),1);
    assert!(g.persisted.mail_notices.is_empty());
    println!("M2 A cancelled, correction C applied to B, reservations=1");
}

#[test]
fn m2_hold_is_atomic_and_recovery_requires_original_attachment() {
    let mut g = SharedInner::default();
    let mut out = m2_inbox(&[(1,"a","","核账")]);
    let mut m = out.emails[0].source().unwrap().clone();
    m.raw_attachments.push(IncomingEmailAttachment {source_email_id:m.email_id.clone(),
        part_index:0,file_name:"账.csv".into(),mime_type:"text/csv".into(),data:vec![1,2]});
    assert!(g.hold(&m,"<a>",DeferredQuota,"额度耗尽", |_| Err("disk".into())).is_err());
    assert!(g.persisted.mail_notices.is_empty() && g.persisted.deferred_mail.is_empty());
    assert!(g.blocked_mails.is_empty());
    g.hold(&m,"<a>",DeferredQuota,"额度耗尽",round_trip).unwrap();
    let mut g = reboot(&g);
    g.begin_poll(&mut out,round_trip).unwrap();
    assert!(out.emails.is_empty() && !out.warnings.is_empty());
    assert_eq!(g.persisted.mail_notices.len(),1);
    assert!(!g.poll_ready(&m,SemanticMode::Online,true,false));
    out.emails.push(Route::Incoming(m.clone()));
    g.begin_poll(&mut out,round_trip).unwrap();
    assert!(g.poll_ready(&m,SemanticMode::Online,true,false));
    assert!(g.persisted.processed_email_ids.is_empty());
}
