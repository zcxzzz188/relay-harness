//! Shared outbound WSS transport. The probe never receives application frames.
#![allow(dead_code)]
use super::random_hex;
use crate::mobile_protocol::transport::{Kind, Outer, MAX_BUFFER, OUTER_HEADER};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use futures_util::{SinkExt, StreamExt};
use hyper_util::client::proxy::matcher::Matcher;
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde::Serialize;
#[cfg(test)]
use std::net::SocketAddr;
use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{lookup_host, TcpStream},
    time::timeout,
};
use tokio_rustls::{client::TlsStream, rustls, TlsConnector};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Error, Message},
    WebSocketStream,
};

pub(super) type Socket = WebSocketStream<TlsStream<TcpStream>>;
const PATH: &str = "/relay/v2";
const DEADLINE: Duration = Duration::from_secs(8);
const PING: Duration = Duration::from_secs(25);
// The relay rejects future iat and caps remaining lifetime on every snapshot.
// Move both ends back together so neither the signed TTL nor expiry grows.
pub(super) const CLOCK_MARGIN: i64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Config,
    Signing,
    Dns,
    Proxy,
    ProxyAuth,
    Tcp,
    Tls,
    Upgrade(u16),
    Limited,
    DesktopOffline,
    Timeout,
    Closed,
    Protocol,
}
type Result<T> = std::result::Result<T, Failure>;

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    Desktop,
    Candidate,
    Device,
}

#[derive(Serialize)]
struct Claims<'a> {
    v: u8,
    aud: &'a str,
    room: &'a str,
    role: Role,
    jti: String,
    iat: i64,
    exp: i64,
    generation: u64,
}

pub(super) struct Ticket {
    pub(super) token: String,
    role: Role,
    pub(super) id: String,
    pub(super) expires: i64,
    generation: u64,
}

pub(super) struct Signer(EcdsaKeyPair);

impl Signer {
    pub(super) fn generate() -> Result<Vec<u8>> {
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map(|key| key.as_ref().to_vec())
            .map_err(|_| Failure::Signing)
    }

    pub(super) fn restore(der: &[u8]) -> Result<Self> {
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der, &SystemRandom::new())
            .map(Self)
            .map_err(|_| Failure::Signing)
    }
    pub(super) fn ephemeral() -> Result<Self> {
        let rng = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let der = EcdsaKeyPair::generate_pkcs8(alg, &rng).map_err(|_| Failure::Signing)?;
        Ok(Self(
            EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &rng).map_err(|_| Failure::Signing)?,
        ))
    }

    pub(super) fn public_key(&self) -> String {
        B64.encode(self.0.public_key().as_ref())
    }

    pub(super) fn issue_at(
        &self,
        host: &str,
        room: &str,
        role: Role,
        generation: u64,
        desktop_now: i64,
    ) -> Result<Ticket> {
        let iat = desktop_now
            .checked_sub(CLOCK_MARGIN)
            .ok_or(Failure::Config)?;
        let limit = match role {
            Role::Desktop => 60,
            Role::Candidate => super::PAIR_SECONDS as i64,
            Role::Device => super::DEVICE_SECONDS,
        };
        if room.len() != 32
            || !room
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            || (role == Role::Desktop) != (generation > 0)
            || generation > (1 << 53) - 1
            || iat <= 0
        {
            return Err(Failure::Config);
        }
        self.sign(Claims {
            v: 2,
            aud: host,
            room,
            role,
            jti: random_hex::<16>().map_err(|_| Failure::Signing)?,
            iat,
            exp: iat.checked_add(limit).ok_or(Failure::Config)?,
            generation,
        })
    }

    fn sign(&self, c: Claims<'_>) -> Result<Ticket> {
        let body = B64.encode(serde_json::to_vec(&c).map_err(|_| Failure::Signing)?);
        let input = format!("eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.{body}");
        let signature = self
            .0
            .sign(&SystemRandom::new(), input.as_bytes())
            .map_err(|_| Failure::Signing)?;
        Ok(Ticket {
            token: format!("{input}.{}", B64.encode(signature.as_ref())),
            role: c.role,
            id: c.jti,
            expires: c.exp,
            generation: c.generation,
        })
    }
}

pub(super) enum Proxy {
    Direct,
    System,
    Connect(String, u16),
}

