use super::*;
use crate::{
    codex_accounts::tests::Fixture,
    mobile_protocol::{TaskPage, TaskQuery},
    runner::{mobile::Receipt, SharedInner},
};

struct Client {
    service: MobileAccess,
    source: Arc<Mutex<SharedInner>>,
    pool: Fixture,
    phone: Phone,
    record: Vec<u8>,
    device: String,
}

fn login(d: &mut Desk, record: &[u8]) -> Phone {
    d.lost(CH).unwrap();
    let mut p = reconnect(d, record, 2);
    assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 5);
    p
}

impl Client {
    fn new() -> Self {
        let (mut desk, record) = paired();
        let phone = login(&mut desk, &record);
        let device = desk.id.devices[0].device.id.clone();
        let mut hub = Hub::new(Ok(mem()));
        hub.remote = Some(desk);
        let mut state = SharedInner::default();
        state.persisted = tasks::tests::fixture();
        state.persisted.projects[0].path = std::env::temp_dir().to_string_lossy().into();
        state.capabilities = crate::capabilities::default_capabilities();
        let source = Arc::new(Mutex::new(state));
        hub.task_source = Arc::downgrade(&source);
        hub.save = |_| Ok(());
        let pool = Fixture::new();
        pool.accounts(&["synthetic-a", "synthetic-b"]);
        hub.accounts = pool.0.clone();
        hub.model_path = Some(pool.roles());
        Self {
            service: MobileAccess(Arc::new(Mutex::new(hub))),
            source,
            pool,
            phone,
            record,
            device,
        }
    }

    fn desk<T>(&self, f: impl FnOnce(&mut Desk) -> T) -> T {
        f(self.service.0.lock().unwrap().remote.as_mut().unwrap())
    }
    fn permissions(&self, scopes: &[&str]) {
        self.desk(|d| {
            d.id.devices[0].device.permissions =
                scopes.iter().map(|s| s.to_string()).collect()
        });
    }
    fn input(&mut self) -> (ServiceEpoch, Option<Business>, Vec<Vec<u8>>) {
        let mut h = self.service.0.lock().unwrap();
        let epoch = h.epoch;
        let d = h.remote.as_mut().unwrap();
        let bytes = self.phone.drain().unwrap();
        assert!(!bytes.is_empty());
        assert!(!bytes.windows(6).any(|b| b == b"Bearer"));
        let mut wire = &bytes[..];
        while !wire.is_empty() {
            let n = 22 + u32::from_be_bytes(wire[18..22].try_into().unwrap()) as usize;
            d.receive(&mem(), &wire[..n]).unwrap();
            wire = &wire[n..];
        }
        (epoch, d.business.pop_front(), std::mem::take(&mut d.out))
    }
    async fn frames(&mut self, q: &Value) -> Vec<Vec<u8>> {
        self.phone
            .command(7, &serde_json::to_vec(q).unwrap())
            .unwrap();
        let (epoch, call, mut out) = self.input();
        if let Some(call) = call {
            out.extend(call.run(&self.service, epoch).await.unwrap());
        }
        out
    }
    async fn query(&mut self, q: Value) -> Event {
        let mut frames = self.frames(&q).await;
        for _ in 0..4 {
            for f in frames {
                assert!(!f.windows(4).any(|w| w == b"T103"));
                let event = self.phone.feed(&f).unwrap();
                if event.0 != 0 {
                    return event;
                }
            }
            let (epoch, call, out) = self.input();
            frames = out;
            if let Some(call) = call {
                frames.extend(call.run(&self.service, epoch).await.unwrap());
            }
        }
        panic!("no response")
    }
    async fn page(&mut self, q: Value) -> Value {
        let Event(event, b) = self.query(q).await;
        assert_eq!(event, 7, "{}", String::from_utf8_lossy(&b));
        serde_json::from_slice::<TaskPage>(&b).unwrap();
        parse(&b).unwrap()
    }
    async fn denied(&mut self, q: Value, code: &str) {
        let Event(event, b) = self.query(q).await;
        assert_eq!(event, 8);
        assert_eq!(String::from_utf8(b).unwrap(), code);
    }
}

fn workspace_query(cmd:Value)->Value {
    use base64::Engine;
    let data=base64::engine::general_purpose::STANDARD.encode(cmd.to_string());
    json!({"operation":"workspace","key":random_hex::<16>().unwrap(),
        "payload":json!({"offset":0,"data":data}).to_string()})
}

#[tokio::test]
async fn workspace_log_uses_real_remote_channel_and_respects_scopes() {
    use base64::Engine;
    let mut c=Client::new();
    c.permissions(&["view"]);
    let id={
        let mut state=c.source.lock().unwrap();
        state.config.deepseek_api_key="DO_NOT_SEND".into();
        let task=&mut state.persisted.tasks[0];
        task.logs=vec!["步骤完成 DO_NOT_SEND".into()];
        task.batches[0].id.clone()
    };
    c.desk(|d| d.peers.get_mut(&CH).unwrap().access.as_mut().unwrap().expires=now());
    let reply=c.page(workspace_query(json!({"cmd":"task_logs","batch":id}))).await;
    let bytes=base64::engine::general_purpose::STANDARD.decode(reply["data"]["workspace"].as_str().unwrap()).unwrap();
    assert_eq!(parse::<Value>(&bytes).unwrap()["value"],json!(["步骤完成 [已隐藏]"]));
    c.denied(workspace_query(json!({"cmd":"delete_session","sessionId":"s"})),"403:60").await;
    c.denied(workspace_query(json!({"cmd":"save_settings","config":{}})),"403:60").await;
}

async fn workspace_value(c: &mut Client, cmd: Value) -> Value {
    use base64::Engine;
    let reply = c.page(workspace_query(cmd)).await;
    let bytes = base64::engine::general_purpose::STANDARD.decode(reply["data"]["workspace"].as_str().unwrap()).unwrap();
    let result = parse::<Value>(&bytes).unwrap();
    assert!(result.get("error").is_none(), "{result}");
    result["value"].clone()
}

#[tokio::test]
async fn workspace_expiry_view_history_and_dispatch_receipt() {
    let (mut c, rx) = writes();
    c.permissions(&["view"]);
    c.desk(|d| d.peers.get_mut(&CH).unwrap().access.as_mut().unwrap().expires=now());
    let snap = workspace_value(&mut c, json!({"cmd":"get_snapshot"})).await;
    let sid = snap["sessions"][0]["id"].as_str().unwrap();
    assert!(snap["alerts"].is_array());
    let history = workspace_value(&mut c, json!({"cmd":"get_session_messages","sessionId":sid})).await;
    assert!(history.is_array());
    let q = dispatch();
    let command = json!({"cmd":"dispatch","key":q["key"],"payload":q["payload"]});
    c.denied(workspace_query(command.clone()), "403:60").await;
    c.permissions(&["view","tasks"]);
    c.desk(|d| d.peers.get_mut(&CH).unwrap().access.as_mut().unwrap().expires=now());
    let receipt = workspace_value(&mut c, command.clone()).await;
    assert_eq!(receipt["state"], "accepted");
    assert_eq!(workspace_value(&mut c, command).await, receipt);
    assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
}

