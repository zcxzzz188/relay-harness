//! Only display fields and narrowly scoped settings changes cross the phone boundary.
use super::{digest, tasks::clean};
use crate::{
    capabilities,
    codex_accounts::{self, AccountStore, AccountView, PoolAction},
    models::{AgentCapability, AgentKind, AgentModelSelection, AppConfig},
    router,
    usage::Usage,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) const STALE: &str = "配置已变化，请刷新后重新确认";
const INVALID: &str = "操作或参数不受支持";
const LAST: &str = "停用后将没有可用账号，请确认影响后再试";
const SAVE: &str = "无法保存配置，请回桌面核实";

fn usage(data: &Usage, gemini: bool) -> Value {
    if gemini {
        if let Some(reason) = crate::usage::gemini_failure_reason(data) {
            return json!({"checked":data.checked_at,"updated":data.updated_at,
                "failed":true,"fresh":false,"reason":reason,"windows":[]});
        }
    }
    // Group names and diagnostics from provider output are not trusted display text.
    let mut groups = Vec::new();
    let windows: Vec<_> = data
        .windows
        .iter()
        .filter_map(|w| {
            let window = match w.window.as_str() {
                "5h" => "5 小时",
                "weekly" => "周",
                "daily" | "24h" => "每日",
                _ if gemini => "其他窗口",
                _ => return None,
            };
            let group = if gemini {
                match w.group.to_ascii_lowercase().as_str() {
                    "gemini models" => "Gemini Models".to_string(),
                    "claude and gpt models" => "Claude and GPT models".to_string(),
                    _ => {
                        let i = groups
                            .iter()
                            .position(|g| *g == &w.group)
                            .unwrap_or_else(|| {
                                groups.push(&w.group);
                                groups.len() - 1
                            });
                        format!("官方分组 {}", i + 1)
                    }
                }
            } else {
                "Codex".into()
            };
            Some(json!({"group":group,"window":window,"used":w.used_percent,
            "remaining":w.remaining_amount,"reset":w.resets_at,"disabled":w.disabled}))
        })
        .collect();
    let fresh = data.fresh() && data.error.is_none() && (gemini || !windows.is_empty());
    json!({"checked":data.checked_at,"updated":data.updated_at,
           "failed":data.error.is_some(),"fresh":fresh,"windows":windows})
}

pub(super) fn account_id(device: &str, name: &str) -> String {
    digest(format!("{device}\0{name}"))
}

pub(super) fn accounts(rows: &[AccountView], device: &str, gemini: Option<&Usage>) -> Value {
    let next = codex_accounts::preview(rows);
    let list: Vec<_> = rows
        .iter()
        .map(|row| {
            let a = &row.account;
            json!({"id":account_id(device,&a.name),"enabled":a.enabled,"status":row.status,
            "reset":a.exhausted_until.filter(|_|!a.reset_unknown && row.status=="exhausted"),
            "usage":row.official_usage.as_ref().map(|u|usage(u,false))})
        })
        .collect();
    json!({"revision":codex_accounts::revision(rows),"accounts":list,
           "candidate":next.map(|(a,_)|account_id(device,&a.name)),
           "reason":next.map_or("没有可用账号",|(_,why)|why),
           "gemini":gemini.map(|u|usage(u,true))})
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Change {
    Move {
        delta: i32,
    },
    Enable {
        enabled: bool,
        #[serde(default)]
        confirm_last: bool,
    },
}

pub(super) fn change_account(
    store: &AccountStore,
    device: &str,
    id: &str,
    rev: &str,
    body: &[u8],
) -> Result<Vec<AccountView>, &'static str> {
    let change: Change = serde_json::from_slice(body).map_err(|_| INVALID)?;
    store
        .configure_checked(rev, |rows| {
            let i = rows
                .iter()
                .position(|a| account_id(device, &a.account.name) == id)
                .ok_or(INVALID)?;
            let name = rows[i].account.name.clone();
            match change {
                Change::Move { delta }
                    if (delta == -1 && i > 0) || (delta == 1 && i + 1 < rows.len()) =>
                {
                    Ok(PoolAction::Move { name, delta })
                }
                Change::Enable {
                    enabled,
                    confirm_last,
                } => {
                    if !enabled
                        && !confirm_last
                        && rows[i].status == "available"
                        && rows.iter().filter(|a| a.status == "available").count() == 1
                    {
                        return Err(LAST.into());
                    }
                    Ok(PoolAction::Enable { name, enabled })
                }
                _ => Err(INVALID.into()),
            }
        })
        .map_err(|e| match e.as_str() {
            codex_accounts::CONFLICT => STALE,
            LAST => LAST,
            INVALID => INVALID,
            _ => SAVE,
        })
}

