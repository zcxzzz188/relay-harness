use super::*;
use crate::mobile_access::now;
use crate::mobile_access::storage::Identity;
use std::{net::Ipv4Addr, path::Path, process::Stdio};
use tokio::{
    io::copy_bidirectional,
    net::TcpListener,
    process::{Child, Command},
    time::sleep,
};

const HOST: &str = "relay.probe.invalid";

#[test]
fn production_endpoint_is_exact_and_public_only() {
    let host = "demo.workers.dev";
    for url in [
        "wss://demo.workers.dev/relay/v2",
        "wss://demo.workers.dev:443/relay/v2",
    ] {
        assert!(Endpoint::new(url, host, Proxy::System).is_ok());
    }
    for url in [
        "ws://demo.workers.dev/relay/v2",
        "wss://demo.workers.dev/relay/v2?x",
        "wss://demo.workers.dev/relay/v2#",
        "wss://demo.workers.dev:8443/relay/v2",
        "wss://user@demo.workers.dev/relay/v2",
        "wss://other.workers.dev/relay/v2",
    ] {
        assert!(Endpoint::new(url, host, Proxy::Direct).is_err());
    }
    for host in [
        HOST,
        "127.0.0.1",
        "127.1",
        "localhost",
        "host.local",
        "host.lan",
        "[::1]",
        "a..b",
    ] {
        assert!(Endpoint::new(&format!("wss://{host}{PATH}"), host, Proxy::Direct).is_err());
    }
    for ip in [
        "0.0.0.0",
        "127.0.0.1",
        "10.1.2.3",
        "169.254.169.254",
        "172.16.0.1",
        "192.168.1.1",
        "192.0.2.10",
        "100.64.0.1",
        "224.0.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "fd00::1",
        "fe80::1",
        "2001:db8::2",
    ] {
        assert!(!public_ip(ip.parse().unwrap()), "{ip}");
    }
    assert!(public_ip("1.1.1.1".parse().unwrap()));
    assert!(public_ip("2606:4700:4700::1111".parse().unwrap()));
}

async fn listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

#[test]
fn windows_https_proxy_selection() {
    let uri = format!("https://{HOST}{PATH}").parse().unwrap();
    assert!(windows_bypass(HOST, "<local>; RELAY.probe.invalid:443"));
    assert!(windows_bypass(HOST, "other.invalid;*.probe.invalid"));
    assert!(!windows_bypass(
        HOST,
        "<local>;*.relay.probe.invalid;probe.invalid"
    ));
    for value in [
        "127.0.0.1:8123",
        "http=127.0.0.1:8122;https=127.0.0.1:8123",
        "https=127.0.0.1:8123",
        " HTTPS = http://127.0.0.1:8123/ ; http=127.0.0.1:8122;",
    ] {
        assert_eq!(
            select_https_proxy(&uri, value, "other.invalid"),
            Ok(Some(("127.0.0.1".into(), 8123)))
        );
        assert_eq!(
            select_https_proxy(&uri, value, "other.invalid,probe.invalid"),
            Ok(None)
        );
    }
    for value in [
        "",
        "https=",
        "http=host:80;https=:8123",
        "https=host:bad",
        "https=host:65536",
        "https=host:0",
        "https=[::1]other:8123",
        "https=*:8123",
        "http=host:80",
        "https=host:123;https=other:456",
        "https=socks5://host:123",
        "https=http://user:pass@host:123",
    ] {
        assert_eq!(
            select_https_proxy(&uri, value, ""),
            Err(Failure::Proxy),
            "{value}"
        );
    }
}

