//! The relay provides ordered bytes only. Both peers enforce the same handshake
//! and framing before admitting even a pairing or identity message.
use crate::mobile_protocol::transport::{
    Control, Message, MAX_BUFFER, MAX_DATA, MAX_REMAINING, VERSION,
};
use rustls::{
    pki_types::{CertificateDer, ServerName, UnixTime},
    Connection,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    sync::Arc,
};

pub(crate) const NAME: &str = "desktop.harness.invalid";
const ALPN: &[u8] = b"harness-remote/2";
const MAX_CONTROL_FRAME: usize = 8192;
pub(crate) type Result<T> = std::result::Result<T, &'static str>;
pub(crate) const INVALID: &str = "invalid";
pub(crate) const TLS: &str = "certificate";

pub(crate) fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
pub(crate) fn hash(s: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(s))
}
pub(crate) fn random<const N: usize>() -> Result<String> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|_| INVALID)?;
    Ok(b.iter().map(|v| format!("{v:02x}")).collect())
}

#[cfg(any(target_os = "android", debug_assertions, test))]
mod client {
    use super::*;
    use rustls::{
        client::{danger::*, WebPkiServerVerifier},
        crypto::ring::default_provider,
        DigitallySignedStruct, Error, SignatureScheme,
    };
    use x509_parser::prelude::*;
    #[derive(Debug)]
    struct Pin(String);
    impl ServerCertVerifier for Pin {
        fn verify_server_cert(
            &self,
            leaf: &CertificateDer<'_>,
            chain: &[CertificateDer<'_>],
            name: &ServerName<'_>,
            ocsp: &[u8],
            now: UnixTime,
        ) -> std::result::Result<ServerCertVerified, Error> {
            let bad = || {
                Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)
            };
            if !chain.is_empty() || hash(leaf) != self.0 || name.to_str() != NAME {
                return Err(bad());
            }
            let (tail, cert) = parse_x509_certificate(leaf).map_err(|_| bad())?;
            let san = cert
                .subject_alternative_name()
                .map_err(|_| bad())?
                .ok_or_else(bad)?;
            let eku = cert
                .extended_key_usage()
                .map_err(|_| bad())?
                .ok_or_else(bad)?
                .value;
            let usage = cert.key_usage().map_err(|_| bad())?.ok_or_else(bad)?.value;
            if !tail.is_empty()
                || cert.subject() != cert.issuer()
                || cert.is_ca()
                || san.value.general_names != [GeneralName::DNSName(NAME)]
                || usage.flags != 1
                || !eku.server_auth
                || eku.client_auth
                || eku.any
                || eku.code_signing
                || eku.email_protection
                || eku.time_stamping
                || eku.ocsp_signing
                || !eku.other.is_empty()
                || !cert
                    .validity()
                    .is_valid_at(ASN1Time::from_timestamp(now.as_secs() as i64).map_err(|_| bad())?)
            {
                return Err(bad());
            }
            cert.verify_signature(None).map_err(|_| bad())?;
            let mut roots = rustls::RootCertStore::empty();
            roots.add(leaf.clone().into_owned())?;
            WebPkiServerVerifier::builder_with_provider(
                Arc::new(roots),
                Arc::new(default_provider()),
            )
            .build()
            .map_err(|_| bad())?
            .verify_server_cert(leaf, chain, name, ocsp, now)
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, Error> {
            Err(Error::General("TLS 1.3 required".into()))
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            cert: &CertificateDer<'_>,
            sig: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, Error> {
            rustls::crypto::verify_tls13_signature(
                m,
                cert,
                sig,
                &default_provider().signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }
    impl Pipe {
        pub(crate) fn client(pin: &str) -> Result<Self> {
            if !hex(pin, 64) {
                return Err(TLS);
            }
            let mut config = rustls::ClientConfig::builder_with_provider(default_provider().into())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| TLS)?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Pin(pin.into())))
                .with_no_client_auth();
            config.alpn_protocols = vec![ALPN.to_vec()];
            config.resumption = rustls::client::Resumption::disabled();
            config.enable_early_data = false;
            Ok(Self::new(
                rustls::ClientConnection::new(
                    config.into(),
                    ServerName::try_from(NAME).map_err(|_| TLS)?,
                )
                .map_err(|_| TLS)?
                .into(),
            ))
        }
    }
}

pub(crate) struct Pipe {
    tls: Connection,
    plain: Vec<u8>,
    tx: u64,
    rx: u64,
}
impl Pipe {
    fn new(mut tls: Connection) -> Self {
        tls.set_buffer_limit(Some(MAX_BUFFER));
        Self {
            tls,
            plain: vec![],
            tx: 0,
            rx: 0,
        }
    }
    #[cfg(desktop)]
    pub(crate) fn server(cert: &[u8], key: &[u8]) -> Result<Self> {
        let mut config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| TLS)?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.to_vec().into()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.to_vec()).into(),
        )
        .map_err(|_| TLS)?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.max_early_data_size = 0;
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        Ok(Self::new(
            rustls::ServerConnection::new(config.into())
                .map_err(|_| TLS)?
                .into(),
        ))
    }
    pub(crate) fn verified(&self) -> bool {
        !self.tls.is_handshaking()
            && self.tls.alpn_protocol() == Some(ALPN)
            && self.tls.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_3)
            && self.tls.handshake_kind() == Some(rustls::HandshakeKind::Full)
    }
    pub(crate) fn feed(&mut self, mut input: &[u8]) -> Result<()> {
        if input.is_empty() || input.len() > MAX_DATA {
            return Err(INVALID);
        }
        while !input.is_empty() {
            if self.tls.read_tls(&mut input).map_err(|_| TLS)? == 0 {
                return Err(TLS);
            }
            let state = self.tls.process_new_packets().map_err(|_| TLS)?;
            if state.peer_has_closed() || (!self.tls.is_handshaking() && !self.verified()) {
                return Err(TLS);
            }
            let n = state.plaintext_bytes_to_read();
            if n > 0 {
                if !self.verified() || self.plain.len() + n > MAX_REMAINING + 4 {
                    return Err(INVALID);
                }
                let at = self.plain.len();
                self.plain.resize(at + n, 0);
                self.tls
                    .reader()
                    .read_exact(&mut self.plain[at..])
                    .map_err(|_| TLS)?;
            }
        }
        Ok(())
    }
    pub(crate) fn drain(&mut self) -> Result<Vec<u8>> {
        let mut out = vec![];
        while self.tls.wants_write() {
            if self.tls.write_tls(&mut out).map_err(|_| TLS)? == 0 {
                return Err(TLS);
            }
        }
        Ok(out)
    }
    pub(crate) fn read(&mut self) -> Result<Option<(Message, Vec<u8>)>> {
        if self.plain.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.plain[..4].try_into().unwrap()) as usize;
        if !(2..=MAX_REMAINING).contains(&len) {
            return Err(INVALID);
        }
        if self.plain.len() < len + 4 {
            return Ok(None);
        }
        let (m, b) = Message::decode(&self.plain[..len + 4]).map_err(|_| INVALID)?;
        if len + 4 > MAX_CONTROL_FRAME && !matches!(m, Message::Req(_) | Message::Res(_)) {
            return Err(INVALID);
        }
        let seq = match &m {
            Message::Req(r) => r.seq,
            Message::Res(r) => r.seq,
            Message::PairBegin(c)
            | Message::PairPending(c)
            | Message::PairGrant(c)
            | Message::Activate(c)
            | Message::Active(c)
            | Message::Close(c) => c.seq,
            _ => return Err(INVALID),
        };
        if seq != self.rx + 1 {
            return Err(INVALID);
        }
        self.rx = seq;
        let body = b.to_vec();
        self.plain.drain(..len + 4);
        Ok(Some((m, body)))
    }
    pub(crate) fn send(
        &mut self,
        rid: &str,
        msg: impl FnOnce(Control) -> Message,
        data: &impl Serialize,
    ) -> Result<()> {
        self.send_bytes(rid, msg, &serde_json::to_vec(data).map_err(|_| INVALID)?)
    }
    pub(crate) fn send_bytes(
        &mut self,
        rid: &str,
        msg: impl FnOnce(Control) -> Message,
        body: &[u8],
    ) -> Result<()> {
        if !self.verified() {
            return Err(TLS);
        }
        self.tx += 1;
        let m = msg(Control {
            v: VERSION,
            seq: self.tx,
            rid: rid.to_owned(),
        });
        let bytes = m.encode(body).map_err(|_| INVALID)?;
        if bytes.len() > MAX_CONTROL_FRAME && !matches!(m, Message::Req(_) | Message::Res(_)) {
            return Err(INVALID);
        }
        self.tls.writer().write_all(&bytes).map_err(|_| TLS)
    }
    pub(crate) fn code(
        &self,
        instance: &str,
        room: &str,
        request: &str,
        token_hash: &str,
        phone: &str,
        desktop: &str,
    ) -> Result<String> {
        if !self.verified() {
            return Err(TLS);
        }
        let mut ctx = Sha256::new();
        // Canonical wire representation: ASCII version and lower-case hex fields.
        for field in ["2", instance, room, request, token_hash, phone, desktop] {
            ctx.update((field.len() as u16).to_be_bytes());
            ctx.update(field.as_bytes());
        }
        let key = self
            .tls
            .export_keying_material(
                [0u8; 32],
                b"EXPORTER-Harness-Pair-v2",
                Some(&ctx.finalize()),
            )
            .map_err(|_| TLS)?;
        Ok(format!(
            "{:06}",
            u32::from_be_bytes(key[..4].try_into().unwrap()) % 1_000_000
        ))
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scan {
    pub v: u8,
    pub relay_url: String,
    pub room: String,
    pub route_ticket: String,
    pub instance_id: String,
    pub fingerprint: String,
    pub token: String,
    pub expires: i64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Begin {
    pub instance_id: String,
    pub token: String,
    pub nonce: String,
    pub name: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pending {
    pub request_id: String,
    pub nonce: String,
    pub remaining: u64,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub request_id: String,
    pub grant_id: String,
    pub device_id: String,
    pub credential: String,
    pub route_ticket: String,
    pub activate_by: i64,
    pub expires: i64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof {
    pub grant_id: String,
    pub device_id: String,
    pub credential: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Active {
    pub grant_id: String,
    pub device_id: String,
}
#[cfg(any(target_os = "android", debug_assertions, test))]
pub(crate) mod phone;
