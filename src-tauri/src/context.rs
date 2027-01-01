use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config;
use crate::models::{
    AgentKind, AppConfig, Attachment, ChatMessage, ProcessEvent, ReviewVerdictRecord,
    DEFAULT_CONTEXT_MAX_KB, DEFAULT_CONTEXT_MAX_MESSAGES, DEFAULT_CONTEXT_QUOTA_PERCENT,
    MAX_CONTEXT_HARD_CAP_KB, MAX_CONTEXT_MAX_MESSAGES, MAX_CONTEXT_QUOTA_PERCENT,
    MIN_CONTEXT_MAX_KB, MIN_CONTEXT_MAX_MESSAGES, MIN_CONTEXT_QUOTA_PERCENT,
};

/// Default shared context limits (configurable via AppConfig).
pub const MAX_CONTEXT_MESSAGES: usize = DEFAULT_CONTEXT_MAX_MESSAGES;
pub const MAX_CONTEXT_BYTES: usize = DEFAULT_CONTEXT_MAX_KB * 1024;
/// Absolute ceiling (300KB) so even huge-context models don't inject excessive history and slow down.
pub const MAX_CONTEXT_HARD_CAP_BYTES: usize = MAX_CONTEXT_HARD_CAP_KB * 1024;
/// Default model context quota ratio (50%, configurable via `AppConfig::context_quota_percent`).
pub const MODEL_CONTEXT_QUOTA_PERCENT: usize = DEFAULT_CONTEXT_QUOTA_PERCENT;
/// Text files smaller than 100KB are inlined into current-turn prompt context.
pub const MAX_INLINE_TEXT_FILE_BYTES: u64 = 100 * 1024;
/// Maximum total inline text attachment bytes allowed inside a SINGLE historical message
/// before degrading that historical message's attachments to path references (prevents attachment bloat from crowding out message text).
const MAX_HISTORY_MSG_INLINE_ATT_BYTES: usize = 24 * 1024;

pub const OMITTED_OLDER_NOTICE: &str = "[更早的消息已省略]";
pub const COMPACTED_SUMMARY_HEADER: &str = "[较早历史自动压缩摘要]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBudget {
    pub max_messages: usize,
    pub max_bytes: usize,
    pub max_tokens: usize,
    pub model_context_window: Option<usize>,
    pub used_model_quota: bool,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            max_messages: MAX_CONTEXT_MESSAGES,
            max_bytes: MAX_CONTEXT_BYTES,
            max_tokens: MAX_CONTEXT_BYTES / 4,
            model_context_window: None,
            used_model_quota: false,
        }
    }
}

/// Estimate token count with CJK-aware density:
/// - ASCII/Latin characters: ~0.25 tokens/char (4 chars ≈ 1 token)
/// - CJK / non-ASCII characters: ~0.75 tokens/char (~1.33 chars ≈ 1 token)
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars: usize = 0;
    let mut non_ascii_chars: usize = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let est = (ascii_chars as f64) * 0.25 + (non_ascii_chars as f64) * 0.75;
    (est.ceil() as usize).max(1)
}

/// Lookup a model's context window size (in tokens) from live capability metadata first,
/// then from the built-in model table. Returns `None` if unknown (caller falls back to default config).
pub fn lookup_model_context_window(
    model: Option<&str>,
    live_windows: Option<&HashMap<String, usize>>,
) -> Option<usize> {
    let raw = model?.trim();
    if raw.is_empty() || raw == "默认模型" {
        return None;
    }
    let lower = raw.to_ascii_lowercase();

    if let Some(map) = live_windows {
        if let Some(&cw) = map.get(raw) {
            if cw > 0 {
                return Some(cw);
            }
        }
        for (k, &v) in map {
            if v > 0 && k.trim().eq_ignore_ascii_case(raw) {
                return Some(v);
            }
        }
    }

    // Known model context windows (in tokens)
    if lower.starts_with("gemini-4")
        || lower.starts_with("gemini-3")
        || lower.starts_with("gemini-2")
        || lower.starts_with("gemini-1.5")
        || lower.starts_with("gemini-pro")
    {
        return Some(1_000_000);
    }
    if lower == crate::models::DEFAULT_GPT_MODEL
        || lower.starts_with("gpt-6-astra")
        || lower.starts_with("gpt-6-sol")
        || lower.starts_with("gpt-6-luna")
        || lower.starts_with("gpt-5")
        || lower.starts_with("codex-")
    {
        return Some(272_000);
    }
    if lower.starts_with("gpt-4o")
        || lower.starts_with("gpt-4-turbo")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        return Some(128_000);
    }
    if lower.starts_with("gpt-4-32k") || lower == "gpt-4" {
        return Some(32_000);
    }
    if lower.starts_with("gpt-3.5") {
        return Some(16_000);
    }
    if lower.starts_with("deepseek-") {
        return Some(128_000);
    }
    if lower.starts_with("claude-") {
        return Some(200_000);
    }

    None
}

