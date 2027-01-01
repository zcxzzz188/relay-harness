//! One instance per native worker thread. Nothing in this interface accepts
//! arbitrary plaintext or exports key material to Kotlin.
use super::*;
use crate::mobile_protocol::{
    transport::{Headers, Kind, Op, Outer, Request},
    ClientHello, DesktopMeta, TaskQuery, PROTOCOL_MAJOR,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    cell::RefCell,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Record {
    v: u8,
    relay_url: String,
    room: String,
    instance_id: String,
    fingerprint: String,
    grant: Grant,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    v: u8,
    aud: String,
    room: String,
    role: String,
    jti: String,
    iat: i64,
    exp: i64,
    generation: u64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn valid_ticket(url: &str, room: &str, token: &str, role: &str, expires: i64) -> Result<()> {
    let parts: Vec<_> = token.split('.').collect();
    if token.len() > 1017
        || parts.len() != 3
        || parts[0] != "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9"
        || URL_SAFE_NO_PAD.decode(parts[2]).map_err(|_| INVALID)?.len() != 64
    {
        return Err(INVALID);
    }
    let c: Claims = decode(&URL_SAFE_NO_PAD.decode(parts[1]).map_err(|_| INVALID)?)?;
    if c.v != 2
        || !hex(room, 32)
        || c.room != room
        || c.role != role
        || !hex(&c.jti, 32)
        || c.generation != 0
        || c.exp != expires
        || c.iat <= 0
        || c.exp <= c.iat
        || c.exp - c.iat > if role == "candidate" { 120 } else { 90 * 86400 }
        || (url != format!("wss://{}/relay/v2", c.aud)
            && url != format!("wss://{}:443/relay/v2", c.aud))
    {
        return Err(INVALID);
    }
    if c.exp <= now() {
        return Err("expired");
    }
    Ok(())
}
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(INVALID);
    }
    serde_json::from_slice(bytes).map_err(|_| INVALID)
}
enum Phase {
    Begin(Scan),
    Pending(Scan, String),
    Grant(Scan, String),
    Saved,
    Activate,
    Promote,
    Token,
    Meta,
    Ready,
    Business,
    Unlink,
    Done,
}