// Run the real System branch with per-child settings, without mutating the
// registry or sharing proxy variables with concurrently running LAN tests.
#[cfg(windows)]
#[tokio::test]
async fn windows_system_proxy_dials_only_the_selected_listener() {
    if let Ok(dest) = std::env::var("RELAY_TEST_DEST") {
        let dest: SocketAddr = dest.parse().unwrap();
        assert!(dest.ip().is_loopback());
        let ep = Endpoint {
            host: HOST.into(),
            proxy: Proxy::System,
            local: Some((dest, vec![].into())),
        };
        match std::env::var("RELAY_TEST_CASE").unwrap().as_str() {
            "invalid" => assert_eq!(ep.dial().await.unwrap_err(), Failure::Proxy),
            "bypass" => assert_eq!(ep.dial().await.unwrap().peer_addr().unwrap(), dest),
            "407" => {
                let ticket = Signer::ephemeral()
                    .unwrap()
                    .issue_at(HOST, &random_hex::<16>().unwrap(), Role::Desktop, 1, now())
                    .unwrap();
                let error = ProbeDesktop::connect(&ep, &ticket).await.err().unwrap();
                assert_eq!(error.stage, Failure::ProxyAuth);
                assert!(error.elapsed >= Duration::from_millis(10));
            }
            _ => {
                let peer = ep.dial().await.unwrap().peer_addr().unwrap();
                assert_eq!(peer.to_string(), std::env::var("RELAY_TEST_PEER").unwrap());
            }
        }
        return;
    }

    let http = listener().await;
    let https = listener().await;
    let direct = listener().await;
    let wrong = http.local_addr().unwrap();
    let expected = https.local_addr().unwrap();
    let dest = direct.local_addr().unwrap();
    let split = format!("http={wrong};https={expected}");
    for (case, server) in [
        ("single", expected.to_string()),
        ("split", split.clone()),
        ("https", format!("https={expected}")),
        ("407", split.clone()),
        ("invalid", format!("http={wrong};https=127.0.0.1:bad")),
        ("bypass", split),
    ] {
        let exe = std::env::current_exe().unwrap();
        let mut cmd = child(exe.to_str().unwrap());
        cmd.args([
            "--exact",
            "mobile_access::relay::tests::windows_system_proxy_dials_only_the_selected_listener",
            "--nocapture",
        ])
        .env("RELAY_TEST_CASE", case)
        .env("RELAY_TEST_DEST", dest.to_string())
        .env("RELAY_TEST_PEER", expected.to_string())
        .env("HTTPS_PROXY", server)
        .env("ALL_PROXY", wrong.to_string())
        .env(
            "NO_PROXY",
            if case == "bypass" {
                HOST
            } else {
                "other.invalid"
            },
        );
        let reply = async {
            if case == "invalid" {
                return;
            }
            if case == "bypass" {
                direct.accept().await.unwrap();
                return;
            }
            let (mut client, _) = https.accept().await.unwrap();
            let connect = format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n");
            let mut buf = vec![0; connect.len()];
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, connect.as_bytes());
            if case == "407" {
                sleep(Duration::from_millis(25)).await;
                client
                    .write_all(b"HTTP/1.1 407 Auth Required\r\n\r\n")
                    .await
                    .unwrap();
            } else {
                client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            }
        };
        timeout(DEADLINE, async {
            tokio::select! {
                _ = http.accept() => panic!("{case}: used HTTP proxy"),
                _ = direct.accept(), if case != "bypass" => panic!("{case}: went direct"),
                _ = https.accept(), if matches!(case, "invalid" | "bypass") => panic!("{case}: used HTTPS proxy"),
                () = async {
                    let (status, ()) = tokio::join!(cmd.status(), reply);
                    assert!(status.unwrap().success(), "{case}");
                } => {}
            }
        }).await.unwrap();
    }
}

async fn proxy(target: Option<SocketAddr>) -> Proxy {
    let server = listener().await;
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut client, _) = server.accept().await.unwrap();
        let expected = format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n");
        let mut buf = vec![0; expected.len()];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, expected.as_bytes());
        if let Some(addr) = target {
            let mut upstream = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = copy_bidirectional(&mut client, &mut upstream).await;
        } else {
            client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        }
    });
    Proxy::Connect("127.0.0.1".into(), port)
}

#[tokio::test]
async fn required_proxy_never_falls_back_on_407() {
    let endpoint = Endpoint::new(
        "wss://demo.workers.dev/relay/v2",
        "demo.workers.dev",
        Proxy::Direct,
    )
    .unwrap();
    let endpoint = Endpoint {
        host: HOST.into(),
        proxy: proxy(None).await,
        ..endpoint
    };
    assert_eq!(endpoint.dial().await.unwrap_err(), Failure::ProxyAuth);
}