impl ContextBudget {
    /// Resolve effective context budget from global user config + target model's context window.
    /// - Unknown model: falls back to user-configured defaults (100 messages / 200KB).
    /// - Known model: token budget = `context_quota_percent` (default 50%) of model context window,
    ///   capped by 300KB hard ceiling (or user's explicit size override if user changed `context_max_kb` from default 200KB).
    pub fn resolve(
        cfg: &AppConfig,
        model: Option<&str>,
        live_windows: Option<&HashMap<String, usize>>,
    ) -> Self {
        let user_max_messages = if cfg.context_max_messages == 0 {
            DEFAULT_CONTEXT_MAX_MESSAGES
        } else {
            cfg.context_max_messages
                .clamp(MIN_CONTEXT_MAX_MESSAGES, MAX_CONTEXT_MAX_MESSAGES)
        };
        let user_max_kb = if cfg.context_max_kb == 0 {
            DEFAULT_CONTEXT_MAX_KB
        } else {
            cfg.context_max_kb
                .clamp(MIN_CONTEXT_MAX_KB, MAX_CONTEXT_HARD_CAP_KB)
        };
        let user_max_bytes = (user_max_kb * 1024).min(MAX_CONTEXT_HARD_CAP_BYTES);
        let quota_percent = if cfg.context_quota_percent == 0 {
            DEFAULT_CONTEXT_QUOTA_PERCENT
        } else {
            cfg.context_quota_percent
                .clamp(MIN_CONTEXT_QUOTA_PERCENT, MAX_CONTEXT_QUOTA_PERCENT)
        };

        if let Some(ctx_window) = lookup_model_context_window(model, live_windows) {
            let quota_tokens = ((ctx_window * quota_percent) / 100).max(512);
            // If user kept default 200KB, allow large-context models to expand up to the 300KB hard cap
            // while small models stay bounded by their configured token quota (default 50%).
            // If user explicitly customized context_max_kb, strictly respect user_max_bytes.
            let max_bytes = if user_max_kb == DEFAULT_CONTEXT_MAX_KB {
                MAX_CONTEXT_HARD_CAP_BYTES
            } else {
                user_max_bytes
            };
            Self {
                max_messages: user_max_messages,
                max_bytes,
                max_tokens: quota_tokens,
                model_context_window: Some(ctx_window),
                used_model_quota: true,
            }
        } else {
            Self {
                max_messages: user_max_messages,
                max_bytes: user_max_bytes,
                max_tokens: (user_max_bytes / 4).max(512),
                model_context_window: None,
                used_model_quota: false,
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltContext {
    pub history_block: String,
    pub included_count: usize,
    pub omitted_older: bool,
    pub compacted: bool,
    pub compacted_count: usize,
    pub estimated_tokens: usize,
    pub summary_text: Option<String>,
    pub missing_critical_items: Vec<String>,
}

impl BuiltContext {
    /// Describe only what survived the final history budget, excluding the
    /// current upload and status messages just as the history builder does.
    pub(crate) fn continuation_notes(&self, messages: &[ChatMessage], exclude: Option<&str>) -> Vec<String> {
        let mut notes = Vec::new();
        if self.compacted && self.compacted_count > 0 {
            notes.push(format!("已开启新线程续接：较早 {} 条历史已按窗口预算压缩为摘要（完整记录仍在上方对话保留）。", self.compacted_count));
        } else if !self.compacted && self.omitted_older {
            notes.push("已开启新线程续接：单条历史过长，已省略中间部分。".into());
        }
        let mut references = false;
        let mut omitted = false;
        let mut checked = HashSet::new();
        let paths: HashSet<_> = self.history_block
            .lines().filter_map(|line| line.strip_prefix("- ")).collect();
        for att in messages.iter().filter(|m| !m.is_status && !m.is_queued && Some(m.id.as_str()) != exclude)
            .flat_map(|m| &m.attachments)
        {
            if !checked.insert(&att.file_path) { continue; }
            let path = Path::new(&att.file_path);
            if !path.is_file() {
                notes.push(format!("历史附件「{}」本地原文件已缺失，仅保留记录引用（无法预览或重传）。", att.file_name));
            } else if !att.is_image && is_inlineable_text_attachment(att) {
                let header = format!("[文本附件：{}（路径：{}）]\n", att.file_name, att.file_path);
                if self.history_block.contains(&header) {
                    if !read_inline_text_file(path)
                        .is_some_and(|text| self.history_block.contains(&(header + &text))) {
                        references = true;
                    }
                    continue;
                }
            }
            if !att.file_path.trim().is_empty() && (paths.contains(att.file_path.as_str())
                || self.history_block.contains(&format_attachment_ref_only(att))) {
                references = true;
            } else {
                omitted = true;
            }
        }
        if omitted {
            notes.push("部分历史附件未完整传入，路径也可能省略。需要查看原件时请重新附上。".into());
        } else if references {
            notes.push("已开启新线程续接：部分历史附件未重传原内容，仅向模型提供了路径引用；需要查看原件时请重新附上。".into());
        }
        notes
    }
}

#[derive(Debug, Clone)]
pub struct AttachmentPromptBundle {
    pub prompt_text: String,
    pub image_paths: Vec<PathBuf>,
    pub extra_dirs: Vec<PathBuf>,
}

/// Build the full shared conversation history block using default budget (100 msgs / 200KB).
pub fn build_full_history_context(
    messages: &[ChatMessage],
    exclude_msg_id: Option<&str>,
) -> BuiltContext {
    build_full_history_context_with_budget(
        messages,
        exclude_msg_id,
        &ContextBudget::default(),
        &[],
    )
}

/// Build the full shared conversation history block with explicit `ContextBudget` and optional
/// persisted review verdicts for post-compaction integrity verification.
/// When history exceeds budget (message count, token budget, or byte cap), older messages are
/// automatically compacted into a structured rolling summary instead of silently dropped.
pub fn build_full_history_context_with_budget(
    messages: &[ChatMessage],
    exclude_msg_id: Option<&str>,
    budget: &ContextBudget,
    known_verdicts: &[ReviewVerdictRecord],
) -> BuiltContext {
    let eligible: Vec<&ChatMessage> = messages
        .iter()
        .filter(|m| !m.is_status && !m.is_queued)
        .filter(|m| exclude_msg_id.map(|id| m.id != id).unwrap_or(true))
        .collect();

    format_history_slice_with_budget(
        &eligible,
        "以下是本对话的历史消息：",
        budget,
        known_verdicts,
    )
}

/// Build an incremental history block containing only messages after `last_synced_msg_id`
/// and before `exclude_msg_id` using default budget.
pub fn build_delta_history_context(
    messages: &[ChatMessage],
    last_synced_msg_id: &str,
    exclude_msg_id: Option<&str>,
) -> Option<BuiltContext> {
    build_delta_history_context_with_budget(
        messages,
        last_synced_msg_id,
        exclude_msg_id,
        &ContextBudget::default(),
        &[],
    )
}

pub fn build_delta_history_context_with_budget(
    messages: &[ChatMessage],
    last_synced_msg_id: &str,
    exclude_msg_id: Option<&str>,
    budget: &ContextBudget,
    known_verdicts: &[ReviewVerdictRecord],
) -> Option<BuiltContext> {
    let pos = messages.iter().position(|m| m.id == last_synced_msg_id)?;
    let slice = &messages[pos + 1..];
    let eligible: Vec<&ChatMessage> = slice
        .iter()
        .filter(|m| !m.is_status && !m.is_queued)
        .filter(|m| exclude_msg_id.map(|id| m.id != id).unwrap_or(true))
        .collect();

    if eligible.is_empty() {
        return Some(BuiltContext {
            history_block: String::new(),
            included_count: 0,
            omitted_older: false,
            compacted: false,
            compacted_count: 0,
            estimated_tokens: 0,
            summary_text: None,
            missing_critical_items: Vec::new(),
        });
    }

    Some(format_history_slice_with_budget(
        &eligible,
        "以下是本对话自你上次回复以来的新增消息：",
        budget,
        known_verdicts,
    ))
}

fn format_history_slice_with_budget(
    eligible: &[&ChatMessage],
    header: &str,
    budget: &ContextBudget,
    known_verdicts: &[ReviewVerdictRecord],
) -> BuiltContext {
    if eligible.is_empty() {
        return BuiltContext {
            history_block: String::new(),
            included_count: 0,
            omitted_older: false,
            compacted: false,
            compacted_count: 0,
            estimated_tokens: 0,
            summary_text: None,
            missing_critical_items: Vec::new(),
        };
    }

    let effective_max_bytes = budget.max_bytes.min(MAX_CONTEXT_HARD_CAP_BYTES).max(1024);
    let effective_max_tokens = budget.max_tokens.max(256);
    let effective_max_messages = budget.max_messages.max(1);

    // Format all eligible entries cleanly (protecting message text from huge inline attachment bloat).
    let per_msg_att_cap = (effective_max_bytes / 6).min(MAX_HISTORY_MSG_INLINE_ATT_BYTES);
    let formatted_all: Vec<String> = eligible
        .iter()
        .map(|m| format_single_history_message_bounded(m, per_msg_att_cap))
        .collect();

    // Fast path: check if ALL eligible messages fit directly within message/byte/token limits.
    let header_bytes = header.len() + 4;
    let header_tokens = estimate_tokens(header) + 2;
    if eligible.len() <= effective_max_messages {
        let total_bytes: usize =
            header_bytes + formatted_all.iter().map(|s| s.len() + 2).sum::<usize>();
        let total_tokens: usize =
            header_tokens + formatted_all.iter().map(|s| estimate_tokens(s) + 1).sum::<usize>();
        if total_bytes <= effective_max_bytes && total_tokens <= effective_max_tokens {
            let mut out = String::new();
            out.push_str(header);
            out.push('\n');
            out.push_str(&formatted_all.join("\n\n"));
            let est_tokens = estimate_tokens(&out);
            return BuiltContext {
                history_block: out,
                included_count: eligible.len(),
                omitted_older: false,
                compacted: false,
                compacted_count: 0,
                estimated_tokens: est_tokens,
                summary_text: None,
                missing_critical_items: Vec::new(),
            };
        }
    }

    // Overflow path -> Auto-compact older messages into a structured rolling summary while keeping recent raw messages!
    let summary_byte_budget = (effective_max_bytes / 3).clamp(1536, 64 * 1024);
    let summary_token_budget = (effective_max_tokens / 3).clamp(384, 16_000);
    let recent_byte_budget = effective_max_bytes
        .saturating_sub(summary_byte_budget + header_bytes + 64)
        .max(512);
    let recent_token_budget = effective_max_tokens
        .saturating_sub(summary_token_budget + header_tokens + 32)
        .max(128);
    // Reserve 1 message slot for the summary if max_messages > 1
    let recent_msg_cap = if effective_max_messages > 1 {
        effective_max_messages - 1
    } else {
        1
    };

    let mut chosen_rev: Vec<String> = Vec::new();
    let mut used_recent_bytes: usize = 0;
    let mut used_recent_tokens: usize = 0;

    for formatted in formatted_all.iter().rev() {
        if chosen_rev.len() >= recent_msg_cap {
            break;
        }
        let entry_bytes = formatted.len() + 2;
        let entry_tokens = estimate_tokens(formatted) + 1;
        if !chosen_rev.is_empty()
            && (used_recent_bytes + entry_bytes > recent_byte_budget
                || used_recent_tokens + entry_tokens > recent_token_budget)
        {
            break;
        }
        if chosen_rev.is_empty()
            && (used_recent_bytes + entry_bytes > recent_byte_budget
                || used_recent_tokens + entry_tokens > recent_token_budget)
        {
            // Even a single newest message exceeds budget -> preserve BOTH head (conclusions!) and tail safely.
            let trimmed = truncate_utf8_head_and_tail(
                formatted,
                recent_byte_budget,
                recent_token_budget,
            );
            used_recent_bytes += trimmed.len() + 2;
            used_recent_tokens += estimate_tokens(&trimmed) + 1;
            chosen_rev.push(trimmed);
            break;
        }
        used_recent_bytes += entry_bytes;
        used_recent_tokens += entry_tokens;
        chosen_rev.push(formatted.clone());
    }

    chosen_rev.reverse();
    let kept_raw_count = chosen_rev.len();
    let older_count = eligible.len().saturating_sub(kept_raw_count);
    let older_msgs = &eligible[..older_count];

    if older_msgs.is_empty() {
        // Single oversized message was trimmed head+tail
        let mut out = String::new();
        out.push_str(header);
        out.push('\n');
        out.push_str(&chosen_rev.join("\n\n"));
        let est_tokens = estimate_tokens(&out);
        return BuiltContext {
            history_block: out,
            included_count: kept_raw_count,
            omitted_older: true,
            compacted: false,
            compacted_count: 0,
            estimated_tokens: est_tokens,
            summary_text: None,
            missing_critical_items: Vec::new(),
        };
    }

    let remaining_bytes_for_summary = effective_max_bytes
        .saturating_sub(used_recent_bytes + header_bytes + 32)
        .max(summary_byte_budget.min(effective_max_bytes / 2));
    let remaining_tokens_for_summary = effective_max_tokens
        .saturating_sub(used_recent_tokens + header_tokens + 16)
        .max(summary_token_budget.min(effective_max_tokens / 2));

    let summary = compact_older_messages(
        older_msgs,
        known_verdicts,
        remaining_bytes_for_summary,
        remaining_tokens_for_summary,
    );
    let missing_critical = verify_compacted_summary(older_msgs, &summary, known_verdicts);

    let mut out = String::new();
    out.push_str(&summary);
    out.push_str("\n\n");
    out.push_str(header);
    out.push('\n');
    out.push_str(&chosen_rev.join("\n\n"));
    let est_tokens = estimate_tokens(&out);

    BuiltContext {
        history_block: out,
        included_count: kept_raw_count,
        omitted_older: true,
        compacted: true,
        compacted_count: older_count,
        estimated_tokens: est_tokens,
        summary_text: Some(summary),
        missing_critical_items: missing_critical,
    }
}

fn format_single_history_message_bounded(
    msg: &ChatMessage,
    max_inline_att_bytes: usize,
) -> String {
    let mut block = format!("[{} {}]", msg.sender.display_name(), msg.timestamp);
    if !msg.content.trim().is_empty() {
        block.push('\n');
        block.push_str(msg.content.trim());
    }
    if !msg.attachments.is_empty() {
        let mut att_lines = Vec::new();
        let mut inlined_bytes: usize = 0;
        for att in &msg.attachments {
            let allow_inline = !att.is_image
                && is_inlineable_text_attachment(att)
                && inlined_bytes.saturating_add(att.size_bytes as usize) <= max_inline_att_bytes;
            if allow_inline {
                if let Some(text) = read_inline_text_file(Path::new(&att.file_path)) {
                    if inlined_bytes.saturating_add(text.len()) <= max_inline_att_bytes {
                        inlined_bytes += text.len();
                        att_lines.push(format!(
                            "[文本附件：{}（路径：{}）]\n{}",
                            att.file_name, att.file_path, text
                        ));
                        continue;
                    }
                }
            }
            att_lines.push(format_attachment_ref_only(att));
        }
        block.push('\n');
        block.push_str(&att_lines.join("\n"));
    }
    block
}

fn format_attachment_ref_only(att: &Attachment) -> String {
    if att.is_image {
        format!("[图片附件：{}，路径：{}]", att.file_name, att.file_path)
    } else {
        format!(
            "[文件附件：{}（{}），路径：{}]",
            att.file_name,
            format_file_size(att.size_bytes),
            att.file_path
        )
    }
}

/// Automatically compact older conversation messages into a structured rolling summary.
/// Priority order (highest preserved first):
/// 1. 各步骤审查结论（通过 / 不通过 / 未明确）
/// 2. 关键决定
/// 3. 证据文件哈希
/// 4. 文件绝对路径
/// 5. 未闭合项 / 待办
/// 6. 当前阻塞
/// 7. 历史对话脉络（低优先级，预算紧张时优先裁剪）
pub fn compact_older_messages(
    older_msgs: &[&ChatMessage],
    known_verdicts: &[ReviewVerdictRecord],
    max_bytes: usize,
    max_tokens: usize,
) -> String {
    let mut verdicts: Vec<String> = Vec::new();
    let mut decisions: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut hashes: Vec<String> = Vec::new();
    let mut todos: Vec<String> = Vec::new();
    let mut blockers: Vec<String> = Vec::new();
    let mut timeline: Vec<String> = Vec::new();

    let push_unique = |vec: &mut Vec<String>, item: String, max_items: usize| {
        let trimmed = item.trim().to_string();
        if trimmed.is_empty() || vec.len() >= max_items {
            return;
        }
        if !vec.iter().any(|x| x == &trimmed) {
            vec.push(trimmed);
        }
    };

    // Always include persisted verdict records first
    for v in known_verdicts {
        push_unique(
            &mut verdicts,
            format!(
                "[步骤 {} / {} / {}] 结论：{}｜原文：{}｜理由：{}",
                v.step_index,
                v.reviewer_agent,
                v.reviewed_at,
                v.verdict,
                compact_line_preview(&v.raw_conclusion_line, 220),
                compact_line_preview(&v.reason, 160),
            ),
            20,
        );
    }

    for msg in older_msgs {
        let sender = msg.sender.display_name();
        let text = msg.content.replace("\r\n", "\n");

        // Collect attachment paths
        for att in &msg.attachments {
            if !att.file_path.trim().is_empty() {
                push_unique(&mut paths, att.file_path.trim().to_string(), 60);
            }
            for sp in &att.source_paths {
                if looks_like_abs_or_file_path(sp) {
                    push_unique(&mut paths, sp.trim().to_string(), 60);
                }
            }
        }

        // Collect absolute paths from message content
        for cand in scan_local_path_candidates(&text) {
            if let Some(p) = parse_local_file_path(&cand) {
                push_unique(&mut paths, p.display().to_string(), 60);
            }
        }

        // Scan lines for verdicts, hashes, blockers, todos, decisions
        let mut first_meaningful = String::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if first_meaningful.is_empty() && !line.starts_with("---") && !line.starts_with("|") {
                first_meaningful = compact_line_preview(line, 140);
            }

            if is_verdict_summary_line(line) {
                push_unique(
                    &mut verdicts,
                    format!("[{} {}] {}", sender, msg.timestamp, compact_line_preview(line, 240)),
                    20,
                );
            }
            if contains_evidence_hash(line) {
                push_unique(
                    &mut hashes,
                    format!("[{}] {}", sender, compact_line_preview(line, 220)),
                    24,
                );
            }
            if is_blocker_line(line) {
                push_unique(
                    &mut blockers,
                    format!("[{}] {}", sender, compact_line_preview(line, 180)),
                    16,
                );
            }
            if is_todo_line(line) {
                push_unique(
                    &mut todos,
                    format!("[{}] {}", sender, compact_line_preview(line, 180)),
                    16,
                );
            }
            if is_decision_line(line) {
                push_unique(
                    &mut decisions,
                    format!("[{}] {}", sender, compact_line_preview(line, 180)),
                    16,
                );
            }
        }

        if !first_meaningful.is_empty() {
            let tid_tag = msg
                .task_id
                .as_deref()
                .map(|t| format!(" {t}"))
                .unwrap_or_default();
            push_unique(
                &mut timeline,
                format!("[{}{} {}] {}", sender, tid_tag, msg.timestamp, first_meaningful),
                40,
            );
        }
    }

    let header = format!(
        "{COMPACTED_SUMMARY_HEADER}（已压缩较早 {} 条消息，以下保留关键信息与结论；最近原始消息附在下方）",
        older_msgs.len()
    );

    let sections: Vec<(&str, &[String])> = vec![
        ("审查结论", &verdicts),
        ("当前阻塞", &blockers),
        ("证据文件哈希", &hashes),
        ("关键决定", &decisions),
        ("未闭合项 / 待办", &todos),
        ("涉及文件绝对路径", &paths),
        ("较早对话脉络", &timeline),
    ];

    let mut out = header;
    let mut used_bytes = out.len();
    let mut used_tokens = estimate_tokens(&out);

    for (title, items) in sections {
        if items.is_empty() {
            continue;
        }
        let sec_head = format!("\n### {title}");
        if used_bytes + sec_head.len() > max_bytes
            || used_tokens + estimate_tokens(&sec_head) > max_tokens
        {
            // For the highest-priority section ("审查结论"), always try to preserve at least one line
            if title != "审查结论" {
                continue;
            }
        }
        out.push_str(&sec_head);
        used_bytes += sec_head.len();
        used_tokens += estimate_tokens(&sec_head);

        for item in items {
            let line = format!("\n- {item}");
            let lb = line.len();
            let lt = estimate_tokens(&line);
            if used_bytes + lb > max_bytes || used_tokens + lt > max_tokens {
                if title == "审查结论" && out.ends_with(&sec_head) {
                    // Never drop all review conclusions unless literally zero space
                    let rem_b = max_bytes.saturating_sub(used_bytes);
                    let rem_t = max_tokens.saturating_sub(used_tokens);
                    if rem_b > 24 && rem_t > 8 {
                        let clipped = truncate_utf8_head(&line, rem_b, rem_t);
                        out.push_str(&clipped);
                        used_bytes += clipped.len();
                        used_tokens += estimate_tokens(&clipped);
                    }
                }
                break;
            }
            out.push_str(&line);
            used_bytes += lb;
            used_tokens += lt;
        }
    }

    out
}

/// Verify that critical conclusions (especially review verdicts from compacted older messages
/// and persisted verdict files) are present in the compacted summary.
/// Returns a list of missing critical items (empty = healthy; non-empty = compaction bug that MUST be logged visibly).
pub fn verify_compacted_summary(
    older_msgs: &[&ChatMessage],
    summary_text: &str,
    known_verdicts: &[ReviewVerdictRecord],
) -> Vec<String> {
    let mut missing = Vec::new();
    let summary_clean = summary_text.replace("**", "");

    // 1. Every known persisted verdict must appear in summary
    for v in known_verdicts {
        let verdict_ok = summary_clean.contains(&v.verdict);
        let raw_anchor: String = v
            .raw_conclusion_line
            .replace("**", "")
            .trim()
            .chars()
            .take(24)
            .collect();
        let line_ok = raw_anchor.is_empty() || summary_clean.contains(&raw_anchor);
        if !verdict_ok || !line_ok {
            missing.push(format!(
                "审查结论文件（步骤 {} / {}，结论：{}）未完整保留在压缩摘要中",
                v.step_index, v.reviewer_agent, v.verdict
            ));
        }
    }

    // 2. Every explicit review conclusion line in compacted older messages must be represented
    for msg in older_msgs {
        for raw_line in msg.content.replace("\r\n", "\n").lines() {
            let line = raw_line.trim();
            if is_explicit_review_conclusion_line(line) {
                let clean_line = line.replace("**", "");
                let expected_verdict = if clean_line.contains("不通过")
                    || clean_line.contains("未通过")
                    || clean_line.to_ascii_uppercase().contains("FAIL")
                {
                    Some("不通过")
                } else if clean_line.contains("未明确") {
                    Some("未明确")
                } else if clean_line.contains("通过")
                    || clean_line.to_ascii_uppercase().contains("PASS")
                {
                    Some("通过")
                } else {
                    None
                };

                let anchor: String = clean_line.chars().take(24).collect();
                let has_anchor = !anchor.is_empty() && summary_clean.contains(&anchor);
                let has_verdict = expected_verdict
                    .map(|v| summary_clean.contains(v))
                    .unwrap_or(true);

                if !has_anchor || !has_verdict {
                    let note = format!(
                        "消息 {}（{}）中的审查结论未保留在压缩摘要中：{}",
                        msg.id,
                        msg.sender.display_name(),
                        compact_line_preview(&clean_line, 80)
                    );
                    if !missing.contains(&note) {
                        missing.push(note);
                    }
                }
            }
        }
    }

    missing
}

fn is_explicit_review_conclusion_line(line: &str) -> bool {
    let clean = line.replace("**", "");
    let lower = clean.to_ascii_lowercase();
    const LABELS: &[&str] = &[
        "审查结论：",
        "审查结论:",
        "独立审查结论：",
        "独立审查结论:",
        "验收结论：",
        "验收结论:",
        "评审结论：",
        "评审结论:",
        "最终结论：",
        "最终结论:",
        "总体结论：",
        "总体结论:",
        "review conclusion:",
        "verdict:",
    ];
    LABELS.iter().any(|l| lower.contains(l))
}

fn is_verdict_summary_line(line: &str) -> bool {
    if is_explicit_review_conclusion_line(line) {
        return true;
    }
    let clean = line.replace("**", "");
    let lower = clean.to_ascii_lowercase();
    (clean.contains("审查") || clean.contains("验收") || lower.contains("review"))
        && (clean.contains("不通过")
            || clean.contains("未通过")
            || clean.contains("未明确")
            || clean.contains("结论"))
}

fn contains_evidence_hash(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("sha-256")
        || lower.contains("sha256")
        || lower.contains("sha1")
        || lower.contains("md5")
        || line.contains("哈希")
    {
        return true;
    }
    // Detect standalone 32/40/64-char hex digests
    for tok in line.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(tok.len(), 32 | 40 | 64)
            && tok.bytes().all(|b| b.is_ascii_hexdigit())
            && tok.bytes().any(|b| b.is_ascii_digit())
            && tok.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

fn is_blocker_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const KWS: &[&str] = &[
        "阻塞",
        "已暂停",
        "立即暂停",
        "跳过原因",
        "auth_required",
        "login_timeout",
        "缺失文件",
        "当前缺失",
        "暂不具备",
        "未获取到",
        "blocked",
    ];
    KWS.iter().any(|k| lower.contains(k))
}

fn is_todo_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const KWS: &[&str] = &[
        "待办",
        "todo",
        "仍未验证",
        "待验证",
        "需人工确认",
        "待确认",
        "未闭合",
        "最小修订",
        "定向修订",
        "待推送",
        "尚未验证",
    ];
    KWS.iter().any(|k| lower.contains(k))
}

fn is_decision_line(line: &str) -> bool {
    const KWS: &[&str] = &[
        "决定",
        "采用",
        "方案：",
        "处理动作",
        "已跳过",
        "上传结果",
        "定时任务",
        "验收条件",
        "已写入",
        "已创建",
    ];
    KWS.iter().any(|k| line.contains(k))
}

fn looks_like_abs_or_file_path(s: &str) -> bool {
    let t = s.trim();
    looks_like_windows_abs_path(t) || t.to_ascii_lowercase().starts_with("file://")
}

fn compact_line_preview(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}

/// Write a structured review verdict file (`verdict.json`) atomically.
pub fn write_review_verdict_file(path: &Path, record: &ReviewVerdictRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建审查结论目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| format!("序列化审查结论失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("写入审查结论临时文件失败: {e}"))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("落盘审查结论文件失败: {e}"))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictFileStatus {
    Valid(ReviewVerdictRecord),
    Missing(PathBuf),
    Incomplete { path: PathBuf, reason: String },
}

/// Read and strictly validate `verdict.json`.
/// Missing files, malformed JSON, invalid verdict strings, or empty required fields
/// are reported explicitly so downstream steps NEVER guess a conclusion.
pub fn read_review_verdict_file(path: &Path) -> VerdictFileStatus {
    if !path.is_file() {
        return VerdictFileStatus::Missing(path.to_path_buf());
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return VerdictFileStatus::Incomplete {
                path: path.to_path_buf(),
                reason: format!("无法读取文件：{e}"),
            };
        }
    };
    let rec: ReviewVerdictRecord = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => {
            return VerdictFileStatus::Incomplete {
                path: path.to_path_buf(),
                reason: format!("JSON 解析失败：{e}"),
            };
        }
    };

    let mut problems = Vec::new();
    if !matches!(rec.verdict.trim(), "通过" | "不通过" | "未明确") {
        problems.push(format!("无效结论值 \"{}\"", rec.verdict));
    }
    if rec.reviewer_agent.trim().is_empty() {
        problems.push("缺少审查 agent".to_string());
    }
    if rec.reviewed_at.trim().is_empty() {
        problems.push("缺少审查时间".to_string());
    }
    if rec.raw_conclusion_line.trim().is_empty() {
        problems.push("缺少结论原文行".to_string());
    }
    if rec.reason.trim().is_empty() {
        problems.push("缺少一句话理由".to_string());
    }

    if problems.is_empty() {
        VerdictFileStatus::Valid(rec)
    } else {
        VerdictFileStatus::Incomplete {
            path: path.to_path_buf(),
            reason: problems.join("；"),
        }
    }
}

/// Format the review verdict handoff block injected before downstream steps.
/// - `Valid`: injects the authoritative verdict file contents.
/// - `Missing` / `Incomplete` when `prior_review_exists == true`: explicitly states verdict is "未明确" and forbids guessing.
/// - `Missing` when `prior_review_exists == false`: returns empty string.
pub fn format_verdict_handoff_block(
    status: &VerdictFileStatus,
    path: &Path,
    prior_review_exists: bool,
) -> String {
    match status {
        VerdictFileStatus::Valid(rec) => format!(
            "[审查结论文件：{}]\n结论：{}\n审查 agent：{}\n审查时间：{}\n结论原文行：{}\n一句话理由：{}",
            path.display(),
            rec.verdict.trim(),
            rec.reviewer_agent.trim(),
            rec.reviewed_at.trim(),
            rec.raw_conclusion_line.trim(),
            rec.reason.trim(),
        ),
        VerdictFileStatus::Missing(p) if prior_review_exists => format!(
            "[审查结论文件状态：未明确]\n结论：未明确\n原因：未找到审查结论文件（{}）。\n要求：请按“结论未明确”处理，切勿自行猜测审查结论。",
            p.display()
        ),
        VerdictFileStatus::Incomplete { path: p, reason } => format!(
            "[审查结论文件状态：未明确]\n结论：未明确\n原因：审查结论文件内容不完整（{}：{}）。\n要求：请按“结论未明确”处理，切勿自行猜测审查结论。",
            p.display(),
            reason
        ),
        VerdictFileStatus::Missing(_) => String::new(),
    }
}

/// Prepare attachments for the current turn passed to a specific agent CLI.
pub fn build_current_attachments_bundle(
    attachments: &[Attachment],
    agent: AgentKind,
) -> AttachmentPromptBundle {
    let mut blocks = Vec::new();
    let mut image_paths = Vec::new();
    let mut extra_dirs = Vec::new();

    for att in attachments {
        let path = PathBuf::from(&att.file_path);
        if let Some(parent) = path.parent() {
            let p_buf = parent.to_path_buf();
            if !extra_dirs.contains(&p_buf) {
                extra_dirs.push(p_buf);
            }
        }

        if att.is_image {
            image_paths.push(path.clone());
            match agent {
                AgentKind::Gpt => {
                    blocks.push(format!(
                        "[已附带图片：{}（本地路径：{}）]",
                        att.file_name, att.file_path
                    ));
                }
                AgentKind::Gemini => {
                    blocks.push(format!(
                        "图片文件在 {}（文件名：{}），请直接打开查看该图片并结合内容回复。",
                        att.file_path, att.file_name
                    ));
                }
                AgentKind::DeepSeek => {
                    blocks.push(format!(
                        "图片文件在 {}，可自行打开查看（文件名：{}）。",
                        att.file_path, att.file_name
                    ));
                }
            }
        } else if is_inlineable_text_attachment(att) {
            if let Some(text) = read_inline_text_file(&path) {
                blocks.push(format!(
                    "[附件文本文件：{}（路径：{}）]\n{}",
                    att.file_name, att.file_path, text
                ));
            } else {
                blocks.push(format!(
                    "[附件文件：{}（{}），路径：{}]",
                    att.file_name,
                    format_file_size(att.size_bytes),
                    att.file_path
                ));
            }
        } else {
            blocks.push(format!(
                "[附件文件：{}（{}），路径：{}]",
                att.file_name,
                format_file_size(att.size_bytes),
                att.file_path
            ));
        }
    }

    AttachmentPromptBundle {
        prompt_text: blocks.join("\n\n"),
        image_paths,
        extra_dirs,
    }
}

pub fn is_image_file(file_name: &str, mime_type: &str) -> bool {
    if mime_type.trim().to_ascii_lowercase().starts_with("image/") {
        return true;
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tif" | "tiff"
    )
}

pub fn guess_mime_type(file_name: &str, provided: &str) -> String {
    let trimmed = provided.trim();
    if !trimmed.is_empty() && trimmed != "application/octet-stream" {
        return trimmed.to_string();
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "rs" | "py" | "go" | "java" | "c" | "cpp" | "h" | "hpp" | "sh" | "ps1" | "toml"
        | "yaml" | "yml" | "xml" | "sql" | "ini" | "cfg" | "conf" | "env" => "text/plain",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub fn is_inlineable_text_attachment(att: &Attachment) -> bool {
    if att.is_image || att.size_bytes >= MAX_INLINE_TEXT_FILE_BYTES {
        return false;
    }
    let mime = att.mime_type.to_ascii_lowercase();
    if mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/xml"
        || mime == "application/javascript"
        || mime == "application/typescript"
        || mime == "application/x-yaml"
    {
        return true;
    }
    let ext = Path::new(&att.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "jsonl"
            | "csv"
            | "tsv"
            | "log"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "rs"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "cs"
            | "rb"
            | "php"
            | "swift"
            | "sql"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
            | "bat"
            | "cmd"
            | "toml"
            | "yaml"
            | "yml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "gitignore"
            | "dockerfile"
    )
}

fn read_inline_text_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() >= MAX_INLINE_TEXT_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn truncate_utf8_head(s: &str, max_bytes: usize, max_tokens: usize) -> String {
    if s.len() <= max_bytes && estimate_tokens(s) <= max_tokens {
        return s.to_string();
    }
    let mut end = 0usize;
    let mut est_tokens = 0.0f64;
    for (idx, ch) in s.char_indices() {
        let next_end = idx + ch.len_utf8();
        let next_tok = est_tokens + if ch.is_ascii() { 0.25 } else { 0.75 };
        if next_end > max_bytes || (next_tok.ceil() as usize) > max_tokens {
            break;
        }
        end = next_end;
        est_tokens = next_tok;
    }
    s[..end].to_string()
}

fn truncate_utf8_tail_bounded(s: &str, max_bytes: usize, max_tokens: usize) -> String {
    if s.len() <= max_bytes && estimate_tokens(s) <= max_tokens {
        return s.to_string();
    }
    let mut start = s.len();
    let mut used_bytes = 0usize;
    let mut est_tokens = 0.0f64;
    for (idx, ch) in s.char_indices().rev() {
        let nb = used_bytes + ch.len_utf8();
        let nt = est_tokens + if ch.is_ascii() { 0.25 } else { 0.75 };
        if nb > max_bytes || (nt.ceil() as usize) > max_tokens {
            break;
        }
        start = idx;
        used_bytes = nb;
        est_tokens = nt;
    }
    s[start..].to_string()
}

/// Preserve BOTH head (where conclusions/headers live) and tail when a single message exceeds budget.
fn truncate_utf8_head_and_tail(s: &str, max_bytes: usize, max_tokens: usize) -> String {
    if s.len() <= max_bytes && estimate_tokens(s) <= max_tokens {
        return s.to_string();
    }
    let sep = "\n...[单条超长消息中间部分已省略]...\n";
    let avail_bytes = max_bytes.saturating_sub(sep.len());
    let avail_tokens = max_tokens.saturating_sub(estimate_tokens(sep));
    if avail_bytes < 64 || avail_tokens < 16 {
        return truncate_utf8_head(s, max_bytes, max_tokens);
    }
    // Keep 60% head (conclusions/verdicts) + 40% tail
    let head_bytes = (avail_bytes * 6) / 10;
    let head_tokens = (avail_tokens * 6) / 10;
    let tail_bytes = avail_bytes.saturating_sub(head_bytes);
    let tail_tokens = avail_tokens.saturating_sub(head_tokens);
    let head = truncate_utf8_head(s, head_bytes, head_tokens);
    let tail = truncate_utf8_tail_bounded(s, tail_bytes, tail_tokens);
    format!("{head}{sep}{tail}")
}

const MAX_SNAPSHOT_SCAN_ENTRIES: usize = 4000;

/// Directories skipped when scanning project workspaces for newly created images.
const SKIP_SCAN_DIRS: &[&str] = &[
    ".git",
    ".work",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".next",
    ".cache",
    "appdata",
];

#[derive(Debug, Clone, Default)]
pub struct ImageDirSnapshot {
    entries: HashMap<PathBuf, (u64, Option<SystemTime>)>,
}

/// Choose snapshot scan roots for a session workdir:
/// - Bound project directory: scan root + subdirectories up to depth 3
/// - Default (unassigned) workdir (e.g. USERPROFILE): scan top level (depth 1) only to stay fast
pub fn workdir_snapshot_roots(workdir: &Path, is_project_workdir: bool) -> Vec<(PathBuf, usize)> {
    let depth = if is_project_workdir { 3 } else { 1 };
    vec![(workdir.to_path_buf(), depth)]
}

/// Return known agent-native image generation output directories scoped to a specific native session/thread ID.
pub fn agent_generated_image_dirs(
    agent: AgentKind,
    native_session_id: Option<&str>,
) -> Vec<(PathBuf, usize)> {
    let Some(sid) = native_session_id
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    match agent {
        AgentKind::Gpt => {
            // Codex saves built-in image generation outputs under $CODEX_HOME/generated_images/<thread_id>/
            if let Ok(codex_home) = std::env::var("CODEX_HOME") {
                let p = PathBuf::from(codex_home.trim())
                    .join("generated_images")
                    .join(sid);
                if p.is_dir() {
                    dirs.push((p, 2));
                }
            }
            if let Ok(profile) = std::env::var("USERPROFILE") {
                let p = PathBuf::from(profile.trim())
                    .join(".codex")
                    .join("generated_images")
                    .join(sid);
                if p.is_dir() && !dirs.iter().any(|(d, _)| d == &p) {
                    dirs.push((p, 2));
                }
            }
        }
        AgentKind::Gemini => {
            // agy stores per-conversation artifacts/images under %USERPROFILE%\.gemini\antigravity-cli\brain\<conversation_id>
            if let Ok(profile) = std::env::var("USERPROFILE") {
                let home = PathBuf::from(profile.trim());
                for base in [".gemini/antigravity-cli/brain", ".gemini/antigravity/brain"] {
                    let p = home.join(base).join(sid);
                    if p.is_dir() && !dirs.iter().any(|(d, _)| d == &p) {
                        dirs.push((p, 2));
                    }
                }
            }
        }
        AgentKind::DeepSeek => {}
    }
    dirs
}

/// Capture a snapshot of existing image files across the given `(root, max_depth)` directories.
pub fn capture_image_snapshot(roots: &[(PathBuf, usize)]) -> ImageDirSnapshot {
    let mut entries = HashMap::new();
    let mut visited = 0usize;
    for (root, max_depth) in roots {
        if !root.is_dir() {
            continue;
        }
        scan_images_recursive(root, 0, *max_depth, &mut visited, &mut entries);
        if visited >= MAX_SNAPSHOT_SCAN_ENTRIES {
            break;
        }
    }
    ImageDirSnapshot { entries }
}

/// Compare current image files in `after_roots` against a `before` snapshot,
/// returning only image files that were newly created or modified during the step.
pub fn diff_new_or_modified_images(
    before: &ImageDirSnapshot,
    after_roots: &[(PathBuf, usize)],
) -> Vec<PathBuf> {
    let after = capture_image_snapshot(after_roots);
    let mut changed: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    for (path, meta) in after.entries {
        let is_new_or_changed = match before.entries.get(&path) {
            None => true,
            Some(prev) => prev != &meta,
        };
        if is_new_or_changed {
            changed.push((meta.1, path));
        }
    }
    changed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    changed.into_iter().map(|(_, p)| p).collect()
}

fn scan_images_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    visited: &mut usize,
    out: &mut HashMap<PathBuf, (u64, Option<SystemTime>)>,
) {
    if depth >= max_depth || *visited >= MAX_SNAPSHOT_SCAN_ENTRIES {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if *visited >= MAX_SNAPSHOT_SCAN_ENTRIES {
            break;
        }
        *visited += 1;
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if depth + 1 < max_depth {
                let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !SKIP_SCAN_DIRS.contains(&name_lower.as_str()) {
                    scan_images_recursive(&path, depth + 1, max_depth, visited, out);
                }
            }
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let mime = guess_mime_type(&name, "");
            if is_image_file(&name, &mime) {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() == 0 {
                        continue;
                    }
                    let key = fs::canonicalize(&path).unwrap_or(path);
                    out.insert(key, (meta.len(), meta.modified().ok()));
                }
            }
        }
    }
}

