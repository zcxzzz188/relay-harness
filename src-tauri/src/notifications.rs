use crate::desktop::{NotificationActivation, ToastItem};
use std::{
    collections::{HashMap, VecDeque},
    ops::ControlFlow,
    sync::{LazyLock, Mutex},
};
use tauri::{Emitter, Manager as _, UserAttentionType, WebviewWindow};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::{
    core::HSTRING,
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager as Manager},
};

static ACTIVE: LazyLock<Mutex<HashMap<String, ToastNotification>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PENDING: Mutex<VecDeque<NotificationActivation>> = Mutex::new(VecDeque::new());
const OPEN: &str = "harness-task://open/";
const MAX_URI: usize = 2048;

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_target(t: &NotificationActivation) -> bool {
    valid_id(&t.id)
        && t.token.as_ref().is_some_and(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        && match t.kind.as_deref() {
            Some("takeover") => t.request.is_none() && t.message.is_none()
                && t.pause.as_ref().is_none_or(|p| valid_id(&p.batch) && valid_id(&p.revision) && p.step > 0),
            Some("approval") => t.pause.is_none() && t.message.is_none(),
            Some("completed" | "failed" | "partial" | "delivery" | "rejected" | "interrupted") =>
                t.pause.is_none() && t.request.is_none(),
            _ => false,
        }
}

fn activation_uri(t: &NotificationActivation) -> String {
    let base = format!("{OPEN}{}", t.id);
    if t.legacy || !valid_target(t) { return base; }
    let mut uri = tauri::Url::parse(&base).unwrap();
    {
        let mut query = uri.query_pairs_mut();
        query.append_pair("v", "2").append_pair("kind", t.kind.as_ref().unwrap())
            .append_pair("token", t.token.as_ref().unwrap());
        if let Some(p) = &t.pause {
            query.append_pair("batch", &p.batch).append_pair("step", &p.step.to_string())
                .append_pair("rev", &p.revision);
        }
        if let Some(req) = &t.request { query.append_pair("req", req); }
        if let Some(msg) = &t.message { query.append_pair("msg", msg); }
    }
    if uri.as_str().len() > MAX_URI { base } else { uri.into() }
}

fn parse_target(uri: &str) -> Option<NotificationActivation> {
    let suffix = uri.strip_prefix(OPEN)?;
    let id = suffix.split('?').next()?.trim_end_matches('/');
    let legacy = || NotificationActivation {
        id: if valid_id(id) { id.into() } else { "legacy".into() }, legacy: true, ..Default::default()
    };
    if !valid_id(id) || uri.len() > MAX_URI || !suffix.contains('?') { return Some(legacy()); }
    let url = tauri::Url::parse(uri).ok()?;
    let mut params = HashMap::new();
    for (k, v) in url.query_pairs() {
        if params.insert(k, v.into_owned()).is_some() { return Some(legacy()); }
    }
    if params.remove("v").as_deref() != Some("2") { return Some(legacy()); }
    let mut t = NotificationActivation {
        id: id.into(), kind: params.remove("kind"), token: params.remove("token"),
        request: params.remove("req"), message: params.remove("msg"), ..Default::default()
    };
    if t.kind.as_deref() == Some("takeover") {
        if let (Some(batch), Some(step), Some(revision)) = (params.remove("batch"),
            params.remove("step").and_then(|s| s.parse().ok()), params.remove("rev")) {
            t.pause = Some(crate::models::PauseTarget { batch, step, revision });
        }
    }
    let complete = match t.kind.as_deref() {
        Some("takeover") => t.pause.is_some(),
        Some("approval") => t.request.as_ref().is_some_and(|s| !s.is_empty()),
        _ => t.message.as_ref().is_some_and(|s| !s.is_empty()),
    };
    Some(if valid_target(&t) && complete && params.is_empty() { t } else { legacy() })
}

fn enqueue(target: NotificationActivation) {
    let mut queue = PENDING.lock().unwrap();
    if queue.len() < 64 { queue.push_back(target); }
}

fn activation_pipe() -> String {
    use sha2::{Digest, Sha256};
    let user = std::env::var("USERPROFILE").unwrap_or_default();
    format!(r"\\.\pipe\Harness-task-{:x}", Sha256::digest(user.as_bytes()))
}

// Protocol activation also works when the process that raised the toast is gone.
// Forward to an existing window before constructing any controller or taking a writer lock.
pub fn forward_activation() -> ControlFlow<(), Option<NamedPipeServer>> {
    use std::io::Write;
    let name = activation_pipe();
    // Reserve the first server before controller startup. Further clicks during
    // a cold start can already connect and wait in the pipe.
    let first = tauri::async_runtime::block_on(async {
        ServerOptions::new().first_pipe_instance(true).create(&name).ok()
    });
    let Some(target) = std::env::args().skip(1).find_map(|s| parse_target(&s)) else {
        return ControlFlow::Continue(first);
    };
    if first.is_none() {
        let uri = activation_uri(&target);
        for _ in 0..100 {
            match std::fs::OpenOptions::new().write(true).open(&name) {
                Ok(mut client) => {
                    if client.write_all(uri.as_bytes()).is_ok() { return ControlFlow::Break(()); }
                    break;
                }
                Err(e) if e.raw_os_error() == Some(231) => std::thread::sleep(std::time::Duration::from_millis(25)),
                _ => break,
            }
        }
    }
    enqueue(target);
    ControlFlow::Continue(first)
}

pub fn take_target() -> Option<NotificationActivation> {
    PENDING.lock().unwrap().pop_front()
}

async fn read_activation(server: &mut NamedPipeServer) -> Option<NotificationActivation> {
    use tokio::io::AsyncReadExt;
    let mut uri = String::new();
    // One byte of lookahead distinguishes a full URI from a truncated message ID.
    server.take(MAX_URI as u64 + 1).read_to_string(&mut uri).await.ok()?;
    if valid_id(&uri) { uri.insert_str(0, OPEN); }
    parse_target(&uri)
}

pub fn listen(window: WebviewWindow, first: Option<NamedPipeServer>) {
    let _ = register_protocol();
    tauri::async_runtime::spawn(async move {
        let name = activation_pipe();
        let Some(mut server) = first else { return };
        loop {
            if server.connect().await.is_err() { break; }
            let Ok(next) = ServerOptions::new().create(&name) else { break };
            if let Some(target) = read_activation(&mut server).await {
                enqueue(target);
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
                let _ = window.emit("harness:open-task", ());
            }
            server = next;
        }
    });
}

fn register_protocol() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let key = windows_registry::CURRENT_USER.create(r"Software\Classes\harness-task").map_err(|e| e.to_string())?;
    key.set_string("", "URL:Harness conversation").map_err(|e| e.to_string())?;
    key.set_string("URL Protocol", "").map_err(|e| e.to_string())?;
    key.create(r"shell\open\command").and_then(|key|
        key.set_string("", format!(r#""{}" "%1""#, exe.display()))).map_err(|e| e.to_string())
}

fn build_toast(item: &ToastItem) -> windows::core::Result<ToastNotification> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from("<toast activationType='protocol'><visual><binding template='ToastGeneric'><text/><text/></binding></visual></toast>"))?;
    xml.DocumentElement()?.SetAttribute(&HSTRING::from("launch"), &HSTRING::from(activation_uri(&item.target)))?;
    let nodes = xml.GetElementsByTagName(&HSTRING::from("text"))?;
    nodes.Item(0)?.SetInnerText(&HSTRING::from(&item.title))?;
    nodes.Item(1)?.SetInnerText(&HSTRING::from(&item.body))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    toast.SetTag(&HSTRING::from(&item.target.id[..16]))?;
    toast.SetGroup(&HSTRING::from("tasks"))?;
    Ok(toast)
}

fn toast(window: &WebviewWindow, item: &ToastItem) -> windows::core::Result<ToastNotification> {
    let toast = build_toast(item)?;
    let app = HSTRING::from(window.config().identifier.as_str());
    Manager::CreateToastNotifierWithId(&app)?.Show(&toast)?;
    Ok(toast)
}

fn overlay(count: usize) -> Option<tauri::image::Image<'static>> {
    if count == 0 {
        return None;
    }
    // 3 x 5 digit glyphs remain legible at taskbar size.
    const GLYPHS: [u16; 11] = [
        0b111_101_101_101_111,
        0b010_110_010_010_111,
        0b111_001_111_100_111,
        0b111_001_111_001_111,
        0b101_101_111_001_001,
        0b111_100_111_001_111,
        0b111_100_111_101_111,
        0b111_001_010_010_010,
        0b111_101_111_101_111,
        0b111_101_111_001_111,
        0b000_010_111_010_000,
    ];
    let digits = if count > 99 {
        vec![9, 9, 10]
    } else if count >= 10 {
        vec![count / 10, count % 10]
    } else {
        vec![count]
    };
    let mut pixels = vec![0; 32 * 32 * 4];
    for y in 0..32_i32 {
        for x in 0..32_i32 {
            if (2 * x - 31).pow(2) + (2 * y - 31).pow(2) <= 1024 {
                let i = (y * 32 + x) as usize * 4;
                pixels[i..i + 4].copy_from_slice(&[205, 28, 51, 255]);
            }
        }
    }
    for (n, d) in digits.iter().enumerate() {
        let scale = if digits.len() == 3 { 2 } else { 3 };
        let left = (32 - (4 * digits.len() - 1) * scale) / 2 + 4 * scale * n;
        let top = (32 - 5 * scale) / 2;
        for y in 0..5 * scale {
            for x in 0..3 * scale {
                if GLYPHS[*d] & (1 << (14 - (y / scale) * 3 - x / scale)) != 0 {
                    let i = ((top + y) * 32 + left + x) * 4;
                    pixels[i..i + 4].fill(255);
                }
            }
        }
    }
    Some(tauri::image::Image::new_owned(pixels, 32, 32))
}