pub(crate) struct Phone {
    pipe: Pipe,
    channel: Option<[u8; 16]>,
    rid: String,
    record: Option<Record>,
    phase: Phase,
    unlink: bool,
    refreshed: bool,
    token: String,
    meta_hello: bool,
    query: Option<Vec<u8>>,
}
#[derive(Default)]
pub(crate) struct Event(pub u8, pub Vec<u8>);
impl Phone {
    pub(crate) fn new(op: i32, bytes: &[u8]) -> Result<Self> {
        let (phase, pin, record) = match op {
            0 if bytes.len() <= 1024 => {
                let s: Scan = decode(bytes)?;
                if s.v != 2
                    || !hex(&s.instance_id, 32)
                    || !hex(&s.token, 32)
                    || s.expires > now() + 120
                {
                    return Err(INVALID);
                }
                valid_ticket(
                    &s.relay_url,
                    &s.room,
                    &s.route_ticket,
                    "candidate",
                    s.expires,
                )?;
                let pin = s.fingerprint.clone();
                (Phase::Begin(s), pin, None)
            }
            1..=3 if bytes.len() <= 4096 => {
                let r: Record = decode(bytes)?;
                if r.v != 2
                    || !hex(&r.instance_id, 32)
                    || !hex(&r.grant.request_id, 32)
                    || !hex(&r.grant.grant_id, 32)
                    || !hex(&r.grant.device_id, 32)
                    || !hex(&r.grant.credential, 64)
                {
                    return Err(INVALID);
                }
                valid_ticket(
                    &r.relay_url,
                    &r.room,
                    &r.grant.route_ticket,
                    "device",
                    r.grant.expires,
                )?;
                (
                    if op == 1 {
                        Phase::Activate
                    } else {
                        Phase::Token
                    },
                    r.fingerprint.clone(),
                    Some(r),
                )
            }
            _ => return Err(INVALID),
        };
        Ok(Self {
            pipe: Pipe::client(&pin)?,
            channel: None,
            rid: random::<16>()?,
            record,
            phase,
            unlink: op == 3,
            refreshed: false,
            token: String::new(),
            meta_hello: false,
            query: None,
        })
    }
    fn prove(&mut self) -> Result<()> {
        let g = &self.record.as_ref().ok_or(INVALID)?.grant;
        let proof = Proof {
            grant_id: g.grant_id.clone(),
            device_id: g.device_id.clone(),
            credential: g.credential.clone(),
        };
        if matches!(self.phase, Phase::Activate) {
            self.pipe.send(&self.rid, Message::Activate, &proof)
        } else {
            self.request(Op::Token, String::new(), &proof)
        }
    }
    fn request(&mut self, op: Op, authorization: String, body: &impl Serialize) -> Result<()> {
        self.rid = random::<16>()?;
        self.pipe.send(
            &self.rid,
            |c| {
                Message::Req(Request {
                    seq: c.seq,
                    v: VERSION,
                    rid: c.rid,
                    op,
                    params: Default::default(),
                    headers: Headers {
                        authorization,
                        ..Default::default()
                    },
                    protocol_major: Some(PROTOCOL_MAJOR),
                })
            },
            body,
        )
    }
    fn request_meta_or_unlink(&mut self) -> Result<()> {
        if self.unlink {
            self.phase = Phase::Unlink;
            return self.request(Op::Unlink, self.token.clone(), &());
        }
        self.phase = Phase::Meta;
        // Older desktops reject non-empty META bodies. Only send a hello
        // after the current authenticated token response advertises support.
        if self.meta_hello {
            self.request(Op::Meta, self.token.clone(), &ClientHello::current())
        } else {
            self.request(Op::Meta, self.token.clone(), &())
        }
    }
    // One outstanding command on the native worker. Keep the original UTF-8
    // body intact. A missing reply never triggers another submission.
    pub(crate) fn command(&mut self, op: i32, bytes: &[u8]) -> Result<Event> {
        if !matches!(self.phase, Phase::Ready) {
            return Err(INVALID);
        }
        self.refreshed = false;
        match op {
            7 if bytes.len() <= 6 * 65536 + 8192 => {
                let q: TaskQuery = decode(bytes)?;
                let (op, params, mut headers, body) = q.remote().ok_or(INVALID)?;
                // A workspace 401 precedes admission or returns the cached result
                // under the same transfer key. Never retry a lost reply.
                self.query = (headers.key.is_empty() || op == Op::Workspace).then(|| bytes.to_vec());
                self.rid = random::<16>()?;
                headers.authorization = self.token.clone();
                self.phase = Phase::Business;
                self.pipe.send_bytes(
                    &self.rid,
                    |c| {
                        Message::Req(Request {
                            v: c.v,
                            seq: c.seq,
                            rid: c.rid,
                            op,
                            params,
                            headers,
                            protocol_major: Some(PROTOCOL_MAJOR),
                        })
                    },
                    &body,
                )?;
            }
            8 | 9 if bytes.is_empty() => {
                self.unlink = op == 9;
                self.request_meta_or_unlink()?;
            }
            _ => return Err(INVALID),
        }
        Ok(Event::default())
    }