/// Scan an agent reply for local file/image references (markdown images, `file://` URLs,
/// and Windows absolute paths like `C:\...` or `C:/...`), ignoring `http(s)` links and
/// non-existent paths. Existing files are deduplicated by canonical path and copied into
/// the session's `attachments/<session_id>/` directory so cached files remain accessible.
pub fn extract_reply_attachments<F>(
    session_id: &str,
    reply_text: &str,
    next_att_id: F,
) -> Vec<Attachment>
where
    F: FnMut() -> String,
{
    extract_reply_attachments_with_sources(
        session_id,
        reply_text,
        &[],
        &[],
        Path::new("."),
        &[],
        next_att_id,
    )
}

/// Extended attachment extraction combining:
/// 1. Explicit file/image paths mentioned in `reply_text` (v4.1 behavior, preserving `source_paths`)
/// 2. Image paths appearing in `process_events` (tool call titles, parameters, command/tool outputs)
/// 3. Newly created/modified image paths discovered via pre/post step directory snapshot diffing
/// All sources are deduplicated by canonical path, exclude input attachments sent by the user,
/// and copied into `attachments/<session_id>/`.
pub fn extract_reply_attachments_with_sources<F>(
    session_id: &str,
    reply_text: &str,
    process_events: &[ProcessEvent],
    discovered_images: &[PathBuf],
    workdir: &Path,
    exclude_paths: &[PathBuf],
    mut next_att_id: F,
) -> Vec<Attachment>
where
    F: FnMut() -> String,
{
    let excluded_canonical: HashSet<PathBuf> = exclude_paths
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok().or_else(|| Some(p.clone())))
        .collect();

    let dest_dir = config::session_attachments_dir(session_id);
    let canonical_dest_dir = fs::canonicalize(&dest_dir).ok();

    let mut ordered_keys: Vec<PathBuf> = Vec::new();
    let mut grouped_sources: HashMap<PathBuf, Vec<String>> = HashMap::new();

    let mut register_file = |local_path: &Path, raw_source: Option<&str>, images_only: bool| {
        if !local_path.is_file() {
            return;
        }
        let file_name = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if images_only {
            let mime = guess_mime_type(file_name, "");
            if !is_image_file(file_name, &mime) {
                return;
            }
        }
        let Ok(canonical) = fs::canonicalize(local_path) else {
            return;
        };
        if excluded_canonical.contains(&canonical) {
            return;
        }
        let entry = grouped_sources.entry(canonical.clone()).or_insert_with(|| {
            ordered_keys.push(canonical.clone());
            Vec::new()
        });
        if let Some(raw) = raw_source {
            let r = raw.to_string();
            if !r.is_empty() && !entry.contains(&r) {
                entry.push(r);
            }
        }
        let norm_disp = normalize_path_for_match(local_path);
        if !norm_disp.is_empty() && !entry.contains(&norm_disp) {
            entry.push(norm_disp);
        }
    };

    // Source 1: reply text (files and images)
    for raw in scan_local_path_candidates(reply_text) {
        if let Some(local_path) = parse_local_file_path(&raw) {
            register_file(&local_path, Some(&raw), false);
        }
    }

    // Source 2: process events (tool results, command outputs, generated image paths) -> images only
    for ev in process_events {
        let mut texts = vec![ev.title.as_str()];
        if let Some(ref detail) = ev.detail {
            texts.push(detail.as_str());
        }
        for txt in texts {
            for raw in scan_local_path_candidates(txt) {
                if let Some(local_path) = parse_local_file_path(&raw) {
                    register_file(&local_path, None, true);
                }
            }
            for rel_img in scan_relative_image_candidates(txt) {
                let candidate = workdir.join(&rel_img);
                if candidate.is_file() {
                    register_file(&candidate, None, true);
                }
            }
        }
    }

    // Source 3: newly created/modified images from pre/post directory snapshots
    for img_path in discovered_images {
        register_file(img_path, None, true);
    }

    if ordered_keys.is_empty() {
        return Vec::new();
    }

    if fs::create_dir_all(&dest_dir).is_err() {
        return Vec::new();
    }

    let mut attachments = Vec::new();
    for canonical in ordered_keys {
        let orig_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "file".to_string());
        let att_id = next_att_id();

        let already_in_session_dir = canonical_dest_dir
            .as_ref()
            .map(|d| canonical.starts_with(d))
            .unwrap_or(false);

        let stored_path = if already_in_session_dir {
            canonical.clone()
        } else {
            let safe_name = config::sanitize_path_segment(&orig_name);
            let target = dest_dir.join(format!("{att_id}_{safe_name}"));
            if fs::copy(&canonical, &target).is_err() {
                continue;
            }
            target
        };

        let size_bytes = fs::metadata(&stored_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let mime_type = guess_mime_type(&orig_name, "");
        let is_image = is_image_file(&orig_name, &mime_type);
        let source_paths = grouped_sources.remove(&canonical).unwrap_or_default();

        attachments.push(Attachment {
            id: att_id,
            file_name: orig_name,
            file_path: stored_path.display().to_string(),
            mime_type,
            size_bytes,
            is_image,
            source_paths,
        });
    }

    attachments
}

