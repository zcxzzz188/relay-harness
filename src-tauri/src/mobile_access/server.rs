use super::*;
use crate::mobile_protocol::ClientHello;
use crate::mobile_protocol::transport::{self as wire, Message, Op};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, Method, StatusCode as Status},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Extension, Json, Router,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use tokio::{task::JoinSet, time::timeout};

type Api<T> = Result<T, Status>;

// The router holds only the shared rate window. Inject the caller's trusted
// context at the transport boundary, so the Hub never owns a reference to itself.
pub(super) struct Active {
    app: Router,
    connection: u64,
    flow: Flow,
}
impl Active {
    pub(super) fn new() -> Self {
        Self {
            app: routes(),
            connection: 1,
            flow: Flow::default(),
        }
    }
}

pub(super) struct Channel {
    app: Router,
    ctx: Context,
}

#[derive(Clone)]
struct Context {
    service: MobileAccess,
    epoch: ServiceEpoch,
    connection: u64,
    remote: Option<remote::Session>,
}
impl Context {
    fn current(&self, hub: &Hub) -> bool {
        if let Some(session) = &self.remote {
            return hub.epoch == self.epoch && session.device(hub).is_some();
        }
        hub.epoch == self.epoch
            && hub
                .active
                .as_ref()
                .is_some_and(|a| a.connection == self.connection)
    }

    fn authorize<'a>(&'a self, hub: &'a Hub, headers: &HeaderMap, scope: &str) -> Api<&'a Device> {
        let Some(session) = &self.remote else {
            return hub.authorize(headers, scope);
        };
        let device = session.device(hub).ok_or(Status::UNAUTHORIZED)?;
        if !device.permissions.iter().any(|s| s == scope) {
            return Err(Status::FORBIDDEN);
        }
        Ok(device)
    }

    fn lock(&self) -> Api<std::sync::MutexGuard<'_, Hub>> {
        let mut hub = self
            .service
            .0
            .lock()
            .map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        if !self.current(&hub) {
            return Err(Status::SERVICE_UNAVAILABLE);
        }
        hub.expire();
        Ok(hub)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    token: String,
    instance_id: String,
    name: String,
    nonce: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
    device_id: String,
    credential: String,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Hub {
    pub(super) fn channel(&self, service: MobileAccess) -> Channel {
        let active = self
            .active
            .as_ref()
            .expect("channel requires enabled service");
        Channel {
            app: active.app.clone(),
            ctx: Context {
                service,
                epoch: self.epoch,
                connection: active.connection,
                remote: None,
            },
        }
    }

    fn authorized_job(&self, epoch: ServiceEpoch, device: &str, permission: &str) -> bool {
        if let Some(desk) = self.remote.as_ref().filter(|r| r.id.enabled) {
            // A queued operation belongs to the service. A retired route
            // invalidates even a job whose individual scope was retained.
            return self.epoch == epoch
                && self.active.is_none()
                && desk.id.cert_expires > now()
                && desk.id.devices.iter().any(|b| {
                    !b.route_id.is_empty()
                        && b.device.id == device
                        && b.device.expires > now()
                        && b.device.permissions.iter().any(|s| s == "view")
                        && b.device.permissions.iter().any(|s| s == permission)
                });
        }
        self.epoch == epoch
            && self.active.is_some()
            && self.id.as_ref().is_some_and(|i| {
                i.devices.iter().any(|d| {
                    d.id == device
                        && d.expires > now()
                        && d.permissions.iter().any(|p| p == "view")
                        && d.permissions.iter().any(|p| p == permission)
                })
            })
    }

    fn claim(&mut self, req: Pair) -> Api<(Instant, oneshot::Receiver<Value>)> {
        self.expire();
        if !hex(&req.token, 32)
            || !hex(&req.nonce, 32)
            || req.name.is_empty()
            || req.name.len() > 64
            || !req
                .name
                .chars()
                .all(|c| c.is_alphanumeric() || " -_.".contains(c))
            || !self.id.as_ref().is_some_and(|id| id.id == req.instance_id)
            || !self
                .ticket
                .as_ref()
                .is_some_and(|t| t.hash == digest(&req.token))
        {
            return Err(Status::UNAUTHORIZED);
        }
        let ticket = self.ticket.take().unwrap();
        let (reply, rx) = oneshot::channel();
        let check = Sha256::digest(format!("{}:{}", req.token, req.nonce));
        let code = u32::from_be_bytes([check[0], check[1], check[2], check[3]]) % 1_000_000;
        self.pending = Some(Pending {
            request_id: random_hex::<16>().map_err(|_| Status::INTERNAL_SERVER_ERROR)?,
            name: req.name,
            code: format!("{code:06}"),
            deadline: ticket.deadline,
            expires: ticket.expires,
            reply,
        });
        Ok((ticket.deadline, rx))
    }
    fn exchange(&mut self, req: Exchange) -> Api<Value> {
        self.expire();
        let (device_id, permissions) = self
            .id
            .as_ref()
            .and_then(|id| {
                id.devices.iter().find(|d| {
                    d.expires > now()
                        && req.device_id == d.id
                        && hex(&req.credential, 64)
                        && digest(&req.credential) == d.secret_hash
                })
            })
            .map(|d| (d.id.clone(), d.permissions.clone()))
            .ok_or(Status::UNAUTHORIZED)?;
        let token = random_hex::<32>().map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        // Cap tokens per device so one phone's refreshes cannot evict another phone.
        let device_tokens: Vec<usize> = self
            .access
            .iter()
            .enumerate()
            .filter(|(_, a)| a.device == device_id)
            .map(|(idx, _)| idx)
            .collect();
        if device_tokens.len() >= 4 {
            self.access.remove(device_tokens[0]);
        }
        self.access.push(Access {
            device: device_id,
            hash: digest(&token),
            deadline: Instant::now() + Duration::from_secs(ACCESS_SECONDS),
            expires: now() + ACCESS_SECONDS as i64,
        });
        Ok(
            json!({"access_token":token,"expires_in":ACCESS_SECONDS,"permissions":permissions}),
        )
    }
    fn authorize(&self, headers: &HeaderMap, permission: &str) -> Api<&Device> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|v| hex(v, 64))
            .ok_or(Status::UNAUTHORIZED)?;
        let hash = digest(token);
        let access = self
            .access
            .iter()
            .find(|a| a.hash == hash && a.deadline > Instant::now() && a.expires > now())
            .ok_or(Status::UNAUTHORIZED)?;
        let device = self
            .id
            .as_ref()
            .and_then(|id| {
                id.devices
                    .iter()
                    .find(|d| d.id == access.device && d.expires > now())
            })
            .ok_or(Status::UNAUTHORIZED)?;
        if !device.permissions.iter().any(|s| s == permission) {
            return Err(Status::FORBIDDEN);
        }
        Ok(device)
    }
}

