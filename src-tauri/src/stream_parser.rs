use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use chrono::Local;
use serde_json::Value;

use crate::models::{ProcessEvent, ProcessEventKind, ProcessEventStatus};

/// Collects and deduplicates live process events during a single agent attempt.
pub struct ProcessEventCollector {
    events: Vec<ProcessEvent>,
    index_by_id: HashMap<String, usize>,
    started_at_by_id: HashMap<String, Instant>,
    seq: u64,
}

impl ProcessEventCollector {
    pub fn new() -> Self {
        Self {
            events: Vec::new(),
            index_by_id: HashMap::new(),
            started_at_by_id: HashMap::new(),
            seq: 0,
        }
    }

    pub fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}", self.seq)
    }

    pub fn clear(&mut self) {
        self.events.clear();
        self.index_by_id.clear();
        self.started_at_by_id.clear();
        self.seq = 0;
    }

    /// Insert or update an event by `id`, returning a clone of the stored event.
    pub fn upsert(&mut self, mut event: ProcessEvent) -> ProcessEvent {
        if let Some(&idx) = self.index_by_id.get(&event.id) {
            let existing = &mut self.events[idx];
            if !event.title.trim().is_empty() {
                existing.title = event.title;
            }
            if let Some(d) = event.detail.filter(|s| !s.trim().is_empty()) {
                existing.detail = Some(d);
            }
            existing.status = event.status;
            if event.duration_ms.is_some() {
                existing.duration_ms = event.duration_ms;
            } else if matches!(
                existing.status,
                ProcessEventStatus::Done | ProcessEventStatus::Error | ProcessEventStatus::Denied
            ) {
                if let Some(st) = self.started_at_by_id.get(&existing.id) {
                    existing.duration_ms = Some(st.elapsed().as_millis() as u64);
                }
            }
            existing.clone()
        } else {
            if event.status == ProcessEventStatus::Running {
                self.started_at_by_id
                    .insert(event.id.clone(), Instant::now());
            }
            if event.timestamp.is_empty() {
                event.timestamp = now_hms();
            }
            let idx = self.events.len();
            self.index_by_id.insert(event.id.clone(), idx);
            self.events.push(event.clone());
            event
        }
    }

    /// Update an existing tool event with its execution result (e.g. Claude `tool_result`).
    pub fn finish_tool_result(
        &mut self,
        id: &str,
        output_summary: Option<String>,
        is_error: bool,
        is_denied: bool,
    ) -> Option<ProcessEvent> {
        let &idx = self.index_by_id.get(id)?;
        let existing = &mut self.events[idx];
        existing.status = if is_denied {
            ProcessEventStatus::Denied
        } else if is_error {
            ProcessEventStatus::Error
        } else {
            ProcessEventStatus::Done
        };
        if existing.duration_ms.is_none() {
            if let Some(st) = self.started_at_by_id.get(id) {
                existing.duration_ms = Some(st.elapsed().as_millis() as u64);
            }
        }
        if let Some(out) = output_summary.filter(|s| !s.trim().is_empty()) {
            let trimmed = truncate_chars(out.trim(), 1200);
            match existing.detail {
                Some(ref mut prev) if !prev.contains(&trimmed) => {
                    prev.push_str("\n---\n");
                    prev.push_str(&trimmed);
                }
                None => {
                    existing.detail = Some(trimmed);
                }
                _ => {}
            }
        }
        Some(existing.clone())
    }

    /// Append a streaming thought delta to a thinking event and update its one-line summary.
    pub fn append_thinking_chunk(&mut self, id: &str, delta: &str) -> Option<ProcessEvent> {
        if delta.is_empty() {
            return None;
        }
        if let Some(&idx) = self.index_by_id.get(id) {
            let existing = &mut self.events[idx];
            let full = existing.detail.get_or_insert_with(String::new);
            full.push_str(delta);
            let summary = summarize_thinking(full);
            if !summary.is_empty() {
                existing.title = summary;
            }
            Some(existing.clone())
        } else {
            let summary = summarize_thinking(delta);
            let ev = ProcessEvent {
                id: id.to_string(),
                kind: ProcessEventKind::Thinking,
                title: if summary.is_empty() {
                    "思考中…".to_string()
                } else {
                    summary
                },
                detail: Some(delta.to_string()),
                status: ProcessEventStatus::Running,
                duration_ms: None,
                timestamp: now_hms(),
            };
            Some(self.upsert(ev))
        }
    }

    pub fn mark_running_done(&mut self) {
        for ev in &mut self.events {
            if ev.status == ProcessEventStatus::Running {
                ev.status = ProcessEventStatus::Done;
                if ev.duration_ms.is_none() {
                    if let Some(st) = self.started_at_by_id.get(&ev.id) {
                        ev.duration_ms = Some(st.elapsed().as_millis() as u64);
                    }
                }
            }
        }
    }

    pub fn into_events(mut self) -> Vec<ProcessEvent> {
        self.mark_running_done();
        self.events
            .into_iter()
            .filter(|e| !e.title.trim().is_empty())
            .collect()
    }

    pub fn snapshot(&self) -> Vec<ProcessEvent> {
        self.events.clone()
    }

    pub fn has_thinking_event(&self) -> bool {
        self.events
            .iter()
            .any(|e| e.kind == ProcessEventKind::Thinking)
    }
}

