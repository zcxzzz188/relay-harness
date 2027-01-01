use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadBuf};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::config;
use crate::context;
use crate::models::{
    AgentKind, AgentNativeSession, AppConfig, Attachment, ContextUsageAccuracy, ContextUsageSnapshot, DispatchTask, PermissionMode, ProcessEvent,
    ProcessEventKind, ProcessEventStatus, ThoughtSource, ReturnFilesSpec, SavedDispatchAttachment, TaskStep,
    DEEPSEEK_ANTHROPIC_BASE_URL,
};
use crate::stream_parser::{
    self, ProcessEventCollector, StreamParseState,
};
use crate::watchdog::{
    self, TrajectoryRecorder, WatchdogDecision, WatchdogInput, WatchdogTriggerKind,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Conservative command-line character threshold for Windows CreateProcess (~32K UTF-16 limit).
const MAX_AGY_CLI_PROMPT_CHARS: usize = 20_000;

/// Default inactivity timeout: 10 minutes without any stdout/stderr output or stream event.
pub const DEFAULT_STEP_IDLE_TIMEOUT_SECS: u64 = 600;
/// Default duration added per watchdog idle extension: 10 minutes.
pub const DEFAULT_STEP_IDLE_EXTEND_SECS: u64 = 600;
/// Maximum consecutive idle extensions without new output (10m + 3 * 10m = 40m max silence).
pub const DEFAULT_STEP_MAX_IDLE_EXTENSIONS: usize = 3;
/// Default periodic watchdog inspection interval: 30 minutes (30, 60, 90... min).
pub const DEFAULT_STEP_WATCHDOG_INTERVAL_SECS: u64 = 1800;
/// Default absolute hard wall-clock safety cap: 360 minutes (6 hours) total per step.
pub const DEFAULT_STEP_MAX_DURATION_SECS: u64 = 21_600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepTimeoutPolicy {
    pub codex_finish_timeout: Duration,
    pub idle_timeout: Duration,
    pub idle_extend: Duration,
    pub max_idle_extensions: usize,
    pub watchdog_interval: Duration,
    pub max_duration: Duration,
    pub watchdog_enabled: bool,
}

impl Default for StepTimeoutPolicy {
    fn default() -> Self {
        Self {
            codex_finish_timeout: EXIT_DRAIN_TIMEOUT,
            idle_timeout: Duration::from_secs(DEFAULT_STEP_IDLE_TIMEOUT_SECS),
            idle_extend: Duration::from_secs(DEFAULT_STEP_IDLE_EXTEND_SECS),
            max_idle_extensions: DEFAULT_STEP_MAX_IDLE_EXTENSIONS,
            watchdog_interval: Duration::from_secs(DEFAULT_STEP_WATCHDOG_INTERVAL_SECS),
            max_duration: Duration::from_secs(DEFAULT_STEP_MAX_DURATION_SECS),
            watchdog_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    ManualInterrupt,
    PreemptedByLocalMessage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MonitorStopReason {
    Idle {
        detail_note: Option<String>,
    },
    IdleExtensionsExhausted {
        extensions_used: usize,
        last_reason: Option<String>,
    },
    WatchdogLoop {
        reason: String,
    },
    MaxDuration,
    UserInterrupted,
    PreemptedByLocalMessage,
}

/// Marker phrase included in all step timeout / watchdog / user-interrupt kill errors so callers and users can tell
/// unambiguously that the step stopped AND its child process tree has been cleanly terminated.
pub const PROCESS_TERMINATED_MARKER: &str = "已终止进程";
pub const USER_INTERRUPTED_MARKER: &str = "用户中断";
pub const PREEMPTED_BY_MESSAGE_MARKER: &str = "被新消息打断";

pub fn is_step_timeout_error(err: &str) -> bool {
    err.contains(PROCESS_TERMINATED_MARKER)
        && (err.contains("执行超时") || err.contains("经 watchdog 检测陷入循环"))
}

pub(crate) fn is_recoverable_step_error(err: &str) -> bool {
    // A confirmed loop or a request to change models needs a human decision.
    (is_step_timeout_error(err) && err.starts_with("步骤 ") && err.contains("执行超时"))
        || err.strip_prefix(CODEX_FINISH_ERROR_PREFIX).is_some_and(|reason| {
            !reason.starts_with("账号风控信号：官方提示选择模型")
                && !reason.starts_with("额度耗尽") && !reason.starts_with("会话失效")
        })
}

pub fn is_user_interrupted_error(err: &str) -> bool {
    err.contains(USER_INTERRUPTED_MARKER)
}

pub fn is_preempted_by_message_error(err: &str) -> bool {
    err.contains(PREEMPTED_BY_MESSAGE_MARKER)
}

pub fn is_any_cancel_error(err: &str) -> bool {
    is_user_interrupted_error(err) || is_preempted_by_message_error(err)
}

const CANCEL_NONE: u8 = 0;
const CANCEL_MANUAL: u8 = 1;
const CANCEL_PREEMPT: u8 = 2;

#[derive(Clone, Default)]
pub struct StepCancelToken {
    reason: Arc<AtomicU8>,
    notify: Arc<Notify>,
}

impl StepCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancel_with_reason(CancelReason::ManualInterrupt);
    }

    pub fn preempt(&self) {
        self.cancel_with_reason(CancelReason::PreemptedByLocalMessage);
    }

    pub fn cancel_with_reason(&self, reason: CancelReason) {
        let code = match reason {
            CancelReason::ManualInterrupt => CANCEL_MANUAL,
            CancelReason::PreemptedByLocalMessage => CANCEL_PREEMPT,
        };
        if self
            .reason
            .compare_exchange(CANCEL_NONE, code, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.notify.notify_waiters();
        }
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        match self.reason.load(Ordering::SeqCst) {
            CANCEL_MANUAL => Some(CancelReason::ManualInterrupt),
            CANCEL_PREEMPT => Some(CancelReason::PreemptedByLocalMessage),
            _ => None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.reason.load(Ordering::SeqCst) != CANCEL_NONE
    }

    pub async fn cancelled(&self) -> CancelReason {
        if let Some(r) = self.cancel_reason() {
            return r;
        }
        let notified = self.notify.notified();
        if let Some(r) = self.cancel_reason() {
            return r;
        }
        notified.await;
        self.cancel_reason()
            .unwrap_or(CancelReason::ManualInterrupt)
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalPrompt {
    pub tool_name: String,
    pub summary: String,
    pub detail: String,
}

pub type EventCallback = Arc<dyn Fn(ProcessEvent) + Send + Sync>;
pub type NativeSessionCallback = Arc<dyn Fn(AgentNativeSession) + Send + Sync>;
pub type LogCallback = Arc<dyn Fn(String) + Send + Sync>;
const CODEX_QUOTA_ERROR_PREFIX: &str = "[Codex账号额度错误] ";
const GEMINI_QUOTA_ERROR_PREFIX: &str = "[Gemini额度错误] ";
const CODEX_SESSION_INVALID_PREFIX: &str = "[Codex会话失效] ";
const CODEX_FINISH_ERROR_PREFIX: &str = "[Codex 收尾异常] ";
const CODEX_MISSING_REPLY: &str = "最终消息缺失";
const CODEX_QUOTA_REASON: &str = "额度耗尽或限流";
pub type NativeSessionInvalidatedCallback = Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>;
pub type ApprovalCallback =
    Arc<dyn Fn(ApprovalPrompt) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;
pub type WatchdogJudgeCallback = Arc<
    dyn Fn(WatchdogInput) -> Pin<Box<dyn Future<Output = Result<WatchdogDecision, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
pub(crate) struct InvocationModel {
    requested: Option<String>,
    fallback: bool,
}

#[derive(Clone, Default)]
pub struct StepHooks {
    pub(crate) on_context_usage: Option<Arc<dyn Fn(ContextUsageSnapshot) + Send + Sync>>,
    pub(crate) invocation_model: Arc<std::sync::Mutex<InvocationModel>>,
    pub(crate) codex_account: Option<(crate::codex_accounts::AccountStore, String)>,
    pub reported_model: Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) requested_effort: Option<String>,
    pub(crate) acp_effort: Arc<std::sync::Mutex<Option<AcpEffort>>>,
    pub quota_wait: Arc<std::sync::Mutex<Option<crate::quota::QuotaWait>>>,
    pub quota_retry: Option<crate::quota::QuotaWait>,
    pub on_event: Option<EventCallback>,
    pub on_approval: Option<ApprovalCallback>,
    pub on_native_session_id: Option<NativeSessionCallback>,
    pub on_native_session_invalidated: Option<NativeSessionInvalidatedCallback>,
    pub watchdog_judge: Option<WatchdogJudgeCallback>,
    pub on_log: Option<LogCallback>,
    pub on_execution_config: Option<Arc<dyn Fn(Option<String>, String, bool) + Send + Sync>>,
    pub cancel_token: Option<StepCancelToken>,
}

impl StepHooks {
    fn emit_usage(&self, mut usage: ContextUsageSnapshot) {
        if let Some(callback) = &self.on_context_usage {
            if usage.model.is_none() {
                usage.model = self.reported_model.lock().unwrap().clone();
            }
            callback(usage);
        }
    }

    fn with_account_enabled<T>(&self, start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        match &self.codex_account {
            Some((store, name)) => store.with_enabled(name, start),
            None => start(),
        }
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.cancel_token.as_ref().and_then(|t| t.cancel_reason())
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_reason().is_some()
    }

    async fn wait_cancelled(&self) -> CancelReason {
        match self.cancel_token {
            Some(ref token) => token.cancelled().await,
            None => std::future::pending::<CancelReason>().await,
        }
    }

    fn emit_event(&self, ev: ProcessEvent) {
        if let Some(ref cb) = self.on_event {
            cb(ev);
        }
    }

    // Each retry gets the model actually passed to this invocation. In particular,
    // passing no model to the CLI must not inherit the failed request.
    fn for_invocation(&self, spec: &InvocationSpec, fallback: bool) -> Self {
        Self {
            invocation_model: Arc::new(std::sync::Mutex::new(InvocationModel {
                requested: spec.effective_model.clone(),
                fallback,
            })),
            ..self.clone()
        }
    }

    fn used_fallback_model(&self) -> bool {
        self.invocation_model.lock().unwrap().fallback
    }

    fn native_session(&self, session_id: String) -> AgentNativeSession {
        let model = self.invocation_model.lock().unwrap();
        AgentNativeSession {
            session_id,
            requested_model: model.requested.clone(),
            reported_model: self.reported_model.lock().unwrap().clone(),
            used_fallback_model: model.fallback,
            last_synced_message_id: None,
        }
    }

    fn emit_native_session_id(&self, sid: &str) {
        let trimmed = sid.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(ref cb) = self.on_native_session_id {
            cb(self.native_session(trimmed.to_owned()));
        }
    }

    fn emit_log(&self, msg: String) {
        if let Some(ref cb) = self.on_log {
            cb(msg);
        }
    }

    async fn ask_approval(&self, prompt: ApprovalPrompt) -> bool {
        if let Some(ref cb) = self.on_approval {
            cb(prompt).await
        } else {
            false
        }
    }
}

#[cfg(windows)]
#[allow(non_camel_case_types)]
mod process_job {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    type HANDLE = *mut c_void;
    type BOOL = i32;
    type DWORD = u32;
    type ULONG_PTR = usize;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x0000_2000;
    const PROCESS_SET_QUOTA: DWORD = 0x0100;
    const PROCESS_TERMINATE: DWORD = 0x0001;

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(non_snake_case)]
    struct IO_COUNTERS {
        ReadOperationCount: u64,
        WriteOperationCount: u64,
        OtherOperationCount: u64,
        ReadTransferCount: u64,
        WriteTransferCount: u64,
        OtherTransferCount: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(non_snake_case)]
    struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
        PerProcessUserTimeLimit: i64,
        PerJobUserTimeLimit: i64,
        LimitFlags: DWORD,
        MinimumWorkingSetSize: ULONG_PTR,
        MaximumWorkingSetSize: ULONG_PTR,
        ActiveProcessLimit: DWORD,
        Affinity: ULONG_PTR,
        PriorityClass: DWORD,
        SchedulingClass: DWORD,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(non_snake_case)]
    struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION,
        IoInfo: IO_COUNTERS,
        ProcessMemoryLimit: ULONG_PTR,
        JobMemoryLimit: ULONG_PTR,
        PeakProcessMemoryUsed: ULONG_PTR,
        PeakJobMemoryUsed: ULONG_PTR,
    }

    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> HANDLE;
        fn SetInformationJobObject(
            h_job: HANDLE,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: DWORD,
        ) -> BOOL;
        fn AssignProcessToJobObject(h_job: HANDLE, h_process: HANDLE) -> BOOL;
        fn TerminateJobObject(h_job: HANDLE, u_exit_code: u32) -> BOOL;
        fn OpenProcess(
            dw_desired_access: DWORD,
            b_inherit_handle: BOOL,
            dw_process_id: DWORD,
        ) -> HANDLE;
        fn CloseHandle(h_object: HANDLE) -> BOOL;
        fn CancelIoEx(file: HANDLE, overlapped: *mut c_void) -> BOOL;
    }

    // Tokio uses blocking reads on Windows pipes. Dropping the future alone
    // leaves a worker waiting for the descendant, even at runtime shutdown.
    pub fn cancel_pipe_read(pipe: &impl std::os::windows::io::AsRawHandle) {
        // SAFETY: the borrowed handle is our own read end, valid for the call.
        // No pending I/O is also a normal outcome.
        unsafe { CancelIoEx(pipe.as_raw_handle(), null_mut()); }
    }

    /// Windows Job Object handle bound to a spawned child process tree.
    /// Terminates the entire descendant process tree atomically on `terminate()` or unexpected `Drop`.
    pub struct ProcessJob {
        handle: HANDLE,
    }

    unsafe impl Send for ProcessJob {}
    unsafe impl Sync for ProcessJob {}

    impl ProcessJob {
        pub fn attach_pid(pid: u32) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(null_mut(), null_mut());
                if job.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_set = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
                );
                if ok_set == 0 {
                    CloseHandle(job);
                    return None;
                }
                let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if proc_handle.is_null() {
                    CloseHandle(job);
                    return None;
                }
                let ok_assign = AssignProcessToJobObject(job, proc_handle);
                CloseHandle(proc_handle);
                if ok_assign == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job })
            }
        }

        // Includes silent compiler and tool descendants, not just the CLI.
        pub fn work(&self) -> Option<(i64, u64)> {
            use windows_sys::Win32::System::JobObjects::{
                JobObjectBasicAndIoAccountingInformation, QueryInformationJobObject,
                JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
            };
            let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
            // SAFETY: the job is borrowed for the call and the class matches the buffer.
            let ok = unsafe { QueryInformationJobObject(self.handle, JobObjectBasicAndIoAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32, null_mut()) };
            (ok != 0 && info.BasicInfo.ActiveProcesses > 0).then_some((
                info.BasicInfo.TotalUserTime + info.BasicInfo.TotalKernelTime,
                info.IoInfo.ReadTransferCount + info.IoInfo.WriteTransferCount,
            ))
        }

        pub fn terminate(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    TerminateJobObject(self.handle, 1);
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }

        /// Disarm `KILL_ON_JOB_CLOSE` and close the handle after normal clean exit.
        pub fn disarm_and_close(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                    let _ = SetInformationJobObject(
                        self.handle,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                        &info as *const _ as *const c_void,
                        size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
                    );
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    impl Drop for ProcessJob {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }
}

#[cfg(not(windows))]
mod process_job {
    pub struct ProcessJob;

    impl ProcessJob {
        pub fn attach_pid(_pid: u32) -> Option<Self> {
            None
        }
        pub fn work(&self) -> Option<(i64, u64)> { None }
        pub fn terminate(&mut self) {}
        pub fn disarm_and_close(&mut self) {}
    }
}

use process_job::ProcessJob;

#[derive(Clone)]
struct ActivityTracker {
    started_at: Instant,
    last_activity_ms: Arc<AtomicU64>,
    activity_seq: Arc<AtomicU64>,
    notify: Arc<Notify>,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
            activity_seq: Arc::new(AtomicU64::new(0)),
            notify: Arc::new(Notify::new()),
        }
    }

    fn touch(&self) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        self.last_activity_ms.store(now_ms, Ordering::Relaxed);
        self.activity_seq.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    fn activity_seq(&self) -> u64 {
        self.activity_seq.load(Ordering::Acquire)
    }

    fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    fn last_activity_instant(&self) -> Instant {
        let ms = self.last_activity_ms.load(Ordering::Relaxed);
        self.started_at + Duration::from_millis(ms)
    }
}

// A JSON line can arrive over many reads. Keep the decoder's line boundaries,
// but count activity as soon as stdout delivers bytes.
struct ActiveStdout<'a, R> {
    pipe: R,
    tracker: &'a ActivityTracker,
}

impl<R: AsyncRead + Unpin> AsyncRead for ActiveStdout<'_, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.pipe).poll_read(cx, buf);
        if buf.filled().len() > before {
            this.tracker.touch();
        }
        result
    }
}

/// Lightweight heartbeat & trajectory probe for `agy`'s per-conversation `transcript.jsonl`.
/// When `agy` starts a resident `IsDaemon` child command, `--output-format stream-json`
/// can stop emitting stdout events even though `agy` keeps advancing and appending to
/// `transcript.jsonl`. Probing file growth refreshes `ActivityTracker` and feeds recent
/// steps into the watchdog trajectory so active runs are not killed as idle.
struct AgyTranscriptProbe {
    home_dir: Option<PathBuf>,
    conversation_id: Option<String>,
    last_seen_len: u64,
    parsed_offset: u64,
    last_stdout_at: Instant,
    logged_silence_bridge: bool,
    fallback_seq: u64,
}

impl AgyTranscriptProbe {
    fn new(spec: &InvocationSpec) -> Self {
        let home_dir = spec
            .envs
            .get("USERPROFILE")
            .or_else(|| spec.envs.get("HOME"))
            .cloned()
            .or_else(|| std::env::var("USERPROFILE").ok())
            .or_else(|| std::env::var("HOME").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut probe = Self {
            home_dir,
            conversation_id: None,
            last_seen_len: 0,
            parsed_offset: 0,
            last_stdout_at: Instant::now(),
            logged_silence_bridge: false,
            fallback_seq: 0,
        };
        if let Some(ref sid) = spec.resume_session_id {
            probe.bind(sid);
        }
        probe
    }

    fn transcript_path(&self) -> Option<PathBuf> {
        let home = self.home_dir.as_ref()?;
        let sid = self.conversation_id.as_deref()?;
        for base in [".gemini/antigravity-cli/brain", ".gemini/antigravity/brain"] {
            let p = home
                .join(base)
                .join(sid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    fn bind(&mut self, sid: &str) {
        let trimmed = sid.trim();
        if trimmed.is_empty() || self.conversation_id.as_deref() == Some(trimmed) {
            return;
        }
        self.conversation_id = Some(trimmed.to_string());
        // Record baseline length so pre-existing history in a resumed conversation
        // never counts as new activity for the current run.
        let baseline = self
            .transcript_path()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        self.last_seen_len = baseline;
        self.parsed_offset = baseline;
    }

    fn on_stdout_activity(&mut self) {
        self.last_stdout_at = Instant::now();
        self.logged_silence_bridge = false;
    }

    fn poll(
        &mut self,
        tracker: &ActivityTracker,
        wd_ctx: &WatchdogRunContext,
        hooks: &StepHooks,
        silence_threshold: Duration,
    ) {
        use std::io::{Read, Seek, SeekFrom};

        let Some(path) = self.transcript_path() else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return;
        };
        let file_len = meta.len();
        if file_len < self.last_seen_len {
            self.last_seen_len = 0;
            self.parsed_offset = 0;
        }
        if file_len <= self.last_seen_len {
            return;
        }
        self.last_seen_len = file_len;
        tracker.touch();

        let silent_for = self.last_stdout_at.elapsed();
        if silent_for < silence_threshold {
            self.parsed_offset = file_len;
            return;
        }

        if !self.logged_silence_bridge {
            self.logged_silence_bridge = true;
            hooks.emit_log(format!(
                "[agy 断流心跳] stdout 已静默 {}，检测到 transcript.jsonl 持续写入，已刷新活跃心跳并同步轨迹",
                format_duration_zh(silent_for)
            ));
        }

        const MAX_READ_BYTES: u64 = 64 * 1024;
        let mut read_from = self.parsed_offset;
        let mut skipped_head = false;
        if file_len.saturating_sub(read_from) > MAX_READ_BYTES {
            read_from = file_len - MAX_READ_BYTES;
            skipped_head = true;
        }
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        if file.seek(SeekFrom::Start(read_from)).is_err() {
            return;
        }
        let to_read = file_len.saturating_sub(read_from) as usize;
        let mut buf = vec![0u8; to_read];
        let Ok(n) = file.read(&mut buf) else {
            return;
        };
        buf.truncate(n);
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        let slice = &buf[..last_nl];
        self.parsed_offset = read_from + (last_nl as u64) + 1;
        let text = String::from_utf8_lossy(slice);
        let mut lines = text.lines();
        if skipped_head {
            let _ = lines.next();
        }
        for line in lines {
            if let Some(ev) = self.parse_transcript_line(line) {
                wd_ctx.record_agent_event(&ev);
            }
        }
    }

    fn parse_transcript_line(&mut self, line: &str) -> Option<ProcessEvent> {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return None;
        }
        let val: Value = serde_json::from_str(trimmed).ok()?;
        let step_idx = val.get("step_index").and_then(|v| v.as_u64()).unwrap_or_else(|| {
            self.fallback_seq += 1;
            self.fallback_seq
        });
        let entry_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("STEP");
        let status_str = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let status = match status_str {
            "DONE" => ProcessEventStatus::Done,
            "ERROR" | "FAILED" => ProcessEventStatus::Error,
            _ => ProcessEventStatus::Running,
        };
        let kind = if entry_type == "PLANNER_RESPONSE" {
            ProcessEventKind::Thinking
        } else {
            ProcessEventKind::ToolCall
        };
        let tools: Vec<&str> = val
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|tc| {
                        tc.get("name")
                            .or_else(|| tc.get("tool_name"))
                            .and_then(|v| v.as_str())
                    })
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        let title = if tools.is_empty() {
            format!("transcript #{step_idx} [{entry_type}]")
        } else {
            format!("transcript #{step_idx} [{entry_type}] {}", tools.join(", "))
        };
        let detail = val
            .get("content")
            .and_then(|v| v.as_str())
            .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .map(|s| truncate_log(&s, 240));
        Some(ProcessEvent {
            seq: None, thought_source: None, summary_line: None,
            id: format!("agy-transcript-{step_idx}"),
            kind,
            title,
            detail,
            status,
            duration_ms: None,
            timestamp: stream_parser::now_hms(),
        })
    }
}

#[derive(Clone)]
struct WatchdogRunContext {
    task_description: String,
    trajectory: Arc<TrajectoryRecorder>,
    watchdog_events: Arc<std::sync::Mutex<Vec<ProcessEvent>>>,
    watchdog_action_notes: Arc<std::sync::Mutex<Vec<String>>>,
}

impl WatchdogRunContext {
    fn new(task_description: String) -> Self {
        Self {
            task_description,
            trajectory: Arc::new(TrajectoryRecorder::new()),
            watchdog_events: Arc::new(std::sync::Mutex::new(Vec::new())),
            watchdog_action_notes: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn record_agent_event(&self, ev: &ProcessEvent) {
        self.trajectory.record(ev);
    }

    fn record_watchdog_event(&self, ev: ProcessEvent) {
        if let Ok(mut guard) = self.watchdog_events.lock() {
            guard.push(ev);
        }
    }

    fn record_action_note(&self, note: String) {
        if let Ok(mut guard) = self.watchdog_action_notes.lock() {
            guard.push(note);
        }
    }

    fn take_watchdog_events(&self) -> Vec<ProcessEvent> {
        self.watchdog_events
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    fn take_action_notes(&self) -> Vec<String> {
        self.watchdog_action_notes
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

/// Asynchronous non-blocking health monitor handling:
/// 1. Hard wall-clock safety cap (default 360 min)
/// 2. Periodic watchdog checks (default every 30 min: 30, 60, 90...)
/// 3. Idle timeout (default 10 min silence) with watchdog-guided extensions (up to 3 * 10 min = 40 min max silence)
/// Watchdog calls run in a background task without blocking agent I/O; overlapping ticks are skipped without stacking.
async fn monitor_step_health(
    tracker: ActivityTracker,
    policy: StepTimeoutPolicy,
    hooks: StepHooks,
    wd_ctx: WatchdogRunContext,
    job: Option<&ProcessJob>,
) -> MonitorStopReason {
    let hard_deadline = tracker.started_at + policy.max_duration;
    let wd_active = policy.watchdog_enabled && hooks.watchdog_judge.is_some();

    let mut next_periodic_at = if wd_active && !policy.watchdog_interval.is_zero() {
        Some(tracker.started_at + policy.watchdog_interval)
    } else {
        None
    };

    // Keep a baseline for the entire idle window, including its first half.
    // Account for startup I/O once, without reporting it as ongoing progress.
    let mut sample = job.and_then(ProcessJob::work);
    let mut last_io_at = tracker.started_at;
    let mut startup_at = job.map(|_| {
        tracker.started_at + (policy.idle_timeout / 2).min(Duration::from_secs(5))
    });
    let mut startup_io_at = None;
    let mut idle_extensions_used: usize = 0;
    let mut idle_extra = Duration::ZERO;
    let mut last_seen_seq = tracker.activity_seq();
    let mut last_idle_reason: Option<String> = None;
    let mut idle_check_pending_for_deadline = false;
    let mut check_seq: u64 = 0;

    enum InFlightTrigger {
        Periodic { expected_seq: u64 },
        Idle { expected_seq: u64 },
    }
    let mut in_flight: Option<(
        InFlightTrigger,
        tokio::task::JoinHandle<Result<WatchdogDecision, String>>,
    )> = None;

    loop {
        if let Some(reason) = hooks.cancel_reason() {
            if let Some((_, h)) = in_flight.take() {
                h.abort();
            }
            return match reason {
                CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
                CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
            };
        }
        let cur_seq = tracker.activity_seq();
        if cur_seq != last_seen_seq {
            last_seen_seq = cur_seq;
            startup_at = None;
            startup_io_at = None;
            // Synchronous callbacks can delay this poll while the child keeps transferring data.
            let work = job.and_then(ProcessJob::work);
            if matches!((sample, work), (Some((_, bytes)), Some((_, next))) if next > bytes) {
                last_io_at = Instant::now();
            }
            sample = work;
            idle_extensions_used = 0;
            idle_extra = Duration::ZERO;
            last_idle_reason = None;
            idle_check_pending_for_deadline = false;
            if let Some((InFlightTrigger::Idle { .. }, handle)) = in_flight.as_ref() {
                handle.abort();
                in_flight = None;
            }
        }

        let now = Instant::now();
        if now >= hard_deadline {
            if let Some((_, h)) = in_flight.take() {
                h.abort();
            }
            return MonitorStopReason::MaxDuration;
        }

        let last_activity = tracker.last_activity_instant().max(last_io_at);
        let idle_deadline = last_activity + policy.idle_timeout + idle_extra;

        if startup_at.is_some_and(|at| now >= at) {
            startup_at = None;
            let work = job.and_then(ProcessJob::work);
            if matches!((sample, work), (Some((_, bytes)), Some((_, next))) if next > bytes) {
                startup_io_at = Some(now);
            }
            sample = work;
        }
        if now >= idle_deadline && !idle_check_pending_for_deadline && in_flight.is_none() {
            let work = job.and_then(ProcessJob::work);
            if let (Some((cpu, bytes)), Some((next_cpu, next_bytes))) = (sample, work) {
                // A spin loop consumes CPU without doing I/O. Slow reads and writes still count.
                if next_bytes > bytes {
                    let note = format!("无新输出，进程树仍在推进（CPU {} 毫秒，读写 {} 字节），继续等待",
                        (next_cpu - cpu) / 10_000, next_bytes - bytes);
                    hooks.emit_log(format!("[空运行自检] {note}"));
                    let ev = ProcessEvent {
                        seq: None, thought_source: None, summary_line: None,
                        id: format!("activity-{cur_seq}"), kind: ProcessEventKind::Watchdog,
                        title: "长任务仍在运行".into(), detail: Some(note),
                        status: ProcessEventStatus::Done, duration_ms: None, timestamp: stream_parser::now_hms(),
                    };
                    wd_ctx.record_watchdog_event(ev.clone());
                    hooks.emit_event(ev);
                    tracker.touch();
                    continue;
                }
            }
            // If all I/O was early, wait only the remainder of its idle window.
            // A later transfer is still measured against the same counter.
            if let Some(at) = startup_io_at.take() {
                last_io_at = at;
                continue;
            }
            hooks.emit_log(format!("[空运行自检] 进程仍在，连续 {}无输出或事件，未观测到进程树推进",
                format_duration_zh(now.saturating_duration_since(last_activity))));
            if !wd_active {
                return MonitorStopReason::Idle { detail_note: None };
            }
            if idle_extensions_used >= policy.max_idle_extensions {
                return MonitorStopReason::IdleExtensionsExhausted {
                    extensions_used: idle_extensions_used,
                    last_reason: last_idle_reason,
                };
            }
            idle_check_pending_for_deadline = true;
            let silent_secs = now.saturating_duration_since(last_activity).as_secs();
            let snap = wd_ctx.trajectory.snapshot();
            let input = WatchdogInput {
                task_description: wd_ctx.task_description.clone(),
                elapsed_secs: tracker.elapsed().as_secs(),
                trigger: WatchdogTriggerKind::Idle {
                    silent_secs,
                    extension_index: idle_extensions_used,
                    max_extensions: policy.max_idle_extensions,
                },
                trajectory_text: snap.text,
                event_count: snap.event_count,
                current_command: snap.current_command,
            };
            if let Some(ref judge) = hooks.watchdog_judge {
                let fut = judge(input);
                let handle = tokio::spawn(fut);
                in_flight = Some((
                    InFlightTrigger::Idle {
                        expected_seq: cur_seq,
                    },
                    handle,
                ));
            }
        }

        if let Some(p_at) = next_periodic_at {
            if now >= p_at {
                let mut next = p_at + policy.watchdog_interval;
                while next <= now {
                    next += policy.watchdog_interval;
                }
                next_periodic_at = Some(next);

                if in_flight.is_some() {
                    hooks.emit_log(
                        "[watchdog/定期] 上一次判断尚未返回，跳过本次定期检查（不堆积）".to_string(),
                    );
                } else if let Some(ref judge) = hooks.watchdog_judge {
                    let snap = wd_ctx.trajectory.snapshot();
                    let input = WatchdogInput {
                        task_description: wd_ctx.task_description.clone(),
                        elapsed_secs: tracker.elapsed().as_secs(),
                        trigger: WatchdogTriggerKind::Periodic,
                        trajectory_text: snap.text,
                        event_count: snap.event_count,
                        current_command: snap.current_command,
                    };
                    let fut = judge(input);
                    let handle = tokio::spawn(fut);
                    in_flight = Some((InFlightTrigger::Periodic { expected_seq: cur_seq }, handle));
                }
            }
        }

        let mut wake_at = hard_deadline;
        if let Some(at) = startup_at {
            wake_at = wake_at.min(at);
        }
        if !idle_check_pending_for_deadline && idle_deadline > now && idle_deadline < wake_at {
            wake_at = idle_deadline;
        }
        if let Some(p_at) = next_periodic_at {
            if p_at < wake_at {
                wake_at = p_at;
            }
        }

        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at));

        if let Some((trigger, mut handle)) = in_flight.take() {
            tokio::select! {
                reason = hooks.wait_cancelled() => {
                    handle.abort();
                    return match reason {
                        CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
                        CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
                    };
                }
                _ = sleep => {
                    in_flight = Some((trigger, handle));
                }
                _ = tracker.notify.notified() => {
                    in_flight = Some((trigger, handle));
                }
                joined = &mut handle => {
                    check_seq += 1;
                    let ev_id = format!("watchdog-{check_seq}");
                    let res = match joined {
                        Ok(r) => r,
                        Err(e) => Err(format!("watchdog 任务异常: {e}")),
                    };
                    match trigger {
                        InFlightTrigger::Periodic { expected_seq } => {
                            match res {
                                Ok(decision) => {
                                    if decision.is_high_confidence_loop() && tracker.activity_seq() != expected_seq {
                                        hooks.emit_log(format!(
                                            "[watchdog/定期] 判断期间已有新输出，忽略过期循环结论：{}", decision.reason
                                        ));
                                        continue;
                                    }
                                    hooks.emit_log(format!(
                                        "[watchdog/定期] 结论：{}（置信度：{}）— {}",
                                        decision.verdict.as_str(),
                                        decision.confidence.as_str(),
                                        decision.reason
                                    ));
                                    if decision.is_high_confidence_loop() {
                                        let ev = watchdog::build_watchdog_event(
                                            ev_id,
                                            &decision,
                                            Some("已终止进程"),
                                            ProcessEventStatus::Error,
                                        );
                                        wd_ctx.record_watchdog_event(ev.clone());
                                        hooks.emit_event(ev);
                                        wd_ctx.record_action_note(format!(
                                            "watchdog 检测到陷入循环并终止进程：{}",
                                            decision.reason
                                        ));
                                        return MonitorStopReason::WatchdogLoop {
                                            reason: decision.reason,
                                        };
                                    } else {
                                        let ev = watchdog::build_watchdog_event(
                                            ev_id,
                                            &decision,
                                            None,
                                            ProcessEventStatus::Done,
                                        );
                                        wd_ctx.record_watchdog_event(ev.clone());
                                        hooks.emit_event(ev);
                                    }
                                }
                                Err(err) => {
                                    hooks.emit_log(format!(
                                        "[watchdog/定期] 调用失败，按 unclear 继续运行：{err}"
                                    ));
                                    let ev = watchdog::build_watchdog_error_event(
                                        ev_id,
                                        &err,
                                        "暂不明确（判断调用失败，继续运行）",
                                        ProcessEventStatus::Done,
                                    );
                                    wd_ctx.record_watchdog_event(ev.clone());
                                    hooks.emit_event(ev);
                                }
                            }
                        }
                        InFlightTrigger::Idle { expected_seq } => {
                            idle_check_pending_for_deadline = false;
                            if tracker.activity_seq() != expected_seq {
                                if let Ok(decision) = res {
                                    hooks.emit_log(format!(
                                        "[watchdog/空闲] 判断期间已有新输出，继续运行（结论：{} — {}）",
                                        decision.verdict.as_str(),
                                        decision.reason
                                    ));
                                }
                                continue;
                            }
                            match res {
                                Ok(decision) => {
                                    hooks.emit_log(format!(
                                        "[watchdog/空闲] 结论：{}（置信度：{}）— {}",
                                        decision.verdict.as_str(),
                                        decision.confidence.as_str(),
                                        decision.reason
                                    ));
                                    if decision.is_high_confidence_loop() {
                                        let ev = watchdog::build_watchdog_event(
                                            ev_id,
                                            &decision,
                                            Some("空闲检测到循环，已终止进程"),
                                            ProcessEventStatus::Error,
                                        );
                                        wd_ctx.record_watchdog_event(ev.clone());
                                        hooks.emit_event(ev);
                                        wd_ctx.record_action_note(format!(
                                            "watchdog 空闲检测陷入循环并终止进程：{}",
                                            decision.reason
                                        ));
                                        return MonitorStopReason::WatchdogLoop {
                                            reason: decision.reason,
                                        };
                                    } else {
                                        idle_extensions_used += 1;
                                        idle_extra += policy.idle_extend;
                                        last_idle_reason = Some(decision.reason.clone());
                                        let ext_label = format!(
                                            "延长空闲 {}，第 {}/{} 次",
                                            format_duration_zh(policy.idle_extend),
                                            idle_extensions_used,
                                            policy.max_idle_extensions
                                        );
                                        let ev = watchdog::build_watchdog_event(
                                            ev_id,
                                            &decision,
                                            Some(&ext_label),
                                            ProcessEventStatus::Done,
                                        );
                                        wd_ctx.record_watchdog_event(ev.clone());
                                        hooks.emit_event(ev);
                                        let action_note = format!(
                                            "watchdog 延长空闲等待（第 {}/{} 次，{}）：{}",
                                            idle_extensions_used,
                                            policy.max_idle_extensions,
                                            decision.verdict.as_zh(),
                                            decision.reason
                                        );
                                        hooks.emit_log(format!("[watchdog/动作] {action_note}"));
                                        wd_ctx.record_action_note(action_note);
                                    }
                                }
                                Err(err) => {
                                    hooks.emit_log(format!(
                                        "[watchdog/空闲] 判断调用失败，按旧规则（v6.2）直接判超时：{err}"
                                    ));
                                    let ev = watchdog::build_watchdog_error_event(
                                        ev_id,
                                        &err,
                                        "空闲判断失败，按超时终止",
                                        ProcessEventStatus::Error,
                                    );
                                    wd_ctx.record_watchdog_event(ev.clone());
                                    hooks.emit_event(ev);
                                    return MonitorStopReason::Idle {
                                        detail_note: Some(format!(
                                            "watchdog 判断失败（{}）",
                                            truncate_log(&err, 80)
                                        )),
                                    };
                                }
                            }
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                reason = hooks.wait_cancelled() => {
                    return match reason {
                        CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
                        CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
                    };
                }
                _ = sleep => {}
                _ = tracker.notify.notified() => {}
            }
        }
    }
}

fn format_duration_zh(dur: Duration) -> String {
    let secs = dur.as_secs();
    if secs >= 60 && secs % 60 == 0 {
        format!("{} 分钟", secs / 60)
    } else if secs >= 60 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else if secs > 0 {
        format!("{} 秒", secs)
    } else {
        format!("{} 毫秒", dur.as_millis().max(1))
    }
}

fn format_stop_message(
    step_index: usize,
    agent: AgentKind,
    reason: MonitorStopReason,
    policy: StepTimeoutPolicy,
    elapsed: Duration,
    killed_pid: Option<u32>,
) -> String {
    let pid_note = killed_pid
        .map(|p| format!("（PID {p}）"))
        .unwrap_or_default();
    match reason {
        MonitorStopReason::Idle { detail_note } => {
            let extra = detail_note
                .map(|d| format!("，{d}"))
                .unwrap_or_default();
            format!(
                "步骤 {} ({}) 执行超时（连续 {}无输出/事件，已运行 {}{}），{PROCESS_TERMINATED_MARKER}{pid_note}",
                step_index,
                agent.display_name(),
                format_duration_zh(policy.idle_timeout),
                format_duration_zh(elapsed),
                extra,
            )
        }
        MonitorStopReason::IdleExtensionsExhausted {
            extensions_used,
            last_reason,
        } => {
            let total_silence =
                policy.idle_timeout + policy.idle_extend.saturating_mul(extensions_used as u32);
            let reason_suffix = last_reason
                .filter(|s| !s.trim().is_empty())
                .map(|r| format!("；最近 watchdog 理由：{r}"))
                .unwrap_or_default();
            format!(
                "步骤 {} ({}) 执行超时（连续 {}无输出/事件，已延长 {} 次仍无输出），{PROCESS_TERMINATED_MARKER}{pid_note}{reason_suffix}",
                step_index,
                agent.display_name(),
                format_duration_zh(total_silence),
                extensions_used,
            )
        }
        MonitorStopReason::WatchdogLoop { reason } => format!(
            "步骤 {} ({}) 经 watchdog 检测陷入循环，{PROCESS_TERMINATED_MARKER}{pid_note}：{}",
            step_index,
            agent.display_name(),
            reason,
        ),
        MonitorStopReason::MaxDuration => format!(
            "步骤 {} ({}) 执行超时（单步总时长达到 {}上限），{PROCESS_TERMINATED_MARKER}{pid_note}",
            step_index,
            agent.display_name(),
            format_duration_zh(policy.max_duration),
        ),
        MonitorStopReason::UserInterrupted => format!(
            "步骤 {} ({}) 已被{USER_INTERRUPTED_MARKER}（已运行 {}），{PROCESS_TERMINATED_MARKER}{pid_note}",
            step_index,
            agent.display_name(),
            format_duration_zh(elapsed),
        ),
        MonitorStopReason::PreemptedByLocalMessage => format!(
            "步骤 {} ({}) 已{PREEMPTED_BY_MESSAGE_MARKER}（已运行 {}），{PROCESS_TERMINATED_MARKER}{pid_note}",
            step_index,
            agent.display_name(),
            format_duration_zh(elapsed),
        ),
    }
}

/// Kill the child process and its entire descendant process tree cleanly.
async fn kill_process_tree(child: &mut tokio::process::Child, job: &mut Option<ProcessJob>) -> Option<u32> {
    let pid = child.id();

    if let Some(j) = job.as_mut() {
        j.terminate();
    }

    #[cfg(windows)]
    if let Some(p) = pid {
        // Belt-and-suspenders: also invoke `taskkill /F /T /PID <pid>` in case any descendant
        // spawned prior to Job attachment or if nested job assignment was unavailable.
        let mut tk = Command::new("taskkill");
        tk.args(["/F", "/T", "/PID", &p.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(Duration::from_secs(5), tk.status()).await;
    }

    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    pid
}

fn spawn_stderr_reader(
    stderr: tokio::process::ChildStderr,
    tracker: ActivityTracker,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut reader = BufReader::new(stderr);
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    tracker.touch();
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    })
}

fn cleanup_spec_temp_files(spec: &InvocationSpec) {
    if let Some(ref ctx_file) = spec.temp_context_file {
        let _ = std::fs::remove_file(ctx_file);
    }
    if let Some(ref out_file) = spec.codex_output_file {
        let _ = std::fs::remove_file(out_file);
    }
}

#[derive(Debug, Clone)]
pub struct AgentRunResult {
    /// Only a parsed agent response may be projected to the mobile result API.
    pub(crate) has_final_reply: bool,
    pub output: String,
    pub used_fallback_model: bool,
    pub notes: Vec<String>,
    /// Native CLI ID and the model binding from the same invocation.
    pub native_session_id: Option<AgentNativeSession>,
    /// True if native session resume was attempted and succeeded.
    pub resumed_native_session: bool,
    /// Structured process events captured during execution.
    pub process_events: Vec<ProcessEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct StepExecutionContext {
    /// Local conversation style is selected by the original batch, including on takeover.
    pub local_chat: bool,
    /// Full shared conversation history block (for fresh calls or resume fallback).
    pub full_history_block: String,
    /// Native session ID to attempt resuming, if available and not concurrently in use.
    pub resume_session_id: Option<String>,
    /// Incremental history block since `resume_session_id`'s last synced message.
    pub delta_history_block: String,
    /// Attachments on the current turn (images & files).
    pub current_attachments: Vec<Attachment>,
    /// Actual allowed agents in the current session (injected into dispatch header for both local and email runs).
    pub session_allowed_agents: Vec<AgentKind>,
}

/// Build the user-requested per-dispatch identity & session roster header.
pub fn build_dispatch_header(agent: AgentKind, allowed_agents: &[AgentKind]) -> String {
    let names = allowed_agents
        .iter()
        .map(|a| a.display_name())
        .collect::<Vec<_>>()
        .join("、");
    format!(
        "你是本次任务的 {} agent\n本会话准入 agent：{}\n\
         当前任务由 harness.exe（PID {}）承载。执行者和自动审批器适用同一授权范围。\
         整个任务执行期间不得停止、重启或覆盖此宿主，包括打包前结束旧版的操作。\
         未经明确授权，不得布防或安排延后操作宿主。\n\
         仅当用户在本次任务中明确授权任务外等待布防时，才可在任务执行期间启动独立等待进程。\
         此时启动等待进程本身不违反宿主保护。该进程仅可在整单任务结束后按授权范围和条件操作宿主，包括明确授权的主动关窗。\
         遇到冲突请说明并停止相关操作。\n\
         只回答你自己的事；不要主动判断或评论其他 agent 是否在线、是否收到，除非用户明确问起。",
        agent.display_name(),
        names,
        std::process::id()
    )
}

/// Format the saved DISPATCH attachments line passed to agents, e.g.:
/// `附件已保存：D:\sample-project\data.csv（82.0 KB）`
pub fn format_dispatch_attachments_line(attachments: &[SavedDispatchAttachment]) -> Option<String> {
    if attachments.is_empty() {
        return None;
    }
    let items: Vec<String> = attachments
        .iter()
        .map(|att| {
            let size_str = crate::done_bundle::format_bytes_human(att.size_bytes);
            if att.saved_name != att.original_name {
                format!(
                    "{}（{}，原文件名：{}）",
                    att.saved_path, size_str, att.original_name
                )
            } else {
                format!("{}（{}）", att.saved_path, size_str)
            }
        })
        .collect();
    Some(format!("附件已保存：{}", items.join("、")))
}

/// Mandatory prompt directive injected whenever a step runs at `ultra` effort.
pub const ULTRA_SUBAGENT_BAN_NOTICE: &str = "子智能体限制（ultra 档位强制规则）：本步骤推理强度为 ultra，明确禁止开启、派生或调用任何子智能体（禁止 subagent / multi-agent / fork / spawn agent / invoke_subagent / define_subagent / swarm / Agent / Task 等子代理工具）。全部阅读、分析、修改与验证必须在当前主线程独立完成。";

/// Build the raw prompt strictly from DISPATCH fields without injecting extra review/optimization steps.
pub fn build_raw_prompt(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    local_chat: bool,
) -> String {
    if task.mode.paired() {
        let goal = task.description.trim();
        let mut prompt = if task.mode == crate::models::ExecutionMode::Loop {
            format!("原始目标：{goal}\n{}\n本轮目标包括以上已纳入的追加要求。执行时逐项修正上轮意见，审查时逐项核实。", task.requirements)
        } else {
            format!("协作模式\n原始目标：{goal}")
        };
        if let Some(line) = format_dispatch_attachments_line(&task.dispatch_attachments) {
            prompt.push_str(&format!("\n{line}"));
        }
        if step.instruction.trim() != goal {
            prompt.push_str(&format!("\n\n本次接手说明与上次进度：\n{}", step.instruction.trim()));
        }
        if step.role == Some(crate::models::StepRole::Review) {
            if let Some((_, agent, output)) = previous_outputs.last() {
                prompt.push_str(&format!("\n\n本轮执行者（{}）最终答复全文：\n{output}", agent.display_name()));
            }
            prompt.push_str(r#"

【当前角色：独立审查者】
对照原始目标，亲自读取工作目录中的真实文件、产物、实际 git diff 和新增文件，核对测试代码并独立运行相关测试。不得只信执行报告。核实遗漏、边界与回归，列明具体路径、测试结果和未验证项。
只做只读审查和必要核验，不修改源码、测试或交付物，不顺手修补。前述执行输出、文件和变更仅供核对。
末尾单独一行给出唯一结论 JSON，禁止放进代码块。通过时写 {"verdict":"通过","reason":"核实依据"}，否则写 {"verdict":"不通过","reason":"具体问题和修改要求"}。"#);
        } else {
            prompt.push_str("\n\n【当前角色：执行者】\n只按原始目标及接手意见完成工作，不加功能，不重构无关代码。实际产物必须落盘，亲自自查并列出文件绝对路径、测试结果与未验证项。不得代替审查者给出结论。");
        }
        if step.is_ultra_effort() { prompt.push_str(&format!("\n\n{ULTRA_SUBAGENT_BAN_NOTICE}")); }
        return prompt;
    }
    if local_chat && previous_outputs.is_empty() {
        let base = step.instruction.trim();
        if step.is_ultra_effort() && !base.contains(ULTRA_SUBAGENT_BAN_NOTICE) {
            return format!("{base}\n\n{ULTRA_SUBAGENT_BAN_NOTICE}");
        }
        return base.to_string();
    }

    let mut sections = Vec::new();
    if !local_chat { sections.push(format!("任务编号：{}", task.task_id)); }
    if !task.description.trim().is_empty() {
        sections.push(format!("任务：{}", task.description.trim()));
    }
    if let Some(att_line) = format_dispatch_attachments_line(&task.dispatch_attachments) {
        sections.push(att_line);
    }
    sections.push(format!("步骤：{}", step.instruction.trim()));
    if !task.requirements.trim().is_empty() {
        sections.push(format!("要求：{}", task.requirements.trim()));
    }
    if step.is_ultra_effort() {
        sections.push(ULTRA_SUBAGENT_BAN_NOTICE.to_string());
    }
    if task.reply_to.is_empty() && !task.checkpoints.trim().is_empty() {
        sections.push(format!("检查点：{}", task.checkpoints.trim()));
    }
    if !task.expected_return.trim().is_empty() {
        sections.push(format!("返回：{}", task.expected_return.trim()));
    }
    if !previous_outputs.is_empty() {
        let mut prev_block = String::from("前序步骤结果：");
        for (idx, agent, out) in previous_outputs {
            prev_block.push_str(&format!(
                "\n[步骤 {} - {}]\n{}",
                idx,
                agent.display_name(),
                out.trim()
            ));
        }
        sections.push(prev_block);
    }
    if task.return_files == Some(ReturnFilesSpec::ReviewNeeded) && step.agent == AgentKind::Gpt {
        sections.push(
            "返回文件清单格式：请在回复末尾按重要程度从高到低列出本次随完成邮件附带的文件路径（只选评审真正需要的文件，排除依赖目录、构建产物和大二进制文件），格式如下：\n返回文件列表：\n- 相对路径或绝对路径"
                .to_string(),
        );
    }
    sections.join("\n\n")
}

fn build_dispatch_prompt(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    allowed_agents: &[AgentKind],
    local_chat: bool,
) -> String {
    let raw_prompt = build_raw_prompt(task, step, previous_outputs, local_chat);
    if allowed_agents.is_empty() {
        return raw_prompt;
    }
    let header = build_dispatch_header(step.agent, allowed_agents);
    format!("{header}\n\n{raw_prompt}")
}

/// Compose the final prompt by prepending shared history (if non-empty) and appending attachment context.
pub fn compose_prompt_with_context(
    history_block: &str,
    raw_prompt: &str,
    attachment_text: &str,
) -> String {
    let mut parts = Vec::new();
    if !history_block.trim().is_empty() {
        parts.push(history_block.trim().to_string());
    }
    if !raw_prompt.trim().is_empty() {
        if !history_block.trim().is_empty() {
            parts.push(format!("当前消息：\n{}", raw_prompt.trim()));
        } else {
            parts.push(raw_prompt.trim().to_string());
        }
    }
    if !attachment_text.trim().is_empty() {
        parts.push(attachment_text.trim().to_string());
    }
    parts.join("\n\n")
}

/// Detect CLI binary on PATH and common Windows installation locations.
pub fn resolve_cli_binary(kind: AgentKind) -> Option<PathBuf> {
    let cli = kind.cli_name();

    // On Windows, prefer native codex.exe inside @openai/codex package to avoid cmd.exe
    // (which fails with os error 740 if cmd.exe has RUNASADMIN compatibility flag).
    if kind == AgentKind::Gpt {
        if let Some(native) = find_native_codex_exe() {
            return Some(native);
        }
    }

    let candidates = executable_names(cli);

    // 1. Search process PATH
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in &candidates {
                let full = dir.join(name);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
    }

    // 2. Search well-known Windows user install directories
    for dir in known_install_dirs(kind) {
        for name in &candidates {
            let full = dir.join(name);
            if full.is_file() {
                return Some(full);
            }
        }
    }

    None
}

fn find_native_codex_exe() -> Option<PathBuf> {
    let mut npm_roots = Vec::new();
    if let Ok(ad) = std::env::var("APPDATA") {
        npm_roots.push(PathBuf::from(ad).join("npm"));
    }
    if let Ok(lad) = std::env::var("LOCALAPPDATA") {
        npm_roots.push(PathBuf::from(lad).join("npm"));
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join("codex.cmd").is_file() {
                npm_roots.push(dir);
            }
        }
    }

    let rel_candidates = [
        "node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe",
        "node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/codex/codex.exe",
        "node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe",
    ];

    for root in npm_roots {
        for rel in rel_candidates {
            let full = root.join(rel);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn executable_names(base: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![
            format!("{base}.exe"),
            format!("{base}.cmd"),
            format!("{base}.bat"),
            base.to_string(),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![base.to_string()]
    }
}

fn known_install_dirs(kind: AgentKind) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let local_app_data = std::env::var("LOCALAPPDATA").ok().map(PathBuf::from);
    let app_data = std::env::var("APPDATA").ok().map(PathBuf::from);
    let user_profile = std::env::var("USERPROFILE").ok().map(PathBuf::from);

    match kind {
        AgentKind::Gemini => {
            if let Some(ref lad) = local_app_data {
                dirs.push(lad.join("agy").join("bin"));
            }
            if let Some(ref home) = user_profile {
                dirs.push(home.join(".local").join("bin"));
            }
        }
        AgentKind::Gpt => {
            if let Some(ref ad) = app_data {
                dirs.push(ad.join("npm"));
            }
            if let Some(ref lad) = local_app_data {
                dirs.push(lad.join("npm"));
            }
        }
        AgentKind::DeepSeek => {
            if let Some(ref lad) = local_app_data {
                dirs.push(lad.join("Microsoft").join("WinGet").join("Links"));
                let packages_dir = lad.join("Microsoft").join("WinGet").join("Packages");
                if let Ok(entries) = std::fs::read_dir(&packages_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if name.to_string_lossy().starts_with("Anthropic.ClaudeCode") {
                            dirs.push(entry.path());
                        }
                    }
                }
            }
            if let Some(ref ad) = app_data {
                dirs.push(ad.join("npm"));
            }
            if let Some(ref home) = user_profile {
                dirs.push(home.join(".local").join("bin"));
            }
        }
    }

    dirs
}

/// Check if stderr/stdout indicates the requested model name is unavailable on this tool.
pub fn is_model_unavailable_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    let direct_markers = [
        "model_not_found",
        "invalid_model",
        "unknown model",
        "unsupported model",
        "invalid model",
        "model not found",
        "model does not exist",
        "model is not available",
        "model unavailable",
        "not a valid model",
        "no such model",
        "unavailable model",
        "模型不可用",
        "模型不存在",
    ];
    if direct_markers.iter().any(|m| lower.contains(m)) {
        return true;
    }

    let mentions_model = lower.contains("model") || output.contains("模型");
    let failure_hint = lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("not supported")
        || lower.contains("unsupported")
        || lower.contains("invalid")
        || lower.contains("unknown")
        || lower.contains("unavailable")
        || lower.contains("not available");

    mentions_model && failure_hint
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolMode {
    /// Standard streaming CLI stdout (FullControl)
    StreamCli,
    /// Claude bidirectional stream-json + permission-prompt-tool stdio (AskApproval)
    ClaudeInteractive,
    /// `agy acp` JSON-RPC 2.0 stdio (AskApproval)
    AgyAcp,
    AgyAcpFull,
    /// `codex app-server --stdio` JSON-RPC 2.0 stdio (AskApproval)
    CodexAppServer,
}

#[derive(Clone)]
struct InvocationSpec {
    args: Vec<String>,
    envs: HashMap<String, String>,
    stdin_prompt: Option<String>,
    effective_model: Option<String>,
    model_source: &'static str,
    effective_effort: String,
    resume_session_id: Option<String>,
    image_paths: Vec<PathBuf>,
    codex_output_file: Option<PathBuf>,
    temp_context_file: Option<PathBuf>,
    protocol: ProtocolMode,
}

fn model_source(step: &TaskStep) -> &'static str {
    if step.explicit_model.as_deref().is_some_and(|m| !m.trim().is_empty()) {
        "任务明确指定"
    } else {
        "路由配置默认值"
    }
}

fn codex_response_model(response: &Value) -> Option<&str> {
    response.pointer("/result/model").and_then(Value::as_str).filter(|m| !m.trim().is_empty())
}

fn acp_option<'a>(result: &'a Value, id: &str) -> Option<&'a Value> {
    result["configOptions"].as_array()?.iter().find(|o| o["id"] == id)
}

fn acp_choices<'a>(result: &'a Value, id: &str) -> impl Iterator<Item = &'a str> {
    acp_option(result, id).and_then(|o| o["options"].as_array()).into_iter().flatten()
        .filter_map(|o| o["value"].as_str())
}

fn acp_reported_model(result: &Value) -> Option<String> {
    acp_option(result, "model").and_then(|o| o.get("currentValue"))
        .or_else(|| result.pointer("/models/currentModelId"))
        .or_else(|| result.get("currentModelId"))
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .map(str::to_owned)
}

fn model_context(prompt: &str, actual: Option<&str>) -> String {
    format!("本次会话实际执行模型：{}\n{prompt}", actual.unwrap_or("未提供"))
}

fn model_audit_note(spec: &InvocationSpec, actual: Option<&str>, available: Option<&Value>) -> String {
    let available = available.and_then(Value::as_array).map(|items| {
        let ids: Vec<&str> = items.iter()
            .filter_map(|item| item.get("modelId").and_then(Value::as_str)).collect();
        serde_json::to_string(&ids).unwrap_or_default()
    }).unwrap_or_else(|| "执行端未提供".to_string());
    format!("要求模型：{}（来源：{}）；实际模型：{}；可用列表：{}",
        spec.effective_model.as_deref().unwrap_or("未指定"),
        if spec.effective_model.is_some() { spec.model_source } else { "执行端默认值" },
        actual.unwrap_or("执行端未提供"), available)
}

fn model_fallback_note(spec: &InvocationSpec, step_index: usize, cli: &str, fallback: &str) -> String {
    format!("步骤 {step_index} 模型 \"{}\" 在 {cli} 上不可用，已自动回退为 {fallback}；{}",
        spec.effective_model.as_deref().unwrap_or("未知模型"), model_audit_note(spec, None, None))
}

fn record_model_audit(hooks: &StepHooks, ctx: &WatchdogRunContext, note: String) {
    hooks.emit_log(note.clone());
    ctx.record_action_note(note);
}

fn acp_model_selection(res: &Value, spec: &InvocationSpec, hooks: &StepHooks,
    ctx: &WatchdogRunContext) -> Option<String> {
    let chosen = pick_acp_model_id(res, spec.effective_model.as_deref(), &spec.effective_effort);
    if spec.effective_model.is_some() && chosen.is_none() {
        // ACP can continue on its default within the same invocation, without
        // going through the CLI retry. No model selection was sent in this case.
        *hooks.invocation_model.lock().unwrap() = InvocationModel { requested: None, fallback: true };
        let actual = acp_reported_model(res);
        *hooks.reported_model.lock().unwrap() = actual.clone();
        record_model_audit(hooks, ctx, format!("[模型警告] {}；最终使用默认模型",
            model_audit_note(spec, actual.as_deref(), res.pointer("/models/availableModels"))));
    }
    chosen
}

fn has_cli_flag_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == flag && w[1] == value)
}

fn ensure_ultra_prompt_ban(prompt: &str, is_ultra: bool) -> String {
    if !is_ultra || prompt.contains(ULTRA_SUBAGENT_BAN_NOTICE) {
        return prompt.to_string();
    }
    if prompt.trim().is_empty() {
        ULTRA_SUBAGENT_BAN_NOTICE.to_string()
    } else {
        format!("{}\n\n{ULTRA_SUBAGENT_BAN_NOTICE}", prompt.trim_end())
    }
}

fn validate_ultra_invocation_spec(spec: &InvocationSpec, agent: AgentKind) -> Result<(), String> {
    if !spec.effective_effort.trim().eq_ignore_ascii_case("ultra") {
        return Ok(());
    }
    let prompt_has_ban = spec
        .stdin_prompt
        .as_deref()
        .is_some_and(|p| p.contains(ULTRA_SUBAGENT_BAN_NOTICE))
        || spec
            .args
            .iter()
            .any(|a| a.starts_with("--print=") && a.contains(ULTRA_SUBAGENT_BAN_NOTICE))
        || spec.temp_context_file.as_ref().is_some_and(|p| {
            std::fs::read_to_string(p)
                .map(|s| s.contains(ULTRA_SUBAGENT_BAN_NOTICE))
                .unwrap_or(false)
        });
    if !prompt_has_ban {
        return Err("派发校验失败：ultra 步骤缺少禁用子智能体（subagent）模板约束，已阻止启动".to_string());
    }
    match agent {
        AgentKind::Gpt => {
            if !has_cli_flag_pair(&spec.args, "--disable", "multi_agent")
                || !has_cli_flag_pair(&spec.args, "--disable", "multi_agent_v2")
            {
                return Err("派发校验失败：GPT ultra 步骤未显式传入禁用 subagent 参数（--disable multi_agent / multi_agent_v2），已阻止启动".to_string());
            }
        }
        AgentKind::DeepSeek => {
            if !has_cli_flag_pair(&spec.args, "--disallowed-tools", "Agent,Task") {
                return Err("派发校验失败：DeepSeek ultra 步骤未显式禁用子智能体工具（--disallowed-tools Agent,Task），已阻止启动".to_string());
            }
        }
        AgentKind::Gemini => {}
    }
    Ok(())
}

fn build_invocation(
    step: &TaskStep,
    prompt: &str,
    config: &AppConfig,
    override_model: Option<Option<String>>,
    override_effort: Option<&str>,
    resume_session_id: Option<&str>,
    image_paths: &[PathBuf],
    extra_dirs: &[PathBuf],
) -> Result<InvocationSpec, String> {
    let requested_model = match override_model {
        Some(m) => m,
        None => step.model.clone(),
    };
    let cli_effort = override_effort
        .or(step.effective_effort.as_deref())
        .unwrap_or_else(|| step.effort.as_cli_str())
        .to_string();
    let disable_subagent = cli_effort.trim().eq_ignore_ascii_case("ultra");
    let enforced_prompt = ensure_ultra_prompt_ban(prompt, disable_subagent);
    let prompt = enforced_prompt.as_str();
    let ask_approval = config.permission_mode == PermissionMode::AskApproval;

    let mut args = Vec::new();
    let mut envs = HashMap::new();
    let mut temp_context_file: Option<PathBuf> = None;

    let spec = match step.agent {
        AgentKind::Gemini => {
            // ACP prompts here carry text only. Keep the image-compatible CLI path.
            if ask_approval || image_paths.is_empty() {
                args.push("acp".to_string());
                for dir in extra_dirs {
                    args.push("--add-dir".to_string());
                    args.push(dir.display().to_string());
                }
                InvocationSpec {
                    args,
                    envs,
                    stdin_prompt: Some(prompt.to_string()),
                    effective_model: requested_model,
                    model_source: model_source(step),
                    effective_effort: cli_effort,
                    resume_session_id: resume_session_id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    image_paths: image_paths.to_vec(),
                    codex_output_file: None,
                    temp_context_file: None,
                    protocol: if ask_approval { ProtocolMode::AgyAcp } else { ProtocolMode::AgyAcpFull },
                }
            } else {
                args.push("--dangerously-skip-permissions".to_string());
                args.push("--output-format".to_string());
                args.push("stream-json".to_string());
                if let Some(sid) = resume_session_id {
                    if !sid.trim().is_empty() {
                        args.push("--conversation".to_string());
                        args.push(sid.trim().to_string());
                    }
                }
                for dir in extra_dirs {
                    args.push("--add-dir".to_string());
                    args.push(dir.display().to_string());
                }
                if let Some(ref model) = requested_model {
                    if !model.trim().is_empty() {
                        args.push("--model".to_string());
                        args.push(model.trim().to_string());
                    }
                }
                args.push("--effort".to_string());
                args.push(cli_effort.clone());

                // Guard against Windows CreateProcess 32K command-line limit when prompt carries large history
                let final_print_arg = if prompt.chars().count() > MAX_AGY_CLI_PROMPT_CHARS {
                    let ctx_dir = config::attachments_root_dir().join("_ctx");
                    let _ = std::fs::create_dir_all(&ctx_dir);
                    let unique = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let ctx_file = ctx_dir.join(format!("prompt_{}_{}.txt", std::process::id(), unique));
                    if std::fs::write(&ctx_file, prompt).is_ok() {
                        if !extra_dirs.iter().any(|d| d == &ctx_dir) {
                            args.push("--add-dir".to_string());
                            args.push(ctx_dir.display().to_string());
                        }
                        let path_str = ctx_file.display().to_string();
                        temp_context_file = Some(ctx_file);
                        format!("请读取并按以下完整上下文与指令执行：{path_str}")
                    } else {
                        prompt.chars().take(MAX_AGY_CLI_PROMPT_CHARS).collect()
                    }
                } else {
                    prompt.to_string()
                };

                // agy requires prompt attached to --print=<prompt> after other flags
                args.push(format!("--print={final_print_arg}"));
                InvocationSpec {
                    args,
                    envs,
                    stdin_prompt: None,
                    effective_model: requested_model,
                    model_source: model_source(step),
                    effective_effort: cli_effort,
                    resume_session_id: resume_session_id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    image_paths: image_paths.to_vec(),
                    codex_output_file: None,
                    temp_context_file,
                    protocol: ProtocolMode::StreamCli,
                }
            }
        }
        AgentKind::Gpt => {
            if ask_approval {
                args.push("app-server".to_string());
                if disable_subagent {
                    args.push("--disable".to_string());
                    args.push("multi_agent".to_string());
                    args.push("--disable".to_string());
                    args.push("multi_agent_v2".to_string());
                }
                args.push("--stdio".to_string());
                InvocationSpec {
                    args,
                    envs,
                    stdin_prompt: Some(prompt.to_string()),
                    effective_model: requested_model,
                    model_source: model_source(step),
                    effective_effort: cli_effort,
                    resume_session_id: resume_session_id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    image_paths: image_paths.to_vec(),
                    codex_output_file: None,
                    temp_context_file: None,
                    protocol: ProtocolMode::CodexAppServer,
                }
            } else {
                let unique = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let out_file = std::env::temp_dir()
                    .join(format!("harness_codex_out_{}_{}.txt", std::process::id(), unique));

                args.push("exec".to_string());
                if let Some(sid) = resume_session_id.filter(|s| !s.trim().is_empty()) {
                    args.push("resume".to_string());
                    if disable_subagent {
                        args.push("--disable".to_string());
                        args.push("multi_agent".to_string());
                        args.push("--disable".to_string());
                        args.push("multi_agent_v2".to_string());
                    }
                    args.push("--skip-git-repo-check".to_string());
                    args.push("--json".to_string());
                    args.push("-o".to_string());
                    args.push(out_file.display().to_string());
                    for img in image_paths {
                        args.push("-i".to_string());
                        args.push(img.display().to_string());
                    }
                    if let Some(ref model) = requested_model {
                        if !model.trim().is_empty() {
                            args.push("-m".to_string());
                            args.push(model.trim().to_string());
                        }
                    }
                    args.push("-c".to_string());
                    args.push(format!("model_reasoning_effort=\"{}\"", cli_effort));
                    args.extend(["-c".to_string(), DETAILED_SUMMARY.to_string()]);
                    args.push(sid.trim().to_string());
                    args.push("-".to_string());
                } else {
                    if disable_subagent {
                        args.push("--disable".to_string());
                        args.push("multi_agent".to_string());
                        args.push("--disable".to_string());
                        args.push("multi_agent_v2".to_string());
                    }
                    args.push("--skip-git-repo-check".to_string());
                    args.push("--color".to_string());
                    args.push("never".to_string());
                    // Note: --approve-for-me already selects workspace-write sandbox; passing --sandbox conflicts with it
                    args.push("--approve-for-me".to_string());
                    args.push("--json".to_string());
                    args.push("-o".to_string());
                    args.push(out_file.display().to_string());
                    for dir in extra_dirs {
                        args.push("--add-dir".to_string());
                        args.push(dir.display().to_string());
                    }
                    for img in image_paths {
                        args.push("-i".to_string());
                        args.push(img.display().to_string());
                    }
                    if let Some(ref model) = requested_model {
                        if !model.trim().is_empty() {
                            args.push("-m".to_string());
                            args.push(model.trim().to_string());
                        }
                    }
                    args.push("-c".to_string());
                    args.push(format!("model_reasoning_effort=\"{}\"", cli_effort));
                    args.extend(["-c".to_string(), DETAILED_SUMMARY.to_string()]);
                    args.push("-".to_string());
                }

                InvocationSpec {
                    args,
                    envs,
                    stdin_prompt: Some(model_context(prompt, None)),
                    effective_model: requested_model,
                    model_source: model_source(step),
                    effective_effort: cli_effort,
                    resume_session_id: resume_session_id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    image_paths: image_paths.to_vec(),
                    codex_output_file: Some(out_file),
                    temp_context_file: None,
                    protocol: ProtocolMode::StreamCli,
                }
            }
        }
        AgentKind::DeepSeek => {
            if config.deepseek_api_key.trim().is_empty() {
                return Err("未配置 DeepSeek API key，无法调用 DeepSeek（claude）".to_string());
            }
            let model_name = requested_model
                .as_deref()
                .map(|m| m.trim())
                .filter(|m| !m.is_empty())
                .map(|m| m.to_string())
                .unwrap_or_else(|| step.effort.default_deepseek_model().to_string());

            args.push("-p".to_string());
            // Isolate from user ~/.claude/settings.json so custom third-party env entries never hijack DeepSeek
            args.push("--setting-sources".to_string());
            args.push(String::new());
            if ask_approval {
                args.push("--input-format".to_string());
                args.push("stream-json".to_string());
                args.push("--output-format".to_string());
                args.push("stream-json".to_string());
                args.push("--verbose".to_string());
                args.push("--permission-prompt-tool".to_string());
                args.push("stdio".to_string());
                args.push("--permission-mode".to_string());
                args.push("default".to_string());
            } else {
                args.push("--dangerously-skip-permissions".to_string());
                args.push("--output-format".to_string());
                args.push("stream-json".to_string());
                args.push("--verbose".to_string());
            }
            if disable_subagent {
                args.push("--disallowed-tools".to_string());
                args.push("Agent,Task".to_string());
            }
            if let Some(sid) = resume_session_id {
                if !sid.trim().is_empty() {
                    args.push("--resume".to_string());
                    args.push(sid.trim().to_string());
                }
            }
            for dir in extra_dirs {
                args.push("--add-dir".to_string());
                args.push(dir.display().to_string());
            }
            args.push("--model".to_string());
            args.push(model_name.clone());

            // Pass --effort when supported by claude CLI (low/medium/high/xhigh/max).
            // Note: claude CLI does not accept `--effort none` (warns and ignores it).
            let ds_effort = override_effort
                .or(step.effective_effort.as_deref())
                .unwrap_or("high")
                .trim()
                .to_ascii_lowercase();
            if matches!(
                ds_effort.as_str(),
                "low" | "medium" | "high" | "xhigh" | "max"
            ) {
                args.push("--effort".to_string());
                args.push(ds_effort);
            }

            // Child-process-only DeepSeek backend environment variables
            envs.insert(
                "ANTHROPIC_BASE_URL".to_string(),
                DEEPSEEK_ANTHROPIC_BASE_URL.to_string(),
            );
            envs.insert(
                "ANTHROPIC_AUTH_TOKEN".to_string(),
                config.deepseek_api_key.trim().to_string(),
            );
            envs.insert("ANTHROPIC_MODEL".to_string(), model_name.clone());

            InvocationSpec {
                args,
                envs,
                stdin_prompt: Some(prompt.to_string()),
                effective_model: Some(model_name),
                model_source: model_source(step),
                effective_effort: cli_effort,
                resume_session_id: resume_session_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                image_paths: image_paths.to_vec(),
                codex_output_file: None,
                temp_context_file: None,
                protocol: if ask_approval {
                    ProtocolMode::ClaudeInteractive
                } else {
                    ProtocolMode::StreamCli
                },
            }
        }
    };
    validate_ultra_invocation_spec(&spec, step.agent)?;
    Ok(spec)
}

struct SpawnOutput {
    has_final_reply: bool,
    success: bool,
    text: String,
    stderr: String,
    native_session_id: Option<String>,
    process_events: Vec<ProcessEvent>,
    watchdog_notes: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
async fn spawn_and_verify(
    acceptance: Option<&crate::artifact_acceptance::ReportAcceptance>,
    step_index: usize,
    agent: AgentKind,
    task_description: &str,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
) -> Result<SpawnOutput, String> {
    validate_ultra_invocation_spec(spec, agent)?;
    let mut result = spawn_and_capture(
        step_index,
        agent,
        task_description,
        binary,
        spec,
        workdir,
        hooks,
        policy,
    )
    .await;
    // Retry only the configuration rejection before any work/answer was emitted.
    if agent == AgentKind::Gpt && result.as_ref().is_ok_and(|out| {
        let msg = out.stderr.to_ascii_lowercase();
        !out.success && !out.has_final_reply && out.process_events.is_empty()
            && (msg.contains("reasoning_summary") || msg.contains("reasoning.summary"))
            && (msg.contains("unsupported") || msg.contains("not supported") || msg.contains("invalid value"))
    }) {
        if let Some(i) = spec.args.iter().position(|s| s == DETAILED_SUMMARY) {
            let mut fallback = spec.clone();
            fallback.args.drain(i-1..=i);
            result = spawn_and_capture(step_index, agent, task_description, binary, &fallback, workdir, hooks, policy).await;
        }
    }
    if let Ok(out) = &result {
        if !out.success && agent == AgentKind::Gpt && spec.envs.contains_key("CODEX_HOME") {
            if let Some(error) = codex_account_error(&out.stderr) {
                return Err(error);
            }
        } else if !out.success && agent == AgentKind::Gemini {
            if let Some(error) = gemini_quota_error(&out.stderr) {
                return Err(error);
            }
        }
    } else if result.as_ref().is_err_and(|e| e.strip_prefix(CODEX_FINISH_ERROR_PREFIX)
        .is_some_and(|reason| reason != CODEX_MISSING_REPLY)
        || e.starts_with(CODEX_QUOTA_ERROR_PREFIX)
        || e.starts_with(GEMINI_QUOTA_ERROR_PREFIX)
        || e.starts_with(CODEX_SESSION_INVALID_PREFIX)) {
        // A missing reply alone can still be reconciled with a verified report.
        // Account errors and contradictory terminal events always take precedence.
        return result;
    }
    reconcile_step_artifacts(acceptance, result, hooks)
}

fn codex_account_error(stderr: &str) -> Option<String> {
    if crate::codex_accounts::classify_quota_error(stderr, chrono::Utc::now().timestamp()).is_some() {
        Some(format!("{CODEX_QUOTA_ERROR_PREFIX}{stderr}"))
    } else {
        crate::codex_accounts::classify_session_invalid_error(stderr)
            .map(|_| format!("{CODEX_SESSION_INVALID_PREFIX}{stderr}"))
    }
}

fn gemini_quota_error(diagnostics: &str) -> Option<String> {
    crate::codex_accounts::classify_quota_error(diagnostics, chrono::Utc::now().timestamp())
        .map(|_| format!("{GEMINI_QUOTA_ERROR_PREFIX}{diagnostics}"))
}

fn reconcile_step_artifacts(
    acceptance: Option<&crate::artifact_acceptance::ReportAcceptance>,
    result: Result<SpawnOutput, String>,
    hooks: &StepHooks,
) -> Result<SpawnOutput, String> {
    let Some(gate) = acceptance else {
        return result;
    };
    if hooks.is_cancelled()
        || result
            .as_ref()
            .err()
            .is_some_and(|e| is_any_cancel_error(e))
    {
        return result;
    }
    let recovery = !result.as_ref().is_ok_and(|out| out.success);
    let final_reply = result
        .as_ref()
        .ok()
        .filter(|out| out.success && out.has_final_reply)
        .map(|out| out.text.as_str())
        .unwrap_or_default();
    match gate.verify_with_reply(recovery, final_reply) {
        Ok(note) => {
            hooks.emit_log(format!("[产出验收] {note}"));
            let mut output = result.unwrap_or_else(|error| SpawnOutput {
                has_final_reply: false,
                success: false,
                text: String::new(),
                stderr: error,
                native_session_id: None,
                process_events: Vec::new(),
                watchdog_notes: Vec::new(),
            });
            if recovery {
                output.has_final_reply = false;
                output.watchdog_notes.push(format!(
                    "{note}；进程/协议异常独立记录：{} {}",
                    output.stderr, output.text
                ));
                output.text = format!("{}\n\n[Harness 产出核验] {note}", output.text)
                    .trim()
                    .to_string();
            }
            output.success = true;
            output.watchdog_notes.push(note);
            Ok(output)
        }
        Err(reason) if !recovery => Err(format!("产出验收失败：{reason}")),
        Err(reason) => {
            hooks.emit_log(format!("[产出验收] 未覆盖异常终态：{reason}"));
            result
        }
    }
}

#[cfg(test)]
#[test]
fn report_count_uses_final_reply_when_indexed_rows_are_absent() {
    let fixture = crate::artifact_acceptance::tests::fixture();
    let original = std::fs::read_to_string(&fixture.report).unwrap();
    let report = format!(
        "{original}\n### 4. 提前至 1 月 22 日白白丢弃 1 个完整权益交易日\n正文\n"
    );
    std::fs::write(&fixture.report, &report).unwrap();
    let verify = |text: &str, has_final_reply| {
        reconcile_step_artifacts(
            Some(&fixture.gate),
            Ok(SpawnOutput {
                has_final_reply,
                success: true,
                text: text.into(),
                stderr: String::new(),
                native_session_id: None,
                process_events: vec![],
                watchdog_notes: vec![],
            }),
            &StepHooks::default(),
        )
        .map(|out| out.success)
    };
    let receipt = format!(
        "路径：{}\n字节数：{}\nSHA-256：{:X}",
        fixture.report.display(),
        report.len(),
        <sha2::Sha256 as sha2::Digest>::digest(&report)
    );
    for reply in ["1. 已完成", "1、已完成", "（1）已完成", &receipt] {
        assert_eq!(verify(reply, true), Ok(true));
    }
    assert!(verify("1. 已完成", false).is_err());
    assert!(verify("已完成", true).is_err());
    assert!(verify("1.25 元", true).is_err());
    assert!(verify(&receipt.replace("T-report-gpt.md", "other.md"), true).is_err());
    let two = report.replace("1 个完整权益交易日", "2 个完整权益交易日");
    std::fs::write(&fixture.report, two).unwrap();
    assert_eq!(verify("1. 路径\n2. 结论", true), Ok(true));
    assert!(verify("1. 路径\n1. 路径", true).is_err());
    std::fs::write(
        &fixture.report,
        format!("{original}\n### 全部2条批注\n| C00 | 已登记 |\n"),
    )
    .unwrap();
    assert!(verify("1. 路径\n2. 结论", true).is_err());
    std::fs::remove_file(&fixture.report).unwrap();
    assert!(verify(&receipt, true).is_err());
}

#[cfg(test)]
#[test]
fn verified_report_overrides_nonzero_exit_but_never_cancellation() {
    let fixture = crate::artifact_acceptance::tests::fixture();
    let failed = || {
        Ok(SpawnOutput {
            has_final_reply: true,
            success: false,
            text: "失败字样：退出码 7，产出已生成".into(),
            stderr: "exit=7".into(),
            native_session_id: None,
            process_events: vec![],
            watchdog_notes: vec![],
        })
    };
    let recovered =
        reconcile_step_artifacts(Some(&fixture.gate), failed(), &StepHooks::default()).unwrap();
    assert!(recovered.success);
    assert!(!recovered.has_final_reply);
    assert!(recovered
        .watchdog_notes
        .iter()
        .any(|n| n.contains("exit=7")));
    let successful = SpawnOutput {
        success: true,
        ..failed().unwrap()
    };
    assert!(
        reconcile_step_artifacts(Some(&fixture.gate), Ok(successful), &StepHooks::default())
            .unwrap()
            .success
    );
    let cancel = StepCancelToken::new();
    cancel.cancel();
    assert!(
        !reconcile_step_artifacts(
            Some(&fixture.gate),
            failed(),
            &StepHooks {
                cancel_token: Some(cancel),
                ..StepHooks::default()
            }
        )
        .unwrap()
        .success
    );
    std::fs::remove_file(&fixture.report).unwrap();
    assert!(
        !reconcile_step_artifacts(Some(&fixture.gate), failed(), &StepHooks::default())
            .unwrap()
            .success
    );
}

fn create_command(binary: &Path, spec: &InvocationSpec, workdir: &Path) -> Command {
    let is_batch = binary
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false);

    let mut cmd = if is_batch {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(binary);
        c
    } else {
        Command::new(binary)
    };

    cmd.args(&spec.args)
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd
}

async fn write_json_line(
    stdin: &mut tokio::process::ChildStdin,
    val: &Value,
) -> Result<(), String> {
    let mut line = serde_json::to_string(val).map_err(|e| format!("序列化协议消息失败: {e}"))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("写入子进程 stdin 失败: {e}"))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("刷新子进程 stdin 失败: {e}"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn spawn_and_capture(
    step_index: usize,
    agent: AgentKind,
    task_description: &str,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
) -> Result<SpawnOutput, String> {
    if agent == AgentKind::DeepSeek {
        return Err("DeepSeek 在线调用已停用".into());
    }
    if let Some(reason) = hooks.cancel_reason() {
        return Err(match reason {
            CancelReason::ManualInterrupt => format!(
                "步骤 {} ({}) 已被{USER_INTERRUPTED_MARKER}，{PROCESS_TERMINATED_MARKER}",
                step_index,
                agent.display_name()
            ),
            CancelReason::PreemptedByLocalMessage => format!(
                "步骤 {} ({}) 已{PREEMPTED_BY_MESSAGE_MARKER}，{PROCESS_TERMINATED_MARKER}",
                step_index,
                agent.display_name()
            ),
        });
    }
    let wd_ctx = WatchdogRunContext::new(task_description.to_string());
    *hooks.reported_model.lock().unwrap() = None;
    *hooks.acp_effort.lock().unwrap() = None;
    let prompt = spec.stdin_prompt.as_deref().or_else(||
        spec.args.iter().find_map(|arg| arg.strip_prefix("--print="))).unwrap_or_default();
    let mut initial = ContextUsageSnapshot::estimate(agent, prompt, spec.effective_model.clone());
    initial.native_session_id.clone_from(&spec.resume_session_id);
    hooks.emit_usage(initial);
    if let Some(callback) = &hooks.on_execution_config {
        callback(spec.effective_model.clone(), spec.effective_effort.clone(), true);
    }
    match spec.protocol {
        ProtocolMode::StreamCli => {
            spawn_stream_cli(step_index, agent, binary, spec, workdir, hooks, policy, wd_ctx).await
        }
        ProtocolMode::ClaudeInteractive => {
            spawn_claude_interactive(step_index, binary, spec, workdir, hooks, policy, wd_ctx).await
        }
        ProtocolMode::AgyAcp | ProtocolMode::AgyAcpFull => {
            spawn_agy_acp(step_index, binary, spec, workdir, hooks, policy, wd_ctx).await
        }
        ProtocolMode::CodexAppServer => {
            spawn_codex_app_server(step_index, binary, spec, workdir, hooks, policy, wd_ctx).await
        }
    }
}

const DETAILED_SUMMARY: &str = r#"model_reasoning_summary="detailed""#;
const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

async fn drain_cli_stderr(
    pipe: Option<tokio::process::ChildStderr>,
    bytes: &mut Vec<u8>,
    deadline: Option<tokio::time::Instant>,
    hooks: &StepHooks,
) {
    let Some(mut pipe) = pipe else { return };
    let until = tokio::time::Instant::now() + EXIT_DRAIN_TIMEOUT;
    let deadline = deadline.map_or(until, |d| d.min(until));
    if tokio::time::Instant::now() < deadline {
        tokio::select! {
            _ = hooks.wait_cancelled() => {}
            _ = tokio::time::sleep_until(deadline) => {}
            _ = pipe.read_to_end(bytes) => return,
        }
    }
    #[cfg(windows)]
    process_job::cancel_pipe_read(&pipe);
}

// Windows may signal the process handle before Tokio's wait callback runs.
// Poll this branch before the watchdog, including when a judgment becomes ready.
async fn wait_for_cli_exit(child: &mut tokio::process::Child) -> std::io::Result<std::process::ExitStatus> {
    std::future::poll_fn(|cx| {
        if let Some(exit) = child.try_wait()? {
            return std::task::Poll::Ready(Ok(exit));
        }
        std::pin::pin!(child.wait()).poll(cx)
    }).await
}

// The CLI can exit while its descendants still hold stdout. Finish reading the
// protocol on the same bounded drain as exec, without consulting an idle judge.
async fn read_protocol(
    child: &mut tokio::process::Child, hooks: &StepHooks,
    read: impl Future<Output = Result<(), String>>,
    monitor: impl Future<Output = MonitorStopReason>,
) -> Result<Result<(), String>, MonitorStopReason> {
    tokio::pin!(read);
    tokio::select! {
        biased;
        cancel = hooks.wait_cancelled() => Err(match cancel {
            CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
            CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
        }),
        exit = wait_for_cli_exit(child) => {
            hooks.emit_log(format!("[进程终态] 退出码 {:?}，退出原因 CLI 先退出，停止 watchdog，排空管道",
                exit.ok().and_then(|s| s.code())));
            Ok(tokio::time::timeout(EXIT_DRAIN_TIMEOUT, read).await.unwrap_or(Ok(())))
        }
        reason = monitor => Err(reason),
        result = &mut read => Ok(result),
    }
}

fn codex_risk_signal(diagnostics: &str) -> Option<&'static str> {
    let lower = diagnostics.to_ascii_lowercase();
    if ["serveroverloaded", "server_overloaded", "at capacity", "容量不足"]
        .iter().any(|s| lower.contains(s)) {
        return Some("账号风控信号：模型容量不足");
    }
    if ["select", "choose", "pick", "try", "switch to"].iter().any(|verb| {
        ["a different model", "another model", "a new model", "a model", "model"].iter()
            .any(|object| lower.contains(&format!("{verb} {object}")))
    }) || ["switch models", "选择模型", "选择其他模型", "选择另一个模型", "选择不同的模型", "切换模型"]
        .iter().any(|s| lower.contains(s)) {
        return Some("账号风控信号：官方提示选择模型");
    }
    None
}

fn codex_exit_reason(diagnostics: &str) -> Option<&'static str> {
    if crate::codex_accounts::classify_quota_error(diagnostics, chrono::Utc::now().timestamp()).is_some() {
        return Some(CODEX_QUOTA_REASON);
    }
    codex_risk_signal(diagnostics).or_else(||
        crate::codex_accounts::classify_session_invalid_error(diagnostics).map(|_| "会话失效"))
}

// Use only the account home already selected for this invocation. Never discover a
// home from process environment, global configuration or a path supplied by the CLI.
struct CodexTrace {
    home: PathBuf,
    resume: Option<(String, PathBuf, u64)>,
    started: i64,
}

#[derive(Default)]
struct TraceCursor {
    bytes: u64,
    bound: bool,
    window: Option<stream_parser::CodexWindow>,
    compactions: usize,
    invalid: bool,
}

impl CodexTrace {
    fn start(spec: &InvocationSpec, hooks: &StepHooks) -> Option<Self> {
        let (_, account) = hooks.codex_account.as_ref()?;
        let home = PathBuf::from(spec.envs.get("CODEX_HOME")?);
        if hooks.on_context_usage.is_none() || !home.is_absolute()
            || home.file_name()? != account.as_str() || home.parent()?.file_name()? != "codex-accounts"
            || home.iter().any(|p| p.eq_ignore_ascii_case(".codex") || p == "..")
        {
            return None;
        }
        let resume = if let Some(thread) = &spec.resume_session_id {
            let path = Self::path(&home, thread)?;
            let offset = Self::metadata(&path)?.len();
            Some((thread.clone(), path, offset))
        } else { None };
        Some(Self { home, resume, started: chrono::Utc::now().timestamp_millis() })
    }

    fn metadata(path: &Path) -> Option<std::fs::Metadata> {
        let meta = path.symlink_metadata().ok()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 { return None; }
        }
        (!meta.is_symlink()).then_some(meta)
    }

    fn path(home: &Path, thread: &str) -> Option<PathBuf> {
        // UUIDv7 gives the creation day. Search only its date directory and adjacent days.
        if thread.len() != 36 || thread.as_bytes()[14] != b'7' || !thread.bytes().enumerate()
            .all(|(i,c)| if matches!(i,8|13|18|23) { c == b'-' } else { c.is_ascii_hexdigit() })
        {
            return None;
        }
        for dir in home.ancestors() {
            if !Self::metadata(dir)?.is_dir() { return None; }
        }
        let ms = i64::from_str_radix(&thread[..13].replace('-', ""), 16).ok()?;
        let date = chrono::DateTime::from_timestamp_millis(ms)?.with_timezone(&chrono::Local).date_naive();
        let suffix = format!("-{thread}.jsonl");
        let mut found = None;
        'dates: for day in [date, date.pred_opt()?, date.succ_opt()?] {
            let mut dir = home.to_owned();
            for part in ["sessions".to_owned(), day.format("%Y").to_string(),
                day.format("%m").to_string(), day.format("%d").to_string()] {
                dir.push(part);
                if !Self::metadata(&dir).is_some_and(|m| m.is_dir()) { continue 'dates; }
            }
            let Ok(files) = dir.read_dir() else { continue };
            for entry in files {
                let file = entry.ok()?;
                let name = file.file_name();
                let name = name.to_str()?;
                if name.starts_with("rollout-") && name.ends_with(&suffix) {
                    if found.is_some() || !Self::metadata(&file.path())?.is_file() { return None; }
                    found = Some(file.path());
                }
            }
        }
        found
    }

    fn snapshot(&self, cursor: &mut TraceCursor, thread: &str, turn: Option<&str>, model: Option<String>,
        compactions: usize) -> Option<ContextUsageSnapshot> {
        use std::io::{BufReader, Seek, SeekFrom};
        let path = Self::path(&self.home, thread)?;
        let offset = match &self.resume {
            Some((id, old, offset)) if id == thread && old == &path => *offset,
            Some(_) => return None,
            None => 0,
        };
        let mut file = std::fs::File::open(path).ok()?;
        let pos = offset.checked_add(cursor.bytes)?;
        if file.metadata().ok()?.len() < pos { cursor.invalid = true; return None; }
        file.seek(SeekFrom::Start(pos)).ok()?;
        self.read(cursor, BufReader::new(file), thread, turn, model, compactions)
    }

    fn read(&self, cursor: &mut TraceCursor, mut input: impl std::io::BufRead, thread: &str, turn: Option<&str>,
        model: Option<String>, compactions: usize) -> Option<ContextUsageSnapshot> {
        if cursor.invalid { return None; }
        let mut buf = Vec::new();
        cursor.bound |= self.resume.is_some();
        loop {
            buf.clear();
            if input.read_until(b'\n', &mut buf).ok()? == 0 { break; }
            // Retry a partial line at its byte boundary, even mid-UTF-8.
            if !buf.ends_with(b"\n") { return None; }
            cursor.invalid = true;
            let line: Value = serde_json::from_slice(&buf).ok()?;
            let p = &line["payload"];
            if line["type"] == "session_meta" {
                if p["id"] != thread { return None; }
                cursor.bound = true;
            }
            if line["type"] == "event_msg" && matches!(p["type"].as_str(), Some("task_started" | "turn_started")) {
                let id = p["turn_id"].as_str()?;
                let ts = chrono::DateTime::parse_from_rfc3339(line["timestamp"].as_str()?).ok()?;
                if !cursor.bound || cursor.window.is_some() || ts.timestamp_millis() < self.started
                    || id.is_empty() || turn.is_some_and(|expected| id != expected)
                {
                    return None;
                }
                cursor.window = Some(stream_parser::CodexWindow::new(thread, id, model.clone(), self.resume.is_some()));
            } else if let Some(current) = &mut cursor.window {
                if line["type"] == "compacted" { cursor.compactions += 1; }
                current.observe(&line);
            }
            cursor.bytes += buf.len() as u64;
            cursor.invalid = false;
        }
        if cursor.compactions < compactions { return None; }
        cursor.window.as_ref().map(|w| w.reading.clone())
    }

    // Tool and usage records can advance the file without a new window reading.
    // A newly read count may itself belong to an earlier response in this turn.
    fn behind_update(usage: &ContextUsageSnapshot, before: Option<&ContextUsageSnapshot>,
        previous: &[Value], update: &Value) -> bool {
        usage.used_tokens.is_none() || before == Some(usage)
            || usage.breakdown.as_ref().and_then(|b| b.reference_total_tokens)
                .zip(update["total"]["totalTokens"].as_u64())
                .is_some_and(|(rollout, current)| rollout < current)
            || previous.iter().rev().any(|old| Self::matches_update(usage, old))
    }

    // If both sources exist they must agree on the last sample and window.
    fn matches_update(usage: &ContextUsageSnapshot, update: &Value) -> bool {
        let last = &update["last"];
        if usage.used_tokens.is_none() || last["totalTokens"].as_u64() != usage.used_tokens
            || update["modelContextWindow"].as_u64().filter(|&n| n > 0) != usage.limit_tokens
        {
            return false;
        }
        if usage.accuracy == ContextUsageAccuracy::EstimatedOfficial {
            return ["inputTokens", "cachedInputTokens", "outputTokens", "reasoningOutputTokens"]
                .iter().all(|k| last[*k].as_u64() == Some(0));
        }
        usage.breakdown.as_ref().is_some_and(|data| {
            last["inputTokens"].as_u64() == data.input_tokens
                && last["cachedInputTokens"].as_u64() == data.cached_input_tokens
                && last["outputTokens"].as_u64() == data.output_tokens
                && last["reasoningOutputTokens"].as_u64() == data.reasoning_tokens
        })
    }
}

/// Non-blocking line-by-line streaming runner for `agy --output-format stream-json`,
/// `codex exec --json`, and `claude --output-format stream-json --verbose`.
#[allow(clippy::too_many_arguments)]
async fn spawn_stream_cli(
    step_index: usize,
    agent: AgentKind,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    wd_ctx: WatchdogRunContext,
) -> Result<SpawnOutput, String> {
    let mut trace = (agent == AgentKind::Gpt).then(|| CodexTrace::start(spec, hooks)).flatten();
    let mut exceeded = false;
    let mut cursor = TraceCursor::default();
    let mut usage_tick = tokio::time::interval(Duration::from_secs(1));
    usage_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut exec_turn: Option<Option<String>> = None;
    let mut exec_thread: Option<String> = None;
    let mut child = hooks.with_account_enabled(|| {
        create_command(binary, spec, workdir).spawn()
            .map_err(|e| format!("启动子进程 {} 失败: {e}", binary.display()))
    })?;
    let mut job = child.id().and_then(ProcessJob::attach_pid);
    let tracker = ActivityTracker::new();

    let stdin_handle = if let Some(ref input) = spec.stdin_prompt {
        child.stdin.take().map(|mut stdin| {
            let input_bytes = input.clone().into_bytes();
            tokio::spawn(async move {
                let _ = stdin.write_all(&input_bytes).await;
                let _ = stdin.shutdown().await;
            })
        })
    } else {
        drop(child.stdin.take());
        None
    };

    let mut stderr_pipe = child.stderr.take();
    let mut stderr_bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut lines = child.stdout.take().map(|pipe| BufReader::new(ActiveStdout { pipe, tracker: &tracker }));
    let mut line_bytes = Vec::new();
    let mut raw_stdout_lines = Vec::new();
    let mut codex_errors = Vec::new();
    let mut agy_errors = Vec::new();
    let mut collector = ProcessEventCollector::new();
    let mut state = StreamParseState::default();
    let mut reported_sid = false;
    let mut status = None;
    let mut finish_deadline: Option<tokio::time::Instant> = None;
    let mut stdout_error = None;
    let mut drain_expired = false;
    let mut transcript_probe = (agent == AgentKind::Gemini).then(|| AgyTranscriptProbe::new(spec));
    let probe_interval = (policy.idle_timeout / 4).clamp(Duration::from_millis(100), Duration::from_secs(5));
    let mut probe_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + probe_interval,
        probe_interval,
    );
    probe_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut monitor = Box::pin(monitor_step_health(tracker.clone(), policy, hooks.clone(), wd_ctx.clone(), job.as_ref()));

    // Poll exit and both pipes independently. A descendant can keep a pipe open
    // long after the CLI has exited. Tail output must never reset the deadline.
    let stopped = loop {
        if status.is_some() && lines.is_none() {
            break None;
        }
        tokio::select! {
            biased;
            reason = hooks.wait_cancelled() => break Some(match reason {
                CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
                CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
            }),
            _ = async { tokio::time::sleep_until(finish_deadline.unwrap()).await }, if finish_deadline.is_some() => {
                drain_expired = true;
                if status.is_none() {
                    status = child.try_wait().ok().flatten();
                }
                break None;
            }
            result = wait_for_cli_exit(&mut child), if status.is_none() => match result {
                Ok(exit) => {
                    status = Some(exit);
                    let until = tokio::time::Instant::now() + EXIT_DRAIN_TIMEOUT;
                    finish_deadline = Some(finish_deadline.map_or(until, |d| d.min(until)));
                    if agent == AgentKind::Gpt {
                        hooks.emit_log(format!("[Codex 收尾] 进程退出码 {:?}，stdout 已关闭={}，停止 watchdog，排空上限 {}",
                            exit.code(), lines.is_none(), format_duration_zh(EXIT_DRAIN_TIMEOUT)));
                    }
                }
                Err(err) => {
                    drop(monitor);
                    if let Some(h) = stdin_handle { h.abort(); }
                    kill_process_tree(&mut child, &mut job).await;
                    cleanup_spec_temp_files(spec);
                    return Err(format!("等待子进程结束失败: {err}"));
                }
            },
            reason = &mut monitor, if status.is_none() && finish_deadline.is_none() => break Some(reason),
            _ = usage_tick.tick(), if trace.is_some() && exec_turn.is_some() && status.is_none() => {
                if let (Some(t), Some(thread), Some(turn)) = (&trace, &exec_thread, &exec_turn) {
                    let before = cursor.bytes;
                    if let Some(usage) = t.snapshot(&mut cursor, thread, turn.as_deref(), spec.effective_model.clone(), 0) {
                        if cursor.bytes != before && (usage.used_tokens.is_some() || usage.compacted
                            || usage.reason_code.as_deref() == Some("context_window_exceeded")) {
                            hooks.emit_usage(usage);
                        }
                    }
                }
            }
            _ = probe_tick.tick(), if transcript_probe.is_some() && status.is_none() && finish_deadline.is_none() => {
                if let Some(probe) = transcript_probe.as_mut() {
                    probe.poll(&tracker, &wd_ctx, hooks, probe_interval.saturating_mul(2));
                }
            }
            read = async { stderr_pipe.as_mut().unwrap().read(&mut chunk).await }, if stderr_pipe.is_some() => {
                match read {
                    Ok(0) | Err(_) => stderr_pipe = None,
                    Ok(n) => {
                        tracker.touch();
                        stderr_bytes.extend_from_slice(&chunk[..n]);
                    }
                }
            }
            read = async { lines.as_mut().unwrap().read_until(b'\n', &mut line_bytes).await }, if lines.is_some() => {
                let line = match read.and_then(|n| {
                    // select! may have cancelled a previous read after it appended
                    // bytes. EOF then returns zero for this read only.
                    if n == 0 && line_bytes.is_empty() { return Ok(None); }
                    if line_bytes.last() == Some(&b'\n') {
                        line_bytes.pop();
                        if line_bytes.last() == Some(&b'\r') { line_bytes.pop(); }
                    }
                    String::from_utf8(std::mem::take(&mut line_bytes)).map(Some)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                }) {
                    Ok(Some(line)) => line,
                    result => {
                        stdout_error = result.err();
                        if agent == AgentKind::Gpt {
                            hooks.emit_log(match &stdout_error {
                                Some(err) => format!("[Codex 收尾] stdout 读取错误：{err}"),
                                None => "[Codex 收尾] stdout EOF".into(),
                            });
                        }
                        lines = None;
                        continue;
                    }
                };
                if !line.is_empty() {
                    if let Some(probe) = transcript_probe.as_mut() {
                        probe.on_stdout_activity();
                    }
                }
                let trimmed = line.trim();
                if trimmed.is_empty() { continue; }
                if trimmed.starts_with('{') {
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                        let mut emit = |ev| {
                            tracker.touch();
                            wd_ctx.record_agent_event(&ev);
                            hooks.emit_event(ev);
                        };
                        match agent {
                            AgentKind::Gpt => stream_parser::handle_codex_exec_json_line(
                                &val, workdir, &mut collector, &mut state, &mut emit),
                            AgentKind::DeepSeek => stream_parser::handle_claude_stream_json_line(
                                &val, workdir, &mut collector, &mut state, &mut emit),
                            AgentKind::Gemini => stream_parser::handle_agy_stream_json_line(
                                &val, workdir, &mut collector, &mut state, &mut emit),
                        }
                        if agent == AgentKind::Gpt && matches!(val["type"].as_str(), Some("error" | "turn.failed")) {
                            codex_errors.push(line.clone());
                            trace = None;
                            if stream_parser::window_exceeded(&val) || stream_parser::window_exceeded(&val["error"]) {
                                exceeded = true;
                                hooks.emit_usage(ContextUsageSnapshot::unknown(AgentKind::Gpt, "context_window_exceeded"));
                            }
                        }
                        if agent == AgentKind::Gpt && val["type"] == "thread.started" {
                            if exec_thread.is_some() { trace = None; }
                            exec_thread = val["thread_id"].as_str().map(str::to_owned);
                        }
                        if agent == AgentKind::Gpt && val["type"] == "turn.started" {
                            if exec_turn.is_some() || exec_thread.is_none() { trace = None; }
                            exec_turn = Some(val["turn_id"].as_str().map(str::to_owned));
                        }
                        if agent == AgentKind::Gpt && val["type"] == "turn.completed"
                            && (val.get("turn_id").is_some_and(|id| id.as_str() != exec_turn.as_ref().and_then(|s| s.as_deref()))
                                || !val["error"].is_null())
                        {
                            trace = None;
                            if !val["error"].is_null() {
                                state.is_error_result = true;
                                codex_errors.push(line.clone());
                            }
                        }
                        if agent == AgentKind::Gemini {
                            let event_kind = val["event"].as_str().unwrap_or_default();
                            if event_kind == "error" {
                                agy_errors.push(line.clone());
                            } else if event_kind == "result" && state.is_error_result {
                                let mut pushed = false;
                                for ptr in ["/error", "/result/error", "/result/short_error", "/result/message"] {
                                    if let Some(err_val) = val.pointer(ptr).filter(|v| !v.is_null()) {
                                        agy_errors.push(
                                            err_val
                                                .as_str()
                                                .map(str::to_owned)
                                                .unwrap_or_else(|| err_val.to_string()),
                                        );
                                        pushed = true;
                                    }
                                }
                                if !pushed && state.last_assistant_text.is_none() {
                                    if let Some(resp) = val
                                        .pointer("/result/response")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        agy_errors.push(resp.to_owned());
                                    }
                                }
                            }
                        }
                        if state.saw_result_event && agent != AgentKind::Gpt {
                            finish_deadline.get_or_insert(tokio::time::Instant::now() + EXIT_DRAIN_TIMEOUT);
                        }
                        if let (AgentKind::Gpt, Some(terminal @ ("turn.completed" | "turn.failed"))) = (agent, val["type"].as_str()) {
                            let until = tokio::time::Instant::now() + policy.codex_finish_timeout;
                            finish_deadline = Some(finish_deadline.map_or(until, |d| d.min(until)));
                            hooks.emit_log(format!(
                                "[Codex 收尾] {terminal}，收到最终消息={}，限时 {}，停止空闲延期",
                                state.final_response.is_some(), format_duration_zh(policy.codex_finish_timeout)
                            ));
                        }
                        if !reported_sid {
                            if let Some(ref sid) = state.native_session_id {
                                if let Some(probe) = transcript_probe.as_mut() {
                                    probe.bind(sid);
                                }
                                hooks.emit_native_session_id(sid);
                                reported_sid = true;
                            }
                        }
                    } else if agent == AgentKind::Gemini
                        && (trimmed.starts_with("AGY_ERROR:")
                            || trimmed.to_ascii_lowercase().starts_with("error:"))
                    {
                        agy_errors.push(trimmed.to_owned());
                    }
                } else if agent == AgentKind::Gemini
                    && (trimmed.starts_with("AGY_ERROR:")
                        || trimmed.to_ascii_lowercase().starts_with("error:"))
                {
                    agy_errors.push(trimmed.to_owned());
                }
                raw_stdout_lines.push(line);
            }
        }
    };
    drop(monitor);
    if let Some(h) = stdin_handle { h.abort(); }
    // On timeout a valid failure may still be waiting for its final newline.
    if agent == AgentKind::Gpt && !line_bytes.is_empty() {
        if let Ok(val) = serde_json::from_slice::<Value>(&line_bytes) {
            if val["type"] == "turn.failed" {
                state.is_error_result = true;
                codex_errors.push(val.to_string());
            }
        }
    }
    // A terminal reply belongs to the turn. The exit code of our own cleanup
    // describes the lingering CLI, not the outcome of the turn.
    let lingering = status.is_none() && drain_expired &&
        (state.codex_turn_completed || (state.saw_result_event && state.final_response.is_some()));
    let clean_exit = status.is_some_and(|s| s.success()) || lingering;
    if stopped.is_some() || state.is_error_result || !clean_exit {
        collector.before_action(&mut |event| hooks.emit_event(event));
    } else {
        collector.close_text(&mut |event| hooks.emit_event(event));
    }
    let elapsed = tracker.elapsed();
    if drain_expired {
        #[cfg(windows)]
        if let Some(reader) = lines.as_mut() {
            process_job::cancel_pipe_read(&reader.get_ref().pipe);
        }
        hooks.emit_log(format!(
            "[{} 收尾] 已到时，退出码 {:?}，stdout 未关闭={}，收到最终消息={}",
            agent.cli_name(), status.and_then(|s| s.code()), lines.is_some(), state.final_response.is_some()
        ));
    }
    let mut killed_pid = None;
    if status.is_none() {
        let pid = kill_process_tree(&mut child, &mut job).await;
        killed_pid = pid;
        status = child.try_wait().ok().flatten();
        hooks.emit_log(format!("[{} 收尾] 清理目标 PID {pid:?}，清理退出码 {:?}", agent.cli_name(), status.and_then(|s| s.code())));
    } else if let Some(j) = job.as_mut() {
        j.disarm_and_close();
    }
    if stopped.is_none() {
        drain_cli_stderr(stderr_pipe, &mut stderr_bytes, finish_deadline, hooks).await;
    }
    if let Some(cancel) = hooks.cancel_reason() {
        cleanup_spec_temp_files(spec);
        let reason = match cancel {
            CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
            CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
        };
        return Err(format_stop_message(step_index, agent, reason, policy, elapsed, killed_pid));
    }
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    let success = clean_exit && !state.is_error_result;
    // Only inspect CLI error events, never assistant text or command output.
    // A successful turn may contain transient errors from earlier reconnects.
    if success && state.codex_turn_completed {
        codex_errors.retain(|line| codex_account_error(line).is_some());
    }
    let stderr = if codex_errors.is_empty() { stderr } else { format!("{stderr}\n{}", codex_errors.join("\n")) };
    let account_error = if agent == AgentKind::Gpt && spec.envs.contains_key("CODEX_HOME") {
        codex_account_error(&stderr)
    } else { None };
    let classification = if agent == AgentKind::Gpt && (drain_expired || !success || !state.codex_turn_completed || account_error.is_some()) {
        codex_exit_reason(&stderr)
    } else { None };
    if let Some(reason) = stopped {
        if classification != Some(CODEX_QUOTA_REASON) {
            cleanup_spec_temp_files(spec);
            return Err(format_stop_message(step_index, agent, reason, policy, elapsed, killed_pid));
        }
    }
    if let Some(ref ctx_file) = spec.temp_context_file {
        let _ = std::fs::remove_file(ctx_file);
    }
    let raw_stdout = raw_stdout_lines.join("\n");
    let codex_file_text = if let Some(ref out_file) = spec.codex_output_file {
        let text = if clean_exit {
            std::fs::read_to_string(out_file)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let _ = std::fs::remove_file(out_file);
        text
    } else {
        None
    };

    // Never re-import known progress through the CLI's last-message file or raw JSON fallback.
    let progress_only = state.final_response.is_none()
        && collector.has_progress(codex_file_text.as_deref().or(state.last_assistant_text.as_deref()));
    let missing_reply = state.codex_turn_completed && state.final_response.is_none();
    let (text, has_final_reply) = if missing_reply {
        (String::new(), false)
    } else if progress_only {
        // Retain a failed CLI's last message for diagnostics only. Quota classification
        // below continues to use the protocol error and stderr, never assistant text.
        (if success { String::new() } else { state.last_assistant_text.unwrap_or_default() }, false)
    } else {
        response_or_diagnostics(agent, state.final_response, state.last_assistant_text, codex_file_text, &raw_stdout)
    };
    let gemini_diag = if agent == AgentKind::Gemini && !agy_errors.is_empty() {
        format!("{stderr}\n{}", agy_errors.join("\n"))
    } else {
        stderr.clone()
    };
    let gemini_quota = if agent == AgentKind::Gemini && !success {
        gemini_quota_error(&gemini_diag)
    } else {
        None
    };
    let exit_reason = classification
        .or_else(|| gemini_quota.as_ref().map(|_| "额度耗尽或限流"))
        .unwrap_or_else(|| match status {
            Some(s) if !lingering && !s.success() => "进程异常退出",
            _ if state.is_error_result => "协议错误",
            _ if stdout_error.is_some() => "stdout 读取失败",
            _ if drain_expired && !has_final_reply => "排空到期，缺少最终消息",
            _ if missing_reply => CODEX_MISSING_REPLY,
            _ if state.codex_turn_completed && !has_final_reply => "最终消息与输出文件不符",
            _ if lingering => "回合完成后进程未退出，按最终答复收口",
            _ if drain_expired => "进程已退出，管道排空到期",
            _ => "正常退出",
        });
    hooks.emit_log(format!("[进程终态] {}：退出码 {:?}，退出原因 {}，协议错误标志 {}",
        agent.cli_name(), status.and_then(|s| s.code()), exit_reason, state.is_error_result));
    if let Some(error) = account_error {
        return Err(error);
    }
    if let Some(error) = gemini_quota {
        return Err(error);
    }
    if let Some(reason) = classification {
        return Err(format!("{CODEX_FINISH_ERROR_PREFIX}{reason}：{}", truncate_log(&stderr, 600)));
    }
    if state.codex_turn_completed || (agent == AgentKind::Gpt && drain_expired) {
        let reason = match status {
            Some(s) if !lingering && !s.success() => Some(format!("进程异常退出 {s}")),
            _ if state.is_error_result => Some("收到协议错误".into()),
            _ if stdout_error.is_some() => Some("stdout 读取失败".into()),
            _ if missing_reply => Some(CODEX_MISSING_REPLY.into()),
            _ if !has_final_reply => Some("最终消息缺失或与输出文件不符".into()),
            _ => None,
        };
        if let Some(reason) = reason {
            hooks.emit_log(format!("{CODEX_FINISH_ERROR_PREFIX}{reason}"));
            return Err(format!("{CODEX_FINISH_ERROR_PREFIX}{reason}"));
        }
    }

    let sid = state
        .native_session_id
        .or_else(|| parse_cli_structured_output(agent, &raw_stdout, None).1);
    if !reported_sid {
        if let Some(ref s) = sid {
            hooks.emit_native_session_id(s);
        }
    }

    if agent == AgentKind::Gpt {
        if success && state.codex_turn_completed && !exceeded && !hooks.is_cancelled() {
            if let (Some(trace), Some(thread), Some(turn)) = (trace, exec_thread, exec_turn) {
                if sid.as_ref() == Some(&thread) {
                    if let Some(snapshot) = trace.snapshot(&mut cursor, &thread, turn.as_deref(), spec.effective_model.clone(), 0) {
                        hooks.emit_usage(snapshot);
                    }
                }
            }
        }
        record_model_audit(hooks, &wd_ctx, model_audit_note(spec, None, None));
    }

    let mut process_events = collector.into_events();
    process_events.extend(wd_ctx.take_watchdog_events());

    Ok(SpawnOutput {
        has_final_reply,
        success,
        text: text.trim().to_string(),
        stderr,
        native_session_id: sid,
        process_events,
        watchdog_notes: wd_ctx.take_action_notes(),
    })
}

/// Interactive streaming runner for Claude (`--input-format stream-json --permission-prompt-tool stdio`).
#[allow(clippy::too_many_arguments)]
async fn spawn_claude_interactive(
    step_index: usize,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    wd_ctx: WatchdogRunContext,
) -> Result<SpawnOutput, String> {
    let mut child = create_command(binary, spec, workdir)
        .spawn()
        .map_err(|e| format!("启动子进程 {} 失败: {e}", binary.display()))?;
    let mut job = child.id().and_then(ProcessJob::attach_pid);
    let tracker = ActivityTracker::new();

    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = kill_process_tree(&mut child, &mut job).await;
            return Err("无法打开 claude stdin 管道".to_string());
        }
    };

    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| spawn_stderr_reader(stderr, tracker.clone()));

    // 1. Initialize SDK control channel and send user prompt
    if let Err(e) = write_json_line(
        &mut stdin,
        &json!({
            "type": "control_request",
            "request_id": "harness-init",
            "request": { "subtype": "initialize" }
        }),
    )
    .await
    {
        if let Some(h) = stderr_handle { h.abort(); }
        let _ = kill_process_tree(&mut child, &mut job).await;
        return Err(e);
    }

    let prompt_text = spec.stdin_prompt.as_deref().unwrap_or("");
    if let Err(e) = write_json_line(
        &mut stdin,
        &json!({
            "type": "user",
            "message": { "role": "user", "content": prompt_text },
            "parent_tool_use_id": null,
            "session_id": ""
        }),
    )
    .await
    {
        if let Some(h) = stderr_handle { h.abort(); }
        let _ = kill_process_tree(&mut child, &mut job).await;
        return Err(e);
    }

    let mut collector = ProcessEventCollector::new();
    let mut state = StreamParseState::default();
    let mut raw_stdout_lines = Vec::new();
    let mut reported_sid = false;
    let mut stdin_opt = Some(stdin);
    let mut stdout_opt = child.stdout.take();

    let wait_outcome = {
        let tracker_for_read = tracker.clone();
        let wd_for_read = wd_ctx.clone();
        let read_loop = async {
            if let Some(stdout) = stdout_opt.as_mut() {
                let mut lines = BufReader::new(ActiveStdout { pipe: stdout, tracker: &tracker_for_read }).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        raw_stdout_lines.push(line.clone());
                    }
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };

                    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if ev_type == "control_request" {
                        let req_id = val
                            .get("request_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let req = val.get("request").unwrap_or(&Value::Null);
                        let subtype = req.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
                        if subtype == "can_use_tool" && !req_id.is_empty() {
                            let tool_name = req
                                .get("tool_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool");
                            let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
                            let desc = req.get("description").and_then(|v| v.as_str());
                            let (summary, detail) = stream_parser::describe_approval_request(
                                tool_name, &input, desc, workdir,
                            );
                            let approved = hooks
                                .ask_approval(ApprovalPrompt {
                                    tool_name: tool_name.to_string(),
                                    summary,
                                    detail,
                                })
                                .await;
                            tracker_for_read.touch();
                            let resp_body = if approved {
                                json!({
                                    "behavior": "allow",
                                    "updatedInput": input
                                })
                            } else {
                                json!({
                                    "behavior": "deny",
                                    "message": "用户拒绝了该操作，请跳过该操作并继续。"
                                })
                            };
                            if let Some(ref mut sin) = stdin_opt {
                                let _ = write_json_line(
                                    sin,
                                    &json!({
                                        "type": "control_response",
                                        "response": {
                                            "subtype": "success",
                                            "request_id": req_id,
                                            "response": resp_body
                                        }
                                    }),
                                )
                                .await;
                            }
                        }
                        continue;
                    }

                    stream_parser::handle_claude_stream_json_line(
                        &val,
                        workdir,
                        &mut collector,
                        &mut state,
                        &mut |ev| {
                            tracker_for_read.touch();
                            wd_for_read.record_agent_event(&ev);
                            hooks.emit_event(ev);
                        },
                    );
                    if !reported_sid {
                        if let Some(ref sid) = state.native_session_id {
                            hooks.emit_native_session_id(sid);
                            reported_sid = true;
                        }
                    }

                    if state.saw_result_event { break; }
                }
            }
            Ok(())
        };
        read_protocol(&mut child, hooks, read_loop,
            monitor_step_health(tracker.clone(), policy, hooks.clone(), wd_ctx.clone(), job.as_ref())).await
    };
    drop(stdin_opt.take());
    #[cfg(windows)]
    if let Some(pipe) = stdout_opt.as_ref() { process_job::cancel_pipe_read(pipe); }
    let success = match wait_outcome {
        Ok(_) => {
            let exit = tokio::time::timeout(EXIT_DRAIN_TIMEOUT, child.wait()).await.ok().and_then(Result::ok);
            if exit.is_none() {
                kill_process_tree(&mut child, &mut job).await;
            } else if let Some(j) = job.as_mut() {
                j.disarm_and_close();
            }
            let reason = if exit.is_none() { "排空到期，清理进程" } else { "CLI 已退出" };
            hooks.emit_log(format!("[进程终态] claude：退出码 {:?}，退出原因 {reason}",
                child.try_wait().ok().flatten().and_then(|s| s.code())));
            exit.map_or(state.saw_result_event && state.final_response.is_some(), |s| s.success())
        }
        Err(reason) => {
            drop(stdin_opt);
            if let Some(h) = stderr_handle {
                h.abort();
            }
            let elapsed = tracker.elapsed();
            let killed_pid = kill_process_tree(&mut child, &mut job).await;
            return Err(format_stop_message(
                step_index,
                AgentKind::DeepSeek,
                reason,
                policy,
                elapsed,
                killed_pid,
            ));
        }
    };

    let stderr = match stderr_handle {
        Some(mut h) => match tokio::time::timeout(Duration::from_secs(3), &mut h).await {
            Ok(Ok(s)) => s,
            _ => {
                h.abort();
                String::new()
            }
        },
        None => String::new(),
    };

    let raw_stdout = raw_stdout_lines.join("\n");
    let (text, has_final_reply) = response_or_diagnostics(
        AgentKind::DeepSeek, state.final_response, state.last_assistant_text, None, &raw_stdout,
    );

    let mut process_events = collector.into_events();
    process_events.extend(wd_ctx.take_watchdog_events());

    Ok(SpawnOutput {
        has_final_reply,
        success: success && !state.is_error_result && !hooks.is_cancelled(),
        text: text.trim().to_string(),
        stderr,
        native_session_id: state.native_session_id,
        process_events,
        watchdog_notes: wd_ctx.take_action_notes(),
    })
}

// The session/prompt response confirms the last message with end_turn.
#[derive(Default)]
pub(crate) struct AcpReply {
    pub(crate) text: String,
    message_id: Option<String>,
    thought_id: Option<String>,
}

impl AcpReply {
    fn progress(&mut self, collector: &mut ProcessEventCollector, emit: &mut impl FnMut(ProcessEvent)) {
        if !self.text.is_empty() {
            let id = collector.next_id("agy-progress");
            collector.text(&id, ThoughtSource::Commentary, &self.text, false, ProcessEventStatus::Done, emit);
            self.text.clear();
        }
        self.message_id = None;
    }

    fn stream(&mut self, kind: &str, update: &Value, collector: &mut ProcessEventCollector,
              emit: &mut impl FnMut(ProcessEvent)) {
        let chunk = update.pointer("/content/text").and_then(Value::as_str).unwrap_or("");
        // agy emits a messageId per step. Only the last uninterrupted message can
        // be the reply. Usage/config notifications do not end a message.
        match kind {
            "agent_message_chunk" => {
                self.thought_id = None;
                collector.close_text(emit);
                let id = update["messageId"].as_str();
                if self.message_id.as_deref() != id {
                    self.progress(collector, emit);
                    self.message_id = id.map(str::to_owned);
                }
                self.text.push_str(chunk);
            }
            "agent_thought_chunk" => {
                self.progress(collector, emit);
                let id = self.thought_id.get_or_insert_with(|| collector.next_id("agy-text"));
                collector.text(id, ThoughtSource::NativeThought, chunk, true, ProcessEventStatus::Running, emit);
            }
            "tool_call" | "tool_call_update" | "user_message_chunk" | "plan" => {
                self.thought_id = None;
                collector.close_text(emit);
                self.progress(collector, emit);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn update(&mut self, kind: &str, update: &Value) {
        self.stream(kind, update, &mut ProcessEventCollector::new(), &mut |_| {});
    }

    pub(crate) fn verified(&self, response: &Value) -> bool {
        !self.text.trim().is_empty() && response["id"] == 4
            && response.get("method").is_none() && response.get("error").is_none()
            && response["result"]["stopReason"] == "end_turn"
    }
}

#[cfg(test)]
#[test]
fn acp_progress_stream_finishes_before_final_without_polluting_it() {
    let mut reply = AcpReply::default();
    let mut collector = ProcessEventCollector::new();
    let mut live = vec![];
    for update in [
        json!({"sessionUpdate":"agent_thought_chunk","messageId":"step-0","content":{"type":"text","text":"第一段\n"}}),
        json!({"sessionUpdate":"agent_thought_chunk","messageId":"step-0","content":{"type":"text","text":"第二段"}}),
        json!({"sessionUpdate":"agent_message_chunk","messageId":"step-1","content":{"type":"text","text":"进展"}}),
        json!({"sessionUpdate":"agent_message_chunk","messageId":"step-1","content":{"type":"text","text":"一次"}}),
        json!({"sessionUpdate":"tool_call","toolCallId":"call-1"}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"}),
        json!({"sessionUpdate":"agent_message_chunk","messageId":"step-3","content":{"type":"text","text":"结论"}}),
        json!({"sessionUpdate":"agent_message_chunk","messageId":"step-3","content":{"type":"text","text":"通过"}}),
        json!({"sessionUpdate":"usage_update","used":238,"size":65536}),
    ] {
        reply.stream(update["sessionUpdate"].as_str().unwrap(), &update, &mut collector, &mut |event| live.push(event));
    }
    assert!(reply.verified(&json!({"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}})));
    assert_eq!(reply.text, "结论通过");
    let events = collector.into_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].detail.as_deref(), Some("第一段\n第二段"));
    assert_eq!(events[1].detail.as_deref(), Some("进展一次"));
    assert_eq!(events[1].thought_source, Some(ThoughtSource::Commentary));
    assert!(live.iter().any(|e| e.status == ProcessEventStatus::Running));
    assert!(live.iter().any(|e| e.duration_ms.is_some()));
}

#[cfg(test)]
#[test]
fn mobile_acp_excludes_unfinished_and_mixed_messages() {
    let mut reply = AcpReply::default();
    let end = json!({"id":4,"result":{"stopReason":"end_turn"}});
    let chunk = json!({"messageId":"step-1","content":{"type":"text","text":"消息"}});
    assert!(!reply.verified(&end));
    reply.update("agent_message_chunk", &chunk);
    assert!(!reply.verified(&json!({"id":4,"result":{}})));
    assert!(!reply.verified(&json!({"id":3,"result":{"stopReason":"end_turn"}})));
    assert!(!reply.verified(&json!({"id":4,"error":{"code":-1},"result":{"stopReason":"end_turn"}})));
    assert!(reply.verified(&end));
    reply.update("tool_call", &Value::Null);
    assert!(!reply.verified(&end));
    reply.update("agent_message_chunk", &chunk);
    assert_eq!(reply.text, "消息");
    reply.update("agent_thought_chunk", &json!({"content":{"type":"text","text":"分析"}}));
    assert!(!reply.verified(&end));
}

/// Interactive streaming runner for Gemini via `agy acp` (JSON-RPC 2.0 over stdio).
#[allow(clippy::too_many_arguments)]
async fn spawn_agy_acp(
    step_index: usize,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    wd_ctx: WatchdogRunContext,
) -> Result<SpawnOutput, String> {
    let mut child = create_command(binary, spec, workdir)
        .spawn()
        .map_err(|e| format!("启动 agy acp 失败: {e}"))?;
    let mut job = child.id().and_then(ProcessJob::attach_pid);
    let tracker = ActivityTracker::new();

    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = kill_process_tree(&mut child, &mut job).await;
            return Err("无法打开 agy acp stdin 管道".to_string());
        }
    };

    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| spawn_stderr_reader(stderr, tracker.clone()));

    // Step 1: initialize
    if let Err(e) = write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false
                },
                "clientInfo": { "name": "harness", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await
    {
        if let Some(h) = stderr_handle { h.abort(); }
        let _ = kill_process_tree(&mut child, &mut job).await;
        return Err(e);
    }

    let mut collector = ProcessEventCollector::new();
    let mut session_id: Option<String> = None;
    let mut reply = AcpReply::default();
    let mut window = stream_parser::AcpWindow::default();
    let mut setup = AcpSetup::default();
    let mut prompt_sent = false;
    let mut prompt_succeeded = false;
    let mut has_final_reply = false;
    let mut rpc_error: Option<String> = None;
    let wd_str = workdir.display().to_string();
    let mut stdout_opt = child.stdout.take();
    let transcript_probe = Arc::new(std::sync::Mutex::new(AgyTranscriptProbe::new(spec)));
    let probe_interval = (policy.idle_timeout / 4).clamp(Duration::from_millis(100), Duration::from_secs(5));
    let probe_handle = {
        let probe_ref = transcript_probe.clone();
        let tracker_for_probe = tracker.clone();
        let wd_for_probe = wd_ctx.clone();
        let hooks_for_probe = hooks.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + probe_interval,
                probe_interval,
            );
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Ok(mut probe) = probe_ref.lock() {
                    probe.poll(
                        &tracker_for_probe,
                        &wd_for_probe,
                        &hooks_for_probe,
                        probe_interval.saturating_mul(2),
                    );
                }
            }
        })
    };

    let loop_outcome: Result<Result<(), String>, MonitorStopReason> = {
        let tracker_for_read = tracker.clone();
        let wd_for_read = wd_ctx.clone();
        let probe_for_read = transcript_probe.clone();
        let read_loop = async {
            if let Some(stdout) = stdout_opt.as_mut() {
                let mut lines = BufReader::new(ActiveStdout { pipe: stdout, tracker: &tracker_for_read }).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.is_empty() {
                        if let Ok(mut probe) = probe_for_read.lock() {
                            probe.on_stdout_activity();
                        }
                    }
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };

                    let method = val.get("method").and_then(|v| v.as_str());
                    let id_num = val.get("id").and_then(|v| v.as_i64());

                    // Server -> Client RPC requests (permission prompt)
                    if method == Some("session/request_permission") {
                        let req_id = val.get("id").cloned().unwrap_or(json!(0));
                        let params = val.get("params").unwrap_or(&Value::Null);
                        let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
                        let tool_name = tool_call
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool");
                        let tool_call_id = tool_call
                            .get("toolCallId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let args = tool_call
                            .get("args")
                            .or_else(|| tool_call.get("rawInput"))
                            .unwrap_or(&Value::Null);
                        let title = tool_call.get("title").and_then(|v| v.as_str());
                        let (summary, detail) = stream_parser::describe_approval_request(
                            tool_name, args, title, workdir,
                        );

                        let approved = spec.protocol == ProtocolMode::AgyAcpFull || hooks
                            .ask_approval(ApprovalPrompt {
                                tool_name: tool_name.to_string(),
                                summary,
                                detail,
                            })
                            .await;
                        tracker_for_read.touch();

                        let options = params
                            .get("options")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let wanted_kind = if approved { "allow_once" } else { "reject_once" };
                        let chosen_id = options
                            .iter()
                            .find(|o| o.get("kind").and_then(|k| k.as_str()) == Some(wanted_kind))
                            .and_then(|o| o.get("optionId").and_then(|x| x.as_str()))
                            .unwrap_or(if approved { "allow" } else { "deny" });

                        if !approved && !tool_call_id.is_empty() {
                            if let Some(ev) = collector.finish_tool_result(
                                tool_call_id,
                                Some("用户拒绝了该操作".to_string()),
                                true,
                                true,
                            ) {
                                wd_for_read.record_agent_event(&ev);
                                hooks.emit_event(ev);
                            }
                        }

                        let _ = write_json_line(
                            &mut stdin,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "outcome": {
                                        "outcome": "selected",
                                        "optionId": chosen_id
                                    }
                                }
                            }),
                        )
                        .await;
                        continue;
                    }

                    // Server -> Client notifications (session/update)
                    if method == Some("session/update") {
                        // Session setup can replay earlier messages before this prompt.
                        if !prompt_sent || val["params"]["sessionId"].as_str() != session_id.as_deref() {
                            continue;
                        }
                        let Some(upd) = val.get("params").and_then(|p| p.get("update")) else {
                            continue;
                        };
                        let upd_type = upd
                            .get("sessionUpdate")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if upd_type == "usage_update" && val.get("id").is_none() {
                            window.update(upd);
                            if let Some(sid) = session_id.as_deref().filter(|id| !id.is_empty()) {
                                hooks.emit_usage(window.current(sid));
                            }
                        }
                        if upd_type == "config_option_update" {
                            if acp_option(upd, "model").is_some() || acp_option(upd, "thought_level").is_some() {
                                let before = (setup.model.clone(), setup.effort.reported.clone());
                                setup.read_config(upd);
                                if before.0 != setup.model {
                                    window = Default::default();
                                }
                                if before.0 != setup.model || before.1 != setup.effort.reported {
                                    setup.record(spec, hooks, &wd_for_read);
                                }
                            }
                            continue;
                        }
                        reply.stream(upd_type, upd, &mut collector, &mut |event| {
                            wd_for_read.record_agent_event(&event);
                            hooks.emit_event(event);
                        });
                        match upd_type {
                            "tool_call" | "tool_call_update" => {
                                let call_id = upd
                                    .get("toolCallId")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| collector.next_id("agy-tc"));
                                let name = upd["name"].as_str().or_else(|| upd["kind"].as_str())
                                    .or_else(|| upd["title"].as_str()).unwrap_or("tool");
                                let args = upd
                                    .get("args")
                                    .or_else(|| upd.get("rawInput"))
                                    .unwrap_or(&Value::Null);
                                let st_str = upd.get("status").and_then(|v| v.as_str()).unwrap_or("");
                                let status = match st_str {
                                    "completed" => ProcessEventStatus::Done,
                                    "failed" | "error" => ProcessEventStatus::Error,
                                    "denied" | "cancelled" => ProcessEventStatus::Denied,
                                    _ => ProcessEventStatus::Running,
                                };
                                let output = upd
                                    .get("rawOutput")
                                    .and_then(|ro| ro.get("output").and_then(|v| v.as_str()))
                                    .or_else(|| upd["rawOutput"].as_str())
                                    .map(stream_parser::clean_agy_command_output)
                                    .or_else(|| upd["content"].as_array().map(|items| items.iter()
                                        .filter_map(|item| item.pointer("/content/text").and_then(Value::as_str))
                                        .collect::<Vec<_>>().join("\n")));
                                if upd_type == "tool_call_update" && status != ProcessEventStatus::Running {
                                    if let Some(event) = collector.finish_tool_result(&call_id, output.clone(),
                                        status == ProcessEventStatus::Error, status == ProcessEventStatus::Denied) {
                                        wd_for_read.record_agent_event(&event);
                                        hooks.emit_event(event);
                                        continue;
                                    }
                                }
                                let ev = stream_parser::build_tool_process_event(
                                    call_id, name, args, workdir, status, None, output,
                                );
                                let upserted = collector.upsert(ev);
                                wd_for_read.record_agent_event(&upserted);
                                hooks.emit_event(upserted);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Responses to our JSON-RPC requests
                    match id_num {
                        Some(1) => {
                            if let Some(err) = val.get("error") {
                                rpc_error = Some(format!("agy acp initialize 失败: {err}"));
                                break;
                            }
                            if let Some(ref rid) = spec.resume_session_id {
                                write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": 2,
                                        "method": "session/resume",
                                        "params": { "sessionId": rid, "cwd": wd_str, "mcpServers": [] }
                                    }),
                                )
                                .await?;
                            } else {
                                write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": 20,
                                        "method": "session/new",
                                        "params": { "cwd": wd_str, "mcpServers": [] }
                                    }),
                                )
                                .await?;
                            }
                        }
                        Some(id @ (2 | 20 | 3 | 5)) if !prompt_sent && method.is_none() => {
                            if let Some(err) = val.get("error") {
                                let action = match id {
                                    2 => "session/resume",
                                    20 => "session/new",
                                    3 => "选择模型",
                                    _ => "设置 thought_level",
                                };
                                rpc_error = Some(format!("agy acp {action} 失败: {err}"));
                                break;
                            }
                            let res = &val["result"];
                            if matches!(id, 2 | 20) {
                                let sid = res["sessionId"].as_str().or(spec.resume_session_id.as_deref())
                                    .unwrap_or_default();
                                if !sid.is_empty() {
                                    if let Ok(mut probe) = probe_for_read.lock() {
                                        probe.bind(sid);
                                    }
                                }
                                session_id = Some(sid.to_owned());
                            }
                            let sid = session_id.as_deref().unwrap_or_default();
                            let request = setup.next_request(id, sid, res, spec, hooks, &wd_for_read);
                            // Save the first handle before prompting, with the negotiated
                            // model when known. Refresh it after ACP model selection.
                            if matches!(id, 2 | 20) || request["method"] == "session/prompt" {
                                hooks.emit_native_session_id(sid);
                            }
                            write_json_line(&mut stdin, &request).await?;
                            prompt_sent = request["method"] == "session/prompt";
                        }
                        Some(4) if prompt_sent && method.is_none() => {
                            hooks.emit_usage(window.finish(session_id.as_deref().unwrap_or_default(), &val));
                            if let Some(err) = val.get("error") {
                                rpc_error = Some(format!("agy acp 执行失败: {err}"));
                            } else {
                                prompt_succeeded = true;
                                has_final_reply = reply.verified(&val);
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        };

        read_protocol(&mut child, hooks, read_loop,
            monitor_step_health(tracker.clone(), policy, hooks.clone(), wd_ctx.clone(), job.as_ref())).await
    };

    if !prompt_succeeded {
        reply.progress(&mut collector, &mut |event| hooks.emit_event(event));
    }
    collector.close_text(&mut |event| hooks.emit_event(event));
    probe_handle.abort();
    drop(stdin);
    #[cfg(windows)]
    if let Some(pipe) = stdout_opt.as_ref() { process_job::cancel_pipe_read(pipe); }
    let elapsed = tracker.elapsed();
    let killed_pid = kill_process_tree(&mut child, &mut job).await;
    let reason = if prompt_succeeded { "回合完成" } else { "回合未完成" };
    hooks.emit_log(format!("[进程终态] agy acp：退出码 {:?}，退出原因 {reason}",
        child.try_wait().ok().flatten().and_then(|s| s.code())));

    if let Err(reason) = loop_outcome {
        if let Some(h) = stderr_handle {
            h.abort();
        }
        return Err(format_stop_message(
            step_index,
            AgentKind::Gemini,
            reason,
            policy,
            elapsed,
            killed_pid,
        ));
    }
    if let Ok(Err(io_err)) = loop_outcome {
        if let Some(h) = stderr_handle {
            h.abort();
        }
        return Err(io_err);
    }

    let stderr = match stderr_handle {
        Some(mut h) => match tokio::time::timeout(Duration::from_secs(3), &mut h).await {
            Ok(Ok(s)) => s,
            _ => {
                h.abort();
                String::new()
            }
        },
        None => String::new(),
    };

    let mut process_events = collector.into_events();
    process_events.extend(wd_ctx.take_watchdog_events());
    let watchdog_notes = wd_ctx.take_action_notes();

    if !prompt_succeeded {
        let diagnostics = format!("{}\n{stderr}", rpc_error.as_deref().unwrap_or_default());
        if let Some(error) = gemini_quota_error(&diagnostics) {
            hooks.emit_log("[进程终态] agy acp：退出原因 额度耗尽或限流".into());
            return Err(error);
        }
    }

    if let Some(err) = rpc_error {
        return Ok(SpawnOutput {
            has_final_reply: false,
            success: false,
            text: err,
            stderr,
            native_session_id: session_id,
            process_events,
            watchdog_notes,
        });
    }

    Ok(SpawnOutput {
        has_final_reply,
        success: prompt_succeeded,
        text: reply.text.trim().to_string(),
        stderr,
        native_session_id: session_id,
        process_events,
        watchdog_notes,
    })
}

fn acp_variant(id: &str) -> Option<(&str, &str)> {
    let (model, level) = id.rsplit_once('-')?;
    crate::models::PROTOCOL_EFFORTS.contains(&level).then_some((model, level))
}

fn acp_level<'a>(requested: &str, levels: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let rank = crate::capabilities::effort_rank(requested);
    levels.filter(|level| crate::models::PROTOCOL_EFFORTS.contains(level))
        .filter(|level| crate::capabilities::effort_rank(level) <= rank)
        .max_by_key(|level| crate::capabilities::effort_rank(level))
}

// Older servers expose only model variants. Match a complete family name and
// a known level, never the first model sharing a prefix.
fn pick_acp_model_id(result: &Value, requested: Option<&str>, effort: &str) -> Option<String> {
    let available = result.pointer("/models/availableModels")?.as_array()?;
    let ids = available.iter().filter_map(|m| m["modelId"].as_str());
    let current = acp_reported_model(result);
    let model = requested.map(str::trim).filter(|m| !m.is_empty()).or_else(|| {
        current.as_deref().map(|id| acp_variant(id).map_or(id, |(base, _)| base))
    })?;
    let variants = ids.clone().filter_map(acp_variant)
        .filter(|(base, _)| base.eq_ignore_ascii_case(model)).map(|(_, level)| level);
    let desired = acp_level(effort, variants).map(|level| format!("{model}-{level}"));
    ids.clone().find(|id| id.eq_ignore_ascii_case(desired.as_deref().unwrap_or(model)))
        .map(str::to_owned)
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct AcpEffort {
    pub(crate) sent: Option<String>,
    pub(crate) reported: Option<String>,
}

#[derive(Default)]
struct AcpSetup {
    model: Option<String>,
    effort: AcpEffort,
}

impl AcpSetup {
    fn read_config(&mut self, res: &Value) {
        let model = acp_reported_model(res);
        self.effort.reported = acp_option(res, "thought_level")
            .and_then(|o| o["currentValue"].as_str())
            .or_else(|| model.as_deref().and_then(acp_variant).map(|(_, level)| level))
            .filter(|level| crate::models::PROTOCOL_EFFORTS.contains(level))
            .map(str::to_owned);
        if model.is_some() {
            self.model = model;
        }
    }

    fn record(&self, spec: &InvocationSpec, hooks: &StepHooks, ctx: &WatchdogRunContext) {
        *hooks.reported_model.lock().unwrap() = self.model.clone();
        *hooks.acp_effort.lock().unwrap() = Some(self.effort.clone());
        let requested = hooks.requested_effort.as_deref().unwrap_or(&spec.effective_effort);
        let sent = self.effort.sent.as_deref().map(|level| format!("ACP 下发 {level}"))
            .unwrap_or_else(|| "ACP 无法传递档位".into());
        let actual = self.effort.reported.as_deref().unwrap_or("执行端未提供");
        let label = format!("请求 {requested} · {sent} · 实际档位 {actual}");
        record_model_audit(hooks, ctx, format!("[ACP] {}；路由映射 {}；{label}",
            model_audit_note(spec, self.model.as_deref(), None), spec.effective_effort));
        if let Some(callback) = &hooks.on_execution_config {
            callback(Some(self.model.clone().unwrap_or_else(|| "执行端未提供".to_owned())), label, false);
        }
    }

    fn next_request(&mut self, id: i64, sid: &str, res: &Value, spec: &InvocationSpec,
                    hooks: &StepHooks, ctx: &WatchdogRunContext) -> Value {
        let set_option = |id: i64, key: &str, value: &str| json!({
            "jsonrpc":"2.0", "id":id, "method":"session/set_config_option",
            "params":{"sessionId":sid,"configId":key,"value":value}
        });
        if matches!(id, 2 | 20) {
            // The levels belong to the selected model. Read them again after switching.
            if let Some(model) = spec.effective_model.as_deref().and_then(|requested|
                acp_choices(res, "model").find(|v| v.eq_ignore_ascii_case(requested.trim()))) {
                return set_option(3, "model", model);
            }
            if spec.effective_model.is_some() || acp_option(res, "model").is_none() {
                if let Some(mid) = acp_model_selection(res, spec, hooks, ctx) {
                    self.effort.sent = acp_variant(&mid).map(|(_, level)| level.to_owned());
                    return json!({"jsonrpc":"2.0","id":3,"method":"session/set_model",
                        "params":{"sessionId":sid,"modelId":mid}});
                }
            }
        }

        // An empty set_model acknowledgement reports neither model nor level.
        self.read_config(res);
        if id != 5 {
            if let Some(level) = acp_level(&spec.effective_effort, acp_choices(res, "thought_level")) {
                self.effort.sent = Some(level.to_owned());
                return set_option(5, "thought_level", level);
            }
        }
        self.record(spec, hooks, ctx);
        let text = spec.stdin_prompt.as_deref().unwrap_or("");
        let prompt = match self.effort.reported.as_deref() {
            Some(actual) => format!("本次会话实际生效档位：{actual}\n{text}"),
            None => text.to_owned(),
        };
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{
            "sessionId":sid,"prompt":[{"type":"text","text":model_context(&prompt, self.model.as_deref())}]
        }})
    }
}

/// Interactive streaming runner for GPT via `codex app-server --stdio` (JSON-RPC 2.0 over stdio).
#[allow(clippy::too_many_arguments)]
async fn spawn_codex_app_server(
    step_index: usize,
    binary: &Path,
    spec: &InvocationSpec,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    wd_ctx: WatchdogRunContext,
) -> Result<SpawnOutput, String> {
    let mut child = hooks.with_account_enabled(|| {
        create_command(binary, spec, workdir).spawn()
            .map_err(|e| format!("启动 codex app-server 失败: {e}"))
    })?;
    let mut job = child.id().and_then(ProcessJob::attach_pid);
    let tracker = ActivityTracker::new();

    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = kill_process_tree(&mut child, &mut job).await;
            return Err("无法打开 codex app-server stdin 管道".to_string());
        }
    };

    let mut stderr_pipe = child.stderr.take();
    let mut stderr_bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut exit_status = None;
    let mut drain_deadline = None;

    if let Err(e) = write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": { "name": "harness", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": false }
            }
        }),
    )
    .await
    {
        let _ = kill_process_tree(&mut child, &mut job).await;
        return Err(e);
    }

    let mut collector = ProcessEventCollector::new();
    let mut thread_id: Option<String> = None;
    let mut trace: Option<CodexTrace> = None;
    let mut turn_id: Option<String> = None;
    let mut context_completed = false;
    let mut compactions = 0;
    let mut last_update = None;
    let mut previous_updates = Vec::new();
    let mut cursor = TraceCursor::default();
    let mut exceeded = false;
    let mut reply = CodexReply::default();
    let mut turn_succeeded = false;
    let mut rpc_error: Option<String> = None;
    let wd_str = workdir.display().to_string();
    let prompt_text = spec.stdin_prompt.as_deref().unwrap_or("").to_string();
    let mut stdout_opt = child.stdout.take();

    let loop_outcome: Result<Result<(), String>, MonitorStopReason> = {
        let tracker_for_read = tracker.clone();
        let wd_for_read = wd_ctx.clone();
        let read_loop = async {
            if let Some(stdout) = stdout_opt.as_mut() {
                let mut lines = BufReader::new(ActiveStdout { pipe: stdout, tracker: &tracker_for_read }).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };

                    let method = val.get("method").and_then(|v| v.as_str());
                    let id_val = val.get("id");

                    // Handle server -> client approval requests
                    if let Some(m) = method {
                        if id_val.is_some() {
                            let req_id = id_val.cloned().unwrap_or(json!(0));
                            let params = val.get("params").unwrap_or(&Value::Null);
                            match m {
                                "item/commandExecution/requestApproval" | "execCommandApproval" => {
                                    let cmd_str = params
                                        .get("command")
                                        .and_then(|v| v.as_str())
                                        .or_else(|| params.get("reason").and_then(|v| v.as_str()))
                                        .unwrap_or("");
                                    let (summary, detail) =
                                        stream_parser::describe_approval_request(
                                            "commandExecution",
                                            &json!({ "command": cmd_str }),
                                            params.get("reason").and_then(|v| v.as_str()),
                                            workdir,
                                        );
                                    let approved = hooks
                                        .ask_approval(ApprovalPrompt {
                                            tool_name: "commandExecution".to_string(),
                                            summary,
                                            detail,
                                        })
                                        .await;
                                    tracker_for_read.touch();
                                    let decision = if approved { "accept" } else { "decline" };
                                    if !approved {
                                        if let Some(item_id) =
                                            params.get("itemId").and_then(|v| v.as_str())
                                        {
                                            if let Some(ev) = collector.finish_tool_result(
                                                item_id,
                                                Some("用户拒绝了该命令".to_string()),
                                                true,
                                                true,
                                            ) {
                                                wd_for_read.record_agent_event(&ev);
                                                hooks.emit_event(ev);
                                            }
                                        }
                                    }
                                    let _ = write_json_line(
                                        &mut stdin,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "result": { "decision": decision }
                                        }),
                                    )
                                    .await;
                                    continue;
                                }
                                "item/fileChange/requestApproval" | "applyPatchApproval" => {
                                    let reason = params
                                        .get("reason")
                                        .and_then(|v| v.as_str())
                                        .or_else(|| {
                                            params.get("grantRoot").and_then(|v| v.as_str())
                                        })
                                        .unwrap_or("修改工作区文件");
                                    let (summary, detail) =
                                        stream_parser::describe_approval_request(
                                            "fileChange",
                                            &json!({ "path": params.get("grantRoot").and_then(|v| v.as_str()).unwrap_or("") }),
                                            Some(reason),
                                            workdir,
                                        );
                                    let approved = hooks
                                        .ask_approval(ApprovalPrompt {
                                            tool_name: "fileChange".to_string(),
                                            summary,
                                            detail,
                                        })
                                        .await;
                                    tracker_for_read.touch();
                                    let decision = if approved { "accept" } else { "decline" };
                                    if !approved {
                                        if let Some(item_id) =
                                            params.get("itemId").and_then(|v| v.as_str())
                                        {
                                            if let Some(ev) = collector.finish_tool_result(
                                                item_id,
                                                Some("用户拒绝了文件修改".to_string()),
                                                true,
                                                true,
                                            ) {
                                                wd_for_read.record_agent_event(&ev);
                                                hooks.emit_event(ev);
                                            }
                                        }
                                    }
                                    let _ = write_json_line(
                                        &mut stdin,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "result": { "decision": decision }
                                        }),
                                    )
                                    .await;
                                    continue;
                                }
                                "item/permissions/requestApproval" => {
                                    let reason = params
                                        .get("reason")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("请求额外权限");
                                    let approved = hooks
                                        .ask_approval(ApprovalPrompt {
                                            tool_name: "permissions".to_string(),
                                            summary: format!("请求额外权限：{reason}"),
                                            detail: reason.to_string(),
                                        })
                                        .await;
                                    tracker_for_read.touch();
                                    let perms = if approved {
                                        params
                                            .get("permissions")
                                            .cloned()
                                            .unwrap_or_else(|| json!({}))
                                    } else {
                                        json!({})
                                    };
                                    let _ = write_json_line(
                                        &mut stdin,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "result": { "permissions": perms, "scope": "turn" }
                                        }),
                                    )
                                    .await;
                                    continue;
                                }
                                _ => {}
                            }
                        }

                        // Server -> Client notifications
                        let params = val.get("params").unwrap_or(&Value::Null);
                        if thread_id.as_deref().is_some_and(|tid| !tid.is_empty() && params["threadId"] == tid)
                            && turn_id.as_deref().is_some_and(|id| !id.is_empty() &&
                                (params["turnId"] == id || params["turn"]["id"] == id))
                        {
                            if m == "turn/completed" && params["turn"]["status"] == "completed"
                                && params["turn"]["error"].is_null() && params["turn"]["id"] == turn_id.as_deref().unwrap()
                            {
                                context_completed = true;
                            }
                            if (m == "error" && stream_parser::window_exceeded(&params["error"]))
                                || (m == "turn/completed" && stream_parser::window_exceeded(&params["turn"]["error"]))
                            {
                                exceeded = true;
                                hooks.emit_usage(ContextUsageSnapshot::unknown(AgentKind::Gpt, "context_window_exceeded"));
                            } else if !exceeded && m == "item/started" && params["item"]["type"] == "contextCompaction" {
                                compactions += 1;
                                last_update = None;
                                previous_updates.clear();
                                hooks.emit_usage(ContextUsageSnapshot::unknown(AgentKind::Gpt, "compacting"));
                            } else if !exceeded && matches!(m, "model/rerouted" | "error") {
                                trace = None;
                                last_update = None;
                                previous_updates.clear();
                                hooks.emit_usage(ContextUsageSnapshot::unknown(AgentKind::Gpt, "retry"));
                            } else if !exceeded && m == "thread/tokenUsage/updated" {
                                let update = &params["tokenUsage"];
                                if last_update.as_ref() != Some(update) {
                                    if let Some(old) = last_update.replace(update.clone()) {
                                        if trace.is_some() { previous_updates.push(old); }
                                    }
                                    let Some(thread) = thread_id.as_deref() else { continue };
                                    let before = cursor.window.as_ref().map(|w| w.reading.clone());
                                    let reading = trace.as_ref().and_then(|t| t.snapshot(
                                        &mut cursor, thread, turn_id.as_deref(),
                                        hooks.reported_model.lock().unwrap().clone(), compactions,
                                    ));
                                    if let Some(usage) = reading.as_ref().filter(|u| CodexTrace::matches_update(u, update)) {
                                        hooks.emit_usage(usage.clone());
                                    } else if !cursor.invalid && cursor.compactions >= compactions
                                        && cursor.window.as_ref().is_none_or(|w| !w.reading.compacted
                                            && w.reading.reason_code.as_deref() != Some("context_window_exceeded"))
                                        && params["turnId"].as_str() == turn_id.as_deref()
                                        && reading.as_ref().is_none_or(|u| CodexTrace::behind_update(
                                            u, before.as_ref(), &previous_updates, update))
                                    {
                                        if let Some(usage) = ContextUsageSnapshot::app_window(thread, update) {
                                            hooks.emit_usage(usage);
                                        }
                                    }
                                }
                            }
                        }
                        match m {
                            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" | "item/reasoning/summaryPartAdded" => {
                                collector.codex_delta(m, params, &mut |ev| {
                                    wd_for_read.record_agent_event(&ev);
                                    hooks.emit_event(ev);
                                });
                            }
                            "item/agentMessage/delta" => {
                                let id = params["itemId"].as_str().unwrap_or("cx-message");
                                let delta = params["delta"].as_str().unwrap_or_default();
                                let mut message = params.clone();
                                if message["phase"].is_null() && reply.commentary.contains(id) {
                                    message["phase"] = json!("commentary");
                                }
                                collector.codex_message(id, &message, delta, true, ProcessEventStatus::Running, &mut |ev| {
                                    wd_for_read.record_agent_event(&ev);
                                    hooks.emit_event(ev);
                                });
                            }
                            "item/started" | "item/completed" => {
                                let is_completed = m == "item/completed";
                                if let Some(item) = params.get("item") {
                                    handle_codex_app_item(
                                        item,
                                        is_completed,
                                        workdir,
                                        &mut collector,
                                        &mut reply,
                                        hooks,
                                        &wd_for_read,
                                    );
                                }
                            }
                            "turn/completed" => {
                                let turn = params.get("turn").unwrap_or(&Value::Null);
                                let st = turn.get("status").and_then(|v| v.as_str()).unwrap_or("");
                                hooks.emit_log(format!("[协议终态] codex turn/completed：status={st}；error={}", turn.get("error").unwrap_or(&Value::Null)));
                                if st != "completed" {
                                    collector.before_action(&mut |ev| hooks.emit_event(ev));
                                }
                                collector.codex_turn_text(turn, &mut |ev| {
                                    wd_for_read.record_agent_event(&ev);
                                    hooks.emit_event(ev);
                                });
                                if st == "completed" && turn["error"].is_null() {
                                    turn_succeeded = true;
                                    reply.completed_turn(turn);
                                } else {
                                    let err_msg = turn
                                        .get("error")
                                        .and_then(|e| e.get("message").and_then(|x| x.as_str()))
                                        .unwrap_or("Codex turn 未完成");
                                    rpc_error = Some(if spec.envs.contains_key("CODEX_HOME") {
                                        turn.get("error").unwrap_or(&Value::Null).to_string()
                                    } else { err_msg.to_string() });
                                }
                                break;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Responses to our client requests
                    match id_val.and_then(|v| v.as_i64()) {
                        Some(1) => {
                            if let Some(err) = val.get("error") {
                                rpc_error = Some(format!("codex app-server initialize 失败: {err}"));
                                break;
                            }
                            write_json_line(
                                &mut stdin,
                                &json!({ "jsonrpc": "2.0", "method": "initialized" }),
                            )
                            .await?;

                            let mut thread_params = json!({
                                "cwd": wd_str,
                                "approvalPolicy": "untrusted",
                                "sandbox": "workspace-write"
                            });
                            if let Some(ref m) = spec.effective_model {
                                if !m.trim().is_empty() {
                                    thread_params["model"] = json!(m.trim());
                                }
                            }
                            hooks.with_account_enabled(|| Ok(()))?;
                            if let Some(ref rid) = spec.resume_session_id {
                                thread_params["threadId"] = json!(rid);
                                write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": 2,
                                        "method": "thread/resume",
                                        "params": thread_params
                                    }),
                                )
                                .await?;
                            } else {
                                write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": 2,
                                        "method": "thread/start",
                                        "params": thread_params
                                    }),
                                )
                                .await?;
                            }
                        }
                        Some(2) => {
                            if let Some(err) = val.get("error") {
                                rpc_error = Some(format!("codex thread 启动/续接失败: {err}"));
                                break;
                            }
                            let tid = val
                                .get("result")
                                .and_then(|r| r.get("thread"))
                                .and_then(|t| t.get("id"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .or_else(|| spec.resume_session_id.clone())
                                .unwrap_or_default();
                            thread_id = Some(tid.clone());

                            let actual_model = codex_response_model(&val);
                            *hooks.reported_model.lock().unwrap()=actual_model.map(str::to_owned);
                            hooks.emit_native_session_id(&tid);
                            record_model_audit(hooks, &wd_for_read,
                                model_audit_note(spec, actual_model, None));
                            let mut input_items =
                                vec![json!({ "type": "text", "text": model_context(&prompt_text, actual_model) })];
                            for img in &spec.image_paths {
                                input_items.push(json!({
                                    "type": "localImage",
                                    "path": img.display().to_string()
                                }));
                            }
                            let mut turn_params = json!({
                                "threadId": tid,
                                "cwd": wd_str,
                                "approvalPolicy": "untrusted",
                                "effort": spec.effective_effort,
                                "input": input_items
                            });
                            if let Some(ref m) = spec.effective_model {
                                if !m.trim().is_empty() {
                                    turn_params["model"] = json!(m.trim());
                                }
                            }
                            hooks.with_account_enabled(|| Ok(()))?;
                            trace = CodexTrace::start(spec, hooks);
                            write_json_line(
                                &mut stdin,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": 3,
                                    "method": "turn/start",
                                    "params": turn_params
                                }),
                            )
                            .await?;
                        }
                        Some(3) => {
                            if let Some(err) = val.get("error") {
                                rpc_error = Some(format!("codex turn/start 失败: {err}"));
                                break;
                            }
                            turn_id = val["result"]["turn"]["id"].as_str().map(str::to_owned);
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        };

        let monitor = monitor_step_health(tracker.clone(), policy, hooks.clone(), wd_ctx.clone(), job.as_ref());
        tokio::pin!(read_loop, monitor);
        loop {
            tokio::select! {
                biased;
                cancel = hooks.wait_cancelled() => break Err(match cancel {
                    CancelReason::ManualInterrupt => MonitorStopReason::UserInterrupted,
                    CancelReason::PreemptedByLocalMessage => MonitorStopReason::PreemptedByLocalMessage,
                }),
                exit = wait_for_cli_exit(&mut child), if exit_status.is_none() => match exit {
                    Ok(status) => {
                        exit_status = Some(status);
                        drain_deadline = Some(tokio::time::Instant::now() + EXIT_DRAIN_TIMEOUT);
                        hooks.emit_log(format!("[Codex 收尾] app-server 退出码 {:?}，停止 watchdog，排空上限 {}",
                            status.code(), format_duration_zh(EXIT_DRAIN_TIMEOUT)));
                    }
                    Err(e) => break Ok(Err(format!("等待 codex app-server 退出失败: {e}"))),
                },
                reason = &mut monitor, if exit_status.is_none() => break Err(reason),
                _ = async { tokio::time::sleep_until(drain_deadline.unwrap()).await }, if drain_deadline.is_some() => break Ok(Ok(())),
                res = &mut read_loop => break Ok(res),
                read = async { stderr_pipe.as_mut().unwrap().read(&mut chunk).await }, if stderr_pipe.is_some() => match read {
                    Ok(0) | Err(_) => stderr_pipe = None,
                    Ok(n) => {
                        tracker.touch();
                        stderr_bytes.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    };

    if !turn_succeeded { collector.before_action(&mut |event| hooks.emit_event(event)); }
    else { collector.close_text(&mut |event| hooks.emit_event(event)); }
    if turn_succeeded && context_completed && !exceeded && !hooks.is_cancelled() && !exit_status.is_some_and(|s| !s.success()) {
        if let (Some(trace), Some(thread), Some(turn)) = (trace, thread_id.as_deref(), turn_id.as_deref()) {
            let model = hooks.reported_model.lock().unwrap().clone();
            if let Some(usage) = trace.snapshot(&mut cursor, thread, Some(turn), model, compactions) {
                if usage.used_tokens.is_some() && last_update.as_ref().is_some_and(|u| !CodexTrace::matches_update(&usage,u)) {
                    hooks.emit_usage(ContextUsageSnapshot::unknown(AgentKind::Gpt, "unverified_source"));
                } else if usage.used_tokens.is_some() || usage.compacted || last_update.is_none() {
                    hooks.emit_usage(usage);
                }
            }
        }
    }
    drop(stdin);
    let elapsed = tracker.elapsed();
    let killed_pid = if exit_status.is_some() {
        #[cfg(windows)]
        if let Some(pipe) = stdout_opt.as_ref() { process_job::cancel_pipe_read(pipe); }
        if let Some(j) = job.as_mut() { j.disarm_and_close(); }
        None
    } else {
        kill_process_tree(&mut child, &mut job).await
    };

    if let Err(reason) = loop_outcome {
        return Err(format_stop_message(
            step_index,
            AgentKind::Gpt,
            reason,
            policy,
            elapsed,
            killed_pid,
        ));
    }
    drain_cli_stderr(stderr_pipe, &mut stderr_bytes, drain_deadline, hooks).await;
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    if let Ok(Err(ref io_err)) = loop_outcome {
        rpc_error = Some(io_err.clone());
    }
    let code = child.try_wait().ok().flatten().and_then(|s| s.code());
    if turn_succeeded && !exit_status.is_some_and(|s| !s.success()) {
        hooks.emit_log(format!("[进程终态] codex app-server：退出码 {code:?}，退出原因 回合完成，关闭服务"));
    } else {
        let diagnostics = format!("{}\n{stderr}", rpc_error.as_deref().unwrap_or_default());
        let classification = codex_exit_reason(&diagnostics);
        let reason = classification.unwrap_or("app-server 异常结束");
        hooks.emit_log(format!("[进程终态] codex app-server：退出码 {code:?}，退出原因 {reason}"));
        if spec.envs.contains_key("CODEX_HOME") {
            if let Some(error) = codex_account_error(&diagnostics) { return Err(error); }
        }
        if classification.is_some() || (exit_status.is_some() && rpc_error.is_none()) {
            return Err(format!("{CODEX_FINISH_ERROR_PREFIX}{reason}：{}", truncate_log(&diagnostics, 600)));
        }
    }
    if let Ok(Err(io_err)) = loop_outcome {
        return Err(io_err);
    }

    let mut process_events = collector.into_events();
    process_events.extend(wd_ctx.take_watchdog_events());
    let watchdog_notes = wd_ctx.take_action_notes();

    if let Some(err) = rpc_error {
        return Ok(SpawnOutput {
            has_final_reply: false,
            success: false,
            text: err,
            stderr,
            native_session_id: thread_id,
            process_events,
            watchdog_notes,
        });
    }

    let (mut text, has_final_reply) = reply.finish(turn_succeeded);
    if !has_final_reply && process_events.iter().any(|ev| {
        ev.thought_source == Some(ThoughtSource::Commentary) && ev.detail.as_deref().map(str::trim) == Some(&text)
    }) {
        text.clear();
    }
    Ok(SpawnOutput {
        has_final_reply,
        success: turn_succeeded,
        text,
        stderr,
        native_session_id: thread_id,
        process_events,
        watchdog_notes,
    })
}

#[derive(Default)]
pub(crate) struct CodexReply {
    commentary: std::collections::HashSet<String>,
    final_text: Option<String>,
    last_text: Option<String>,
}

impl CodexReply {
    pub(crate) fn completed_item(&mut self, item: &Value) {
        if item["type"] != "agentMessage" || item["phase"] == "commentary"
            || item["id"].as_str().is_some_and(|id| self.commentary.contains(id)) {
            return;
        }
        let Some(text) = item["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) else {
            return;
        };
        if stream_parser::is_codex_final_message(item) {
            self.final_text = Some(text.to_owned());
        }
        self.last_text = Some(text.to_owned());
    }

    pub(crate) fn completed_turn(&mut self, turn: &Value) {
        if let Some(items) = turn["items"].as_array() {
            for item in items {
                self.completed_item(item);
            }
        }
    }

    pub(crate) fn finish(self, succeeded: bool) -> (String, bool) {
        let verified = succeeded && self.final_text.is_some();
        (self.final_text.or(self.last_text).unwrap_or_default(), verified)
    }
}

fn handle_codex_app_item(
    item: &Value,
    is_completed: bool,
    workdir: &Path,
    collector: &mut ProcessEventCollector,
    reply: &mut CodexReply,
    hooks: &StepHooks,
    wd_ctx: &WatchdogRunContext,
) {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let item_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| collector.next_id("cx"));

    let status = if !is_completed {
        ProcessEventStatus::Running
    } else if item
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s == "failed" || s == "declined")
        .unwrap_or(false)
    {
        if item.get("status").and_then(|v| v.as_str()) == Some("declined") {
            ProcessEventStatus::Denied
        } else {
            ProcessEventStatus::Error
        }
    } else {
        ProcessEventStatus::Done
    };

    let mut emit = |event| {
        wd_ctx.record_agent_event(&event);
        hooks.emit_event(event);
    };
    if !matches!(item_type, "agentMessage" | "reasoning") { collector.before_action(&mut emit); }
    match item_type {
        "agentMessage" => {
            if item["phase"] == "commentary" { reply.commentary.insert(item_id.clone()); }
            collector.codex_message(&item_id, item, item["text"].as_str().unwrap_or_default(), false, status, &mut emit);
            if is_completed && !reply.commentary.contains(&item_id) { reply.completed_item(item); }
        }
        "reasoning" => collector.codex_reasoning(&item_id, item, status, &mut emit),
        "commandExecution" => {
            let raw_cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let clean_cmd = stream_parser::clean_shell_command(raw_cmd);
            let duration_ms = item
                .get("durationMs")
                .and_then(|v| v.as_i64())
                .and_then(|d| u64::try_from(d).ok());
            let mut detail_lines = Vec::new();
            if !clean_cmd.is_empty() {
                detail_lines.push(format!("$ {clean_cmd}"));
            }
            if let Some(code) = item.get("exitCode").and_then(|v| v.as_i64()) {
                detail_lines.push(format!("exit code: {code}"));
            }
            if let Some(out) = item
                .get("aggregatedOutput")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                detail_lines.push(out.to_owned());
            }
            let ev = ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
                id: item_id,
                kind: ProcessEventKind::Command,
                title: format!(
                    "Ran command: {}",
                    stream_parser::truncate_chars(&clean_cmd, 90)
                ),
                detail: if detail_lines.is_empty() {
                    None
                } else {
                    Some(detail_lines.join("\n"))
                },
                status,
                duration_ms,
                timestamp: stream_parser::now_hms(),
            };
            let upserted = collector.upsert(ev);
            wd_ctx.record_agent_event(&upserted);
            hooks.emit_event(upserted);
        }
        "fileChange" => {
            let mut paths = Vec::new();
            let mut detail_lines = Vec::new();
            if let Some(changes) = item.get("changes").and_then(|v| v.as_array()) {
                for ch in changes {
                    if let Some(p) = ch.get("path").and_then(|v| v.as_str()) {
                        let sp = stream_parser::short_path(p, workdir);
                        let kind = ch
                            .get("kind")
                            .and_then(|k| k.get("type").and_then(|t| t.as_str()).or_else(|| k.as_str()))
                            .unwrap_or("update");
                        paths.push(sp);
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
                timestamp: stream_parser::now_hms(),
            };
            let upserted = collector.upsert(ev);
            wd_ctx.record_agent_event(&upserted);
            hooks.emit_event(upserted);
        }
        "imageGeneration" => {
            let saved_path = item
                .get("savedPath")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let revised = item
                .get("revisedPrompt")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let title = if let Some(ref p) = saved_path {
                format!("Generated image {}", stream_parser::short_path(p, workdir))
            } else {
                "Generated image".to_string()
            };
            let mut detail_parts = Vec::new();
            if let Some(p) = saved_path {
                detail_parts.push(p);
            }
            if let Some(rp) = revised {
                detail_parts.push(stream_parser::truncate_chars(&rp, 400));
            }
            let ev = ProcessEvent {
                seq: None, thought_source: None, summary_line: None,
                id: item_id,
                kind: ProcessEventKind::ToolCall,
                title,
                detail: if detail_parts.is_empty() {
                    None
                } else {
                    Some(detail_parts.join("\n"))
                },
                status,
                duration_ms: None,
                timestamp: stream_parser::now_hms(),
            };
            let upserted = collector.upsert(ev);
            wd_ctx.record_agent_event(&upserted);
            hooks.emit_event(upserted);
        }
        "mcpToolCall" | "webSearch" => {
            let name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or(item_type);
            let query = item.get("query").and_then(|v| v.as_str());
            let title = if let Some(q) = query {
                format!("Searched: {}", stream_parser::truncate_chars(q, 80))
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
                timestamp: stream_parser::now_hms(),
            };
            let upserted = collector.upsert(ev);
            wd_ctx.record_agent_event(&upserted);
            hooks.emit_event(upserted);
        }
        _ => {}
    }
}

// Preserve desktop fallbacks, but do not export unverified stdout or stderr as a reply.
fn response_or_diagnostics(
    agent: AgentKind,
    final_response: Option<String>,
    last: Option<String>,
    output_file: Option<String>,
    raw: &str,
) -> (String, bool) {
    if agent == AgentKind::Gpt {
        // The last-message file alone carries no phase. Check the actual desktop text.
        let text = output_file.or(last);
        let verified = final_response.as_deref().is_some_and(|s| {
            !s.trim().is_empty() && text.as_deref() == Some(s)
        });
        return (text.unwrap_or_else(|| parse_cli_structured_output(agent, raw, None).0), verified);
    }
    let verified = final_response.as_ref().is_some_and(|s| !s.trim().is_empty());
    let text = final_response.or(last).unwrap_or_else(|| parse_cli_structured_output(agent, raw, None).0);
    (text, verified)
}

#[cfg(test)]
#[test]
fn mobile_result_excludes_cli_fallbacks() {
    for agent in AgentKind::all() {
        let raw = r#"{"type":"tool_use","command":"DO_NOT_SEND"}"#;
        assert_eq!(response_or_diagnostics(agent, None, None, None, raw), (raw.into(), false));
        assert!(!response_or_diagnostics(agent, Some(" ".into()), None, None, raw).1);
        assert_eq!(response_or_diagnostics(agent, None, Some("进度".into()), None, raw), ("进度".into(), false));
        assert_eq!(response_or_diagnostics(agent, Some("完成".into()), Some("完成".into()), None, raw), ("完成".into(), true));
    }
}

#[cfg(test)]
#[test]
fn mobile_codex_exec_requires_verified_phase_and_matching_text() {
    for (phase, file, expected) in [
        (Value::Null, "消息", false),
        (json!("commentary"), "消息", false),
        (json!("final_answer"), "其他内容", false),
        (json!("final_answer"), "消息", true),
    ] {
        let mut state = crate::stream_parser::StreamParseState::default();
        let event = json!({"type":"item.completed","item":{"type":"agent_message","phase":phase,"text":"消息"}});
        crate::stream_parser::handle_codex_exec_json_line(
            &event, Path::new("."), &mut ProcessEventCollector::new(), &mut state, &mut |_| {},
        );
        assert_eq!(response_or_diagnostics(
            AgentKind::Gpt, state.final_response, state.last_assistant_text, Some(file.into()), "",
        ), (file.to_owned(), expected));
    }
}

/// Parse structured JSON / JSONL outputs from agy, codex, and claude to extract
/// both the clean response text and the native conversation/thread/session ID.
pub fn parse_cli_structured_output(
    agent: AgentKind,
    raw_stdout: &str,
    codex_file_text: Option<&str>,
) -> (String, Option<String>) {
    match agent {
        AgentKind::Gemini => {
            if let Some(val) = parse_last_json_object(raw_stdout) {
                let sid = val
                    .get("conversation_id")
                    .or_else(|| val.get("session_id"))
                    .or_else(|| val.get("result").and_then(|r| r.get("conversation_id")))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(resp) = val
                    .get("response")
                    .or_else(|| val.get("result").and_then(|r| r.get("response")))
                    .or_else(|| val.get("result"))
                    .and_then(|v| v.as_str())
                {
                    return (resp.trim().to_string(), sid);
                }
                return (raw_stdout.to_string(), sid);
            }
            (raw_stdout.to_string(), None)
        }
        AgentKind::Gpt => {
            let mut thread_id: Option<String> = None;
            let mut last_agent_msg: Option<String> = None;
            for line in raw_stdout.lines() {
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    if thread_id.is_none() {
                        if let Some(tid) = val
                            .get("thread_id")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                        {
                            thread_id = Some(tid);
                        }
                    }
                    if let Some(item) = val.get("item") {
                        let is_agent_msg = item
                            .get("type")
                            .and_then(|v| v.as_str())
                            .map(|t| t == "agent_message")
                            .unwrap_or(false);
                        if is_agent_msg {
                            if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                                let t = txt.trim();
                                if !t.is_empty() {
                                    last_agent_msg = Some(t.to_string());
                                }
                            }
                        }
                    }
                }
            }
            let text = codex_file_text
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or(last_agent_msg)
                .unwrap_or_else(|| raw_stdout.to_string());
            (text, thread_id)
        }
        AgentKind::DeepSeek => {
            if let Some(val) = parse_last_json_object(raw_stdout) {
                let sid = val
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(resp) = val.get("result").and_then(|v| v.as_str()) {
                    return (resp.trim().to_string(), sid);
                }
                return (raw_stdout.to_string(), sid);
            }
            (raw_stdout.to_string(), None)
        }
    }
}

fn parse_last_json_object(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if val.is_object() {
            return Some(val);
        }
    }
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if l.starts_with('{') && l.ends_with('}') {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(l) {
                if val.is_object() {
                    return Some(val);
                }
            }
        }
    }
    None
}

/// Backward-compatible wrapper without live hooks (used by existing tests).
pub async fn run_step<F>(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    exec_ctx: &StepExecutionContext,
    config: &AppConfig,
    workdir: &Path,
    log: F,
) -> Result<AgentRunResult, String>
where
    F: FnMut(String),
{
    run_step_with_hooks(
        task,
        step,
        previous_outputs,
        exec_ctx,
        config,
        workdir,
        &StepHooks::default(),
        log,
    )
    .await
}

/// Execute one task step using the mapped local CLI tool with default activity timeout policy
/// (10-minute inactivity timeout + 120-minute max duration cap).
#[allow(clippy::too_many_arguments)]
pub async fn run_step_with_hooks<F>(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    exec_ctx: &StepExecutionContext,
    config: &AppConfig,
    workdir: &Path,
    hooks: &StepHooks,
    log: F,
) -> Result<AgentRunResult, String>
where
    F: FnMut(String),
{
    run_step_with_hooks_and_policy(
        task,
        step,
        previous_outputs,
        exec_ctx,
        config,
        workdir,
        hooks,
        StepTimeoutPolicy::default(),
        log,
    )
    .await
}

/// Execute one task step with streaming process events, optional interactive approval prompts,
/// activity-based timeout + process-tree termination, native session resume, shared context fallback,
/// multimodal attachments, and model/effort fallback support.
#[allow(clippy::too_many_arguments)]
pub async fn run_step_with_hooks_and_policy<F>(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    exec_ctx: &StepExecutionContext,
    config: &AppConfig,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    mut log: F,
) -> Result<AgentRunResult, String>
where
    F: FnMut(String),
{
    if step.agent == AgentKind::Gemini {
        let log = std::sync::Mutex::new(log);
        let result = run_gemini_attempts(
            step.model.as_deref(),
            exec_ctx,
            hooks,
            |force| crate::usage::refresh_gemini(force),
            |ctx, attempt_hooks| {
                let log = &log;
                async move {
                    run_step_attempt(
                        task,
                        step,
                        previous_outputs,
                        &ctx,
                        config,
                        workdir,
                        &attempt_hooks,
                        policy,
                        |line| log.lock().unwrap()(line),
                        None,
                    )
                    .await
                }
            },
            |line| log.lock().unwrap()(line),
        )
        .await;
        if hooks.quota_wait.lock().unwrap().is_none() {
            tokio::spawn(async {
                crate::usage::refresh_gemini(true).await;
            });
        }
        return result;
    }
    if step.agent != AgentKind::Gpt {
        return run_step_attempt(
            task,
            step,
            previous_outputs,
            exec_ctx,
            config,
            workdir,
            hooks,
            policy,
            &mut log,
            None,
        )
        .await;
    }
    let store = crate::codex_accounts::AccountStore::current();
    if hooks.quota_retry.is_some() {
        store.refresh_recovery_usage(false).await?;
    } else {
        store.refresh_usage(true).await?;
    }
    let log = std::sync::Mutex::new(log);
    let result = run_codex_account_attempts(
        &store,
        exec_ctx,
        hooks,
        |ctx, attempt_hooks, home| {
            let log = &log;
            async move {
                run_step_attempt(
                    task,
                    step,
                    previous_outputs,
                    &ctx,
                    config,
                    workdir,
                    &attempt_hooks,
                    policy,
                    |line| log.lock().unwrap()(line),
                    home.as_deref(),
                )
                .await
            }
        },
        |line| log.lock().unwrap()(line),
    )
    .await;
    if hooks.quota_wait.lock().unwrap().is_none() {
        tokio::spawn(async move { let _ = store.refresh_usage(true).await; });
    }
    result
}

fn codex_continuation(exec_ctx: &StepExecutionContext, reason: &str) -> StepExecutionContext {
    let mut ctx = exec_ctx.clone();
    ctx.resume_session_id = None;
    ctx.full_history_block = format!(
        "{}\n\n{}",
        crate::codex_accounts::continuation_notice(reason),
        exec_ctx.full_history_block
    );
    ctx
}

fn format_quota_reset_local(reset_at: Option<i64>) -> String {
    reset_at
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| "未知".into())
}

fn format_gemini_quota_report(label: &str, reset_at: Option<i64>, raw_line: Option<&str>) -> String {
    let reset = format_quota_reset_local(reset_at);
    let mut text = format!("Gemini（{label}）：额度耗尽；预计恢复 {reset}；等待自动检测恢复后自动继续");
    if let Some(line) = raw_line.map(str::trim).filter(|s| !s.is_empty()) {
        text.push_str(&format!("\n原始错误：{}", truncate_log(line, 400)));
    }
    text
}

async fn run_gemini_attempts<I, Fut, R, Rfut, L, T>(
    model: Option<&str>,
    exec_ctx: &StepExecutionContext,
    hooks: &StepHooks,
    mut refresh_usage: R,
    mut invoke: I,
    mut log: L,
) -> Result<T, String>
where
    R: FnMut(bool) -> Rfut,
    Rfut: Future<Output = crate::usage::Usage>,
    I: FnMut(StepExecutionContext, StepHooks) -> Fut,
    Fut: Future<Output = Result<T, String>>,
    L: FnMut(String),
{
    if hooks.is_cancelled() {
        return invoke(exec_ctx.clone(), hooks.clone()).await;
    }
    let pool = crate::usage::gemini_pool_for_model(model);
    let label = crate::usage::gemini_pool_label(pool);
    let verified = hooks.quota_retry.is_some();
    let checks = hooks
        .quota_retry
        .as_ref()
        .map_or(0, |w| w.checks.saturating_add(1));

    let precheck = refresh_usage(!verified).await;
    let now = chrono::Utc::now().timestamp();
    match crate::usage::gemini_pool_availability(Some(&precheck), pool, now, verified) {
        Ok(crate::quota::Availability::Ready) => {}
        Ok(crate::quota::Availability::Waiting {
            reset_at, unknown, ..
        }) => {
            *hooks.quota_wait.lock().unwrap() = Some(crate::quota::QuotaWait::new_for_pool(
                label.into(),
                pool.into(),
                exec_ctx.resume_session_id.clone(),
                now,
                reset_at,
                unknown,
                checks,
            ));
            let report = format_gemini_quota_report(label, reset_at, None);
            log(report.clone());
            return Err(report);
        }
        Ok(crate::quota::Availability::Unavailable) => {
            if verified {
                let prior_reset = hooks.quota_retry.as_ref().and_then(|w| w.reset_at);
                *hooks.quota_wait.lock().unwrap() = Some(crate::quota::QuotaWait::new_for_pool(
                    label.into(),
                    pool.into(),
                    exec_ctx.resume_session_id.clone(),
                    now,
                    prior_reset,
                    true,
                    checks,
                ));
                let report = format_gemini_quota_report(label, prior_reset, None);
                log(report.clone());
                return Err(report);
            }
        }
        Err(err) => {
            if verified {
                let prior_reset = hooks.quota_retry.as_ref().and_then(|w| w.reset_at);
                *hooks.quota_wait.lock().unwrap() = Some(crate::quota::QuotaWait::new_for_pool(
                    label.into(),
                    pool.into(),
                    exec_ctx.resume_session_id.clone(),
                    now,
                    prior_reset,
                    true,
                    checks,
                ));
                let report = format!(
                    "Gemini（{label}）：官方额度查询失败（{err}）；预计恢复 {}；等待自动检测恢复后自动继续",
                    format_quota_reset_local(prior_reset)
                );
                log(report.clone());
                return Err(report);
            }
            log(format!("[Gemini额度] 执行前官方用量查询失败（{err}），继续尝试执行"));
        }
    }

    let original_callback = hooks.on_native_session_id.clone();
    let observed_session = Arc::new(std::sync::Mutex::new(exec_ctx.resume_session_id.clone()));
    let captured_session = observed_session.clone();
    let mut attempt_hooks = hooks.clone();
    attempt_hooks.on_native_session_id = Some(Arc::new(move |native| {
        *captured_session.lock().unwrap() = Some(native.session_id.clone());
        if let Some(callback) = &original_callback {
            callback(native);
        }
    }));

    match invoke(exec_ctx.clone(), attempt_hooks).await {
        Ok(res) => Ok(res),
        Err(err) => {
            if hooks.is_cancelled() || is_step_timeout_error(&err) {
                return Err(err);
            }
            let Some(raw_error) = err.strip_prefix(GEMINI_QUOTA_ERROR_PREFIX) else {
                return Err(err);
            };
            let fail_now = chrono::Utc::now().timestamp();
            let Some(quota) = crate::codex_accounts::classify_quota_error(raw_error, fail_now) else {
                return Err(err);
            };
            let fresh = refresh_usage(true).await;
            let now2 = chrono::Utc::now().timestamp();
            let (reset_at, unknown) = match crate::usage::gemini_pool_availability(
                Some(&fresh),
                pool,
                now2,
                false,
            ) {
                Ok(crate::quota::Availability::Waiting {
                    reset_at: Some(official_reset),
                    unknown: official_unknown,
                    ..
                }) => (Some(official_reset), official_unknown),
                _ => (quota.reset_at, quota.reset_at.is_none()),
            };
            let native = observed_session.lock().unwrap().clone();
            *hooks.quota_wait.lock().unwrap() = Some(crate::quota::QuotaWait::new_for_pool(
                label.into(),
                pool.into(),
                native,
                now2,
                reset_at,
                unknown,
                checks,
            ));
            log(format!(
                "[Gemini额度] {label} 额度错误原始行：{}",
                quota.raw_line
            ));
            log(format!(
                "[Gemini额度] {label} 额度耗尽，预计恢复 {}{}；进入自动检测等待恢复",
                format_quota_reset_local(reset_at),
                if quota.short_rate_limit { "（短时限流）" } else { "" }
            ));
            Err(format_gemini_quota_report(label, reset_at, Some(&quota.raw_line)))
        }
    }
}

async fn run_codex_account_attempts<I, Fut, L, T>(
    store: &crate::codex_accounts::AccountStore,
    exec_ctx: &StepExecutionContext,
    hooks: &StepHooks,
    mut invoke: I,
    mut log: L,
) -> Result<T, String>
where
    I: FnMut(StepExecutionContext, StepHooks, Option<PathBuf>) -> Fut,
    Fut: Future<Output = Result<T, String>>,
    L: FnMut(String),
{
    let pooled = store.configured()?;
    let mut previous_quota: Option<String> = None;
    let mut exhausted_session: Option<(String, Option<String>)> = None;
    let verified = hooks.quota_retry.is_some();
    if verified && !pooled {
        return Err("账号池已移除，停止自动恢复".into());
    }

    let mut tried = std::collections::HashSet::new();
    loop {
        if hooks.is_cancelled() {
            return invoke(exec_ctx.clone(), hooks.clone(), None).await;
        }
        let account = if pooled {
            let Some(account) = store.select_account(&mut tried, verified, exec_ctx.resume_session_id.as_deref())? else {
                if let crate::quota::Availability::Waiting { account, reset_at, unknown } =
                    store.quota_availability(verified)?
                {
                    let (owner, native) = match exhausted_session {
                        Some(pair) => pair,
                        None => {
                            let native = exec_ctx.resume_session_id.clone();
                            let owner = native.as_deref().map(|id| store.session_owner(id))
                                .transpose()?.flatten().filter(|s| !s.is_empty()).unwrap_or(account);
                            (owner, native)
                        }
                    };
                    let checks = hooks.quota_retry.as_ref().map_or(0, |w| w.checks.saturating_add(1));
                    *hooks.quota_wait.lock().unwrap() = Some(crate::quota::QuotaWait::new(
                        owner, native, chrono::Utc::now().timestamp(), reset_at, unknown, checks));
                }
                let report = store.unavailable_report()?;
                log(report.clone());
                return Err(report);
            };
            Some(account)
        } else {
            None
        };
        let owner = account
            .as_ref()
            .map(|a| a.name.as_str())
            .unwrap_or(crate::codex_accounts::DEFAULT_ENVIRONMENT);
        let label = if owner.is_empty() {
            "默认环境"
        } else {
            owner
        };
        let home = account.as_ref().map(|a| store.home(&a.name)).transpose()?;
        let resume = if previous_quota.is_some() {
            None
        } else {
            store.resume_for(exec_ctx.resume_session_id.as_deref(), owner)?
        };
        let mut ctx = exec_ctx.clone();
        ctx.resume_session_id = resume;
        if let Some(reason) = &previous_quota {
            // Retain the final exhausted thread while waiting. Only detach when actually switching.
            if let (Some(clear), Some((_, Some(sid)))) = (&hooks.on_native_session_invalidated, &exhausted_session) {
                clear(sid.clone())?;
            }
            ctx = codex_continuation(exec_ctx, reason);
        } else if let Some(sid) = exec_ctx
            .resume_session_id
            .as_deref()
            .filter(|_| ctx.resume_session_id.is_none())
        {
            let old_owner = store
                .session_owner(sid)?
                .map(|name| {
                    if name.is_empty() {
                        "默认环境".into()
                    } else {
                        name
                    }
                })
                .unwrap_or_else(|| "未知账号".into());
            ctx = codex_continuation(
                exec_ctx,
                &format!("原会话属于 {old_owner}，当前选用 {label}，禁止跨账号 resume"),
            );
            if let Some(clear) = &hooks.on_native_session_invalidated {
                clear(sid.to_string())?;
            }
        }
        if pooled {
            log(format!(
                "[Codex账号池] 选用账号 {label}；{}",
                if ctx.resume_session_id.is_some() {
                    "同账号原生续接"
                } else {
                    "新会话"
                }
            ));
        }

        let mut account_hooks = hooks.clone();
        account_hooks.codex_account = account.as_ref().map(|a| (store.clone(), a.name.clone()));
        let original_callback = hooks.on_native_session_id.clone();
        let session_store = store.clone();
        let account_name = owner.to_string();
        let log_hook = hooks.on_log.clone();
        let last_session = Arc::new(std::sync::Mutex::new(ctx.resume_session_id.clone()));
        let observed_session = last_session.clone();
        let binding_error = Arc::new(std::sync::Mutex::new(None));
        let callback_error = binding_error.clone();
        account_hooks.on_native_session_id = Some(Arc::new(move |native| {
            let sid = &native.session_id;
            if let Err(err) = session_store.remember_session(sid.clone(), account_name.clone()) {
                if let Some(log) = &log_hook {
                    log(format!("[Codex账号池] 无法记录会话归属：{err}"));
                }
                *callback_error.lock().unwrap() = Some(err);
                return;
            }
            *observed_session.lock().unwrap() = Some(sid.clone());
            if let Some(callback) = &original_callback {
                callback(native);
            }
        }));
        let mut replayed_session = false;
        loop {
            if pooled && !store.enabled(owner)? {
                break;
            }
            let result = invoke(ctx.clone(), account_hooks.clone(), home.clone()).await;
            if let Some(error) = binding_error.lock().unwrap().take() {
                return Err(error);
            }
            match result {
                Ok(result) => return Ok(result),
                Err(err) => {
                    if hooks.is_cancelled() || is_step_timeout_error(&err) {
                        return Err(err);
                    }
                    if pooled {
                        // Only retry the pre-request rejection, never a failed turn on a now-disabled account.
                        if err == crate::codex_accounts::account_disabled_error(owner) {
                            break;
                        }
                        if let Some(raw_error) = err.strip_prefix(CODEX_SESSION_INVALID_PREFIX) {
                            let Some(raw_line) =
                                crate::codex_accounts::classify_session_invalid_error(raw_error)
                            else {
                                return Err(err);
                            };
                            log(format!(
                                "[Codex会话恢复] 账号 {label} 原始错误行：{raw_line}"
                            ));
                            let invalid_session = last_session.lock().unwrap().take();
                            if let Some(sid) = invalid_session {
                                if let Some(clear) = &hooks.on_native_session_invalidated {
                                    clear(sid.clone())?;
                                }
                                store.forget_session(&sid)?;
                            }
                            if replayed_session {
                                return Err(err);
                            }
                            replayed_session = true;
                            ctx = codex_continuation(
                                exec_ctx,
                                &format!("会话失效：{}", truncate_log(&raw_line, 400)),
                            );
                            log(format!(
                                "[Codex会话恢复] 账号 {label} 已清除失效会话；同账号新会话重跑一次"
                            ));
                            continue;
                        }
                    }
                    if !pooled {
                        return Err(err);
                    }
                    let Some(raw_error) = err.strip_prefix(CODEX_QUOTA_ERROR_PREFIX) else {
                        return Err(err);
                    };
                    let Some(quota) = crate::codex_accounts::classify_quota_error(
                        raw_error,
                        chrono::Utc::now().timestamp(),
                    ) else {
                        return Err(err);
                    };
                    store.record_exhaustion(owner, quota.retry_at, quota.reset_at.is_none())?;
                    log(format!(
                        "[Codex账号池] 账号 {label} 额度错误原始行：{}",
                        quota.raw_line
                    ));
                    log(format!(
                        "[Codex账号池] 账号 {} 标记耗尽，预计恢复 {}{}；自动选择下一账号续跑本步骤",
                        label,
                        quota.reset_at.and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                            .map(|t| t.to_rfc3339()).unwrap_or_else(|| "未知".into()),
                        if quota.short_rate_limit { "（短时限流）" } else { "" }
                    ));
                    exhausted_session = Some((owner.to_owned(), last_session.lock().unwrap().clone()));
                    previous_quota = Some(format!(
                        "账号 {label} 额度耗尽：{}",
                        truncate_log(&quota.raw_line, 400)
                    ));
                    break;
                }
            }
        }
    }
}

fn set_codex_home(spec: &mut InvocationSpec, home: Option<&Path>) {
    if let Some(home) = home {
        spec.envs.insert("CODEX_HOME".into(), home.display().to_string());
        spec.args.splice(0..0, ["-c".into(), "cli_auth_credentials_store=\"file\"".into()]);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_step_attempt<F>(
    task: &DispatchTask,
    step: &TaskStep,
    previous_outputs: &[(usize, AgentKind, String)],
    exec_ctx: &StepExecutionContext,
    config: &AppConfig,
    workdir: &Path,
    hooks: &StepHooks,
    policy: StepTimeoutPolicy,
    mut log: F,
    codex_home: Option<&Path>,
) -> Result<AgentRunResult, String>
where
    F: FnMut(String),
{
    if let Some(reason) = hooks.cancel_reason() {
        return Err(match reason {
            CancelReason::ManualInterrupt => format!(
                "步骤 {} ({}) 已被{USER_INTERRUPTED_MARKER}，{PROCESS_TERMINATED_MARKER}",
                step.index,
                step.agent.display_name()
            ),
            CancelReason::PreemptedByLocalMessage => format!(
                "步骤 {} ({}) 已{PREEMPTED_BY_MESSAGE_MARKER}，{PROCESS_TERMINATED_MARKER}",
                step.index,
                step.agent.display_name()
            ),
        });
    }

    let acceptance = crate::artifact_acceptance::ReportAcceptance::capture(task, step, workdir)?;

    let binary = resolve_cli_binary(step.agent).ok_or_else(|| {
        format!(
            "未找到 {} 命令（{}），请检查本机安装和 PATH",
            step.agent.cli_name(),
            step.agent.display_name()
        )
    })?;

    let raw_prompt =
        build_dispatch_prompt(task, step, previous_outputs, &exec_ctx.session_allowed_agents, exec_ctx.local_chat);
    let att_bundle =
        context::build_current_attachments_bundle(&exec_ctx.current_attachments, step.agent);

    let primary_effort_label = step
        .effective_effort
        .as_deref()
        .unwrap_or_else(|| step.effort.as_cli_str());
    crate::parser::validate_ultra_step_subagent_policy(
        step.index,
        Some(primary_effort_label),
        step.effort,
        &[&step.instruction, &task.requirements],
    )?;
    if primary_effort_label.trim().eq_ignore_ascii_case("ultra") {
        log(format!(
            "[策略] 步骤 {} 为 ultra 档位，已明确禁用 subagent（禁止开启子智能体）",
            step.index
        ));
    }
    let wd_task_desc = if !step.instruction.trim().is_empty() {
        step.instruction.trim().to_string()
    } else {
        task.description.trim().to_string()
    };

    // 1. Prefer native CLI session resume when available
    if let Some(ref resume_id) = exec_ctx.resume_session_id {
        if !resume_id.trim().is_empty() {
            let resume_prompt = compose_prompt_with_context(
                &exec_ctx.delta_history_block,
                &raw_prompt,
                &att_bundle.prompt_text,
            );
            let mut resume_spec = build_invocation(
                step,
                &resume_prompt,
                config,
                None,
                None,
                Some(resume_id.as_str()),
                &att_bundle.image_paths,
                &att_bundle.extra_dirs,
            )?;
            set_codex_home(&mut resume_spec, codex_home);
            let hooks = &hooks.for_invocation(&resume_spec, false);

            log(format!(
                "启动步骤 {} ({} -> {}, 原生续接会话 {}, 工作目录: {}), 模型: {}, 推理强度: {}",
                step.index,
                step.agent.display_name(),
                binary.display(),
                resume_id,
                workdir.display(),
                resume_spec.effective_model.as_deref().unwrap_or("默认"),
                primary_effort_label
            ));

            let out = spawn_and_verify(
                acceptance.as_ref(),
                step.index,
                step.agent,
                &wd_task_desc,
                &binary,
                &resume_spec,
                workdir,
                hooks,
                policy,
            )
            .await?;
            if out.success {
                let final_out = if !out.text.is_empty() {
                    out.text
                } else {
                    out.stderr
                };
                return Ok(AgentRunResult {
                    has_final_reply: out.has_final_reply,
                    output: final_out,
                    used_fallback_model: hooks.used_fallback_model(),
                    notes: out.watchdog_notes,
                    native_session_id: Some(hooks.native_session(out.native_session_id.unwrap_or_else(|| resume_id.clone()))),
                    resumed_native_session: true,
                    process_events: out.process_events,
                });
            }

            let err_summary = truncate_log(&format!("{}\n{}", out.stderr, out.text), 240);
            log(format!(
                "[会话续接回退] {} 原生续接 ({}) 失败（{}），改用完整共享历史重新发起会话",
                step.agent.cli_name(),
                resume_id,
                err_summary
            ));
        }
    }

    // 2. Fresh invocation with full shared conversation history window
    let full_prompt = compose_prompt_with_context(
        &exec_ctx.full_history_block,
        &raw_prompt,
        &att_bundle.prompt_text,
    );
    let mut primary_spec = build_invocation(
        step,
        &full_prompt,
        config,
        None,
        None,
        None,
        &att_bundle.image_paths,
        &att_bundle.extra_dirs,
    )?;
    set_codex_home(&mut primary_spec, codex_home);
    let hooks = &hooks.for_invocation(&primary_spec, false);

    log(format!(
        "启动步骤 {} ({} -> {}, 工作目录: {}), 模型: {}, 推理强度: {}",
        step.index,
        step.agent.display_name(),
        binary.display(),
        workdir.display(),
        primary_spec.effective_model.as_deref().unwrap_or("默认"),
        primary_effort_label
    ));
    if step.agent == AgentKind::DeepSeek && primary_effort_label.eq_ignore_ascii_case("none") {
        log(
            "[提示] DeepSeek 强度设为 none（关闭思考），但 claude CLI 不支持 --effort none，已跳过该参数（服务端将按默认思考模式处理）"
                .to_string(),
        );
    }

    let primary_out = spawn_and_verify(
                acceptance.as_ref(),
        step.index,
        step.agent,
        &wd_task_desc,
        &binary,
        &primary_spec,
        workdir,
        hooks,
        policy,
    )
    .await?;
    if primary_out.success {
        let final_out = if !primary_out.text.is_empty() {
            primary_out.text
        } else {
            primary_out.stderr
        };
        return Ok(AgentRunResult {
            has_final_reply: primary_out.has_final_reply,
            output: final_out,
            used_fallback_model: hooks.used_fallback_model(),
            notes: primary_out.watchdog_notes,
            native_session_id: primary_out.native_session_id.map(|id| hooks.native_session(id)),
            resumed_native_session: false,
            process_events: primary_out.process_events,
        });
    }

    let mut combined_err = format!("{}\n{}", primary_out.stderr, primary_out.text);

    // 3. Effort fallback on same model if extended effort is unsupported
    if step.agent == AgentKind::Gemini
        && primary_effort_label != step.effort.as_cli_str()
        && is_model_unavailable_error(&combined_err)
    {
        let base_effort = step.effort.as_cli_str();
        log(format!(
            "[档位回退] {} 模型 \"{}\" 不支持强度 \"{}\"，改用 \"{}\" 重试",
            step.agent.cli_name(),
            primary_spec.effective_model.as_deref().unwrap_or("默认"),
            primary_effort_label,
            base_effort
        ));
        let mut effort_fb_spec = build_invocation(
            step,
            &full_prompt,
            config,
            None,
            Some(base_effort),
            None,
            &att_bundle.image_paths,
            &att_bundle.extra_dirs,
        )?;
        set_codex_home(&mut effort_fb_spec, codex_home);
        let hooks = &hooks.for_invocation(&effort_fb_spec, false);
        let ef_out = spawn_and_verify(
                acceptance.as_ref(),
            step.index,
            step.agent,
            &wd_task_desc,
            &binary,
            &effort_fb_spec,
            workdir,
            hooks,
            policy,
        )
        .await?;
        if ef_out.success {
            let final_out = if !ef_out.text.is_empty() {
                ef_out.text
            } else {
                ef_out.stderr
            };
            let mut notes = vec![format!(
                "步骤 {} 强度 \"{}\" 不可用，已回退至 \"{}\"",
                step.index, primary_effort_label, base_effort
            )];
            notes.extend(ef_out.watchdog_notes);
            return Ok(AgentRunResult {
                has_final_reply: ef_out.has_final_reply,
                output: final_out,
                used_fallback_model: hooks.used_fallback_model(),
                notes,
                native_session_id: ef_out.native_session_id.map(|id| hooks.native_session(id)),
                resumed_native_session: false,
                process_events: ef_out.process_events,
            });
        }
        combined_err = format!("{}\n{}", ef_out.stderr, ef_out.text);
    }

    // 4. Fallback to default model if configured model is unavailable
    let fallback_override = match step.agent {
        AgentKind::Gemini | AgentKind::Gpt => {
            if primary_spec.effective_model.is_some() && is_model_unavailable_error(&combined_err) {
                Some(None)
            } else {
                None
            }
        }
        AgentKind::DeepSeek => {
            if is_model_unavailable_error(&combined_err) {
                let current = primary_spec.effective_model.as_deref().unwrap_or("");
                if !current.eq_ignore_ascii_case("deepseek-v4-pro") {
                    Some(Some("deepseek-v4-pro".to_string()))
                } else if !current.eq_ignore_ascii_case("deepseek-flash") {
                    Some(Some("deepseek-flash".to_string()))
                } else {
                    None
                }
            } else {
                None
            }
        }
    };

    if let Some(fb_model) = fallback_override {
        let fb_label = fb_model.as_deref().unwrap_or("工具默认模型");
        let note = model_fallback_note(&primary_spec, step.index, step.agent.cli_name(), fb_label);
        log(format!("[模型回退] {note}"));

        let mut fallback_spec = build_invocation(
            step,
            &full_prompt,
            config,
            Some(fb_model),
            Some(primary_effort_label),
            None,
            &att_bundle.image_paths,
            &att_bundle.extra_dirs,
        )?;
        set_codex_home(&mut fallback_spec, codex_home);
        let hooks = &hooks.for_invocation(&fallback_spec, true);
        let fb_out = spawn_and_verify(
                acceptance.as_ref(),
            step.index,
            step.agent,
            &wd_task_desc,
            &binary,
            &fallback_spec,
            workdir,
            hooks,
            policy,
        )
        .await?;
        if fb_out.success {
            let final_out = if !fb_out.text.is_empty() {
                fb_out.text
            } else {
                fb_out.stderr
            };
            let mut notes = vec![note];
            notes.extend(fb_out.watchdog_notes);
            return Ok(AgentRunResult {
                has_final_reply: fb_out.has_final_reply,
                output: final_out,
                used_fallback_model: hooks.used_fallback_model(),
                notes,
                native_session_id: fb_out.native_session_id.map(|id| hooks.native_session(id)),
                resumed_native_session: false,
                process_events: fb_out.process_events,
            });
        }
        return Err(format!(
            "步骤 {} 回退默认模型后仍执行失败: {}",
            step.index,
            truncate_log(&format!("{}\n{}", fb_out.stderr, fb_out.text), 600)
        ));
    }

    Err(format!(
        "步骤 {} ({}) 执行失败: {}",
        step.index,
        step.agent.cli_name(),
        truncate_log(&combined_err, 600)
    ))
}

fn truncate_log(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let shortened: String = trimmed.chars().take(max_chars).collect();
    format!("{shortened}...")
}

#[cfg(all(windows, test))]
pub(crate) async fn terminal_failure_fixture(step: &TaskStep, log: LogCallback) -> (String, Option<crate::quota::QuotaWait>) {
    let pool = crate::codex_accounts::tests::Fixture::new();
    pool.accounts(&["a"]);
    let limit = step.instruction.starts_with("limit-");
    let event = if limit {
        r#"{"type":"turn.failed","error":{"code":"usage_limit_exceeded","message":"thread missing-session not found. Try again in 1 minute"}}"#
    } else {
        r#"{"type":"turn.completed"}"#
    };
    let (write, tail) = if step.instruction.ends_with("-alive") {
        ("WriteLine", "Start-Sleep -Seconds 35")
    } else if limit {
        ("WriteLine", "exit 1")
    } else {
        ("Write", "Start-Sleep -Milliseconds 200; [Console]::Error.WriteLine('diagnostic-only'); Start-Sleep -Milliseconds 200; exit 0")
    };
    let script = format!(r#"
        '{{"type":"thread.started","thread_id":"original-thread"}}'
        [Console]::Out.{write}('{event}')
        [Console]::Out.Flush()
        {tail}
    "#);
    let config = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
    let mut spec = build_invocation(step, "test", &config, None, None, None, &[], &[]).unwrap();
    set_codex_home(&mut spec, Some(&pool.0.home("a").unwrap()));
    spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
    let hooks = StepHooks { on_log: Some(log), ..Default::default() };
    let policy = StepTimeoutPolicy { codex_finish_timeout: Duration::from_millis(400),
        idle_timeout: Duration::from_secs(3), watchdog_enabled: false, ..Default::default() };
    let error = run_codex_account_attempts(&pool.0, &StepExecutionContext::default(), &hooks, |_, h, home| {
        assert_eq!(home.unwrap(), pool.0.home("a").unwrap());
        let spec = &spec;
        async move {
            spawn_and_verify(None, step.index, AgentKind::Gpt, "terminal", Path::new("powershell.exe"),
                spec, Path::new(env!("CARGO_MANIFEST_DIR")), &h, policy).await.map(|_| ())
        }
    }, |line| hooks.emit_log(line)).await.unwrap_err();
    let wait = hooks.quota_wait.lock().unwrap().take();
    if limit {
        let reset = pool.0.configure(None).unwrap()[0].account.exhausted_until.unwrap();
        let w = wait.as_ref().unwrap();
        assert_eq!(w.native_session_id.as_deref(), Some("original-thread"));
        assert_eq!((w.reset_at, w.next_check_at), (Some(reset), reset + 30));
        assert!(!is_recoverable_step_error(&error));
    } else {
        assert_eq!(error, format!("{CODEX_FINISH_ERROR_PREFIX}{CODEX_MISSING_REPLY}"));
        assert!(wait.is_none());
    }
    (error, wait)
}

#[cfg(all(windows, test))]
pub(crate) async fn terminal_fixture(step: &TaskStep, log: LogCallback) -> Result<String, String> {
    let config = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
    let mut spec = build_invocation(step, "test", &config, None, None, None, &[], &[])?;
    let tail = match step.instruction.as_str() {
        "cli-alive" => "Start-Sleep -Seconds 35",
        "pipe-open" => r#"
            $p = [Diagnostics.ProcessStartInfo]::new('powershell.exe','-NoProfile -NonInteractive -Command Start-Sleep -Seconds 7')
            $p.UseShellExecute = $false
            $p.CreateNoWindow = $true
            $p.RedirectStandardInput = $true
            [Diagnostics.Process]::Start($p).Dispose()
            exit 0"#,
        _ => unreachable!(),
    };
    let script = format!(r#"
        '{{"type":"item.completed","item":{{"type":"agent_message","phase":"final_answer","text":"terminal-reply"}}}}'
        '{{"type":"turn.completed"}}'
        [Console]::Out.Flush()
        {tail}
    "#);
    spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
    let hooks = StepHooks { on_log: Some(log), ..Default::default() };
    let out = spawn_and_verify(None, step.index, AgentKind::Gpt, "terminal", Path::new("powershell.exe"),
        &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, StepTimeoutPolicy::default()).await?;
    assert!(out.success && out.has_final_reply);
    Ok(out.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_app_item_preserves_full_command_output_in_live_and_history_events() {
        let output = format!("  {}\n末行\n", "长输出".repeat(800));
        let expected = format!("$ cargo test\nexit code: 0\n{output}");
        let item = json!({
            "type": "commandExecution", "id": "cmd", "status": "completed",
            "command": "cargo test", "exitCode": 0, "aggregatedOutput": output
        });
        let live = Arc::new(std::sync::Mutex::new(None));
        let captured = live.clone();
        let hooks = StepHooks {
            on_event: Some(Arc::new(move |event| *captured.lock().unwrap() = event.detail)),
            ..StepHooks::default()
        };
        let mut collector = ProcessEventCollector::new();
        handle_codex_app_item(
            &item, true, Path::new("."), &mut collector, &mut CodexReply::default(),
            &hooks, &WatchdogRunContext::new(String::new()),
        );
        assert_eq!(live.lock().unwrap().as_ref(), Some(&expected));
        let history = collector.into_events();
        assert_eq!(history[0].kind, ProcessEventKind::Command);
        assert_eq!(history[0].detail.as_ref(), Some(&expected));
    }

    #[test]
    fn initial_native_handle_and_success_bind_the_same_invocation_including_default_fallback() {
        let step = mk_step(AgentKind::Gpt, Some("model-a"), EffortLevel::High, None);
        for (fallback, reported) in [(false, None), (false, Some("model-b")), (true, None), (true, Some("model-b"))] {
            let spec = build_invocation(&step, "继续", &AppConfig::default(), fallback.then_some(None), None, None, &[], &[]).unwrap();
            let first = Arc::new(std::sync::Mutex::new(None));
            let capture = first.clone();
            let hooks = StepHooks {
                on_native_session_id: Some(Arc::new(move |handle| *capture.lock().unwrap() = Some(handle))),
                ..Default::default()
            }.for_invocation(&spec, fallback);
            *hooks.reported_model.lock().unwrap() = reported.map(str::to_owned);
            hooks.emit_native_session_id("thread");
            let saved = first.lock().unwrap().take().unwrap();
            assert_eq!(saved.requested_model.as_deref(), (!fallback).then_some("model-a"));
            assert_eq!(saved.reported_model.as_deref(), reported);
            assert_eq!(saved.used_fallback_model, fallback);
            assert_eq!(json!(saved), json!(hooks.native_session("thread".into())));
        }
    }

    #[tokio::test]
    async fn codex_existing_session_stays_on_owner_even_when_another_account_is_full() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["full", "owner"]);
        f.usage("full", 0.0, 0.0);
        f.usage("owner", 13.0, 43.0);
        f.0.remember_session("existing".into(), "owner".into()).unwrap();
        let ctx = StepExecutionContext {
            resume_session_id: Some("existing".into()),
            ..Default::default()
        };
        run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, _, home| {
            assert_eq!(home.unwrap(), f.0.home("owner").unwrap());
            assert_eq!(ctx.resume_session_id.as_deref(), Some("existing"));
            std::future::ready(Ok::<_, String>(()))
        }, |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn codex_resume_requires_same_account_and_account_change_carries_history() {
        for same_account in [true, false] {
            let f = crate::codex_accounts::tests::Fixture::new();
            f.accounts(&["a", "b", "full"]);
            f.usage("full", 0.0, 0.0);
            if !same_account {
                f.0.mark_exhausted("a", chrono::Utc::now().timestamp() + 3600).unwrap();
            }
            f.0.remember_session("a-session".into(), "a".into()).unwrap();
            let ctx = StepExecutionContext { resume_session_id: Some("a-session".into()), full_history_block: "original shared history".into(), ..Default::default() };
            let mut calls = 0;
            run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, hooks, home| {
                calls += 1;
                assert_eq!(home.unwrap(), f.0.home(if same_account { "a" } else { "b" }).unwrap());
                assert_eq!(ctx.resume_session_id.as_deref(), same_account.then_some("a-session"));
                assert!(ctx.full_history_block.contains("original shared history"));
                if !same_account {
                    assert!(ctx.full_history_block.contains("禁止跨账号 resume"));
                    assert!(ctx.full_history_block.contains("先检查 git diff"));
                }
                hooks.emit_native_session_id(if same_account { "a-session" } else { "b-session" });
                std::future::ready(Ok::<_, String>(()))
            }, |_| {}).await.unwrap();
            assert_eq!(calls, 1);
        }
    }

    #[tokio::test]
    async fn codex_quota_switch_always_starts_fresh_in_both_protocols() {
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let f = crate::codex_accounts::tests::Fixture::new();
            f.accounts(&["a", "b"]);
            f.0.remember_session("old-a".into(), "a".into()).unwrap();
            let ctx = StepExecutionContext { resume_session_id: Some("old-a".into()), full_history_block: "shared-history".into(), ..Default::default() };
            let mut attempts = Vec::new();
            run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, hooks, home| {
                let home = home.unwrap();
                attempts.push(home.file_name().unwrap().to_string_lossy().into_owned());
                if attempts.len() == 1 {
                    hooks.emit_native_session_id("failed-a");
                    std::future::ready(Err(format!("{CODEX_QUOTA_ERROR_PREFIX}You’ve hit your usage limit.")))
                } else {
                    assert_eq!(ctx.resume_session_id, None);
                    assert!(ctx.full_history_block.contains("额度耗尽"));
                    assert!(ctx.full_history_block.contains("shared-history"));
                    let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
                    let cfg = AppConfig { permission_mode, ..Default::default() };
                    let mut spec = build_invocation(&step, "test", &cfg, None, None, ctx.resume_session_id.as_deref(), &[], &[]).unwrap();
                    set_codex_home(&mut spec, Some(&home));
                    assert!(spec.resume_session_id.is_none());
                    assert!(!spec.args.iter().any(|arg| arg == "resume" || arg == "old-a"));
                    hooks.emit_native_session_id("new-b");
                    std::future::ready(Ok::<_, String>(()))
                }
            }, |_| {}).await.unwrap();
            assert_eq!(attempts, ["a", "b"]);
            assert_eq!(f.0.next_account(&mut std::collections::HashSet::new()).unwrap().unwrap().name, "b");
            assert_eq!(f.0.session_owner("new-b").unwrap().as_deref(), Some("b"));
        }
    }

    #[tokio::test]
    async fn codex_invalid_session_clears_saved_id_and_replays_current_account_once() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("old-a".into(), "a".into()).unwrap();
        let saved = Arc::new(std::sync::Mutex::new(Some("old-a".to_string())));
        let saved_on_id = saved.clone();
        let saved_on_clear = saved.clone();
        let hooks = StepHooks {
            on_native_session_id: Some(Arc::new(move |native| *saved_on_id.lock().unwrap() = Some(native.session_id))),
            on_native_session_invalidated: Some(Arc::new(move |sid| {
                let mut saved = saved_on_clear.lock().unwrap();
                if saved.as_deref() == Some(&sid) { *saved = None; }
                Ok(())
            })), ..Default::default()
        };
        let ctx = StepExecutionContext { resume_session_id: Some("old-a".into()), full_history_block: "original-context".into(), ..Default::default() };
        let mut calls = 0;
        let mut logs = Vec::new();
        run_codex_account_attempts(&f.0, &ctx, &hooks, |ctx, hooks, home| {
            calls += 1;
            assert_eq!(home.unwrap(), f.0.home("a").unwrap());
            if calls == 1 {
                assert_eq!(ctx.resume_session_id.as_deref(), Some("old-a"));
                std::future::ready(Err(format!("{CODEX_SESSION_INVALID_PREFIX}thread old-a not found")))
            } else {
                assert_eq!(ctx.resume_session_id, None);
                assert!(saved.lock().unwrap().is_none());
                assert!(f.0.session_owner("old-a").unwrap().is_none());
                assert!(ctx.full_history_block.contains("thread old-a not found"));
                assert!(ctx.full_history_block.contains("original-context"));
                hooks.emit_native_session_id("new-a");
                std::future::ready(Ok::<_, String>(()))
            }
        }, |line| logs.push(line)).await.unwrap();
        assert_eq!(calls, 2);
        assert_eq!(saved.lock().unwrap().as_deref(), Some("new-a"));
        assert!(logs.iter().any(|line| line.contains("原始错误行：thread old-a not found")));
    }

    #[tokio::test]
    async fn codex_invalid_new_session_failure_stops_after_one_replay() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a", "b"]);
        let mut calls = 0;
        let result: Result<(), String> = run_codex_account_attempts(&f.0, &StepExecutionContext::default(), &StepHooks::default(), |ctx, hooks, home| {
            calls += 1;
            assert_eq!(home.unwrap(), f.0.home("a").unwrap());
            assert_eq!(ctx.resume_session_id, None);
            let sid = format!("missing-{calls}");
            hooks.emit_native_session_id(&sid);
            std::future::ready(Err(format!("{CODEX_SESSION_INVALID_PREFIX}thread {sid} not found")))
        }, |_| {}).await;
        assert!(result.unwrap_err().contains("missing-2"));
        assert_eq!(calls, 2);
        assert!(f.0.session_owner("missing-1").unwrap().is_none());
        assert!(f.0.session_owner("missing-2").unwrap().is_none());
    }

    #[tokio::test]
    async fn codex_default_environment_keeps_legacy_resume_and_never_sets_home() {
        let f = crate::codex_accounts::tests::Fixture::new();
        let ctx = StepExecutionContext { resume_session_id: Some("legacy-default".into()), ..Default::default() };
        let mut calls = 0;
        run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, hooks, home| {
            calls += 1;
            assert!(home.is_none());
            assert_eq!(ctx.resume_session_id.as_deref(), Some("legacy-default"));
            hooks.emit_native_session_id("default-new");
            std::future::ready(Ok::<_, String>(()))
        }, |_| {}).await.unwrap();
        assert_eq!(calls, 1);
        assert!(!f.0.configured().unwrap());
        assert_eq!(f.0.session_owner("default-new").unwrap().as_deref(), Some(crate::codex_accounts::DEFAULT_ENVIRONMENT));
        f.0.remember_session("pool-session".into(), "removed-account".into()).unwrap();
        let ctx = StepExecutionContext { resume_session_id: Some("pool-session".into()), ..Default::default() };
        run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, _, home| {
            assert!(home.is_none());
            assert!(ctx.resume_session_id.is_none());
            assert!(ctx.full_history_block.contains("禁止跨账号 resume"));
            std::future::ready(Ok::<_, String>(()))
        }, |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn quota_reset_resumes_owned_thread_and_switches_with_history() {
        for recovered in ["a", "b"] {
            let f = crate::codex_accounts::tests::Fixture::new();
            f.accounts(&["a"]);
            let hooks = StepHooks::default();
            let ctx = StepExecutionContext { full_history_block: "prior-work".into(), ..Default::default() };
            let _: Result<(), String> = run_codex_account_attempts(&f.0, &ctx, &hooks, |_, h, _| {
                h.emit_native_session_id("original-thread");
                std::future::ready(Err(format!("{CODEX_QUOTA_ERROR_PREFIX}You’ve hit your usage limit. Try again in 1 minute")))
            }, |_| {}).await;
            let wait = hooks.quota_wait.lock().unwrap().take().unwrap();
            assert_eq!(wait.account, "a");
            assert_eq!(wait.native_session_id.as_deref(), Some("original-thread"));
            assert_eq!(wait.next_check_at, wait.reset_at.unwrap() + 30);
            if recovered == "b" {
                f.accounts(&["a","b"]);
                f.0.remember_session("original-thread".into(), "a".into()).unwrap();
            }
            let available = crate::usage::parse_codex(&serde_json::json!({"ordinaryUsageAllowed":true,"rateLimits":{}})).unwrap();
            crate::usage::put(f.0.home(recovered).unwrap(), available);
            let retry = StepHooks { quota_retry: Some(wait.clone()), ..Default::default() };
            let ctx = StepExecutionContext { resume_session_id: wait.native_session_id, ..ctx };
            let mut runs = 0;
            run_codex_account_attempts(&f.0, &ctx, &retry, |ctx, _, home| {
                runs += 1;
                assert_eq!(home.unwrap(), f.0.home(recovered).unwrap());
                assert_eq!(ctx.resume_session_id.as_deref(), (recovered == "a").then_some("original-thread"));
                if recovered == "b" { assert!(ctx.full_history_block.contains("prior-work")); }
                std::future::ready(Ok::<_, String>(()))
            }, |_| {}).await.unwrap();
            assert_eq!(runs, 1);
        }
    }

    #[test]
    fn all_six_codex_efforts_reach_new_resume_and_app_server() {
        for effort in crate::models::PROTOCOL_EFFORTS {
            let step = mk_step(AgentKind::Gpt, Some(crate::models::DEFAULT_GPT_MODEL),
                               EffortLevel::from_protocol(effort), Some(effort));
            for permission_mode in [PermissionMode::AskApproval, PermissionMode::FullControl] {
                let config = AppConfig { permission_mode, ..Default::default() };
                for sid in [None, Some("same-thread")] {
                    let spec = build_invocation(&step, "prompt", &config, None, None, sid, &[], &[]).unwrap();
                    assert_eq!(spec.effective_effort, effort);
                    if permission_mode == PermissionMode::FullControl {
                        assert!(spec.args.contains(&format!("model_reasoning_effort=\"{effort}\"")));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn recovery_requires_verified_usage_and_rearms_after_another_limit() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a"]);
        let now = chrono::Utc::now().timestamp();
        f.0.remember_session("owned".into(), "a".into()).unwrap();
        f.0.mark_exhausted("a", now - 1).unwrap();
        let ctx = StepExecutionContext { resume_session_id: Some("owned".into()), ..Default::default() };
        let retry = StepHooks {
            quota_retry: Some(crate::quota::QuotaWait::new("a".into(), Some("owned".into()), now - 60, None, true, 0)),
            ..Default::default()
        };
        let blocked: Result<(), String> = run_codex_account_attempts(&f.0, &ctx, &retry,
            |_, _, _| async { panic!("冷却过期不等于官方确认恢复") }, |_| {}).await;
        assert!(blocked.is_err());
        let wait = retry.quota_wait.lock().unwrap().take().unwrap();
        assert_eq!(wait.checks, 1);
        assert_eq!(wait.native_session_id.as_deref(), Some("owned"));
        let available = crate::usage::parse_codex(&serde_json::json!({"ordinaryUsageAllowed":true,"rateLimits":{}})).unwrap();
        crate::usage::put(f.0.home("a").unwrap(), available);
        let retry = StepHooks { quota_retry: Some(wait), ..Default::default() };
        let result: Result<(), String> = run_codex_account_attempts(&f.0, &ctx, &retry, |ctx, _, _| {
            assert_eq!(ctx.resume_session_id.as_deref(), Some("owned"));
            std::future::ready(Err(format!("{CODEX_QUOTA_ERROR_PREFIX}You’ve hit your usage limit.")))
        }, |_| {}).await;
        assert!(result.is_err());
        let wait = retry.quota_wait.lock().unwrap().take().unwrap();
        assert_eq!(wait.checks, 2);
        assert!(wait.next_check_at >= now + 240);
        assert_eq!(wait.reset_at, None);
        assert_eq!(wait.native_session_id.as_deref(), Some("owned"));
    }

    #[tokio::test]
    async fn codex_disable_during_attempt_blocks_fallback_and_reselects_on_replay() {
        use crate::codex_accounts::{tests::Fixture, PoolAction};
        let f = Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("old-a".into(), "a".into()).unwrap();
        let ctx = StepExecutionContext { resume_session_id: Some("old-a".into()), ..Default::default() };
        let mut attempts = Vec::new();
        run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, hooks, home| {
            let home = home.unwrap();
            attempts.push(home.file_name().unwrap().to_string_lossy().into_owned());
            if attempts.len() == 1 {
                f.0.configure(Some(PoolAction::Enable { name: "a".into(), enabled: false })).unwrap();
                let blocked: Result<(), String> = hooks.with_account_enabled(|| panic!("禁用后不能再启动子进程"));
                assert!(blocked.unwrap_err().contains("已禁用"));
                std::future::ready(Err(format!("{CODEX_SESSION_INVALID_PREFIX}thread old-a not found")))
            } else {
                assert!(ctx.resume_session_id.is_none());
                std::future::ready(Ok(()))
            }
        }, |_| {}).await.unwrap();
        assert_eq!(attempts, ["a", "b"]);
    }

    #[tokio::test]
    async fn codex_disable_during_init_reselects_only_on_the_original_disabled_error() {
        use crate::codex_accounts::{tests::Fixture, PoolAction};
        for (has_b, sent) in [(true, false), (false, false), (true, true)] {
            let f = Fixture::new();
            f.accounts(if has_b { &["a", "b"] } else { &["a"] });
            let hooks = StepHooks::default();
            let mut attempts = Vec::new();
            let mut turns = Vec::new();
            let result = run_codex_account_attempts(&f.0, &StepExecutionContext::default(), &hooks, |ctx, h, home| {
                let name = home.unwrap().file_name().unwrap().to_string_lossy().into_owned();
                attempts.push(name.clone());
                assert!(ctx.resume_session_id.is_none());
                if name == "a" {
                    if sent {
                        turns.push(name.clone());
                    }
                    f.0.configure(Some(PoolAction::Enable { name, enabled: false })).unwrap();
                    if sent {
                        return std::future::ready(Err("turn failed".to_string()));
                    }
                    return std::future::ready(h.with_account_enabled(|| panic!("禁用后不得发送 turn/start")));
                }
                turns.push(name);
                std::future::ready(Ok(()))
            }, |_| {}).await;
            if sent {
                assert_eq!(result.unwrap_err(), "turn failed");
                assert_eq!(attempts, ["a"]);
                assert_eq!(turns, ["a"]);
            } else if has_b {
                result.unwrap();
                assert_eq!(attempts, ["a", "b"]);
                assert_eq!(turns, ["b"]);
            } else {
                assert_eq!(result.unwrap_err(), "Codex 账号已全部禁用，请先解禁至少一个账号。");
                assert_eq!(attempts, ["a"]);
                assert!(turns.is_empty());
            }
            assert!(hooks.quota_wait.lock().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn disabled_pool_does_not_trigger_quota_recovery() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a", "b"]);
        for name in ["a", "b"] {
            f.usage(name, 0.0, 0.0);
            f.0.configure(Some(crate::codex_accounts::PoolAction::Enable { name: name.into(), enabled: false })).unwrap();
        }
        let view = crate::codex_accounts::PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.available_count, 0);
        assert!(view.next_session.is_none());
        let hooks = StepHooks::default();
        let result: Result<(), String> = run_codex_account_attempts(&f.0, &StepExecutionContext::default(), &hooks,
            |_, _, _| async { panic!("未启用的账号不得执行") }, |_| {}).await;
        assert_eq!(result.unwrap_err(), "Codex 账号已全部禁用，请先解禁至少一个账号。");
        assert!(hooks.quota_wait.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn codex_all_accounts_exhausted_stops_after_each_account_once() {
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a", "b"]);
        let mut accounts = Vec::new();
        let result: Result<(), String> = run_codex_account_attempts(&f.0, &StepExecutionContext::default(), &StepHooks::default(), |ctx, _, home| {
            assert!(ctx.resume_session_id.is_none());
            accounts.push(home.unwrap().file_name().unwrap().to_string_lossy().into_owned());
            std::future::ready(Err(format!("{CODEX_QUOTA_ERROR_PREFIX}usage_limit_exceeded")))
        }, |_| {}).await;
        let error = result.unwrap_err();
        assert_eq!(accounts, ["a", "b"]);
        assert!(error.contains("a：额度耗尽；预计恢复") && error.contains("b：额度耗尽；预计恢复"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_disable_during_init_after_thread_resume_starts_a_fresh_turn_on_b() {
        use crate::codex_accounts::{tests::Fixture, PoolAction};
        let f = Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("old-a".into(), "a".into()).unwrap();
        let store = f.0.clone();
        let hooks = StepHooks {
            on_native_session_id: Some(Arc::new(move |id| {
                if id.session_id == "old-a" {
                    store.configure(Some(PoolAction::Enable { name: "a".into(), enabled: false })).unwrap();
                }
            })),
            ..Default::default()
        };
        let ctx = StepExecutionContext { resume_session_id: Some("old-a".into()), ..Default::default() };
        let mut attempts = Vec::new();
        let out = run_codex_account_attempts(&f.0, &ctx, &hooks, |ctx, hooks, home| {
            let home = home.unwrap();
            attempts.push(home.file_name().unwrap().to_string_lossy().into_owned());
            async move {
                let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
                let cfg = AppConfig { permission_mode: PermissionMode::AskApproval, ..Default::default() };
                let mut spec = build_invocation(&step, "test", &cfg, None, None, ctx.resume_session_id.as_deref(), &[], &[])?;
                set_codex_home(&mut spec, Some(&home));
                let script = r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/resume' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"old-a"}}}' }
  'thread/start' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"new-b"}}}' }
  'turn/start' {
   if ($r.params.threadId -ne 'new-b') { throw 'unexpected turn on a' }
   '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"completed"}}}'
   exit
  }
 }
}
"#;
                spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
                spawn_and_verify(None, 1, AgentKind::Gpt, "disable during init", Path::new("powershell.exe"), &spec,
                    Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, StepTimeoutPolicy::default()).await
            }
        }, |_| {}).await.unwrap();
        assert!(out.success);
        assert_eq!(attempts, ["a", "b"]);
        assert_eq!(out.native_session_id.as_deref(), Some("new-b"));
        assert_eq!(f.0.session_owner("old-a").unwrap().as_deref(), Some("a"));
        assert_eq!(f.0.session_owner("new-b").unwrap().as_deref(), Some("b"));
        assert!(hooks.quota_wait.lock().unwrap().is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn t160_unicode_quota_takes_priority_over_thread_stderr_in_both_protocols() {
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
            let cfg = AppConfig { permission_mode, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            set_codex_home(&mut spec, Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
            let prelude = r#"
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$message = 'You' + [char]0x2019 + 've hit your usage limit. Try again at Dec 13th, 2026 7:14 PM.'
[Console]::Error.WriteLine('failed to record rollout items: thread missing-session not found')
"#;
            let script = if permission_mode == PermissionMode::FullControl {
                format!("{prelude}\n@{{type='turn.failed';error=@{{message=$message}}}} | ConvertTo-Json -Depth 8 -Compress; exit 1")
            } else {
                format!("{prelude}\n{}", r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/start' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"fixture"},"model":"fixture"}}' }
  'turn/start' {
   @{jsonrpc='2.0';method='turn/completed';params=@{turn=@{status='failed';error=@{message=$message}}}} | ConvertTo-Json -Depth 8 -Compress
   exit
  }
 }
}
"#)
            };
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
            let error = spawn_and_verify(None, 1, AgentKind::Gpt, "T160 terminal test", Path::new("powershell.exe"), &spec,
                Path::new(env!("CARGO_MANIFEST_DIR")), &StepHooks::default(), StepTimeoutPolicy::default()).await.err().unwrap();
            assert!(error.starts_with(CODEX_QUOTA_ERROR_PREFIX), "{error}");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_session_lookup_errors_escape_resume_fallback_in_both_protocols() {
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
            let cfg = AppConfig { permission_mode, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, Some("missing-session"), &[], &[]).unwrap();
            set_codex_home(&mut spec, Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
            let script = if permission_mode == PermissionMode::FullControl {
                r#"'{"type":"turn.failed","error":{"message":"thread missing-session not found"}}'; exit 1"#
            } else {
                r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/resume' { '{"jsonrpc":"2.0","id":2,"error":{"message":"thread missing-session not found"}}'; exit }
 }
}
"#
            };
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
            let error = spawn_and_verify(None, 1, AgentKind::Gpt, "invalid session terminal test", Path::new("powershell.exe"), &spec,
                Path::new(env!("CARGO_MANIFEST_DIR")), &StepHooks::default(), StepTimeoutPolicy::default()).await.err().unwrap();
            assert!(error.starts_with(CODEX_SESSION_INVALID_PREFIX), "{error}");
        }
    }

    #[test]
    fn context_trace_rejects_wrong_thread_turn_time_and_partial_lines() {
        let trace = CodexTrace { home:PathBuf::new(),resume:None,started:1 };
        let mut lines = [
            json!({"type":"session_meta","payload":{"id":"thread"}}),
            json!({"timestamp":"2026-12-29T02:00:30.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"type":"compacted","payload":{}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_usage_includes_reasoning":true,
                "last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":30000},
                "model_context_window":100000}}}),
        ];
        let encode = |lines: &[Value]| lines.iter().map(|v| format!("{v}\n")).collect::<String>();
        let input = encode(&lines);
        let read = |data:&str, thread:&str, turn:&str| trace.read(&mut TraceCursor::default(),data.as_bytes(),thread,Some(turn),None,1);
        let mut cursor = TraceCursor::default();
        let last = input.trim_end().rfind('\n').unwrap() + 1;
        assert!(trace.read(&mut cursor,input.trim_end().as_bytes(),"thread",Some("turn"),None,1).is_none());
        assert_eq!(cursor.bytes as usize, last);
        let estimate = trace.read(&mut cursor,&input.as_bytes()[last..],"thread",Some("turn"),None,1).unwrap();
        assert_eq!(cursor.bytes as usize, input.len());
        assert_eq!(read(&input,"thread","turn").unwrap().used_tokens,estimate.used_tokens);
        assert_eq!(estimate.accuracy,ContextUsageAccuracy::EstimatedOfficial);
        let mut update = json!({"last":{"totalTokens":30000,"inputTokens":0,"cachedInputTokens":0,
            "outputTokens":0,"reasoningOutputTokens":0},"modelContextWindow":100000,"total":{"totalTokens":90000}});
        assert!(CodexTrace::matches_update(&estimate,&update));
        update["last"]["totalTokens"] = json!(90000);
        assert!(!CodexTrace::matches_update(&estimate,&update));
        assert!(read(&input,"other","turn").is_none());
        assert!(read(&input,"thread","other").is_none());
        assert!(trace.read(&mut TraceCursor::default(),input.as_bytes(),"thread",Some("turn"),None,2).is_none());
        assert!(read(input.trim_end(),"thread","turn").is_none());
        assert!(read(&encode(&lines[1..]),"thread","turn").is_none());
        lines[1]["timestamp"] = json!("1970-01-01T00:00:00.000Z");
        assert!(read(&encode(&lines),"thread","turn").is_none());
    }

    #[test]
    fn codex_home_is_child_only_for_exec_and_app_server_and_absent_by_default() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let cfg = AppConfig { permission_mode, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            set_codex_home(&mut spec, None);
            let hooks = StepHooks {
                codex_account:Some((crate::codex_accounts::AccountStore::current(), "fixture".into())),
                on_context_usage:Some(Arc::new(|_| {})), ..Default::default()
            };
            assert!(CodexTrace::start(&spec,&hooks).is_none());
            if permission_mode == PermissionMode::FullControl {
                assert_eq!(spec.args[0],"exec");
                assert!(spec.args.iter().any(|a| a == "--approve-for-me"));
                assert!(spec.args.iter().any(|a| a == "--json"));
            } else {
                assert_eq!(spec.args,["app-server","--stdio"]);
            }
            assert!(!spec.envs.contains_key("CODEX_HOME"));
            assert!(create_command(Path::new("codex.exe"), &spec, Path::new("."))
                .as_std().get_envs().all(|(key, _)| key != "CODEX_HOME"));
            let home = Path::new("C:\\Harness data\\codex-accounts\\fixture");
            set_codex_home(&mut spec, Some(Path::new("C:\\unrelated\\.codex")));
            assert!(CodexTrace::start(&spec,&hooks).is_none());
            set_codex_home(&mut spec, Some(home));
            #[cfg(windows)]
            assert!(CodexTrace::start(&spec,&hooks).is_some());
            let cmd = create_command(Path::new("codex.exe"), &spec, Path::new("."));
            assert!(cmd.as_std().get_envs().any(|(key, value)| key == "CODEX_HOME" && value == Some(home.as_os_str())));
            assert_eq!(&spec.args[..2], &["-c", "cli_auth_credentials_store=\"file\""]);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_pool_captures_quota_from_both_execution_protocols() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let cfg = AppConfig { permission_mode, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            set_codex_home(&mut spec, Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
            let script = if permission_mode == PermissionMode::FullControl {
                r#"'{"type":"item.completed","item":{"type":"agent_message","text":"partial answer"}}'; '{"type":"turn.failed","error":{"message":"fixture stopped","codexErrorInfo":"usageLimitExceeded"}}'; exit 1"#
            } else {
                r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/start' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"fixture"},"model":"fixture"}}' }
  'turn/start' {
   '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"fixture stopped","codexErrorInfo":"usageLimitExceeded"}}}}'
   exit
  }
 }
}
"#
            };
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
            let err = spawn_and_verify(None, 1, AgentKind::Gpt, "quota test", Path::new("powershell.exe"), &spec,
                Path::new(env!("CARGO_MANIFEST_DIR")), &StepHooks::default(), StepTimeoutPolicy::default())
                .await.err().expect("quota must escape normal model fallback and acceptance");
            assert!(err.contains("usageLimitExceeded"), "{err}");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_pool_does_not_treat_assistant_content_as_quota_error() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let mut spec = build_invocation(&step, "test", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
        set_codex_home(&mut spec, Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
            r#"'{"type":"item.completed","item":{"type":"agent_message","text":"usage limit reached is an example"}}'; '{"type":"turn.failed","error":{"message":"connection reset"}}'; exit 1"#.into()];
        let out = spawn_and_verify(None, 1, AgentKind::Gpt, "negative quota test", Path::new("powershell.exe"), &spec,
            Path::new(env!("CARGO_MANIFEST_DIR")), &StepHooks::default(), StepTimeoutPolicy::default()).await.unwrap();
        assert!(!out.success);
        assert!(out.text.contains("usage limit reached"));
    }

    #[test]
    fn rollout_lag_distinguishes_old_samples_from_new_conflicts() {
        let event = |n: u64| json!({"last":{"inputTokens":n,"cachedInputTokens":0,"outputTokens":20,
            "reasoningOutputTokens":5,"totalTokens":n+20},"modelContextWindow":10000,"total":{"totalTokens":75000}});
        let current = event(6000);
        let old = event(2000);
        let mut reading = ContextUsageSnapshot::app_window("thread", &old).unwrap();
        assert!(CodexTrace::behind_update(&reading, Some(&reading), &[], &current));
        assert!(CodexTrace::behind_update(&reading, None, &[old, event(4000)], &current));
        assert!(!CodexTrace::behind_update(&reading, None, &[], &current));
        for total in [74999, 75000, 75001] {
            reading.breakdown.as_mut().unwrap().reference_total_tokens = Some(total);
            assert_eq!(CodexTrace::behind_update(&reading, None, &[], &current), total < 75000);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pooled_app_server_reports_before_rollout_catches_up_and_rechecks_at_completion() {
        check_pooled_updates(RolloutLag::NoBytes, &[
            ("codex_rollout", 2020), ("codex_app_server", 4020), ("codex_rollout", 4020),
        ]).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pooled_app_server_reports_with_intermediate_rows_before_token_count() {
        check_pooled_updates(RolloutLag::IntermediateRows, &[
            ("codex_rollout", 2020), ("codex_app_server", 4020), ("codex_rollout", 4020),
        ]).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pooled_app_server_reports_three_updates_with_rollout_one_response_behind() {
        check_pooled_updates(RolloutLag::OneBehind, &[
            ("codex_app_server", 2020), ("codex_app_server", 4020),
            ("codex_app_server", 6020), ("codex_rollout", 6020),
        ]).await;
    }

    #[cfg(windows)]
    enum RolloutLag { NoBytes, IntermediateRows, OneBehind }

    #[cfg(windows)]
    async fn check_pooled_updates(lag: RolloutLag, expected: &[(&str, u64)]) {
        use crate::codex_accounts::tests::Fixture;
        use std::io::Write;
        let pool = Fixture::new();
        pool.accounts(&["a"]);
        let home = pool.0.home("a").unwrap().join("codex-accounts/a");
        let thread = "019410ac-0000-7000-8000-000000000001";
        let day = chrono::DateTime::from_timestamp_millis(0x019410ac0000).unwrap()
            .with_timezone(&chrono::Local).format("%Y/%m/%d").to_string();
        let dir = home.join("sessions").join(day);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-test-{thread}.jsonl"));
        let sample = |n: u64| {
            let usage = json!({"input_tokens":n,"cached_input_tokens":0,"output_tokens":20,
                "reasoning_output_tokens":5,"total_tokens":n+20});
            let record = json!({"type":"token_usage_record","payload":{"thread_id":thread,"turn_id":"active",
                "session_id":thread,"model":"server-model","response_id":format!("r{n}"),"usage":usage}});
            let count = json!({"type":"event_msg","payload":{"type":"token_count","info":{
                "last_usage_includes_reasoning":true,"model_context_window":10000,"last_token_usage":usage}}});
            let item = json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":format!("c{n}")}});
            (format!("{item}\n{record}\n"), format!("{count}\n"))
        };
        let header = json!({"type":"session_meta","payload":{"id":thread}});
        let start = json!({"type":"event_msg","timestamp":"2099-01-01T00:00:00Z",
            "payload":{"type":"task_started","turn_id":"active"}});
        let (r1, c1) = sample(2000);
        let (r2, c2) = sample(4000);
        let (r3, c3) = sample(6000);
        // Each callback releases only the rows visible at the next notification.
        let (initial, inputs, append) = match lag {
            RolloutLag::NoBytes => (r1 + &c1, "2000,4000", vec![String::new(), r2 + &c2]),
            RolloutLag::IntermediateRows => (r1 + &c1, "2000,4000", vec![r2, c2]),
            RolloutLag::OneBehind => (r1, "2000,4000,6000", vec![c1 + &r2, c2 + &r3, c3]),
        };
        std::fs::write(&path, format!("{header}\n{start}\n{initial}")).unwrap();
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::AskApproval, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        set_codex_home(&mut spec, Some(&home));
        let script = r#"
while ($line = [Console]::ReadLine()) {
 switch (($line | ConvertFrom-Json).method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/start' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"THREAD"},"model":"server-model"}}' }
  'turn/start' {
   '{"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"active"}}}'
   foreach ($n in INPUTS) {
    $last = @{inputTokens=$n;outputTokens=20;totalTokens=($n+20);cachedInputTokens=0;reasoningOutputTokens=5}
    @{jsonrpc='2.0';method='thread/tokenUsage/updated';params=@{threadId='THREAD';turnId='active';tokenUsage=@{
      last=$last;modelContextWindow=10000;total=@{totalTokens=75000}
    }}} | ConvertTo-Json -Depth 8 -Compress
   }
   '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"THREAD","turn":{"id":"active","status":"completed"}}}'
   exit
  }
 }
}
"#.replace("THREAD",thread).replace("INPUTS", inputs);
        spec.args = vec!["-NoProfile".into(),"-NonInteractive".into(),"-Command".into(),script];
        let readings = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = readings.clone();
        let hooks = StepHooks {
            codex_account:Some((pool.0.clone(),"a".into())),
            on_context_usage:Some(Arc::new(move |u| {
                let mut observed = observed.lock().unwrap();
                observed.push((u.source, u.used_tokens));
                // The first callback is the initial prompt estimate.
                if let Some(rows) = observed.len().checked_sub(2).and_then(|i| append.get(i)) {
                    std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(rows.as_bytes()).unwrap();
                }
            })),
            ..Default::default()
        };
        assert!(CodexTrace::start(&spec,&hooks).is_some());
        let out = spawn_and_capture(1,AgentKind::Gpt,"window test",Path::new("powershell.exe"),&spec,
            Path::new(env!("CARGO_MANIFEST_DIR")),&hooks,StepTimeoutPolicy::default()).await.unwrap();
        assert!(out.success,"{}",out.stderr);
        let readings = readings.lock().unwrap();
        let actual: Vec<_> = readings[1..].iter().map(|(source, used)| (source.as_str(), *used)).collect();
        assert_eq!(actual, expected.iter().map(|&(s,n)| (s, Some(n))).collect::<Vec<_>>());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn app_server_emits_each_current_window_without_waiting_for_turn_end() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::AskApproval, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        let script = r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'thread/start' { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"fixture"},"model":"server-model"}}' }
  'turn/start' {
   '{"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"active"}}}'
   foreach ($n in 1000,2000,3000,4000) {
    $thread = if ($n -eq 1000) {'other'} else {'fixture'}
    $turn = if ($n -eq 3000) {'old'} else {'active'}
    $last = @{inputTokens=$n;outputTokens=20;totalTokens=($n+20);cachedInputTokens=0;reasoningOutputTokens=5}
    @{jsonrpc='2.0';method='thread/tokenUsage/updated';params=@{threadId=$thread;turnId=$turn;tokenUsage=@{
      last=$last;modelContextWindow=10000;total=@{totalTokens=75000}
    }}} | ConvertTo-Json -Depth 8 -Compress
   }
   '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"fixture","turn":{"id":"active","status":"completed"}}}'
   exit
  }
 }
}
"#;
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
        let readings = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = readings.clone();
        let hooks = StepHooks {
            on_context_usage:Some(Arc::new(move |u| observed.lock().unwrap().push(u))),
            ..Default::default()
        };
        let out = spawn_and_capture(1, AgentKind::Gpt, "window test", Path::new("powershell.exe"), &spec,
            Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, StepTimeoutPolicy::default()).await.unwrap();
        assert!(out.success, "{}", out.stderr);
        let readings = readings.lock().unwrap();
        assert_eq!(readings[0].accuracy, ContextUsageAccuracy::EstimatedLocal);
        assert_eq!(readings.iter().skip(1).map(|u| u.used_tokens).collect::<Vec<_>>(), [Some(2020), Some(4020)]);
        assert!(readings.iter().skip(1).all(|u| u.limit_tokens == Some(10000)
            && u.native_session_id.as_deref() == Some("fixture") && u.source == "codex_app_server"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn gemini_acp_full_stdio_replay_preserves_only_the_current_review() {
        let step = mk_step(AgentKind::Gemini, Some("gemini-4-neon"), EffortLevel::Max, Some("max"));
        let mut spec = build_invocation(&step, "echo", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
        assert_eq!(spec.protocol, ProtocolMode::AgyAcpFull);
        // Replay the agy 1.6.5 exchange over stdio, including setup history and
        // a foreign update. The review body and stop reason are from the echo.
        let script = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}' }
  'session/new' {
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"step-1","content":{"type":"text","text":"history"}}}}'
   '{"jsonrpc":"2.0","id":20,"result":{"sessionId":"s","configOptions":[{"id":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon"}]}]}}'
  }
  'session/set_config_option' {
   if ($r.params.configId -eq 'model' -and $r.params.value -eq 'gemini-4-neon') {
    '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","currentValue":"gemini-4-neon"},{"id":"thought_level","type":"select","currentValue":"high","options":[{"value":"low"},{"value":"medium"},{"value":"high"},{"value":"xhigh"}]}]}}'
   } elseif ($r.params.configId -eq 'thought_level' -and $r.params.value -eq 'xhigh') {
    '{"jsonrpc":"2.0","id":5,"result":{"configOptions":[{"id":"model","currentValue":"gemini-4-neon"},{"id":"thought_level","currentValue":"xhigh"}]}}'
   } else { exit 2 }
  }
  'session/prompt' {
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"think"},"messageId":"step-0"}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","currentValue":"gemini-4-neon"},{"id":"thought_level","currentValue":"high"}]}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"ing"},"messageId":"step-0"}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"{\"verdict\":\"不通过\",\"reason\":\"ACP echo T467\"}"},"messageId":"step-1"}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"{\"verdict\":\"通过\"}"},"messageId":"step-1"}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"usage_update","used":20000,"size":100000}}}'
   '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"sessionUpdate":"usage_update","used":99000,"size":100000}}}'
   '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn","usage":{"inputTokens":89762,"outputTokens":238,"thoughtTokens":221,"totalTokens":90000}}}'
   exit
  }
  default { exit 3 }
 }
}
"#;
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
        let configs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = configs.clone();
        let readings = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = readings.clone();
        let hooks = StepHooks {
            on_context_usage:Some(Arc::new(move |u| observed.lock().unwrap().push(u))),
            on_execution_config: Some(Arc::new(move |_, label, new_attempt| {
                captured.lock().unwrap().push((label, new_attempt));
            })),
            ..Default::default()
        };
        let out = spawn_and_verify(None, 1, AgentKind::Gemini, "ACP replay", Path::new("powershell.exe"),
            &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, StepTimeoutPolicy::default()).await.unwrap();
        assert!(out.success && out.has_final_reply, "{:?}", out.stderr);
        assert_eq!(out.text, r#"{"verdict":"不通过","reason":"ACP echo T467"}"#);
        assert_eq!(out.process_events.len(), 1);
        assert_eq!(out.process_events[0].detail.as_deref(), Some("thinking"));
        let readings = readings.lock().unwrap();
        assert_eq!(readings.len(),3);
        assert_eq!(readings[0].accuracy,ContextUsageAccuracy::EstimatedLocal);
        assert!(readings[0].used_tokens.unwrap() > 0);
        assert!(readings[1].breakdown.is_none());
        assert_eq!(readings[2].used_tokens,Some(20000));
        assert_eq!((readings[1].used_tokens,readings[1].limit_tokens),(Some(20000),Some(100000)));
        assert_eq!(readings[2].breakdown.as_ref().unwrap().reference_total_tokens,Some(90000));
        let result = crate::runner::step_result(AgentKind::Gemini, true, out.has_final_reply, out.text);
        assert_eq!(crate::runner::extract_review_conclusion(&result), "不通过");
        assert_eq!(*hooks.acp_effort.lock().unwrap(), Some(AcpEffort {
            sent: Some("xhigh".into()), reported: Some("high".into()),
        }));
        let configs = configs.lock().unwrap();
        assert_eq!(configs.iter().map(|(_, new)| *new).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(configs[2].0, "请求 max · ACP 下发 xhigh · 实际档位 high");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn gemini_captures_quota_in_both_protocols_and_ignores_assistant_text() {
        let step = mk_step(AgentKind::Gemini, Some("gemini-4-neon"), EffortLevel::XHigh, Some("xhigh"));
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let cfg = AppConfig { permission_mode, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            let script = if permission_mode == PermissionMode::FullControl {
                spec.protocol = ProtocolMode::StreamCli; // The fixture emits stream-json, not ACP.
                r#"
[Console]::Error.WriteLine('error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h35m37s.')
[Console]::Error.WriteLine('AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 3h35m37s.","status":"RESOURCE_EXHAUSTED","error_code":429}')
'{"event":"init","conversation_id":"agy-thread-1"}'
'{"event":"result","result":{"conversation_id":"agy-thread-1","status":"ERROR","response":""}}'
exit 3
"#
            } else {
                r#"
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  'session/new' { '{"jsonrpc":"2.0","id":20,"result":{"sessionId":"agy-thread-1"}}' }
  'session/prompt' {
   '{"jsonrpc":"2.0","id":4,"error":{"code":429,"message":"RESOURCE_EXHAUSTED: Individual quota reached. Resets in 3h35m37s."}}'
   exit
  }
 }
}
"#
            };
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
            let err = spawn_and_verify(
                None, 1, AgentKind::Gemini, "gemini quota test",
                Path::new("powershell.exe"), &spec, Path::new(env!("CARGO_MANIFEST_DIR")),
                &StepHooks::default(), StepTimeoutPolicy::default(),
            ).await.err().expect("gemini quota must escape fallback and artifact acceptance");
            assert!(err.starts_with(GEMINI_QUOTA_ERROR_PREFIX), "{err}");
            assert!(err.contains("Resets in 3h35m37s"), "{err}");
        }

        // Negative case: assistant text mentioning quota must NOT be classified as quota error.
        let mut spec = build_invocation(&step, "test", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
        spec.protocol = ProtocolMode::StreamCli;
        spec.args = vec![
            "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
            concat!(
                r#"'{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"Individual quota reached is an example"}}';"#,
                r#"[Console]::Error.WriteLine('connection reset by peer'); exit 1"#
            ).into(),
        ];
        let out = spawn_and_verify(
            None, 1, AgentKind::Gemini, "gemini negative quota test",
            Path::new("powershell.exe"), &spec, Path::new(env!("CARGO_MANIFEST_DIR")),
            &StepHooks::default(), StepTimeoutPolicy::default(),
        ).await.unwrap();
        assert!(!out.success);
        assert!(out.text.contains("Individual quota reached"));
    }

    #[tokio::test]
    async fn gemini_quota_attempts_precheck_capture_verify_and_rearm() {
        let ready_usage = || crate::usage::parse_gemini(&json!({
            "command": {"data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.9},
                    {"window": "5h", "remaining_fraction": 0.8}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 1.0},
                    {"window": "5h", "remaining_fraction": 1.0}
                ]}
            ]}}
        })).unwrap();
        let future_ts = chrono::Utc::now().timestamp() + 7200;
        let future_rfc = chrono::DateTime::from_timestamp(future_ts, 0).unwrap().to_rfc3339();
        let exhausted_usage = || crate::usage::parse_gemini(&json!({
            "command": {"data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.9},
                    {"window": "5h", "remaining_fraction": 0.0, "reset_time": future_rfc}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 1.0},
                    {"window": "5h", "remaining_fraction": 1.0}
                ]}
            ]}}
        })).unwrap();

        // 1. Pre-check already exhausted -> enters QuotaWait without invoking CLI.
        let hooks = StepHooks::default();
        let ctx = StepExecutionContext { resume_session_id: Some("agy-prev".into()), ..Default::default() };
        let res: Result<(), String> = run_gemini_attempts(
            Some("gemini-4-neon"), &ctx, &hooks,
            |_| std::future::ready(exhausted_usage()),
            |_, _| async { panic!("官方用量已耗尽时不应启动 agy") },
            |_| {},
        ).await;
        let err = res.unwrap_err();
        assert!(err.contains("额度耗尽") && err.contains("预计恢复"), "{err}");
        let wait = hooks.quota_wait.lock().unwrap().take().unwrap();
        assert_eq!(wait.account, "Gemini 模型池");
        assert_eq!(wait.pool.as_deref(), Some(crate::usage::GEMINI_MODELS_POOL));
        assert_eq!(wait.native_session_id.as_deref(), Some("agy-prev"));
        assert_eq!(wait.reset_at, Some(future_ts));
        assert_eq!(wait.next_check_at, future_ts + 30);

        // 2. Runtime quota failure captures new session id and parses reset time when official usage hasn't flipped yet.
        let hooks = StepHooks::default();
        let err: String = run_gemini_attempts(
            Some("gemini-4-neon"), &StepExecutionContext::default(), &hooks,
            |_| std::future::ready(ready_usage()),
            |_, h| async move {
                h.emit_native_session_id("agy-midrun");
                Err::<(), String>(format!("{GEMINI_QUOTA_ERROR_PREFIX}error: Individual quota reached. Resets in 3h35m37s."))
            },
            |_| {},
        ).await.unwrap_err();
        assert!(err.contains("额度耗尽") && err.contains("预计恢复"), "{err}");
        let wait = hooks.quota_wait.lock().unwrap().take().unwrap();
        assert_eq!(wait.native_session_id.as_deref(), Some("agy-midrun"));
        assert_eq!(wait.checks, 0);
        assert!(wait.reset_at.is_some());

        // 3. Recovery retry requires verified fresh ready usage; stale or exhausted blocks launch and increments checks.
        let retry = StepHooks { quota_retry: Some(wait.clone()), ..Default::default() };
        let retry_ctx = StepExecutionContext { resume_session_id: wait.native_session_id.clone(), ..Default::default() };
        let blocked: Result<(), String> = run_gemini_attempts(
            Some("gemini-4-neon"), &retry_ctx, &retry,
            |_| std::future::ready(exhausted_usage()),
            |_, _| async { panic!("官方用量未确认恢复时不得启动 agy") },
            |_| {},
        ).await;
        assert!(blocked.is_err());
        let wait2 = retry.quota_wait.lock().unwrap().take().unwrap();
        assert_eq!(wait2.checks, 1);
        assert_eq!(wait2.native_session_id.as_deref(), Some("agy-midrun"));

        // 4. Verified ready usage runs and resumes native session id.
        let retry = StepHooks { quota_retry: Some(wait2), ..Default::default() };
        let mut ran = false;
        run_gemini_attempts(
            Some("gemini-4-neon"), &retry_ctx, &retry,
            |_| std::future::ready(ready_usage()),
            |ctx, _| {
                ran = true;
                assert_eq!(ctx.resume_session_id.as_deref(), Some("agy-midrun"));
                std::future::ready(Ok::<_, String>(()))
            },
            |_| {},
        ).await.unwrap();
        assert!(ran);
    }
    use crate::models::{EffortLevel, ExecutionMode};

    fn mk_step(
        agent: AgentKind,
        model: Option<&str>,
        effort: EffortLevel,
        eff_str: Option<&str>,
    ) -> TaskStep {
        TaskStep {
            role: None,
            index: 1,
            agent,
            instruction: "do work".to_string(),
            model: model.map(|s| s.to_string()),
            effort,
            effective_effort: eff_str.map(|s| s.to_string()),
            auto_routed: false,
            explicit_model: None,
            explicit_effort: None,
        }
    }

    #[test]
    fn acp_missing_model_records_warning_and_done_note() {
        let step = mk_step(AgentKind::Gemini, Some("gpt-9.9-fake"), EffortLevel::Medium, None);
        let spec = build_invocation(&step, "hello", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
        for res in [
            json!({"models":{"availableModels":[{"modelId":"gemini-real"}],"currentModelId":"gemini-real"}}),
            json!({"models":{"availableModels":[]}}),
            json!({}),
        ] {
            assert_eq!(pick_acp_model_id(&res, Some("gpt-9.9-fake"), "medium"), None);
            let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured = logs.clone();
            let hooks = StepHooks { on_log: Some(Arc::new(move |msg| captured.lock().unwrap().push(msg))), ..StepHooks::default() }
                .for_invocation(&spec, false);
            let ctx = WatchdogRunContext::new("model test".into());
            assert_eq!(acp_model_selection(&res, &spec, &hooks, &ctx), None);
            let handle = hooks.native_session("acp".into());
            assert!(handle.used_fallback_model && hooks.used_fallback_model());
            assert!(handle.requested_model.is_none());
            assert_eq!(handle.reported_model, acp_reported_model(&res));
            assert!(!hooks.for_invocation(&spec, false).used_fallback_model());
            let notes = ctx.take_action_notes();
            assert_eq!(*logs.lock().unwrap(), notes);
            assert_eq!(notes.len(), 1);
            for expected in ["模型警告", "要求模型：gpt-9.9-fake", "实际模型：", "可用列表：", "最终使用默认模型", "路由配置默认值"] {
                assert!(notes[0].contains(expected), "{}", notes[0]);
            }
            if res.pointer("/models/availableModels").is_none() {
                assert!(notes[0].contains("可用列表：执行端未提供"));
            } else if res.pointer("/models/availableModels").unwrap().as_array().unwrap().is_empty() {
                assert!(notes[0].contains("可用列表：[]"));
            } else {
                assert!(notes[0].contains("gemini-real"));
            }
        }
    }

    #[test]
    fn acp_new_and_resume_read_levels_after_model_switch_and_audit_actual_value() {
        let options = |current: &str| json!({"configOptions":[
            {"id":"model","type":"select","currentValue":"gemini-4-neon",
             "options":[{"value":"gemini-4-neon"}]},
            {"id":"thought_level","type":"select","currentValue":current,
             "options":[{"value":"low"},{"value":"medium"},{"value":"high"},{"value":"xhigh"}]}
        ]});
        for (id, requested, sent, reported) in [
            (20, "max", "xhigh", "xhigh"), (2, "high", "high", "high"),
            (2, "max", "xhigh", "high"), (20, "medium", "medium", "medium"),
        ] {
            let step = mk_step(AgentKind::Gemini, Some("gemini-4-neon"), EffortLevel::Max, Some(requested));
            let spec = build_invocation(&step, "hello", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
            let mut setup = AcpSetup::default();
            let hooks = StepHooks::default();
            let ctx = WatchdogRunContext::new("config".into());
            let mut initial = options("high");
            initial["configOptions"][0]["currentValue"] = json!("gemini-4-carbon");
            initial["configOptions"][1]["options"] = json!([{"value":"high"}]);
            let select = setup.next_request(id, "s", &initial, &spec, &hooks, &ctx);
            assert_eq!(select["method"], "session/set_config_option");
            assert_eq!(select["params"], json!({"sessionId":"s","configId":"model","value":"gemini-4-neon"}));
            let level = setup.next_request(3, "s", &options("high"), &spec, &hooks, &ctx);
            assert_eq!(level["method"], "session/set_config_option");
            assert_eq!(level["params"], json!({"sessionId":"s","configId":"thought_level","value":sent}));
            let prompt = setup.next_request(5, "s", &options(reported), &spec, &hooks, &ctx);
            assert_eq!(prompt["method"], "session/prompt");
            assert!(prompt["params"]["prompt"][0]["text"].as_str().unwrap()
                .contains(&format!("实际生效档位：{reported}")));
            assert_eq!(hooks.reported_model.lock().unwrap().as_deref(), Some("gemini-4-neon"));
            assert_eq!(*hooks.acp_effort.lock().unwrap(), Some(AcpEffort {
                sent: Some(sent.into()), reported: Some(reported.into()),
            }));
            let notes = ctx.take_action_notes();
            assert!(notes[0].contains(&format!("请求 {requested} · ACP 下发 {sent} · 实际档位 {reported}")));
        }
    }

    #[test]
    fn acp_no_level_is_explicit_and_legacy_variant_selection_is_order_independent() {
        let step = mk_step(AgentKind::Gemini, Some("gemini-pro-orchestrator-neon"), EffortLevel::Max, None);
        let spec = build_invocation(&step, "hello", &AppConfig::default(), None, None, None, &[], &[]).unwrap();
        let mut setup = AcpSetup::default();
        let hooks = StepHooks::default();
        let ctx = WatchdogRunContext::new("model".into());
        let no_level = json!({"configOptions":[{"id":"model","currentValue":"gemini-pro-orchestrator-neon",
            "options":[{"value":"gemini-pro-orchestrator-neon"}]}]});
        let select = setup.next_request(20, "s", &no_level, &spec, &hooks, &ctx);
        assert_eq!(select["params"]["value"], "gemini-pro-orchestrator-neon");
        let prompt = setup.next_request(3, "s", &no_level, &spec, &hooks, &ctx);
        assert_eq!(prompt["id"], 4);
        assert_eq!(*hooks.acp_effort.lock().unwrap(), Some(AcpEffort::default()));
        assert!(ctx.take_action_notes()[0].contains("请求 max · ACP 无法传递档位 · 实际档位 执行端未提供"));
        assert_eq!(acp_level("high", ["low", "xhigh"].into_iter()), Some("low"));

        let mut legacy = json!({"models":{"currentModelId":"gemini-4-neon-high","availableModels":[
            {"modelId":"gemini-4-neon-other-max"},{"modelId":"gemini-4-neon-high"},
            {"modelId":"gemini-4-neon-xhigh"},{"modelId":"gemini-4-neon-low"}]}});
        for _ in 0..2 {
            assert_eq!(pick_acp_model_id(&legacy, Some("gemini-4-neon"), "max").as_deref(), Some("gemini-4-neon-xhigh"));
            assert_eq!(pick_acp_model_id(&legacy, Some("gemini-4-neon"), "high").as_deref(), Some("gemini-4-neon-high"));
            assert_eq!(pick_acp_model_id(&legacy, Some("gemini-4"), "high"), None);
            legacy["models"]["availableModels"].as_array_mut().unwrap().reverse();
        }
        let mut setup = AcpSetup::default();
        let mut spec = spec;
        spec.effective_model = Some("gemini-4-neon".into());
        let select = setup.next_request(2, "s", &legacy, &spec, &hooks, &ctx);
        assert_eq!(select["params"]["modelId"], "gemini-4-neon-xhigh");
        setup.next_request(3, "s", &json!({}), &spec, &hooks, &ctx);
        assert!(hooks.reported_model.lock().unwrap().is_none());
        assert_eq!(*hooks.acp_effort.lock().unwrap(), Some(AcpEffort {
            sent: Some("xhigh".into()), reported: None,
        }));
    }

    #[test]
    fn mobile_acp_set_model_ack_is_not_a_model_report() {
        assert_eq!(acp_reported_model(&json!({})), None);
        assert_eq!(acp_reported_model(&json!({"modelId":"requested"})), None);
        assert_eq!(acp_reported_model(&json!({"models":{"currentModelId":"actual"}})).as_deref(), Some("actual"));
    }

    #[test]
    fn gpt_model_audit_never_claims_requested_model_as_actual() {
        let mut step = mk_step(AgentKind::Gpt, Some("gpt-9.9-fake"), EffortLevel::Medium, None);
        step.explicit_model = step.model.clone();
        for permission_mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let cfg = AppConfig { permission_mode, ..AppConfig::default() };
            for resume in [None, Some("test-session")] {
                let spec = build_invocation(&step, "hello", &cfg, None, None, resume, &[], &[]).unwrap();
                assert_eq!(spec.model_source, "任务明确指定");
                let note = model_fallback_note(&spec, 1, "codex", "工具默认模型");
                assert!(note.contains("已自动回退为 工具默认模型"));
                assert!(note.contains("要求模型：gpt-9.9-fake（来源：任务明确指定）"));
                assert!(note.contains("实际模型：执行端未提供；可用列表：执行端未提供"));
                assert!(!note.contains("实际模型：gpt-9.9-fake"));
                let fallback = build_invocation(&step, "hello", &cfg, Some(None), None, None, &[], &[]).unwrap();
                assert!(model_audit_note(&fallback, None, None).contains("要求模型：未指定（来源：执行端默认值）"));
                if spec.protocol == ProtocolMode::StreamCli {
                    assert_eq!(spec.stdin_prompt.as_deref(), Some("本次会话实际执行模型：未提供\nhello"));
                }
                let response = json!({"result":{"thread":{"id":"test"},"model":"server-model"}});
                assert_eq!(model_context("hello", codex_response_model(&response)), "本次会话实际执行模型：server-model\nhello");
                assert_eq!(codex_response_model(&json!({"result":{"thread":{"id":"test"}}})), None);
                assert!(is_model_unavailable_error("model gpt-9.9-fake not found"));
            }
        }
    }

    // Protocol fixtures verify the prompt received by the child, not only a formatting helper.
    #[cfg(windows)]
    #[tokio::test]
    async fn model_identity_protocol_new_and_resume() {
        for agent in [AgentKind::Gemini, AgentKind::Gpt] {
            for resume in [None, Some("resume-model-test")] {
                let step = mk_step(agent, Some("requested-model"), EffortLevel::Medium, None);
                let cfg = AppConfig { permission_mode: PermissionMode::AskApproval, ..AppConfig::default() };
                let mut spec = build_invocation(&step, "hello", &cfg, None, None, resume, &[], &[]).unwrap();
                let script = if agent == AgentKind::Gemini {
                    r#"
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  {$_ -in 'session/new','session/resume'} {
   @{jsonrpc='2.0';id=$r.id;result=@{sessionId='acp-model-test';models=@{currentModelId='server-default';availableModels=@(@{modelId='other-model'})}}} | ConvertTo-Json -Depth 8 -Compress
  }
  'session/prompt' {
   if ($r.params.prompt[0].text -ne "本次会话实际执行模型：server-default`nhello") { throw 'wrong ACP model prefix' }
   '{"jsonrpc":"2.0","id":4,"result":{}}'
   exit
  }
  'session/set_model' { throw 'missing model must use default' }
 }
}
"#
                } else {
                    r#"
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
while ($line = [Console]::ReadLine()) {
 $r = $line | ConvertFrom-Json
 switch ($r.method) {
  'initialize' { '{"jsonrpc":"2.0","id":1,"result":{}}' }
  {$_ -in 'thread/start','thread/resume'} { '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"codex-model-test"},"model":"server-model"}}' }
  'turn/start' {
   if ($r.params.input[0].text -ne "本次会话实际执行模型：server-model`nhello") { throw 'wrong Codex model prefix' }
   '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"completed"}}}'
   exit
  }
 }
}
"#
                };
                spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
                let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
                let captured = logs.clone();
                let hooks = StepHooks { on_log: Some(Arc::new(move |msg| captured.lock().unwrap().push(msg))), ..StepHooks::default() };
                let out = spawn_and_capture(1, agent, "protocol model test", Path::new("powershell.exe"), &spec,
                    Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, StepTimeoutPolicy::default()).await.unwrap();
                assert!(out.success, "{} {}", out.text, out.stderr);
                assert!(out.watchdog_notes.iter().any(|n| n.contains(if agent == AgentKind::Gemini { "实际模型：server-default" } else { "实际模型：server-model" })));
                assert!(logs.lock().unwrap().iter().any(|n| n.contains("要求模型：requested-model")));
            }
        }
    }

    #[test]
    fn deepseek_env_mapping_and_resume() {
        let step_high = mk_step(AgentKind::DeepSeek, None, EffortLevel::High, None);
        let cfg = AppConfig {
            gmail_app_password: String::new(),
            deepseek_api_key: "sk-unit-test".to_string(),
            poll_interval_secs: 30,
            permission_mode: PermissionMode::FullControl,
            ..AppConfig::default()
        };
        let spec = build_invocation(&step_high, "hello", &cfg, None, None, None, &[], &[]).unwrap();
        assert_eq!(
            spec.envs.get("ANTHROPIC_BASE_URL").map(|s| s.as_str()),
            Some("https://api.deepseek.com/anthropic")
        );
        assert_eq!(
            spec.envs.get("ANTHROPIC_AUTH_TOKEN").map(|s| s.as_str()),
            Some("sk-unit-test")
        );
        assert_eq!(
            spec.envs.get("ANTHROPIC_MODEL").map(|s| s.as_str()),
            Some("deepseek-v4-pro")
        );
        assert!(spec.args.contains(&"--setting-sources".to_string()));
        assert!(spec.args.contains(&"--model".to_string()));
        assert!(spec.args.contains(&"--output-format".to_string()));
        assert!(spec.args.contains(&"stream-json".to_string()));
        assert!(spec.args.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(spec.protocol, ProtocolMode::StreamCli);

        let ask_cfg = AppConfig {
            permission_mode: PermissionMode::AskApproval,
            ..cfg.clone()
        };
        let ask_spec =
            build_invocation(&step_high, "hello", &ask_cfg, None, None, None, &[], &[]).unwrap();
        assert!(!ask_spec
            .args
            .contains(&"--dangerously-skip-permissions".to_string()));
        assert!(ask_spec.args.contains(&"--permission-prompt-tool".to_string()));
        assert!(ask_spec.args.contains(&"stdio".to_string()));
        assert_eq!(ask_spec.protocol, ProtocolMode::ClaudeInteractive);

        let spec_resume = build_invocation(
            &step_high,
            "follow up",
            &cfg,
            None,
            None,
            Some("sess-uuid-1"),
            &[],
            &[],
        )
        .unwrap();
        assert!(spec_resume.args.contains(&"--resume".to_string()));
        assert!(spec_resume.args.contains(&"sess-uuid-1".to_string()));

        let step_none = mk_step(
            AgentKind::DeepSeek,
            Some("deepseek-flash"),
            EffortLevel::Low,
            Some("none"),
        );
        let spec_none =
            build_invocation(&step_none, "hi", &cfg, None, None, None, &[], &[]).unwrap();
        assert!(!spec_none.args.contains(&"--effort".to_string()));
    }

    #[test]
    fn agy_and_codex_args_resume_and_permission_modes() {
        let cfg = AppConfig::default();
        let agy_step = mk_step(
            AgentKind::Gemini,
            Some("gemini-3.8-flash"),
            EffortLevel::High,
            Some("xhigh"),
        );
        let agy_spec = build_invocation(
            &agy_step,
            "p",
            &cfg,
            None,
            None,
            Some("conv-123"),
            &[],
            &[PathBuf::from("D:\\workspace\\attachments\\s1")],
        )
        .unwrap();
        assert_eq!(agy_spec.protocol, ProtocolMode::AgyAcpFull);
        assert_eq!(agy_spec.resume_session_id.as_deref(), Some("conv-123"));
        assert!(agy_spec.args.contains(&"--add-dir".to_string()));
        let agy_spec = build_invocation(&agy_step, "p", &cfg, None, None, Some("conv-123"),
             &[PathBuf::from("image.png")], &[PathBuf::from("attachments")]).unwrap();
        assert!(agy_spec.args.contains(&"--conversation".to_string()));
        assert!(agy_spec.args.contains(&"conv-123".to_string()));
        assert!(agy_spec.args.contains(&"--output-format".to_string()));
        assert!(agy_spec.args.contains(&"stream-json".to_string()));
        assert!(agy_spec.args.contains(&"--add-dir".to_string()));
        assert_eq!(agy_spec.protocol, ProtocolMode::StreamCli);

        let ask_cfg = AppConfig {
            permission_mode: PermissionMode::AskApproval,
            ..AppConfig::default()
        };
        let agy_ask = build_invocation(&agy_step, "p", &ask_cfg, None, None, None, &[], &[]).unwrap();
        assert_eq!(agy_ask.args[0], "acp");
        assert!(!agy_ask
            .args
            .contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(agy_ask.protocol, ProtocolMode::AgyAcp);

        let gpt_step = mk_step(
            AgentKind::Gpt,
            Some("gpt-6.3-astra"),
            EffortLevel::Medium,
            Some("medium"),
        );
        let img = PathBuf::from("D:\\workspace\\attachments\\s1\\pic.png");
        let gpt_spec =
            build_invocation(&gpt_step, "p", &cfg, None, None, None, &[img.clone()], &[]).unwrap();
        assert!(gpt_spec.args.contains(&"--approve-for-me".to_string()));
        assert!(!gpt_spec.args.contains(&"--sandbox".to_string()));
        assert!(gpt_spec.args.contains(&"--json".to_string()));
        assert!(gpt_spec.args.contains(&"-i".to_string()));

        let gpt_ask =
            build_invocation(&gpt_step, "p", &ask_cfg, None, None, None, &[img.clone()], &[])
                .unwrap();
        assert_eq!(gpt_ask.args, vec!["app-server", "--stdio"]);
        assert_eq!(gpt_ask.protocol, ProtocolMode::CodexAppServer);

        let gpt_resume = build_invocation(
            &gpt_step,
            "p2",
            &cfg,
            None,
            None,
            Some("thread-abc"),
            &[img],
            &[],
        )
        .unwrap();
        assert_eq!(gpt_resume.args[0], "exec");
        assert_eq!(gpt_resume.args[1], "resume");
        assert!(gpt_resume.args.contains(&"thread-abc".to_string()));
        assert!(gpt_resume.args.contains(&"-i".to_string()));
        assert!(!gpt_resume.args.contains(&"--approve-for-me".to_string()));
    }

    #[test]
    fn structured_output_parsing_extracts_session_ids() {
        let agy_json = r#"{"conversation_id":"c-999","status":"SUCCESS","response":"Hello Gemini\n"}"#;
        let (text, sid) = parse_cli_structured_output(AgentKind::Gemini, agy_json, None);
        assert_eq!(text, "Hello Gemini");
        assert_eq!(sid.as_deref(), Some("c-999"));

        let codex_jsonl = "{\"type\":\"thread.started\",\"thread_id\":\"t-888\"}\n{\"type\":\"item.completed\",\"item\":{\"id\":\"item_1\",\"type\":\"agent_message\",\"text\":\"Hello GPT\"}}";
        let (text, sid) =
            parse_cli_structured_output(AgentKind::Gpt, codex_jsonl, Some("Clean File Text"));
        assert_eq!(text, "Clean File Text");
        assert_eq!(sid.as_deref(), Some("t-888"));

        let claude_json = r#"{"type":"result","session_id":"cl-777","result":"Hello DeepSeek"}"#;
        let (text, sid) = parse_cli_structured_output(AgentKind::DeepSeek, claude_json, None);
        assert_eq!(text, "Hello DeepSeek");
        assert_eq!(sid.as_deref(), Some("cl-777"));
    }

    #[test]
    fn model_error_detection() {
        assert!(is_model_unavailable_error("Error: model 'gpt-6.3-astra' not found"));
        assert!(is_model_unavailable_error("Invalid model specified: foo"));
        assert!(!is_model_unavailable_error("Network connection reset by peer"));
    }

    #[test]
    fn host_guard_protects_the_entire_task_and_defaults_to_no_arming() {
        let header = build_dispatch_header(AgentKind::Gpt, &[AgentKind::Gpt]);
        assert!(header.contains(&format!("harness.exe（PID {}）", std::process::id())));
        assert!(header.contains("整个任务执行期间不得停止、重启或覆盖此宿主"));
        assert!(header.contains("包括打包前结束旧版的操作"));
        assert!(header.contains("未经明确授权，不得布防或安排延后操作宿主"));
        assert!(header.contains("遇到冲突请说明并停止相关操作"));
        assert!(!header.contains("承载。不得停止、重启或覆盖此宿主"));
    }

    #[test]
    fn host_guard_and_explicit_arming_scope_reach_codex_together() {
        let authorization = "明确授权现在启动任务外等待进程，整单 DONE 后按要求主动关窗。";
        let task = crate::parser::parse_dispatch_body(
            &format!("任务：切换版本\n步骤：\n1. GPT：布防\n要求：{authorization}"),
            Some("T439"),
            None,
            "test",
        )
        .unwrap();
        let step = &task.steps[0];
        let cfg = AppConfig {
            permission_mode: PermissionMode::FullControl,
            ..AppConfig::default()
        };
        let dispatch = build_dispatch_prompt(&task, step, &[], &[AgentKind::Gpt], false);
        let header = build_dispatch_header(step.agent, &[AgentKind::Gpt]);
        assert!(header.contains("执行者和自动审批器适用同一授权范围"));
        assert!(header.contains("仅当用户在本次任务中明确授权任务外等待布防时"));
        assert!(header.contains("才可在任务执行期间启动独立等待进程"));
        assert!(header.contains("启动等待进程本身不违反宿主保护"));
        assert!(header.contains("仅可在整单任务结束后按授权范围和条件操作宿主"));
        assert!(header.contains("包括明确授权的主动关窗"));
        let prompt = compose_prompt_with_context("历史消息", &dispatch, "");
        for resume in [None, Some("thread-abc")] {
            let spec = build_invocation(step, &prompt, &cfg, None, None, resume, &[], &[]).unwrap();
            if resume.is_none() {
                assert!(spec.args.iter().any(|arg| arg == "--approve-for-me"));
            }
            assert_eq!(spec.args.last().map(String::as_str), Some("-"));
            let input = spec.stdin_prompt.unwrap();
            assert_eq!(input.matches(&header).count(), 1);
            assert!(input.contains(&format!("要求：{authorization}")));
        }
    }

    #[test]
    fn raw_prompt_has_no_injected_review_words() {
        let task = DispatchTask {
            task_id: "T001".to_string(),
            description: "新建 hello.txt".to_string(),
            mode: ExecutionMode::Serial,
            steps: vec![],
            requirements: "保持简单".to_string(),
            expected_return: "文件路径".to_string(),
            checkpoints: String::new(),
            reply_to: "a@b.com".to_string(),
            email_id: "id-1".to_string(),
            session_name: None,
            project_name: None,
            allowed_agents: None,
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        };
        let step = mk_step(AgentKind::Gemini, None, EffortLevel::Low, None);
        let p = build_raw_prompt(&task, &step, &[], false);
        assert!(!p.contains("审查"));
        assert!(!p.contains("优化"));
        assert!(!p.contains("改进"));

        let hdr = build_dispatch_header(AgentKind::DeepSeek, &[AgentKind::Gemini, AgentKind::DeepSeek]);
        assert!(hdr.contains("你是本次任务的 DeepSeek agent"));
        assert!(hdr.contains("本会话准入 agent：Gemini、DeepSeek"));
        assert!(!hdr.contains("GPT"));
        assert!(hdr.contains("只回答你自己的事"));
        assert!(!hdr.contains("审查"));
        assert!(!hdr.contains("优化"));
        assert!(!hdr.contains("改进"));
    }

    #[tokio::test]
    #[ignore]
    async fn e2e_streaming_process_and_approval_all_agents() {
        use std::sync::Mutex;

        let base_cfg = config::load_config();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("harness_e2e_v5_{nanos}"));
        std::fs::create_dir_all(&root).unwrap();

        let agents = [
            (AgentKind::Gemini, Some("gemini-3.8-flash"), "low"),
            (AgentKind::Gpt, Some("gpt-6.3-astra"), "low"),
            (AgentKind::DeepSeek, Some("deepseek-v4-pro"), "low"),
        ];

        // 1. Verify FullControl streaming events + project workdir for all 3 agents
        for (agent_kind, model, eff) in agents {
            let proj_dir = root.join(format!("full_{}", agent_kind.cli_name()));
            std::fs::create_dir_all(&proj_dir).unwrap();
            let step = mk_step(agent_kind, model, EffortLevel::Low, Some(eff));
            let mut step_run = step.clone();
            step_run.instruction =
                "在当前工作目录创建 demo.py 打印 HELLO_V5，然后用 python demo.py 运行它并告诉我输出。".to_string();
            let task = DispatchTask {
                task_id: format!("E2E_FULL_{}", agent_kind.cli_name()),
                description: step_run.instruction.clone(),
                mode: ExecutionMode::Serial,
                steps: vec![step_run.clone()],
                requirements: String::new(),
                expected_return: String::new(),
                checkpoints: String::new(),
                reply_to: String::new(),
                email_id: "local:E2E".to_string(),
                session_name: None,
                project_name: None,
                allowed_agents: None,
                return_files: None,
                clear_return_files: false,
                raw_attachments: Vec::new(),
                dispatch_attachments: Vec::new(),
                dispatch_attachment_notes: Vec::new(),
                dispatch_attachment_total_count: 0,
                send_mode: Default::default(),
                takeover: None,
            };
            let cfg = AppConfig {
                permission_mode: PermissionMode::FullControl,
                ..base_cfg.clone()
            };
            let live_seen = Arc::new(Mutex::new(Vec::<ProcessEvent>::new()));
            let live_clone = live_seen.clone();
            let hooks = StepHooks {
                on_event: Some(Arc::new(move |ev| {
                    live_clone.lock().unwrap().push(ev);
                })),
                ..StepHooks::default()
            };
            let res = run_step_with_hooks(
                &task,
                &step_run,
                &[],
                &StepExecutionContext::default(),
                &cfg,
                &proj_dir,
                &hooks,
                |_| {},
            )
            .await
            .unwrap_or_else(|e| panic!("FullControl {:?} failed: {e}", agent_kind));

            let live_cnt = live_seen.lock().unwrap().len();
            println!(
                "[FullControl {:?}] live_callbacks={} final_events={} demo_exists={} out={}",
                agent_kind,
                live_cnt,
                res.process_events.len(),
                proj_dir.join("demo.py").is_file(),
                truncate_log(&res.output, 120)
            );
            for ev in &res.process_events {
                println!("  - [{:?}/{:?}] {}", ev.kind, ev.status, ev.title);
            }
            assert!(live_cnt > 0, "{:?} should stream live events", agent_kind);
            assert!(
                !res.process_events.is_empty(),
                "{:?} should retain process_events",
                agent_kind
            );
            assert!(
                proj_dir.join("demo.py").is_file(),
                "{:?} should create demo.py inside project dir",
                agent_kind
            );
            assert!(
                res.output.contains("HELLO_V5"),
                "{:?} output should contain HELLO_V5",
                agent_kind
            );
        }

        // 2. Verify AskApproval interactive callback fires and approves cleanly for all 3 agents
        for (agent_kind, model, eff) in agents {
            let proj_dir = root.join(format!("ask_{}", agent_kind.cli_name()));
            std::fs::create_dir_all(&proj_dir).unwrap();
            let mut step_run = mk_step(agent_kind, model, EffortLevel::Low, Some(eff));
            step_run.instruction =
                "在当前工作目录创建 ask_ok.py 打印 APPROVED_V5，然后用 python ask_ok.py 运行它并告诉我输出。".to_string();
            let task = DispatchTask {
                task_id: format!("E2E_ASK_{}", agent_kind.cli_name()),
                description: step_run.instruction.clone(),
                mode: ExecutionMode::Serial,
                steps: vec![step_run.clone()],
                requirements: String::new(),
                expected_return: String::new(),
                checkpoints: String::new(),
                reply_to: String::new(),
                email_id: "local:E2E".to_string(),
                session_name: None,
                project_name: None,
                allowed_agents: None,
                return_files: None,
                clear_return_files: false,
                raw_attachments: Vec::new(),
                dispatch_attachments: Vec::new(),
                dispatch_attachment_notes: Vec::new(),
                dispatch_attachment_total_count: 0,
                send_mode: Default::default(),
                takeover: None,
            };
            let cfg = AppConfig {
                permission_mode: PermissionMode::AskApproval,
                ..base_cfg.clone()
            };
            let approvals = Arc::new(Mutex::new(Vec::<String>::new()));
            let ap_clone = approvals.clone();
            let hooks = StepHooks {
                on_event: Some(Arc::new(|_| {})),
                on_approval: Some(Arc::new(move |prompt: ApprovalPrompt| {
                    ap_clone.lock().unwrap().push(prompt.summary.clone());
                    Box::pin(async move { true })
                })),
                ..StepHooks::default()
            };
            let res = run_step_with_hooks(
                &task,
                &step_run,
                &[],
                &StepExecutionContext::default(),
                &cfg,
                &proj_dir,
                &hooks,
                |_| {},
            )
            .await
            .unwrap_or_else(|e| panic!("AskApproval {:?} failed: {e}", agent_kind));

            let ap_list = approvals.lock().unwrap().clone();
            println!(
                "[AskApproval {:?}] approval_prompts={:?} events={} out={}",
                agent_kind,
                ap_list,
                res.process_events.len(),
                truncate_log(&res.output, 120)
            );
            assert!(
                !ap_list.is_empty(),
                "{:?} should trigger at least one approval prompt in AskApproval mode",
                agent_kind
            );
            assert!(
                res.output.contains("APPROVED_V5"),
                "{:?} output should contain APPROVED_V5 after approval",
                agent_kind
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore]
    async fn e2e_gpt_image_generation_auto_attaches_without_path_in_reply() {
        let cfg = config::load_config();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let wd = std::env::temp_dir().join(format!("harness_e2e_gpt_img_{nanos}"));
        std::fs::create_dir_all(&wd).unwrap();
        let old_img = wd.join("preexisting.png");
        std::fs::write(&old_img, b"\x89PNG\r\n\x1a\nold").unwrap();

        let before = context::capture_image_snapshot(&context::workdir_snapshot_roots(&wd, true));

        let mut step = mk_step(AgentKind::Gpt, Some("gpt-6.3-astra"), EffortLevel::Low, Some("low"));
        step.instruction = "帮我画一张可爱橘猫的图片".to_string();
        let task = DispatchTask {
            task_id: "E2E_GPT_IMG".to_string(),
            description: step.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E_GPT_IMG".to_string(),
            session_name: None,
            project_name: None,
            allowed_agents: None,
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        };

        let res = run_step_with_hooks(
            &task,
            &step,
            &[],
            &StepExecutionContext::default(),
            &cfg,
            &wd,
            &StepHooks::default(),
            |_| {},
        )
        .await
        .expect("GPT image generation should succeed");

        let mut after_roots = context::workdir_snapshot_roots(&wd, true);
        after_roots.extend(context::agent_generated_image_dirs(
            AgentKind::Gpt,
            res.native_session_id.as_ref().map(|n| n.session_id.as_str()),
        ));
        let discovered = context::diff_new_or_modified_images(&before, &after_roots);
        println!(
            "[E2E GPT IMG] thread_id={:?} reply={:?} discovered={:?}",
            res.native_session_id, res.output, discovered
        );

        let mut seq = 0u32;
        let sid = format!("e2e_gpt_img_sess_{nanos}");
        let atts = context::extract_reply_attachments_with_sources(
            &sid,
            &res.output,
            &res.process_events,
            &discovered,
            &wd,
            &[],
            || {
                seq += 1;
                format!("att-g-{seq}")
            },
        );
        println!("[E2E GPT IMG] extracted_attachments={:?}", atts);
        assert!(
            atts.iter().any(|a| a.is_image && a.size_bytes > 1000),
            "GPT generated image must be auto-extracted as image attachment even without path in reply"
        );
        assert!(
            !atts.iter().any(|a| a.file_name == "preexisting.png"),
            "Pre-existing old image must not be attached"
        );

        // Second snapshot on same thread with no new image -> must yield 0 images (no duplicates)
        let before2 = context::capture_image_snapshot(&after_roots);
        let diff2 = context::diff_new_or_modified_images(&before2, &after_roots);
        assert!(diff2.is_empty(), "Old generated image must not be re-attached on next turn");

        let _ = std::fs::remove_dir_all(&wd);
        let _ = std::fs::remove_dir_all(config::session_attachments_dir(&sid));
    }

    #[tokio::test]
    #[ignore]
    async fn e2e_gpt_review_needed_picks_relevant_files_only() {
        let cfg = config::load_config();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let wd = std::env::temp_dir().join(format!("harness_e2e_review_pick_{nanos}"));
        std::fs::create_dir_all(wd.join("src")).unwrap();
        std::fs::create_dir_all(wd.join("node_modules/fake_pkg")).unwrap();
        std::fs::create_dir_all(wd.join("target/debug")).unwrap();

        std::fs::write(wd.join("src/calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
        std::fs::write(
            wd.join("src/test_calc.py"),
            "from calc import add\nassert add(2, 3) == 5\n",
        )
        .unwrap();
        std::fs::write(wd.join("node_modules/fake_pkg/index.js"), "module.exports = 1;\n")
            .unwrap();
        std::fs::write(wd.join("target/debug/app.exe"), vec![0u8; 2048]).unwrap();

        let body = r#"
任务编号：T901
任务：审查新建的计算模块并验收
执行方式：串行
步骤：
  1. GPT：审查 src/calc.py 和 src/test_calc.py，模型：gpt-6.3-astra，推理强度：低
返回：审查结论
返回文件：审查所需
"#;
        let task = crate::parser::parse_dispatch_body(body, Some("T901"), None, "m-901").unwrap();
        assert_eq!(task.return_files, Some(ReturnFilesSpec::ReviewNeeded));

        let res = run_step(
            &task,
            &task.steps[0],
            &[],
            &StepExecutionContext::default(),
            &cfg,
            &wd,
            |_| {},
        )
        .await
        .expect("GPT review step should succeed");

        println!("[E2E REVIEW NEEDED GPT OUTPUT]\n{}", res.output);
        let picked = crate::done_bundle::filter_review_paths(
            crate::done_bundle::parse_gpt_selected_files(&res.output),
            &wd,
        );
        println!("[E2E REVIEW NEEDED PICKED] {:?}", picked);
        assert!(
            picked.iter().any(|p| p.contains("calc.py")),
            "GPT should select src/calc.py"
        );
        assert!(
            !picked
                .iter()
                .any(|p| p.contains("node_modules") || p.contains("target") || p.ends_with(".exe")),
            "Must exclude dependencies and binaries"
        );

        let bundle = crate::done_bundle::prepare_done_attachments("T901", &picked, &wd);
        assert!(!bundle.attachments.is_empty());
        println!("[E2E REVIEW NEEDED BUNDLE] {}", bundle.attachments_line);

        let _ = std::fs::remove_dir_all(&wd);
    }

    #[cfg(windows)]
    fn is_pid_alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                text.contains(&format!("\"{pid}\""))
            }
            Err(_) => false,
        }
    }

    #[cfg(windows)]
    use std::os::windows::process::CommandExt as _;

    #[test]
    fn default_timeout_policy_and_messages_are_explicit() {
        let policy = StepTimeoutPolicy::default();
        assert_eq!(policy.idle_timeout, Duration::from_secs(600));
        assert_eq!(policy.idle_extend, Duration::from_secs(600));
        assert_eq!(policy.max_idle_extensions, 3);
        assert_eq!(policy.watchdog_interval, Duration::from_secs(1800));
        assert_eq!(policy.max_duration, Duration::from_secs(21_600));
        assert!(policy.watchdog_enabled);

        let idle_msg = format_stop_message(
            1,
            AgentKind::Gemini,
            MonitorStopReason::Idle { detail_note: None },
            policy,
            Duration::from_secs(1800),
            Some(4321),
        );
        assert!(is_step_timeout_error(&idle_msg));
        assert!(is_recoverable_step_error(&idle_msg));
        assert!(!is_recoverable_step_error(&format!("自动接续后仍失败：{idle_msg}")));
        assert!(!is_recoverable_step_error("[Codex 收尾异常] 额度耗尽或限流"));
        assert!(!is_recoverable_step_error("[Codex 收尾异常] 账号风控信号：官方提示选择模型"));
        assert!(idle_msg.contains("连续 10 分钟无输出/事件"));
        assert!(idle_msg.contains("已终止进程"));
        assert!(idle_msg.contains("PID 4321"));

        let ext_msg = format_stop_message(
            1,
            AgentKind::Gemini,
            MonitorStopReason::IdleExtensionsExhausted {
                extensions_used: 3,
                last_reason: Some("仍在等待编译".into()),
            },
            policy,
            Duration::from_secs(2400),
            Some(4322),
        );
        assert!(is_step_timeout_error(&ext_msg));
        assert!(ext_msg.contains("40 分钟"));
        assert!(ext_msg.contains("已延长 3 次"));
        assert!(ext_msg.contains("已终止进程"));
        assert!(ext_msg.contains("仍在等待编译"));

        let loop_msg = format_stop_message(
            1,
            AgentKind::Gemini,
            MonitorStopReason::WatchdogLoop {
                reason: "同一命令连续失败".into(),
            },
            policy,
            Duration::from_secs(1800),
            Some(5555),
        );
        assert!(is_step_timeout_error(&loop_msg));
        assert!(!is_recoverable_step_error(&loop_msg));
        assert!(loop_msg.contains("经 watchdog 检测陷入循环，已终止进程"));
        assert!(loop_msg.contains("同一命令连续失败"));

        let cap_msg = format_stop_message(
            2,
            AgentKind::Gpt,
            MonitorStopReason::MaxDuration,
            policy,
            Duration::from_secs(21_600),
            Some(8765),
        );
        assert!(is_step_timeout_error(&cap_msg));
        assert!(cap_msg.contains("360 分钟上限"));
        assert!(cap_msg.contains("已终止进程"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_terminal_drain_observes_exit_eof_tail_and_cancel() {
        assert_eq!(StepTimeoutPolicy::default().codex_finish_timeout, Duration::from_secs(3));
        const HOLD: &str = r#"
            $p = [Diagnostics.ProcessStartInfo]::new('powershell.exe','-NoProfile -NonInteractive -Command Start-Sleep -Seconds 2')
            $p.UseShellExecute = $false
            $p.CreateNoWindow = $true
            $p.RedirectStandardInput = $true
            [Diagnostics.Process]::Start($p).Dispose()
        "#;
        for (reply, tail, expected) in [
            (true, "", "ok"),
            (false, "exit 0", "最终消息缺失"),
            (true, HOLD, "stdout 未关闭=true"),
            (false, HOLD, "最终消息缺失"),
            (true, "while ($true) { '{}'; Start-Sleep -Milliseconds 50 }", "按最终答复收口"),
            (false, "Start-Sleep -Seconds 35", "最终消息缺失"),
            (true, r#"'{"type":"error","message":"usage_limit_exceeded"}'; Start-Sleep -Seconds 35"#, CODEX_QUOTA_ERROR_PREFIX),
            (true, "exit 7", "异常退出"),
            (true, r#"'{"type":"error","message":"tail"}'"#, "协议错误"),
            (true, "[Console]::Error.WriteLine('You' + [char]0x2019 + 've hit your usage limit.')", CODEX_QUOTA_ERROR_PREFIX),
            (true, "Start-Sleep -Seconds 3", USER_INTERRUPTED_MARKER),
        ] {
            let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
            let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            spec.envs.insert("CODEX_HOME".into(), env!("CARGO_MANIFEST_DIR").into());
            let script = format!(r#"
                [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
                if (${reply}) {{ '{{"type":"item.completed","item":{{"type":"agent_message","phase":"final_answer","text":"final"}}}}' }}
                '{{"type":"turn.completed"}}'
                [Console]::Out.Flush()
                {tail}
            "#);
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
            let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let capture = logs.clone();
            let cancel = StepCancelToken::new();
            let hooks = StepHooks {
                cancel_token: Some(cancel.clone()),
                on_log: Some(Arc::new(move |line| {
                    if expected == USER_INTERRUPTED_MARKER && line.contains("turn.completed") {
                        cancel.cancel();
                    }
                    capture.lock().unwrap().push(line);
                })),
                ..Default::default()
            };
            let policy = StepTimeoutPolicy {
                codex_finish_timeout: Duration::from_millis(400),
                max_duration: Duration::from_secs(6),
                ..Default::default()
            };
            let result = spawn_and_verify(None, 1, AgentKind::Gpt, "drain", Path::new("powershell.exe"),
                &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, policy).await;
            let log = logs.lock().unwrap().join("\n");
            assert!(log.contains("turn.completed"), "{expected}: {log}");
            match result {
                Ok(out) => {
                    assert!(out.success && out.has_final_reply && out.text == "final");
                    assert!(expected == "ok" || (reply && log.contains(expected)), "{expected}: {log}");
                    assert!(log.contains("[进程终态] codex：退出码 Some("), "{log}");
                }
                Err(e) => assert!(e.contains(expected) && !matches!(expected, "ok" | "按最终答复收口" | "stdout 未关闭=true"), "{expected}: {e}\n{log}"),
            }
        }
    }

    #[cfg(windows)]
    async fn codex_exit_with_inherited_pipe(
        mode: PermissionMode, output: &str, code: i32, expected: &str,
    ) -> String {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: mode, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        set_codex_home(&mut spec, Some(dir));
        let script = format!(r#"
            $p = [Diagnostics.ProcessStartInfo]::new('powershell.exe','-NoProfile -NonInteractive -Command Start-Sleep -Seconds 15')
            $p.UseShellExecute = $false
            $p.CreateNoWindow = $true
            $p.RedirectStandardInput = $true
            [Diagnostics.Process]::Start($p).Dispose()
            {output}
            [Console]::Out.Flush()
            exit {code}
        "#);
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
        let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = logs.clone();
        let calls = logs.clone();
        let hooks = StepHooks {
            on_log: Some(Arc::new(move |line| capture.lock().unwrap().push((Instant::now(), line)))),
            watchdog_judge: Some(Arc::new(move |_| {
                calls.lock().unwrap().push((Instant::now(), "watchdog called".to_string()));
                Box::pin(async { Err("unexpected watchdog".into()) })
            })),
            ..Default::default()
        };
        let policy = StepTimeoutPolicy {
            // Allow a loaded Windows host to start PowerShell. The independent
            // bound below still measures five seconds from the observed exit.
            idle_timeout: Duration::from_secs(10),
            watchdog_interval: Duration::from_secs(10),
            max_duration: Duration::from_secs(20),
            ..Default::default()
        };
        let err = spawn_and_verify(None, 1, AgentKind::Gpt, "inherited pipe", Path::new("powershell.exe"),
            &spec, dir, &hooks, policy).await.err().expect("abnormal exit");
        let logs = logs.lock().unwrap();
        let log = logs.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n");
        let (exit, _) = logs.iter().find(|(_, line)| line.contains("停止 watchdog")).expect(&log);
        eprintln!("{log}\n从退出到返回耗时 {:?}", exit.elapsed());
        assert!(exit.elapsed() < Duration::from_secs(5), "{log}");
        assert!(!log.contains("watchdog called") && !log.contains("延长空闲等待"), "{log}");
        assert!(log.contains(&format!("退出码 Some({code})")) && log.contains(expected), "{err}\n{log}");
        if mode == PermissionMode::FullControl {
            assert!(log.contains("stdout 未关闭=true"), "{log}");
        }
        err
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_exit_quota_drains_inherited_stdout_and_switches_account() {
        let err = codex_exit_with_inherited_pipe(PermissionMode::FullControl,
            r#"'{"type":"turn.failed","error":{"code":"usage_limit_exceeded","message":"thread missing-session not found" }}'"#,
            1, "额度耗尽").await;
        assert!(err.starts_with(CODEX_QUOTA_ERROR_PREFIX) && err.contains("usage_limit_exceeded"), "{err}");
        let f = crate::codex_accounts::tests::Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("old-a".into(), "a".into()).unwrap();
        let ctx = StepExecutionContext { resume_session_id: Some("old-a".into()), ..Default::default() };
        let mut attempts = Vec::new();
        run_codex_account_attempts(&f.0, &ctx, &StepHooks::default(), |ctx, _, home| {
            attempts.push(home.unwrap().file_name().unwrap().to_string_lossy().into_owned());
            std::future::ready(if attempts.len() == 1 { Err(err.clone()) } else {
                assert!(ctx.resume_session_id.is_none());
                Ok(())
            })
        }, |_| {}).await.unwrap();
        assert_eq!(attempts, ["a", "b"]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_exit_watchdog_skips_dead_process_in_both_protocols() {
        for mode in [PermissionMode::FullControl, PermissionMode::AskApproval] {
            let err = codex_exit_with_inherited_pipe(mode, "[Console]::Error.WriteLine('Selected model is at capacity')",
                7, "账号风控信号：模型容量不足").await;
            assert!(err.starts_with(CODEX_FINISH_ERROR_PREFIX) && err.contains("容量不足"), "{err}");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_exit_zero_without_reply_does_not_wait_for_descendant() {
        let err = codex_exit_with_inherited_pipe(PermissionMode::FullControl, "", 0, "缺少最终消息").await;
        assert!(err.contains("最终消息缺失"), "{err}");
    }

    #[test]
    fn codex_exit_classifies_risk_separately_from_quota() {
        for s in ["serverOverloaded", "Selected model is at capacity", "模型容量不足"] {
            assert_eq!(codex_exit_reason(s), Some("账号风控信号：模型容量不足"));
            assert!(codex_account_error(s).is_none());
        }
        for s in ["Please select a model", "Choose another model", "Please try a different model", "请选择其他模型"] {
            assert_eq!(codex_exit_reason(s), Some("账号风控信号：官方提示选择模型"));
            assert!(codex_account_error(s).is_none());
        }
        assert_eq!(codex_exit_reason("serverOverloaded\nYou’ve hit your usage limit."), Some("额度耗尽或限流"));
        assert_eq!(codex_exit_reason("stream disconnected"), None);
    }

    #[tokio::test]
    async fn periodic_loop_judgment_expires_when_activity_changes() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};
        let tracker = ActivityTracker::new();
        let active = tracker.clone();
        let cancel = StepCancelToken::new();
        let hooks = StepHooks {
            cancel_token: Some(cancel.clone()),
            watchdog_judge: Some(Arc::new(move |_| {
                active.touch();
                Box::pin(async {
                    Ok(WatchdogDecision { verdict: WatchdogVerdict::Loop,
                        confidence: WatchdogConfidence::High, reason: "已过期".into() })
                })
            })),
            on_log: Some(Arc::new(move |line| {
                if line.contains("忽略过期循环") { cancel.cancel(); }
            })),
            ..Default::default()
        };
        let policy = StepTimeoutPolicy { watchdog_interval: Duration::from_millis(10),
            max_duration: Duration::from_secs(2), ..Default::default() };
        assert_eq!(monitor_step_health(tracker, policy, hooks, WatchdogRunContext::new("test".into()), None).await,
            MonitorStopReason::UserInterrupted);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_completed_without_reply_needs_independently_verified_output() {
        let fixture = crate::artifact_acceptance::tests::fixture();
        let report = std::fs::read_to_string(&fixture.report).unwrap();
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        for complete in [false, true] {
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
                r#"'{"type":"turn.completed"}'; exit 0"#.into()];
            let body = if complete { format!("{report}\n补充核对结果。\n") } else { "# 未完成".into() };
            std::fs::write(&fixture.report, body).unwrap();
            let result = spawn_and_verify(Some(&fixture.gate), 1, AgentKind::Gpt, "report",
                Path::new("powershell.exe"), &spec, Path::new(env!("CARGO_MANIFEST_DIR")),
                &StepHooks::default(), StepTimeoutPolicy::default()).await;
            if complete {
                let out = result.unwrap();
                assert!(out.success && !out.has_final_reply && out.text.contains("产出核验"));
                assert!(!out.text.contains("turn.completed"));
            } else {
                assert_eq!(result.err().unwrap(), format!("{CODEX_FINISH_ERROR_PREFIX}{CODEX_MISSING_REPLY}"));
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_eof_decodes_unterminated_terminal_after_exit_or_stderr() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let policy = StepTimeoutPolicy { codex_finish_timeout: Duration::from_millis(400),
            max_duration: Duration::from_secs(12), watchdog_enabled: false, ..Default::default() };
        let completed = r#"{"type":"turn.completed"}"#;
        let failed = r#"{"type":"turn.failed","error":{"code":"usage_limit_exceeded","message":"thread old-session not found"}}"#;
        let thread = r#"'{"type":"thread.started","thread_id":"original-thread"}'"#;
        let reply = r#"'{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"final"}}'"#;
        for stderr in [false, true] {
            let tail = if stderr {
                "Start-Sleep -Milliseconds 200; [Console]::Error.WriteLine('diagnostic-only'); [Console]::Error.Flush(); Start-Sleep -Milliseconds 200"
            } else { "" };
            for (case, prefix, event) in [
                ("empty", "", completed), ("thread", thread, completed),
                ("reply", reply, completed), ("quota", "", failed),
            ] {
                let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
                set_codex_home(&mut spec, Some(dir));
                let script = format!("{prefix}\n[Console]::Out.Write('{event}')\n[Console]::Out.Flush()\n{tail}\nexit 0");
                spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
                let start = Instant::now();
                let result = spawn_and_verify(None, 1, AgentKind::Gpt, case, Path::new("powershell.exe"),
                    &spec, dir, &StepHooks::default(), policy).await;
                eprintln!("EOF {case} stderr={stderr} {:?} {:?}", start.elapsed(),
                    result.as_ref().map(|o| (o.success, o.has_final_reply, &o.text, &o.stderr)));
                match case {
                    "reply" => {
                        let out = result.unwrap();
                        assert!(out.success && out.has_final_reply && out.text == "final");
                        assert_eq!(out.stderr, if stderr { "diagnostic-only" } else { "" });
                    }
                    "quota" => assert!(result.err().unwrap().starts_with(CODEX_QUOTA_ERROR_PREFIX)),
                    _ => assert_eq!(result.err().unwrap(), format!("{CODEX_FINISH_ERROR_PREFIX}{CODEX_MISSING_REPLY}")),
                }
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_timeout_keeps_quota_from_unterminated_failure_line() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), r#"
            [Console]::Out.Write('{"type":"turn.failed","error":{"code":"usage_limit_exceeded","message":"thread missing-session not found"}}')
            [Console]::Out.Flush()
            Start-Sleep -Seconds 35
        "#.into()];
        let policy = StepTimeoutPolicy { idle_timeout: Duration::from_secs(3), watchdog_enabled: false,
            max_duration: Duration::from_secs(12), ..Default::default() };
        for pooled in [true, false] {
            if pooled {
                spec.envs.insert("CODEX_HOME".into(), dir.display().to_string());
            } else {
                spec.envs.remove("CODEX_HOME");
            }
            let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let capture = logs.clone();
            let hooks = StepHooks { on_log: Some(Arc::new(move |l| capture.lock().unwrap().push(l))), ..Default::default() };
            let error = spawn_and_verify(None, 1, AgentKind::Gpt, "quota timeout", Path::new("powershell.exe"),
                &spec, dir, &hooks, policy).await.err().unwrap();
            let log = logs.lock().unwrap().join("\n");
            eprintln!("pooled={pooled}\n{log}\n{error}");
            assert!(log.contains("[空运行自检]") && log.contains("退出原因 额度耗尽"));
            assert!(!is_recoverable_step_error(&error) && !is_step_timeout_error(&error));
            assert!(error.starts_with(if pooled { CODEX_QUOTA_ERROR_PREFIX } else { CODEX_FINISH_ERROR_PREFIX }));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_idle_distinguishes_fragmented_stdout_slow_io_spin_and_silence() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let policy = StepTimeoutPolicy { idle_timeout: Duration::from_secs(3), watchdog_enabled: false,
            max_duration: Duration::from_secs(12), ..Default::default() };
        for (case, work, advances) in [
            ("fragments", r#"
                [Console]::Out.Write('{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"')
                for ($i=0; $i -lt 40; $i++) {
                    [Console]::Out.Write('x'); [Console]::Out.Flush(); Start-Sleep -Milliseconds 180
                }
                [Console]::Out.WriteLine('"}}')
            "#, true),
            ("slow-io", r#"
                $file = [IO.File]::OpenRead([object].Assembly.Location)
                $buf = [byte[]]::new(4096)
                for ($i=0; $i -lt 40; $i++) {
                    [void]$file.Read($buf,0,4096); Start-Sleep -Milliseconds 100
                }
                $file.Dispose()
                '{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"final"}}'
            "#, true),
            ("spin", "$timer=[Diagnostics.Stopwatch]::StartNew(); while ($timer.Elapsed.TotalSeconds -lt 7) {}", false),
            ("silence", "Start-Sleep -Seconds 7", false),
        ] {
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            let script = format!("{work}\n'{{\"type\":\"turn.completed\"}}'");
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
            let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let capture = logs.clone();
            let hooks = StepHooks { on_log: Some(Arc::new(move |l| capture.lock().unwrap().push(l))), ..Default::default() };
            let start = Instant::now();
            let result = spawn_and_verify(None, 1, AgentKind::Gpt, case, Path::new("powershell.exe"),
                &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, policy).await;
            let log = logs.lock().unwrap().join("\n");
            eprintln!("{case} {:?}\n{log}", start.elapsed());
            assert_eq!(log.contains("仍在推进"), case == "slow-io");
            if advances {
                let out = result.unwrap();
                assert!(out.success && out.has_final_reply);
                assert_eq!(out.text, if case == "fragments" { "x".repeat(40) } else { "final".into() });
            } else {
                let error = result.err().unwrap();
                eprintln!("{error}");
                assert!(is_step_timeout_error(&error) && error.contains("连续 3 秒"));
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_slow_io_between_idle_samples_survives_multiple_deadlines() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let policy = StepTimeoutPolicy { idle_timeout: Duration::from_secs(3), watchdog_enabled: false,
            max_duration: Duration::from_secs(12), ..Default::default() };
        let hooks = StepHooks { on_log: Some(Arc::new(|line| eprintln!("{line}"))), ..Default::default() };
        // Only report timestamps after all transfers, so neither pipe keeps the process alive.
        let script = r#"
            $ErrorActionPreference = 'Stop'
            if ($writing) {
                $file = [IO.FileStream]::new([IO.Path]::GetTempFileName(), 'Open', 'Write', 'None', 4096, 'DeleteOnClose')
            } else {
                $file = [IO.File]::OpenRead([object].Assembly.Location)
            }
            $buf = [byte[]]::new(4096)
            $times = foreach ($ms in $schedule) {
                $remaining = $ms - ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - START_MS)
                if ($remaining -gt 0) { Start-Sleep -Milliseconds $remaining }
                if ($writing) {
                    $file.Write($buf,0,4096)
                    $file.Flush()
                } elseif ($file.Read($buf,0,4096) -ne 4096) { exit 1 }
                [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - START_MS
            }
            $file.Dispose()
            [Console]::Error.WriteLine(($times -join ','))
            '{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"final"}}'
            '{"type":"turn.completed"}'
        "#;
        for (writing, schedule) in [(false, "700,2500,4300,6100,7900"), (true, "1300,4100,6900,9700")] {
            let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
            let start = Instant::now();
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
            let script = format!("$writing=${writing}\n$schedule={schedule}\n{script}");
            spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
                script.replace("START_MS", &stamp.to_string())];
            let result = spawn_and_verify(None, 1, AgentKind::Gpt, "sparse I/O", Path::new("powershell.exe"),
                &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, policy).await;
            eprintln!("sparse writing={writing} {:?} {:?}", start.elapsed(),
                result.as_ref().map(|o| (o.success, o.has_final_reply, &o.text, &o.stderr)));
            let out = result.unwrap();
            assert!(out.success && out.has_final_reply && out.text == "final");
            assert_eq!(out.stderr.split(',').count(), schedule.split(',').count());
            assert!(out.process_events.iter().filter(|ev| ev.title == "长任务仍在运行").count() >= 2);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_session_callback_during_reads() {
        check_session_callback_io(false, 4550, 1000, false).await;
        check_session_callback_io(false, 4550, 0, false).await;
        check_session_callback_io(false, 4050, 1000, false).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_session_callback_during_writes() {
        check_session_callback_io(true, 5250, 450, false).await;
        check_session_callback_io(true, 5250, 0, false).await;
        check_session_callback_io(true, 4850, 450, false).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_session_callback_then_stopped_io_times_out() {
        check_session_callback_io(false, 4550, 1000, true).await;
    }

    #[cfg(windows)]
    async fn check_session_callback_io(writing: bool, event_ms: u64, delay_ms: u64, stop: bool) {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        let policy = StepTimeoutPolicy { idle_timeout: Duration::from_secs(3), watchdog_enabled: false,
            max_duration: Duration::from_secs(18), codex_finish_timeout: Duration::from_millis(400),
            ..Default::default() };
        let callback = Arc::new(std::sync::Mutex::new(None));
        let capture = callback.clone();
        let stopped_at = Arc::new(std::sync::Mutex::new(None));
        let stopped = stopped_at.clone();
        let hooks = StepHooks {
            on_native_session_id: Some(Arc::new(move |_| {
                let start = chrono::Utc::now().timestamp_millis();
                std::thread::sleep(Duration::from_millis(delay_ms));
                *capture.lock().unwrap() = Some((start, chrono::Utc::now().timestamp_millis()));
            })),
            on_log: Some(Arc::new(move |line| {
                let now = chrono::Utc::now().timestamp_millis();
                if line.contains("未观测到进程树推进") {
                    *stopped.lock().unwrap() = Some(now);
                }
                eprintln!("{now} {line}");
            })),
            ..Default::default()
        };
        // No progress output between the session event and the final transfer.
        let trace = std::env::temp_dir().join(format!("harness-io-{}-{writing}-{stop}.txt", std::process::id()));
        spec.envs.insert("IO_TRACE".into(), trace.display().to_string());
        let gap = if writing { 2800 } else { 2650 };
        let script = r#"
            $ErrorActionPreference = 'Stop'
            if ($writing) {
                $file = [IO.FileStream]::new([IO.Path]::GetTempFileName(), 'Open', 'Write', 'None', 4096, 'DeleteOnClose')
            } else {
                $file = [IO.File]::OpenRead([object].Assembly.Location)
            }
            $buf = [byte[]]::new(4096)
            $clock = [Diagnostics.Stopwatch]::StartNew()
            $times = foreach ($ms in @(0, $gap, $eventMs, (2*$gap), (3*$gap), (4*$gap))) {
                $remaining = $ms - $clock.ElapsedMilliseconds
                if ($remaining -gt 0) { Start-Sleep -Milliseconds $remaining }
                if ($ms -eq $eventMs) {
                    [Console]::Out.WriteLine('{"type":"thread.started","thread_id":"io-session"}')
                    [Console]::Out.Flush()
                    continue
                }
                if ($writing) { $file.Write($buf,0,4096); $file.Flush() }
                elseif ($file.Read($buf,0,4096) -ne 4096) { exit 1 }
                [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                if ($stop -and $ms -eq 2*$gap) { break }
            }
            $file.Dispose()
            [IO.File]::WriteAllText($env:IO_TRACE, ($times -join ','))
            if ($stop) { Start-Sleep -Seconds 16 }
            '{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"final"}}'
            '{"type":"turn.completed"}'
        "#;
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
            format!("$writing=${writing}; $gap={gap}; $eventMs={event_ms}; $stop=${stop}\n{script}")];
        let result = spawn_and_verify(None, 1, AgentKind::Gpt, "session I/O", Path::new("powershell.exe"),
            &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &hooks, policy).await;
        let end = chrono::Utc::now().timestamp_millis();
        let (start, finish) = callback.lock().unwrap().unwrap();
        eprintln!("writing={writing} stop={stop} event={event_ms} delay={delay_ms} callback={start}..{finish} end={end} {:?}",
            result.as_ref().map(|o| (o.success, o.has_final_reply, &o.text)));
        if !stop {
            let out = result.as_ref().unwrap();
            assert!(out.success && out.has_final_reply && out.text == "final");
        }
        let times = std::fs::read_to_string(&trace).unwrap();
        std::fs::remove_file(trace).unwrap();
        let times: Vec<i64> = times.split(',').map(|s| s.parse().unwrap()).collect();
        eprintln!("transfers={times:?}");
        assert_eq!(times.len(), if stop { 3 } else { 5 });
        assert!(times[2] > start);
        assert_eq!(times[2] < finish, event_ms + delay_ms > 2 * gap);
        if stop {
            let error = result.err().unwrap();
            assert!(is_step_timeout_error(&error) && error.contains("连续 3 秒"));
            assert!(stopped_at.lock().unwrap().unwrap() - times[2] >= 3000);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn silent_cli_doing_io_survives_idle_check_without_watchdog() {
        let step = mk_step(AgentKind::Gpt, None, EffortLevel::Medium, None);
        let cfg = AppConfig { permission_mode: PermissionMode::FullControl, ..Default::default() };
        let mut spec = build_invocation(&step, "test", &cfg, None, None, None, &[], &[]).unwrap();
        let script = r#"
            'start'
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while ($timer.Elapsed.TotalSeconds -lt 4) {
                [void][IO.File]::ReadAllBytes([object].Assembly.Location)
                Start-Sleep -Milliseconds 100
            }
            '{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"final"}}'
            '{"type":"turn.completed"}'
        "#;
        spec.args = vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script.into()];
        let policy = StepTimeoutPolicy { idle_timeout: Duration::from_secs(3),
            watchdog_enabled: false, ..StepTimeoutPolicy::default() };
        let out = spawn_and_verify(None, 1, AgentKind::Gpt, "quiet I/O", Path::new("powershell.exe"),
            &spec, Path::new(env!("CARGO_MANIFEST_DIR")), &StepHooks::default(), policy).await.unwrap();
        assert!(out.success && out.has_final_reply);
        assert!(out.process_events.iter().any(|ev| ev.title == "长任务仍在运行"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn activity_timeout_keeps_alive_when_output_streams_past_idle_limit() {
        use std::sync::Mutex;

        // Allow a loaded host to start PowerShell, then stream for 7.2s (> 6s idle).
        let script = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Write-Output '{"event":"init","conversation_id":"conv-active-1"}'
[Console]::Out.Flush()
for ($i = 1; $i -le 16; $i++) {
    Start-Sleep -Milliseconds 450
    Write-Output ('{"event":"step_update","step_update":{"step_index":' + $i + ',"state":"DONE","step_type":"agent_response","text_delta":"tick "}}')
    [Console]::Out.Flush()
}
Write-Output '{"event":"result","result":{"conversation_id":"conv-active-1","status":"SUCCESS","response":"STREAM_OK"}}'
[Console]::Out.Flush()
"#;
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let seen_sid = Arc::new(Mutex::new(None::<String>));
        let seen_sid_clone = seen_sid.clone();
        let hooks = StepHooks {
            on_native_session_id: Some(Arc::new(move |sid| {
                *seen_sid_clone.lock().unwrap() = Some(sid.session_id);
            })),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(6),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let res = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("test active stream".into()),
        )
        .await
        .expect("Continuous stdout past idle_timeout must NOT time out");

        assert!(res.success);
        assert_eq!(res.text, "STREAM_OK");
        assert_eq!(res.native_session_id.as_deref(), Some("conv-active-1"));
        assert_eq!(
            seen_sid.lock().unwrap().as_deref(),
            Some("conv-active-1"),
            "native_session_id must be emitted in real time"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn activity_timeout_stderr_output_also_resets_idle_timer() {
        // Start stderr immediately, then keep it active for 7.2s (> 6s idle).
        let script = r#"
for ($i = 1; $i -le 16; $i++) {
    [Console]::Error.WriteLine("progress $i")
    [Console]::Error.Flush()
    Start-Sleep -Milliseconds 450
}
Write-Output '{"event":"result","result":{"conversation_id":"conv-stderr-1","status":"SUCCESS","response":"STDERR_ALIVE_OK"}}'
"#;
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(6),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let res = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &StepHooks::default(),
            policy,
            WatchdogRunContext::new("test stderr".into()),
        )
        .await
        .expect("Periodic stderr output must keep step alive");

        assert!(res.success);
        assert_eq!(res.text, "STDERR_ALIVE_OK");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn idle_timeout_kills_entire_process_tree_and_preserves_native_session_id() {
        use std::sync::Mutex;

        // Child emits init conversation_id, spawns a grandchild powershell process sleeping 60s,
        // reports both PIDs to a temp file, then goes completely silent.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_tree_pids_{nanos}.txt"));
        let pid_file_str = pid_file.display().to_string();

        let script = format!(
            r#"
Write-Output '{{"event":"init","conversation_id":"conv-timeout-tree-1"}}'
[Console]::Out.Flush()
$grand = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile","-Command","Start-Sleep -Seconds 60") -WindowStyle Hidden -PassThru
Set-Content -Path "{pid_file_str}" -Value "$PID,$($grand.Id)"
Start-Sleep -Seconds 60
"#
        );
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let seen_sid = Arc::new(Mutex::new(None::<String>));
        let seen_sid_clone = seen_sid.clone();
        let hooks = StepHooks {
            on_native_session_id: Some(Arc::new(move |sid| {
                *seen_sid_clone.lock().unwrap() = Some(sid.session_id);
            })),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(6),
            max_duration: Duration::from_secs(15),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("test tree kill".into()),
        )
        .await
        .err()
        .expect("Silent child must time out");

        assert!(is_step_timeout_error(&err), "unexpected error: {err}");
        assert!(err.contains("已终止进程"), "must state process terminated: {err}");
        assert_eq!(
            seen_sid.lock().unwrap().as_deref(),
            Some("conv-timeout-tree-1"),
            "native session id must be captured before idle timeout"
        );

        // Give OS a brief moment to finalize process exit records, then verify BOTH parent and grandchild are dead
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pid_text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        let parts: Vec<u32> = pid_text
            .trim()
            .split(',')
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .collect();
        assert_eq!(
            parts.len(),
            2,
            "child should have written child & grandchild PIDs before hanging, got: {pid_text:?}"
        );
        let (child_pid, grand_pid) = (parts[0], parts[1]);
        assert!(
            !is_pid_alive(child_pid),
            "child process (PID {child_pid}) must be terminated after timeout"
        );
        assert!(
            !is_pid_alive(grand_pid),
            "grandchild process (PID {grand_pid}) must be terminated after timeout"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn max_duration_cap_terminates_infinite_output_loop() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_cap_pid_{nanos}.txt"));
        let pid_file_str = pid_file.display().to_string();

        let script = format!(
            r#"
Set-Content -Path "{pid_file_str}" -Value "$PID"
while ($true) {{
    Write-Output "spam line"
    [Console]::Out.Flush()
    Start-Sleep -Milliseconds 150
}}
"#
        );
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        // Even when watchdog insists "progressing", hitting max_duration MUST terminate the process!
        let hooks = StepHooks {
            watchdog_judge: Some(Arc::new(|_| {
                Box::pin(async {
                    Ok(WatchdogDecision {
                        verdict: WatchdogVerdict::Progressing,
                        confidence: WatchdogConfidence::High,
                        reason: "看似在输出".into(),
                    })
                })
            })),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(10),
            watchdog_interval: Duration::from_millis(500),
            max_duration: Duration::from_millis(1600),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("test hard cap".into()),
        )
        .await
        .err()
        .expect("Infinite output loop must hit max_duration cap even if watchdog says progressing");

        assert!(is_step_timeout_error(&err), "unexpected error: {err}");
        assert!(err.contains("上限"), "must mention hard duration cap: {err}");
        assert!(err.contains("已终止进程"), "must state process terminated: {err}");

        tokio::time::sleep(Duration::from_millis(300)).await;
        let pid_text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        if let Ok(pid) = pid_text.trim().parse::<u32>() {
            assert!(
                !is_pid_alive(pid),
                "infinite loop process (PID {pid}) must be terminated after max_duration cap"
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn watchdog_periodic_high_confidence_loop_kills_process_tree() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};
        use std::sync::Mutex;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_wd_loop_{nanos}.txt"));
        let pid_file_str = pid_file.display().to_string();

        // Simulate repeated failing command events while keeping stdout active
        let script = format!(
            r#"
$grand = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile","-Command","Start-Sleep -Seconds 60") -WindowStyle Hidden -PassThru
Set-Content -Path "{pid_file_str}" -Value "$PID,$($grand.Id)"
for ($i = 1; $i -le 30; $i++) {{
    Write-Output ('{{"event":"step_update","step_update":{{"step_index":' + $i + ',"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"cargo test"}},"error":{{"message":"E0382 borrow moved"}}}}}}}}')
    [Console]::Out.Flush()
    Start-Sleep -Milliseconds 300
}}
"#
        );
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };

        let captured_events = Arc::new(Mutex::new(Vec::<ProcessEvent>::new()));
        let captured_ev_clone = captured_events.clone();
        let captured_input = Arc::new(Mutex::new(None::<WatchdogInput>));
        let captured_in_clone = captured_input.clone();

        let hooks = StepHooks {
            on_event: Some(Arc::new(move |ev| {
                captured_ev_clone.lock().unwrap().push(ev);
            })),
            watchdog_judge: Some(Arc::new(move |input| {
                let has_cmd = input.trajectory_text.contains("cargo test");
                *captured_in_clone.lock().unwrap() = Some(input);
                Box::pin(async move {
                    if has_cmd {
                        Ok(WatchdogDecision {
                            verdict: WatchdogVerdict::Loop,
                            confidence: WatchdogConfidence::High,
                            reason: "同一 cargo test 命令反复出现相同 E0382 错误".into(),
                        })
                    } else {
                        Ok(WatchdogDecision {
                            verdict: WatchdogVerdict::Unclear,
                            confidence: WatchdogConfidence::Low,
                            reason: "仍在启动阶段".into(),
                        })
                    }
                })
            })),
            ..StepHooks::default()
        };

        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(10),
            watchdog_interval: Duration::from_millis(900),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("修复联机同步模块并跑通单测".into()),
        )
        .await
        .err()
        .expect("High-confidence loop must terminate process");

        assert!(err.contains("经 watchdog 检测陷入循环"), "unexpected error: {err}");
        assert!(err.contains("已终止进程"), "must state process terminated: {err}");
        assert!(err.contains("E0382"), "must include watchdog reason: {err}");

        // Verify trajectory was passed to watchdog and watchdog emitted ProcessEventKind::Watchdog
        let seen_in = captured_input
            .lock()
            .unwrap()
            .clone()
            .expect("watchdog must have been invoked");
        assert!(seen_in.trajectory_text.contains("cargo test"));
        assert!(
            captured_events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.kind == ProcessEventKind::Watchdog && e.title.contains("陷入循环")),
            "watchdog event must appear in process_events"
        );

        // Verify entire process tree (child + grandchild) is dead
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pid_text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        let parts: Vec<u32> = pid_text
            .trim()
            .split(',')
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .collect();
        assert_eq!(parts.len(), 2, "must capture child and grandchild PIDs");
        assert!(!is_pid_alive(parts[0]), "child must be dead");
        assert!(!is_pid_alive(parts[1]), "grandchild must be dead");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn watchdog_progressing_non_high_loop_and_errors_do_not_kill_step() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};

        // Run 3 cases in sequence:
        // (a) progressing + high -> continues, NO action note for DONE
        // (b) loop + medium -> continues (not high confidence), NO action note
        // (c) judge error/timeout -> treated as unclear, continues, NO action note
        let script = r#"
for ($i = 1; $i -le 4; $i++) {
    Write-Output ('{"event":"step_update","step_update":{"step_index":' + $i + ',"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"D:\\proj\\file_' + $i + '.rs"}}}}')
    [Console]::Out.Flush()
    Start-Sleep -Milliseconds 350
}
Write-Output '{"event":"result","result":{"conversation_id":"conv-ok","status":"SUCCESS","response":"ALL_DONE"}}'
"#;
        let mk_spec = || InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(10),
            watchdog_interval: Duration::from_millis(600),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();

        let cases: Vec<(&str, Result<WatchdogDecision, String>)> = vec![
            (
                "progressing",
                Ok(WatchdogDecision {
                    verdict: WatchdogVerdict::Progressing,
                    confidence: WatchdogConfidence::High,
                    reason: "持续产生新文件".into(),
                }),
            ),
            (
                "loop-medium",
                Ok(WatchdogDecision {
                    verdict: WatchdogVerdict::Loop,
                    confidence: WatchdogConfidence::Medium,
                    reason: "疑似重复但不确定".into(),
                }),
            ),
            ("judge-error", Err("watchdog 调用超时（>15 秒）".into())),
        ];

        for (label, mock_res) in cases {
            let calls = Arc::new(AtomicU64::new(0));
            let calls_c = calls.clone();
            let res_c = mock_res.clone();
            let hooks = StepHooks {
                watchdog_judge: Some(Arc::new(move |_| {
                    calls_c.fetch_add(1, Ordering::SeqCst);
                    let r = res_c.clone();
                    Box::pin(async move { r })
                })),
                ..StepHooks::default()
            };
            let out = spawn_stream_cli(
                1,
                AgentKind::Gemini,
                Path::new("powershell.exe"),
                &mk_spec(),
                &wd,
                &hooks,
                policy,
                WatchdogRunContext::new("写多个模块文件".into()),
            )
            .await
            .unwrap_or_else(|e| panic!("case {label} must NOT be killed, got: {e}"));

            assert!(out.success, "case {label} must succeed");
            assert_eq!(out.text, "ALL_DONE");
            assert!(
                calls.load(Ordering::SeqCst) >= 1,
                "case {label} should have triggered at least one periodic check"
            );
            assert!(
                out.process_events
                    .iter()
                    .any(|e| e.kind == ProcessEventKind::Watchdog),
                "case {label} must record watchdog ProcessEvent"
            );
            assert!(
                out.watchdog_notes.is_empty(),
                "case {label} took no action so DONE notes must stay empty: {:?}",
                out.watchdog_notes
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn watchdog_idle_extends_three_times_then_kills_and_disabled_reverts_to_v62() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};

        // 1. Silent process + watchdog says progressing ("等待长耗时编译") -> extends 3 times, then kills cleanly
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_wd_idle_{nanos}.txt"));
        let pid_file_str = pid_file.display().to_string();
        let silent_script = format!(
            r#"
Set-Content -Path "{pid_file_str}" -Value "$PID"
Start-Sleep -Seconds 60
"#
        );
        let spec_silent = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                silent_script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let idle_calls = Arc::new(AtomicU64::new(0));
        let idle_calls_c = idle_calls.clone();
        let hooks = StepHooks {
            watchdog_judge: Some(Arc::new(move |_| {
                idle_calls_c.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(WatchdogDecision {
                        verdict: WatchdogVerdict::Progressing,
                        confidence: WatchdogConfidence::High,
                        reason: "正在等待长耗时编译命令完成".into(),
                    })
                })
            })),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_millis(500),
            idle_extend: Duration::from_millis(450),
            max_idle_extensions: 3,
            watchdog_interval: Duration::from_secs(60),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let t0 = Instant::now();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_silent,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("运行全量编译".into()),
        )
        .await
        .err()
        .expect("Silent step must time out after 3 extensions exhausted");

        let elapsed = t0.elapsed();
        assert_eq!(
            idle_calls.load(Ordering::SeqCst),
            3,
            "watchdog must be consulted exactly 3 times before exhausting extensions"
        );
        assert!(
            elapsed >= Duration::from_millis(1600),
            "step must survive initial idle + 3 extensions (~1.85s), elapsed={elapsed:?}"
        );
        assert!(err.contains("已延长 3 次"), "unexpected err: {err}");
        assert!(err.contains("已终止进程"), "must state process terminated: {err}");
        assert!(err.contains("长耗时编译"), "must include watchdog reason: {err}");

        tokio::time::sleep(Duration::from_millis(250)).await;
        let pid_text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        if let Ok(pid) = pid_text.trim().parse::<u32>() {
            assert!(!is_pid_alive(pid), "process must be dead after 3 idle extensions");
        }

        // 2. Idle extension followed by real output -> succeeds AND records DONE action note!
        let recover_script = r#"
Start-Sleep -Milliseconds 900
Write-Output '{"event":"result","result":{"conversation_id":"conv-rec","status":"SUCCESS","response":"RECOVERED_OK"}}'
"#;
        let spec_recover = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                recover_script.into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let rec_out = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_recover,
            &wd,
            &hooks,
            StepTimeoutPolicy { idle_extend: Duration::from_secs(3), ..policy },
            WatchdogRunContext::new("编译后输出结果".into()),
        )
        .await
        .expect("Step that outputs during extended idle must succeed");
        assert!(rec_out.success);
        assert_eq!(rec_out.text, "RECOVERED_OK");
        assert!(
            rec_out
                .watchdog_notes
                .iter()
                .any(|n| n.contains("延长空闲等待") && n.contains("长耗时编译")),
            "DONE action note must be recorded when watchdog extended idle: {:?}",
            rec_out.watchdog_notes
        );

        // 3. Watchdog disabled -> reverts to v6.2 (direct idle timeout, judge NEVER called)
        let disabled_calls = Arc::new(AtomicU64::new(0));
        let disabled_calls_c = disabled_calls.clone();
        let hooks_disabled_check = StepHooks {
            watchdog_judge: Some(Arc::new(move |_| {
                disabled_calls_c.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(WatchdogDecision {
                        verdict: WatchdogVerdict::Progressing,
                        confidence: WatchdogConfidence::High,
                        reason: "should not be called".into(),
                    })
                })
            })),
            ..StepHooks::default()
        };
        let spec_v62 = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy_off = StepTimeoutPolicy {
            idle_timeout: Duration::from_millis(600),
            watchdog_interval: Duration::from_millis(200),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let err_off = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_v62,
            &wd,
            &hooks_disabled_check,
            policy_off,
            WatchdogRunContext::new("disabled check".into()),
        )
        .await
        .err()
        .expect("Disabled watchdog must immediately time out on idle (v6.2 behavior)");
        assert!(err_off.contains("已终止进程"));
        assert_eq!(
            disabled_calls.load(Ordering::SeqCst),
            0,
            "watchdog judge must NOT be called when watchdog_enabled == false"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn watchdog_idle_call_failure_kills_immediately_and_periodic_skips_overlap() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};

        // 1. Idle check API failure -> per Section 4, fall back to v6.2 and kill immediately on 1st silence
        let fail_calls = Arc::new(AtomicU64::new(0));
        let fail_calls_c = fail_calls.clone();
        let hooks_fail = StepHooks {
            watchdog_judge: Some(Arc::new(move |_| {
                fail_calls_c.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err("请求 DeepSeek API 失败: network reset".to_string()) })
            })),
            ..StepHooks::default()
        };
        let spec_hang = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy_idle_fail = StepTimeoutPolicy {
            idle_timeout: Duration::from_millis(500),
            idle_extend: Duration::from_millis(500),
            max_idle_extensions: 3,
            watchdog_interval: Duration::from_secs(60),
            max_duration: Duration::from_secs(15),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_hang,
            &wd,
            &hooks_fail,
            policy_idle_fail,
            WatchdogRunContext::new("idle failure test".into()),
        )
        .await
        .err()
        .expect("Idle watchdog failure must fall back to v6.2 immediate timeout");
        assert!(err.contains("执行超时") && err.contains("已终止进程"), "got: {err}");
        assert_eq!(
            fail_calls.load(Ordering::SeqCst),
            1,
            "should fail immediately without extending when idle watchdog call fails"
        );

        // 2. Slow periodic check -> overlapping ticks are skipped, never stacked concurrently
        let active_concurrent = Arc::new(AtomicU64::new(0));
        let max_concurrent = Arc::new(AtomicU64::new(0));
        let total_calls = Arc::new(AtomicU64::new(0));
        let ac = active_concurrent.clone();
        let mc = max_concurrent.clone();
        let tc = total_calls.clone();
        let hooks_slow = StepHooks {
            watchdog_judge: Some(Arc::new(move |_| {
                let ac2 = ac.clone();
                let mc2 = mc.clone();
                let tc2 = tc.clone();
                Box::pin(async move {
                    tc2.fetch_add(1, Ordering::SeqCst);
                    let cur = ac2.fetch_add(1, Ordering::SeqCst) + 1;
                    mc2.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    ac2.fetch_sub(1, Ordering::SeqCst);
                    Ok(WatchdogDecision {
                        verdict: WatchdogVerdict::Progressing,
                        confidence: WatchdogConfidence::High,
                        reason: "推进中".into(),
                    })
                })
            })),
            ..StepHooks::default()
        };
        let script_active = r#"
for ($i = 1; $i -le 5; $i++) {
    Write-Output "tick $i"
    [Console]::Out.Flush()
    Start-Sleep -Milliseconds 300
}
Write-Output '{"event":"result","result":{"conversation_id":"conv-nostack","status":"SUCCESS","response":"NO_STACK_OK"}}'
"#;
        let spec_active = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script_active.into(),
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy_fast_tick = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(10),
            watchdog_interval: Duration::from_millis(250),
            max_duration: Duration::from_secs(15),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let out = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_active,
            &wd,
            &hooks_slow,
            policy_fast_tick,
            WatchdogRunContext::new("no stack test".into()),
        )
        .await
        .expect("Slow periodic watchdog must not block or fail step");
        assert!(out.success);
        assert_eq!(out.text, "NO_STACK_OK");
        assert!(total_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "overlapping periodic checks must skip instead of stacking"
        );
    }

    /// Real CLI E2E test: Round 1 times out mid-run (process tree cleanly killed),
    /// Round 2 sends "继续" via native `--conversation` resume and recovers Round 1's secret codeword!
    /// Run explicitly with: `cargo test e2e_timeout_kill_and_native_resume_continue -- --ignored --nocapture`
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn e2e_timeout_kill_and_native_resume_continue() {
        use std::sync::Mutex;

        let cfg = config::load_config();
        let wd = std::env::temp_dir();

        // Round 1: ask Gemini (agy) to remember secret codeword COBALT-8842 and run a 25s sleep command.
        // With a 5s idle timeout, agy emits `init` (with conversation_id) and starts the sleep tool,
        // then goes idle -> Harness times out, kills the entire process tree, and keeps conversation_id.
        let mut step1 = mk_step(AgentKind::Gemini, Some("gemini-3.8-flash"), EffortLevel::Low, Some("low"));
        step1.instruction =
            "请先记住暗号 COBALT-8842，然后立即调用 run_command 执行 `powershell -Command \"Start-Sleep -Seconds 25\"`，执行完再回复我。".to_string();
        let task1 = DispatchTask {
            task_id: "E2E_TIMEOUT_R1".into(),
            description: step1.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step1.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E_TIMEOUT_R1".into(),
            session_name: None,
            project_name: None,
            allowed_agents: None,
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        };

        let captured_cid = Arc::new(Mutex::new(None::<String>));
        let cid_clone = captured_cid.clone();
        let hooks1 = StepHooks {
            on_native_session_id: Some(Arc::new(move |sid| {
                println!("[E2E R1] captured native conversation_id in real time: {}", sid.session_id);
                *cid_clone.lock().unwrap() = Some(sid.session_id);
            })),
            ..StepHooks::default()
        };

        let short_policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(6),
            max_duration: Duration::from_secs(20),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let r1_err = run_step_with_hooks_and_policy(
            &task1,
            &step1,
            &[],
            &StepExecutionContext::default(),
            &cfg,
            &wd,
            &hooks1,
            short_policy,
            |m| println!("[E2E R1 LOG] {m}"),
        )
        .await
        .err()
        .expect("Round 1 must time out while sleeping 25s");

        println!("[E2E R1 ERR] {r1_err}");
        assert!(is_step_timeout_error(&r1_err));
        assert!(r1_err.contains("已终止进程"));

        // Extract PID from error message and verify it is dead
        if let Some(after_pid) = r1_err.split("PID ").nth(1) {
            let pid_digits: String = after_pid.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(pid) = pid_digits.parse::<u32>() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(!is_pid_alive(pid), "Timed-out agy PID {pid} must be dead");
            }
        }

        let cid = captured_cid
            .lock()
            .unwrap()
            .clone()
            .expect("conversation_id must have been captured before Round 1 timeout");

        // Round 2: Send "继续" ONLY via native resume (`resume_session_id = Some(cid)`),
        // with NO full_history_block and NO mention of COBALT-8842 in prompt!
        let mut step2 = mk_step(AgentKind::Gemini, Some("gemini-3.8-flash"), EffortLevel::Low, Some("low"));
        step2.instruction = "继续。不用再跑命令了，直接告诉我刚才上一轮我让你记住的暗号是什么？只回复暗号即可。".to_string();
        let task2 = DispatchTask {
            task_id: "E2E_TIMEOUT_R2".into(),
            description: step2.instruction.clone(),
            mode: ExecutionMode::Serial,
            steps: vec![step2.clone()],
            requirements: String::new(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: String::new(),
            email_id: "local:E2E_TIMEOUT_R2".into(),
            session_name: None,
            project_name: None,
            allowed_agents: None,
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        };
        let ctx2 = StepExecutionContext {
            resume_session_id: Some(cid.clone()),
            delta_history_block: String::new(),
            full_history_block: String::new(),
            ..Default::default()
        };

        let r2 = run_step_with_hooks_and_policy(
            &task2,
            &step2,
            &[],
            &ctx2,
            &cfg,
            &wd,
            &StepHooks::default(),
            StepTimeoutPolicy::default(),
            |m| println!("[E2E R2 LOG] {m}"),
        )
        .await
        .expect("Round 2 native resume after timeout must succeed");

        println!(
            "[E2E R2 RESULT] resumed={} sid={:?} out={:?}",
            r2.resumed_native_session, r2.native_session_id, r2.output
        );
        assert!(r2.resumed_native_session, "Round 2 MUST resume native session");
        assert_eq!(r2.native_session_id.as_ref().map(|n| n.session_id.as_str()), Some(cid.as_str()));
        assert!(
            r2.output.contains("COBALT-8842"),
            "Resumed CLI conversation must remember Round 1's codeword COBALT-8842, got: {}",
            r2.output
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn user_interrupt_kills_process_tree_and_marks_interrupted() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_interrupt_child_{nanos}.pid"));
        let script = format!(
            r#"$child = Start-Process -FilePath "powershell.exe" -ArgumentList "-NoProfile","-NonInteractive","-Command","Start-Sleep -Seconds 60" -PassThru -WindowStyle Hidden
Write-Output '{{"event":"init","conversation_id":"conv-int-1"}}'
Write-Output '{{"event":"step_update","step_update":{{"step_index":1,"thinking_delta":"first "}}}}'
Write-Output '{{"event":"step_update","step_update":{{"step_index":1,"thinking_delta":"tail  "}}}}'
Write-Output '{{"event":"step_update","step_update":{{"step_index":2,"step_type":"agent_response","text_delta":"partial progress"}}}}'
[Console]::Out.Flush()
Set-Content -Path '{}' -Value $child.Id
Start-Sleep -Seconds 60
"#,
            pid_file.display()
        );
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let cancel_token = StepCancelToken::new();
        let token_for_trigger = cancel_token.clone();
        let pid_file_for_trigger = pid_file.clone();
        tokio::spawn(async move {
            for _ in 0..40 {
                if pid_file_for_trigger.is_file() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            token_for_trigger.cancel();
        });

        let live = Arc::new(std::sync::Mutex::new(Vec::<ProcessEvent>::new()));
        let captured = live.clone();
        let hooks = StepHooks {
            on_event: Some(Arc::new(move |e| captured.lock().unwrap().push(e))),
            cancel_token: Some(cancel_token),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(60),
            max_duration: Duration::from_secs(120),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("test interrupt".into()),
        )
        .await
        .err()
        .expect("Interrupted step must return Err");

        let finished: Vec<_> = live.lock().unwrap().iter()
            .filter(|e| e.status == ProcessEventStatus::Done)
            .map(|e| (e.thought_source, e.detail.clone())).collect();
        assert_eq!(finished, vec![
            (Some(ThoughtSource::NativeThought), Some("first tail  ".into())),
            (Some(ThoughtSource::Commentary), Some("partial progress".into())),
        ]);
        assert!(
            is_user_interrupted_error(&err),
            "Error must be recognized as user interrupted, got: {err}"
        );
        assert!(
            err.contains(PROCESS_TERMINATED_MARKER),
            "Error must include process termination marker, got: {err}"
        );
        assert!(
            !is_step_timeout_error(&err),
            "User interrupt must NOT be confused with timeout"
        );

        // Verify descendant child process was killed by Job Object / taskkill
        if let Ok(pid_txt) = std::fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = pid_txt.trim().parse::<u32>() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(
                    !is_pid_alive(grandchild_pid),
                    "Grandchild process PID {grandchild_pid} must be terminated on user interrupt"
                );
            }
        }
        let _ = std::fs::remove_file(&pid_file);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_message_preemption_kills_process_tree_and_marks_preempted() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("harness_preempt_child_{nanos}.pid"));
        let script = format!(
            r#"$child = Start-Process -FilePath "powershell.exe" -ArgumentList "-NoProfile","-NonInteractive","-Command","Start-Sleep -Seconds 60" -PassThru -WindowStyle Hidden
Set-Content -Path '{}' -Value $child.Id
Write-Output '{{"event":"init","conversation_id":"conv-preempt-1"}}'
[Console]::Out.Flush()
Start-Sleep -Seconds 60
"#,
            pid_file.display()
        );
        let spec = InvocationSpec {
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
            envs: HashMap::new(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "路由配置默认值",
            effective_effort: "low".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let cancel_token = StepCancelToken::new();
        let token_for_trigger = cancel_token.clone();
        let pid_file_for_trigger = pid_file.clone();
        tokio::spawn(async move {
            for _ in 0..40 {
                if pid_file_for_trigger.is_file() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            token_for_trigger.preempt();
        });

        let hooks = StepHooks {
            cancel_token: Some(cancel_token),
            ..StepHooks::default()
        };
        let policy = StepTimeoutPolicy {
            idle_timeout: Duration::from_secs(60),
            max_duration: Duration::from_secs(120),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let wd = std::env::temp_dir();
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec,
            &wd,
            &hooks,
            policy,
            WatchdogRunContext::new("test local message preemption".into()),
        )
        .await
        .err()
        .expect("Preempted step must return Err");

        assert!(
            is_preempted_by_message_error(&err),
            "Error must be recognized as preempted by local message, got: {err}"
        );
        assert!(
            !is_user_interrupted_error(&err),
            "Preemption must remain distinct from manual user interrupt button, got: {err}"
        );
        assert!(
            err.contains(PROCESS_TERMINATED_MARKER),
            "Preemption must cleanly terminate process tree, got: {err}"
        );

        if let Ok(pid_txt) = std::fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = pid_txt.trim().parse::<u32>() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(
                    !is_pid_alive(grandchild_pid),
                    "Grandchild process PID {grandchild_pid} must be terminated on local preemption"
                );
            }
        }
        let _ = std::fs::remove_file(&pid_file);
    }

    #[test]
    fn ultra_prompt_template_and_invocation_explicitly_disable_subagents() {
        let task = DispatchTask {
            task_id: "T960".to_string(),
            description: "深度分析".to_string(),
            mode: ExecutionMode::Serial,
            steps: vec![],
            requirements: "单线程定位根因".to_string(),
            expected_return: String::new(),
            checkpoints: String::new(),
            reply_to: "a@b.com".to_string(),
            email_id: "id-960".to_string(),
            session_name: None,
            project_name: None,
            allowed_agents: None,
            return_files: None,
            clear_return_files: false,
            raw_attachments: Vec::new(),
            dispatch_attachments: Vec::new(),
            dispatch_attachment_notes: Vec::new(),
            dispatch_attachment_total_count: 0,
            send_mode: Default::default(),
            takeover: None,
        };
        let ultra_gpt = mk_step(AgentKind::Gpt, Some("gpt-6.3-astra"), EffortLevel::Ultra, Some("ultra"));
        let high_gpt = mk_step(AgentKind::Gpt, Some("gpt-6.3-astra"), EffortLevel::High, Some("high"));

        // 1. Dispatch template injects ban ONLY for ultra
        let p_ultra = build_raw_prompt(&task, &ultra_gpt, &[], false);
        assert!(p_ultra.contains(ULTRA_SUBAGENT_BAN_NOTICE));
        let p_high = build_raw_prompt(&task, &high_gpt, &[], false);
        assert!(!p_high.contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 2. Local single-step chat also injects ban for ultra
        let mut local_task = task.clone();
        local_task.email_id = "local:T960".to_string();
        assert!(build_raw_prompt(&local_task, &ultra_gpt, &[], true).contains(ULTRA_SUBAGENT_BAN_NOTICE));
        assert!(!build_raw_prompt(&local_task, &high_gpt, &[], true).contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 3. GPT FullControl exec & resume explicitly pass --disable multi_agent --disable multi_agent_v2
        let full_cfg = AppConfig {
            permission_mode: PermissionMode::FullControl,
            deepseek_api_key: "sk-test".to_string(),
            ..AppConfig::default()
        };
        let spec_exec = build_invocation(&ultra_gpt, "hello", &full_cfg, None, None, None, &[], &[]).unwrap();
        assert!(has_cli_flag_pair(&spec_exec.args, "--disable", "multi_agent"));
        assert!(has_cli_flag_pair(&spec_exec.args, "--disable", "multi_agent_v2"));
        assert!(spec_exec.stdin_prompt.as_deref().unwrap().contains(ULTRA_SUBAGENT_BAN_NOTICE));

        let spec_resume = build_invocation(&ultra_gpt, "hello", &full_cfg, None, None, Some("sid-1"), &[], &[]).unwrap();
        assert!(has_cli_flag_pair(&spec_resume.args, "--disable", "multi_agent"));
        assert!(has_cli_flag_pair(&spec_resume.args, "--disable", "multi_agent_v2"));

        // 4. GPT AskApproval app-server also passes --disable multi_agent --disable multi_agent_v2
        let ask_cfg = AppConfig {
            permission_mode: PermissionMode::AskApproval,
            deepseek_api_key: "sk-test".to_string(),
            ..AppConfig::default()
        };
        let spec_app = build_invocation(&ultra_gpt, "hello", &ask_cfg, None, None, None, &[], &[]).unwrap();
        assert_eq!(spec_app.protocol, ProtocolMode::CodexAppServer);
        assert!(has_cli_flag_pair(&spec_app.args, "--disable", "multi_agent"));
        assert!(has_cli_flag_pair(&spec_app.args, "--disable", "multi_agent_v2"));
        assert!(spec_app.stdin_prompt.as_deref().unwrap().contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 5. Non-ultra GPT does NOT pass --disable multi_agent
        let spec_high = build_invocation(&high_gpt, "hello", &full_cfg, None, None, None, &[], &[]).unwrap();
        assert!(!has_cli_flag_pair(&spec_high.args, "--disable", "multi_agent"));
        assert!(!spec_high.stdin_prompt.as_deref().unwrap().contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 6. DeepSeek ultra disables Agent,Task tools & injects ban
        let ultra_ds = mk_step(AgentKind::DeepSeek, Some("deepseek-v4-pro"), EffortLevel::Ultra, Some("ultra"));
        let spec_ds = build_invocation(&ultra_ds, "hello", &full_cfg, None, None, None, &[], &[]).unwrap();
        assert!(has_cli_flag_pair(&spec_ds.args, "--disallowed-tools", "Agent,Task"));
        assert!(spec_ds.stdin_prompt.as_deref().unwrap().contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 7. Gemini ultra keeps the ban in the ACP prompt
        let ultra_gem = mk_step(AgentKind::Gemini, Some("gemini-4-neon"), EffortLevel::Ultra, Some("ultra"));
        let spec_gem = build_invocation(&ultra_gem, "hello", &full_cfg, None, None, None, &[], &[]).unwrap();
        assert!(spec_gem.stdin_prompt.as_deref().unwrap().contains(ULTRA_SUBAGENT_BAN_NOTICE));

        // 8. Fail-closed validator rejects tampered ultra specs lacking CLI flag or prompt ban
        let mut bad_no_flag = spec_exec;
        bad_no_flag.args.retain(|a| a != "multi_agent");
        assert!(validate_ultra_invocation_spec(&bad_no_flag, AgentKind::Gpt).is_err());

        let mut bad_no_prompt = spec_app;
        bad_no_prompt.stdin_prompt = Some("plain prompt".to_string());
        assert!(validate_ultra_invocation_spec(&bad_no_prompt, AgentKind::Gpt).is_err());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn agy_isdaemon_stream_silence_stays_alive_via_transcript_and_feeds_watchdog() {
        use crate::watchdog::{WatchdogConfidence, WatchdogVerdict};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fake_home = std::env::temp_dir().join(format!("harness_agy_probe_{nanos}"));
        std::fs::create_dir_all(&fake_home).unwrap();
        let wd = std::env::temp_dir();

        // 1. Active run with stdout silence (IsDaemon stream cutoff): transcript.jsonl keeps growing
        //    beyond idle_timeout, idle watchdog would fail with "15 秒超时" if ever called,
        //    and periodic watchdog receives the bridged transcript steps.
        let conv_alive = "conv-daemon-alive";
        let t_alive_dir = fake_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(conv_alive)
            .join(".system_generated")
            .join("logs");
        let t_alive_dir_str = t_alive_dir.display().to_string();
        let script_alive = format!(
            r#"
$ErrorActionPreference = 'Stop'
Write-Output '{{"event":"init","conversation_id":"{conv_alive}"}}'
[Console]::Out.Flush()
New-Item -ItemType Directory -Force -Path '{t_alive_dir_str}' | Out-Null
$t = Join-Path '{t_alive_dir_str}' 'transcript.jsonl'
$enc = [System.Text.UTF8Encoding]::new($false)
for ($i = 1; $i -le 10; $i++) {{
    Start-Sleep -Milliseconds 450
    $line = '{{"step_index":' + $i + ',"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"IsDaemon active progress step ' + $i + '"}}' + "`n"
    [System.IO.File]::AppendAllText($t, $line, $enc)
}}
Write-Output '{{"event":"result","result":{{"conversation_id":"{conv_alive}","status":"SUCCESS","response":"DAEMON_ALIVE_OK"}}}}'
"#
        );
        let mut envs_alive = HashMap::new();
        envs_alive.insert("USERPROFILE".into(), fake_home.display().to_string());
        let spec_alive = InvocationSpec {
            args: vec!["-NoProfile".into(), "-Command".into(), script_alive],
            envs: envs_alive.clone(),
            stdin_prompt: None,
            effective_model: None,
            model_source: "默认模型",
            effective_effort: "medium".into(),
            resume_session_id: None,
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let idle_calls = Arc::new(AtomicU64::new(0));
        let periodic_snaps = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let idle_calls_c = idle_calls.clone();
        let periodic_snaps_c = periodic_snaps.clone();
        let hooks_alive = StepHooks {
            watchdog_judge: Some(Arc::new(move |input: WatchdogInput| {
                let idle_c = idle_calls_c.clone();
                let snaps_c = periodic_snaps_c.clone();
                Box::pin(async move {
                    match input.trigger {
                        WatchdogTriggerKind::Idle { .. } => {
                            idle_c.fetch_add(1, Ordering::SeqCst);
                            Err("Gemini 调用超时，15 秒超时".into())
                        }
                        WatchdogTriggerKind::Periodic => {
                            snaps_c.lock().unwrap().push(input.trajectory_text);
                            Ok(WatchdogDecision {
                                verdict: WatchdogVerdict::Progressing,
                                confidence: WatchdogConfidence::High,
                                reason: "transcript 持续推进".into(),
                            })
                        }
                    }
                })
            })),
            ..StepHooks::default()
        };
        let policy_alive = StepTimeoutPolicy {
            // Allow a loaded Windows host to start PowerShell, while 10 * 450ms (~4.5s)
            // of stdout silence still exceeds idle_timeout (3s).
            idle_timeout: Duration::from_secs(3),
            idle_extend: Duration::from_secs(2),
            max_idle_extensions: 2,
            watchdog_interval: Duration::from_millis(1200),
            max_duration: Duration::from_secs(30),
            watchdog_enabled: true,
            ..StepTimeoutPolicy::default()
        };
        let out = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_alive,
            &wd,
            &hooks_alive,
            policy_alive,
            WatchdogRunContext::new("IsDaemon active run".into()),
        )
        .await
        .expect("active agy task writing transcript.jsonl during stdout silence must NOT be killed");
        assert!(out.success);
        assert_eq!(out.text, "DAEMON_ALIVE_OK");
        assert_eq!(
            idle_calls.load(Ordering::SeqCst),
            0,
            "idle watchdog must not trigger while transcript.jsonl keeps growing"
        );
        assert!(
            periodic_snaps
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("IsDaemon active progress step")),
            "periodic watchdog should receive bridged transcript steps: {:?}",
            periodic_snaps.lock().unwrap()
        );

        // 2. Resumed conversation with pre-existing transcript.jsonl but NO new writes still times out.
        let conv_stuck = "conv-daemon-stuck";
        let t_stuck_dir = fake_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(conv_stuck)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&t_stuck_dir).unwrap();
        std::fs::write(
            t_stuck_dir.join("transcript.jsonl"),
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"old history\"}\n",
        )
        .unwrap();
        let script_stuck = format!(
            r#"
Write-Output '{{"event":"init","conversation_id":"{conv_stuck}"}}'
[Console]::Out.Flush()
Start-Sleep -Seconds 30
"#
        );
        let spec_stuck = InvocationSpec {
            args: vec!["-NoProfile".into(), "-Command".into(), script_stuck],
            envs: envs_alive,
            stdin_prompt: None,
            effective_model: None,
            model_source: "默认模型",
            effective_effort: "medium".into(),
            resume_session_id: Some(conv_stuck.into()),
            image_paths: Vec::new(),
            codex_output_file: None,
            temp_context_file: None,
            protocol: ProtocolMode::StreamCli,
        };
        let policy_stuck = StepTimeoutPolicy {
            idle_timeout: Duration::from_millis(600),
            idle_extend: Duration::from_millis(400),
            max_idle_extensions: 1,
            watchdog_interval: Duration::from_secs(60),
            max_duration: Duration::from_secs(30),
            watchdog_enabled: false,
            ..StepTimeoutPolicy::default()
        };
        let err = spawn_stream_cli(
            1,
            AgentKind::Gemini,
            Path::new("powershell.exe"),
            &spec_stuck,
            &wd,
            &StepHooks::default(),
            policy_stuck,
            WatchdogRunContext::new("truly stuck agy task".into()),
        )
        .await
        .err()
        .expect("truly silent agy task with no new transcript writes must still time out");
        assert!(err.contains("执行超时"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&fake_home);
    }
}
