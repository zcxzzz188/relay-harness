use super::*;

use crate::mobile_protocol::transport::{Headers, Request};
use tls::phone::{Event, Phone};
const CH: Channel = [91; 16];

#[test]
fn relay_frame_spacing_leaves_room_across_second_boundaries() {
    // Delay up to 200 ms of traffic just before one fixed-second boundary.
    assert!(FRAME_GAP * 24 >= Duration::from_secs(1));
    for offset in 0..1000 {
        let mut count = 0;
        for i in 0..80 {
            let sent = offset + i * FRAME_GAP.as_millis() as usize;
            let arrived = if sent < 1000 { sent + 200 } else { sent };
            if arrived / 1000 == 1 { count += 1; }
        }
        assert!(count < 32);
    }
}

thread_local! {
    static DESKTOP_OFFSET: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

pub(super) fn desktop_now() -> i64 {
    crate::mobile_access::now() + DESKTOP_OFFSET.get()
}

#[test]
fn pairing_with_fast_and_slow_desktop_clocks() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    fn check(token: &str, expires: i64, ttl: i64) {
        let body = URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap();
        let claims: Value = parse(&body).unwrap();
        let relay_now = crate::mobile_access::now();
        let issued = claims["iat"].as_i64().unwrap();
        assert_eq!(claims["exp"], expires);
        assert_eq!(expires - issued, ttl);
        assert!(issued <= relay_now && expires > relay_now && expires <= relay_now + ttl);
    }
    for offset in [-5, 5, 8, 11, 20] {
        DESKTOP_OFFSET.set(offset);
        let mut d = fresh();
        let ticket = d.issue(Role::Desktop, now()).unwrap();
        check(&ticket.token, ticket.expires, 60);
        let (s, _display) = d.scan(&mem()).unwrap();
        check(&s.route_ticket, d.routes().candidate.unwrap().expires, 120);
        ack(&mut d);
        let mut phone = start(&mut d, &s);
        let Event(event, shown) = phone.feed(&pop(&mut d, Kind::Data)).unwrap();
        assert_eq!(event, 2);
        let pending = d.scan.as_ref().unwrap().pending.as_ref().unwrap();
        assert_eq!(&shown[..6], pending.code.as_bytes());
        let (request, code) = (pending.request.clone(), pending.code.clone());
        d.decide(&mem(), &request, &code, true, false, false)
            .unwrap();
        let route = d.routes().activating.unwrap();
        let until = route.until.unwrap();
        let relay_now = crate::mobile_access::now();
        assert!(relay_now < until && until <= relay_now + 120 && until - 120 < s.expires);
        let expires = route.expires;
        ack(&mut d);
        let Event(event, record) = phone.feed(&pop(&mut d, Kind::Data)).unwrap();
        assert_eq!(event, 3);
        let saved: Value = parse(&record).unwrap();
        let grant = &saved["grant"];
        assert_eq!(grant["activate_by"], until);
        check(
            grant["route_ticket"].as_str().unwrap(),
            expires,
            DEVICE_SECONDS,
        );
        phone.saved().unwrap();
        d.receive(&mem(), &phone.drain().unwrap()).unwrap();
        ack(&mut d);
        finish(&mut d, &mut phone);
        assert_eq!(d.routes().device.unwrap().expires, expires);
        DESKTOP_OFFSET.set(0);
    }
}

fn mem() -> Store {
    Store::Memory(Ok(()))
}
fn fail() -> Store {
    Store::Memory(Err("synthetic storage failure".into()))
}
fn fresh() -> Desk {
    let mut id = RemoteId::new(
        "wss://test.workers.dev/relay/v2".into(),
        "test.workers.dev".into(),
    )
    .unwrap();
    id.enabled = true;
    id.generation = 1;
    let mut d = Desk::new(id);
    d.test_connected();
    d.register(After::Ready).unwrap();
    ack(&mut d);
    d
}
fn pop(d: &mut Desk, kind: Kind) -> Vec<u8> {
    let b = d.out.remove(0);
    assert_eq!(Outer::decode(&b).unwrap().kind, kind);
    b
}
fn ack(d: &mut Desk) {
    let mut b = pop(d, Kind::Register);
    b[1] = Kind::Ready as u8;
    d.receive(&mem(), &b).unwrap()
}
fn drop_ack(d: &mut Desk) {
    let old = pop(d, Kind::Register);
    assert!(d.out.is_empty());
    let t = d.registering.as_ref().unwrap().sent;
    d.tick(&mem(), t + Duration::from_secs(2), now()).unwrap();
    assert_eq!(old, d.out[0]);
    ack(d);
    let mut duplicate = old;
    duplicate[1] = Kind::Ready as u8;
    let n = d.out.len();
    d.receive(&mem(), &duplicate).unwrap();
    assert_eq!(d.out.len(), n)
}
fn scan(d: &mut Desk) -> tls::Scan {
    let (s, mut rx) = d.scan(&mem()).unwrap();
    assert!(rx.try_recv().is_err());
    drop_ack(d);
    assert_eq!(rx.try_recv().unwrap()["expires"], s.expires);
    s
}
fn open(d: &mut Desk, route: &str, expires: i64) -> Vec<u8> {
    let b = serde_json::to_vec(
        &json!({"generation":d.id.generation,"route_id":route,"expires":expires}),
    )
    .unwrap();
    d.receive(&mem(), &frame(Kind::Open, CH, &b).unwrap())
        .unwrap();
    frame(Kind::Ready, CH, b"{}").unwrap()
}
fn connect(d: &mut Desk, p: &mut Phone, route: &str, exp: i64) {
    let ready = open(d, route, exp);
    assert_eq!(p.feed(&ready).unwrap().0, 1);
    let hello = p.drain().unwrap();
    d.receive(&mem(), &hello).unwrap();
    let response = pop(d, Kind::Data);
    assert_eq!(p.feed(&response).unwrap().0, 0);
    assert!(d.scan.as_ref().is_none_or(|s| s.pending.is_none()));
}
fn start(d: &mut Desk, s: &tls::Scan) -> Phone {
    let mut p = Phone::new(0, &serde_json::to_vec(&s).unwrap()).unwrap();
    let route = d.scan.as_ref().unwrap().route.clone();
    connect(d, &mut p, &route, d.scan.as_ref().unwrap().ticket.expires);
    let b = p.drain().unwrap();
    assert!(!b.windows(32).any(|w| w == s.token.as_bytes()));
    d.receive(&mem(), &b).unwrap();
    p
}
fn pending(d: &mut Desk) -> (Phone, String, String) {
    let s = scan(d);
    let mut p = start(d, &s);
    let Event(event, shown) = p.feed(&pop(d, Kind::Data)).unwrap();
    assert_eq!(event, 2);
    let check = d.scan.as_ref().unwrap().pending.as_ref().unwrap();
    assert_eq!(&shown[..6], check.code.as_bytes());
    (p, check.request.clone(), check.code.clone())
}
fn grant(d: &mut Desk) -> (Phone, Vec<u8>) {
    let (mut p, id, code) = pending(d);
    d.decide(&mem(), &id, &code, true, true, true).unwrap();
    assert_eq!(d.out.len(), 1);
    assert!(d.peers[&CH].access.is_none());
    drop_ack(d);
    let bytes = pop(d, Kind::Data);
    let Event(event, record) = p.feed(&bytes).unwrap();
    assert_eq!(event, 3);
    assert!(p.drain().unwrap().is_empty(), "ACTIVATE before local save");
    let secret = serde_json::from_slice::<Value>(&record).unwrap()["grant"]["credential"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!bytes.windows(64).any(|w| w == secret.as_bytes()));
    assert!(!serde_json::to_string(&d.id).unwrap().contains(&secret));
    (p, record)
}
fn restart(d: &Desk) -> Desk {
    let mut persisted: RemoteId =
        serde_json::from_slice(&serde_json::to_vec(&d.id).unwrap()).unwrap();
    persisted.generation += 1;
    let mut next = Desk::new(persisted);
    next.test_connected();
    next.register(After::Ready).unwrap();
    ack(&mut next);
    next
}
fn reconnect(d: &mut Desk, record: &[u8], op: i32) -> Phone {
    let b = d
        .id
        .candidate
        .as_ref()
        .or_else(|| d.id.devices.last())
        .unwrap()
        .clone();
    let mut phone = Phone::new(op, record).unwrap();
    connect(d, &mut phone, &b.route_id, b.device.expires);
    d.receive(&mem(), &phone.drain().unwrap()).unwrap();
    phone
}
fn finish(d: &mut Desk, p: &mut Phone) {
    assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 4);
    assert!(p.drain().unwrap().is_empty());
    p.saved().unwrap();
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    let Event(ev, b) = p.feed(&pop(d, Kind::Data)).unwrap();
    assert_eq!(ev, 5);
    let meta: DesktopMeta = parse(&b).unwrap();
    assert_eq!(meta.instance_id, d.id.id);
    assert_eq!(meta.protocol_minor, PROTOCOL_MINOR);
    assert_eq!(meta.features, ClientHello::current().features);
    assert!(d.peers[&CH].access.is_some());
}
fn paired() -> (Desk, Vec<u8>) {
    let mut d = fresh();
    let (mut p, record) = grant(&mut d);
    p.saved().unwrap();
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    drop_ack(&mut d);
    finish(&mut d, &mut p);
    (d, record)
}

