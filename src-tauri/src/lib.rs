#[cfg(desktop)]
pub mod agent;
#[cfg(desktop)]
pub mod artifact_acceptance;
#[cfg(desktop)]
pub mod capabilities;
#[cfg(desktop)]
pub mod codex_accounts;
#[cfg(desktop)]
pub mod config;
#[cfg(desktop)]
pub mod context;
#[cfg(desktop)]
pub mod dispatch_fallback;
#[cfg(desktop)]
pub mod done_bundle;
#[cfg(desktop)]
pub mod mail;
#[cfg(desktop)]
pub mod models;
#[cfg(desktop)]
pub mod parser;
#[cfg(desktop)]
pub mod router;
#[cfg(desktop)]
pub mod quota;
#[cfg(desktop)]
pub mod runner;
#[cfg(desktop)]
pub mod semantic_router;
#[cfg(desktop)]
pub mod stream_parser;
#[cfg(desktop)]
pub mod watchdog;
#[cfg(desktop)]
pub mod usage;

pub mod mobile_protocol;
mod remote_tls;
#[cfg(desktop)]
mod mobile_access;

#[cfg(desktop)]
mod desktop;
#[cfg(desktop)]
mod update_check;
#[cfg(windows)]
mod notifications;
#[cfg(desktop)]
pub use desktop::run;

#[cfg(target_os = "android")]
mod android_connection;

#[cfg(mobile)]
#[tauri::mobile_entry_point]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = android_connection::install(builder);
    builder
        .run(tauri::generate_context!())
        .expect("error while running Harness mobile");
}
