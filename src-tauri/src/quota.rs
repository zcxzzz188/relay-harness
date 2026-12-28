//! Quota scheduling is independent of agent-specific usage queries and the email poller.
use crate::models::{AgentKind, ExecutionMode, PauseReason, PausedTaskState, TaskRecord, TaskStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const RESET_BUFFER: i64 = 30;
const MAX_BACKOFF: i64 = 300;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParallelStep {
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    pub native_session_id: Option<String>,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWait {
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    pub native_session_id: Option<String>,
    pub reset_at: Option<i64>,
    pub next_check_at: i64,
    pub checks: u32,
    pub checking: bool,
    // Other unfinished parallel steps have independent threads, but share the pool timer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parallel: BTreeMap<usize, ParallelStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum QuotaTarget {
    Gpt,
    Gemini { pool: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Ready,
    Waiting {
        account: String,
        reset_at: Option<i64>,
        unknown: bool,
    },
    Unavailable,
}

impl QuotaWait {
    pub fn new(
        account: String,
        native_session_id: Option<String>,
        now: i64,
        reset_at: Option<i64>,
        unknown: bool,
        checks: u32,
    ) -> Self {
        let reset_at = reset_at.filter(|&t| t > now);
        let backoff = now.saturating_add((60_i64 << checks.min(6)).min(MAX_BACKOFF));
        let next_check_at = match reset_at.map(|t| t.saturating_add(RESET_BUFFER)) {
            Some(at) if unknown => at.min(backoff),
            Some(at) => at,
            None => backoff,
        };
        Self {
            account,
            pool: None,
            native_session_id,
            reset_at,
            next_check_at,
            checks,
            checking: false,
            parallel: BTreeMap::new(),
        }
    }

    pub fn new_for_pool(
        account: String,
        pool: String,
        native_session_id: Option<String>,
        now: i64,
        reset_at: Option<i64>,
        unknown: bool,
        checks: u32,
    ) -> Self {
        let mut wait = Self::new(account, native_session_id, now, reset_at, unknown, checks);
        wait.pool = Some(pool);
        wait
    }

    pub fn notice(&self) -> String {
        let local = |t| {
            chrono::DateTime::from_timestamp(t, 0)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "未知".to_owned())
        };
        let subject = if self.pool.is_some() {
            self.account.clone()
        } else {
            format!("账号 {}", self.account)
        };
        format!(
            "等待额度恢复 · {subject} · 预计恢复 {} · 下次检测 {}（恢复后自动继续）",
            self.reset_at.map(local).unwrap_or_else(|| "未知".into()),
            local(self.next_check_at)
        )
    }
}

pub fn waiting(record: &TaskRecord) -> Option<&QuotaWait> {
    let paused = record.paused_state.as_ref()?;
    let failed = paused.task.steps.get(paused.failed_step_pos)?;
    if record.status != TaskStatus::Paused
        || record.pending_done.is_some()
        || record.session_id.as_ref() != Some(&paused.session_id)
        || record.task_id != paused.task.task_id
        || failed.agent != paused.failed_agent
        || paused
            .completed_outputs
            .iter()
            .any(|o| o.step_index == failed.index)
        || !matches!(paused.failed_agent, AgentKind::Gpt | AgentKind::Gemini)
    {
        return None;
    }
    paused.quota_wait.as_ref()
}

fn target_for_step(step: &crate::models::TaskStep, pool: Option<&str>) -> Option<QuotaTarget> {
    match step.agent {
        AgentKind::Gpt => Some(QuotaTarget::Gpt),
        AgentKind::Gemini => Some(QuotaTarget::Gemini {
            pool: pool
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| crate::usage::gemini_pool_for_model(step.model.as_deref()))
                .to_owned(),
        }),
        AgentKind::DeepSeek => None,
    }
}

fn collect_targets(paused: &PausedTaskState, wait: &QuotaWait) -> Vec<QuotaTarget> {
    let mut targets = Vec::new();
    let mut push_unique = |target: Option<QuotaTarget>| {
        if let Some(target) = target {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    };
    if let Some(failed) = paused.task.steps.get(paused.failed_step_pos) {
        push_unique(target_for_step(failed, wait.pool.as_deref()));
    }
    if paused.task.mode == ExecutionMode::Parallel {
        for (&index, extra) in &wait.parallel {
            if paused
                .completed_outputs
                .iter()
                .any(|o| o.step_index == index)
            {
                continue;
            }
            if let Some(step) = paused.task.steps.iter().find(|s| s.index == index) {
                push_unique(target_for_step(step, extra.pool.as_deref()));
            }
        }
    }
    targets
}

// Only the checker holding this exact snapshot may advance the task after the async query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub task_id: String,
    pub session_id: String,
    pub step: usize,
    pub wait: QuotaWait,
    pub targets: Vec<QuotaTarget>,
}

impl Check {
    pub fn begin(record: &mut TaskRecord, now: i64) -> Option<Self> {
        Self::begin_after_wake(record, now, false)
    }

    pub fn begin_after_wake(record: &mut TaskRecord, now: i64, online: bool) -> Option<Self> {
        let wait = waiting(record)?;
        if wait.checking || (!online && wait.next_check_at > now) {
            return None;
        }
        let paused = record.paused_state.as_mut()?;
        let wait_snapshot = {
            let wait = paused.quota_wait.as_mut()?;
            wait.checking = true;
            wait.clone()
        };
        let targets = collect_targets(paused, &wait_snapshot);
        record.current_step = "正在核对官方额度".into();
        Some(Self {
            task_id: record.task_id.clone(),
            session_id: paused.session_id.clone(),
            step: paused.failed_step_pos,
            wait: wait_snapshot,
            targets,
        })
    }

    pub fn matches(&self, record: &TaskRecord) -> bool {
        record.task_id == self.task_id
            && record.session_id.as_ref() == Some(&self.session_id)
            && waiting(record) == Some(&self.wait)
            && record
                .paused_state
                .as_ref()
                .is_some_and(|p| p.failed_step_pos == self.step)
    }

    pub fn defer(
        &self,
        record: &mut TaskRecord,
        now: i64,
        reset_at: Option<i64>,
        unknown: bool,
    ) -> Option<String> {
        if !self.matches(record) {
            return None;
        }
        let mut wait = QuotaWait::new(
            self.wait.account.clone(),
            self.wait.native_session_id.clone(),
            now,
            reset_at,
            unknown,
            self.wait.checks.saturating_add(1),
        );
        wait.pool.clone_from(&self.wait.pool);
        wait.parallel.clone_from(&self.wait.parallel);
        record.current_step = wait.notice();
        record.paused_state.as_mut()?.quota_wait = Some(wait);
        Some(record.current_step.clone())
    }

    pub fn claim(&self, record: &mut TaskRecord, allowed: &[AgentKind]) -> Option<PausedTaskState> {
        if !self.matches(record) {
            return None;
        }
        let paused = record.paused_state.as_ref()?;
        if paused
            .task
            .steps
            .iter()
            .skip(self.step)
            .filter(|s| {
                !paused
                    .completed_outputs
                    .iter()
                    .any(|o| o.step_index == s.index)
            })
            .any(|s| !allowed.contains(&s.agent))
        {
            return None;
        }
        // Keep the checkpoint until the resumed step returns. Never replay an ambiguous in-flight run.
        if record.batches.is_empty() {
            *record.legacy_generation.get_or_insert(0) += 1;
        }
        record.status = TaskStatus::Running;
        record.current_step = format!(
            "额度已恢复，自动继续步骤 {}",
            paused.task.steps[self.step].index
        );
        Some(paused.clone())
    }
}

pub enum Stop {
    UserPause,
    System,
    Takeover,
    Cancel,
}

pub fn stop(record: &mut TaskRecord, cause: Stop) -> bool {
    if waiting(record).is_none() {
        return false;
    }
    if matches!(cause, Stop::Cancel) {
        record.status = TaskStatus::Interrupted;
        record.paused_state = None;
        record.current_step = "用户已取消等待中的任务".into();
    } else {
        let paused = record.paused_state.as_mut().unwrap();
        paused.quota_wait = None;
        if matches!(cause, Stop::UserPause) {
            paused.pause_reason = PauseReason::ManualStop;
            record.current_step = "已手动暂停自动恢复，可手动接手".into();
        } else {
            paused.pause_reason = PauseReason::Unknown;
        }
    }
    true
}

pub fn on_restart(record: &mut TaskRecord) {
    let Some(wait) = record
        .paused_state
        .as_mut()
        .and_then(|p| p.quota_wait.as_mut())
    else {
        return;
    };
    match record.status {
        TaskStatus::Paused => {
            wait.checking = false;
            // Migrate unknown and mixed-pool timers saved with the old hour-long backoff.
            if wait.reset_at.map(|t| t.saturating_add(RESET_BUFFER)) != Some(wait.next_check_at) {
                wait.next_check_at = wait.next_check_at.min(chrono::Utc::now().timestamp() + MAX_BACKOFF);
            }
            record.current_step = wait.notice();
        }
        TaskStatus::Running if record.pending_done.is_none() => {
            record.status = TaskStatus::Paused;
            let paused = record.paused_state.as_mut().unwrap();
            paused.quota_wait = None;
            paused.pause_reason = PauseReason::RecoveryInterrupted;
            // The restart fulfilled this batch's pause. Later requests must still apply.
            if let Some(b) = record
                .batches
                .last_mut()
                .filter(|b| b.control.pause && b.matches(&paused.session_id, &paused.task))
            {
                b.control.pause = false;
                b.control.generation += 1;
            }
            record.current_step = "自动恢复执行期间退出，进度待确认，请手动接手".into();
            record.logs.push(record.current_step.clone());
        }
        _ => {}
    }
}