fn handshake_request(d: &mut Desk, p: &mut Phone, op: Op) -> (Request, Vec<u8>) {
    let wire = p.drain().unwrap();
    let pipe = &mut d.peers.get_mut(&CH).unwrap().pipe;
    pipe.feed(Outer::decode(&wire).unwrap().payload).unwrap();
    let (Message::Req(req), body) = pipe.read().unwrap().unwrap() else {
        panic!("expected a handshake request")
    };
    assert_eq!(req.op, op);
    assert_eq!(req.protocol_major, Some(PROTOCOL_MAJOR));
    (req, body)
}

#[test]
fn relay_meta_negotiates_on_refresh_and_preserves_legacy_reply() {
    let (mut d, record) = paired();
    d.lost(CH).unwrap();
    let mut phone = reconnect(&mut d, &record, 2);
    let mut future = frame(Kind::Data, CH, b"future").unwrap();
    future[1] = 7;
    d.receive(&mem(), &future).unwrap();
    assert_eq!(phone.feed(&future).unwrap().0, 0);
    assert!(d.peers[&CH].access.is_some() && d.business.is_empty());
    assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 0);
    let mut hello = ClientHello::current();
    hello.features = vec!["tasks".into(), "future_feature".into()];
    let subset = serde_json::to_vec(&hello).unwrap();
    for body in [b"null".as_slice(), &[][..], subset.as_slice()] {
        let (req, original) = handshake_request(&mut d, &mut phone, Op::Meta);
        assert_eq!(original, serde_json::to_vec(&ClientHello::current()).unwrap());
        d.identity(&mem(), CH, req, body).unwrap();
        d.flush(CH).unwrap();
        let Event(event, data) = phone.feed(&pop(&mut d, Kind::Data)).unwrap();
        assert_eq!(event, 5);
        let meta: DesktopMeta = parse(&data).unwrap();
        if body == subset.as_slice() {
            assert_eq!(meta.protocol_minor, PROTOCOL_MINOR);
            assert_eq!(meta.features, ["tasks"]);
        } else {
            assert_eq!(meta.protocol_minor, 0);
            assert_eq!(meta.features, ["tasks", "task_control", "accounts"]);
        }
        phone.command(8, &[]).unwrap();
    }
    // Mismatched business major inside an otherwise valid v2 envelope.
    hello.protocol_major += 1;
    let (req, _) = handshake_request(&mut d, &mut phone, Op::Meta);
    d.identity(&mem(), CH, req, &serde_json::to_vec(&hello).unwrap())
        .unwrap();
    d.flush(CH).unwrap();
    assert!(matches!(
        phone.feed(&pop(&mut d, Kind::Data)),
        Err("incompatible")
    ));
    assert!(!d.id.devices.is_empty() && d.business.is_empty());
}

#[test]
fn relay_phone_uses_legacy_meta_until_token_refresh_and_filters_future_capabilities() {
    let (mut d, record) = paired();
    d.lost(CH).unwrap();
    let active = d.id.devices[0].clone();
    let mut phone = Phone::new(2, &record).unwrap();
    connect(&mut d, &mut phone, &active.route_id, active.device.expires);
    let reply = |d: &mut Desk, rid: &str, status: u16, data: Value| {
        let pipe = &mut d.peers.get_mut(&CH).unwrap().pipe;
        pipe.send(
            rid,
            |c| {
                Message::Res(Response {
                    seq: c.seq,
                    v: c.v,
                    rid: c.rid,
                    status,
                    etag: None,
                    retry_after: None,
                })
            },
            &data,
        )
        .unwrap();
        d.flush(CH).unwrap();
        pop(d, Kind::Data)
    };
    let (token, _) = handshake_request(&mut d, &mut phone, Op::Token);
    let legacy = json!({"access_token":random_hex::<32>().unwrap(),"expires_in":900});
    let event = phone.feed(&reply(&mut d, &token.rid, 200, legacy)).unwrap();
    assert_eq!(event.0, 0);
    let (req, body) = handshake_request(&mut d, &mut phone, Op::Meta);
    assert_eq!(body.as_slice(), b"null");
    let meta = json!({
        "instance_id":d.id.id, "receipt_scope":digest(&active.device.id),
        "protocol_major":PROTOCOL_MAJOR,"desktop_version":"2.1.0",
        "permissions":["view","future_permission"],"features":["tasks","future_feature"]
    });
    let Event(5, data) = phone.feed(&reply(&mut d, &req.rid, 200, meta)).unwrap() else {
        panic!("legacy desktop should remain usable")
    };
    let meta: DesktopMeta = parse(&data).unwrap();
    assert_eq!(meta.features, ["tasks"]);
    assert_eq!(meta.permissions, ["view"]);
    phone.command(8, &[]).unwrap();
    let (req, body) = handshake_request(&mut d, &mut phone, Op::Meta);
    assert_eq!(body.as_slice(), b"null");
    let event = phone
        .feed(&reply(&mut d, &req.rid, 401, Value::Null))
        .unwrap();
    assert_eq!(event.0, 0);
    d.receive(&mem(), &phone.drain().unwrap()).unwrap();
    assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 0);
    let (req, body) = handshake_request(&mut d, &mut phone, Op::Meta);
    assert_eq!(body, serde_json::to_vec(&ClientHello::current()).unwrap());
    d.identity(&mem(), CH, req, &body).unwrap();
    d.flush(CH).unwrap();
    assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 5);
}

