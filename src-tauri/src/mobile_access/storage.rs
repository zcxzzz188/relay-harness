use super::*;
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
    pub device: Option<Device>,
}

impl Identity {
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
        serde_json::from_slice(&protect(&data, false)?)
            .map(Some)
            .map_err(|_| "手机配置无效".into())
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
pub(super) fn reopen(bytes: &[u8]) -> Identity {
    serde_json::from_slice(&protect(bytes, false).unwrap()).unwrap()
}