#[tokio::test]
async fn proxy_auth_with_same_packet_body() {
    let server = listener().await;
    let proxy = Proxy::Connect("127.0.0.1".into(), server.local_addr().unwrap().port());
    let ep = Endpoint::new("wss://demo.workers.dev/relay/v2", "demo.workers.dev", proxy).unwrap();
    let reply = async {
        let (mut client, _) = server.accept().await.unwrap();
        let mut request = [0; 512];
        assert!(client.read(&mut request).await.unwrap() > 0);
        client
            .write_all(b"HTTP/1.1 407 Auth Required\r\nContent-Length: 4\r\n\r\nbody")
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(ep.dial(), reply);
    assert_eq!(result.unwrap_err(), Failure::ProxyAuth);
}

fn child(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear().stdin(Stdio::null()).kill_on_drop(true);
    for key in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "SystemDrive",
        "ComSpec",
        "PATHEXT",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd
}

// Both external connections use WSS with an in-memory, test-only trust anchor.
// Terminate TLS on loopback so Wrangler never needs a private-key file.
pub(in crate::mobile_access) async fn local_tls(upstream: SocketAddr) -> Endpoint {
    let id = Identity::new(Ipv4Addr::LOCALHOST, HOST.into()).unwrap();
    let acceptor = id.tls().unwrap();
    let server = listener().await;
    let address = server.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = server.accept().await {
            let tls = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut incoming) = tls.accept(client).await {
                    let mut worker = TcpStream::connect(upstream).await.unwrap();
                    let _ = copy_bidirectional(&mut incoming, &mut worker).await;
                }
            });
        }
    });
    Endpoint {
        host: HOST.into(),
        proxy: Proxy::Direct,
        local: Some((address, id.cert.into())),
    }
}