/// Format collected process events as clean human-readable lines for `logs/<task_id>.log`.
pub fn format_events_for_log(events: &[ProcessEvent]) -> Vec<String> {
    let mut lines = Vec::new();
    for ev in events {
        let tag = match ev.kind {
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
            .map(|ms| format!(" ({:.1}s)", ms as f64 / 1000.0))
            .unwrap_or_default();
        lines.push(format!("[过程/{tag}/{status}]{dur} {}", ev.title));
        if let Some(ref detail) = ev.detail {
            let trimmed = detail.trim();
            if !trimmed.is_empty() && trimmed != ev.title.trim() {
                for dl in truncate_chars(trimmed, 1600).lines() {
                    lines.push(format!("    {dl}"));
                }
            }
        }
    }
    lines
}

pub fn now_hms() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    format!("{cut}…")
}

pub fn summarize_thinking(text: &str) -> String {
    let first_line = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return String::new();
    }
    let clean = first_line.trim_start_matches(['#', '*', '-', '>', ' ']);
    let s = truncate_chars(clean, 80);
    if s.is_empty() {
        String::new()
    } else {
        format!("思考：{s}")
    }
}

/// Shorten an absolute file path relative to `workdir` when inside it.
pub fn short_path(raw: &str, workdir: &Path) -> String {
    let cleaned = raw.trim().trim_matches('"').trim_start_matches("\\\\?\\");
    // Handle ACP "/C:/..." style leading slash
    let normalized_raw = if cleaned.len() >= 3
        && cleaned.starts_with('/')
        && cleaned.as_bytes()[1].is_ascii_alphabetic()
        && cleaned.as_bytes()[2] == b':'
    {
        &cleaned[1..]
    } else {
        cleaned
    };
    let wd_str = workdir
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let norm_slash = normalized_raw.replace('\\', "/");
    if !wd_str.is_empty() && norm_slash.to_ascii_lowercase().starts_with(&wd_str) {
        let rest = &norm_slash[wd_str.len()..];
        let rel = rest.trim_start_matches('/');
        if !rel.is_empty() {
            return rel.to_string();
        }
    }
    // Otherwise return last 2 path components
    let parts: Vec<&str> = norm_slash.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm_slash
    } else {
        parts[parts.len() - 2..].join("/")
    }
}

/// Strip outer pwsh/powershell/cmd wrapper prefixes so command summaries stay readable.
pub fn clean_shell_command(raw: &str) -> String {
    let s = raw.trim();
    for marker in ["-Command ", "-command ", "-c ", "/C ", "/c "] {
        if let Some(pos) = s.find(marker) {
            let prefix = s[..pos].to_ascii_lowercase();
            if prefix.contains("pwsh")
                || prefix.contains("powershell")
                || prefix.contains("cmd")
                || prefix.contains("bash")
                || prefix.contains("sh")
            {
                let inner = s[pos + marker.len()..].trim();
                let unquoted = if (inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2)
                    || (inner.starts_with('\'') && inner.ends_with('\'') && inner.len() >= 2)
                {
                    &inner[1..inner.len() - 1]
                } else {
                    inner
                };
                return unquoted.replace("\\\"", "\"");
            }
        }
    }
    s.to_string()
}

