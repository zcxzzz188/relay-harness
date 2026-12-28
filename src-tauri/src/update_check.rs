use tauri_plugin_updater::{Updater, UpdaterBuilder};

pub fn fresh_manifest(builder: UpdaterBuilder, endpoint: &str) -> Result<Updater, String> {
    // The unversioned GitHub "latest" redirect can itself be cached.
    let mut url = tauri::Url::parse(endpoint).map_err(|e| e.to_string())?;
    url.query_pairs_mut().append_pair("check", &chrono::Utc::now().timestamp_millis().to_string());
    builder.endpoints(vec![url])
        .and_then(|b| b.header("Cache-Control", "no-cache"))
        .and_then(|b| b.timeout(std::time::Duration::from_secs(30)).build())
        .map_err(|e| e.to_string())
}
