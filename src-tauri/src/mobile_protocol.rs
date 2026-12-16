//! Shared wire types. Neither platform starts a network service in this module.
use serde::{Deserialize, Serialize};

pub const PROTOCOL_MAJOR: u16 = 1;

#[derive(Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct TaskQuery {
    id: String,
    batch: String,
    cursor: String,
    status: String,
    project: String,
    task: String,
    etag: String,
    operation: String,
    key: String,
    revision: String,
    payload: String,
}

#[derive(Serialize, Deserialize)]
pub struct TaskPage {
    unchanged: Option<bool>,
    etag: Option<String>,
    data: Option<TaskData>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum TaskData {
    Accounts {
        revision: String,
        accounts: Vec<Account>,
        candidate: Option<String>,
        reason: String,
        gemini: Option<OfficialUsage>,
    },
    Models {
        revision: String,
        configured: bool,
        agents: Vec<AgentSettings>,
    },
    Catalog {
        projects: Vec<Project>,
        sessions: Vec<Session>,
        models: Vec<Model>,
    },
    Receipt {
        state: String,
        order: Option<Vec<String>>,
        id: String,
        task: String,
        reason: String,
    },
    List {
        items: Vec<TaskItem>,
        next: Option<String>,
        active: bool,
    },
    Detail(TaskItem),
    Results {
        batch: String,
        result: Option<TaskText>,
        files: Vec<TaskFile>,
        missing: bool,
        next: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Account {
    id: String,
    enabled: bool,
    status: String,
    reset: Option<i64>,
    usage: Option<OfficialUsage>,
}
#[derive(Serialize, Deserialize)]
struct OfficialUsage {
    checked: i64,
    updated: Option<i64>,
    fresh: bool,
    failed: bool,
    windows: Vec<QuotaWindow>,
}
#[derive(Serialize, Deserialize)]
struct QuotaWindow {
    group: String,
    window: String,
    used: Option<f64>,
    remaining: Option<f64>,
    reset: Option<i64>,
    disabled: bool,
}
#[derive(Serialize, Deserialize)]
struct AgentSettings {
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    live: bool,
    choices: Vec<ModelChoice>,
}
#[derive(Serialize, Deserialize)]
struct ModelChoice {
    model: String,
    efforts: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct TaskItem {
    id: String,
    task: String,
    session: String,
    project: String,
    status: String,
    source: String,
    at: i64,
    note: String,
    summary: Option<String>,
    quota: Option<WaitTimes>,
    runs: Vec<Run>,
    delivery: Option<String>,
    batch: Option<String>,
    steps: Option<Vec<Step>>,
    revision: Option<String>,
    actions: Option<Vec<String>>,
    allowed: Option<Vec<String>>,
    expected: Option<usize>,
    original: Option<Original>,
}
#[derive(Serialize, Deserialize)]
struct Project {
    id: String,
    name: String,
}
#[derive(Serialize, Deserialize)]
struct Session {
    id: String,
    name: String,
    project: String,
    allowed: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Model {
    agent: String,
    model: String,
    preferred: bool,
    efforts: std::collections::HashMap<String, String>,
}
#[derive(Serialize, Deserialize)]
struct Original {
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    #[serde(default)]
    pending: bool,
    requested: Option<String>,
    #[serde(default)]
    supplement: bool,
}
#[derive(Serialize, Deserialize)]
struct WaitTimes {
    checking: bool,
    reset: Option<i64>,
    next: i64,
}
#[derive(Serialize, Deserialize)]
struct Run {
    number: usize,
    agent: String,
    seconds: u64,
    approval: bool,
}
#[derive(Serialize, Deserialize)]
struct Step {
    number: usize,
    agent: String,
    review: bool,
    done: bool,
    model: Option<String>,
    requested: Option<String>,
    mapped: Option<String>,
    reported: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct TaskText {
    number: usize,
    agent: String,
    text: String,
    verdict: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct TaskFile {
    name: String,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DesktopMeta {
    pub desktop_version: String,
    pub protocol_major: u16,
    pub instance_id: String,
    pub permissions: Vec<String>,
    pub features: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Compatibility {
    Matched,
    CompatibleVersionMismatch,
    UpgradeRequired,
}

impl DesktopMeta {
    pub fn compatibility(&self) -> Compatibility {
        if self.protocol_major != PROTOCOL_MAJOR {
            Compatibility::UpgradeRequired
        } else if self.desktop_version != env!("CARGO_PKG_VERSION") {
            Compatibility::CompatibleVersionMismatch
        } else {
            Compatibility::Matched
        }
    }
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use tauri_utils::{config::parse::read_from, platform::Target};

    #[test]
    fn merged_platform_configs_keep_desktop_services_out_of_android() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (desktop, _) = read_from(Target::Windows, root).unwrap();
        let (mobile, _) = read_from(Target::Android, root).unwrap();
        let package: serde_json::Value =
            serde_json::from_str(include_str!("../../package.json")).unwrap();
        let lock: serde_json::Value =
            serde_json::from_str(include_str!("../../package-lock.json")).unwrap();
        assert_eq!(package["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(lock["version"], package["version"]);
        assert_eq!(lock["packages"][""]["version"], package["version"]);
        for config in [&desktop, &mobile] {
            serde_json::from_value::<tauri::Config>(config.clone()).unwrap();
            assert_eq!(config["version"], package["version"]);
        }
        assert_eq!(desktop["identifier"], "com.harness.desktop");
        assert_eq!(desktop["build"]["frontendDist"], "../dist");
        assert_eq!(desktop["bundle"]["targets"], "nsis");
        assert!(desktop["plugins"]["updater"].is_object());

        assert_eq!(mobile["identifier"], "com.harness.mobile");
        assert_eq!(mobile["build"]["frontendDist"], "../dist-mobile");
        assert_eq!(mobile["build"]["beforeDevCommand"], "npm run build:mobile");
        assert_eq!(
            mobile["build"]["beforeBuildCommand"],
            "npm run build:mobile"
        );
        assert!(mobile["build"].get("devUrl").is_none());
        assert_eq!(mobile["app"]["windows"].as_array().unwrap().len(), 1);
        assert_eq!(mobile["app"]["windows"][0]["label"], "main");
        assert_eq!(mobile["app"]["windows"][0]["url"], "index.html");
        assert_eq!(mobile["app"]["windows"][0]["useHttpsScheme"], true);
        assert_eq!(
            mobile["app"]["security"]["capabilities"],
            json!([{"identifier": "mobile-shell", "windows": ["main"], "permissions": []}])
        );
        assert_eq!(mobile["plugins"], json!({}));
        assert!(mobile["bundle"]["resources"].is_null());
        assert!(mobile["bundle"]["externalBin"].is_null());
        assert_eq!(mobile["bundle"]["targets"], json!([]));
        assert_eq!(mobile["bundle"]["createUpdaterArtifacts"], false);
        assert_eq!(mobile["bundle"]["android"]["minSdkVersion"], 24);
    }

    #[test]
    fn protocol_mismatch_takes_precedence_over_release_version() {
        let mut meta = DesktopMeta {
            desktop_version: env!("CARGO_PKG_VERSION").into(),
            protocol_major: PROTOCOL_MAJOR,
            instance_id: "test".into(),
            permissions: vec![],
            features: vec![],
        };
        assert_eq!(meta.compatibility(), Compatibility::Matched);
        meta.protocol_major += 1;
        assert_eq!(meta.compatibility(), Compatibility::UpgradeRequired);
        meta.desktop_version = "0.0.1".into();
        assert_eq!(meta.compatibility(), Compatibility::UpgradeRequired);
        meta.protocol_major = PROTOCOL_MAJOR;
        assert_eq!(
            meta.compatibility(),
            Compatibility::CompatibleVersionMismatch
        );
    }
}