// Run in the existing Windows restart smoke test, which owns the Wry
// event loop and the test binary's config and state files.
#[cfg(windows)]
pub(crate) async fn workspace_desktop_roundtrip(controller: crate::runner::AppController) {
    use tauri::Manager;
    let (mut c, rx) = writes();
    c.permissions(&["view","tasks","accounts"]);
    c.source = controller.inner.clone();
    let app = controller.app_handle.clone();
    app.manage(controller);
    app.manage(c.service.clone());
    {
        let mut hub = c.service.0.lock().unwrap();
        hub.task_source = Arc::downgrade(&c.source);
        hub.desktop = Some(app);
        hub.save = crate::config::save_state;
    }
    let initial = workspace_value(&mut c, json!({"cmd":"get_snapshot"})).await;
    assert_eq!(initial["config"]["gmail_app_password"], "••••••••");
    workspace_value(&mut c, json!({"cmd":"save_settings","fields":["poll_interval_secs"],
        "config":{"poll_interval_secs":47}})).await;
    let cfg = crate::config::load_config();
    assert_eq!(cfg.poll_interval_secs, 47);
    assert_eq!(cfg.gmail_app_password, "unused");
    let models = workspace_value(&mut c, json!({"cmd":"get_model_settings","refresh":false})).await;
    assert!(models["capabilities"].is_array());
    assert!(models["capabilities"].as_array().unwrap().iter().all(|cap| cap["agent"] != "DeepSeek"));
    assert!(models["selections"].get("DeepSeek").is_none());
    let status = workspace_value(&mut c, json!({"cmd":"mobile_access","command":{"action":"status"}})).await;
    assert!(status["can_manage"].is_boolean());
    let snap = workspace_value(&mut c, json!({"cmd":"add_project","path":std::env::temp_dir(),"name":"项目"})).await;
    let project = &snap["projects"][0]["id"];
    workspace_value(&mut c, json!({"cmd":"rename_project","projectId":project,"name":"改名"})).await;
    assert_eq!(crate::config::load_state().projects[0].name, "改名");
    workspace_value(&mut c, json!({"cmd":"delete_project","projectId":project})).await;
    assert!(crate::config::load_state().projects.is_empty());

    let q = dispatch();
    let mut body: Value = serde_json::from_str(q["payload"].as_str().unwrap()).unwrap();
    body["project"] = json!("");
    body["attachments"] = json!([{"file_name":"input.txt","mime_type":"text/plain","data_base64":"YWJj"}]);
    let command = json!({"cmd":"dispatch","key":q["key"],"payload":body.to_string()});
    let response = workspace_value(&mut c, command).await;
    assert_eq!(response["state"], "accepted", "{response}");
    assert!(rx.try_recv().is_ok());
    let db = crate::config::load_state();
    let task = &db.tasks[0].paused_state.as_ref().unwrap().task;
    let saved = &task.dispatch_attachments[0].saved_path;
    assert_eq!(std::fs::read(saved).unwrap(), b"abc");
    let page = c.page(workspace_query(json!({"cmd":"open_attachment","filePath":saved}))).await;
    assert_eq!(page["data"]["workspace"], "YWJj");
    assert_eq!(page["data"]["total"], 3);
    // Exercise the large file path with a new access token between pages.
    let large = std::path::Path::new(saved).with_file_name("large.bin");
    std::fs::write(&large, vec![255; 360003]).unwrap();
    let open = workspace_query(json!({"cmd":"open_attachment","filePath":large}));
    c.desk(|d| {
        let route = d.id.devices[0].route_id.clone();
        d.route_rates.insert(route, (Instant::now(), 0, 90));
    });
    let page = c.page(open.clone()).await;
    assert_eq!(page["data"]["more"], true);
    assert_eq!(page["data"]["workspace"].as_str().unwrap().len(), 480000);
    c.desk(|d| d.peers.get_mut(&CH).unwrap().access.as_mut().unwrap().expires=now());
    let tail = c.page(json!({"operation":"workspace","key":open["key"],
        "payload":json!({"offset":360000}).to_string()})).await;
    assert_eq!(tail["data"]["workspace"], "////");
    assert_eq!(tail["data"]["more"], false);
    let messages = workspace_value(&mut c, json!({"cmd":"get_session_messages","sessionId":db.sessions[0].id})).await;
    assert!(!messages.as_array().unwrap().is_empty());
    println!("workspace: Wry settings, models, mobile access, project CRUD, dispatch, file and history OK");
}

fn receipt(key: &str) -> Value {
    json!({"operation":"receipt","key":key})
}

#[tokio::test]
async fn desktop_task_grant_refreshes_on_same_remote_pipe_without_authorizing_prior_writes() {
    let (mut c, rx) = writes();
    c.permissions(&["view"]);
    let request = dispatch();
    c.phone.command(7, &serde_json::to_vec(&request).unwrap()).unwrap();
    let (epoch, call, _) = c.input();
    {
        let mut hub = c.service.0.lock().unwrap();
        assert!(hub.grant_tasks("stale", true).is_err());
        hub.storage = Ok(fail());
        assert!(hub.grant_tasks(&c.device, true).is_err());
        assert_eq!(hub.view()["remote"]["device"]["permissions"], json!(["view"]));
        hub.storage = Ok(mem());
        hub.grant_tasks(&c.device, true).unwrap();
    }
    let reply = call.unwrap().run(&c.service, epoch).await.unwrap();
    let Event(event, data) = c.phone.feed(&reply.concat()).unwrap();
    assert_eq!(event, 8);
    assert_eq!(&data[..], b"403:60");
    assert!(rx.try_recv().is_err());

    c.phone.command(8, &[]).unwrap();
    let (_, _, frames) = c.input();
    let Event(event, data) = c.phone.feed(&frames.concat()).unwrap();
    assert_eq!(event, 5);
    let meta: DesktopMeta = parse(&data).unwrap();
    assert_eq!(meta.permissions, ["view", "tasks"]);
    assert_eq!(meta.receipt_scope, Some(digest(&c.device)));
    assert_eq!(c.page(request).await["data"]["state"], "accepted");
    assert!(rx.try_recv().is_ok());
    c.service.manage(Manage::RemoteChange {
        device: c.device.clone(),
        scope: Some("tasks".into()),
    }).unwrap();
    assert!(c.service.0.lock().unwrap().grant_tasks(&c.device, true).is_err());
}

#[tokio::test]
async fn remote_notification_meta_matches_authorized_detail() {
    let mut c = Client::new();
    c.desk(|desk| desk.task_source = Arc::downgrade(&c.source));
    c.permissions(&["view"]);
    let id = c.source.lock().unwrap().persisted.tasks[0].batches[0].id.clone();
    c.phone.command(8, &[]).unwrap();
    let (_, call, frames) = c.input();
    assert!(call.is_none());
    let Event(event, data) = c.phone.feed(&frames.concat()).unwrap();
    assert_eq!(event, 5);
    let meta: Value = parse(&data).unwrap();
    assert_eq!(meta["alerts"], json!([[id,"completed","0"]]));
    assert!(!meta.to_string().contains("DO_NOT_SEND"));
    let detail = c.page(json!({"id":id})).await;
    assert_eq!(detail["data"]["id"], id);
}