async fn pair(Extension(ctx): Extension<Context>, body: Bytes) -> Api<Json<Value>> {
    let data = serde_json::from_slice(&body).map_err(|_| Status::BAD_REQUEST)?;
    let (deadline, rx) = ctx.lock()?.claim(data)?;
    tokio::time::timeout_at(deadline.into(), rx)
        .await
        .map_err(|_| Status::GONE)?
        .map(Json)
        .map_err(|_| Status::FORBIDDEN)
}

async fn token(Extension(ctx): Extension<Context>, body: Bytes) -> Api<Json<Value>> {
    let data = serde_json::from_slice(&body).map_err(|_| Status::BAD_REQUEST)?;
    ctx.lock()?.exchange(data).map(Json)
}

pub(super) fn client_hello(headers: &HeaderMap) -> Api<Option<ClientHello>> {
    let mut offers = headers.get_all("x-harness-client").iter();
    let hello = offers.next().map(|value| {
        let data = value.as_bytes();
        if data.len() > 2048 || !data.trim_ascii_start().starts_with(b"{") {
            return Err(Status::BAD_REQUEST);
        }
        serde_json::from_slice::<ClientHello>(data).map_err(|_| Status::BAD_REQUEST)
    }).transpose()?;
    if offers.next().is_some() {
        return Err(Status::BAD_REQUEST);
    }
    Ok(hello)
}

async fn meta(Extension(ctx): Extension<Context>, headers: HeaderMap) -> Api<Json<DesktopMeta>> {
    let hub = ctx.lock()?;
    let device = hub.authorize(&headers, "view")?;
    let hello = client_hello(&headers)?;
    DesktopMeta {
        alerts: None, alert_titles: Default::default(), alert_bodies: Default::default(), alert_targets: Default::default(),
        desktop_version: env!("CARGO_PKG_VERSION").into(),
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: 0,
        instance_id: hub.id.as_ref().unwrap().id.clone(),
        receipt_scope: None,
        permissions: device.permissions.clone(),
        features: vec![],
    }
    .negotiate(hello.as_ref())
    .map(|meta| Json(tasks::with_alerts(meta, &hub.task_source)))
    .map_err(|_| Status::UPGRADE_REQUIRED)
}

async fn task_read(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(filter): axum::extract::Query<tasks::Filter>,
) -> Api<Response> {
    let (source,control) = {
        let hub = ctx.lock()?;
        let device = ctx.authorize(&hub, &headers, "view")?;
        let control = device.permissions.iter().any(|p|p=="tasks");
        (hub.task_source.upgrade().ok_or(Status::SERVICE_UNAVAILABLE)?,control)
    };
    let value = tokio::task::spawn_blocking(move || {
        let mut path = uri.path().split('/').skip(4);
        let id = path.next();
        let results = path.next() == Some("results");
        let state = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        let mut page=tasks::read(
            &state.notice_view(),
            &state.mobile_queue,
            &state.live_runs,
            &state.config,
            id,
            results,
            &filter,
        )
        .ok_or(Status::NOT_FOUND)?;
        if let Some(id)=id.filter(|_|!results && control) {
            crate::runner::mobile::show_approvals(&state,id,&mut page);
        }
        Ok::<_,Status>(page)
    })
    .await
    .map_err(|_| Status::SERVICE_UNAVAILABLE)??;
    let bytes = serde_json::to_vec(&value).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    let etag = format!("\"{}\"", digest(&bytes));
    ctx.authorize(&*ctx.lock()?, &headers, if control {"tasks"} else {"view"})?;
    let response = if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|h| h == etag.as_str())
    {
        Status::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
    };
    Ok(([(header::ETAG, etag)], response).into_response())
}

impl MobileAccess {
    pub(crate) fn with_control<T>(
        &self,
        epoch: ServiceEpoch,
        device: &str,
        f: impl FnOnce(bool) -> T,
    ) -> T {
        let hub = self.0.lock().ok();
        let authorized = hub
            .as_ref()
            .is_some_and(|h| h.authorized_job(epoch, device, "tasks"));
        f(authorized)
    }
}

