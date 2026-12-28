mod relay;
mod remote;
#[cfg(all(test, windows))]
pub(crate) use remote::tests::business::workspace_desktop_roundtrip;
mod server;
mod workspace;
mod settings;
mod storage;
pub(crate) mod tasks;

use crate::mobile_protocol::{DesktopMeta, PROTOCOL_MAJOR};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    net::{Ipv4Addr, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use storage::Identity;
use tokio::sync::oneshot;

const PORT: u16 = 38473;
const PAIR_SECONDS: u64 = 120;
const ACCESS_SECONDS: u64 = 900;
const DEVICE_SECONDS: i64 = 90 * 86400;
pub(super) const MAX_DEVICES: usize = 8;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn digest(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn random_hex<const N: usize>() -> Result<String, String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| "系统随机数不可用")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn tailscale(ip: Ipv4Addr) -> bool {
    u32::from(ip) >> 22 == u32::from(Ipv4Addr::new(100, 64, 0, 0)) >> 22
}
fn addresses() -> Vec<Ipv4Addr> {
    let mut ips: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|nic| match nic.ip() {
            std::net::IpAddr::V4(ip) if ip.is_private() || tailscale(ip) => Some(ip),
            _ => None,
        })
        .collect();
    ips.sort_by_key(|ip| (!tailscale(*ip), *ip));
    ips.dedup();
    ips
}

fn endpoint(ip: Ipv4Addr, host: &str) -> Result<String, String> {
    if !addresses().contains(&ip) {
        return Err("所选私网地址不可用，请检查网卡".into());
    }
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || host == ip.to_string() {
        return Ok(ip.to_string());
    }
    if !tailscale(ip)
        || !host.ends_with(".ts.net")
        || host.len() > 253
        || !host.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || !(host.as_str(), PORT)
            .to_socket_addrs()
            .is_ok_and(|mut list| list.any(|a| a.ip() == ip))
    {
        return Err("MagicDNS 名称须为解析到所选 Tailscale 地址的完整 .ts.net 域名".into());
    }
    Ok(host)
}

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    #[serde(default)]
    name: String,
    secret_hash: String,
    expires: i64,
    permissions: Vec<String>,
}

impl Device {
    fn grant_tasks(&mut self, expected_id: &str) -> Result<(), String> {
        if self.id != expected_id
            || self.expires <= now()
            || !self.permissions.iter().any(|p| p == "view")
        {
            return Err("手机授权已失效或设备已更换，请刷新".into());
        }
        if !self.permissions.iter().any(|p| p == "tasks") {
            self.permissions.push("tasks".into());
        }
        Ok(())
    }

    // An in-flight read can complete after adding task control. Never release
    // a reply after any permission held at request time has been removed.
    fn retains(&self, permissions: &[String]) -> bool {
        permissions.iter().all(|p| self.permissions.contains(p))
    }
}

struct Ticket {
    hash: String,
    deadline: Instant,
    expires: i64,
}

struct Pending {
    request_id: String,
    code: String,
    name: String,
    deadline: Instant,
    expires: i64,
    reply: oneshot::Sender<Value>,
}

struct Access {
    device: String,
    hash: String,
    deadline: Instant,
    expires: i64,
}

// An accepted job belongs to the enabled service, never to a transport connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServiceEpoch(u64);

type QueueCommand = Arc<
    dyn Fn(Option<crate::runner::mobile::Job>, MobileAccess, ServiceEpoch, String) + Send + Sync,
>;
struct Hub {
    desktop: Option<tauri::AppHandle>,
    transfers: workspace::Transfers,
    #[cfg(test)]
    model_path: Option<std::path::PathBuf>,
    #[cfg(test)]
    remote_refreshes: Vec<String>,
    remote: Option<remote::Desk>,
    accounts: crate::codex_accounts::AccountStore,
    queue: Option<QueueCommand>,
    save: fn(&crate::config::PersistedState) -> Result<(), String>,
    task_source: std::sync::Weak<Mutex<crate::runner::SharedInner>>,
    id: Option<Identity>,
    storage: Result<storage::Store, String>,
    warning: Option<String>,
    listener_stop: Option<oneshot::Sender<()>>,
    epoch: ServiceEpoch,
    active: Option<server::Active>,
    ticket: Option<Ticket>,
    pending: Option<Pending>,
    access: Vec<Access>,
}

#[derive(Clone)]
pub(crate) struct MobileAccess(Arc<Mutex<Hub>>);

