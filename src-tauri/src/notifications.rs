use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tauri::{Emitter, Manager as _, UserAttentionType, WebviewWindow};
use windows::{
    core::HSTRING,
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager as Manager},
};

static ACTIVE: LazyLock<Mutex<HashMap<String, ToastNotification>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PENDING: Mutex<Option<String>> = Mutex::new(None);
const OPEN: &str = "harness-task://open/";

fn parse_target(uri: &str) -> Option<String> {
    let id = uri.strip_prefix(OPEN)?.trim_end_matches('/');
    Some(if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        id.to_owned()
    } else { "legacy".into() })
}

fn activation_pipe() -> String {
    use sha2::{Digest, Sha256};
    let user = std::env::var("USERPROFILE").unwrap_or_default();
    format!(r"\\.\pipe\Harness-task-{:x}", Sha256::digest(user.as_bytes()))
}

// Protocol activation also works when the process that raised the toast is gone.
// Forward to an existing window before constructing any controller or taking a writer lock.
pub fn forward_activation() -> bool {
    use std::io::Write;
    let Some(target) = std::env::args().skip(1).find_map(|s| parse_target(&s)) else { return false; };
    if let Ok(mut client) = std::fs::OpenOptions::new().write(true).open(activation_pipe()) {
        if client.write_all(target.as_bytes()).is_ok() { return true; }
    }
    *PENDING.lock().unwrap() = Some(target);
    false
}

pub fn take_target() -> Option<String> {
    PENDING.lock().unwrap().take()
}

pub fn listen(window: WebviewWindow) {
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;
    tauri::async_runtime::spawn(async move {
        let name = activation_pipe();
        let Ok(mut server) = ServerOptions::new().first_pipe_instance(true).create(&name) else { return };
        loop {
            if server.connect().await.is_err() { break; }
            let Ok(next) = ServerOptions::new().create(&name) else { break };
            let mut id = String::new();
            if (&mut server).take(65).read_to_string(&mut id).await.is_ok() {
                *PENDING.lock().unwrap() = parse_target(&format!("{OPEN}{id}"));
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

fn build_toast(id: &str, title: &str, body: &str) -> windows::core::Result<ToastNotification> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(format!("<toast activationType='protocol' launch='{OPEN}{id}'><visual><binding template='ToastGeneric'><text/><text/></binding></visual></toast>")))?;
    let nodes = xml.GetElementsByTagName(&HSTRING::from("text"))?;
    nodes.Item(0)?.SetInnerText(&HSTRING::from(title))?;
    nodes.Item(1)?.SetInnerText(&HSTRING::from(body))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    toast.SetTag(&HSTRING::from(&id[..16]))?;
    toast.SetGroup(&HSTRING::from("tasks"))?;
    Ok(toast)
}

fn toast(window: &WebviewWindow, id: &str, title: &str, body: &str) -> windows::core::Result<ToastNotification> {
    let toast = build_toast(id, title, body)?;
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
    show: Vec<(String, String, String)>,
    clear: Vec<String>,
) -> Result<(), String> {
    if window.label() != "main"
        || show
            .iter()
            .map(|(id, _, _)| id)
            .chain(&clear)
            .any(|id| id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()))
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
    for (id, title, body) in show {
        match toast(&window, &id, &title, &body) {
            Ok(t) => {
                active.insert(id, t);
            }
            Err(e) => result = Err(e.to_string()),
        }
    }
    result
}

#[test]
fn winrt_toast_uses_task_tag_and_plain_text() {
    let id = "ab".repeat(32);
    let toast = build_toast(&id, "核对 <&>", "已完成，审查通过。").unwrap();
    assert_eq!(parse_target(&format!("{OPEN}{id}")), Some(id.clone()));
    assert_eq!(parse_target(OPEN).as_deref(), Some("legacy"));
    assert!(toast.Content().unwrap().GetXml().unwrap().to_string().contains(&format!("{OPEN}{id}")));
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
