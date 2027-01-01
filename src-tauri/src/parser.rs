use crate::models::{
    AgentKind, DispatchTask, EffortLevel, ExecutionMode, ReturnFilesSpec, TaskStep,
};
use crate::router;

#[cfg(test)]
mod overhaul_tests {
    use super::*;
    use crate::models::MessageSendMode;

    #[test]
    fn dispatch_preserves_named_efforts_in_both_step_formats() {
        for (raw, expected) in [("low", "low"), ("MeDiUm", "medium"), ("HIGH", "high"), ("XhIgH", "xhigh"), ("max", "max"), ("ultra", "ultra"), ("低", "low"), ("中", "medium"), ("高", "high")] {
            for line in [
                format!("1. GPT：检查，模型：gpt-6.3-astra，推理强度：{raw}"),
                format!("步骤 1：agent GPT；做什么：检查；模型：gpt-6.3-astra；推理强度：{raw}"),
            ] {
                let body = format!("任务编号：T107\n任务：检查\n步骤：\n{line}");
                let task = parse_dispatch_body(&body, Some("T107"), None, "test").unwrap();
                let step = &task.steps[0];
                assert_eq!(step.effort.as_cli_str(), expected);
                assert_eq!(step.explicit_effort.as_deref(), Some(expected), "{line}");
                assert_eq!(step.effective_effort.as_deref(), Some(expected), "{line}");
                let saved = serde_json::to_string(step).unwrap();
                assert_eq!(serde_json::from_str::<TaskStep>(&saved).unwrap(), *step);
            }
        }
    }

    #[test]
    fn dispatch_preflight_rejects_silent_downgrades_and_bad_paths() {
        assert!(parse_dispatch_subject("[HARNESS] T196 TAKEOVER DISPATCH").is_none());
        let base = "任务：检查\n步骤：\n1. GPT：检查";
        for suffix in ["\n2. Nope：检查", "\n1. GPT：重复", "，推理强度：maybe",
                       "\n准入：GPT、oops", "\n准入：", "\n执行方式：错", "\n模型：abc",
                       "\n返回文件：a.md", "\n返回文件：D:\\NUL.txt", "\n返回文件：D:\\logs\\..\\a.md", r#"
返回文件：D:\report*.md"#, "\n返回文件：D:\\a.md C:\\b.md", "\n返回文件：D:\\a.md（说明）", "\n返回文件：D:\\a.md 说明"] {
            assert!(parse_dispatch_body(&format!("{base}{suffix}"), Some("T196"), None, "m").is_err(), "{suffix}");
        }
        let ok = parse_dispatch_body(&format!("{base}，推理强度：极高\n返回文件：\nD:\\my reports\\a.md\nC:\\b.md"), Some("T196"), None, "m").unwrap();
        assert_eq!(ok.steps[0].effort, EffortLevel::XHigh);
        assert_eq!(ok.return_files, Some(ReturnFilesSpec::Explicit(vec![r"D:\my reports\a.md".into(),r"C:\b.md".into()])));
    }

    #[test]
    fn mixed_step_punctuation_cannot_hide_an_override() {
        for line in [
            "1. GPT：实现；测试，模型：custom，推理强度：max。",
            "步骤 1：agent GPT；做什么：实现；测试，模型：custom；推理强度：max",
        ] {
            let body = format!("任务：发布\n步骤：{line}");
            let task = parse_dispatch_body(&body, Some("T196"), None, "m").unwrap();
            let step = &task.steps[0];
            assert_eq!(step.instruction, "实现；测试");
            assert_eq!(step.model.as_deref(), Some("custom"));
            assert_eq!(step.explicit_effort.as_deref(), Some("max"));
            assert!(parse_dispatch_body(&body.replace("max", "invalid"), Some("T196"), None, "m").is_err());
        }
    }

    #[test]
    fn reply_subjects_and_send_modes_preserve_task_identity() {
        for subject in [
            "Re: [HARNESS] T103 DISPATCH",
            "回复：Re: [HARNESS] T103 DISPATCH",
            "Fwd: [HARNESS] T103 DISPATCH",
        ] {
            assert!(is_harness_subject(subject));
            assert_eq!(parse_dispatch_subject(subject).as_deref(), Some("T103"));
        }
        assert!(parse_dispatch_subject("Re: [HARNESS] T103 DONE").is_none());
        let body = "任务编号：T103\n任务：继续检查\n步骤：\n步骤 1：agent GPT；做什么：继续；模型：gpt-6.3-astra；推理强度：高\n";
        for (field, expected) in [
            ("", MessageSendMode::Auto),
            ("发送方式：排队", MessageSendMode::Queue),
            ("发送方式：立即执行", MessageSendMode::Immediate),
        ] {
            let task = parse_dispatch_body(
                &format!("{body}{field}"),
                Some("T103"),
                None,
                "new-message-id",
            )
            .unwrap();
            assert_eq!(task.send_mode, expected);
            assert!(task.takeover.is_none());
        }
        assert!(
            parse_dispatch_body(&format!("{body}发送方式：未知"), Some("T103"), None, "id")
                .is_err()
        );
        assert!(parse_dispatch_body(body, Some("T999"), None, "id").is_err());
    }

    #[test]
    fn explicit_email_takeover_is_distinct_and_defaults_are_preserved() {
        let body = "任务编号：T103\n操作：接手\n接手步骤：1\n任务：继续，不放弃已有成果";
        let task = parse_dispatch_body(body, Some("T103"), None, "takeover-id").unwrap();
        assert!(task.steps.is_empty());
        let request = task.takeover.unwrap();
        assert_eq!(request.step_index, 1);
        assert!(request.agent.is_none() && request.model.is_none() && request.effort.is_none());
        let explicit = format!("{body}\n接手Agent：GPT\n模型：gpt-6.3-astra\n推理强度：ultra");
        let task = parse_dispatch_body(&explicit, Some("T103"), None, "id").unwrap();
        let request = task.takeover.unwrap();
        assert_eq!(request.agent, Some(AgentKind::Gpt));
        assert_eq!(request.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(request.effort.as_deref(), Some("ultra"));
        for invalid in [
            body.replace("操作：接手\n", ""),
            body.replace("接手步骤：1", "接手步骤：0"),
            body.replace("接手步骤：1", ""),
        ] {
            assert!(parse_dispatch_body(&invalid, Some("T103"), None, "id").is_err());
        }
    }
}

/// Parse subject of the form `[HARNESS] <任务编号> DISPATCH`.
/// Returns `Some(task_id)` only if subject starts with `[HARNESS]` and ends with `DISPATCH`.
pub fn parse_dispatch_subject(subject: &str) -> Option<String> {
    let trimmed = normalize_reply_subject(subject);
    if !trimmed.starts_with("[HARNESS]") {
        return None;
    }
    let rest = trimmed["[HARNESS]".len()..].trim();
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() != 2 {
        return None;
    }
    if tokens.last()?.eq_ignore_ascii_case("DISPATCH") {
        let task_id = tokens[..tokens.len() - 1].join(" ").trim().to_string();
        if task_id.is_empty() {
            return None;
        }
        return Some(task_id);
    }
    None
}

/// Check if an email subject starts with `[HARNESS]` (ignoring leading whitespace).
pub fn is_harness_subject(subject: &str) -> bool {
    normalize_reply_subject(subject).starts_with("[HARNESS]")
}

pub(crate) fn normalize_reply_subject(mut subject: &str) -> &str {
    loop {
        subject = subject.trim();
        let Some((prefix, rest)) = subject.split_once([':', '：']) else { return subject; };
        if ["re", "fw", "fwd", "回复", "答复", "转发"].iter().any(|p| prefix.eq_ignore_ascii_case(p)) {
            subject = rest;
        } else {
            return subject;
        }
    }
}

pub(crate) fn split_key_value<'a>(line: &'a str) -> Option<(&'a str, &'a str)> {
    let trimmed = line.trim();
    // Match known top-level field names followed by `：` or `:`
    // Note: longer prefixes like `返回文件` MUST come before `返回` and `任务编号` before `任务`.
    const FIELDS: &[&str] = &[
        "任务编号",
        "任务",
        "项目",
        "会话",
        "准入",
        "执行方式",
        "步骤",
        "要求",
        "返回文件",
        "返回",
        "检查点",
        "发送方式",
        "操作",
        "接手步骤",
        "接手Agent",
        "模型",
        "推理强度",
    ];
    for field in FIELDS {
        if let Some(rest) = trimmed.strip_prefix(field) {
            let rest_trimmed = rest.trim_start();
            if let Some(val) = rest_trimmed.strip_prefix('：') {
                return Some((field, val.trim()));
            }
            if let Some(val) = rest_trimmed.strip_prefix(':') {
                return Some((field, val.trim()));
            }
        }
    }
    None
}