async fn return_file(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    axum::extract::Path((id, key)): axum::extract::Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<FileOffset>,
) -> Api<Json<Value>> {
    let source = {
        let hub = ctx.lock()?;
        ctx.authorize(&hub, &headers, "view")?;
        hub.task_source.upgrade().ok_or(Status::SERVICE_UNAVAILABLE)?
    };
    let page = tokio::task::spawn_blocking(move || {
        let file = {
            let state = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            tasks::return_file(&state.persisted, &id, &key).ok_or(Status::NOT_FOUND)?
        };
        file.read(&key, q.cursor).ok_or(Status::NOT_FOUND)
    }).await.map_err(|_| Status::SERVICE_UNAVAILABLE)??;
    ctx.authorize(&*ctx.lock()?, &headers, "view")?;
    Ok(Json(page))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileOffset { cursor: u64 }

async fn control_read(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Api<Json<Value>> {
    let catalog = uri.path() == "/api/v1/catalog";
    if catalog {
        let (source, _cfg) = {
            let hub = ctx.lock()?;
            ctx.authorize(&hub, &headers, "tasks")?;
            let source = hub
                .task_source
                .upgrade()
                .ok_or(Status::SERVICE_UNAVAILABLE)?;
            let cfg = source
                .lock()
                .map_err(|_| Status::SERVICE_UNAVAILABLE)?
                .config
                .clone();
            (source, cfg)
        };
        #[cfg(not(test))]
        if !crate::capabilities::recently_refreshed(Duration::from_secs(3)) {
            let fresh =
                crate::capabilities::query_all_capabilities_with_timeout(&_cfg, Duration::from_secs(10))
                    .await;
            if let Ok(mut g) = source.lock() {
                g.capabilities = fresh;
            }
        }
        let hub = ctx.lock()?;
        ctx.authorize(&hub, &headers, "tasks")?;
        let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        return Ok(Json(crate::runner::mobile::catalog(&g)));
    }
    let hub = ctx.lock()?;
    let device = ctx.authorize(&hub, &headers, "view")?;
    let source = hub
        .task_source
        .upgrade()
        .ok_or(Status::SERVICE_UNAVAILABLE)?;
    let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
    let key = uri.path().rsplit('/').next().unwrap_or_default();
    if !hex(key, 32) {
        return Err(Status::BAD_REQUEST);
    }
    let r = g
        .persisted
        .operations
        .get(&format!("{}:{key}", device.id))
        .ok_or(Status::NOT_FOUND)?;
    ctx.authorize(
        &hub,
        &headers,
        if r.settings_at.is_some() {
            "accounts"
        } else {
            "tasks"
        },
    )?;
    Ok(Json(if r.settings_at.is_some() {
        settings_response(r, &g.config, key).1
    } else {
        r.response(&g.config).1
    }))
}

async fn control_write(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Api<Response> {
    tokio::task::spawn_blocking(move || {
        // Keep authorization, admission, receipt and enqueue ordered against revocation.
        let hub = ctx.lock()?;
        let device = ctx.authorize(&hub, &headers, "tasks")?;
        let key = headers
            .get("idempotency-key")
            .and_then(|h| h.to_str().ok())
            .filter(|k| hex(k, 32))
            .ok_or(Status::BAD_REQUEST)?;
        let mut path = uri.path().split('/').skip(4);
        let id = path.next().unwrap_or_default();
        let verb = path.next().unwrap_or("dispatch");
        let rev = if id.is_empty() {
            ""
        } else {
            if !hex(id, 64) {
                return Err(Status::BAD_REQUEST);
            }
            headers
                .get(header::IF_MATCH)
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix('"')?.strip_suffix('"'))
                .filter(|v| hex(v, 64))
                .ok_or(Status::PRECONDITION_FAILED)?
        };
        let queue = hub.queue.clone().ok_or(Status::SERVICE_UNAVAILABLE)?;
        let source = hub
            .task_source
            .upgrade()
            .ok_or(Status::SERVICE_UNAVAILABLE)?;
        let mut g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        let result =
            crate::runner::mobile::submit(&mut g, &device.id, key, verb, id, rev, &body, hub.save);
        let (receipt, job) = match result {
            Ok(value) => value,
            Err(msg) => {
                return Ok((
                    Status::CONFLICT,
                    Json(json!({"state":"rejected","reason":msg,"task":"","id":id})),
                )
                    .into_response())
            }
        };
        let device_id = device.id.clone();
        let (code, value) = receipt.response(&g.config);
        // A legacy boundary pause advances the target even while the step keeps running.
        let paused_live = verb == "pause" && code == 200
            && g.live_runs.iter().any(|run| Some(&run.session_id) == receipt.session.as_ref());
        drop(g);
        storage::audit(
            match verb {
                "message" => "message",
                "correct" => "correct",
                "interrupt" => "interrupt",
                "approval" => "approval",
                "pause" => "pause",
                "resume" => "resume",
                "takeover" => "takeover",
                _ => "dispatch",
            },
            Some(device),
            code,
        );
        let desktop = hub.desktop.clone();
        drop(hub);
        if paused_live {
            use tauri::Manager;
            if let Some(c) = desktop.as_ref().and_then(|app| app.try_state::<crate::runner::AppController>()) {
                c.emit_live_runs();
            }
        }
        queue(job, ctx.service.clone(), ctx.epoch, device_id);
        Ok((
            Status::from_u16(code).unwrap_or(Status::CONFLICT),
            Json(value),
        )
            .into_response())
    })
    .await
    .map_err(|_| Status::SERVICE_UNAVAILABLE)?
}

// Viewers share the provider caches with the desktop. A cold cache must
// populate even if the user has never opened the desktop settings panel.
#[cfg(not(test))]
fn sync_overview(store:crate::codex_accounts::AccountStore) {
    use std::sync::atomic::{AtomicBool,Ordering};
    static RUNNING:AtomicBool=AtomicBool::new(false);
    if RUNNING.swap(true,Ordering::AcqRel){return}
    tokio::spawn(async move {
        struct Reset;
        impl Drop for Reset {fn drop(&mut self){RUNNING.store(false,Ordering::Release)}}
        let _reset=Reset;
        let _=tokio::join!(store.refresh_usage(false),crate::usage::refresh_gemini(false));
    });
}

async fn workspace_call(
    Extension(ctx): Extension<Context>, headers: HeaderMap, body: Bytes,
) -> Api<Json<Value>> {
    let key=headers.get("idempotency-key").and_then(|h|h.to_str().ok())
        .filter(|s|hex(s,32)).ok_or(Status::BAD_REQUEST)?.to_owned();
    let part=serde_json::from_slice(&body).map_err(|_|Status::BAD_REQUEST)?;
    let (cmd,result,app,source,grant)={
        let mut hub=ctx.lock()?;
        let device=ctx.authorize(&hub,&headers,"view")?.clone();
        let (page,job)=hub.transfers.accept(&device.id,device.permissions.clone(),key,part)
            .map_err(|_|Status::BAD_REQUEST)?;
        let Some((cmd,result))=job else{return Ok(Json(page))};
        for scope in cmd.scopes(&device.permissions) { ctx.authorize(&hub,&headers,scope)?; }
        if let workspace::Command::Dispatch { key, payload } = cmd {
            if !hex(&key, 32) { return Err(Status::BAD_REQUEST) }
            let queue = hub.queue.clone().ok_or(Status::SERVICE_UNAVAILABLE)?;
            let source = hub.task_source.upgrade().ok_or(Status::SERVICE_UNAVAILABLE)?;
            let mut g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            let (value, job) = match crate::runner::mobile::submit(&mut g, &device.id, &key,
                "dispatch", "", "", payload.as_bytes(), hub.save) {
                Ok((receipt, job)) => (receipt.response(&g.config).1, job),
                Err(reason) => (json!({"state":"rejected","reason":reason,"task":"","id":""}), None),
            };
            let bytes = serde_json::to_vec(&json!({"value":value})).unwrap();
            let page = workspace::page(&bytes, false, false);
            *result.lock().unwrap() = Some(bytes);
            drop(g);
            drop(hub);
            queue(job, ctx.service.clone(), ctx.epoch, device.id);
            return Ok(Json(page));
        }
        (cmd,result,hub.desktop.clone(),hub.task_source.clone(),device)
    };
    // Long-running model, account and login calls may outlive a relay round trip.
    let permissions=grant.permissions.clone();
    let device_id=grant.id.clone();
    let mut worker=tokio::spawn(async move {
        let value=match cmd.run(app,source,&permissions,&device_id).await {
            Ok(v)=>json!({"value":v}), Err(e)=>json!({"error":e})
        };
        let bytes=serde_json::to_vec(&value).unwrap();
        let page=workspace::page(&bytes[..bytes.len().min(360000)],bytes.len()>360000,false);
        *result.lock().unwrap()=Some(bytes);
        page
    });
    let page=match timeout(Duration::from_secs(3),&mut worker).await {
        Ok(reply)=>reply.map_err(|_|Status::SERVICE_UNAVAILABLE)?,
        Err(_)=>workspace::page(&[],false,true),
    };
    let hub=ctx.lock()?;
    let current=ctx.authorize(&hub,&headers,"view")?;
    if current.id != grant.id || !current.retains(&grant.permissions) {return Err(Status::FORBIDDEN)}
    Ok(Json(page))
}

async fn settings_read(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Api<Json<Value>> {
    tokio::task::spawn_blocking(move || {
        let hub = ctx.lock()?;
        let overview = uri.path() == "/api/v1/overview";
        let permission = if overview { "view" } else { "accounts" };
        let device = ctx.authorize(&hub, &headers, permission)?;
        let value = if overview || uri.path() == "/api/v1/accounts" {
            let rows = hub
                .accounts
                .configure(None)
                .map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            let mut data = settings::accounts(&rows, &device.id, crate::usage::cached_gemini().as_ref());
            if overview {
                #[cfg(not(test))]
                sync_overview(hub.accounts.clone());
                let source = hub.task_source.upgrade().ok_or(Status::SERVICE_UNAVAILABLE)?;
                let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
                let cfg = &g.config;
                data["settings"] = json!({
                    "permission":cfg.permission_mode,"poll":cfg.poll_interval_secs,
                    "messages":cfg.context_max_messages,"kb":cfg.context_max_kb,"percent":cfg.context_quota_percent,
                    "projects":g.persisted.projects.len(),"sessions":g.persisted.sessions.len(),
                    "mail":!cfg.gmail_account.is_empty() && !cfg.gmail_app_password.is_empty(),
                    "polling":tasks::clean(cfg,&g.poller_status).chars().take(64).collect::<String>()
                });
            }
            data
        } else {
            let source = hub
                .task_source
                .upgrade()
                .ok_or(Status::SERVICE_UNAVAILABLE)?;
            let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            #[cfg(test)]
            let roles = serde_json::from_slice(
                &std::fs::read(hub.model_path.as_ref().expect("synthetic model settings")).unwrap(),
            )
            .unwrap();
            #[cfg(not(test))]
            let roles = crate::router::reload_roles_config();
            settings::models(&roles, &g.capabilities, &g.config)
        };
        ctx.authorize(&hub, &headers, permission)?;
        Ok(Json(value))
    })
    .await
    .map_err(|_| Status::SERVICE_UNAVAILABLE)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refresh {
    provider: String,
}

fn settings_response(
    receipt: &crate::runner::mobile::Receipt,
    cfg: &crate::models::AppConfig,
    request_key: &str,
) -> (u16, Value) {
    let (code, mut value) = receipt.response(cfg);
    // The public operation ID is the client's lookup key, not the internal provider group.
    value["id"] = json!(request_key);
    (code, value)
}

fn setting_response(code: u16, value: Value) -> Response {
    (
        Status::from_u16(code).unwrap_or(Status::CONFLICT),
        Json(value),
    )
        .into_response()
}

fn reject_setting(code: u16, reason: &str) -> Response {
    setting_response(
        code,
        json!({"state":"rejected","reason":reason,"task":"","id":""}),
    )
}

async fn settings_write(
    Extension(ctx): Extension<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Api<Response> {
    tokio::task::spawn_blocking(move || {
        let hub = ctx.lock()?;
        let device = ctx.authorize(&hub, &headers, "accounts")?;
        let key = headers
            .get("idempotency-key")
            .and_then(|h| h.to_str().ok())
            .filter(|k| hex(k, 32))
            .ok_or(Status::BAD_REQUEST)?;
        let request_key = key;
        let key = format!("{}:{key}", device.id);
        let path = uri.path();
        let refresh = path == "/api/v1/accounts/usage-refresh";
        let revision = if refresh {
            ""
        } else {
            let Some(v) = headers
                .get(header::IF_MATCH)
                .and_then(|h| h.to_str().ok())
                .and_then(|v| v.strip_prefix('"')?.strip_suffix('"'))
                .filter(|v| hex(v, 64))
            else {
                return Ok(reject_setting(412, settings::STALE));
            };
            v
        };
        let id = if refresh {
            let query: Refresh = serde_json::from_slice(&body).map_err(|_| Status::BAD_REQUEST)?;
            match query.provider.as_str() {
                "codex" => "usage:codex",
                "gemini" => "usage:gemini",
                _ => return Err(Status::BAD_REQUEST),
            }
        } else {
            path.rsplit('/').next().unwrap_or_default()
        };
        let source = hub
            .task_source
            .upgrade()
            .ok_or(Status::SERVICE_UNAVAILABLE)?;
        let mut g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        let hash = digest([path.as_bytes(), revision.as_bytes(), &body[..]].join(&0));
        if let Some(old) = g.persisted.operations.get(&key) {
            if old.hash != hash || old.settings_at.is_none() {
                return Ok(reject_setting(409, "同一请求键的操作内容不一致"));
            }
            let (code, value) = settings_response(old, &g.config, request_key);
            return Ok(setting_response(code, value));
        }
        let at = now();
        let mut running = false;
        let mut limited = false;
        if refresh {
            for r in g
                .persisted
                .operations
                .values()
                .filter(|r| r.id == id && r.settings_at.is_some())
            {
                if r.usage_epoch.is_some_and(|epoch| epoch != ctx.epoch) {
                    continue;
                }
                running |= r.state == "accepted" && r.usage_epoch == Some(ctx.epoch);
                limited |= r.settings_at.is_some_and(|t| at - t < 15);
            }
            if limited && !running {
                return Ok(
                    (Status::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "15")]).into_response()
                );
            }
        }
        // Write intent first. A crash between files leaves an uncertain receipt, never a replay.
        let target = if refresh {
            id
        } else if path.starts_with("/api/v1/accounts/codex/") {
            "codex"
        } else {
            "model"
        };
        let mut receipt = crate::runner::mobile::Receipt::settings(hash, target.to_owned(), at);
        if refresh {
            receipt.usage_epoch = Some(ctx.epoch);
        }
        g.persisted.operations.insert(key.clone(), receipt.clone());
        if (hub.save)(&g.persisted).is_err() {
            g.persisted.operations.remove(&key);
            return Ok(reject_setting(409, "无法登记操作，未修改配置"));
        }
        let operation = if refresh {
            if !running {
                let ctx = ctx.clone();
                let provider = id.to_string();
                tokio::spawn(async move {
                    refresh_usage(ctx, provider).await;
                });
            }
            "usage-refresh"
        } else {
            let account = path.starts_with("/api/v1/accounts/codex/");
            let result = if account {
                settings::change_account(&hub.accounts, &device.id, id, revision, &body).map(
                    |rows| {
                        receipt.order = Some(
                            rows.iter()
                                .map(|a| settings::account_id(&device.id, &a.account.name))
                                .collect(),
                        );
                    },
                )
            } else {
                settings::change_model(
                    #[cfg(test)]
                    hub.model_path.as_deref(),
                    id,
                    revision,
                    &body,
                    &g.capabilities,
                    &g.config,
                )
            };
            match result {
                Ok(()) => receipt.finish("done", "已保存"),
                Err(reason) => {
                    receipt.finish("rejected", reason);
                    receipt.code = if reason == settings::STALE { 412 } else { 409 };
                }
            }
            g.persisted.operations.insert(key.clone(), receipt.clone());
            if (hub.save)(&g.persisted).is_err() {
                receipt.finish("uncertain", "回执保存失败，请刷新核实配置");
                g.persisted.operations.insert(key, receipt.clone());
            }
            if account {
                "account-change"
            } else {
                "model-change"
            }
        };
        let (code, value) = settings_response(&receipt, &g.config, request_key);
        drop(g);
        storage::audit(operation, Some(device), code);
        Ok(setting_response(code, value))
    })
    .await
    .map_err(|_| Status::SERVICE_UNAVAILABLE)?
}

// Joins and completion both run under the Hub and state locks. There is at
// most one in-flight query per (service epoch, provider).
async fn refresh_usage(ctx: Context, provider: String) {
    let pending = |r: &crate::runner::mobile::Receipt| {
        r.id == provider && r.usage_epoch == Some(ctx.epoch) && r.state == "accepted"
    };
    let authorized = |h: &Hub, key: &str| {
        key.split_once(':')
            .is_some_and(|(device, _)| h.authorized_job(ctx.epoch, device, "accounts"))
    };
    let (source, store) = {
        let Ok(h) = ctx.service.0.lock() else { return };
        let Some(source) = h.task_source.upgrade() else {
            return;
        };
        let Ok(mut g) = source.lock() else { return };
        // Finish an empty group under the same locks used to join it.
        if !g.persisted.operations.iter().any(|(k, r)| pending(r) && authorized(&h, k)) {
            for r in g.persisted.operations.values_mut().filter(|r| pending(r)) {
                r.finish("rejected", "设备授权已失效");
            }
            let _ = (h.save)(&g.persisted);
            return;
        }
        drop(g);
        (source, h.accounts.clone())
    };
    let query = async {
        // Remote tests never invoke either provider, even with a synthetic login.
        #[cfg(test)]
        if ctx.remote.is_some() {
            ctx.service
                .0
                .lock()
                .unwrap()
                .remote_refreshes
                .push(provider.clone());
            return None;
        }
        if provider == "usage:gemini" {
            let usage = crate::usage::refresh_gemini(true).await;
            crate::usage::gemini_failure_reason(&usage).map(str::to_owned)
        } else {
            store.refresh_usage(true).await.err().map(|_| "无法刷新 Codex 官方用量，请回桌面检查授权或服务状态".to_string())
        }
    };
    let failure = query.await;
    let Ok(h) = ctx.service.0.lock() else { return };
    let Ok(mut g) = source.lock() else { return };
    for (key, r) in g.persisted.operations.iter_mut().filter(|(_, r)| pending(r)) {
        if !authorized(&h, key) {
            r.finish("rejected", "设备授权已失效");
        } else if let Some(reason) = &failure {
            r.finish("rejected", reason);
        } else {
            r.finish("done", "已完成查询，请核对各组用量状态");
        }
    }
    let _ = (h.save)(&g.persisted);
}

async fn unlink(Extension(ctx): Extension<Context>, headers: HeaderMap) -> Api<Status> {
    let mut hub = ctx.lock()?;
    let device = hub.authorize(&headers, "view")?.id.clone();
    hub.change(&device, None)
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    Ok(Status::NO_CONTENT)
}

// Bulk transfers have a separate frame budget so they do not exhaust
// the ordinary task, authentication and pairing request window.
#[derive(Default)]
struct Limits {
    // Only a verified LAN device ID can create a bucket. Anonymous requests,
    // including all pairing and token exchanges, share the None bucket.
    windows: std::collections::HashMap<Option<String>, (Instant, u32, u32, u32)>,
}

async fn limit(
    State(limits): State<Arc<Mutex<Limits>>>,
    Extension(ctx): Extension<Context>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if req.uri().query().is_some()
        && (req.method() != axum::http::Method::GET
            || path != "/api/v1/tasks" && !path.starts_with("/api/v1/tasks/"))
    {
        return Status::BAD_REQUEST.into_response();
    }
    // Remote requests already consumed the route's budget in Desk::data.
    if ctx.remote.is_none() {
        let device = if matches!(path, "/api/v1/pair" | "/api/v1/sessions/token") {
            None
        } else {
            let hub = match ctx.lock() {
                Ok(hub) => hub,
                Err(status) => return status.into_response(),
            };
            hub.authorize(req.headers(), "view").ok().map(|d| d.id.clone())
        };
        let Ok(mut limits) = limits.lock() else {
            return Status::SERVICE_UNAVAILABLE.into_response();
        };
        let t = Instant::now();
        limits.windows.retain(|_, w| t.duration_since(w.0) < Duration::from_secs(60));
        let count = limits.windows.entry(device).or_insert((t, 0, 0, 0));
        let limited = if path == "/api/v1/workspace" {
            count.3 = count.3.saturating_add(1);
            count.3 > 600
        } else {
            count.1 = count.1.saturating_add(1);
            if path == "/api/v1/pair" {
                count.2 = count.2.saturating_add(1);
            }
            count.1 > 90 || (path == "/api/v1/pair" && count.2 > 6)
        };
        if limited {
            return (Status::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response();
        }
    }
    // A legacy request has only the /api/v1 prefix. Reject an explicit
    // incompatible major before any write, including a cached-token request.
    for version in req.headers().get_all("x-harness-protocol-major") {
        if version.to_str().ok().and_then(|v| v.parse::<u16>().ok()) != Some(PROTOCOL_MAJOR) {
            return Status::UPGRADE_REQUIRED.into_response();
        }
    }
    let operation = match path {
        "/api/v1/pair" => "pair",
        "/api/v1/sessions/token" => "token",
        "/api/v1/devices/self" => "unlink",
        "/api/v1/meta" => "meta",
        p if p.starts_with("/api/v1/accounts") => "accounts",
        p if p.starts_with("/api/v1/models") => "models",
        _ => "tasks",
    };
    let mut result = next.run(req).await;
    if !result.status().is_success() && result.status() != Status::NOT_MODIFIED {
        storage::audit(operation, None, result.status().as_u16());
    }
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    result
}

pub(super) fn routes() -> Router {
    let limits = Arc::new(Mutex::new(Limits::default()));
    Router::new()
        .route("/api/v1/pair", post(pair))
        .route("/api/v1/sessions/token", post(token))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/overview", get(settings_read))
        .route("/api/v1/accounts", get(settings_read))
        .route("/api/v1/models", get(settings_read))
        .route("/api/v1/accounts/codex/{id}", patch(settings_write))
        .route("/api/v1/models/{agent}", patch(settings_write))
        .route("/api/v1/accounts/usage-refresh", post(settings_write))
        .route("/api/v1/workspace", post(workspace_call).layer(DefaultBodyLimit::max(393216)))
        .route("/api/v1/catalog", get(control_read))
        .route("/api/v1/operations/{key}", get(control_read))
        .route(
            "/api/v1/tasks",
            get(task_read)
                .post(control_write)
                .layer(DefaultBodyLimit::max(65536)),
        )
        .route("/api/v1/tasks/{id}/files/{key}", get(return_file))
        .route("/api/v1/tasks/{id}/interrupt", post(control_write))
        .route("/api/v1/tasks/{id}/approval", post(control_write))
        .route("/api/v1/tasks/{id}/message", post(control_write).layer(DefaultBodyLimit::max(16384)))
        .route("/api/v1/tasks/{id}/correct", post(control_write).layer(DefaultBodyLimit::max(16384)))
        .route("/api/v1/tasks/{id}/pause", post(control_write))
        .route("/api/v1/tasks/{id}/resume", post(control_write))
        .route(
            "/api/v1/tasks/{id}/takeover",
            post(control_write).layer(DefaultBodyLimit::max(16384)),
        )
        .route("/api/v1/tasks/{id}", get(task_read))
        .route("/api/v1/tasks/{id}/results", get(task_read))
        .route("/api/v1/devices/self", delete(unlink))
        .layer(DefaultBodyLimit::max(2048))
        .layer(middleware::from_fn_with_state(limits, limit))
}

#[derive(Default)]
struct Flow {
    received: u64,
    sent: u64,
    pending: std::collections::HashSet<String>,
    buffered: usize,
}

struct InFlight<'a> {
    ctx: &'a Context,
    rid: String,
    op: Op,
    grant: Option<(String, Vec<String>)>,
    buffered: usize,
}

fn response_limit(op: Op) -> usize {
    match op {
        Op::Meta | Op::Token | Op::Unlink => 8192,
        _ => wire::MAX_BODY,
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        // Cancellation must release the slot, but never a new connection's slot.
        if let Ok(mut hub) = self.ctx.lock() {
            let flow = &mut hub.active.as_mut().unwrap().flow;
            flow.pending.remove(&self.rid);
            flow.buffered -= self.buffered;
        }
    }
}

// Keep the response accounted for until the transport sends or discards it.
pub(super) struct Reply<'a> {
    slot: InFlight<'a>,
    frame: Vec<u8>,
}

impl Reply<'_> {
    pub(super) fn bytes(&self) -> Api<&[u8]> {
        let hub = self.slot.ctx.lock()?;
        // Permissions or the paired identity may change after the handler
        // finishes, while the encoded reply is still waiting for transmission.
        if let Some((id, permissions)) = &self.slot.grant {
            let device = hub
                .id
                .as_ref()
                .and_then(|i| i.devices.iter().find(|d| d.id == *id && d.expires > now()))
                .ok_or(Status::UNAUTHORIZED)?;
            if !device.retains(permissions) {
                return Err(Status::FORBIDDEN);
            }
        }
        Ok(&self.frame)
    }
}

pub(super) fn request_for(req: &wire::Request, body: &[u8]) -> Api<Request> {
    use Op::*;
    let p = &req.params;
    let id = &p.id;
    let task_read = matches!(req.op, Tasks | Detail | Results);
    let needs_id = matches!(
        req.op,
        Detail | Results | File | Pause | Resume | Takeover | Interrupt | Approval | Message | Correct | AccountChange
    );
    let valid_id = if needs_id { hex(id, 64) } else { id.is_empty() };
    let valid_key = if req.op == File {
        hex(&p.key, 64) && p.cursor.parse::<u64>().is_ok()
            && p.status.is_empty() && p.project.is_empty() && p.task.is_empty()
    } else if req.op == Receipt {
        hex(&p.key, 32)
    } else {
        p.key.is_empty()
    };
    let valid_agent = if req.op == ModelChange {
        matches!(p.agent.as_str(), "GPT" | "Gemini")
    } else {
        p.agent.is_empty()
    };
    let batch = if req.op == Results { id.as_str() } else { "" };
    if !valid_id || !valid_key || !valid_agent || p.batch != batch {
        return Err(Status::BAD_REQUEST);
    }

    let (method, mut path) = match req.op {
        Token => (Method::POST, "sessions/token".into()),
        Meta => (Method::GET, "meta".into()),
        Unlink => (Method::DELETE, "devices/self".into()),
        Tasks => (Method::GET, "tasks".into()),
        Detail => (Method::GET, format!("tasks/{id}")),
        Results => (Method::GET, format!("tasks/{id}/results")),
        Catalog => (Method::GET, "catalog".into()),
        Overview => (Method::GET, "overview".into()),
        File => (Method::GET, format!("tasks/{id}/files/{}", p.key)),
        Message => (Method::POST, format!("tasks/{id}/message")),
        Correct => (Method::POST, format!("tasks/{id}/correct")),
        Interrupt => (Method::POST, format!("tasks/{id}/interrupt")),
        Approval => (Method::POST, format!("tasks/{id}/approval")),
        Workspace => (Method::POST, "workspace".into()),
        Dispatch => (Method::POST, "tasks".into()),
        Pause => (Method::POST, format!("tasks/{id}/pause")),
        Resume => (Method::POST, format!("tasks/{id}/resume")),
        Takeover => (Method::POST, format!("tasks/{id}/takeover")),
        Receipt => (Method::GET, format!("operations/{}", p.key)),
        Accounts => (Method::GET, "accounts".into()),
        Models => (Method::GET, "models".into()),
        AccountChange => (Method::PATCH, format!("accounts/codex/{id}")),
        ModelChange => (Method::PATCH, format!("models/{}", p.agent)),
        UsageRefresh => (Method::POST, "accounts/usage-refresh".into()),
    };
    let write = method != Method::GET && req.op != Token;
    if write && req.protocol_major != Some(PROTOCOL_MAJOR) {
        return Err(Status::UPGRADE_REQUIRED);
    }
    if (method == Method::GET || method == Method::DELETE) && !body.is_empty() {
        return Err(Status::BAD_REQUEST);
    }

    let query = [
        ("batch", &p.batch),
        ("cursor", &p.cursor),
        ("status", &p.status),
        ("project", &p.project),
        ("task", &p.task),
    ];
    if query.iter().any(|(_, v)| !v.is_empty()) {
        if (!task_read && req.op != File)
            || p.status.chars().count() > 24
            || p.project.chars().count() > 96
            || p.task.chars().count() > 96
            || !(p.cursor.is_empty()
                || hex(&p.cursor, 64)
                || (p.cursor.len() <= 10 && p.cursor.bytes().all(|b| b.is_ascii_digit())))
        {
            return Err(Status::BAD_REQUEST);
        }
        // Only use the form encoder. The router receives a relative URI.
        let mut encoded = tauri::Url::parse("https://desktop.harness.invalid/").unwrap();
        encoded
            .query_pairs_mut()
            .extend_pairs(query.iter().filter(|(_, v)| !v.is_empty()));
        path.push('?');
        path.push_str(encoded.query().unwrap());
    }
    let h = &req.headers;
    if (!h.if_none_match.is_empty() && !task_read)
        || (!h.if_match.is_empty()
            && !matches!(
                req.op,
                Pause | Resume | Takeover | Interrupt | Approval | Message | Correct | AccountChange | ModelChange
            ))
        || (!h.key.is_empty() && (!write || req.op == Unlink))
        || (!h.authorization.is_empty() && req.op == Token)
    {
        return Err(Status::BAD_REQUEST);
    }
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/api/v1/{path}"));
    for (name, value) in [
        ("Authorization", &h.authorization),
        ("If-None-Match", &h.if_none_match),
        ("If-Match", &h.if_match),
        ("Idempotency-Key", &h.key),
    ] {
        if !value.is_empty() {
            request = request.header(name, value);
        }
    }
    request
        .body(Body::from(body.to_vec()))
        .map_err(|_| Status::BAD_REQUEST)
}

// Internal adapter for complete decrypted messages. Nothing registers this
// entry point with Tauri, opens a socket or accepts a caller-supplied HTTP URI.
impl Channel {
    pub(super) fn reconnect(&self) -> Api<Self> {
        let mut hub = self.ctx.lock()?;
        if hub.listener_stop.is_some() {
            return Err(Status::CONFLICT);
        }
        let active = hub.active.as_mut().unwrap();
        active.connection = active
            .connection
            .checked_add(1)
            .ok_or(Status::SERVICE_UNAVAILABLE)?;
        active.flow = Flow::default();
        hub.pending = None;
        hub.access.clear();
        Ok(hub.channel(self.ctx.service.clone()))
    }

    async fn call(&self, mut req: Request) -> Api<Response> {
        use hyper::service::Service;
        drop(self.ctx.lock()?);
        req.extensions_mut().insert(self.ctx.clone());
        let result = TowerToHyperService::new(self.app.clone())
            .call(req)
            .await
            .unwrap();
        drop(self.ctx.lock()?);
        Ok(result)
    }

    fn admit(&self, req: &wire::Request) -> Api<InFlight<'_>> {
        let mut hub = self.ctx.lock()?;
        if hub.listener_stop.is_some() {
            return Err(Status::CONFLICT);
        }
        let grant = req
            .headers
            .authorization
            .strip_prefix("Bearer ")
            .filter(|v| hex(v, 64))
            .and_then(|token| {
                let hash = digest(token);
                hub.access
                    .iter()
                    .find(|a| a.hash == hash && a.deadline > Instant::now() && a.expires > now())
                    .map(|a| a.device.as_str())
            })
            .and_then(|device_id| {
                hub.id
                    .as_ref()
                    .and_then(|i| i.devices.iter().find(|d| d.id == device_id))
            })
            .map(|d| (d.id.clone(), d.permissions.clone()));
        let flow = &mut hub.active.as_mut().unwrap().flow;
        if flow.received.checked_add(1) != Some(req.seq) || flow.pending.contains(&req.rid) {
            return Err(Status::BAD_REQUEST);
        }
        // Reserve before entering the router. On backpressure no write has
        // run and the transport can retry admission of this same sequence.
        let buffered = 6 + wire::MAX_META + response_limit(req.op);
        if flow.pending.len() >= wire::MAX_IN_FLIGHT || flow.buffered + buffered > wire::MAX_BUFFER
        {
            return Err(Status::TOO_MANY_REQUESTS);
        }
        flow.buffered += buffered;
        flow.received = req.seq;
        flow.pending.insert(req.rid.clone());
        Ok(InFlight {
            ctx: &self.ctx,
            rid: req.rid.clone(),
            op: req.op,
            grant,
            buffered,
        })
    }

    pub(super) async fn dispatch(&self, bytes: &[u8]) -> Api<Reply<'_>> {
        let (Message::Req(req), body) = Message::decode(bytes).map_err(|_| Status::BAD_REQUEST)?
        else {
            return Err(Status::BAD_REQUEST);
        };
        let slot = self.admit(&req)?;
        let request = request_for(&req, body)?;
        slot.finish(self.call(request).await?).await
    }
}