#[tokio::test]
async fn runtime_drop_redials_after_failed_upgrade_and_stops_on_disable_or_manual_redial() {
    use tokio::time::{sleep, timeout};
    async fn wait_for(service: &MobileAccess, online: bool) {
        loop {
            let ready = {
                let hub = service.0.lock().unwrap();
                let d = hub.remote.as_ref().unwrap();
                if online {
                    d.status()["online"] == true && hub.warning.is_none()
                } else {
                    !d.connected && hub.warning.is_some()
                }
            };
            if ready {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
    for disable in [true, false] {
        timeout(Duration::from_secs(15), async {
            let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = relay::tests::local_tls(relay.local_addr().unwrap()).await;
            let (mut desk, _) = paired();
            let device = desk.routes().device.unwrap().route_id.to_owned();
            desk.disconnect();
            let mut hub = Hub::new(Ok(mem()));
            hub.remote = Some(desk);
            let attempt = hub.prepare_remote().unwrap();
            let first = attempt.1;
            let epoch = hub.epoch;
            let service = MobileAccess(Arc::new(Mutex::new(hub)));
            let task = tokio::spawn(maintain_remote(service.clone(), epoch, endpoint, attempt));
            for n in 0..=2 {
                let (tcp, _) = relay.accept().await.unwrap();
                if n == 1 {
                    drop(tcp);
                    continue;
                }
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let mut bytes = ws.next().await.unwrap().unwrap().into_data().to_vec();
                let frame = Outer::decode(&bytes).unwrap();
                assert_eq!(frame.kind, Kind::Register);
                let snapshot: Value = parse(frame.payload).unwrap();
                assert_eq!(snapshot["generation"], first + n);
                assert_eq!(snapshot["device"]["route_id"], device);
                assert_eq!(
                    service.0.lock().unwrap().remote.as_ref().unwrap().status()["online"],
                    false
                );
                bytes[1] = Kind::Ready as u8;
                ws.send(Ws::Binary(bytes.into())).await.unwrap();
                wait_for(&service, true).await;
                drop(ws);
                wait_for(&service, false).await;
            }
            {
                let mut hub = service.0.lock().unwrap();
                assert!(hub.epoch == epoch);
                if disable {
                    hub.remote_command(Manage::RemoteDisable).unwrap();
                } else {
                    hub.prepare_remote().unwrap();
                }
            }
            task.await.unwrap();
            let hub = service.0.lock().unwrap();
            let desk = hub.remote.as_ref().unwrap();
            assert_eq!(desk.connected, !disable);
            assert_eq!(desk.id.generation, first + if disable { 2 } else { 3 });
        })
        .await
        .unwrap();
    }
}

#[test]
fn lost_registration_ack_grant_and_phone_save_keep_old_device() {
    let (mut d, _) = paired();
    let old = d.id.devices[0].device.id.clone();
    for loss in ["GRANT", "save"] {
        d = restart(&d);
        let (mut p, id, code) = pending(&mut d);
        d.decide(&mem(), &id, &code, true, false, false).unwrap();
        drop_ack(&mut d);
        let bytes = pop(&mut d, Kind::Data);
        if loss == "save" {
            assert_eq!(p.feed(&bytes).unwrap().0, 3);
            assert!(p.drain().unwrap().is_empty());
        }
        assert_eq!(d.id.devices.len(), 1);
        assert_eq!(d.id.devices[0].device.id, old);
        d.lost(CH).unwrap();
        d.expire(&mem(), Instant::now() + WINDOW, now()).unwrap();
        assert!(d.id.candidate.is_none());
        assert_eq!(d.id.devices.len(), 1);
        assert_eq!(d.id.devices[0].device.id, old);
        assert!(d.routes().activating.is_none());
    }
}
#[test]
fn lost_activate_and_active_recover_after_restart_without_second_commit() {
    let (old, _) = paired();
    for loss in ["ACTIVATE", "ACTIVE"] {
        let mut d = restart(&old);
        let (mut p, record) = grant(&mut d);
        let new = d.id.candidate.clone().unwrap();
        let previous = d.id.devices[0].device.id.clone();
        p.saved().unwrap();
        let request = p.drain().unwrap();
        assert_eq!(d.id.devices.len(), 1);
        assert_eq!(d.id.devices[0].device.id, previous);
        if loss == "ACTIVE" {
            d.receive(&mem(), &request).unwrap();
            assert_eq!(d.out.len(), 1);
            drop_ack(&mut d);
            pop(&mut d, Kind::Data);
            assert!(d.id.candidate.is_none());
            d.expire(&mem(), Instant::now() + WINDOW, new.activate_by + 1)
                .unwrap();
        }
        d = restart(&d);
        let mut phone = reconnect(&mut d, &record, 1);
        if loss == "ACTIVATE" {
            drop_ack(&mut d)
        }
        finish(&mut d, &mut phone);
        assert_eq!(d.id.devices.len(), 2);
        assert_eq!(d.id.devices[0].device.id, previous);
        let active = d.id.devices[1].clone();
        assert_eq!(active.device.id, new.device.id);
        assert_eq!(active.route_id, new.route_id);
        assert_eq!(active.device.secret_hash, new.device.secret_hash);
        assert_eq!(active.grant_id, new.grant_id);
        assert!(d.routes().activating.is_none());
        d = restart(&d);
        d.id.devices[1].activate_by = now() - 1;
        let mut retry = Phone::new(1, &record).unwrap();
        connect(&mut d, &mut retry, &new.route_id, new.device.expires);
        d.receive(&fail(), &retry.drain().unwrap()).unwrap();
        assert!(d.registering.is_none());
        assert_eq!(retry.feed(&pop(&mut d, Kind::Data)).unwrap().0, 4);
        assert_eq!(d.id.devices[1].device.secret_hash, new.device.secret_hash);
    }
}
#[test]
fn old_wrong_expired_cancelled_and_disconnected_codes_fail_closed() {
    let mut d = fresh();
    let old = scan(&mut d);
    let new = scan(&mut d);
    assert_ne!(old.token, new.token);
    start(&mut d, &old);
    pop(&mut d, Kind::Close);
    assert!(d.scan.as_ref().unwrap().pending.is_none());
    let mut wrong = new.clone();
    wrong.token = random_hex::<16>().unwrap();
    start(&mut d, &wrong);
    pop(&mut d, Kind::Close);
    assert!(d.scan.as_ref().unwrap().pending.is_none());
    let (_, id, code) = pending(&mut d);
    assert!(d
        .decide(&mem(), "wrong", &code, true, false, false)
        .is_err());
    let wrong_code = if code == "000000" { "111111" } else { "000000" };
    assert!(d
        .decide(&mem(), &id, wrong_code, true, false, false)
        .is_err());
    assert!(d.scan.is_none() && d.peers.is_empty());
    ack(&mut d);
    for mode in ["reject", "timeout", "disconnect"] {
        let (_, id, code) = pending(&mut d);
        match mode {
            "reject" => d.decide(&mem(), &id, &code, false, false, false).unwrap(),
            "timeout" => d.expire(&mem(), Instant::now() + WINDOW, now()).unwrap(),
            _ => d.lost(CH).unwrap(),
        }
        assert!(d.decide(&mem(), &id, &code, true, false, false).is_err());
        assert!(d.scan.is_none() && d.id.candidate.is_none() && d.id.devices.is_empty());
        ack(&mut d)
    }
    let mut expired = old.clone();
    expired.expires = now() - 1;
    assert!(Phone::new(0, &serde_json::to_vec(&expired).unwrap()).is_err());
    assert!(Phone::new(0, &vec![b' '; 1025]).is_err());
}
#[test]
fn desktop_store_failures_never_emit_grant_or_replace_existing_device() {
    let (prior, _) = paired();
    let mut d = restart(&prior);
    let old = d.id.devices[0].device.id.clone();
    let (mut p, id, code) = pending(&mut d);
    assert!(d.decide(&fail(), &id, &code, true, true, true).is_err());
    assert!(d.id.candidate.is_none() && d.out.is_empty());
    d.decide(&mem(), &id, &code, true, true, true).unwrap();
    ack(&mut d);
    assert_eq!(p.feed(&pop(&mut d, Kind::Data)).unwrap().0, 3);
    p.saved().unwrap();
    d.receive(&fail(), &p.drain().unwrap()).unwrap();
    pop(&mut d, Kind::Close);
    assert!(d.out.is_empty());
    assert_eq!(d.id.devices.len(), 1);
    assert_eq!(d.id.devices[0].device.id, old);
    assert!(d.id.candidate.is_some());
    d = restart(&d);
    let cutoff = d.id.candidate.as_ref().unwrap().activate_by;
    d.expire(&mem(), Instant::now(), cutoff).unwrap();
    assert!(d.id.candidate.is_none());
    assert_eq!(d.id.devices.len(), 1);
    assert_eq!(d.id.devices[0].device.id, old);
}
#[test]
fn unactivated_cannot_exchange_read_write_or_unlink() {
    let mut d = fresh();
    let (_, record) = grant(&mut d);
    let grant: tls::Grant = serde_json::from_slice::<Value>(&record)
        .unwrap()
        .get("grant")
        .cloned()
        .map(serde_json::from_value)
        .unwrap()
        .unwrap();
    let proof = tls::Proof {
        device_id: grant.device_id,
        grant_id: grant.grant_id,
        credential: grant.credential,
    };
    for op in [
        Op::Token,
        Op::Meta,
        Op::Tasks,
        Op::Detail,
        Op::Results,
        Op::Catalog,
        Op::Receipt,
        Op::Accounts,
        Op::Models,
        Op::Dispatch,
        Op::Pause,
        Op::Resume,
        Op::Takeover,
        Op::AccountChange,
        Op::ModelChange,
        Op::UsageRefresh,
        Op::Unlink,
    ] {
        let req = Request {
            op,
            rid: random_hex::<16>().unwrap(),
            v: 2,
            seq: 1,
            protocol_major: Some(1),
            params: Default::default(),
            headers: Headers::default(),
        };
        assert!(d
            .identity(&mem(), CH, req, &serde_json::to_vec(&proof).unwrap())
            .is_err());
        assert!(d.id.devices.is_empty() && d.peers[&CH].access.is_none());
        assert!(d.business.is_empty());
    }
    let mut bad = proof;
    bad.credential = random_hex::<32>().unwrap();
    assert!(d.activate(&mem(), CH, "x".into(), bad).is_err());
    assert!(d.id.devices.is_empty());
    let mut resumed = restart(&d);
    reconnect(&mut resumed, &record, 2);
    pop(&mut resumed, Kind::Close);
    assert!(resumed.peers.is_empty());
}
#[test]
fn revoke_downgrade_and_authenticated_unlink_retire_routes_and_sessions() {
    let (mut d, record) = paired();
    let old = d.id.devices[0].clone();
    for scope in [Some("tasks"), Some("accounts"), None] {
        let mut other = restart(&d);
        let mut phone = reconnect(&mut other, &record, 2);
        phone.feed(&pop(&mut other, Kind::Data)).unwrap();
        let meta = phone.drain().unwrap();
        assert!(other.peers[&CH].access.is_some());
        other.change(&mem(), &old.device.id, scope, false).unwrap();
        assert!(other.peers.is_empty() && other.routes().device.is_none() && other.routes().devices.is_none());
        if let Some(s) = scope {
            assert!(!other.id.devices[0]
                .device
                .permissions
                .contains(&s.to_string()))
        }
        ack(&mut other);
        other.receive(&mem(), &meta).unwrap();
        pop(&mut other, Kind::Close);
        open(&mut other, &old.route_id, old.device.expires);
        pop(&mut other, Kind::Close);
        assert!(restart(&other).routes().device.is_none());
    }
    d.lost(CH).unwrap();
    let mut phone = reconnect(&mut d, &record, 3);
    phone.feed(&pop(&mut d, Kind::Data)).unwrap();
    d.receive(&mem(), &phone.drain().unwrap()).unwrap();
    assert!(d.id.devices.is_empty() && d.peers.is_empty() && d.routes().device.is_none());
    assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 6);
    ack(&mut d);
    open(&mut d, &old.route_id, old.device.expires);
    pop(&mut d, Kind::Close);
}
#[test]
fn fake_relay_wrong_cert_and_tampered_pending_never_display_code_or_leak_credentials() {
    let (prior, record) = paired();
    for (op, b) in [
        (0, serde_json::to_vec(&scan(&mut fresh())).unwrap()),
        (1, record.clone()),
        (2, record.clone()),
        (3, record),
    ] {
        let mut attacker = fresh();
        let mut p = Phone::new(op, &b).unwrap();
        let qr = scan(&mut attacker);
        let route = attacker.scan.as_ref().unwrap().route.clone();
        let ready = open(&mut attacker, &route, qr.expires);
        assert_eq!(p.feed(&ready).unwrap().0, 1);
        let hello = p.drain().unwrap();
        attacker.receive(&mem(), &hello).unwrap();
        assert!(p.feed(&pop(&mut attacker, Kind::Data)).is_err());
        let alert = p.drain().unwrap();
        assert!(alert.is_empty() || Outer::decode(&alert).unwrap().payload[0] == 21);
        assert!(alert.is_empty());
        assert!(p.feed(&ready).is_err() && p.saved().is_err());
        assert!(attacker.scan.as_ref().unwrap().pending.is_none());
    }
    let mut d = restart(&prior);
    let s = scan(&mut d);
    let mut p = start(&mut d, &s);
    let mut cipher = pop(&mut d, Kind::Data);
    *cipher.last_mut().unwrap() ^= 1;
    assert!(p.feed(&cipher).is_err());
    assert!(d.id.candidate.is_none());
    d.lost(CH).unwrap();
    assert!(d.scan.is_none());
}

#[test]
fn even_a_pinned_leaf_requires_the_exact_san_usage_and_validity() {
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose as Eku, KeyPair, KeyUsagePurpose};
    for fault in ["san", "client", "mixed", "usage", "expired", "future"] {
        let name = if fault == "san" {
            "other.harness.invalid"
        } else {
            tls::NAME
        };
        let mut params = CertificateParams::new(vec![name.into()]).unwrap();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![Eku::ServerAuth];
        let time = time::OffsetDateTime::now_utc();
        match fault {
            "client" => params.extended_key_usages = vec![Eku::ClientAuth],
            "mixed" => params.extended_key_usages.push(Eku::CodeSigning),
            "usage" => params.key_usages = vec![KeyUsagePurpose::KeyEncipherment],
            "expired" => params.not_after = time - time::Duration::days(1),
            "future" => params.not_before = time + time::Duration::days(1),
            _ => {}
        }
        let key = KeyPair::generate().unwrap();
        let leaf = params.self_signed(&key).unwrap();
        let mut server = tls::Pipe::server(leaf.der(), &key.serialize_der()).unwrap();
        let mut phone = tls::Pipe::client(&digest(leaf.der())).unwrap();
        server.feed(&phone.drain().unwrap()).unwrap();
        assert!(phone.feed(&server.drain().unwrap()).is_err(), "{fault}");
        assert!(!phone.verified());
        assert!(phone
            .send(&random_hex::<16>().unwrap(), Message::PairBegin, &())
            .is_err());
    }
}

#[test]
fn exporter_is_per_handshake_and_pending_cannot_be_replayed() {
    let mut d = fresh();
    let mut codes = vec![];
    let mut captured = None;
    for _ in 0..3 {
        let s = scan(&mut d);
        let mut p = start(&mut d, &s);
        let server = &d.peers[&CH].pipe;
        codes.push(
            server
                .code("id", "room", "request", "hash", "phone", "desktop")
                .unwrap(),
        );
        let response = pop(&mut d, Kind::Data);
        if let Some(bytes) = captured.as_deref() {
            assert!(p.feed(bytes).is_err());
            assert!(p.drain().unwrap().is_empty());
        }
        captured = Some(response);
        d.lost(CH).unwrap();
        ack(&mut d);
    }
    // Three independent sessions make a coincidental six-digit collision negligible.
    assert!(codes[1..].iter().any(|code| code != &codes[0]));
}

#[test]
fn timely_approval_survives_registration_retry_across_confirm_deadline() {
    let mut d = fresh();
    let s = scan(&mut d);
    // Advertise one final second of the monotonic scan window.
    d.scan.as_mut().unwrap().ticket.deadline = Instant::now() + Duration::from_secs(1);
    let mut p = start(&mut d, &s);
    let event = p.feed(&pop(&mut d, Kind::Data)).unwrap();
    assert!(event.1.ends_with(b":1"));
    let pending = d.scan.as_ref().unwrap().pending.as_ref().unwrap();
    let (id, code) = (pending.request.clone(), pending.code.clone());
    d.decide(&mem(), &id, &code, true, false, false).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    drop_ack(&mut d);
    assert!(d.decide(&mem(), &id, &code, true, false, false).is_err());
    assert_eq!(p.feed(&pop(&mut d, Kind::Data)).unwrap().0, 3);
    p.saved().unwrap();
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    ack(&mut d);
    finish(&mut d, &mut p);
}

#[test]
fn lost_channel_cannot_inherit_grant_on_a_reused_channel_number() {
    let mut d = fresh();
    let (_, id, code) = pending(&mut d);
    d.decide(&mem(), &id, &code, true, false, false).unwrap();
    let g = d.id.candidate.clone().unwrap();
    d.lost(CH).unwrap();
    open(&mut d, &g.route_id, g.device.expires);
    ack(&mut d);
    assert!(d.out.is_empty() && d.peers[&CH].access.is_none());
    assert!(d.id.devices.is_empty());
}

#[test]
fn lost_active_registration_ack_blocks_token_even_on_a_fresh_channel() {
    let mut d = fresh();
    let (mut p, record) = grant(&mut d);
    p.saved().unwrap();
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    let registration = pop(&mut d, Kind::Register);
    let committed = d.id.devices[0].clone();
    d.lost(CH).unwrap();
    reconnect(&mut d, &record, 2);
    pop(&mut d, Kind::Close);
    assert!(d.peers.is_empty() && d.acknowledged_devices.is_empty());
    let t = d.registering.as_ref().unwrap().sent;
    d.tick(&mem(), t + Duration::from_secs(2), now()).unwrap();
    assert_eq!(d.out, [registration]);
    ack(&mut d);
    assert!(d.out.is_empty());
    let mut retry = reconnect(&mut d, &record, 1);
    finish(&mut d, &mut retry);
    assert_eq!(
        d.id.devices[0].device.secret_hash,
        committed.device.secret_hash
    );
}

#[test]
fn registration_timeout_and_failed_phone_promotion_keep_the_same_commit_until_disable() {
    let mut d = fresh();
    let (mut p, record) = grant(&mut d);
    p.saved().unwrap();
    d.receive(&mem(), &p.drain().unwrap()).unwrap();
    let committed = serde_json::to_vec(&d.id.devices).unwrap();
    let snapshot = pop(&mut d, Kind::Register);
    let sent = d.registering.as_ref().unwrap().sent;
    for delay in [2, 4, 6] {
        d.tick(&mem(), sent + Duration::from_secs(delay), now())
            .unwrap();
        assert_eq!(pop(&mut d, Kind::Register), snapshot);
        assert!(d.out.is_empty() && d.peers[&CH].access.is_none());
    }
    assert_eq!(
        d.tick(&mem(), sent + Duration::from_secs(8), now())
            .unwrap_err(),
        WAIT
    );
    d.disconnect();
    assert!(d.peers.is_empty() && d.out.is_empty());

    d = restart(&d);
    let mut retry = reconnect(&mut d, &record, 1);
    assert_eq!(retry.feed(&pop(&mut d, Kind::Data)).unwrap().0, 4);
    // The phone lost its final storage write. No success callback, no token.
    assert!(retry.drain().unwrap().is_empty() && d.peers[&CH].access.is_none());
    d.lost(CH).unwrap();
    let mut retry = reconnect(&mut d, &record, 1);
    finish(&mut d, &mut retry);
    assert_eq!(serde_json::to_vec(&d.id.devices).unwrap(), committed);

    let mut hub = Hub::new(Ok(mem()));
    hub.remote = Some(d);
    let epoch = hub.epoch;
    hub.remote_command(Manage::RemoteDisable).unwrap();
    let disabled = hub.remote.unwrap();
    assert_eq!(hub.epoch.0, epoch.0 + 1);
    assert!(!disabled.connected && !disabled.id.enabled);
    assert!(disabled.peers.is_empty() && disabled.routes().device.is_none() && disabled.routes().devices.is_none());
    assert!(disabled.id.devices.is_empty() && disabled.id.candidate.is_none());
}

#[test]
fn wrong_or_missing_alpn_and_tls12_cannot_authenticate() {
    use rustls::{
        version::{TLS12, TLS13},
        ClientConfig, ClientConnection, RootCertStore,
    };
    use std::io::Cursor;
    let id = fresh().id;
    for (version, alpn) in [
        (&TLS12, vec![b"harness-remote/2".to_vec()]),
        (&TLS13, vec![b"harness-remote/1".to_vec()]),
        (&TLS13, vec![]),
    ] {
        let mut roots = RootCertStore::empty();
        roots.add(id.cert.clone().into()).unwrap();
        let mut cfg =
            ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
                .with_protocol_versions(&[version])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        cfg.alpn_protocols = alpn;
        let mut other =
            ClientConnection::new(Arc::new(cfg), tls::NAME.try_into().unwrap()).unwrap();
        let mut desk = tls::Pipe::server(&id.cert, &id.key).unwrap();
        let mut hello = vec![];
        other.write_tls(&mut hello).unwrap();
        if desk.feed(&hello).is_ok() {
            // The missing-ALPN case may only become visible after Finished.
            let mut reply = Cursor::new(desk.drain().unwrap());
            other.read_tls(&mut reply).unwrap();
            other.process_new_packets().unwrap();
            let mut finished = vec![];
            other.write_tls(&mut finished).unwrap();
            assert!(desk.feed(&finished).is_err());
        }
        assert!(!desk.verified());
        assert!(desk
            .send(&random_hex::<16>().unwrap(), Message::PairPending, &())
            .is_err());
    }
}

#[path = "remote_business_tests.rs"]
pub(in crate::mobile_access) mod business;

#[test]
fn activate_after_grant_survives_another_devices_pending_route_change() {
    for action in ["revoke", "unlink", "expire"] {
        let (mut d, _) = paired();
        let old = d.id.devices[0].device.id.clone();
        d.lost(CH).unwrap();
        let (mut phone, _) = grant(&mut d);
        let route = d.id.candidate.as_ref().unwrap().route_id.clone();
        phone.saved().unwrap();
        if action == "expire" {
            // receive() discovers the expiry in the same turn as ACTIVATE.
            d.id.devices[0].device.expires = now();
        } else {
            d.change(&mem(), &old, None, action == "unlink").unwrap();
        }
        d.receive(&mem(), &phone.drain().unwrap()).unwrap();
        assert!(d.peers.contains_key(&CH), "{action}");
        assert!(d.id.candidate.is_none());
        assert_eq!(d.id.devices.len(), 1);
        assert_eq!(d.id.devices[0].route_id, route);
        ack(&mut d); // stale snapshot still listed B as activating
        assert!(!d.acknowledged_devices.contains(&route));
        assert!(d.peers[&CH].access.is_none());
        assert_eq!(d.out.len(), 1);
        ack(&mut d);
        assert!(d.acknowledged_devices.contains(&route));
        finish(&mut d, &mut phone);
    }
}

#[test]
fn replacing_snapshot_keeps_only_live_pairing_replies_until_latest_ack() {
    const OLD: Channel = [10; 16];
    for stage in ["qr", "grant", "active", "expire", "cancel", "revoke-new"] {
        let (mut d, _) = paired();
        let old = d.id.devices[0].device.id.clone();
        let peer = d.peers.remove(&CH).unwrap();
        d.peers.insert(OLD, peer);
        if stage == "qr" {
            let (scan, mut display) = d.scan(&mem()).unwrap();
            d.change(&mem(), &old, None, false).unwrap();
            assert!(!d.peers.contains_key(&OLD));
            ack(&mut d);
            assert!(display.try_recv().is_err());
            ack(&mut d);
            assert_eq!(display.try_recv().unwrap()["expires"], scan.expires);
            continue;
        }
        let (mut phone, request, code) = pending(&mut d);
        d.decide(&mem(), &request, &code, true, true, true).unwrap();
        if stage == "grant" {
            d.change(&mem(), &old, Some("tasks"), false).unwrap();
            assert!(!d.peers.contains_key(&OLD));
            ack(&mut d);
            assert_eq!(d.out.len(), 1);
        }
        ack(&mut d);
        assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 3);
        phone.saved().unwrap();
        d.receive(&mem(), &phone.drain().unwrap()).unwrap();
        match stage {
            "grant" => {}
            "expire" => {
                d.id.devices[0].device.expires = now();
                d.expire(&mem(), Instant::now(), now()).unwrap();
            }
            "cancel" => d.cancel(&mem()).unwrap(),
            "revoke-new" => {
                let new = d.id.devices[1].device.id.clone();
                d.change(&mem(), &new, None, false).unwrap();
            }
            _ => d.change(&mem(), &old, None, false).unwrap(),
        }
        if stage != "grant" {
            ack(&mut d);
            assert_eq!(d.out.len(), 1);
        }
        ack(&mut d);
        if stage == "revoke-new" {
            assert!(d.out.is_empty() && !d.peers.contains_key(&CH));
            assert!(d.peers.contains_key(&OLD));
        } else {
            assert_eq!(d.peers.contains_key(&OLD), stage == "cancel");
            finish(&mut d, &mut phone);
        }
    }
}