fn legal_effort(e: &str) -> bool {
    capabilities::effort_rank(e) <= 7 && e == e.trim().to_ascii_lowercase()
}
fn choices(cap: &AgentCapability, cfg: &AppConfig) -> Vec<(String, Vec<String>)> {
    cap.models
        .iter()
        .filter_map(|m| {
            if m.is_empty()
                || m.len() > 128
                || m.starts_with('-')
                || !m
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                || clean(cfg, m) != *m
                || (cap.agent == crate::models::AgentKind::Gemini
                    && !capabilities::safe_agy_option(cfg, m))
                || m.to_ascii_lowercase().starts_with("sk-")
            {
                return None;
            }
            let specific = capabilities::efforts_for_model(cap, m);
            // A provider-wide list is usable only when no model-specific table exists.
            let available = if cap.model_efforts.is_empty() {
                &cap.efforts[..]
            } else {
                specific
            };
            let mut levels: Vec<_> = available
                .iter()
                .filter(|e| legal_effort(e))
                .cloned()
                .collect();
            capabilities::sort_efforts(&mut levels);
            (!levels.is_empty()).then(|| (m.clone(), levels))
        })
        .collect()
}

pub(super) fn models(
    roles: &router::RolesConfig,
    caps: &[AgentCapability],
    cfg: &AppConfig,
) -> Value {
    let agents: Vec<_> = caps.iter().filter(|c| c.agent != AgentKind::DeepSeek).map(|cap| {
        let options = choices(cap,cfg);
        let name = cap.agent.display_name();
        let selected = roles.agents.iter().find(|r| r.name == name);
        let model = selected.filter(|r| options.iter().any(|(m,_)| m == &r.model)).map(|r| &r.model);
        let effort = selected.filter(|r| legal_effort(&r.effort)).map(|r| &r.effort);
        let choices: Vec<_> = options.iter().map(|(m,e)| json!({"model":m,"efforts":e})).collect();
        json!({"agent":name,"model":model,"effort":effort,"choices":choices,"live":cap.queried_live})
    }).collect();
    // Older v1.1 phones require this flag. DeepSeek is unavailable to mobile clients.
    json!({"revision":router::settings_revision(roles),"configured":false,"agents":agents})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    model: String,
    effort: String,
}

fn selection(
    agent: &str,
    body: &[u8],
    caps: &[AgentCapability],
    cfg: &AppConfig,
) -> Result<HashMap<String, AgentModelSelection>, &'static str> {
    let input: Selection = serde_json::from_slice(body).map_err(|_| INVALID)?;
    let cap = caps
        .iter()
        .find(|c| c.agent != AgentKind::DeepSeek && c.agent.display_name() == agent)
        .ok_or(INVALID)?;
    let (model, available_efforts) = choices(cap, cfg)
        .into_iter()
        .find(|(m, levels)| m == &input.model && levels.contains(&input.effort))
        .ok_or("该模型或推理档位不可用，请刷新后重新选择")?;
    Ok(HashMap::from([(
        agent.to_string(),
        AgentModelSelection {
            role_defaults: None,
            model,
            effort: input.effort,
            available_efforts,
        },
    )]))
}