    // The two local barriers require successful atomic Vault writes.
    pub(crate) fn saved(&mut self) -> Result<Event> {
        self.phase = match self.phase {
            Phase::Saved => Phase::Activate,
            Phase::Promote => Phase::Token,
            _ => return Err(INVALID),
        };
        self.prove()?;
        Ok(Event::default())
    }
    pub(crate) fn feed(&mut self, frame: &[u8]) -> Result<Event> {
        if matches!(self.phase, Phase::Done) {
            return Err(INVALID);
        }
        let result = self.receive(frame);
        if result.is_err() {
            // Abort the transport, including any buffered TLS alert. No more
            // records, storage callbacks or channel reuse after a failed pin.
            self.channel = None;
            self.record = None;
            self.phase = Phase::Done;
        }
        result
    }
    fn receive(&mut self, frame: &[u8]) -> Result<Event> {
        let Some(f) = Outer::receive(frame).map_err(|_| INVALID)? else {
            return Ok(Event::default());
        };
        if self.channel.is_none() {
            if f.kind != Kind::Ready || f.payload != b"{}" {
                return Err(INVALID);
            }
            self.channel = Some(f.channel_id);
            return Ok(Event(1, vec![]));
        }
        if Some(f.channel_id) != self.channel || f.kind != Kind::Data {
            return Err(INVALID);
        }
        let verified = self.pipe.verified();
        self.pipe.feed(f.payload)?;
        if !verified && self.pipe.verified() {
            if self.pipe.read()?.is_some() {
                return Err(INVALID);
            }
            match std::mem::replace(&mut self.phase, Phase::Done) {
                Phase::Begin(s) => {
                    if s.expires <= now() {
                        return Err("expired");
                    }
                    let nonce = random::<16>()?;
                    self.pipe.send(
                        &self.rid,
                        Message::PairBegin,
                        &Begin {
                            instance_id: s.instance_id.clone(),
                            token: s.token.clone(),
                            nonce: nonce.clone(),
                            name: "Android".into(),
                        },
                    )?;
                    self.phase = Phase::Pending(s, nonce);
                }
                p @ (Phase::Token | Phase::Activate) => {
                    self.phase = p;
                    self.prove()?
                }
                _ => return Err(INVALID),
            }
        }
        let Some((msg, body)) = self.pipe.read()? else {
            return Ok(Event::default());
        };
        if self.pipe.read()?.is_some() {
            return Err(INVALID);
        }
        match (std::mem::replace(&mut self.phase, Phase::Done), msg) {
            (Phase::Pending(s, nonce), Message::PairPending(c)) if c.rid == self.rid => {
                let p: Pending = decode(&body)?;
                if !hex(&p.nonce, 32)
                    || !hex(&p.request_id, 32)
                    || !(1..=120).contains(&p.remaining)
                    || s.expires <= now()
                {
                    return Err(INVALID);
                }
                let code = self.pipe.code(
                    &s.instance_id,
                    &s.room,
                    &p.request_id,
                    &hash(&s.token),
                    &nonce,
                    &p.nonce,
                )?;
                let remaining = p.remaining.min((s.expires - now()).max(0) as u64);
                if remaining == 0 {
                    return Err("expired");
                }
                self.phase = Phase::Grant(s, p.request_id);
                Ok(Event(2, format!("{code}:{remaining}").into_bytes()))
            }
            (Phase::Grant(s, id), Message::PairGrant(c)) if c.rid == self.rid => {
                let g: Grant = decode(&body)?;
                // Approval must precede scan expiry. Delivery may cross it while
                // the desktop retries registration. Activation has its own limit.
                if g.activate_by >= s.expires + 120
                    || g.request_id != id
                    || !hex(&g.device_id, 32)
                    || !hex(&g.grant_id, 32)
                    || !hex(&g.credential, 64)
                    || g.activate_by <= now()
                    || g.activate_by > now() + 120
                    || g.expires < g.activate_by
                {
                    return Err(INVALID);
                }
                valid_ticket(&s.relay_url, &s.room, &g.route_ticket, "device", g.expires)?;
                let record = Record {
                    v: 2,
                    relay_url: s.relay_url,
                    room: s.room,
                    instance_id: s.instance_id,
                    fingerprint: s.fingerprint,
                    grant: g,
                };
                let data = serde_json::to_vec(&record).map_err(|_| INVALID)?;
                self.record = Some(record);
                self.phase = Phase::Saved;
                Ok(Event(3, data))
            }
            (Phase::Activate, Message::Active(c)) if c.rid == self.rid => {
                let a: Active = decode(&body)?;
                let g = &self.record.as_ref().ok_or(INVALID)?.grant;
                if g.grant_id != a.grant_id || g.device_id != a.device_id {
                    return Err(INVALID);
                }
                self.phase = Phase::Promote;
                Ok(Event(4, vec![]))
            }
            (Phase::Token | Phase::Meta | Phase::Unlink, Message::Res(r))
                if r.rid == self.rid && r.status == 426 =>
            {
                return Err("incompatible")
            }
            (Phase::Token | Phase::Meta | Phase::Unlink, Message::Res(r))
                if r.rid == self.rid && r.status == 429 =>
            {
                Ok(Event(
                    8,
                    format!("429:{}", r.retry_after.unwrap_or(60)).into_bytes(),
                ))
            }
            (Phase::Token, Message::Res(r)) if r.rid == self.rid => {
                if r.status == 401 {
                    return Err("revoked");
                }
                #[derive(Deserialize)]
                struct Token {
                    access_token: String,
                    expires_in: u64,
                    #[serde(default)]
                    protocol_minor: u16,
                }
                let t: Token = decode(&body)?;
                if r.status != 200 || !hex(&t.access_token, 64) || t.expires_in != 900 {
                    return Err(INVALID);
                }
                self.token = format!("Bearer {}", t.access_token);
                self.meta_hello = t.protocol_minor >= 1;
                self.request_meta_or_unlink()?;
                Ok(Event::default())
            }
            (Phase::Meta, Message::Res(r)) if r.rid == self.rid => {
                if r.status == 401 && !self.refreshed {
                    self.refreshed = true;
                    self.phase = Phase::Token;
                    self.prove()?;
                    return Ok(Event::default());
                }
                let mut meta: DesktopMeta = decode(&body)?;
                if meta.protocol_major != PROTOCOL_MAJOR {
                    return Err("incompatible");
                }
                if r.status != 200
                    || meta.receipt_scope.as_deref()
                        != Some(
                            hash(&self.record.as_ref().ok_or(INVALID)?.grant.device_id).as_str(),
                        )
                    || meta.instance_id != self.record.as_ref().ok_or(INVALID)?.instance_id
                    || !meta.permissions.iter().any(|s| s == "view")
                {
                    return Err(INVALID);
                }
                meta.retain_supported();
                self.phase = Phase::Ready;
                if let Some(query) = self.query.take() {
                    let event = self.command(7, &query)?;
                    self.refreshed = true;
                    return Ok(event);
                }
                Ok(Event(5, serde_json::to_vec(&meta).map_err(|_| INVALID)?))
            }
            (Phase::Business, Message::Res(r)) if r.rid == self.rid => {
                if r.status == 401 && !self.refreshed && self.query.is_some() {
                    self.refreshed = true;
                    self.phase = Phase::Token;
                    self.prove()?;
                    return Ok(Event::default());
                }
                self.query = None;
                self.phase = Phase::Ready;
                let page = match r.status {
                    304 => br#"{"unchanged":true}"#.to_vec(),
                    200 | 202 | 409 | 412 => {
                        // Serialize the validated page once without rebuilding its JSON tree.
                        #[derive(Serialize)]
                        struct Page {
                            data: serde_json::Value,
                            etag: Option<String>,
                        }
                        serde_json::to_vec(&Page {
                            data: decode(&body)?,
                            etag: r.etag,
                        })
                        .map_err(|_| INVALID)?
                    }
                    _ => {
                        return Ok(Event(
                            8,
                            format!("{}:{}", r.status, r.retry_after.unwrap_or(60)).into_bytes(),
                        ))
                    }
                };
                Ok(Event(7, page))
            }
            (Phase::Unlink, Message::Res(r)) if r.rid == self.rid && r.status == 401 => {
                Err("unauthorized")
            }
            (Phase::Unlink, Message::Res(r)) if r.rid == self.rid && r.status == 204 => {
                Ok(Event(6, vec![]))
            }
            (_, Message::Close(_)) => Err("denied"),
            _ => Err(INVALID),
        }
    }
    pub(crate) fn drain(&mut self) -> Result<Vec<u8>> {
        let Some(channel_id) = self.channel else {
            return Ok(vec![]);
        };
        let bytes = self.pipe.drain()?;
        if bytes.is_empty() {
            return Ok(vec![]);
        }
        let mut frames = Vec::new();
        for payload in bytes.chunks(MAX_DATA) {
            frames.extend(
                Outer {
                    kind: Kind::Data,
                    channel_id,
                    payload,
                }
                .encode()
                .map_err(|_| INVALID)?,
            );
        }
        Ok(frames)
    }
}