/// Scan text for relative image filenames/paths (e.g. `cat.png`, `out/plot.webp`) to resolve against `workdir`.
fn scan_relative_image_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '，' | '。' | '：'
            )
    }) {
        let cleaned = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if cleaned.is_empty()
            || cleaned.starts_with("http://")
            || cleaned.starts_with("https://")
            || cleaned.starts_with("file://")
            || looks_like_windows_abs_path(cleaned)
        {
            continue;
        }
        let mime = guess_mime_type(cleaned, "");
        if is_image_file(cleaned, &mime) && seen.insert(cleaned.to_string()) {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn normalize_path_for_match(path: &Path) -> String {
    let s = path.display().to_string();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.replace('\\', "/").to_ascii_lowercase()
}

/// Extract raw candidate path strings from markdown images/links, `file://` URLs,
/// backtick/quoted spans, and bare Windows absolute paths.
fn scan_local_path_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen_raw = HashSet::new();
    let mut push_raw = |s: &str| {
        let cleaned = s.trim();
        if cleaned.is_empty() {
            return;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return;
        }
        if seen_raw.insert(cleaned.to_string()) {
            out.push(cleaned.to_string());
        }
    };

    // 1. Markdown image/link targets: ![...](target) and [...](target)
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let start = i + 2;
            if let Some(target_raw) = extract_markdown_paren_target(&text[start..]) {
                let target = strip_optional_markdown_title(target_raw);
                push_raw(target);
            }
        }
        i += 1;
    }

    // 2. Inline `file://` URLs anywhere in text
    let lower_text = text.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower_text[search_from..].find("file://") {
        let abs = search_from + rel;
        let slice = &text[abs..];
        let end = slice
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`' | '，' | '。' | '；' | '）' | '】')
            })
            .unwrap_or(slice.len());
        push_raw(&slice[..end]);
        search_from = abs + 7;
    }

    // 3. Backtick-wrapped or double-quoted strings that look like Windows absolute paths (supports spaces in path)
    for delim in ['`', '"'] {
        let mut rest = text;
        while let Some(start_idx) = rest.find(delim) {
            let after = &rest[start_idx + 1..];
            if let Some(end_idx) = after.find(delim) {
                let inside = after[..end_idx].trim();
                if !inside.contains('\n') && looks_like_windows_abs_path(inside) {
                    push_raw(inside);
                }
                rest = &after[end_idx + 1..];
            } else {
                break;
            }
        }
    }

    // 4. Bare Windows absolute paths like C:\Users\foo\bar.png or D:/workspace/notes.txt
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for idx in 0..chars.len() {
        let (byte_pos, ch) = chars[idx];
        if !ch.is_ascii_alphabetic() {
            continue;
        }
        if idx > 0 {
            let prev = chars[idx - 1].1;
            if prev.is_ascii_alphanumeric() || prev == '_' {
                continue;
            }
        }
        if idx + 2 < chars.len() && chars[idx + 1].1 == ':' && matches!(chars[idx + 2].1, '\\' | '/') {
            let slice = &text[byte_pos..];
            let end = slice
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ')' | ']' | '>' | '"' | '\'' | '`' | ',' | ';' | '，' | '。' | '；' | '）' | '】' | '、' | '*'
                        )
                })
                .unwrap_or(slice.len());
            let candidate = slice[..end].trim_end_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
            if candidate.len() > 3 {
                push_raw(candidate);
            }
        }
    }

    out
}

