//! A blank line before free text or an explicit 任务 field starts the goal.
//! Never run the goal through the legacy field/step splitter.
use super::*;
use crate::models::StepRole;
use regex::Regex;
use std::sync::LazyLock;

fn field(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once([':', '：'])?;
    let k = match k.trim() {
        "任务号" => "任务编号",
        "执行模式" => "模式",
        k @ ("模式" | "项目" | "会话" | "任务编号" | "准入" | "返回文件" | "发送方式" | "任务") => {
            k
        }
        _ => return None,
    };
    Some((k, v.trim()))
}

#[derive(Default)]
struct Header {
    fields: Vec<(String, String)>,
    files: Vec<String>,
    goal: String,
}

impl Header {
    fn read(body: &str) -> Self {
        let mut h = Self::default();
        let mut lines = body.trim().lines().peekable();
        // With a labelled goal, mail clients may insert blank paragraphs even
        // inside the file list. Keep every file row for the usual path checks.
        let labelled = lines
            .clone()
            .any(|line| matches!(field(line), Some(("任务", _))));
        let mut spaced = false;
        while let Some((key, value)) = lines.peek().and_then(|l| field(l)) {
            lines.next();
            if key == "任务" {
                h.goal = std::iter::once(value)
                    .chain(lines)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .into();
                return h;
            }
            h.fields.push((key.into(), value.into()));
            if key == "返回文件"
                && (value.is_empty()
                    || !matches!(
                        parser::checked_return_files(value),
                        Ok(None | Some(ReturnFilesSpec::ReviewNeeded))
                    ))
            {
                if !value.is_empty() {
                    h.files.push(value.into());
                }
                while let Some(line) = lines.next_if(|s| {
                    (labelled || !s.trim().is_empty()) && field(s).is_none()
                }) {
                    if !line.trim().is_empty() {
                        h.files.push(line.trim().into());
                    }
                }
            }
            if (labelled || spaced || h.value("模式").is_none())
                && lines.peek().is_some_and(|line| line.trim().is_empty())
            {
                let mut next = lines.clone();
                while next.next_if(|line| line.trim().is_empty()).is_some() {}
                if next.peek().and_then(|line| field(line)).is_some() {
                    spaced = true;
                    lines = next;
                }
            }
        }
        if lines.peek().is_some_and(|line| !line.trim().is_empty()) {
            return Self::default();
        }
        h.goal = lines.collect::<Vec<_>>().join("\n").trim().into();
        h
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn correct(&mut self, slot: &Slot, text: &str) -> Option<String> {
        let (k, v) = field(text.trim())?;
        if v.is_empty() || v.contains('\n') {
            return None;
        }
        match slot {
            Slot::File(i) if k == "返回文件" && parser::checked_return_files(v).is_ok() => {
                *self.files.get_mut(*i)? = v.into();
            }
            Slot::TaskId if k == "任务编号" => {
                self.fields.retain(|(key, _)| key != k);
                self.fields.push((k.into(), v.into()));
            }
            Slot::Field(name) if k == name => {
                self.fields.retain(|(key, _)| key != k);
                self.fields.push((k.into(), v.into()));
                if k == "返回文件" {
                    self.files.clear();
                }
            }
            _ => return None,
        }
        let mut lines = Vec::new();
        for (key, value) in &self.fields {
            if key == "返回文件" && !self.files.is_empty() {
                lines.push(format!("{key}：\n{}", self.files.join("\n")));
            } else {
                lines.push(format!("{key}：{value}"));
            }
        }
        Some(format!("{}\n\n{}", lines.join("\n"), self.goal))
    }
}

fn member(spec: &str, goal: &str, auto: bool) -> Result<TaskStep, String> {
    static MEMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([a-zA-Z]+|自动)\s*(?:\(([^()]+)\))?$").unwrap());
    let m = MEMBER
        .captures(spec.trim())
        .ok_or_else(|| format!("成员或参数格式无效：{spec}"))?;
    match parser::parse_agent_spec(&m[1]) {
        Some(ParsedStepAgent::Explicit(a)) if a.executable() => (),
        Some(ParsedStepAgent::Auto) if auto => (),
        _ => return Err(format!("无效执行成员：{}", &m[1])),
    }
    let mut model = None;
    let mut effort = None;
    if let Some(args) = m.get(2) {
        let args = args.as_str().split(',').map(str::trim).collect::<Vec<_>>();
        match args.as_slice() {
            [e] if parser::parse_effort(e).is_some() => effort = parser::parse_effort(e),
            [name] if name.contains(['-', '.', '/']) => model = Some(name.to_string()),
            [name, e] => {
                model = Some(name.to_string());
                effort = Some(parser::parse_effort(e).ok_or("推理强度无效")?);
            }
            _ => return Err("请填写模型、推理强度或二者".into()),
        }
    }
    if model
        .as_deref()
        .is_some_and(|m| !crate::runner::mobile::model_allowed(m))
    {
        return Err("模型名称无效".into());
    }
    Ok(semantic::natural(goal, Some(&m[1]), model, effort))
}

pub(super) fn mode(task: &mut DispatchTask, line: &str) -> Result<Option<u8>, String> {
    let line = line
        .replace('（', "(")
        .replace('）', ")")
        .replace('，', ",")
        .replace("->", "→");
    let (name, args) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
    let args = args.trim();
    let goal = &task.description;
    let mut rounds = None;
    let mut steps = Vec::new();
    task.mode = match name {
        "单次" => {
            steps.push(member(
                if args.is_empty() { "自动" } else { args },
                goal,
                true,
            )?);
            ExecutionMode::Serial
        }
        "协作" | "循环" => {
            let mut pair = args;
            if name == "循环" {
                let (n, rest) = args.split_once('轮').ok_or("循环须写明 3、4 或 5 轮")?;
                rounds = Some(
                    n.trim()
                        .parse()
                        .ok()
                        .filter(|n| (3..=5).contains(n))
                        .ok_or("循环须写明 3、4 或 5 轮")?,
                );
                pair = rest.trim();
            }
            let (a, b) = pair
                .split_once('→')
                .or_else(|| pair.split_once("审查"))
                .ok_or("请写执行和审查成员，例如 GPT -> Gemini")?;
            steps.push(member(
                a.trim()
                    .trim_start_matches("执行")
                    .trim_start_matches([':', '：']),
                goal,
                false,
            )?);
            steps.push(member(
                b.trim()
                    .trim_start_matches("审查")
                    .trim_start_matches([':', '：']),
                goal,
                false,
            )?);
            if rounds.is_some() {
                ExecutionMode::Loop
            } else {
                ExecutionMode::Collab
            }
        }
        "并行" => {
            let list = if args == "全部" {
                "GPT + Gemini"
            } else {
                args
            };
            for spec in list.split(['+', '、']) {
                let step = member(spec, goal, false)?;
                if steps.iter().any(|s| s.agent == step.agent) {
                    return Err("并行成员重复".into());
                }
                steps.push(step);
            }
            if steps.len() < 2 {
                return Err("并行需至少两名成员".into());
            }
            ExecutionMode::Parallel
        }
        "自定义" => {
            static STEP: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"^(?:第\s*)?([0-9]+)(?:\s*步)?(?:\s*[.:：、]\s*|\s+)(.+)$").unwrap()
            });
            for spec in args.split('→') {
                let row = STEP
                    .captures(spec.trim())
                    .ok_or("自定义须逐步写编号和成员")?;
                if row[1].parse::<usize>().ok() != Some(steps.len() + 1) {
                    return Err("自定义步号须从 1 开始连续递增".into());
                }
                steps.push(member(&row[2], goal, false)?);
            }
            ExecutionMode::Custom
        }
        _ => return Err("模式请选择单次、协作、并行、循环或自定义".into()),
    };
    for (i, step) in steps.iter_mut().enumerate() {
        step.index = i + 1;
        step.role = Some(if task.mode.paired() && i == 1 {
            StepRole::Review
        } else {
            StepRole::Execute
        });
    }
    task.steps = steps;
    parser::validate_ultra_subagent_policy(task)?;
    Ok(rounds)
}

