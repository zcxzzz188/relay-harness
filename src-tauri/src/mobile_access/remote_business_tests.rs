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
        let device = desk.id.active.as_ref().unwrap().device.id.clone();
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
            d.id.active.as_mut().unwrap().device.permissions =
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
        (epoch, d.business.take(), std::mem::take(&mut d.out))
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

fn receipt(key: &str) -> Value {
    json!({"operation":"receipt","key":key})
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
    identity.device = Some(c.desk(|d| d.id.active.as_ref().unwrap().device.clone()));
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
        json!({"operation":"accounts"}),
        json!({"operation":"models"}),
        receipt(&task),
        receipt(&settings),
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
    c.desk(|d| d.rates.1 = 90);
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
        let call = next.business.take().unwrap();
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
        assert!(desk.business.is_none());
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
            "dispatch" | "pause" | "resume" | "takeover" => ("tasks", "accounts"),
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
    let q = c.action(id, op).await;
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
        assert!(!d.can_send(&lost, None));
        assert!(d.can_send(&lost, d.unlink_reply));
        assert!(d.id.active.is_none() && d.peers.is_empty());
        ack(d);
        d.receive(&mem(), &request).unwrap();
        pop(d, Kind::Close);
        assert!(d.out.is_empty() && d.id.active.is_none());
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
            assert!(d.id.active.is_some() && d.business.is_none());
        });
    }
    c.phone = c.desk(|d| login(d, &c.record));
    c.phone.command(8, b"").unwrap();
    let (_, _, mut out) = c.input();
    let meta = out.remove(0);
    assert!(c.desk(|d| d.can_send(&meta, None)));
    c.service
        .manage(Manage::RemoteChange {
            device: c.device.clone(),
            scope: None,
        })
        .unwrap();
    assert!(!c.desk(|d| d.can_send(&meta, None)));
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
    assert_ne!(desk.id.active.as_ref().unwrap().device.id, c.device);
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
        let (_, _, generation) = hub.prepare_remote().unwrap();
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
        let b = d.id.active.clone().unwrap();
        let mut p = Phone::new(if phase == Op::Unlink { 3 } else { 2 }, &record).unwrap();
        connect(&mut d, &mut p, &b.route_id, b.device.expires);
        if phase != Op::Token {
            d.receive(&mem(), &p.drain().unwrap()).unwrap();
            assert_eq!(p.feed(&pop(&mut d, Kind::Data)).unwrap().0, 0);
        }
        let wire = p.drain().unwrap();
        let pipe = &mut d.peers.get_mut(&CH).unwrap().pipe;
        pipe.feed(Outer::decode(&wire).unwrap().payload).unwrap();
        let (Message::Req(mut r), body) = pipe.read().unwrap().unwrap() else {
            panic!()
        };
        assert_eq!(r.op, phase);
        r.protocol_major = Some(PROTOCOL_MAJOR + 1);
        d.identity(&mem(), CH, r, &body).unwrap();
        d.flush(CH).unwrap();
        assert!(matches!(
            p.feed(&pop(&mut d, Kind::Data)),
            Err("incompatible")
        ));
        assert!(p.drain().unwrap().is_empty() && d.business.is_none());
        assert_eq!(d.id.active.as_ref().unwrap().device.id, b.device.id);
    }
}
