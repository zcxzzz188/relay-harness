use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tauri::{Emitter, Manager as _, UserAttentionType, WebviewWindow};
use windows::{
    core::{IInspectable, HSTRING},
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{ToastNotification, ToastNotificationManager as Manager},
};

// Retain the WinRT object and its activation callback until read or superseded.
static ACTIVE: LazyLock<Mutex<HashMap<String, ToastNotification>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn build_toast(id: &str, title: &str) -> windows::core::Result<ToastNotification> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from("<toast><visual><binding template='ToastGeneric'><text>Harness</text><text/></binding></visual></toast>"))?;
    let node = xml.GetElementsByTagName(&HSTRING::from("text"))?.Item(1)?;
    node.SetInnerText(&HSTRING::from(title))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    toast.SetTag(&HSTRING::from(&id[..16]))?;
    toast.SetGroup(&HSTRING::from("tasks"))?;
    Ok(toast)
}

fn toast(
    window: &WebviewWindow,
    id: &str,
    title: &str,
) -> windows::core::Result<ToastNotification> {
    let toast = build_toast(id, title)?;
    let app = HSTRING::from(window.config().identifier.as_str());
    let w = window.clone();
    let target = id.to_owned();
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, _| {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
            let _ = w.emit("harness:open-task", &target);
            Ok(())
        },
    ))?;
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
    show: Vec<(String, String)>,
    clear: Vec<String>,
) -> Result<(), String> {
    if window.label() != "main"
        || show
            .iter()
            .map(|(id, _)| id)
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
    for (id, title) in show {
        match toast(&window, &id, &title) {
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
    let toast = build_toast(&id, "T1 <&> · 任务完成").unwrap();
    assert_eq!(toast.Tag().unwrap().to_string(), &id[..16]);
    assert_eq!(toast.Group().unwrap().to_string(), "tasks");
    let text = toast
        .Content()
        .unwrap()
        .GetElementsByTagName(&HSTRING::from("text"))
        .unwrap();
    assert_eq!(
        text.Item(1).unwrap().InnerText().unwrap().to_string(),
        "T1 <&> · 任务完成"
    );
}

#[test]
fn overlay_clears_and_tracks_count() {
    assert!(overlay(0).is_none());
    for n in [1, 9, 10, 99] {
        assert_ne!(overlay(n).unwrap().rgba(), overlay(n + 1).unwrap().rgba());
    }
}