pub(crate) fn parse_execution_mode(raw: &str) -> Result<ExecutionMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "并发" | "并行" | "parallel" => Ok(ExecutionMode::Parallel),
        "串行" | "顺序" | "serial" => Ok(ExecutionMode::Serial),
        _ => Err("DISPATCH 校验失败：执行方式应为串行或并发".into()),
    }
}

pub(crate) enum ParsedStepAgent {
    Explicit(AgentKind),
    Auto,
}

struct RawParsedStep {
    index: usize,
    agent_spec: ParsedStepAgent,
    instruction: String,
    model: Option<String>,
    effort: Option<String>,
}

pub(crate) fn parse_agent_spec(raw: &str) -> Option<ParsedStepAgent> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "gemini" | "agy" => Some(ParsedStepAgent::Explicit(AgentKind::Gemini)),
        "gpt" | "codex" => Some(ParsedStepAgent::Explicit(AgentKind::Gpt)),
        "deepseek" | "claude" => Some(ParsedStepAgent::Explicit(AgentKind::DeepSeek)),
        "自动" | "auto" => Some(ParsedStepAgent::Auto),
        _ => None,
    }
}

pub(crate) fn parse_effort(raw: &str) -> Option<String> {
    let normalized = raw.trim().trim_end_matches(['。', '.']).to_ascii_lowercase();
    Some(match normalized.as_str() {
        "低" => "low",
        "中" | "中等" => "medium",
        "高" => "high",
        "极高" => "xhigh",
        "最大" | "最高" => "max",
        "超高" => "ultra",
        word if crate::models::PROTOCOL_EFFORTS.contains(&word) => word,
        _ => return None,
    }.to_owned())
}

pub(crate) fn step_index(raw: &str) -> Option<usize> {
    let digit = |word: &str| match word {
        "一" => Some(1), "二" | "两" => Some(2), "三" => Some(3), "四" => Some(4),
        "五" => Some(5), "六" => Some(6), "七" => Some(7), "八" => Some(8), "九" => Some(9),
        _ => None,
    };
    if let Some((tens, ones)) = raw.split_once('十') {
        let tens = if tens.is_empty() { 1 } else { digit(tens)? };
        let ones = if ones.is_empty() { 0 } else { digit(ones)? };
        return Some(10 * tens + ones);
    }
    if raw.is_ascii() { return raw.parse().ok(); }
    digit(raw).or_else(|| raw.chars().map(|c| match c {
        '０'..='９' => char::from_digit(c as u32 - '０' as u32, 10).unwrap(),
        _ => c,
    }).collect::<String>().parse().ok())
}

fn strip_step_bullet(line: &str) -> &str {
    let mut s = line.trim();
    // Strip optional leading markdown list bullet or bold wrapper (`- `, `* `, `• `, `**`)
    for bullet in ["- ", "* ", "• ", "· "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            s = rest.trim_start();
            break;
        }
    }
    s.trim_start_matches('*').trim_start()
}

pub(crate) fn strip_step_number_prefix(line: &str) -> Option<(usize, &str)> {
    let mut s = strip_step_bullet(line).trim_start_matches(['(', '（']).trim_start();

    // Strip optional Chinese/English step prefix: `步骤`, `第`, `Step` / `step`
    let mut had_word_prefix = false;
    if let Some(rest) = s.strip_prefix("步骤") {
        s = rest.trim_start();
        had_word_prefix = true;
    } else if let Some(rest) = s.strip_prefix("第") {
        s = rest.trim_start();
        had_word_prefix = true;
    } else if s
        .get(..4)
        .map(|p| p.eq_ignore_ascii_case("step"))
        .unwrap_or(false)
    {
        let after = &s[4..];
        if after
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c.is_ascii_digit())
            .unwrap_or(false)
        {
            s = after.trim_start();
            had_word_prefix = true;
        }
    }

    let digit_len = s.chars().take_while(|c| c.is_ascii_digit() || ('０'..='９').contains(c)
        || "一二三四五六七八九十两".contains(*c)).map(char::len_utf8).sum::<usize>();
    if digit_len == 0 {
        return None;
    }
    let index = step_index(&s[..digit_len])?;
    if (line.trim_start().starts_with('第') || !had_word_prefix && "一二三四五六七八九十两".contains(s.chars().next()?))
        && !s[digit_len..].starts_with([' ', '\t', '步', '.', '．', '、', ')', '）', ':', '：']) {
        return None;
    }
    let mut rest = s[digit_len..].trim_start();
    rest = rest.trim_start_matches('*').trim_start();

    // Strip optional trailing `步` (e.g. `第 1 步：`)
    if let Some(after_bu) = rest.strip_prefix('步') {
        rest = after_bu.trim_start().trim_start_matches('*').trim_start();
    }

    // Strip separator after step number (`.`, `、`, `)`, `）`, `:`, `：`)
    for sep in ['.', '．', '、', ')', '）', ':', '：'] {
        if let Some(stripped) = rest.strip_prefix(sep) {
            rest = stripped.trim_start();
            break;
        }
    }

    if rest.is_empty() {
        return None;
    }
    Some((index, rest))
}

fn parse_agent_token_flexible(raw: &str) -> Option<ParsedStepAgent> {
    let trimmed = raw.trim().trim_matches('*').trim();
    if let Some(spec) = parse_agent_spec(trimmed) {
        return Some(spec);
    }
    // Support `agent Gemini`, `Agent: Gemini`, `agent：GPT`, `执行方：Gemini`
    if trimmed
        .get(..5)
        .map(|p| p.eq_ignore_ascii_case("agent"))
        .unwrap_or(false)
    {
        let rest = trimmed[5..].trim_start();
        let after_sep = rest
            .strip_prefix('：')
            .or_else(|| rest.strip_prefix(':'))
            .unwrap_or(rest)
            .trim();
        if let Some(spec) = parse_agent_spec(after_sep) {
            return Some(spec);
        }
    }
    for label in ["执行方", "成员", "角色"] {
        if let Some(val) = strip_label(trimmed, label) {
            if let Some(spec) = parse_agent_spec(val) {
                return Some(spec);
            }
        }
    }
    None
}

