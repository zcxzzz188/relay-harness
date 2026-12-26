//! Remote pairing runs under the same task-writer / Hub lock as LAN. Only
//! authenticated business calls leave the lock to enter the shared router.
use super::*;
use crate::{
    mobile_protocol::transport::{Kind, Message, Op, Outer, Response, MAX_DATA},
    remote_tls as tls,
};
use futures_util::{SinkExt, StreamExt};
use relay::{Role, Signer};
use std::collections::HashMap;
use storage::{Binding, RemoteId, Store};
use subtle::ConstantTimeEq;
use tokio_tungstenite::tungstenite::Message as Ws;

type Channel = [u8; 16];
type Result<T> = std::result::Result<T, String>;
const SLOTS: Channel = 3u128.to_be_bytes();
const INVALID: &str = "配对已失效";
const OFFLINE: &str = "远程通道未就绪";
const WAIT: &str = "登记未确认，请重新连接核实";
const WINDOW: Duration = Duration::from_secs(PAIR_SECONDS - relay::CLOCK_MARGIN as u64);
#[cfg(test)]
use tests::desktop_now as now;

#[derive(Serialize)]
struct Route<'a> {
    route_id: &'a str,
    expires: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<i64>,
}
#[derive(Serialize)]
struct Snapshot<'a> {
    generation: u64,
    revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate: Option<Route<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activating: Option<Route<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<Route<'a>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    generation: u64,
    route_id: String,
    expires: i64,
}
struct Peer {
    route: String,
    pipe: tls::Pipe,
    access: Option<Access>,
}
// A fresh token binds the grant to this TLS pipe, even on a reused channel.
#[derive(Clone)]
pub(super) struct Session {
    ch: Channel,
    hash: String,
    grant: Device,
}
impl Session {
    pub(super) fn device(&self, hub: &Hub) -> Option<&Device> {
        let desk = hub.remote.as_ref()?;
        let peer = desk.peers.get(&self.ch)?;
        let a = peer.access.as_ref()?;
        let b = desk.id.active.as_ref()?;
        // Granting tasks cannot authorize an already received write.
        (desk.connected
            && desk.id.enabled
            && desk.id.cert_expires > now()
            && desk.acknowledged_device.as_ref() == Some(&peer.route)
            && !peer.route.is_empty()
            && peer.route == b.route_id
            && b.device.id == a.device
            && b.device.expires > now()
            && b.device.id == self.grant.id
            && b.device.retains(&self.grant.permissions)
            && b.device.permissions.iter().any(|s| s == "view")
            && a.deadline > Instant::now()
            && a.expires > now()
            && eq(&a.hash, &self.hash))
        .then_some(&self.grant)
    }
}
struct Business {
    session: Session,
    request: crate::mobile_protocol::transport::Request,
    body: Vec<u8>,
}
impl Business {
    async fn run(&self, service: &MobileAccess, epoch: ServiceEpoch) -> Result<Vec<Vec<u8>>> {
        let (status, etag, retry_after, bytes) = server::remote_call(
            service,
            epoch,
            self.session.clone(),
            &self.request,
            &self.body,
        )
        .await
        .unwrap_or_else(|status| (status, None, None, Default::default()));
        let mut h = service.0.lock().map_err(|_| OFFLINE)?;
        if h.epoch != epoch || self.session.device(&h).is_none() {
            return Ok(vec![]);
        }
        let ch = self.session.ch;
        let peer = h
            .remote
            .as_mut()
            .and_then(|d| d.peers.get_mut(&ch))
            .ok_or(OFFLINE)?;
        peer.pipe.send_bytes(
            &self.request.rid,
            |c| {
                Message::Res(Response {
                    v: c.v,
                    seq: c.seq,
                    rid: c.rid,
                    status: status.as_u16(),
                    etag,
                    retry_after,
                })
            },
            &bytes,
        )?;
        peer.pipe
            .drain()?
            .chunks(MAX_DATA)
            .map(|part| frame(Kind::Data, ch, part))
            .collect()
    }
}

