use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::models::{DispatchTask, ExecutionMode, ReturnFilesSpec, StepRole, TaskStep};

struct InputFingerprint {
    path: PathBuf,
    size: u64,
    sha256: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    pub(crate) struct ReportFixture {
        dir: PathBuf,
        pub report: PathBuf,
        input: PathBuf,
        pub gate: ReportAcceptance,
    }

    impl Drop for ReportFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn fixture() -> ReportFixture {
        let dir = std::env::temp_dir().join(format!(
            "harness-report-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.docx");
        let report = dir.join("T-report-gpt.md");
        fs::write(&input, b"unchanged input").unwrap();
        let fingerprint = fingerprint(&input).unwrap();
        fs::write(&report, format!("# T-report\n\n## §1 覆盖情况\n\nC00—C01 全部登记。\n\n| C00 | 有证据 |\n| C01 | 有证据 |\n| {} | {} | {} |\n\n## §2 结论\n\n检查发现失败案例，报告已完整记录。\n\nDONE：报告已完成，输入SHA复核未变。\n", input.display(), fingerprint.size, fingerprint.sha256)).unwrap();
        let task: DispatchTask = serde_json::from_value(serde_json::json!({
            "task_id":"T-report", "description":"只读检查", "mode":"Serial",
            "steps":[{"index":1,"agent":"Gpt","instruction":"检查","model":"gpt-test","effort":"High"}],
            "requirements":format!("只读输入 {}；执行前后SHA不变；报告结构：§1 覆盖情况、§2 结论", input.display()),
            "return_files":{"Explicit":[report]}, "expected_return":"报告", "checkpoints":"", "reply_to":"", "email_id":"test"
        })).unwrap();
        let gate = ReportAcceptance::capture(&task, &task.steps[0], &dir)
            .unwrap()
            .unwrap();
        ReportFixture {
            dir,
            report,
            input,
            gate,
        }
    }

    #[test]
    fn collab_shared_goal_verifies_each_report_only_at_its_own_step() {
        let fixture = fixture();
        let report = fixture.dir.join("realdevice-fix-report.md");
        let review = fixture.dir.join("realdevice-fix-review.md");
        let goal = format!(
            "报告 {}，审查 {}，含 APK 链接。",
            report.display(),
            review.display()
        );
        let task: DispatchTask = serde_json::from_value(serde_json::json!({
            "task_id":"T-fix", "description":goal, "mode":"Collab",
            "steps":[
                {"index":1,"role":"execute","agent":"Gpt","instruction":goal,"effort":"High"},
                {"index":2,"role":"review","agent":"Gpt","instruction":goal,"effort":"Max"}
            ],
            "requirements":"", "return_files":{"Explicit":[review, report]},
            "expected_return":"报告与审查", "checkpoints":"", "reply_to":"", "email_id":"test"
        }))
        .unwrap();
        let capture = |i: usize| {
            ReportAcceptance::capture(&task, &task.steps[i], &fixture.dir)
                .unwrap()
                .unwrap()
        };
        let execute = capture(0);
        assert_eq!(execute.paths, [report.clone()]);
        assert!(execute.verify(false).is_err());
        fs::write(&report, "执行记录").unwrap();
        execute.verify(false).unwrap();
        let check = capture(1);
        assert_eq!(check.paths, [review.clone()]);
        assert!(check.verify(false).is_err());
        fs::write(&review, "审查记录").unwrap();
        check.verify(false).unwrap();
    }

    #[test]
    fn collab_labels_override_names_and_review_matches_a_filename_token() {
        let goal = "执行报告：review.md，审查报告：check.md";
        assert_eq!(collab_report_role(goal, "review.md"), StepRole::Execute);
        assert_eq!(collab_report_role(goal, "check.md"), StepRole::Review);
        assert_eq!(
            collab_report_role("", "task-REVIEW-T1.md"),
            StepRole::Review
        );
        assert_eq!(
            collab_report_role("", "review/preview.md"),
            StepRole::Execute
        );
    }

    #[test]
    fn complete_report_with_failure_word_passes() {
        let fixture = fixture();
        let report = fs::read_to_string(&fixture.report).unwrap();
        fs::write(
            &fixture.report,
            format!("{report}\n代码证据：`[[1,2],[3,4]]`\n"),
        )
        .unwrap();
        assert!(fixture.gate.verify(true).is_ok());
        assert!(fixture.gate.verify(false).is_ok());
    }

