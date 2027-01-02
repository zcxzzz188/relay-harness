use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::{rustls, TlsConnector};

fn fixture() -> (Hub, oneshot::Receiver<()>) {
    let mut hub = Hub::new(Ok(storage::Store::Memory(Ok(()))));
    hub.id = Some(Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap());
    let (tx, rx) = oneshot::channel();
    hub.enable().unwrap();
    hub.listener_stop = Some(tx);
    (hub, rx)
}
fn issue(hub: &mut Hub) -> Pair {
    let token = random_hex::<16>().unwrap();
    hub.ticket = Some(Ticket {
        hash: digest(&token),
        deadline: Instant::now() + Duration::from_secs(120),
        expires: now() + 120,
    });
    Pair {
        token,
        instance_id: hub.id.as_ref().unwrap().id.clone(),
        name: "Android".into(),
        nonce: random_hex::<16>().unwrap(),
    }
}
fn approve(hub: &mut Hub, tasks: bool) -> Value {
    let req = issue(hub);
    let (_, mut rx) = hub.claim(req).unwrap();
    let request = hub.pending.as_ref().unwrap().request_id.clone();
    hub.decide(&request, true, tasks, false).unwrap();
    rx.try_recv().unwrap()
}
fn exchange_data(pair: &Value) -> Exchange {
    Exchange {
        device_id: pair["device_id"].as_str().unwrap().into(),
        credential: pair["credential"].as_str().unwrap().into(),
    }
}
fn login(hub: &mut Hub, pair: &Value) -> HeaderMap {
    let result = hub.exchange(exchange_data(pair)).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", result["access_token"].as_str().unwrap())
            .parse()
            .unwrap(),
    );
    headers
}

#[test]
fn private_ranges_and_default_off() {
    let hub = Hub::new(Ok(storage::Store::Memory(Ok(()))));
    assert!(hub.active.is_none() && hub.listener_stop.is_none());
    for ip in ["100.64.0.0", "100.127.255.255"] {
        assert!(tailscale(ip.parse().unwrap()))
    }
    for ip in ["100.63.255.255", "100.128.0.0", "0.0.0.0", "127.0.0.1"] {
        assert!(!tailscale(ip.parse().unwrap()));
        assert!(endpoint(ip.parse().unwrap(), "").is_err());
    }
}
#[test]
fn one_time_expiry_reissue_and_approval_binding() {
    let (mut h, _rx) = fixture();
    let expired = issue(&mut h);
    h.ticket.as_mut().unwrap().deadline = Instant::now();
    assert!(h.claim(expired).is_err());
    let old = issue(&mut h);
    h.qr().unwrap();
    assert!(h.claim(old).is_err());
    let req = issue(&mut h);
    let copy = Pair {
        token: req.token.clone(),
        instance_id: req.instance_id.clone(),
        name: req.name.clone(),
        nonce: req.nonce.clone(),
    };
    let (_, mut reply) = h.claim(req).unwrap();
    assert!(h.claim(copy).is_err());
    assert!(h.decide("stale", true, true, true).is_err());
    let id = h.pending.as_ref().unwrap().request_id.clone();
    h.decide(&id, false, false, false).unwrap();
    assert!(reply.try_recv().is_err());
    assert!(h.id.as_ref().unwrap().devices.is_empty());
    let req = issue(&mut h);
    let (_, _reply) = h.claim(req).unwrap();
    let p = h.pending.as_mut().unwrap();
    let id = p.request_id.clone();
    p.deadline = Instant::now();
    assert!(h.decide(&id, true, false, false).is_err());
}
#[test]
fn scopes_and_immediate_revocation() {
    let (mut h, _rx) = fixture();
    assert!(h.authorize(&HeaderMap::new(), "view").is_err());
    let first = approve(&mut h, false);
    let first_headers = login(&mut h, &first);
    assert!(h.authorize(&first_headers, "view").is_ok());
    assert_eq!(
        h.authorize(&first_headers, "tasks").err(),
        Some(Status::FORBIDDEN)
    );
    assert_eq!(
        h.authorize(&first_headers, "accounts").err(),
        Some(Status::FORBIDDEN)
    );
    let second = approve(&mut h, true);
    // Pairing a second phone keeps the first phone online and valid.
    assert!(h.authorize(&first_headers, "view").is_ok());
    assert!(h.exchange(exchange_data(&first)).is_ok());
    let second_headers = login(&mut h, &second);
    let second_id = h.authorize(&second_headers, "tasks").unwrap().id.clone();
    assert!(h.change("another", None).is_err());
    h.change(&second_id, Some("tasks")).unwrap();
    assert_eq!(
        h.authorize(&second_headers, "tasks").err(),
        Some(Status::FORBIDDEN)
    );
    assert!(h.authorize(&second_headers, "view").is_ok());
    assert!(h.authorize(&first_headers, "view").is_ok());
    h.change(&second_id, None).unwrap();
    assert_eq!(
        h.authorize(&second_headers, "view").err(),
        Some(Status::UNAUTHORIZED)
    );
    assert_eq!(
        h.exchange(exchange_data(&second)).err(),
        Some(Status::UNAUTHORIZED)
    );
    // Revoking the second phone does not kick the first phone.
    assert!(h.authorize(&first_headers, "view").is_ok());
    let first_id = first["device_id"].as_str().unwrap();
    h.change(first_id, None).unwrap();
    assert_eq!(
        h.authorize(&first_headers, "view").err(),
        Some(Status::UNAUTHORIZED)
    );
    assert_eq!(
        h.exchange(exchange_data(&first)).err(),
        Some(Status::UNAUTHORIZED)
    );
}
#[test]
fn desktop_task_grant_is_device_bound_and_never_available_over_workspace() {
    let (mut h, _rx) = fixture();
    let pair = approve(&mut h, false);
    let headers = login(&mut h, &pair);
    let id = pair["device_id"].as_str().unwrap();
    for request in [
        json!({"cmd":"grant_mobile_tasks","device":id,"remote":false}),
        json!({"cmd":"mobile_access","command":{"action":"grant_tasks","device":id,"remote":false}}),
    ] {
        assert!(serde_json::from_value::<workspace::Command>(request).is_err());
    }
    assert!(h.grant_tasks("stale", false).is_err());
    assert!(h.grant_tasks(id, true).is_err());
    h.storage = Ok(storage::Store::Memory(Err("storage unavailable".into())));
    assert!(h.grant_tasks(id, false).is_err());
    assert_eq!(h.authorize(&headers, "tasks").err(), Some(Status::FORBIDDEN));
    h.storage = Ok(storage::Store::Memory(Ok(())));
    h.grant_tasks(id, false).unwrap();
    h.grant_tasks(id, false).unwrap();
    assert_eq!(h.authorize(&headers, "tasks").unwrap().permissions, ["view", "tasks"]);
    assert_eq!(h.authorize(&headers, "accounts").err(), Some(Status::FORBIDDEN));
    h.change(id, Some("tasks")).unwrap();
    assert_eq!(h.authorize(&headers, "tasks").err(), Some(Status::FORBIDDEN));
    h.id.as_mut().unwrap().devices[0].expires = now();
    assert!(h.grant_tasks(id, false).is_err());
    h.change(id, None).unwrap();
    assert!(h.grant_tasks(id, false).is_err());
}

#[test]
fn expired_tokens_device_expiry_and_shutdown() {
    let (mut h, _rx) = fixture();
    let pair = approve(&mut h, false);
    let headers = login(&mut h, &pair);
    h.access[0].deadline = Instant::now();
    assert!(h.authorize(&headers, "view").is_err());
    let headers = login(&mut h, &pair);
    h.id.as_mut().unwrap().devices[0].expires = now();
    assert!(h.authorize(&headers, "view").is_err());
    assert!(h.exchange(exchange_data(&pair)).is_err());
    h.stop().unwrap();
    assert!(h.access.is_empty() && h.qr().is_err());
}

#[test]
fn interrupted_or_unsaved_pair_never_returns_a_credential() {
    let (mut h, _rx) = fixture();
    let request = issue(&mut h);
    let (_, reader) = h.claim(request).unwrap();
    let id = h.pending.as_ref().unwrap().request_id.clone();
    drop(reader);
    assert!(h.decide(&id, true, false, false).is_err());
    let request = issue(&mut h);
    let (_, mut reader) = h.claim(request).unwrap();
    let id = h.pending.as_ref().unwrap().request_id.clone();
    h.storage = Ok(storage::Store::Memory(Err("unavailable".into())));
    assert!(h.decide(&id, true, false, false).is_err());
    assert!(reader.try_recv().is_err());
    assert!(h.id.as_ref().unwrap().devices.is_empty());
}