struct ScanSlot {
    route: String,
    ticket: Ticket,
    pending: Option<Check>,
}
struct Check {
    request: String,
    code: String,
    name: String,
    channel: Channel,
    rid: String,
}
enum After {
    Ready,
    Qr(oneshot::Sender<Value>, Value),
    Grant(Channel, String, tls::Grant),
    Active(Channel, String, tls::Active),
}
struct Registration {
    bytes: Vec<u8>,
    after: After,
    sent: Instant,
    attempts: u8,
}
pub(super) struct Desk {
    task_source: std::sync::Weak<Mutex<crate::runner::SharedInner>>,
    pub id: RemoteId,
    pub(super) app: axum::Router,
    business: Option<Business>,
    unlink_reply: Option<Channel>,
    connected: bool,
    revision: u64,
    // A disconnected peer can remove a queued ACTIVE response. The newly
    // committed route still needs its own ACK before any token may be issued.
    acknowledged_device: Option<String>,
    registering: Option<Registration>,
    scan: Option<ScanSlot>,
    deadline: Option<Instant>,
    peers: HashMap<Channel, Peer>,
    out: Vec<Vec<u8>>,
    rates: (Instant, u32, u32, u32),
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}
fn eq(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}
fn parse<T: serde::de::DeserializeOwned>(b: &[u8]) -> Result<T> {
    if !b.trim_ascii_start().starts_with(b"{") {
        return Err(INVALID.into());
    }
    serde_json::from_slice(b).map_err(|_| INVALID.into())
}
fn frame(kind: Kind, channel_id: Channel, payload: &[u8]) -> Result<Vec<u8>> {
    Outer {
        kind,
        channel_id,
        payload,
    }
    .encode()
    .map_err(|_| INVALID.into())
}
impl Desk {
    pub fn new(id: RemoteId) -> Self {
        let deadline = id.candidate.as_ref().map(|c| {
            let remaining = (c.activate_by - now()).clamp(0, WINDOW.as_secs() as i64);
            Instant::now() + Duration::from_secs(remaining as u64)
        });
        Self {
            id,
            task_source: std::sync::Weak::new(),
            app: server::routes(),
            business: None,
            unlink_reply: None,
            connected: false,
            revision: 0,
            acknowledged_device: None,
            registering: None,
            scan: None,
            deadline,
            peers: HashMap::new(),
            out: vec![],
            rates: (Instant::now(), 0, 0, 0),
            notify: None,
        }
    }
    fn signer(&self) -> Result<Signer> {
        Signer::restore(&self.id.signing).map_err(|_| "路由签名密钥不可用".into())
    }
    fn issue(&self, role: Role, desktop_now: i64) -> Result<relay::Ticket> {
        self.signer()?
            .issue_at(
                &self.id.host,
                &self.id.room,
                role,
                if role == Role::Desktop {
                    self.id.generation
                } else {
                    0
                },
                desktop_now,
            )
            .map_err(|_| "路由签票失败".into())
    }
    fn routes(&self) -> Snapshot<'_> {
        Snapshot {
            generation: self.id.generation,
            revision: self.revision,
            candidate: self.scan.as_ref().map(|s| Route {
                route_id: &s.route,
                expires: s.ticket.expires,
                until: None,
            }),
            activating: self.id.candidate.as_ref().map(|b| Route {
                route_id: &b.route_id,
                expires: b.device.expires,
                until: Some(b.activate_by),
            }),
            device: self
                .id
                .active
                .as_ref()
                .filter(|b| !b.route_id.is_empty())
                .map(|b| Route {
                    route_id: &b.route_id,
                    expires: b.device.expires,
                    until: None,
                }),
        }
    }
    fn register(&mut self, after: After) -> Result<()> {
        if !self.connected {
            return Err(OFFLINE.into());
        }
        self.revision += 1;
        let bytes = serde_json::to_vec(&self.routes()).map_err(|_| INVALID)?;
        self.out.push(frame(Kind::Register, SLOTS, &bytes)?);
        self.registering = Some(Registration {
            bytes,
            after,
            sent: Instant::now(),
            attempts: 1,
        });
        Ok(())
    }
    fn flush(&mut self, ch: Channel) -> Result<()> {
        let peer = self.peers.get_mut(&ch).ok_or(INVALID)?;
        for chunk in peer.pipe.drain()?.chunks(MAX_DATA) {
            self.out.push(frame(Kind::Data, ch, chunk)?);
        }
        Ok(())
    }
    fn ack(&mut self, b: &[u8]) -> Result<()> {
        if !self.registering.as_ref().is_some_and(|r| r.bytes == b) {
            return Ok(());
        }
        self.acknowledged_device = self.routes().device.map(|r| r.route_id.to_owned());
        if self.revision == 1 {
            storage::audit("remote_ready", None, 200);
        }
        match self.registering.take().unwrap().after {
            After::Ready => {}
            After::Qr(reply, image) => {
                if reply.send(image).is_err() {
                    self.scan = None;
                    self.register(After::Ready)?
                }
            }
            After::Grant(ch, rid, g) => {
                if let Some(p) = self.peers.get_mut(&ch) {
                    p.pipe.send(&rid, Message::PairGrant, &g)?;
                    self.flush(ch)?;
                }
            }
            After::Active(ch, rid, a) => {
                if let Some(p) = self.peers.get_mut(&ch) {
                    p.pipe.send(&rid, Message::Active, &a)?;
                    self.flush(ch)?;
                }
            }
        }
        Ok(())
    }
    fn save(&mut self, store: &Store, next: RemoteId) -> Result<()> {
        store.save_remote(&next)?;
        self.id = next;
        Ok(())
    }
    fn discard_scan(&mut self) {
        if let Some(s) = self.scan.take() {
            self.peers.retain(|_, p| p.route != s.route)
        }
    }
    fn cancel(&mut self, store: &Store) -> Result<()> {
        if let Some(c) = self.id.candidate.clone() {
            let mut next = self.id.clone();
            next.candidate = None;
            self.save(store, next)?;
            self.deadline = None;
            self.peers.retain(|_, p| p.route != c.route_id);
        }
        self.discard_scan();
        if self.connected {
            self.register(After::Ready)?
        }
        Ok(())
    }
    fn expire(&mut self, store: &Store, t: Instant, wall: i64) -> Result<()> {
        if wall >= self.id.cert_expires {
            return Err("远程证书已过期，请关闭并重新配对".into());
        }
        let expired = self
            .scan
            .as_ref()
            .is_some_and(|s| s.ticket.deadline <= t || s.ticket.expires <= wall)
            || self
                .id
                .candidate
                .as_ref()
                .is_some_and(|c| c.activate_by <= wall || self.deadline.is_none_or(|d| d <= t));
        if expired {
            self.cancel(store)?
        }
        if self
            .id
            .active
            .as_ref()
            .is_some_and(|a| a.device.expires <= wall)
        {
            let mut next = self.id.clone();
            let old = next.active.take().unwrap();
            self.save(store, next)?;
            self.peers.retain(|_, p| p.route != old.route_id);
            if self.connected {
                let after = self
                    .registering
                    .take()
                    .map_or(After::Ready, |r| match r.after {
                        After::Active(..) => After::Ready,
                        other => other,
                    });
                self.register(after)?
            }
        }
        Ok(())
    }
    fn tick(&mut self, store: &Store, t: Instant, wall: i64) -> Result<()> {
        self.expire(store, t, wall)?;
        if let Some(reg) = &mut self.registering {
            if t.saturating_duration_since(reg.sent) >= Duration::from_secs(2) {
                if reg.attempts >= 4 {
                    return Err(WAIT.into());
                }
                reg.attempts += 1;
                reg.sent = t;
                self.out.push(frame(Kind::Register, SLOTS, &reg.bytes)?)
            }
        }
        Ok(())
    }
    fn scan(&mut self, store: &Store) -> Result<(tls::Scan, oneshot::Receiver<Value>)> {
        self.expire(store, Instant::now(), now())?;
        if !self.connected || self.revision == 0 || self.registering.is_some() {
            return Err(OFFLINE.into());
        }
        let ticket = self.issue(Role::Candidate, now())?;
        let expires = ticket.expires;
        let scan = tls::Scan {
            v: 2,
            relay_url: self.id.relay_url.clone(),
            room: self.id.room.clone(),
            instance_id: self.id.id.clone(),
            route_ticket: ticket.token,
            token: random_hex::<16>()?,
            fingerprint: digest(&self.id.cert),
            expires,
        };
        let data = serde_json::to_vec(&scan).map_err(|_| INVALID)?;
        if data.len() > 1024 {
            return Err("二维码超过 1024 字节，请缩短中继域名".into());
        }
        let image = super::qr_image(&data, expires)?;
        if self.id.candidate.is_some() {
            self.cancel(store)?
        }
        self.discard_scan();
        self.scan = Some(ScanSlot {
            route: ticket.id,
            ticket: Ticket {
                hash: digest(&scan.token),
                expires,
                deadline: Instant::now() + WINDOW,
            },
            pending: None,
        });
        let (tx, rx) = oneshot::channel();
        self.register(After::Qr(tx, image))?;
        Ok((scan, rx))
    }
    fn begin(&mut self, ch: Channel, rid: String, b: tls::Begin) -> Result<()> {
        let s = self
            .scan
            .as_mut()
            .filter(|s| s.pending.is_none())
            .ok_or(INVALID)?;
        let p = self
            .peers
            .get_mut(&ch)
            .filter(|p| p.route == s.route)
            .ok_or(INVALID)?;
        if !tls::hex(&b.nonce, 32)
            || !tls::hex(&b.token, 32)
            || b.name.is_empty()
            || b.name.len() > 64
            || !b
                .name
                .chars()
                .all(|c| c.is_alphanumeric() || " -_.".contains(c))
            || b.instance_id != self.id.id
            || !eq(&digest(&b.token), &s.ticket.hash)
        {
            return Err(INVALID.into());
        }
        let remaining = s
            .ticket
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .ceil() as u64;
        if remaining == 0 || s.ticket.expires <= now() {
            return Err(INVALID.into());
        }
        let request = random_hex::<16>()?;
        let nonce = random_hex::<16>()?;
        let code = p.pipe.code(
            &self.id.id,
            &self.id.room,
            &request,
            &s.ticket.hash,
            &b.nonce,
            &nonce,
        )?;
        p.pipe.send(
            &rid,
            Message::PairPending,
            &tls::Pending {
                request_id: request.clone(),
                nonce,
                remaining,
            },
        )?;
        s.pending = Some(Check {
            request,
            code,
            name: b.name,
            channel: ch,
            rid,
        });
        if let Some(notify) = &self.notify {
            notify()
        }
        Ok(())
    }
    fn decide(
        &mut self,
        store: &Store,
        request: &str,
        code: &str,
        approve: bool,
        tasks: bool,
        accounts: bool,
    ) -> Result<()> {
        self.expire(store, Instant::now(), now())?;
        let s = self.scan.as_ref().ok_or(INVALID)?;
        let p = s
            .pending
            .as_ref()
            .filter(|p| {
                p.request == request
                    && self
                        .peers
                        .get(&p.channel)
                        .is_some_and(|v| v.route == s.route)
            })
            .ok_or(INVALID)?;
        if !approve || !eq(&p.code, code) {
            self.cancel(store)?;
            storage::audit("remote_reject", None, 403);
            return if approve {
                Err("确认码不匹配，请重新扫码".into())
            } else {
                Ok(())
            };
        }
        let (channel, rid) = (p.channel, p.rid.clone());
        let t = now();
        if t >= s.ticket.expires || Instant::now() >= s.ticket.deadline {
            return Err(INVALID.into());
        }
        let activate_by = t + WINDOW.as_secs() as i64;
        let ticket = self.issue(Role::Device, t)?;
        let expires = ticket.expires;
        let mut permissions = vec!["view".to_owned()];
        if tasks {
            permissions.push("tasks".into())
        }
        if accounts {
            permissions.push("accounts".into())
        }
        let grant = tls::Grant {
            request_id: request.into(),
            grant_id: random_hex::<16>()?,
            device_id: random_hex::<16>()?,
            credential: random_hex::<32>()?,
            route_ticket: ticket.token,
            activate_by,
            expires,
        };
        let mut next = self.id.clone();
        next.candidate = Some(Binding {
            grant_id: grant.grant_id.clone(),
            route_id: ticket.id.clone(),
            activate_by,
            device: Device {
                id: grant.device_id.clone(),
                secret_hash: digest(&grant.credential),
                permissions,
                expires,
            },
        });
        let deadline = Instant::now() + WINDOW;
        self.save(store, next)?;
        self.deadline = Some(deadline);
        self.scan = None;
        self.peers.get_mut(&channel).unwrap().route = ticket.id;
        self.register(After::Grant(channel, rid, grant))
    }
    fn proves(b: &Binding, route: &str, p: &tls::Proof) -> bool {
        b.route_id == route
            && !route.is_empty()
            && b.device.expires > now()
            && b.device.id == p.device_id
            && b.grant_id == p.grant_id
            && tls::hex(&p.credential, 64)
            && eq(&digest(&p.credential), &b.device.secret_hash)
    }
    fn activate(
        &mut self,
        store: &Store,
        ch: Channel,
        rid: String,
        proof: tls::Proof,
    ) -> Result<()> {
        let route = &self.peers.get(&ch).ok_or(INVALID)?.route;
        let result = tls::Active {
            device_id: proof.device_id.clone(),
            grant_id: proof.grant_id.clone(),
        };
        if self
            .id
            .active
            .as_ref()
            .is_some_and(|a| Self::proves(a, route, &proof))
        {
            if self.registering.is_some() {
                return Err(WAIT.into());
            }
            self.peers
                .get_mut(&ch)
                .unwrap()
                .pipe
                .send(&rid, Message::Active, &result)?;
            return Ok(());
        }
        if self.registering.is_some()
            || self.deadline.is_none_or(|t| t <= Instant::now())
            || !self
                .id
                .candidate
                .as_ref()
                .is_some_and(|c| c.activate_by > now() && Self::proves(c, route, &proof))
        {
            return Err(INVALID.into());
        }
        let mut next = self.id.clone();
        next.active = next.candidate.take();
        self.save(store, next)?;
        self.deadline = None;
        self.peers.retain(|id, _| *id == ch);
        storage::audit(
            "remote_activate",
            self.id.active.as_ref().map(|b| &b.device),
            200,
        );
        self.register(After::Active(ch, rid, result))
    }
    pub(super) fn grant_tasks(&mut self, store: &Store, device: &str) -> Result<()> {
        if !self.id.enabled || self.id.cert_expires <= now() {
            return Err("远程访问未启用或证书已失效".into());
        }
        let mut next = self.id.clone();
        next.active
            .as_mut()
            .filter(|b| !b.route_id.is_empty())
            .ok_or("原授权已失效，请重新扫码配对")?
            .device
            .grant_tasks(device)?;
        // The signed route and the device credential stay bound to this phone.
        self.save(store, next)?;
        storage::audit(
            "remote_grant_tasks",
            self.id.active.as_ref().map(|b| &b.device),
            200,
        );
        Ok(())
    }

    fn change(
        &mut self,
        store: &Store,
        device: &str,
        scope: Option<&str>,
        unlink: bool,
    ) -> Result<()> {
        let mut next = self.id.clone();
        let old = next
            .active
            .take()
            .filter(|b| b.device.id == device)
            .ok_or(INVALID)?;
        if let Some(scope) = scope {
            if !matches!(scope, "tasks" | "accounts")
                || !old.device.permissions.iter().any(|s| s == scope)
            {
                return Err(INVALID.into());
            }
            let mut reduced = old.clone();
            reduced.device.permissions.retain(|s| s != scope);
            // Retire the signed route, even if the relay persists in forwarding it.
            reduced.route_id.clear();
            next.active = Some(reduced);
        }
        next.candidate = None;
        self.save(store, next)?;
        self.peers.clear();
        self.deadline = None;
        self.scan = None;
        self.out.retain(|bytes| bytes[1] != Kind::Data as u8);
        storage::audit(
            if unlink {
                "remote_unlink"
            } else if scope.is_some() {
                "remote_downgrade"
            } else {
                "remote_revoke"
            },
            Some(&old.device),
            200,
        );
        if self.connected {
            self.register(After::Ready)?
        }
        Ok(())
    }
    fn identity(
        &mut self,
        store: &Store,
        ch: Channel,
        r: crate::mobile_protocol::transport::Request,
        body: &[u8],
    ) -> Result<()> {
        let peer = self.peers.get_mut(&ch).ok_or(INVALID)?;
        let b = self
            .id
            .active
            .as_ref()
            .filter(|a| {
                a.route_id == peer.route && !a.route_id.is_empty() && a.device.expires > now()
            })
            .ok_or(INVALID)?;
        if self.acknowledged_device.as_deref() != Some(&peer.route) {
            return Err(WAIT.into());
        }
        let response = |status| {
            move |c: crate::mobile_protocol::transport::Control| {
                Message::Res(Response {
                    seq: c.seq,
                    v: c.v,
                    rid: c.rid,
                    status,
                    etag: None,
                    retry_after: (status == 429).then_some(60),
                })
            }
        };
        let limited = if r.op == Op::Workspace { self.rates.3 > 600 } else { self.rates.1 > 90 };
        if limited {
            peer.pipe.send_bytes(&r.rid, response(429), &[])?;
            return Ok(());
        }
        if r.protocol_major != Some(PROTOCOL_MAJOR) {
            peer.pipe.send_bytes(&r.rid, response(426), &[])?;
            return Ok(());
        }
        if matches!(r.op, Op::Token | Op::Meta | Op::Unlink) {
            if body.len() > 2048 {
                peer.pipe.send_bytes(&r.rid, response(413), &[])?;
                return Ok(());
            }
            // Earlier v2 clients encoded the unit value on meta and unlink.
            let data = if body == b"null" { &[][..] } else { body };
            if server::request_for(&r, data).is_err() {
                peer.pipe.send_bytes(&r.rid, response(400), &[])?;
                return Ok(());
            }
        }
        if !b.device.permissions.iter().any(|s| s == "view") {
            peer.pipe.send_bytes(&r.rid, response(403), &[])?;
            return Ok(());
        }
        if r.op == Op::Token {
            if !Self::proves(b, &peer.route, &parse(body)?) {
                peer.pipe.send(&r.rid, response(401), &())?;
                return Ok(());
            }
            let token = random_hex::<32>()?;
            peer.access = Some(Access {
                hash: digest(&token),
                device: b.device.id.clone(),
                deadline: Instant::now() + Duration::from_secs(ACCESS_SECONDS),
                expires: now() + ACCESS_SECONDS as i64,
            });
            peer.pipe.send(
                &r.rid,
                response(200),
                &json!({"access_token":token,"expires_in":ACCESS_SECONDS}),
            )?;
        } else if !peer.access.as_ref().is_some_and(|a| {
            a.device == b.device.id
                && a.deadline > Instant::now()
                && a.expires > now()
                && r.headers
                    .authorization
                    .strip_prefix("Bearer ")
                    .is_some_and(|s| tls::hex(s, 64) && eq(&a.hash, &digest(s)))
        }) {
            peer.pipe.send(&r.rid, response(401), &())?;
        } else if r.op == Op::Meta {
            peer.pipe.send(
                &r.rid,
                response(200),
                &DesktopMeta {
                    alerts: if b.device.permissions.iter().any(|p| p == "view") {
                        tasks::phone_alerts(&self.task_source)
                    } else { None },
                    desktop_version: env!("CARGO_PKG_VERSION").into(),
                    protocol_major: PROTOCOL_MAJOR,
                    instance_id: self.id.id.clone(),
                    receipt_scope: Some(digest(&b.device.id)),
                    permissions: b.device.permissions.clone(),
                    features: vec!["tasks".into(), "task_control".into(), "accounts".into()],
                },
            )?;
        } else if r.op != Op::Unlink {
            if self.business.is_some() {
                return Err(INVALID.into());
            }
            self.business = Some(Business {
                session: Session {
                    ch,
                    hash: peer.access.as_ref().ok_or(INVALID)?.hash.clone(),
                    grant: b.device.clone(),
                },
                request: r,
                body: body.to_vec(),
            });
        } else {
            let device = b.device.id.clone();
            let mut unlinked = self.peers.remove(&ch).unwrap();
            self.change(store, &device, None, true)?;
            unlinked.pipe.send_bytes(&r.rid, response(204), &[])?;
            self.unlink_reply = Some(ch);
            self.out
                .insert(0, frame(Kind::Data, ch, &unlinked.pipe.drain()?)?);
        }
        Ok(())
    }
    fn data(&mut self, store: &Store, ch: Channel, bytes: &[u8]) -> Result<()> {
        let p = self.peers.get_mut(&ch).ok_or(INVALID)?;
        p.pipe.feed(bytes)?;
        if let Some((m, body)) = p.pipe.read()? {
            if p.pipe.read()?.is_some() {
                return Err(INVALID.into());
            }
            if self.rates.0.elapsed() >= Duration::from_secs(60) {
                self.rates = (Instant::now(), 0, 0, 0)
            }
            if matches!(&m, Message::Req(r) if r.op == Op::Workspace) {
                self.rates.3 = self.rates.3.saturating_add(1);
            } else {
                self.rates.1 = self.rates.1.saturating_add(1);
            }
            if self.rates.1 > 90 && !matches!(m, Message::Req(_)) {
                return Err(INVALID.into());
            }
            match m {
                Message::PairBegin(c) => {
                    self.rates.2 += 1;
                    if self.rates.2 > 6 {
                        return Err(INVALID.into());
                    }
                    self.begin(ch, c.rid, parse(&body)?)?
                }
                Message::Activate(c) => self.activate(store, ch, c.rid, parse(&body)?)?,
                Message::Req(r) => self.identity(store, ch, r, &body)?,
                _ => return Err(INVALID.into()),
            }
        }
        if self.peers.contains_key(&ch) {
            self.flush(ch)?
        }
        Ok(())
    }
    fn lost(&mut self, ch: Channel) -> Result<()> {
        self.peers.remove(&ch);
        // A relay can reuse a channel number. A queued reply belongs only to
        // the TLS session that initiated it, even while the route ACK is lost.
        if let Some(reg) = &mut self.registering {
            if matches!(&reg.after,After::Grant(id,..)|After::Active(id,..) if *id==ch) {
                reg.after = After::Ready;
            }
        }
        if self
            .scan
            .as_ref()
            .and_then(|s| s.pending.as_ref())
            .is_some_and(|p| p.channel == ch)
        {
            self.discard_scan();
            self.register(After::Ready)?;
        }
        Ok(())
    }
    fn receive(&mut self, store: &Store, bytes: &[u8]) -> Result<()> {
        self.expire(store, Instant::now(), now())?;
        let f = Outer::decode(bytes).map_err(|_| INVALID)?;
        let ch = f.channel_id;
        match f.kind {
            Kind::Ready if ch == SLOTS => self.ack(f.payload),
            Kind::Open => {
                let o: Open = parse(f.payload)?;
                let s = self.routes();
                if ch == SLOTS
                    || o.generation != self.id.generation
                    || self.peers.contains_key(&ch)
                    || self.peers.values().any(|p| p.route == o.route_id)
                    || ![s.candidate, s.activating, s.device]
                        .into_iter()
                        .flatten()
                        .any(|r| r.route_id == o.route_id && r.expires == o.expires)
                {
                    self.out.push(frame(Kind::Close, ch, b"{}")?);
                    self.lost(ch)?;
                    return Ok(());
                }
                self.peers.insert(
                    ch,
                    Peer {
                        route: o.route_id,
                        pipe: tls::Pipe::server(&self.id.cert, &self.id.key)?,
                        access: None,
                    },
                );
                Ok(())
            }
            Kind::Close => self.lost(ch),
            Kind::Data => {
                if self.data(store, ch, f.payload).is_err() {
                    self.lost(ch)?;
                    self.out.push(frame(Kind::Close, ch, b"{}")?);
                }
                Ok(())
            }
            _ => Err(INVALID.into()),
        }
    }
}