pub(super) fn title(subject: &str) -> (Option<String>, Option<String>) {
    if crate::mail::unnumbered_dispatch(subject) {
        return (None, None);
    }
    let text = parser::normalize_reply_subject(subject);
    let text = text.strip_prefix("[HARNESS]").unwrap_or(text).trim();
    let first = text.split_whitespace().next().unwrap_or("");
    let id = parser::parse_dispatch_subject(subject).or_else(|| {
        crate::mail::candidate_ids(first)
            .find(|v| *v == first)
            .map(str::to_owned)
    });
    let mut display = text;
    if id.is_some() {
        display = text[first.len()..].trim();
        if let Some(last) = display
            .split_whitespace()
            .last()
            .filter(|s| s.eq_ignore_ascii_case("DONE") || s.eq_ignore_ascii_case("DISPATCH"))
        {
            display = display[..display.len() - last.len()].trim();
        }
    }
    (id, (!display.is_empty()).then(|| display.to_owned()))
}

pub(crate) fn has_mode_goal(body: &str) -> bool {
    let h = Header::read(body);
    h.value("模式").is_some() && !h.goal.is_empty()
}

pub(super) fn parse(m: &Source, prior: Option<&Draft>) -> Option<Draft> {
    let mut h = Header::read(&m.raw_body);
    if h.value("模式").is_none() && prior.is_none() {
        return None;
    }
    let mut source = m.clone();
    let mut chain = ids(m);
    let mut chain_key = m.email_id.clone();
    if let Some(old) = prior.filter(|d| d.pending_slot.is_some()) {
        if title(&m.subject).0.is_some_and(|id| id != old.request.task.task_id) {
            return None;
        }
        let mut header = Header::read(&old.source.raw_body);
        // A bare goal cannot replace a draft that still needs a file.
        if matches!(old.pending_slot, Some(Slot::File(_))) && h.value("返回文件").is_none() {
            return None;
        }
        if header.value("模式").is_some() {
            // A replacement keeps its own contents and Message-ID, but settles
            // the same pending draft as a one-field correction.
            chain_key.clone_from(&old.chain_key);
            chain.extend(old.request.chain_seen_ids.iter().cloned());
            if let Some(text) = old
                .pending_slot
                .as_ref()
                .and_then(|s| header.correct(s, &m.raw_body))
            {
                source = old.source.clone();
                h = Header::read(&text);
                source.raw_body = text;
                source.raw_attachments.extend(m.raw_attachments.clone());
            }
        }
    }
    let line = h.value("模式")?;
    let mut task = semantic::empty(&source);
    task.raw_attachments = source.raw_attachments.clone();
    task.description = h.goal.clone();
    let (subject_id, title) = title(&source.subject);
    let mut issues = Vec::<(Slot, String)>::new();
    let field = |k: &str| Slot::Field(k.into());
    for (i, (key, _)) in h.fields.iter().enumerate() {
        if h.fields[..i].iter().any(|(k, _)| k == key) {
            issues.push((field(key), format!("重复字段：{key}")));
        }
    }
    if parser::implicit_dispatch_goal(&h.goal, "").is_none()
        || parser::record_only(&source.raw_body)
        || source.raw_body.contains("整件无需操作")
    {
        issues.push((Slot::Retry, "缺少明确执行目标或邮件仅供存查，未执行".into()));
    }
    let body_id = h.value("任务编号");
    if body_id.is_some_and(|v| {
        v.is_empty()
            || v.chars().any(char::is_whitespace)
            || subject_id
                .as_ref()
                .is_some_and(|id| !id.eq_ignore_ascii_case(v))
    }) {
        issues.push((Slot::TaskId, "任务编号无效或与主题冲突".into()));
    }
    // Only the receiver can verify a parent batch. A number in the goal
    // is never a target, even if the subject has a reply/forward prefix.
    task.task_id = body_id
        .map(str::to_owned)
        .or(subject_id)
        .unwrap_or_else(|| source.task_id.clone());
    task.session_name = h.value("会话").map(str::to_owned);
    task.project_name = h.value("项目").map(str::to_owned);
    if let Some(v) = h.value("准入") {
        task.allowed_agents = parser::parse_allowed_agents(v);
        if task
            .allowed_agents
            .as_ref()
            .is_none_or(|a| a.iter().any(|v| !v.executable()))
        {
            issues.push((field("准入"), "准入成员无效".into()));
        }
    }
    if let Some(v) = h.value("发送方式") {
        match v {
            "立即执行" => task.send_mode = MessageSendMode::Immediate,
            "排队" => task.send_mode = MessageSendMode::Queue,
            _ => issues.push((field("发送方式"), "发送方式仅支持立即执行或排队".into())),
        }
    }
    if let Some(v) = h.value("返回文件") {
        if h.files.is_empty() {
            if v.is_empty() {
                issues.push((field("返回文件"), "请填写返回文件或无".into()));
            }
            task.return_files = parser::checked_return_files(v).ok().flatten();
            task.clear_return_files = task.return_files.is_none();
        } else {
            for (i, path) in h.files.iter().enumerate() {
                if !matches!(
                    parser::checked_return_files(path),
                    Ok(Some(ReturnFilesSpec::Explicit(_)))
                ) {
                    issues.push((
                        Slot::File(i),
                        format!(
                            "返回文件第 {} 行须为绝对文件路径，不能带说明或通配符",
                            i + 1
                        ),
                    ));
                }
            }
            task.return_files = parser::checked_return_files(&h.files.join("\n"))
                .ok()
                .flatten();
        }
    }
    let rounds = mode(&mut task, line).unwrap_or_else(|err| {
        issues.push((field("模式"), err));
        None
    });
    source.task_id = task.task_id.clone();
    source.session_name = task.session_name.clone();
    let mut d = Draft::explicit(source, task);
    d.chain_key = chain_key;
    d.request.title = title;
    d.request.max_rounds = rounds;
    d.request.chain_seen_ids = chain;
    d.files = h.files;
    d.pending_slot = issues.first().map(|(s, e)| {
        d.source.error = e.clone();
        s.clone()
    });
    d.pending_issues = issues;
    Some(d)
}
