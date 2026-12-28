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
        // Extensions consume sequence numbers but never reach pairing or RPC.
        // Drain once, leaving a partial frame for the next TLS record.
        let mut consumed = 0;
        let mut result = None;
        while self.plain.len() - consumed >= 4 {
            let pending = &self.plain[consumed..];
            let len = u32::from_be_bytes(pending[..4].try_into().unwrap()) as usize;
            if !(2..=MAX_REMAINING).contains(&len) {
                return Err(INVALID);
            }
            if pending.len() < len + 4 {
                break;
            }
            let (m, b) = Message::decode(&pending[..len + 4]).map_err(|_| INVALID)?;
            if len + 4 > MAX_CONTROL_FRAME
                && !matches!(
                    m,
                    Message::Req(_) | Message::Res(_) | Message::Ignored { request: true, .. }
                )
            {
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
                | Message::Ignored { control: c, .. }
                | Message::Close(c) => c.seq,
                _ => return Err(INVALID),
            };
            if self.rx.checked_add(1) != Some(seq) {
                return Err(INVALID);
            }
            self.rx = seq;
            consumed += len + 4;
            if !matches!(m, Message::Ignored { .. }) {
                result = Some((m, b.to_vec()));
                break;
            }
        }
        self.plain.drain(..consumed);
        Ok(result)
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

#[cfg(all(test, desktop))]
mod tests {
    use super::*;
    use crate::mobile_protocol::transport::Op;

    fn frame(kind: &str, seq: u64, extra: &str, body: &[u8]) -> Vec<u8> {
        let meta = format!(
            r#"{{"type":"{kind}","v":{VERSION},"seq":{seq},"rid":"00112233445566778899aabbccddeeff"{extra}}}"#
        );
        let mut bytes = ((2 + meta.len() + body.len()) as u32)
            .to_be_bytes()
            .to_vec();
        bytes.extend((meta.len() as u16).to_be_bytes());
        bytes.extend(meta.as_bytes());
        bytes.extend(body);
        bytes
    }

    #[test]
    fn pipe_consumes_extensions_before_a_known_request_and_fragmented_response() {
        let mut pipe = Pipe::client(&"0".repeat(64)).unwrap();
        let known = frame("REQ", 3, r#","op":"tasks""#, b"request");
        // Even an embedded valid frame in the ignored body is never routed.
        pipe.plain.extend(frame("FUTURE", 1, "", &known));
        pipe.plain
            .extend(frame("REQ", 2, r#","op":"new-op""#, &known));
        pipe.plain.extend(known);
        pipe.plain.extend(frame("FUTURE", 4, "", &[]));
        let response = frame("RES", 5, r#","status":200"#, b"response");
        pipe.plain.extend(&response[..7]);
        let (message, body) = pipe.read().unwrap().unwrap();
        assert!(matches!(message, Message::Req(req) if req.op == Op::Tasks && req.seq == 3));
        assert_eq!(body, b"request");
        assert!(pipe.read().unwrap().is_none());
        assert_eq!(pipe.rx, 4);
        pipe.plain.extend(&response[7..]);
        let (message, body) = pipe.read().unwrap().unwrap();
        assert!(matches!(message, Message::Res(res) if res.seq == 5));
        assert_eq!(body, b"response");
        assert!(pipe.read().unwrap().is_none());
    }

    #[test]
    fn pipe_rejects_invalid_extensions_and_malformed_known_operations() {
        let event = frame("FUTURE", 1, "", &[]);
        for bad in [
            frame("FUTURE", 2, "", &[]),
            [event.as_slice(), event.as_slice()].concat(),
            frame("FUTURE", 1, "", &[0; MAX_CONTROL_FRAME]),
            frame("REQ", 1, r#","op":"tasks","headers":{"Host":"bad"}"#, &[]),
            frame("REQ", 1, r#","op":"interrupt","params":[]"#, &[]),
        ] {
            let mut pipe = Pipe::client(&"0".repeat(64)).unwrap();
            pipe.plain = bad;
            assert!(matches!(pipe.read(), Err(INVALID)));
        }
    }
}
