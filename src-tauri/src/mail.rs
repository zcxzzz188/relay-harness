use std::collections::HashSet;
use std::fs;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lettre::message::{
    header::ContentType, Attachment as MailAttachment, Mailbox, MultiPart, SinglePart,
};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use mailparse::{DispositionType, MailHeaderMap, ParsedMail};

use crate::models::{
    DispatchTask, DoneEmailAttachment, IncomingEmailAttachment, GMAIL_IMAP_HOST, GMAIL_IMAP_PORT,
    GMAIL_SMTP_HOST, GMAIL_SMTP_IMPLICIT_PORT, GMAIL_SMTP_PORT,
};
use crate::parser::{
    extract_session_name_hint, normalize_reply_subject, parse_dispatch_body, parse_dispatch_subject,
};

#[cfg(test)]
#[test]
fn reply_mail_routes_to_same_task_and_parses_explicit_takeover() {
    let raw = "From: user@example.com\r\nSubject: Re: [HARNESS] T103 DISPATCH\r\nMessage-ID: <new-followup@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n任务编号：T103\r\n操作：接手\r\n接手步骤：1\r\n发送方式：排队\r\n任务：继续，不放弃已有成果\r\n";
    let parsed = parse_explicit_protocol_email_bytes(raw.as_bytes(), "uid:1:2").unwrap();
    let ParsedDispatchEmail::Task { task, message_id, .. } = parsed else { panic!("reply was swallowed"); };
    assert_eq!(task.task_id, "T103");
    assert_eq!(message_id.as_deref(), Some("<new-followup@example.com>"));
    assert!(task.takeover.is_some());
}

#[derive(Debug, Clone)]
pub struct FailedDispatchEmail {
    pub sender: String,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub uncertain_origin: bool,
    pub supplemented_ids: Vec<String>,
    pub task_id: String,
    pub subject: String,
    pub error: String,
    pub session_name: Option<String>,
    pub uid_key: String,
    pub message_id: Option<String>,
    pub reply_to: Option<String>,
    pub email_id: String,
    pub raw_body: String,
    /// Current-line offset and text of each separately bounded quotation.
    pub quotes: Vec<(usize, String)>,
    pub body_preview: String,
    pub raw_attachments: Vec<IncomingEmailAttachment>,
}

#[derive(Debug, Clone)]
pub enum ParsedDispatchEmail {
    /// Non-HARNESS or non-DISPATCH `[HARNESS]` email (e.g. DONE).
    Ignored {
        message_id: Option<String>,
        record_message_id: bool,
    },
    Task {
        task: DispatchTask,
        source: Option<Box<FailedDispatchEmail>>,
        message_id: Option<String>,
    },
    Failed(FailedDispatchEmail),
    Semantic { mail: FailedDispatchEmail },
}

#[derive(Debug, Clone)]
pub enum RoutedDispatchEmail {
    Ignored { message_id: Option<String>, record_message_id: bool },
    FastControl { task: DispatchTask, mail: FailedDispatchEmail },
    Protocol(FailedDispatchEmail),
    Incoming(FailedDispatchEmail),
}

#[derive(Clone,Default)]
pub(crate) struct PollFilter {
    pub rules_only: bool,
    pub baseline: Option<crate::config::MailBaseline>,
    pub done_ids: HashSet<String>,
    pub processed:HashSet<String>,
    pub failed:HashSet<String>,
    pub technical:HashSet<String>,
    pub in_flight:HashSet<String>,
}
pub(crate) fn unnumbered_dispatch(subject: &str) -> bool {
    subject.trim() == "[HARNESS] DISPATCH"
}

pub(crate) fn dispatch_subject(subject: &str) -> bool {
    unnumbered_dispatch(subject)
        || parse_dispatch_subject(subject).is_some_and(|id| subject.trim() == format!("[HARNESS] {id} DISPATCH"))
}

fn dispatch_headers(raw: &[u8]) -> Result<bool,String> {
    let (headers, _) = mailparse::parse_headers(raw).map_err(|e|e.to_string())?;
    Ok(matches!(headers.get_all_values("Subject").as_slice(), [s] if dispatch_subject(s)))
}

impl PollFilter {
    fn contains(&self,id:&str)->bool {
        self.processed.contains(id)||self.failed.contains(id)||self.technical.contains(id)||self.in_flight.contains(id)
    }
    pub(crate) fn accept(&self,uid_validity:u32,uid:u32,raw:&[u8],out:&mut PollOutcome)->Result<(),String>{
        if !dispatch_headers(raw)? { return Ok(()); }
        self.decode_candidate(uid_validity, uid, raw, out)
    }