impl Desk {
    // A queued identity reply may have waited for the relay's frame budget.
    // The empty unlink acknowledgment is the only reply to a removed peer.
    fn can_send(&self, frame: &[u8], unlink: Option<Channel>) -> bool {
        if !self.connected || !self.id.enabled || self.id.cert_expires <= now() {
            return false;
        }
        if frame[1] != Kind::Data as u8 {
            return true;
        }
        let ch: Channel = frame[2..18].try_into().unwrap();
        if unlink == Some(ch) {
            return true;
        }
        let Some(peer) = self.peers.get(&ch) else {
            return false;
        };
        peer.access.as_ref().is_none_or(|a| {
            self.id.active.as_ref().is_some_and(|b| {
                b.device.id == a.device
                    && b.device.expires > now()
                    && b.route_id == peer.route
                    && !peer.route.is_empty()
            })
        })
    }
    fn disconnect(&mut self) {
        self.business = None;
        self.unlink_reply = None;
        self.connected = false;
        self.acknowledged_device = None;
        self.out.clear();
        self.scan = None;
        self.registering = None;
        self.peers.clear();
        self.notify = None;
    }
    pub fn status(&self) -> Value {
        let check = self.scan.as_ref().and_then(|s| s.pending.as_ref());
        json!({"enabled":self.id.enabled,"online":self.connected&&self.revision>0&&self.registering.is_none(),
            "relay_url":self.id.relay_url,"instance":&self.id.id,"room":self.id.room,
            "public_key":self.signer().map(|s|s.public_key()).ok(),"renew":self.id.cert_expires-now()<=30*86400,
            "ticket":self.scan.as_ref().map(|s|s.ticket.expires),
            "pending":check.map(|p|json!({"id":p.request,"name":p.name,"code":p.code})),
            "activating":self.id.candidate.is_some(),
            "device":self.id.active.as_ref().map(|b|json!({"id":b.device.id,"expires":b.device.expires,
                "permissions":b.device.permissions,"retired":b.route_id.is_empty()}))})
    }
}

