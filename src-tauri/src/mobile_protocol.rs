//! Shared wire types. Neither platform starts a network service in this module.
use serde::{Deserialize, Serialize};

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 1;

// A v1.0 relay phone rejects even one unfamiliar feature. Only advertise
// extensions after the client has explicitly offered the v1.1 handshake.
const LEGACY_FEATURES: &[&str] = &["tasks", "task_control", "accounts"];
const EXTENSIONS: &[&str] = &[
    "overview", "workspace", "chat_options", "grant_tasks", "results", "files",
    "extended", "interrupt", "message", "correct", "pause", "resume", "takeover", "approval",
    "reverse_serial", "project_browser", "sync_usage", "submit_turn", "turn_receipts", "live_pause", "collab", "loop_mode", "custom_steps",
    "alert_targets",
];

fn supported(minor: u16) -> impl Iterator<Item = &'static str> {
    LEGACY_FEATURES.iter().chain(EXTENSIONS.iter().filter(move |_| minor >= 1)).copied()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub features: Vec<String>,
}

impl ClientHello {
    pub fn current() -> Self {
        Self {
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: PROTOCOL_MINOR,
            features: supported(PROTOCOL_MINOR).map(str::to_owned).collect(),
        }
    }
}

fn legacy_minor(minor: &u16) -> bool {
    *minor == 0
}

/// Transport framing is independent of the v1 business API. No URLs, HTTP
/// methods, arbitrary header maps or connection generations come from a REQ.
pub mod transport {
    use super::*;