fn strip_instruction_label<'a>(text: &'a str) -> Option<&'a str> {
    for label in ["做什么", "指令", "内容", "任务", "说明"] {
        if let Some(v) = strip_label(text, label) {
            return Some(v);
        }
    }
    None
}

// Byte ranges let us keep the original separators, spelling and line breaks.
fn quote_ranges(text: &str) -> (Vec<std::ops::Range<usize>>, bool) {
    let mut spans = Vec::new();
    let mut open = None;
    let mut escaped = false;
    for (i, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if matches!(ch, '\'' | '’')
            && text[..i].ends_with(|c: char| c.is_ascii_alphanumeric())
            && text[i + ch.len_utf8()..].starts_with(|c: char| c.is_ascii_alphanumeric())
        {
            continue;
        }
        if let Some((start, end)) = open {
            if ch == end {
                spans.push(start..i + ch.len_utf8());
                open = None;
            }
            continue;
        }
        let end = match ch {
            '“' => '”',
            '‘' => '’',
            '「' => '」',
            '『' => '』',
            '《' => '》',
            '"' | '\'' | '＂' | '＇' | '`' => ch,
            _ => continue,
        };
        open = Some((i, end));
    }
    (spans, open.is_some())
}

fn logical_lines(body: &str) -> impl Iterator<Item = &str> {
    let mut spans = quote_ranges(body).0.into_iter().peekable();
    let mut start = 0;
    body.match_indices('\n').map(|(pos, _)| pos).chain(std::iter::once(body.len())).filter_map(move |pos| {
        while spans.peek().is_some_and(|q| q.end <= pos) {
            spans.next();
        }
        if spans.peek().is_some_and(|q| q.start < pos) {
            return None;
        }
        let line = &body[start..pos];
        start = pos + 1;
        Some(line.trim())
    })
}

// Only split at actual metadata boundaries. Punctuation inside the work stays verbatim.
fn step_segments(text: &str) -> Vec<&str> {
    let mut quotes = quote_ranges(text).0.into_iter().peekable();
    let mut parts = Vec::new();
    let mut start = 0;
    let option = |s: &str| strip_label(s, "模型").is_some() || strip_label(s, "推理强度").is_some();
    for (pos, sep) in text.match_indices(|c: char| c.is_whitespace() || "；;，,。．.、！？!?".contains(c)) {
        while quotes.peek().is_some_and(|q| q.end <= pos) {
            quotes.next();
        }
        if quotes.peek().is_some_and(|q| q.start <= pos) {
            continue;
        }
        let after = pos + sep.len();
        let part = text[start..pos].trim();
        if part.is_empty() {
            continue;
        }
        let delimiter = matches!(sep, "，" | "," | "；" | ";");
        if option(&text[after..])
            || (delimiter && option(part))
            || ((delimiter || strip_instruction_label(&text[after..]).is_some())
                && parse_agent_token_flexible(part).is_some())
        {
            parts.push(part);
            start = after;
        }
    }
    let last = text[start..].trim();
    if !last.is_empty() {
        parts.push(last);
    }
    parts
}

fn parse_step_line(line: &str, previous: usize) -> Option<RawParsedStep> {
    let (index, after_num) = match strip_step_number_prefix(line) {
        Some(numbered) => numbered,
        None => (previous.checked_add(1)?, strip_step_bullet(line)),
    };
    if index == 0 { return None; }

    // Format 1 (classic): `<Agent>：<instruction>，模型：...，推理强度：...`
    // Also supports `agent <Agent>：<instruction>...` and semicolon separators inside `<detail>`.
    if let Some((colon_idx, colon_len)) = after_num
        .char_indices()
        .find(|(_, c)| *c == '：' || *c == ':')
        .map(|(idx, c)| (idx, c.len_utf8()))
    {
        let prefix = after_num[..colon_idx].trim();
        if let Some(agent_spec) = parse_agent_token_flexible(prefix) {
            let detail = after_num[colon_idx + colon_len..].trim();
            let parts = step_segments(detail);

            let mut instruction_parts = Vec::new();
            let mut model: Option<String> = None;
            let mut effort: Option<String> = None;

            for part in parts {
                if let Some(m) = strip_label(part, "模型") {
                    if m.is_empty() || model.is_some() { return None; }
                    model = Some(m.to_string());
                } else if let Some(e) = strip_label(part, "推理强度") {
                    if effort.is_some() { return None; }
                    effort = Some(parse_effort(e)?);
                } else if let Some(inst) = strip_instruction_label(part) {
                    if !inst.is_empty() {
                        instruction_parts.push(inst);
                    }
                } else {
                    instruction_parts.push(part);
                }
            }

            let instruction = instruction_parts.join("").trim().to_string();
            if !instruction.is_empty() {
                return Some(RawParsedStep {
                    index,
                    agent_spec,
                    instruction,
                    model,
                    effort,
                });
            }
        }
    }

    // Format 2 (structured key-value, e.g. T012/T013):
    // `步骤 1：agent Gemini；做什么：盘点项目...；模型：gemini-4-neon；推理强度：高`
    let segments = step_segments(after_num);

    let mut agent_spec: Option<ParsedStepAgent> = None;
    let mut instruction_parts: Vec<&str> = Vec::new();
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;

    for seg in segments {
        if agent_spec.is_none() {
            if let Some(spec) = parse_agent_token_flexible(seg) {
                agent_spec = Some(spec);
                continue;
            }
        }
        if let Some(m) = strip_label(seg, "模型") {
            if m.is_empty() || model.is_some() { return None; }
            model = Some(m.to_string());
        } else if let Some(e) = strip_label(seg, "推理强度") {
            if effort.is_some() { return None; }
            effort = Some(parse_effort(e)?);
        } else if let Some(inst) = strip_instruction_label(seg) {
            if !inst.is_empty() {
                instruction_parts.push(inst);
            }
        } else {
            instruction_parts.push(seg);
        }
    }

    let agent_spec = agent_spec?;
    let instruction = instruction_parts.join("").trim().to_string();
    if instruction.is_empty() {
        return None;
    }

    Some(RawParsedStep {
        index,
        agent_spec,
        instruction,
        model,
        effort,
    })
}

