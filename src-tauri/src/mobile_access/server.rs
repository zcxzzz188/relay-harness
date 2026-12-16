use super::*;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, StatusCode as Status},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use tokio::{task::JoinSet, time::timeout};

type Api<T> = Result<T, Status>;

#[derive(Clone)]
struct Context {
    service: MobileAccess,
    epoch: u64,
    limits: Arc<Mutex<(Instant, u32, u32)>>,
}
impl Context {
    fn lock(&self) -> Api<std::sync::MutexGuard<'_, Hub>> {
        let mut hub = self
            .service
            .0
            .lock()
            .map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        if hub.epoch != self.epoch || hub.stop.is_none() {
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
        let device = self
            .id
            .as_ref()
            .and_then(|id| id.device.as_ref())
            .filter(|d| {
                d.expires > now()
                    && req.device_id == d.id
                    && hex(&req.credential, 64)
                    && digest(req.credential) == d.secret_hash
            })
            .ok_or(Status::UNAUTHORIZED)?;
        let token = random_hex::<32>().map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        if self.access.len() >= 8 {
            self.access.remove(0);
        }
        self.access.push(Access {
            device: device.id.clone(),
            hash: digest(&token),
            deadline: Instant::now() + Duration::from_secs(ACCESS_SECONDS),
            expires: now() + ACCESS_SECONDS as i64,
        });
        Ok(
            json!({"access_token":token,"expires_in":ACCESS_SECONDS,"permissions":device.permissions}),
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
        let device = self
            .id
            .as_ref()
            .and_then(|id| id.device.as_ref())
            .filter(|d| {
                d.expires > now()
                    && self.access.iter().any(|a| {
                        a.hash == hash
                            && a.deadline > Instant::now()
                            && a.expires > now()
                            && a.device == d.id
                    })
            })
            .ok_or(Status::UNAUTHORIZED)?;
        if !device.permissions.iter().any(|s| s == permission) {
            return Err(Status::FORBIDDEN);
        }
        Ok(device)
    }
}

async fn pair(State(ctx): State<Context>, body: Bytes) -> Api<Json<Value>> {
    let data = serde_json::from_slice(&body).map_err(|_| Status::BAD_REQUEST)?;
    let (deadline, rx) = ctx.lock()?.claim(data)?;
    tokio::time::timeout_at(deadline.into(), rx)
        .await
        .map_err(|_| Status::GONE)?
        .map(Json)
        .map_err(|_| Status::FORBIDDEN)
}

async fn token(State(ctx): State<Context>, body: Bytes) -> Api<Json<Value>> {
    let data = serde_json::from_slice(&body).map_err(|_| Status::BAD_REQUEST)?;
    ctx.lock()?.exchange(data).map(Json)
}

async fn meta(State(ctx): State<Context>, headers: HeaderMap) -> Api<Json<DesktopMeta>> {
    let hub = ctx.lock()?;
    let device = hub.authorize(&headers, "view")?;
    Ok(Json(DesktopMeta {
        desktop_version: env!("CARGO_PKG_VERSION").into(),
        protocol_major: PROTOCOL_MAJOR,
        instance_id: hub.id.as_ref().unwrap().id.clone(),
        permissions: device.permissions.clone(),
        features: vec!["tasks".into(), "task_control".into(), "accounts".into()],
    }))
}

async fn task_read(
    State(ctx): State<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(filter): axum::extract::Query<tasks::Filter>,
) -> Api<Response> {
    let source = {
        let hub = ctx.lock()?;
        hub.authorize(&headers, "view")?;
        hub.task_source
            .upgrade()
            .ok_or(Status::SERVICE_UNAVAILABLE)?
    };
    let value = tokio::task::spawn_blocking(move || {
        let mut path = uri.path().split('/').skip(4);
        let id = path.next();
        let results = path.next() == Some("results");
        let state = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        tasks::read(
            &state.persisted,
            &state.mobile_queue,
            &state.live_runs,
            &state.config,
            id,
            results,
            &filter,
        )
        .ok_or(Status::NOT_FOUND)
    })
    .await
    .map_err(|_| Status::SERVICE_UNAVAILABLE)??;
    let bytes = serde_json::to_vec(&value).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    let etag = format!("\"{}\"", digest(&bytes));
    ctx.lock()?.authorize(&headers, "view")?;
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
    pub(crate) fn with_control<T>(&self, epoch: u64, device: &str, f: impl FnOnce(bool) -> T) -> T {
        let hub = self.0.lock().ok();
        let authorized = hub.as_ref().is_some_and(|h| {
            h.epoch == epoch
                && h.stop.is_some()
                && h.id
                    .as_ref()
                    .and_then(|i| i.device.as_ref())
                    .is_some_and(|d| {
                        d.id == device
                            && d.expires > now()
                            && d.permissions.iter().any(|p| p == "tasks")
                    })
        });
        f(authorized)
    }
}

async fn control_read(
    State(ctx): State<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Api<Json<Value>> {
    let hub = ctx.lock()?;
    let catalog = uri.path() == "/api/v1/catalog";
    let device = hub.authorize(&headers, if catalog { "tasks" } else { "view" })?;
    let source = hub
        .task_source
        .upgrade()
        .ok_or(Status::SERVICE_UNAVAILABLE)?;
    let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
    if catalog {
        return Ok(Json(crate::runner::mobile::catalog(&g)));
    }
    let key = uri.path().rsplit('/').next().unwrap_or_default();
    if !hex(key, 32) {
        return Err(Status::BAD_REQUEST);
    }
    let r = g
        .persisted
        .operations
        .get(&format!("{}:{key}", device.id))
        .ok_or(Status::NOT_FOUND)?;
    hub.authorize(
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
    State(ctx): State<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Api<Response> {
    tokio::task::spawn_blocking(move || {
        // Keep authorization, admission, receipt and enqueue ordered against revocation.
        let hub = ctx.lock()?;
        let device = hub.authorize(&headers, "tasks")?;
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
        drop(g);
        storage::audit(
            match verb {
                "pause" => "pause",
                "resume" => "resume",
                "takeover" => "takeover",
                _ => "dispatch",
            },
            Some(device),
            code,
        );
        drop(hub);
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

async fn settings_read(
    State(ctx): State<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Api<Json<Value>> {
    tokio::task::spawn_blocking(move || {
        let hub = ctx.lock()?;
        let device = hub.authorize(&headers, "accounts")?;
        let value = if uri.path() == "/api/v1/accounts" {
            let rows = hub
                .accounts
                .configure(None)
                .map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            settings::accounts(&rows, &device.id, crate::usage::cached_gemini().as_ref())
        } else {
            let source = hub
                .task_source
                .upgrade()
                .ok_or(Status::SERVICE_UNAVAILABLE)?;
            let g = source.lock().map_err(|_| Status::SERVICE_UNAVAILABLE)?;
            settings::models(
                &crate::router::reload_roles_config(),
                &g.capabilities,
                &g.config,
            )
        };
        hub.authorize(&headers, "accounts")?;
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
    State(ctx): State<Context>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Api<Response> {
    tokio::task::spawn_blocking(move || {
        let hub = ctx.lock()?;
        let device = hub.authorize(&headers, "accounts")?;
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
                running |= r.state == "accepted";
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
        g.persisted.operations.insert(key.clone(), receipt.clone());
        if (hub.save)(&g.persisted).is_err() {
            g.persisted.operations.remove(&key);
            return Ok(reject_setting(409, "无法登记操作，未修改配置"));
        }
        let operation = if refresh {
            if !running {
                let ctx = ctx.clone();
                let device = device.id.clone();
                let provider = id.to_string();
                tokio::spawn(async move {
                    refresh_usage(ctx, device, provider).await;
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
                settings::change_model(id, revision, &body, &g.capabilities, &g.config)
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

// Share one in-flight official query per provider. No configuration locks span an await.
async fn refresh_usage(ctx: Context, device: String, provider: String) {
    let (source, store, save, authorized) = {
        let Ok(h) = ctx.service.0.lock() else { return };
        let Some(source) = h.task_source.upgrade() else {
            return;
        };
        let authorized = h.epoch == ctx.epoch
            && h.stop.is_some()
            && h.id
                .as_ref()
                .and_then(|i| i.device.as_ref())
                .is_some_and(|d| {
                    d.id == device
                        && d.expires > now()
                        && d.permissions.iter().any(|s| s == "accounts")
                });
        (source, h.accounts.clone(), h.save, authorized)
    };
    let success = if !authorized {
        false
    } else if provider == "usage:gemini" {
        crate::usage::refresh_gemini(true).await.error.is_none()
    } else {
        store.refresh_usage(true).await.is_ok()
    };
    let Ok(mut g) = source.lock() else { return };
    for r in g
        .persisted
        .operations
        .values_mut()
        .filter(|r| r.id == provider && r.settings_at.is_some() && r.state == "accepted")
    {
        if success {
            r.finish("done", "已完成查询，请核对各组用量状态");
        } else {
            r.finish("rejected", "无法刷新官方用量，请回桌面检查授权或服务状态");
        }
    }
    let _ = save(&g.persisted);
}

async fn unlink(State(ctx): State<Context>, headers: HeaderMap) -> Api<Status> {
    let mut hub = ctx.lock()?;
    let device = hub.authorize(&headers, "view")?.id.clone();
    hub.change(&device, None)
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    Ok(Status::NO_CONTENT)
}

async fn limit(State(ctx): State<Context>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if req.uri().query().is_some()
        && (req.method() != axum::http::Method::GET
            || path != "/api/v1/tasks" && !path.starts_with("/api/v1/tasks/"))
    {
        return Status::BAD_REQUEST.into_response();
    }
    let limited = {
        let Ok(mut count) = ctx.limits.lock() else {
            return Status::SERVICE_UNAVAILABLE.into_response();
        };
        if count.0.elapsed() >= Duration::from_secs(60) {
            *count = (Instant::now(), 0, 0)
        }
        count.1 = count.1.saturating_add(1);
        if path == "/api/v1/pair" {
            count.2 = count.2.saturating_add(1);
        }
        count.1 > 90 || (path == "/api/v1/pair" && count.2 > 6)
    };
    if limited {
        return (Status::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response();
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

fn routes(service: MobileAccess, epoch: u64) -> Router {
    let ctx = Context {
        service,
        epoch,
        limits: Arc::new(Mutex::new((Instant::now(), 0, 0))),
    };
    Router::new()
        .route("/api/v1/pair", post(pair))
        .route("/api/v1/sessions/token", post(token))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/accounts", get(settings_read))
        .route("/api/v1/models", get(settings_read))
        .route("/api/v1/accounts/codex/{id}", patch(settings_write))
        .route("/api/v1/models/{agent}", patch(settings_write))
        .route("/api/v1/accounts/usage-refresh", post(settings_write))
        .route("/api/v1/catalog", get(control_read))
        .route("/api/v1/operations/{key}", get(control_read))
        .route(
            "/api/v1/tasks",
            get(task_read)
                .post(control_write)
                .layer(DefaultBodyLimit::max(65536)),
        )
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
        .layer(middleware::from_fn_with_state(ctx.clone(), limit))
        .with_state(ctx)
}

pub(super) async fn serve(
    listener: std::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    service: MobileAccess,
    epoch: u64,
    mut stop: oneshot::Receiver<()>,
) {
    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
        if let Ok(mut hub) = service.0.lock() {
            if hub.epoch == epoch {
                hub.stop = None;
                hub.warning = Some("监听初始化失败".into())
            }
        }
        return;
    };
    let app = routes(service, epoch);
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
                        .keep_alive(false).max_buf_size(16384)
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