    #[test]
    fn missing_empty_and_partial_reports_fail() {
        let fixture = fixture();
        let complete = fs::read_to_string(&fixture.report).unwrap();
        for invalid in [
            String::new(),
            complete.replace("## §2 结论", "## 未完成"),
            complete.replace("| C01 | 有证据 |", ""),
            complete.replace("C00—C01 全部登记。", "### 全部3条批注"),
            complete
                .replace("C00—C01 全部登记。", "### 全部2条批注")
                .replace("| C00 | 有证据 |", "")
                .replace("| C01 | 有证据 |", ""),
            complete.replace("DONE：报告已完成", "正在清理临时文件"),
        ] {
            fs::write(&fixture.report, invalid).unwrap();
            assert!(fixture.gate.verify(true).is_err());
        }
        fs::write(
            &fixture.report,
            complete.replace("C00—C01 全部登记。", "### 全部3条批注"),
        )
        .unwrap();
        assert!(
            fixture.gate.verify(false).is_err(),
            "zero exit status must not bypass report completeness"
        );
        fs::remove_file(&fixture.report).unwrap();
        assert!(fixture.gate.verify(true).is_err());
    }

    #[test]
    fn changed_input_or_forged_fingerprint_fails() {
        let fixture = fixture();
        fs::write(&fixture.input, b"changed").unwrap();
        assert!(fixture.gate.verify(true).is_err());
        let second = self::fixture();
        let report = fs::read_to_string(&second.report)
            .unwrap()
            .replace(&second.gate.inputs[0].sha256, "bad hash");
        fs::write(&second.report, report).unwrap();
        assert!(second.gate.verify(true).is_err());
    }

    #[test]
    #[ignore = "explicit local read-only verification; requires HARNESS_REPORT_STATE and HARNESS_REPORT_TASK"]
    fn verify_existing_paused_report() {
        let path = std::env::var("HARNESS_REPORT_STATE").expect("state path required");
        let task_id = std::env::var("HARNESS_REPORT_TASK").expect("task ID required");
        let raw = fs::read_to_string(path).unwrap();
        let state: crate::config::PersistedState = serde_json::from_str(&raw).unwrap();
        let paused = state
            .tasks
            .iter()
            .find(|t| t.task_id == task_id && t.paused_state.is_some())
            .unwrap()
            .paused_state
            .as_ref()
            .unwrap();
        let gate = ReportAcceptance::capture(
            &paused.task,
            &paused.task.steps[paused.failed_step_pos],
            Path::new("."),
        )
        .unwrap()
        .unwrap();
        println!("{}", gate.verify(true).unwrap());
    }
}

fn fingerprint(path: &Path) -> Result<InputFingerprint, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("无法只读核验输入 {}：{e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut buffer = [0u8; 65536];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| format!("输入读取失败：{e}"))?;
        if count == 0 {
            break;
        }
        size += count as u64;
        digest.update(&buffer[..count]);
    }
    Ok(InputFingerprint {
        path: path.into(),
        size,
        sha256: format!("{:X}", digest.finalize()),
    })
}

/// Recovery is limited to explicitly assigned structured reports with a checkable
/// completion record. A file's existence or a successful sentence alone is insufficient.
pub struct ReportAcceptance {
    task_id: String,
    paths: Vec<PathBuf>,
    sections: Vec<String>,
    inputs: Vec<InputFingerprint>,
    require_sha: bool,
}

fn collab_report_role(goal: &str, path: &str) -> StepRole {
    let label = goal.split_once(path).map_or("", |(prefix, _)| {
        prefix.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '`'))
    });
    if ["审查", "审查报告", "评审", "评审报告", "复核", "复核报告"]
        .iter()
        .any(|s| label.ends_with(s))
    {
        return StepRole::Review;
    }
    if label.ends_with("执行报告") || label.ends_with("执行") {
        return StepRole::Execute;
    }
    let stem = Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    if stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|s| s.eq_ignore_ascii_case("review"))
        || ["审查", "评审", "复核"].iter().any(|s| stem.contains(s))
    {
        StepRole::Review
    } else {
        StepRole::Execute
    }
}