/// Best-effort extraction of `会话：` field from a raw DISPATCH body, used to route visible error notices
/// into the target session even when full step parsing fails.
pub fn extract_session_name_hint(body: &str) -> Option<String> {
    for raw_line in logical_lines(body) {
        if let Some((field, value)) = split_key_value(raw_line) {
            if field == "会话" {
                let v = value.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn strip_label<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix(label)?.trim_start();
    if let Some(v) = rest.strip_prefix('：') {
        return Some(v.trim());
    }
    if let Some(v) = rest.strip_prefix(':') {
        return Some(v.trim());
    }
    None
}

pub(crate) fn parse_allowed_agents(raw: &str) -> Option<Vec<AgentKind>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed == "全部" || trimmed == "全选" || lower == "all" {
        return Some(AgentKind::all());
    }
    let mut out = Vec::new();
    for token in trimmed.split(|c: char| {
        c == '、' || c == '，' || c == ',' || c == '/' || c == '|' || c == '+' || c.is_whitespace()
    }) {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(ParsedStepAgent::Explicit(kind)) = parse_agent_spec(t) {
            if !out.contains(&kind) {
                out.push(kind);
            }
        } else {
            return None;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn invalid_path_component(part: &str) -> bool {
    if part.is_empty() || part.ends_with([' ', '.']) { return true; }
    let name = part.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || matches!(name.as_bytes(), [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9'])
}

// Keep spaces inside absolute paths. Never split a report assignment on whitespace.
pub(crate) fn checked_return_files(raw: &str) -> Result<Option<ReturnFilesSpec>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "无" || raw.eq_ignore_ascii_case("none") { return Ok(None); }
    if raw == "审查所需" || matches!(raw.to_ascii_lowercase().as_str(), "review" | "review_needed") {
        return Ok(Some(ReturnFilesSpec::ReviewNeeded));
    }
    let mut paths = Vec::new();
    for line in raw.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let p = line.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(line);
        let drive = p.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && p.get(1..3).is_some_and(|s| matches!(s, ":\\" | ":/"));
        let unc = p.starts_with(r"\\") && p[2..].split('\\').count() >= 3;
        let body = if drive { &p[3..] } else if unc { &p[2..] } else { "" };
        let filename = body.rsplit(['/', '\\']).next().unwrap_or_default();
        let trailing_note = filename.rsplit_once('.').is_some_and(|(_, ext)|
            ext.chars().any(char::is_whitespace) || ext.contains(['(', '（', '#']));
        if trailing_note || body.is_empty() || body.contains(['*', '?', '<', '>', '"', '|', ':', '：', '、', '；'])
            || body.contains(" //") || body.contains(" #") || body.contains(" -- ")
            || body.contains(r"\\") || body.chars().any(char::is_control)
            || body.split(['/', '\\']).any(invalid_path_component)
        {
            return Err(format!("DISPATCH 校验失败：返回文件须一行一个绝对文件路径，不能带说明或通配符（{line}）"));
        }
        if !paths.iter().any(|v: &String| v.eq_ignore_ascii_case(p)) { paths.push(p.to_owned()); }
    }
    Ok(Some(ReturnFilesSpec::Explicit(paths)))
}

// A line break immediately after an empty label does not end its value.
// Keep quote ranges intact and number these same fragments for the model.
pub(crate) fn mail_fragments(body: &str) -> Vec<String> {
    let mut lines = Vec::<String>::new();
    let mut waiting = false;
    for line in logical_lines(body).filter(|s| !s.is_empty()) {
        let pair = split_key_value(line);
        if waiting && pair.is_none() && strip_step_number_prefix(line).is_none() {
            lines.last_mut().unwrap().push_str(line);
            waiting = false;
            continue;
        }
        let value = pair.map_or(line, |(_, value)| value);
        let step = strip_step_number_prefix(value).map_or(value, |(_, rest)| rest);
        waiting = (value.is_empty() && !matches!(pair, Some(("步骤" | "返回文件", _))))
            || step.split_once(['：', ':']).is_some_and(|(name, rest)| {
                rest.trim().is_empty() && parse_agent_token_flexible(name).is_some()
            });
        lines.push(line.to_owned());
    }
    lines
}


#[derive(Debug, Clone)]
pub(crate) struct ExplicitFields {
    pub lines: Vec<String>,
    pub closed_control: bool,
    pub balanced: bool,
}

pub(crate) fn extract_explicit_fields(subject: &str, body: &str) -> ExplicitFields {
    let lines = mail_fragments(body);
    let balanced = !quote_ranges(body).1;
    let id = parse_dispatch_subject(subject);
    let closed_control = balanced && id.as_ref().is_some_and(|id| subject == format!("[HARNESS] {id} DISPATCH"))
        && lines.iter().any(|line| split_key_value(line) == Some(("操作","接手")))
        && body.lines().map(str::trim).filter(|s| !s.is_empty()).all(|line| match split_key_value(line) {
            Some(("返回文件", v)) => matches!(v.to_ascii_lowercase().as_str(),"无"|"none"|"审查所需"|"review"|"review_needed"),
            Some(("任务编号",v)) => Some(v) == id.as_deref(),
            Some(("接手步骤"|"操作"|"接手Agent"|"推理强度"|"发送方式"|"执行方式"|"准入",v)) => !v.is_empty(),
            _ => false,
        });
    ExplicitFields { lines, balanced, closed_control }
}

pub(crate) fn explicit_step(line:&str)->Option<TaskStep>{
    parse_step_line(line,0).map(|raw|resolve_step(raw,"",None))
}

fn resolve_step(raw:RawParsedStep,desc_ctx:&str,allowed:Option<&[AgentKind]>)->TaskStep{
let explicit = match raw.agent_spec {
    ParsedStepAgent::Explicit(kind) => Some(kind),
    ParsedStepAgent::Auto => None,
};
let decision = router::route_dispatch_with_allowed(
    explicit,
    &raw.instruction,
    desc_ctx,
    raw.model.as_deref(),
    raw.effort.as_deref(),
    allowed,
);
TaskStep {
    role: None,
    index: raw.index,
    agent: decision.agent,
    instruction: raw.instruction,
    model: decision.model,
    effort: raw.effort.as_deref().map(EffortLevel::from_protocol).unwrap_or(EffortLevel::Medium),
    effective_effort: decision.effective_effort,
    auto_routed: decision.auto_routed,
    explicit_model: raw.model.as_deref().and_then(router::dispatch_model).map(str::to_owned),
    explicit_effort: raw.effort,
}
}

fn push_step(steps: &mut Vec<RawParsedStep>, line: &str) -> Result<(), String> {
    let step = parse_step_line(line, steps.last().map_or(0, |step| step.index))
        .ok_or_else(|| format!("DISPATCH 校验失败：步骤格式、Agent 或推理强度有误（{line}）"))?;
    if steps.last().is_some_and(|prev| prev.index >= step.index) {
        return Err("DISPATCH 校验失败：步骤编号必须为递增正整数，不能重复".into());
    }
    steps.push(step);
    Ok(())
}

pub(crate) fn record_only(value: &str) -> bool {
    value.split(['\n', '，', '。', '；', ',', ';']).any(|part| {
        matches!(part.trim(), "仅记录" | "只记录" | "仅供查阅" | "无需执行" | "不必执行")
    })
}

pub(crate) fn implicit_dispatch_goal<'a>(description: &'a str, requirements: &'a str) -> Option<&'a str> {
    let goal = if description.trim().is_empty() { requirements } else { description };
    let deferred = ["下一封补步骤", "稍后补步骤", "步骤待补", "步骤随后", "步骤稍后", "步骤另发", "步骤下一封"]
        .iter().any(|phrase| goal.contains(phrase) || requirements.contains(phrase));
    (!goal.trim().is_empty() && !deferred && !record_only(goal) && !record_only(requirements)).then_some(goal)
}

/// Parse DISPATCH email body according to the fixed section-4 format (plus v4 optional `会话` / `准入` fields).
pub fn parse_dispatch_body(
    body: &str,
    subject_task_id: Option<&str>,
    reply_to: Option<&str>,
    email_id: &str,
) -> Result<DispatchTask, String> {
    let mut task_id = subject_task_id.unwrap_or("").trim().to_string();
    let mut description = String::new();
    let mut project_name: Option<String> = None;
    let mut session_name: Option<String> = None;
    let mut allowed_agents: Option<Vec<AgentKind>> = None;
    let mut mode = ExecutionMode::Serial;
    let mut raw_steps: Vec<RawParsedStep> = Vec::new();
    let mut requirements = String::new();
    let mut expected_return = String::new();
    let mut return_files_raw = String::new();
    let mut checkpoints = String::new();
    let mut send_mode = crate::models::MessageSendMode::Auto;
    let mut takeover_step = None;
    let mut takeover_agent = None;
    let mut takeover_model = None;
    let mut takeover_effort = None;
    let mut is_takeover = false;

    let mut active_field: Option<&str> = None;
    let mut seen = std::collections::HashSet::new();

    for raw_line in logical_lines(body) {
        let line = raw_line.trim_end();
        if line.trim().is_empty() {
            continue;
        }

        if let Some((field, value)) = split_key_value(line) {
            if !seen.insert(field.to_owned()) && !matches!(field, "要求" | "检查点" | "返回文件" | "步骤") {
                return Err(format!("DISPATCH 校验失败：重复顶层字段 {field}"));
            }
            active_field = Some(field);
            match field {
                "发送方式" => send_mode = match value.trim() {
                    "立即执行" => crate::models::MessageSendMode::Immediate,
                    "排队" => crate::models::MessageSendMode::Queue,
                    _ => return Err("发送方式仅支持：立即执行 / 排队".into()),
                },
                "操作" => {
                    if value != "接手" { return Err("操作仅支持：接手；普通跟进请省略操作字段".into()); }
                    is_takeover = true;
                }
                "接手步骤" => takeover_step = Some(value.parse::<usize>().ok().filter(|&n| n > 0)
                    .ok_or("接手步骤必须是大于 0 的步骤编号")?),
                "接手Agent" => takeover_agent = Some(match value.to_ascii_lowercase().as_str() {
                    "gpt" | "codex" => AgentKind::Gpt,
                    "gemini" | "agy" => AgentKind::Gemini,
                    "deepseek" | "claude" => AgentKind::DeepSeek,
                    _ => return Err("接手Agent 无效".into()),
                }),
                "模型" if value.is_empty() => return Err("DISPATCH 校验失败：模型不能为空".into()),
                "模型" => takeover_model = Some(value.to_string()),
                "推理强度" => takeover_effort = Some(parse_effort(value).ok_or("DISPATCH 校验失败：接手推理强度无效")?),
                "任务编号" => {
                    if !value.is_empty() {
                        if subject_task_id.is_some_and(|id| id.trim() != value) {
                            return Err("主题与正文任务编号不一致".into());
                        }
                        task_id = value.to_string();
                    }
                }
                "任务" => append_text(&mut description, value),
                "项目" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        project_name = Some(v.to_string());
                    }
                }
                "会话" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        session_name = Some(v.to_string());
                    }
                }
                "准入" => allowed_agents = Some(parse_allowed_agents(value)
                    .ok_or("DISPATCH 校验失败：准入列表为空或含未知 Agent")?),
                "执行方式" => mode = parse_execution_mode(value)?,
                "步骤" => {
                    if !value.is_empty() { push_step(&mut raw_steps, value)?; }
                }
                "要求" => append_text(&mut requirements, value),
                "返回文件" => append_text(&mut return_files_raw, value),
                "返回" => append_text(&mut expected_return, value),
                "检查点" => append_text(&mut checkpoints, value),
                _ => {}
            }
            continue;
        }

        // Continuation line for the active section
        if let Some(field) = active_field {
            let trimmed = line.trim();
            match field {
                // Legacy DISPATCH tables can start directly after 执行方式.
                "执行方式" if strip_step_number_prefix(trimmed).is_some() => {
                    active_field = Some("步骤");
                    push_step(&mut raw_steps, trimmed)?;
                }
                "步骤" => push_step(&mut raw_steps, trimmed)?,
                "任务" => append_text(&mut description, trimmed),
                "要求" => append_text(&mut requirements, trimmed),
                "返回文件" => append_text(&mut return_files_raw, trimmed),
                "返回" => append_text(&mut expected_return, trimmed),
                "检查点" => append_text(&mut checkpoints, trimmed),
                _ => {}
            }
        }
    }

    let return_files = checked_return_files(&return_files_raw)?;

    // This parser is called for an explicit DISPATCH. Never turn a malformed
    // step table, a control or an empty envelope into an automatic step.
    if !is_takeover && !seen.contains("步骤") && raw_steps.is_empty() {
        if let Some(goal) = implicit_dispatch_goal(&description, &requirements) {
            raw_steps.push(RawParsedStep {
                index: 1, agent_spec: ParsedStepAgent::Auto, instruction: goal.into(),
                model: None, effort: None,
            });
        }
    }
    let is_single_step = raw_steps.len() == 1;
    let steps: Vec<TaskStep> = raw_steps
        .into_iter()
        .map(|raw| {
            resolve_step(raw, if is_single_step {&description} else {""}, allowed_agents.as_deref())
        })
        .collect();

    if task_id.is_empty() || task_id.chars().any(char::is_whitespace) {
        return Err("无法解析任务编号".to_string());
    }
    if seen.contains("返回文件") && return_files_raw.trim().is_empty() {
        return Err("DISPATCH 校验失败：返回文件为空，请填写绝对路径、审查所需或无".into());
    }
    if seen.contains("步骤") && steps.is_empty() {
        return Err("DISPATCH 校验失败：步骤字段不能为空".into());
    }
    if steps.is_empty() && !is_takeover {
        return Err(format!("任务 {task_id} 未解析到任何有效步骤"));
    }
    if !is_takeover && (takeover_step.is_some() || takeover_agent.is_some() || takeover_model.is_some() || takeover_effort.is_some()) {
        return Err("接手字段必须同时指定 操作：接手".into());
    }
    let takeover = if is_takeover {
        if !steps.is_empty() { return Err("接手邮件不应包含普通步骤，请用接手步骤指定原步骤编号".into()); }
        Some(crate::models::EmailTakeover {
            step_index: takeover_step.ok_or("接手邮件缺少 接手步骤")?,
            agent: takeover_agent, model: takeover_model.as_deref().and_then(router::dispatch_model).map(str::to_owned), effort: takeover_effort,
        })
    } else { None };

    let reply_addr = reply_to
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    let task = DispatchTask {
        task_id,
        description,
        mode,
        steps,
        requirements,
        expected_return,
        checkpoints,
        reply_to: reply_addr,
        email_id: email_id.to_string(),
        session_name,
        project_name,
        allowed_agents,
        clear_return_files: seen.contains("返回文件") && return_files.is_none(),
        return_files,
        raw_attachments: Vec::new(),
        dispatch_attachments: Vec::new(),
        dispatch_attachment_notes: Vec::new(),
        dispatch_attachment_total_count: 0,
        send_mode,
        takeover,
    };
    validate_ultra_subagent_policy(&task)?;
    Ok(task)
}

/// Detect whether free-form instruction/requirement text actively requests spawning or using
/// subagents/multi-agent workers (while allowing clauses that explicitly forbid/disable them).
pub fn requests_subagent_in_text(text: &str) -> bool {
    const SUBAGENT_TERMS: &[&str] = &[
        "子智能体",
        "子代理",
        "subagent",
        "sub-agent",
        "sub_agent",
        "multi-agent",
        "multi_agent",
        "multiagent",
        "invoke_subagent",
        "define_subagent",
        "spawn_agent",
        "spawn agent",
        "fork agent",
    ];
    const NEGATION_TERMS: &[&str] = &[
        "禁止",
        "严禁",
        "不得",
        "不要",
        "不可",
        "不能",
        "不许",
        "不应",
        "禁用",
        "关闭",
        "取消",
        "不开启",
        "不开",
        "不用",
        "不使用",
        "不派生",
        "不调用",
        "禁子智能体",
        "无子智能体",
        "禁开子智能体",
        "no subagent",
        "no sub-agent",
        "no sub_agent",
        "no multi-agent",
        "disable",
        "forbid",
        "ban ",
        "banned",
        "prohibit",
        "never ",
        "do not ",
        "don't ",
        "without ",
        "avoid ",
        "disallow",
    ];
    const POSITIVE_TERMS: &[&str] = &[
        "开启",
        "开",
        "启用",
        "使用",
        "用",
        "派生",
        "拉起",
        "拆分",
        "调用",
        "启动",
        "创建",
        "并行",
        "分工",
        "协同",
        "invoke_subagent",
        "define_subagent",
        "spawn",
        "fork",
        "enable",
        "use ",
        "launch",
        "create ",
        "run ",
        "delegate",
    ];

    for clause in text.split(['\n', '\r', '。', '；', ';', '！', '!', '？', '?', '，', ',']) {
        let trimmed = clause.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !SUBAGENT_TERMS.iter().any(|kw| lower.contains(kw)) {
            continue;
        }
        if NEGATION_TERMS.iter().any(|neg| lower.contains(neg)) {
            continue;
        }
        if POSITIVE_TERMS.iter().any(|pos| lower.contains(pos)) {
            return true;
        }
    }
    false
}

/// Validate a single step (or takeover step) against the rule:
/// `ultra` effort steps must NOT request spawning/using subagents.
pub fn validate_ultra_step_subagent_policy(
    step_index: usize,
    effective_effort: Option<&str>,
    effort: EffortLevel,
    texts: &[&str],
) -> Result<(), String> {
    let resolved = effective_effort.unwrap_or_else(|| effort.as_cli_str()).trim();
    if !resolved.eq_ignore_ascii_case("ultra") {
        return Ok(());
    }
    if texts.iter().any(|t| requests_subagent_in_text(t)) {
        return Err(format!(
            "DISPATCH 校验失败：步骤 {step_index} 为 ultra 档位，禁止开启或使用子智能体（subagent）"
        ));
    }
    Ok(())
}

/// Validate an entire DISPATCH task (all steps + email takeover) against the `ultra` no-subagent rule.
pub fn validate_ultra_subagent_policy(task: &DispatchTask) -> Result<(), String> {
    for step in &task.steps {
        validate_ultra_step_subagent_policy(
            step.index,
            step.effective_effort.as_deref(),
            step.effort,
            &[&step.instruction, &task.requirements],
        )?;
    }
    if let Some(takeover) = &task.takeover {
        if takeover
            .effort
            .as_deref()
            .is_some_and(|e| e.trim().eq_ignore_ascii_case("ultra"))
            && requests_subagent_in_text(&task.requirements)
        {
            return Err(format!(
                "DISPATCH 校验失败：接手步骤 {} 为 ultra 档位，禁止开启或使用子智能体（subagent）",
                takeover.step_index
            ));
        }
    }
    Ok(())
}

/// Parse optional `返回文件` field text supporting:
/// - `审查所需` -> `Some(ReturnFilesSpec::ReviewNeeded)`
/// - Path list separated by `、`, `，`, `,`, `;`, `；`, whitespace, or newlines -> `Some(ReturnFilesSpec::Explicit(...))`
/// - Empty or `无` / `none` -> `None`
pub fn parse_return_files_spec(raw: &str) -> Option<ReturnFilesSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "无"
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    if trimmed == "审查所需"
        || trimmed.eq_ignore_ascii_case("review")
        || trimmed.eq_ignore_ascii_case("review_needed")
    {
        return Some(ReturnFilesSpec::ReviewNeeded);
    }

    let mut paths = Vec::new();
    for line in trimmed.replace("\r\n", "\n").lines() {
        let mut l = line.trim();
        if l.is_empty() {
            continue;
        }
        // Strip leading markdown/list bullet prefixes: `- `, `* `, `• `, `1. `, `1、`
        l = strip_list_prefix(l);
        if l.is_empty() {
            continue;
        }
        for token in split_path_tokens(l) {
            let cleaned = token
                .trim()
                .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>'));
            if cleaned.is_empty() || cleaned == "无" {
                continue;
            }
            if !paths.iter().any(|p: &String| p == cleaned) {
                paths.push(cleaned.to_string());
            }
        }
    }

    if paths.is_empty() {
        None
    } else {
        Some(ReturnFilesSpec::Explicit(paths))
    }
}