pub fn update(
    window: WebviewWindow,
    count: usize,
    show: Vec<ToastItem>,
    clear: Vec<String>,
) -> Result<(), String> {
    if window.label() != "main"
        || show.iter().any(|item| !valid_target(&item.target))
        || clear.iter().any(|id| !valid_id(id))
    {
        return Err("无效任务".into());
    }
    let _ = window.set_overlay_icon(overlay(count));
    if count == 0 || !show.is_empty() {
        let _ =
            window.request_user_attention((count > 0).then_some(UserAttentionType::Informational));
    }
    let mut active = ACTIVE.lock().map_err(|_| "通知状态不可用")?;
    for id in clear {
        active.remove(&id);
        if let Ok(history) = Manager::History() {
            let _ = history.RemoveGroupedTagWithId(
                &HSTRING::from(&id[..16]),
                &HSTRING::from("tasks"),
                &HSTRING::from(window.config().identifier.as_str()),
            );
        }
    }
    let mut result = Ok(());
    if !show.is_empty() { register_protocol()?; }
    for item in show {
        match toast(&window, &item) {
            Ok(t) => {
                active.insert(item.target.id, t);
            }
            Err(e) => result = Err(e.to_string()),
        }
    }
    result
}

#[cfg(test)]
async fn through_pipe(uri: &str) -> NotificationActivation {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!(r"\\.\pipe\Harness-notification-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let mut server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    let mut client = std::fs::OpenOptions::new().write(true).open(name).unwrap();
    server.connect().await.unwrap();
    client.write_all(uri.as_bytes()).unwrap();
    drop(client);
    read_activation(&mut server).await.unwrap()
}

#[tokio::test]
async fn notification_pipe_never_opens_a_truncated_message_id() {
    let prefix = format!("{OPEN}{}?v=2&kind=completed&token=6&msg=", "ab".repeat(32));
    let message = "m".repeat(MAX_URI - prefix.len());
    let full = format!("{prefix}{message}");
    let target = through_pipe(&full).await;
    assert_eq!(target.message.as_deref(), Some(message.as_str()));
    assert_eq!(activation_uri(&target), full);
    let oversized = through_pipe(&format!("{full}x")).await;
    assert!(oversized.legacy);
    assert!(oversized.message.is_none());
    assert!(through_pipe(&target.id).await.legacy);
}

#[tokio::test]
async fn winrt_toast_uses_task_tag_and_plain_text() {
    let id = "ab".repeat(32);
    let item: ToastItem = serde_json::from_value(serde_json::json!({
        "id":id,"kind":"takeover","token":"5","title":"核对 <&>","body":"已完成，审查通过。",
        "pause":{"batch":"bc".repeat(32),"step":3,"revision":"ef".repeat(32)}
    })).unwrap();
    let toast = build_toast(&item).unwrap();
    let xml = toast.Content().unwrap();
    assert!(xml.GetXml().unwrap().to_string().contains("&amp;kind=takeover&amp;token=5"));
    let uri = xml.DocumentElement().unwrap().GetAttribute(&HSTRING::from("launch")).unwrap().to_string();
    assert!((240..=MAX_URI).contains(&uri.len()));
    println!("activation bytes: {}", uri.len());
    assert_eq!(parse_target(&uri).as_ref(), Some(&item.target));
    assert!(parse_target(&format!("{OPEN}{id}")).unwrap().legacy);
    assert!(parse_target(&uri.replace("?v=2", "?v=3")).unwrap().legacy);
    assert!(parse_target(&format!("{uri}&step=4")).unwrap().legacy);
    assert_eq!(parse_target(OPEN).unwrap().id, "legacy");
    let first = through_pipe(&uri).await;
    assert_eq!(first, item.target);
    let second = NotificationActivation {
        id: id.clone(), kind: Some("completed".into()), token: Some("6".into()),
        message: Some("答复 /?&+#'".into()), ..Default::default()
    };
    enqueue(first);
    enqueue(parse_target(&activation_uri(&second)).unwrap());
    assert_eq!(take_target(), Some(item.target));
    assert_eq!(take_target(), Some(second));
    assert_eq!(take_target(), None);
    assert_eq!(toast.Tag().unwrap().to_string(), &id[..16]);
    assert_eq!(toast.Group().unwrap().to_string(), "tasks");
    let text = toast
        .Content()
        .unwrap()
        .GetElementsByTagName(&HSTRING::from("text"))
        .unwrap();
    assert_eq!(text.Item(0).unwrap().InnerText().unwrap().to_string(), "核对 <&>");
    assert_eq!(
        text.Item(1).unwrap().InnerText().unwrap().to_string(),
        "已完成，审查通过。"
    );
}

#[test]
fn overlay_clears_and_tracks_count() {
    assert!(overlay(0).is_none());
    for n in [1, 9, 10, 99] {
        assert_ne!(overlay(n).unwrap().rgba(), overlay(n + 1).unwrap().rgba());
    }
}