impl Hub {
    fn prepare_remote(&mut self) -> Result<(relay::Ticket, u64)> {
        let store = self.storage.as_ref().map_err(Clone::clone)?;
        if self.active.is_some() || self.id.as_ref().is_some_and(|i| i.enabled) {
            return Err("请先关闭局域网访问".into());
        }
        let desk = self.remote.as_mut().ok_or("请先配置中继地址")?;
        desk.task_source = self.task_source.clone();
        if desk.connected {
            return Err("远程已启用".into());
        }
        desk.expire(store, Instant::now(), now())?;
        let new_service = !desk.id.enabled || self.epoch == ServiceEpoch::default();
        let mut next = desk.id.clone();
        next.generation = next.generation.checked_add(1).ok_or(INVALID)?;
        next.enabled = true;
        desk.save(store, next)?;
        let generation = desk.id.generation;
        let ticket = desk.issue(Role::Desktop, now())?;
        desk.connected = true;
        desk.revision = 0;
        self.warning = None;
        // Redial changes the WSS generation only. Already accepted jobs are
        // invalidated by disabling the service, not by a transport failure.
        if new_service {
            self.epoch.0 += 1;
        }
        Ok((ticket, generation))
    }

    pub(super) fn remote_start(&mut self, service: MobileAccess) -> Result<()> {
        let desk = self.remote.as_ref().ok_or("请先配置中继地址")?;
        let endpoint = relay::Endpoint::new(&desk.id.relay_url, &desk.id.host, relay::Proxy::System)
            .map_err(|_| "中继地址无效")?;
        let attempt = self.prepare_remote()?;
        tauri::async_runtime::spawn(maintain_remote(service, self.epoch, endpoint, attempt));
        Ok(())
    }
    pub(super) fn remote_command(&mut self, command: Manage) -> Result<()> {
        let store = self.storage.as_ref().map_err(Clone::clone)?;
        if let Manage::RemoteConfigure { url } = command {
            if self.active.is_some() || self.remote.as_ref().is_some_and(|d| d.id.enabled) {
                return Err("请先关闭手机访问".into());
            }
            if self.id.as_ref().is_some_and(|id| id.enabled) {
                return Err("请先在局域网兼容模式中保存关闭状态".into());
            }
            let host = hyper::Uri::try_from(&url)
                .ok()
                .and_then(|u| u.host().map(str::to_owned))
                .ok_or("中继地址无效")?;
            relay::Endpoint::new(&url, &host, relay::Proxy::System)
                .map_err(|_| "请填写有效的 wss 中继地址")?;
            if self
                .remote
                .as_ref()
                .is_some_and(|d| d.id.relay_url == url && d.id.cert_expires - now() > 30 * 86400)
            {
                return Ok(());
            }
            let mut id = RemoteId::new(url, host)?;
            if let Some(d) = &self.remote {
                if d.id.active.is_some() {
                    return Err("更换身份前请先撤销设备".into());
                }
                if d.id.relay_url == id.relay_url {
                    id.generation = d.id.generation;
                    id.room = d.id.room.clone();
                    id.signing = d.id.signing.clone();
                }
            }
            store.save_remote(&id)?;
            self.remote = Some(Desk::new(id));
            self.warning = None;
            return Ok(());
        }
        let d = self.remote.as_mut().ok_or(OFFLINE)?;
        match command {
            Manage::RemoteDisable => {
                if !d.id.enabled {
                    return Ok(());
                }
                if self.active.is_some() {
                    return Err("局域网正在运行".into());
                }
                d.disconnect();
                self.epoch.0 += 1;
                let mut next = d.id.clone();
                next.enabled = false;
                next.candidate = None;
                next.active = None;
                if let Err(e) = d.save(store, next) {
                    self.warning =
                        Some("本次远程连接已断开，未能保存关闭状态，重启前请重试".into());
                    return Err(e);
                }
                d.deadline = None;
                self.warning = None;
                storage::audit("remote_disable", None, 200);
            }
            Manage::RemoteDecide {
                request,
                code,
                approve,
                tasks,
                accounts,
            } => d.decide(store, &request, &code, approve, tasks, accounts)?,
            Manage::RemoteChange { device, scope } => {
                d.change(store, &device, scope.as_deref(), false)?
            }
            Manage::RemoteCancel => d.cancel(store)?,
            _ => return Err(INVALID.into()),
        }
        Ok(())
    }
    pub(super) fn remote_qr(
        &mut self,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<oneshot::Receiver<Value>> {
        let desk = self.remote.as_mut().ok_or(OFFLINE)?;
        desk.notify = Some(notify);
        Ok(desk.scan(self.storage.as_ref().map_err(Clone::clone)?)?.1)
    }
}

// A manual redial supersedes a sleeping retry by advancing the generation.
// Disabling the service changes the epoch even if saving the change fails.
async fn maintain_remote(
    service: MobileAccess,
    epoch: ServiceEpoch,
    endpoint: relay::Endpoint,
    (mut ticket, mut generation): (relay::Ticket, u64),
) {
    let mut delay = 1;
    loop {
        let result = match relay::ProbeDesktop::connect(&endpoint, &ticket).await {
            Ok(ws) => drive(&service, epoch, generation, ws.socket).await,
            Err(e) => Err(format!(
                "中继连接失败（{:?}，{} ms）",
                e.stage,
                e.elapsed.as_millis()
            )),
        };
        let Err(error) = result else { return };
        {
            let Ok(mut h) = service.0.lock() else { return };
            if h.epoch != epoch {
                return;
            }
            let Some(d) = h.remote.as_mut().filter(|d| d.id.generation == generation) else {
                return;
            };
            if d.revision > 0 && d.registering.is_none() {
                delay = 1;
            }
            d.disconnect();
            h.warning = Some(error);
            storage::audit("remote_disconnected", None, 503);
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(30);
        let Ok(mut h) = service.0.lock() else { return };
        if h.epoch != epoch || !h.remote.as_ref().is_some_and(|d| {
            d.id.enabled && d.id.generation == generation && !d.connected
        }) {
            return;
        }
        match h.prepare_remote() {
            Ok(next) => (ticket, generation) = next,
            Err(error) => {
                h.warning = Some(error);
                return;
            }
        }
    }
}

// A single writer serializes control ACKs and TLS records. Never hold the Hub
// lock over network I/O or while waiting for human approval.
pub(super) async fn drive(
    service: &MobileAccess,
    epoch: ServiceEpoch,
    generation: u64,
    mut socket: relay::Socket,
) -> Result<()> {
    let mut first = true;
    let mut ping = tokio::time::interval(Duration::from_secs(25));
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut missed = 0;
    let mut incoming: Option<axum::body::Bytes> = None;
    let mut sent = std::collections::VecDeque::new();
    loop {
        let (mut batch, call, unlink) = {
            let mut hub = service.0.lock().map_err(|_| OFFLINE)?;
            if hub.epoch != epoch {
                return Ok(());
            }
            let Hub {
                remote, storage, ..
            } = &mut *hub;
            let desk = remote
                .as_mut()
                .filter(|d| d.id.generation == generation && d.connected)
                .ok_or(OFFLINE)?;
            let store = storage.as_ref().map_err(Clone::clone)?;
            if first {
                desk.register(After::Ready)?;
                first = false
            }
            desk.tick(store, Instant::now(), now())?;
            if let Some(bytes) = incoming.take() {
                desk.receive(store, &bytes)?
            }
            (
                std::mem::take(&mut desk.out),
                desk.business.take(),
                desk.unlink_reply.take(),
            )
        };
        let mut protected = None;
        if let Some(call) = call {
            protected = Some((batch.len(), call.session.clone()));
            batch.extend(call.run(service, epoch).await?);
        }
        for (index, bytes) in batch.into_iter().enumerate() {
            // One maximum-size page spans more than the Room's 32 frames/s.
            if sent.len() == 32 {
                let oldest: tokio::time::Instant = sent.pop_front().unwrap();
                tokio::time::sleep_until(oldest + Duration::from_secs(1)).await;
            }
            {
                let hub = service.0.lock().map_err(|_| OFFLINE)?;
                if hub.epoch != epoch {
                    return Ok(());
                }
                if !hub
                    .remote
                    .as_ref()
                    .is_some_and(|d| d.can_send(&bytes, unlink))
                {
                    continue;
                }
                if protected.as_ref().is_some_and(|(start, session)| {
                    index >= *start && session.device(&hub).is_none()
                }) {
                    break;
                }
            }
            sent.push_back(tokio::time::Instant::now());
            tokio::time::timeout(
                Duration::from_secs(8),
                socket.send(Ws::Binary(bytes.into())),
            )
            .await
            .map_err(|_| OFFLINE)?
            .map_err(|_| OFFLINE)?;
        }
        tokio::select! {
            _=tick.tick()=>{},
            _=ping.tick()=>{
                if missed>=2{return Err(OFFLINE.into())}
                missed+=1;
                tokio::time::timeout(Duration::from_secs(8),socket.send(Ws::Ping(Default::default()))).await.map_err(|_|OFFLINE)?.map_err(|_|OFFLINE)?;
            }
            packet=socket.next()=>match packet{
                Some(Ok(Ws::Binary(bytes)))=>incoming=Some(bytes),
                Some(Ok(Ws::Pong(_)))=>missed=0,
                Some(Ok(Ws::Ping(_)))=>{},
                _=>return Err(OFFLINE.into())
            }
        }
    }
}

#[cfg(test)]
impl Desk {
    pub(super) fn test_start(&mut self, store: &Store) -> (tls::Scan, oneshot::Receiver<Value>) {
        self.scan(store).unwrap()
    }
    pub(super) fn test_connected(&mut self) {
        self.connected = true
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
pub(super) mod tests;