#[test]
fn status_has_no_credential_and_previous_listener_loses_access() {
    let (mut hub, _rx) = fixture();
    let cred = approve(&mut hub, false);
    let headers = login(&mut hub, &cred);
    let view = hub.view().to_string();
    assert!(!view.contains(cred["credential"].as_str().unwrap()));
    assert!(!view.contains("secret_hash") && !view.contains("fingerprint"));
    let service = MobileAccess(Arc::new(Mutex::new(hub)));
    let ctx = service.0.lock().unwrap().channel(service.clone()).ctx;
    assert!(ctx.lock().unwrap().authorize(&headers, "view").is_ok());
    service.0.lock().unwrap().stop().unwrap();
    assert!(ctx.lock().is_err());
}

#[cfg(windows)]
#[test]
fn windows_restart_keeps_identity_but_not_access_tokens() {
    let (mut hub, _rx) = fixture();
    let pair = approve(&mut hub, false);
    let headers = login(&mut hub, &pair);
    let id = hub.id.as_ref().unwrap();
    let sealed = storage::seal(id).unwrap();
    let (mut next, _rx2) = fixture();
    next.id = Some(storage::reopen(&sealed));
    assert!(id.cert == next.id.as_ref().unwrap().cert);
    assert!(next.authorize(&headers, "view").is_err());
    let headers = login(&mut next, &pair);
    assert!(next.authorize(&headers, "view").is_ok());
}

#[cfg(windows)]
mod management {
    use super::*;
    use std::{fs, path::PathBuf, process::Command, sync::Barrier};

    struct TestFile(PathBuf);

    impl TestFile {
        fn new() -> Self {
            Self(
                std::env::temp_dir().join(format!("harness-{}.dpapi", random_hex::<16>().unwrap())),
            )
        }

        fn open(&self) -> MobileAccess {
            let hub = Hub::new(storage::Store::acquire(self.0.clone()));
            MobileAccess(Arc::new(Mutex::new(hub)))
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            for ext in ["dpapi.tmp", "dpapi", "remote.dpapi.tmp", "remote.dpapi", "lock"] {
                let _ = fs::remove_file(self.0.with_extension(ext));
            }
        }
    }

    #[test]
    fn legacy_dpapi_files_migrate_and_reopen_without_losing_credentials() {
        let file = TestFile::new();
        let (mut h, _stop) = fixture();
        let pair = approve(&mut h, true);
        let mut lan = serde_json::to_value(h.id.as_ref().unwrap()).unwrap();
        let mut device = lan.as_object_mut().unwrap().remove("devices").unwrap()[0].clone();
        device.as_object_mut().unwrap().remove("name");
        lan["device"] = device.clone();
        let mut remote = serde_json::to_value(storage::RemoteId::new(
            "wss://test.workers.dev/relay/v2".into(), "test.workers.dev".into(),
        ).unwrap()).unwrap();
        remote.as_object_mut().unwrap().remove("devices");
        let route = random_hex::<16>().unwrap();
        remote["active"] = json!({
            "device":device, "route_id":route, "grant_id":random_hex::<16>().unwrap(),
            "activate_by":now() - 1,
        });
        fs::write(&file.0, storage::seal_legacy(&lan)).unwrap();
        fs::write(file.0.with_extension("remote.dpapi"), storage::seal_legacy(&remote)).unwrap();
        for _ in 0..2 {
            let store = storage::Store::acquire(file.0.clone()).unwrap();
            let lan = store.load().unwrap().unwrap();
            let remote = store.load_remote().unwrap().unwrap();
            assert!(lan.device.is_none() && remote.active.is_none());
            assert_eq!((lan.devices.len(), remote.devices.len()), (1, 1));
            assert_eq!(lan.devices[0].name, "");
            assert_eq!(remote.devices[0].route_id, route);
            assert_eq!(remote.devices[0].device.secret_hash, lan.devices[0].secret_hash);
            store.save(&lan).unwrap();
            store.save_remote(&remote).unwrap();
            h.id = Some(lan);
            login(&mut h, &pair);
        }
    }

    #[test]
    fn mobile_task_writer_excludes_stale_windows() {
        let file = TestFile::new();
        let owner = crate::config::task_writer(&file.0).unwrap();
        let second = crate::config::task_writer(&file.0).unwrap_err();
        assert!(second.contains("另一个窗口"));
        drop(owner);
        assert!(crate::config::task_writer(&file.0).is_ok());
    }

    #[test]
    fn simultaneous_open_has_one_manager() {
        let file = TestFile::new();
        let ready = Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                ready.wait();
                file.open()
            });
            ready.wait();
            (file.open(), other.join().unwrap())
        });
        let managed = |s: &MobileAccess| s.manage(Manage::Status).unwrap()["can_manage"] == true;
        assert_ne!(managed(&first), managed(&second));
        drop((first, second));
        assert!(file.0.with_extension("lock").exists());
        assert!(managed(&file.open()));
    }

    #[test]
    fn lock_open_failure_is_not_reported_as_contention() {
        let file = TestFile::new();
        // A regular file cannot be the parent directory of the lock.
        fs::write(&file.0, b"unchanged").unwrap();
        let hub = Hub::new(storage::Store::acquire(file.0.join("mobile.dpapi")));
        let service = MobileAccess(Arc::new(Mutex::new(hub)));
        let status = service.manage(Manage::Status).unwrap();
        assert_eq!(status["can_manage"], false);
        assert!(status["error"].as_str().unwrap().contains("无法打开"));
        assert!(service.manage(Manage::Disable).is_err());
        assert_eq!(fs::read(&file.0).unwrap(), b"unchanged");
    }

    fn assert_blocked(service: &MobileAccess, device: String) {
        let status = service.manage(Manage::Status).unwrap();
        assert_eq!(status["can_manage"], false);
        assert_eq!(status["running"], false);
        assert!(status["device"].is_null() && status["host"].is_null());
        let error = status["error"].as_str().unwrap();
        assert!(error.contains("另一个窗口"));
        for command in [
            Manage::Enable {
                ip: Ipv4Addr::LOCALHOST,
                host: String::new(),
            },
            Manage::Disable,
            Manage::Pair,
            Manage::Cancel,
            Manage::Decide {
                request: "pending".into(),
                approve: true,
                tasks: true,
                accounts: true,
            },
            Manage::Downgrade {
                device: device.clone(),
                scope: "tasks".into(),
            },
            Manage::Revoke { device },
        ] {
            assert_eq!(service.manage(command).unwrap_err(), error);
        }
    }

    #[test]
    fn process_contention_and_exit_release() {
        // Re-enter only this test in a separate process, without launching the application.
        if let Ok(name) = std::env::var("HARNESS_MOBILE_LOCK_TEST") {
            assert!(name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()));
            let path = std::env::temp_dir().join(format!("harness-{name}.dpapi"));
            let hub = Hub::new(storage::Store::acquire(path));
            let service = MobileAccess(Arc::new(Mutex::new(hub)));
            if std::env::var("HARNESS_MOBILE_LOCK_MODE").unwrap() == "blocked" {
                assert_blocked(&service, "device".into());
                std::process::exit(41);
            }
            assert_eq!(service.manage(Manage::Status).unwrap()["can_manage"], true);
            // Exit without running the Hub destructor. Windows must release the handle.
            std::process::exit(42);
        }
        let file = TestFile::new();
        let child = |mode| {
            let name = file
                .0
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .strip_prefix("harness-")
                .unwrap();
            let test = concat!(module_path!(), "::process_contention_and_exit_release");
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.split_once("::").unwrap().1])
                .env("HARNESS_MOBILE_LOCK_TEST", name)
                .env("HARNESS_MOBILE_LOCK_MODE", mode)
                .output()
                .unwrap()
                .status
                .code()
        };
        let owner = file.open();
        assert_eq!(child("blocked"), Some(41));
        assert!(!file.0.exists());
        drop(owner);
        assert_eq!(child("owner"), Some(42));
        assert!(file.open().0.lock().unwrap().storage.is_ok());
    }

    #[test]
    fn non_owner_cannot_write_or_restore_stale_permissions() {
        let file = TestFile::new();
        let owner = file.open();
        let (pair, headers) = {
            let mut hub = owner.0.lock().unwrap();
            hub.id = Some(Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap());
            let pair = approve(&mut hub, true);
            let headers = login(&mut hub, &pair);
            (pair, headers)
        };
        let device = exchange_data(&pair).device_id;
        let before = fs::read(&file.0).unwrap();
        let blocked = file.open();
        assert_blocked(&blocked, device.clone());
        assert_eq!(fs::read(&file.0).unwrap(), before);
        assert!(!file.0.with_extension("dpapi.tmp").exists());
        owner
            .manage(Manage::Downgrade {
                device: device.clone(),
                scope: "tasks".into(),
            })
            .unwrap();
        {
            let hub = owner.0.lock().unwrap();
            assert_eq!(
                hub.authorize(&headers, "tasks").err(),
                Some(Status::FORBIDDEN)
            );
            assert!(hub.authorize(&headers, "view").is_ok());
        }
        drop(owner);
        let next = file.open();
        let view = next.manage(Manage::Status).unwrap();
        assert_eq!(view["device"]["permissions"], json!(["view"]));
        assert_eq!(view["device"]["id"], device);
        let headers = login(&mut next.0.lock().unwrap(), &pair);
        next.manage(Manage::Revoke {
            device: device.clone(),
        })
        .unwrap();
        {
            let mut hub = next.0.lock().unwrap();
            assert_eq!(
                hub.authorize(&headers, "view").err(),
                Some(Status::UNAUTHORIZED)
            );
            assert_eq!(
                hub.exchange(exchange_data(&pair)).err(),
                Some(Status::UNAUTHORIZED)
            );
        }
        drop(next);
        assert_blocked(&blocked, device);
        let last = file.open();
        let mut hub = last.0.lock().unwrap();
        assert!(hub.id.as_ref().unwrap().devices.is_empty());
        assert_eq!(
            hub.exchange(exchange_data(&pair)).err(),
            Some(Status::UNAUTHORIZED)
        );
    }

    #[test]
    fn stopped_manager_can_revoke_and_save_failures_are_reported() {
        use std::os::windows::fs::OpenOptionsExt;
        let file = TestFile::new();
        let service = file.open();
        let pair = {
            let mut hub = service.0.lock().unwrap();
            hub.id = Some(Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap());
            hub.enable().unwrap();
            approve(&mut hub, true)
        };
        let device = exchange_data(&pair).device_id;
        let deny_replace = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file.0)
            .unwrap();
        assert!(service
            .manage(Manage::Revoke {
                device: device.clone()
            })
            .is_err());
        assert!(service.manage(Manage::Disable).is_err());
        drop(deny_replace);
        let view = service.manage(Manage::Status).unwrap();
        assert_eq!(view["device"]["id"], device);
        assert_eq!(view["running"], false);
        assert_eq!(view["can_manage"], true);
        assert!(view["error"].is_string());
        assert_blocked(&file.open(), device.clone());
        service.manage(Manage::Disable).unwrap();
        assert_blocked(&file.open(), device.clone());
        service.manage(Manage::Revoke { device }).unwrap();
        drop(service);
        let next = file.open();
        let hub = next.0.lock().unwrap();
        let id = hub.id.as_ref().unwrap();
        assert!(!id.enabled && id.devices.is_empty());
    }
}