    pub const VERSION: u8 = 2;
    pub const OUTER_HEADER: usize = 22;
    pub const MAX_CONTROL: usize = 1024;
    pub const MAX_DATA: usize = 16 * 1024;
    pub const MAX_META: usize = 4096;
    pub const MAX_BODY: usize = 524288;
    pub const MAX_REMAINING: usize = 2 + MAX_META + MAX_BODY;
    pub const MAX_IN_FLIGHT: usize = 8;
    pub const MAX_BUFFER: usize = 1024 * 1024;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(u8)]
    pub enum Kind {
        Register = 1,
        Open = 2,
        Ready = 3,
        Data = 4,
        Close = 5,
        RouteError = 6,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
    enum Reason {
        DesktopOffline,
        Closed,
        Expired,
        Unauthorized,
        Limited,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RouteControl {
        generation: Option<u64>,
        route_id: Option<String>,
        expires: Option<u64>,
        reason: Option<Reason>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Slot {
        route_id: String,
        expires: u64,
        until: Option<u64>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Slots {
        generation: u64,
        revision: u64,
        candidate: Option<Slot>,
        activating: Option<Slot>,
        device: Option<Slot>,
        devices: Option<Vec<Slot>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum FrameError {
        Version,
        Kind,
        Length,
        Metadata,
    }

    pub struct Outer<'a> {
        pub kind: Kind,
        pub channel_id: [u8; 16],
        pub payload: &'a [u8],
    }

    impl<'a> Outer<'a> {
        fn validate(&self) -> Result<(), FrameError> {
            if self.kind == Kind::Data {
                return (self.payload.len() <= MAX_DATA)
                    .then_some(())
                    .ok_or(FrameError::Length);
            }
            if self.payload.len() > MAX_CONTROL {
                return Err(FrameError::Length);
            }
            if !self.payload.trim_ascii_start().starts_with(b"{") {
                return Err(FrameError::Metadata);
            }
            if matches!(self.kind, Kind::Register | Kind::Ready)
                && self.channel_id == 3u128.to_be_bytes()
            {
                let s: Slots =
                    serde_json::from_slice(self.payload).map_err(|_| FrameError::Metadata)?;
                let valid = |r: &Slot| valid_id(&r.route_id) && r.expires > 0;
                let plain = |r: &Slot| valid(r) && r.until.is_none();
                let pending = s.activating.as_ref().or(s.candidate.as_ref());
                let bad_devices = s.devices.as_ref().is_some_and(|list| {
                    if list.is_empty() || list.len() > 8 {
                        return true;
                    }
                    let mut seen = std::collections::HashSet::with_capacity(list.len());
                    list.iter().any(|r| {
                        !plain(r)
                            || !seen.insert(r.route_id.as_str())
                            || pending.is_some_and(|p| p.route_id == r.route_id)
                    })
                });
                if s.generation == 0
                    || s.revision == 0
                    || s.candidate.is_some() && s.activating.is_some()
                    || s.device.is_some() && s.devices.is_some()
                    || s.candidate.as_ref().is_some_and(|r| !plain(r))
                    || s.device.as_ref().is_some_and(|r| !plain(r))
                    || bad_devices
                    || s.activating.as_ref().is_some_and(|r| {
                        !valid(r) || r.until.is_none_or(|v| v == 0 || v > r.expires)
                    })
                    || s.device
                        .as_ref()
                        .zip(pending)
                        .is_some_and(|(a, b)| a.route_id == b.route_id)
                {
                    return Err(FrameError::Metadata);
                }
                return Ok(());
            }
            let control: RouteControl =
                serde_json::from_slice(self.payload).map_err(|_| FrameError::Metadata)?;
            if control.generation == Some(0)
                || control.expires == Some(0)
                || control.route_id.as_ref().is_some_and(|id| !valid_id(id))
                || (self.kind == Kind::RouteError && control.reason.is_none())
            {
                return Err(FrameError::Metadata);
            }
            Ok(())
        }

        pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
            self.validate()?;
            let mut out = Vec::with_capacity(OUTER_HEADER + self.payload.len());
            out.extend([VERSION, self.kind as u8]);
            out.extend(self.channel_id);
            out.extend((self.payload.len() as u32).to_be_bytes());
            out.extend(self.payload);
            Ok(out)
        }

        // Only the receive loop may skip a future control kind. Strict decoders
        // (including probes and acknowledgments) still require a known kind.
        pub fn receive(bytes: &'a [u8]) -> Result<Option<Self>, FrameError> {
            match Self::decode(bytes) {
                Err(FrameError::Kind) if bytes[1] > Kind::RouteError as u8 => {
                    if bytes.len() > OUTER_HEADER + MAX_CONTROL {
                        return Err(FrameError::Length);
                    }
                    Ok(None)
                }
                result => result.map(Some),
            }
        }

        pub fn decode(bytes: &'a [u8]) -> Result<Self, FrameError> {
            if bytes.len() < OUTER_HEADER || length(&bytes[18..22]) != bytes.len() - OUTER_HEADER {
                return Err(FrameError::Length);
            }
            if bytes[0] != VERSION {
                return Err(FrameError::Version);
            }
            let kind = match bytes[1] {
                1 => Kind::Register,
                2 => Kind::Open,
                3 => Kind::Ready,
                4 => Kind::Data,
                5 => Kind::Close,
                6 => Kind::RouteError,
                _ => return Err(FrameError::Kind),
            };
            let frame = Self {
                kind,
                channel_id: bytes[2..18].try_into().unwrap(),
                payload: &bytes[OUTER_HEADER..],
            };
            frame.validate()?;
            Ok(frame)
        }
    }

    #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
    #[serde(rename_all = "kebab-case")]
    pub enum Op {
        Token,
        Meta,
        Unlink,
        Tasks,
        Detail,
        Results,
        Catalog,
        Overview,
        File,
        Message,
        Correct,
        Interrupt,
        Approval,
        Dispatch,
        Pause,
        Resume,
        Takeover,
        Receipt,
        Accounts,
        Models,
        AccountChange,
        ModelChange,
        UsageRefresh,
        Workspace,
    }

    #[derive(Serialize, Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    pub struct Params {
        #[serde(skip_serializing_if = "String::is_empty")]
        pub id: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub key: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub agent: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub batch: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub cursor: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub status: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub project: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub task: String,
    }

    #[derive(Serialize, Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    pub struct Headers {
        #[serde(rename = "Authorization", skip_serializing_if = "String::is_empty")]
        pub authorization: String,
        #[serde(rename = "If-None-Match", skip_serializing_if = "String::is_empty")]
        pub if_none_match: String,
        #[serde(rename = "If-Match", skip_serializing_if = "String::is_empty")]
        pub if_match: String,
        #[serde(rename = "Idempotency-Key", skip_serializing_if = "String::is_empty")]
        pub key: String,
    }

    // Serde structs normally also accept positional arrays. Keep field names
    // mandatory without collapsing duplicate keys through a JSON value map.
    fn object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = T;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Request {
        pub v: u8,
        pub seq: u64,
        pub rid: String,
        pub op: Op,
        #[serde(default, deserialize_with = "object")]
        pub params: Params,
        #[serde(default, deserialize_with = "object")]
        pub headers: Headers,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub protocol_major: Option<u16>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Response {
        pub v: u8,
        pub seq: u64,
        pub rid: String,
        pub status: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub etag: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub retry_after: Option<u32>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Control {
        pub v: u8,
        pub seq: u64,
        pub rid: String,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
    pub enum Message {
        Req(Request),
        Res(Response),
        PairBegin(Control),
        PairPending(Control),
        PairGrant(Control),
        Activate(Control),
        Active(Control),
        Invalidate(Control),
        Ping(Control),
        Pong(Control),
        Close(Control),
        // Receive-only. No unknown payload or operation reaches a handler.
        #[serde(skip)]
        Ignored {
            control: Control,
            request: bool,
        },
    }

    fn valid_id(id: &str) -> bool {
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn length(prefix: &[u8]) -> usize {
        u32::from_be_bytes(prefix.try_into().unwrap()) as usize
    }

    impl Message {
        // Only unknown names are extensible. A malformed known message must
        // never turn into a successful skip, including a duplicate type/op.
        fn extension(data: &[u8]) -> Result<Self, FrameError> {
            #[derive(Deserialize)]
            struct Envelope {
                r#type: String,
                v: u8,
                seq: u64,
                rid: String,
                op: Option<String>,
            }
            let e: Envelope = serde_json::from_slice(data).map_err(|_| FrameError::Metadata)?;
            let name = |s: &str| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            };
            let request = match e.r#type.as_str() {
                "REQ" => {
                    let Some(op) = e.op.as_deref().filter(|s| name(s)) else {
                        return Err(FrameError::Metadata);
                    };
                    let parsed =
                        serde::de::value::StrDeserializer::<serde::de::value::Error>::new(op);
                    if Op::deserialize(parsed).is_ok() {
                        return Err(FrameError::Metadata);
                    }
                    true
                }
                "RES" | "PAIR_BEGIN" | "PAIR_PENDING" | "PAIR_GRANT" | "ACTIVATE" | "ACTIVE"
                | "INVALIDATE" | "PING" | "PONG" | "CLOSE" => return Err(FrameError::Metadata),
                other if name(other) => false,
                _ => return Err(FrameError::Metadata),
            };
            Ok(Self::Ignored {
                control: Control {
                    v: e.v,
                    seq: e.seq,
                    rid: e.rid,
                },
                request,
            })
        }

        fn validate(&self) -> Result<(), FrameError> {
            let (version, seq, rid) = match self {
                Self::Req(m) => (m.v, m.seq, &m.rid),
                Self::Res(m) if (100..=599).contains(&m.status) => (m.v, m.seq, &m.rid),
                Self::Res(_) => return Err(FrameError::Metadata),
                Self::PairBegin(m)
                | Self::PairPending(m)
                | Self::PairGrant(m)
                | Self::Activate(m)
                | Self::Active(m)
                | Self::Invalidate(m)
                | Self::Ping(m)
                | Self::Pong(m)
                | Self::Ignored { control: m, .. }
                | Self::Close(m) => (m.v, m.seq, &m.rid),
            };
            if version != VERSION {
                return Err(FrameError::Version);
            }
            if seq == 0 || !valid_id(rid) {
                return Err(FrameError::Metadata);
            }
            Ok(())
        }

        pub fn encode(&self, body: &[u8]) -> Result<Vec<u8>, FrameError> {
            self.validate()?;
            let meta = serde_json::to_vec(self).map_err(|_| FrameError::Metadata)?;
            if meta.len() > MAX_META || body.len() > MAX_BODY {
                return Err(FrameError::Length);
            }
            let remaining = 2 + meta.len() + body.len();
            let mut out = Vec::with_capacity(4 + remaining);
            out.extend((remaining as u32).to_be_bytes());
            out.extend((meta.len() as u16).to_be_bytes());
            out.extend(meta);
            out.extend(body);
            Ok(out)
        }

        pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), FrameError> {
            if !(6..=4 + MAX_REMAINING).contains(&bytes.len())
                || length(&bytes[..4]) != bytes.len() - 4
            {
                return Err(FrameError::Length);
            }
            let n = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
            if n > MAX_META || 6 + n > bytes.len() || bytes.len() - 6 - n > MAX_BODY {
                return Err(FrameError::Length);
            }
            let data = &bytes[6..6 + n];
            if !data.trim_ascii_start().starts_with(b"{") {
                return Err(FrameError::Metadata);
            }
            let meta: Self = serde_json::from_slice(data).or_else(|_| Self::extension(data))?;
            meta.validate()?;
            Ok((meta, &bytes[6 + n..]))
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct TaskQuery {
    id: String,
    batch: String,
    cursor: String,
    status: String,
    project: String,
    task: String,
    etag: String,
    operation: String,
    key: String,
    revision: String,
    payload: String,
}

impl TaskQuery {
    // Only the typed mobile query crosses JNI. No method, URI or auth header
    // is taken from the WebView. The server independently validates the fields.
    pub(crate) fn remote(
        self,
    ) -> Option<(
        transport::Op,
        transport::Params,
        transport::Headers,
        Vec<u8>,
    )> {
        use transport::{Headers, Op, Params};
        let mut params = Params::default();
        let mut headers = Headers::default();
        let hex = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        let op = if self.operation == "file" {
            if !hex(&self.id, 64) || !hex(&self.key, 64) || self.cursor.parse::<u64>().is_err()
                || [&self.batch,&self.status,&self.project,&self.task,&self.etag,&self.revision,&self.payload].iter().any(|s|!s.is_empty()) {
                return None;
            }
            params.id = self.id;
            params.key = self.key;
            params.cursor = self.cursor;
            Op::File
        } else if self.operation.is_empty() {
            if !self.key.is_empty()
                || !self.revision.is_empty()
                || !self.payload.is_empty()
                || !self.id.is_empty() && !hex(&self.id, 64)
                || !self.batch.is_empty() && (self.id.is_empty() || self.id != self.batch)
                || !self.etag.is_empty()
                    && !self
                        .etag
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .is_some_and(|s| hex(s, 64))
            {
                return None;
            }
            headers.if_none_match = self.etag;
            params.id = self.id;
            params.batch = self.batch;
            params.cursor = self.cursor;
            params.status = self.status;
            params.project = self.project;
            params.task = self.task;
            if params.id.is_empty() {
                Op::Tasks
            } else if params.batch.is_empty() {
                Op::Detail
            } else {
                Op::Results
            }
        } else {
            if [
                &self.batch,
                &self.cursor,
                &self.status,
                &self.project,
                &self.task,
                &self.etag,
            ]
            .iter()
            .any(|s| !s.is_empty())
            {
                return None;
            }
            match self.operation.as_str() {
                "receipt"
                    if hex(&self.key, 32)
                        && self.id.is_empty()
                        && self.revision.is_empty()
                        && self.payload.is_empty() =>
                {
                    params.key = self.key;
                    Op::Receipt
                }
                name if self.key.is_empty()
                    && self.id.is_empty()
                    && self.revision.is_empty()
                    && self.payload.is_empty() =>
                {
                    match name {
                        "catalog" => Op::Catalog,
                        "overview" => Op::Overview,
                        "accounts" => Op::Accounts,
                        "models" => Op::Models,
                        _ => return None,
                    }
                }
                name if hex(&self.key, 32) => {
                    headers.key = self.key;
                    if self.id.is_empty() && self.revision.is_empty() {
                        match name {
                            "workspace" => Op::Workspace,
                            "dispatch" => Op::Dispatch,
                            "usage-refresh" => Op::UsageRefresh,
                            _ => return None,
                        }
                    } else {
                        if !hex(&self.revision, 64) {
                            return None;
                        }
                        headers.if_match = format!("\"{}\"", self.revision);
                        if name == "model-change"
                            && matches!(self.id.as_str(), "GPT" | "Gemini")
                        {
                            params.agent = self.id;
                            Op::ModelChange
                        } else {
                            if !hex(&self.id, 64) {
                                return None;
                            }
                            params.id = self.id;
                            match name {
                                "message" => Op::Message,
                                "correct" => Op::Correct,
                                "interrupt" => Op::Interrupt,
                                "approval" => Op::Approval,
                                "pause" => Op::Pause,
                                "resume" => Op::Resume,
                                "takeover" => Op::Takeover,
                                "account-change" => Op::AccountChange,
                                _ => return None,
                            }
                        }
                    }
                }
                _ => return None,
            }
        };
        Some((op, params, headers, self.payload.into_bytes()))
    }
}

#[derive(Serialize, Deserialize)]
pub struct TaskPage {
    unchanged: Option<bool>,
    etag: Option<String>,
    data: Option<TaskData>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum TaskData {
    Workspace { workspace: String, more: bool, waiting: bool, total: Option<u64> },
    File {
        chunk: String,
        offset: u64,
        total: u64,
        key: String,
    },
    Accounts {
        revision: String,
        accounts: Vec<Account>,
        settings: Option<BasicSettings>,
        candidate: Option<String>,
        reason: String,
        gemini: Option<OfficialUsage>,
    },
    Models {
        revision: String,
        #[serde(default)]
        configured: bool,
        agents: Vec<AgentSettings>,
    },
    Catalog {
        projects: Vec<Project>,
        sessions: Vec<Session>,
        models: Vec<Model>,
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        live: std::collections::HashMap<String, bool>,
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        notes: std::collections::HashMap<String, String>,
    },
    Receipt {
        state: String,
        order: Option<Vec<String>>,
        id: String,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        reason: String,
    },
    List {
        items: Vec<TaskItem>,
        next: Option<String>,
        active: bool,
    },
    Detail(TaskItem),
    Results {
        batch: String,
        result: Option<TaskText>,
        files: Vec<TaskFile>,
        missing: bool,
        next: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct BasicSettings {
    permission: String,
    poll: u64,
    messages: usize,
    kb: usize,
    percent: usize,
    projects: usize,
    sessions: usize,
    mail: bool,
    polling: String,
}
#[derive(Serialize, Deserialize)]
struct Account {
    id: String,
    enabled: bool,
    status: String,
    reset: Option<i64>,
    usage: Option<OfficialUsage>,
}
#[derive(Serialize, Deserialize)]
struct OfficialUsage {
    checked: i64,
    updated: Option<i64>,
    fresh: bool,
    failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    windows: Vec<QuotaWindow>,
}
#[derive(Serialize, Deserialize)]
struct QuotaWindow {
    group: String,
    window: String,
    used: Option<f64>,
    remaining: Option<f64>,
    reset: Option<i64>,
    disabled: bool,
}
#[derive(Serialize, Deserialize)]
struct AgentSettings {
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    live: bool,
    choices: Vec<ModelChoice>,
}
#[derive(Serialize, Deserialize)]
struct ModelChoice {
    model: String,
    efforts: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct TaskItem {
    id: String,
    task: String,
    session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    project: String,
    status: String,
    source: String,
    at: i64,
    note: String,
    summary: Option<String>,
    title: Option<String>,
    mode: Option<String>,
    live_key: Option<String>,
    approvals: Option<Vec<Approval>>,
    progress: Option<(usize,usize)> ,
    quota: Option<WaitTimes>,
    runs: Vec<Run>,
    delivery: Option<String>,
    batch: Option<String>,
    steps: Option<Vec<Step>>,
    revision: Option<String>,
    actions: Option<Vec<String>>,
    allowed: Option<Vec<String>>,
    expected: Option<usize>,
    original: Option<Original>,
}
#[derive(Serialize, Deserialize)]
struct Project {
    id: String,
    name: String,
}
#[derive(Serialize, Deserialize)]
struct Session {
    id: String,
    name: String,
    project: String,
    allowed: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Model {
    agent: String,
    model: String,
    preferred: bool,
    efforts: std::collections::HashMap<String, String>,
}
#[derive(Serialize, Deserialize)]
struct Original {
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    #[serde(default)]
    pending: bool,
    requested: Option<String>,
    #[serde(default)]
    supplement: bool,
}
#[derive(Serialize, Deserialize)]
struct WaitTimes {
    checking: bool,
    reset: Option<i64>,
    next: i64,
}
#[derive(Serialize, Deserialize)]
struct Run {
    number: usize,
    agent: String,
    seconds: u64,
    approval: bool,
    model: Option<String>,
    effort: Option<String>,
    events: Option<Vec<RunEvent>>,
}
#[derive(Serialize, Deserialize)]
struct Approval {
    key: String,
    step: usize,
    agent: String,
    tool: String,
    summary: String,
    detail: String,
}
#[derive(Serialize, Deserialize)]
struct RunEvent {
    status: String,
    title: String,
    at: String,
    duration: Option<u64>,
}
#[derive(Serialize, Deserialize)]
struct Step {
    number: usize,
    agent: String,
    review: bool,
    done: bool,
    model: Option<String>,
    requested: Option<String>,
    mapped: Option<String>,
    reported: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct TaskText {
    number: usize,
    agent: String,
    text: String,
    verdict: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct TaskFile {
    key: Option<String>,
    name: String,
    size: u64,
}

// Compact, optional evidence for the matching (id, kind, token) tuple in meta.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AlertTargetMeta {
    #[serde(rename = "b", skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    #[serde(rename = "s", skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    #[serde(rename = "r", skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(rename = "q", skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    #[serde(rename = "m", skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DesktopMeta {
    // Task detail key, state and opaque transition key. Never send prompt text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alerts: Option<Vec<(String, String, String)>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alert_titles: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alert_bodies: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alert_targets: std::collections::BTreeMap<String, AlertTargetMeta>,
    pub desktop_version: String,
    pub protocol_major: u16,
    #[serde(default, skip_serializing_if = "legacy_minor")]
    pub protocol_minor: u16,
    pub instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_scope: Option<String>,
    pub permissions: Vec<String>,
    pub features: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Compatibility {
    Compatible,
    UpgradeRequired,
}

impl DesktopMeta {
    // Authentication selects the device and its permissions independently.
    // Capabilities describe protocol support only, never a grant.
    pub fn negotiate(mut self, hello: Option<&ClientHello>) -> Result<Self, u16> {
        if hello.is_some_and(|h| h.protocol_major != PROTOCOL_MAJOR) {
            return Err(426);
        }
        self.protocol_minor = hello.map_or(0, |h| h.protocol_minor.min(PROTOCOL_MINOR));
        self.features = supported(self.protocol_minor)
            .filter(|name| hello.is_none_or(|h| h.features.iter().any(|f| f == name)))
            .map(str::to_owned)
            .collect();
        Ok(self)
    }

    pub fn retain_supported(&mut self) {
        self.permissions.retain(|p| matches!(p.as_str(), "view" | "tasks" | "accounts"));
        self.protocol_minor = self.protocol_minor.min(PROTOCOL_MINOR);
        self.features = supported(self.protocol_minor)
            .filter(|name| self.features.iter().any(|f| f == name))
            .map(str::to_owned)
            .collect();
    }

    pub fn compatibility(&self) -> Compatibility {
        if self.protocol_major != PROTOCOL_MAJOR {
            Compatibility::UpgradeRequired
        } else {
            Compatibility::Compatible
        }
    }
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use tauri_utils::{config::parse::read_from, platform::Target};

    use super::transport::*;

    #[test]
    fn multi_device_snapshots_round_trip_and_reject_invalid_slots() {
        let route = |n: u8| json!({"route_id":format!("{n:032x}"),"expires":2000000000});
        let devices: Vec<_> = (1..=8).map(route).collect();
        let mut activating = route(9);
        activating["until"] = json!(1999999999);
        for kind in [Kind::Register, Kind::Ready] {
            let encode = |mut slots: serde_json::Value| {
                slots["generation"] = json!(1);
                slots["revision"] = json!(2);
                Outer {
                    kind,
                    channel_id: 3u128.to_be_bytes(),
                    payload: &serde_json::to_vec(&slots).unwrap(),
                }.encode()
            };
            for slots in [
                json!({"device":route(1)}),
                json!({"devices":devices,"candidate":route(9)}),
                json!({"devices":devices,"activating":activating}),
            ] {
                let bytes = encode(slots).unwrap();
                assert!(bytes.len() <= MAX_CONTROL);
                assert_eq!(Outer::decode(&bytes).unwrap().encode().unwrap(), bytes);
            }
            let mut late = activating.clone();
            late["until"] = json!(2000000001);
            for slots in [
                json!({"devices":[]}),
                json!({"devices":(1..=9).map(route).collect::<Vec<_>>()}),
                json!({"devices":[route(1),route(1)]}),
                json!({"devices":devices,"device":route(9)}),
                json!({"devices":devices,"candidate":route(1)}),
                json!({"devices":[route(9)],"activating":activating}),
                json!({"devices":devices,"candidate":route(10),"activating":activating}),
                json!({"devices":[activating]}),
                json!({"devices":[{"route_id":"bad","expires":1}]}),
                json!({"devices":[{"route_id":"a".repeat(32),"expires":0}]}),
                json!({"devices":devices,"activating":late}),
                json!({"devices":devices,"activating":route(9)}),
            ] {
                assert_eq!(encode(slots), Err(FrameError::Metadata));
            }
        }
    }

    #[test]
    fn outer_vectors_and_limits() {
        let data = b"\x02\x04\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff\x00\x00\x00\x03\x16\x03\x03";
        let frame = Outer::decode(data).unwrap();
        assert_eq!(frame.kind, Kind::Data);
        assert_eq!(frame.channel_id[15], 255);
        assert_eq!(frame.payload, &[0x16, 3, 3]);
        assert_eq!(frame.encode().unwrap(), data);
        let error = b"\x02\x06abcdefghijklmnop\x00\x00\x00\x1c{\"reason\":\"DESKTOP_OFFLINE\"}";
        assert_eq!(Outer::decode(error).unwrap().encode().unwrap(), error);
        for (index, invalid) in [(0, 1), (1, 7), (1, 0), (21, 4), (21, 2)] {
            let mut bad = *data;
            bad[index] = invalid;
            assert!(Outer::decode(&bad).is_err());
            if index == 1 && invalid == 7 {
                assert!(Outer::receive(&bad).unwrap().is_none());
            } else {
                assert!(Outer::receive(&bad).is_err());
            }
        }
        let mut oversized = data.to_vec();
        oversized[1] = 7;
        oversized.resize(OUTER_HEADER + MAX_CONTROL + 1, 0);
        oversized[18..22].copy_from_slice(&((MAX_CONTROL + 1) as u32).to_be_bytes());
        assert!(matches!(Outer::receive(&oversized), Err(FrameError::Length)));
        for n in 0..data.len() {
            assert!(Outer::decode(&data[..n]).is_err());
        }
        for payload in [
            r#"{"token":"secret"}"#,
            r#"{"generation":1,"generation":2}"#,
            r#"{"reason":"custom"}"#,
            r#"{"route_id":"https://example.invalid"}"#,
            r#"{"status":200}"#,
            r#"{"generation":0}"#,
            "[]",
            "{",
        ] {
            let frame = Outer {
                kind: Kind::Register,
                channel_id: [1; 16],
                payload: payload.as_bytes(),
            };
            assert!(frame.encode().is_err(), "{payload}");
        }
        for (kind, limit) in [(Kind::Open, MAX_CONTROL), (Kind::Data, MAX_DATA)] {
            let mut payload = br#"{"generation":1}"#.to_vec();
            payload.resize(limit, b' ');
            let mut bytes = Outer {
                kind,
                channel_id: [2; 16],
                payload: &payload,
            }
            .encode()
            .unwrap();
            assert_eq!(Outer::decode(&bytes).unwrap().payload.len(), limit);
            bytes[18..22].copy_from_slice(&((limit + 1) as u32).to_be_bytes());
            bytes.push(b' ');
            assert!(matches!(Outer::decode(&bytes), Err(FrameError::Length)));
        }
    }

    fn raw_frame(meta: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = ((2 + meta.len() + body.len()) as u32)
            .to_be_bytes()
            .to_vec();
        out.extend((meta.len() as u16).to_be_bytes());
        out.extend(meta);
        out.extend(body);
        out
    }

    #[test]
    fn extensions_require_a_valid_unambiguous_envelope() {
        let meta = r#"{"type":"FUTURE_EVENT","v":2,"seq":1,"rid":"00112233445566778899aabbccddeeff","data":{"key":4}}"#;
        let frame = raw_frame(meta.as_bytes(), &[0, 255]);
        let (ignored, _) = Message::decode(&frame).unwrap();
        assert!(matches!(ignored, Message::Ignored { request: false, .. }));
        assert!(ignored.encode(&[]).is_err());
        for (from, to) in [
            ("FUTURE_EVENT", "REQ\",\"type\":\"FUTURE_EVENT"),
            ("FUTURE_EVENT", "FUTURE_EVENT\",\"type\":\"ACTIVATE"),
            ("\"v\":2", "\"v\":3"),
            ("\"v\":2", "\"v\":2,\"v\":2"),
            ("\"seq\":1", "\"seq\":1,\"seq\":2"),
            ("\"seq\":1", "\"seq\":0"),
            ("001122", "nothex"),
            ("\"rid\"", "\"missing\""),
        ] {
            let bad = meta.replace(from, to);
            assert!(
                Message::decode(&raw_frame(bad.as_bytes(), &[])).is_err(),
                "{bad}"
            );
        }
        assert!(matches!(
            Message::decode(&raw_frame(meta.as_bytes(), &vec![0; MAX_BODY + 1])),
            Err(FrameError::Length)
        ));
    }

    #[test]
    fn inner_vectors_retain_exact_bytes_and_reject_ambiguous_metadata() {
        let req = b"\x00\x00\x00\x6d\x00\x6b{\"type\":\"REQ\",\"v\":2,\"seq\":1,\"rid\":\"00112233445566778899aabbccddeeff\",\"op\":\"tasks\",\"params\":{},\"headers\":{}}";
        let res = b"\x00\x00\x00\x57\x00\x52{\"type\":\"RES\",\"v\":2,\"seq\":1,\"rid\":\"00112233445566778899aabbccddeeff\",\"status\":200}\x00\xff\xfe";
        for wire in [req.as_slice(), res.as_slice()] {
            let (msg, body) = Message::decode(wire).unwrap();
            assert_eq!(msg.encode(body).unwrap(), wire);
            for n in 0..wire.len() {
                assert!(Message::decode(&wire[..n]).is_err());
            }
        }
        let meta = std::str::from_utf8(&req[6..]).unwrap();
        for (from, to) in [
            ("REQ", ""),
            ("REQ", "RES"),
            ("REQ", "PAIR_BEGIN"),
            ("\"v\":2", "\"v\":1"),
            ("\"seq\":1", "\"seq\":0"),
            ("001122", "nothex"),
            ("\"v\":2", "\"v\":2,\"v\":2"),
            ("\"type\":\"REQ\"", "\"type\":\"REQ\",\"type\":\"REQ\""),
            ("tasks", "https://example.invalid"),
            ("tasks", "../tasks"),
            ("tasks", "tasks\",\"op\":\"future-operation"),
            ("tasks", "future-operation\",\"op\":\"tasks"),
            ("\"params\":{}", r#""params":[]"#),
            ("\"headers\":{}", r#""headers":[]"#),
            ("\"params\":{}", r#""params":{"id":"a","id":"b"}"#),
            ("\"headers\":{}", r#""headers":{"Host":"localhost"}"#),
            (
                "\"headers\":{}",
                r#""headers":{"Authorization":"a","Authorization":"b"}"#,
            ),
            ("\"headers\":{}", r#""headers":{},"connection":4"#),
        ] {
            let bad = meta.replace(from, to);
            assert!(
                Message::decode(&raw_frame(bad.as_bytes(), &[])).is_err(),
                "{bad}"
            );
        }
        let positional = br#"["REQ",2,1,"00112233445566778899aabbccddeeff","tasks",{},{},1]"#;
        assert!(Message::decode(&raw_frame(positional, &[])).is_err());
        let mut malformed = *req;
        malformed[6] = 0xff;
        assert!(Message::decode(&malformed).is_err());
        malformed[4..6].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(matches!(
            Message::decode(&malformed),
            Err(FrameError::Length)
        ));
        malformed[..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            Message::decode(&malformed),
            Err(FrameError::Length)
        ));
        let mut padded = req[6..].to_vec();
        padded.resize(MAX_META, b' ');
        let body = vec![42; MAX_BODY];
        let maximum = raw_frame(&padded, &body);
        assert_eq!(maximum.len(), 528390);
        assert_eq!(Message::decode(&maximum).unwrap().1, body);
        padded.push(b' ');
        assert!(matches!(
            Message::decode(&raw_frame(&padded, &[])),
            Err(FrameError::Length)
        ));
        assert!(matches!(
            Message::decode(&raw_frame(&req[6..], &vec![0; MAX_BODY + 1])),
            Err(FrameError::Length)
        ));
    }

    #[test]
    fn merged_platform_configs_keep_desktop_services_out_of_android() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (desktop, _) = read_from(Target::Windows, root).unwrap();
        let (mobile, _) = read_from(Target::Android, root).unwrap();
        let package: serde_json::Value =
            serde_json::from_str(include_str!("../../package.json")).unwrap();
        let lock: serde_json::Value =
            serde_json::from_str(include_str!("../../package-lock.json")).unwrap();
        assert_eq!(package["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(lock["version"], package["version"]);
        assert_eq!(lock["packages"][""]["version"], package["version"]);
        for config in [&desktop, &mobile] {
            serde_json::from_value::<tauri::Config>(config.clone()).unwrap();
            assert_eq!(config["version"], package["version"]);
        }
        assert_eq!(desktop["identifier"], "com.harness.desktop");
        assert_eq!(desktop["build"]["frontendDist"], "../dist");
        assert_eq!(desktop["bundle"]["targets"], "nsis");
        assert!(desktop["plugins"]["updater"].is_object());

        assert_eq!(mobile["identifier"], "com.harness.mobile");
        assert_eq!(mobile["build"]["frontendDist"], "../dist-mobile");
        assert_eq!(mobile["build"]["beforeDevCommand"], "npm run build:mobile");
        assert_eq!(
            mobile["build"]["beforeBuildCommand"],
            "npm run build:mobile"
        );
        assert!(mobile["build"].get("devUrl").is_none());
        assert_eq!(mobile["app"]["windows"].as_array().unwrap().len(), 1);
        assert_eq!(mobile["app"]["windows"][0]["label"], "main");
        assert_eq!(mobile["app"]["windows"][0]["url"], "index.html");
        assert_eq!(mobile["app"]["windows"][0]["useHttpsScheme"], true);
        assert_eq!(
            mobile["app"]["security"]["capabilities"],
            json!([{"identifier": "mobile-shell", "windows": ["main"], "permissions": []}])
        );
        assert_eq!(mobile["plugins"], json!({}));
        assert!(mobile["bundle"]["resources"].is_null());
        assert!(mobile["bundle"]["externalBin"].is_null());
        assert_eq!(mobile["bundle"]["targets"], json!([]));
        assert_eq!(mobile["bundle"]["createUpdaterArtifacts"], false);
        assert_eq!(mobile["bundle"]["android"]["minSdkVersion"], 24);
    }

    #[test]
    fn only_protocol_major_can_require_an_upgrade() {
        let mut meta = DesktopMeta {
            alerts: None, alert_titles: Default::default(), alert_bodies: Default::default(), alert_targets: Default::default(),
            desktop_version: env!("CARGO_PKG_VERSION").into(),
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: PROTOCOL_MINOR,
            instance_id: "test".into(),
            receipt_scope: None,
            permissions: vec![],
            features: vec![],
        };
        assert_eq!(meta.compatibility(), Compatibility::Compatible);
        meta = meta.negotiate(Some(&ClientHello::current())).unwrap();
        for extension in ["reverse_serial", "project_browser", "sync_usage", "submit_turn", "turn_receipts", "live_pause", "collab", "loop_mode", "custom_steps"] {
            assert!(meta.features.iter().any(|name| name == extension));
        }
        let mut previous = ClientHello::current();
        previous.features.retain(|feature| !matches!(feature.as_str(), "live_pause" | "collab" | "loop_mode" | "custom_steps"));
        meta = meta.negotiate(Some(&previous)).unwrap();
        assert!(!meta.features.iter().any(|name| name == "live_pause"));
        assert!(!meta.features.iter().any(|name| name == "collab"));
        assert!(!meta.features.iter().any(|name| name == "loop_mode"));
        assert!(!meta.features.iter().any(|name| name == "custom_steps"));
        assert!(meta.features.iter().any(|name| name == "reverse_serial"));
        assert!(meta.features.iter().any(|name| name == "pause"));
        meta = meta.negotiate(None).unwrap();
        assert_eq!(meta.features, LEGACY_FEATURES);
        meta.protocol_major += 1;
        assert_eq!(meta.compatibility(), Compatibility::UpgradeRequired);
        meta.desktop_version = "0.0.1".into();
        assert_eq!(meta.compatibility(), Compatibility::UpgradeRequired);
        meta.protocol_major = PROTOCOL_MAJOR;
        assert_eq!(meta.compatibility(), Compatibility::Compatible);
    }
}