/// Classify a tool call from any CLI (`claude`, `agy`, `agy acp`) into a unified `ProcessEvent`.
pub fn build_tool_process_event(
    id: String,
    tool_name: &str,
    params: &Value,
    workdir: &Path,
    status: ProcessEventStatus,
    duration_ms: Option<u64>,
    output_summary: Option<String>,
) -> ProcessEvent {
    let lower = tool_name.trim().to_ascii_lowercase();

    // 1. Shell / Command execution
    if matches!(
        lower.as_str(),
        "bash" | "powershell" | "run_command" | "command_execution" | "commandexecution" | "terminal"
    ) {
        let raw_cmd = params
            .get("command")
            .or_else(|| params.get("CommandLine"))
            .or_else(|| params.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let clean_cmd = clean_shell_command(raw_cmd);
        let title = if clean_cmd.is_empty() {
            format!("Ran command ({tool_name})")
        } else {
            format!("Ran command: {}", truncate_chars(&clean_cmd, 90))
        };
        let mut detail_parts = Vec::new();
        if !clean_cmd.is_empty() {
            detail_parts.push(format!("$ {clean_cmd}"));
        }
        if let Some(out) = output_summary.filter(|s| !s.trim().is_empty()) {
            detail_parts.push(truncate_chars(out.trim(), 1000));
        }
        return ProcessEvent {
            id,
            kind: ProcessEventKind::Command,
            title,
            detail: if detail_parts.is_empty() {
                None
            } else {
                Some(detail_parts.join("\n"))
            },
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    // 2. File operations (read / search / list / write / edit / delete)
    let file_path = extract_path_param(params);
    if matches!(
        lower.as_str(),
        "write" | "write_file" | "write_to_file" | "create_file"
    ) {
        let label = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .unwrap_or_else(|| "file".to_string());
        let mut detail = file_path.unwrap_or_default();
        if let Some(out) = output_summary.filter(|s| !s.trim().is_empty()) {
            if !detail.is_empty() {
                detail.push('\n');
            }
            detail.push_str(&truncate_chars(out.trim(), 600));
        }
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title: format!("Created file {label}"),
            detail: if detail.is_empty() { None } else { Some(detail) },
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    if matches!(
        lower.as_str(),
        "edit"
            | "multiedit"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "notebookedit"
            | "apply_patch"
    ) {
        let label = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .unwrap_or_else(|| "file".to_string());
        let mut detail = file_path.unwrap_or_default();
        if let Some(out) = output_summary.filter(|s| !s.trim().is_empty()) {
            if !detail.is_empty() {
                detail.push('\n');
            }
            detail.push_str(&truncate_chars(out.trim(), 600));
        }
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title: format!("Edited file {label}"),
            detail: if detail.is_empty() { None } else { Some(detail) },
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    if matches!(
        lower.as_str(),
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item"
    ) {
        let label = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .unwrap_or_else(|| "file".to_string());
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title: format!("Explored file {label}"),
            detail: file_path,
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    if matches!(lower.as_str(), "list_dir" | "glob" | "find_by_name") {
        let target = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .or_else(|| {
                params
                    .get("pattern")
                    .or_else(|| params.get("Pattern"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "workspace".to_string());
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title: format!("Explored {target}"),
            detail: file_path,
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    if matches!(lower.as_str(), "grep" | "grep_search") {
        let query = params
            .get("pattern")
            .or_else(|| params.get("Query"))
            .or_else(|| params.get("query"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let target = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .unwrap_or_default();
        let title = if !query.is_empty() && !target.is_empty() {
            format!("Searched \"{}\" in {}", truncate_chars(query, 40), target)
        } else if !query.is_empty() {
            format!("Searched \"{}\"", truncate_chars(query, 50))
        } else {
            format!("Searched files")
        };
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title,
            detail: file_path,
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    if matches!(lower.as_str(), "delete_file" | "remove_file") {
        let label = file_path
            .as_deref()
            .map(|p| short_path(p, workdir))
            .unwrap_or_else(|| "file".to_string());
        return ProcessEvent {
            id,
            kind: ProcessEventKind::FileOp,
            title: format!("Deleted file {label}"),
            detail: file_path,
            status,
            duration_ms,
            timestamp: now_hms(),
        };
    }

    // 3. Generic other tool call (never show raw JSON)
    let hint = extract_generic_hint(params);
    let title = if let Some(ref h) = hint {
        format!("Used {tool_name}: {}", truncate_chars(h, 70))
    } else {
        format!("Used {tool_name}")
    };
    let mut detail_parts = Vec::new();
    if let Some(h) = hint {
        detail_parts.push(h);
    }
    if let Some(out) = output_summary.filter(|s| !s.trim().is_empty()) {
        detail_parts.push(truncate_chars(out.trim(), 800));
    }
    ProcessEvent {
        id,
        kind: ProcessEventKind::ToolCall,
        title,
        detail: if detail_parts.is_empty() {
            None
        } else {
            Some(detail_parts.join("\n"))
        },
        status,
        duration_ms,
        timestamp: now_hms(),
    }
}

/// Build human-readable approval prompt summary and detail (never raw JSON).
pub fn describe_approval_request(
    tool_name: &str,
    params: &Value,
    fallback_desc: Option<&str>,
    workdir: &Path,
) -> (String, String) {
    let lower = tool_name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "bash" | "powershell" | "run_command" | "command_execution" | "commandexecution"
    ) {
        let raw_cmd = params
            .get("command")
            .or_else(|| params.get("CommandLine"))
            .and_then(|v| v.as_str())
            .or(fallback_desc)
            .unwrap_or("");
        let clean = clean_shell_command(raw_cmd);
        let summary = if clean.is_empty() {
            format!("请求执行命令（{tool_name}）")
        } else {
            format!("请求执行命令：{}", truncate_chars(&clean, 80))
        };
        let detail = if clean.is_empty() {
            fallback_desc.unwrap_or("").to_string()
        } else {
            clean
        };
        return (summary, detail);
    }

    if let Some(path) = extract_path_param(params) {
        let short = short_path(&path, workdir);
        let action = if matches!(lower.as_str(), "write" | "write_file" | "write_to_file") {
            "写入文件"
        } else if matches!(
            lower.as_str(),
            "edit" | "multiedit" | "edit_file" | "replace_file_content" | "filechange"
        ) {
            "修改文件"
        } else if matches!(lower.as_str(), "delete_file" | "remove_file") {
            "删除文件"
        } else {
            "访问文件"
        };
        return (format!("请求{action}：{short}"), path);
    }

    if let Some(desc) = fallback_desc.filter(|s| !s.trim().is_empty()) {
        if lower == "filechange" {
            return (format!("请求修改文件：{}", truncate_chars(desc, 80)), desc.to_string());
        }
        return (
            format!("请求调用 {tool_name}：{}", truncate_chars(desc, 80)),
            desc.to_string(),
        );
    }

    if let Some(hint) = extract_generic_hint(params) {
        return (
            format!("请求调用 {tool_name}：{}", truncate_chars(&hint, 80)),
            hint,
        );
    }

    (format!("请求调用工具：{tool_name}"), String::new())
}

fn extract_path_param(params: &Value) -> Option<String> {
    let keys = [
        "file_path",
        "Path",
        "path",
        "TargetFile",
        "AbsolutePath",
        "DirectoryPath",
        "SearchPath",
        "SearchDirectory",
        "notebook_path",
    ];
    for k in keys {
        if let Some(s) = params.get(k).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_generic_hint(params: &Value) -> Option<String> {
    let keys = [
        "description",
        "query",
        "Query",
        "url",
        "Url",
        "prompt",
        "toolSummary",
        "name",
    ];
    for k in keys {
        if let Some(s) = params.get(k).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Shared mutable state extracted from streaming NDJSON outputs across CLI backends.
#[derive(Default)]
pub struct StreamParseState {
    pub native_session_id: Option<String>,
    pub final_response: Option<String>,
    pub last_assistant_text: Option<String>,
    pub saw_result_event: bool,
    pub codex_turn_completed: bool,
    pub is_error_result: bool,
}

pub(crate) fn is_codex_final_message(item: &Value) -> bool {
    item["phase"] == "final_answer"
        && item.get("status").is_none_or(|status| status == "completed")
}

/// Parse one JSON line from `codex exec --json`.
pub fn handle_codex_exec_json_line<F>(
    val: &Value,
    workdir: &Path,
    collector: &mut ProcessEventCollector,
    state: &mut StreamParseState,
    on_event: &mut F,
) where
    F: FnMut(ProcessEvent),
{
    if state.native_session_id.is_none() {
        if let Some(tid) = val
            .get("thread_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            state.native_session_id = Some(tid);
        }
    }

    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if ev_type == "turn.failed" || (state.codex_turn_completed && ev_type == "error") {
        state.is_error_result = true;
    }
    if ev_type == "turn.completed" {
        state.codex_turn_completed = true;
        let reasoning_tokens = val
            .get("usage")
            .and_then(|u| u.get("reasoning_output_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if reasoning_tokens > 0 && !collector.has_thinking_event() {
            let id = collector.next_id("cx-reason-usage");
            let ev = ProcessEvent {
                id,
                kind: ProcessEventKind::Thinking,
                title: format!(
                    "模型内部推理（{} reasoning tokens，工具未公开思考正文）",
                    reasoning_tokens
                ),
                detail: None,
                status: ProcessEventStatus::Done,
                duration_ms: None,
                timestamp: now_hms(),
            };
            on_event(collector.upsert(ev));
        }
        return;
    }

    let Some(item) = val.get("item") else {
        return;
    };
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let item_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| collector.next_id("cx"));

    let is_completed = ev_type == "item.completed";
    let status = if !is_completed {
        ProcessEventStatus::Running
    } else if item
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s == "failed" || s == "error")
        .unwrap_or(false)
        || item
            .get("exit_code")
            .and_then(|v| v.as_i64())
            .map(|c| c != 0)
            .unwrap_or(false)
    {
        ProcessEventStatus::Error
    } else {
        ProcessEventStatus::Done
    };

    match item_type {
        "agent_message" => {
            if is_completed {
                if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                    let t = txt.trim();
                    if !t.is_empty() {
                        if is_codex_final_message(item) && status == ProcessEventStatus::Done {
                            state.final_response = Some(t.to_owned());
                        }
                        state.last_assistant_text = Some(t.to_string());
                    }
                }
            }
        }
        "reasoning" => {
            let text = item
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    item.get("summary").and_then(|v| v.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                })
                .unwrap_or_default();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let ev = ProcessEvent {
                    id: item_id,
                    kind: ProcessEventKind::Thinking,
                    title: summarize_thinking(trimmed),
                    detail: Some(trimmed.to_string()),
                    status,
                    duration_ms: None,
                    timestamp: now_hms(),
                };
                on_event(collector.upsert(ev));
            }
        }
        "command_execution" => {
            let raw_cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let clean_cmd = clean_shell_command(raw_cmd);
            let out = item
                .get("aggregated_output")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let exit_code = item.get("exit_code").and_then(|v| v.as_i64());
            let mut detail_lines = Vec::new();
            if !clean_cmd.is_empty() {
                detail_lines.push(format!("$ {clean_cmd}"));
            }
            if let Some(code) = exit_code {
                detail_lines.push(format!("exit code: {code}"));
            }
            if let Some(o) = out {
                detail_lines.push(truncate_chars(&o, 1000));
            }
            let ev = ProcessEvent {
                id: item_id,
                kind: ProcessEventKind::Command,
                title: format!("Ran command: {}", truncate_chars(&clean_cmd, 90)),
                detail: if detail_lines.is_empty() {
                    None
                } else {
                    Some(detail_lines.join("\n"))
                },
                status,
                duration_ms: None,
                timestamp: now_hms(),
            };
            on_event(collector.upsert(ev));
        }
        "file_change" => {
            let mut paths = Vec::new();
            let mut detail_lines = Vec::new();
            if let Some(changes) = item.get("changes").and_then(|v| v.as_array()) {
                for ch in changes {
                    if let Some(p) = ch.get("path").and_then(|v| v.as_str()) {
                        let sp = short_path(p, workdir);
                        let kind = ch
                            .get("kind")
                            .and_then(|k| k.as_str().or_else(|| k.get("type").and_then(|t| t.as_str())))
                            .unwrap_or("update");
                        paths.push(sp.clone());
                        detail_lines.push(format!("[{kind}] {p}"));
                    }
                }
            }
            let title = if paths.is_empty() {
                "Edited files".to_string()
            } else if paths.len() == 1 {
                format!("Edited file {}", paths[0])
            } else {
                format!("Edited {} files ({})", paths.len(), paths.join(", "))
            };
            let ev = ProcessEvent {
                id: item_id,
                kind: ProcessEventKind::FileOp,
                title,
                detail: if detail_lines.is_empty() {
                    None
                } else {
                    Some(detail_lines.join("\n"))
                },
                status,
                duration_ms: None,
                timestamp: now_hms(),
            };
            on_event(collector.upsert(ev));
        }
        "mcp_tool_call" | "web_search" => {
            let name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or(item_type);
            let query = item.get("query").and_then(|v| v.as_str());
            let title = if let Some(q) = query {
                format!("Searched: {}", truncate_chars(q, 80))
            } else {
                format!("Used {name}")
            };
            let ev = ProcessEvent {
                id: item_id,
                kind: ProcessEventKind::ToolCall,
                title,
                detail: query.map(|q| q.to_string()),
                status,
                duration_ms: None,
                timestamp: now_hms(),
            };
            on_event(collector.upsert(ev));
        }
        _ => {}
    }
}

/// Parse one JSON line from `claude --output-format stream-json --verbose`.
pub fn handle_claude_stream_json_line<F>(
    val: &Value,
    workdir: &Path,
    collector: &mut ProcessEventCollector,
    state: &mut StreamParseState,
    on_event: &mut F,
) where
    F: FnMut(ProcessEvent),
{
    if state.native_session_id.is_none() {
        if let Some(sid) = val
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            state.native_session_id = Some(sid);
        }
    }

    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ev_type {
        "assistant" => {
            if let Some(content) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                let thinking_dur = val.get("thinking_duration_ms").and_then(|v| v.as_u64());
                for block in content {
                    let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match btype {
                        "thinking" => {
                            let thought = block
                                .get("thinking")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            if !thought.is_empty() {
                                let id = collector.next_id("cl-th");
                                let ev = ProcessEvent {
                                    id,
                                    kind: ProcessEventKind::Thinking,
                                    title: summarize_thinking(thought),
                                    detail: Some(thought.to_string()),
                                    status: ProcessEventStatus::Done,
                                    duration_ms: thinking_dur,
                                    timestamp: now_hms(),
                                };
                                on_event(collector.upsert(ev));
                            }
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| collector.next_id("cl-tool"));
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool");
                            let input = block.get("input").unwrap_or(&Value::Null);
                            let ev = build_tool_process_event(
                                id,
                                name,
                                input,
                                workdir,
                                ProcessEventStatus::Running,
                                None,
                                None,
                            );
                            on_event(collector.upsert(ev));
                        }
                        "text" => {
                            if let Some(txt) = block.get("text").and_then(|v| v.as_str()) {
                                let t = txt.trim();
                                if !t.is_empty() {
                                    state.last_assistant_text = Some(t.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        "user" => {
            let mut denied_ids: Vec<String> = Vec::new();
            if let Some(meta_arr) = val.get("tool_result_meta").and_then(|v| v.as_array()) {
                for meta in meta_arr {
                    let decision = meta
                        .get("permission_decision")
                        .and_then(|p| p.get("decision"))
                        .and_then(|d| d.as_str())
                        .unwrap_or("");
                    if decision == "reject" || decision == "deny" {
                        if let Some(id) = meta.get("id").and_then(|v| v.as_str()) {
                            denied_ids.push(id.to_string());
                        }
                    }
                }
            }
            if let Some(content) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in content {
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                        let tool_id = block
                            .get("tool_use_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if tool_id.is_empty() {
                            continue;
                        }
                        let is_error = block
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let is_denied = denied_ids.iter().any(|d| d == tool_id);
                        let result_text = extract_claude_tool_result_text(block.get("content"));
                        if let Some(ev) = collector.finish_tool_result(
                            tool_id,
                            result_text,
                            is_error,
                            is_denied,
                        ) {
                            on_event(ev);
                        }
                    }
                }
            }
        }
        "result" => {
            state.saw_result_event = true;
            state.is_error_result = val
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Some(resp) = val.get("result").and_then(|v| v.as_str()) {
                let t = resp.trim();
                if !t.is_empty() {
                    state.final_response = Some(t.to_string());
                }
            }
        }
        _ => {
            // Some Claude CLI builds emit the final summary object without "type":"result"
            // (with "stop_reason" + "duration_api_ms" or "result")
            if val.get("duration_api_ms").is_some() || val.get("result").is_some() {
                state.saw_result_event = true;
                if let Some(resp) = val.get("result").and_then(|v| v.as_str()) {
                    let t = resp.trim();
                    if !t.is_empty() {
                        state.final_response = Some(t.to_string());
                    }
                }
            }
        }
    }
}

fn extract_claude_tool_result_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = val.as_array() {
        let joined = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }
    None
}

/// Parse one JSON line from `agy --output-format stream-json`.
pub fn handle_agy_stream_json_line<F>(
    val: &Value,
    workdir: &Path,
    collector: &mut ProcessEventCollector,
    state: &mut StreamParseState,
    on_event: &mut F,
) where
    F: FnMut(ProcessEvent),
{
    if state.native_session_id.is_none() {
        if let Some(cid) = val
            .get("conversation_id")
            .or_else(|| val.get("result").and_then(|r| r.get("conversation_id")))
            .or_else(|| val.get("step_update").and_then(|s| s.get("conversation_id")))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            state.native_session_id = Some(cid);
        }
    }

    let event_kind = val.get("event").and_then(|v| v.as_str()).unwrap_or("");
    match event_kind {
        "step_update" => {
            let Some(su) = val.get("step_update") else {
                return;
            };
            let step_type = su.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
            if step_type == "tool" {
                let step_idx = su.get("step_index").and_then(|v| v.as_u64()).unwrap_or(0);
                let tool_name = su
                    .get("tool_name")
                    .or_else(|| su.get("tool_info").and_then(|t| t.get("name")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                let state_str = su.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let status = match state_str {
                    "DONE" => ProcessEventStatus::Done,
                    "ERROR" => {
                        let err_msg = su
                            .get("tool_info")
                            .and_then(|t| t.get("error"))
                            .and_then(|e| e.get("message"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("");
                        if err_msg.to_ascii_lowercase().contains("denied")
                            || err_msg.contains("permission")
                        {
                            ProcessEventStatus::Denied
                        } else {
                            ProcessEventStatus::Error
                        }
                    }
                    _ => ProcessEventStatus::Running,
                };
                let duration_ms = su
                    .get("duration_seconds")
                    .and_then(|v| v.as_f64())
                    .map(|s| (s * 1000.0).round() as u64);
                let params = su
                    .get("tool_info")
                    .and_then(|t| t.get("parameters"))
                    .unwrap_or(&Value::Null);
                let output = su
                    .get("tool_info")
                    .and_then(|t| {
                        t.get("output")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                t.get("error")
                                    .and_then(|e| e.get("message"))
                                    .and_then(|m| m.as_str())
                            })
                    })
                    .map(|s| clean_agy_command_output(s));
                let id = format!("agy-step-{step_idx}");
                let ev = build_tool_process_event(
                    id,
                    tool_name,
                    params,
                    workdir,
                    status,
                    duration_ms,
                    output,
                );
                on_event(collector.upsert(ev));
            } else if step_type == "agent_response" {
                if let Some(delta) = su.get("text_delta").and_then(|v| v.as_str()) {
                    let buf = state.last_assistant_text.get_or_insert_with(String::new);
                    buf.push_str(delta);
                }
                let state_str = su.get("state").and_then(|v| v.as_str()).unwrap_or("");
                if state_str == "DONE" {
                    let thinking_tokens = su
                        .get("usage")
                        .and_then(|u| u.get("thinking_tokens"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    if thinking_tokens > 0 {
                        let step_idx = su.get("step_index").and_then(|v| v.as_u64()).unwrap_or(0);
                        let duration_ms = su
                            .get("duration_seconds")
                            .and_then(|v| v.as_f64())
                            .map(|s| (s * 1000.0).round() as u64);
                        let ev = ProcessEvent {
                            id: format!("agy-think-{step_idx}"),
                            kind: ProcessEventKind::Thinking,
                            title: format!(
                                "模型内部推理（{} thinking tokens，工具未公开思考正文）",
                                thinking_tokens
                            ),
                            detail: None,
                            status: ProcessEventStatus::Done,
                            duration_ms,
                            timestamp: now_hms(),
                        };
                        on_event(collector.upsert(ev));
                    }
                }
            }
        }
        "result" => {
            state.saw_result_event = true;
            if let Some(res) = val.get("result") {
                if let Some(resp) = res.get("response").and_then(|v| v.as_str()) {
                    let t = resp.trim();
                    if !t.is_empty() {
                        state.final_response = Some(t.to_string());
                    }
                }
                if let Some(status) = res.get("status").and_then(|v| v.as_str()) {
                    if status.eq_ignore_ascii_case("ERROR") || status.eq_ignore_ascii_case("FAILED")
                    {
                        state.is_error_result = true;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Strip noisy timestamp header lines from `agy` `run_command` output for cleaner summaries.
pub fn clean_agy_command_output(raw: &str) -> String {
    if let Some((_, after)) = raw.split_once("Command output:\n") {
        return after.trim().to_string();
    }
    if let Some((_, after)) = raw.split_once("Command output:\r\n") {
        return after.trim().to_string();
    }
    raw.trim().to_string()
}

/// Ensure every completed agent reply has at least one honest process record
/// (without fabricating any reasoning text when the CLI emitted no tool/thinking events).
pub fn ensure_non_empty_process_events(
    mut events: Vec<ProcessEvent>,
    elapsed_secs: u64,
    elapsed_ms: u64,
) -> Vec<ProcessEvent> {
    if events.is_empty() {
        events.push(ProcessEvent {
            id: "direct-reply".to_string(),
            kind: ProcessEventKind::Thinking,
            title: format!("直接回复，无工具调用（用时 {} 秒）", elapsed_secs),
            detail: None,
            status: ProcessEventStatus::Done,
            duration_ms: Some(elapsed_ms),
            timestamp: now_hms(),
        });
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_codex_exec_jsonl_events() {
        let wd = PathBuf::from(r"D:\myproj");
        let mut collector = ProcessEventCollector::new();
        let mut state = StreamParseState::default();
        let mut emitted = Vec::new();

        let lines = [
            r#"{"type":"thread.started","thread_id":"t-123"}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"First check hello.py\nThen run it"}}"#,
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -Command \"python hello.py\"","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -Command \"python hello.py\"","aggregated_output":"hi\n","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"f1","type":"file_change","changes":[{"path":"D:\\myproj\\hello.py","kind":"add"}]}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Done: hi"}}"#,
        ];

        for line in lines {
            let v: Value = serde_json::from_str(line).unwrap();
            handle_codex_exec_json_line(&v, &wd, &mut collector, &mut state, &mut |e| {
                emitted.push(e)
            });
        }

        assert_eq!(state.native_session_id.as_deref(), Some("t-123"));
        assert_eq!(state.last_assistant_text.as_deref(), Some("Done: hi"));
        let final_events = collector.into_events();
        assert_eq!(final_events.len(), 3);
        assert_eq!(final_events[0].kind, ProcessEventKind::Thinking);
        assert!(final_events[0].title.contains("First check hello.py"));
        assert_eq!(final_events[1].kind, ProcessEventKind::Command);
        assert!(final_events[1].title.contains("python hello.py"));
        assert!(!final_events[1].title.contains("pwsh.exe"));
        assert_eq!(final_events[1].status, ProcessEventStatus::Done);
        assert_eq!(final_events[2].kind, ProcessEventKind::FileOp);
        assert_eq!(final_events[2].title, "Edited file hello.py");
    }

    #[test]
    fn parses_claude_stream_json_events() {
        let wd = PathBuf::from(r"D:\myproj");
        let mut collector = ProcessEventCollector::new();
        let mut state = StreamParseState::default();

        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"cl-42"}"#,
            r#"{"type":"assistant","thinking_duration_ms":1200,"message":{"content":[{"type":"thinking","thinking":"Need to write hello.py"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-1","name":"Write","input":{"file_path":"D:\\myproj\\hello.py","content":"print('hi')"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-1","content":"Created hello.py","is_error":false}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-2","name":"Bash","input":{"command":"python hello.py"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-2","content":"Error: 用户拒绝","is_error":true}]},"tool_result_meta":[{"id":"tu-2","permission_decision":{"decision":"reject","source":"user_reject"}}]}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"已创建文件，命令被拒绝"}]}}"#,
        ];

        for line in lines {
            let v: Value = serde_json::from_str(line).unwrap();
            handle_claude_stream_json_line(&v, &wd, &mut collector, &mut state, &mut |_| {});
        }

        assert_eq!(state.native_session_id.as_deref(), Some("cl-42"));
        assert_eq!(
            state.last_assistant_text.as_deref(),
            Some("已创建文件，命令被拒绝")
        );
        let evs = collector.into_events();
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0].kind, ProcessEventKind::Thinking);
        assert_eq!(evs[0].duration_ms, Some(1200));
        assert_eq!(evs[1].kind, ProcessEventKind::FileOp);
        assert_eq!(evs[1].title, "Created file hello.py");
        assert_eq!(evs[1].status, ProcessEventStatus::Done);
        assert_eq!(evs[2].kind, ProcessEventKind::Command);
        assert_eq!(evs[2].status, ProcessEventStatus::Denied);
    }

    #[test]
    fn parses_agy_stream_json_events() {
        let wd = PathBuf::from(r"D:\myproj");
        let mut collector = ProcessEventCollector::new();
        let mut state = StreamParseState::default();

        let lines = [
            r#"{"event":"init","conversation_id":"agy-9"}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"D:\\myproj\\hello.py"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"write_file","duration_seconds":1.2,"tool_info":{"name":"write_file","parameters":{"Path":"D:\\myproj\\hello.py"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.8,"tool_info":{"name":"run_command","parameters":{"CommandLine":"python hello.py"},"output":"Command exited with code 0.\n\nCommand output:\nhi\n"}}}"#,
            r#"{"event":"result","result":{"conversation_id":"agy-9","status":"SUCCESS","response":"输出 hi"}}"#,
        ];

        for line in lines {
            let v: Value = serde_json::from_str(line).unwrap();
            handle_agy_stream_json_line(&v, &wd, &mut collector, &mut state, &mut |_| {});
        }

        assert_eq!(state.native_session_id.as_deref(), Some("agy-9"));
        assert_eq!(state.final_response.as_deref(), Some("输出 hi"));
        let evs = collector.into_events();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].title, "Created file hello.py");
        assert_eq!(evs[0].duration_ms, Some(1200));
        assert_eq!(evs[1].title, "Ran command: python hello.py");
        assert!(evs[1].detail.as_deref().unwrap_or("").contains("hi"));
    }

    #[test]
    fn parses_agy_thinking_tokens_and_codex_fallback_direct_reply() {
        let wd = PathBuf::from(r"D:\myproj");
        // AGY simple reply with thinking_tokens > 0
        let mut agy_col = ProcessEventCollector::new();
        let mut agy_state = StreamParseState::default();
        let agy_line: Value = serde_json::from_str(
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"在线","duration_seconds":2.5,"usage":{"thinking_tokens":46}}}"#,
        )
        .unwrap();
        handle_agy_stream_json_line(&agy_line, &wd, &mut agy_col, &mut agy_state, &mut |_| {});
        let agy_evs = agy_col.into_events();
        assert_eq!(agy_evs.len(), 1);
        assert_eq!(agy_evs[0].kind, ProcessEventKind::Thinking);
        assert!(agy_evs[0].title.contains("46 thinking tokens"));
        assert_eq!(agy_evs[0].duration_ms, Some(2500));

        // Codex simple reply with no tools and 0 reasoning tokens -> honest fallback record
        let mut cx_col = ProcessEventCollector::new();
        let mut cx_state = StreamParseState::default();
        let cx_lines = [
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"在线"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":5,"reasoning_output_tokens":0}}"#,
        ];
        for l in cx_lines {
            let v: Value = serde_json::from_str(l).unwrap();
            handle_codex_exec_json_line(&v, &wd, &mut cx_col, &mut cx_state, &mut |_| {});
        }
        let cx_evs = ensure_non_empty_process_events(cx_col.into_events(), 3, 3100);
        assert_eq!(cx_evs.len(), 1);
        assert!(cx_evs[0].title.contains("直接回复，无工具调用"));
        assert!(cx_evs[0].title.contains("3 秒"));
    }
}
