use super::*;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Identity {
    pub ip: Ipv4Addr,
    pub host: String,
    pub id: String,
    pub cert: Vec<u8>,
    pub cert_expires: i64,
    key: Vec<u8>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<Device>,
    #[serde(default)]
    pub devices: Vec<Device>,
}

impl Identity {
    pub fn normalize(&mut self) {
        let wall = now();
        let mut ids = HashSet::new();
        self.devices.extend(self.device.take());
        self.devices.retain(|d| {
            d.expires > wall && ids.len() < MAX_DEVICES && ids.insert(d.id.clone())
        });
    }

    pub fn new(ip: Ipv4Addr, host: String) -> Result<Self, String> {
        let error = |_| "生成手机访问证书失败";
        let key = rcgen::KeyPair::generate().map_err(error)?;
        let mut names = vec![ip.to_string()];
        if host != names[0] {
            names.push(host.clone());
        }
        let mut params = rcgen::CertificateParams::new(names).map_err(error)?;
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::minutes(5);
        params.not_after = now + time::Duration::days(365);
        let cert = params.self_signed(&key).map_err(error)?;
        Ok(Self {
            ip,
            host,
            id: random_hex::<16>()?,
            cert: cert.der().to_vec(),
            cert_expires: params.not_after.unix_timestamp(),
            key: key.serialize_der(),
            enabled: true,
            device: None,
            devices: vec![],
        })
    }

    pub fn tls(&self) -> Result<tokio_rustls::TlsAcceptor, String> {
        use tokio_rustls::rustls::{self, pki_types::PrivatePkcs8KeyDer};
        let server = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| "TLS 配置失败")?
        .with_no_client_auth()
        .with_single_cert(
            vec![self.cert.clone().into()],
            PrivatePkcs8KeyDer::from(self.key.clone()).into(),
        )
        .map_err(|_| "手机访问证书或私钥不可用")?;
        Ok(tokio_rustls::TlsAcceptor::from(Arc::new(server)))
    }
}

#[cfg(windows)]
fn protect(data: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{Foundation::LocalFree, Security::Cryptography::*};
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().map_err(|_| "手机配置过大")?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // DPAPI is scoped to the current Windows user. The API allocates the output.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err("当前 Windows 用户无法保护或读取手机配置".into());
        }
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(bytes)
    }
}

#[cfg(not(windows))]
fn protect(_: &[u8], _: bool) -> Result<Vec<u8>, String> {
    Err("仅支持 Windows 桌面".into())
}

fn path() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("无法定位 Windows 本地应用目录")?;
    Ok(base.join("Harness").join("mobile.dpapi"))
}

// The identity is atomically replaced on save. Lock a stable sibling instead.
pub(super) enum Store {
    Locked {
        path: PathBuf,
        _lock: std::fs::File,
    },
    #[cfg(test)]
    Memory(Result<(), String>),
}