impl MobileAccess {
    pub fn init(controller: &crate::runner::AppController) -> Self {
        let mut hub = Hub::new(
            controller
                .require_task_writer()
                .and_then(|_| storage::Store::open()),
        );
        hub.desktop = Some(controller.app_handle.clone());
        let desktop = controller.clone();
        hub.queue = Some(Arc::new(move |job, service, epoch, device| {
            if let Some(job) = job {
                desktop.queue_mobile(job, service, epoch, device);
            }
            desktop.emit_snapshot();
        }));
        hub.task_source = Arc::downgrade(&controller.inner);
        let active = hub.id.as_ref().filter(|id| id.enabled).cloned();
        let service = Self(Arc::new(Mutex::new(hub)));
        if let Ok(mut h) = service.0.lock() {
            if h.remote.as_ref().is_some_and(|d| d.id.enabled) {
                if let Err(e) = h.remote_start(service.clone()) {
                    h.warning = Some(e)
                }
            }
        }
        if let Some(id) = active {
            let restore = service.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let Ok(mut hub) = restore.0.lock() else {
                    return;
                };
                if hub.epoch == ServiceEpoch::default() {
                    if let Err(error) = hub.start(id.ip, &id.host, restore.clone()) {
                        hub.warning = Some(error)
                    }
                }
            });
        }
        service
    }
}

impl Hub {
    fn new(storage: Result<storage::Store, String>) -> Self {
        let mut id = None;
        let mut remote = None;
        let storage = storage.and_then(|store| {
            id = store.load()?;
            remote = store.load_remote()?.map(remote::Desk::new);
            Ok(store)
        });
        Self {
            desktop: None,
            transfers: Default::default(),
            #[cfg(test)]
            model_path: None,
            #[cfg(test)]
            remote_refreshes: vec![],
            remote,
            accounts: crate::codex_accounts::AccountStore::current(),
            queue: None,
            save: crate::config::save_state,
            task_source: std::sync::Weak::new(),
            id,
            storage,
            warning: None,
            listener_stop: None,
            epoch: ServiceEpoch::default(),
            active: None,
            ticket: None,
            pending: None,
            access: vec![],
        }
    }
    fn store(&mut self, id: Identity) -> Result<(), String> {
        self.storage.as_ref().map_err(Clone::clone)?.save(&id)?;
        self.id = Some(id);
        Ok(())
    }
    fn start(&mut self, ip: Ipv4Addr, host: &str, service: MobileAccess) -> Result<(), String> {
        self.storage.as_ref().map_err(Clone::clone)?;
        if self.remote.as_ref().is_some_and(|r| r.id.enabled) {
            return Err("请先关闭远程访问".into());
        }
        if self.active.is_some() {
            return Err("请先关闭手机访问".into());
        }
        let host = endpoint(ip, host)?;
        let mut id = match &self.id {
            Some(old) if old.ip == ip && old.host == host && old.cert_expires > now() => {
                old.clone()
            }
            Some(old) if old.cert_expires <= now() && !old.devices.is_empty() => {
                return Err("证书已过期，请撤销旧设备后重新开启并配对".into())
            }
            Some(old) if !old.devices.is_empty() => {
                return Err("切换地址前请先撤销原设备并重新配对".into())
            }
            _ => Identity::new(ip, host)?,
        };
        id.enabled = true;
        let tls = id.tls()?;
        let listener =
            std::net::TcpListener::bind((ip, PORT)).map_err(|_| "所选地址或端口无法监听")?;
        listener.set_nonblocking(true).map_err(|_| "无法启动监听")?;
        self.store(id)?;
        self.enable()?;
        let channel = self.channel(service);
        storage::audit("enable", None, 200);
        let (tx, rx) = oneshot::channel();
        self.listener_stop = Some(tx);
        tauri::async_runtime::spawn(server::serve(listener, tls, channel, rx));
        Ok(())
    }
    fn enable(&mut self) -> Result<(), String> {
        self.storage.as_ref().map_err(Clone::clone)?;
        if self.active.is_some() || !self.id.as_ref().is_some_and(|id| id.enabled) {
            return Err("手机访问状态无效".into());
        }
        self.epoch.0 += 1;
        self.active = Some(server::Active::new());
        self.warning = None;
        Ok(())
    }
    fn deactivate(&mut self) {
        self.listener_stop.take();
        self.active = None;
        self.epoch.0 += 1;
        self.ticket = None;
        self.pending = None;
        self.access.clear();
    }
    fn stop(&mut self) -> Result<(), String> {
        if self.remote.as_ref().is_some_and(|r| r.id.enabled) {
            return Err("请在远程访问中关闭服务".into());
        }
        self.deactivate();
        if let Some(mut id) = self.id.clone() {
            id.enabled = false;
            if let Err(e) = self.store(id) {
                self.warning = Some("本次已关闭，未能保存关闭状态，重启前请重试".into());
                return Err(e);
            }
            self.warning = None;
            storage::audit("disable", None, 200);
        }
        Ok(())
    }
    fn expire(&mut self) {
        let t = Instant::now();
        let wall = now();
        if self
            .ticket
            .as_ref()
            .is_some_and(|x| x.deadline <= t || x.expires <= wall)
        {
            self.ticket = None;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|x| x.deadline <= t || x.expires <= wall || x.reply.is_closed())
        {
            self.pending = None;
        }
        self.access.retain(|a| a.deadline > t && a.expires > wall);
        if let Some(id) = &mut self.id {
            id.devices.retain(|d| d.expires > wall);
        }
    }
    fn qr(&mut self) -> Result<Value, String> {
        let id = self
            .id
            .as_ref()
            .filter(|_| self.listener_stop.is_some())
            .ok_or("请先开启手机访问")?;
        if id.cert_expires <= now() {
            return Err("证书已过期，请关闭访问并重新配对".into());
        }
        if id.devices.iter().filter(|d| d.expires > now()).count() >= MAX_DEVICES {
            return Err(format!("已达最多 {MAX_DEVICES} 台设备上限，请先撤销不再使用的设备"));
        }
        let secret = random_hex::<16>()?;
        let expires = now() + PAIR_SECONDS as i64;
        let payload = json!({"v":PROTOCOL_MAJOR,"host":id.host,"ip":id.ip,"port":PORT,
            "instance_id":id.id,"fingerprint":digest(&id.cert),"token":secret,"expires":expires});
        let image = qr_image(payload.to_string().as_bytes(), expires)?;
        self.ticket = Some(Ticket {
            hash: digest(secret),
            deadline: Instant::now() + Duration::from_secs(PAIR_SECONDS),
            expires,
        });
        self.pending = None;
        Ok(image)
    }