fn synthetic_binding(template: &Binding, n: usize) -> Binding {
    let mut b = template.clone();
    b.device.id = format!("{n:032x}");
    b.route_id = format!("{:032x}", n + 100);
    b
}

#[test]
fn full_remote_slots_reject_scan_approval_and_activation_and_clear_candidate() {
    for stage in ["scan", "approval", "activation"] {
        let mut d = fresh();
        let (mut phone, request, code) = pending(&mut d);
        d.decide(&mem(), &request, &code, true, true, false).unwrap();
        let template = d.id.candidate.clone().unwrap();
        ack(&mut d);
        assert_eq!(phone.feed(&pop(&mut d, Kind::Data)).unwrap().0, 3);
        if stage != "activation" {
            d.cancel(&mem()).unwrap();
            ack(&mut d);
        }
        let pending = (stage == "approval").then(|| pending(&mut d));
        d.id.devices = (0..MAX_DEVICES).map(|n| synthetic_binding(&template, n)).collect();
        d.id.devices[0].route_id.clear();
        if let Some((_, request, code)) = pending {
            assert!(d.decide(&mem(), &request, &code, true, true, false).unwrap_err().contains("上限"));
            ack(&mut d);
        } else if stage == "activation" {
            phone.saved().unwrap();
            d.receive(&mem(), &phone.drain().unwrap()).unwrap();
            ack(&mut d);
            pop(&mut d, Kind::Close);
        }
        assert!(d.scan.is_none() && d.id.candidate.is_none() && d.deadline.is_none());
        assert!(d.routes().activating.is_none() && d.peers.is_empty());
        assert_eq!(d.id.devices.len(), MAX_DEVICES);
        assert!(d.scan(&mem()).is_err());
        let retired = d.id.devices[0].device.id.clone();
        d.change(&mem(), &retired, None, false).unwrap();
        ack(&mut d);
        assert!(d.scan(&mem()).is_ok());
    }
}