fn extract_markdown_paren_target(after_open_paren: &str) -> Option<&str> {
    let trimmed = after_open_paren.trim_start();
    if let Some(rest) = trimmed.strip_prefix('<') {
        let close = rest.find('>')?;
        return Some(rest[..close].trim());
    }
    let mut depth = 0usize;
    for (idx, ch) in after_open_paren.char_indices() {
        match ch {
            '\n' | '\r' => return None,
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(after_open_paren[..idx].trim());
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn strip_optional_markdown_title(raw: &str) -> &str {
    let trimmed = raw.trim().trim_start_matches('<').trim_end_matches('>');
    if let Some(pos) = trimmed.find(" \"") {
        return trimmed[..pos].trim();
    }
    if let Some(pos) = trimmed.find(" '") {
        return trimmed[..pos].trim();
    }
    trimmed
}

fn looks_like_windows_abs_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 4
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
}

/// Convert a candidate string (`file:///C:/...`, `C:\...`, `C:/...`) into a local `PathBuf`.
pub fn parse_local_file_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '<' | '>' | '"' | '\'' | '`'));
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return None;
    }

    if lower.starts_with("file://") {
        let rest = &trimmed["file://".len()..];
        let without_host = if let Some(r) = rest.strip_prefix("localhost/") {
            r
        } else if let Some(r) = rest.strip_prefix('/') {
            r
        } else {
            rest
        };
        let without_query = without_host
            .split(&['?', '#'][..])
            .next()
            .unwrap_or(without_host);
        let decoded = percent_decode_utf8(without_query);
        // Strip leading slash before Windows drive letter (e.g. `/C:/foo` -> `C:/foo`)
        let normalized = if decoded.len() >= 3
            && decoded.starts_with('/')
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        if looks_like_windows_abs_path(normalized) || normalized.starts_with('/') {
            return Some(PathBuf::from(normalized));
        }
        return None;
    }

    if looks_like_windows_abs_path(trimmed) {
        let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
        return Some(PathBuf::from(without_frag));
    }

    None
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Minimal RFC 4648 Base64 decoder (zero external crate needed).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("无效的 Base64 字符: {}", b as char)),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Minimal RFC 4648 Base64 encoder (used for returning image data URLs to frontend).
pub fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | (data[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = data.len() - i;
    if rem == 1 {
        let n = (data[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChatSender;

    fn mk_msg(id: &str, sender: ChatSender, content: &str, is_status: bool) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            sender,
            content: content.to_string(),
            timestamp: "2026-11-23 12:00:00".to_string(),
            task_id: None,
            attachments: Vec::new(),
            is_status,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued: false,
            turn_meta: None,
        }
    }

    #[test]
    fn new_thread_distinguishes_full_text_path_missing_and_omitted_history() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut old = mk_msg("old", ChatSender::Me, "只看这些附件", false);
        old.attachments.push(Attachment {
            id:"a".into(), file_name:"Cargo.toml".into(), mime_type:"text/plain".into(),
            file_path:root.join("Cargo.toml").display().to_string(), size_bytes:32,
            is_image:false, source_paths:vec![],
        });
        let notes = |m: &ChatMessage| {
            let history = std::slice::from_ref(m);
            build_full_history_context(history, None).continuation_notes(history, None).join(" ")
        };
        assert!(notes(&old).is_empty());
        old.attachments[0].is_image = true;
        assert!(notes(&old).contains("仅向模型提供了路径引用"));
        let template = old.attachments.pop().unwrap();
        for n in 0..61 {
            old.attachments.push(Attachment {
                id:n.to_string(), file_name:format!("img-{n}.png"),
                file_path:root.join(format!("missing-{n}.png")).display().to_string(),
                ..template.clone()
            });
        }
        let history = [old, mk_msg("new",ChatSender::Me,"新问题",false)];
        let budget = ContextBudget { max_messages: 1, max_bytes: 32_000, ..Default::default() };
        let ctx = build_full_history_context_with_budget(&history,None,&budget,&[]);
        assert!(ctx.compacted && ctx.compacted_count == 1);
        assert!(ctx.history_block.contains("missing-59.png") && !ctx.history_block.contains("missing-60.png"));
        let text = ctx.continuation_notes(&history,None).join(" ");
        assert!(text.contains("路径也可能省略") && !text.contains("仅向模型提供了路径引用"));
        assert!(text.contains("img-0.png」本地原文件已缺失") && text.contains("较早 1 条"));
        let current = build_full_history_context(&history,Some("old"));
        assert!(current.continuation_notes(&history,Some("old")).is_empty());
    }

    #[test]
    fn new_thread_single_long_message_does_not_claim_zero_messages_summarized() {
        let history = [mk_msg("one",ChatSender::Me,&format!("开头{}结尾","字".repeat(6000)),false)];
        let budget = ContextBudget { max_bytes: 4096, ..Default::default() };
        let ctx = build_full_history_context_with_budget(&history,None,&budget,&[]);
        assert!(ctx.history_block.contains("开头") && ctx.history_block.contains("结尾"));
        let note = ctx.continuation_notes(&history,None).join(" ");
        assert!(note.contains("单条历史过长，已省略中间部分") && !note.contains("0 条"));
    }

    #[test]
    fn context_respects_default_100_message_limit_and_compacts_older() {
        let mut msgs = Vec::new();
        for i in 1..=120 {
            msgs.push(mk_msg(&format!("m-{i}"), ChatSender::Me, &format!("msg {i}"), false));
            msgs.push(mk_msg(&format!("st-{i}"), ChatSender::Gemini, "执行中…", true));
        }

        let built = build_full_history_context(&msgs, None);
        assert!(built.compacted);
        assert!(built.omitted_older);
        assert!(built.included_count < 120);
        assert!(built.compacted_count > 0);
        assert_eq!(built.included_count + built.compacted_count, 120);
        assert!(built.history_block.starts_with(COMPACTED_SUMMARY_HEADER));
        assert!(built.history_block.contains("以下是本对话的历史消息："));
        assert!(built.history_block.contains("msg 120"));
        assert!(!built.history_block.contains("执行中…"));
    }

    #[test]
    fn context_respects_200kb_default_byte_limit_and_compacts() {
        let big = "a".repeat(60 * 1024);
        let msgs = vec![
            mk_msg("m-1", ChatSender::Me, &big, false),
            mk_msg("m-2", ChatSender::Gemini, &big, false),
            mk_msg("m-3", ChatSender::Me, &big, false),
            mk_msg("m-4", ChatSender::Gpt, &big, false),
        ];

        let built = build_full_history_context(&msgs, None);
        assert!(built.omitted_older);
        assert!(built.compacted);
        assert!(built.included_count < 4);
        assert!(built.history_block.len() <= MAX_CONTEXT_BYTES + 512);
        assert!(built.history_block.starts_with(COMPACTED_SUMMARY_HEADER));
    }

    #[test]
    fn context_budget_config_and_model_quota_and_cjk_tokens() {
        // Default config: 100 msgs / 200KB / 50% model quota
        let default_cfg = AppConfig::default();
        assert_eq!(default_cfg.context_max_messages, 100);
        assert_eq!(default_cfg.context_max_kb, 200);
        assert_eq!(default_cfg.context_quota_percent, 50);
        assert_eq!(MODEL_CONTEXT_QUOTA_PERCENT, 50);

        // Unknown model falls back to 100 msgs / 200KB
        let unknown_b = ContextBudget::resolve(&default_cfg, Some("my-custom-unknown-llm"), None);
        assert!(!unknown_b.used_model_quota);
        assert_eq!(unknown_b.max_messages, 100);
        assert_eq!(unknown_b.max_bytes, 200 * 1024);

        // Large-context models get 50% token quota up to 300KB hard cap
        let gemini_b = ContextBudget::resolve(&default_cfg, Some("gemini-4-neon"), None);
        assert!(gemini_b.used_model_quota);
        assert_eq!(gemini_b.model_context_window, Some(1_000_000));
        assert_eq!(gemini_b.max_tokens, 500_000);
        assert_eq!(gemini_b.max_bytes, MAX_CONTEXT_HARD_CAP_BYTES);

        let gpt_b = ContextBudget::resolve(&default_cfg, Some("gpt-6.3-astra"), None);
        assert!(gpt_b.used_model_quota);
        assert_eq!(gpt_b.model_context_window, Some(272_000));
        assert_eq!(gpt_b.max_tokens, 136_000);

        let ds_b = ContextBudget::resolve(&default_cfg, Some("deepseek-flash"), None);
        assert!(ds_b.used_model_quota);
        assert_eq!(ds_b.model_context_window, Some(128_000));
        assert_eq!(ds_b.max_tokens, 64_000);

        // Small model (gpt-4 32K) gets 50% = 16000 tokens
        let small_b = ContextBudget::resolve(&default_cfg, Some("gpt-4"), None);
        assert!(small_b.used_model_quota);
        assert_eq!(small_b.model_context_window, Some(32_000));
        assert_eq!(small_b.max_tokens, 16_000);
        assert!(gemini_b.max_tokens > small_b.max_tokens);

        // Live capability context window overrides/supplies unknown slug (50% of 64K = 32K)
        let mut live = HashMap::new();
        live.insert("gpt-live-custom".to_string(), 64_000usize);
        let live_b = ContextBudget::resolve(&default_cfg, Some("gpt-live-custom"), Some(&live));
        assert!(live_b.used_model_quota);
        assert_eq!(live_b.max_tokens, 32_000);

        // User-customized settings (including configurable quota percent) are honored strictly
        let custom_cfg = AppConfig {
            context_max_messages: 40,
            context_max_kb: 80,
            context_quota_percent: 25,
            ..AppConfig::default()
        };
        let custom_b = ContextBudget::resolve(&custom_cfg, Some("gemini-4-neon"), None);
        assert_eq!(custom_b.max_messages, 40);
        assert_eq!(custom_b.max_bytes, 80 * 1024);
        assert_eq!(custom_b.max_tokens, 250_000);

        let high_quota_cfg = AppConfig {
            context_quota_percent: 70,
            ..AppConfig::default()
        };
        let high_quota_b = ContextBudget::resolve(&high_quota_cfg, Some("gpt-4"), None);
        assert_eq!(high_quota_b.max_tokens, 22_400);

        // CJK vs ASCII token density differs substantially for same character count
        let en = "a".repeat(1000);
        let zh = "测".repeat(1000);
        assert!(estimate_tokens(&zh) >= estimate_tokens(&en) * 2);
    }

    #[test]
    fn auto_compact_preserves_verdicts_paths_hashes_todos_and_flags_missing() {
        let hash = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff";
        let msgs = vec![
            mk_msg(
                "m-1",
                ChatSender::Gemini,
                &format!(
                    "已创建文件 D:\\sample-project\\app.py\n证据文件 SHA-256: {hash}\n当前阻塞：AUTH_REQUIRED 未登录"
                ),
                false,
            ),
            mk_msg(
                "m-2",
                ChatSender::Gpt,
                "大哥，**T035 的 GPT 独立审查结论：C，不通过，暂不具备正式自动运行的验收条件。**\n最小修订：拒绝否定请求并加跨进程锁。\n待办：仍未验证真实扫码登录与 resume.pdf 发送。",
                false,
            ),
            mk_msg("m-3", ChatSender::Me, &"填充历史消息内容 ".repeat(600), false),
            mk_msg("m-4", ChatSender::Gemini, &"最新一轮执行输出详情 ".repeat(600), false),
        ];

        // Force tight token budget so m-1 and m-2 are compacted while m-4 stays raw
        let tight_budget = ContextBudget {
            max_messages: 100,
            max_bytes: 16 * 1024,
            max_tokens: 4_500,
            model_context_window: Some(30_000),
            used_model_quota: true,
        };
        let built = build_full_history_context_with_budget(&msgs, None, &tight_budget, &[]);
        assert!(built.compacted);
        assert!(built.compacted_count >= 2);
        assert!(built.included_count >= 1);
        let summary = built.summary_text.as_deref().unwrap();
        assert!(summary.contains("不通过"), "summary must preserve review verdict: {summary}");
        assert!(summary.contains("D:\\sample-project\\app.py"), "summary must preserve abs path");
        assert!(summary.contains(hash), "summary must preserve evidence hash");
        assert!(summary.contains("待办") || summary.contains("仍未验证"), "summary must preserve todos");
        assert!(summary.contains("AUTH_REQUIRED"), "summary must preserve blockers");
        assert!(built.missing_critical_items.is_empty(), "healthy compaction should have no missing items: {:?}", built.missing_critical_items);
        assert!(built.history_block.contains("最新一轮执行输出详情"), "newest message kept raw");

        // Verify post-compaction audit catches missing conclusion as a bug (non-silent)
        let older_refs: Vec<&ChatMessage> = vec![&msgs[0], &msgs[1]];
        let broken_summary = "[较早历史自动压缩摘要]\n- 无关内容";
        let missing = verify_compacted_summary(&older_refs, broken_summary, &[]);
        assert!(!missing.is_empty(), "audit must report missing review conclusion");
    }

    #[test]
    fn review_verdict_file_write_read_missing_and_incomplete() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("harness_verdict_test_{nanos}"));
        let path = dir.join("verdict.json");

        // 1. Missing file when prior review exists -> explicit "未明确" handoff
        let st_missing = read_review_verdict_file(&path);
        assert!(matches!(st_missing, VerdictFileStatus::Missing(_)));
        let block_missing = format_verdict_handoff_block(&st_missing, &path, true);
        assert!(block_missing.contains("结论：未明确"));
        assert!(block_missing.contains("切勿自行猜测"));
        assert!(format_verdict_handoff_block(&st_missing, &path, false).is_empty());

        // 2. Write valid verdict and read back
        let rec = ReviewVerdictRecord {
            task_id: "T035".to_string(),
            session_id: "s-1".to_string(),
            step_index: 4,
            verdict: "不通过".to_string(),
            reviewer_agent: "GPT".to_string(),
            reviewed_at: "2026-11-26 17:08:56".to_string(),
            raw_conclusion_line: "T035 的 GPT 独立审查结论：C，不通过，暂不具备正式自动运行的验收条件。".to_string(),
            reason: "补充边界检查发现误发和虚报成功问题，且未完成真实登录验收。".to_string(),
        };
        write_review_verdict_file(&path, &rec).unwrap();
        let st_ok = read_review_verdict_file(&path);
        assert_eq!(st_ok, VerdictFileStatus::Valid(rec.clone()));
        let block_ok = format_verdict_handoff_block(&st_ok, &path, true);
        assert!(block_ok.contains("结论：不通过"));
        assert!(block_ok.contains("审查 agent：GPT"));
        assert!(block_ok.contains("C，不通过"));

        // 3. Incomplete file (empty reason) -> explicit "未明确"
        let mut bad = rec;
        bad.reason = "   ".to_string();
        write_review_verdict_file(&path, &bad).unwrap();
        let st_bad = read_review_verdict_file(&path);
        assert!(matches!(st_bad, VerdictFileStatus::Incomplete { .. }));
        let block_bad = format_verdict_handoff_block(&st_bad, &path, true);
        assert!(block_bad.contains("结论：未明确"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delta_context_only_includes_newer_messages() {
        let msgs = vec![
            mk_msg("m-1", ChatSender::Me, "写个 add 函数", false),
            mk_msg("m-2", ChatSender::Gemini, "fn add(a: i32, b: i32) -> i32 { a + b }", false),
            mk_msg("m-3", ChatSender::Me, "GPT 看看", false),
            mk_msg("m-4", ChatSender::Gpt, "没问题，注意溢出", false),
            mk_msg("m-5", ChatSender::Me, "Gemini 改成 checked_add", false),
        ];

        let delta = build_delta_history_context(&msgs, "m-2", Some("m-5")).unwrap();
        assert_eq!(delta.included_count, 2);
        assert!(!delta.history_block.contains("写个 add 函数"));
        assert!(delta.history_block.contains("GPT 看看"));
        assert!(delta.history_block.contains("注意溢出"));
        assert!(!delta.history_block.contains("checked_add"));
    }

    #[test]
    fn base64_roundtrip() {
        let sample = b"Hello Harness v4 \x00\xff\x7f!";
        let encoded = encode_base64(sample);
        let decoded = decode_base64(&encoded).unwrap();
        assert_eq!(decoded, sample);
    }

    #[test]
    fn text_file_attachment_inlines_when_under_100kb() {
        let tmp = std::env::temp_dir().join("harness_ctx_inline_test.txt");
        fs::write(&tmp, "line1\nsecret_token_42").unwrap();
        let att = Attachment {
            id: "a1".into(),
            file_name: "notes.txt".into(),
            file_path: tmp.display().to_string(),
            mime_type: "text/plain".into(),
            size_bytes: 21,
            is_image: false,
            source_paths: Vec::new(),
        };
        let bundle = build_current_attachments_bundle(&[att], AgentKind::Gemini);
        assert!(bundle.prompt_text.contains("notes.txt"));
        assert!(bundle.prompt_text.contains("secret_token_42"));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn extract_reply_attachments_deduplicates_copies_and_skips_missing_and_http() {
        let tmp_dir = std::env::temp_dir().join("harness_reply_att_unit");
        let _ = fs::create_dir_all(&tmp_dir);
        let img_path = tmp_dir.join("bird_test.png");
        let doc_path = tmp_dir.join("report_test.txt");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake").unwrap();
        fs::write(&doc_path, b"hello report").unwrap();

        let img_fwd = img_path.display().to_string().replace('\\', "/");
        let reply = format!(
            "生成好了：\n![小鸟](file:///{img_fwd})\n原路径：`{}`\n文档：{}\n不存在：C:\\no_such_dir_xyz\\ghost.png\n外链：![web](https://example.com/a.png)\n",
            img_path.display(),
            doc_path.display()
        );

        let mut seq = 0u32;
        let session_id = "unit_reply_att_sess";
        let atts = extract_reply_attachments(session_id, &reply, || {
            seq += 1;
            format!("att-u-{seq}")
        });

        assert_eq!(atts.len(), 2, "should deduplicate image and include text file, skipping ghost & https");
        assert!(atts[0].is_image);
        assert_eq!(atts[0].file_name, "bird_test.png");
        assert!(Path::new(&atts[0].file_path).is_file());
        assert!(atts[0].file_path.contains(session_id));
        assert!(!atts[1].is_image);
        assert_eq!(atts[1].file_name, "report_test.txt");

        let _ = fs::remove_dir_all(&tmp_dir);
        let _ = fs::remove_dir_all(config::session_attachments_dir(session_id));
    }

    #[test]
    fn extract_images_from_process_events_and_snapshot_skips_old_and_excluded() {
        use crate::models::{ProcessEventKind, ProcessEventStatus};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let proj_dir = std::env::temp_dir().join(format!("harness_img_snap_{nanos}"));
        let sub_dir = proj_dir.join("out");
        let _ = fs::create_dir_all(&sub_dir);

        // Pre-existing old image & user input image before step starts
        let old_img = proj_dir.join("old_existing.png");
        let input_img = proj_dir.join("user_upload.png");
        fs::write(&old_img, b"\x89PNG\r\n\x1a\nold").unwrap();
        fs::write(&input_img, b"\x89PNG\r\n\x1a\ninput").unwrap();

        let before = capture_image_snapshot(&workdir_snapshot_roots(&proj_dir, true));

        // During step: a new image appears in subdirectory & another is mentioned only in process event
        let new_sub_img = sub_dir.join("kitten.png");
        let scratch = proj_dir.join(".work").join("run");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("screen.png"), b"screen").unwrap();
        fs::write(&new_sub_img, b"\x89PNG\r\n\x1a\nkitten_bytes").unwrap();
        let ev_img = std::env::temp_dir().join(format!("harness_ev_cat_{nanos}.webp"));
        fs::write(&ev_img, b"RIFF\x00\x00\x00\x00WEBPfake").unwrap();

        let diff = diff_new_or_modified_images(&before, &workdir_snapshot_roots(&proj_dir, true));
        assert_eq!(diff.len(), 1, "only newly created image should be detected");
        assert!(diff[0].ends_with("kitten.png"));

        let events = vec![
            ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
                id: "ev-1".to_string(),
                kind: ProcessEventKind::ToolCall,
                title: "Generated image".to_string(),
                detail: Some(format!("Saved to {}", ev_img.display())),
                status: ProcessEventStatus::Done,
                duration_ms: Some(500),
                timestamp: "12:00:00".to_string(),
            },
            ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
                id: "ev-2".to_string(),
                kind: ProcessEventKind::FileOp,
                title: format!("Explored file {}", input_img.display()),
                detail: Some(input_img.display().to_string()),
                status: ProcessEventStatus::Done,
                duration_ms: Some(10),
                timestamp: "12:00:01".to_string(),
            },
        ];

        // Reply text intentionally contains NO file path at all
        let reply = "已生成一张小猫图片，已显示在当前对话。";
        let mut seq = 0u32;
        let session_id = format!("unit_img_snap_sess_{nanos}");
        let atts = extract_reply_attachments_with_sources(
            &session_id,
            reply,
            &events,
            &diff,
            &proj_dir,
            &[input_img.clone()],
            || {
                seq += 1;
                format!("att-s-{seq}")
            },
        );

        let names: Vec<&str> = atts.iter().map(|a| a.file_name.as_str()).collect();
        assert_eq!(atts.len(), 2, "expected ev_img and kitten.png, got {names:?}");
        assert!(atts.iter().all(|a| a.is_image));
        assert!(!names.contains(&"old_existing.png"), "old image must not be attached");
        assert!(!names.contains(&"user_upload.png"), "user input image must not be re-attached");
        assert!(names.contains(&"kitten.png"));

        let _ = fs::remove_dir_all(&proj_dir);
        let _ = fs::remove_file(&ev_img);
        let _ = fs::remove_dir_all(config::session_attachments_dir(&session_id));
    }
}
