//! Remote pairing runs under the same task-writer / Hub lock as LAN. Only
//! authenticated business calls leave the lock to enter the shared router.
use super::*;
use crate::{
    mobile_protocol::{
        transport::{Kind, Message, Op, Outer, Response, MAX_DATA},
        ClientHello, PROTOCOL_MINOR,
    },
    remote_tls as tls,
};
use futures_util::{SinkExt, StreamExt};
use relay::{Role, Signer};
use std::collections::{HashMap, HashSet, VecDeque};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<Vec<Route<'a>>>,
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
        let b = desk.id.devices.iter().find(|b| {
            !b.route_id.is_empty() && b.route_id == peer.route && b.device.id == a.device
        })?;
        // Granting tasks cannot authorize an already received write.
        (desk.connected
            && desk.id.enabled
            && desk.id.cert_expires > now()
            && desk.acknowledged_devices.contains(&peer.route)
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
    async fn append_reply(
        self,
        service: &MobileAccess,
        epoch: ServiceEpoch,
        generation: u64,
        batch: &mut Vec<Vec<u8>>,
    ) -> Result<Option<(usize, usize, Session)>> {
        match self.run(service, epoch).await {
            Ok(frames) if frames.is_empty() => Ok(None),
            Ok(frames) => {
                let start = batch.len();
                batch.extend(frames);
                Ok(Some((start, batch.len(), self.session)))
            }
            Err(_) => {
                // A broken TLS writer belongs to this peer only. Never close a
                // replacement channel on a later desktop connection.
                let mut hub = service.0.lock().map_err(|_| OFFLINE)?;
                if hub.epoch == epoch && self.session.device(&hub).is_some() {
                    if let Some(desk) = hub.remote.as_mut().filter(|d| d.id.generation == generation) {
                        let ch = self.session.ch;
                        desk.lost(ch)?;
                        batch.push(frame(Kind::Close, ch, b"{}")?);
                    }
                }
                Ok(None)
            }
        }
    }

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
    business: VecDeque<Business>,
    unlink_replies: HashSet<Channel>,
    connected: bool,
    revision: u64,
    // A disconnected peer can remove a queued ACTIVE response. Each newly
    // committed route still needs its own ACK before any token may be issued.
    acknowledged_devices: HashSet<String>,
    acknowledged_activating: Option<String>,
    deferred_routes: usize,
    registering: Option<Registration>,
    scan: Option<ScanSlot>,
    deadline: Option<Instant>,
    peers: HashMap<Channel, Peer>,
    out: Vec<Vec<u8>>,
    pair_rates: (Instant, u32),
    route_rates: HashMap<String, (Instant, u32, u32)>,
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
    pub fn new(mut id: RemoteId) -> Self {
        id.normalize(now());
        let deadline = id.candidate.as_ref().map(|c| {
            let remaining = (c.activate_by - now()).clamp(0, WINDOW.as_secs() as i64);
            Instant::now() + Duration::from_secs(remaining as u64)
        });
        Self {
            id,
            task_source: std::sync::Weak::new(),
            app: server::routes(),
            business: VecDeque::new(),
            unlink_replies: HashSet::new(),
            connected: false,
            revision: 0,
            acknowledged_devices: HashSet::new(),
            acknowledged_activating: None,
            deferred_routes: 0,
            registering: None,
            scan: None,
            deadline,
            peers: HashMap::new(),
            out: vec![],
            pair_rates: (Instant::now(), 0),
            route_rates: HashMap::new(),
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
    fn deferred_count(&self, wall: i64) -> usize {
        let devices = self
            .id
            .devices
            .iter()
            .filter(|b| !b.route_id.is_empty() && !b.lifetime_fits(wall))
            .count();
        let activating = self.id.candidate.as_ref().is_some_and(|b| {
            !b.lifetime_fits(wall) || !storage::pair_window_fits(b.activate_by, wall)
        });
        let scan = self
            .scan
            .as_ref()
            .is_some_and(|s| !storage::pair_window_fits(s.ticket.expires, wall));
        devices + usize::from(activating) + usize::from(scan)
    }
    pub(super) fn clock_warning(&self) -> Option<&'static str> {
        (self.id.enabled && self.deferred_count(now()) > 0)
            .then_some("部分远程路由的有效期超出中继限制，请校准电脑时间，原配对已保留")
    }
    fn routes(&self) -> Snapshot<'_> {
        self.routes_at(now())
    }
    fn routes_at(&self, wall: i64) -> Snapshot<'_> {
        let mut seen = HashSet::new();
        let mut ids = HashSet::new();
        let active: Vec<Route<'_>> = self
            .id
            .devices
            .iter()
            .filter(|b| {
                b.valid_route(wall)
                    && !ids.contains(&b.device.id)
                    && seen.insert(&b.route_id)
                    && ids.insert(&b.device.id)
            })
            .take(MAX_DEVICES)
            .map(|b| Route {
                route_id: &b.route_id,
                expires: b.device.expires,
                until: None,
            })
            .collect();
        // Keep the single-slot `device` wire shape when 0-1 phones are bound
        // so rolling upgrades remain compatible with single-slot relays.
        let (device, devices) = match active.len() {
            0 => (None, None),
            1 => (active.into_iter().next(), None),
            _ => (None, Some(active)),
        };
        Snapshot {
            generation: self.id.generation,
            revision: self.revision,
            candidate: self.scan.as_ref().filter(|s| {
                !seen.contains(&s.route) && storage::pair_window_fits(s.ticket.expires, wall)
            }).map(|s| Route {
                route_id: &s.route,
                expires: s.ticket.expires,
                until: None,
            }),
            activating: self.id.candidate.as_ref().filter(|b| {
                self.scan.is_none() && b.valid_candidate(wall)
                    && !seen.contains(&b.route_id) && !ids.contains(&b.device.id)
            }).map(|b| Route {
                route_id: &b.route_id,
                expires: b.device.expires,
                until: Some(b.activate_by),
            }),
            device,
            devices,
        }
    }
    fn register(&mut self, after: After) -> Result<()> {
        if !self.connected {
            return Err(OFFLINE.into());
        }
        self.revision += 1;
        let wall = now();
        self.deferred_routes = self.deferred_count(wall);
        let bytes = serde_json::to_vec(&self.routes_at(wall)).map_err(|_| INVALID)?;
        self.out.push(frame(Kind::Register, SLOTS, &bytes)?);
        self.registering = Some(Registration {
            bytes,
            after,
            sent: Instant::now(),
            attempts: 1,
        });
        Ok(())
    }
    // A newer snapshot supersedes the bytes, not another phone's pending reply.
    // scan() and activate() serialize the pairing stages, so only one can wait.
    fn refresh_routes(&mut self) -> Result<()> {
        if !self.connected {
            return Ok(());
        }
        let after = match self.registering.take().map(|r| r.after) {
            Some(after @ After::Qr(..)) if self.scan.is_some() => after,
            Some(After::Grant(ch, rid, grant)) if self.peers.contains_key(&ch) => {
                After::Grant(ch, rid, grant)
            }
            Some(After::Active(ch, rid, active)) if self.peers.contains_key(&ch) => {
                After::Active(ch, rid, active)
            }
            _ => After::Ready,
        };
        self.register(after)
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
        let routes = self.routes();
        // The clock can change between REGISTER and READY. Never grant access
        // to a route omitted from the acknowledged bytes.
        if serde_json::to_vec(&routes).map_err(|_| INVALID)? != b {
            return self.refresh_routes();
        }
        let scan_registered = routes.candidate.is_some();
        let activating = routes.activating.map(|r| r.route_id.to_owned());
        self.acknowledged_devices = routes
            .device
            .into_iter()
            .chain(routes.devices.into_iter().flatten())
            .map(|r| r.route_id.to_owned())
            .collect();
        self.acknowledged_activating = activating;
        if self.revision == 1 {
            storage::audit("remote_ready", None, 200);
        }
        match self.registering.take().unwrap().after {
            After::Ready => {}
            After::Qr(reply, image) => {
                if !scan_registered {
                    self.discard_scan();
                } else if reply.send(image).is_err() {
                    self.scan = None;
                    self.register(After::Ready)?
                }
            }
            After::Grant(ch, rid, g) => {
                if let Some(p) = self.peers.get_mut(&ch).filter(|p| {
                    self.acknowledged_activating.as_ref() == Some(&p.route)
                }) {
                    p.pipe.send(&rid, Message::PairGrant, &g)?;
                    self.flush(ch)?;
                }
            }
            After::Active(ch, rid, a) => {
                if let Some(p) = self.peers.get_mut(&ch)
                    .filter(|p| self.acknowledged_devices.contains(&p.route))
                {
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
            self.route_rates.remove(&s.route);
            self.peers.retain(|_, p| p.route != s.route)
        }
    }
    fn cancel(&mut self, store: &Store) -> Result<()> {
        if let Some(c) = self.id.candidate.clone() {
            let mut next = self.id.clone();
            next.candidate = None;
            self.save(store, next)?;
            self.deadline = None;
            self.route_rates.remove(&c.route_id);
            self.peers.retain(|_, p| p.route != c.route_id);
        }
        self.discard_scan();
        self.refresh_routes()
    }
    fn expire(&mut self, store: &Store, t: Instant, wall: i64) -> Result<()> {
        self.route_rates.retain(|_, (start, _, _)| {
            t.saturating_duration_since(*start) < Duration::from_secs(60)
        });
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
        if self.id.devices.iter().any(|a| a.device.expires <= wall) {
            let mut next = self.id.clone();
            let mut expired_routes = HashSet::new();
            let mut expired_ids = HashSet::new();
            next.devices.retain(|a| {
                if a.device.expires <= wall {
                    if !a.route_id.is_empty() {
                        expired_routes.insert(a.route_id.clone());
                    }
                    expired_ids.insert(a.device.id.clone());
                    false
                } else {
                    true
                }
            });
            self.save(store, next)?;
            for route in &expired_routes {
                self.acknowledged_devices.remove(route);
                self.route_rates.remove(route);
            }
            self.peers.retain(|_, p| {
                !expired_routes.contains(&p.route)
                    && p.access
                        .as_ref()
                        .is_none_or(|a| !expired_ids.contains(&a.device))
            });
            self.refresh_routes()?;
        }
        Ok(())
    }
    fn tick(&mut self, store: &Store, t: Instant, wall: i64) -> Result<()> {
        self.expire(store, t, wall)?;
        // Refresh before retrying any old bytes, including after clock correction.
        if self.deferred_routes != self.deferred_count(wall) {
            self.out.retain(|bytes| bytes[1] != Kind::Register as u8);
            self.refresh_routes()?;
        }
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
    fn check_capacity(&mut self, store: &Store) -> Result<()> {
        // Retired bindings remain visible and occupy a slot until revoked or expired.
        if self.id.devices.len() >= MAX_DEVICES {
            if self.scan.is_some() || self.id.candidate.is_some() {
                self.cancel(store)?;
            }
            return Err(format!(
                "已达最多 {MAX_DEVICES} 台设备上限，请先撤销不再使用的设备"
            ));
        }
        Ok(())
    }
    fn scan(&mut self, store: &Store) -> Result<(tls::Scan, oneshot::Receiver<Value>)> {
        self.expire(store, Instant::now(), now())?;
        if !self.connected || self.revision == 0 || self.registering.is_some() {
            return Err(OFFLINE.into());
        }
        self.check_capacity(store)?;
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
        let (channel, rid, name) = (p.channel, p.rid.clone(), p.name.clone());
        let t = now();
        if t >= s.ticket.expires || Instant::now() >= s.ticket.deadline {
            return Err(INVALID.into());
        }
        self.check_capacity(store)?;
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
                name,
                secret_hash: digest(&grant.credential),
                permissions,
                expires,
            },
        });
        let deadline = Instant::now() + WINDOW;
        self.save(store, next)?;
        self.deadline = Some(deadline);
        if let Some(scan) = self.scan.take() {
            self.route_rates.remove(&scan.route);
        }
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
            .devices
            .iter()
            .any(|a| Self::proves(a, route, &proof))
        {
            if !self.acknowledged_devices.contains(route) {
                return Err(WAIT.into());
            }
            self.peers
                .get_mut(&ch)
                .unwrap()
                .pipe
                .send(&rid, Message::Active, &result)?;
            return Ok(());
        }
        // An unrelated revocation can have a newer snapshot in flight even
        // after this phone received its grant. Supersede it with the promotion.
        if self.acknowledged_activating.as_ref() != Some(route)
            || self.deadline.is_none_or(|t| t <= Instant::now())
            || !self
                .id
                .candidate
                .as_ref()
                .is_some_and(|c| c.valid_candidate(now()) && Self::proves(c, route, &proof))
        {
            return Err(INVALID.into());
        }
        self.check_capacity(store)?;
        let mut next = self.id.clone();
        let activated = next.candidate.take().unwrap();
        let audited = activated.device.clone();
        next.devices.push(activated);
        self.save(store, next)?;
        self.deadline = None;
        let active_routes: HashSet<&str> = self
            .id
            .devices
            .iter()
            .filter(|b| !b.route_id.is_empty())
            .map(|b| b.route_id.as_str())
            .collect();
        self.peers
            .retain(|id, p| *id == ch || active_routes.contains(p.route.as_str()));
        storage::audit("remote_activate", Some(&audited), 200);
        self.register(After::Active(ch, rid, result))
    }
    pub(super) fn grant_tasks(&mut self, store: &Store, device: &str) -> Result<()> {
        if !self.id.enabled || self.id.cert_expires <= now() {
            return Err("远程访问未启用或证书已失效".into());
        }
        let mut next = self.id.clone();
        let target = next
            .devices
            .iter_mut()
            .find(|b| b.device.id == device && !b.route_id.is_empty())
            .ok_or("原授权已失效，请重新扫码配对")?;
        target.device.grant_tasks(device)?;
        let audited = target.device.clone();
        // The signed route and the device credential stay bound to this phone.
        self.save(store, next)?;
        storage::audit("remote_grant_tasks", Some(&audited), 200);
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
        let index = next
            .devices
            .iter()
            .position(|b| b.device.id == device)
            .ok_or(INVALID)?;
        let old = next.devices[index].clone();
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
            next.devices[index] = reduced;
        } else {
            next.devices.remove(index);
        }
        self.save(store, next)?;
        if !old.route_id.is_empty() {
            self.acknowledged_devices.remove(&old.route_id);
            self.route_rates.remove(&old.route_id);
        }
        let mut removed = HashSet::new();
        self.peers.retain(|ch, p| {
            let matches_old = (!old.route_id.is_empty() && p.route == old.route_id)
                || p.access.as_ref().is_some_and(|a| a.device == old.device.id);
            if matches_old {
                removed.insert(*ch);
                false
            } else {
                true
            }
        });
        self.business.retain(|b| !removed.contains(&b.session.ch));
        self.out.retain(|bytes| {
            if bytes[1] != Kind::Data as u8 {
                return true;
            }
            let ch: Channel = bytes[2..18].try_into().unwrap();
            !removed.contains(&ch)
        });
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
        self.refresh_routes()
    }
    fn identity(
        &mut self,
        store: &Store,
        ch: Channel,
        r: crate::mobile_protocol::transport::Request,
        body: &[u8],
    ) -> Result<()> {
        let route = self.peers.get(&ch).ok_or(INVALID)?.route.clone();
        let b = self
            .id
            .devices
            .iter()
            .find(|a| a.route_id == route && !a.route_id.is_empty() && a.device.expires > now())
            .cloned()
            .ok_or(INVALID)?;
        if !self.acknowledged_devices.contains(&route) {
            return Err(WAIT.into());
        }
        let rates = self
            .route_rates
            .get(&route)
            .map(|(_, reqs, ws)| (*reqs, *ws))
            .unwrap_or((0, 0));
        let peer = self.peers.get_mut(&ch).ok_or(INVALID)?;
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
        let limited = if r.op == Op::Workspace { rates.1 > 600 } else { rates.0 > 90 };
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
            // META's optional hello belongs to the authenticated relay handshake,
            // never to the HTTP GET. Validate all REQ fields through the same router.
            let data = if r.op == Op::Meta || body == b"null" {
                &[][..]
            } else {
                body
            };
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
            if !Self::proves(&b, &peer.route, &parse(body)?) {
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
                &json!({
                    "access_token": token,
                    "expires_in": ACCESS_SECONDS,
                    "protocol_minor": PROTOCOL_MINOR
                }),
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
            // The v1.0 mobile client sent JSON null or an empty body.
            let hello = if body.is_empty() || body == b"null" {
                None
            } else {
                let Ok(hello) = parse::<ClientHello>(body) else {
                    peer.pipe.send_bytes(&r.rid, response(400), &[])?;
                    return Ok(());
                };
                Some(hello)
            };
            let meta = DesktopMeta {
                alerts: None, alert_titles: Default::default(), alert_bodies: Default::default(), alert_targets: Default::default(),
                desktop_version: env!("CARGO_PKG_VERSION").into(),
                protocol_major: PROTOCOL_MAJOR,
                protocol_minor: 0,
                instance_id: self.id.id.clone(),
                receipt_scope: Some(digest(&b.device.id)),
                permissions: b.device.permissions.clone(),
                features: vec![],
            };
            match meta.negotiate(hello.as_ref()) {
                Ok(meta) => peer.pipe.send(&r.rid, response(200), &tasks::with_alerts(meta, &self.task_source))?,
                Err(status) => peer.pipe.send_bytes(&r.rid, response(status), &[])?,
            }
        } else if r.op != Op::Unlink {
            if self.business.iter().any(|item| item.session.ch == ch) {
                return Err(INVALID.into());
            }
            self.business.push_back(Business {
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
            self.unlink_replies.insert(ch);
            self.out
                .insert(0, frame(Kind::Data, ch, &unlinked.pipe.drain()?)?);
        }
        Ok(())
    }
    fn data(&mut self, store: &Store, ch: Channel, bytes: &[u8]) -> Result<()> {
        let (route, parsed) = {
            let p = self.peers.get_mut(&ch).ok_or(INVALID)?;
            p.pipe.feed(bytes)?;
            let parsed = p.pipe.read()?;
            if parsed.is_some() && p.pipe.read()?.is_some() {
                return Err(INVALID.into());
            }
            (p.route.clone(), parsed)
        };
        if let Some((m, body)) = parsed {
            let entry = self
                .route_rates
                .entry(route)
                .or_insert_with(|| (Instant::now(), 0, 0));
            if entry.0.elapsed() >= Duration::from_secs(60) {
                *entry = (Instant::now(), 0, 0);
            }
            if matches!(&m, Message::Req(r) if r.op == Op::Workspace) {
                entry.2 = entry.2.saturating_add(1);
            } else {
                entry.1 = entry.1.saturating_add(1);
            }
            if entry.1 > 90 && !matches!(m, Message::Req(_)) {
                return Err(INVALID.into());
            }
            match m {
                Message::PairBegin(c) => {
                    if self.pair_rates.0.elapsed() >= Duration::from_secs(60) {
                        self.pair_rates = (Instant::now(), 0);
                    }
                    self.pair_rates.1 = self.pair_rates.1.saturating_add(1);
                    if self.pair_rates.1 > 6 {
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
        self.business.retain(|b| b.session.ch != ch);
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
        let Some(f) = Outer::receive(bytes).map_err(|_| INVALID)? else {
            return Ok(());
        };
        let ch = f.channel_id;
        match f.kind {
            Kind::Ready if ch == SLOTS => self.ack(f.payload),
            Kind::Open => {
                let o: Open = parse(f.payload)?;
                let s = self.routes();
                let allowed = [s.candidate, s.activating, s.device]
                    .into_iter()
                    .flatten()
                    .chain(s.devices.into_iter().flatten())
                    .any(|r| r.route_id == o.route_id && r.expires == o.expires);
                if ch == SLOTS
                    || o.generation != self.id.generation
                    || self.peers.contains_key(&ch)
                    || self.peers.values().any(|p| p.route == o.route_id)
                    || !allowed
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
    fn can_send(&self, frame: &[u8], unlink: &HashSet<Channel>) -> bool {
        if !self.connected || !self.id.enabled || self.id.cert_expires <= now() {
            return false;
        }
        if frame[1] != Kind::Data as u8 {
            return true;
        }
        let ch: Channel = frame[2..18].try_into().unwrap();
        if unlink.contains(&ch) {
            return true;
        }
        let Some(peer) = self.peers.get(&ch) else {
            return false;
        };
        peer.access.as_ref().is_none_or(|a| {
            self.id.devices.iter().any(|b| {
                b.device.id == a.device
                    && b.device.expires > now()
                    && b.route_id == peer.route
                    && !peer.route.is_empty()
            })
        })
    }
    fn disconnect(&mut self) {
        self.route_rates.clear();
        self.business.clear();
        self.unlink_replies.clear();
        self.connected = false;
        self.acknowledged_devices.clear();
        self.acknowledged_activating = None;
        self.out.clear();
        self.scan = None;
        self.registering = None;
        self.peers.clear();
        self.notify = None;
    }
    pub fn status(&self) -> Value {
        let check = self.scan.as_ref().and_then(|s| s.pending.as_ref());
        let devices: Vec<Value> = self
            .id
            .devices
            .iter()
            .map(|b| {
                let online = !b.route_id.is_empty()
                    && self.peers.values().any(|p| p.route == b.route_id);
                json!({
                    "id": b.device.id,
                    "name": b.device.name,
                    "expires": b.device.expires,
                    "permissions": b.device.permissions,
                    "retired": b.route_id.is_empty(),
                    "online": online,
                })
            })
            .collect();
        json!({"enabled":self.id.enabled,"online":self.connected&&self.revision>0&&self.registering.is_none(),
            "relay_url":self.id.relay_url,"instance":&self.id.id,"room":self.id.room,
            "public_key":self.signer().map(|s|s.public_key()).ok(),"renew":self.id.cert_expires-now()<=30*86400,
            "ticket":self.scan.as_ref().map(|s|s.ticket.expires),
            "pending":check.map(|p|json!({"id":p.request,"name":p.name,"code":p.code})),
            "activating":self.id.candidate.is_some(),
            "max_devices":MAX_DEVICES,
            "devices":devices,
            "device":devices.last().cloned()})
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
                if !d.id.devices.is_empty() {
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
                next.devices.clear();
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
        let Err(mut error) = result else { return };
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
            if d.registering.is_some() && d.routes().devices.is_some() {
                error.push_str("。多设备登记未确认，请检查中继 Worker 是否已升级并支持 devices");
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

// At most 24 binary frames per second against the relay's 32-frame fixed bucket.
// Schedule from completion so a slow write never creates a catch-up burst.
const FRAME_GAP: Duration = Duration::from_millis(42);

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
    let mut next_frame = tokio::time::Instant::now();
    loop {
        let (mut batch, calls, unlinks) = {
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
                std::mem::take(&mut desk.business),
                std::mem::take(&mut desk.unlink_replies),
            )
        };
        let mut protected: Vec<(usize, usize, Session)> = Vec::new();
        for call in calls {
            protected.extend(call.append_reply(service, epoch, generation, &mut batch).await?);
        }
        for (index, bytes) in batch.into_iter().enumerate() {
            tokio::time::sleep_until(next_frame).await;
            {
                let hub = service.0.lock().map_err(|_| OFFLINE)?;
                if hub.epoch != epoch {
                    return Ok(());
                }
                if !hub
                    .remote
                    .as_ref()
                    .is_some_and(|d| d.can_send(&bytes, &unlinks))
                {
                    continue;
                }
                if protected
                    .iter()
                    .find(|(start, end, _)| index >= *start && index < *end)
                    .is_some_and(|(_, _, session)| session.device(&hub).is_none())
                {
                    continue;
                }
            }
            tokio::time::timeout(
                Duration::from_secs(8),
                socket.send(Ws::Binary(bytes.into())),
            )
            .await
            .map_err(|_| OFFLINE)?
            .map_err(|_| OFFLINE)?;
            next_frame = tokio::time::Instant::now() + FRAME_GAP;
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
