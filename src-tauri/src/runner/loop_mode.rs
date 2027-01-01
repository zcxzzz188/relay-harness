//! Conversation loops run in the existing session slot. One durable checkpoint owns
//! the currently valid attempt, including the execution that a review is about.
use super::*;
use crate::models::ReviewOutcome;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum LoopPhase {
    Executing,
    Reviewing,
    EvaluatingVerdict,
    PausedPendingNextRound,
    PausedQuotaWait,
    PausedError,
    PausedUser,
    PausedUnclearVerdict,
    Completed,
}
use LoopPhase::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Terminal {
    Approved,
    MaxRoundsReached,
    UserStopped,
    UserEndedAfterUnclear,
    UserEndedAfterPause,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempt {
    batch_id: String,
    round: u8,
    max_rounds: u8,
    phase: LoopPhase,
    step_index: usize,
    phase_attempt_id: u32,
    reviewed_exec_attempt_id: Option<u32>,
    round_goal_revision: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Amendment {
    message_id: String,
    text: String,
    revision: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reply {
    attempt: Attempt,
    message_id: String,
    agent: AgentKind,
    reported_model: Option<String>,
    reported_effort: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Round {
    round_goal_revision: u32,
    exec_attempt_id: u32,
    review_attempt_id: u32,
    execution: Option<Reply>,
    artifacts: Vec<String>,
    review: Option<Reply>,
    decision: Option<ReviewOutcome>,
    feedback: String,
    superseded: Vec<Attempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingNext {
    from_round: u8,
    next_round: u8,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LoopState {
    max_rounds: u8,
    current_round: u8,
    goal: String,
    goal_revision: u32,
    amendments: Vec<Amendment>,
    pending_amendments: Vec<Amendment>,
    executor: TaskStep,
    reviewer: TaskStep,
    pub(crate) phase: LoopPhase,
    pending_next_round: Option<PendingNext>,
    active_attempt: Option<Attempt>,
    rounds: Vec<Round>,
    pub(crate) terminal_reason: Option<Terminal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LoopSummary {
    target: PauseTarget,
    phase: LoopPhase,
    current_round: u8,
    max_rounds: u8,
    pending: usize,
    queued: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    Pause,
    End,
    Redo,
    Resume,
    Next,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Action {
    target: PauseTarget,
    kind: Command,
}

impl Action {
    pub(super) fn redo(&self) -> bool {
        matches!(self.kind, Command::Redo)
    }
}

pub(super) fn active(r: &TaskRecord) -> bool {
    r.loop_state.as_ref().is_some_and(|l| l.phase != Completed) && r.paused_state.is_some()
}

pub(super) fn summary(r: &TaskRecord, s: &Session) -> Option<LoopSummary> {
    let l = r.loop_state.as_ref().filter(|_| active(r))?;
    let b = r.batches.last()?;
    let p = r.paused_state.as_ref()?;
    Some(LoopSummary {
        target: PauseTarget {
            batch: b.id.clone(),
            step: p.task.steps.get(p.failed_step_pos)?.index,
            revision: mobile::revision(r, s),
        },
        phase: l.phase,
        current_round: l.current_round,
        max_rounds: l.max_rounds,
        pending: l.pending_amendments.len(),
        queued: b.control.queued,
    })
}

pub(super) fn initialize(r: &mut TaskRecord, p: &mut PausedTaskState, max_rounds: u8) {
    let state = LoopState {
        max_rounds,
        current_round: 1,
        goal: p.task.description.clone(),
        goal_revision: 1,
        amendments: vec![],
        pending_amendments: vec![],
        executor: p.task.steps[0].clone(),
        reviewer: p.task.steps[1].clone(),
        phase: Executing,
        pending_next_round: None,
        active_attempt: None,
        terminal_reason: None,
        rounds: vec![Round {
            round_goal_revision: 1,
            ..Default::default()
        }],
    };
    p.task.requirements = state.input();
    r.loop_state = Some(state);
}

pub(super) fn amend(r: &mut TaskRecord, m: &mut ChatMessage) {
    let l = r.loop_state.as_mut().unwrap();
    l.goal_revision += 1;
    let mut text = m.content.clone();
    for a in &m.attachments {
        text.push_str(&format!("\n附件：{}", a.file_path));
    }
    l.pending_amendments.push(Amendment {
        message_id: m.id.clone(),
        text,
        revision: l.goal_revision,
    });
    m.task_id = Some(r.task_id.clone());
    r.updated_at = m.timestamp.clone();
}

impl LoopState {
    fn input(&self) -> String {
        let mut input = format!(
            "循环模式 · 第 {} / {} 轮",
            self.current_round, self.max_rounds
        );
        for a in &self.amendments {
            input.push_str(&format!("\n追加要求：{}", a.text));
        }
        if let Some(previous) = self.rounds.iter().rev().nth(1) {
            if previous
                .decision
                .as_ref()
                .is_some_and(|v| v.verdict != "通过")
            {
                input.push_str(&format!(
                    "\n上一轮审查意见全文，请逐项处理并核对：\n{}",
                    previous.feedback
                ));
            }
            if !previous.artifacts.is_empty() {
                input.push_str(&format!(
                    "\n上一轮产物：\n{}",
                    previous.artifacts.join("\n")
                ));
            }
        }
        input
    }

    fn arm(&mut self, batch_id: &str, p: &mut PausedTaskState) {
        let step = &p.task.steps[p.failed_step_pos];
        let round = self.rounds.last_mut().unwrap();
        let review = step.role == Some(StepRole::Review);
        let id = if review {
            self.phase = Reviewing;
            self.reviewer = step.clone();
            round.review_attempt_id += 1;
            round.review_attempt_id
        } else {
            self.phase = Executing;
            self.executor = step.clone();
            round.exec_attempt_id += 1;
            round.exec_attempt_id
        };
        let attempt = Attempt {
            batch_id: batch_id.into(),
            round: self.current_round,
            max_rounds: self.max_rounds,
            phase: self.phase,
            step_index: step.index,
            phase_attempt_id: id,
            reviewed_exec_attempt_id: review.then_some(round.exec_attempt_id),
            round_goal_revision: round.round_goal_revision,
        };
        self.active_attempt = Some(attempt.clone());
        p.loop_attempt = Some(attempt);
        p.failed_agent = step.agent;
        p.pause_reason = PauseReason::StepBoundary;
        p.failure_reason.clear();
    }

    fn accepts(&self, attempt: &Attempt) -> bool {
        let round = self.rounds.last().unwrap();
        self.active_attempt.as_ref() == Some(attempt)
            && self.phase == attempt.phase
            && self.current_round == attempt.round
            && round.round_goal_revision == attempt.round_goal_revision
            && if self.phase == Reviewing {
                attempt.reviewed_exec_attempt_id == Some(round.exec_attempt_id)
                    && round.review_attempt_id == attempt.phase_attempt_id
                    && round
                        .execution
                        .as_ref()
                        .is_some_and(|e| e.attempt.phase_attempt_id == round.exec_attempt_id)
            } else {
                self.phase == Executing && round.exec_attempt_id == attempt.phase_attempt_id
            }
    }

    fn consume(&mut self) {
        self.amendments.append(&mut self.pending_amendments);
        self.rounds.last_mut().unwrap().round_goal_revision = self.goal_revision;
    }

    fn next(&mut self, batch: &mut Batch, p: &mut PausedTaskState) {
        self.pending_next_round = None;
        self.current_round += 1;
        self.rounds.push(Round::default());
        self.consume();
        let start = p.task.steps.len();
        for template in [&self.executor, &self.reviewer] {
            let mut step = template.clone();
            step.index = p.task.steps.len() + 1;
            step.instruction.clone_from(&self.goal);
            p.task.steps.push(step);
        }
        batch.append_round(&p.task.steps[start..]);
        p.review_step_indices.push(start + 2);
        p.failed_step_pos = start;
        p.task.requirements = self.input();
        p.quota_wait = None;
        p.partial_progress_summary.clear();
        self.arm(&batch.id, p);
    }
}

pub(super) fn current(r: &TaskRecord, p: &PausedTaskState) -> bool {
    if p.task.mode != ExecutionMode::Loop {
        return true;
    }
    p.loop_attempt.as_ref().is_some_and(|a| {
        r.status == TaskStatus::Running
            && r.batches.last().is_some_and(|b| b.id == a.batch_id)
            && r.loop_state.as_ref().is_some_and(|l| l.accepts(a))
    })
}

pub(super) fn inputs(
    p: &PausedTaskState,
    lines: &[ChatMessage],
    state: &LoopState,
) -> Vec<Attachment> {
    lines
        .iter()
        .filter(|m| m.id == p.muse_msg_id || state.amendments.iter().any(|a| a.message_id == m.id))
        .flat_map(|m| m.attachments.iter().cloned())
        .collect()
}

// Replacing the reviewer invalidates only its own output. Keep all messages,
// including tool events, while removing obsolete entries from both indexes.
fn invalidate(l: &mut LoopState, p: &mut PausedTaskState, execute: bool) {
    let round = l.rounds.last_mut().unwrap();
    let last = usize::from(l.current_round) * 2;
    let start = if execute { last - 1 } else { last };
    let mut attempts = vec![];
    if let Some(a) = p.loop_attempt.take() {
        attempts.push(a);
    }
    if execute {
        if let Some(e) = round.execution.take() {
            attempts.push(e.attempt);
        }
        round.artifacts.clear();
    }
    if let Some(v) = round.review.take() {
        attempts.push(v.attempt);
    }
    round.decision = None;
    round.feedback.clear();
    for a in attempts {
        if a.step_index >= start && !round.superseded.contains(&a) {
            round.superseded.push(a);
        }
    }
    p.completed_outputs.retain(|o| o.step_index < start);
    p.failed_step_pos = start - 1;
    p.failed_agent = p.task.steps[start - 1].agent;
    l.active_attempt = None;
}

pub(super) fn mark_old(r: &TaskRecord, s: &mut Session) {
    let Some(round) = r.loop_state.as_ref().and_then(|l| l.rounds.last()) else {
        return;
    };
    for m in &mut s.messages {
        if let Some(meta) = m.turn_meta.as_mut().filter(|m| {
            m.loop_attempt
                .as_ref()
                .is_some_and(|a| round.superseded.contains(a))
        }) {
            meta.superseded = true;
        }
    }
}
pub(super) fn resume(r: &mut TaskRecord, p: &mut PausedTaskState) {
    let l = r.loop_state.as_mut().unwrap();
    let b = r.batches.last_mut().unwrap();
    if l.phase == PausedPendingNextRound {
        l.next(b, p);
        return;
    }
    let execute = p.task.steps[p.failed_step_pos].role == Some(StepRole::Execute);
    if p.loop_attempt.is_some() {
        invalidate(l, p, execute);
    }
    if execute {
        l.consume();
        p.task.requirements = l.input();
    }
    // Loop attempts have fresh CLI sessions and see no messages after the
    // original goal. Carry interrupted work explicitly, once, on this step.
    let step = &mut p.task.steps[p.failed_step_pos];
    if p.quota_wait.is_none()
        && !p.partial_progress_summary.is_empty()
        && step.instruction == l.goal
    {
        step.instruction = format!(
            "本步骤曾中断，请先核对工作区，再接着完成。已记录的操作：\n{}",
            p.partial_progress_summary.join("\n")
        );
    }
    l.arm(&b.id, p);
}

pub(super) fn paused(r: &mut TaskRecord, phase: LoopPhase) {
    if let Some(l) = &mut r.loop_state {
        l.active_attempt = None;
        l.phase = phase;
    }
}

// Before first claim there is no active attempt. A queued confirmation or
// re-review, on the other hand, must keep its original decision and buttons.
pub(super) fn queue_paused(state: Option<&mut LoopState>) {
    if let Some(l) = state.filter(|l| matches!(l.phase, Executing | Reviewing)) {
        l.phase = PausedUser;
        l.active_attempt = None;
    }
}

// Called in the reply transaction, after the message and batch index are bound.
pub(super) fn reply(r: &mut TaskRecord, s: &Session, mut p: PausedTaskState, root: &Path) {
    let l = r.loop_state.as_mut().unwrap();
    let m = s.messages.last().unwrap();
    let meta = m.turn_meta.as_ref().unwrap();
    let attempt = l.active_attempt.take().unwrap();
    let round = l.rounds.last_mut().unwrap();
    let output = p
        .completed_outputs
        .iter()
        .find(|o| o.step_index == attempt.step_index)
        .unwrap();
    let receipt = Reply {
        attempt,
        message_id: m.id.clone(),
        agent: output.agent,
        reported_model: meta.reported_model.clone(),
        reported_effort: meta.reported_effort.clone(),
    };
    p.quota_wait = None;
    p.partial_progress_summary.clear();
    if receipt.attempt.phase == Executing {
        round.execution = Some(receipt);
        round.artifacts = done_bundle::fallback_modified_files_from_events(&m.process_events, root);
        round
            .artifacts
            .extend(m.attachments.iter().map(|a| a.file_path.clone()));
        round.artifacts.extend(
            selected_review_files(&m.content, root, false)
                .into_iter()
                .map(|p| root.join(p).display().to_string()),
        );
        round.artifacts.sort();
        round.artifacts.dedup();
        let b = r.batches.last_mut().unwrap();
        l.arm(&b.id, &mut p);
        b.control.step = p.task.steps[p.failed_step_pos].index;
        r.current_step = format!("第 {} 轮执行完成，准备审查", l.current_round);
    } else {
        round.review = Some(receipt);
        round.decision = meta.review.clone();
        round.feedback.clone_from(&m.content);
        l.phase = EvaluatingVerdict;
        r.current_step = format!("第 {} 轮审查已记录", l.current_round);
    }
    r.paused_state = Some(p);
}

fn complete(r: &mut TaskRecord, s: &mut Session, reason: Terminal, p: &PausedTaskState) {
    let l = r.loop_state.as_mut().unwrap();
    let round = l.rounds.last_mut().unwrap();
    if let Some(a) = l.active_attempt.take() {
        round.superseded.push(a);
    }
    let headline = match reason {
        Terminal::Approved => "审查通过，循环完成",
        Terminal::MaxRoundsReached => "已到轮数上限，仍有未决事项",
        Terminal::UserStopped => "已停止循环",
        Terminal::UserEndedAfterUnclear => "审查结论未明确，已结束循环",
        Terminal::UserEndedAfterPause => "已结束循环",
    };
    r.current_step = format!("第 {} / {} 轮 · {headline}", l.current_round, l.max_rounds);
    let mut summary = r.current_step.clone();
    if let Some(d) = &round.decision {
        summary.push_str(&format!("\n{}", d.independence));
        if d.verdict != "通过" {
            // Only a confirmed rejection has a parsed final JSON line. Keep
            // the full original in the round and show its reason once here.
            let detail = if d.verdict == "不通过" {
                round
                    .feedback
                    .rsplit_once('\n')
                    .map_or("", |(body, _)| body.trim_end())
            } else {
                round.feedback.as_str()
            };
            summary.push_str(&format!("\n审查{}，{}", d.verdict, d.reason));
            if !detail.is_empty() {
                summary.push_str(&format!("\n{detail}"));
            }
        } else if reason == Terminal::Approved {
            summary.push_str(&format!("\n{}", d.reason));
        }
    }
    for a in &l.pending_amendments {
        summary.push_str(&format!("\n未执行的追加要求：{}", a.text));
    }
    let mut artifacts: Vec<_> = l
        .rounds
        .iter()
        .flat_map(|r| r.artifacts.iter().cloned())
        .collect();
    artifacts.sort();
    artifacts.dedup();
    if !artifacts.is_empty() {
        summary.push_str(&format!("\n产物与修改文件\n{}", artifacts.join("\n")));
    }
    let verdict = l.rounds.last().and_then(|v|v.decision.as_ref())
        .map(|d|d.verdict.clone()).unwrap_or_else(||"未明确".into());
    l.phase = Completed;
    l.terminal_reason = Some(reason);
    l.pending_next_round = None;
    r.status = TaskStatus::Completed;
    let mail_origin = mobile::origin(r, Some(&p.task)) == mobile::Origin::MailDone;
    let b = r.batches.last_mut().unwrap();
    b.control.queued = false;
    b.control.serial = false;
    b.control.generation += 1;
    b.control.clear_takeover();
    if mail_origin && r.pending_done.is_none() && b.done_message_id.is_none()
        && b.matches(&s.id, &p.task) {
        // The dispatch root was frozen at reservation. End, verdict and restart
        // all commit the same fully formed outbox entry before dropping p.
        let root = b.control.root.as_deref().unwrap_or(Path::new(""));
        let paths = match &p.task.return_files {
            Some(ReturnFilesSpec::Explicit(files)) => files.clone(),
            Some(ReturnFilesSpec::ReviewNeeded) => {
                let mut paths = review_paths(&p.completed_outputs, root, false);
                if paths.is_empty() {paths = artifacts;}
                paths
            }
            None => vec![],
        };
        let bundle = done_bundle::prepare_done_attachments(&r.task_id, &paths, root);
        let text = format!("{summary}\n\n{}", summarize_outputs_preserving_review(&p.task,&p.completed_outputs));
        let pending = execution::build_pending(p,root,&s.title,b.mail_title.as_deref(),
            text,p.notes.clone(),bundle,false,Some(&verdict));
        Batch::delivery(r,&pending,"sending");
        r.pending_done = Some(pending);
    }
    r.paused_state = None;
    Batch::finish(r, "completed");
    execution::notice(s, &r.task_id, summary);
    r.updated_at = s.updated_at.clone();
}

// The same priority order applies after a crash. An unclear final review still
// owns the existing review step, even when there are unconsumed amendments.
pub(super) fn evaluate(r: &mut TaskRecord, s: &mut Session, restarting: bool) {
    let Some(l) = r
        .loop_state
        .as_mut()
        .filter(|l| l.phase == EvaluatingVerdict)
    else {
        return;
    };
    let mut p = r.paused_state.take().unwrap();
    let round = l.rounds.last().unwrap();
    let decision = round.decision.as_ref().filter(|_| {
        round.review.as_ref().is_some_and(|v| {
            v.attempt.phase == Reviewing
                && r.batches.last().is_some_and(|b| b.id == v.attempt.batch_id)
                && v.attempt.step_index == usize::from(l.current_round) * 2
                && v.attempt.phase_attempt_id == round.review_attempt_id
                && v.attempt.reviewed_exec_attempt_id == Some(round.exec_attempt_id)
                && v.attempt.round_goal_revision == round.round_goal_revision
                && v.attempt.round == l.current_round
                && Some(&v.attempt) == p.loop_attempt.as_ref()
                && round.execution.as_ref().is_some_and(|e| {
                    e.attempt.phase_attempt_id == round.exec_attempt_id
                        && e.attempt.round_goal_revision == v.attempt.round_goal_revision
                        && e.attempt.round == v.attempt.round
                        && e.attempt.batch_id == v.attempt.batch_id
                })
        })
    });
    let verdict = decision.map_or("未明确", |d| d.verdict.as_str());
    if !matches!(verdict, "通过" | "不通过") {
        l.phase = PausedUnclearVerdict;
        p.failure_reason = "审查结论未明确，请核对审查答复。".into();
        p.pause_reason = PauseReason::UnclearVerdict;
        p.completed_outputs
            .retain(|o| o.step_index != p.task.steps.len());
    } else if verdict == "通过" && l.pending_amendments.is_empty() {
        return complete(r, s, Terminal::Approved, &p);
    } else if l.current_round == l.max_rounds {
        return complete(r, s, Terminal::MaxRoundsReached, &p);
    } else if restarting || r.batches.last().unwrap().control.pause {
        l.phase = PausedPendingNextRound;
        p.pause_reason = PauseReason::PendingNextRound;
        p.failure_reason = format!("第 {} 轮审查已保存，确认后继续下一轮。", l.current_round);
        l.pending_next_round = Some(PendingNext {
            from_round: l.current_round,
            next_round: l.current_round + 1,
            reason: decision.unwrap().reason.clone(),
        });
    } else {
        l.next(r.batches.last_mut().unwrap(), &mut p);
        execution::start(r, &p);
        return;
    }
    let reason = p.failure_reason.clone();
    mobile::boundary(r, p);
    r.current_step = reason;
}

pub(super) fn control(
    r: &mut TaskRecord,
    s: &mut Session,
    a: &Action,
    runs: &[LiveStepRun],
) -> Result<bool, String> {
    let snapshot = summary(r, s).ok_or("循环已结束")?;
    // An explicit end also applies between two in-flight steps of this same loop.
    if a.target != snapshot.target
        && !(matches!(a.kind, Command::End) && a.target.batch == snapshot.target.batch)
    {
        return Err("循环进度已变化，请刷新对话".into());
    }
    let running = r.status == TaskStatus::Running;
    let unclear = snapshot.phase == PausedUnclearVerdict;
    let pending = snapshot.phase == PausedPendingNextRound;
    let mut p = r.paused_state.clone().unwrap();
    r.updated_at = now_str();
    if running && matches!(a.kind, Command::Pause | Command::Redo | Command::End) {
        if let Some(run) = runs
            .iter()
            .find(|v| v.task_id == r.task_id && v.step_index == snapshot.target.step)
        {
            let step = &p.task.steps[p.failed_step_pos];
            let status = if matches!(a.kind, Command::Pause) {
                "paused"
            } else {
                "stopped"
            };
            execution::notice(
                s,
                &r.task_id,
                if status == "paused" {
                    "已停止，可继续本轮"
                } else {
                    "当前尝试已停止"
                }
                .into(),
            );
            let m = s.messages.last_mut().unwrap();
            m.sender = ChatSender::from(run.agent);
            m.process_events = run.events.clone();
            for event in &mut m.process_events {
                if event.status == ProcessEventStatus::Running {
                    event.status = if event.kind == ProcessEventKind::Thinking {
                        ProcessEventStatus::Done
                    } else {
                        ProcessEventStatus::Error
                    };
                }
            }
            m.process_duration_secs = Some(run.elapsed_secs);
            m.turn_meta = Some(collaboration::metadata(&p, step, status));
            p.partial_progress_summary = extract_partial_progress_from_events(&run.events);
        }
    }
    if matches!(a.kind, Command::End) {
        let reason = if running {
            Terminal::UserStopped
        } else if unclear {
            Terminal::UserEndedAfterUnclear
        } else {
            Terminal::UserEndedAfterPause
        };
        complete(r, s, reason, &p);
        mark_old(r, s);
        return Ok(false);
    }
    if snapshot.queued {
        return Err("正在排队，请等待会话空闲".into());
    }
    let l = r.loop_state.as_mut().unwrap();
    match a.kind {
        Command::Pause if running && l.phase != EvaluatingVerdict => {
            l.phase = PausedUser;
            l.active_attempt = None;
            p.pause_reason = PauseReason::ManualStop;
            p.failure_reason = "已手动停止，可从本轮继续。".into();
            p.quota_wait = None;
            mobile::boundary(r, p);
            return Ok(false);
        }
        Command::Pause if running => {
            evaluate(r, s, true);
            return Ok(false);
        }
        Command::Redo if !pending && !unclear => {
            invalidate(l, &mut p, true);
            l.phase = PausedUser;
            p.task.steps[p.failed_step_pos]
                .instruction
                .clone_from(&l.goal);
            p.task.steps[p.failed_step_pos + 1]
                .instruction
                .clone_from(&l.goal);
            p.partial_progress_summary.clear();
            p.quota_wait = None;
            p.pause_reason = PauseReason::ManualStop;
            p.failure_reason = "已登记重做本轮".into();
            let b = r.batches.last_mut().unwrap();
            b.control.clear_takeover();
            b.sync_steps(&p.task, p.failed_step_pos, &p.completed_outputs);
            b.control.step = p.failed_step_pos + 1;
        }
        Command::Next if (pending || unclear) && l.current_round < l.max_rounds => {
            if unclear {
                l.phase = PausedPendingNextRound;
                l.pending_next_round = Some(PendingNext {
                    from_round: l.current_round,
                    next_round: l.current_round + 1,
                    reason: "用户选择带意见继续".into(),
                });
                p.pause_reason = PauseReason::PendingNextRound;
            }
        }
        Command::Resume if !running && !pending && p.quota_wait.is_none() => {}
        _ => return Err("当前循环进度已变化".into()),
    }
    r.paused_state = Some(p);
    mark_old(r, s);
    Ok(true)
}

// The compatibility file is derived only after the matching transaction commits.
pub(super) fn sync_verdict(r: &TaskRecord) {
    let (Some(l), Some(sid)) = (&r.loop_state, &r.session_id) else {
        return;
    };
    let path = config::task_verdict_file_path(sid, &r.task_id);
    let round = l.rounds.last().unwrap();
    if let (Some(reply), Some(d)) = (&round.review, &round.decision) {
        let record = ReviewVerdictRecord {
            task_id: r.task_id.clone(),
            session_id: sid.clone(),
            step_index: reply.attempt.step_index,
            verdict: d.verdict.clone(),
            reviewer_agent: reply.agent.display_name().into(),
            reviewed_at: r.updated_at.clone(),
            raw_conclusion_line: round.feedback.lines().last().unwrap_or("").into(),
            reason: d.reason.clone(),
        };
        if let Err(e) = context::write_review_verdict_file(&path, &record) {
            eprintln!("循环审查结论文件写入失败：{e}");
        }
    } else if let Err(e) = fs::remove_file(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("循环旧结论文件清理失败：{e}");
        }
    }
}

pub(super) fn decide(
    db: &mut PersistedState,
    p: &PausedTaskState,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Option<PausedTaskState>, String> {
    let Some(pos) = db.tasks.iter().position(|r| {
        r.task_id == p.task.task_id
            && r.status == TaskStatus::Running
            && r.loop_state
                .as_ref()
                .is_some_and(|l| l.phase == EvaluatingVerdict)
            && r.paused_state
                .as_ref()
                .is_some_and(|old| old.loop_attempt == p.loop_attempt)
    }) else {
        return Ok(None);
    };
    let mut next = db.clone();
    let s = next
        .sessions
        .iter_mut()
        .find(|s| s.id == p.session_id)
        .ok_or("会话已删除")?;
    evaluate(&mut next.tasks[pos], s, false);
    save(&next)?;
    *db = next;
    let r = &db.tasks[pos];
    if r.status == TaskStatus::Running {
        sync_verdict(r);
        Ok(r.paused_state.clone())
    } else {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "loop_tests.rs"]
mod tests;