impl Store {
    // The existing sibling lock covers both modes. Never deserialize a LAN
    // identity as a remote one or migrate credentials between them.
    pub fn load_remote(&self) -> Result<Option<RemoteId>, String> {
        let path = match self {
            Self::Locked { path, .. } => path.with_extension("remote.dpapi"),
            #[cfg(test)]
            Self::Memory(_) => return Ok(None),
        };
        let bytes = match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("远程身份读取失败".into()),
            Ok(bytes) => bytes,
        };
        let mut id: RemoteId =
            serde_json::from_slice(&protect(&bytes, false)?).map_err(|_| "远程身份无效")?;
        id.normalize(now());
        Ok(Some(id))
    }

    pub fn save_remote(&self, id: &RemoteId) -> Result<(), String> {
        let path = match self {
            Self::Locked { path, .. } => path.with_extension("remote.dpapi"),
            #[cfg(test)]
            Self::Memory(r) => return r.clone(),
        };
        let bytes = protect(
            &serde_json::to_vec(id).map_err(|_| "远程身份编码失败")?,
            true,
        )?;
        let temp = path.with_extension("dpapi.tmp");
        let mut file = std::fs::File::create(&temp).map_err(|_| "远程身份保存失败")?;
        use std::io::Write;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| "远程身份保存失败")?;
        drop(file);
        std::fs::rename(temp, path).map_err(|_| "远程身份保存失败".into())
    }

    pub fn open() -> Result<Self, String> {
        Self::acquire(path()?)
    }

    #[cfg(windows)]
    pub fn acquire(path: PathBuf) -> Result<Self, String> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        let error = "无法打开手机访问管理锁，请检查本地目录权限";
        std::fs::create_dir_all(path.parent().ok_or(error)?).map_err(|_| error)?;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path.with_extension("lock"))
            .map_err(|e| {
                if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                    "手机访问由另一个窗口管理，请在该窗口操作"
                } else {
                    error
                }
            })?;
        Ok(Self::Locked { path, _lock: lock })
    }

    #[cfg(not(windows))]
    fn acquire(_: PathBuf) -> Result<Self, String> {
        Err("仅支持 Windows 桌面".into())
    }

    pub fn load(&self) -> Result<Option<Identity>, String> {
        let path = match self {
            Self::Locked { path, .. } => path,
            #[cfg(test)]
            Self::Memory(_) => return Ok(None),
        };
        let data = match std::fs::read(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("手机配置读取失败".into()),
            Ok(data) => data,
        };
        let mut id: Identity =
            serde_json::from_slice(&protect(&data, false)?).map_err(|_| "手机配置无效")?;
        id.normalize();
        Ok(Some(id))
    }

    pub fn save(&self, id: &Identity) -> Result<(), String> {
        let path = match self {
            Self::Locked { path, .. } => path,
            #[cfg(test)]
            Self::Memory(result) => return result.clone(),
        };
        let temp = path.with_extension("dpapi.tmp");
        std::fs::write(&temp, seal(id)?)
            .and_then(|_| std::fs::rename(temp, path))
            .map_err(|_| "手机访问配置保存失败".into())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Binding {
    pub device: Device,
    pub grant_id: String,
    pub route_id: String,
    pub activate_by: i64,
}

// Same future allowance as CLOCK_SKEW in the relay's snapshot validator.
const RELAY_CLOCK_SKEW: i64 = 15;

pub(super) fn pair_window_fits(expires: i64, wall: i64) -> bool {
    expires <= wall + PAIR_SECONDS as i64 + RELAY_CLOCK_SKEW
}

impl Binding {
    // A clock rollback can temporarily put a signed expiry outside the relay
    // window. Only use the upper bounds for publication, never for deletion.
    fn live_route(&self, wall: i64) -> bool {
        crate::remote_tls::hex(&self.route_id, 32) && self.device.expires > wall
    }

    fn live_candidate(&self, wall: i64) -> bool {
        self.live_route(wall)
            && self.activate_by > wall
            && self.activate_by <= self.device.expires
    }

    pub fn lifetime_fits(&self, wall: i64) -> bool {
        self.device.expires <= wall + DEVICE_SECONDS + RELAY_CLOCK_SKEW
    }

    pub fn valid_route(&self, wall: i64) -> bool {
        self.live_route(wall) && self.lifetime_fits(wall)
    }

    pub fn valid_candidate(&self, wall: i64) -> bool {
        self.live_candidate(wall)
            && self.lifetime_fits(wall)
            && pair_window_fits(self.activate_by, wall)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RemoteId {
    pub id: String,
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    pub cert_expires: i64,
    pub relay_url: String,
    pub host: String,
    pub room: String,
    pub signing: Vec<u8>,
    pub generation: u64,
    pub enabled: bool,
    pub candidate: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<Binding>,
    #[serde(default)]
    pub devices: Vec<Binding>,
}
impl RemoteId {
    pub fn normalize(&mut self, wall: i64) {
        if let Some(legacy) = self.active.take() {
            // A newer retirement must never be undone by a legacy active field.
            if !self.devices.iter().any(|b| b.device.id == legacy.device.id && b.device.expires > wall) {
                self.devices.push(legacy);
            }
        }
        self.devices.sort_by_key(|b| b.route_id.is_empty());
        let mut ids = HashSet::new();
        let mut routes = HashSet::new();
        self.devices.retain(|b| {
            if ids.len() >= MAX_DEVICES || ids.contains(&b.device.id) || b.device.expires <= wall {
                return false;
            }
            if !b.route_id.is_empty() && (!b.live_route(wall) || !routes.insert(b.route_id.clone())) {
                return false;
            }
            ids.insert(b.device.id.clone())
        });
        if self.candidate.as_ref().is_some_and(|b| {
            ids.len() >= MAX_DEVICES
                || ids.contains(&b.device.id)
                || routes.contains(&b.route_id)
                || !b.live_candidate(wall)
        }) {
            self.candidate = None;
        }
    }

    pub fn new(url: String, host: String) -> Result<Self, String> {
        let err = |_| "远程证书生成失败";
        let key = rcgen::KeyPair::generate().map_err(err)?;
        let mut params = rcgen::CertificateParams::new(vec![crate::remote_tls::NAME.to_string()])
            .map_err(err)?;
        let t = time::OffsetDateTime::now_utc();
        params.not_before = t - time::Duration::minutes(5);
        params.not_after = t + time::Duration::days(365);
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        let cert = params.self_signed(&key).map_err(err)?;
        Ok(Self {
            id: random_hex::<16>()?,
            cert: cert.der().to_vec(),
            key: key.serialize_der(),
            cert_expires: params.not_after.unix_timestamp(),
            relay_url: url,
            host,
            room: random_hex::<16>()?,
            signing: relay::Signer::generate().map_err(|_| "路由密钥生成失败")?,
            generation: 0,
            enabled: false,
            candidate: None,
            active: None,
            devices: vec![],
        })
    }
}

pub(super) fn seal(id: &Identity) -> Result<Vec<u8>, String> {
    protect(
        &serde_json::to_vec(id).map_err(|_| "手机配置编码失败")?,
        true,
    )
}

// Only callers with a server-generated device ID and a fixed operation label can audit.
pub(super) fn audit(operation: &'static str, device: Option<&Device>, result: u16) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let Ok(path) = path() else { return };
    let Ok(mut log) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path.with_extension("log"))
    else {
        return;
    };
    let id = device.map(|d| d.id.as_str()).unwrap_or("-");
    let _ = writeln!(log, "{} {id} {operation} {result}", now());
}

#[cfg(all(test, windows))]
pub(super) fn seal_legacy(value: &Value) -> Vec<u8> {
    protect(&serde_json::to_vec(value).unwrap(), true).unwrap()
}

#[cfg(all(test, windows))]
pub(super) fn reopen(bytes: &[u8]) -> Identity {
    let mut id: Identity = serde_json::from_slice(&protect(bytes, false).unwrap()).unwrap();
    id.normalize();
    id
}