#[test]
fn clock_rollback_defers_routes_without_erasing_bindings_on_reload() {
    let (mut d, _) = paired();
    d.lost(CH).unwrap();
    let (_, record) = grant(&mut d);
    let original = serde_json::to_value((&d.id.devices, &d.id.candidate)).unwrap();
    DESKTOP_OFFSET.set(-60);
    let mut hub = Hub::new(Ok(mem()));
    hub.remote = Some(restart(&d));
    let paused = hub.remote.as_ref().unwrap();
    assert_eq!(serde_json::to_value((&paused.id.devices, &paused.id.candidate)).unwrap(), original);
    assert!(paused.routes().device.is_none() && paused.routes().activating.is_none());
    assert!(paused.acknowledged_devices.is_empty());
    assert!(hub.view()["error"].as_str().unwrap().contains("校准"));
    // Reload the saved identity a second time before correcting the clock.
    let mut d = restart(hub.remote.as_ref().unwrap());
    DESKTOP_OFFSET.set(0);
    d.tick(&mem(), Instant::now(), now()).unwrap();
    assert!(d.acknowledged_devices.is_empty());
    ack(&mut d);
    assert!(d.acknowledged_devices.contains(&d.id.devices[0].route_id));
    assert_eq!(serde_json::to_value((&d.id.devices, &d.id.candidate)).unwrap(), original);
    let mut phone = reconnect(&mut d, &record, 1);
    ack(&mut d);
    finish(&mut d, &mut phone);
    assert_eq!(d.id.devices.len(), 2);
}