#[cfg(windows)]
fn windows_proxy(uri: &hyper::Uri) -> Result<Option<(String, u16)>> {
    // Keep HTTPS_PROXY > enabled ProxyServer > ALL_PROXY. Never let a bad
    // entry fall through to a different proxy or to the destination.
    fn env(name: &str) -> Result<Option<String>> {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(|v| v.into_string().map_err(|_| Failure::Proxy))
            .transpose()
    }
    let settings = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .and_then(|key| key.get_u32("ProxyEnable").map(|enabled| (key, enabled)));
    let manual = match settings {
        Ok((key, enabled)) if enabled != 0 => Some(key),
        Ok(_) => None,
        // A missing key/value is normal on a machine without manual settings.
        Err(e) if e.code().0 as u32 == 0x80070002 => None,
        Err(_) => return Err(Failure::Proxy),
    };
    let server = if let Some(value) = env("HTTPS_PROXY")? {
        value
    } else if let Some(key) = &manual {
        key.get_string("ProxyServer").map_err(|_| Failure::Proxy)?
    } else if let Some(value) = env("ALL_PROXY")? {
        value
    } else {
        return Ok(None);
    };
    let bypass = env("NO_PROXY")?;
    if bypass.is_none() {
        if let Some(rules) = manual.and_then(|key| key.get_string("ProxyOverride").ok()) {
            if windows_bypass(uri.host().ok_or(Failure::Config)?, &rules) {
                return Ok(None);
            }
        }
    }
    select_https_proxy(uri, &server, bypass.as_deref().unwrap_or_default())
}

// The relay host is always a validated, lowercase, multi-label DNS name.
// Don't broaden a Windows wildcard to include the parent domain.
#[cfg(any(windows, test))]
fn windows_bypass(host: &str, rules: &str) -> bool {
    rules.split(';').any(|rule| {
        let rule = rule.trim().to_ascii_lowercase();
        let rule = rule.strip_suffix(":443").unwrap_or(&rule);
        rule == "*"
            || rule == host
            || rule.strip_prefix("*.").is_some_and(|domain| {
                host.strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            })
    })
}

#[cfg(any(windows, test))]
fn select_https_proxy(
    uri: &hyper::Uri,
    server: &str,
    bypass: &str,
) -> Result<Option<(String, u16)>> {
    // Match exclusions independently, so an invalid proxy cannot look like a bypass.
    if Matcher::builder()
        .https("http://proxy.invalid")
        .no(bypass)
        .build()
        .intercept(uri)
        .is_none()
    {
        return Ok(None);
    }
    let mut address = server.trim().trim_end_matches(';').trim_end();
    if address.contains(['=', ';']) {
        let mut https = address
            .split(';')
            .filter_map(|entry| entry.split_once('='))
            .filter(|(key, _)| key.trim().eq_ignore_ascii_case("https"));
        address = https.next().ok_or(Failure::Proxy)?.1.trim();
        if https.next().is_some() {
            return Err(Failure::Proxy);
        }
    }
    // HTTPS identifies the destination. The tunnel itself uses plain HTTP CONNECT.
    if let Some((scheme, rest)) = address.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(Failure::Proxy);
        }
        address = rest.strip_suffix('/').unwrap_or(rest);
    }
    let authority: axum::http::uri::Authority = address.parse().map_err(|_| Failure::Proxy)?;
    let host = authority.host();
    if host.is_empty() || address.contains(['@', '=']) {
        return Err(Failure::Proxy);
    }
    let port = if address == host {
        80
    } else {
        if !address[host.len()..].starts_with(':') {
            return Err(Failure::Proxy);
        }
        authority
            .port_u16()
            .filter(|p| *p != 0)
            .ok_or(Failure::Proxy)?
    };
    let host = if host.starts_with('[') {
        host[1..host.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| Failure::Proxy)?
            .to_string()
    } else {
        if !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return Err(Failure::Proxy);
        }
        host.to_owned()
    };
    Ok(Some((host, port)))
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !matches!(a, 0 | 10 | 127 | 224..=255)
                && !matches!(
                    (a, b),
                    (100, 64..=127) | (169, 254) | (172, 16..=31) | (192, 168) | (198, 18..=19)
                )
                && !matches!(
                    (a, b, c),
                    (192, 0, 0 | 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
                )
        }
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            (0x2000..0x4000).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|s| {
            (1..=63).contains(&s.len())
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .unwrap()
            .bytes()
            .all(|c| c.is_ascii_lowercase())
        && ![
            ".localhost",
            ".local",
            ".internal",
            ".lan",
            ".home",
            ".arpa",
            ".test",
            ".invalid",
            ".example",
            ".onion",
        ]
        .iter()
        .any(|s| host.ends_with(s))
}