#[tokio::test]
async fn remote_reads_match_local_routes_and_private_receipts() {
    let mut c = Client::new();
    let id = c.source.lock().unwrap().persisted.tasks[0].batches[0]
        .id
        .clone();
    let task = "a".repeat(32);
    let settings = "b".repeat(32);
    let mut r = Receipt::settings("hash".into(), "model".into(), now());
    r.finish("done", "已保存");
    {
        let mut g = c.source.lock().unwrap();
        g.persisted
            .operations
            .insert(format!("{}:{settings}", c.device), r.clone());
        r.settings_at = None;
        r.id = id.clone();
        g.persisted
            .operations
            .insert(format!("{}:{task}", c.device), r);
    }

    // Same synthetic state and device namespace, separate local credentials.
    let mut local = Hub::new(Ok(mem()));
    let mut identity = Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap();
    identity.devices.push(c.desk(|d| d.id.devices[0].device.clone()));
    local.id = Some(identity);
    local.task_source = Arc::downgrade(&c.source);
    local.accounts = c.pool.0.clone();
    local.model_path = c.service.0.lock().unwrap().model_path.clone();
    local.save = |_| Ok(());
    local.enable().unwrap();
    let token = random_hex::<32>().unwrap();
    local.access.push(Access {
        device: c.device.clone(),
        hash: digest(&token),
        expires: now() + 900,
        deadline: Instant::now() + Duration::from_secs(900),
    });
    let lan = MobileAccess(Arc::new(Mutex::new(local)));
    let channel = lan.0.lock().unwrap().channel(lan.clone());
    for (index, query) in [
        json!({"status":"completed","task":"T103"}),
        json!({"id":id}),
        json!({"id":id,"batch":id}),
        json!({"operation":"catalog"}),
        json!({"operation":"overview"}),
        json!({"operation":"accounts"}),
        json!({"operation":"models"}),
        receipt(&task),
        receipt(&settings),
        workspace_query(json!({"cmd":"task_logs","batch":id})),
    ]
    .into_iter()
    .enumerate()
    {
        let (op, params, mut headers, body) = serde_json::from_value::<TaskQuery>(query.clone())
            .unwrap()
            .remote()
            .unwrap();
        headers.authorization = format!("Bearer {token}");
        let req = Request {
            op,
            params,
            headers,
            v: 2,
            seq: index as u64 + 1,
            rid: random_hex::<16>().unwrap(),
            protocol_major: Some(1),
        };
        let reply = channel
            .dispatch(&Message::Req(req).encode(&body).unwrap())
            .await
            .unwrap();
        let (Message::Res(res), data) = Message::decode(reply.bytes().unwrap()).unwrap() else {
            panic!()
        };
        assert_eq!(res.status, 200);
        let page = c.page(query.clone()).await;
        assert_eq!(page["data"], parse::<Value>(data).unwrap());
        assert!(!page.to_string().contains("DO_NOT_SEND"));
        if index < 3 {
            assert_eq!(page["etag"], res.etag.unwrap());
            let mut conditional = query;
            conditional["etag"] = page["etag"].clone();
            assert_eq!(c.page(conditional).await, json!({"unchanged":true}));
        }
    }
    c.denied(receipt(&"c".repeat(32)), "404:60").await;
    c.permissions(&["view"]);
    for q in [
        receipt(&task),
        receipt(&settings),
        json!({"operation":"accounts"}),
        json!({"operation":"models"}),
        json!({"operation":"catalog"}),
    ] {
        c.denied(q, "403:60").await;
    }
    assert!(c.page(json!({})).await["data"]["items"].is_array());
    c.permissions(&["view", "tasks"]);
    c.page(receipt(&task)).await;
    c.page(json!({"operation":"catalog"})).await;
    c.denied(receipt(&settings), "403:60").await;
    for op in ["accounts", "models"] {
        c.denied(json!({"operation":op}), "403:60").await;
    }
    c.permissions(&["view", "accounts"]);
    c.page(receipt(&settings)).await;
    for op in ["accounts", "models"] {
        c.page(json!({"operation":op})).await;
    }
    c.denied(receipt(&task), "403:60").await;
    c.denied(json!({"operation":"catalog"}), "403:60").await;
    c.permissions(&["tasks", "accounts"]);
    c.denied(json!({}), "403:60").await;
}

