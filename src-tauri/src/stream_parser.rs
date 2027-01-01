use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use chrono::Local;
use serde_json::Value;

use crate::models::{
    AgentKind, ContextUsageAccuracy, ContextUsageBreakdown, ContextUsageSnapshot, ProcessEvent,
    ProcessEventKind, ProcessEventStatus, ThoughtSource,
};

// Official readings keep their own window limit. Local estimates never become official.
enum WindowSource {
    RealVerified(u64),
    EstimatedOfficial(u64),
    Unknown(&'static str),
}

impl ContextUsageSnapshot {
    pub(crate) fn unknown(agent: AgentKind, reason: &'static str) -> Self {
        Self::reading(agent, "unavailable", WindowSource::Unknown(reason), None)
    }

    pub(crate) fn estimate(agent: AgentKind, text: &str, model: Option<String>) -> Self {
        let mut reading = Self::unknown(agent, "pending");
        let tokens = crate::context::estimate_tokens(text);
        if tokens > 0 {
            reading.source = "prompt_events".into();
            reading.accuracy = ContextUsageAccuracy::EstimatedLocal;
            reading.reason_code = None;
            reading.used_tokens = Some(tokens as u64);
            reading.model = model;
        }
        reading
    }

    // Only called for a notification already bound to the active thread and turn.
    // A cumulative total or a zero-filled post-compaction value is not a sample.
    pub(crate) fn app_window(thread: &str, update: &Value) -> Option<Self> {
        let last = &update["last"];
        let input = last["inputTokens"].as_u64()?;
        let output = last["outputTokens"].as_u64()?;
        let used = last["totalTokens"].as_u64()?;
        let cached = last["cachedInputTokens"].as_u64()?;
        let reasoning = last["reasoningOutputTokens"].as_u64()?;
        let limit = update["modelContextWindow"].as_u64().filter(|&n| n > 0);
        if thread.is_empty() || input == 0 || input.checked_add(output)? != used || cached > input
            || reasoning > output || limit.is_some_and(|n| update["total"]["totalTokens"] == n)
        {
            return None;
        }
        let mut reading = Self::reading(AgentKind::Gpt, "codex_app_server", WindowSource::RealVerified(used), limit);
        reading.native_session_id = Some(thread.into());
        reading.breakdown = Some(ContextUsageBreakdown {
            input_tokens: Some(input), cached_input_tokens: Some(cached),
            output_tokens: Some(output), reasoning_tokens: Some(reasoning),
            ..Default::default()
        });
        Some(reading)
    }

    fn reading(agent: AgentKind, source: &str, value: WindowSource, limit: Option<u64>) -> Self {
        use ContextUsageAccuracy::*;
        let limit = limit.filter(|&n| n > 0);
        let (accuracy, used_tokens, limit_tokens, reason_code) = match value {
            WindowSource::Unknown(reason) => (Unknown, None, None, Some(reason.to_owned())),
            WindowSource::EstimatedOfficial(n) => (EstimatedOfficial, Some(n), limit, None),
            WindowSource::RealVerified(n) => (
                if limit.is_some() { ExactOfficial } else { UsageOnlyNoLimit }, Some(n), limit, None,
            ),
        };
        Self {
            compacted: accuracy == EstimatedOfficial || reason_code.as_deref() == Some("compacting"),
            agent, accuracy, used_tokens, limit_tokens, reason_code, source: source.into(),
            isolated: false, stale_from_previous_turn: false,
            model: None, native_session_id: None, breakdown: None,
            updated_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        }
    }
}

// Only the pending prompt may feed this window. End-turn adds spending details.
#[derive(Default)]
pub(crate) struct AcpWindow(Option<(u64, Option<u64>)>);

impl AcpWindow {
    pub(crate) fn update(&mut self, update: &Value) {
        self.0 = update["used"].as_u64().map(|used| (used, update["size"].as_u64()));
    }

    pub(crate) fn finish(&self, sid: &str, response: &Value) -> ContextUsageSnapshot {
        let result = &response["result"];
        if sid.trim().is_empty() || response["id"] != 4 || response.get("error").is_some()
            || response.get("method").is_some() || result["stopReason"] != "end_turn"
            || result.get("sessionId").is_some_and(|id| id != sid)
        {
            return ContextUsageSnapshot::unknown(AgentKind::Gemini, "incomplete");
        }
        let mut reading = self.current(sid);
        let usage = &result["usage"];
        if usage.is_object() {
            reading.breakdown = Some(ContextUsageBreakdown {
                reference_label: Some("本轮消耗".into()),
                reference_total_tokens: usage["totalTokens"].as_u64(),
                input_tokens: usage["inputTokens"].as_u64(),
                cached_input_tokens: usage["cachedReadTokens"].as_u64(),
                cache_write_input_tokens: usage["cachedWriteTokens"].as_u64(),
                output_tokens: usage["outputTokens"].as_u64(),
                reasoning_tokens: usage["thoughtTokens"].as_u64(),
            });
        }
        reading
    }