mod memory {
    use super::*;
    use crate::runner::{
        mobile::{claim_queued, Job},
        SharedInner,
    };
    use std::sync::mpsc;

    struct Client {
        channel: Channel,
        seq: u64,
        auth: String,
    }

    fn open() -> (
        Client,
        Arc<Mutex<SharedInner>>,
        mpsc::Receiver<(Job, ServiceEpoch, String)>,
    ) {
        let mut hub = Hub::new(Ok(storage::Store::Memory(Ok(()))));
        hub.id = Some(Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap());
        let mut state = SharedInner::default();
        state.persisted = tasks::tests::fixture();
        state.persisted.projects[0].path = std::env::temp_dir().to_string_lossy().into();
        state.capabilities = crate::capabilities::default_capabilities();
        let source = Arc::new(Mutex::new(state));
        hub.task_source = Arc::downgrade(&source);
        hub.save = |_| Ok(());
        let (tx, rx) = mpsc::channel();
        hub.queue = Some(Arc::new(move |job, _, epoch, device| {
            if let Some(job) = job {
                tx.send((job, epoch, device)).unwrap();
            }
        }));
        hub.enable().unwrap();
        assert!(hub.listener_stop.is_none() && hub.qr().is_err());
        assert!(hub.enable().is_err());
        let service = MobileAccess(Arc::new(Mutex::new(hub)));
        let channel = service.0.lock().unwrap().channel(service.clone());
        (
            Client {
                channel,
                seq: 0,
                auth: String::new(),
            },
            source,
            rx,
        )
    }