#[test]
fn clock_correction_before_ack_does_not_authorize_an_omitted_route() {
    let (mut d, _) = paired();
    let recent = d.id.devices[0].route_id.clone();
    let mut older = synthetic_binding(&d.id.devices[0], 1);
    older.device.expires -= 3600;
    let unaffected = older.route_id.clone();
    d.id.devices.push(older);
    DESKTOP_OFFSET.set(-60);
    let mut d = restart(&d);
    assert_eq!(d.routes().device.unwrap().route_id, unaffected);
    assert!(d.acknowledged_devices.contains(&unaffected));
    assert!(!d.acknowledged_devices.contains(&recent));
    d.refresh_routes().unwrap();
    DESKTOP_OFFSET.set(0);
    ack(&mut d);
    assert!(d.acknowledged_devices.contains(&unaffected));
    assert!(!d.acknowledged_devices.contains(&recent));
    assert!(d.clock_warning().is_none());
    ack(&mut d);
    assert!(d.acknowledged_devices.contains(&recent));
    assert!(d.acknowledged_devices.contains(&unaffected));
}

#[test]
fn mixed_storage_and_snapshot_filter_duplicates_expired_and_overflow() {
    let (mut d, _) = paired();
    let template = d.id.devices[0].clone();
    let mut retired = synthetic_binding(&template, 30);
    retired.route_id.clear();
    let mut expired = synthetic_binding(&template, 0);
    expired.device.expires = now();
    let mut duplicate = synthetic_binding(&template, 20);
    duplicate.route_id = template.route_id.clone();
    let mut invalid = synthetic_binding(&template, 21);
    invalid.route_id = "bad".into();
    d.id.devices.extend([retired, expired, duplicate, template.clone(), invalid]);
    d.id.devices.extend((0..MAX_DEVICES).map(|i| synthetic_binding(&template, i)));
    d.id.active = Some(synthetic_binding(&template, 40));
    d.id.candidate = Some(template.clone());
    for _ in 0..2 {
        let snapshot = d.routes();
        assert_eq!(snapshot.devices.as_ref().unwrap().len(), MAX_DEVICES);
        assert!(snapshot.activating.is_none());
        frame(Kind::Register, SLOTS, &serde_json::to_vec(&snapshot).unwrap()).unwrap();
        d.id.normalize(now());
        assert!(d.id.candidate.is_none() && d.id.active.is_none());
        assert_eq!(d.id.devices.len(), MAX_DEVICES);
        assert!(d.id.devices.iter().all(|b| b.valid_route(now())));
        assert_eq!(d.id.devices[1].device.id, format!("{:032x}", 0));
    }
    d.id.devices.truncate(1);
    d.id.candidate = Some(template);
    d.id.normalize(now());
    assert!(d.id.candidate.is_none());
}

