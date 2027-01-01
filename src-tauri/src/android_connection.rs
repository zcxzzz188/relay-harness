use crate::mobile_protocol::{ClientHello, Compatibility, DesktopMeta, TaskPage, TaskQuery, PROTOCOL_MAJOR};
use serde::{Deserialize, Serialize};
use tauri::{plugin::PluginHandle, Manager, Wry};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Scan,
    Refresh,
    Retry,
    Disconnect,
    Unlink,
    Status,
    Tasks,
}

#[derive(Serialize)]
struct Request {
    action: Action,
    protocol: u16,
    hello: ClientHello,
    query: Option<TaskQuery>,
}

// Explicit allow-list: the webview never receives the QR payload or credentials.
#[derive(Serialize, Deserialize)]
struct Connection {
    state: String,
    paired: bool,
    code: Option<String>,
    meta: Option<DesktopMeta>,
    retry_after: Option<u64>,
    page: Option<TaskPage>,
}

struct Bridge(PluginHandle<Wry>);

#[tauri::command]
async fn voice_input(
    window: tauri::WebviewWindow,
    bridge: tauri::State<'_, Bridge>,
) -> Result<String, String> {
    if window.label() != "main" {
        return Err("仅限手机主窗口".into());
    }
    #[derive(Deserialize)]
    struct Transcript {
        text: String,
    }
    bridge
        .0
        .run_mobile_plugin_async::<Transcript>("voiceInput", serde_json::json!({}))
        .await
        .map(|result| result.text)
        .map_err(|error| {
            match error {
                tauri::plugin::mobile::PluginInvokeError::InvokeRejected(response) => {
                    response.message
                }
                _ => None,
            }
            .unwrap_or_else(|| "语音识别未成功，请重试或使用键盘输入".into())
        })
}

#[tauri::command]
async fn open_return_file(
    window: tauri::WebviewWindow,
    bridge: tauri::State<'_, Bridge>,
    key: String, name: String, offset: u64, total: u64, chunk: String,
) -> Result<(), String> {
    if window.label() != "main" || key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit())
        || chunk.len() > 524288 || offset > total {
        return Err("文件分段无效".into());
    }
    bridge.0.run_mobile_plugin_async::<serde_json::Value>("openReturnFile", serde_json::json!({
        "key":key,"name":name,"offset":offset,"total":total,"chunk":chunk
    })).await.map(|_| ()).map_err(|_| "无法打开文件，请检查存储空间及对应阅读应用".into())
}

#[tauri::command]
async fn open_device_login(bridge: tauri::State<'_, Bridge>) -> Result<(), String> {
    bridge.0.run_mobile_plugin_async::<serde_json::Value>("openDeviceLogin", serde_json::json!({}))
        .await.map(|_| ()).map_err(|_| "请在浏览器打开 https://auth.openai.com/codex/device".into())
}

#[tauri::command]
async fn check_mobile_update(bridge: tauri::State<'_, Bridge>) -> Result<String, String> {
    bridge.0.run_mobile_plugin_async::<serde_json::Value>("checkUpdate", serde_json::json!({}))
        .await.map(|v| v["message"].as_str().unwrap_or("检查完成").to_owned()).map_err(|_| "检查更新失败，请稍后重试".into())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AlertAction { Status, Take, Enable, Disable, Read }

#[derive(Serialize, Deserialize)]
struct AlertPause {
    batch: String,
    step: usize,
    revision: String,
}

#[derive(Serialize, Deserialize)]
struct AlertTarget {
    id: String,
    scope: String,
    kind: String,
    token: String,
    pause: Option<AlertPause>,
    request: Option<String>,
    message: Option<String>,
    legacy: bool,
}

#[derive(Serialize, Deserialize)]
struct AlertStatus {
    enabled: bool,
    allowed: bool,
    count: usize,
    unread: Vec<String>,
    target: Option<AlertTarget>,
    more: bool,
    scope: Option<String>,
}

#[tauri::command]
async fn task_notifications(
    window: tauri::WebviewWindow,
    bridge: tauri::State<'_, Bridge>,
    action: AlertAction,
    id: Option<String>,
    scope: Option<String>,
    kind: Option<String>,
    token: Option<String>,
    pause: Option<AlertPause>,
    request: Option<String>,
    message: Option<String>,
    legacy: Option<bool>,
) -> Result<AlertStatus, String> {
    if window.label() != "main" {
        return Err("仅限手机主窗口".into());
    }
    bridge.0.run_mobile_plugin_async("notifications", serde_json::json!({
        "action":action, "id":id, "scope":scope, "kind":kind, "token":token,
        "pause":pause, "request":request, "message":message, "legacy":legacy.unwrap_or(false)
    })).await.map_err(|_| "通知不可用".into())
}

#[tauri::command]
async fn connection(
    window: tauri::WebviewWindow,
    bridge: tauri::State<'_, Bridge>,
    action: Action,
    query: Option<TaskQuery>,
) -> Result<Connection, String> {
    if window.label() != "main" {
        return Err("仅限手机主窗口".into());
    }
    let mut result: Connection = bridge
        .0
        .run_mobile_plugin_async(
            "control",
            Request {
                action,
                query,
                protocol: PROTOCOL_MAJOR,
                hello: ClientHello::current(),
            },
        )
        .await
        .map_err(|_| "原生连接不可用".to_string())?;
    if let Some(meta) = &mut result.meta {
        match meta.compatibility() {
            Compatibility::Compatible => meta.retain_supported(),
            Compatibility::UpgradeRequired => {
                result.state = "incompatible".into();
                result.meta = None;
            }
        }
    }
    Ok(result)
}

pub fn install(builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
    let plugin = tauri::plugin::Builder::<Wry>::new("connection")
        .setup(|app, api| {
            app.manage(Bridge(api.register_android_plugin(
                "com.harness.mobile",
                "ConnectionPlugin",
            )?));
            Ok(())
        })
        .on_navigation(|webview, url| {
            webview.label() == "main"
                && url.scheme() == "https"
                && url.host_str() == Some("tauri.localhost")
                && url.port().is_none()
        })
        .build();
    builder
        .plugin(plugin)
        .invoke_handler(tauri::generate_handler![
            connection,
            task_notifications,
            open_device_login,
            check_mobile_update,
            open_return_file,
            voice_input
        ])
}