#[tokio::test]
async fn remote_reads_page_lists_and_unicode_results_with_view_only() {
    let mut c = Client::new();
    c.permissions(&["view"]);
    let id = {
        let mut g = c.source.lock().unwrap();
        let db = &mut g.persisted;
        for n in 0..31 {
            let mut row = db.tasks[0].clone();
            row.task_id = format!("T2{n:02}");
            row.batches[0].id = digest(&row.task_id);
            db.tasks.push(row);
        }
        db.sessions[0].messages[0].content = format!("{}末尾", "甲".repeat(4096));
        db.tasks[0].batches[0].id.clone()
    };
    let mut q = json!({"task":"t2","project":"示例","status":"completed"});
    let first = c.page(q.clone()).await;
    let rows = first["data"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 30);
    q["cursor"] = first["data"]["next"].clone();
    let last = c.page(q).await;
    let items = last["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert!(!rows.contains(&items[0]) && last["data"]["next"].is_null());
    let mut results = json!({"id":id,"batch":id});
    let first = c.page(results.clone()).await;
    assert_eq!(first["data"]["result"]["text"], "甲".repeat(4096));
    results["cursor"] = first["data"]["next"].clone();
    let second = c.page(results.clone()).await;
    assert_eq!(second["data"]["result"]["text"], "末尾");
    results["cursor"] = second["data"]["next"].clone();
    let files = c.page(results).await;
    assert_eq!(files["data"]["files"][0]["name"], "result.md");
    assert!(!files.to_string().contains("DO_NOT_SEND"));
}

#[tokio::test]
async fn remote_token_expiry_and_shared_rate_limit() {
    let mut c = Client::new();
    c.desk(|d| {
        d.peers
            .get_mut(&CH)
            .unwrap()
            .access
            .as_mut()
            .unwrap()
            .expires = now()
    });
    assert_eq!(c.page(json!({})).await["data"]["items"][0]["task"], "T103");
    c.desk(|d| {
        let route = d.id.devices[0].route_id.clone();
        d.route_rates.insert(route, (Instant::now(), 90, 0));
    });
    c.denied(json!({}), "429:60").await;
    let event = c.desk(|d| {
        d.lost(CH).unwrap();
        let mut p = reconnect(d, &c.record, 2);
        p.feed(&pop(d, Kind::Data)).unwrap()
    });
    assert_eq!((event.0, &event.1[..]), (8, &b"429:60"[..]));
}

#[tokio::test]
async fn remote_downgrade_revoke_and_stale_channel_suppress_reads() {
    let mut c = Client::new();
    for scope in [Some("tasks"), Some("accounts"), None] {
        let mut h = c.service.0.lock().unwrap();
        let d = h.remote.as_mut().unwrap();
        let mut next = restart(d);
        let mut phone = login(&mut next, &c.record);
        phone.command(7, b"{}").unwrap();
        let request = phone.drain().unwrap();
        next.receive(&mem(), &request).unwrap();
        let call = next.business.pop_front().unwrap();
        let service = {
            let mut hub = Hub::new(Ok(mem()));
            hub.remote = Some(next);
            hub.task_source = Arc::downgrade(&c.source);
            hub.save = |_| Ok(());
            MobileAccess(Arc::new(Mutex::new(hub)))
        };
        drop(h);
        let epoch = service.0.lock().unwrap().epoch;
        assert!(call.session.device(&service.0.lock().unwrap()).is_some());
        service
            .manage(Manage::RemoteChange {
                device: c.device.clone(),
                scope: scope.map(String::from),
            })
            .unwrap();
        assert!(call.run(&service, epoch).await.unwrap().is_empty());
        let mut hub = service.0.lock().unwrap();
        let desk = hub.remote.as_mut().unwrap();
        ack(desk);
        desk.receive(&mem(), &request).unwrap();
        pop(desk, Kind::Close);
        assert!(desk.business.is_empty());
    }
    c.phone.command(7, b"{}").unwrap();
    let (epoch, call, _) = c.input();
    c.phone = c.desk(|d| login(d, &c.record));
    assert!(call
        .unwrap()
        .run(&c.service, epoch)
        .await
        .unwrap()
        .is_empty());
}

use crate::runner::mobile::{claim_queued, Job};
use std::sync::mpsc;

type Queued = (Job, ServiceEpoch, String);
fn writes() -> (Client, mpsc::Receiver<Queued>) {
    let c = Client::new();
    let (tx, rx) = mpsc::channel();
    {
        let mut hub = c.service.0.lock().unwrap();
        hub.queue = Some(Arc::new(move |job, _, epoch, device| {
            if let Some(job) = job {
                tx.send((job, epoch, device)).unwrap();
            }
        }));
    }
    (c, rx)
}

fn change(op: &str, id: &str, revision: &str, payload: Value) -> Value {
    json!({"operation":op,"key":random_hex::<16>().unwrap(),"id":id,"revision":revision,"payload":payload.to_string()})
}

fn dispatch() -> Value {
    change(
        "dispatch",
        "",
        "",
        json!({
            "project":"p","allowed":["Gpt"],"title":"合成派发","requirements":"检查","files":[],
            "steps":[{"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"检查"}]
        }),
    )
}

impl Client {
    fn claim(&self, (job, epoch, device): &Queued) -> bool {
        claim_queued(&self.service, *epoch, device, &self.source, job, |_| Ok(())).is_some()
    }

    async fn once(&mut self, q: Value, expected: &str) -> Value {
        let key = q["key"].as_str().unwrap();
        let lookup = receipt(key);
        let (required, unrelated) = match q["operation"].as_str().unwrap() {
            "account-change" | "model-change" => ("accounts", "tasks"),
            "dispatch" | "pause" | "resume" | "takeover" | "message" | "interrupt" | "correct" | "approval" => ("tasks", "accounts"),
            _ => panic!("unexpected operation"),
        };
        self.permissions(&["view"]);
        self.denied(q.clone(), "403:60").await;
        self.permissions(&["view", unrelated]);
        self.denied(q.clone(), "403:60").await;
        self.permissions(&["tasks", "accounts"]);
        self.denied(q.clone(), "403:60").await;
        assert!(!self
            .source
            .lock()
            .unwrap()
            .persisted
            .operations
            .contains_key(&format!("{}:{key}", self.device)));
        self.permissions(&["view", required]);
        let lost = self.frames(&q).await;
        assert!(!lost.is_empty());
        drop(lost);
        self.phone = self.desk(|d| login(d, &self.record));
        let saved = self.page(lookup.clone()).await["data"].clone();
        assert_eq!(saved["state"], expected);
        let retry = self.page(q.clone()).await;
        assert_eq!(retry["data"], saved);
        let mut different = q.clone();
        different["payload"] = json!(format!("{} ", q["payload"].as_str().unwrap()));
        let conflict = self.page(different).await;
        assert_eq!(conflict["data"]["state"], "rejected");
        assert!(conflict["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("同一请求键"));
        assert_eq!(self.page(lookup.clone()).await["data"], saved);
        self.permissions(&["view"]);
        self.denied(lookup, "403:60").await;
        self.denied(q, "403:60").await;
        self.permissions(&["view", "tasks", "accounts"]);
        saved
    }
}

#[tokio::test]
async fn remote_dispatch_loss_retry_and_claim_only_once() {
    let (mut c, jobs) = writes();
    let mut q = dispatch();
    let mut payload = q["payload"].as_str().unwrap().to_string();
    payload.push_str(&" ".repeat(65536 - payload.len()));
    q["payload"] = json!(payload);
    let key = q["key"].as_str().unwrap().to_owned();
    let lost = c.frames(&q).await;
    assert!(!lost.is_empty());
    drop(lost);
    c.phone = c.desk(|d| login(d, &c.record));
    assert_eq!(c.page(receipt(&key)).await["data"]["state"], "accepted");
    assert_eq!(c.page(q.clone()).await["data"]["state"], "accepted");
    q["payload"] = json!(format!("{} ", q["payload"].as_str().unwrap()));
    c.denied(q, "413:60").await;
    let job = jobs.try_recv().unwrap();
    assert!(jobs.try_recv().is_err());
    assert!(c.claim(&job));
    assert!(!c.claim(&job));
    assert_eq!(c.page(receipt(&key)).await["data"]["state"], "done");
    let r = c.once(dispatch(), "accepted").await;
    assert!(r["id"].is_string());
    let job = jobs.try_recv().unwrap();
    assert!(jobs.try_recv().is_err());
    c.service
        .manage(Manage::RemoteChange {
            device: c.device.clone(),
            scope: Some("accounts".into()),
        })
        .unwrap();
    assert!(!c.claim(&job));
}

impl Client {
    async fn action(&mut self, id: &str, op: &str) -> Value {
        let r = self.page(json!({"id":id})).await["data"].clone();
        assert!(r["actions"].as_array().unwrap().contains(&json!(op)));
        let mut body = json!({"expected":r["expected"],"batch":id});
        if op == "pause" {
            body["kind"] = r["status"].clone();
        }
        if op == "takeover" {
            body["agent"] = json!("Gpt");
            body["extra"] = json!("合成补充");
        }
        change(op, id, r["revision"].as_str().unwrap(), body)
    }
}

#[tokio::test]
async fn remote_pause_loss_stale_revision_and_old_claim() {
    let (mut c, jobs) = writes();
    let r = c.page(dispatch()).await;
    let id = r["data"]["id"].as_str().unwrap();
    let q = c.action(id, "pause").await;
    let mut stale = q.clone();
    stale["revision"] = json!("f".repeat(64));
    stale["key"] = json!(random_hex::<16>().unwrap());
    let rejected = c.page(stale.clone()).await;
    assert_eq!(rejected["data"]["state"], "rejected");
    assert_eq!(
        c.source.lock().unwrap().persisted.operations
            [&format!("{}:{}", c.device, stale["key"].as_str().unwrap())]
            .code,
        412
    );
    assert_eq!(c.page(stale).await, rejected);
    c.once(q, "done").await;
    assert_eq!(c.page(json!({"id":id})).await["data"]["status"], "paused");
    assert!(!c.claim(&jobs.try_recv().unwrap()));
    assert!(jobs.try_recv().is_err());
}

#[tokio::test]
async fn remote_router_preserves_accepted_conflict_and_precondition_status() {
    // Inspect the router status before the phone turns all three into receipts.
    // Discard the response and reopen the authenticated pipe for each call.
    async fn status(c: &mut Client, q: &Value) -> (u16, Value) {
        c.phone.command(7, &serde_json::to_vec(q).unwrap()).unwrap();
        let (epoch, call, _) = c.input();
        let call = call.unwrap();
        let (status, _, _, body) =
            server::remote_call(&c.service, epoch, call.session, &call.request, &call.body)
                .await
                .unwrap();
        c.phone = c.desk(|d| login(d, &c.record));
        (status.as_u16(), parse(&body).unwrap())
    }

    let (mut c, jobs) = writes();
    let mut q = dispatch();
    let (code, accepted) = status(&mut c, &q).await;
    assert_eq!(code, 202);
    let key = q["key"].as_str().unwrap().to_owned();
    q["payload"] = json!(format!("{} ", q["payload"].as_str().unwrap()));
    assert_eq!(status(&mut c, &q).await.0, 409);
    assert_eq!(
        status(&mut c, &receipt(&key)).await,
        (200, accepted.clone())
    );
    let id = accepted["id"].as_str().unwrap();
    let mut pause = c.action(id, "pause").await;
    pause["revision"] = json!("f".repeat(64));
    let rejected = status(&mut c, &pause).await;
    assert_eq!(rejected.0, 412);
    assert_eq!(status(&mut c, &pause).await, rejected);
    assert!(c.claim(&jobs.try_recv().unwrap()));
    assert!(jobs.try_recv().is_err());
}

async fn continue_once(op: &str) {
    let (mut c, jobs) = writes();
    let r = c.page(dispatch()).await;
    let id = r["data"]["id"].as_str().unwrap();
    let pause = c.action(id, "pause").await;
    assert_eq!(c.page(pause).await["data"]["state"], "done");
    let q = if op == "resume" {
        // A pre-upgrade client can still retry resume by revision, although
        // the serial task detail now offers takeover as its single entry.
        let r = c.page(json!({"id":id})).await["data"].clone();
        let visible = r["actions"].as_array().unwrap();
        assert_eq!(r["mode"], "串行");
        assert!(visible.contains(&json!("takeover")));
        assert!(!visible.contains(&json!("resume")));
        change(op, id, r["revision"].as_str().unwrap(), json!({"expected":r["expected"],"batch":id}))
    } else {
        c.action(id, op).await
    };
    let key = q["key"].as_str().unwrap().to_string();
    c.once(q, "accepted").await;
    let old = jobs.try_recv().unwrap();
    let job = jobs.try_recv().unwrap();
    assert!(jobs.try_recv().is_err());
    assert!(!c.claim(&old));
    assert!(c.claim(&job));
    assert!(!c.claim(&job));
    assert_eq!(c.page(receipt(&key)).await["data"]["state"], "done");
}

#[tokio::test]
async fn remote_resume_loss_retry_and_single_claim() {
    continue_once("resume").await;
}

#[tokio::test]
async fn remote_takeover_loss_retry_and_single_claim() {
    continue_once("takeover").await;
}

#[tokio::test]
async fn remote_account_move_disable_confirm_and_enable_once() {
    let (mut c, _) = writes();
    for body in [
        json!({"delta":1}),
        json!({"delta":-1}),
        json!({"enabled":false}),
        json!({"enabled":false,"confirm_last":true}),
        json!({"enabled":true}),
    ] {
        let pool = c.page(json!({"operation":"accounts"})).await["data"].clone();
        let i = usize::from(body["delta"] == -1 || body["confirm_last"] == true);
        let a = &pool["accounts"][i];
        let id = a["id"].as_str().unwrap();
        let rev = pool["revision"].as_str().unwrap();
        if body["confirm_last"] == true {
            let unsafe_change = change("account-change", id, rev, json!({"enabled":false}));
            assert_eq!(
                c.page(unsafe_change.clone()).await["data"]["state"],
                "rejected"
            );
            assert_eq!(c.page(unsafe_change).await["data"]["state"], "rejected");
            assert_eq!(c.page(json!({"operation":"accounts"})).await["data"], pool);
        }
        let q = change("account-change", id, rev, body.clone());
        let saved = c.once(q, "done").await;
        let after = c.page(json!({"operation":"accounts"})).await["data"].clone();
        assert_ne!(pool["revision"], after["revision"]);
        assert_eq!(saved["order"][0], after["accounts"][0]["id"]);
        if body["delta"].is_number() {
            assert_eq!(after["accounts"][1 - i]["id"], id);
        } else {
            assert_eq!(after["accounts"][i]["enabled"], body["enabled"]);
        }
        let stale = change("account-change", id, rev, body);
        assert_eq!(c.page(stale.clone()).await["data"]["state"], "rejected");
        assert_eq!(c.page(stale).await["data"]["state"], "rejected");
    }
}

#[tokio::test]
async fn remote_save_failure_never_duplicates_accepted_changes() {
    let (mut c, jobs) = writes();
    c.service.0.lock().unwrap().save = |_| Err("synthetic failure".into());
    let dispatch = dispatch();
    for _ in 0..2 {
        assert_eq!(c.page(dispatch.clone()).await["data"]["state"], "rejected");
    }
    assert!(jobs.try_recv().is_err());
    assert!(c.source.lock().unwrap().persisted.operations.is_empty());

    let pool = c.page(json!({"operation":"accounts"})).await;
    let first = pool["data"]["accounts"][0]["id"].as_str().unwrap();
    let rev = pool["data"]["revision"].as_str().unwrap();
    let q = change("account-change", first, rev, json!({"delta":1}));
    assert_eq!(c.page(q.clone()).await["data"]["state"], "rejected");
    assert_eq!(c.page(json!({"operation":"accounts"})).await, pool);

    // Only the initial intent can be saved. A retry must return the same
    // uncertain receipt, without re-entering the account mutation.
    c.service.0.lock().unwrap().save = |state| {
        if state.operations.values().all(|r| r.state == "accepted") {
            Ok(())
        } else {
            Err("synthetic receipt failure".into())
        }
    };
    let lost = c.frames(&q).await;
    assert!(!lost.is_empty());
    drop(lost);
    c.phone = c.desk(|d| login(d, &c.record));
    let saved = c.page(receipt(q["key"].as_str().unwrap())).await;
    assert_eq!(saved["data"]["state"], "uncertain");
    assert_eq!(c.page(q).await, saved);
    let after = c.page(json!({"operation":"accounts"})).await;
    assert_eq!(after["data"]["accounts"][1]["id"], first);
    assert_eq!(c.source.lock().unwrap().persisted.operations.len(), 1);
}

#[tokio::test]
async fn remote_model_save_and_conflict_are_not_replayed() {
    let (mut c, _) = writes();
    let path = c.service.0.lock().unwrap().model_path.clone().unwrap();
    let before = c.page(json!({"operation":"models"})).await["data"].clone();
    let row = before["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["agent"] == "GPT")
        .unwrap();
    let model = &row["choices"][0];
    let effort = model["efforts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| **e != row["effort"])
        .unwrap();
    let body = json!({"model":model["model"],"effort":effort});
    let rev = before["revision"].as_str().unwrap();
    c.once(change("model-change", "GPT", rev, body.clone()), "done")
        .await;
    let after = c.page(json!({"operation":"models"})).await["data"].clone();
    assert_ne!(after["revision"], before["revision"]);
    assert_eq!(
        after["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "GPT")
            .unwrap()["effort"],
        *effort
    );
    let stored = std::fs::read(&path).unwrap();
    let stale = change("model-change", "GPT", rev, body);
    assert_eq!(c.page(stale.clone()).await["data"]["state"], "rejected");
    assert_eq!(c.page(stale).await["data"]["state"], "rejected");
    assert_eq!(std::fs::read(&path).unwrap(), stored);
}

#[tokio::test]
async fn remote_usage_loss_retry_and_limits_are_per_provider() {
    let (mut c, _) = writes();
    for (index, provider) in ["codex", "gemini"].into_iter().enumerate() {
        let body = json!({"provider":provider});
        let q = change("usage-refresh", "", "", body.clone());
        let key = q["key"].as_str().unwrap().to_owned();
        c.permissions(&["view", "tasks"]);
        c.denied(q.clone(), "403:60").await;
        c.permissions(&["accounts"]);
        c.denied(q.clone(), "403:60").await;
        assert_eq!(c.service.0.lock().unwrap().remote_refreshes.len(), index);
        c.permissions(&["view", "accounts"]);
        let lost = c.frames(&q).await;
        assert!(!lost.is_empty());
        drop(lost);
        c.phone = c.desk(|d| login(d, &c.record));
        let saved = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let r = c.page(receipt(&key)).await;
                if r["data"]["state"] != "accepted" {
                    break r;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(saved["data"]["id"], key);
        assert_eq!(saved["data"]["state"], "done");
        assert_eq!(c.page(q.clone()).await, saved);
        c.denied(change("usage-refresh", "", "", body), "429:15")
            .await;
        c.permissions(&["view"]);
        c.denied(q, "403:60").await;
        c.denied(receipt(&key), "403:60").await;
    }
    assert_eq!(
        c.service.0.lock().unwrap().remote_refreshes,
        ["usage:codex", "usage:gemini"]
    );
}

#[tokio::test]
async fn remote_expired_writes_and_unlink_do_not_retry() {
    let (mut c, jobs) = writes();
    c.desk(|d| {
        d.peers
            .get_mut(&CH)
            .unwrap()
            .access
            .as_mut()
            .unwrap()
            .expires = now()
    });
    c.denied(dispatch(), "401:60").await;
    assert!(c.phone.drain().unwrap().is_empty() && jobs.try_recv().is_err());
    assert!(c.source.lock().unwrap().persisted.operations.is_empty());
    c.phone.command(9, b"").unwrap();
    let (_, call, mut out) = c.input();
    assert!(call.is_none());
    assert!(matches!(c.phone.feed(&out.remove(0)), Err("unauthorized")));
    assert!(c.phone.drain().unwrap().is_empty());
    c.phone = c.desk(|d| login(d, &c.record));
    c.phone.command(9, b"").unwrap();
    let request = c.phone.drain().unwrap();
    c.desk(|d| {
        d.receive(&mem(), &request).unwrap();
        let lost = pop(d, Kind::Data);
        let empty = HashSet::new();
        assert!(!d.can_send(&lost, &empty));
        assert!(d.can_send(&lost, &d.unlink_replies));
        assert!(d.id.devices.is_empty() && d.peers.is_empty());
        ack(d);
        d.receive(&mem(), &request).unwrap();
        pop(d, Kind::Close);
        assert!(d.out.is_empty() && d.id.devices.is_empty());
    });
}

#[test]
fn remote_identity_limits_and_unsent_reply_after_revocation() {
    let mut c = Client::new();
    for op in [Op::Token, Op::Meta, Op::Unlink] {
        c.desk(|d| {
            let hash = d.peers[&CH].access.as_ref().unwrap().hash.clone();
            let req = Request {
                op,
                params: Default::default(),
                headers: Default::default(),
                v: 2,
                seq: 1,
                rid: random_hex::<16>().unwrap(),
                protocol_major: Some(1),
            };
            d.identity(&mem(), CH, req, &[b' '; 2049]).unwrap();
            d.flush(CH).unwrap();
            pop(d, Kind::Data);
            assert_eq!(d.peers[&CH].access.as_ref().unwrap().hash, hash);
            assert!(!d.id.devices.is_empty() && d.business.is_empty());
        });
    }
    c.phone = c.desk(|d| login(d, &c.record));
    c.phone.command(8, b"").unwrap();
    let (_, _, mut out) = c.input();
    let meta = out.remove(0);
    let empty = HashSet::new();
    assert!(c.desk(|d| d.can_send(&meta, &empty)));
    c.service
        .manage(Manage::RemoteChange {
            device: c.device.clone(),
            scope: None,
        })
        .unwrap();
    assert!(!c.desk(|d| d.can_send(&meta, &empty)));
}

#[tokio::test]
async fn remote_revoke_retire_and_disable_invalidate_pending_writes_and_claims() {
    for scope in [Some("tasks"), Some("accounts"), None, Some("disable")] {
        let (mut c, jobs) = writes();
        c.page(dispatch()).await;
        let job = jobs.try_recv().unwrap();
        c.phone
            .command(7, dispatch().to_string().as_bytes())
            .unwrap();
        let (epoch, call, _) = c.input();
        let cmd = if scope == Some("disable") {
            Manage::RemoteDisable
        } else {
            Manage::RemoteChange {
                device: c.device.clone(),
                scope: scope.map(String::from),
            }
        };
        c.service.manage(cmd).unwrap();
        assert!(call
            .unwrap()
            .run(&c.service, epoch)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(c.source.lock().unwrap().persisted.operations.len(), 1);
        assert!(jobs.try_recv().is_err());
        assert!(!c.claim(&job));
    }
}

#[tokio::test]
async fn remote_receipt_lookup_is_scoped_to_the_original_device() {
    let (mut c, jobs) = writes();
    let q = dispatch();
    let key = q["key"].as_str().unwrap();
    c.page(q.clone()).await;
    assert!(jobs.try_recv().is_ok());
    let (mut desk, record) = paired();
    assert_ne!(desk.id.devices[0].device.id, c.device);
    c.phone = login(&mut desk, &record);
    c.service.0.lock().unwrap().remote = Some(desk);
    c.denied(receipt(key), "404:60").await;
}

#[tokio::test]
async fn remote_desktop_redial_preserves_accepted_work_until_disable() {
    let (mut c, jobs) = writes();
    let redial = |c: &mut Client| {
        let mut hub = c.service.0.lock().unwrap();
        let desk = hub.remote.as_mut().unwrap();
        let previous = desk.id.generation;
        desk.disconnect();
        // Exercise production generation, signing and registration, without
        // actually dialing the synthetic relay URL.
        let (_, generation) = hub.prepare_remote().unwrap();
        assert_eq!(generation, previous + 1);
        let desk = hub.remote.as_mut().unwrap();
        desk.register(After::Ready).unwrap();
        ack(desk);
        c.phone = login(desk, &c.record);
        hub.epoch
    };
    let initial = redial(&mut c);
    let q = dispatch();
    let key = q["key"].as_str().unwrap();
    c.page(q.clone()).await;
    let job = jobs.try_recv().unwrap();
    assert!(redial(&mut c) == initial);
    assert_eq!(c.page(receipt(key)).await["data"]["state"], "accepted");
    assert!(c.claim(&job));
    assert!(!c.claim(&job));
    c.page(dispatch()).await;
    let job = jobs.try_recv().unwrap();
    c.service.manage(Manage::RemoteDisable).unwrap();
    assert!(c.service.0.lock().unwrap().epoch != initial);
    assert!(!c.claim(&job));
}

#[test]
fn remote_version_denial_stops_before_business_and_preserves_binding() {
    let (mut d, record) = paired();
    for phase in [Op::Token, Op::Meta, Op::Unlink] {
        d.lost(CH).unwrap();
        let b = d.id.devices[0].clone();
        let mut p = Phone::new(if phase == Op::Unlink { 3 } else { 2 }, &record).unwrap();
        connect(&mut d, &mut p, &b.route_id, b.device.expires);
        if phase != Op::Token {
            d.receive(&mem(), &p.drain().unwrap()).unwrap();
            assert_eq!(p.feed(&pop(&mut d, Kind::Data)).unwrap().0, 0);
        }
        let (mut r, body) = handshake_request(&mut d, &mut p, phase);
        if phase == Op::Unlink {
            assert_eq!(body.as_slice(), b"null");
        }
        r.protocol_major = Some(PROTOCOL_MAJOR + 1);
        d.identity(&mem(), CH, r, &body).unwrap();
        d.flush(CH).unwrap();
        assert!(matches!(
            p.feed(&pop(&mut d, Kind::Data)),
            Err("incompatible")
        ));
        assert!(p.drain().unwrap().is_empty() && d.business.is_empty());
        assert_eq!(d.id.devices[0].device.id, b.device.id);
    }

    // A previously authenticated channel must not bypass the major check.
    let mut p = login(&mut d, &record);
    for (op, query) in [(Op::Tasks, json!({})), (Op::Dispatch, dispatch())] {
        p.command(7, &serde_json::to_vec(&query).unwrap()).unwrap();
        let (mut req, body) = handshake_request(&mut d, &mut p, op);
        req.protocol_major = Some(PROTOCOL_MAJOR + 1);
        d.identity(&mem(), CH, req, &body).unwrap();
        d.flush(CH).unwrap();
        let Event(8, error) = p.feed(&pop(&mut d, Kind::Data)).unwrap() else {
            panic!("incompatible business request was not rejected")
        };
        assert_eq!(error, b"426:60");
        assert!(p.drain().unwrap().is_empty() && d.business.is_empty());
        assert!(!d.id.devices.is_empty());
    }
}

#[tokio::test]
async fn linked_overview_is_read_only_and_preserves_four_accounts() {
    let mut c = Client::new();
    c.pool.accounts(&["a1","a2","a3","a4"]);
    c.pool.usage("a1",24.0,63.0);
    c.permissions(&["view"]);
    let data = c.page(json!({"operation":"overview"})).await["data"].clone();
    assert_eq!(data["accounts"].as_array().unwrap().len(),4);
    assert_eq!(data["settings"]["sessions"],1);
    let w=&data["accounts"][0]["usage"]["windows"];
    assert_eq!(w[0]["used"],24.0);
    assert_eq!(w[1]["used"],63.0);
    assert!(data["candidate"].is_string());
    assert!(!data.to_string().contains("gmail_account"));
    c.denied(json!({"operation":"accounts"}),"403:60").await;
    c.denied(json!({"operation":"models"}),"403:60").await;
}

#[tokio::test]
async fn linked_parallel_dispatch_progress_message_approval_and_interrupt() {
    linked_task_actions(&["interrupt", "correct", "message", "approval", "pause"], false).await;
}

#[tokio::test]
async fn legacy_meta_keeps_dispatch_tasks_interrupt_followups_and_overview() {
    linked_task_actions(&["interrupt", "correct", "message"], true).await;
}

async fn linked_task_actions(operations: &[&str], legacy: bool) {
    use crate::{agent::StepCancelToken,runner::ActiveCancelEntry};
    for &op in operations {
        let (mut c,jobs)=writes();
        if legacy {
            // Reconnect with the v1.0 META body. The three old feature names
            // describe whole groups of operations, not a per-operation allowlist.
            c.permissions(&["view", "tasks"]);
            c.phone = c.desk(|d| {
                d.lost(CH).unwrap();
                let mut p = reconnect(d, &c.record, 2);
                assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
                let (req, _) = handshake_request(d, &mut p, Op::Meta);
                d.identity(&mem(), CH, req, b"null").unwrap();
                d.flush(CH).unwrap();
                let Event(5, data) = p.feed(&pop(d, Kind::Data)).unwrap() else {
                    panic!("legacy META was refused")
                };
                let meta: Value = parse(&data).unwrap();
                assert!(meta.get("protocol_minor").is_none());
                assert_eq!(meta["features"], json!(["tasks", "task_control", "accounts"]));
                assert_eq!(meta["permissions"], json!(["view", "tasks"]));
                p
            });
            let quota = c.page(json!({"operation":"overview"})).await;
            assert_eq!(quota["data"]["accounts"].as_array().unwrap().len(), 2);
            assert!(c.page(json!({})).await["data"]["items"].is_array());
        }
        let mut q=dispatch();
        let mut req:Value=serde_json::from_str(q["payload"].as_str().unwrap()).unwrap();
        req["mode"]=json!("Parallel");
        let line=req["steps"][0].clone();
        req["steps"]=json!([line,line]);
        q["payload"]=json!(req.to_string());
        let id=c.page(q).await["data"]["id"].as_str().unwrap().to_owned();
        assert!(c.claim(&jobs.try_recv().unwrap()));
        let cancel=StepCancelToken::new();
        let unrelated=StepCancelToken::new();
        let (tx,rx)=tokio::sync::oneshot::channel();
        let sid;
        {
            let mut g=c.source.lock().unwrap();
            let r=&g.persisted.tasks[0];
            assert_eq!(r.mode,crate::models::ExecutionMode::Parallel);
            sid=r.session_id.clone().unwrap();
            let tid=r.task_id.clone();
            g.live_runs.push(serde_json::from_value(json!({
                "run_id":"run1","task_id":tid,"session_id":sid,"step_index":1,"agent":"Gpt",
                "model":"model-a","effort":"high","label":"private","elapsed_secs":12,
                "events":[{"id":"e","kind":"Command","title":"执行测试 token: private","timestamp":"12:34","status":"Running"}],
                "pending_approval":{"request_id":"req","run_id":"run1","session_id":sid,"agent":"Gpt",
                    "tool_name":"build","summary":"运行构建","detail":"cargo build"}
            })).unwrap());
            g.pending_approvals.insert("req".into(),tx);
            let entry=ActiveCancelEntry{run_key:"run1".into(),task_id:tid,step_index:1,
                agent_label:"GPT".into(),token:cancel.clone()};
            let other=ActiveCancelEntry{run_key:"run2".into(),task_id:"unrelated".into(),token:unrelated.clone(),..entry.clone()};
            g.active_cancels.insert(sid.clone(),vec![entry,other]);
        }
        c.permissions(&["view"]);
        let read=c.page(json!({"id":id})).await;
        assert!(read["data"]["approvals"].is_null());
        assert!(!read.to_string().contains("private"));
        c.permissions(&["view","tasks"]);
        let detail=c.page(json!({"id":id})).await["data"].clone();
        assert_eq!(detail["mode"],"并发");
        assert_eq!(detail["runs"][0]["model"],"model-a");
        assert_eq!(detail["runs"][0]["effort"],"high");
        assert_eq!(detail["runs"][0]["seconds"],12);
        assert!(detail["runs"][0]["events"][0]["title"].as_str().unwrap().contains("执行测试"));
        assert!(detail["actions"].as_array().unwrap().contains(&json!(op)));
        let rev=detail["revision"].as_str().unwrap();
        let mut body=json!({"expected":detail["expected"],"batch":id,"kind":detail["live_key"]});
        if op=="pause" {body["kind"]=json!("running");}
        if op=="approval" {
            body["kind"]=json!("deny");
            body["extra"]=detail["approvals"][0]["key"].clone();
        }
        if matches!(op,"message"|"correct"){
            for field in ["agent","model","effort"] {body[field]=line[field].clone()}
            body["extra"]=json!("改用第二套方案");
        }
        if matches!(op,"interrupt"|"correct"){
            let mut stale=body.clone();
            stale["kind"]=json!("replaced");
            assert_eq!(c.page(change(op,&id,rev,stale)).await["data"]["state"],"rejected");
            assert!(!cancel.is_cancelled());
        }
        let follow=matches!(op,"message"|"correct");
        let saved=c.once(change(op,&id,rev,body),if follow{"accepted"}else{"done"}).await;
        assert_eq!(cancel.is_cancelled(),matches!(op,"interrupt"|"correct"|"pause"));
        assert!(!unrelated.is_cancelled());
        if op=="approval" {assert!(!rx.await.unwrap())}
        if follow {
            let g=c.source.lock().unwrap();
            assert_eq!(g.persisted.tasks[0].session_id.as_ref(),Some(&sid));
            assert_eq!(g.persisted.tasks[0].batches[0].id,saved["id"]);
            assert_eq!(g.persisted.tasks[0].paused_state.as_ref().unwrap().task.steps[0].instruction,"改用第二套方案");
            assert!(jobs.try_recv().is_ok());
        }
        assert!(jobs.try_recv().is_err());
    }
}

#[tokio::test]
async fn linked_files_are_bound_to_the_batch_and_offset() {
    let mut c=Client::new();
    let path=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let bytes=std::fs::read(&path).unwrap();
    let id={
        let mut g=c.source.lock().unwrap();
        let batch=&mut g.persisted.tasks[0].batches[0];
        batch.set_files(vec![("Cargo.toml".into(),bytes.len() as u64)]);
        batch.remember_files(std::iter::once(path.display().to_string()));
        batch.id.clone()
    };
    let page=c.page(json!({"id":id,"batch":id,"cursor":"1"})).await;
    let key=page["data"]["files"][0]["key"].as_str().unwrap();
    assert!(!page.to_string().contains("src-tauri"));
    let q=json!({"operation":"file","id":id,"key":key,"cursor":"4"});
    let content=c.page(q.clone()).await;
    use base64::Engine;
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(content["data"]["chunk"].as_str().unwrap()).unwrap(),bytes[4..]);
    for field in ["id","key","cursor"]{
        let mut invalid=q.clone();
        invalid[field]=if field=="cursor"{json!("999999999")}else{json!("0".repeat(64))};
        c.denied(invalid,"404:60").await;
    }
}

fn second_phone(c: &Client) -> (Phone, String) {
    const CH_B: Channel = [92; 16];
    // Pair a second phone (emulator) while the first phone (real device) remains connected on CH.
    c.desk(|d| {
        let s = scan(d);
        let mut p = Phone::new(0, &serde_json::to_vec(&s).unwrap()).unwrap();
        let route = d.scan.as_ref().unwrap().route.clone();
        let open_frame = frame(
            Kind::Open,
            CH_B,
            &serde_json::to_vec(&json!({
                "generation": d.id.generation,
                "route_id": route,
                "expires": d.scan.as_ref().unwrap().ticket.expires
            }))
            .unwrap(),
        )
        .unwrap();
        d.receive(&mem(), &open_frame).unwrap();
        assert_eq!(p.feed(&frame(Kind::Ready, CH_B, b"{}").unwrap()).unwrap().0, 1);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 2);
        let check = d.scan.as_ref().unwrap().pending.as_ref().unwrap();
        let (req, code) = (check.request.clone(), check.code.clone());
        d.decide(&mem(), &req, &code, true, true, false).unwrap();
        ack(d);
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 3);
        p.saved().unwrap();
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        ack(d);
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 4);
        p.saved().unwrap();
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 5);
        let id_b = d.id.devices[1].device.id.clone();
        (p, id_b)
    })
}

#[tokio::test]
async fn remote_tasks_and_workspace_use_one_budget_per_route_and_isolate_bad_responses() {
    let mut c = Client::new();
    let (mut phone_b, _) = second_phone(&c);
    let batch = c.source.lock().unwrap().persisted.tasks[0].batches[0].id.clone();
    let workspace = workspace_query(json!({"cmd":"task_logs","batch":batch}));
    // Start a fresh minute after pairing, then exhaust both budgets through TLS and Axum.
    c.desk(|d| d.route_rates.clear());
    for (q, limit) in [(json!({}), 90), (workspace, 600)] {
        for _ in 0..limit {
            c.page(q.clone()).await;
        }
        c.denied(q.clone(), "429:60").await;
        std::mem::swap(&mut c.phone, &mut phone_b);
        c.page(q).await;
        std::mem::swap(&mut c.phone, &mut phone_b);
    }

    let generation = c.desk(|d| {
        d.route_rates.clear();
        d.id.generation
    });
    c.phone.command(7, b"{}").unwrap();
    let (epoch, call, mut frames) = c.input();
    let mut call = call.unwrap();
    // Inject a response encoder failure after accepting a valid request.
    call.request.rid.clear();
    assert!(call.append_reply(&c.service, epoch, generation, &mut frames).await.unwrap().is_none());
    assert_eq!(frames, vec![frame(Kind::Close, CH, b"{}").unwrap()]);
    c.desk(|d| assert!(d.connected && !d.peers.contains_key(&CH)));
    c.phone = phone_b;
    c.page(json!({})).await;
}

#[tokio::test]
async fn remote_multi_device_concurrent_business_and_isolated_revocation() {
    let (mut c, jobs) = writes();
    let (mut phone_b, id_b) = second_phone(&c);

    // Helper to execute one command on phone B.
    let run_b = |phone_b: &mut Phone, service: &MobileAccess, q: &Value| {
        phone_b.command(7, &serde_json::to_vec(q).unwrap()).unwrap();
        let bytes = phone_b.drain().unwrap();
        let mut h = service.0.lock().unwrap();
        let epoch = h.epoch;
        let d = h.remote.as_mut().unwrap();
        let mut wire = &bytes[..];
        while !wire.is_empty() {
            let n = 22 + u32::from_be_bytes(wire[18..22].try_into().unwrap()) as usize;
            d.receive(&mem(), &wire[..n]).unwrap();
            wire = &wire[n..];
        }
        (epoch, d.business.pop_front())
    };

    // Device A dispatches job A; Device B dispatches job B concurrently on the same desktop.
    let qa = dispatch();
    let key_a = qa["key"].as_str().unwrap().to_string();
    assert_eq!(c.page(qa).await["data"]["state"], "accepted");
    let job_a = jobs.try_recv().unwrap();

    let qb = dispatch();
    let key_b = qb["key"].as_str().unwrap().to_string();
    let (epoch_b, call_b) = run_b(&mut phone_b, &c.service, &qb);
    let reply_b = call_b.unwrap().run(&c.service, epoch_b).await.unwrap();
    let Event(7, page_b_bytes) = phone_b.feed(&reply_b.concat()).unwrap() else { panic!() };
    assert_eq!(parse::<Value>(&page_b_bytes).unwrap()["data"]["state"], "accepted");
    let job_b = jobs.try_recv().unwrap();

    // Receipt isolation: Device A cannot view Device B's receipt and vice versa.
    c.denied(receipt(&key_b), "404:60").await;
    let (epoch_b, call_b) = run_b(&mut phone_b, &c.service, &receipt(&key_a));
    let reply_b = call_b.unwrap().run(&c.service, epoch_b).await.unwrap();
    let Event(8, err_b) = phone_b.feed(&reply_b.concat()).unwrap() else { panic!() };
    assert_eq!(err_b, b"404:60");

    // Revoking Device A invalidates job A only; Device B keeps working and claims job B.
    c.service
        .manage(Manage::RemoteChange {
            device: c.device.clone(),
            scope: None,
        })
        .unwrap();
    c.desk(ack);
    assert!(!c.claim(&job_a));
    assert!(c.claim(&job_b));

    let (epoch_b, call_b) = run_b(&mut phone_b, &c.service, &receipt(&key_b));
    let reply_b = call_b.unwrap().run(&c.service, epoch_b).await.unwrap();
    let Event(7, done_b) = phone_b.feed(&reply_b.concat()).unwrap() else { panic!() };
    assert_eq!(parse::<Value>(&done_b).unwrap()["data"]["state"], "done");
    assert_eq!(c.service.0.lock().unwrap().remote.as_ref().unwrap().id.devices[0].device.id, id_b);
}