async fn wrangler(addr: SocketAddr, room: &str, signer: &Signer) -> Child {
    let relay = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("relay");
    for item in std::fs::read_dir(&relay).unwrap() {
        let name = item.unwrap().file_name();
        let name = name.to_string_lossy();
        assert!(!name.starts_with(".env") && !name.starts_with(".dev.vars"));
    }
    let mut worker = child("node")
        .current_dir(relay)
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_WRITE_LOGS", "false")
        .env("CLOUDFLARE_CF_FETCH_ENABLED", "false")
        .env("CLOUDFLARE_LOAD_DEV_VARS_FROM_DOT_ENV", "false")
        .env("CI", "true")
        .arg(std::env::var_os("WRANGLER_CLI").expect("absolute path to wrangler-dist/cli.js"))
        .args([
            "dev",
            "--local",
            "--ip",
            "127.0.0.1",
            "--port",
            &addr.port().to_string(),
            "--inspector-ip",
            "127.0.0.1",
            "--inspector-port",
            "0",
            "--local-upstream",
            HOST,
            "--upstream-protocol",
            "https",
            "--no-show-interactive-dev-session",
            "--log-level",
            "warn",
            "--var",
            &format!("RELAY_HOST:{HOST}"),
            "--var",
            &format!("ROOM_ID:{room}"),
            "--var",
            &format!("VERIFY_KEY:{}", signer.public_key()),
        ])
        .spawn()
        .unwrap();
    for _ in 0..200 {
        assert!(
            worker.try_wait().unwrap().is_none(),
            "Wrangler exited during startup"
        );
        if TcpStream::connect(addr).await.is_ok() {
            return worker;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("local Wrangler did not start")
}

async fn read(ws: &mut Socket) -> Vec<u8> {
    match timeout(DEADLINE, ws.next()).await.unwrap() {
        Some(Ok(Message::Binary(bytes))) => bytes.to_vec(),
        msg => panic!("expected binary frame, got {msg:?}"),
    }
}

async fn rejected(ep: &Endpoint, token: &str, expected: Failure) {
    assert_eq!(ep.upgrade(token).await.err(), Some(expected));
}

async fn phone(ep: &Endpoint, ticket: &Ticket) -> (Socket, [u8; 16]) {
    let mut ws = ep.upgrade(&ticket.token).await.unwrap();
    let ready = read(&mut ws).await;
    let f = Outer::decode(&ready).unwrap();
    assert_eq!(f.kind, Kind::Ready);
    assert_eq!(f.payload, b"{}");
    (ws, f.channel_id)
}

fn probe(channel_id: [u8; 16]) -> Vec<u8> {
    let mut payload = *b"HPR2................";
    getrandom::fill(&mut payload[4..]).unwrap();
    Outer {
        kind: Kind::Data,
        channel_id,
        payload: &payload,
    }
    .encode()
    .unwrap()
}

async fn closed(ws: &mut Socket) {
    assert!(matches!(
        timeout(DEADLINE, ws.next()).await.unwrap(),
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
}

async fn kotlin(ep: &Endpoint, ticket: &Ticket, expected: &str) {
    let (addr, cert) = ep.local.as_ref().unwrap();
    let mut jvm = child("java")
        .arg("-cp")
        .arg(std::env::var_os("RELAY_TEST_CP").expect("JVM test classpath"))
        .arg("com.harness.mobile.RelayLinkTestKt")
        .arg(expected)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // No ticket in a command line, environment variable, file or log.
    let args = format!(
        "{}\n{}\n{}\n",
        addr.port(),
        B64.encode(cert.as_ref()),
        ticket.token
    );
    jvm.stdin
        .take()
        .unwrap()
        .write_all(args.as_bytes())
        .await
        .unwrap();
    assert!(timeout(Duration::from_secs(20), jvm.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

#[tokio::test]
#[ignore = "requires WRANGLER_CLI and RELAY_TEST_CP; loopback only"]
async fn local_wss() {
    timeout(Duration::from_secs(90), local_checks())
        .await
        .unwrap();
}

async fn local_checks() {
    let signer = Signer::ephemeral().unwrap();
    let room = random_hex::<16>().unwrap();
    let addr = listener().await.local_addr().unwrap();
    let mut worker = wrangler(addr, &room, &signer).await;
    let mut ep = local_tls(addr).await;
    let (address, cert) = ep.local.clone().unwrap();
    let other = Identity::new(Ipv4Addr::LOCALHOST, HOST.into()).unwrap();
    ep.local = Some((address, other.cert.into()));
    rejected(&ep, "", Failure::Tls).await;
    ep.local = Some((address, cert));

    let issue = |role, generation| {
        signer
            .issue_at(HOST, &room, role, generation, now())
            .unwrap()
    };
    let first = issue(Role::Desktop, 1);
    let candidate = issue(Role::Candidate, 0);
    let device = issue(Role::Device, 0);
    rejected(&ep, "", Failure::Upgrade(401)).await;
    let foreign = Signer::ephemeral()
        .unwrap()
        .issue_at(HOST, &room, Role::Desktop, 1, now())
        .unwrap();
    rejected(&ep, &foreign.token, Failure::Upgrade(401)).await;
    let t = now();
    for (v, host, r, iat, exp) in [
        (1, HOST, &room, t, t + 60),
        (2, "wrong.invalid", &room, t, t + 60),
        (2, HOST, &random_hex::<16>().unwrap(), t, t + 60),
        (2, HOST, &room, t - 10, t - 1),
        (2, HOST, &room, t, t + 61),
    ] {
        let bad = signer
            .sign(Claims {
                v,
                aud: host,
                room: r,
                role: Role::Desktop,
                jti: random_hex::<16>().unwrap(),
                iat,
                exp,
                generation: 1,
            })
            .unwrap();
        rejected(&ep, &bad.token, Failure::Upgrade(401)).await;
    }
    rejected(&ep, &device.token, Failure::DesktopOffline).await;
    println!("WSS: wrong certificate, missing/foreign/invalid tickets and offline phone rejected");

    ep.proxy = proxy(Some(address)).await;
    let mut desk = ProbeDesktop::connect(&ep, &first).await.unwrap();
    ep.proxy = Proxy::Direct;
    rejected(&ep, &first.token, Failure::Upgrade(409)).await;
    rejected(&ep, &candidate.token, Failure::Upgrade(403)).await;
    desk.register(Role::Candidate, Some(&candidate))
        .await
        .unwrap();
    desk.register(Role::Device, Some(&device)).await.unwrap();
    rejected(&ep, &issue(Role::Candidate, 0).token, Failure::Upgrade(403)).await;
    let (mut a, ca) = phone(&ep, &candidate).await;
    let (mut b, cb) = phone(&ep, &device).await;
    assert_ne!(ca, cb);
    rejected(&ep, &device.token, Failure::Upgrade(409)).await;
    for channel in [ca, cb] {
        let msg = read(&mut desk.socket).await;
        let open = Outer::decode(&msg).unwrap();
        assert_eq!((open.kind, open.channel_id), (Kind::Open, channel));
    }
    let bytes = probe(cb);
    b.send(Message::Binary(bytes.clone().into())).await.unwrap();
    let got = read(&mut desk.socket).await;
    assert_eq!(got, bytes);
    desk.handle(&got).await.unwrap();
    assert_eq!(read(&mut b).await, bytes);
    a.send(Message::Binary(probe(cb).into())).await.unwrap();
    closed(&mut a).await;
    let (mut a, _) = phone(&ep, &candidate).await;
    desk.register(Role::Candidate, None).await.unwrap();
    closed(&mut a).await;
    rejected(&ep, &candidate.token, Failure::Upgrade(403)).await;
    println!("CONNECT + DO: registered slots, distinct channels, byte-exact echo, no eviction, misroute and revocation rejected");

    let second = issue(Role::Desktop, 2);
    let mut next = ProbeDesktop::connect(&ep, &second).await.unwrap();
    closed(&mut desk.socket).await;
    closed(&mut b).await;
    rejected(&ep, &first.token, Failure::Upgrade(409)).await;
    rejected(&ep, &device.token, Failure::Upgrade(403)).await;
    next.register(Role::Device, Some(&device)).await.unwrap();
    next.socket
        .send(Message::Binary(probe(cb).into()))
        .await
        .unwrap();
    let (mut b, new_id) = phone(&ep, &device).await;
    assert_ne!(cb, new_id);
    assert!(timeout(Duration::from_millis(250), b.next()).await.is_err());
    next.socket.close(None).await.unwrap();
    closed(&mut b).await;
    rejected(&ep, &device.token, Failure::DesktopOffline).await;
    worker.kill().await.unwrap();
    sleep(Duration::from_millis(700)).await;
    let mut worker = wrangler(addr, &room, &signer).await;
    rejected(&ep, &device.token, Failure::DesktopOffline).await;
    kotlin(&ep, &device, "DESKTOP_OFFLINE").await;
    rejected(&ep, &second.token, Failure::Upgrade(409)).await;
    let mut restarted = ProbeDesktop::connect(&ep, &issue(Role::Desktop, 3))
        .await
        .unwrap();
    rejected(&ep, &device.token, Failure::Upgrade(403)).await;
    restarted
        .register(Role::Device, Some(&device))
        .await
        .unwrap();
    println!("Wrangler restarted: old generation rejected, slots empty, no offline delivery, registration ACK");
    tokio::select! {
        result=restarted.echo()=>panic!("echo stopped: {result:?}"),
        ()=kotlin(&ep,&device,"ECHO")=>{}
    }
    restarted.socket.close(None).await.unwrap();
    worker.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "loopback Wrangler, private JVM stdin/stdout and actual debug JNI library"]
async fn local_inner_tls() {
    use crate::mobile_access::{
        remote,
        storage::{RemoteId, Store},
        Hub, Manage, MobileAccess,
    };
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut id = RemoteId::new(format!("wss://{HOST}/relay/v2"), HOST.into()).unwrap();
    id.enabled = true;
    id.generation = chrono::Utc::now().timestamp_millis() as u64;
    let gen = id.generation;
    let signer = Signer::restore(&id.signing).unwrap();
    let upstream = listener().await.local_addr().unwrap();
    let mut worker = wrangler(upstream, &id.room, &signer).await;
    let ep = local_tls(upstream).await;
    let ticket = signer
        .issue_at(HOST, &id.room, Role::Desktop, gen, now())
        .unwrap();
    let desk = ProbeDesktop::connect(&ep, &ticket).await.unwrap();
    let mut hub = Hub::new(Ok(Store::Memory(Ok(()))));
    let mut state = crate::runner::SharedInner::default();
    state.persisted = crate::mobile_access::tasks::tests::fixture();
    state.persisted.projects[0].path = std::env::temp_dir().to_string_lossy().into();
    state.capabilities = crate::capabilities::default_capabilities();
    let pool = crate::codex_accounts::tests::Fixture::new();
    pool.accounts(&["synthetic-a", "synthetic-b"]);
    hub.accounts = pool.0.clone();
    hub.model_path = Some(pool.roles());
    let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = queued.clone();
    hub.queue = Some(Arc::new(move |job, _, _, _| {
        if job.is_some() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let source = Arc::new(std::sync::Mutex::new(state));
    hub.task_source = Arc::downgrade(&source);
    hub.save = |_| Ok(());
    hub.remote = Some(remote::Desk::new(id));
    hub.remote.as_mut().unwrap().test_connected();
    let epoch = hub.epoch;
    let service = MobileAccess(Arc::new(std::sync::Mutex::new(hub)));
    let server = service.clone();
    let run = tokio::spawn(async move { remote::drive(&server, epoch, gen, desk.socket).await });
    let status = || service.manage(Manage::Status).unwrap()["remote"].clone();
    timeout(DEADLINE, async {
        while status()["online"] != true {
            assert!(!run.is_finished());
            sleep(Duration::from_millis(40)).await
        }
    })
    .await
    .unwrap();
    let issue = || {
        let mut h = service.0.lock().unwrap();
        let Hub {
            storage, remote, ..
        } = &mut *h;
        remote
            .as_mut()
            .unwrap()
            .test_start(storage.as_ref().unwrap())
    };
    let (qr, display) = issue();
    let started = Instant::now();
    timeout(DEADLINE, display).await.unwrap().unwrap();
    let mut old = ep.upgrade(&qr.route_ticket).await.unwrap();
    let ready = read(&mut old).await;
    assert_eq!(Outer::decode(&ready).unwrap().kind, Kind::Ready);
    let mut handset =
        crate::remote_tls::phone::Phone::new(0, &serde_json::to_vec(&qr).unwrap()).unwrap();
    assert_eq!(handset.feed(&ready).unwrap().0, 1);
    old.send(Message::Binary(handset.drain().unwrap().into()))
        .await
        .unwrap();
    assert_eq!(handset.feed(&read(&mut old).await).unwrap().0, 0);
    assert!(status()["pending"].is_null());
    old.send(Message::Binary(handset.drain().unwrap().into()))
        .await
        .unwrap();
    assert_eq!(handset.feed(&read(&mut old).await).unwrap().0, 2);
    let unapproved = status()["pending"].clone();
    assert!(unapproved["id"].is_string());
    tokio::time::sleep_until((started + Duration::from_secs(61)).into()).await;
    assert!(!run.is_finished() && status()["online"] == true);
    assert_eq!(status()["pending"], unapproved);
    rejected(&ep, &qr.route_ticket, Failure::Upgrade(409)).await;
    println!("61s: desktop online after desktop ticket expiry, scan slot occupied");
    tokio::time::sleep_until((started + Duration::from_secs(121)).into()).await;
    assert!(!run.is_finished() && status()["online"] == true);
    assert!(status()["ticket"].is_null());
    assert!(status()["pending"].is_null());
    assert!(service
        .manage(Manage::RemoteDecide {
            request: unapproved["id"].as_str().unwrap().into(),
            code: unapproved["code"].as_str().unwrap().into(),
            approve: true,
            tasks: false,
            accounts: false
        })
        .is_err());
    rejected(&ep, &qr.route_ticket, Failure::Upgrade(401)).await;
    closed(&mut old).await;
    println!("121s: same desktop online, unapproved route expired and closed");
    for mode in ["PAIR", "SAVE_FAIL", "BUSINESS"] {
        let business = mode == "BUSINESS";
        let previous = status()["device"].clone();
        let (qr, display) = issue();
        timeout(DEADLINE, display).await.unwrap().unwrap();
        let (addr, cert) = ep.local.as_ref().unwrap();
        let mut jvm = child("java")
            .arg("-cp")
            .arg(std::env::var_os("RELAY_TEST_CP").unwrap())
            .arg("com.harness.mobile.RelayLinkTestKt")
            .arg(mode)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/harness_lib.dll"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = serde_json::json!({"project":"p","allowed":["Gpt"],"title":"synthetic",
            "requirements":"x".repeat(24000),"files":[],
            "steps":[{"agent":"Gpt","model":crate::models::DEFAULT_GPT_MODEL,"effort":"high","instruction":"synthetic"}]});
        let dispatch = serde_json::json!({"operation":"dispatch","key":"a".repeat(32),"payload":payload.to_string()});
        let input = format!(
            "{}\n{}\n{}\n{}\n{dispatch}\n",
            addr.port(),
            B64.encode(cert.as_ref()),
            qr.route_ticket,
            serde_json::to_string(&qr).unwrap()
        );
        jvm.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
        let mut lines = BufReader::new(jvm.stdout.take().unwrap()).lines();
        let code = timeout(Duration::from_secs(15), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let pending = &status()["pending"];
        assert!(pending["code"] == code);
        service
            .manage(Manage::RemoteDecide {
                request: pending["id"].as_str().unwrap().into(),
                code,
                approve: true,
                tasks: business,
                accounts: business,
            })
            .unwrap();
        assert!(timeout(Duration::from_secs(15), jvm.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        assert!(!run.is_finished());
        if business {
            assert_eq!(
                status()["device"]["permissions"],
                serde_json::json!(["view", "tasks", "accounts"])
            );
            assert_eq!(queued.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(source.lock().unwrap().persisted.operations.len(), 1);
            println!("JNI + WSS + DO: account read, fragmented dispatch, receipt and retry, one queued job");
            continue;
        }
        assert_eq!(queued.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            status()["device"]["permissions"],
            serde_json::json!(["view"])
        );
        if mode == "PAIR" {
            assert_eq!(status()["activating"], false);
            println!("JNI + Kotlin + WSS + DO: pinned TLS, same exporter, staged save/activate, token and view-only meta");
        } else {
            assert_eq!(status()["activating"], true);
            assert_eq!(status()["device"], previous);
            service.manage(Manage::RemoteCancel).unwrap();
            assert_eq!(status()["device"], previous);
            // The replacement scan may start only after the relay confirms
            // the cancelled candidate has been removed from the snapshot.
            timeout(DEADLINE, async {
                while status()["online"] != true {
                    assert!(!run.is_finished());
                    sleep(Duration::from_millis(40)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(status()["activating"], false);
            println!("JNI storage failure: no promotion, original device retained");
        }
    }
    service.manage(Manage::RemoteDisable).unwrap();
    timeout(DEADLINE, run).await.unwrap().unwrap().unwrap();
    worker.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "loopback Wrangler"]
async fn local_wrangler_multi_device_coexist_and_revoke() {
    use crate::mobile_access::{
        remote,
        storage::{RemoteId, Store},
        Hub, Manage, MobileAccess,
    };
    let mut id = RemoteId::new(format!("wss://{HOST}/relay/v2"), HOST.into()).unwrap();
    id.enabled = true;
    id.generation = chrono::Utc::now().timestamp_millis() as u64;
    let gen = id.generation;
    let signer = Signer::restore(&id.signing).unwrap();
    let upstream = listener().await.local_addr().unwrap();
    let mut worker = wrangler(upstream, &id.room, &signer).await;
    let ep = local_tls(upstream).await;
    let ticket = signer
        .issue_at(HOST, &id.room, Role::Desktop, gen, now())
        .unwrap();
    let desk = ProbeDesktop::connect(&ep, &ticket).await.unwrap();
    let mut hub = Hub::new(Ok(Store::Memory(Ok(()))));
    let mut state = crate::runner::SharedInner::default();
    state.persisted = crate::mobile_access::tasks::tests::fixture();
    state.persisted.projects[0].path = std::env::temp_dir().to_string_lossy().into();
    state.capabilities = crate::capabilities::default_capabilities();
    let source = Arc::new(std::sync::Mutex::new(state));
    hub.task_source = Arc::downgrade(&source);
    hub.save = |_| Ok(());
    hub.remote = Some(remote::Desk::new(id));
    hub.remote.as_mut().unwrap().test_connected();
    let epoch = hub.epoch;
    let service = MobileAccess(Arc::new(std::sync::Mutex::new(hub)));
    let server = service.clone();
    let run = tokio::spawn(async move { remote::drive(&server, epoch, gen, desk.socket).await });
    let status = || service.manage(Manage::Status).unwrap()["remote"].clone();
    let wait_online = || async {
        timeout(DEADLINE, async {
            while status()["online"] != true {
                assert!(!run.is_finished());
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_online().await;

    let pair_phone = |tasks: bool| {
        let service = service.clone();
        let ep = &ep;
        let run = &run;
        async move {
            timeout(DEADLINE, async {
                while service.manage(Manage::Status).unwrap()["remote"]["online"] != true {
                    assert!(!run.is_finished());
                    sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .unwrap();
            let (qr, display) = {
                let mut h = service.0.lock().unwrap();
                let Hub { storage, remote, .. } = &mut *h;
                remote.as_mut().unwrap().test_start(storage.as_ref().unwrap())
            };
            timeout(DEADLINE, display).await.unwrap().unwrap();
            let mut ws = ep.upgrade(&qr.route_ticket).await.unwrap();
            let ready = read(&mut ws).await;
            let mut phone = crate::remote_tls::phone::Phone::new(
                0,
                &serde_json::to_vec(&qr).unwrap(),
            )
            .unwrap();
            assert_eq!(phone.feed(&ready).unwrap().0, 1);
            ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
            assert_eq!(phone.feed(&read(&mut ws).await).unwrap().0, 0);
            ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
            let crate::remote_tls::phone::Event(2, shown) = phone.feed(&read(&mut ws).await).unwrap() else {
                panic!("expected pending code");
            };
            let code = String::from_utf8(shown[..6].to_vec()).unwrap();
            let pending = service.manage(Manage::Status).unwrap()["remote"]["pending"].clone();
            assert_eq!(pending["code"], code);
            service
                .manage(Manage::RemoteDecide {
                    request: pending["id"].as_str().unwrap().into(),
                    code,
                    approve: true,
                    tasks,
                    accounts: false,
                })
                .unwrap();
            let crate::remote_tls::phone::Event(3, record) = phone.feed(&read(&mut ws).await).unwrap() else {
                panic!("expected grant");
            };
            phone.saved().unwrap();
            ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
            let crate::remote_tls::phone::Event(4, _) = phone.feed(&read(&mut ws).await).unwrap() else {
                panic!("expected active");
            };
            phone.saved().unwrap();
            ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
            assert_eq!(phone.feed(&read(&mut ws).await).unwrap().0, 0);
            ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
            let crate::remote_tls::phone::Event(5, meta_bytes) = phone.feed(&read(&mut ws).await).unwrap() else {
                panic!("expected meta");
            };
            let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).unwrap();
            let dev_id = serde_json::from_slice::<serde_json::Value>(&record).unwrap()["grant"]["device_id"]
                .as_str()
                .unwrap()
                .to_string();
            (ws, phone, dev_id, meta)
        }
    };

    // 1. Pair phone 1 (real phone, view + tasks) and phone 2 (emulator, view only).
    let (mut ws1, mut p1, id1, meta1) = pair_phone(true).await;
    assert_eq!(meta1["permissions"], serde_json::json!(["view", "tasks"]));
    let (mut ws2, mut p2, id2, meta2) = pair_phone(false).await;
    assert_eq!(meta2["permissions"], serde_json::json!(["view"]));
    wait_online().await;
    assert_eq!(status()["devices"].as_array().unwrap().len(), 2);

    // 2. Both phones remain connected through real Wrangler Room and serve independent reads.
    for (ws, phone, expected_perms) in [
        (&mut ws1, &mut p1, serde_json::json!(["view", "tasks"])),
        (&mut ws2, &mut p2, serde_json::json!(["view"])),
    ] {
        phone.command(8, &[]).unwrap();
        ws.send(Message::Binary(phone.drain().unwrap().into())).await.unwrap();
        let crate::remote_tls::phone::Event(5, bytes) = phone.feed(&read(ws).await).unwrap() else {
            panic!("expected meta refresh");
        };
        let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(meta["permissions"], expected_perms);
    }

    // 3. Grant tasks to phone 2 independently and verify phone 2 sees updated permissions.
    service.0.lock().unwrap().grant_tasks(&id2, true).unwrap();
    p2.command(8, &[]).unwrap();
    ws2.send(Message::Binary(p2.drain().unwrap().into())).await.unwrap();
    let crate::remote_tls::phone::Event(5, bytes) = p2.feed(&read(&mut ws2).await).unwrap() else {
        panic!("expected meta after grant");
    };
    let meta2_updated: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta2_updated["permissions"], serde_json::json!(["view", "tasks"]));

    // 4. Revoke phone 1; phone 1 closes immediately while phone 2 stays online and reads tasks.
    service
        .manage(Manage::RemoteChange {
            device: id1,
            scope: None,
        })
        .unwrap();
    closed(&mut ws1).await;
    wait_online().await;
    assert_eq!(status()["devices"].as_array().unwrap().len(), 1);
    assert_eq!(status()["devices"][0]["id"], id2);

    p2.command(7, b"{}").unwrap();
    ws2.send(Message::Binary(p2.drain().unwrap().into())).await.unwrap();
    let crate::remote_tls::phone::Event(7, page_bytes) = p2.feed(&read(&mut ws2).await).unwrap() else {
        panic!("expected tasks page on phone 2 after revoking phone 1");
    };
    let page: serde_json::Value = serde_json::from_slice(&page_bytes).unwrap();
    assert!(page["data"]["items"].is_array());

    service.manage(Manage::RemoteDisable).unwrap();
    closed(&mut ws2).await;
    timeout(DEADLINE, run).await.unwrap().unwrap().unwrap();
    worker.kill().await.unwrap();
}