    pub(crate) fn decode_candidate(&self,uid_validity:u32,uid:u32,raw:&[u8],out:&mut PollOutcome)->Result<(),String>{
        let key=format!("uid:{uid_validity}:{uid}");
        if self.contains(&key){return Ok(())}
        let parsed=mailparse::parse_mail(raw).map_err(|e|e.to_string())?;
        fn verify_parts(part: &ParsedMail) -> Result<(),String> {
            if part.subparts.is_empty() {
                part.get_body_raw().map_err(|e| e.to_string())?;
            } else {
                for child in &part.subparts { verify_parts(child)?; }
            }
            Ok(())
        }
        verify_parts(&parsed)?;
        let mid=parsed.headers.get_first_value("Message-ID").map(|s|s.trim().to_owned()).filter(|s|!s.is_empty());
        if let Some(id)=mid.as_ref().filter(|id|self.contains(id)||!out.batch_ids.insert((*id).clone())) {
            out.aliases.push((id.clone(),key));
            return Ok(())
        }
        if mid.as_ref().is_some_and(|id| self.done_ids.contains(id)) {
            out.newly_seen_ids.push(key);
            out.newly_seen_ids.extend(mid);
            return Ok(());
        }
        match route_email(&parsed,&key,mid) {
            RoutedDispatchEmail::Incoming(mail) if self.rules_only =>
                out.emails.push(RoutedDispatchEmail::Protocol(mail)),
            RoutedDispatchEmail::Ignored{message_id,record_message_id}=>{
                out.newly_seen_ids.push(key);
                if record_message_id {out.newly_seen_ids.extend(message_id)}
            }
            email=>out.emails.push(email)
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchFailure { FetchError, EmptyFetch, MissingBody, MimeParseError }

#[derive(Debug, Clone)]
pub struct IncompleteUid {
    pub uid_key: String,
    pub uid: u32,
    pub failure: FetchFailure,
}

impl RoutedDispatchEmail {
    pub(crate) fn source(&self) -> Option<&FailedDispatchEmail> {
        match self {
            Self::Protocol(m) | Self::Incoming(m) | Self::FastControl { mail: m, .. } => Some(m),
            Self::Ignored { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PollOutcome {
    pub account: String,
    pub uid_validity: u32,
    pub max_uid: u32,
    pub incomplete_uids: Vec<IncompleteUid>,
    // Keep UID order across rule-parsed and free-form messages.
    pub emails: Vec<RoutedDispatchEmail>,
    pub aliases:Vec<(String,String)>,
    batch_ids:HashSet<String>,
    /// Email IDs that were successfully handled (or non-DISPATCH [HARNESS] emails) and should be persisted as processed.
    /// Parse-failed DISPATCH emails are NOT added here so they are never permanently swallowed.
    pub newly_seen_ids: Vec<String>,
    pub warnings: Vec<String>,
}

impl PollOutcome {
    pub(crate) fn incomplete(&mut self, uid: u32, failure: FetchFailure, detail: &str) {
        let uid_key = format!("uid:{}:{uid}", self.uid_validity);
        self.warnings.push(format!("{uid_key} 取信不完整 {failure:?} {detail}"));
        self.incomplete_uids.push(IncompleteUid { uid_key, uid, failure });
    }
}

/// Poll Gmail inbox via IMAPS for unprocessed DISPATCH emails with or without a task ID.
pub type PollProgress = Arc<dyn Fn(&str) + Send + Sync>;
const IMAP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const IMAP_POLL_TIMEOUT: Duration = Duration::from_secs(90);

// Keep SEARCH results and completed FETCHes available if the watchdog closes the socket.
struct FetchBatch {
    outcome: PollOutcome,
    pending: std::collections::VecDeque<u32>,
}

impl FetchBatch {
    fn new(filter: &PollFilter, account: String, uid_validity: u32, mut uids: HashSet<u32>) -> Self {
        let max_uid = uids.iter().copied().max().unwrap_or_default();
        if let Some(base) = filter.baseline.as_ref()
            .filter(|b| b.account == account && b.uid_validity == uid_validity) {
            uids.extend(&base.incomplete_uids);
        }
        let mut pending: Vec<_> = uids.into_iter()
            .filter(|uid| !filter.contains(&format!("uid:{uid_validity}:{uid}"))).collect();
        pending.sort_unstable();
        Self {
            outcome: PollOutcome { account, uid_validity, max_uid, ..Default::default() },
            pending: pending.into(),
        }
    }

    fn record(&mut self, decoded: &mut PollOutcome, result: Result<(), (FetchFailure, String)>) {
        let uid = self.pending.pop_front().unwrap();
        if let Err((failure, detail)) = result {
            self.outcome.incomplete(uid, failure, &detail);
        } else {
            // Keep batch_ids with the decoder across UIDs. Move only the completed results.
            self.outcome.emails.append(&mut decoded.emails);
            self.outcome.aliases.append(&mut decoded.aliases);
            self.outcome.newly_seen_ids.append(&mut decoded.newly_seen_ids);
        }
    }

    fn timeout(mut self, error: String) -> PollOutcome {
        for uid in self.pending {
            self.outcome.incomplete(uid, FetchFailure::FetchError, "本轮超时，待补扫");
        }
        self.outcome.warnings.push(error);
        self.outcome
    }
}

struct PollControl {
    state: Mutex<(bool, &'static str, Option<TcpStream>)>,
    progress: PollProgress,
}

impl PollControl {
    fn stage(&self, stage: &'static str) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.0 { return Err("IMAP 检查已取消".into()); }
        if state.1 != stage {
            state.1 = stage;
            (self.progress)(stage);
        }
        Ok(())
    }
    fn register(&self, socket: &TcpStream) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.0 { return Err("IMAP 检查已取消".into()); }
        state.2 = Some(socket.try_clone().map_err(|e| format!("保存 IMAP 连接失败: {e}"))?);
        Ok(())
    }
    fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        if let Some(socket) = state.2.take() { let _ = socket.shutdown(Shutdown::Both); }
    }
}

// Dropping an async timeout cannot cancel spawn_blocking; close its socket as well.
struct PollGuard(Arc<PollControl>);
impl Drop for PollGuard { fn drop(&mut self) { self.0.cancel(); } }

pub(crate) async fn poll_dispatch_emails(
    gmail_account: String,
    gmail_app_password: String,
    processed_ids: PollFilter,
    progress: PollProgress,
) -> Result<PollOutcome, String> {
    let control = Arc::new(PollControl { state: Mutex::new((false, "尚未开始", None)), progress });
    let guard = PollGuard(control.clone());
    let batch = Arc::new(Mutex::new(None));
    let worker_batch = batch.clone();
    let result = tokio::time::timeout(IMAP_POLL_TIMEOUT, async {
        control.stage("DNS 解析")?;
        let addresses: Vec<_> = tokio::time::timeout(IMAP_IO_TIMEOUT, tokio::net::lookup_host((GMAIL_IMAP_HOST, GMAIL_IMAP_PORT)))
            .await.map_err(|_| "IMAP DNS 解析超时（10 秒）".to_string())?
            .map_err(|e| format!("IMAP DNS 解析失败: {e}"))?.collect();
        tokio::task::spawn_blocking(move || {
            poll_dispatch_emails_sync(&gmail_account, &gmail_app_password, &processed_ids, &addresses, &control, &worker_batch)
        }).await.map_err(|e| format!("IMAP 后台线程异常: {e}"))?
    }).await;
    match result {
        Ok(result) => {
            result?;
            Ok(batch.lock().unwrap().take().unwrap().outcome)
        }
        Err(_) => {
            let stage = guard.0.state.lock().unwrap().1;
            guard.0.cancel();
            let error = format!("IMAP 检查超时（{} 秒，阶段：{stage}），已关闭连接，下轮自动重试", IMAP_POLL_TIMEOUT.as_secs());
            match batch.lock().unwrap().take() {
                Some(batch) => Ok(batch.timeout(error)),
                None => Err(error),
            }
        }
    }
}

fn imap_socket(addresses: &[SocketAddr], control: &PollControl, timeout: Duration) -> Result<TcpStream, String> {
    control.stage("TCP 连接")?;
    let mut connected = None;
    let mut error = "DNS 未返回地址".to_string();
    for address in addresses {
        control.stage("TCP 连接")?;
        match TcpStream::connect_timeout(address, timeout) {
            Ok(socket) => { connected = Some(socket); break; }
            Err(e) => error = e.to_string(),
        }
    }
    let socket = connected.ok_or_else(|| format!("IMAP TCP 连接失败: {error}"))?;
    socket.set_read_timeout(Some(timeout)).map_err(|e| format!("设置 IMAP 读取超时失败: {e}"))?;
    socket.set_write_timeout(Some(timeout)).map_err(|e| format!("设置 IMAP 写入超时失败: {e}"))?;
    control.register(&socket)?;
    Ok(socket)
}

fn connect_imap(addresses: &[SocketAddr], control: &PollControl, timeout: Duration) -> Result<imap::Client<native_tls::TlsStream<TcpStream>>, String> {
    let tls = native_tls::TlsConnector::builder().build().map_err(|e| format!("初始化 TLS 失败: {e}"))?;
    let handshake = |hosts: &[SocketAddr]| {
        let socket = imap_socket(hosts, control, timeout)?;
        control.stage("TLS 握手")?;
        Ok::<_, String>(tls.connect(GMAIL_IMAP_HOST, socket))
    };
    let stream = match handshake(addresses)? {
        Ok(stream) => stream,
        Err(first) => {
            // Only retry the handshake. Never replay login or mail processing.
            control.stage("TLS 握手失败，重新连接")?;
            let mut hosts = addresses.to_vec();
            hosts.rotate_left(1);
            handshake(&hosts)?.map_err(|e| format!("IMAP TLS 握手失败或超时: {first}，重试失败: {e}"))?
        }
    };
    let mut client = imap::Client::new(stream);
    control.stage("服务器欢迎消息")?;
    client.read_greeting().map_err(|e| format!("读取 IMAP 欢迎消息失败或超时: {e}"))?;
    Ok(client)
}

fn poll_dispatch_emails_sync(
    gmail_account: &str,
    gmail_app_password: &str,
    processed_ids: &PollFilter,
    addresses: &[SocketAddr],
    control: &PollControl,
    batch: &Mutex<Option<FetchBatch>>,
) -> Result<(), String> {
    let client = connect_imap(addresses, control, IMAP_IO_TIMEOUT)?;

    control.stage("登录")?;
    let mut session = client
        .login(gmail_account.trim(), gmail_app_password.trim())
        .map_err(|(e, _)| format!("登录 Gmail IMAP 失败或超时: {e}"))?;

    control.stage("打开 INBOX")?;
    let mailbox = session
        .select("INBOX")
        .map_err(|e| format!("选择 INBOX 失败: {e}"))?;
    let uid_validity = mailbox.uid_validity.ok_or("邮箱未提供 UIDVALIDITY，无法核对收信边界")?;

    // IMAP SUBJECT matches substrings. Confirm the decoded subject before fetching a body.
    control.stage("搜索派发邮件")?;
    let uids = session
        .uid_search(r#"SUBJECT "[HARNESS]" SUBJECT "DISPATCH""#)
        .map_err(|e| format!("IMAP 搜索派发邮件失败: {e}"))?;

    let account = gmail_account.trim().to_lowercase();
    *batch.lock().unwrap() = Some(FetchBatch::new(processed_ids, account, uid_validity, uids));
    let mut decoded = PollOutcome::default();
    loop {
        let next = batch.lock().unwrap().as_ref().and_then(|b| b.pending.front().copied());
        let Some(uid) = next else { break };
        control.stage("拉取邮件")?;
        // Never hold the timeout path's lock during network I/O or MIME decoding.
        let fetched = fetch_dispatch(&mut session, uid, |body| {
            processed_ids.accept(uid_validity, uid, body, &mut decoded)
        });
        let mut guard = batch.lock().unwrap();
        let Some(batch) = guard.as_mut() else { break };
        batch.record(&mut decoded, fetched);
    }

    control.stage("结束本轮检查")?;
    let _ = session.logout();
    Ok(())
}

fn fetch_dispatch(
    session: &mut imap::Session<native_tls::TlsStream<TcpStream>>, uid: u32,
    decode: impl FnOnce(&[u8]) -> Result<(), String>,
) -> Result<(), (FetchFailure, String)> {
    use FetchFailure::*;
    let headers = session.uid_fetch(uid.to_string(), "(UID BODY.PEEK[HEADER])")
        .map_err(|e| (FetchError, format!("邮件头 FETCH 失败: {e}")))?;
    let header = headers.iter().find(|f| f.uid == Some(uid)).and_then(|f| f.header())
        .filter(|h| !h.is_empty()).ok_or_else(|| (EmptyFetch, "未返回对应邮件头".to_owned()))?;
    if !dispatch_headers(header).map_err(|e| (MimeParseError, e))? {
        return Ok(());
    }
    let fetches = session.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
        .map_err(|e| (FetchError, format!("正文 FETCH 失败: {e}")))?;
    let fetch = fetches.iter().find(|f| f.uid == Some(uid))
        .ok_or_else(|| (EmptyFetch, "未返回对应 UID".to_owned()))?;
    let body = fetch.body().filter(|b| !b.is_empty())
        .ok_or_else(|| (MissingBody, "没有信体".to_owned()))?;
    decode(body).map_err(|e| (MimeParseError, e))
}

fn route_email(parsed: &ParsedMail, uid: &str, mid: Option<String>) -> RoutedDispatchEmail {
    match parse_dispatch_parsed_mail(parsed, uid, mid, true) {
        ParsedDispatchEmail::Ignored{message_id,record_message_id} => RoutedDispatchEmail::Ignored{message_id,record_message_id},
        ParsedDispatchEmail::Task{task,source:Some(mail),..} => RoutedDispatchEmail::FastControl{task,mail:*mail},
        ParsedDispatchEmail::Semantic{mail} => RoutedDispatchEmail::Incoming(mail),
        _ => unreachable!(),
    }
}

#[cfg(test)]
pub(crate) fn parse_explicit_protocol_email_bytes(raw: &[u8], uid: &str) -> Result<ParsedDispatchEmail,String> {
    parse_bytes(raw,uid,false)
}

#[test]
fn m1_done_headers_and_no_self_reply() {
    for parent in ["uid:4:5","<dispatch@example.org>"] {
        let (msg,_) = build_done_email_message_with_id("owner@example.org","owner@example.org",
            &[],"[HARNESS] T1 示例 DONE","完成",&[],Some("<done@example.org>"),Some(parent)).unwrap();
        let bytes=msg.formatted();
        let parsed=mailparse::parse_mail(&bytes).unwrap();
        for k in ["References","In-Reply-To"] {
            assert_eq!(parsed.headers.get_first_value(k).as_deref(),parent.starts_with('<').then_some(parent));
        }
        let mut out=PollOutcome::default();
        PollFilter::default().accept(4,7,&bytes,&mut out).unwrap();
        assert!(out.emails.is_empty() && out.newly_seen_ids.is_empty());
    }
    for id in ["<harness-done-T121-1777777777@harness.local>",
        "<harness-done-1234567890123456789012345678901234567890@harness.local>", "<registered@example.org>"] {
        let mut filter=PollFilter::default();
        filter.done_ids.insert("<registered@example.org>".into());
        let mut out=PollOutcome::default();
        let raw=format!("Message-ID: {id}\r\nSubject: [HARNESS] T1 DISPATCH\r\n\r\n模式：单次 GPT\n\n执行");
        filter.accept(4,1,raw.as_bytes(),&mut out).unwrap();
        assert!(out.emails.is_empty() && out.newly_seen_ids.contains(&id.to_owned()));
    }
    for headers in ["Subject: [HARNESS] T1 DONE","Subject: test\r\nAuto-Submitted: auto-replied"] {
        let mut out=PollOutcome::default();
        let raw=format!("{headers}\r\nMessage-ID: <user@example.org>\r\n\r\n模式：单次 GPT\n\n执行");
        PollFilter::default().accept(4,1,raw.as_bytes(),&mut out).unwrap();
        assert!(out.emails.is_empty());
        assert!(out.newly_seen_ids.is_empty());
    }
}

#[test]
fn closed_controls_only() {
    for (field,fast) in [("",true),("返回文件：无",true),("返回文件：审查所需",true),
        (r"返回文件：D:\单据.txt",false),("会话：整理",false),("模型：limited",false),("步骤：1. GPT：整理",false)] {
        let raw=format!("Subject: [HARNESS] T111 DISPATCH\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n操作：接手\n接手步骤：1\n{field}");
        assert_eq!(matches!(route_email(&mailparse::parse_mail(raw.as_bytes()).unwrap(),"uid:1:3",None), RoutedDispatchEmail::FastControl{..}),fast);
    }
}

#[cfg(test)]
pub(crate) fn parse_incoming(raw_bytes: &[u8], uid_key: &str) -> Result<ParsedDispatchEmail, String> {
    parse_bytes(raw_bytes, uid_key, true)
}

#[cfg(test)]
fn parse_bytes(raw_bytes: &[u8], uid_key: &str, interpret: bool) -> Result<ParsedDispatchEmail, String> {
    let parsed = mailparse::parse_mail(raw_bytes).map_err(|e| format!("解析 MIME 结构失败: {e}"))?;
    let message_id = parsed
        .headers
        .get_first_value("Message-ID")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(parse_dispatch_parsed_mail(&parsed, uid_key, message_id, interpret))
}

pub(crate) fn candidate_ids(text: &str) -> impl Iterator<Item = &str> {
    static ID: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)T[0-9]+|M[0-9]+-[0-9]+").unwrap());
    ID.find_iter(text).filter_map(move |m| {
        let rest = &text[m.end()..];
        let name = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').next()?;
        (!text[..m.start()].ends_with(|c: char| c.is_ascii_alphanumeric())
            && (name.is_empty() || crate::parser::parse_agent_spec(name).is_some()))
        .then_some(m.as_str())
    })
}

pub(crate) fn generated_id(uid: &str) -> String {
    format!("M{}", uid.trim_start_matches("uid:").replace(':', "-"))
}

pub(crate) fn done_subject(subject: &str) -> bool {
    normalize_reply_subject(subject)
        .split_whitespace()
        .next_back()
        .is_some_and(|word| word.eq_ignore_ascii_case("DONE"))
}

pub(crate) fn system_done_id(id: &str) -> bool {
    static SYSTEM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(||
        regex::Regex::new(r"(?i)^<harness-done-(?:[a-f0-9]{40}|[a-z0-9_-]+-[0-9]+)@harness\.local>$").unwrap());
    SYSTEM.is_match(id)
}

fn reference_ids(parsed: &ParsedMail, name: &str) -> Vec<String> {
    static IDS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(||
        regex::Regex::new(r"<[^<>\s]+>|[^\s<>,]+").unwrap());
    parsed.headers.get_all_values(name).iter()
        .flat_map(|v| IDS.find_iter(v).map(|m| m.as_str().to_owned())).collect()
}

fn parse_dispatch_parsed_mail(
    parsed: &ParsedMail,
    uid_key: &str,
    message_id: Option<String>,
    interpret: bool,
) -> ParsedDispatchEmail {
    let subject = parsed
        .headers
        .get_first_value("Subject")
        .unwrap_or_default();

    let in_reply_to = reference_ids(parsed, "In-Reply-To");
    let references = reference_ids(parsed, "References");
    if message_id.as_deref().is_some_and(system_done_id)
        || parsed.headers.get_all_values("X-Harness-Auto-Reply").iter()
            .any(|v| v.trim().eq_ignore_ascii_case("done"))
    {
        return ParsedDispatchEmail::Ignored {message_id, record_message_id: true};
    }
    let raw = extract_email_text(parsed);
    let linked = !in_reply_to.is_empty() || !references.is_empty();
    let reply = linked || normalize_reply_subject(&subject) != subject.trim();
    let mut current = Vec::new();
    let mut quotes = Vec::<(usize, String)>::new();
    let mut forwarded = false;
    let mut lines = raw.lines().peekable();
    while let Some(line) = lines.next() {
        let s = line.trim();
        let header = reply && ((s.starts_with("On ") && s.ends_with("wrote:"))
            || s.ends_with("写道：") || s.ends_with("写道:"));
        forwarded |= reply && (s.starts_with("-----Original Message-----") || s.starts_with("-----原始邮件-----"));
        if s.starts_with('>') || forwarded || (header && lines.peek().is_some_and(|s| s.trim_start().starts_with('>'))) {
            if quotes.last().is_none_or(|(at, _)| *at != current.len()) {
                quotes.push((current.len(), String::new()));
            }
            let block = &mut quotes.last_mut().unwrap().1;
            if !block.is_empty() { block.push('\n'); }
            block.push_str(s.trim_start_matches('>').trim_start());
        } else {
            current.push(line);
        }
    }
    let body_text = current.join("\n");
    let canonical = parse_dispatch_subject(&subject);
    let done = done_subject(&subject);
    let uncertain_origin = (!reply && done) || (!linked && parsed.headers.get_first_value("Auto-Submitted")
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("no")));
    let selected = if interpret || unnumbered_dispatch(&subject) {
        Some(canonical.unwrap_or_else(||generated_id(uid_key)))
    }else{canonical};
    let Some(subject_task_id)=selected else {
        return ParsedDispatchEmail::Ignored {
            message_id,
            record_message_id: crate::parser::is_harness_subject(&subject),
        };
    };
    let reply_to = parsed
        .headers
        .get_first_value("Reply-To")
        .or_else(|| parsed.headers.get_first_value("From"));

    let mut raw_attachments = extract_email_attachments(parsed);
    let primary_email_id = message_id
        .clone()
        .unwrap_or_else(|| uid_key.to_string());
    for a in &mut raw_attachments {a.source_email_id=primary_email_id.clone();}
    let from = parsed.headers.get_first_value("From").unwrap_or_default();
    let sender = from.parse::<Mailbox>().map(|m| m.email.to_string()).unwrap_or(from);

    if interpret {
        let mail = FailedDispatchEmail {
            sender, in_reply_to, references, uncertain_origin, supplemented_ids: vec![], quotes,
            task_id: subject_task_id, subject, error: "邮件含自然语言或待补全字段".into(),
            session_name: extract_session_name_hint(&body_text), uid_key: uid_key.into(),
            message_id: message_id.clone(), reply_to, email_id: primary_email_id,
            body_preview: body_text.chars().take(600).collect(), raw_body: body_text, raw_attachments,
        };
        if !uncertain_origin && mail.quotes.is_empty() && crate::parser::extract_explicit_fields(&mail.subject, &mail.raw_body).closed_control {
            if let Ok(mut task) = parse_dispatch_body(&mail.raw_body, Some(&mail.task_id),mail.reply_to.as_deref(), &mail.email_id) {
                task.raw_attachments = mail.raw_attachments.clone();
                return ParsedDispatchEmail::Task {task,message_id,source:Some(Box::new(mail))};
            }
        }
        return ParsedDispatchEmail::Semantic { mail };
    }
    let parsed_task = parse_dispatch_body(
        &body_text,
        Some(&subject_task_id),
        reply_to.as_deref(),
        &primary_email_id,
    );
    match parsed_task {
        Ok(mut task) => {
            task.raw_attachments = raw_attachments;
            ParsedDispatchEmail::Task { task, message_id, source: None }
        }
        Err(err) => {
            let subj_trimmed = subject.trim().to_string();
            let body_preview: String = body_text.trim().chars().take(600).collect();
            ParsedDispatchEmail::Failed(FailedDispatchEmail {
                sender, in_reply_to, references, uncertain_origin, supplemented_ids: vec![], quotes,
                task_id: subject_task_id,
                subject: subj_trimmed,
                error: err,
                session_name: extract_session_name_hint(&body_text),
                uid_key: uid_key.to_string(),
                message_id,
                reply_to,
                email_id: primary_email_id,
                raw_body: body_text,
                body_preview,
                raw_attachments,
            })
        }
    }
}

fn is_attachment_part(part: &ParsedMail) -> bool {
    let disp = part.get_content_disposition();
    if disp.disposition == DispositionType::Attachment {
        return true;
    }
    if disp
        .params
        .get("filename")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    let has_name = part
        .ctype
        .params
        .get("name")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if has_name
        && !part.ctype.mimetype.eq_ignore_ascii_case("text/plain")
        && !part.ctype.mimetype.eq_ignore_ascii_case("text/html")
    {
        return true;
    }
    false
}

/// Extract all MIME attachments from a parsed email in document order.
pub fn extract_email_attachments(mail: &ParsedMail) -> Vec<IncomingEmailAttachment> {
    let mut out = Vec::new();
    collect_email_attachments_rec(mail, &mut out);
    out
}

fn collect_email_attachments_rec(part: &ParsedMail, out: &mut Vec<IncomingEmailAttachment>) {
    if !part.subparts.is_empty() {
        for sub in &part.subparts {
            collect_email_attachments_rec(sub, out);
        }
        return;
    }

    if !is_attachment_part(part) {
        return;
    }

    let disp = part.get_content_disposition();
    let file_name = disp
        .params
        .get("filename")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            part.ctype
                .params
                .get("name")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("attachment.bin")
        .to_string();

    if let Ok(data) = part.get_body_raw() {
        out.push(IncomingEmailAttachment {
            source_email_id:String::new(),part_index:out.len(),
            file_name,
            mime_type: part.ctype.mimetype.clone(),
            data,
        });
    }
}

fn extract_email_text(mail: &ParsedMail) -> String {
    if mail.subparts.is_empty() {
        if is_attachment_part(mail) {
            return String::new();
        }
        let body = mail.get_body().unwrap_or_default();
        if mail
            .ctype
            .mimetype
            .eq_ignore_ascii_case("text/html")
        {
            return strip_html_to_text(&body);
        }
        return body;
    }

    // Prefer text/plain part recursively (skipping attachment parts)
    if let Some(plain) = find_part_by_mime(mail, "text/plain") {
        if !plain.trim().is_empty() {
            return plain;
        }
    }

    // Fallback to text/html converted to plain lines (skipping attachment parts)
    if let Some(html) = find_part_by_mime(mail, "text/html") {
        return strip_html_to_text(&html);
    }

    mail.get_body().unwrap_or_default()
}

fn find_part_by_mime(mail: &ParsedMail, target_mime: &str) -> Option<String> {
    if mail.subparts.is_empty() {
        if is_attachment_part(mail) {
            return None;
        }
        if mail.ctype.mimetype.eq_ignore_ascii_case(target_mime) {
            return mail.get_body().ok();
        }
        return None;
    }
    for sub in &mail.subparts {
        if let Some(found) = find_part_by_mime(sub, target_mime) {
            return Some(found);
        }
    }
    None
}

fn strip_html_to_text(html: &str) -> String {
    let with_newlines = html
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<BR>", "\n")
        .replace("</p>", "\n")
        .replace("</P>", "\n")
        .replace("</div>", "\n")
        .replace("</DIV>", "\n")
        .replace("</li>", "\n");

    let mut out = String::with_capacity(with_newlines.len());
    let mut tag = String::new();
    let mut in_tag = false;
    let mut quote_depth = 0usize;
    for ch in with_newlines.chars() {
        match ch {
            '<' => { tag.clear(); in_tag = true; }
            '>' if in_tag => {
                in_tag = false;
                match tag.split_whitespace().next().unwrap_or_default().to_ascii_lowercase().as_str() {
                    "blockquote" => { quote_depth += 1; out.push('\n'); }
                    "/blockquote" => { quote_depth = quote_depth.saturating_sub(1); out.push('\n'); }
                    _ => {}
                }
            }
            _ if in_tag => tag.push(ch),
            _ => {
                if quote_depth > 0 && out.ends_with('\n') { out.push_str("> "); }
                out.push(ch);
            }
        }
    }

    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpErrorKind {
    /// Permanent SMTP 5xx rejection (e.g. 552 5.7.0 BlockedMessage, 535 auth failed, 550/554).
    /// Must NOT fall back 587 -> 465 and must NOT blindly retry the same payload.
    PermanentRejected,
    /// Transport/connect/TLS failure BEFORE message transmission (e.g. port 587 blocked by proxy).
    /// Safe to fall back to port 465.
    ConnectionBlocked,
    /// Timeout, EOF, or reset during/after send where delivery status is uncertain.
    /// Caller MUST check Sent Mail / sent marker before any retry or fallback!
    TimeoutOrUncertain,
}

#[derive(Debug, Clone)]
pub struct SmtpSendError {
    pub kind: SmtpErrorKind,
    pub message: String,
}

impl std::fmt::Display for SmtpSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub fn classify_smtp_error(err_text: &str) -> SmtpErrorKind {
    let lower = err_text.to_ascii_lowercase();

    // Permanent 5xx SMTP rejections (Gmail 552 BlockedMessage, 535 BadCredentials, 550/553/554)
    if lower.contains("permanent error")
        || lower.contains("blockedmessage")
        || lower.contains("5.7.0")
        || lower.contains("(552)")
        || lower.contains("(550)")
        || lower.contains("(553)")
        || lower.contains("(554)")
        || lower.contains("(535)")
        || lower.contains("(534)")
        || lower.contains("552 ")
        || lower.contains("550 ")
        || lower.contains("535 ")
    {
        return SmtpErrorKind::PermanentRejected;
    }

    // Timeout / post-connect uncertain errors: NEVER treat timeout as definitely unsent!
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("10060")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("response error")
    {
        return SmtpErrorKind::TimeoutOrUncertain;
    }

    // Pure pre-send connection refusal / DNS / local proxy block on a specific port
    if lower.contains("connection refused")
        || lower.contains("10061")
        || lower.contains("network is unreachable")
        || lower.contains("host is unreachable")
        || lower.contains("failed to lookup")
        || lower.contains("no such host")
        || lower.contains("connection error")
    {
        return SmtpErrorKind::ConnectionBlocked;
    }

    SmtpErrorKind::TimeoutOrUncertain
}

/// Generate a stable RFC 5322 Message-ID for a task's DONE email so retries/checks share one identity.
pub fn make_done_message_id(task_id: &str) -> String {
    let safe: String = task_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ts = chrono::Local::now().timestamp();
    format!("<harness-done-{safe}-{ts}@harness.local>")
}

/// Build the DONE email `Message` (plain text when no attachments, MIME `multipart/mixed` when attachments exist).
/// Returns `(message, skipped_warnings)` so unreadable attachments never block sending DONE.
pub fn build_done_email_message(
    from_account: &str,
    to_raw: &str,
    subject: &str,
    body: &str,
    attachments: &[DoneEmailAttachment],
) -> Result<(Message, Vec<String>), String> {
    build_done_email_message_with_id(from_account, to_raw, &[], subject, body, attachments, None, None)
}

pub fn build_done_email_message_with_id(
    from_account: &str,
    to_raw: &str,
    recipients: &[String],
    subject: &str,
    body: &str,
    attachments: &[DoneEmailAttachment],
    message_id: Option<&str>,
    dispatch: Option<&str>,
) -> Result<(Message, Vec<String>), String> {
    let from_mailbox: Mailbox = from_account
        .trim()
        .parse()
        .map_err(|e| format!("解析发件人地址失败: {e}"))?;

    let mut skipped = Vec::new();
    let mut loaded_parts: Vec<(String, Vec<u8>, ContentType)> = Vec::new();

    for att in attachments {
        match fs::read(&att.file_path) {
            Ok(bytes) => {
                let ct = ContentType::parse(&att.mime_type)
                    .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
                loaded_parts.push((att.file_name.clone(), bytes, ct));
            }
            Err(e) => {
                skipped.push(format!("附件 {} 无法读取（{e}），已跳过", att.file_name));
            }
        }
    }

    use lettre::message::header::{HeaderName, HeaderValue};
    let mut builder = Message::builder().subject(subject).raw_header(HeaderValue::new(
        HeaderName::new_from_ascii_str("X-Harness-Auto-Reply"), "done".into()));
    static RFC_ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(||
        regex::Regex::new(r"^<[^<>\s@]+@[^<>\s@]+>$").unwrap());
    if let Some(parent) = dispatch.filter(|v| RFC_ID.is_match(v)) {
        builder = builder.in_reply_to(parent.to_owned()).references(parent.to_owned());
    }
    if recipients.is_empty() {
        builder = builder.to(parse_target_mailbox(to_raw).unwrap_or_else(|| from_mailbox.clone()));
    } else {
        for address in recipients {
            builder = builder.to(address.trim().parse::<Mailbox>()
                .map_err(|e| format!("解析 DONE 收件人失败: {e}"))?);
        }
    }
    builder = builder.from(from_mailbox);
    if let Some(mid) = message_id.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        builder = builder.message_id(Some(mid.to_string()));
    }

    let msg = if loaded_parts.is_empty() {
        builder
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_string())
            .map_err(|e| format!("构造 DONE 邮件失败: {e}"))?
    } else {
        let mut multipart = MultiPart::mixed().singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(body.to_string()),
        );
        for (file_name, bytes, ct) in loaded_parts {
            multipart = multipart.singlepart(MailAttachment::new(file_name).body(bytes, ct));
        }
        builder
            .multipart(multipart)
            .map_err(|e| format!("构造 MIME multipart DONE 邮件失败: {e}"))?
    };

    Ok((msg, skipped))
}

#[cfg(test)]
pub(crate) static TEST_DONE_SENDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Send `[HARNESS] <任务编号> DONE` email via Gmail SMTP (with optional MIME multipart attachments).
/// - First tries smtp.gmail.com:587 (STARTTLS).
/// - ONLY falls back to smtp.gmail.com:465 (implicit TLS) if 587 failed with `ConnectionBlocked` (e.g. port 587 blocked).
/// - NEVER falls back on `PermanentRejected` (5xx, e.g. 552 BlockedMessage) or `TimeoutOrUncertain`
///   (where the message may already have been accepted by Gmail — caller must verify Sent Mail first!).
pub async fn send_done_email(
    gmail_account: &str,
    gmail_app_password: &str,
    to_raw: &str,
    recipients: &[String],
    subject: &str,
    body: &str,
    attachments: &[DoneEmailAttachment],
    message_id: Option<&str>,
    dispatch: Option<&str>,
) -> Result<(String, Vec<String>), SmtpSendError> {
    let (email, skipped) = build_done_email_message_with_id(
        gmail_account,
        to_raw,
        recipients,
        subject,
        body,
        attachments,
        message_id,
        dispatch,
    )
    .map_err(|msg| SmtpSendError {
        kind: SmtpErrorKind::PermanentRejected,
        message: msg,
    })?;

    #[cfg(test)]
    if gmail_account == "dispatch-test@example.invalid" {
        TEST_DONE_SENDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(to_raw, gmail_account);
        assert!(subject.ends_with(" DONE") && (body.contains("dispatch-smoke-ok")
            || body.contains("执行产物 AGENTS.md")));
        if subject == "[HARNESS] T920 DONE" {
            assert!(body.contains("审查结论：不通过") && body.contains("补测负值"));
            assert_eq!(attachments.len(), 2);
            assert!(skipped.is_empty());
        }
        assert!(!email.formatted().is_empty());
        return Ok(("test-transport".into(), skipped));
    }
    let creds = Credentials::new(
        gmail_account.trim().to_string(),
        gmail_app_password.trim().to_string(),
    );

    // 1. Try port 587 with STARTTLS upgrade
    let starttls_result = async {
        let mailer = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(GMAIL_SMTP_HOST)
            .map_err(|e| format!("初始化 STARTTLS(587) 失败: {e}"))?
            .port(GMAIL_SMTP_PORT)
            .timeout(Some(Duration::from_secs(60)))
            .credentials(creds.clone())
            .build();
        mailer
            .send(email.clone())
            .await
            .map_err(|e| format!("{e}"))
    }
    .await;

    if starttls_result.is_ok() {
        return Ok((
            format!("{GMAIL_SMTP_HOST}:{GMAIL_SMTP_PORT} (STARTTLS)"),
            skipped,
        ));
    }
    let err_587 = starttls_result.unwrap_err();
    let kind_587 = classify_smtp_error(&err_587);

    // Never blindly resend on 465 if 587 returned a permanent 5xx rejection OR a post-connect timeout/uncertain state!
    if kind_587 != SmtpErrorKind::ConnectionBlocked {
        return Err(SmtpSendError {
            kind: kind_587,
            message: format!("587(STARTTLS) 失败（未盲目回退 465 以防重复发信）: {err_587}"),
        });
    }

    // 2. Fallback to port 465 with implicit TLS ONLY when port 587 was unreachable/blocked before send
    let implicit_result = async {
        let mailer = AsyncSmtpTransport::<Tokio1Executor>::relay(GMAIL_SMTP_HOST)
            .map_err(|e| format!("初始化隐式 TLS(465) 失败: {e}"))?
            .port(GMAIL_SMTP_IMPLICIT_PORT)
            .timeout(Some(Duration::from_secs(60)))
            .credentials(creds)
            .build();
        mailer
            .send(email)
            .await
            .map_err(|e| format!("{e}"))
    }
    .await;

    match implicit_result {
        Ok(_) => Ok((
            format!("{GMAIL_SMTP_HOST}:{GMAIL_SMTP_IMPLICIT_PORT} (隐式TLS)"),
            skipped,
        )),
        Err(err_465) => Err(SmtpSendError {
            kind: classify_smtp_error(&err_465),
            message: format!("587(STARTTLS) 连接受阻: {err_587}；465(隐式TLS) 失败: {err_465}"),
        }),
    }
}

/// Check via Gmail IMAPS whether a DONE email with the given `subject` or `message_id`
/// already exists in Sent Mail / INBOX (used before retrying after timeout/uncertain SMTP errors).
/// Returns `Ok(Some(folder))` if already delivered, `Ok(None)` if confirmed not present,
/// or `Err(...)` if IMAP check could not complete.
pub async fn check_done_email_already_delivered(
    gmail_account: String,
    gmail_app_password: String,
    subject: String,
    message_id: Option<String>,
    dispatch_scoped: bool,
) -> Result<Option<String>, String> {
    #[cfg(test)]
    if gmail_account == "dispatch-test@example.invalid" {
        return Ok(None);
    }
    tokio::task::spawn_blocking(move || {
        check_done_email_already_delivered_sync(
            &gmail_account,
            &gmail_app_password,
            &subject,
            message_id.as_deref(),
            dispatch_scoped,
        )
    })
    .await
    .map_err(|e| format!("IMAP 核查线程异常: {e}"))?
}

fn check_done_email_already_delivered_sync(
    gmail_account: &str,
    gmail_app_password: &str,
    subject: &str,
    message_id: Option<&str>,
    dispatch_scoped: bool,
) -> Result<Option<String>, String> {
    let tls = native_tls::TlsConnector::builder()
        .build()
        .map_err(|e| format!("初始化 TLS 失败: {e}"))?;
    let client = imap::connect((GMAIL_IMAP_HOST, GMAIL_IMAP_PORT), GMAIL_IMAP_HOST, &tls)
        .map_err(|e| format!("连接 Gmail IMAP 失败: {e}"))?;
    let mut session = client
        .login(gmail_account.trim(), gmail_app_password.trim())
        .map_err(|(e, _)| format!("登录 Gmail IMAP 失败: {e}"))?;

    let escaped_subj = subject.replace('\\', "\\\\").replace('"', "\\\"");
    // Also derive canonical base DONE subject (e.g. "[HARNESS] T035V175503 DONE" -> "[HARNESS] T035 DONE")
    // so variant suffixes cannot bypass IMAP delivery verification.
    let canonical_subj = {
        let trimmed = subject.trim();
        let prefix = "[HARNESS]";
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.len() >= 2 && tokens.last().map(|t| t.eq_ignore_ascii_case("DONE")).unwrap_or(false) {
                let raw_tid = tokens[0];
                let base_tid = crate::config::canonical_done_task_id(&raw_tid);
                let base_subj = format!("[HARNESS] {base_tid} DONE");
                if base_subj != trimmed {
                    Some(base_subj.replace('\\', "\\\\").replace('"', "\\\""))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    let escaped_mid = message_id
        .map(|s| s.trim().replace('\\', "\\\\").replace('"', "\\\""))
        .filter(|s| !s.is_empty());

    // Check INBOX and Gmail Sent Mail (note: self-sent DONE lands in INBOX as well as Sent Mail;
    // checking INBOX first distinguishes actually-delivered messages from Gmail 552 rejected-only drafts).
    let folders = ["INBOX", "[Gmail]/Sent Mail"];
    let mut found_folder: Option<String> = None;
    let mut checked = false;

    for folder in folders {
        if session.examine(folder).is_err() {
            continue;
        }
        if let Some(ref mid) = escaped_mid {
            let query = format!("HEADER Message-ID \"{mid}\"");
            if let Ok(uids) = session.uid_search(&query) {
                checked = true;
                if !uids.is_empty() {
                    found_folder = Some(folder.to_string());
                    break;
                }
            }
            // A follow-up can legitimately reuse the same task number and subject.
            if dispatch_scoped { continue; }
        }
        let subj_query = format!("SUBJECT \"{escaped_subj}\"");
        if let Ok(uids) = session.uid_search(&subj_query) {
            if !uids.is_empty() {
                found_folder = Some(folder.to_string());
                break;
            }
        }
        if let Some(ref base_s) = canonical_subj {
            let base_query = format!("SUBJECT \"{base_s}\"");
            if let Ok(uids) = session.uid_search(&base_query) {
                if !uids.is_empty() {
                    found_folder = Some(folder.to_string());
                    break;
                }
            }
        }
    }

    let _ = session.logout();
    if dispatch_scoped && !checked {
        return Err("未能按 Message-ID 核查 DONE，暂不重发".into());
    }
    Ok(found_folder)
}

pub(crate) fn parse_target_mailbox(raw: &str) -> Option<Mailbox> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(mb) = trimmed.parse::<Mailbox>() {
        return Some(mb);
    }
    // Extract `<email@domain>` if display name has non-ASCII characters
    if let (Some(start), Some(end)) = (trimmed.find('<'), trimmed.rfind('>')) {
        if end > start + 1 {
            let addr = trimmed[start + 1..end].trim();
            if let Ok(mb) = addr.parse::<Mailbox>() {
                return Some(mb);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imap_timeout_keeps_completed_mail_and_retries_only_outstanding_uids() {
        let mut filter = PollFilter::default();
        let mut batch = FetchBatch::new(&filter, "owner".into(), 8, HashSet::from([1, 2, 3, 4, 5]));
        let raw = "Subject: [HARNESS] T901 DISPATCH\r\nMessage-ID: <ok>\r\n\r\n任务：核对";
        let mut decoded = PollOutcome::default();
        filter.accept(8, 1, raw.as_bytes(), &mut decoded).unwrap();
        batch.record(&mut decoded, Ok(()));
        batch.record(&mut decoded, Err((FetchFailure::FetchError, "邮件头 FETCH 失败".into())));
        filter.accept(8, 3, raw.as_bytes(), &mut decoded).unwrap();
        batch.record(&mut decoded, Ok(()));
        let partial = batch.timeout("检查超时".into());
        assert_eq!(partial.emails.len(), 1);
        assert_eq!(partial.aliases, [("<ok>".to_owned(), "uid:8:3".to_owned())]);
        assert_eq!(partial.warnings.last().unwrap(), "检查超时");
        let missing: Vec<_> = partial.incomplete_uids.iter().map(|i| i.uid).collect();
        assert_eq!(missing, [2, 4, 5]);
        filter.baseline = Some(crate::config::MailBaseline {
            account: partial.account, uid_validity: 8, initial_max_uid: 5,
            established_at: String::new(), incomplete_uids: missing,
        });
        filter.processed.extend(["uid:8:1".to_owned(), "uid:8:3".to_owned()]);
        // SEARCH omits 2, repeats 4 and 5, and includes already handled UIDs.
        let retry = FetchBatch::new(&filter, "owner".into(), 8, HashSet::from([1, 3, 4, 5, 6]));
        assert_eq!(retry.pending, [2, 4, 5, 6]);
        for (account, validity) in [("other", 8), ("owner", 9)] {
            assert!(FetchBatch::new(&filter, account.into(), validity, HashSet::new()).pending.is_empty());
        }
    }

    #[test]
    fn imap_stalled_tls_has_timeout_and_cancel_closes_socket() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut bytes = [0; 4096];
                assert!(stream.read(&mut bytes).unwrap() > 0);
                std::thread::sleep(Duration::from_millis(140));
            }
        });
        let control = Arc::new(PollControl { state: Mutex::new((false, "", None)), progress: Arc::new(|_| {}) });
        let start = std::time::Instant::now();
        let error = connect_imap(&[address], &control, Duration::from_millis(100)).err().expect("silent TLS peer must fail");
        assert!(error.contains("TLS 握手") && error.contains("重试失败"));
        assert!(start.elapsed() < Duration::from_secs(2));
        control.cancel();
        assert!(control.stage("登录").is_err());
        assert!(control.state.lock().unwrap().2.is_none());
        server.join().unwrap();
    }

    #[test]
    fn dropping_poll_guard_unblocks_an_active_socket_read() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let control = Arc::new(PollControl { state: Mutex::new((false, "拉取邮件", None)), progress: Arc::new(|_| {}) });
        control.register(&client).unwrap();
        let worker = std::thread::spawn(move || client.read(&mut [0; 1]));
        let start = std::time::Instant::now();
        drop(PollGuard(control.clone()));
        assert!(worker.join().unwrap().map_or(true, |n| n == 0));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(control.stage("拉取邮件").is_err());
    }

    #[test]
    fn html_stripping_preserves_lines() {
        let html = "<div>任务编号：T000</div><div>任务：测试<br/>要求：无</div>";
        let text = strip_html_to_text(html);
        assert!(text.contains("任务编号：T000"));
        assert!(text.contains("任务：测试\n要求：无"));
    }

    const TEST_GMAIL_ACCOUNT: &str = "user@example.com";

    #[test]
    fn done_configured_envelope() {
        let pair = vec![TEST_GMAIL_ACCOUNT.to_owned(), "second@example.com".to_owned()];
        let mut cfg = crate::models::AppConfig::default();
        cfg.gmail_account = TEST_GMAIL_ACCOUNT.to_owned();
        crate::config::normalize_config(&mut cfg);
        assert!(cfg.done_recipients.is_none());
        for targets in [pair, vec!["custom@example.com".into()], vec![]] {
            cfg.done_recipients = Some(targets.clone());
            crate::config::normalize_config(&mut cfg);
            let (msg, _) = build_done_email_message_with_id(&cfg.gmail_account, TEST_GMAIL_ACCOUNT,
                cfg.done_recipients.as_ref().unwrap(), "test", "body", &[], None, None).unwrap();
            let expected = if targets.is_empty() { vec![TEST_GMAIL_ACCOUNT.to_owned()] } else { targets };
            assert_eq!(msg.envelope().to().iter().map(ToString::to_string).collect::<Vec<_>>(), expected);
            let raw = msg.formatted();
            let parsed = mailparse::parse_mail(&raw).unwrap();
            let to = parsed.headers.get_first_value("To").unwrap();
            assert_eq!(to.split(',').map(str::trim).collect::<Vec<_>>(), expected);
        }
    }

    #[tokio::test]
    #[ignore = "manual SMTP test with explicit configuration path"]
    async fn done_live_t357() {
        let path = std::env::var("T357_CONFIG").unwrap();
        let cfg = crate::config::load_config_from(std::path::Path::new(&path));
        let addresses = cfg.done_recipients.as_deref().expect("explicit DONE recipients");
        assert_eq!(addresses.len(), 2);
        assert_ne!(addresses[0], addresses[1]);
        assert!(cfg.gmail_account.eq_ignore_ascii_case(&addresses[0]));
        let subject = crate::parser::format_done_subject("T357-TEST");
        let body = crate::parser::format_done_body("T357-TEST", "DONE 双收件人投递测试", "无", "未明确", "", &[], "仅测试投递，无需回复。");
        let result = send_done_email(&cfg.gmail_account, &cfg.gmail_app_password, "", addresses, &subject, &body, &[], None, None).await;
        match result { Ok((via,_)) => println!("SMTP accepted via {via}"), Err(e) => panic!("{}", e.message) }
    }

    #[test]
    fn mailbox_extraction_handles_unicode_name() {
        let mb = parse_target_mailbox("测试助手 <user@example.com>").unwrap();
        assert_eq!(mb.email.to_string(), "user@example.com");
    }

    #[test]
    fn done_email_multipart_and_plain_modes() {
        // Plain text when no attachments
        let (plain_msg, skipped) = build_done_email_message(
            TEST_GMAIL_ACCOUNT,
            "muse@example.com",
            "[HARNESS] T200 DONE",
            "任务编号：T200\n附件：无",
            &[],
        )
        .unwrap();
        assert!(skipped.is_empty());
        let raw_plain = plain_msg.formatted();
        let parsed_plain = mailparse::parse_mail(&raw_plain).unwrap();
        assert!(parsed_plain.subparts.is_empty());
        assert!(parsed_plain.get_body().unwrap().contains("附件：无"));

        // Multipart when attachments provided (skipping unreadable path gracefully)
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let f1 = std::env::temp_dir().join(format!("harness_mail_att_{nanos}.txt"));
        fs::write(&f1, b"hello attachment body\n").unwrap();
        let f2 = std::env::temp_dir().join(format!("harness_mail_att_{nanos}.zip"));
        let bin_bytes: Vec<u8> = vec![0x50, 0x4B, 0x03, 0x04, 0x00, 0xFF, 0x10, 0x20];
        fs::write(&f2, &bin_bytes).unwrap();

        let atts = vec![
            DoneEmailAttachment {
                file_name: "demo.txt".to_string(),
                file_path: f1.display().to_string(),
                mime_type: "text/plain".to_string(),
                size_bytes: 22,
                is_temp: false,
            },
            DoneEmailAttachment {
                file_name: "review.zip".to_string(),
                file_path: f2.display().to_string(),
                mime_type: "application/zip".to_string(),
                size_bytes: bin_bytes.len() as u64,
                is_temp: false,
            },
            DoneEmailAttachment {
                file_name: "missing.bin".to_string(),
                file_path: "C:\\nonexistent_harness_xyz\\missing.bin".to_string(),
                mime_type: "application/octet-stream".to_string(),
                size_bytes: 10,
                is_temp: false,
            },
        ];
        let (mp_msg, skipped2) = build_done_email_message(
            TEST_GMAIL_ACCOUNT,
            "muse@example.com",
            "[HARNESS] T201 DONE",
            "任务编号：T201\n附件：demo.txt（22 B）、review.zip（8 B）",
            &atts,
        )
        .unwrap();
        assert_eq!(skipped2.len(), 1);
        assert!(skipped2[0].contains("missing.bin"));
        let raw_mp = mp_msg.formatted();
        let parsed_mp = mailparse::parse_mail(&raw_mp).unwrap();
        assert_eq!(parsed_mp.subparts.len(), 3);
        assert!(parsed_mp.subparts[0].get_body().unwrap().contains("demo.txt"));
        assert_eq!(
            parsed_mp.subparts[1].get_body().unwrap().trim(),
            "hello attachment body"
        );
        assert_eq!(parsed_mp.subparts[2].get_body_raw().unwrap(), bin_bytes);
        let _ = fs::remove_file(&f1);
        let _ = fs::remove_file(&f2);
    }

    #[test]
    fn smtp_error_classification_and_message_id_header() {
        // Exact T035 Gmail 552 BlockedMessage -> PermanentRejected (must NOT fall back 587->465 or retry)
        let t035_err = "permanent error (552): 5.7.0 This message was blocked because its content presents a potential security issue. https://support.google.com/mail/?p=BlockedMessage";
        assert_eq!(classify_smtp_error(t035_err), SmtpErrorKind::PermanentRejected);

        // Timeout / EOF -> TimeoutOrUncertain (must NOT treat as unsent without IMAP check)
        assert_eq!(
            classify_smtp_error("connection error: timed out (os error 10060)"),
            SmtpErrorKind::TimeoutOrUncertain
        );
        assert_eq!(
            classify_smtp_error("unexpected EOF during handshake"),
            SmtpErrorKind::TimeoutOrUncertain
        );

        // Pure connection refused -> ConnectionBlocked (safe to fall back 587->465)
        assert_eq!(
            classify_smtp_error("connection refused (os error 10061)"),
            SmtpErrorKind::ConnectionBlocked
        );

        // Stable Message-ID is embedded in formatted message headers
        let mid = "<harness-done-T035-1795684325@harness.local>";
        let (msg, _) = build_done_email_message_with_id(
            TEST_GMAIL_ACCOUNT,
            TEST_GMAIL_ACCOUNT,
            &[],
            "[HARNESS] T035 DONE",
            "任务编号：T035",
            &[],
            Some(mid), None,
        )
        .unwrap();
        let raw = msg.formatted();
        let parsed = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(
            parsed.headers.get_first_value("Message-ID").as_deref(),
            Some(mid)
        );
    }

    #[test]
    fn dispatch_email_extracts_mime_attachments_and_keeps_plain_emails_working() {
        let csv_bytes = "会员ID,消费金额\n1,99.5\n2,180.0\n".as_bytes().to_vec();
        let txt_bytes = "不是正文，只是文本附件内容\n".as_bytes().to_vec();

        // 1. Multipart DISPATCH email with CSV + TXT attachments
        let body = "任务编号：T041\n任务：数据挖掘分析\n项目：D:\\sample-project\n执行方式：串行\n步骤：\n1. Gemini：读取消费数据并做聚类分析\n";
        let mp_msg = Message::builder()
            .from(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .to(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .subject("[HARNESS] T041 DISPATCH")
            .multipart(
                MultiPart::mixed()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(body.to_string()),
                    )
                    .singlepart(
                        MailAttachment::new("member_consumption.csv".to_string()).body(
                            csv_bytes.clone(),
                            ContentType::parse("text/csv").unwrap(),
                        ),
                    )
                    .singlepart(
                        MailAttachment::new("readme.txt".to_string()).body(
                            txt_bytes.clone(),
                            ContentType::TEXT_PLAIN,
                        ),
                    ),
            )
            .unwrap();

        let parsed = parse_explicit_protocol_email_bytes(&mp_msg.formatted(), "uid:1:41").unwrap();
        let ParsedDispatchEmail::Task { task, .. } = parsed else {
            panic!("expected ParsedDispatchEmail::Task");
        };
        assert_eq!(task.task_id, "T041");
        assert_eq!(task.project_name.as_deref(), Some(r"D:\sample-project"));
        assert_eq!(task.raw_attachments.len(), 2);
        assert_eq!(task.raw_attachments[0].file_name, "member_consumption.csv");
        assert_eq!(task.raw_attachments[0].data, csv_bytes);
        assert_eq!(task.raw_attachments[1].file_name, "readme.txt");
        assert_eq!(task.raw_attachments[1].data, txt_bytes);

        // 2. HTML-body DISPATCH email + .txt attachment: body must come from HTML, NOT from .txt attachment
        let html_body = "<div>任务编号：T042</div><div>任务：HTML正文测试</div><div>步骤：</div><div>1. Gemini：完成检查</div>";
        let html_mp_msg = Message::builder()
            .from(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .to(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .subject("[HARNESS] T042 DISPATCH")
            .multipart(
                MultiPart::mixed()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_HTML)
                            .body(html_body.to_string()),
                    )
                    .singlepart(
                        MailAttachment::new("notes.txt".to_string()).body(
                            txt_bytes.clone(),
                            ContentType::TEXT_PLAIN,
                        ),
                    ),
            )
            .unwrap();

        let parsed_html = parse_explicit_protocol_email_bytes(&html_mp_msg.formatted(), "uid:1:42").unwrap();
        let ParsedDispatchEmail::Task { task: html_task, .. } = parsed_html else {
            panic!("expected HTML DISPATCH task to parse without being hijacked by .txt attachment");
        };
        assert_eq!(html_task.task_id, "T042");
        assert_eq!(html_task.description, "HTML正文测试");
        assert_eq!(html_task.raw_attachments.len(), 1);
        assert_eq!(html_task.raw_attachments[0].file_name, "notes.txt");

        // 3. Plain DISPATCH email without attachments keeps working identically
        let plain_msg = Message::builder()
            .from(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .to(TEST_GMAIL_ACCOUNT.parse().unwrap())
            .subject("[HARNESS] T043 DISPATCH")
            .header(ContentType::TEXT_PLAIN)
            .body("任务编号：T043\n任务：无附件任务\n步骤：\n1. Gemini：检查状态\n".to_string())
            .unwrap();
        let parsed_plain = parse_explicit_protocol_email_bytes(&plain_msg.formatted(), "uid:1:43").unwrap();
        let ParsedDispatchEmail::Task { task: plain_task, .. } = parsed_plain else {
            panic!("expected plain DISPATCH task to parse cleanly");
        };
        assert_eq!(plain_task.task_id, "T043");
        assert!(plain_task.raw_attachments.is_empty());
    }
}