    fn decide(
        &mut self,
        request: &str,
        approve: bool,
        tasks: bool,
        accounts: bool,
    ) -> Result<(), String> {
        self.expire();
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| p.request_id == request)
        {
            return Err("配对已失效".into());
        }
        let p = self.pending.take().unwrap();
        if !approve {
            storage::audit("reject", None, 403);
            return Ok(());
        }
        let mut id = self.id.clone().ok_or("手机访问未启用")?;
        id.devices.retain(|d| d.expires > now());
        if id.devices.len() >= MAX_DEVICES {
            return Err(format!("已达最多 {MAX_DEVICES} 台设备上限，请先撤销不再使用的设备"));
        }
        let credential = random_hex::<32>()?;
        let mut permissions = vec!["view".to_string()];
        if tasks {
            permissions.push("tasks".into())
        }
        if accounts {
            permissions.push("accounts".into())
        }
        let device = Device {
            id: random_hex::<16>()?,
            name: p.name,
            secret_hash: digest(&credential),
            expires: now() + DEVICE_SECONDS,
            permissions,
        };
        let reply = json!({"device_id":device.id,"credential":credential,"expires":device.expires});
        id.devices.push(device.clone());
        self.store(id)?;
        storage::audit("approve", Some(&device), 200);
        p.reply
            .send(reply)
            .map_err(|_| "手机已断开，请重新扫码".to_string())
    }

    fn grant_tasks(&mut self, device_id: &str, remote: bool) -> Result<(), String> {
        if remote {
            let store = self.storage.as_ref().map_err(Clone::clone)?;
            return self
                .remote
                .as_mut()
                .ok_or("未开启远程访问")?
                .grant_tasks(store, device_id);
        }
        let mut id = self
            .id
            .clone()
            .filter(|id| self.active.is_some() && id.enabled && id.cert_expires > now())
            .ok_or("请先开启局域网访问")?;
        let target = id
            .devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or("手机授权已失效或设备已更换，请刷新")?;
        target.grant_tasks(device_id)?;
        let audited = target.clone();
        self.store(id)?;
        storage::audit("grant_tasks", Some(&audited), 200);
        Ok(())
    }

    fn change(&mut self, device_id: &str, scope: Option<&str>) -> Result<(), String> {
        let mut id = self.id.clone().ok_or("没有已配对设备")?;
        let index = id
            .devices
            .iter()
            .position(|d| d.id == device_id)
            .ok_or("设备已更换，请刷新")?;
        let previous = id.devices[index].clone();
        match scope {
            Some(s @ ("tasks" | "accounts")) => id.devices[index].permissions.retain(|p| p != s),
            Some(_) => return Err("无效权限".into()),
            None => {
                id.devices.remove(index);
            }
        }
        self.store(id)?;
        storage::audit(
            if scope.is_none() {
                "revoke"
            } else {
                "downgrade"
            },
            Some(&previous),
            200,
        );
        if scope.is_none() {
            self.access.retain(|a| a.device != device_id);
        }
        Ok(())
    }

    fn view(&mut self) -> Value {
        self.expire();
        let devices: Vec<Value> = self
            .id
            .as_ref()
            .map(|id| {
                id.devices
                    .iter()
                    .map(|d| {
                        json!({
                            "id": d.id,
                            "name": d.name,
                            "permissions": d.permissions,
                            "expires": d.expires,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({"remote":self.remote.as_ref().map(remote::Desk::status),
            "can_manage":self.storage.is_ok(),"addresses":addresses(),"port":PORT,
            "running":self.active.is_some(),"lan_enabled":self.id.as_ref().is_some_and(|id|id.enabled),
            "error":self.storage.as_ref().err().map(String::as_str)
                .or_else(|| self.remote.as_ref().and_then(remote::Desk::clock_warning))
                .or(self.warning.as_deref()),
            "ip":self.id.as_ref().map(|id|id.ip),"host":self.id.as_ref().map(|id|&id.host),
            "ticket":self.ticket.as_ref().map(|t|t.expires),
            "pending":self.pending.as_ref().map(|p|json!({"id":p.request_id,"name":p.name,"code":p.code})),
            "max_devices":MAX_DEVICES,
            "devices":devices,
            "device":devices.last().cloned()})
    }
}

fn qr_image(bytes: &[u8], expires: i64) -> Result<Value, String> {
    let qr = qrcode::QrCode::new(bytes).map_err(|_| "配对码生成失败")?;
    let pixels: String = qr
        .to_colors()
        .iter()
        .map(|c| if *c == qrcode::Color::Dark { '1' } else { '0' })
        .collect();
    Ok(json!({"pixels":pixels,"expires":expires}))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Manage {
    Status,
    RemoteConfigure {
        url: String,
    },
    RemoteEnable,
    RemoteDisable,
    RemotePair,
    RemoteCancel,
    RemoteDecide {
        request: String,
        code: String,
        approve: bool,
        tasks: bool,
        accounts: bool,
    },
    RemoteChange {
        device: String,
        scope: Option<String>,
    },
    Enable {
        ip: Ipv4Addr,
        host: String,
    },
    Disable,
    Pair,
    Cancel,
    Decide {
        request: String,
        approve: bool,
        tasks: bool,
        accounts: bool,
    },
    Revoke {
        device: String,
    },
    Downgrade {
        device: String,
        scope: String,
    },
}

// Keep this operation out of Manage, which is also exposed to paired phones.
#[tauri::command]
pub(crate) async fn grant_mobile_tasks(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, MobileAccess>,
    device: String,
    remote: bool,
) -> Result<Value, String> {
    if window.label() != "main" {
        return Err("仅限桌面主窗口".into());
    }
    let service = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let mut hub = service.0.lock().map_err(|_| "手机访问不可用")?;
        hub.grant_tasks(&device, remote)?;
        Ok(hub.view())
    })
    .await
    .map_err(|_| "手机授权失败".to_string())?
}

#[tauri::command]
pub(crate) async fn mobile_access(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, MobileAccess>,
    command: Manage,
) -> Result<Value, String> {
    if window.label() != "main" {
        return Err("仅限桌面主窗口".into());
    }
    let service = state.inner().clone();
    if matches!(command, Manage::RemotePair) {
        use tauri::Emitter;
        let rx = service
            .0
            .lock()
            .map_err(|_| "手机访问不可用")?
            .remote_qr(Arc::new(move || {
                let _ = window.emit("remote-pending", ());
            }))?;
        return tokio::time::timeout(Duration::from_secs(9), rx)
            .await
            .map_err(|_| "登记超时，请重试")?
            .map_err(|_| "登记已中断，请重新生成".into());
    }
    tokio::task::spawn_blocking(move || service.manage(command))
        .await
        .map_err(|_| "手机访问操作失败".to_string())?
}

impl MobileAccess {
    fn manage(&self, command: Manage) -> Result<Value, String> {
        let mut hub = self.0.lock().map_err(|_| "手机访问不可用")?;
        if !matches!(command, Manage::Status) {
            hub.storage.as_ref().map_err(Clone::clone)?;
        }
        match command {
            Manage::Status => (),
            Manage::RemoteEnable => hub.remote_start(self.clone())?,
            Manage::RemoteConfigure { .. }
            | Manage::RemoteDisable
            | Manage::RemoteCancel
            | Manage::RemoteDecide { .. }
            | Manage::RemoteChange { .. }
            | Manage::RemotePair => hub.remote_command(command)?,
            Manage::Enable { ip, host } => hub.start(ip, &host, self.clone())?,
            Manage::Disable => hub.stop()?,
            Manage::Pair => return hub.qr(),
            Manage::Cancel => {
                hub.ticket = None;
                hub.pending = None;
            }
            Manage::Decide {
                request,
                approve,
                tasks,
                accounts,
            } => hub.decide(&request, approve, tasks, accounts)?,
            Manage::Revoke { device } => hub.change(&device, None)?,
            Manage::Downgrade { device, scope } => hub.change(&device, Some(&scope))?,
        }
        Ok(hub.view())
    }
}