pub(super) struct Endpoint {
    host: String,
    proxy: Proxy,
    #[cfg(test)]
    local: Option<(SocketAddr, rustls::pki_types::CertificateDer<'static>)>,
}

impl Endpoint {
    pub(super) fn new(url: &str, trusted_host: &str, proxy: Proxy) -> Result<Self> {
        if !valid_host(trusted_host)
            || (url != format!("wss://{trusted_host}{PATH}")
                && url != format!("wss://{trusted_host}:443{PATH}"))
        {
            return Err(Failure::Config);
        }
        Ok(Self {
            host: trusted_host.to_owned(),
            proxy,
            #[cfg(test)]
            local: None,
        })
    }

    fn proxy(&self) -> Result<Option<(String, u16)>> {
        match &self.proxy {
            Proxy::Direct => Ok(None),
            Proxy::Connect(host, port) => Ok(Some((host.clone(), *port))),
            Proxy::System => {
                let uri = format!("https://{}{PATH}", self.host)
                    .parse()
                    .map_err(|_| Failure::Config)?;
                #[cfg(windows)]
                return windows_proxy(&uri);
                #[cfg(not(windows))]
                {
                    let Some(target) = Matcher::from_system().intercept(&uri) else {
                        return Ok(None);
                    };
                    let u = target.uri();
                    if u.scheme_str() != Some("http") || target.basic_auth().is_some() {
                        return Err(Failure::Proxy);
                    }
                    Ok(Some((
                        u.host().ok_or(Failure::Proxy)?.to_owned(),
                        u.port_u16().unwrap_or(80),
                    )))
                }
            }
        }
    }

    async fn dial(&self) -> Result<TcpStream> {
        if let Some((proxy, port)) = self.proxy()? {
            let mut s = TcpStream::connect((proxy.as_str(), port))
                .await
                .map_err(|_| Failure::Proxy)?;
            let host = &self.host;
            let connect = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n");
            s.write_all(connect.as_bytes())
                .await
                .map_err(|_| Failure::Proxy)?;
            let mut buf = [0u8; 8192];
            let mut n = 0;
            loop {
                let read = s.read(&mut buf[n..]).await.map_err(|_| Failure::Proxy)?;
                if read == 0 {
                    return Err(Failure::Proxy);
                }
                let start = n.saturating_sub(3);
                n += read;
                // A 407 and its body can arrive in one read, or the delimiter can split.
                if buf[start..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let line = buf[..n].split(|b| *b == b'\r').next().unwrap();
            let mut fields = line.split(|b| *b == b' ');
            match (fields.next(), fields.next()) {
                (Some(b"HTTP/1.0" | b"HTTP/1.1"), Some(b"200")) => return Ok(s),
                (Some(b"HTTP/1.0" | b"HTTP/1.1"), Some(b"407")) => return Err(Failure::ProxyAuth),
                _ => return Err(Failure::Proxy),
            }
        }
        #[cfg(test)]
        if let Some((addr, _)) = &self.local {
            assert!(addr.ip().is_loopback());
            return TcpStream::connect(addr).await.map_err(|_| Failure::Tcp);
        }
        let addresses: Vec<_> = lookup_host((self.host.as_str(), 443))
            .await
            .map_err(|_| Failure::Dns)?
            .collect();
        if addresses.is_empty() || addresses.iter().any(|addr| !public_ip(addr.ip())) {
            return Err(Failure::Dns);
        }
        // Dial only the checked addresses. Do not ask the resolver a second time.
        TcpStream::connect(addresses.as_slice())
            .await
            .map_err(|_| Failure::Tcp)
    }

    async fn upgrade(&self, token: &str) -> Result<Socket> {
        let tcp = self.dial().await?;
        let mut roots = rustls::RootCertStore::empty();
        #[cfg(test)]
        if let Some((_, cert)) = &self.local {
            roots.add(cert.clone()).map_err(|_| Failure::Tls)?;
        }
        if roots.is_empty() {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| Failure::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = self.host.clone().try_into().map_err(|_| Failure::Config)?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .map_err(|_| Failure::Tls)?;
        let mut request = format!("wss://{}{PATH}", self.host)
            .into_client_request()
            .map_err(|_| Failure::Config)?;
        if !token.is_empty() {
            let mut value = hyper::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Failure::Config)?;
            value.set_sensitive(true);
            request.headers_mut().insert("authorization", value);
        }
        let max = Some(OUTER_HEADER + crate::mobile_protocol::transport::MAX_DATA);
        let cfg = WebSocketConfig::default()
            .max_message_size(max)
            .max_frame_size(max)
            .max_write_buffer_size(MAX_BUFFER);
        let (socket, response) = client_async_with_config(request, tls, Some(cfg))
            .await
            .map_err(|e| match e {
                Error::Http(res) => match res.status().as_u16() {
                    429 => Failure::Limited,
                    503 if res
                        .headers()
                        .get("Relay-Error")
                        .is_some_and(|v| v == "DESKTOP_OFFLINE") =>
                    {
                        Failure::DesktopOffline
                    }
                    status => Failure::Upgrade(status),
                },
                _ => Failure::Upgrade(0),
            })?;
        if response.headers().contains_key("sec-websocket-extensions") {
            return Err(Failure::Protocol);
        }
        Ok(socket)
    }
}

#[derive(Serialize)]
struct Registration<'a> {
    generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    route_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<i64>,
}

pub(super) struct ProbeDesktop {
    pub(super) socket: Socket,
    generation: u64,
    pub(super) connected_in: Duration,
}

#[derive(Debug)]
pub(super) struct ConnectFailure {
    pub(super) stage: Failure,
    pub(super) elapsed: Duration,
}

impl ProbeDesktop {
    pub(super) async fn connect(
        endpoint: &Endpoint,
        ticket: &Ticket,
    ) -> std::result::Result<Self, ConnectFailure> {
        let start = Instant::now();
        let failed = |stage| ConnectFailure {
            stage,
            elapsed: start.elapsed(),
        };
        if ticket.role != Role::Desktop {
            return Err(failed(Failure::Config));
        }
        let socket = timeout(Duration::from_secs(16), endpoint.upgrade(&ticket.token))
            .await
            .unwrap_or(Err(Failure::Timeout))
            .map_err(failed)?;
        Ok(Self {
            socket,
            generation: ticket.generation,
            connected_in: start.elapsed(),
        })
    }