    fn pair_request(body: String) -> Request {
        Request::post("/api/v1/pair")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn lan_business_limits_follow_the_device_across_token_rotation() {
        let (mut client, _source, _jobs) = open();
        let a = client.pair().await;
        let b = client.pair().await;
        client.login(&a).await;
        for (op, limit) in [(Op::Tasks, 90), (Op::Workspace, 600)] {
            for i in 0..=limit {
                if i == limit {
                    client.login(&a).await;
                }
                let status = if op == Op::Tasks {
                    client.simple(op, b"").await.0.status
                } else {
                    client.send(op, json!({}), json!({"Idempotency-Key":format!("{i:032x}")}),
                        br#"{"offset":0,"data":"YQ==","more":true}"#).await.0.status
                };
                assert_eq!(status, if i == limit { 429 } else { 200 }, "{op:?} {i}");
            }
        }
        client.login(&b).await;
        assert_eq!(client.simple(Op::Tasks, b"").await.0.status, 200);
        let workspace = client.send(Op::Workspace, json!({}), json!({"Idempotency-Key":"a".repeat(32)}),
            br#"{"offset":0,"data":"YQ==","more":true}"#).await;
        assert_eq!(workspace.0.status, 200);
    }

    #[tokio::test]
    async fn usage_refresh_after_lan_restart_finishes_in_its_own_epoch() {
        let (mut client, source, _jobs) = open();
        let pool = crate::codex_accounts::tests::Fixture::new();
        pool.accounts(&[]);
        let a = client.pair().await;
        let b = client.pair().await;
        let service = client.channel.ctx.service.clone();
        service.0.lock().unwrap().accounts = pool.0.clone();
        let keys = [&a, &b].map(|d| format!("{}:{}", d["device_id"].as_str().unwrap(), "1".repeat(32)));
        let gate = crate::usage::CODEX_REFRESH_LOCK.lock().await;
        for device in [&a, &b] {
            client.login(device).await;
            let (res, value) = client.send(
                Op::UsageRefresh, json!({}), json!({"Idempotency-Key":"1".repeat(32)}),
                br#"{"provider":"codex"}"#,
            ).await;
            assert_eq!(res.status, 202);
            assert_eq!(value["state"], "accepted");
            if device == &a {
                tokio::task::yield_now().await;
                let mut hub = service.0.lock().unwrap();
                hub.stop().unwrap();
                hub.id.as_mut().unwrap().enabled = true;
                hub.enable().unwrap();
                client.channel = hub.channel(service.clone());
                client.seq = 0;
            }
        }
        drop(gate);
        timeout(Duration::from_secs(5), async {
            loop {
                {
                    let g = source.lock().unwrap();
                    let [old, new] = keys.each_ref().map(|k| &g.persisted.operations[k].state);
                    if old != "accepted" && new != "accepted" {
                        assert_eq!(old, "rejected");
                        assert_eq!(new, "done");
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(client.receipt(&"1".repeat(32)).await.1["state"], "done");
    }

    #[tokio::test]
    async fn shared_usage_refresh_checks_each_receipt_before_and_after_query() {
        use crate::runner::mobile::Receipt;
        let (client, source, _jobs) = open();
        let pool = crate::codex_accounts::tests::Fixture::new();
        pool.accounts(&[]);
        let a = client.pair().await;
        let b = client.pair().await;
        let ctx = &client.channel.ctx;
        let provider = "usage:codex";
        let receipt = || {
            let mut r = Receipt::settings("hash".into(), provider.into(), now());
            r.usage_epoch = Some(ctx.epoch);
            r
        };
        let keys = [&a, &b].map(|d| format!("{}:{}", d["device_id"].as_str().unwrap(), "1".repeat(32)));
        {
            let mut hub = ctx.lock().unwrap();
            hub.accounts = pool.0.clone();
            hub.change(a["device_id"].as_str().unwrap(), None).unwrap();
            let mut g = source.lock().unwrap();
            for key in &keys {
                g.persisted.operations.insert(key.clone(), receipt());
            }
        }
        refresh_usage(ctx.clone(), provider.into()).await;
        {
            let mut g = source.lock().unwrap();
            assert_eq!(g.persisted.operations[&keys[0]].state, "rejected");
            assert_eq!(g.persisted.operations[&keys[1]].state, "done");
            g.persisted.operations.insert(keys[1].clone(), receipt());
        }
        let gate = crate::usage::CODEX_REFRESH_LOCK.lock().await;
        let mut query = Box::pin(refresh_usage(ctx.clone(), provider.into()));
        tokio::select! {
            biased;
            _ = &mut query => panic!("query completed before the provider was released"),
            _ = tokio::task::yield_now() => {}
        }
        ctx.lock().unwrap().change(b["device_id"].as_str().unwrap(), Some("accounts")).unwrap();
        drop(gate);
        query.await;
        assert_eq!(source.lock().unwrap().persisted.operations[&keys[1]].state, "rejected");
    }

    fn pair_body(ctx: &Context) -> String {
        let data = issue(&mut ctx.lock().unwrap());
        json!({"token":data.token, "instance_id":data.instance_id, "nonce":data.nonce, "name":data.name}).to_string()
    }

    fn message(op: Op, seq: u64) -> wire::Request {
        wire::Request {
            v: wire::VERSION,
            rid: format!("{seq:032x}"),
            seq,
            op,
            params: wire::Params::default(),
            headers: wire::Headers::default(),
            protocol_major: Some(PROTOCOL_MAJOR),
        }
    }

    impl Client {
        async fn pair(&self) -> Value {
            // Exercise the original approval flow without publishing /pair as a v2 REQ.
            let ctx = &self.channel.ctx;
            let body = pair_body(ctx);
            let confirm = async {
                loop {
                    let mut hub = ctx.lock().unwrap();
                    if let Some(p) = &hub.pending {
                        let id = p.request_id.clone();
                        hub.decide(&id, true, true, true).unwrap();
                        return;
                    }
                    drop(hub);
                    tokio::task::yield_now().await;
                }
            };
            let (reply, _) = timeout(Duration::from_secs(5), async {
                tokio::join!(self.channel.call(pair_request(body.clone())), confirm)
            })
            .await
            .unwrap();
            let response = reply.unwrap();
            assert_eq!(response.status(), Status::OK);
            let data: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap())
                    .unwrap();
            assert_eq!(
                self.channel
                    .call(pair_request(body))
                    .await
                    .unwrap()
                    .status(),
                Status::UNAUTHORIZED
            );
            json!({"device_id":data["device_id"],"credential":data["credential"]})
        }

        async fn send(
            &mut self,
            op: Op,
            params: Value,
            mut headers: Value,
            body: &[u8],
        ) -> (wire::Response, Value) {
            self.seq += 1;
            let mut req = message(op, self.seq);
            if op != Op::Token && !self.auth.is_empty() {
                headers["Authorization"] = json!(self.auth);
            }
            req.params = serde_json::from_value(params).unwrap();
            req.headers = serde_json::from_value(headers).unwrap();
            let frame = Message::Req(req).encode(body).unwrap();
            let result = self.channel.dispatch(&frame).await.unwrap();
            let (Message::Res(res), body) = Message::decode(result.bytes().unwrap()).unwrap()
            else {
                panic!()
            };
            assert_eq!(res.rid, format!("{:032x}", self.seq));
            assert_eq!(res.seq, self.seq);
            (res, serde_json::from_slice(body).unwrap_or(Value::Null))
        }

        async fn simple(&mut self, op: Op, body: &[u8]) -> (wire::Response, Value) {
            self.send(op, json!({}), json!({}), body).await
        }

        async fn login(&mut self, pair: &Value) {
            let (res, token) = self.simple(Op::Token, pair.to_string().as_bytes()).await;
            assert_eq!(res.status, 200);
            self.auth = format!("Bearer {}", token["access_token"].as_str().unwrap());
        }

        async fn submit(&mut self, key: &str, body: &[u8]) -> (wire::Response, Value) {
            self.send(
                Op::Dispatch,
                json!({}),
                json!({"Idempotency-Key":key}),
                body,
            )
            .await
        }

        async fn receipt(&mut self, key: &str) -> (wire::Response, Value) {
            self.send(Op::Receipt, json!({"key":key}), json!({}), b"")
                .await
        }

        fn reconnect(&mut self) -> Channel {
            let next = self.channel.reconnect().unwrap();
            self.seq = 0;
            std::mem::replace(&mut self.channel, next)
        }
    }

    #[tokio::test]
    async fn invalid_requests_and_body_limits_fail_before_submission() {
        let (mut client, source, jobs) = open();
        let channel = &client.channel;
        let mut bad = message(Op::Detail, 1);
        for id in [
            "..",
            "/tasks",
            "https://example.invalid",
            "%2e%2e%2f",
            "a?x=1",
        ] {
            bad.params.id = id.into();
            assert_eq!(request_for(&bad, b"").unwrap_err(), 400);
        }
        let mut query = message(Op::Tasks, 1);
        query.params.task = "中文&project=x?#".into();
        let req = request_for(&query, b"").unwrap();
        assert_eq!(req.uri().path(), "/api/v1/tasks");
        assert_eq!(
            req.uri().query().unwrap(),
            "task=%E4%B8%AD%E6%96%87%26project%3Dx%3F%23"
        );
        query.headers.authorization = "Bearer abc\r\nX-Forwarded-For: x".into();
        assert_eq!(request_for(&query, b"").unwrap_err(), 400);
        let mut mismatch = message(Op::Dispatch, 1);
        mismatch.protocol_major = Some(PROTOCOL_MAJOR + 1);
        assert_eq!(request_for(&mismatch, b"{}").unwrap_err(), 426);
        let skipped = Message::Req(message(Op::Meta, 2)).encode(b"").unwrap();
        assert!(matches!(
            channel.dispatch(&skipped).await,
            Err(Status::BAD_REQUEST)
        ));
        assert!(matches!(
            channel.dispatch(b"bad").await,
            Err(Status::BAD_REQUEST)
        ));

        let key = json!({"Idempotency-Key":"a".repeat(32)});
        for (op, params, headers, max) in [
            (Op::Token, json!({}), json!({}), 2048),
            (Op::Dispatch, json!({}), key.clone(), 65536),
            (Op::Takeover, json!({"id":"b".repeat(64)}), key, 16384),
        ] {
            let (at, _) = client
                .send(op, params.clone(), headers.clone(), &vec![b' '; max])
                .await;
            assert_eq!(at.status, if op == Op::Token { 400 } else { 401 });
            let (over, _) = client.send(op, params, headers, &vec![b' '; max + 1]).await;
            assert_eq!(over.status, 413);
        }
        let pair = client.pair().await;
        client.login(&pair).await;
        let res = client
            .send(
                Op::Pause,
                json!({"id":"a".repeat(64)}),
                json!({"Idempotency-Key":"b".repeat(32)}),
                b"{}",
            )
            .await
            .0;
        assert_eq!(res.status, 412);
        assert!(jobs.try_recv().is_err());
        assert!(source.lock().unwrap().persisted.operations.is_empty());
    }

    #[tokio::test]
    async fn in_flight_and_send_limits_reject_overflow_and_stale_replies() {
        let (client, _, _) = open();
        let channel = client.channel;
        let first = Message::Req(message(Op::Meta, 1)).encode(b"").unwrap();
        let reply = channel.dispatch(&first).await.unwrap();
        assert!(matches!(
            channel.dispatch(&first).await,
            Err(Status::BAD_REQUEST)
        ));
        let mut duplicate = message(Op::Meta, 2);
        duplicate.rid = format!("{:032x}", 1);
        assert!(matches!(
            channel.admit(&duplicate),
            Err(Status::BAD_REQUEST)
        ));
        let slots: Vec<_> = (2..=8)
            .map(|seq| channel.admit(&message(Op::Meta, seq)).unwrap())
            .collect();
        assert!(matches!(
            channel.admit(&message(Op::Meta, 9)),
            Err(Status::TOO_MANY_REQUESTS)
        ));
        let next = channel.reconnect().unwrap();
        assert_eq!(reply.bytes().unwrap_err(), 503);
        let current = next.dispatch(&first).await.unwrap();
        drop((reply, slots));
        assert!(current.bytes().is_ok());
        assert!(matches!(next.admit(&duplicate), Err(Status::BAD_REQUEST)));
        drop(current);
        let page = || vec![0; wire::MAX_BODY].into_response();
        let full = next
            .admit(&message(Op::Tasks, 2))
            .unwrap()
            .finish(page())
            .await
            .unwrap();
        assert!(full.bytes().unwrap().len() > wire::MAX_BODY);
        let paused = next.admit(&message(Op::Tasks, 3));
        assert!(matches!(paused, Err(Status::TOO_MANY_REQUESTS)));
        drop(full);
        let resumed = next
            .admit(&message(Op::Tasks, 3))
            .unwrap()
            .finish(page())
            .await
            .unwrap();
        assert!(resumed.bytes().is_ok());
        drop(resumed);
        for (seq, op, n) in [(4, Op::Meta, 8193), (5, Op::Tasks, wire::MAX_BODY + 1)] {
            let slot = next.admit(&message(op, seq)).unwrap();
            assert!(matches!(
                slot.finish(vec![0; n].into_response()).await,
                Err(Status::PAYLOAD_TOO_LARGE)
            ));
        }
        let last = next
            .admit(&message(Op::Tasks, 6))
            .unwrap()
            .finish(page())
            .await
            .unwrap();
        assert!(last.bytes().is_ok());
    }

    #[tokio::test]
    async fn pending_approval_cannot_cross_connections() {
        let (client, _, _) = open();
        let channel = client.channel;
        let request = pair_request(pair_body(&channel.ctx));
        let reconnect = async {
            loop {
                let pending = channel
                    .ctx
                    .lock()
                    .unwrap()
                    .pending
                    .as_ref()
                    .map(|p| p.request_id.clone());
                if let Some(id) = pending {
                    let next = channel.reconnect().unwrap();
                    let mut hub = next.ctx.lock().unwrap();
                    assert!(hub.decide(&id, true, true, true).is_err());
                    assert!(hub.id.as_ref().unwrap().device.is_none());
                    return;
                }
                tokio::task::yield_now().await;
            }
        };
        let (old, _) = timeout(Duration::from_secs(5), async {
            tokio::join!(channel.call(request), reconnect)
        })
        .await
        .unwrap();
        assert!(matches!(old, Err(Status::SERVICE_UNAVAILABLE)));
    }

    #[tokio::test]
    async fn unsent_replies_recheck_the_device_and_its_permissions() {
        for event in ["downgrade", "revoke", "replace", "expire"] {
            let (mut client, _source, _) = open();
            let pool = crate::codex_accounts::tests::Fixture::new();
            client.channel.ctx.lock().unwrap().accounts = pool.0.clone();
            let pair = client.pair().await;
            client.login(&pair).await;
            let mut req = message(Op::Accounts, 2);
            req.headers.authorization = client.auth;
            let frame = Message::Req(req).encode(b"").unwrap();
            let reply = client.channel.dispatch(&frame).await.unwrap();
            let (Message::Res(res), _) = Message::decode(reply.bytes().unwrap()).unwrap() else {
                panic!()
            };
            assert_eq!(res.status, 200);
            let device = pair["device_id"].as_str().unwrap();
            {
                let mut hub = client.channel.ctx.lock().unwrap();
                match event {
                    "downgrade" => hub.change(device, Some("accounts")).unwrap(),
                    "revoke" => hub.change(device, None).unwrap(),
                    "replace" => {
                        approve(&mut hub, true);
                    }
                    "expire" => hub.id.as_mut().unwrap().devices[0].expires = now(),
                    _ => unreachable!(),
                }
            }
            if event == "replace" {
                assert!(reply.bytes().is_ok());
            } else {
                let denied = if event == "downgrade" { 403 } else { 401 };
                assert_eq!(reply.bytes().unwrap_err(), denied, "{event}");
            }
        }
    }

    fn payload() -> Vec<u8> {
        serde_json::to_vec(&json!({"project":"p","allowed":["Gpt"],"title":"请求","requirements":"检查","files":[],
            "steps":[{"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"检查"}]})).unwrap()
    }

    #[tokio::test]
    async fn private_meta_negotiates_without_changing_grants_or_legacy_shape() {
        let (mut client, _source, jobs) = open();
        let pair = client.pair().await;
        client.login(&pair).await;
        client.channel.ctx.lock().unwrap()
            .change(pair["device_id"].as_str().unwrap(), Some("tasks")).unwrap();
        let get = || Request::get("/api/v1/meta").header(header::AUTHORIZATION, &client.auth);
        let channel = &client.channel;
        let read = |req: Request| async move {
            let res = channel.call(req).await.unwrap();
            assert_eq!(res.status(), Status::OK);
            serde_json::from_slice::<Value>(&to_bytes(res.into_body(), 8192).await.unwrap()).unwrap()
        };
        let legacy = read(get().body(Body::empty()).unwrap()).await;
        assert_eq!(legacy["protocol_major"], 1);
        assert!(legacy.get("protocol_minor").is_none());
        assert_eq!(legacy["features"], json!(["tasks", "task_control", "accounts"]));

        let header = "x-harness-client";
        let offer = json!({"protocol_major":1, "protocol_minor":8, "future":true,
            "features":["tasks","future","task_control","interrupt","tasks"]});
        let negotiated = read(get().header("x-harness-protocol-major", "1")
            .header(header, offer.to_string()).body(Body::empty()).unwrap()).await;
        assert_eq!(negotiated["protocol_minor"], crate::mobile_protocol::PROTOCOL_MINOR);
        assert_eq!(negotiated["features"], json!(["tasks", "task_control", "interrupt"]));
        assert_eq!(negotiated["permissions"], legacy["permissions"]);
        assert!(!negotiated["permissions"].as_array().unwrap().contains(&json!("tasks")));
        let empty = json!({"protocol_major":1, "protocol_minor":1, "features":[]});
        let none = read(get().header(header, empty.to_string()).body(Body::empty()).unwrap()).await;
        assert_eq!(none["features"], json!([]));

        let other = json!({"protocol_major":2, "protocol_minor":0, "features":[]});
        for (builder, expected) in [
            (get().header(header, other.to_string()), Status::UPGRADE_REQUIRED),
            (get().header(header, "[]"), Status::BAD_REQUEST),
            (get().header(header, "{}"), Status::BAD_REQUEST),
            (get().header(header, "x".repeat(2049)), Status::BAD_REQUEST),
            (get().header(header, offer.to_string()).header(header, empty.to_string()), Status::BAD_REQUEST),
            (Request::get("/api/v1/tasks").header(header::AUTHORIZATION, &client.auth)
                .header("x-harness-protocol-major", "2"), Status::UPGRADE_REQUIRED),
            (Request::delete("/api/v1/devices/self").header(header::AUTHORIZATION, &client.auth)
                .header("x-harness-protocol-major", "2"), Status::UPGRADE_REQUIRED),
        ] {
            let res = client.channel.call(builder.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), expected);
        }
        assert_eq!(read(get().body(Body::empty()).unwrap()).await, legacy);
        assert!(jobs.try_recv().is_err());
    }

    #[tokio::test]
    async fn auth_read_reconnect_exact_replay_and_claim_once() {
        let (mut client, source, jobs) = open();
        assert_eq!(client.simple(Op::Meta, b"").await.0.status, 401);
        let pair = client.pair().await;
        let mut invalid = pair.clone();
        invalid["credential"] = json!("wrong");
        assert_eq!(
            client
                .simple(Op::Token, invalid.to_string().as_bytes())
                .await
                .0
                .status,
            401
        );
        client.login(&pair).await;
        let (info, meta) = client.simple(Op::Meta, b"").await;
        assert_eq!(info.status, 200);
        assert_eq!(meta["protocol_major"], 1);
        let filter = json!({"status":"completed"});
        let (list, data) = client.send(Op::Tasks, filter.clone(), json!({}), b"").await;
        assert_eq!(list.status, 200);
        assert!(data["items"][0]["id"].is_string());
        let conditional = json!({"If-None-Match":list.etag.unwrap()});
        assert_eq!(
            client
                .send(Op::Tasks, filter, conditional, b"")
                .await
                .0
                .status,
            304
        );

        let key = "a".repeat(32);
        let mut bytes = payload();
        let (result, accepted) = client.submit(&key, &bytes).await;
        assert_eq!(result.status, 202);
        let (job, epoch, device) = jobs.try_recv().unwrap();
        let old = client.reconnect();
        assert!(matches!(old.reconnect(), Err(Status::SERVICE_UNAVAILABLE)));
        let stale = Message::Req(message(Op::Token, 1))
            .encode(pair.to_string().as_bytes())
            .unwrap();
        assert!(matches!(
            old.dispatch(&stale).await,
            Err(Status::SERVICE_UNAVAILABLE)
        ));
        assert_eq!(client.simple(Op::Meta, b"").await.0.status, 401);
        client.login(&pair).await;
        assert_eq!(client.receipt(&key).await.1, accepted);
        assert_eq!(client.submit(&key, &bytes).await.1, accepted);
        bytes.push(b' ');
        assert_eq!(client.submit(&key, &bytes).await.0.status, 409);
        assert!(jobs.try_recv().is_err());
        let claim = || claim_queued(&old.ctx.service, epoch, &device, &source, &job, |_| Ok(()));
        assert!(claim().is_some());
        assert!(claim().is_none());
        assert_eq!(client.receipt(&key).await.1["state"], "done");
        assert_eq!(client.simple(Op::Unlink, b"").await.0.status, 204);
        assert_eq!(client.simple(Op::Meta, b"").await.0.status, 401);
        assert_eq!(
            client
                .simple(Op::Token, pair.to_string().as_bytes())
                .await
                .0
                .status,
            401
        );
    }

    #[tokio::test]
    async fn queued_claim_rechecks_device_permission_expiry_and_service_epoch() {
        for event in ["downgrade", "revoke", "expire", "replace", "restart"] {
            let (mut client, source, jobs) = open();
            let pair = client.pair().await;
            client.login(&pair).await;
            let key = "f".repeat(32);
            assert_eq!(client.submit(&key, &payload()).await.0.status, 202);
            let (job, epoch, device) = jobs.try_recv().unwrap();
            let service = client.channel.ctx.service.clone();
            {
                let mut hub = service.0.lock().unwrap();
                match event {
                    "downgrade" => hub.change(&device, Some("tasks")).unwrap(),
                    "revoke" => hub.change(&device, None).unwrap(),
                    "expire" => hub.id.as_mut().unwrap().devices[0].expires = now(),
                    "replace" => {
                        approve(&mut hub, true);
                    }
                    "restart" => {
                        hub.stop().unwrap();
                        assert!(hub.active.is_none());
                        hub.id.as_mut().unwrap().enabled = true;
                        hub.enable().unwrap();
                    }
                    _ => unreachable!(),
                }
            }
            if event == "restart" {
                let frame = Message::Req(message(Op::Token, 1))
                    .encode(pair.to_string().as_bytes())
                    .unwrap();
                assert!(matches!(
                    client.channel.dispatch(&frame).await,
                    Err(Status::SERVICE_UNAVAILABLE)
                ));
                client.channel = service.0.lock().unwrap().channel(service.clone());
                client.seq = 0;
                client.login(&pair).await;
                assert_eq!(client.simple(Op::Meta, b"").await.0.status, 200);
            } else if event == "replace" {
                assert_eq!(client.submit(&"e".repeat(32), &payload()).await.0.status, 202);
                assert!(claim_queued(&service, epoch, &device, &source, &job, |_| Ok(())).is_some());
                let state = source.lock().unwrap();
                assert_eq!(
                    state.persisted.operations[&format!("{device}:{key}")].state,
                    "done",
                    "{event}"
                );
                continue;
            } else {
                let expected = if event == "downgrade" { 403 } else { 401 };
                assert_eq!(client.submit(&key, &payload()).await.0.status, expected);
            }
            assert!(
                claim_queued(&service, epoch, &device, &source, &job, |_| Ok(())).is_none(),
                "{event}"
            );
            let state = source.lock().unwrap();
            assert_eq!(
                state.persisted.operations[&format!("{device}:{key}")].state,
                "rejected",
                "{event}"
            );
        }
    }

    #[tokio::test]
    async fn rate_window_survives_reconnect_and_counts_pairing() {
        let (mut client, _, _) = open();
        for _ in 0..6 {
            assert_eq!(
                client
                    .channel
                    .call(pair_request("{}".into()))
                    .await
                    .unwrap()
                    .status(),
                400
            );
        }
        client.reconnect();
        let limited = client
            .channel
            .call(pair_request("{}".into()))
            .await
            .unwrap();
        assert_eq!(limited.status(), 429);
        assert_eq!(limited.headers()[header::RETRY_AFTER], "60");
        for _ in 7..90 {
            assert_eq!(client.simple(Op::Meta, b"").await.0.status, 401);
        }
        client.reconnect();
        let res = client.simple(Op::Meta, b"").await.0;
        assert_eq!(res.status, 429);
        assert_eq!(res.retry_after, Some(60));
    }

    #[tokio::test]
    async fn usage_refresh_and_settings_receipts_use_service_permissions() {
        let (mut client, source, _) = open();
        let pool = crate::codex_accounts::tests::Fixture::new();
        client.channel.ctx.lock().unwrap().accounts = pool.0.clone();
        let pair = client.pair().await;
        client.login(&pair).await;
        let key = "d".repeat(32);
        let headers = json!({"Idempotency-Key":key});
        let body = br#"{"provider":"codex"}"#;
        let (res, _) = client
            .send(Op::UsageRefresh, json!({}), headers.clone(), body)
            .await;
        assert_eq!(res.status, 202);
        client.reconnect();
        client.login(&pair).await;
        timeout(Duration::from_secs(5), async {
            while source
                .lock()
                .unwrap()
                .persisted
                .operations
                .values()
                .any(|r| r.state == "accepted")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (_, receipt) = client.receipt(&key).await;
        assert_eq!(receipt["state"], "done");
        assert_eq!(
            client
                .send(Op::UsageRefresh, json!({}), headers.clone(), body)
                .await
                .1,
            receipt
        );
        assert_eq!(
            client
                .send(
                    Op::UsageRefresh,
                    json!({}),
                    headers,
                    br#"{ "provider":"codex"}"#
                )
                .await
                .0
                .status,
            409
        );
        let next = json!({"Idempotency-Key":"e".repeat(32)});
        let res = client.send(Op::UsageRefresh, json!({}), next, body).await.0;
        assert_eq!((res.status, res.retry_after), (429, Some(15)));
        client
            .channel
            .ctx
            .lock()
            .unwrap()
            .change(pair["device_id"].as_str().unwrap(), Some("accounts"))
            .unwrap();
        assert_eq!(client.receipt(&key).await.0.status, 403);
        assert_eq!(client.simple(Op::Accounts, b"").await.0.status, 403);
    }
}

async fn https(
    addr: std::net::SocketAddr,
    cert: &[u8],
    host: &str,
    method: &str,
    path: &str,
    bearer: &str,
    body: &str,
) -> Result<(u16, Value), std::io::Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.to_vec().into()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect(host.to_owned().try_into().unwrap(), tcp)
        .await?;
    let auth = if bearer.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {bearer}\r\n")
    };
    let request=format!("{method} /api/v1/{path} HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
    tls.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    tls.read_to_string(&mut reply).await?;
    let (header, body) = reply.split_once("\r\n\r\n").unwrap();
    Ok((
        header.split_whitespace().nth(1).unwrap().parse().unwrap(),
        serde_json::from_str(body).unwrap_or(Value::Null),
    ))
}

#[tokio::test]
async fn https_pair_exchange_meta_unlink_and_reject_untrusted_cert() {
    let (mut h, rx) = fixture();
    let pool = crate::codex_accounts::tests::Fixture::new();
    pool.accounts(&["private-a", "private-b"]);
    h.accounts = pool.0.clone();
    h.model_path = Some(pool.roles());
    let mut state = crate::runner::SharedInner::default();
    state.persisted = tasks::tests::fixture();
    state.capabilities = crate::capabilities::default_capabilities();
    state.persisted.projects[0].path = std::env::temp_dir().to_string_lossy().into();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runs = count.clone();
    h.save = |_| Ok(());
    h.queue = Some(Arc::new(move |job, _, _, _| {
        if job.is_some() {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let source = Arc::new(Mutex::new(state));
    h.task_source = Arc::downgrade(&source);
    let req = issue(&mut h);
    let body =
        json!({"token":req.token,"instance_id":req.instance_id,"nonce":req.nonce,"name":req.name})
            .to_string();
    let id = h.id.as_ref().unwrap();
    let cert = id.cert.clone();
    let tls = id.tls().unwrap();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let service = MobileAccess(Arc::new(Mutex::new(h)));
    let channel = service.0.lock().unwrap().channel(service.clone());
    let epoch = channel.ctx.epoch;
    let task = tokio::spawn(serve(listener, tls, channel, rx));
    let host = "127.0.0.1";
    let other = Identity::new(Ipv4Addr::LOCALHOST, host.into()).unwrap();
    assert!(https(addr, &other.cert, host, "GET", "meta", "", "")
        .await
        .is_err());
    assert!(https(addr, &cert, "wrong.invalid", "GET", "meta", "", "")
        .await
        .is_err());
    assert_eq!(
        https(addr, &cert, host, "GET", "meta", "", "")
            .await
            .unwrap()
            .0,
        401
    );
    assert_eq!(
        https(addr, &cert, host, "DELETE", "devices/self", "", "")
            .await
            .unwrap()
            .0,
        401
    );
    assert_eq!(
        https(addr, &cert, host, "GET", "meta?x=1", "", "")
            .await
            .unwrap()
            .0,
        400
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "pair", "", " ")
            .await
            .unwrap()
            .0,
        400
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "sessions/token", "", " ")
            .await
            .unwrap()
            .0,
        400
    );
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "POST",
            "sessions/token",
            "",
            &"x".repeat(2049)
        )
        .await
        .unwrap()
        .0,
        413
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "sessions/token", "", "{}")
            .await
            .unwrap()
            .0,
        400
    );
    let pending = https(addr, &cert, host, "POST", "pair", "", &body);
    let confirm = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let mut h = service.0.lock().unwrap();
            if let Some(p) = &h.pending {
                let request = p.request_id.clone();
                h.decide(&request, true, false, false).unwrap();
                break;
            }
        }
    };
    let (result, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pending, confirm)
    })
    .await
    .unwrap();
    let (code, pair) = result.unwrap();
    assert_eq!(code, 200);
    assert_eq!(
        https(addr, &cert, host, "POST", "pair", "", &body)
            .await
            .unwrap()
            .0,
        401
    );
    let login = json!({"device_id":pair["device_id"],"credential":pair["credential"]}).to_string();
    let (code, creds) = https(addr, &cert, host, "POST", "sessions/token", "", &login)
        .await
        .unwrap();
    assert_eq!(code, 200);
    let token = creds["access_token"].as_str().unwrap();
    let (code, info) = https(addr, &cert, host, "GET", "meta", token, "")
        .await
        .unwrap();
    assert_eq!(code, 200);
    assert_eq!(info["permissions"], json!(["view"]));
    let legacy_fields = info.as_object().unwrap().keys()
        .filter(|k| !matches!(k.as_str(), "alert_titles" | "alert_bodies")).count();
    assert_eq!(legacy_fields, 6);
    assert_eq!(
        info["features"],
        json!(["tasks", "task_control", "accounts"])
    );
    let (code, list) = https(
        addr,
        &cert,
        host,
        "GET",
        "tasks?status=completed",
        token,
        "",
    )
    .await
    .unwrap();
    assert_eq!(code, 200);
    let id = list["items"][0]["id"].as_str().unwrap();
    assert_eq!(info["alerts"], json!([[id, "completed", "0"]]));
    assert!(info["alert_titles"][id].is_string());
    assert_eq!(info["alert_bodies"][id], "审查通过，点按查看答复。");
    let conditional = format!("{token}\r\nIf-None-Match: \"{}\"", digest(list.to_string()));
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "GET",
            "tasks?status=completed",
            &conditional,
            ""
        )
        .await
        .unwrap()
        .0,
        304
    );
    for route in [
        format!("tasks/{id}"),
        format!("tasks/{id}/results?batch={id}"),
    ] {
        let (code, value) = https(addr, &cert, host, "GET", &route, token, "")
            .await
            .unwrap();
        assert_eq!(code, 200);
        assert!(!value.to_string().contains("DO_NOT_SEND"));
        serde_json::from_value::<crate::mobile_protocol::TaskPage>(json!({"data":value})).unwrap();
    }
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "GET",
            &format!("tasks/{id}/results?batch=wrong"),
            token,
            ""
        )
        .await
        .unwrap()
        .0,
        404
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "meta", token, "")
            .await
            .unwrap()
            .0,
        405
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "tasks", token, "")
            .await
            .unwrap()
            .0,
        403
    );
    let key = "a".repeat(32);
    let write_token = format!("{token}\r\nIdempotency-Key: {key}");
    let payload=json!({"project":"p","allowed":["Gpt"],"title":"请求","requirements":"检查","files":[],
        "steps":[{"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"检查"}]}).to_string();
    for path in [
        "tasks",
        "tasks/abc/pause",
        "tasks/abc/takeover",
        "tasks/abc/resume",
    ] {
        assert_eq!(
            https(addr, &cert, host, "POST", path, "", &payload)
                .await
                .unwrap()
                .0,
            401
        );
        assert_eq!(
            https(addr, &cert, host, "POST", path, &write_token, &payload)
                .await
                .unwrap()
                .0,
            403
        );
    }
    let device = pair["device_id"].as_str().unwrap().to_owned();
    service.0.lock().unwrap().grant_tasks(&device, false).unwrap();
    let (code, refreshed) = https(addr, &cert, host, "GET", "meta", token, "").await.unwrap();
    assert_eq!(code, 200);
    assert_eq!(refreshed["permissions"], json!(["view", "tasks"]));
    let catalog = https(addr, &cert, host, "GET", "catalog", token, "")
        .await
        .unwrap();
    assert_eq!(catalog.0, 200);
    serde_json::from_value::<crate::mobile_protocol::TaskPage>(json!({"data":catalog.1})).unwrap();
    let submit = || https(addr, &cert, host, "POST", "tasks", &write_token, &payload);
    let (one, two) = tokio::join!(submit(), submit());
    let (code, receipt) = one.unwrap();
    assert_eq!(code, 202);
    assert_eq!(two.unwrap(), (202, receipt.clone()));
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (code, recovered) =
        https(addr, &cert, host, "GET", &format!("operations/{key}"), token, "")
            .await
            .unwrap();
    assert_eq!(code, 200);
    assert_eq!(recovered, receipt);

    // Android reads the plugin response into TaskPage before returning it to the webview.
    let through_bridge = |data: &Value| {
        let page: crate::mobile_protocol::TaskPage =
            serde_json::from_value(json!({"data": data})).unwrap();
        serde_json::to_value(page).unwrap()["data"].take()
    };
    let session_id = receipt["session"].as_str().unwrap();
    assert!(!session_id.is_empty());
    for response in [&receipt, &recovered] {
        let bridged = through_bridge(response);
        assert_eq!(bridged["session"], session_id);
        assert_eq!(bridged["id"], receipt["id"]);
    }
    assert_eq!(
        https(addr, &cert, host, "POST", "tasks", &write_token, "{}")
            .await
            .unwrap()
            .0,
        409
    );
    let id = receipt["id"].as_str().unwrap();
    let route = format!("tasks/{id}/pause");
    let data = json!({"batch":id,"expected":1,"kind":"queued"}).to_string();
    let detail = https(addr, &cert, host, "GET", &format!("tasks/{id}"), token, "")
        .await
        .unwrap()
        .1;
    let bridged = through_bridge(&detail);
    assert_eq!(bridged["id"], id);
    assert_eq!(bridged["session_id"], session_id);
    assert_eq!(bridged["session"], detail["session"]);
    assert_ne!(bridged["session"], session_id);
    for (mut legacy, field) in [(receipt.clone(), "session"), (detail.clone(), "session_id")] {
        legacy.as_object_mut().unwrap().remove(field);
        let bridged = through_bridge(&legacy);
        assert_eq!(bridged["id"], id);
        assert!(bridged.get(field).is_none());
    }
    let request = |key: char, rev: &str| {
        format!(
            "{token}\r\nIdempotency-Key: {}\r\nIf-Match: \"{rev}\"",
            key.to_string().repeat(32)
        )
    };
    let rev = detail["revision"].as_str().unwrap();
    assert_eq!(
        https(addr, &cert, host, "POST", &route, &request('b', rev), &data)
            .await
            .unwrap()
            .0,
        200
    );
    assert_eq!(
        https(addr, &cert, host, "POST", &route, &request('c', rev), &data)
            .await
            .unwrap()
            .0,
        412
    );
    assert!(service.with_control(epoch, &device, |v| v));
    for (method, path) in [
        ("GET", "accounts"),
        ("GET", "models"),
        ("PATCH", "models/GPT"),
        ("PATCH", "accounts/codex/invalid"),
        ("POST", "accounts/usage-refresh"),
    ] {
        assert_eq!(
            https(addr, &cert, host, method, path, "", "")
                .await
                .unwrap()
                .0,
            401
        );
        assert_eq!(
            https(addr, &cert, host, method, path, token, "")
                .await
                .unwrap()
                .0,
            403
        );
    }
    service
        .0
        .lock()
        .unwrap()
        .id
        .as_mut()
        .unwrap()
        .devices[0]
        .permissions
        .push("accounts".into());
    let (code, pool_view) = https(addr, &cert, host, "GET", "accounts", token, "")
        .await
        .unwrap();
    assert_eq!(code, 200);
    assert!(!pool_view.to_string().contains("private-"));
    serde_json::from_value::<crate::mobile_protocol::TaskPage>(json!({"data":pool_view})).unwrap();
    let (code, models) = https(addr, &cert, host, "GET", "models", token, "")
        .await
        .unwrap();
    assert_eq!(code, 200);
    serde_json::from_value::<crate::mobile_protocol::TaskPage>(json!({"data":models})).unwrap();
    let change = format!(
        "accounts/codex/{}",
        pool_view["accounts"][0]["id"].as_str().unwrap()
    );
    let rev_pool = pool_view["revision"].as_str().unwrap();
    let patch_key = request('d', rev_pool);
    let move_once = || {
        https(
            addr,
            &cert,
            host,
            "PATCH",
            &change,
            &patch_key,
            r#"{"delta":1}"#,
        )
    };
    let (a, b) = tokio::join!(move_once(), move_once());
    let (code, saved) = a.unwrap();
    assert_eq!(code, 200);
    assert_eq!(saved["order"][0], pool_view["accounts"][1]["id"]);
    assert_eq!(b.unwrap(), (200, saved.clone()));
    let lookup = format!("operations/{}", "d".repeat(32));
    assert_eq!(
        https(addr, &cert, host, "GET", &lookup, token, "")
            .await
            .unwrap(),
        (200, saved)
    );
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "PATCH",
            &change,
            &patch_key,
            r#"{"enabled":false}"#
        )
        .await
        .unwrap()
        .0,
        409
    );
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "PATCH",
            &change,
            &request('e', rev_pool),
            r#"{"delta":1}"#
        )
        .await
        .unwrap()
        .0,
        412
    );
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "PATCH",
            "models/GPT",
            &request('f', rev_pool),
            r#"{"model":"gpt-6.3-astra","effort":"high"}"#
        )
        .await
        .unwrap()
        .0,
        412
    );
    // Keep the official query in flight while a second request joins. An empty
    // fixture cannot invoke an authenticated CLI or read a real account.
    pool.accounts(&[]);
    let refresh = "accounts/usage-refresh";
    let body = r#"{"provider":"codex"}"#;
    let gate = crate::usage::CODEX_REFRESH_LOCK.lock().await;
    for k in ['1', '2', '1'] {
        let (code, value) = https(addr, &cert, host, "POST", refresh, &request(k, ""), body)
            .await
            .unwrap();
        assert_eq!(code, 202);
        assert_eq!(value["id"], k.to_string().repeat(32));
        assert_eq!(value["state"], "accepted");
    }
    {
        let g = source.lock().unwrap();
        let count = g
            .persisted
            .operations
            .values()
            .filter(|r| r.id == "usage:codex")
            .count();
        assert_eq!(count, 2);
    }
    drop(gate);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while source
            .lock()
            .unwrap()
            .persisted
            .operations
            .values()
            .any(|r| r.id == "usage:codex" && r.state == "accepted")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("usage receipts did not finish");
    for k in ["1", "2"] {
        let route = format!("operations/{}", k.repeat(32));
        let (_, result) = https(addr, &cert, host, "GET", &route, token, "")
            .await
            .unwrap();
        assert_eq!(result["state"], "done");
    }
    assert_eq!(
        https(addr, &cert, host, "POST", refresh, &request('3', ""), body)
            .await
            .unwrap()
            .0,
        429
    );
    assert_eq!(
        https(
            addr,
            &cert,
            host,
            "POST",
            refresh,
            &request('4', ""),
            r#"{"provider":"other"}"#
        )
        .await
        .unwrap()
        .0,
        400
    );
    service
        .0
        .lock()
        .unwrap()
        .change(&device, Some("accounts"))
        .unwrap();
    assert_eq!(move_once().await.unwrap().0, 403);
    assert_eq!(
        https(addr, &cert, host, "GET", &lookup, token, "")
            .await
            .unwrap()
            .0,
        403
    );
    assert_eq!(
        https(addr, &cert, host, "GET", "models", token, "")
            .await
            .unwrap()
            .0,
        403
    );
    service
        .0
        .lock()
        .unwrap()
        .change(&device, Some("tasks"))
        .unwrap();
    assert!(!service.with_control(epoch, &device, |v| v));
    assert_eq!(submit().await.unwrap().0, 403);
    for path in ["tasks", "tasks/abc", "tasks/abc/results?batch=abc"] {
        assert_eq!(
            https(addr, &cert, host, "GET", path, "", "")
                .await
                .unwrap()
                .0,
            401
        );
    }
    for _ in 0..3 {
        assert_eq!(
            https(addr, &cert, host, "POST", "pair", "", "{}")
                .await
                .unwrap()
                .0,
            400
        );
    }
    assert_eq!(
        https(addr, &cert, host, "POST", "pair", "", "{}")
            .await
            .unwrap()
            .0,
        429
    );
    assert_eq!(
        https(addr, &cert, host, "DELETE", "devices/self", token, "")
            .await
            .unwrap()
            .0,
        204
    );
    assert_eq!(submit().await.unwrap().0, 401);
    assert_eq!(move_once().await.unwrap().0, 401);
    assert_eq!(
        https(addr, &cert, host, "GET", "accounts", token, "")
            .await
            .unwrap()
            .0,
        401
    );
    assert_eq!(
        https(addr, &cert, host, "GET", "meta", token, "")
            .await
            .unwrap()
            .0,
        401
    );
    assert_eq!(
        https(addr, &cert, host, "POST", "sessions/token", "", &login)
            .await
            .unwrap()
            .0,
        401
    );
    assert_eq!(
        https(addr, &cert, host, "GET", "tasks", &conditional, "")
            .await
            .unwrap()
            .0,
        401
    );
    service.0.lock().unwrap().stop().unwrap();
    task.await.unwrap();
}