thread_local! {static SESSION:RefCell<Option<Phone>>=const{RefCell::new(None)};}
fn step(op: i32, b: &[u8]) -> Result<Vec<u8>> {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let event = match op {
            0..=3 => {
                *slot = Some(Phone::new(op, b)?);
                Event::default()
            }
            4 => slot.as_mut().ok_or(INVALID)?.feed(b)?,
            5 => slot.as_mut().ok_or(INVALID)?.saved()?,
            7..=9 => slot.as_mut().ok_or(INVALID)?.command(op, b)?,
            6 => {
                *slot = None;
                Event::default()
            }
            _ => return Err(INVALID),
        };
        let wire = match slot.as_mut() {
            Some(p) => p.drain()?,
            None => vec![],
        };
        let mut out = vec![event.0];
        out.extend((wire.len() as u32).to_be_bytes());
        out.extend(wire);
        out.extend(event.1);
        Ok(out)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_harness_mobile_AlertJob_clientHello(
    env: jni::JNIEnv,
    _: jni::objects::JObject,
) -> jni::sys::jstring {
    serde_json::to_string(&ClientHello::current())
        .ok()
        .and_then(|hello| env.new_string(hello).ok())
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_harness_mobile_RemotePair_step(
    env: jni::JNIEnv,
    _: jni::objects::JObject,
    op: jni::sys::jint,
    b: jni::objects::JByteArray,
) -> jni::sys::jbyteArray {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let data = env.convert_byte_array(&b).map_err(|_| INVALID)?;
        step(op, &data)
    }))
    .unwrap_or(Err(INVALID))
    .unwrap_or_else(|err| {
        SESSION.with(|s| s.replace(None));
        let mut out = vec![255, 0, 0, 0, 0];
        out.extend(err.as_bytes());
        out
    });
    env.byte_array_from_slice(&result)
        .map(|a| a.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