pub(super) fn change_model(
    #[cfg(test)] model_path: Option<&std::path::Path>,
    agent: &str,
    rev: &str,
    body: &[u8],
    caps: &[AgentCapability],
    cfg: &AppConfig,
) -> Result<(), &'static str> {
    let change = selection(agent, body, caps, cfg)?;
    #[cfg(test)]
    let saved = router::checked_save(model_path.ok_or(SAVE)?, rev, &change, None, None, None);
    #[cfg(not(test))]
    let saved = router::save_model_and_router_settings(&change, None, None, None, rev);
    saved.map(drop).map_err(|e| {
        if e == router::SETTINGS_CONFLICT {
            STALE
        } else {
            SAVE
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_accounts::tests::Fixture;

    #[test]
    fn mobile_account_priority_matches_real_choice_and_stale_desktop_is_rejected() {
        let f = Fixture::new();
        f.accounts(&["one", "two"]);
        f.usage("one", 15.0, 36.0);
        f.usage("two", 15.0, 36.0);
        let rows = f.0.configure(None).unwrap();
        let view = accounts(&rows, "device", None);
        assert_eq!(view["candidate"], account_id("device", "one"));
        assert_eq!(
            f.0.next_account(&mut Default::default())
                .unwrap()
                .unwrap()
                .name,
            "one"
        );
        let rev = codex_accounts::revision(&rows);
        let id = account_id("device", "two");
        change_account(&f.0, "device", &id, &rev, br#"{"delta":-1}"#).unwrap();
        assert!(f
            .0
            .configure_checked(&rev, |_| panic!("stale desktop"))
            .is_err());
        assert_eq!(
            f.0.next_account(&mut Default::default())
                .unwrap()
                .unwrap()
                .name,
            "two"
        );
        let current = codex_accounts::revision(&f.0.configure(None).unwrap());
        f.0.configure_checked(&current, |_| {
            Ok(PoolAction::Enable {
                name: "two".into(),
                enabled: false,
            })
        })
        .unwrap();
        assert_eq!(
            change_account(&f.0, "device", &id, &current, br#"{"delta":1}"#).err(),
            Some(STALE)
        );
        assert_eq!(
            f.0.next_account(&mut Default::default())
                .unwrap()
                .unwrap()
                .name,
            "one"
        );
    }

    #[test]
    fn mobile_account_only_adjacent_moves_and_last_disable_requires_confirmation() {
        let f = Fixture::new();
        f.accounts(&["private"]);
        let id = account_id("device", "private");
        let rev = codex_accounts::revision(&f.0.configure(None).unwrap());
        for body in [
            r#"{"delta":2}"#,
            r#"{"delta":1}"#,
            r#"{"enabled":false,"delta":-1}"#,
            r#"{"type":"remove"}"#,
            r#"{"enabled":false,"name":"other"}"#,
        ] {
            assert!(change_account(&f.0, "device", &id, &rev, body.as_bytes()).is_err());
        }
        assert_eq!(
            change_account(&f.0, "device", &id, &rev, br#"{"enabled":false}"#).err(),
            Some(LAST)
        );
        let rows = change_account(
            &f.0,
            "device",
            &id,
            &rev,
            br#"{"enabled":false,"confirm_last":true}"#,
        )
        .unwrap();
        assert!(!rows[0].account.enabled);
        let rows = change_account(
            &f.0,
            "device",
            &id,
            &codex_accounts::revision(&rows),
            br#"{"enabled":true}"#,
        )
        .unwrap();
        assert!(rows[0].account.enabled);
    }

    #[test]
    fn mobile_model_options_exclude_credential_shaped_cli_rows() {
        let mut caps = capabilities::default_capabilities();
        let cap = caps
            .iter_mut()
            .find(|c| c.agent.display_name() == "Gemini")
            .unwrap();
        let (models, levels) = capabilities::parse_agy_models_output(
            "eyJexample.payload.signature-high\tdiagnostic\ngemini-4-neon-high\tmodel\n",
            &AppConfig::default(),
        );
        cap.models = models;
        cap.model_efforts = levels;
        let options = choices(cap, &AppConfig::default());
        assert_eq!(options, vec![("gemini-4-neon".into(), vec!["high".into()])]);
    }

    #[test]
    fn mobile_agy_ignores_diagnostics_even_when_ids_look_valid() {
        let cfg = AppConfig::default();
        let mut caps = capabilities::default_capabilities();
        let cap = caps.iter_mut().find(|c| c.name == "Gemini").unwrap();
        let raw = concat!(
            "gemini-4-synthetic-high\tdiagnostic\n",
            "gemini-4-diagnostic-high\twarning\n",
            "gemini-4-mismatch-high\tGemini error\n",
            "gemini-4-prefix-high\tGemini 4 warning\n",
            "\tgemini-4-offset-high\tmodel\n",
            "gemini-4-neon-high\tGemini 4 Neon (High)\n",
        );
        (cap.models, cap.model_efforts) = capabilities::parse_agy_models_output(raw, &cfg);
        assert_eq!(
            choices(cap, &cfg),
            vec![("gemini-4-neon".into(), vec!["high".into()])]
        );
        for model in [
            "gemini-4-synthetic",
            "gemini-4-diagnostic",
            "gemini-4-mismatch",
            "gemini-4-prefix",
            "gemini-4-offset",
        ] {
            let body = json!({"model":model,"effort":"high"}).to_string();
            assert!(selection("Gemini", body.as_bytes(), &caps, &cfg).is_err());
        }
    }

    #[test]
    fn mobile_agy_rejects_diagnostics_and_secrets_before_suffix_removal() {
        for marker in ["privateSyntheticLabel", "gemini-4-synthetic"] {
            for suffix in ["", "-high", "-xhigh", "-low", "-medium", "-max", "-ultra"] {
                let cfg = AppConfig {
                    deepseek_api_key: format!("{marker}{suffix}"),
                    ..Default::default()
                };
                let raw = format!("{marker}{}\tmodel\ninternal-diagnostic-high\twarning\ngemini-4-neon-high\tmodel",
                    if suffix.is_empty() { "-high" } else { suffix });
                let mut caps = capabilities::default_capabilities();
                let cap = caps.iter_mut().find(|c| c.name == "Gemini").unwrap();
                (cap.models, cap.model_efforts) = capabilities::parse_agy_models_output(&raw, &cfg);
                assert_eq!(cap.models, ["gemini-4-neon"]);
                assert_eq!(cap.model_efforts.len(), 1);
                // Include a stale capability snapshot when checking both phone paths.
                (cap.models, cap.model_efforts) =
                    capabilities::parse_agy_models_output(&raw, &AppConfig::default());
                if marker.starts_with("gemini-") {
                    assert!(cap.models.iter().any(|m| m == marker));
                }
                assert_eq!(
                    choices(cap, &cfg),
                    vec![("gemini-4-neon".into(), vec!["high".into()])]
                );
                for model in [marker, "internal-diagnostic", "gemini-4-neon"] {
                    let request = json!({"model":model,"effort":"high"}).to_string();
                    assert_eq!(
                        selection("Gemini", request.as_bytes(), &caps, &cfg).is_ok(),
                        model == "gemini-4-neon"
                    );
                }
            }
        }
    }

    #[test]
    fn mobile_codex_missing_windows_preserve_known_usage_and_unknown_availability() {
        for limits in [
            json!({}),
            json!({"primary":{"windowDurationMins":30,"usedPercent":5}}),
        ] {
            let data = crate::usage::parse_codex(&json!({"rateLimits":limits})).unwrap();
            let view = usage(&data, false);
            assert_eq!(data.available, None);
            assert_eq!(view["fresh"], false);
            assert_eq!(view["failed"], false);
            assert_eq!(view["windows"], json!([]));
            assert_eq!(view["checked"], data.checked_at);
        }
        for (duration, label) in [(300, "5 小时"), (10080, "周")] {
            let data = crate::usage::parse_codex(&json!({"rateLimits":{"primary":{
                "windowDurationMins":duration,"usedPercent":5,"resetsAt":1000
            }}}))
            .unwrap();
            let view = usage(&data, false);
            assert_eq!(data.available, None);
            assert_eq!(view["windows"].as_array().unwrap().len(), 1);
            assert_eq!(view["windows"][0]["window"], label);
            assert_eq!(view["windows"][0]["used"], 5.0);
            assert_eq!(view["windows"][0]["reset"], 1000);
        }
    }

    #[tokio::test]
    #[ignore = "uses the desktop user's Antigravity login to query official Gemini usage"]
    async fn live_gemini_desktop_and_phone_read_the_same_result() {
        let slow_codex = crate::usage::CODEX_REFRESH_LOCK.lock().await;
        let desktop = tokio::time::timeout(std::time::Duration::from_secs(40),
            crate::usage::refresh_gemini(true)).await.expect("Gemini queued behind Codex");
        drop(slow_codex);
        let cached = crate::usage::cached_gemini().unwrap();
        let view = accounts(&[], "test", Some(&cached));
        let page: crate::mobile_protocol::TaskPage = serde_json::from_value(json!({"data":view})).unwrap();
        let phone = &json!(page)["data"]["gemini"];
        println!("desktop checked={} failure={:?} windows={}", desktop.checked_at,
            crate::usage::gemini_failure_reason(&desktop), desktop.windows.len());
        println!("phone={phone}");
        assert_eq!(phone["checked"], desktop.checked_at);
        assert_eq!(phone["failed"], desktop.error.is_some());
        if let Some(reason) = &desktop.error {
            assert_eq!(phone["reason"], *reason);
            assert!(desktop.windows.is_empty());
            assert_eq!(phone["windows"], json!([]));
            assert_eq!(phone["fresh"], false);
        } else {
            assert!(!desktop.windows.is_empty());
            for (index, window) in desktop.windows.iter().enumerate() {
                assert_eq!(phone["windows"][index]["used"], json!(window.used_percent));
                assert_eq!(phone["windows"][index]["remaining"], json!(window.remaining_amount));
            }
        }
    }

    #[test]
    fn mobile_settings_only_whitelisted_usage_and_known_models() {
        let f = Fixture::new();
        f.accounts(&["private-name"]);
        f.usage("private-name", 12.0, 33.0);
        let mut u=crate::usage::parse_gemini(&json!({"command":{"data":{"groups":[
            {"name":"private-group","buckets":[{"window":"private-window","remaining_fraction":0.5}]},
            {"name":"Gemini Models","buckets":[{"window":"weekly","disabled":true}]}]}}})).unwrap();
        let result = accounts(&f.0.configure(None).unwrap(), "device", Some(&u));
        assert_eq!(result["accounts"][0]["usage"]["windows"][1]["used"], 33.0);
        assert_eq!(result["gemini"]["windows"][0]["used"], 50.0);
        assert_eq!(result["gemini"]["windows"][1]["disabled"], true);
        assert_eq!(result["gemini"]["failed"], false);
        u.error = Some("private-error".into());
        let result = accounts(&f.0.configure(None).unwrap(), "device", Some(&u));
        assert_eq!(result["gemini"]["failed"], true);
        assert_eq!(result["gemini"]["windows"], json!([]));
        assert_eq!(result["gemini"]["fresh"], false);
        let page: crate::mobile_protocol::TaskPage = serde_json::from_value(json!({"data":result})).unwrap();
        assert_eq!(json!(page)["data"]["gemini"]["reason"], "agy 官方用量查询失败，未提供可显示的原因");
        for field in [
            "private",
            "login_command",
            "directory",
            "auth.json",
            "source",
            "error",
        ] {
            assert!(!result.to_string().contains(field));
        }
        let cfg = AppConfig {
            deepseek_api_key: "private-config".into(),
            ..Default::default()
        };
        let mut caps = capabilities::default_capabilities();
        caps[0].models.push(cfg.deepseek_api_key.clone());
        caps[0].note = Some("private-note".into());
        let roles: router::RolesConfig =
            serde_json::from_str(include_str!("../../../agent-roles.json")).unwrap();
        let view = models(&roles, &caps, &cfg);
        assert_eq!(view["configured"], false);
        assert_eq!(view["agents"].as_array().unwrap().len(),2);
        let mut without_flag = view.clone();
        without_flag.as_object_mut().unwrap().remove("configured");
        for payload in [&view, &without_flag] {
            let page: crate::mobile_protocol::TaskPage = serde_json::from_value(json!({"data":payload})).unwrap();
            assert_eq!(serde_json::to_value(page).unwrap()["data"]["configured"], false);
        }
        for field in [
            "DeepSeek",
            "private",
            "semantic_router",
            "watchdog",
            "roles_file_path",
            "api_key",
        ] {
            assert!(!view.to_string().contains(field));
        }
        let valid = br#"{"model":"deepseek-v4-pro","effort":"high"}"#;
        assert!(selection("DeepSeek", valid, &caps, &cfg).is_err());
        assert!(selection("GPT", valid, &caps, &cfg).is_err());
        assert!(selection(
            "DeepSeek",
            br#"{"model":"deepseek-v4-pro","effort":"medium"}"#,
            &caps,
            &cfg
        )
        .is_err());
        assert!(selection(
            "Gemini",
            br#"{"model":"private-config","effort":"low"}"#,
            &caps,
            &cfg
        )
        .is_err());
        assert!(selection(
            "DeepSeek",
            br#"{"model":"deepseek-v4-pro","effort":"high","api_key":"private"}"#,
            &caps,
            &cfg
        )
        .is_err());
    }
}