    // None revokes a slot. A reconnect starts with no registered routes.
    pub(super) async fn register(&mut self, role: Role, ticket: Option<&Ticket>) -> Result<()> {
        if ticket.is_some_and(|t| t.role != role) {
            return Err(Failure::Config);
        }
        let mut channel_id = [0; 16];
        channel_id[15] = match role {
            Role::Candidate => 1,
            Role::Device => 2,
            _ => return Err(Failure::Config),
        };
        let payload = serde_json::to_vec(&Registration {
            generation: self.generation,
            route_id: ticket.map(|t| t.id.as_str()),
            expires: ticket.map(|t| t.expires),
        })
        .map_err(|_| Failure::Protocol)?;
        let frame = Outer {
            kind: Kind::Register,
            channel_id,
            payload: &payload,
        }
        .encode()
        .map_err(|_| Failure::Protocol)?;
        timeout(DEADLINE, async {
            self.socket
                .send(Message::Binary(frame.into()))
                .await
                .map_err(|_| Failure::Closed)?;
            loop {
                let msg = self.receive().await?;
                let f = Outer::decode(&msg).map_err(|_| Failure::Protocol)?;
                if f.kind == Kind::Ready && f.channel_id == channel_id && f.payload == payload {
                    return Ok(());
                }
                self.handle(&msg).await?;
            }
        })
        .await
        .map_err(|_| Failure::Timeout)?
    }

    async fn receive(&mut self) -> Result<Vec<u8>> {
        let mut waiting = false;
        loop {
            match timeout(PING, self.socket.next()).await {
                Err(_) if !waiting => {
                    self.socket
                        .send(Message::Ping(Default::default()))
                        .await
                        .map_err(|_| Failure::Closed)?;
                    waiting = true;
                }
                Err(_) => return Err(Failure::Timeout),
                Ok(Some(Ok(Message::Binary(bytes)))) => return Ok(bytes.to_vec()),
                Ok(Some(Ok(Message::Pong(_)))) => waiting = false,
                Ok(Some(Ok(Message::Ping(_)))) => continue,
                _ => return Err(Failure::Closed),
            }
        }
    }

    async fn handle(&mut self, bytes: &[u8]) -> Result<()> {
        let frame = Outer::decode(bytes).map_err(|_| Failure::Protocol)?;
        match frame.kind {
            Kind::Open => Ok(()),
            Kind::Data if frame.payload.len() == 20 && frame.payload.starts_with(b"HPR2") => self
                .socket
                .send(Message::Binary(bytes.to_vec().into()))
                .await
                .map_err(|_| Failure::Closed),
            _ => Err(Failure::Protocol),
        }
    }

    pub(super) async fn echo(&mut self) -> Result<()> {
        loop {
            let msg = self.receive().await?;
            self.handle(&msg).await?;
        }
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
pub(super) mod tests;
