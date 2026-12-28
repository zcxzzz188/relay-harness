#![cfg(desktop)]

use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};
use tauri_plugin_updater::UpdaterExt;
mod update_check;

// A local HTTP endpoint exercises the official plugin without publishing or installing a release.
fn serve(listener: TcpListener, replies: Vec<Vec<u8>>) -> thread::JoinHandle<()> {
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        for body in replies {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("updater test endpoint failed: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
                assert!(headers.len() < 16384);
            }
            let request = String::from_utf8(headers).unwrap().to_lowercase();
            if request.starts_with("get /latest.json") {
                assert!(request.starts_with("get /latest.json?check="));
                assert!(request.contains("cache-control: no-cache"));
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
        }
    })
}

fn test_app(endpoint: &str, version: &str) -> tauri::App<tauri::test::MockRuntime> {
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    let mut updater_config = config["plugins"]["updater"].clone();
    // HTTP is allowed only in this mock runtime; production configuration remains HTTPS-only.
    updater_config["dangerousInsecureTransportProtocol"] = true.into();
    updater_config["endpoints"] = serde_json::json!([endpoint]);
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.package_info_mut().version = version.parse().unwrap();
    context.config_mut().plugins.0.insert("updater".into(), updater_config);
    tauri::test::mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)
        .unwrap()
}

#[tokio::test]
async fn updater_local_manifest_new_same_and_older_versions() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/latest.json", listener.local_addr().unwrap());
    let versions = ["1.0.3", "1.0.2", "1.0.1"];
    let replies = versions.iter().map(|version| serde_json::to_vec(&serde_json::json!({
        "version": version,
        "notes": "local version comparison test",
        "platforms": {"windows-x86_64": {"url": "https://example.invalid/test.nsis.zip", "signature": "not downloaded"}}
    })).unwrap()).collect();
    let server = serve(listener, replies);
    let app = test_app(&endpoint, "1.0.2");
    for version in versions {
        let update = update_check::fresh_manifest(app.updater_builder().no_proxy(), &endpoint).unwrap().check().await.unwrap();
        assert_eq!(update.is_some(), version == "1.0.3");
    }
    server.join().unwrap();
}

#[tokio::test]
#[ignore = "requires signed releases artifacts; run explicitly after post-build.ps1"]
async fn updater_local_signed_archive_download_without_install() {
    let version = env!("CARGO_PKG_VERSION");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../releases/v{version}"));
    let mut manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("latest.json")).unwrap()).unwrap();
    let original_url = manifest["platforms"]["windows-x86_64"]["url"].as_str().unwrap();
    let archive = std::fs::read(dir.join(original_url.rsplit('/').next().unwrap())).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/latest.json", listener.local_addr().unwrap());
    manifest["platforms"]["windows-x86_64"]["url"] = endpoint.replace("latest.json", "update.nsis.zip").into();
    let server = serve(listener, vec![serde_json::to_vec(&manifest).unwrap(), archive.clone(), serde_json::to_vec(&manifest).unwrap()]);
    let app = test_app(&endpoint, "1.0.0");
    let update = update_check::fresh_manifest(app.updater_builder().no_proxy(), &endpoint).unwrap().check().await.unwrap().unwrap();
    assert_eq!(update.version, version);
    let mut received = 0;
    let mut finished = false;
    let bytes = update.download(|chunk, _| received += chunk, || finished = true).await.unwrap();
    assert!(finished);
    assert_eq!(received, archive.len());
    assert_eq!(bytes, archive);
    let current_app = test_app(&endpoint, version);
    assert!(update_check::fresh_manifest(current_app.updater_builder().no_proxy(), &endpoint).unwrap().check().await.unwrap().is_none());
    server.join().unwrap();
    // Deliberately never call Update::install().
}
