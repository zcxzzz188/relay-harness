use crate::mobile_protocol::{Compatibility, DesktopMeta, TaskPage, TaskQuery, PROTOCOL_MAJOR};
use serde::{Deserialize, Serialize};
use tauri::{plugin::PluginHandle, Manager, Wry};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Scan,
    Refresh,
    Retry,
    Unlink,
    Status,
    Tasks,
}

#[derive(Serialize)]
struct Request {
    action: Action,
    protocol: u16,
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
            },
        )
        .await
        .map_err(|_| "原生连接不可用".to_string())?;
    if let Some(meta) = &result.meta {
        match meta.compatibility() {
            Compatibility::Matched => (),
            Compatibility::CompatibleVersionMismatch => result.state = "update".into(),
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
        .invoke_handler(tauri::generate_handler![connection])
}