pub fn report_paths_for_step(task: &DispatchTask, step: &TaskStep) -> Vec<String> {
    let Some(ReturnFilesSpec::Explicit(files)) = &task.return_files else {
        return Vec::new();
    };
    let reports: Vec<_> = files
        .iter()
        .filter(|raw| {
            Path::new(raw)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .filter(|raw| {
            // A shared goal names both outputs. Filter before explicit matching and
            // agent-name fallback so neither can reintroduce the other role's file.
            if let (ExecutionMode::Collab, Some(role)) = (task.mode, step.role) {
                if task.description.contains(raw.as_str()) {
                    return collab_report_role(&task.description, raw) == role;
                }
                if task
                    .steps
                    .iter()
                    .all(|s| s.instruction.contains(raw.as_str()))
                {
                    return collab_report_role(&step.instruction, raw) == role;
                }
            }
            true
        })
        .collect();
    let explicit: Vec<_> = reports
        .iter()
        .filter(|raw| step.instruction.contains(raw.as_str()))
        .map(|raw| (*raw).clone())
        .collect();
    if !explicit.is_empty() {
        return explicit;
    }
    let aliases = [
        step.agent.display_name().to_lowercase(),
        step.agent.cli_name().to_lowercase(),
    ];
    reports
        .into_iter()
        .filter(|raw| {
            let name = Path::new(raw)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            task.steps.len() == 1 || aliases.iter().any(|alias| name.contains(alias))
        })
        .cloned()
        .collect()
}

fn reply_item_count(reply: &str, path: &Path, bytes: usize) -> usize {
    if reply.is_empty() {
        return 0;
    }
    let numbered =
        Regex::new(r"(?m)^[ \t]*(?:\*\*)?[(（]?(\d+)(?:[、)）][ \t]*\S|[.．](?:[ \t]+\S|[^\s\d]))")
            .unwrap();
    let count = numbered
        .captures_iter(reply)
        .map(|item| item.get(1).unwrap().as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();
    if count > 0 {
        return count;
    }
    // A short receipt for this report represents one item.
    let receipt = reply.replace('\\', "/").to_ascii_lowercase();
    let path = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let bytes = bytes.to_string();
    usize::from(
        receipt.contains(&path)
            && receipt
                .replace(',', "")
                .split(|c: char| !c.is_ascii_digit())
                .any(|n| n == bytes)
            && Regex::new(r"\b[0-9a-f]{64}\b").unwrap().is_match(&receipt),
    )
}

impl ReportAcceptance {
    pub fn capture(
        task: &DispatchTask,
        step: &TaskStep,
        workdir: &Path,
    ) -> Result<Option<Self>, String> {
        let paths: Vec<PathBuf> = report_paths_for_step(task, step)
            .into_iter()
            .map(|raw| {
                let path = PathBuf::from(raw);
                if path.is_absolute() {
                    path
                } else {
                    workdir.join(path)
                }
            })
            .collect();
        if paths.is_empty() {
            return Ok(None);
        }
        let requirements = format!("{}\n{}", task.requirements, step.instruction);
        let mut sections = Vec::new();
        for found in Regex::new(r"§\d+").unwrap().find_iter(&requirements) {
            if !sections.iter().any(|s| s == found.as_str()) {
                sections.push(found.as_str().to_string());
            }
        }
        let require_sha = requirements.to_ascii_uppercase().contains("SHA");
        let mut inputs: Vec<InputFingerprint> = Vec::new();
        if require_sha {
            for found in Regex::new(r#"[A-Za-z]:[\\/][^\r\n`"<>|]*?\.(?:docx?|pdf|xlsx?)\b"#)
                .unwrap()
                .find_iter(&requirements)
            {
                let path = PathBuf::from(found.as_str());
                if !inputs.iter().any(|i| i.path == path) {
                    inputs.push(fingerprint(&path)?);
                }
            }
        }
        Ok(Some(Self {
            task_id: task.task_id.clone(),
            paths,
            sections,
            inputs,
            require_sha,
        }))
    }

    pub fn verify(&self, recovery: bool) -> Result<String, String> {
        self.verify_with_reply(recovery, "")
    }

    pub(crate) fn verify_with_reply(&self, recovery: bool, reply: &str) -> Result<String, String> {
        if recovery && (self.sections.is_empty() || (self.require_sha && self.inputs.is_empty())) {
            return Err("缺少可核验的报告结构或输入 SHA 合同，不能以文件存在覆盖异常终态".into());
        }
        for input in &self.inputs {
            let current = fingerprint(&input.path)?;
            if current.size != input.size || current.sha256 != input.sha256 {
                return Err(format!("输入 SHA/大小发生变化：{}", input.path.display()));
            }
        }
        for path in &self.paths {
            let report = fs::read_to_string(path)
                .map_err(|e| format!("报告不存在或不可读 {}：{e}", path.display()))?;
            if report.trim().is_empty()
                || Regex::new(r"\[\[[A-Z][A-Z0-9_]*\]\]")
                    .unwrap()
                    .is_match(&report)
                || report.contains('\0')
            {
                return Err(format!("报告为空或含未完成占位符：{}", path.display()));
            }
            if recovery
                && (!report.contains(&self.task_id)
                    || !report
                        .lines()
                        .any(|line| line.contains("DONE") && line.contains("已完成")))
            {
                return Err("报告缺少匹配任务编号的明确完成记录".into());
            }
            for marker in &self.sections {
                let header = Regex::new(&format!(
                    r"(?m)^#{{1,6}}\s+{}(?:\s|[：:])[^\n]*\n",
                    regex::escape(marker)
                ))
                .unwrap();
                let heading = header
                    .find(&report)
                    .ok_or_else(|| format!("报告缺少章节 {marker}"))?;
                let tail = &report[heading.end()..];
                let content = tail.split("\n## ").next().unwrap_or("").trim();
                if content.is_empty() {
                    return Err(format!("报告章节 {marker} 未完成"));
                }
            }
            if recovery || self.require_sha || !self.sections.is_empty() {
                for input in &self.inputs {
                    let path_text = input.path.to_string_lossy();
                    if !report.lines().any(|line| {
                        line.contains(path_text.as_ref())
                            && line.to_ascii_uppercase().contains(&input.sha256)
                            && line.contains(&input.size.to_string())
                    }) {
                        return Err(format!(
                            "报告缺少输入 SHA/大小证据：{}",
                            input.path.display()
                        ));
                    }
                }
                // Declared indexed coverage must be complete, not just a finished-looking summary.
                let counted_sections =
                    Regex::new(r"(?m)^(#{2,6})\s+[^\n]*?(\d+)\s*(?:个|条|处)[^\n]*$").unwrap();
                let indexed_rows = Regex::new(r"(?m)^\|\s*([A-Z]\d{2,})\s*\|").unwrap();
                let reply_count =
                    std::cell::LazyCell::new(|| reply_item_count(reply, path, report.len()));
                for section in counted_sections.captures_iter(&report) {
                    let expected: usize = section[2].parse().map_err(|_| "报告逐条数量无效")?;
                    let tail = &report[section.get(0).unwrap().end()..];
                    let next_heading =
                        Regex::new(&format!(r"(?m)^#{{1,{}}}\s", section[1].len())).unwrap();
                    let body = &tail[..next_heading
                        .find(tail)
                        .map(|m| m.start())
                        .unwrap_or(tail.len())];
                    let rows: std::collections::HashSet<_> = indexed_rows
                        .captures_iter(body)
                        .map(|row| row[1].to_string())
                        .collect();
                    let actual = if rows.is_empty() {
                        *reply_count
                    } else {
                        rows.len()
                    };
                    if actual < expected {
                        return Err(format!("报告逐条数量不足：要求 {expected}，实际 {actual}"));
                    }
                }
                let ranges = Regex::new(r"\b([A-Z])(\d{2,})[—–-](?:[A-Z])?(\d{2,})\b").unwrap();
                for range in ranges.captures_iter(&report) {
                    let prefix = Regex::new(&format!(r"(?m)^\|\s*{}\d+\s*\|", &range[1])).unwrap();
                    if !prefix.is_match(&report) {
                        continue;
                    }
                    let start: usize = range[2].parse().map_err(|_| "报告覆盖编号无效")?;
                    let end: usize = range[3].parse().map_err(|_| "报告覆盖编号无效")?;
                    if end < start || end - start > 10000 {
                        return Err("报告覆盖范围无效".into());
                    }
                    for index in start..=end {
                        let id = format!("{}{:0width$}", &range[1], index, width = range[2].len());
                        let row =
                            Regex::new(&format!(r"(?m)^\|\s*{}\s*\|", regex::escape(&id))).unwrap();
                        if !row.is_match(&report) {
                            return Err(format!("报告声明的覆盖条目 {id} 缺失"));
                        }
                    }
                }
            }
        }
        Ok(format!(
            "产出验收通过：{} 份报告，{} 个要求章节，{} 份输入 SHA/大小一致",
            self.paths.len(),
            self.sections.len(),
            self.inputs.len()
        ))
    }
}
