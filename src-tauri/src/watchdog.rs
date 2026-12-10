use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::models::{
    ProcessEvent, ProcessEventKind, ProcessEventStatus, SemanticRouterConfig,
};
use crate::semantic_router;
use crate::stream_parser;

pub const WATCHDOG_TIMEOUT_SECS: u64 = 15;
pub const WATCHDOG_MAX_TRAJECTORY_EVENTS: usize = 50;
pub const WATCHDOG_MAX_TRAJECTORY_WINDOW_SECS: u64 = 1800; // 30 minutes
pub const WATCHDOG_MAX_TRAJECTORY_BYTES: usize = 8 * 1024; // ~8KB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogVerdict {
    Progressing,
    Loop,
    Unclear,
}

impl WatchdogVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchdogVerdict::Progressing => "progressing",
            WatchdogVerdict::Loop => "loop",
            WatchdogVerdict::Unclear => "unclear",
        }
    }

    pub fn as_zh(&self) -> &'static str {
        match self {
            WatchdogVerdict::Progressing => "正常推进",
            WatchdogVerdict::Loop => "陷入循环",
            WatchdogVerdict::Unclear => "暂不明确",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogConfidence {
    High,
    Medium,
    Low,
}

impl WatchdogConfidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchdogConfidence::High => "high",
            WatchdogConfidence::Medium => "medium",
            WatchdogConfidence::Low => "low",
        }
    }

    pub fn as_zh(&self) -> &'static str {
        match self {
            WatchdogConfidence::High => "高",
            WatchdogConfidence::Medium => "中",
            WatchdogConfidence::Low => "低",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogDecision {
    pub verdict: WatchdogVerdict,
    pub confidence: WatchdogConfidence,
    pub reason: String,
}

impl WatchdogDecision {
    /// Only `verdict == loop` AND `confidence == high` justifies terminating the process.
    pub fn is_high_confidence_loop(&self) -> bool {
        self.verdict == WatchdogVerdict::Loop && self.confidence == WatchdogConfidence::High
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogTriggerKind {
    /// Periodic progress check (every 30 minutes).
    Periodic,
    /// Idle check after continuous silence with no output/events.
    Idle {
        silent_secs: u64,
        extension_index: usize,
        max_extensions: usize,
    },
}

#[derive(Debug, Clone)]
pub struct WatchdogInput {
    pub task_description: String,
    pub elapsed_secs: u64,
    pub trigger: WatchdogTriggerKind,
    pub trajectory_text: String,
    pub event_count: usize,
    pub current_command: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrajectorySnapshot {
    pub text: String,
    pub event_count: usize,
    pub current_command: Option<String>,
}

/// Thread-safe live trajectory recorder shared between the streaming reader and background watchdog checks.
#[derive(Default)]
pub struct TrajectoryRecorder {
    inner: Mutex<TrajectoryInner>,
}

#[derive(Default)]
struct TrajectoryInner {
    entries: Vec<(Instant, ProcessEvent)>,
    index_by_id: HashMap<String, usize>,
}

impl TrajectoryRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record or update a live `ProcessEvent` with the current timestamp.
    /// Watchdog's own judgment events are excluded so watchdog only evaluates the agent's real trajectory.
    pub fn record(&self, ev: &ProcessEvent) {
        self.record_at(Instant::now(), ev);
    }

    pub fn record_at(&self, now: Instant, ev: &ProcessEvent) {
        if ev.kind == ProcessEventKind::Watchdog {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(&idx) = guard.index_by_id.get(&ev.id) {
            guard.entries[idx] = (now, ev.clone());
        } else {
            let idx = guard.entries.len();
            guard.index_by_id.insert(ev.id.clone(), idx);
            guard.entries.push((now, ev.clone()));
        }
    }

    /// Capture a non-blocking snapshot of recent events:
    /// intersection of "last `max_events`" and "within `max_window`", truncated to ~`max_bytes`.
    pub fn snapshot(&self) -> TrajectorySnapshot {
        self.build_snapshot(
            Instant::now(),
            WATCHDOG_MAX_TRAJECTORY_EVENTS,
            Duration::from_secs(WATCHDOG_MAX_TRAJECTORY_WINDOW_SECS),
            WATCHDOG_MAX_TRAJECTORY_BYTES,
        )
    }

    pub fn build_snapshot(
        &self,
        now: Instant,
        max_events: usize,
        max_window: Duration,
        max_bytes: usize,
    ) -> TrajectorySnapshot {
        let entries: Vec<(Instant, ProcessEvent)> = match self.inner.lock() {
            Ok(g) => g.entries.clone(),
            Err(_) => Vec::new(),
        };

        // Current running command if available; otherwise fall back to the most recent command event.
        let current_command = entries
            .iter()
            .rev()
            .find(|(_, ev)| {
                ev.kind == ProcessEventKind::Command && ev.status == ProcessEventStatus::Running
            })
            .or_else(|| {
                entries
                    .iter()
                    .rev()
                    .find(|(_, ev)| ev.kind == ProcessEventKind::Command)
            })
            .map(|(_, ev)| format_command_summary(ev));

        // Take the smaller set between "within last 30 minutes" and "last 50 events".
        let mut recent: Vec<&ProcessEvent> = entries
            .iter()
            .filter(|(ts, _)| now.saturating_duration_since(*ts) <= max_window)
            .map(|(_, ev)| ev)
            .collect();
        if recent.len() > max_events {
            let start = recent.len() - max_events;
            recent = recent.split_off(start);
        }

        if recent.is_empty() {
            return TrajectorySnapshot {
                text: "（暂无结构化工具/思考轨迹事件）".to_string(),
                event_count: 0,
                current_command,
            };
        }

        // Keep newest events within `max_bytes` budget.
        let omitted_prefix = "...[较早轨迹已截断]\n";
        let mut chosen_rev: Vec<String> = Vec::new();
        let mut used_bytes = omitted_prefix.len();
        let mut truncated = false;

        for ev in recent.iter().rev() {
            let formatted = format_event_for_watchdog(ev);
            let cost = formatted.len() + 1;
            if !chosen_rev.is_empty() && used_bytes + cost > max_bytes {
                truncated = true;
                break;
            }
            if chosen_rev.is_empty() && used_bytes + cost > max_bytes {
                let budget = max_bytes.saturating_sub(used_bytes);
                chosen_rev.push(truncate_utf8_prefix(&formatted, budget));
                truncated = true;
                break;
            }
            used_bytes += cost;
            chosen_rev.push(formatted);
        }

        if chosen_rev.len() < recent.len() {
            truncated = true;
        }
        chosen_rev.reverse();
        let event_count = chosen_rev.len();

        let mut text = String::new();
        if truncated {
            text.push_str(omitted_prefix);
        }
        text.push_str(&chosen_rev.join("\n"));

        TrajectorySnapshot {
            text,
            event_count,
            current_command,
        }
    }
}

fn format_command_summary(ev: &ProcessEvent) -> String {
    let status = match ev.status {
        ProcessEventStatus::Running => "运行中",
        ProcessEventStatus::Done => "已完成",
        ProcessEventStatus::Error => "失败",
        ProcessEventStatus::Denied => "已拒绝",
    };
    let mut s = format!("[{}] {}", status, ev.title.trim());
    if let Some(ref detail) = ev.detail {
        let trimmed = detail.trim();
        if !trimmed.is_empty() && trimmed != ev.title.trim() {
            s.push_str(" | ");
            s.push_str(&truncate_single_line(trimmed, 240));
        }
    }
    s
}

fn format_event_for_watchdog(ev: &ProcessEvent) -> String {
    let kind = match ev.kind {
        ProcessEventKind::Thinking => "思考",
        ProcessEventKind::Command => "命令",
        ProcessEventKind::FileOp => "文件",
        ProcessEventKind::ToolCall => "工具",
        ProcessEventKind::Watchdog => "watchdog",
    };
    let status = match ev.status {
        ProcessEventStatus::Running => "进行中",
        ProcessEventStatus::Done => "完成",
        ProcessEventStatus::Error => "出错",
        ProcessEventStatus::Denied => "已拒绝",
    };
    let dur = ev
        .duration_ms
        .map(|ms| format!(" {:.1}s", ms as f64 / 1000.0))
        .unwrap_or_default();
    let mut line = format!("[{}] [{}/{}{}] {}", ev.timestamp, kind, status, dur, ev.title.trim());
    if let Some(ref detail) = ev.detail {
        let trimmed = detail.trim();
        if !trimmed.is_empty() && trimmed != ev.title.trim() {
            line.push_str("\n  ");
            line.push_str(&truncate_single_line(trimmed, 360));
        }
    }
    line
}

/// Resolve the DeepSeek model used by watchdog.
/// Reuses the semantic router's configured model regardless of whether semantic routing is enabled.
/// Falls back to `deepseek-flash` if semantic router is set to a non-DeepSeek agent or empty model.
pub fn resolve_watchdog_model(sr_cfg: &SemanticRouterConfig) -> String {
    if sr_cfg.agent.trim().eq_ignore_ascii_case("deepseek") {
        let model = sr_cfg.model.trim();
        if !model.is_empty() {
            return model.to_string();
        }
    }
    "deepseek-flash".to_string()
}

/// Build system and user prompts for the watchdog progress evaluator.
pub fn build_watchdog_prompts(input: &WatchdogInput) -> (String, String) {
    let system_prompt = "你是执行进度监督器（watchdog），只负责阅读 agent 的执行轨迹并判断是否仍在取得实际进展，还是已经陷入死循环。\n\
必须仅输出一个严格 JSON 对象，不要输出任何额外文字、解释或 markdown：\n\
{\"verdict\": \"progressing\" | \"loop\" | \"unclear\", \"confidence\": \"high\" | \"medium\" | \"low\", \"reason\": \"一句话，中文\"}\n\n\
判断标准：\n\
- 实际进展（progressing）：有新文件产生、测试通过、换了新思路/新方法、里程碑在推进，或正在等待合理的长耗时命令（如编译/测试/打包/安装）与正常深度思考。\n\
- 陷入循环（loop）：同一个命令反复失败、同一个错误来回出现、同一批文件来回改、长时间没有任何新东西。\n\
- 无法确定（unclear）：轨迹信息不足、看不出是否在循环或有争议时，返回 unclear。\n\n\
误杀代价比继续跑更高：只有当你非常确定 agent 陷入死循环时，才返回 verdict=\"loop\" 且 confidence=\"high\"；其他情况宁可返回 progressing、unclear 或非 high 置信度。";

    let elapsed_label = format_elapsed_zh(input.elapsed_secs);
    let mut sections = Vec::new();
    sections.push(format!(
        "步骤任务描述：\n{}",
        truncate_chars(input.task_description.trim(), 1000)
    ));
    sections.push(format!("已运行时长：{}", elapsed_label));

    match input.trigger {
        WatchdogTriggerKind::Periodic => {
            sections.push("检查类型：定期进度检查（每 30 分钟一次）".to_string());
        }
        WatchdogTriggerKind::Idle {
            silent_secs,
            extension_index,
            max_extensions,
        } => {
            sections.push(format!(
                "检查类型：空闲静默检查（已连续 {} 无任何输出/事件，当前为第 {}/{} 次延长检查）。请判断 agent 是在等待长耗时命令/正常思考（给 progressing 或 unclear），还是已经陷入循环/卡死（确定时给 loop + high）。",
                format_elapsed_zh(silent_secs),
                extension_index + 1,
                max_extensions
            ));
        }
    }

    if let Some(ref cmd) = input.current_command {
        sections.push(format!("当前/最近命令：\n{}", cmd));
    } else {
        sections.push("当前/最近命令：无".to_string());
    }

    sections.push(format!(
        "最近执行轨迹快照（共 {} 条事件）：\n{}",
        input.event_count, input.trajectory_text
    ));
    sections.push("请输出严格 JSON：".to_string());

    (system_prompt.to_string(), sections.join("\n\n"))
}

/// Strictly parse `{"verdict": ..., "confidence": ..., "reason": ...}` from model output.
pub fn parse_watchdog_json(raw: &str) -> Result<WatchdogDecision, String> {
    let json_str = semantic_router::extract_json_object_slice(raw)
        .ok_or_else(|| format!("watchdog 输出未包含合法 JSON 对象: {}", truncate_single_line(raw, 160)))?;
    let val: serde_json::Value = serde_json::from_str(json_str)
        .map_err(|e| format!("解析 watchdog JSON 失败: {e}"))?;

    let verdict_str = val
        .get("verdict")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| "watchdog JSON 缺少 verdict 字段".to_string())?;
    let verdict = match verdict_str.as_str() {
        "progressing" => WatchdogVerdict::Progressing,
        "loop" => WatchdogVerdict::Loop,
        "unclear" => WatchdogVerdict::Unclear,
        other => return Err(format!("watchdog verdict 取值非法: {other}")),
    };

    let conf_str = val
        .get("confidence")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| "watchdog JSON 缺少 confidence 字段".to_string())?;
    let confidence = match conf_str.as_str() {
        "high" => WatchdogConfidence::High,
        "medium" => WatchdogConfidence::Medium,
        "low" => WatchdogConfidence::Low,
        other => return Err(format!("watchdog confidence 取值非法: {other}")),
    };

    let reason = val
        .get("reason")
        .and_then(|v| v.as_str())
        .map(|s| truncate_single_line(s, 200))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| verdict.as_zh().to_string());

    Ok(WatchdogDecision {
        verdict,
        confidence,
        reason,
    })
}

/// Call DeepSeek directly via `semantic_router::call_deepseek_chat_api` with a hard 15s timeout.
pub async fn evaluate_with_deepseek(
    api_key: &str,
    model: &str,
    input: &WatchdogInput,
) -> Result<WatchdogDecision, String> {
    let (sys_prompt, user_prompt) = build_watchdog_prompts(input);
    let output = tokio::time::timeout(
        Duration::from_secs(WATCHDOG_TIMEOUT_SECS),
        semantic_router::call_deepseek_chat_api(api_key, model, &sys_prompt, &user_prompt),
    )
    .await
    .map_err(|_| format!("watchdog 调用超时（>{WATCHDOG_TIMEOUT_SECS} 秒）"))??;

    let finish_reason = output.finish_reason.as_deref().unwrap_or("unknown");
    let mut decision = parse_watchdog_json(&output.content)
        .map_err(|err| format!("{err}（finish_reason={finish_reason}）"))?;
    decision.reason.push_str(&format!("（finish_reason={finish_reason}）"));
    Ok(decision)
}

/// Format a `ProcessEventKind::Watchdog` event for UI thinking chain & task logs.
pub fn build_watchdog_event(
    id: String,
    decision: &WatchdogDecision,
    action_summary: Option<&str>,
    status: ProcessEventStatus,
) -> ProcessEvent {
    let title = if let Some(act) = action_summary.filter(|s| !s.trim().is_empty()) {
        format!("watchdog：{}（{}）", decision.verdict.as_zh(), act)
    } else {
        format!("watchdog：{}", decision.verdict.as_zh())
    };
    let detail = format!(
        "结论：{}（置信度：{}）\n理由：{}",
        decision.verdict.as_str(),
        decision.confidence.as_str(),
        decision.reason
    );
    ProcessEvent {
        id,
        kind: ProcessEventKind::Watchdog,
        title,
        detail: Some(detail),
        status,
        duration_ms: None,
        timestamp: stream_parser::now_hms(),
    }
}

pub fn build_watchdog_error_event(
    id: String,
    err: &str,
    fallback_note: &str,
    status: ProcessEventStatus,
) -> ProcessEvent {
    ProcessEvent {
        id,
        kind: ProcessEventKind::Watchdog,
        title: format!("watchdog：{}", fallback_note),
        detail: Some(truncate_single_line(err, 300)),
        status,
        duration_ms: None,
        timestamp: stream_parser::now_hms(),
    }
}

fn format_elapsed_zh(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h} 小时")
        } else {
            format!("{h} 小时 {m} 分钟")
        }
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m} 分钟")
        } else {
            format!("{m} 分 {s} 秒")
        }
    } else {
        format!("{secs} 秒")
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut: String = s.chars().take(max_chars).collect();
    format!("{cut}...")
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let single = s
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&single, max_chars)
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_watchdog_model_ignoring_semantic_router_enabled_flag() {
        let disabled_ds = SemanticRouterConfig {
            enabled: false,
            agent: "DeepSeek".to_string(),
            model: "deepseek-v4-pro".to_string(),
        };
        assert_eq!(resolve_watchdog_model(&disabled_ds), "deepseek-v4-pro");

        let default_sr = SemanticRouterConfig::default();
        assert_eq!(resolve_watchdog_model(&default_sr), "deepseek-flash");

        let non_ds = SemanticRouterConfig {
            enabled: true,
            agent: "Gemini".to_string(),
            model: "gemini-3.8-flash".to_string(),
        };
        assert_eq!(resolve_watchdog_model(&non_ds), "deepseek-flash");
    }

    #[test]
    fn parses_strict_watchdog_json_and_rejects_invalid() {
        let d1 = parse_watchdog_json(
            r#"{"verdict":"loop","confidence":"high","reason":"同一个 pytest 命令连续失败 6 次且报错完全一致"}"#,
        )
        .unwrap();
        assert_eq!(d1.verdict, WatchdogVerdict::Loop);
        assert_eq!(d1.confidence, WatchdogConfidence::High);
        assert!(d1.is_high_confidence_loop());

        let d2 = parse_watchdog_json(
            "```json\n{\"verdict\": \"loop\", \"confidence\": \"medium\", \"reason\": \"疑似重复尝试\"}\n```",
        )
        .unwrap();
        assert!(!d2.is_high_confidence_loop());

        let d3 = parse_watchdog_json(
            r#"{"verdict":"progressing","confidence":"high","reason":"新建了测试文件且单测通过"}"#,
        )
        .unwrap();
        assert_eq!(d3.verdict, WatchdogVerdict::Progressing);
        assert!(!d3.is_high_confidence_loop());

        assert!(parse_watchdog_json(r#"{"verdict":"kill","confidence":"high","reason":"bad"}"#).is_err());
        assert!(parse_watchdog_json("not json").is_err());
    }

    #[test]
    fn trajectory_snapshot_respects_count_window_bytes_and_current_command() {
        let rec = TrajectoryRecorder::new();
        let base = Instant::now();

        // Record an old event outside the 30-min window (simulated by passing `now = base + 35min`)
        rec.record_at(
            base,
            &ProcessEvent {
                id: "old-1".into(),
                kind: ProcessEventKind::FileOp,
                title: "Edited old_file.rs".into(),
                detail: None,
                status: ProcessEventStatus::Done,
                duration_ms: None,
                timestamp: "10:00:00".into(),
            },
        );

        // Record 60 recent events within window, plus a running command and a watchdog event (ignored)
        let recent_start = base + Duration::from_secs(31 * 60);
        for i in 0..60 {
            rec.record_at(
                recent_start + Duration::from_secs(i),
                &ProcessEvent {
                    id: format!("ev-{i}"),
                    kind: ProcessEventKind::FileOp,
                    title: format!("Edited module_{i}.rs"),
                    detail: Some("x".repeat(250)),
                    status: ProcessEventStatus::Done,
                    duration_ms: Some(120),
                    timestamp: "10:31:00".into(),
                },
            );
        }
        rec.record_at(
            recent_start + Duration::from_secs(61),
            &ProcessEvent {
                id: "cmd-running".into(),
                kind: ProcessEventKind::Command,
                title: "Ran command: cargo test --release".into(),
                detail: Some("$ cargo test --release".into()),
                status: ProcessEventStatus::Running,
                duration_ms: None,
                timestamp: "10:32:01".into(),
            },
        );
        rec.record_at(
            recent_start + Duration::from_secs(62),
            &ProcessEvent {
                id: "wd-1".into(),
                kind: ProcessEventKind::Watchdog,
                title: "watchdog：正常推进".into(),
                detail: None,
                status: ProcessEventStatus::Done,
                duration_ms: None,
                timestamp: "10:32:02".into(),
            },
        );

        let now = recent_start + Duration::from_secs(65);
        let snap = rec.build_snapshot(now, 50, Duration::from_secs(1800), 8 * 1024);
        assert!(snap.event_count <= 50);
        assert!(snap.text.len() <= 8 * 1024 + 64);
        assert!(!snap.text.contains("old_file.rs"), "events older than 30m must be excluded");
        assert!(!snap.text.contains("watchdog："), "watchdog's own events must not be fed back");
        assert!(
            snap.current_command
                .as_deref()
                .unwrap_or("")
                .contains("cargo test --release"),
            "must surface currently running command: {:?}",
            snap.current_command
        );
    }

    /// Real DeepSeek API E2E verification (run with `cargo test e2e_deepseek_watchdog_loop_vs_progressing -- --ignored --nocapture`).
    #[tokio::test]
    #[ignore]
    async fn e2e_deepseek_watchdog_loop_vs_progressing() {
        let mut cfg = crate::config::load_config();
        if cfg.deepseek_api_key.trim().is_empty() {
            if let Ok(appdata) = std::env::var("APPDATA") {
                let p = std::path::PathBuf::from(appdata)
                    .join("Harness")
                    .join(crate::config::CONFIG_FILE_NAME);
                cfg = crate::config::load_config_from(&p);
            }
        }
        assert!(
            !cfg.deepseek_api_key.trim().is_empty(),
            "DeepSeek API key required for live watchdog test"
        );
        let sr = crate::router::get_semantic_router_config();
        let model = resolve_watchdog_model(&sr);

        // 1. Synthetic looping trajectory: same command failing 8 times with identical error, editing same file back and forth
        let loop_trajectory = "\
[14:01:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:02:10] [命令/出错 1.2s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:04:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:05:10] [命令/出错 1.1s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:08:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:09:15] [命令/出错 1.3s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:13:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:14:10] [命令/出错 1.2s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:18:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:19:10] [命令/出错 1.2s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:23:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:24:10] [命令/出错 1.2s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84\n\
[14:28:00] [文件/完成] Edited file src/net/sync.rs\n\
[14:29:10] [命令/出错 1.2s] Ran command: cargo test net::sync\n  error[E0382]: borrow of moved value: `packet` at src/net/sync.rs:84";

        let loop_input = WatchdogInput {
            task_description: "实现联机同步组件并让单元测试通过".to_string(),
            elapsed_secs: 1800,
            trigger: WatchdogTriggerKind::Periodic,
            trajectory_text: loop_trajectory.to_string(),
            event_count: 14,
            current_command: Some("[失败] Ran command: cargo test net::sync | error[E0382]: borrow of moved value: `packet`".to_string()),
        };

        let loop_decision = evaluate_with_deepseek(&cfg.deepseek_api_key, &model, &loop_input)
            .await
            .expect("DeepSeek watchdog call for loop trajectory must succeed");
        println!("[LIVE WATCHDOG LOOP] {:?}", loop_decision);
        assert_eq!(
            loop_decision.verdict,
            WatchdogVerdict::Loop,
            "Looping trajectory should be judged as loop, got: {:?}",
            loop_decision
        );
        assert_eq!(
            loop_decision.confidence,
            WatchdogConfidence::High,
            "Obvious repeated error loop should have high confidence, got: {:?}",
            loop_decision
        );

        // 2. Synthetic progressing trajectory: creating new files, tests passing, advancing milestones
        let prog_trajectory = "\
[14:02:00] [文件/完成] Explored file src/net/mod.rs\n\
[14:05:10] [文件/完成] Created file src/net/protocol.rs\n\
[14:09:20] [命令/完成 2.4s] Ran command: cargo test net::protocol\n  test result: ok. 8 passed; 0 failed\n\
[14:14:30] [文件/完成] Created file src/net/session.rs\n\
[14:19:15] [命令/完成 3.1s] Ran command: cargo test net::session\n  test result: ok. 12 passed; 0 failed\n\
[14:24:00] [文件/完成] Created file src/net/lobby.rs\n\
[14:28:40] [文件/完成] Edited file src/net/mod.rs\n\
[14:29:50] [命令/进行中] Ran command: cargo test --workspace";

        let prog_input = WatchdogInput {
            task_description: "实现联机同步组件（协议、会话、大厅）并跑通全套测试".to_string(),
            elapsed_secs: 1800,
            trigger: WatchdogTriggerKind::Periodic,
            trajectory_text: prog_trajectory.to_string(),
            event_count: 8,
            current_command: Some("[运行中] Ran command: cargo test --workspace".to_string()),
        };

        let prog_decision = evaluate_with_deepseek(&cfg.deepseek_api_key, &model, &prog_input)
            .await
            .expect("DeepSeek watchdog call for progressing trajectory must succeed");
        println!("[LIVE WATCHDOG PROGRESSING] {:?}", prog_decision);
        assert_eq!(
            prog_decision.verdict,
            WatchdogVerdict::Progressing,
            "Progressing trajectory should be judged as progressing, got: {:?}",
            prog_decision
        );
    }
}