async fn response_parts(
    op: Op,
    response: Response,
) -> Api<(Status, Option<String>, Option<u32>, Bytes)> {
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, response_limit(op))
        .await
        .map_err(|_| Status::PAYLOAD_TOO_LARGE)?;
    let etag = parts
        .headers
        .get(header::ETAG)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned);
    let retry_after = parts
        .headers
        .get(header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok()?.parse().ok());
    Ok((parts.status, etag, retry_after, body))
}

// The TLS pipe owns the sequence numbers. The driver serializes calls and
// checks the same authenticated session before handing off each fragment.
pub(super) async fn remote_call(
    service: &MobileAccess,
    epoch: ServiceEpoch,
    session: remote::Session,
    req: &wire::Request,
    body: &[u8],
) -> Api<(Status, Option<String>, Option<u32>, Bytes)> {
    let ctx = Context {
        service: service.clone(),
        epoch,
        connection: 0,
        remote: Some(session),
    };
    let app = ctx
        .lock()?
        .remote
        .as_ref()
        .ok_or(Status::UNAUTHORIZED)?
        .app
        .clone();
    let request = request_for(req, body)?;
    response_parts(req.op, Channel { app, ctx }.call(request).await?).await
}

impl<'a> InFlight<'a> {
    async fn finish(mut self, response: Response) -> Api<Reply<'a>> {
        let (status, etag, retry_after, body) = response_parts(self.op, response).await?;
        let mut hub = self.ctx.lock()?;
        let flow = &mut hub.active.as_mut().unwrap().flow;
        let seq = flow
            .sent
            .checked_add(1)
            .ok_or(Status::SERVICE_UNAVAILABLE)?;
        let reply = Message::Res(wire::Response {
            v: wire::VERSION,
            seq,
            rid: self.rid.clone(),
            status: status.as_u16(),
            etag,
            retry_after,
        })
        .encode(&body)
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        // Unlink has just revoked its own grant. Empty denials carry no
        // protected data and must retain their original 401/403 status.
        if body.is_empty()
            && matches!(
                status,
                Status::NO_CONTENT | Status::UNAUTHORIZED | Status::FORBIDDEN
            )
        {
            self.grant = None;
        }
        flow.sent = seq;
        flow.buffered -= self.buffered - reply.len();
        self.buffered = reply.len();
        Ok(Reply {
            slot: self,
            frame: reply,
        })
    }
}

pub(super) async fn serve(
    listener: std::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    channel: Channel,
    mut stop: oneshot::Receiver<()>,
) {
    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
        if let Ok(mut hub) = channel.ctx.service.0.lock() {
            if channel.ctx.current(&hub) {
                hub.deactivate();
                hub.warning = Some("监听初始化失败".into())
            }
        }
        return;
    };
    let app = channel.app.layer(Extension(channel.ctx));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _=&mut stop=>break,
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>(),
            result=listener.accept(),if tasks.len()<24=>{
                let Ok((stream,_))=result else {tokio::time::sleep(Duration::from_millis(250)).await;continue};
                let tls=tls.clone();
                let service=TowerToHyperService::new(app.clone());
                tasks.spawn(async move {
                    let Ok(Ok(stream))=timeout(Duration::from_secs(6),tls.accept(stream)).await else {return};
                    let http=hyper::server::conn::http1::Builder::new()
                        .keep_alive(true).max_buf_size(16384)
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(8))
                        .serve_connection(TokioIo::new(stream),service);
                    let _=timeout(Duration::from_secs(135),http).await;
                });
            }
        }
    }
    // Dropping the JoinSet cancels pending handshakes and requests as well.
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