fn strip_list_prefix(s: &str) -> &str {
    let trimmed = s.trim_start();
    for p in ["- ", "* ", "• ", "· "] {
        if let Some(rest) = trimmed.strip_prefix(p) {
            return rest.trim_start();
        }
    }
    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 {
        let rest = &trimmed[digit_len..];
        for sep in [". ", "、", ") ", "）"] {
            if let Some(after) = rest.strip_prefix(sep) {
                return after.trim_start();
            }
        }
    }
    trimmed
}

/// Split a single line into path tokens separated by `、`, `，`, `,`, `;`, `；`, or whitespace,
/// while preserving quoted spans (e.g. `"my dir/file.txt"`).
fn split_path_tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;

    for ch in line.chars() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            in_quote = Some(ch);
            continue;
        }
        if matches!(ch, '、' | '，' | ',' | ';' | '；') || ch.is_whitespace() {
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

fn append_text(target: &mut String, line: &str) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(trimmed);
}

pub fn format_done_subject(task_id: &str) -> String {
    format!("[HARNESS] {task_id} DONE")
}

pub fn format_done_body(
    task_id: &str,
    summary: &str,
    artifact_location: &str,
    review_conclusion: &str,
    attachments_line: &str,
    omitted_files: &[String],
    notes: &str,
) -> String {
    let att_text = if attachments_line.trim().is_empty() {
        "无"
    } else {
        attachments_line.trim()
    };
    let mut body = format!(
        "任务编号：{task_id}\n结果摘要：{summary}\n产物位置：{artifact_location}\n审查结论：{review_conclusion}\n附件：{att_text}"
    );
    if !omitted_files.is_empty() {
        body.push_str("\n其余文件（超出 20 MB 附件上限，按路径列出）：");
        for p in omitted_files {
            body.push_str(&format!("\n- {p}"));
        }
    }
    body.push_str(&format!("\n备注：{notes}"));
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_parsing() {
        assert_eq!(
            parse_dispatch_subject("[HARNESS] T001 DISPATCH"),
            Some("T001".to_string())
        );
        assert_eq!(
            parse_dispatch_subject("  [HARNESS]   T000   DISPATCH  "),
            Some("T000".to_string())
        );
        assert_eq!(parse_dispatch_subject("[HARNESS] T001 DONE"), None);
        assert_eq!(parse_dispatch_subject("普通邮件"), None);
    }

    #[test]
    fn full_dispatch_parsing() {
        let body = r#"
任务编号：  T001
任务：实现登录页组件
执行方式：  串行
步骤：
  1. Gemini：编写登录表单代码，模型：gemini-3.8-flash，推理强度：高
  2. GPT：审查代码质量，模型：gpt-6.3-astra，推理强度：中
  3. DeepSeek：补齐单元测试，推理强度：低
要求：不引入新依赖
返回：修改文件路径和摘要
检查点：10m / 20m / 30m
"#;

        let task = parse_dispatch_body(body, Some("T001"), Some("muse@example.com"), "msg-1")
            .expect("should parse dispatch body");

        assert_eq!(task.task_id, "T001");
        assert_eq!(task.description, "实现登录页组件");
        assert_eq!(task.mode, ExecutionMode::Serial);
        assert_eq!(task.steps.len(), 3);

        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(task.steps[0].instruction, "编写登录表单代码");
        assert_eq!(task.steps[0].model.as_deref(), Some("gemini-3.8-flash"));
        assert_eq!(task.steps[0].effort, EffortLevel::High);

        assert_eq!(task.steps[1].agent, AgentKind::Gpt);
        assert_eq!(task.steps[1].instruction, "审查代码质量");
        assert_eq!(task.steps[1].model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(task.steps[1].effort, EffortLevel::Medium);

        assert_eq!(task.steps[2].agent, AgentKind::DeepSeek);
        assert_eq!(task.steps[2].instruction, "补齐单元测试");
        assert!(task.steps[2].model.is_some());
        assert_eq!(task.steps[2].effort, EffortLevel::Low);
        assert!(!task.steps[2].auto_routed);

        assert_eq!(task.requirements, "不引入新依赖");
        assert_eq!(task.expected_return, "修改文件路径和摘要");
        assert_eq!(task.checkpoints, "10m / 20m / 30m");
        assert_eq!(task.reply_to, "muse@example.com");
    }

    #[test]
    fn parallel_and_ascii_punctuation() {
        let body = "任务编号: T002\n任务: 调研两个方案\n执行方式: 并发\n步骤:\n1、Gemini: 调研方案A, 模型: gemini-4, 推理强度: 高\n2. DeepSeek: 调研方案B, 模型: deepseek-chat, 推理强度: 中\n要求: 简洁\n返回: 结论\n检查点: 5m\n";
        let task = parse_dispatch_body(body, None, None, "msg-2").unwrap();
        assert_eq!(task.task_id, "T002");
        assert_eq!(task.mode, ExecutionMode::Parallel);
        assert_eq!(task.steps.len(), 2);
        assert_eq!(task.steps[1].model.as_deref(), Some("deepseek-chat"));
    }

    #[test]
    fn done_format_exact() {
        assert_eq!(format_done_subject("T001"), "[HARNESS] T001 DONE");
        let body = format_done_body(
            "T001",
            "已完成测试任务",
            "D:\\workspace",
            "PASS（GPT 已验收）",
            "无",
            &[],
            "无",
        );
        assert_eq!(
            body,
            "任务编号：T001\n结果摘要：已完成测试任务\n产物位置：D:\\workspace\n审查结论：PASS（GPT 已验收）\n附件：无\n备注：无"
        );

        let body_with_att = format_done_body(
            "T002",
            "完成",
            "D:\\proj",
            "PASS（GPT 已验收）",
            "review.zip（2.1 MB）",
            &["assets/big.bin".to_string()],
            "无",
        );
        assert!(body_with_att.contains("附件：review.zip（2.1 MB）"));
        assert!(body_with_att.contains("- assets/big.bin"));
    }

    #[test]
    fn auto_routed_steps_parsing() {
        let body = r#"
任务编号：T003
任务：实现并验收核心模块
执行方式：串行
步骤：
  1. 自动：写个冒泡排序，推理强度：中
  2. 自动：用动态规划解背包问题，推理强度：高
  3. 自动：审查这段代码有没有 bug，推理强度：中
要求：保持简洁
返回：摘要
检查点：10m
"#;
        let task = parse_dispatch_body(body, Some("T003"), None, "msg-3").unwrap();
        assert_eq!(task.steps.len(), 3);

        let (gemini_eff_unused, gemini_expected_model) =
            router::resolve_effort_and_model(AgentKind::Gemini, Some(EffortLevel::Medium));
        let _ = gemini_eff_unused;
        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(task.steps[0].model, gemini_expected_model);
        assert!(task.steps[0].auto_routed);

        // A legacy reasoning keyword must not admit a disabled executor.
        assert_eq!(task.steps[1].agent, AgentKind::Gemini);
        assert_eq!(task.steps[1].model, gemini_expected_model);
        assert_eq!(task.steps[1].explicit_effort.as_deref(), Some("high"));
        assert!(task.steps[1].auto_routed);

        assert_eq!(task.steps[2].agent, AgentKind::Gpt);
        assert!(task.steps[2].model.is_some());
        assert_eq!(task.steps[2].effective_effort.as_deref(), Some("medium"));
        assert!(task.steps[2].auto_routed);
    }

    #[test]
    fn dispatch_with_session_and_allowed_agents() {
        let body = r#"
任务编号：T004
会话：登录模块开发
准入：Gemini、GPT
任务：实现并审查登录校验
执行方式：串行
步骤：
  1. 自动：用动态规划优化校验流程
  2. GPT：审查登录逻辑
要求：简洁
返回：摘要
"#;
        let task = parse_dispatch_body(body, Some("T004"), None, "msg-4").unwrap();
        assert_eq!(task.session_name.as_deref(), Some("登录模块开发"));
        assert_eq!(
            task.allowed_agents,
            Some(vec![AgentKind::Gemini, AgentKind::Gpt])
        );
        // DeepSeek is not allowed, so step 1 falls back to allowed default Gemini
        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(task.steps[1].agent, AgentKind::Gpt);
        assert_eq!(task.return_files, None);
    }

    #[test]
    fn dispatch_return_files_parsing() {
        // 1. Explicit mixed delimiters (顿号、逗号、空格、换行)
        let body_explicit = r#"
任务编号：T010
任务：修复解析器
执行方式：串行
步骤：
  1. Gemini：修改代码
返回：摘要
返回文件：src/lib.rs、Cargo.toml, src/parser.rs src/mail.rs
  - docs/spec.md
  - "my dir/note.txt"
"#;
        assert!(parse_dispatch_body(body_explicit, Some("T010"), None, "m10").is_err());
        // Preserve the old list reader for non-DISPATCH callers.
        assert_eq!(
            parse_return_files_spec(body_explicit.split_once("返回文件：").unwrap().1),
            Some(ReturnFilesSpec::Explicit(vec![
                "src/lib.rs".to_string(),
                "Cargo.toml".to_string(),
                "src/parser.rs".to_string(),
                "src/mail.rs".to_string(),
                "docs/spec.md".to_string(),
                "my dir/note.txt".to_string(),
            ]))
        );

        // 2. ReviewNeeded (`审查所需`)
        let body_review = "任务编号：T011\n任务：实现并评审\n执行方式：串行\n步骤：\n1. Gemini：写代码\n2. GPT：检查代码\n返回文件：审查所需\n";
        let t2 = parse_dispatch_body(body_review, Some("T011"), None, "m11").unwrap();
        assert_eq!(t2.return_files, Some(ReturnFilesSpec::ReviewNeeded));

        // 3. Omitted -> None
        let body_none = "任务编号：T012\n任务：简单查询\n步骤：\n1. Gemini：回答\n";
        let t3 = parse_dispatch_body(body_none, Some("T012"), None, "m12").unwrap();
        assert_eq!(t3.return_files, None);
        assert_eq!(t3.project_name, None);
    }

    #[test]
    fn dispatch_project_field_parsing() {
        let body = "任务编号：T015\n项目：demo-project\n会话：前端重构\n任务：测试\n步骤：\n1. Gemini：检查目录\n";
        let task = parse_dispatch_body(body, Some("T015"), None, "m15").unwrap();
        assert_eq!(task.project_name.as_deref(), Some("demo-project"));
        assert_eq!(task.session_name.as_deref(), Some("前端重构"));

        let body_proj_only = "任务编号: T016\n项目: my-proj\n任务: 测试\n步骤:\n1. Gemini: 检查\n";
        let task2 = parse_dispatch_body(body_proj_only, Some("T016"), None, "m16").unwrap();
        assert_eq!(task2.project_name.as_deref(), Some("my-proj"));
        assert_eq!(task2.session_name, None);
    }

    #[test]
    fn dispatch_t013_structured_step_format_and_variants() {
        let body = r#"任务编号：T013
任务：长任务“以撒局域网联机”第 1 轮（T012 未被取走，重发）。目标：两台电脑通过局域网稳定联机玩 The Binding of Isaac: Rebirth。Codex 之前做过联机组件但没做通。先盘点项目现状（Codex 的代码 + T011 可能留下的改动），弄清联机链路通到哪一步、还缺什么；然后继续开发，优先把 host+join 同一局跑通。
项目：The.Binding.of.Isaac.Rebirth
会话：以撒联机开发
准入：Gemini、GPT
执行方式：串行
步骤：
步骤 1：agent Gemini；做什么：盘点项目现有代码并继续开发联机组件，推进到下一个可验证的状态；模型：gemini-4-neon；推理强度：高
步骤 2：agent GPT；做什么：审查步骤 1 的改动，给出审查结论（通过/不通过 + 理由）；模型：gpt-6.3-astra；推理强度：中
要求：只做任务要求的事，不额外加功能；改动要能编译/运行，不要留半截代码。
返回：现状小结 + 本轮改了什么 + 联机链路现在通到哪一步 + 还差什么。
返回文件：审查所需
检查点：15:50 / 16:20 / 16:50"#;

        let task = parse_dispatch_body(body, Some("T013"), Some("user@example.com"), "uid:1:348")
            .expect("T013 structured step format should parse");
        assert_eq!(task.task_id, "T013");
        assert_eq!(task.project_name.as_deref(), Some("The.Binding.of.Isaac.Rebirth"));
        assert_eq!(task.session_name.as_deref(), Some("以撒联机开发"));
        assert_eq!(
            task.allowed_agents,
            Some(vec![AgentKind::Gemini, AgentKind::Gpt])
        );
        assert_eq!(task.mode, ExecutionMode::Serial);
        assert_eq!(task.return_files, Some(ReturnFilesSpec::ReviewNeeded));
        assert_eq!(task.checkpoints, "15:50 / 16:20 / 16:50");
        assert_eq!(task.steps.len(), 2);

        assert_eq!(task.steps[0].index, 1);
        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(
            task.steps[0].instruction,
            "盘点项目现有代码并继续开发联机组件，推进到下一个可验证的状态"
        );
        assert_eq!(task.steps[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(task.steps[0].effort, EffortLevel::High);

        assert_eq!(task.steps[1].index, 2);
        assert_eq!(task.steps[1].agent, AgentKind::Gpt);
        assert_eq!(
            task.steps[1].instruction,
            "审查步骤 1 的改动，给出审查结论（通过/不通过 + 理由）"
        );
        assert_eq!(task.steps[1].model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(task.steps[1].effort, EffortLevel::Medium);

        // Variant forms: `第 1 步`, `Step 2`, `agent: DeepSeek`, bullet prefix
        let variant_body = r#"任务编号：T014
会话：测试变体
步骤：
- 第 1 步：agent: Gemini; 做什么: 初始化项目; 模型: gemini-4-neon; 推理强度: 低
* Step 2: DeepSeek：写总结，推理强度：中
"#;
        let t2 = parse_dispatch_body(variant_body, Some("T014"), None, "m14").unwrap();
        assert_eq!(t2.steps.len(), 2);
        assert_eq!(t2.steps[0].agent, AgentKind::Gemini);
        assert_eq!(t2.steps[0].instruction, "初始化项目");
        assert_eq!(t2.steps[0].effort, EffortLevel::Low);
        assert_eq!(t2.steps[1].agent, AgentKind::DeepSeek);
        assert_eq!(t2.steps[1].instruction, "写总结");
        assert_eq!(t2.steps[1].effort, EffortLevel::Medium);

        // Session hint helper works even when steps are missing
        assert_eq!(
            extract_session_name_hint("任务编号：T099\n会话：以撒联机开发\n步骤：\n坏格式"),
            Some("以撒联机开发".to_string())
        );
    }

    #[test]
    fn ultra_step_rejects_subagent_requests_but_allows_ban_and_non_ultra() {
        // 1. Ultra step requesting subagent in instruction -> rejected
        let err = parse_dispatch_body(
            "任务编号：T950\n步骤：\n1. GPT：开启子智能体并行分析代码，模型：gpt-6.3-astra，推理强度：ultra",
            Some("T950"),
            None,
            "m950",
        )
        .unwrap_err();
        assert!(err.contains("ultra") && err.contains("子智能体"), "got: {err}");

        // 2. Ultra step requesting subagent in requirements -> rejected
        let err = parse_dispatch_body(
            "任务编号：T951\n步骤：\n1. GPT：排查故障，模型：gpt-6.3-astra，推理强度：ultra\n要求：请 spawn subagent 分模块检查",
            Some("T951"),
            None,
            "m951",
        )
        .unwrap_err();
        assert!(err.contains("ultra") && err.contains("subagent"), "got: {err}");

        // 3. Ultra takeover requesting subagent in requirements -> rejected
        let err = parse_dispatch_body(
            "任务编号：T952\n操作：接手\n接手步骤：1\n接手Agent：GPT\n推理强度：ultra\n要求：使用 subagent 并行收尾",
            Some("T952"),
            None,
            "m952",
        )
        .unwrap_err();
        assert!(err.contains("ultra") && err.contains("子智能体"), "got: {err}");

        // 4. Ultra step explicitly forbidding subagents -> allowed
        let ok = parse_dispatch_body(
            "任务编号：T953\n步骤：\n1. GPT：排查故障，模型：gpt-6.3-astra，推理强度：ultra\n要求：ultra 步骤禁止开子智能体，禁用 subagent",
            Some("T953"),
            None,
            "m953",
        )
        .expect("explicit ban wording in ultra task must pass validation");
        assert!(ok.steps[0].is_ultra_effort());

        // 5. Non-ultra step mentioning subagent -> allowed
        let non_ultra = parse_dispatch_body(
            "任务编号：T954\n步骤：\n1. GPT：开子智能体分析，模型：gpt-6.3-astra，推理强度：high",
            Some("T954"),
            None,
            "m954",
        )
        .expect("non-ultra step should not be blocked by ultra subagent validator");
        assert!(!non_ultra.steps[0].is_ultra_effort());

        // 6. Clause-level mixed negation + positive request -> rejected
        assert!(requests_subagent_in_text("禁止用旧脚本，改用 subagent 并行跑"));
        assert!(!requests_subagent_in_text("不要使用 subagent，主线程完成"));
        assert!(!requests_subagent_in_text("落实 ultra 禁子智能体规则"));
    }
}
