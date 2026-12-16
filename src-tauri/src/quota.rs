//! Quota scheduling is independent of agent-specific usage queries and the email poller.
use crate::models::{AgentKind, PauseReason, PausedTaskState, TaskRecord, TaskStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const RESET_BUFFER: i64 = 30;
const MAX_BACKOFF: i64 = 3600;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParallelStep {
    pub account: String,
    pub native_session_id: Option<String>,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWait {
    pub account: String,
    pub native_session_id: Option<String>,
    pub reset_at: Option<i64>,
    pub next_check_at: i64,
    pub checks: u32,
    pub checking: bool,
    // Other unfinished parallel steps have independent threads, but share the pool timer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parallel: BTreeMap<usize, ParallelStep>,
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
            native_session_id,
            reset_at,
            next_check_at,
            checks,
            checking: false,
            parallel: BTreeMap::new(),
        }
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
        format!(
            "等待额度重置 · 账号 {} · 预计重置 {} · 下次检测 {}",
            self.account,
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
        || paused.failed_agent != AgentKind::Gpt
    {
        return None;
    }
    paused.quota_wait.as_ref()
}

// Only the checker holding this exact snapshot may advance the task after the async query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub task_id: String,
    pub session_id: String,
    pub step: usize,
    pub wait: QuotaWait,
}

impl Check {
    pub fn begin(record: &mut TaskRecord, now: i64) -> Option<Self> {
        let wait = waiting(record)?;
        if wait.checking || wait.next_check_at > now {
            return None;
        }
        let paused = record.paused_state.as_mut()?;
        let wait = paused.quota_wait.as_mut()?;
        wait.checking = true;
        record.current_step = "正在核对官方额度".into();
        Some(Self {
            task_id: record.task_id.clone(),
            session_id: paused.session_id.clone(),
            step: paused.failed_step_pos,
            wait: wait.clone(),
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