    pub(crate) fn current(&self, sid: &str) -> ContextUsageSnapshot {
        let mut reading = match self.0 {
            Some((used, limit)) => ContextUsageSnapshot::reading(
                AgentKind::Gemini, "agy_acp_usage_update", WindowSource::RealVerified(used), limit,
            ),
            None => ContextUsageSnapshot::unknown(AgentKind::Gemini, "unverified_source"),
        };
        reading.native_session_id = Some(sid.into());
        reading
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct CodexTokens {
    input_tokens: u64,
    cached_input_tokens: u64,
    #[serde(default)]
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

impl CodexTokens {
    fn parse(value: &Value) -> Option<Self> {
        serde::Deserialize::deserialize(value).ok()
    }

    fn breakdown(&self) -> ContextUsageBreakdown {
        ContextUsageBreakdown {
            input_tokens: Some(self.input_tokens), cached_input_tokens: Some(self.cached_input_tokens),
            cache_write_input_tokens: Some(self.cache_write_input_tokens), output_tokens: Some(self.output_tokens),
            reasoning_tokens: Some(self.reasoning_output_tokens), ..Default::default()
        }
    }
}

pub(crate) fn window_exceeded(error: &Value) -> bool {
    ["codexErrorInfo", "codex_error_info", "code", "type"].iter().any(|key| {
        matches!(error[*key].as_str(), Some("contextWindowExceeded" | "context_window_exceeded" | "ContextWindowExceeded"))
    }) || error["message"].as_str().is_some_and(|s| {
        let s = s.to_ascii_lowercase();
        s.contains("context window") && (s.contains("exceed") || s.contains("ran out of room"))
    })
}

// One instance per invocation, bound to the account's newly appended rollout bytes by the caller.
// Raw completion, ordinary sampling attribution and the corresponding window count are independent.
pub(crate) struct CodexWindow {
    thread: String,
    turn: String,
    model: Option<String>,
    seen: std::collections::HashSet<String>,
    completed: Option<(String, CodexTokens)>,
    sampled: Option<CodexTokens>,
    last: Option<CodexTokens>,
    resumed: bool,
    compacting: bool,
    recomputing: bool,
    invalid: bool,
    pub(crate) reading: ContextUsageSnapshot,
}

impl CodexWindow {
    pub(crate) fn new(thread: &str, turn: &str, model: Option<String>, resumed: bool) -> Self {
        Self {
            thread: thread.into(), turn: turn.into(), model, seen: Default::default(),
            completed: None, sampled: None, last: None, resumed, compacting: false, recomputing: false, invalid: false,
            reading: ContextUsageSnapshot::unknown(AgentKind::Gpt,
                if resumed { "resumed_replay" } else { "unverified_source" }),
        }
    }

    fn clear(&mut self, reason: &'static str) {
        self.completed = None;
        self.sampled = None;
        self.recomputing = false;
        self.reading = ContextUsageSnapshot::unknown(AgentKind::Gpt, reason);
    }

    pub(crate) fn observe(&mut self, line: &Value) {
        if self.invalid { return; }
        let p = &line["payload"];
        let kind = if line["type"] == "event_msg" { &p["type"] } else { &line["type"] };
        // Guardian completions can be interleaved at any point in the main
        // response, including between its attributed sample and token count.
        if kind == "raw_response_completed" && !p["guardian"].is_null() { return; }
        if p.get("turn_id").is_some_and(|v| v != &self.turn)
            || p.get("thread_id").is_some_and(|v| v != &self.thread)
        {
            self.clear("unverified_source");
            self.invalid = true;
            return;
        }
        let compaction_item = matches!(p["item"]["type"].as_str(), Some("context_compaction" | "contextCompaction"));
        match kind.as_str().unwrap_or_default() {
            "error" if window_exceeded(p) => {
                self.clear("context_window_exceeded");
                self.invalid = true;
            }
            "turn_aborted" | "error" | "task_started" | "turn_started" => {
                self.clear("incomplete");
                self.invalid = true;
            }
            "item_started" if compaction_item => {
                self.clear("compacting");
                self.compacting = true;
            }
            "item_completed" if compaction_item => self.compacting = false,
            "context_compacted" => self.compacting = false,
            "compacted" => {
                self.clear("compacting");
                self.recomputing = true;
            }
            "raw_response_completed" => {
                self.completed = None;
                self.sampled = None;
                self.recomputing = false;
                if let Some(id) = p["response_id"].as_str().filter(|s| !s.trim().is_empty()) {
                    if self.seen.insert(id.to_owned()) && !self.compacting && Self::ordinary_response(p)
                    {
                        self.completed = CodexTokens::parse(&p["token_usage"]).map(|u| (id.into(), u));
                    }
                }
            }
            "token_usage_record" | "token_usage" => {
                let completion = self.completed.take();
                self.sampled = None;
                self.recomputing = false;
                let id = p["response_id"].as_str().unwrap_or_default();
                let new_record = self.seen.insert(id.into());
                // Recent rollouts omit raw_response_completed. Require a fresh response
                // tied to this turn AND a matching subsequent window, never thread totals.
                if !id.trim().is_empty() && !self.compacting && Self::ordinary_response(p)
                    && p["thread_id"] == self.thread && p["turn_id"] == self.turn
                    && p["model"].as_str().is_some_and(|m| !m.is_empty()
                        && self.model.as_deref().is_none_or(|expected| m == expected))
                {
                    let tokens = CodexTokens::parse(&p["usage"]);
                    let confirmed = match completion {
                        Some((done, raw)) => done == id && Some(&raw) == tokens.as_ref(),
                        None => new_record && p["guardian"].is_null()
                            // A child thread can share its parent's session id.
                            && p["session_id"].as_str().is_some_and(|id| !id.is_empty())
                            && tokens.as_ref().is_some_and(|u| u.input_tokens > 0
                                && u.input_tokens.checked_add(u.output_tokens) == Some(u.total_tokens)),
                    };
                    if confirmed { self.sampled = tokens; }
                }
                if self.sampled.is_none() && (new_record || !Self::ordinary_response(p)) && matches!(self.reading.accuracy,
                    ContextUsageAccuracy::ExactOfficial | ContextUsageAccuracy::UsageOnlyNoLimit)
                {
                    self.clear("unverified_source");
                }
            }
            "token_count" => self.count(&p["info"]),
            _ => {}
        }
    }

    fn ordinary_response(p: &Value) -> bool {
        p["error"].is_null() && p["incomplete_details"].is_null()
            && p.get("status").is_none_or(|v| v == "completed")
            && p.get("context").is_none_or(|v| v == "window" || v == "Window")
    }

    fn count(&mut self, info: &Value) {
        self.completed = None;
        let sample = self.sampled.take();
        let recomputing = std::mem::take(&mut self.recomputing);
        let Some(last) = CodexTokens::parse(&info["last_token_usage"]) else { return };
        // A synthetic fill can even equal the previous window. Check it before deduplication.
        let includes_reasoning = info["last_usage_includes_reasoning"].as_bool();
        if includes_reasoning.is_none() && info["model_context_window"].as_u64().is_some()
            && info["total_token_usage"]["total_tokens"] == info["model_context_window"]
        {
            self.clear("unverified_source");
            return;
        }
        // A limit refresh or SpendingOnly can repeat the previous window verbatim.
        if self.last.as_ref() == Some(&last) { return; }
        let had_baseline = self.last.is_some() || !self.resumed;
        self.last = Some(last.clone());
        let (value, mut details) = if recomputing && includes_reasoning == Some(true)
            && last.input_tokens == 0 && last.cached_input_tokens == 0 && last.cache_write_input_tokens == 0
            && last.output_tokens == 0 && last.reasoning_output_tokens == 0
        {
            (WindowSource::EstimatedOfficial(last.total_tokens), ContextUsageBreakdown::default())
        } else if sample.as_ref() == Some(&last) && includes_reasoning.is_some() {
            (WindowSource::RealVerified(last.total_tokens), last.breakdown())
        } else if !had_baseline {
            return;
        } else {
            (WindowSource::Unknown("unverified_source"), ContextUsageBreakdown::default())
        };
        let mut reading = ContextUsageSnapshot::reading(
            AgentKind::Gpt, "codex_rollout", value, info["model_context_window"].as_u64(),
        );
        if let Some(total) = info["total_token_usage"]["total_tokens"].as_u64() {
            details.reference_total_tokens = Some(total);
            details.reference_label = Some("线程累计消耗".into());
        }
        if details != ContextUsageBreakdown::default() { reading.breakdown = Some(details); }
        if matches!(reading.accuracy, ContextUsageAccuracy::ExactOfficial | ContextUsageAccuracy::UsageOnlyNoLimit) {
            reading.model.clone_from(&self.model);
        }
        reading.native_session_id = Some(self.thread.clone());
        self.reading = reading;
    }
}

/// Collects and deduplicates live process events during a single agent attempt.
pub struct ProcessEventCollector {
    events: Vec<ProcessEvent>,
    index_by_id: HashMap<String, usize>,
    started_at_by_id: HashMap<String, Instant>,
    seq: u64,
    last_sent: HashMap<String, Instant>,
    pending_message: Option<(String, String)>,
    parts: HashMap<String, u64>,
}

impl ProcessEventCollector {
    pub fn new() -> Self {
        Self {
            events: Vec::new(),
            index_by_id: HashMap::new(),
            started_at_by_id: HashMap::new(),
            seq: 0,
            last_sent: HashMap::new(),
            pending_message: None,
            parts: HashMap::new(),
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
        self.last_sent.clear();
        self.parts.clear();
        self.pending_message = None;
    }

    /// Insert or update an event by `id`, returning a clone of the stored event.
    pub fn upsert(&mut self, mut event: ProcessEvent) -> ProcessEvent {
        if let Some(&idx) = self.index_by_id.get(&event.id) {
            let existing = &mut self.events[idx];
            if existing.kind == ProcessEventKind::Thinking {
                // A completion may only contain a shorter preview of the same stream.
                if let Some(original) = existing.detail.as_deref() {
                    let incoming = event.detail.as_deref().unwrap_or_default();
                    if incoming.len() < original.len() || original.contains(incoming) {
                        event.detail = None;
                        event.title.clear();
                    } else if !incoming.contains(original) {
                        // A later section is not a replacement for the streamed original.
                        event.detail = Some(format!("{original}\n{incoming}"));
                    }
                }
                if existing.status == ProcessEventStatus::Done {
                    event.status = ProcessEventStatus::Done;
                }
            }
            if !event.title.trim().is_empty() {
                existing.title = event.title;
            }
            if let Some(d) = event.detail.filter(|s| existing.kind == ProcessEventKind::Thinking || !s.trim().is_empty()) {
                existing.detail = Some(d);
            }
            existing.status = event.status;
            if event.duration_ms.is_some() {
                existing.duration_ms = event.duration_ms;
            } else if existing.duration_ms.is_none() && matches!(
                existing.status,
                ProcessEventStatus::Done | ProcessEventStatus::Error | ProcessEventStatus::Denied
            ) {
                if let Some(st) = self.started_at_by_id.get(&existing.id) {
                    existing.duration_ms = Some(st.elapsed().as_millis() as u64);
                }
            }
            if existing.kind == ProcessEventKind::Thinking && existing.detail.is_some() {
                refresh_line(existing);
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
            event.seq = Some(idx as u64 + 1);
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
            let command = existing.kind == ProcessEventKind::Command;
            let result = if command {
                out
            } else {
                truncate_chars(out.trim(), 1200)
            };
            if let Some(prev) = &mut existing.detail {
                // A command such as "echo hi" contains its own output. Compare only output lines.
                let repeated = if command {
                    prev.strip_suffix(&result).is_some_and(|prefix| prefix.ends_with('\n'))
                } else {
                    prev.contains(&result)
                };
                if !repeated {
                    prev.push_str("\n---\n");
                    prev.push_str(&result);
                }
            } else {
                existing.detail = Some(result);
            }
        }
        Some(existing.clone())
    }

    /// Finish at the next real action, including when a CLI omits item/completed.
    pub fn close_text(&mut self, emit: &mut impl FnMut(ProcessEvent)) {
        for e in self.events.iter_mut().rev() {
            if e.kind != ProcessEventKind::Thinking { break; }
            if e.status == ProcessEventStatus::Running {
                e.status = ProcessEventStatus::Done;
                e.duration_ms = self.started_at_by_id.get(&e.id).map(|t| t.elapsed().as_millis() as u64);
                refresh_line(e);
                emit(e.clone());
            }
        }
    }

    pub fn text(&mut self, id: &str, source: ThoughtSource, text: &str, delta: bool,
        status: ProcessEventStatus, emit: &mut impl FnMut(ProcessEvent)) {
        if text.is_empty() { return; }
        if let Some(&idx) = self.index_by_id.get(id) {
            if delta {
                let event = &mut self.events[idx];
                event.detail.get_or_insert_with(String::new).push_str(text);
                // Keep every byte in memory, coalesce only live snapshots. close_text flushes the tail.
                if self.last_sent.get(id).is_some_and(|t| t.elapsed().as_millis() < 100) { return; }
                self.last_sent.insert(id.to_owned(), Instant::now());
                refresh_line(event);
                emit(event.clone());
                return;
            }
        }
        let mut event = ProcessEvent {
            id: id.to_owned(), kind: ProcessEventKind::Thinking, title: String::new(),
            detail: Some(text.to_owned()), status, duration_ms: None, timestamp: now_hms(),
            seq: None, thought_source: Some(source), summary_line: None,
        };
        refresh_line(&mut event);
        self.last_sent.insert(id.to_owned(), Instant::now());
        emit(self.upsert(event));
    }

    // Unphased messages are candidates for a direct answer until another action arrives.
    pub fn defer_message(&mut self, id: &str, text: &str, delta: bool, emit: &mut impl FnMut(ProcessEvent)) {
        if self.pending_message.as_ref().is_some_and(|(old, _)| old != id) {
            self.before_action(emit);
        }
        let (_, buf) = self.pending_message.get_or_insert_with(|| (id.to_owned(), String::new()));
        if delta { buf.push_str(text); } else if text.len() >= buf.len() { *buf = text.to_owned(); }
    }

    pub fn before_action(&mut self, emit: &mut impl FnMut(ProcessEvent)) {
        self.close_text(emit);
        if let Some((id, text)) = self.pending_message.take() {
            self.text(&id, ThoughtSource::Commentary, &text, false, ProcessEventStatus::Done, emit);
        }
    }

    pub fn codex_message(&mut self, id: &str, item: &Value, text: &str, delta: bool,
        status: ProcessEventStatus, emit: &mut impl FnMut(ProcessEvent)) {
        let key = format!("{id}:progress");
        if item["phase"] == "commentary" || self.index_by_id.contains_key(&key) {
            if self.pending_message.as_ref().is_some_and(|(k,_)| k != &key) { self.before_action(emit); }
            if !self.index_by_id.contains_key(&key) { self.close_text(emit); }
            if let Some((_, mut previous)) = self.pending_message.take() {
                if delta { previous.push_str(text); }
                else if text.contains(&previous) { previous = text.to_owned(); }
                self.text(&key, ThoughtSource::Commentary, &previous, false, status, emit);
            } else {
                self.text(&key, ThoughtSource::Commentary, text, delta, status, emit);
            }
        } else {
            self.close_text(emit);
            if item["phase"] == "final_answer" {
                if self.pending_message.as_ref().is_some_and(|(k, _)| k == &key) {
                    self.pending_message = None;
                } else {
                    self.before_action(emit);
                }
            } else if !text.is_empty() {
                self.defer_message(&key, text, delta, emit);
            }
        }
    }

    pub fn codex_delta(&mut self, method: &str, params: &Value, emit: &mut impl FnMut(ProcessEvent)) {
        let item = params["itemId"].as_str().unwrap_or("cx-reason");
        let summary = method.contains("/summary");
        let (suffix, source, index) = if summary {
            ("summary", ThoughtSource::OfficialSummary, "summaryIndex")
        } else {
            ("content", ThoughtSource::NativeThought, "contentIndex")
        };
        let id = format!("{item}:{suffix}");
        if self.pending_message.is_some() { self.before_action(emit); }
        let part = self.parts.entry(id.clone()).or_default();
        let next = params[index].as_u64().unwrap_or(*part);
        if next > *part {
            *part = next;
            if self.index_by_id.contains_key(&id) {
                self.text(&id, source, "\n", true, ProcessEventStatus::Running, emit);
            }
        }
        if let Some(delta) = params["delta"].as_str() {
            self.text(&id, source, delta, true, ProcessEventStatus::Running, emit);
        }
    }

    // The last unphased message is still an answer candidate. Replaying older
    // turn items must not turn it into progress merely because they arrived twice.
    pub fn codex_turn_text(&mut self, turn: &Value, emit: &mut impl FnMut(ProcessEvent)) {
        let candidate = self.pending_message.take();
        let items = turn["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        for (pos, item) in items.iter().enumerate() {
            let Some(id) = item["id"].as_str() else { continue };
            match item["type"].as_str() {
                Some("reasoning") => self.codex_reasoning(id, item, ProcessEventStatus::Done, emit),
                Some("agentMessage") if item["phase"] == "commentary"
                    || (item["phase"].is_null() && pos + 1 < items.len())
                    || self.index_by_id.contains_key(&format!("{id}:progress")) => {
                    let key = format!("{id}:progress");
                    let text = item["text"].as_str().unwrap_or_default();
                    let full = candidate.as_ref().filter(|(k, s)| k == &key && s.len() > text.len())
                        .map_or(text, |(_, s)| s.as_str());
                    self.text(&key, ThoughtSource::Commentary, full, false, ProcessEventStatus::Done, emit);
                }
                _ => {}
            }
        }
    }

    pub fn codex_reasoning(&mut self, id: &str, item: &Value,
        status: ProcessEventStatus, emit: &mut impl FnMut(ProcessEvent)) {
        if self.pending_message.is_some() { self.before_action(emit); }
        for (field, source) in [("content", ThoughtSource::NativeThought),
                                ("summary", ThoughtSource::OfficialSummary)] {
            let parts = &item[field];
            let mut text = if let Some(parts) = parts.as_array() {
                parts.iter().filter_map(|v| v.as_str().or_else(|| v["text"].as_str())).collect::<Vec<_>>().join("\n")
            } else { parts.as_str().unwrap_or_default().to_owned() };
            // codex exec reasoning.text is an official summary, never raw content.
            if field == "summary" {
                if let Some(other) = item["text"].as_str().filter(|s| !s.is_empty()) {
                    if other.contains(&text) { text = other.to_owned(); }
                    else if !text.contains(other) { text.push('\n'); text.push_str(other); }
                }
            }
            self.text(&format!("{id}:{field}"), source, &text, false, status, emit);
        }
        if status != ProcessEventStatus::Running { self.close_text(emit); }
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

    pub fn has_progress(&self, text: Option<&str>) -> bool {
        self.events.iter().any(|event| {
            event.thought_source == Some(ThoughtSource::Commentary)
                && text.is_none_or(|t| event.detail.as_deref().is_some_and(|d| d.trim() == t.trim()))
        })
    }

    pub fn has_thinking_event(&self) -> bool {
        self.events
            .iter()
            .any(|e| e.kind == ProcessEventKind::Thinking)
    }
}

pub(crate) fn refresh_line(event: &mut ProcessEvent) {
    let text = event.detail.as_deref().unwrap_or_default();
    let line = if event.status == ProcessEventStatus::Running {
        text.lines().rev().find(|s| !s.trim().is_empty()).unwrap_or(text)
    } else { text };
    let line = summarize_thinking(line);
    let label = match event.thought_source {
        Some(ThoughtSource::OfficialSummary) => "官方摘要",
        Some(ThoughtSource::Commentary) => "进展",
        _ => "思考",
    };
    let line = line.trim_start_matches("思考：");
    event.summary_line = Some(line.to_owned());
    event.title = format!("{label}：{line}");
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
            detail_parts.push(out);
        }
        return ProcessEvent {
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
            seq: None, thought_source: None, summary_line: None,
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
        seq: None, thought_source: None, summary_line: None,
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
        collector.close_text(on_event);
        state.codex_turn_completed = true;
        let reasoning_tokens = val
            .get("usage")
            .and_then(|u| u.get("reasoning_output_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if reasoning_tokens > 0 && !collector.has_thinking_event() {
            let id = collector.next_id("cx-reason-usage");
            let ev = ProcessEvent {
                seq: None, thought_source: Some(ThoughtSource::UsageNotice), summary_line: None,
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

    if !matches!(item_type, "agent_message" | "reasoning") {
        collector.before_action(on_event);
        if state.final_response.is_none() { state.last_assistant_text = None; }
    }
    match item_type {
        "agent_message" => {
            let text = item["text"].as_str().unwrap_or_default();
            collector.codex_message(&item_id, item, text, false, status, on_event);
            let t = text.trim();
            if is_completed && !t.is_empty() && item["phase"] != "commentary" {
                if is_codex_final_message(item) && status == ProcessEventStatus::Done {
                    state.final_response = Some(t.to_owned());
                }
                state.last_assistant_text = Some(t.to_string());
            }
        }
        "reasoning" => {
            if state.final_response.is_none() { state.last_assistant_text = None; }
            collector.codex_reasoning(&item_id, item, status, on_event);
        }
        "command_execution" => {
            let raw_cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let clean_cmd = clean_shell_command(raw_cmd);
            let out = item
                .get("aggregated_output")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let exit_code = item.get("exit_code").and_then(|v| v.as_i64());
            let mut detail_lines = Vec::new();
            if !clean_cmd.is_empty() {
                detail_lines.push(format!("$ {clean_cmd}"));
            }
            if let Some(code) = exit_code {
                detail_lines.push(format!("exit code: {code}"));
            }
            if let Some(o) = out {
                detail_lines.push(o.to_owned());
            }
            let ev = ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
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
                seq: None, thought_source: None, summary_line: None,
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
            let title = if let Some(server) = item.get("server").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                format!("Used {server}: {name}")
            } else if let Some(q) = query {
                format!("Searched: {}", truncate_chars(q, 80))
            } else {
                format!("Used {name}")
            };
            let ev = ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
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
                                .unwrap_or("");
                            if !thought.is_empty() {
                                let id = collector.next_id("cl-th");
                                let ev = ProcessEvent {
                                    seq: None, thought_source: Some(ThoughtSource::NativeThought), summary_line: None,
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
                            collector.before_action(on_event);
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
                                    if content.iter().any(|c| c["type"] == "tool_use") {
                                        let id = collector.next_id("cl-progress");
                                        collector.text(&id, ThoughtSource::Commentary, txt, false, ProcessEventStatus::Done, on_event);
                                    } else {
                                        state.last_assistant_text = Some(t.to_string());
                                    }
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
            let idx = su["step_index"].as_u64().unwrap_or_default();
            let tid = format!("agy-thought-{idx}");
            if let Some(delta) = su["thinking_delta"].as_str().or_else(|| su["thought_delta"].as_str()) {
                if !collector.index_by_id.contains_key(&tid) { collector.before_action(on_event); }
                collector.text(&tid, ThoughtSource::NativeThought, delta, true, ProcessEventStatus::Running, on_event);
            }
            if let Some(text) = su["thinking"].as_str().or_else(|| su["thought"].as_str()) {
                if !collector.index_by_id.contains_key(&tid) { collector.before_action(on_event); }
                collector.text(&tid, ThoughtSource::NativeThought, text, false,
                    if su["state"] == "DONE" { ProcessEventStatus::Done } else { ProcessEventStatus::Running }, on_event);
            }
            if step_type == "tool" {
                collector.before_action(on_event);
                state.last_assistant_text = None;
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
                    let id = format!("agy-response-{idx}");
                    if su["phase"] == "commentary" || collector.index_by_id.contains_key(&id) && su["phase"] != "final_answer" {
                        if !collector.index_by_id.contains_key(&id) { collector.before_action(on_event); }
                        collector.text(&id, ThoughtSource::Commentary, delta, true, ProcessEventStatus::Running, on_event);
                    } else {
                        collector.close_text(on_event);
                        collector.defer_message(&id, delta, true, on_event);
                        state.last_assistant_text = collector.pending_message.as_ref().map(|(_, text)| text.clone());
                    }
                }
                let state_str = su.get("state").and_then(|v| v.as_str()).unwrap_or("");
                if state_str == "DONE" {
                    let thinking_tokens = su
                        .get("usage")
                        .and_then(|u| u.get("thinking_tokens"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    if thinking_tokens > 0 && !collector.has_thinking_event() {
                        let step_idx = su.get("step_index").and_then(|v| v.as_u64()).unwrap_or(0);
                        let duration_ms = su
                            .get("duration_seconds")
                            .and_then(|v| v.as_f64())
                            .map(|s| (s * 1000.0).round() as u64);
                        let ev = ProcessEvent {
                            seq: None, thought_source: Some(ThoughtSource::UsageNotice), summary_line: None,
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
            collector.close_text(on_event);
            if let Some(res) = val.get("result") {
                if let Some((_, text)) = &collector.pending_message {
                    if res["response"].as_str().is_some_and(|s| !s.is_empty() && !s.contains(text.trim()) && !text.trim().ends_with(s.trim())) {
                        collector.before_action(on_event);
                    }
                }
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
    if !events.is_empty() && !events.iter().any(|e| e.kind == ProcessEventKind::Thinking) {
        events.push(ProcessEvent {
            seq: Some(events.len() as u64 + 1), thought_source: Some(ThoughtSource::UsageNotice), summary_line: None,
            id: "no-thought".into(), kind: ProcessEventKind::Thinking,
            title: "执行端未提供思考正文或进展叙述".into(), detail: None,
            status: ProcessEventStatus::Done, duration_ms: None, timestamp: now_hms(),
        });
    }
    if events.is_empty() {
        events.push(ProcessEvent {
            seq: Some(1), thought_source: Some(ThoughtSource::UsageNotice), summary_line: None,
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
    use serde_json::json;

    fn tokens(n: u64) -> Value {
        json!({"total_tokens":n, "input_tokens":0, "cached_input_tokens":0, "cache_write_input_tokens":0,
            "output_tokens":0, "reasoning_output_tokens":0})
    }

    fn count(last: &Value, limit: Option<u64>) -> Value {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "last_token_usage":last,"model_context_window":limit,"last_usage_includes_reasoning":true,
            "total_token_usage":{"total_tokens":60000}}}})
    }

    fn record(id: &str, usage: &Value) -> Value {
        json!({"type":"token_usage_record","payload":{"thread_id":"thread","turn_id":"turn",
            "response_id":id,"model":"model","usage":usage}})
    }

    fn response(id: &str, n: u64) -> [Value;3] {
        let mut usage = tokens(n);
        usage["input_tokens"] = json!(n - 7);
        usage["output_tokens"] = json!(7);
        [json!({"type":"event_msg","payload":{"type":"raw_response_completed","guardian":null,
            "response_id":id,"token_usage":usage}}),record(id,&usage),count(&usage,Some(100000))]
    }

    fn window(resumed: bool) -> CodexWindow {
        CodexWindow::new("thread","turn",Some("model".into()),resumed)
    }

    #[test]
    fn guardian_does_not_discard_main_completion_sample_or_compaction() {
        let mut w = window(false);
        let guardian = json!({"type":"event_msg","payload":{"type":"raw_response_completed",
            "response_id":"review","guardian":{"type":"auto_review"},"token_usage":tokens(115)}});
        for line in response("main", 13700) {
            w.observe(&guardian);
            w.observe(&line);
        }
        assert_eq!(w.reading.accuracy, ContextUsageAccuracy::ExactOfficial);
        assert_eq!(w.reading.used_tokens, Some(13700));
        w.observe(&json!({"type":"compacted","payload":{}}));
        w.observe(&guardian);
        w.observe(&count(&tokens(1234),Some(100000)));
        assert_eq!(w.reading.accuracy, ContextUsageAccuracy::EstimatedOfficial);
        assert_eq!(w.reading.used_tokens,Some(1234));
    }

    #[test]
    fn app_window_uses_only_complete_last_sample_and_never_synthetic_fill() {
        let mut update = json!({"last":{"inputTokens":16000,"cachedInputTokens":5000,
            "outputTokens":700,"reasoningOutputTokens":100,"totalTokens":16700},
            "total":{"totalTokens":91000},"modelContextWindow":100000});
        let read = |value: &Value| ContextUsageSnapshot::app_window("thread", value);
        let usage = read(&update).unwrap();
        assert_eq!(usage.used_tokens, Some(16700));
        assert_eq!(usage.limit_tokens, Some(100000));
        assert_eq!(usage.source, "codex_app_server");
        assert!(ContextUsageSnapshot::app_window("", &update).is_none());
        update["total"]["totalTokens"] = json!(100000);
        assert!(read(&update).is_none());
        update["modelContextWindow"] = Value::Null;
        assert_eq!(read(&update).unwrap().accuracy, ContextUsageAccuracy::UsageOnlyNoLimit);
        update["last"]["inputTokens"] = json!(0);
        assert!(read(&update).is_none());
    }

    #[test]
    fn live_record_without_raw_requires_matching_turn_and_last_count() {
        let mut w = window(true);
        for (id, n) in [("a", 12345), ("b", 25000)] {
            let [_, mut usage, count] = response(id, n);
            usage["payload"]["session_id"] = json!("parent-session");
            w.observe(&usage);
            assert_ne!(w.reading.used_tokens, Some(n));
            w.observe(&count);
            assert_eq!(w.reading.used_tokens, Some(n));
            assert_eq!(w.reading.accuracy, ContextUsageAccuracy::ExactOfficial);
        }
        for key in ["turn_id","model","thread_id","context","guardian"] {
            let mut w = window(false);
            let [_, mut usage, count] = response("c", 25000);
            usage["payload"]["session_id"] = json!("thread");
            usage["payload"][key] = json!("other");
            w.observe(&usage);
            w.observe(&count);
            assert_eq!(w.reading.used_tokens, None, "{key}");
        }
    }

    #[test]
    fn spending_only_after_resume_never_confirms_old_30_percent_even_for_equal_usage() {
        let mut w = window(true);
        let initial = w.reading.clone();
        let replay = count(&tokens(30000),Some(100000));
        for line in [&replay, &record("incomplete",&tokens(30000)), &replay,
            &record("incomplete2",&tokens(12345)), &replay] {
            w.observe(line);
            assert_eq!(w.reading.accuracy, ContextUsageAccuracy::Unknown);
            assert_eq!(w.reading.used_tokens,None);
            assert_eq!(w.reading,initial);
        }
        let mut w = window(false);
        w.observe(&json!({"type":"compacted","payload":{}}));
        w.observe(&replay);
        let estimate = w.reading.clone();
        w.observe(&record("incomplete",&tokens(30000)));
        w.observe(&replay);
        assert_eq!(w.reading,estimate);
        assert_eq!(estimate.accuracy,ContextUsageAccuracy::EstimatedOfficial);
    }

    #[test]
    fn compaction_clears_immediately_recomputes_before_completion_and_requires_new_proof() {
        use ContextUsageAccuracy::*;
        for limit in [Some(100000), None, Some(0)] {
            let mut w = window(false);
            for line in response("a",55000) { w.observe(&line); }
            assert_eq!(w.reading.accuracy,ExactOfficial);
            assert_eq!(w.reading.used_tokens,Some(55000));
            let previous = w.reading.clone();
            w.observe(&response("a",55000)[2]);
            assert_eq!(w.reading,previous);
            w.observe(&json!({"type":"event_msg","payload":{"type":"item_started","item":{"type":"context_compaction"}}}));
            assert_eq!(w.reading.accuracy,Unknown);
            assert!(w.reading.compacted);
            for line in response("during",35000) { w.observe(&line); }
            assert_eq!(w.reading.accuracy,Unknown);
            w.observe(&json!({"type":"compacted","payload":{}}));
            let update = count(&tokens(30000),limit);
            w.observe(&update);
            assert_eq!(w.reading.accuracy,EstimatedOfficial);
            assert_eq!(w.reading.limit_tokens,limit.filter(|&n| n>0));
            let estimate = w.reading.clone();
            w.observe(&json!({"type":"event_msg","payload":{"type":"context_compacted"}}));
            w.observe(&update);
            assert_eq!(w.reading,estimate);
            let mut fresh = response("b",32000);
            fresh[2]["payload"]["info"]["model_context_window"] = json!(limit);
            for line in fresh { w.observe(&line); }
            assert_eq!(w.reading.accuracy, if limit == Some(100000) { ExactOfficial } else { UsageOnlyNoLimit });
            assert_eq!(w.reading.used_tokens,Some(32000));
        }
    }

    #[test]
    fn rejected_or_spending_only_records_and_identical_overflow_cannot_confirm_usage() {
        for (index,field,reason) in [(0,"status","incomplete"),(1,"context","SpendingOnly"),
            (1,"error","expired"),(0,"incomplete_details","cancelled")] {
            let mut w = window(false);
            let mut lines = response("rejected",40000);
            lines[index]["payload"][field] = json!(reason);
            for line in lines { w.observe(&line); }
            assert_eq!(w.reading.accuracy,ContextUsageAccuracy::Unknown);
        }
        let mut w = window(false);
        let lines = response("complete",40000);
        for line in &lines { w.observe(line); }
        let mut fill = lines[2].clone();
        fill["payload"]["info"]["last_usage_includes_reasoning"] = Value::Null;
        fill["payload"]["info"]["total_token_usage"]["total_tokens"] = json!(100000);
        w.observe(&fill);
        assert_eq!(w.reading.used_tokens,None);
    }

    #[test]
    fn over_limit_fill_never_publishes_40_percent_even_before_error() {
        let mut w = window(false);
        for line in response("a",55000) { w.observe(&line); }
        let mut fill = count(&tokens(40000),Some(100000));
        fill["payload"]["info"]["last_usage_includes_reasoning"] = Value::Null;
        fill["payload"]["info"]["total_token_usage"]["total_tokens"] = json!(100000);
        w.observe(&fill);
        assert_eq!(w.reading.used_tokens,None);
        w.observe(&json!({"type":"event_msg","payload":{"type":"error","codex_error_info":"context_window_exceeded"}}));
        w.observe(&fill);
        assert_eq!(w.reading.reason_code.as_deref(),Some("context_window_exceeded"));
        assert_eq!(w.reading.accuracy,ContextUsageAccuracy::Unknown);
        assert!(window_exceeded(&json!({"codexErrorInfo":"contextWindowExceeded"})));
    }

    #[test]
    fn unbound_notifications_mismatched_fields_and_reused_completion_ids_cannot_certify_a_window() {
        for path in ["/0/payload/guardian","/0/payload/response_id","/1/payload/turn_id","/1/payload/thread_id",
            "/1/payload/model","/1/payload/usage/input_tokens","/2/payload/info/last_token_usage/output_tokens"] {
            let mut w = window(false);
            let mut lines = json!(response("a",42000));
            *lines.pointer_mut(path).unwrap_or_else(|| panic!("{path}")) = json!(777);
            for line in lines.as_array().unwrap() { w.observe(line); }
            assert_eq!(w.reading.accuracy,ContextUsageAccuracy::Unknown,"{path}");
        }
        let mut w = window(false);
        w.observe(&json!({"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":30000}}}}));
        assert_eq!(w.reading.accuracy,ContextUsageAccuracy::Unknown);
        for line in response("a",45000) { w.observe(&line); }
        for line in response("a",46000) { w.observe(&line); }
        assert_eq!(w.reading.accuracy,ContextUsageAccuracy::Unknown);
    }

    #[test]
    fn acp_window_is_verified_only_on_matching_normal_completion_and_keeps_final_usage_separate() {
        let mut window = AcpWindow::default();
        let mut end = json!({"id":4,"result":{"stopReason":"end_turn","usage":{"totalTokens":90000}}});
        assert_eq!(window.finish("s",&end).accuracy,ContextUsageAccuracy::Unknown);
        window.update(&json!({"used":20000,"size":100000}));
        let reading = window.finish("s",&end);
        assert_eq!((reading.used_tokens,reading.limit_tokens),(Some(20000),Some(100000)));
        assert_eq!(reading.breakdown.unwrap().reference_total_tokens,Some(90000));
        end["result"]["sessionId"] = json!("other");
        assert_eq!(window.finish("s",&end).accuracy,ContextUsageAccuracy::Unknown);
        end["result"]["sessionId"] = json!("s");
        window.update(&json!({"used":20000,"size":0}));
        assert_eq!(window.finish("s",&end).accuracy,ContextUsageAccuracy::UsageOnlyNoLimit);
        for stop in ["cancelled","max_tokens","refusal"] {
            end["result"]["stopReason"] = json!(stop);
            assert_eq!(window.finish("s",&end).accuracy,ContextUsageAccuracy::Unknown);
        }
    }

    #[test]
    fn codex_keeps_complete_body_separate_from_official_summary_and_streams_tail() {
        use serde_json::json;
        let mut c = ProcessEventCollector::new();
        let mut live = vec![];
        let mut emit = |event| live.push(event);
        let long = "第一段\n含空白  \n".repeat(5000);
        c.codex_delta("item/reasoning/textDelta",&json!({"itemId":"r","delta":long}), &mut emit);
        c.codex_delta("item/reasoning/textDelta",&json!({"itemId":"r","delta":"末尾  "}), &mut emit);
        c.codex_delta("item/reasoning/summaryTextDelta",&json!({"itemId":"r","delta":"摘要一"}), &mut emit);
        c.codex_delta("item/reasoning/summaryPartAdded",&json!({"itemId":"r","summaryIndex":1}), &mut emit);
        c.codex_delta("item/reasoning/summaryTextDelta",&json!({"itemId":"r","summaryIndex":1,"delta":"摘要二"}), &mut emit);
        c.codex_reasoning("r",&json!({"summary":["短"],"content":["更短"]}), ProcessEventStatus::Done, &mut emit);
        let events = c.into_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].thought_source, Some(ThoughtSource::NativeThought));
        assert_eq!(events[1].thought_source, Some(ThoughtSource::OfficialSummary));
        assert_eq!(events[0].detail.as_deref(), Some(format!("{long}末尾  ").as_str()));
        assert_eq!(events[1].detail.as_deref(), Some("摘要一\n摘要二"));
        assert_eq!(live[0].status, ProcessEventStatus::Running);
        assert_eq!(live.iter().rev().find(|e| e.id == events[0].id).unwrap(), &events[0]);
        assert_eq!(events, serde_json::from_slice::<Vec<ProcessEvent>>(&serde_json::to_vec(&events).unwrap()).unwrap());
    }

    #[test]
    fn codex_late_phase_preserves_both_progress_segments_without_duplicate_delta() {
        use serde_json::json;
        let mut c = ProcessEventCollector::new();
        let mut emit = |_| {};
        c.codex_message("a", &Value::Null, "第一段", true, ProcessEventStatus::Running, &mut emit);
        c.codex_message("b", &json!({"phase":"commentary"}), "下一段", true, ProcessEventStatus::Running, &mut emit);
        c.codex_message("c", &Value::Null, "新", true, ProcessEventStatus::Running, &mut emit);
        c.codex_message("c", &json!({"phase":"commentary"}), "进展", true, ProcessEventStatus::Running, &mut emit);
        c.codex_message("c", &json!({"phase":"commentary"}), "新进展", false, ProcessEventStatus::Done, &mut emit);
        c.codex_message("d", &json!({"phase":"final_answer"}), "终答", false, ProcessEventStatus::Done, &mut emit);
        let events = c.into_events();
        assert_eq!(events.iter().map(|e| e.detail.as_deref().unwrap()).collect::<Vec<_>>(),
                   ["第一段", "下一段", "新进展"]);
    }

    #[test]
    fn codex_replayed_turn_does_not_move_unphased_answer_into_progress() {
        use serde_json::json;
        let mut c = ProcessEventCollector::new();
        let mut emit = |_| {};
        c.codex_message("a", &Value::Null, "答复", true, ProcessEventStatus::Running, &mut emit);
        c.codex_turn_text(&json!({"items":[
            {"id":"r","type":"reasoning","summary":["摘要"],"content":["原文"]},
            {"id":"m","type":"agentMessage","phase":"commentary","text":"检查中"},
            {"id":"a","type":"agentMessage","text":"答复"}
        ]}), &mut emit);
        assert!(c.has_progress(Some("检查中")));
        assert!(!c.has_progress(Some("答复")));
        assert_eq!(c.into_events().len(),3);
    }

    #[test]
    fn exec_summary_commentary_edits_tests_and_answer_have_distinct_owners() {
        use serde_json::json;
        let mut c = ProcessEventCollector::new();
        let mut state = StreamParseState::default();
        for item in [
            json!({"type":"reasoning","id":"r","text":"仅摘要"}),
            json!({"type":"command_execution","id":"read","command":"type lib.rs"}),
            json!({"type":"agent_message","id":"mid","text":"定位到问题"}),
            json!({"type":"file_change","id":"edit","changes":[{"path":"lib.rs","kind":"update"}]}),
            json!({"type":"agent_message","id":"progress","phase":"commentary","text":"开始验证"}),
            json!({"type":"command_execution","id":"test","command":"cargo test","exit_code":0,"aggregated_output":"1 passed"}),
            json!({"type":"reasoning","id":"r2","content":[{"text":"完整正文"}],"summary":["另一个摘要"]}),
            json!({"type":"agent_message","id":"end","phase":"final_answer","text":"最终答复"}),
        ] {
            handle_codex_exec_json_line(&json!({"type":"item.completed","item":item}),
                Path::new("."), &mut c, &mut state, &mut |_| {});
        }
        let events = c.into_events();
        assert_eq!(events.len(), 8);
        assert!(events.iter().enumerate().all(|(i,e)|e.seq == Some(i as u64+1)));
        assert_eq!(events[0].thought_source, Some(ThoughtSource::OfficialSummary));
        assert_eq!(events[2].detail.as_deref(),Some("定位到问题"));
        assert_eq!(events[3].kind,ProcessEventKind::FileOp);
        assert_eq!(events[4].thought_source, Some(ThoughtSource::Commentary));
        assert!(events[5].detail.as_ref().unwrap().contains("1 passed"));
        assert_eq!(events[6].detail.as_deref(), Some("完整正文"));
        assert_eq!(events[7].detail.as_deref(), Some("另一个摘要"));
        assert_eq!(state.final_response.as_deref(),Some("最终答复"));
    }

    #[test]
    fn gemini_stream_tool_boundary_and_explicit_result() {
        use serde_json::json;
        let mut c = ProcessEventCollector::new();
        let mut state = StreamParseState::default();
        for v in [
            json!({"event":"step_update","step_update":{"step_index":1,"thinking_delta":"原文\n"}}),
            json!({"event":"step_update","step_update":{"step_index":1,"thinking_delta":"第二段"}}),
            json!({"event":"step_update","step_update":{"step_index":2,"step_type":"agent_response","text_delta":"先看文件"}}),
            json!({"event":"step_update","step_update":{"step_index":3,"step_type":"tool","tool_name":"read_file","state":"DONE"}}),
            json!({"event":"result","result":{"status":"DONE","response":"最终段"}}),
        ] {
            handle_agy_stream_json_line(&v, Path::new("."), &mut c, &mut state, &mut |_|{});
        }
        let events = c.into_events();
        assert_eq!(events[0].detail.as_deref(),Some("原文\n第二段"));
        assert!(events[0].duration_ms.is_some());
        assert_eq!(events[1].detail.as_deref(),Some("先看文件"));
        assert_eq!(events.len(),3);
        assert_eq!(state.final_response.as_deref(),Some("最终段"));
    }

    #[test]
    fn command_window_retains_long_output_for_inline_and_deferred_results() {
        let wd = PathBuf::new();
        let output = format!("  {}\n末行\n", "长输出".repeat(800));
        let mut collector = ProcessEventCollector::new();
        let item = serde_json::json!({"type":"item.completed","item":{"id":"cmd","type":"command_execution",
            "status":"completed","command":"echo test","aggregated_output":output,"exit_code":0}});
        handle_codex_exec_json_line(&item, &wd, &mut collector, &mut StreamParseState::default(), &mut |_| {});
        assert_eq!(collector.snapshot()[0].detail.as_ref().unwrap(), &format!("$ echo test\nexit code: 0\n{output}"));
        let params = serde_json::json!({"command":"echo test"});
        let inline = build_tool_process_event("tool".into(), "run_command", &params, &wd,
            ProcessEventStatus::Done, None, Some(output.clone()));
        assert_eq!(inline.detail.unwrap(), format!("$ echo test\n{output}"));
        collector.upsert(build_tool_process_event("shell".into(), "bash", &params, &wd,
            ProcessEventStatus::Running, None, None));
        let result = collector.finish_tool_result("shell", Some(output.clone()), false, false).unwrap();
        assert_eq!(result.detail.as_ref().unwrap(), &format!("$ echo test\n---\n{output}"));
        assert_eq!(collector.finish_tool_result("shell", Some(output), false, false).unwrap().detail, result.detail);
    }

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
            r#"{"type":"item.completed","item":{"id":"p1","type":"mcp_tool_call","server":"files","tool":"list"}}"#,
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
        assert_eq!(final_events.len(), 4);
        assert_eq!(final_events[0].kind, ProcessEventKind::Thinking);
        assert!(final_events[0].title.contains("First check hello.py"));
        assert_eq!(final_events[1].kind, ProcessEventKind::Command);
        assert!(final_events[1].title.contains("python hello.py"));
        assert!(!final_events[1].title.contains("pwsh.exe"));
        assert_eq!(final_events[1].status, ProcessEventStatus::Done);
        assert_eq!(final_events[2].kind, ProcessEventKind::FileOp);
        assert_eq!(final_events[2].title, "Edited file hello.py");
        assert_eq!(final_events[3].title, "Used files: list");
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