#[test]
fn route_budgets_expire_and_disconnect_without_reset_on_phone_redial() {
    let (mut d, _) = paired();
    let route = d.id.devices[0].route_id.clone();
    d.lost(CH).unwrap();
    assert!(d.route_rates.contains_key(&route));
    let t = Instant::now();
    d.route_rates.insert("temporary".into(), (t - Duration::from_secs(60), 1, 0));
    d.expire(&mem(), t, now()).unwrap();
    assert_eq!(d.route_rates.len(), 1);
    assert!(d.route_rates.contains_key(&route));
    d.disconnect();
    assert!(d.route_rates.is_empty());
}

#[test]
fn remote_multi_device_coexist_without_eviction_and_revoke_independently() {
    const CH_A: Channel = [11; 16];
    const CH_B: Channel = [22; 16];

    let open_ch = |d: &mut Desk, ch: Channel, route: &str, expires: i64| {
        let b = serde_json::to_vec(
            &json!({"generation":d.id.generation,"route_id":route,"expires":expires}),
        )
        .unwrap();
        d.receive(&mem(), &frame(Kind::Open, ch, &b).unwrap())
            .unwrap();
        frame(Kind::Ready, ch, b"{}").unwrap()
    };
    let connect_ch = |d: &mut Desk, ch: Channel, p: &mut Phone, route: &str, exp: i64| {
        let ready = open_ch(d, ch, route, exp);
        assert_eq!(p.feed(&ready).unwrap().0, 1);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
    };
    let pair_on = |d: &mut Desk, ch: Channel, tasks: bool, accounts: bool| -> (Phone, Vec<u8>, String) {
        let s = scan(d);
        let mut p = Phone::new(0, &serde_json::to_vec(&s).unwrap()).unwrap();
        let route = d.scan.as_ref().unwrap().route.clone();
        connect_ch(d, ch, &mut p, &route, d.scan.as_ref().unwrap().ticket.expires);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 2);
        let check = d.scan.as_ref().unwrap().pending.as_ref().unwrap();
        let (req, code) = (check.request.clone(), check.code.clone());
        d.decide(&mem(), &req, &code, true, tasks, accounts).unwrap();
        ack(d);
        let Event(3, record) = p.feed(&pop(d, Kind::Data)).unwrap() else { panic!() };
        p.saved().unwrap();
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        ack(d);
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 4);
        p.saved().unwrap();
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 0);
        d.receive(&mem(), &p.drain().unwrap()).unwrap();
        assert_eq!(p.feed(&pop(d, Kind::Data)).unwrap().0, 5);
        let id = d.id.devices.last().unwrap().device.id.clone();
        (p, record, id)
    };

    let mut d = fresh();
    let (mut phone_a, _rec_a, id_a) = pair_on(&mut d, CH_A, true, false);
    assert!(d.routes().device.is_some() && d.routes().devices.is_none());

    // Pair emulator while real phone remains connected on CH_A.
    let (mut phone_b, _rec_b, id_b) = pair_on(&mut d, CH_B, false, false);
    assert!(d.routes().device.is_none());
    assert_eq!(d.routes().devices.as_ref().unwrap().len(), 2);
    assert!(d.peers.contains_key(&CH_A) && d.peers.contains_key(&CH_B));
    assert_eq!(d.status()["devices"].as_array().unwrap().len(), 2);
    assert_eq!(d.status()["devices"][0]["online"], true);
    assert_eq!(d.status()["devices"][1]["online"], true);

    // Both phones stay online and receive isolated permissions and receipt scopes.
    phone_a.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_a.drain().unwrap()).unwrap();
    let Event(5, meta_a_bytes) = phone_a.feed(&pop(&mut d, Kind::Data)).unwrap() else { panic!() };
    let meta_a: DesktopMeta = parse(&meta_a_bytes).unwrap();
    assert_eq!(meta_a.permissions, ["view", "tasks"]);
    assert_eq!(meta_a.receipt_scope, Some(digest(&id_a)));

    phone_b.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_b.drain().unwrap()).unwrap();
    let Event(5, meta_b_bytes) = phone_b.feed(&pop(&mut d, Kind::Data)).unwrap() else { panic!() };
    let meta_b: DesktopMeta = parse(&meta_b_bytes).unwrap();
    assert_eq!(meta_b.permissions, ["view"]);
    assert_eq!(meta_b.receipt_scope, Some(digest(&id_b)));

    // Grant tasks to emulator independently.
    d.grant_tasks(&mem(), &id_b).unwrap();
    phone_b.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_b.drain().unwrap()).unwrap();
    let Event(5, meta_b2) = phone_b.feed(&pop(&mut d, Kind::Data)).unwrap() else { panic!() };
    assert_eq!(parse::<DesktopMeta>(&meta_b2).unwrap().permissions, ["view", "tasks"]);

    // Rate limiting one phone does not throttle the other phone.
    let route_a = d.id.devices[0].route_id.clone();
    d.route_rates.insert(route_a, (Instant::now(), 90, 0));
    phone_a.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_a.drain().unwrap()).unwrap();
    assert_eq!(phone_a.feed(&pop(&mut d, Kind::Data)).unwrap().0, 8);
    phone_b.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_b.drain().unwrap()).unwrap();
    assert_eq!(phone_b.feed(&pop(&mut d, Kind::Data)).unwrap().0, 5);

    // Revoking phone A leaves phone B connected and shrinks snapshot back to single `device`.
    d.change(&mem(), &id_a, None, false).unwrap();
    ack(&mut d);
    assert!(!d.peers.contains_key(&CH_A) && d.peers.contains_key(&CH_B));
    assert_eq!(d.id.devices.len(), 1);
    assert_eq!(d.routes().device.unwrap().route_id, d.id.devices[0].route_id);
    assert!(d.routes().devices.is_none());
    phone_b.command(8, &[]).unwrap();
    d.receive(&mem(), &phone_b.drain().unwrap()).unwrap();
    assert_eq!(phone_b.feed(&pop(&mut d, Kind::Data)).unwrap().0, 5);

    // Enforce MAX_DEVICES cap (reset 6/min anti-bruteforce pairing rate window for the synthetic loop).
    for idx in 1..MAX_DEVICES {
        d.pair_rates = (Instant::now(), 0);
        let ch = [100 + idx as u8; 16];
        let _ = pair_on(&mut d, ch, false, false);
    }
    assert_eq!(d.id.devices.len(), MAX_DEVICES);
    assert!(d.scan(&mem()).is_err());

    // Legacy single-`active` RemoteId migrates seamlessly into `devices`.
    let mut legacy = RemoteId::new(
        "wss://test.workers.dev/relay/v2".into(),
        "test.workers.dev".into(),
    )
    .unwrap();
    legacy.active = Some(d.id.devices[0].clone());
    let mut raw = serde_json::to_value(&legacy).unwrap();
    raw.as_object_mut().unwrap().remove("devices");
    let loaded: RemoteId = serde_json::from_value(raw).unwrap();
    let migrated = Desk::new(loaded);
    assert!(migrated.id.active.is_none());
    assert_eq!(migrated.id.devices.len(), 1);
    assert_eq!(migrated.id.devices[0].device.id, d.id.devices[0].device.id);
}