#[test]
fn lan_multi_device_coexist_independent_scopes_limits_and_migration() {
    let (mut h, _rx) = fixture();
    let approve_named = |hub: &mut Hub, name: &str, tasks: bool, accounts: bool| {
        let mut req = issue(hub);
        req.name = name.into();
        let (_, mut rx) = hub.claim(req).unwrap();
        let request = hub.pending.as_ref().unwrap().request_id.clone();
        hub.decide(&request, true, tasks, accounts).unwrap();
        rx.try_recv().unwrap()
    };
    let phone = approve_named(&mut h, "RealPhone", true, false);
    let emu = approve_named(&mut h, "Pixel7-Emulator", false, false);
    let phone_id = phone["device_id"].as_str().unwrap().to_string();
    let emu_id = emu["device_id"].as_str().unwrap().to_string();
    let phone_h_old = login(&mut h, &phone);
    let emu_h = login(&mut h, &emu);

    // Refreshing one device's access token repeatedly rotates only its own tokens, never another device's.
    let mut phone_h = phone_h_old.clone();
    for _ in 0..6 {
        phone_h = login(&mut h, &phone);
    }
    assert_eq!(h.authorize(&phone_h_old, "view").err(), Some(Status::UNAUTHORIZED));
    assert!(h.authorize(&emu_h, "view").is_ok());
    assert_eq!(h.authorize(&emu_h, "tasks").err(), Some(Status::FORBIDDEN));
    assert!(h.authorize(&phone_h, "tasks").is_ok());

    let view = h.view();
    assert_eq!(view["max_devices"], MAX_DEVICES);
    assert_eq!(view["devices"].as_array().unwrap().len(), 2);
    assert_eq!(view["devices"][0]["name"], "RealPhone");
    assert_eq!(view["devices"][1]["name"], "Pixel7-Emulator");

    // Grant tasks only to emulator; revoke phone without affecting emulator.
    h.grant_tasks(&emu_id, false).unwrap();
    assert!(h.authorize(&emu_h, "tasks").is_ok());
    h.change(&phone_id, Some("tasks")).unwrap();
    assert_eq!(h.authorize(&phone_h, "tasks").err(), Some(Status::FORBIDDEN));
    assert!(h.authorize(&emu_h, "tasks").is_ok());
    h.change(&phone_id, None).unwrap();
    assert_eq!(h.authorize(&phone_h, "view").err(), Some(Status::UNAUTHORIZED));
    assert!(h.authorize(&emu_h, "tasks").is_ok());

    // Enforce MAX_DEVICES cap and allow pairing again after revoking one slot.
    let mut extras = vec![];
    for idx in 1..MAX_DEVICES {
        extras.push(approve_named(&mut h, &format!("Dev{idx}"), false, false));
    }
    assert_eq!(h.id.as_ref().unwrap().devices.len(), MAX_DEVICES);
    assert!(h.qr().is_err());
    h.change(extras[0]["device_id"].as_str().unwrap(), None).unwrap();
    assert!(h.qr().is_ok());
    approve_named(&mut h, "Replacement", false, false);
    h.id.as_mut().unwrap().devices[0].expires = now();
    assert_eq!(h.view()["devices"].as_array().unwrap().len(), MAX_DEVICES - 1);
    assert!(h.qr().is_ok());
    approve_named(&mut h, "NewPhone", false, false);

    // Legacy single-device JSON migrates cleanly into `devices`.
    let mut legacy_id = Identity::new(Ipv4Addr::LOCALHOST, "127.0.0.1".into()).unwrap();
    let legacy_cred = random_hex::<32>().unwrap();
    legacy_id.device = Some(Device {
        id: random_hex::<16>().unwrap(),
        name: String::new(),
        secret_hash: digest(&legacy_cred),
        expires: now() + 3600,
        permissions: vec!["view".into(), "tasks".into()],
    });
    let mut raw = serde_json::to_value(&legacy_id).unwrap();
    raw.as_object_mut().unwrap().remove("devices");
    let mut migrated: Identity = serde_json::from_value(raw).unwrap();
    migrated.normalize();
    assert!(migrated.device.is_none());
    assert_eq!(migrated.devices.len(), 1);
    assert_eq!(migrated.devices[0].permissions, ["view", "tasks"]);
    let first = migrated.devices[0].clone();
    migrated.device = Some(first.clone());
    migrated.devices.push(first.clone());
    migrated.devices.extend(h.id.unwrap().devices);
    migrated.devices[0].expires = now();
    migrated.normalize();
    assert_eq!(migrated.devices.len(), MAX_DEVICES);
    assert_eq!(migrated.devices.iter().map(|d| &d.id).collect::<std::collections::HashSet<_>>().len(), MAX_DEVICES);
    assert_eq!(migrated.devices.iter().filter(|d| d.id == first.id).count(), 1);
    assert!(migrated.devices.iter().all(|d| d.expires > now()));
}
